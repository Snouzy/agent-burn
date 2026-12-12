//! On-disk cache of Claude file scans, keyed by path, size, and mtime.
//!
//! Scans are raw and pricing-independent (see `scan.rs`), so a cached scan is
//! valid for as long as its file is unchanged, and a file that only grew is
//! scanned from where its cached scan ended. SQLite keeps concurrent
//! `harness` and `summary` processes from corrupting the cache: writes are
//! transactional, and any cache failure falls back to parsing the files.

use std::{
    env, fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use crate::{fast::FxHashMap, home};

use super::scan::{ResumePoint, ScannedLine};

/// Overrides the cache folder.
pub(super) const CACHE_DIR_ENV: &str = "AGENT_BURN_CACHE_DIR";
/// Set to `1` (or `true`) to parse every file without the cache.
pub(super) const NO_CACHE_ENV: &str = "AGENT_BURN_NO_CACHE";
/// Bump when `ScannedLine` or its parsing changes, to drop stale scans.
const CACHE_VERSION: i64 = 1;
const CACHE_FILE: &str = "claude-usage.sqlite";
const BUSY_TIMEOUT_MS: usize = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileStamp {
    pub(super) size: u64,
    mtime_ns: i64,
}

pub(super) fn file_stamp(path: &Path) -> Option<FileStamp> {
    let metadata = fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(FileStamp {
        size: metadata.len(),
        mtime_ns: i64::try_from(modified.as_nanos()).ok()?,
    })
}

/// The cache database path from the environment, or `None` when disabled.
pub(super) fn default_cache_path() -> Option<PathBuf> {
    cache_path_from(
        env::var_os(NO_CACHE_ENV).as_deref(),
        env::var_os(CACHE_DIR_ENV).map(PathBuf::from),
        default_cache_dir(),
    )
}

fn cache_path_from(
    no_cache: Option<&std::ffi::OsStr>,
    cache_dir: Option<PathBuf>,
    default_dir: Option<PathBuf>,
) -> Option<PathBuf> {
    if no_cache.is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true")) {
        return None;
    }
    let dir = cache_dir.filter(|dir| !dir.as_os_str().is_empty());
    Some(dir.or(default_dir)?.join(CACHE_FILE))
}

/// `~/Library/Caches/agent-burn` on macOS, `$XDG_CACHE_HOME/agent-burn` (or
/// `~/.cache/agent-burn`) elsewhere. Tests never touch the user's cache.
fn default_cache_dir() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    let home = home::home_dir()?;
    if cfg!(target_os = "macos") {
        return Some(home.join("Library/Caches/agent-burn"));
    }
    let base = env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".cache"));
    Some(base.join("agent-burn"))
}

#[derive(Debug, Clone)]
pub(super) struct CachedFile {
    pub(super) stamp: FileStamp,
    pub(super) resume: ResumePoint,
}

/// The writing side of the cache, owned by the loading thread.
pub(super) struct ScanCache {
    path: PathBuf,
    connection: sqlite::Connection,
    in_transaction: bool,
    failed: bool,
}

impl ScanCache {
    /// Opens or creates the cache. A cache that cannot be opened, or whose
    /// file is not a valid database, is replaced; if that fails too, the
    /// caller loads without a cache.
    pub(super) fn open(path: &Path) -> Option<Self> {
        if let Some(cache) = Self::try_open(path) {
            return Some(cache);
        }
        remove_cache_files(path);
        Self::try_open(path)
    }

    fn try_open(path: &Path) -> Option<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).ok()?;
        }
        let mut connection = sqlite::Connection::open_with_flags(
            path,
            sqlite::OpenFlags::new()
                .with_create()
                .with_read_write()
                .with_no_mutex(),
        )
        .ok()?;
        connection.set_busy_timeout(BUSY_TIMEOUT_MS).ok()?;
        // WAL lets loader threads read while this connection writes.
        let _ = connection.execute("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;");
        // The bundled SQLite omits `PRAGMA user_version`, so the format
        // version lives in a table.
        if read_version(&connection) != Some(CACHE_VERSION) {
            connection.execute("BEGIN IMMEDIATE").ok()?;
            let migrated = read_version(&connection) == Some(CACHE_VERSION)
                || connection
                    .execute(format!(
                        "DROP TABLE IF EXISTS files;
                         DROP TABLE IF EXISTS meta;
                         CREATE TABLE meta (version INTEGER NOT NULL);
                         INSERT INTO meta (version) VALUES ({CACHE_VERSION});
                         CREATE TABLE files (
                             path TEXT PRIMARY KEY,
                             size INTEGER NOT NULL,
                             mtime INTEGER NOT NULL,
                             resume_offset INTEGER NOT NULL,
                             resume_cwd TEXT,
                             resume_check INTEGER NOT NULL,
                             data BLOB NOT NULL
                         );"
                    ))
                    .is_ok();
            let finished = if migrated { "COMMIT" } else { "ROLLBACK" };
            if connection.execute(finished).is_err() || !migrated {
                return None;
            }
        }
        Some(Self {
            path: path.to_path_buf(),
            connection,
            in_transaction: false,
            failed: false,
        })
    }

    /// Every cached file, without its scan.
    pub(super) fn entries(&self) -> FxHashMap<String, CachedFile> {
        let mut entries = FxHashMap::default();
        let Ok(statement) = self.connection.prepare(
            "SELECT path, size, mtime, resume_offset, resume_cwd, resume_check FROM files",
        ) else {
            return entries;
        };
        for row in statement.into_iter().flatten() {
            let (Ok(path), Ok(size), Ok(mtime_ns), Ok(offset), Ok(cwd), Ok(check)) = (
                row.try_read::<&str, _>(0),
                row.try_read::<i64, _>(1),
                row.try_read::<i64, _>(2),
                row.try_read::<i64, _>(3),
                row.try_read::<Option<&str>, _>(4),
                row.try_read::<i64, _>(5),
            ) else {
                continue;
            };
            let (Ok(size), Ok(offset)) = (u64::try_from(size), u64::try_from(offset)) else {
                continue;
            };
            entries.insert(
                path.to_string(),
                CachedFile {
                    stamp: FileStamp { size, mtime_ns },
                    resume: ResumePoint {
                        offset,
                        cwd: cwd.map(str::to_string),
                        check: u64::from_ne_bytes(check.to_ne_bytes()),
                    },
                },
            );
        }
        entries
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Stores an encoded scan of the complete lines before `resume`. Writes
    /// stop for this run after a failure, for example when another process
    /// holds the write lock for too long.
    pub(super) fn store(
        &mut self,
        path: &str,
        stamp: FileStamp,
        resume: &ResumePoint,
        data: &[u8],
    ) {
        if !self.begin() {
            return;
        }
        let stored = self
            .connection
            .prepare(
                "INSERT OR REPLACE INTO files
                 (path, size, mtime, resume_offset, resume_cwd, resume_check, data)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .and_then(|mut statement| {
                statement.bind((1, path))?;
                statement.bind((2, i64::try_from(stamp.size).unwrap_or(i64::MAX)))?;
                statement.bind((3, stamp.mtime_ns))?;
                statement.bind((4, i64::try_from(resume.offset).unwrap_or(i64::MAX)))?;
                statement.bind((5, resume.cwd.as_deref()))?;
                statement.bind((6, i64::from_ne_bytes(resume.check.to_ne_bytes())))?;
                statement.bind((7, data))?;
                statement.next().map(|_| ())
            });
        if stored.is_err() {
            self.abort();
        }
    }

    /// Drops cached files that no longer exist on disk.
    pub(super) fn prune<'a>(&mut self, cached_paths: impl Iterator<Item = &'a str>) {
        for path in cached_paths {
            if Path::new(path).exists() {
                continue;
            }
            if !self.begin() {
                return;
            }
            let deleted = self
                .connection
                .prepare("DELETE FROM files WHERE path = ?")
                .and_then(|mut statement| {
                    statement.bind((1, path))?;
                    statement.next().map(|_| ())
                });
            if deleted.is_err() {
                self.abort();
            }
        }
    }

    /// Starts the write transaction on first use; `false` once writes failed.
    fn begin(&mut self) -> bool {
        if self.failed {
            return false;
        }
        if !self.in_transaction {
            if self.connection.execute("BEGIN IMMEDIATE").is_err() {
                self.failed = true;
                return false;
            }
            self.in_transaction = true;
        }
        true
    }

    pub(super) fn commit(mut self) {
        if self.in_transaction && !self.failed && self.connection.execute("COMMIT").is_err() {
            self.abort();
        }
    }

    fn abort(&mut self) {
        if self.in_transaction {
            let _ = self.connection.execute("ROLLBACK");
            self.in_transaction = false;
        }
        self.failed = true;
    }
}

/// The reading side of the cache, one per loader thread.
pub(super) struct ScanCacheReader {
    connection: sqlite::Connection,
}

impl ScanCacheReader {
    /// A read-only connection for one loader thread.
    pub(super) fn open(path: &Path) -> Option<Self> {
        let mut connection = sqlite::Connection::open_with_flags(
            path,
            sqlite::OpenFlags::new().with_read_only().with_no_mutex(),
        )
        .ok()?;
        connection.set_busy_timeout(BUSY_TIMEOUT_MS).ok()?;
        Some(Self { connection })
    }

    /// The cached scan of `path` if its row still has `stamp`. Undecodable
    /// entries read as missing, so the file is parsed again.
    pub(super) fn load(&self, path: &str, stamp: FileStamp) -> Option<Vec<ScannedLine>> {
        let mut statement = self
            .connection
            .prepare("SELECT data FROM files WHERE path = ? AND size = ? AND mtime = ?")
            .ok()?;
        statement.bind((1, path)).ok()?;
        statement.bind((2, i64::try_from(stamp.size).ok()?)).ok()?;
        statement.bind((3, stamp.mtime_ns)).ok()?;
        if statement.next().ok()? != sqlite::State::Row {
            return None;
        }
        let data = statement.read::<Vec<u8>, _>(0).ok()?;
        serde_json::from_slice(&data).ok()
    }
}

pub(super) fn encode_scan(lines: &[ScannedLine]) -> Option<Vec<u8>> {
    serde_json::to_vec(lines).ok()
}

fn read_version(connection: &sqlite::Connection) -> Option<i64> {
    let mut statement = connection.prepare("SELECT version FROM meta").ok()?;
    if statement.next().ok()? != sqlite::State::Row {
        return None;
    }
    statement.read::<i64, _>(0).ok()
}

fn remove_cache_files(path: &Path) {
    let _ = fs::remove_file(path);
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        let _ = fs::remove_file(PathBuf::from(sidecar));
    }
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsStr, path::PathBuf};

    use super::cache_path_from;

    #[test]
    fn resolves_the_cache_file_inside_the_override_folder() {
        let path = cache_path_from(
            None,
            Some(PathBuf::from("/override")),
            Some(PathBuf::from("/default")),
        );

        assert_eq!(path, Some(PathBuf::from("/override/claude-usage.sqlite")));
    }

    #[test]
    fn falls_back_to_the_default_folder() {
        let path = cache_path_from(None, None, Some(PathBuf::from("/default")));

        assert_eq!(path, Some(PathBuf::from("/default/claude-usage.sqlite")));
    }

    #[test]
    fn disables_the_cache_when_requested() {
        let path = cache_path_from(
            Some(OsStr::new("1")),
            Some(PathBuf::from("/override")),
            Some(PathBuf::from("/default")),
        );

        assert_eq!(path, None);
    }
}
