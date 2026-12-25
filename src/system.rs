//! Windows integration that keeps the companion out of the game's way:
//! one instance, low priority, tray-first startup and window control that
//! never activates the window unless the player asked for it.
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    io::Write,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, AtomicIsize, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_INSUFFICIENT_BUFFER, HWND, RECT,
        STILL_ACTIVE, SYSTEMTIME,
    },
    Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST},
    System::{
        LibraryLoader::GetModuleHandleW,
        ProcessStatus::K32EnumProcesses,
        Registry::{
            RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ,
            RRF_RT_REG_SZ,
        },
        SystemInformation::GetLocalTime,
        Threading::{
            CreateEventW, CreateMutexW, GetCurrentProcess, GetExitCodeProcess, OpenEventW,
            OpenMutexW, OpenProcess, QueryFullProcessImageNameW, SetEvent, SetPriorityClass,
            WaitForMultipleObjects, BELOW_NORMAL_PRIORITY_CLASS, EVENT_MODIFY_STATE, INFINITE,
            PROCESS_QUERY_LIMITED_INFORMATION, SYNCHRONIZATION_SYNCHRONIZE,
        },
    },
    UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, CreateWindowExW, DestroyWindow, DispatchMessageW, FindWindowW,
        GetMessageW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
        PostMessageW, RegisterClassW, SetForegroundWindow, SetWindowPos, ShowWindow,
        SystemParametersInfoW, TranslateMessage, ASFW_ANY, HWND_MESSAGE, MSG, SPI_GETWORKAREA,
        SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE,
        SW_RESTORE, SW_SHOW, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, WM_APP, WNDCLASSW,
    },
};

pub const APP_NAME: &str = "SMB Companion";
/// Name of the "Start with Windows" value. Never change it: the installer
/// writes the same name, and older versions left it under this one.
const RUN_VALUE: &str = "SMB LoL Companion";
const MUTEX: &str = "Local\\smb-lol-companion.instance";
const SHOW_EVENT: &str = "Local\\smb-lol-companion.show";
const QUIT_EVENT: &str = "Local\\smb-lol-companion.quit";
/// Next to the exe, this file switches the app to portable mode.
pub const PORTABLE_MARKER: &str = "smb-lol.portable";
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
/// Off-screen origin used when starting in the tray, so the first frame that
/// eframe insists on showing is never visible on any monitor.
pub const OFFSCREEN: f32 = -32000.;

pub const WM_APP_SHOW: u32 = WM_APP + 1;
pub const WM_APP_TOOLTIP: u32 = WM_APP + 2;
pub const WM_APP_QUIT: u32 = WM_APP + 3;

fn instance_name(base: &str) -> String {
    static SUFFIX: OnceLock<String> = OnceLock::new();
    let suffix = SUFFIX.get_or_init(|| {
        std::env::var("SMB_INSTANCE_SUFFIX")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
            .unwrap_or_default()
    });
    if suffix.is_empty() {
        base.to_owned()
    } else {
        format!("{base}.{suffix}")
    }
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

static WINDOW: AtomicIsize = AtomicIsize::new(0);
static NOTIFY_WINDOW: AtomicIsize = AtomicIsize::new(0);
static QUIT: AtomicBool = AtomicBool::new(false);
static WINDOW_INITIALIZED: AtomicBool = AtomicBool::new(false);
static PENDING_SHOW: AtomicBool = AtomicBool::new(false);
static TOOLTIP_PENDING: AtomicBool = AtomicBool::new(false);
static UI_ACTIVE: AtomicBool = AtomicBool::new(false);
static UI_CTX: Mutex<Option<eframe::egui::Context>> = Mutex::new(None);

/// Set when the installer/uninstaller (via `--quit`) asked this copy to exit.
pub fn quit_requested() -> bool {
    QUIT.load(Ordering::SeqCst)
}

pub fn request_quit() {
    QUIT.store(true, Ordering::SeqCst);
}

pub fn set_window(hwnd: isize) {
    WINDOW.store(hwnd, Ordering::SeqCst);
}
fn hwnd() -> Option<HWND> {
    match WINDOW.load(Ordering::SeqCst) {
        0 => None,
        h => Some(h as HWND),
    }
}

pub fn set_ui_context(ctx: Option<eframe::egui::Context>) {
    UI_ACTIVE.store(ctx.is_some(), Ordering::SeqCst);
    *UI_CTX.lock().unwrap_or_else(|e| e.into_inner()) = ctx;
}

pub fn ui_active() -> bool {
    UI_ACTIVE.load(Ordering::SeqCst)
}

pub fn request_ui_repaint() {
    let ctx = UI_CTX.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(ctx) = ctx {
        ctx.request_repaint();
    }
}

pub fn request_ui_repaint_if_visible() {
    if window_visible() {
        request_ui_repaint();
    }
}

pub fn mark_window_initialized() {
    WINDOW_INITIALIZED.store(true, Ordering::SeqCst);
}

pub fn window_initialized() -> bool {
    WINDOW_INITIALIZED.load(Ordering::SeqCst)
}

pub fn clear_tooltip_pending() {
    TOOLTIP_PENDING.store(false, Ordering::SeqCst);
}

pub fn consume_pending_show() -> bool {
    PENDING_SHOW.swap(false, Ordering::SeqCst)
}

pub fn post_notify(msg: u32) -> bool {
    let h = NOTIFY_WINDOW.load(Ordering::SeqCst);
    if h == 0 {
        return false;
    }
    unsafe { PostMessageW(h as HWND, msg, 0, 0) != 0 }
}

/// Push-on-change notification from background workers: coalesces tray tooltip
/// refreshes onto the main thread and wakes the UI only when it is visible.
pub fn notify_status_changed() {
    if TOOLTIP_PENDING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
        && !post_notify(WM_APP_TOOLTIP)
    {
        TOOLTIP_PENDING.store(false, Ordering::SeqCst);
    }
    if window_visible() {
        request_ui_repaint();
    }
}

/// Message-only window owned by the main thread so background events and tray
/// tooltip updates wake either the headless Win32 loop or winit's loop without
/// timers or polling.
pub struct NotifyWindow(isize);

impl NotifyWindow {
    pub fn create(
        wnd_proc: unsafe extern "system" fn(HWND, u32, usize, isize) -> isize,
    ) -> Option<Self> {
        unsafe {
            let class_name = wide("SMBCompanionNotifyWindow");
            let hinstance = GetModuleHandleW(null());
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinstance,
                lpszClassName: class_name.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);
            let h = CreateWindowExW(
                0,
                class_name.as_ptr(),
                wide("SMB Companion Notify").as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                hinstance,
                null(),
            );
            if h.is_null() {
                return None;
            }
            NOTIFY_WINDOW.store(h as isize, Ordering::SeqCst);
            Some(Self(h as isize))
        }
    }
}

impl Drop for NotifyWindow {
    fn drop(&mut self) {
        NOTIFY_WINDOW.store(0, Ordering::SeqCst);
        unsafe {
            DestroyWindow(self.0 as HWND);
        }
    }
}

/// Pure Win32 message loop used in `--background` / tray-only mode before the
/// user ever asks to open the OpenGL window.
pub fn pump_messages_until(should_stop: impl Fn() -> bool) {
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while !should_stop() && GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Work-area height (in physical pixels) of the monitor hosting the window, or
/// the primary monitor before the window exists.
pub fn work_area_height_px() -> Option<i32> {
    unsafe {
        if let Some(h) = hwnd() {
            let monitor = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
            if !monitor.is_null() {
                let mut info: MONITORINFO = std::mem::zeroed();
                info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
                if GetMonitorInfoW(monitor, &mut info) != 0 {
                    return Some(info.rcWork.bottom - info.rcWork.top);
                }
            }
        }
        let mut work: RECT = std::mem::zeroed();
        (SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut work as *mut RECT).cast(), 0) != 0)
            .then_some(work.bottom - work.top)
    }
}

/// Hides the window without touching focus. Works while egui is not painting.
pub fn hide_window() {
    if let Some(h) = hwnd() {
        unsafe { ShowWindow(h, SW_HIDE) };
    }
}

/// Hides the window and moves it from the off-screen start position to the
/// centre of the primary work area, still without activating anything.
pub fn park_window() {
    let Some(h) = hwnd() else { return };
    unsafe {
        let mut win: RECT = std::mem::zeroed();
        let mut work: RECT = std::mem::zeroed();
        GetWindowRect(h, &mut win);
        SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut work as *mut RECT).cast(), 0);
        let (w, ht) = (win.right - win.left, win.bottom - win.top);
        let x = work.left + ((work.right - work.left) - w).max(0) / 2;
        let y = work.top + ((work.bottom - work.top) - ht).max(0) / 2;
        SetWindowPos(
            h,
            null_mut(),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_HIDEWINDOW,
        );
    }
}

/// Shows the window because the player explicitly asked for it (tray click,
/// tray menu, or launching the app again).
pub fn show_window() {
    let Some(h) = hwnd() else {
        if !post_notify(WM_APP_SHOW) {
            PENDING_SHOW.store(true, Ordering::SeqCst);
        }
        return;
    };
    unsafe {
        let mut win: RECT = std::mem::zeroed();
        GetWindowRect(h, &mut win);
        if (win.left as f32) < OFFSCREEN / 2. {
            park_window();
        }
        ShowWindow(
            h,
            if IsIconic(h) != 0 {
                SW_RESTORE
            } else {
                SW_SHOW
            },
        );
        SetForegroundWindow(h);
    }
    mark_window_initialized();
    request_ui_repaint();
}

/// Fallback when no tray icon exists: minimized, never activated.
pub fn minimize_quietly() {
    if let Some(h) = hwnd() {
        unsafe { ShowWindow(h, SW_SHOWMINNOACTIVE) };
    }
}

/// Returns false when another copy is already running. Unless `quiet`, the
/// running copy is asked to show its window (the player launched us again).
pub fn claim_single_instance(quiet: bool) -> bool {
    unsafe {
        let name = wide(&instance_name(MUTEX));
        let mutex = CreateMutexW(null(), 0, name.as_ptr());
        if !mutex.is_null() && GetLastError() == ERROR_ALREADY_EXISTS {
            if !quiet {
                let ev = OpenEventW(
                    EVENT_MODIFY_STATE,
                    0,
                    wide(&instance_name(SHOW_EVENT)).as_ptr(),
                );
                if !ev.is_null() {
                    AllowSetForegroundWindow(ASFW_ANY);
                    SetEvent(ev);
                    CloseHandle(ev);
                }
            }
            return false;
        }
        // The mutex handle is intentionally kept for the life of the process.
        let show = CreateEventW(null(), 0, 0, wide(&instance_name(SHOW_EVENT)).as_ptr());
        let quit = CreateEventW(null(), 0, 0, wide(&instance_name(QUIT_EVENT)).as_ptr());
        if !show.is_null() && !quit.is_null() {
            let events = [show as isize, quit as isize];
            std::thread::spawn(move || loop {
                let handles = events.map(|h| h as _);
                match WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) {
                    0 => {
                        if !post_notify(WM_APP_SHOW) {
                            if hwnd().is_some() {
                                show_window();
                            } else {
                                PENDING_SHOW.store(true, Ordering::SeqCst);
                            }
                        }
                    }
                    1 => {
                        QUIT.store(true, Ordering::SeqCst);
                        wake_for_quit();
                    }
                    _ => break,
                }
            });
        }
        true
    }
}

/// Wakes either the headless Win32 loop or a hidden eframe window so it shuts
/// down and removes the tray icon cleanly.
fn wake_for_quit() {
    let Some(h) = hwnd() else {
        if post_notify(WM_APP_QUIT) {
            std::thread::sleep(Duration::from_secs(5));
        }
        std::process::exit(0);
    };
    unsafe {
        SetWindowPos(
            h,
            null_mut(),
            OFFSCREEN as i32,
            OFFSCREEN as i32,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        if IsIconic(h) != 0 {
            ShowWindow(h, SW_SHOWNOACTIVATE);
        }
    }
    request_ui_repaint();
    // Last resort if the UI does not get to it.
    std::thread::sleep(Duration::from_secs(5));
    std::process::exit(0);
}

/// `--quit`: asks a running copy to exit and waits up to `timeout` for it.
/// Returns true when no copy is running any more.
pub fn quit_running_instance(timeout: Duration) -> bool {
    unsafe {
        let mutex_name = wide(&instance_name(MUTEX));
        let running = || {
            let m = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, mutex_name.as_ptr());
            if m.is_null() {
                false
            } else {
                CloseHandle(m);
                true
            }
        };
        if !running() {
            return true;
        }
        let ev = OpenEventW(
            EVENT_MODIFY_STATE,
            0,
            wide(&instance_name(QUIT_EVENT)).as_ptr(),
        );
        if ev.is_null() {
            return false; // an older build without quit support
        }
        SetEvent(ev);
        CloseHandle(ev);
        let start = Instant::now();
        while start.elapsed() < timeout {
            if !running() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        !running()
    }
}

/// The companion never competes with the game for CPU time.
pub fn lower_priority() {
    unsafe { SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) };
}

#[derive(Default)]
struct ProcessCache {
    pids: Vec<u32>,
    entries: HashMap<u32, (u64, Option<PathBuf>)>,
    generation: u64,
}

impl ProcessCache {
    /// Refreshes live PIDs with `K32EnumProcesses`, querying the image path
    /// only for newly appeared PIDs and pruning dead ones in place.
    fn refresh(&mut self) {
        if self.pids.is_empty() {
            self.pids.resize(1024, 0);
        }
        let count = loop {
            let mut needed: u32 = 0;
            let bytes = (self.pids.len() * std::mem::size_of::<u32>()) as u32;
            if unsafe { K32EnumProcesses(self.pids.as_mut_ptr(), bytes, &mut needed) } == 0 {
                return;
            }
            let count = (needed as usize) / std::mem::size_of::<u32>();
            if count < self.pids.len() || self.pids.len() >= (1 << 20) {
                break count.min(self.pids.len());
            }
            self.pids.resize(self.pids.len() * 2, 0);
        };
        self.generation = self.generation.wrapping_add(1);
        let gen = self.generation;
        for &pid in &self.pids[..count] {
            if pid == 0 {
                continue;
            }
            if let Some(entry) = self.entries.get_mut(&pid) {
                entry.0 = gen;
            } else {
                let path = process_path(pid);
                self.entries.insert(pid, (gen, path));
            }
        }
        self.entries.retain(|_, (g, _)| *g == gen);
    }
}

fn process_cache() -> &'static Mutex<ProcessCache> {
    static CACHE: OnceLock<Mutex<ProcessCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ProcessCache::default()))
}

fn exe_matches(path: &Path, exe: &str) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    if exe.is_ascii() {
        name.as_encoded_bytes().eq_ignore_ascii_case(exe.as_bytes())
    } else {
        name.to_string_lossy().eq_ignore_ascii_case(exe)
    }
}

/// O(1) lookup of the process owning a top-level window by class and/or title.
pub fn find_window_process(class: Option<&str>, title: Option<&str>) -> Option<u32> {
    if class.is_none() && title.is_none() {
        return None;
    }
    let class_w = class.map(wide);
    let title_w = title.map(wide);
    let hwnd = unsafe {
        FindWindowW(
            class_w.as_ref().map_or(null(), |w| w.as_ptr()),
            title_w.as_ref().map_or(null(), |w| w.as_ptr()),
        )
    };
    if hwnd.is_null() {
        return None;
    }
    let mut pid: u32 = 0;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    (pid != 0).then_some(pid)
}

/// True when `pid` still refers to a live process.
#[allow(dead_code)]
pub fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return false;
        }
        let mut code: u32 = 0;
        let ok = GetExitCodeProcess(process, &mut code) != 0;
        CloseHandle(process);
        ok && code == STILL_ACTIVE as u32
    }
}

/// Full executable path of a running process, if Windows lets us read it.
pub fn process_path(pid: u32) -> Option<PathBuf> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut stack_buf = [0u16; 1024];
        let mut len = stack_buf.len() as u32;
        if QueryFullProcessImageNameW(process, 0, stack_buf.as_mut_ptr(), &mut len) != 0 {
            CloseHandle(process);
            return Some(PathBuf::from(OsString::from_wide(
                &stack_buf[..len as usize],
            )));
        }
        let err = GetLastError();
        if err != ERROR_INSUFFICIENT_BUFFER {
            CloseHandle(process);
            return None;
        }
        let mut heap_buf = vec![0u16; 32_768];
        let mut heap_len = heap_buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, 0, heap_buf.as_mut_ptr(), &mut heap_len) != 0;
        CloseHandle(process);
        ok.then(|| PathBuf::from(OsString::from_wide(&heap_buf[..heap_len as usize])))
    }
}

/// Running Java processes with their executable paths (single PID-diff sweep).
pub fn java_processes() -> Vec<(u32, Option<PathBuf>)> {
    let mut cache = process_cache().lock().unwrap_or_else(|e| e.into_inner());
    cache.refresh();
    cache
        .entries
        .iter()
        .filter_map(|(&pid, (_, path))| {
            let p = path.as_deref()?;
            (exe_matches(p, "java.exe") || exe_matches(p, "javaw.exe")).then(|| (pid, path.clone()))
        })
        .collect()
}

/// True when the League game process (not just the client) is running.
pub fn game_running() -> bool {
    let mut cache = process_cache().lock().unwrap_or_else(|e| e.into_inner());
    cache.refresh();
    cache.entries.values().any(|(_, path)| {
        path.as_deref()
            .is_some_and(|p| exe_matches(p, "League of Legends.exe"))
    })
}

/// Combined startup check: League game or Modrinth Minecraft in a single sweep.
pub fn any_game_running() -> bool {
    let javas = {
        let mut cache = process_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache.refresh();
        let mut javas = Vec::new();
        for (&pid, (_, path)) in &cache.entries {
            let Some(p) = path.as_deref() else {
                continue;
            };
            if exe_matches(p, "League of Legends.exe") {
                return true;
            }
            if exe_matches(p, "java.exe") || exe_matches(p, "javaw.exe") {
                javas.push((pid, path.clone()));
            }
        }
        javas
    };
    !javas.is_empty() && crate::minecraft::modrinth::any_minecraft_running(&javas)
}

/// Whether a process with this executable name is running.
pub fn process_running(exe: &str) -> bool {
    if exe.eq_ignore_ascii_case("Modrinth App.exe") {
        if let Some(pid) = find_window_process(None, Some("Modrinth App")) {
            if process_path(pid)
                .as_deref()
                .is_some_and(|p| exe_matches(p, "Modrinth App.exe"))
            {
                return true;
            }
        }
    }
    let mut cache = process_cache().lock().unwrap_or_else(|e| e.into_inner());
    cache.refresh();
    cache
        .entries
        .values()
        .any(|(_, path)| path.as_deref().is_some_and(|p| exe_matches(p, exe)))
}

/// Minecraft from Modrinth is running: pack files must not change now.
/// Other Java apps (IDEs, build tools) no longer hold updates back.
pub fn minecraft_running() -> bool {
    crate::minecraft::modrinth::game_running()
}

/// Folder of the running League client, wherever it is installed. Its
/// lockfile lives next to it.
pub fn league_client_dir() -> Option<PathBuf> {
    if let Some(pid) = find_window_process(Some("RCLIENT"), None) {
        if let Some(exe) = process_path(pid) {
            if exe_matches(&exe, "LeagueClientUx.exe") || exe_matches(&exe, "LeagueClient.exe") {
                return exe.parent().map(PathBuf::from);
            }
        }
    }
    let mut cache = process_cache().lock().unwrap_or_else(|e| e.into_inner());
    cache.refresh();
    let mut fallback = None;
    for (_, path) in cache.entries.values() {
        let Some(p) = path.as_deref() else {
            continue;
        };
        if exe_matches(p, "LeagueClientUx.exe") {
            return p.parent().map(PathBuf::from);
        }
        if fallback.is_none() && exe_matches(p, "LeagueClient.exe") {
            fallback = p.parent().map(PathBuf::from);
        }
    }
    fallback
}

/// Whether the player currently has the window on screen.
pub fn window_visible() -> bool {
    let Some(h) = hwnd() else { return false };
    unsafe {
        let mut win: RECT = std::mem::zeroed();
        GetWindowRect(h, &mut win);
        IsWindowVisible(h) != 0 && IsIconic(h) == 0 && (win.left as f32) > OFFSCREEN / 2.
    }
}

fn autostart_command() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    Some(format!("\"{}\" --background", exe.display()))
}

fn read_run_value() -> Option<String> {
    unsafe {
        let mut buf = vec![0u16; 2048];
        let mut size = (buf.len() * 2) as u32;
        let rc = RegGetValueW(
            HKEY_CURRENT_USER,
            wide(RUN_KEY).as_ptr(),
            wide(RUN_VALUE).as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        );
        if rc != 0 {
            return None;
        }
        let len = buf.iter().position(|c| *c == 0).unwrap_or(0);
        Some(String::from_utf16_lossy(&buf[..len]))
    }
}

/// Whether Windows starts this exact executable (in the tray) at sign-in.
pub fn autostart_enabled() -> bool {
    read_run_value().is_some_and(|v| Some(v) == autostart_command())
}

pub fn set_autostart(on: bool) -> Result<(), String> {
    let rc = unsafe {
        if on {
            let cmd = autostart_command().ok_or("Could not locate the app's own executable.")?;
            let data = wide(&cmd);
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                wide(RUN_KEY).as_ptr(),
                wide(RUN_VALUE).as_ptr(),
                REG_SZ,
                data.as_ptr().cast(),
                (data.len() * 2) as u32,
            )
        } else {
            match RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                wide(RUN_KEY).as_ptr(),
                wide(RUN_VALUE).as_ptr(),
            ) {
                2 => 0, // ERROR_FILE_NOT_FOUND: already off
                rc => rc,
            }
        }
    };
    if rc == 0 {
        Ok(())
    } else {
        Err("Windows did not accept the start-up setting.".into())
    }
}

fn now() -> SYSTEMTIME {
    let mut t: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut t) };
    t
}

/// Local wall-clock time as HH:MM.
pub fn local_time() -> String {
    let t = now();
    format!("{:02}:{:02}", t.wHour, t.wMinute)
}

/// One line in `activity.log` next to the settings, so "why didn't it apply?"
/// has an answer without asking the player anything. Bounded: past 256 KB the
/// file rolls over to `activity.old.log`.
pub fn log(message: &str) {
    if cfg!(test) {
        return;
    }
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = data_dir();
    let path = dir.join("activity.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 256 * 1024) {
        let _ = std::fs::rename(&path, dir.join("activity.old.log"));
    }
    let _ = std::fs::create_dir_all(&dir);
    let t = now();
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(
            file,
            "{}-{:02}-{:02} {:02}:{:02}:{:02}  {}",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, message
        );
    }
}

/// The exe's folder when the portable marker sits next to it.
pub fn portable_dir() -> Option<PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
        dir.join(PORTABLE_MARKER).is_file().then_some(dir)
    })
    .clone()
}

/// Installed by the setup (its uninstaller sits next to the exe), so the
/// app may update itself with a newer setup.
pub fn installed() -> bool {
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    *INSTALLED.get_or_init(|| {
        portable_dir().is_none()
            && std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|dir| dir.join("unins000.exe").is_file()))
                .unwrap_or(false)
    })
}

/// Portable: the exe's own folder. Installed: %APPDATA%\SMB\LoL Companion,
/// which survives updates and moving the exe.
pub fn data_dir() -> PathBuf {
    if let Some(dir) = portable_dir() {
        return dir;
    }
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(Into::into))
        })
        .unwrap_or_default()
        .join("SMB")
        .join("LoL Companion")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exe_matches_is_case_insensitive_without_allocation() {
        assert!(exe_matches(
            Path::new(r"C:\Riot Games\League of Legends\LeagueClientUx.exe"),
            "leagueclientux.exe"
        ));
        assert!(exe_matches(
            Path::new(r"C:\Users\P\AppData\Local\Modrinth App\Modrinth App.exe"),
            "Modrinth App.exe"
        ));
        assert!(!exe_matches(
            Path::new(r"C:\Program Files\App\other.exe"),
            "java.exe"
        ));
        assert!(!exe_matches(Path::new(r"C:\"), "java.exe"));
    }

    #[test]
    fn process_alive_reports_self_and_rejects_zero() {
        assert!(process_alive(std::process::id()));
        assert!(!process_alive(0));
    }

    #[test]
    fn find_window_process_handles_empty_query() {
        assert_eq!(find_window_process(None, None), None);
    }

    #[test]
    fn process_cache_finds_current_executable() {
        let exe = std::env::current_exe().unwrap();
        let name = exe.file_name().unwrap().to_string_lossy();
        assert!(process_running(&name));
        assert_eq!(
            process_path(std::process::id()).as_deref(),
            Some(exe.as_path())
        );
    }
}
