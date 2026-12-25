//! Bounded, hash-verified transport. No credentials, private APIs, or implicit redirects.
use super::{
    channel::{self, Channel, Content, Pack, PackRef},
    pack::PackSource,
};
use ring::digest::{Context, SHA512};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
const DEADLINE: Duration = Duration::from_secs(10 * 60);
const FEED_HOST: &str = "sexymaarbescheiden.nl";
const FEED_PATH: &str = "/minecraft/";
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
    pub fn channel(&self) -> Result<Channel, String> {
        Channel::parse(&self.fetch(&self.location, 1024 * 1024, false)?)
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
        let bytes = self.fetch(&location, r.size, false)?;
        let pack = channel::read_pack(&bytes, r)?;
        store(&path, &bytes)?;
        Ok(pack)
    }
    /// Materialize only the requested paths into streaming pack sources.
    /// Downloads stream directly to a `.tmp` file in `minecraft-cache` while
    /// computing SHA-512 incrementally, never buffering large jars in RAM.
    pub fn materialize_needed(
        &self,
        pack: &Pack,
        needed: &[&str],
    ) -> Result<BTreeMap<String, PackSource>, String> {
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
                Content::Download { urls, size } => {
                    let cached = self.cache.join(&entry.sha512);
                    let cache_hit =
                        fs::metadata(&cached).is_ok_and(|m| m.is_file() && m.len() == *size);
                    if !cache_hit {
                        let mut downloaded = false;
                        let mut failure = String::new();
                        for url in urls {
                            match self.fetch_to_cache(url, &cached, *size, &entry.sha512, true) {
                                Ok(()) => {
                                    downloaded = true;
                                    break;
                                }
                                Err(e) => failure = e,
                            }
                        }
                        if !downloaded {
                            return Err(format!("Could not prepare {path}: {failure}"));
                        }
                    }
                    PackSource::CachedFile(cached)
                }
            };
            result.insert(path.to_owned(), source);
        }
        Ok(result)
    }
    /// Remove unreferenced SHA-512 blobs and superseded `.mrpack` archives from
    /// `minecraft-cache`, keeping only the active pack's blobs and archive.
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
            let stale_blob = channel::hex(name, 128) && !keep_blobs.contains(name);
            let stale_archive = name
                .strip_suffix(".mrpack")
                .is_some_and(|stem| channel::hex(stem, 64))
                && name != keep_archive;
            if stale_blob || stale_archive {
                let _ = fs::remove_file(item.path());
            }
        }
    }
    fn open_http(
        &self,
        location: &str,
        max: u64,
        mod_file: bool,
    ) -> Result<ureq::Response, String> {
        let mut current = location.to_owned();
        for redirects in 0..=5 {
            validate_url(&current, mod_file)?;
            let timeout = self.remaining()?.min(Duration::from_secs(35));
            let agent = ureq::AgentBuilder::new()
                .timeout_connect(timeout.min(Duration::from_secs(8)))
                .timeout(timeout)
                .redirects(0)
                .build();
            let response = match agent
                .get(&current)
                .set(
                    "User-Agent",
                    "SMB-Companion/0.3 minecraft (github.com/jmpijll/smb-companion)",
                )
                .call()
            {
                Ok(r) => r,
                Err(ureq::Error::Status(_, r)) => r,
                Err(_) => return Err(
                    "The SMB client channel or download is unavailable. No pack changes were made."
                        .into(),
                ),
            };
            if matches!(response.status(), 301 | 302 | 303 | 307 | 308) {
                if redirects == 5 {
                    return Err("Too many download redirects".into());
                }
                let next = response
                    .header("Location")
                    .ok_or("Download redirect has no destination")?;
                current = url::Url::parse(&current)
                    .and_then(|u| u.join(next))
                    .map_err(|_| "Invalid redirect")?
                    .to_string();
                continue;
            }
            if response.status() != 200 {
                return Err(format!("The client download returned HTTP {}. The public SMB pack feed may not be published yet.",response.status()));
            }
            if response
                .header("Content-Length")
                .and_then(|s| s.parse::<u64>().ok())
                .is_some_and(|n| n > max)
            {
                return Err("Download exceeds its size limit".into());
            }
            return Ok(response);
        }
        Err("Download redirects exhausted".into())
    }
    fn fetch(&self, location: &str, max: u64, mod_file: bool) -> Result<Vec<u8>, String> {
        if !location.contains("://") {
            if mod_file {
                return Err("Mod downloads require HTTPS".into());
            }
            self.remaining()?;
            return bounded_file(Path::new(location), max);
        }
        let response = self.open_http(location, max, mod_file)?;
        let cap = response
            .header("Content-Length")
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&n| n <= max)
            .map(|n| n.min(16 * 1024 * 1024) as usize)
            .unwrap_or(0);
        let mut reader = response.into_reader();
        let mut data = Vec::with_capacity(cap);
        let mut buffer = [0u8; 65536];
        loop {
            self.remaining()?;
            let n = reader
                .read(&mut buffer)
                .map_err(|_| "Download interrupted")?;
            if n == 0 {
                break;
            }
            if data.len() as u64 + n as u64 > max {
                return Err("Download exceeds its size limit".into());
            }
            data.extend_from_slice(&buffer[..n]);
        }
        Ok(data)
    }
    fn fetch_to_cache(
        &self,
        location: &str,
        dest: &Path,
        expected_size: u64,
        expected_sha512: &str,
        mod_file: bool,
    ) -> Result<(), String> {
        if !location.contains("://") {
            return Err("Mod downloads require HTTPS".into());
        }
        let response = self.open_http(location, expected_size, mod_file)?;
        let parent = dest.parent().ok_or("Cache folder missing")?;
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let temp = dest.with_extension(format!(
            "{}-{}.tmp",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let mut reader = response.into_reader();
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| e.to_string())?;
        let result = (|| {
            let mut context = Context::new(&SHA512);
            let mut buffer = [0u8; 65536];
            let mut total = 0u64;
            loop {
                self.remaining()?;
                let n = reader
                    .read(&mut buffer)
                    .map_err(|_| "Download interrupted")?;
                if n == 0 {
                    break;
                }
                total += n as u64;
                if total > expected_size {
                    return Err("Download exceeds its size limit".into());
                }
                context.update(&buffer[..n]);
                file.write_all(&buffer[..n]).map_err(|e| e.to_string())?;
            }
            let digest: String = context
                .finish()
                .as_ref()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            if total != expected_size || digest != expected_sha512 {
                return Err("A mod download did not match its checksum".into());
            }
            file.sync_all().map_err(|e| e.to_string())?;
            drop(file);
            fs::rename(&temp, dest).map_err(|e| e.to_string())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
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
    use std::io::Write;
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
        use std::io::{Read, Write};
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
        let remaining_tmps: Vec<_> = fs::read_dir(&cache)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(remaining_tmps.is_empty());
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
