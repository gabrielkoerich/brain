//! Shared bounds for tests

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

thread_local! {
    /// How many times this thread asked the allocator to give freed memory back
    pub static TRIMS: Cell<usize> = const { Cell::new(0) };
}

/// `path` as SQLite reports it, with the symlinks of its directory resolved, such as macOS `/var`
pub fn real(path: &Path) -> PathBuf {
    match (path.parent().map(fs::canonicalize), path.file_name()) {
        (Some(Ok(dir)), Some(name)) => dir.join(name),
        _ => path.to_path_buf(),
    }
}

/**
 * The bound for a call that must not wait on a blocked dependency. The dependency blocks for 30 s,
 * so the bound stays far above any load on the machine and far below the block
 **/
pub const NO_WAIT: Duration = Duration::from_secs(5);

/// How long a test holds the dependency a call must not wait on
pub const BLOCKED: Duration = Duration::from_secs(30);

/**
 * Runs `exe --version` once. On macOS the first start of a fresh build from a new test process
 * takes 3 to 5 s and later starts take milliseconds, so a test that times a run of the binary
 * calls this before its clock starts
 **/
pub fn warm_up(exe: &Path) {
    let _ = Command::new(exe).arg("--version").output();
}

thread_local! {
    static READER_OPENS: RefCell<HashMap<PathBuf, u64>> =
        RefCell::new(HashMap::new());
}

pub(crate) fn count_reader_open(path: &Path) {
    READER_OPENS.with(|opens| *opens.borrow_mut().entry(path.to_path_buf()).or_default() += 1);
}

/// How many times this thread opened a new read connection to `path`
pub fn reader_opens(path: &Path) -> u64 {
    READER_OPENS.with(|opens| opens.borrow().get(path).copied().unwrap_or(0))
}
