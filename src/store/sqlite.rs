use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::ops::Deref;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};
use std::{error, fmt, fs, mem};

use anyhow::{Context, Result, bail};
#[cfg(test)]
use rusqlite::ffi;
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, ErrorCode, OpenFlags};

use crate::config::Config;
use crate::store::acl::{Access, AclDeny};
use crate::testing;

pub(crate) const MIGRATIONS: &[&str] = &[
    include_str!("../../migrations/001.sql"),
    include_str!("../../migrations/002.sql"),
    include_str!("../../migrations/003.sql"),
    include_str!("../../migrations/004.sql"),
    include_str!("../../migrations/005.sql"),
    include_str!("../../migrations/006.sql"),
    include_str!("../../migrations/007.sql"),
    include_str!("../../migrations/008.sql"),
    include_str!("../../migrations/009.sql"),
    include_str!("../../migrations/010.sql"),
    include_str!("../../migrations/011.sql"),
    include_str!("../../migrations/012.sql"),
    include_str!("../../migrations/013.sql"),
    include_str!("../../migrations/014.sql"),
    include_str!("../../migrations/015.sql"),
    include_str!("../../migrations/016.sql"),
    include_str!("../../migrations/017.sql"),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Db {
    Index,
    Personal,
}

impl Db {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Index => "index",
            Self::Personal => "personal",
        }
    }

    pub fn parse_name(name: &str) -> Option<Self> {
        match name {
            "index" => Some(Self::Index),
            "personal" => Some(Self::Personal),
            _ => None,
        }
    }
}

/// Another process holds the writer lock of this index
#[derive(Debug)]
pub struct WriterBusy {
    pub lock: PathBuf,
}

impl Display for WriterBusy {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "another brain process holds the writer lock {}. Stop the server to run this, or set BRAIN_URL and BRAIN_TOKEN so a write goes through it",
            self.lock.display()
        )
    }
}

impl error::Error for WriterBusy {}

/// How long `lock_writer` retries a held lock before it reports `WriterBusy`
const LOCK_WAIT: Duration = Duration::from_millis(500);

/// The lock file beside the index
pub fn lock_path(index_path: &Path) -> PathBuf {
    let mut path = index_path.as_os_str().to_os_string();
    path.push(".lock");
    path.into()
}

/**
 * Takes the writer lock of an index, or fails with `WriterBusy`. The lock is an advisory `flock`
 * on a file beside the index, so the kernel drops it when its holder dies, also on SIGKILL, and
 * a lock file left behind never blocks a restart
 **/
pub fn lock_writer(index_path: &Path) -> Result<fs::File> {
    if let Some(parent) = index_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let lock = lock_path(index_path);
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock)
        .with_context(|| format!("open {}", lock.display()))?;
    // A child forked between our open and its exec shares the lock for a moment, so retry briefly
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(fs::TryLockError::WouldBlock) => return Err(WriterBusy { lock }.into()),
            Err(fs::TryLockError::Error(err)) => {
                return Err(err).with_context(|| format!("lock {}", lock.display()));
            }
        }
    }
}

pub fn open_reader(path: &Path) -> Result<Connection> {
    if !path.exists() {
        bail!("missing index {}", path.display());
    }
    testing::count_reader_open(path);
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version == 0 {
        bail!("uninitialized index {}", path.display());
    }
    // The title list of a search matches names with their accents folded, which SQL cannot do
    conn.create_scalar_function(
        "brain_named",
        3,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let text = |at| ctx.get_raw(at).as_str().unwrap_or_default();
            Ok(named_for(text(0), text(1), text(2)))
        },
    )?;
    Ok(conn)
}

/// How many times a statement prepares again after `SQLITE_SCHEMA`
const SCHEMA_TRIES: u8 = 8;

pub(crate) fn schema_changed(err: &rusqlite::Error) -> bool {
    err.sqlite_error_code() == Some(ErrorCode::SchemaChanged)
}

/// Runs `op` again when SQLite returns `SQLITE_SCHEMA`
pub(crate) fn run_schema<T>(mut op: impl FnMut() -> rusqlite::Result<T>) -> rusqlite::Result<T> {
    let mut left = SCHEMA_TRIES;
    loop {
        match op() {
            Err(err) if left > 1 && schema_changed(&err) => left -= 1,
            other => return other,
        }
    }
}

/// Lowercase with the accents of the Latin-1 letters removed, as the `remove_diacritics` of the
/// full-text tables folds a token, so "decisão" and "decisao" are one word outside the index too
pub(crate) fn fold(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    text.to_lowercase()
        .chars()
        // A decomposed letter, as in a macOS file name, carries its accent as a combining mark
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .map(|c| match c {
            'à'..='å' => 'a',
            'ç' => 'c',
            'è'..='ë' => 'e',
            'ì'..='ï' => 'i',
            'ñ' => 'n',
            'ò'..='ö' => 'o',
            'ù'..='ü' => 'u',
            'ý' | 'ÿ' => 'y',
            other => other,
        })
        .collect()
}

/// True when the folded title or path holds one of `words`, which are folded and separated by
/// spaces. SQL calls it as `brain_named`, since its `lower` and `instr` do not fold an accent
pub(crate) fn named_for(title: &str, path: &str, words: &str) -> bool {
    let (title, path) = (fold(title), fold(path));
    words
        .split(' ')
        .any(|word| !word.is_empty() && (title.contains(word) || path.contains(word)))
}

/// Device and inode of a file, which change when the file is replaced
fn file_id(path: &Path) -> Option<(u64, u64)> {
    fs::metadata(path).ok().map(|meta| (meta.dev(), meta.ino()))
}

type Warm = HashMap<PathBuf, Vec<((u64, u64), Connection)>>;

/// Warm connections a thread keeps of one file: a search's main one and one for each of its lanes
const WARM_PER_FILE: usize = 8;

thread_local! {
    static WARM: RefCell<Warm> =
        RefCell::new(HashMap::new());
}

/**
 * A read connection that keeps its page cache between uses on one thread. Taking it removes it from
 * the thread's cache and dropping it puts it back, so a second use of the same file on the thread
 * while one is out takes another or opens its own, and no read waits on another. The last one back
 * is the first one out, so a search that takes its connections in the same order each time gets
 * the one that prepared each statement. A connection is dropped instead when the file was replaced
 * or the probe query fails, when the thread already keeps `WARM_PER_FILE` of the file, and on a panic
 **/
pub struct Reader {
    path: PathBuf,
    id: Option<(u64, u64)>,
    conn: Option<Connection>,
}

impl Deref for Reader {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.conn.as_ref().expect("reader holds a connection")
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let (Some(id), Some(conn)) = (self.id, self.conn.take()) else {
            return;
        };
        if thread::panicking() {
            return;
        }
        let path = mem::take(&mut self.path);
        let _ = WARM.try_with(|warm| {
            let mut warm = warm.borrow_mut();
            let kept = warm.entry(path).or_default();
            if kept.len() < WARM_PER_FILE {
                kept.push((id, conn));
            }
        });
    }
}

/// One search prepares 14 to 18 distinct statements per file, more than rusqlite's default of 16
pub(crate) const READER_STATEMENTS: usize = 64;

/// The prepared statements `conn` still holds, as addresses, so a test can see a statement prepared again
#[cfg(test)]
pub(crate) fn live_statements(conn: &Connection) -> Vec<usize> {
    // SAFETY: the handle stays valid while `conn` lives, and it is only passed to `sqlite3_next_stmt`
    let handle = unsafe { conn.handle() };
    let mut live = Vec::new();
    // SAFETY: `handle` is valid, and a null statement starts the walk
    let mut stmt = unsafe { ffi::sqlite3_next_stmt(handle, ptr::null_mut()) };
    while !stmt.is_null() {
        live.push(stmt.addr());
        // SAFETY: `stmt` came from the same walk and nothing finalizes it in between
        stmt = unsafe { ffi::sqlite3_next_stmt(handle, stmt) };
    }
    live
}

/// Opens a reader for `path` on this thread, or reuses the warm one
pub fn reader(path: &Path) -> Result<Reader> {
    let id = file_id(path);
    // A connection to a replaced file is dropped, and the next one is tried
    while let Some((had, conn)) =
        WARM.with(|warm| warm.borrow_mut().get_mut(path).and_then(Vec::pop))
    {
        if Some(had) == id
            && conn
                .query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))
                .is_ok_and(|version| version != 0)
        {
            return Ok(Reader {
                path: path.to_path_buf(),
                id,
                conn: Some(conn),
            });
        }
    }
    let conn = open_reader(path)?;
    conn.execute_batch(
        "PRAGMA query_only = 1; PRAGMA cache_size = -8192; PRAGMA mmap_size = 1073741824;",
    )?;
    conn.set_prepared_statement_cache_capacity(READER_STATEMENTS);
    Ok(Reader {
        path: path.to_path_buf(),
        id,
        conn: Some(conn),
    })
}

pub(crate) fn open_granted(config: &Config, access: &Access) -> Result<Vec<(Db, Connection)>> {
    if !access.has_read() {
        return Err(AclDeny.into());
    }
    let mut out = Vec::new();
    if access.opens_index() {
        out.push((Db::Index, open_reader(&config.index_db())?));
    }
    if access.opens_personal() {
        out.push((Db::Personal, open_reader(&config.personal_db())?));
    }
    if out.is_empty() {
        return Err(AclDeny.into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN_SQLITE_VERSION: (u32, u32, u32) = (3, 54, 0);

    #[test]
    fn bundled_sqlite_has_the_security_fixes() {
        let conn = Connection::open_in_memory().unwrap();
        let version: String = conn
            .query_row("select sqlite_version()", [], |row| row.get(0))
            .unwrap();
        let parts: Vec<u32> = version
            .split('.')
            .map(|part| part.parse().unwrap())
            .collect();
        let found = (parts[0], parts[1], parts[2]);

        assert!(
            found >= MIN_SQLITE_VERSION,
            "bundled SQLite {version} is older than 3.54.0, update libsqlite3-sys"
        );
    }

    #[test]
    fn missing_index_returns_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = open_reader(&dir.path().join("index.db")).unwrap_err();
        assert!(err.to_string().contains("missing index"), "{err:#}");
    }
}
