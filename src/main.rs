#![cfg_attr(not(test), windows_subsystem = "windows")]
mod app;
mod client;
mod minecraft;
mod signing;
mod system;
mod theme;
mod update;
mod worker;

use eframe::egui;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
};
use windows_sys::Win32::{Foundation::HWND, UI::WindowsAndMessaging::DefWindowProcW};
use winit::{
    application::ApplicationHandler,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
};

const HEADLESS_RUN: u8 = 0;
const HEADLESS_OPEN: u8 = 1;
const HEADLESS_QUIT: u8 = 2;
static HEADLESS_ACTION: AtomicU8 = AtomicU8::new(HEADLESS_RUN);

unsafe extern "system" fn notify_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    match msg {
        system::WM_APP_SHOW => {
            if system::ui_active() {
                system::show_window();
            } else {
                HEADLESS_ACTION.store(HEADLESS_OPEN, Ordering::SeqCst);
            }
            0
        }
        system::WM_APP_TOOLTIP => {
            app::update_tray_tooltip();
            0
        }
        system::WM_APP_QUIT => {
            if system::ui_active() {
                system::request_quit();
                system::request_ui_repaint();
            } else {
                system::request_quit();
                HEADLESS_ACTION.store(HEADLESS_QUIT, Ordering::SeqCst);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Wraps `eframe::EframeWinitApplication` to break eframe 0.33's hidden
/// `ControlFlow::Poll` spin trap: when the window is hidden or minimized,
/// background `RequestRepaint` events are dropped and `about_to_wait` always
/// forces `ControlFlow::Wait`.
struct GuardedApp<'a> {
    inner: eframe::EframeWinitApplication<'a>,
    screenshot: bool,
}

impl GuardedApp<'_> {
    fn suppress_hidden_repaint(&self) -> bool {
        !self.screenshot
            && !system::quit_requested()
            && system::window_initialized()
            && !system::window_visible()
    }
}

impl ApplicationHandler<eframe::UserEvent> for GuardedApp<'_> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.inner.resumed(event_loop);
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: winit::window::WindowId,
        event: winit::event::WindowEvent,
    ) {
        self.inner.window_event(event_loop, window_id, event);
    }

    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: winit::event::StartCause) {
        self.inner.new_events(event_loop, cause);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: eframe::UserEvent) {
        if self.suppress_hidden_repaint()
            && matches!(event, eframe::UserEvent::RequestRepaint { .. })
        {
            return;
        }
        self.inner.user_event(event_loop, event);
    }

    fn device_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        device_id: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) {
        self.inner.device_event(event_loop, device_id, event);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.inner.about_to_wait(event_loop);
        if self.suppress_hidden_repaint() {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }

    fn suspended(&mut self, event_loop: &ActiveEventLoop) {
        self.inner.suspended(event_loop);
    }

    fn exiting(&mut self, event_loop: &ActiveEventLoop) {
        self.inner.exiting(event_loop);
    }

    fn memory_warning(&mut self, event_loop: &ActiveEventLoop) {
        self.inner.memory_warning(event_loop);
    }
}

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    let flag = |f: &str| args.iter().any(|a| a == f);
    if flag("--minecraft-prelaunch") {
        let result = minecraft::service::prelaunch();
        if let Err(e) = &result {
            system::log(&format!("Minecraft launch blocked: {e}"));
        }
        std::process::exit(if result.is_ok() { 0 } else { 73 });
    }
    if flag("--quit") {
        // Used by the installer and uninstaller: close a running copy cleanly.
        let closed = system::quit_running_instance(std::time::Duration::from_secs(8));
        std::process::exit(if closed { 0 } else { 1 });
    }
    let screenshot = args
        .iter()
        .position(|a| a == "--screenshot")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);
    let demo = flag("--demo") || flag("--demo-minecraft");
    let background = flag("--background");
    let live = screenshot.is_none() && !demo;
    // `--screenshot <png> --live` connects to League first (development aid).
    let connect = !demo && (live || flag("--live"));
    let _notify_window = if live {
        // A second launch just brings the running copy forward (unless it was
        // the sign-in autostart, which stays silent).
        if !system::claim_single_instance(background) {
            return Ok(());
        }
        let nw = system::NotifyWindow::create(notify_wnd_proc);
        system::lower_priority();
        std::panic::set_hook(Box::new(|info| system::log(&format!("Crash: {info}"))));
        system::log(&format!(
            "Started version {}{}{}.",
            env!("CARGO_PKG_VERSION"),
            if system::portable_dir().is_some() {
                " (portable)"
            } else if system::installed() {
                ""
            } else {
                " (not installed)"
            },
            if background { " in the tray" } else { "" }
        ));
        nw
    } else {
        None
    };
    // Never open over a running game: start in the tray instead.
    let mut start_hidden = live && (background || system::any_game_running());
    if system::consume_pending_show() {
        start_hidden = false;
    }

    let services = app::init_services(live, demo, connect, start_hidden);
    if start_hidden && services.has_tray {
        // Zero-GL headless tray mode: stay in a pure Win32 message loop until
        // the user opens the window or asks to quit.
        HEADLESS_ACTION.store(HEADLESS_RUN, Ordering::SeqCst);
        system::pump_messages_until(|| {
            system::quit_requested() || HEADLESS_ACTION.load(Ordering::SeqCst) != HEADLESS_RUN
        });
        if system::quit_requested() || HEADLESS_ACTION.load(Ordering::SeqCst) == HEADLESS_QUIT {
            services.minecraft.stop();
            app::shutdown_tray_and_stop(&services.status);
            return Ok(());
        }
        start_hidden = false;
    }

    run_ui(services, screenshot, connect, start_hidden)
}

fn run_ui(
    services: app::Services,
    screenshot: Option<PathBuf>,
    connect: bool,
    start_hidden: bool,
) -> eframe::Result {
    let is_screenshot = screenshot.is_some();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(system::APP_NAME)
        .with_app_id("smb-lol-companion")
        // Fixed width, no resizing: the app sizes the height to its content.
        .with_inner_size([app::WIDTH, 560.])
        .with_resizable(false)
        .with_maximize_button(false)
        .with_active(!start_hidden && !is_screenshot);
    if let Ok(icon) =
        eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon/app-256.png"))
    {
        viewport = viewport.with_icon(Arc::new(icon));
    }
    if start_hidden || is_screenshot {
        viewport = viewport.with_position([system::OFFSCREEN, system::OFFSCREEN]);
    }
    let options = eframe::NativeOptions {
        viewport,
        centered: !start_hidden && !is_screenshot,
        dithering: false,
        ..Default::default()
    };
    let event_loop = EventLoop::<eframe::UserEvent>::with_user_event().build()?;
    let winit_app = eframe::create_native(
        system::APP_NAME,
        options,
        Box::new(move |cc| {
            Ok(Box::new(app::Companion::new(
                cc,
                services,
                screenshot,
                connect,
                start_hidden,
            )))
        }),
        &event_loop,
    );
    let mut guarded = GuardedApp {
        inner: winit_app,
        screenshot: is_screenshot,
    };
    event_loop.run_app(&mut guarded)?;
    Ok(())
}
