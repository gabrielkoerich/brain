use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::{fs, mem, thread};

use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use rusqlite::functions::FunctionFlags;
use rusqlite::hooks::{Action, Wal};

#[cfg(test)]
use super::hold;
use super::{Change, Load, NO_VECTOR_SET, STORE_LOADING, Snapshot, Store, lock};
use crate::store::catalog;
use crate::store::catalog::Changed;
use crate::store::sqlite::open_reader;

/// Device and inode, so a replaced file gets a new slot
type FileId = (u64, u64);

#[derive(Clone)]
enum View {
    Unloaded,
    /// No model covers every chunk yet
    Inactive,
    Ready(Arc<Snapshot>),
}

/// Bookkeeping for the changes and loads of one file, never touched by a search of loaded vectors
#[derive(Default)]
pub(super) struct Edits {
    seq: u64,
    /// Loads started and the newest one installed, so an older load never replaces a newer one
    started: u64,
    installed: u64,
    pub(super) running: usize,
    /// Changes made while a load runs, which it replays over what it read
    log: Vec<(u64, Arc<Change>)>,
    /// The newest change, kept because its commit may not be visible yet to a load that starts now
    last: Option<(u64, Arc<Change>)>,
}

/// A started load: its place in line, and the first change it replays
#[derive(Clone, Copy)]
struct Ticket {
    number: u64,
    from: u64,
}

/// The vectors of one database file. A search locks `view` only to clone it
pub(super) struct Slot {
    pub(super) path: PathBuf,
    view: Mutex<View>,
    pub(super) edits: Mutex<Edits>,
    loads: AtomicU64,
    /// Changes with each commit of the writer, and never repeats across files
    stamp: AtomicU64,
    /// True once a writer in this process reports its commits to `stamp`
    tracked: AtomicBool,
}

impl Slot {
    fn view(&self) -> View {
        lock(&self.view).clone()
    }

    fn set(&self, view: View) {
        *lock(&self.view) = view;
    }

    fn ticket(&self, edits: &mut Edits) -> Ticket {
        edits.started += 1;
        edits.running += 1;
        self.loads.fetch_add(1, AtomicOrdering::Relaxed);
        Ticket {
            number: edits.started,
            from: edits.seq,
        }
    }

    fn begin(&self) -> Ticket {
        self.ticket(&mut lock(&self.edits))
    }

    /// A ticket only while the vectors are unloaded and no load runs, so concurrent first
    /// searches load once
    fn begin_first(&self) -> Option<Ticket> {
        let mut edits = lock(&self.edits);
        if edits.running > 0 || !matches!(self.view(), View::Unloaded) {
            return None;
        }
        Some(self.ticket(&mut edits))
    }

    fn end(edits: &mut Edits) {
        edits.running -= 1;
        if edits.running == 0 {
            edits.log.clear();
        }
    }

    /// A load that will never finish, such as one read in a transaction that rolled back
    fn abandon(&self) {
        Self::end(&mut lock(&self.edits));
    }

    /// Installs what a load read, with the changes the writer made meanwhile, unless a newer load
    /// landed first
    fn finish(&self, ticket: Ticket, read: Result<Option<Store>>) -> Result<View> {
        #[cfg(test)]
        hold::at(&format!("load:{}", self.path.display()));
        let mut edits = lock(&self.edits);
        let mut replay: Vec<(u64, Arc<Change>)> = edits
            .last
            .iter()
            .chain(edits.log.iter())
            .filter(|(seq, _)| *seq >= ticket.from)
            .cloned()
            .collect();
        replay.sort_by_key(|(seq, _)| *seq);
        replay.dedup_by_key(|(seq, _)| *seq);
        Self::end(&mut edits);
        let store = read?;
        if ticket.number < edits.installed {
            return Ok(self.view());
        }
        let mut view = match store {
            Some(store) => View::Ready(Arc::new(Snapshot::new(store))),
            None => View::Inactive,
        };
        for (_, change) in replay {
            if let View::Ready(snapshot) = &view
                && let Some(next) = snapshot.apply(&change)
            {
                view = View::Ready(Arc::new(next));
            }
        }
        edits.installed = ticket.number;
        self.set(view.clone());
        Ok(view)
    }

    fn change(&self, change: Change) {
        let change = Arc::new(change);
        let mut edits = lock(&self.edits);
        edits.seq += 1;
        let seq = edits.seq;
        if let View::Ready(snapshot) = self.view()
            && let Some(next) = snapshot.apply(&change)
        {
            self.set(View::Ready(Arc::new(next)));
        }
        if edits.running > 0 {
            edits.log.push((seq, Arc::clone(&change)));
        }
        edits.last = Some((seq, change));
    }
}

static SLOTS: OnceLock<Mutex<HashMap<FileId, Arc<Slot>>>> = OnceLock::new();

/// Full loads in this process, for health
pub(super) static LOADS: AtomicU64 = AtomicU64::new(0);

pub fn loads() -> u64 {
    LOADS.load(AtomicOrdering::Relaxed)
}

static STAMPS: AtomicU64 = AtomicU64::new(0);

fn next_stamp() -> u64 {
    STAMPS.fetch_add(1, AtomicOrdering::Relaxed)
}

/**
 * A number that changes with every commit the writer makes to the file behind `conn`, so a count
 * read after it stays true while it stays the same. `None` with no writer in this process, where
 * another process may commit unseen
 **/
pub fn stamp(conn: &Connection) -> Option<u64> {
    let slot = written(conn)?;
    slot.tracked
        .load(AtomicOrdering::SeqCst)
        .then(|| slot.stamp.load(AtomicOrdering::SeqCst))
}

/// Whether the vectors of the file behind `conn` are in memory. `Off` when it has no complete set
pub fn store(conn: &Connection) -> Load {
    match written(conn).map(|slot| slot.view()) {
        Some(View::Unloaded) => Load::Loading,
        Some(View::Ready(_)) => Load::Ready,
        Some(View::Inactive) | None => Load::Off,
    }
}

/// Why a search that had a query vector scanned no vectors of the file at `path`, in the trace's
/// words. `None` for a file with no chunks, which has nothing to scan
pub fn missing(conn: &Connection, path: &Path) -> Option<&'static str> {
    let view = slot(path).ok()?.view();
    match view {
        View::Unloaded => Some(STORE_LOADING),
        View::Ready(_) => None,
        View::Inactive => conn
            .query_row("SELECT EXISTS (SELECT 1 FROM chunks)", [], |row| {
                row.get::<_, bool>(0)
            })
            .unwrap_or(false)
            .then_some(NO_VECTOR_SET),
    }
}

pub(super) fn slots() -> MutexGuard<'static, HashMap<FileId, Arc<Slot>>> {
    lock(SLOTS.get_or_init(Mutex::default))
}

/// The slot of the file at `path`, created on first use
pub(super) fn slot(path: &Path) -> Result<Arc<Slot>> {
    let Some(file) = file_id(path) else {
        open_reader(path)?;
        bail!("missing index {}", path.display());
    };
    let mut slots = slots();
    // A slot left by a deleted file can hold a reused inode
    if let Some(slot) = slots.get(&file)
        && file_id(&slot.path) == Some(file)
    {
        return Ok(Arc::clone(slot));
    }
    // A deleted or replaced file drops its slot here, since nothing else frees its vectors
    slots.retain(|file, slot| file_id(&slot.path) == Some(*file));
    let slot = Arc::new(Slot {
        path: path.to_path_buf(),
        view: Mutex::new(View::Unloaded),
        edits: Mutex::default(),
        loads: AtomicU64::new(0),
        stamp: AtomicU64::new(next_stamp()),
        tracked: AtomicBool::new(false),
    });
    slots.insert(file, Arc::clone(&slot));
    Ok(slot)
}

/// The vectors a search reads. The writer loads them when it opens the file, and until that load
/// lands a search scans none. With no writer in the process, as in a CLI search, the first
/// search loads them, once
pub(super) fn snapshot(path: &Path) -> Result<Option<Arc<Snapshot>>> {
    let slot = slot(path)?;
    let view = match slot.view() {
        View::Unloaded => match slot.begin_first() {
            Some(ticket) => {
                let read = open_reader(path).and_then(|conn| Store::load(&conn));
                slot.finish(ticket, read)?
            }
            None => View::Unloaded,
        },
        view => view,
    };
    Ok(match view {
        View::Ready(snapshot) => Some(snapshot),
        View::Unloaded | View::Inactive => None,
    })
}

fn conn_file(conn: &Connection) -> Option<FileId> {
    conn.path()
        .filter(|path| !path.is_empty())
        .and_then(|path| file_id(Path::new(path)))
}

/// The slot of the file behind `conn`, when one exists
fn written(conn: &Connection) -> Option<Arc<Slot>> {
    let file = conn_file(conn)?;
    slots().get(&file).cloned()
}

/// The writer opened the file behind `conn`. Loads its vectors once on a thread of their own, so
/// neither the writer nor a search waits for the load
pub fn open(conn: &Connection) -> Result<()> {
    let Some(path) = conn.path().filter(|path| !path.is_empty()) else {
        return Ok(());
    };
    let slot = slot(Path::new(path))?;
    let Some(ticket) = slot.begin_first() else {
        return Ok(());
    };
    let loader = Arc::clone(&slot);
    let spawned = thread::Builder::new()
        .name("vector-load".into())
        .spawn(move || {
            let read = open_reader(&loader.path).and_then(|conn| Store::load(&conn));
            if let Err(err) = loader.finish(ticket, read) {
                eprintln!("load vectors: {err:#}");
            }
        });
    if let Err(err) = spawned {
        slot.abandon();
        return Err(err).context("spawn the vector load");
    }
    Ok(())
}

/// The writer stored `rows` for `model`. Call after the commit, and only from the writer
pub fn put(conn: &Connection, model: &str, dim: usize, rows: &[(i64, Vec<i8>)]) {
    if let Some(slot) = written(conn) {
        slot.change(Change::Put {
            model: model.to_string(),
            dim,
            rows: rows.to_vec(),
        });
    }
}

/// Another model's vectors, read inside the transaction that made it active. Dropping it
/// installs nothing
pub struct Switch {
    slot: Arc<Slot>,
    pending: Option<(Ticket, Result<Option<Store>>)>,
}

/// The writer's open transaction makes another model active. Reads the new set inside it, so
/// after the commit `Switch::install` only swaps it in. Its ticket outranks every load already
/// running, so a load that read the old model never installs over it
pub fn switch(conn: &Connection) -> Option<Switch> {
    let slot = written(conn)?;
    let ticket = slot.begin();
    let read = Store::load(conn);
    Some(Switch {
        slot,
        pending: Some((ticket, read)),
    })
}

impl Switch {
    pub fn install(mut self) {
        let Some((ticket, read)) = self.pending.take() else {
            return;
        };
        if let Err(err) = self.slot.finish(ticket, read) {
            eprintln!("reload vectors: {err:#}");
            self.slot.set(View::Unloaded);
        }
    }
}

impl Drop for Switch {
    fn drop(&mut self) {
        if self.pending.take().is_some() {
            self.slot.abandon();
        }
    }
}

/// On the writer's connection only, so a link change names its source doc to `track`
const LINK_TRIGGERS: &str = "
CREATE TEMP TRIGGER IF NOT EXISTS links_changed_ai AFTER INSERT ON main.links BEGIN
    SELECT brain_link_changed(new.src);
END;
CREATE TEMP TRIGGER IF NOT EXISTS links_changed_ad AFTER DELETE ON main.links BEGIN
    SELECT brain_link_changed(old.src);
END;
CREATE TEMP TRIGGER IF NOT EXISTS links_changed_au AFTER UPDATE ON main.links BEGIN
    SELECT brain_link_changed(old.src);
    SELECT brain_link_changed(new.src);
END;
";

/// Drops the vector of every chunk the writer deletes, once the commit that deletes it is in the
/// WAL. A cascade from `docs` deletes chunks too, and SQLite reports those to the update hook
pub fn track(conn: &mut Connection, docs: Changed) -> Result<()> {
    let Some(file) = conn_file(conn) else {
        return Ok(());
    };
    if let Some(path) = conn.path().filter(|path| !path.is_empty()) {
        slot(Path::new(path))?
            .tracked
            .store(true, AtomicOrdering::SeqCst);
    }
    let deleted: Arc<Mutex<Vec<i64>>> = Arc::default();
    let committing: Arc<Mutex<Vec<i64>>> = Arc::default();
    let staged = Arc::clone(&deleted);
    let linked = Arc::clone(&docs);
    conn.update_hook(Some(move |action, _: &str, table: &str, rowid| {
        if action == Action::SQLITE_DELETE && table == "chunks" {
            lock(&staged).push(rowid);
        } else if table == "docs" {
            catalog::note_change(&docs, rowid);
        }
    }))?;
    // The update hook cannot name the source doc of a deleted link, so temp triggers pass it here
    conn.create_scalar_function(
        "brain_link_changed",
        1,
        FunctionFlags::SQLITE_UTF8,
        move |ctx| {
            if let Ok(src) = ctx.get::<i64>(0) {
                catalog::note_change(&linked, src);
            }
            Ok(0_i64)
        },
    )?;
    conn.execute_batch(LINK_TRIGGERS)?;
    let (staged, sealed) = (Arc::clone(&deleted), Arc::clone(&committing));
    #[cfg(test)]
    let hold_key = format!("commit:{}", conn.path().unwrap_or_default());
    // A commit can still fail after this hook, and the next commit replaces a failed one's ids
    conn.commit_hook(Some(move || {
        #[cfg(test)]
        hold::at(&hold_key);
        *lock(&sealed) = mem::take(&mut *lock(&staged));
        false
    }))?;
    let sealed = Arc::clone(&committing);
    conn.rollback_hook(Some(move || {
        lock(&deleted).clear();
        lock(&sealed).clear();
    }))?;
    conn.wal_hook(Some(move |wal: &mut Wal, pages| {
        let ids = mem::take(&mut *lock(&committing));
        let slot = slots().get(&file).cloned();
        if let Some(slot) = slot {
            slot.stamp.store(next_stamp(), AtomicOrdering::SeqCst);
            if !ids.is_empty() {
                slot.change(Change::Drop(ids));
            }
        }
        // This hook replaces SQLite's auto-checkpoint, so it checkpoints at the same 1000 pages
        if pages >= 1000 {
            let _ = wal.checkpoint();
        }
        Ok(())
    }))?;
    Ok(())
}

fn file_id(path: &Path) -> Option<FileId> {
    fs::metadata(path).ok().map(|meta| (meta.dev(), meta.ino()))
}

/// Full loads of the file at `path`, the test hook for the rule that only a start loads
#[cfg(test)]
pub(super) fn slot_loads(path: &Path) -> u64 {
    slots()
        .values()
        .find(|slot| slot.path == path)
        .map_or(0, |slot| slot.loads.load(AtomicOrdering::Relaxed))
}
