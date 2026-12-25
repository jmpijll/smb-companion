//! Bounded, hash-verified transport. No credentials, private APIs, or implicit redirects.
use super::{
    channel::{self, Channel, Content, Pack, PackRef},
    pack::PackSource,
};
use ring::digest::{Context, SHA512};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
const DEADLINE: Duration = Duration::from_secs(10 * 60);
const MAX_ATTEMPTS: usize = 3;
const MAX_PARALLEL_DOWNLOADS: usize = 6;
const MAX_CHANNEL_BYTES: u64 = 1024 * 1024;
const FEED_HOST: &str = "sexymaarbescheiden.nl";
const FEED_PATH: &str = "/minecraft/";
const USER_AGENT: &str = concat!(
    "SMB-Companion/",
    env!("CARGO_PKG_VERSION"),
    " minecraft (github.com/jmpijll/smb-companion)"
);

fn http_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
        ureq::AgentBuilder::new()
            .max_idle_connections(16)
            .max_idle_connections_per_host(8)
            .timeout_connect(Duration::from_secs(8))
            .timeout_read(Duration::from_secs(20))
            .timeout_write(Duration::from_secs(15))
            .redirects(0)
            .user_agent(USER_AGENT)
            .build()
    })
}

fn retry_delay(attempt: usize) -> Duration {
    match attempt {
        0 => Duration::from_millis(250),
        1 => Duration::from_millis(750),
        _ => Duration::from_millis(1500),
    }
}

fn valid_header_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 512 || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    Some(trimmed.to_owned())
}

fn parse_content_range(header: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = header.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.trim().parse::<u64>().ok()?;
    let end = end.trim().parse::<u64>().ok()?;
    if end < start {
        return None;
    }
    let total = match total.trim() {
        "*" => None,
        n => {
            let t = n.parse::<u64>().ok()?;
            if end >= t {
                return None;
            }
            Some(t)
        }
    };
    Some((start, end, total))
}

fn load_validator(path: &Path, expected_url: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let (url, validator) = text.split_once('\n')?;
    if url != expected_url {
        return None;
    }
    valid_header_value(validator)
}

fn save_validator(path: &Path, url: &str, validator: &str) {
    if let Some(v) = valid_header_value(validator) {
        let payload = format!("{url}\n{v}");
        let _ = store(path, payload.as_bytes());
    } else {
        let _ = fs::remove_file(path);
    }
}

fn replace_file(src: &Path, dest: &Path) -> Result<(), String> {
    if fs::rename(src, dest).is_ok() {
        return Ok(());
    }
    let _ = fs::remove_file(dest);
    fs::rename(src, dest).map_err(|e| e.to_string())
}

fn hash_file_sha512(path: &Path, max: u64) -> Result<(u64, String), String> {
    let mut f = fs::File::open(path).map_err(|_| "A local channel/cache file is unavailable")?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    if len > max {
        return Err("A local file exceeds its size limit".into());
    }
    let mut context = Context::new(&SHA512);
    let mut buf = [0u8; 65536];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > max {
            return Err("A local file exceeds its size limit".into());
        }
        context.update(&buf[..n]);
    }
    let digest = context
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok((total, digest))
}

enum FetchOutcome {
    Body(Vec<u8>, Option<String>),
    NotModified,
}

enum FetchError {
    Transient(String),
    Fatal(String),
}

pub struct Source {
    location: String,
    cache: PathBuf,
    started: Instant,
}
impl Source {
    pub fn new(location: String, cache: PathBuf) -> Self {
        Self {
            location,
            cache,
            started: Instant::now(),
        }
    }
    fn remaining(&self) -> Result<Duration, String> {
        DEADLINE
            .checked_sub(self.started.elapsed())
            .filter(|d| *d > Duration::from_millis(50))
            .ok_or_else(|| {
                "The pack check took too long. Try again when your connection is ready.".into()
            })
    }
    fn sleep_backoff(&self, attempt: usize) -> Result<(), String> {
        let rem = self.remaining()?;
        let delay = retry_delay(attempt);
        if delay >= rem {
            return Err(
                "The pack check took too long. Try again when your connection is ready.".into(),
            );
        }
        std::thread::sleep(delay);
        self.remaining()?;
        Ok(())
    }
    pub fn channel(&self) -> Result<Channel, String> {
        if !self.location.contains("://") {
            self.remaining()?;
            return Channel::parse(&bounded_file(Path::new(&self.location), MAX_CHANNEL_BYTES)?);
        }
        let etag_path = self.cache.join("channel.etag");
        let body_path = self.cache.join("channel.json");
        let cached_body = bounded_file(&body_path, MAX_CHANNEL_BYTES).ok();
        let cached_etag = if cached_body.is_some() {
            fs::read_to_string(&etag_path)
                .ok()
                .and_then(|s| valid_header_value(&s))
        } else {
            None
        };
        let mut send_etag = cached_etag.as_deref();
        for refetch in 0..2 {
            match self.fetch_conditional(&self.location, MAX_CHANNEL_BYTES, false, send_etag)? {
                FetchOutcome::NotModified => {
                    if let Some(bytes) = &cached_body {
                        if let Ok(channel) = Channel::parse(bytes) {
                            return Ok(channel);
                        }
                    }
                    if refetch == 0 {
                        let _ = fs::remove_file(&etag_path);
                        let _ = fs::remove_file(&body_path);
                        send_etag = None;
                        continue;
                    }
                    return Err("The cached pack channel could not be read.".into());
                }
                FetchOutcome::Body(bytes, etag) => {
                    let channel = Channel::parse(&bytes)?;
                    let _ = store(&body_path, &bytes);
                    if let Some(tag) = etag.as_deref().and_then(valid_header_value) {
                        let _ = store(&etag_path, tag.as_bytes());
                    } else {
                        let _ = fs::remove_file(&etag_path);
                    }
                    return Ok(channel);
                }
            }
        }
        Err("The SMB client channel or download is unavailable. No pack changes were made.".into())
    }
    /// The verified archive on disk, downloaded first when needed.
    pub fn archive_path(&self, r: &PackRef) -> Result<PathBuf, String> {
        self.archive(r)?;
        Ok(self.cache.join(format!("{}.mrpack", r.sha256)))
    }
    pub fn archive(&self, r: &PackRef) -> Result<Pack, String> {
        self.remaining()?;
        let path = self.cache.join(format!("{}.mrpack", r.sha256));
        if let Ok(bytes) = bounded_file(&path, r.size) {
            if let Ok(pack) = channel::read_pack(&bytes, r) {
                return Ok(pack);
            }
        }
        let location = if self.location.contains("://") {
            let base = url::Url::parse(&self.location).map_err(|_| "Invalid pack channel URL")?;
            base.join(&r.url)
                .map_err(|_| "Invalid pack archive URL")?
                .to_string()
        } else {
            let root = Path::new(&self.location)
                .parent()
                .ok_or("Local channel has no parent folder")?
                .canonicalize()
                .map_err(|_| "Local channel folder unavailable")?;
            let p = root
                .join(&r.url)
                .canonicalize()
                .map_err(|_| "The local pack archive is missing")?;
            if !p.starts_with(root) {
                return Err("The pack archive is outside the local channel".into());
            }
            p.to_string_lossy().into_owned()
        };
        if !location.contains("://") {
            let bytes = bounded_file(Path::new(&location), r.size)?;
            let pack = channel::read_pack(&bytes, r)?;
            store(&path, &bytes)?;
            return Ok(pack);
        }
        self.download_resumable_file(&location, &path, r.size, false, |part| {
            let bytes = bounded_file(part, r.size)?;
            channel::read_pack(&bytes, r)
        })
    }
    /// Materialize only the requested paths into streaming pack sources.
    /// Missing downloads run concurrently (up to 6 workers) over a pooled
    /// keep-alive agent with retry and HTTP `Range` resume, streaming straight
    /// to disk without buffering large jars in RAM.
    pub fn materialize_needed(
        &self,
        pack: &Pack,
        needed: &[&str],
    ) -> Result<BTreeMap<String, PackSource>, String> {
        struct DownloadJob {
            path: String,
            sha512: String,
            urls: Vec<String>,
            size: u64,
        }
        let mut jobs: Vec<DownloadJob> = Vec::new();
        let mut queued = HashSet::<String>::new();
        for &path in needed {
            self.remaining()?;
            let entry = pack
                .get(path)
                .ok_or_else(|| format!("Pack entry missing during preparation: {path}"))?;
            if let Content::Download { urls, size } = &entry.content {
                let cached = self.cache.join(&entry.sha512);
                let cache_hit =
                    fs::metadata(&cached).is_ok_and(|m| m.is_file() && m.len() == *size);
                if !cache_hit && queued.insert(entry.sha512.clone()) {
                    jobs.push(DownloadJob {
                        path: path.to_owned(),
                        sha512: entry.sha512.clone(),
                        urls: urls.clone(),
                        size: *size,
                    });
                }
            }
        }
        if !jobs.is_empty() {
            let workers = MAX_PARALLEL_DOWNLOADS.min(jobs.len());
            let job_count = jobs.len();
            let queue: Mutex<VecDeque<(usize, DownloadJob)>> =
                Mutex::new(jobs.into_iter().enumerate().collect());
            let results: Mutex<Vec<Option<Result<(), String>>>> = Mutex::new(Vec::new());
            results.lock().unwrap().resize_with(job_count, || None);
            let failed = AtomicBool::new(false);
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(|| loop {
                        if failed.load(Ordering::Relaxed) || self.remaining().is_err() {
                            return;
                        }
                        let Some((idx, job)) = queue.lock().unwrap().pop_front() else {
                            return;
                        };
                        let outcome =
                            self.download_mod(&job.path, &job.sha512, &job.urls, job.size, &failed);
                        if outcome.is_err() {
                            failed.store(true, Ordering::Relaxed);
                        }
                        results.lock().unwrap()[idx] = Some(outcome);
                    });
                }
            });
            for res in results.into_inner().unwrap().into_iter().flatten() {
                res?;
            }
            self.remaining()?;
        }
        let mut result = BTreeMap::new();
        for &path in needed {
            self.remaining()?;
            let entry = pack
                .get(path)
                .ok_or_else(|| format!("Pack entry missing during preparation: {path}"))?;
            let source = match &entry.content {
                Content::Inline(b) => {
                    if channel::hash512(b) != entry.sha512 {
                        return Err("A staged pack file failed verification".into());
                    }
                    PackSource::Inline(b.clone())
                }
                Content::Download { .. } => PackSource::CachedFile(self.cache.join(&entry.sha512)),
            };
            result.insert(path.to_owned(), source);
        }
        Ok(result)
    }
    /// Remove unreferenced SHA-512 blobs, superseded `.mrpack` archives, and
    /// their stale `.part`/`.part.etag` sidecars from `minecraft-cache`, keeping
    /// only the active pack's blobs and archive.
    pub fn gc(&self, active_pack: &Pack, active_archive: &PackRef) {
        let Ok(dir) = fs::read_dir(&self.cache) else {
            return;
        };
        let keep_blobs: BTreeSet<&str> = active_pack
            .values()
            .filter_map(|e| match &e.content {
                Content::Download { .. } => Some(e.sha512.as_str()),
                Content::Inline(_) => None,
            })
            .collect();
        let keep_archive = format!("{}.mrpack", active_archive.sha256);
        for item in dir.flatten() {
            let Ok(ft) = item.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            let name = item.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let base = name
                .strip_suffix(".part.etag")
                .or_else(|| name.strip_suffix(".part"))
                .unwrap_or(name);
            let stale_blob = channel::hex(base, 128) && !keep_blobs.contains(base);
            let stale_archive = base
                .strip_suffix(".mrpack")
                .is_some_and(|stem| channel::hex(stem, 64))
                && base != keep_archive;
            if stale_blob || stale_archive {
                let _ = fs::remove_file(item.path());
            }
        }
    }
    fn download_mod(
        &self,
        path: &str,
        sha512: &str,
        urls: &[String],
        size: u64,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        let dest = self.cache.join(sha512);
        let mut failure = "No download URL was provided".to_string();
        for url in urls {
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            match self.download_resumable_file(url, &dest, size, true, |part| {
                let (len, digest) = hash_file_sha512(part, size)?;
                if len == size && digest == sha512 {
                    Ok(())
                } else {
                    Err("A mod download did not match its checksum".into())
                }
            }) {
                Ok(()) => return Ok(()),
                Err(e) => failure = e,
            }
        }
        Err(format!("Could not prepare {path}: {failure}"))
    }
    fn download_resumable_file<T, F>(
        &self,
        location: &str,
        dest: &Path,
        max: u64,
        mod_file: bool,
        verify: F,
    ) -> Result<T, String>
    where
        F: Fn(&Path) -> Result<T, String>,
    {
        if !location.contains("://") {
            return Err("Mod downloads require HTTPS".into());
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let part = PathBuf::from(format!("{}.part", dest.display()));
        let etag_path = PathBuf::from(format!("{}.part.etag", dest.display()));
        // Reuse a complete partial file left over from an interrupted final move.
        if let Ok(meta) = fs::metadata(&part) {
            if meta.len() == max {
                if let Ok(val) = verify(&part) {
                    replace_file(&part, dest)?;
                    let _ = fs::remove_file(&etag_path);
                    return Ok(val);
                }
                let _ = fs::remove_file(&part);
                let _ = fs::remove_file(&etag_path);
            } else if meta.len() > max {
                let _ = fs::remove_file(&part);
                let _ = fs::remove_file(&etag_path);
            }
        }
        let mut last_err = String::new();
        let mut retried_416 = false;
        for attempt in 0..MAX_ATTEMPTS {
            self.remaining()?;
            let mut current = location.to_owned();
            let mut offset = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
            if offset > max {
                let _ = fs::remove_file(&part);
                let _ = fs::remove_file(&etag_path);
                offset = 0;
            }
            let validator = if offset > 0 {
                load_validator(&etag_path, location)
            } else {
                None
            };
            let step = (|| -> Result<T, FetchError> {
                for redirects in 0..=5 {
                    validate_url(&current, mod_file).map_err(FetchError::Fatal)?;
                    self.remaining().map_err(FetchError::Fatal)?;
                    let mut req = http_agent()
                        .get(&current)
                        .set("User-Agent", USER_AGENT)
                        .set("Accept-Encoding", "identity");
                    if offset > 0 {
                        req = req.set("Range", &format!("bytes={offset}-"));
                        if let Some(tag) = &validator {
                            req = req.set("If-Range", tag);
                        }
                    }
                    let response = match req.call() {
                        Ok(r) => r,
                        Err(ureq::Error::Status(_, r)) => r,
                        Err(_) => {
                            return Err(FetchError::Transient(
                                "The SMB client channel or download is unavailable. No pack changes were made."
                                    .into(),
                            ));
                        }
                    };
                    let status = response.status();
                    if matches!(status, 301 | 302 | 303 | 307 | 308) {
                        if redirects == 5 {
                            return Err(FetchError::Fatal("Too many download redirects".into()));
                        }
                        let next = response.header("Location").ok_or_else(|| {
                            FetchError::Fatal("Download redirect has no destination".into())
                        })?;
                        current = url::Url::parse(&current)
                            .and_then(|u| u.join(next))
                            .map_err(|_| FetchError::Fatal("Invalid redirect".into()))?
                            .to_string();
                        continue;
                    }
                    if status == 416 && offset > 0 && !retried_416 {
                        retried_416 = true;
                        let _ = fs::remove_file(&part);
                        let _ = fs::remove_file(&etag_path);
                        return Err(FetchError::Transient("Restarting ranged download".into()));
                    }
                    if (500..=599).contains(&status) {
                        return Err(FetchError::Transient(format!(
                            "The client download returned HTTP {status}."
                        )));
                    }
                    let content_length = response
                        .header("Content-Length")
                        .and_then(|s| s.parse::<u64>().ok());
                    let new_validator = response
                        .header("ETag")
                        .or_else(|| response.header("Last-Modified"))
                        .and_then(valid_header_value);
                    let (start, expected_len) = if status == 206 && offset > 0 {
                        let range_hdr = response.header("Content-Range").ok_or_else(|| {
                            let _ = fs::remove_file(&part);
                            let _ = fs::remove_file(&etag_path);
                            FetchError::Transient("Partial download lacked Content-Range".into())
                        })?;
                        let Some((s, _end, total)) = parse_content_range(range_hdr) else {
                            let _ = fs::remove_file(&part);
                            let _ = fs::remove_file(&etag_path);
                            return Err(FetchError::Transient(
                                "Partial download returned invalid Content-Range".into(),
                            ));
                        };
                        if s != offset {
                            let _ = fs::remove_file(&part);
                            let _ = fs::remove_file(&etag_path);
                            return Err(FetchError::Transient(
                                "Partial download offset did not match request".into(),
                            ));
                        }
                        if total.is_some_and(|t| t > max)
                            || content_length.is_some_and(|n| offset.saturating_add(n) > max)
                        {
                            let _ = fs::remove_file(&part);
                            let _ = fs::remove_file(&etag_path);
                            return Err(FetchError::Fatal(
                                "Download exceeds its size limit".into(),
                            ));
                        }
                        let expected = total.or_else(|| content_length.map(|n| offset + n));
                        (offset, expected)
                    } else if status == 200 {
                        if content_length.is_some_and(|n| n > max) {
                            return Err(FetchError::Fatal(
                                "Download exceeds its size limit".into(),
                            ));
                        }
                        (0, content_length)
                    } else {
                        return Err(FetchError::Fatal(format!(
                            "The client download returned HTTP {status}. The public SMB pack feed may not be published yet."
                        )));
                    };
                    if let Some(tag) = &new_validator {
                        save_validator(&etag_path, location, tag);
                    } else if start == 0 {
                        let _ = fs::remove_file(&etag_path);
                    }
                    let mut file = if start > 0 {
                        let mut f = fs::OpenOptions::new()
                            .write(true)
                            .open(&part)
                            .map_err(|e| FetchError::Fatal(e.to_string()))?;
                        f.set_len(start)
                            .map_err(|e| FetchError::Fatal(e.to_string()))?;
                        f.seek(SeekFrom::Start(start))
                            .map_err(|e| FetchError::Fatal(e.to_string()))?;
                        f
                    } else {
                        fs::OpenOptions::new()
                            .write(true)
                            .create(true)
                            .truncate(true)
                            .open(&part)
                            .map_err(|e| FetchError::Fatal(e.to_string()))?
                    };
                    let mut reader = response.into_reader();
                    let mut buffer = [0u8; 65536];
                    let mut written = start;
                    loop {
                        self.remaining().map_err(FetchError::Fatal)?;
                        let n = match reader.read(&mut buffer) {
                            Ok(n) => n,
                            Err(_) => {
                                let _ = file.flush();
                                return Err(FetchError::Transient("Download interrupted".into()));
                            }
                        };
                        if n == 0 {
                            break;
                        }
                        if written + n as u64 > max {
                            drop(file);
                            let _ = fs::remove_file(&part);
                            let _ = fs::remove_file(&etag_path);
                            return Err(FetchError::Fatal(
                                "Download exceeds its size limit".into(),
                            ));
                        }
                        file.write_all(&buffer[..n])
                            .map_err(|e| FetchError::Fatal(e.to_string()))?;
                        written += n as u64;
                    }
                    if let Some(expected) = expected_len {
                        if written < expected {
                            let _ = file.flush();
                            return Err(FetchError::Transient("Download interrupted".into()));
                        }
                    }
                    file.sync_all()
                        .map_err(|e| FetchError::Fatal(e.to_string()))?;
                    drop(file);
                    match verify(&part) {
                        Ok(val) => {
                            replace_file(&part, dest).map_err(FetchError::Fatal)?;
                            let _ = fs::remove_file(&etag_path);
                            return Ok(val);
                        }
                        Err(e) => {
                            let _ = fs::remove_file(&part);
                            let _ = fs::remove_file(&etag_path);
                            return Err(FetchError::Fatal(e));
                        }
                    }
                }
                Err(FetchError::Fatal("Download redirects exhausted".into()))
            })();
            match step {
                Ok(val) => return Ok(val),
                Err(FetchError::Fatal(e)) => return Err(e),
                Err(FetchError::Transient(e)) => {
                    last_err = e;
                    if attempt + 1 < MAX_ATTEMPTS {
                        self.sleep_backoff(attempt)?;
                    }
                }
            }
        }
        Err(last_err)
    }
    #[cfg(test)]
    fn fetch_to_cache(
        &self,
        location: &str,
        dest: &Path,
        expected_size: u64,
        expected_sha512: &str,
        mod_file: bool,
    ) -> Result<(), String> {
        self.download_resumable_file(location, dest, expected_size, mod_file, |part| {
            let (len, digest) = hash_file_sha512(part, expected_size)?;
            if len == expected_size && digest == expected_sha512 {
                Ok(())
            } else {
                Err("A mod download did not match its checksum".into())
            }
        })
    }
    #[cfg(test)]
    fn fetch(&self, location: &str, max: u64, mod_file: bool) -> Result<Vec<u8>, String> {
        if !location.contains("://") {
            if mod_file {
                return Err("Mod downloads require HTTPS".into());
            }
            self.remaining()?;
            return bounded_file(Path::new(location), max);
        }
        match self.fetch_conditional(location, max, mod_file, None)? {
            FetchOutcome::Body(bytes, _) => Ok(bytes),
            FetchOutcome::NotModified => Err("Unexpected HTTP 304 response".into()),
        }
    }
    fn fetch_conditional(
        &self,
        location: &str,
        max: u64,
        mod_file: bool,
        if_none_match: Option<&str>,
    ) -> Result<FetchOutcome, String> {
        let mut last_err = String::new();
        for attempt in 0..MAX_ATTEMPTS {
            self.remaining()?;
            let mut current = location.to_owned();
            let step = (|| -> Result<FetchOutcome, FetchError> {
                for redirects in 0..=5 {
                    validate_url(&current, mod_file).map_err(FetchError::Fatal)?;
                    self.remaining().map_err(FetchError::Fatal)?;
                    let mut req = http_agent().get(&current).set("User-Agent", USER_AGENT);
                    if let Some(etag) = if_none_match {
                        req = req.set("If-None-Match", etag);
                    }
                    let response = match req.call() {
                        Ok(r) => r,
                        Err(ureq::Error::Status(_, r)) => r,
                        Err(_) => {
                            return Err(FetchError::Transient(
                                "The SMB client channel or download is unavailable. No pack changes were made."
                                    .into(),
                            ));
                        }
                    };
                    let status = response.status();
                    if matches!(status, 301 | 302 | 303 | 307 | 308) {
                        if redirects == 5 {
                            return Err(FetchError::Fatal("Too many download redirects".into()));
                        }
                        let next = response.header("Location").ok_or_else(|| {
                            FetchError::Fatal("Download redirect has no destination".into())
                        })?;
                        current = url::Url::parse(&current)
                            .and_then(|u| u.join(next))
                            .map_err(|_| FetchError::Fatal("Invalid redirect".into()))?
                            .to_string();
                        continue;
                    }
                    if status == 304 && if_none_match.is_some() {
                        return Ok(FetchOutcome::NotModified);
                    }
                    if (500..=599).contains(&status) {
                        return Err(FetchError::Transient(format!(
                            "The client download returned HTTP {status}."
                        )));
                    }
                    if status != 200 {
                        return Err(FetchError::Fatal(format!(
                            "The client download returned HTTP {status}. The public SMB pack feed may not be published yet."
                        )));
                    }
                    if response
                        .header("Content-Length")
                        .and_then(|s| s.parse::<u64>().ok())
                        .is_some_and(|n| n > max)
                    {
                        return Err(FetchError::Fatal("Download exceeds its size limit".into()));
                    }
                    let cap = response
                        .header("Content-Length")
                        .and_then(|s| s.parse::<u64>().ok())
                        .filter(|&n| n <= max)
                        .map(|n| n.min(16 * 1024 * 1024) as usize)
                        .unwrap_or(0);
                    let etag = response.header("ETag").and_then(valid_header_value);
                    let mut reader = response.into_reader();
                    let mut data = Vec::with_capacity(cap);
                    let mut buffer = [0u8; 65536];
                    loop {
                        self.remaining().map_err(FetchError::Fatal)?;
                        let n = reader
                            .read(&mut buffer)
                            .map_err(|_| FetchError::Transient("Download interrupted".into()))?;
                        if n == 0 {
                            break;
                        }
                        if data.len() as u64 + n as u64 > max {
                            return Err(FetchError::Fatal(
                                "Download exceeds its size limit".into(),
                            ));
                        }
                        data.extend_from_slice(&buffer[..n]);
                    }
                    return Ok(FetchOutcome::Body(data, etag));
                }
                Err(FetchError::Fatal("Download redirects exhausted".into()))
            })();
            match step {
                Ok(out) => return Ok(out),
                Err(FetchError::Fatal(e)) => return Err(e),
                Err(FetchError::Transient(e)) => {
                    last_err = e;
                    if attempt + 1 < MAX_ATTEMPTS {
                        self.sleep_backoff(attempt)?;
                    }
                }
            }
        }
        Err(last_err)
    }
}
fn validate_url(location: &str, mod_file: bool) -> Result<(), String> {
    #[cfg(test)]
    if url::Url::parse(location)
        .is_ok_and(|u| u.scheme() == "http" && u.host_str() == Some("127.0.0.1"))
    {
        return Ok(());
    }
    if mod_file {
        channel::mod_url(location)?;
    }
    let u = url::Url::parse(location).map_err(|_| "Invalid URL")?;
    if u.scheme() != "https"
        || u.port_or_known_default() != Some(443)
        || u.fragment().is_some()
        || !u.username().is_empty()
        || u.password().is_some()
    {
        return Err("Unsupported download URL".into());
    }
    // The feed and its packs only come from the SMB site's /minecraft/ folder.
    let feed = u.host_str() == Some(FEED_HOST) && u.path().starts_with(FEED_PATH);
    if !(mod_file || feed) {
        return Err("Pack metadata must come from the SMB pack feed".into());
    }
    Ok(())
}
fn bounded_file(path: &Path, max: u64) -> Result<Vec<u8>, String> {
    let mut f = fs::File::open(path).map_err(|_| "A local channel/cache file is unavailable")?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    if len > max {
        return Err("A local file exceeds its size limit".into());
    }
    let mut b = Vec::with_capacity(len as usize);
    Read::by_ref(&mut f)
        .take(max + 1)
        .read_to_end(&mut b)
        .map_err(|e| e.to_string())?;
    if b.len() as u64 > max {
        return Err("A local file exceeds its size limit".into());
    }
    Ok(b)
}
fn store(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or("Cache folder missing")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let temp = path.with_extension(format!(
        "{}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|e| e.to_string())?;
    let result = (|| {
        f.write_all(bytes).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        drop(f);
        fs::rename(&temp, path).map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}
#[cfg(test)]
mod tests {
    use super::*;
    fn server(response: &str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let response = response.to_owned();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request);
            stream.write_all(response.as_bytes()).unwrap();
        });
        format!("http://{address}/file")
    }
    #[test]
    fn local_http_reads_are_bounded_and_redirects_revalidated() {
        let source = Source::new("unused".into(), std::env::temp_dir());
        let url = server("HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc");
        assert_eq!(source.fetch(&url, 3, false).unwrap(), b"abc");
        let url = server("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nabcdef");
        assert!(source.fetch(&url, 3, false).is_err());
        let url=server("HTTP/1.1 302 Found\r\nLocation: http://example.com/evil\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        assert!(source.fetch(&url, 1024, false).is_err());
    }
    #[test]
    fn rejects_untrusted_metadata_and_downgrade_redirects() {
        assert!(validate_url("https://sexymaarbescheiden.nl/minecraft/stable.json", false).is_ok());
        assert!(validate_url(
            "https://sexymaarbescheiden.nl/minecraft/packs/smb-0.13.0.mrpack",
            false
        )
        .is_ok());
        assert!(validate_url("http://sexymaarbescheiden.nl/minecraft/stable.json", false).is_err());
        assert!(validate_url("https://sexymaarbescheiden.nl/data/index.json", false).is_err());
        assert!(validate_url(
            "https://sexymaarbescheiden.nl:8443/minecraft/stable.json",
            false
        )
        .is_err());
        assert!(validate_url("https://evil.test/minecraft/stable.json", false).is_err());
        assert!(validate_url("https://cdn.modrinth.com/data/stable.json", false).is_err());
        assert!(validate_url("https://sexymaarbescheiden.nl/minecraft/a.jar", true).is_err());
        assert!(validate_url("https://cdn.modrinth.com/data/a.jar", true).is_ok());
        assert!(validate_url("https://cdn.modrinth.com:444/data/a.jar", true).is_err());
        assert!(validate_url("https://evil.test/mod.jar", true).is_err());
    }
    #[test]
    fn channel_uses_etag_and_304_not_modified() {
        use std::sync::{atomic::AtomicUsize, Arc};
        let body = serde_json::json!({
            "schema": 1,
            "pack": {
                "version": "1.2.3",
                "min_version": "1.0.0",
                "url": "packs/smb-1.2.3.mrpack",
                "sha256": "a".repeat(64),
                "size": 100,
                "minecraft": "1.21.4",
                "loader": "fabric",
                "loader_version": "0.16.10"
            }
        })
        .to_string();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let saw_if_none_match = Arc::new(AtomicBool::new(false));
        let saw_srv = saw_if_none_match.clone();
        let body_srv = body.clone();
        let srv = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut req = [0u8; 4096];
                let n = stream.read(&mut req).unwrap_or(0);
                let text = String::from_utf8_lossy(&req[..n]).to_ascii_lowercase();
                let hit = hits_srv.fetch_add(1, Ordering::SeqCst);
                if hit == 0 {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body_srv.len(),
                        body_srv
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    if text.contains("if-none-match: \"v1\"") {
                        saw_srv.store(true, Ordering::SeqCst);
                    }
                    stream
                        .write_all(
                            b"HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                        )
                        .unwrap();
                }
            }
        });
        let cache = std::env::temp_dir().join(format!("smb-etag-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&cache);
        let source = Source::new(format!("http://{address}/stable.json"), cache.clone());
        let first = source.channel().unwrap();
        assert_eq!(first.pack.version, "1.2.3");
        assert_eq!(
            fs::read_to_string(cache.join("channel.etag")).unwrap(),
            "\"v1\""
        );
        assert!(cache.join("channel.json").is_file());
        let second = source.channel().unwrap();
        assert_eq!(second.pack.version, "1.2.3");
        srv.join().unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert!(saw_if_none_match.load(Ordering::SeqCst));
        let _ = fs::remove_dir_all(cache);
    }
    #[test]
    fn resumes_partial_download_with_range_and_verifies_sha512() {
        use std::sync::Arc;
        let payload: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let split = payload.len() * 40 / 100;
        let sha = channel::hash512(&payload);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let saw_range = Arc::new(AtomicBool::new(false));
        let saw_if_range = Arc::new(AtomicBool::new(false));
        let sr = saw_range.clone();
        let sir = saw_if_range.clone();
        let p = payload.clone();
        let srv = std::thread::spawn(move || {
            let (mut s1, _) = listener.accept().unwrap();
            let mut req = [0u8; 4096];
            let _ = s1.read(&mut req);
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"mod-v1\"\r\nConnection: close\r\n\r\n",
                p.len()
            );
            s1.write_all(hdr.as_bytes()).unwrap();
            s1.write_all(&p[..split]).unwrap();
            s1.flush().unwrap();
            drop(s1);
            let (mut s2, _) = listener.accept().unwrap();
            let n = s2.read(&mut req).unwrap_or(0);
            let text = String::from_utf8_lossy(&req[..n]).to_ascii_lowercase();
            if text.contains(&format!("range: bytes={split}-")) {
                sr.store(true, Ordering::SeqCst);
            }
            if text.contains("if-range: \"mod-v1\"") {
                sir.store(true, Ordering::SeqCst);
            }
            let rest = &p[split..];
            let hdr = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nETag: \"mod-v1\"\r\nConnection: close\r\n\r\n",
                split,
                p.len() - 1,
                p.len(),
                rest.len()
            );
            s2.write_all(hdr.as_bytes()).unwrap();
            s2.write_all(rest).unwrap();
            s2.flush().unwrap();
        });
        let cache = std::env::temp_dir().join(format!("smb-resume-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&cache);
        let source = Source::new("unused".into(), cache.clone());
        let dest = cache.join(&sha);
        let url = format!("http://{address}/mod.jar");
        source
            .fetch_to_cache(&url, &dest, payload.len() as u64, &sha, true)
            .unwrap();
        srv.join().unwrap();
        assert!(saw_range.load(Ordering::SeqCst));
        assert!(saw_if_range.load(Ordering::SeqCst));
        assert_eq!(fs::read(&dest).unwrap(), payload);
        assert!(!cache.join(format!("{sha}.part")).exists());
        assert!(!cache.join(format!("{sha}.part.etag")).exists());
        let _ = fs::remove_dir_all(cache);
    }
    #[test]
    fn retries_transient_503_then_succeeds() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            let (mut s1, _) = listener.accept().unwrap();
            let mut req = [0u8; 4096];
            let _ = s1.read(&mut req);
            s1.write_all(
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
            let (mut s2, _) = listener.accept().unwrap();
            let _ = s2.read(&mut req);
            s2.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .unwrap();
        });
        let source = Source::new("unused".into(), std::env::temp_dir());
        let data = source
            .fetch(&format!("http://{address}/file"), 1024, false)
            .unwrap();
        srv.join().unwrap();
        assert_eq!(data, b"ok");
    }
    #[test]
    fn materialize_downloads_in_parallel_preserving_order() {
        use super::super::channel::Entry;
        use std::sync::{atomic::AtomicUsize, Arc};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut pack = Pack::new();
        let mut payloads = std::collections::HashMap::new();
        let mut needed_owned = Vec::new();
        for i in 0..12u8 {
            let body = vec![i + 1; 4096];
            let sha = channel::hash512(&body);
            let name = format!("mods/m{i:02}.jar");
            payloads.insert(format!("/{i}.jar"), body);
            needed_owned.push(name.clone());
            pack.insert(
                name,
                Entry {
                    sha512: sha,
                    optional: false,
                    mutable: false,
                    content: Content::Download {
                        urls: vec![format!("http://{address}/{i}.jar")],
                        size: 4096,
                    },
                },
            );
        }
        let needed: Vec<&str> = needed_owned.iter().map(String::as_str).collect();
        let payloads = Arc::new(payloads);
        let active_srv = active.clone();
        let peak_srv = peak.clone();
        let srv = std::thread::spawn(move || {
            let mut handles = Vec::new();
            for _ in 0..12 {
                let (mut s, _) = listener.accept().unwrap();
                let a = active_srv.clone();
                let pk = peak_srv.clone();
                let p = payloads.clone();
                handles.push(std::thread::spawn(move || {
                    let cur = a.fetch_add(1, Ordering::SeqCst) + 1;
                    pk.fetch_max(cur, Ordering::SeqCst);
                    let mut req = [0u8; 4096];
                    let n = s.read(&mut req).unwrap_or(0);
                    let first_line = String::from_utf8_lossy(&req[..n])
                        .lines()
                        .next()
                        .unwrap_or("")
                        .to_owned();
                    let path = first_line.split_whitespace().nth(1).unwrap_or("");
                    std::thread::sleep(Duration::from_millis(80));
                    let body = &p[path];
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    s.write_all(hdr.as_bytes()).unwrap();
                    s.write_all(body).unwrap();
                    a.fetch_sub(1, Ordering::SeqCst);
                }));
            }
            for h in handles {
                h.join().unwrap();
            }
        });
        let cache = std::env::temp_dir().join(format!("smb-par-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&cache);
        let source = Source::new("unused".into(), cache.clone());
        let files = source.materialize_needed(&pack, &needed).unwrap();
        srv.join().unwrap();
        assert_eq!(files.len(), 12);
        assert!(
            peak.load(Ordering::SeqCst) >= 2,
            "expected parallel downloads"
        );
        assert!(peak.load(Ordering::SeqCst) <= MAX_PARALLEL_DOWNLOADS);
        for (i, (path, src)) in files.iter().enumerate() {
            assert_eq!(path, &format!("mods/m{i:02}.jar"));
            match src {
                PackSource::CachedFile(p) => assert_eq!(fs::read(p).unwrap()[0], (i as u8) + 1),
                PackSource::Inline(_) => panic!("expected CachedFile"),
            }
        }
        let _ = fs::remove_dir_all(cache);
    }
    #[test]
    fn streams_mod_download_directly_to_cache_and_rejects_bad_hash() {
        let cache = std::env::temp_dir().join(format!(
            "smb-stream-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = Source::new("unused".into(), cache.clone());
        let body = b"streaming-mod-bytes";
        let sha = channel::hash512(body);
        let url = server(&format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            std::str::from_utf8(body).unwrap()
        ));
        let dest = cache.join(&sha);
        source
            .fetch_to_cache(&url, &dest, body.len() as u64, &sha, true)
            .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), body);
        let bad_url =
            server("HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nevil");
        let bad_sha = "f".repeat(128);
        assert!(source
            .fetch_to_cache(&bad_url, &cache.join(&bad_sha), 4, &bad_sha, true)
            .is_err());
        assert!(!cache.join(&bad_sha).exists());
        let leftovers: Vec<_> = fs::read_dir(&cache)
            .unwrap()
            .flatten()
            .filter(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.ends_with(".tmp") || name.ends_with(".part") || name.ends_with(".part.etag")
            })
            .collect();
        assert!(leftovers.is_empty());
        let _ = fs::remove_dir_all(&cache);
    }
    #[test]
    fn cache_gc_prunes_only_unreferenced_blobs_and_superseded_archives() {
        let cache = std::env::temp_dir().join(format!(
            "smb-gc-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(cache.join("install")).unwrap();
        let active_blob = "a".repeat(128);
        let orphan_blob = "b".repeat(128);
        let inline_sha = "c".repeat(128);
        let active_mrpack = format!("{}.mrpack", "1".repeat(64));
        let old_mrpack = format!("{}.mrpack", "2".repeat(64));
        fs::write(cache.join(&active_blob), b"keep").unwrap();
        fs::write(cache.join(&orphan_blob), b"drop").unwrap();
        fs::write(cache.join(format!("{orphan_blob}.part")), b"drop-part").unwrap();
        fs::write(cache.join(format!("{orphan_blob}.part.etag")), b"drop-etag").unwrap();
        fs::write(cache.join(&inline_sha), b"drop-inline").unwrap();
        fs::write(cache.join(&active_mrpack), b"keep-pack").unwrap();
        fs::write(cache.join(&old_mrpack), b"drop-pack").unwrap();
        fs::write(cache.join("install/SMB 0.18.2.mrpack"), b"keep-install").unwrap();
        fs::write(cache.join("notes.txt"), b"keep-other").unwrap();
        let mut pack = Pack::new();
        pack.insert(
            "mods/a.jar".into(),
            channel::Entry {
                sha512: active_blob.clone(),
                optional: false,
                mutable: false,
                content: Content::Download {
                    urls: vec!["https://cdn.modrinth.com/a.jar".into()],
                    size: 4,
                },
            },
        );
        pack.insert(
            "config/c.json".into(),
            channel::Entry {
                sha512: inline_sha.clone(),
                optional: false,
                mutable: true,
                content: Content::Inline(b"x".to_vec()),
            },
        );
        let active_ref = PackRef {
            version: "0.18.2".into(),
            min_version: "0.18.1".into(),
            url: "packs/smb-0.18.2.mrpack".into(),
            sha256: "1".repeat(64),
            size: 9,
            minecraft: "26.3".into(),
            loader: "fabric".into(),
            loader_version: "0.20.1".into(),
        };
        let source = Source::new("unused".into(), cache.clone());
        source.gc(&pack, &active_ref);
        assert!(cache.join(&active_blob).exists());
        assert!(cache.join(&active_mrpack).exists());
        assert!(cache.join("install/SMB 0.18.2.mrpack").exists());
        assert!(cache.join("notes.txt").exists());
        assert!(!cache.join(&orphan_blob).exists());
        assert!(!cache.join(format!("{orphan_blob}.part")).exists());
        assert!(!cache.join(format!("{orphan_blob}.part.etag")).exists());
        assert!(!cache.join(&inline_sha).exists());
        assert!(!cache.join(&old_mrpack).exists());
        let _ = fs::remove_dir_all(&cache);
    }
    /// Talks to the public feed: `cargo test live_feed -- --ignored`.
    #[test]
    #[ignore]
    fn live_feed_and_every_pack_verify() {
        let cache = std::env::temp_dir().join(format!("smb-live-feed-{}", std::process::id()));
        let source = Source::new(
            "https://sexymaarbescheiden.nl/minecraft/stable.json".into(),
            cache.clone(),
        );
        let channel = source.channel().unwrap();
        for r in std::iter::once(&channel.pack).chain(channel.history.iter()) {
            let pack = source.archive(r).unwrap();
            assert!(!pack.is_empty(), "{} has no files", r.version);
        }
        let _ = fs::remove_dir_all(cache);
    }
}
