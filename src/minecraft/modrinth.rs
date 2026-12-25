//! Narrow read-only adapter for Modrinth App's profile database (0.23 schema).
//! No version pin: Modrinth updates itself, so the schema query is the check.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct Instance {
    pub id: String,
    pub name: String,
    pub directory: PathBuf,
    pub imported_version: String,
    pub minecraft: String,
    pub loader: String,
    pub loader_version: String,
    pub pre_launch: String,
    pub global_pre_launch: bool,
    pub sync_resources: bool,
    pub sync_options: bool,
    pub sync_servers: bool,
    /// Modrinth finished installing the pack files (its own install stage).
    pub ready: bool,
}
#[derive(Clone, Debug)]
pub struct Discovery {
    pub executable: PathBuf,
    pub instances: Vec<Instance>,
}
type FileStamp = Option<(u64, Option<std::time::SystemTime>, Vec<u8>)>;
type InstanceCacheKey = (PathBuf, PathBuf, FileStamp, FileStamp);
static INSTANCE_CACHE: std::sync::Mutex<Option<(InstanceCacheKey, Vec<Instance>)>> =
    std::sync::Mutex::new(None);

fn wal_path(db: &Path) -> PathBuf {
    let mut wal = db.as_os_str().to_owned();
    wal.push("-wal");
    PathBuf::from(wal)
}

fn header_token(path: &Path, offset: u64, len: usize) -> Vec<u8> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return Vec::new();
    };
    if f.seek(SeekFrom::Start(offset)).is_err() {
        return Vec::new();
    }
    let mut buf = vec![0u8; len];
    match f.read_exact(&mut buf) {
        Ok(()) => buf,
        Err(_) => Vec::new(),
    }
}

fn db_and_wal_stamps(db: &Path) -> (FileStamp, FileStamp) {
    let wal = wal_path(db);
    let wal_stamp = std::fs::metadata(&wal).ok().map(|m| {
        let mtime = m.modified().ok();
        let token = header_token(&wal, 0, 24);
        (m.len(), mtime, token)
    });
    let db_stamp = std::fs::metadata(db).ok().map(|m| {
        let mtime = m.modified().ok();
        // When no WAL is present (rollback journal mode), include SQLite's
        // 4-byte file change counter (offset 24) so rapid in-place updates
        // within the same NTFS timestamp tick never serve stale instances.
        let token = if wal_stamp.is_none() {
            header_token(db, 24, 4)
        } else {
            Vec::new()
        };
        (m.len(), mtime, token)
    });
    (db_stamp, wal_stamp)
}

pub fn read_instances(db: &Path, base: &Path) -> Result<Vec<Instance>, String> {
    use rusqlite::{Connection, OpenFlags};
    let (db_stamp, wal_stamp) = db_and_wal_stamps(db);
    let cacheable = db_stamp.as_ref().is_some_and(|(_, mt, _)| mt.is_some())
        && wal_stamp.as_ref().is_none_or(|(_, mt, _)| mt.is_some());
    let key = (db.to_owned(), base.to_owned(), db_stamp, wal_stamp);
    if cacheable {
        if let Ok(guard) = INSTANCE_CACHE.lock() {
            if let Some((cached_key, cached)) = guard.as_ref() {
                if cached_key == &key {
                    return Ok(cached.clone());
                }
            }
        }
    }
    let read = || -> rusqlite::Result<Vec<Instance>> {
        let c = Connection::open_with_flags(
            db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        c.busy_timeout(std::time::Duration::from_secs(3))?;
        let mut q = c.prepare(
            "SELECT
                i.id,
                i.path,
                i.name,
                l.imported_version_number,
                s.game_version,
                s.loader,
                s.loader_version,
                coalesce(json_extract(o.overrides, '$.hooks.pre_launch'), ''),
                coalesce(i.install_stage, ''),
                coalesce((SELECT hook_pre_launch FROM settings LIMIT 1), ''),
                (SELECT custom_dir FROM settings LIMIT 1),
                coalesce(sf_rp.globally_enabled AND coalesce(sp_rp.enabled, sf_rp.new_instance_default), 0),
                coalesce(sf_go.globally_enabled AND coalesce(sp_go.enabled, sf_go.new_instance_default), 0),
                coalesce(sf_ms.globally_enabled AND coalesce(sp_ms.enabled, sf_ms.new_instance_default), 0)
            FROM instances i
            JOIN instance_content_sets s ON s.id = i.applied_content_set_id
            JOIN instance_links l ON l.instance_id = i.id
            LEFT JOIN instance_launch_overrides o ON o.instance_id = i.id
            LEFT JOIN sync_feature_settings sf_rp ON sf_rp.feature = 'resource_packs'
            LEFT JOIN instance_sync_preferences sp_rp ON sp_rp.instance_id = i.id AND sp_rp.feature = 'resource_packs'
            LEFT JOIN sync_feature_settings sf_go ON sf_go.feature = 'game_options'
            LEFT JOIN instance_sync_preferences sp_go ON sp_go.instance_id = i.id AND sp_go.feature = 'game_options'
            LEFT JOIN sync_feature_settings sf_ms ON sf_ms.feature = 'multiplayer_servers'
            LEFT JOIN instance_sync_preferences sp_ms ON sp_ms.instance_id = i.id AND sp_ms.feature = 'multiplayer_servers'
            WHERE l.link_kind = 'imported_modpack' AND l.imported_name = 'SMB'",
        )?;
        let rows = q.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, String>(9)?,
                r.get::<_, Option<String>>(10)?,
                r.get::<_, bool>(11)?,
                r.get::<_, bool>(12)?,
                r.get::<_, bool>(13)?,
            ))
        })?;
        let mut root: Option<PathBuf> = None;
        let mut result = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for row in rows {
            let (
                id,
                path,
                name,
                imported_version,
                minecraft,
                loader,
                loader_version,
                hook,
                stage,
                global,
                custom,
                sync_resources,
                sync_options,
                sync_servers,
            ) = row?;
            let root = match &root {
                Some(r) => r,
                None => {
                    let raw_root = custom
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| base.to_owned())
                        .join("profiles");
                    let canonical = std::fs::canonicalize(raw_root)
                        .map_err(|_| rusqlite::Error::InvalidPath(base.into()))?;
                    root.insert(canonical)
                }
            };
            // Native paths are a single relative folder name. Never follow a profile junction.
            if path.is_empty() || path.contains(['/', '\\', ':']) || path == "." || path == ".." {
                return Err(rusqlite::Error::InvalidPath(path.into()));
            }
            let raw = root.join(&path);
            let metadata = std::fs::symlink_metadata(&raw)
                .map_err(|_| rusqlite::Error::InvalidPath(raw.clone()))?;
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return Err(rusqlite::Error::InvalidPath(raw));
            }
            let directory = std::fs::canonicalize(&raw)
                .map_err(|_| rusqlite::Error::InvalidPath(raw.clone()))?;
            if directory.parent() != Some(root.as_path())
                || !directory.is_dir()
                || !seen.insert(directory.clone())
            {
                return Err(rusqlite::Error::InvalidPath(raw));
            }
            let global_pre_launch = hook.is_empty() && !global.is_empty();
            result.push(Instance {
                id,
                name,
                directory,
                imported_version,
                minecraft,
                loader,
                loader_version,
                pre_launch: if hook.is_empty() { global } else { hook },
                global_pre_launch,
                sync_resources,
                sync_options,
                sync_servers,
                // Pack files are in place; Minecraft itself may still follow.
                ready: matches!(stage.as_str(), "installed" | "pack_installed"),
            });
        }
        Ok(result)
    };
    let result =
        read().map_err(|e| format!("Could not read the supported Modrinth profile schema: {e}"))?;
    if cacheable {
        if let Ok(mut guard) = INSTANCE_CACHE.lock() {
            *guard = Some((key, result.clone()));
        }
    }
    Ok(result)
}
pub fn launch_url(id: &str) -> Result<String, String> {
    if !id.starts_with("local:")
        || id.len() > 200
        || id.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("Invalid native instance ID".into());
    }
    Ok(format!(
        "modrinth://launch/instance/{}",
        url::form_urlencoded::byte_serialize(id.as_bytes()).collect::<String>()
    ))
}
pub fn hook_command(exe: &Path) -> Result<String, String> {
    let p = exe
        .to_str()
        .ok_or("The app path is not valid Unicode")?
        .replace('\\', "/");
    if p.contains(['"', '$', '\n', '\r']) || !exe.is_absolute() {
        return Err(
            "Move the app to a path without quotes or launcher variables before setting the hook"
                .into(),
        );
    }
    Ok(format!("\"{p}\" --minecraft-prelaunch"))
}

fn executable_path() -> Result<PathBuf, String> {
    let local = std::env::var_os("LOCALAPPDATA").ok_or("Windows app folders unavailable")?;
    Ok(PathBuf::from(local).join("Modrinth App/Modrinth App.exe"))
}

/// Modrinth App is not installed in its standard per-user folder.
pub fn missing() -> bool {
    executable_path().map(|p| !p.is_file()).unwrap_or(true)
}

/// Modrinth App's executable. Its version is not pinned: Modrinth updates
/// itself, and the profile query in `read_instances` fails closed on a schema
/// it does not recognise.
pub fn executable() -> Result<PathBuf, String> {
    let executable = executable_path()?;
    if !executable.is_file() {
        return Err("Modrinth App is not installed".into());
    }
    Ok(executable)
}

fn base() -> Result<PathBuf, String> {
    Ok(
        PathBuf::from(std::env::var_os("APPDATA").ok_or("Windows app folders unavailable")?)
            .join("ModrinthApp"),
    )
}

/// Minecraft started by Modrinth is running. Modrinth records the games it
/// starts; its own Java runtimes are checked too, in case a record is missing.
/// When Modrinth's database cannot be read, any Java process counts.
pub fn game_running() -> bool {
    any_minecraft_running(&crate::system::java_processes())
}

/// Checks already-enumerated Java processes without doing another process sweep.
pub(crate) fn any_minecraft_running(javas: &[(u32, Option<PathBuf>)]) -> bool {
    if javas.is_empty() {
        return false;
    }
    let Ok(base) = base() else {
        return true;
    };
    running_in(&base.join("app.db"), &base, javas).unwrap_or(true)
}

struct RunningCache {
    db: PathBuf,
    base_lower: String,
    db_stamp: FileStamp,
    wal_stamp: FileStamp,
    recorded: Vec<u32>,
    runtimes_lower: Vec<String>,
}

fn running_cache() -> &'static std::sync::Mutex<Option<RunningCache>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<RunningCache>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

fn running_in(db: &Path, base: &Path, javas: &[(u32, Option<PathBuf>)]) -> Result<bool, String> {
    use rusqlite::{Connection, OpenFlags};
    if javas.is_empty() {
        return Ok(false);
    }
    let (db_stamp, wal_stamp) = db_and_wal_stamps(db);
    if db_stamp.is_none() {
        return Err("no Modrinth database".into());
    }
    let lower = |p: &Path| p.to_string_lossy().to_lowercase().replace('/', "\\");
    let mut slot = running_cache().lock().unwrap_or_else(|e| e.into_inner());
    let base_lower = lower(base);
    let cache_hit = slot.as_ref().is_some_and(|c| {
        c.db == db
            && c.base_lower == base_lower
            && c.db_stamp == db_stamp
            && c.wal_stamp == wal_stamp
    });
    if !cache_hit {
        let c = Connection::open_with_flags(
            db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| e.to_string())?;
        c.busy_timeout(std::time::Duration::from_secs(2))
            .map_err(|e| e.to_string())?;
        let recorded: Vec<u32> = c
            .prepare("SELECT pid FROM processes")
            .and_then(|mut q| {
                q.query_map([], |r| r.get::<_, i64>(0))?
                    .map(|r| r.map(|p| p as u32))
                    .collect()
            })
            .map_err(|e| e.to_string())?;
        let runtimes_lower: Vec<String> = c
            .prepare("SELECT path FROM java_versions")
            .and_then(|mut q| {
                q.query_map([], |r| r.get::<_, String>(0))?
                    .map(|r| r.map(|s| lower(Path::new(&s))))
                    .collect()
            })
            .unwrap_or_default();
        *slot = Some(RunningCache {
            db: db.to_path_buf(),
            base_lower,
            db_stamp,
            wal_stamp,
            recorded,
            runtimes_lower,
        });
    }
    let cached = slot.as_ref().unwrap();
    Ok(javas.iter().any(|(pid, path)| match path {
        // A Java process Windows won't describe: assume it might be the game.
        None => true,
        Some(path) => {
            let path = lower(path);
            cached.recorded.contains(pid)
                || path.starts_with(&cached.base_lower)
                || cached.runtimes_lower.contains(&path)
        }
    }))
}

/// Hands a verified .mrpack to Modrinth, exactly like opening the file:
/// Modrinth installs it as a native instance after its own safety prompt.
pub fn install(executable: &Path, mrpack: &Path) -> Result<(), String> {
    if mrpack.extension().is_none_or(|e| e != "mrpack") || !mrpack.is_absolute() {
        return Err("Only a local .mrpack file can be handed to Modrinth".into());
    }
    std::process::Command::new(executable)
        .arg(mrpack)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Could not open Modrinth: {e}"))
}

pub fn discover() -> Result<Discovery, String> {
    let executable = executable()?;
    let base = base()?;
    let instances = read_instances(&base.join("app.db"), &base)?;
    Ok(Discovery {
        executable,
        instances,
    })
}

pub fn handoff(executable: &Path, id: &str) -> Result<(), String> {
    std::process::Command::new(executable)
        .arg(launch_url(id)?)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Could not hand launch to Modrinth: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };
    #[test]
    #[ignore = "Read-only check of this machine's installed launcher"]
    fn native_discovery_readonly() {
        let found = discover().unwrap();
        println!(
            "Modrinth: {} SMB profiles, game running: {}",
            found.instances.len(),
            game_running()
        );
        assert!(!found.instances.is_empty());
        for i in found.instances {
            println!(
                "{} / {} / {} Fabric {}",
                i.id, i.imported_version, i.minecraft, i.loader_version
            );
        }
    }
    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "smb-launcher-test-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(p.join("profiles/smb")).unwrap();
            Self(p)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn database(t: &Temp) -> PathBuf {
        let p = t.0.join("app.db");
        let c = Connection::open(&p).unwrap();
        c.execute_batch("CREATE TABLE instances(id TEXT,path TEXT,applied_content_set_id TEXT,name TEXT,install_stage TEXT);CREATE TABLE instance_content_sets(id TEXT,game_version TEXT,loader TEXT,loader_version TEXT);CREATE TABLE instance_links(instance_id TEXT,link_kind TEXT,imported_name TEXT,imported_version_number TEXT);CREATE TABLE instance_launch_overrides(instance_id TEXT,overrides TEXT);CREATE TABLE settings(hook_pre_launch TEXT,custom_dir TEXT);CREATE TABLE instance_sync_preferences(instance_id TEXT,feature TEXT,enabled INTEGER);CREATE TABLE sync_feature_settings(feature TEXT,globally_enabled INTEGER,new_instance_default INTEGER);INSERT INTO instances VALUES('local:test','smb','set','SMB','installed');INSERT INTO instance_content_sets VALUES('set','26.3','fabric','0.20.1');INSERT INTO instance_links VALUES('local:test','imported_modpack','SMB','0.5.0');INSERT INTO settings VALUES(NULL,NULL);").unwrap();
        p
    }
    #[test]
    fn discovers_canonical_profile_and_runtime_without_writing_database() {
        let t = Temp::new();
        let db = database(&t);
        let before = fs::read(&db).unwrap();
        let i = read_instances(&db, &t.0).unwrap();
        assert_eq!(i.len(), 1);
        assert_eq!(i[0].id, "local:test");
        assert_eq!(i[0].imported_version, "0.5.0");
        assert_eq!(i[0].loader_version, "0.20.1");
        assert_eq!(
            i[0].directory,
            fs::canonicalize(t.0.join("profiles/smb")).unwrap()
        );
        assert!(i[0].ready);
        assert_eq!(before, fs::read(db).unwrap());
    }
    #[test]
    fn only_minecraft_from_modrinth_holds_pack_updates_back() {
        let t = Temp::new();
        let db = t.0.join("app.db");
        let c = Connection::open(&db).unwrap();
        c.execute_batch(r"CREATE TABLE processes(pid INTEGER);CREATE TABLE java_versions(path TEXT);INSERT INTO java_versions VALUES('C:\Java\zulu21\bin\javaw.exe');").unwrap();
        let java = |pid: u32, path: &str| (pid, Some(PathBuf::from(path)));
        let base = Path::new("C:/Users/P/AppData/Roaming/ModrinthApp");
        // No Java, or only an IDE's Java: free to update.
        assert!(!running_in(&db, base, &[]).unwrap());
        assert!(!running_in(&t.0.join("missing.db"), base, &[]).unwrap());
        let ide = [java(10, "C:/Program Files/JetBrains/jbr/bin/java.exe")];
        assert!(!running_in(&db, base, &ide).unwrap());
        // Modrinth's own runtime, a configured runtime, or a recorded game: wait.
        let bundled = [java(
            11,
            "C:/Users/P/AppData/Roaming/ModrinthApp/meta/java_versions/zulu/bin/javaw.exe",
        )];
        assert!(running_in(&db, base, &bundled).unwrap());
        assert!(running_in(&db, base, &[java(12, "c:/java/ZULU21/bin/javaw.exe")]).unwrap());
        c.execute("INSERT INTO processes VALUES(10)", []).unwrap();
        assert!(running_in(&db, base, &ide).unwrap());
        // A Java process Windows won't describe might be the game.
        assert!(!running_in(&db, base, &[]).unwrap());
        assert!(running_in(&db, base, &[(13, None)]).unwrap());
        // No readable database: not trusted.
        assert!(running_in(&t.0.join("missing.db"), base, &ide).is_err());
    }
    #[test]
    fn an_instance_modrinth_is_still_installing_is_found_but_not_ready() {
        let t = Temp::new();
        let db = database(&t);
        let c = Connection::open(&db).unwrap();
        for (stage, ready) in [
            ("pack_installing", false),
            ("not_installed", false),
            ("minecraft_installing", false),
            ("pack_installed", true),
            ("installed", true),
        ] {
            c.execute("UPDATE instances SET install_stage=?1", [stage])
                .unwrap();
            let i = read_instances(&db, &t.0).unwrap();
            assert_eq!(i.len(), 1);
            assert_eq!(i[0].ready, ready, "{stage}");
        }
    }
    #[test]
    fn only_local_mrpack_files_are_handed_to_modrinth() {
        let exe = Path::new("C:/missing/Modrinth App.exe");
        assert!(install(exe, Path::new("relative/SMB.mrpack")).is_err());
        assert!(install(exe, Path::new("C:/packs/SMB.zip")).is_err());
        assert!(install(exe, Path::new("modrinth://launch/instance/x")).is_err());
    }
    #[test]
    fn encodes_the_native_instance_id_and_quotes_executable_without_a_shell() {
        assert_eq!(
            launch_url("local:test-id").unwrap(),
            "modrinth://launch/instance/local%3Atest-id"
        );
        let h = hook_command(Path::new("C:/Program Files/SMB/smb-lol.exe")).unwrap();
        assert_eq!(
            h,
            "\"C:/Program Files/SMB/smb-lol.exe\" --minecraft-prelaunch"
        );
        assert!(hook_command(Path::new("C:/bad\"path/app.exe")).is_err());
        assert!(launch_url("local:bad\n").is_err());
    }
    #[test]
    fn rejects_instance_paths_outside_profiles_and_non_imported_links() {
        let t = Temp::new();
        let db = database(&t);
        let c = Connection::open(&db).unwrap();
        c.execute("UPDATE instances SET path='../'", []).unwrap();
        assert!(read_instances(&db, &t.0).is_err());
        c.execute("UPDATE instances SET path='smb'", []).unwrap();
        c.execute("UPDATE instance_links SET link_kind='modrinth'", [])
            .unwrap();
        assert!(read_instances(&db, &t.0).unwrap().is_empty());
    }
    #[test]
    fn reads_effective_hook_and_native_sync_flags() {
        let t = Temp::new();
        let db = database(&t);
        let c = Connection::open(&db).unwrap();
        c.execute(
            "UPDATE settings SET hook_pre_launch='existing custom hook'",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO sync_feature_settings VALUES('resource_packs',1,1)",
            [],
        )
        .unwrap();
        let i = read_instances(&db, &t.0).unwrap();
        assert!(i[0].global_pre_launch);
        assert_eq!(i[0].pre_launch, "existing custom hook");
        assert!(i[0].sync_resources);
    }
    #[test]
    fn merges_all_three_sync_features_and_handles_empty_settings() {
        let t = Temp::new();
        let db = database(&t);
        let c = Connection::open(&db).unwrap();
        c.execute_batch(
            "DELETE FROM settings;
             INSERT INTO sync_feature_settings VALUES
               ('resource_packs',1,1),
               ('game_options',1,0),
               ('multiplayer_servers',0,1);
             INSERT INTO instance_sync_preferences VALUES
               ('local:test','game_options',1),
               ('local:test','multiplayer_servers',1);",
        )
        .unwrap();
        let i = read_instances(&db, &t.0).unwrap();
        assert_eq!(i.len(), 1);
        assert!(i[0].sync_resources);
        assert!(i[0].sync_options);
        assert!(!i[0].sync_servers);
        assert_eq!(i[0].pre_launch, "");
        assert!(!i[0].global_pre_launch);
        c.execute(
            "INSERT INTO instance_sync_preferences VALUES('local:test','resource_packs',0)",
            [],
        )
        .unwrap();
        let i = read_instances(&db, &t.0).unwrap();
        assert!(!i[0].sync_resources);
    }
    #[test]
    fn wal_cache_hit_avoids_shm_writes_and_handles_schema_errors() {
        let t = Temp::new();
        let db = database(&t);
        let c = Connection::open(&db).unwrap();
        c.pragma_update(None, "journal_mode", "WAL").unwrap();
        c.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        c.execute("UPDATE instances SET name='SMB-WAL'", [])
            .unwrap();
        // Keep connection open so WAL remains active while reading.
        let first = read_instances(&db, &t.0).unwrap();
        assert_eq!(first[0].name, "SMB-WAL");
        let shm = t.0.join("app.db-shm");
        let shm_before = fs::metadata(&shm)
            .ok()
            .map(|m| (m.len(), m.modified().ok()));
        let second = read_instances(&db, &t.0).unwrap();
        let shm_after = fs::metadata(&shm)
            .ok()
            .map(|m| (m.len(), m.modified().ok()));
        assert_eq!(first, second);
        assert_eq!(shm_before, shm_after);
        // Schema drift still fails closed.
        c.execute("DROP TABLE sync_feature_settings", []).unwrap();
        assert!(read_instances(&db, &t.0).is_err());
    }
}
