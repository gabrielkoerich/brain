//! The link catalog, the link graph and the property types of both databases, held in memory. The
//! writer applies each doc row it changes, and a page clones the `Arc` instead of reading every doc

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError};
use std::thread;
use std::{fs, mem};

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, Row};
use serde_json::Value;

use crate::config::{Config, Source};
use crate::store::acl::{Access, AclDeny};
use crate::store::graph::{self, Links};
use crate::store::sqlite::{Db, open_reader};
use crate::text::props::{self, PropType, Types};
use crate::{Link, LinkKind};

/// The notes one grant check covers: database, scope and project
type Group = (Db, String, Option<String>);

const ROWS: &str = "SELECT id, path, project, aliases, scope, type, props FROM docs";

/// Shards per map, so a write copies about 1/256 of each map it touches
const SHARDS: usize = 256;

/**
 * A hash map split into shards, each behind its own `Arc`. A clone costs one pointer per shard,
 * and a change copies only the shard it lands in, and only while an older clone still shares it.
 * This keeps a write cheap while a page holds the snapshot it was cut from
 **/
#[derive(Clone, Debug)]
pub(crate) struct Shards<K, V> {
    shards: Vec<Arc<HashMap<K, V>>>,
    /// Entries copied out of shared shards, the test hook for the copy bound
    copied: usize,
}

impl<K: Hash + Eq + Clone, V: Clone> Shards<K, V> {
    pub(crate) fn new() -> Self {
        Self {
            shards: (0..SHARDS).map(|_| Arc::default()).collect(),
            copied: 0,
        }
    }

    fn at<Q: Hash + ?Sized>(key: &Q) -> usize {
        // `DefaultHasher::new` has fixed keys, so every clone puts a key in the same shard
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        let shards = u64::try_from(SHARDS).expect("SHARDS fits in a u64");
        usize::try_from(hasher.finish() % shards).expect("the remainder is below SHARDS")
    }

    fn shard_mut(&mut self, at: usize) -> &mut HashMap<K, V> {
        let shard = &mut self.shards[at];
        if Arc::get_mut(shard).is_none() {
            self.copied += shard.len();
        }
        Arc::make_mut(shard)
    }

    pub(crate) fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.shards[Self::at(key)].get(key)
    }

    pub(crate) fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let at = Self::at(key);
        // A miss never copies the shard
        if !self.shards[at].contains_key(key) {
            return None;
        }

        self.shard_mut(at).get_mut(key)
    }

    pub(crate) fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let at = Self::at(key);
        if !self.shards[at].contains_key(key) {
            return None;
        }

        self.shard_mut(at).remove(key)
    }

    pub(crate) fn insert(&mut self, key: K, value: V) {
        let at = Self::at(&key);
        self.shard_mut(at).insert(key, value);
    }

    pub(crate) fn or_default(&mut self, key: K) -> &mut V
    where
        V: Default,
    {
        let at = Self::at(&key);
        self.shard_mut(at).entry(key).or_default()
    }

    pub(crate) fn for_each_mut(&mut self, mut f: impl FnMut(&mut V)) {
        for at in 0..SHARDS {
            self.shard_mut(at).values_mut().for_each(&mut f);
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.shards.iter().flat_map(|shard| shard.iter())
    }

    pub(crate) fn copied(&self) -> usize {
        self.copied
    }
}

impl<K: Hash + Eq, V: PartialEq> PartialEq for Shards<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.shards.len() == other.shards.len()
            && self.shards.iter().zip(&other.shards).all(|(a, b)| a == b)
    }
}

/// One doc as the snapshot holds it. It has no `Clone`, so a snapshot never deep copies a row
#[derive(Debug, PartialEq)]
struct DocRow {
    catalog: CatalogRow,
    group: Group,
    /// The type of each frontmatter key, empty for a session
    kinds: Vec<(String, PropType)>,
}

/// How a row goes into the catalog: in place in a sorted catalog, or appended before one sort
#[derive(Clone, Copy)]
enum Order {
    Sorted,
    Append,
}

/// Every doc's link keys, the links between notes, and per group how many notes give each key each type
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    catalog: Catalog,
    types: Shards<Group, BTreeMap<String, BTreeMap<PropType, usize>>>,
    rows: Shards<(Db, i64), Arc<DocRow>>,
    links: Links,
}

impl Snapshot {
    fn empty() -> Self {
        Self {
            catalog: Catalog::empty(),
            types: Shards::new(),
            rows: Shards::new(),
            links: Links::default(),
        }
    }

    fn read(index: &Connection, personal: &Connection, sources: &[Source]) -> Result<Self> {
        let mut out = Self::empty();
        for (db, conn) in [(Db::Index, index), (Db::Personal, personal)] {
            let mut stmt = conn.prepare(ROWS)?;
            let rows = stmt.query_map([], |row| doc_row(db, row))?;
            for row in rows {
                let (id, row) = row?;
                out.add(db, id, Arc::new(row), sources, Order::Append);
            }
        }
        out.catalog.sort();
        out.links = Links::read(index, personal)?;
        Ok(out)
    }

    /// Resolves a link in the doc at `from`. A markdown link is tried relative to that doc first
    pub fn resolve_from(&self, from: &str, target: &str, kind: LinkKind) -> Option<(Db, i64)> {
        self.catalog.resolve_from(from, target, kind)
    }

    pub(crate) fn resolve(&self, target: &str) -> Option<(Db, i64)> {
        self.catalog.resolve(target)
    }

    /// The links the doc at `from` stores, each resolved or marked broken
    pub(crate) fn resolve_links(&self, from: &str, links: &[Link]) -> Vec<graph::Link> {
        resolve_links(from, links, &self.catalog)
    }

    /// The docs that link to `(db, id)`, each with true for an embed
    pub(crate) fn backlinks(&self, db: Db, id: i64) -> Vec<(Db, i64, bool)> {
        self.links.backlinks(db, id)
    }

    /// The `PageRank` of `(db, id)` and the highest of any note, over the links stored in `sources`
    pub(crate) fn link_rank(&self, db: Db, id: i64, sources: &[Db]) -> (f64, f64) {
        self.links.rank(db, id, sources)
    }

    /// Reads the links of `docs` again, so the graph holds what their rows hold now
    fn reread_links(
        &mut self,
        docs: &[(Db, i64)],
        index: &Connection,
        personal: &Connection,
    ) -> Result<()> {
        self.links = self.links.reread(docs, index, personal)?;
        Ok(())
    }

    /// The types of the keys in the notes `access` can read, with the config's overrides on top
    pub fn types(&self, config: &Config, access: &Access) -> Result<Types> {
        if !access.has_read() || !(access.opens_index() || access.opens_personal()) {
            return Err(AclDeny.into());
        }

        let mut seen: BTreeMap<String, BTreeSet<PropType>> = BTreeMap::new();
        for ((db, scope, project), keys) in self.types.iter() {
            let opens = match db {
                Db::Index => access.opens_index(),
                Db::Personal => access.opens_personal(),
            };
            if !opens || !access.allows_row(scope, project.as_deref()) {
                continue;
            }

            for (key, kinds) in keys {
                seen.entry(key.clone())
                    .or_default()
                    .extend(kinds.keys().copied());
            }
        }
        let mut out = props::resolve(seen);
        out.extend(config.properties.iter().map(|(k, v)| (k.clone(), *v)));
        Ok(out)
    }

    fn copied(&self) -> usize {
        self.catalog.copied() + self.types.copied() + self.rows.copied()
    }

    fn add(&mut self, db: Db, id: i64, row: Arc<DocRow>, sources: &[Source], order: Order) {
        match order {
            Order::Sorted => self.catalog.insert(db, row.catalog.clone(), sources),
            Order::Append => self.catalog.add(db, row.catalog.clone(), sources),
        }
        if !row.kinds.is_empty() {
            let keys = self.types.or_default(row.group.clone());
            for (key, kind) in &row.kinds {
                *keys
                    .entry(key.clone())
                    .or_default()
                    .entry(*kind)
                    .or_default() += 1;
            }
        }
        self.rows.insert((db, id), row);
    }

    fn remove(&mut self, db: Db, id: i64, sources: &[Source]) {
        let Some(row) = self.rows.remove(&(db, id)) else {
            return;
        };
        self.catalog.remove(db, &row.catalog, sources);
        let Some(keys) = self.types.get_mut(&row.group) else {
            return;
        };
        for (key, kind) in &row.kinds {
            let Some(kinds) = keys.get_mut(key) else {
                continue;
            };
            if let Some(n) = kinds.get_mut(kind) {
                *n -= 1;
                if *n == 0 {
                    kinds.remove(kind);
                }
            }
            if kinds.is_empty() {
                keys.remove(key);
            }
        }
        if keys.is_empty() {
            self.types.remove(&row.group);
        }
    }

    fn apply(&mut self, changes: &[Change], sources: &[Source]) {
        for (db, id, row) in changes {
            self.remove(*db, *id, sources);
            if let Some(row) = row {
                self.add(*db, *id, Arc::clone(row), sources, Order::Sorted);
            }
        }
    }
}

/// A doc as it reads back after a commit, None once it is gone
type Change = (Db, i64, Option<Arc<DocRow>>);

fn doc_row(db: Db, row: &Row<'_>) -> rusqlite::Result<(i64, DocRow)> {
    let id: i64 = row.get(0)?;
    let path: String = row.get(1)?;
    let project: Option<String> = row.get(2)?;
    let aliases: String = row.get(3)?;
    let scope: String = row.get(4)?;
    let kind: String = row.get(5)?;
    let props: String = row.get(6)?;
    let mut kinds = Vec::new();
    if kind != "session"
        && props != "{}"
        && let Ok(Value::Object(map)) = serde_json::from_str(&props)
    {
        kinds.extend(
            map.iter()
                .filter_map(|(key, value)| Some((key.clone(), props::value_type(key, value)?))),
        );
    }
    Ok((
        id,
        DocRow {
            catalog: (id, path, project.clone(), aliases),
            group: (db, scope, project),
            kinds,
        },
    ))
}

fn read_one(conn: &Connection, db: Db, id: i64) -> Result<Option<Arc<DocRow>>> {
    Ok(conn
        .query_row(&format!("{ROWS} WHERE id = ?"), [id], |row| {
            doc_row(db, row)
        })
        .optional()?
        .map(|(_, row)| Arc::new(row)))
}

/// Device and inode, so a replaced file gets a new slot
type FileId = (u64, u64);

struct View {
    snapshot: Option<Arc<Snapshot>>,
    /// Docs that changed while a load ran with no snapshot installed. The load reads them again
    pending: HashSet<(Db, i64)>,
}

struct Slot {
    path: PathBuf,
    view: Mutex<View>,
    /// Held by the one load that runs, so two loads never run side by side
    loading: Mutex<()>,
    /// A load runs on a thread of its own
    behind: AtomicBool,
    /// A writer in this process keeps the snapshot, so a page never loads it
    kept: AtomicBool,
    loads: AtomicU64,
    /// The most entries one write copied, the test hook for the rule that a write never copies all
    copied: AtomicU64,
    /// Loads left to fail, the test hook for a failed load
    #[cfg(test)]
    fail_loads: AtomicU64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

static SLOTS: OnceLock<Mutex<HashMap<FileId, Arc<Slot>>>> = OnceLock::new();

fn file_id(path: &Path) -> Option<FileId> {
    fs::metadata(path).ok().map(|meta| (meta.dev(), meta.ino()))
}

fn slot(path: &Path) -> Result<Arc<Slot>> {
    let Some(file) = file_id(path) else {
        open_reader(path)?;
        bail!("missing index {}", path.display());
    };
    let mut slots = lock(SLOTS.get_or_init(Mutex::default));
    // A slot left by a deleted file can hold a reused inode
    if let Some(slot) = slots.get(&file)
        && file_id(&slot.path) == Some(file)
    {
        return Ok(Arc::clone(slot));
    }
    slots.retain(|file, slot| file_id(&slot.path) == Some(*file));
    let slot = Arc::new(Slot {
        path: path.to_path_buf(),
        view: Mutex::new(View {
            snapshot: None,
            pending: HashSet::new(),
        }),
        loading: Mutex::new(()),
        behind: AtomicBool::new(false),
        kept: AtomicBool::new(false),
        loads: AtomicU64::new(0),
        copied: AtomicU64::new(0),
        #[cfg(test)]
        fail_loads: AtomicU64::new(0),
    });
    slots.insert(file, Arc::clone(&slot));
    Ok(slot)
}

fn installed(slot: &Slot) -> Option<Arc<Snapshot>> {
    lock(&slot.view).snapshot.clone()
}

/**
 * Reads every doc and installs the snapshot, unless another load installed one first. Docs the
 * writer changes during the read land in `pending`, and are read back before the install. A doc
 * that committed before the read is read twice, which is harmless since a change reads back whole
 **/
fn load(slot: &Slot, config: &Config) -> Result<Arc<Snapshot>> {
    let _one = lock(&slot.loading);
    if let Some(snapshot) = installed(slot) {
        return Ok(snapshot);
    }

    slot.loads.fetch_add(1, Ordering::Relaxed);
    #[cfg(test)]
    if slot
        .fail_loads
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
        .is_ok()
    {
        bail!("the test fails this load");
    }
    let index = open_reader(&config.index_db())?;
    let personal = open_reader(&config.personal_db())?;
    let sources = config.indexed_sources();
    // The writer queues a doc after its commit, so the read below sees every doc queued so far
    lock(&slot.view).pending.clear();
    let mut snapshot = Snapshot::read(&index, &personal, &sources)?;
    loop {
        let ids = {
            let mut view = lock(&slot.view);
            if view.pending.is_empty() {
                let snapshot = Arc::new(snapshot);
                view.snapshot = Some(Arc::clone(&snapshot));
                return Ok(snapshot);
            }
            mem::take(&mut view.pending)
        };
        let mut changes = Vec::with_capacity(ids.len());
        for (db, id) in ids {
            let conn = match db {
                Db::Index => &index,
                Db::Personal => &personal,
            };
            changes.push((db, id, read_one(conn, db, id)?));
        }
        snapshot.apply(&changes, &sources);
        let docs: Vec<(Db, i64)> = changes.iter().map(|(db, id, _)| (*db, *id)).collect();
        snapshot.reread_links(&docs, &index, &personal)?;
    }
}

/// Starts a load on its own thread, unless one already runs
fn load_behind(slot: &Arc<Slot>, config: &Config) {
    if slot.behind.swap(true, Ordering::SeqCst) {
        return;
    }

    let for_thread = Arc::clone(slot);
    let config = config.clone();
    let spawned = thread::Builder::new()
        .name("brain-catalog".into())
        .spawn(move || {
            if let Err(err) = load(&for_thread, &config) {
                eprintln!("link catalog: {err:#}");
            }
            for_thread.behind.store(false, Ordering::SeqCst);
        });
    if let Err(err) = spawned {
        eprintln!("link catalog: spawn the load: {err:#}");
        slot.behind.store(false, Ordering::SeqCst);
    }
}

fn empty() -> Arc<Snapshot> {
    static EMPTY: OnceLock<Arc<Snapshot>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(Snapshot::empty())))
}

/// The snapshot as it stands, for a write that resolves links: ingest and a rename. With none
/// installed it loads one, or waits for the load that runs
pub fn get(config: &Config) -> Result<Arc<Snapshot>> {
    let slot = slot(&config.index_db())?;
    if let Some(snapshot) = installed(&slot) {
        return Ok(snapshot);
    }

    load(&slot, config)
}

/// The types of the keys in the notes `access` can read, with the config's overrides on top
pub fn types(config: &Config, access: &Access) -> Result<Types> {
    read(config)?.types(config, access)
}

/// The snapshot a page reads. Beside a writer it never loads: with none installed yet it starts a
/// load behind and answers with an empty snapshot, so links render unresolved and keys untyped. With no
/// writer in the process, as in the CLI, it loads
pub fn read(config: &Config) -> Result<Arc<Snapshot>> {
    let slot = slot(&config.index_db())?;
    if let Some(snapshot) = installed(&slot) {
        return Ok(snapshot);
    }

    if slot.kept.load(Ordering::SeqCst) {
        load_behind(&slot, config);
        return Ok(empty());
    }

    load(&slot, config)
}

/// The snapshot when one is installed, for a walk of the link graph that reads SQL without one
pub(crate) fn installed_at(config: &Config) -> Option<Arc<Snapshot>> {
    slot(&config.index_db())
        .ok()
        .and_then(|slot| installed(&slot))
}

/// Loads the snapshot behind the caller, so the first page after a start finds it
pub fn warm(config: &Config) {
    match slot(&config.index_db()) {
        Ok(slot) => load_behind(&slot, config),
        Err(err) => eprintln!("link catalog: {err:#}"),
    }
}

#[cfg(test)]
fn with_slot<T>(path: &Path, f: impl FnOnce(&Slot) -> T) -> Option<T> {
    let file = file_id(path)?;
    let slots = lock(SLOTS.get_or_init(Mutex::default));
    slots.get(&file).map(|slot| f(slot))
}

/// Builds of the snapshot of the index at `path`, the test hook for the rule that only a start loads
#[cfg(test)]
pub fn loads_of(path: &Path) -> u64 {
    with_slot(path, |slot| slot.loads.load(Ordering::Relaxed)).unwrap_or(0)
}

/// The view a write installs is the one a page reads, so a test can wait for a load behind
#[cfg(test)]
pub fn is_installed(path: &Path) -> bool {
    with_slot(path, |slot| installed(slot).is_some()).unwrap_or(false)
}

/// The most entries one write copied since the last call
#[cfg(test)]
pub fn take_copied(path: &Path) -> u64 {
    with_slot(path, |slot| slot.copied.swap(0, Ordering::Relaxed)).unwrap_or(0)
}

#[cfg(test)]
fn fail_loads(path: &Path, n: u64) {
    with_slot(path, |slot| slot.fail_loads.store(n, Ordering::SeqCst));
}

#[cfg(test)]
fn loading_behind(path: &Path) -> bool {
    with_slot(path, |slot| slot.behind.load(Ordering::SeqCst)).unwrap_or(false)
}

/// The ids of the docs a writer connection changed, filled by its update hook
pub type Changed = Arc<Mutex<BTreeSet<i64>>>;

pub fn note_change(changed: &Changed, rowid: i64) {
    lock(changed).insert(rowid);
}

/// The writer's side: it reads back each doc its commits changed and applies it to the snapshot
pub struct Keeper {
    slot: Option<Arc<Slot>>,
    /// None for a writer with no config, which drops the snapshot on a change instead
    config: Option<Config>,
    sources: Vec<Source>,
    index: Changed,
    personal: Changed,
}

impl Keeper {
    /// Takes over the snapshot of the index at `index_path`. It loads nothing here: `warm` or the
    /// first read loads it behind, so a command that never reads the catalog never pays for it
    pub fn open(config: Option<&Config>, index_path: &Path, changed: (Changed, Changed)) -> Self {
        let slot = match slot(index_path) {
            Ok(slot) => Some(slot),
            Err(err) => {
                eprintln!("link catalog: {err:#}");
                None
            }
        };
        if let Some(slot) = &slot {
            // The writer owns the view from here, a stale one from before it opened goes
            lock(&slot.view).snapshot = None;
            slot.kept.store(config.is_some(), Ordering::SeqCst);
        }
        let (index_changed, personal_changed) = changed;
        lock(&index_changed).clear();
        lock(&personal_changed).clear();
        Self {
            slot,
            config: config.cloned(),
            sources: config.map(Config::indexed_sources).unwrap_or_default(),
            index: index_changed,
            personal: personal_changed,
        }
    }

    /// Applies the docs changed since the last call. Runs outside any transaction, so it reads
    /// what committed, and a rolled back change reads back as it was
    pub fn refresh(&mut self, index: &Connection, personal: &Connection) {
        let mut ids = Vec::new();
        for (db, changed) in [(Db::Index, &self.index), (Db::Personal, &self.personal)] {
            ids.extend(
                mem::take(&mut *lock(changed))
                    .into_iter()
                    .map(|id| (db, id)),
            );
        }
        if ids.is_empty() {
            return;
        }

        let Some(slot) = &self.slot else {
            return;
        };
        let current = {
            let mut view = lock(&slot.view);
            if let (Some(snapshot), Some(_)) = (&view.snapshot, &self.config) {
                Arc::clone(snapshot)
            } else {
                view.snapshot = None;
                // A load that runs reads these again, one that starts later reads them anyway
                if let Err(TryLockError::WouldBlock) = slot.loading.try_lock() {
                    view.pending.extend(ids);
                }
                drop(view);
                if let Some(config) = &self.config {
                    load_behind(slot, config);
                }
                return;
            }
        };
        let Some(config) = &self.config else {
            return;
        };

        let docs = ids.clone();
        let mut changes = Vec::with_capacity(ids.len());
        for (db, id) in ids {
            let conn = match db {
                Db::Index => index,
                Db::Personal => personal,
            };
            match read_one(conn, db, id) {
                Ok(row) => changes.push((db, id, row)),
                Err(err) => {
                    eprintln!("link catalog: {err:#}");
                    // Pages fall back until the load behind installs a fresh snapshot
                    lock(&slot.view).snapshot = None;
                    load_behind(slot, config);
                    return;
                }
            }
        }
        // The installed snapshot still shares every shard, so only the shards a change touches copy
        let mut next = Snapshot::clone(&current);
        drop(current);
        let before = next.copied();
        next.apply(&changes, &self.sources);
        if let Err(err) = next.reread_links(&docs, index, personal) {
            eprintln!("link graph: {err:#}");
            lock(&slot.view).snapshot = None;
            load_behind(slot, config);
            return;
        }
        let copied = u64::try_from(next.copied() - before).unwrap_or(u64::MAX);
        slot.copied.fetch_max(copied, Ordering::Relaxed);
        lock(&slot.view).snapshot = Some(Arc::new(next));
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        if let Some(slot) = &self.slot {
            slot.kept.store(false, Ordering::SeqCst);
            lock(&slot.view).snapshot = None;
        }
    }
}

/// Link targets per catalog query, so a note with many links stays under the bound parameter limit
const CATALOG_CHUNK: usize = 200;

/// Every doc in both databases, keyed the ways a link can name it. A key several docs share
/// resolves to the first in load order, the index before personal and lower ids first
#[derive(Clone, Debug, PartialEq)]
#[expect(
    clippy::struct_field_names,
    reason = "each map is named by what it looks a doc up by"
)]
pub struct Catalog {
    by_key: Shards<String, BTreeSet<(u8, i64)>>,
    by_project_name: Shards<(String, String), BTreeSet<(u8, i64)>>,
    by_name: Shards<String, Vec<(Db, i64, String)>>,
    /// Lower case aliases from frontmatter, tried after every file name
    by_alias: Shards<String, Vec<(Db, i64, String)>>,
}

/// Joins a relative target to the folder of the doc path `from`. None when it climbs out of the root
pub fn join_rel(from: &str, target: &str) -> Option<String> {
    let target = target.split('#').next().unwrap_or_default();
    if target.is_empty() || target.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = from.split('/').collect();
    parts.pop();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = s
                .get(i + 1..i + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            i += 3;
            continue;
        }

        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The rows of both databases that a link to one of `targets` can resolve to, and no others
pub(crate) fn catalog_for(
    index: &Connection,
    personal: &Connection,
    config: &Config,
    targets: &HashSet<String>,
) -> Result<Catalog> {
    let mut catalog = Catalog::empty();
    if targets.is_empty() {
        return Ok(catalog);
    }

    // Every key, project name and file name of a path ends with the last part of the target. A
    // first match wins in `by_key`, so the rows go in in the order a full load reads them
    let targets: Vec<&String> = targets.iter().collect();
    let mut rows = BTreeMap::new();
    for part in targets.chunks(CATALOG_CHUNK) {
        let mut clauses = Vec::new();
        let mut args = Vec::new();
        for target in part {
            let last = target.rsplit('/').next().unwrap_or(target);
            clauses.push("path LIKE ? ESCAPE '\\' OR aliases LIKE ? ESCAPE '\\'");
            args.push(format!("%/{}%", like_escape(last)));
            args.push(format!("%{}%", like_escape(target)));
        }
        let filter = format!(" WHERE {}", clauses.join(" OR "));
        for (order, db, conn) in [(0, Db::Index, index), (1, Db::Personal, personal)] {
            for row in catalog_rows(conn, &filter, &args)? {
                rows.insert((order, row.0), (db, row));
            }
        }
    }
    let sources = config.indexed_sources();
    for (db, row) in rows.into_values() {
        catalog.add(db, row, &sources);
    }
    catalog.sort();
    Ok(catalog)
}

fn like_escape(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// The name part of a link target the catalog looks up, as `Catalog::resolve` trims it
pub(crate) fn lookup_target(target: &str) -> &str {
    let target = target.split('#').next().unwrap_or_default();
    target.trim().trim_end_matches(".md")
}

pub(crate) type CatalogRow = (i64, String, Option<String>, String);

fn catalog_rows(conn: &Connection, filter: &str, args: &[String]) -> Result<Vec<CatalogRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT id, path, project, aliases FROM docs{filter}"
    ))?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args), |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

impl Catalog {
    pub(crate) fn empty() -> Self {
        Self {
            by_key: Shards::new(),
            by_project_name: Shards::new(),
            by_name: Shards::new(),
            by_alias: Shards::new(),
        }
    }

    /// Entries copied out of shards an older snapshot shares
    pub(crate) fn copied(&self) -> usize {
        self.by_key.copied()
            + self.by_project_name.copied()
            + self.by_name.copied()
            + self.by_alias.copied()
    }

    pub(crate) fn add(&mut self, db: Db, row: CatalogRow, sources: &[Source]) {
        let (id, path, project, aliases) = row;
        let at = (db_order(db), id);
        for alias in alias_keys(&aliases) {
            self.by_alias.or_default(alias).push((db, id, path.clone()));
        }
        for key in keys_for(&path, sources) {
            self.by_key.or_default(key).insert(at);
        }
        let name = stem(&path);
        if let Some(project) = project.as_deref() {
            self.by_project_name
                .or_default((project.to_string(), name.clone()))
                .insert(at);
        }
        self.by_name.or_default(name).push((db, id, path));
    }

    /// Adds one doc to a sorted catalog
    pub(crate) fn insert(&mut self, db: Db, row: CatalogRow, sources: &[Source]) {
        let name = stem(&row.1);
        let aliases = alias_keys(&row.3);
        self.add(db, row, sources);
        if let Some(entries) = self.by_name.get_mut(&name) {
            sort_entries(entries);
        }
        for alias in aliases {
            if let Some(entries) = self.by_alias.get_mut(&alias) {
                sort_entries(entries);
            }
        }
    }

    /// Takes out the doc `row` added
    pub(crate) fn remove(&mut self, db: Db, row: &CatalogRow, sources: &[Source]) {
        let (id, path, project, aliases) = row;
        let at = (db_order(db), *id);
        let drop_entry = |entries: &mut Vec<(Db, i64, String)>| {
            entries.retain(|entry| (entry.0, entry.1) != (db, *id));
            !entries.is_empty()
        };
        for alias in alias_keys(aliases) {
            if let Some(entries) = self.by_alias.get_mut(&alias)
                && !drop_entry(entries)
            {
                self.by_alias.remove(&alias);
            }
        }
        for key in keys_for(path, sources) {
            if let Some(ids) = self.by_key.get_mut(&key)
                && ids.remove(&at)
                && ids.is_empty()
            {
                self.by_key.remove(&key);
            }
        }
        let name = stem(path);
        if let Some(project) = project.as_deref() {
            let key = (project.to_string(), name.clone());
            if let Some(ids) = self.by_project_name.get_mut(&key)
                && ids.remove(&at)
                && ids.is_empty()
            {
                self.by_project_name.remove(&key);
            }
        }
        if let Some(entries) = self.by_name.get_mut(&name)
            && !drop_entry(entries)
        {
            self.by_name.remove(&name);
        }
    }

    pub(crate) fn sort(&mut self) {
        self.by_name.for_each_mut(|entries| sort_entries(entries));
        self.by_alias.for_each_mut(|entries| sort_entries(entries));
    }

    /// Resolves a link in the doc at `from`. A markdown link is tried relative to that doc first
    pub fn resolve_from(&self, from: &str, target: &str, kind: LinkKind) -> Option<(Db, i64)> {
        if kind == LinkKind::Markdown
            && let Some(joined) = join_rel(from, &percent_decode(target))
            && let Some(hit) = self.resolve(&joined)
        {
            return Some(hit);
        }
        self.resolve(target)
    }

    pub(crate) fn resolve(&self, target: &str) -> Option<(Db, i64)> {
        let target = target.split('#').next().unwrap_or_default();
        let target = target.trim().trim_end_matches(".md");
        if target.is_empty() {
            return None;
        }
        if let Some(hit) = self.by_key.get(target).and_then(first) {
            return Some(hit);
        }
        if let Some((project, name)) = split_project_name(target)
            && let Some(hit) = self
                .by_project_name
                .get(&(project.to_string(), name.to_string()))
                .and_then(first)
        {
            return Some(hit);
        }
        self.by_name
            .get(target)
            .or_else(|| self.by_alias.get(&target.to_lowercase()))
            .and_then(|hits| hits.first().map(|hit| (hit.0, hit.1)))
    }
}

fn db_order(db: Db) -> u8 {
    match db {
        Db::Index => 0,
        Db::Personal => 1,
    }
}

fn first(ids: &BTreeSet<(u8, i64)>) -> Option<(Db, i64)> {
    let &(order, id) = ids.first()?;
    Some((if order == 0 { Db::Index } else { Db::Personal }, id))
}

fn alias_keys(aliases: &str) -> Vec<String> {
    let aliases: Vec<String> = serde_json::from_str(aliases).unwrap_or_default();
    aliases.iter().map(|alias| alias.to_lowercase()).collect()
}

/// Vault notes first, then by path
fn sort_entries(entries: &mut [(Db, i64, String)]) {
    entries.sort_by(|a, b| {
        let a_vault = a.2.starts_with("vault/");
        let b_vault = b.2.starts_with("vault/");
        b_vault.cmp(&a_vault).then_with(|| a.2.cmp(&b.2))
    });
}

fn keys_for(path: &str, sources: &[Source]) -> Vec<String> {
    let mut keys = Vec::new();
    push_key(&mut keys, path);
    if let Some((source_name, rel)) = path.split_once('/') {
        push_key(&mut keys, rel);
        if let Some(source) = sources.iter().find(|source| source.name == source_name)
            && let Some(base) = source.path.file_name()
        {
            push_key(&mut keys, &format!("{}/{}", base.to_string_lossy(), rel));
        }
    }
    keys
}

fn push_key(keys: &mut Vec<String>, key: &str) {
    let key = key.trim_end_matches(".md").to_string();
    if !key.is_empty() && !keys.contains(&key) {
        keys.push(key);
    }
}

fn split_project_name(target: &str) -> Option<(&str, &str)> {
    let (project, name) = target.split_once('/')?;
    if project.is_empty() || name.is_empty() || name.contains('/') {
        None
    } else {
        Some((project, name))
    }
}

pub(crate) fn stem(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
        .to_string()
}

pub(crate) fn resolve_links(from: &str, links: &[Link], catalog: &Catalog) -> Vec<graph::Link> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for link in links {
        if link.kind != LinkKind::Wiki && is_external(&link.target) {
            continue;
        }
        let dst = match catalog.resolve_from(from, &link.target, link.kind) {
            Some((db, id)) => resolved_dst(db, id),
            None => broken_dst(&link.target),
        };
        if seen.insert(dst.clone()) {
            out.push(graph::Link {
                dst,
                embed: link.embed,
            });
        } else if link.embed
            && let Some(row) = out.iter_mut().find(|row| row.dst == dst)
        {
            row.embed = true;
        }
    }
    out
}

pub(crate) fn is_external(target: &str) -> bool {
    target.contains("://") || target.starts_with("mailto:")
}

pub fn resolved_dst(db: Db, id: i64) -> String {
    format!("{}:{id}", db.as_str())
}

pub fn broken_dst(target: &str) -> String {
    format!("broken:{target}")
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::store::db::{Doc, Writer};
    use crate::store::sqlite;
    use crate::text::props::Props;
    use crate::{config, read::search, upkeep::ingest};

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn config(dir: &Path) -> Config {
        let vault = dir.join("vault");
        let data = dir.join("data");
        config::parse(&format!(
            "vault = \"{vault}\"\ndata_dir = \"{data}\"\n[[sources]]\nname = \"vault\"\npath = \"{vault}\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n",
            vault = vault.display(),
            data = data.display(),
        ))
        .unwrap()
    }

    fn doc(path: &str, rating: usize) -> Doc {
        Doc {
            path: path.into(),
            hash: "h".into(),
            rev: 1,
            title: "Title".into(),
            doc_type: "doc".into(),
            scope: "global".into(),
            project: None,
            status: "active".into(),
            created: None,
            updated: None,
            agent: None,
            source: None,
            name: None,
            always: false,
            props: Props {
                json: format!("{{\"rating\":{rating}}}"),
                aliases: Vec::new(),
            },
        }
    }

    fn wait_for(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting: {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn full_read(config: &Config) -> Snapshot {
        let index = open_reader(&config.index_db()).unwrap();
        let personal = open_reader(&config.personal_db()).unwrap();
        Snapshot::read(&index, &personal, &config.indexed_sources()).unwrap()
    }

    #[test]
    fn writes_beside_held_pages_copy_a_few_shards_and_never_the_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let writer = Writer::spawn_configured(&config, None, None, None).unwrap();
        let index = config.index_db();
        get(&config).unwrap();
        for at in 0..1000 {
            writer
                .upsert_doc(
                    Db::Index,
                    doc(&format!("vault/a{at}.md"), at),
                    vec![],
                    vec![],
                )
                .unwrap();
        }
        take_copied(&index);
        let loads = loads_of(&index);

        let access = Access::all();
        let page = crate::serve::render::DocLinks::new(&config, &access, "vault/a0.md").unwrap();
        let mut held = Vec::new();
        for at in 0..1000 {
            // A page opens before every write and stays open, as on a busy UI
            held.push(read(&config).unwrap());
            writer
                .upsert_doc(
                    Db::Index,
                    doc(&format!("vault/b{at}.md"), at),
                    vec![],
                    vec![],
                )
                .unwrap();
        }
        // A round trip lands after the last write's refresh
        writer.get_key("none").unwrap();
        let copied = take_copied(&index);
        assert!(
            copied > 0 && copied < 2000 / 8,
            "one write copied {copied} entries of a 2,000 doc snapshot"
        );
        assert_eq!(loads_of(&index), loads, "a write loaded the snapshot");
        assert_eq!(*get(&config).unwrap(), full_read(&config));
        drop((page, held));
    }

    #[test]
    fn a_page_never_loads_beside_the_writer_and_the_writer_reload_installs_the_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        write(&config.vault.join("a.md"), "See [[b]].\n");
        write(&config.vault.join("b.md"), "B.\n");
        ingest::run(&config).unwrap();
        let index = config.index_db();

        let writer = Writer::spawn_configured(&config, None, None, None).unwrap();
        fail_loads(&index, u64::MAX);
        warm(&config);
        wait_for("the failed open load", || !loading_behind(&index));
        assert!(!is_installed(&index));

        // A failing load inline would turn this into an error
        let page = read(&config).unwrap();
        let resolve = |snapshot: &Snapshot, target| {
            snapshot.resolve_from("vault/a.md", target, crate::LinkKind::Wiki)
        };
        assert_eq!(
            resolve(&page, "b"),
            None,
            "the page falls back to unresolved links"
        );
        let access = Access::all();
        crate::serve::render::DocLinks::new(&config, &access, "vault/a.md").unwrap();
        types(&config, &access).unwrap();
        wait_for("the page's load behind", || !loading_behind(&index));
        assert!(!is_installed(&index));

        fail_loads(&index, 0);
        writer
            .upsert_doc(Db::Index, doc("vault/c.md", 1), vec![], vec![])
            .unwrap();
        wait_for("the writer's reload", || is_installed(&index));
        let kept = read(&config).unwrap();
        assert!(resolve(&kept, "b").is_some());
        assert!(resolve(&kept, "c").is_some());
        writer.get_key("none").unwrap();
        wait_for("the reload", || !loading_behind(&index));
        assert_eq!(*get(&config).unwrap(), full_read(&config));
    }

    #[test]
    fn writes_keep_the_snapshot_equal_to_a_full_load() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let vault = config.vault.clone();
        write(
            &vault.join("a.md"),
            "---\naliases: [First]\nrating: 4\n---\n\nSee [[b]].\n",
        );
        write(&vault.join("b.md"), "---\ndue: 2026-11-02\n---\n\nB.\n");
        write(
            &vault.join("projects/shop/b.md"),
            "---\nproject: shop\nscope: project\n---\n\nB in shop.\n",
        );
        let writer = Writer::spawn_configured(&config, None, None, None).unwrap();
        ingest::ingest(&config, &writer).unwrap();
        let built = loads_of(&config.index_db());

        write(
            &vault.join("a.md"),
            "---\naliases: [Second]\nrating: four\n---\n\nSee [[b]].\n",
        );
        fs::remove_file(vault.join("b.md")).unwrap();
        write(&vault.join("c.md"), "---\nflag: true\n---\n\nC.\n");
        ingest::ingest(&config, &writer).unwrap();

        let kept = get(&config).unwrap();
        assert_eq!(loads_of(&config.index_db()), built);
        assert_eq!(*kept, full_read(&config));
        let index = open_reader(&config.index_db()).unwrap();
        let types = kept.types(&config, &Access::all()).unwrap();
        assert_eq!(types.get("rating"), Some(&PropType::Text));
        assert_eq!(types.get("flag"), Some(&PropType::Checkbox));
        assert_eq!(types.get("due"), None);
        let a: i64 = index
            .query_row("SELECT id FROM docs WHERE path = 'vault/a.md'", [], |row| {
                row.get(0)
            })
            .unwrap();
        let resolve = |target| kept.resolve_from("vault/c.md", target, crate::LinkKind::Wiki);
        assert_eq!(resolve("second"), Some((Db::Index, a)));
        assert_eq!(resolve("first"), None);
        assert!(
            resolve("b").is_some(),
            "b resolves to the shop note once the global one is gone"
        );
    }

    #[test]
    fn a_link_write_shows_in_the_snapshot_read_right_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let vault = config.vault.clone();
        write(&vault.join("a.md"), "A.\n");
        write(&vault.join("c.md"), "C.\n");
        let writer = Writer::spawn_configured(&config, None, None, None).unwrap();
        ingest::ingest(&config, &writer).unwrap();
        let index = open_reader(&config.index_db()).unwrap();
        let id = |path: &str| -> i64 {
            index
                .query_row("SELECT id FROM docs WHERE path = ?1", [path], |row| {
                    row.get(0)
                })
                .unwrap()
        };
        let (a, c) = (id("vault/a.md"), id("vault/c.md"));
        get(&config).unwrap();

        // The reply comes before the next command, so a refresh after it leaves this read a window
        for round in 0..200 {
            let linked = round % 2 == 0;
            let links = if linked {
                vec![graph::Link {
                    dst: format!("index:{c}"),
                    embed: false,
                }]
            } else {
                Vec::new()
            };
            writer.set_links(Db::Index, a, links).unwrap();
            let srcs: Vec<i64> = get(&config)
                .unwrap()
                .backlinks(Db::Index, c)
                .iter()
                .map(|(_, src, _)| *src)
                .collect();
            assert_eq!(srcs.contains(&a), linked, "round {round}: {srcs:?}");
        }
    }

    #[test]
    fn the_link_graph_answers_backlinks_and_ranks_like_sql_and_a_write_shows_in_the_next_snapshot()
    {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let vault = config.vault.clone();
        write(&vault.join("a.md"), "See [[c]] and [[b]].\n");
        write(&vault.join("b.md"), "Shows ![[c]].\n");
        write(&vault.join("c.md"), "Back to [[a]] and [[c]].\n");
        let writer = Writer::spawn_configured(&config, None, None, None).unwrap();
        ingest::ingest(&config, &writer).unwrap();
        let index = open_reader(&config.index_db()).unwrap();
        let id = |path: &str| -> i64 {
            index
                .query_row("SELECT id FROM docs WHERE path = ?1", [path], |row| {
                    row.get(0)
                })
                .unwrap()
        };
        let sql = |dst: i64| -> Vec<(Db, i64, bool)> {
            let mut stmt = index
                .prepare("SELECT src, kind FROM links WHERE dst = ?1 ORDER BY src")
                .unwrap();
            stmt.query_map([format!("index:{dst}")], |row| {
                Ok((Db::Index, row.get(0)?, row.get::<_, String>(1)? == "embed"))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        };
        let c = id("vault/c.md");
        let before = get(&config).unwrap();
        let loads = loads_of(&config.index_db());
        let walked = before.backlinks(Db::Index, c);
        assert_eq!(walked, sql(c), "backlinks of c");
        assert_eq!(
            walked.len(),
            3,
            "a, b as an embed, and c itself: {walked:?}"
        );

        let mut conns = HashMap::new();
        conns.insert(Db::Index, sqlite::reader(&config.index_db()).unwrap());
        let want = search::pagerank(&search::link_edges(&conns).unwrap());
        let both = [Db::Index, Db::Personal];
        let max = want.values().copied().fold(0.0, f64::max);
        for (node, rank) in &want {
            let (got, got_max) = before.link_rank(node.0, node.1, &both);
            assert!((got - rank).abs() < 1e-12, "{node:?}: {got} != {rank}");
            assert!((got_max - max).abs() < 1e-12, "max {got_max} != {max}");
        }

        write(&vault.join("a.md"), "No links now.\n");
        write(&vault.join("d.md"), "Also [[c]].\n");
        ingest::ingest(&config, &writer).unwrap();
        let after = get(&config).unwrap();
        let walked = after.backlinks(Db::Index, c);
        assert_eq!(walked, sql(c), "backlinks of c after the write");
        let srcs: Vec<i64> = walked.iter().map(|(_, src, _)| *src).collect();
        assert!(srcs.contains(&id("vault/d.md")), "the new link: {srcs:?}");
        assert!(
            !srcs.contains(&id("vault/a.md")),
            "the dropped link: {srcs:?}"
        );
        assert_eq!(
            before.backlinks(Db::Index, c).len(),
            3,
            "a snapshot a reader holds stands"
        );
        assert_eq!(
            loads_of(&config.index_db()),
            loads,
            "patched, never loaded again"
        );
        assert_eq!(*after, full_read(&config), "equal to a full load");
    }
}
