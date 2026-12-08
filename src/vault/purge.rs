//! `brain purge` and `POST /api/admin/purge`: removes one note or one session for good. Owner
//! only, and never an MCP tool

use std::cmp::Reverse;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::{error, fmt};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::config::{Config, SESSIONS};
use crate::store::catalog::{broken_dst, resolved_dst};
use crate::store::db::{Apply, ApplyCx, ApplyOut, Writer, Written, move_dst};
use crate::store::errors::{BadQuery, DocMissing};
use crate::store::sqlite::{Db, open_reader};
use crate::text::fsio::atomic_write;
use crate::vault::session::{CHECKPOINT_SOURCE, SKIPPED_HASH, external_id};
use crate::vault::write::{Conflict, doc_id, log_ledger, parse_doc_id};

/// The ledger kind of a purge line, which `brain restore` also reads
pub const LEDGER_KIND: &str = "purge";

/// The note sits in a source brain may not write
#[derive(Debug)]
pub struct Refused(pub String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl error::Error for Refused {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Note,
    Session,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Note => "note",
            Self::Session => "session",
        }
    }
}

/// What a purge of one target removes
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub id: String,
    pub path: String,
    pub file: PathBuf,
    pub title: String,
    pub scope: String,
    pub project: Option<String>,
    pub kind: Kind,
    pub chunks: i64,
    pub rev: i64,
    /// Notes written from this session, which a purge of the session leaves in place
    #[serde(default)]
    pub derived: Vec<String>,
    /// The git repository that holds the file's past versions
    #[serde(default)]
    pub history: Option<PathBuf>,
}

/// `POST /api/admin/purge`. Without `confirm` it only answers the plan. `confirm` must name the
/// id or the path the plan answered, and `rev` its rev
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PurgeReq {
    pub target: String,
    #[serde(default)]
    pub confirm: Option<String>,
    #[serde(default)]
    pub rev: Option<i64>,
}

/// The answer of the route: the plan, and whether it ran
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Purged {
    pub plan: Plan,
    pub purged: bool,
}

struct PurgeJob {
    req: PurgeReq,
    client: String,
    done: Arc<Mutex<Option<Plan>>>,
}

impl Apply for PurgeJob {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        match purge_in(cx, &self.req, &self.client) {
            Ok(plan) => {
                let written = Written {
                    id: plan.id.clone(),
                    path: plan.path.clone(),
                    rev: plan.rev,
                    status: "purged".into(),
                    scope: plan.scope.clone(),
                    project: plan.project.clone(),
                    superseded: Vec::new(),
                };
                *self.done.lock().unwrap_or_else(PoisonError::into_inner) = Some(plan);
                ApplyOut {
                    result: Ok(written),
                    embeds: Vec::new(),
                    changed: true,
                }
            }
            Err(err) => ApplyOut {
                result: Err(err),
                embeds: Vec::new(),
                changed: false,
            },
        }
    }
}

/// What a purge of `target` would remove, read beside a running writer
pub fn plan(config: &Config, target: &str) -> Result<Plan> {
    let index = open_reader(&config.index_db())?;
    let personal = open_reader(&config.personal_db())?;
    plan_on(config, &index, &personal, target)
}

/// The route: the plan alone without `confirm`, else the purge in one writer job
pub fn run(config: &Config, writer: &Writer, req: PurgeReq, client: &str) -> Result<Purged> {
    if req.confirm.is_none() {
        return Ok(Purged {
            plan: plan(config, &req.target)?,
            purged: false,
        });
    }

    let done = Arc::new(Mutex::new(None));
    writer.apply(Box::new(PurgeJob {
        req,
        client: client.to_string(),
        done: Arc::clone(&done),
    }))?;
    let plan = done
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .context("the purge job returned no plan")?;
    Ok(Purged { plan, purged: true })
}

/// What a purge cannot reach, printed after every purge
pub fn unreached(plan: &Plan) -> Vec<String> {
    let mut out = Vec::new();
    match &plan.history {
        Some(repo) => {
            let rel = plan
                .file
                .strip_prefix(repo)
                .unwrap_or(&plan.file)
                .display()
                .to_string();
            out.push(format!(
                "The git history of {} still holds {rel}. brain does not rewrite it. To remove it by hand, stop brain, then run `git -C {} filter-repo --invert-paths --path '{rel}'` (git-filter-repo is a separate install), and push the rewritten history with `git push --force --all` to every remote",
                repo.display(),
                repo.display()
            ));
        }
        None if plan.kind == Kind::Session => out.push(
            "The agent's own session file on the machine that ran it still holds the session. A reindex forgets the purge, and the collector then sends the session again, so delete that file too".into(),
        ),
        None => {}
    }
    if !plan.derived.is_empty() {
        out.push(format!(
            "Notes written from this session stay: {}. Purge each one that holds the content",
            plan.derived.join(", ")
        ));
    }
    out.push(
        "Backups still hold it: the Litestream copy of the index, any copy of the vault and its remote".into(),
    );
    out.push("A client that already read it keeps what it read".into());
    out
}

fn plan_on(
    config: &Config,
    index: &Connection,
    personal: &Connection,
    target: &str,
) -> Result<Plan> {
    let (db, id) = resolve(config, index, personal, target)?;
    let conn = match db {
        Db::Index => index,
        Db::Personal => personal,
    };
    let row = conn
        .query_row(
            "SELECT path, title, scope, project, rev FROM docs WHERE id = ?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| DocMissing(target.to_string()))?;
    let (path, title, scope, project, rev) = row;
    let (kind, file) = purgeable(config, &path)?;
    let chunks = conn.query_row(
        "SELECT COUNT(*) FROM chunks WHERE doc_id = ?1",
        [id],
        |row| row.get(0),
    )?;
    let derived = match session_key(&path) {
        Some((agent, session)) if kind == Kind::Session => {
            derived_notes(index, personal, &format!("{agent}:session/{session}"))?
        }
        _ => Vec::new(),
    };
    let history = match kind {
        Kind::Note => git_repo(&file),
        Kind::Session => None,
    };
    Ok(Plan {
        id: doc_id(db, id),
        path,
        file,
        title,
        scope,
        project,
        kind,
        chunks,
        rev,
        derived,
        history,
    })
}

/**
 * A doc id such as `index:12`, a doc path such as `vault/global/x.md`, an absolute file path in a
 * source, or a session id. A target that names more than one doc is refused
 **/
fn resolve(
    config: &Config,
    index: &Connection,
    personal: &Connection,
    target: &str,
) -> Result<(Db, i64)> {
    let target = target.trim();
    if let Ok((db, id)) = parse_doc_id(target) {
        let conn = match db {
            Db::Index => index,
            Db::Personal => personal,
        };
        let found = conn
            .query_row("SELECT 1 FROM docs WHERE id = ?1", [id], |_| Ok(()))
            .optional()?;
        return match found {
            Some(()) => Ok((db, id)),
            None => Err(DocMissing(target.to_string()).into()),
        };
    }

    let path = file_doc_path(config, Path::new(target)).unwrap_or_else(|| target.to_string());
    let mut found = by_path(index, personal, &path)?;
    if found.is_empty() {
        found = by_session(index, personal, target)?;
    }
    match found.as_slice() {
        [] => Err(DocMissing(target.to_string()).into()),
        [one] => Ok(*one),
        many => Err(BadQuery(format!(
            "{target} names {} docs: {}. Purge one by its id",
            many.len(),
            many.iter()
                .map(|(db, id)| doc_id(*db, *id))
                .collect::<Vec<_>>()
                .join(", ")
        ))
        .into()),
    }
}

/// The doc path of an absolute file inside an indexed source
fn file_doc_path(config: &Config, file: &Path) -> Option<String> {
    if !file.is_absolute() {
        return None;
    }

    let mut sources = config.indexed_sources();
    // A source nested in another, such as one folder of the vault, owns the files under it
    sources.sort_by_key(|source| Reverse(source.path.components().count()));
    sources
        .iter()
        .find(|source| file.starts_with(&source.path))
        .map(|source| format!("{}/{}", source.name, source.rel(file)))
}

fn by_path(index: &Connection, personal: &Connection, path: &str) -> Result<Vec<(Db, i64)>> {
    let mut out = Vec::new();
    for (db, conn) in [(Db::Index, index), (Db::Personal, personal)] {
        let id: Option<i64> = conn
            .query_row("SELECT id FROM docs WHERE path = ?1", [path], |row| {
                row.get(0)
            })
            .optional()?;
        out.extend(id.map(|id| (db, id)));
    }
    Ok(out)
}

/// A session by its id, or by `agent:id` as the collector names it
fn by_session(index: &Connection, personal: &Connection, target: &str) -> Result<Vec<(Db, i64)>> {
    let (agent, id) = target.split_once(':').unwrap_or(("*", target));
    let plain = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    if !plain(id) || (agent != "*" && !plain(agent)) {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    // A configured agent's sessions may be in the personal scope, which has its own database
    for (db, conn) in [(Db::Index, index), (Db::Personal, personal)] {
        let mut stmt = conn.prepare("SELECT id FROM docs WHERE path GLOB ?1 ORDER BY id")?;
        let rows = stmt.query_map([format!("{SESSIONS}/{agent}/*/{id}.md")], |row| row.get(0))?;
        for id in rows {
            out.push((db, id?));
        }
    }
    Ok(out)
}

/**
 * The kind of the doc at `path` and its file, or `Refused` when brain may not write its source. A
 * session archive in `raw/` is brain's own, a vault source and a `ui_writable` source take the
 * owner's purge, and any other external source is read-only to brain
 **/
fn purgeable(config: &Config, path: &str) -> Result<(Kind, PathBuf)> {
    let (name, rel) = path.split_once('/').context("doc path has no source")?;
    if rel
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(BadQuery(format!("{path} is not a plain path")).into());
    }

    let source = config
        .source_named(name)
        .with_context(|| format!("unknown source {name}"))?;
    let file = source.path.join(rel);
    if name == SESSIONS && source.path == config.raw_dir() {
        return Ok((Kind::Session, file));
    }

    let in_vault = !source.read_only && file.starts_with(&config.vault);
    if in_vault || source.ui_writable {
        return Ok((Kind::Note, file));
    }

    Err(Refused(format!(
        "{path} is in the source {name}, which brain never writes. Delete {} in that source, and the next pass drops it from the index",
        file.display()
    ))
    .into())
}

/// The agent and session id of a session archive path, `sessions/<agent>/<month>/<id>.md`
fn session_key(path: &str) -> Option<(&str, &str)> {
    let mut parts = path.split('/');
    let (Some(SESSIONS), Some(agent), Some(_), Some(file), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return None;
    };
    Some((agent, file.strip_suffix(".md")?))
}

fn derived_notes(index: &Connection, personal: &Connection, source: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for (db, conn) in [(Db::Index, index), (Db::Personal, personal)] {
        let mut stmt = conn.prepare("SELECT id FROM docs WHERE source = ?1 ORDER BY id")?;
        for id in stmt.query_map([source], |row| row.get::<_, i64>(0))? {
            out.push(doc_id(db, id?));
        }
    }
    Ok(out)
}

/// The nearest folder above `file` that holds a `.git`
fn git_repo(file: &Path) -> Option<PathBuf> {
    file.ancestors()
        .skip(1)
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}

/**
 * Removes the file, then commits the transaction that deletes the rows. A crash between the two
 * leaves rows whose file is gone, which the next pass deletes, while the other order leaves a file
 * whose rows are gone, which the next pass indexes again. A failed commit puts the file back
 **/
fn purge_in(cx: &ApplyCx<'_>, req: &PurgeReq, client: &str) -> Result<Plan> {
    let config = cx.config.context("writer has no vault")?;
    let plan = plan_on(config, cx.index, cx.personal, &req.target)?;
    let confirm = req.confirm.as_deref().map(str::trim).unwrap_or_default();
    if confirm != plan.id && confirm != plan.path {
        return Err(BadQuery(format!(
            "confirm must name {} or {}, the doc {} resolves to",
            plan.id, plan.path, req.target
        ))
        .into());
    }
    if let Some(rev) = req.rev
        && rev != plan.rev
    {
        return Err(Conflict { rev: plan.rev }.into());
    }

    let (db, id) = parse_doc_id(&plan.id)?;
    let (own, other) = match db {
        Db::Index => (cx.index, cx.personal),
        Db::Personal => (cx.personal, cx.index),
    };
    let tx = own.unchecked_transaction()?;
    let extra = other.unchecked_transaction()?;
    delete_rows(&tx, &extra, db, id, &plan, client)?;

    let before = match fs::read(&plan.file) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => return Err(err).with_context(|| format!("read {}", plan.file.display())),
    };
    if before.is_some() {
        fs::remove_file(&plan.file).with_context(|| format!("remove {}", plan.file.display()))?;
        if let Some(dir) = plan.file.parent()
            && let Ok(dir) = File::open(dir)
        {
            let _ = dir.sync_all();
        }
    }
    if let Err(err) = tx.commit() {
        if let Some(bytes) = &before {
            atomic_write(&plan.file, bytes)?;
        }
        return Err(err.into());
    }
    // The doc is gone. A link the other file still holds to its id turns broken on the next pass
    extra.commit()?;
    Ok(plan)
}

/**
 * Deletes the doc row. Its triggers delete the chunks, which take their full-text rows, and the
 * cascades take the vectors, links, tasks, tags and properties. The writer's hooks drop the vectors
 * from memory and the doc from the catalog once the commit lands
 **/
fn delete_rows(
    tx: &Transaction<'_>,
    extra: &Transaction<'_>,
    db: Db,
    id: i64,
    plan: &Plan,
    client: &str,
) -> Result<()> {
    tx.execute("DELETE FROM docs WHERE id = ?1", [id])?;
    let (from, to) = (resolved_dst(db, id), broken_dst(&plan.path));
    move_dst(tx, &from, &to)?;
    move_dst(extra, &from, &to)?;
    for conn in [&**tx, &**extra] {
        conn.execute("DELETE FROM uses WHERE path = ?1", [&plan.path])?;
    }
    if plan.kind == Kind::Session
        && let Some((agent, session)) = session_key(&plan.path)
    {
        // The collector skips a session marked ignored, so it does not send the purged one again
        let conn: &Connection = if db == Db::Index { tx } else { extra };
        conn.execute(
            "UPDATE checkpoints SET hash = ?1 WHERE source = ?2 AND external_id = ?3",
            params![SKIPPED_HASH, CHECKPOINT_SOURCE, external_id(agent, session)],
        )?;
    }
    log_ledger(
        tx,
        LEDGER_KIND,
        &plan.path,
        &serde_json::json!({
            "id": plan.id,
            "path": plan.path,
            "kind": plan.kind.as_str(),
            "client": client,
        })
        .to_string(),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::config;
    use crate::ml::device::Device;
    use crate::ml::embed::HashEmbedder;
    use crate::read::search::search_with;
    use crate::store::acl::Access;
    use crate::store::filters::Filters;
    use crate::store::vector;
    use crate::testing::NO_WAIT;
    use crate::upkeep::decay;
    use crate::upkeep::ingest::{self, Missing};

    /// Only the purged note holds this word
    const WORD: &str = "zorbaquill";
    const TITLE: &str = "Velvetmoth ledger";

    struct Tree {
        _dir: tempfile::TempDir,
        config: Config,
        notes: PathBuf,
    }

    impl Tree {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let vault = dir.path().join("vault");
            let notes = dir.path().join("notes");
            let data = dir.path().join("data");
            write(
                &vault.join("global/gone.md"),
                &format!("---\ntitle: {TITLE}\nscope: global\n---\n\nThe {WORD} code sits here.\n"),
            );
            write(
                &vault.join("global/stay.md"),
                "---\ntitle: Stays\nscope: global\n---\n\nThis links [[gone]] and stays.\n",
            );
            write(
                &notes.join("journal/theirs.md"),
                "---\ntitle: Theirs\nscope: global\n---\n\nexternalword lives in another tool.\n",
            );
            write(
                &data.join("raw/claude/2026-11/sess-1.md"),
                "---\nname: sess-1\ntitle: session one\ntype: session\nscope: project\nproject: shop\nstatus: active\nagent: claude\n---\n\n# session one\n\n## user\n\nsessionword quokkaflint was said here\n",
            );
            let config = config::parse(&format!(
                r#"
                vault = "{vault}"
                data_dir = "{data}"
                [[sources]]
                name = "vault"
                path = "{vault}"
                glob = "**/*.md"
                scope = "global"
                read_only = false
                [[sources]]
                name = "notes"
                path = "{notes}"
                glob = "**/*.md"
                scope = "global"
                read_only = true
                "#,
                vault = vault.display(),
                notes = notes.display(),
                data = data.display(),
            ))
            .unwrap();
            Self {
                _dir: dir,
                config,
                notes,
            }
        }

        fn writer(&self) -> Writer {
            let writer = Writer::spawn_configured(
                &self.config,
                Some(Box::new(HashEmbedder::new("test-model", 16, Device::Cpu))),
                None,
                None,
            )
            .unwrap();
            ingest::ingest(&self.config, &writer).unwrap();
            writer
        }

        fn count(&self, sql: &str, arg: &str) -> i64 {
            open_reader(&self.config.index_db())
                .unwrap()
                .query_row(sql, [arg], |row| row.get(0))
                .unwrap()
        }

        fn chunk_ids(&self, path: &str) -> Vec<i64> {
            let conn = open_reader(&self.config.index_db()).unwrap();
            let mut stmt = conn
                .prepare(
                    "SELECT c.id FROM chunks c JOIN docs d ON d.id = c.doc_id WHERE d.path = ?1",
                )
                .unwrap();
            stmt.query_map([path], |row| row.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        }

        fn hits(&self, writer: &Writer, query: &str) -> Vec<String> {
            search_with(
                &self.config,
                writer,
                query,
                &Filters::default(),
                &Access::all(),
            )
            .unwrap()
            .hits
            .into_iter()
            .map(|hit| hit.path)
            .collect()
        }
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn confirmed(target: &str, confirm: &str) -> PurgeReq {
        PurgeReq {
            target: target.into(),
            confirm: Some(confirm.into()),
            rev: None,
        }
    }

    /// The nearest chunks to `vector`, once the in-memory store holds every vector of the index
    fn nearest(tree: &Tree, vector: &[i8]) -> Vec<i64> {
        vector::knn(
            &tree.config.index_db(),
            vector,
            &Filters::default(),
            &Access::all(),
            50,
        )
        .unwrap()
        .unwrap_or_default()
        .into_iter()
        .map(|found| found.chunk_id)
        .collect()
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + NO_WAIT;
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_purged_note_leaves_no_keyword_trigram_or_vector_hit_and_one_ledger_line() {
        let tree = Tree::new();
        let writer = tree.writer();
        let path = "vault/global/gone.md";
        let ids = tree.chunk_ids(path);
        assert_ne!(ids, Vec::<i64>::new());
        let mut stored = HashMap::new();
        wait_until("the vectors of the note load", || {
            stored = vector::chunk_vectors(&tree.config.index_db(), &ids).unwrap();
            stored.len() == ids.len()
        });
        let vector = stored.values().next().unwrap().clone();
        assert!(
            nearest(&tree, &vector).contains(&ids[0]),
            "the vector finds the note"
        );
        assert!(tree.hits(&writer, WORD).contains(&path.to_string()));

        let plan = plan(&tree.config, path).unwrap();
        assert_eq!(plan.kind, Kind::Note);
        assert_eq!(plan.title, TITLE);
        assert_eq!(plan.chunks, i64::try_from(ids.len()).unwrap());
        assert_eq!(plan.history, None);
        let done = run(&tree.config, &writer, confirmed(path, &plan.id), "owner").unwrap();
        assert!(done.purged);

        assert!(!tree.config.vault.join("global/gone.md").exists());
        assert!(tree.config.vault.join("global/stay.md").is_file());
        let hits = tree.hits(&writer, WORD);
        assert!(!hits.contains(&path.to_string()), "{hits:?}");
        assert_eq!(
            tree.count(
                "SELECT COUNT(*) FROM chunks_fts WHERE chunks_fts MATCH ?1",
                WORD
            ),
            0
        );
        assert_eq!(
            tree.count(
                "SELECT COUNT(*) FROM chunks_tri WHERE chunks_tri MATCH ?1",
                "orbaqui"
            ),
            0
        );
        assert_eq!(
            tree.count("SELECT COUNT(*) FROM docs WHERE path = ?1", path),
            0
        );
        assert_eq!(
            tree.count(
                "SELECT COUNT(*) FROM chunks WHERE instr(text, ?1) > 0",
                WORD
            ),
            0
        );
        assert_eq!(
            tree.count(
                "SELECT COUNT(*) FROM vectors WHERE chunk_id IN (SELECT value FROM json_each(?1))",
                &serde_json::to_string(&ids).unwrap()
            ),
            0
        );
        assert_eq!(
            tree.count("SELECT COUNT(*) FROM links WHERE dst = ?1", &plan.id),
            0,
            "no link still resolves to the purged id"
        );
        wait_until("the store drops the purged vectors", || {
            !nearest(&tree, &vector).iter().any(|id| ids.contains(id))
        });
        assert!(
            !nearest(&tree, &vector).is_empty(),
            "the store still serves"
        );

        let conn = open_reader(&tree.config.index_db()).unwrap();
        let (count, line): (i64, String) = conn
            .query_row(
                "SELECT COUNT(*), group_concat(path || ' ' || payload) FROM ledger WHERE kind = 'purge'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(count, 1, "{line}");
        assert!(line.contains(&plan.id) && line.contains(path), "{line}");
        assert!(
            line.contains("\"note\"") && line.contains("\"owner\""),
            "{line}"
        );
        for table in ["ledger", "events"] {
            let text: String = conn
                .query_row(
                    &format!("SELECT coalesce(group_concat(payload), '') FROM {table}"),
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(!text.contains(WORD), "{table}: {text}");
            assert!(!text.contains("Velvetmoth"), "{table}: {text}");
        }
    }

    #[test]
    fn a_reindex_after_a_purge_does_not_bring_the_note_back() {
        let tree = Tree::new();
        let writer = tree.writer();
        let path = "vault/global/gone.md";
        let plan = plan(&tree.config, path).unwrap();
        run(&tree.config, &writer, confirmed(path, &plan.id), "owner").unwrap();
        drop(writer);

        ingest::reindex(&tree.config, Missing::Refuse).unwrap();
        assert_eq!(
            tree.count("SELECT COUNT(*) FROM docs WHERE path = ?1", path),
            0
        );
        assert_eq!(
            tree.count(
                "SELECT COUNT(*) FROM chunks_fts WHERE chunks_fts MATCH ?1",
                WORD
            ),
            0
        );
        assert_eq!(
            tree.count(
                "SELECT COUNT(*) FROM docs WHERE path = ?1",
                "vault/global/stay.md"
            ),
            1
        );
    }

    #[test]
    fn a_read_only_source_is_refused_and_nothing_changes() {
        let tree = Tree::new();
        let writer = tree.writer();
        let path = "notes/journal/theirs.md";
        let err = plan(&tree.config, path).unwrap_err();
        assert!(err.downcast_ref::<Refused>().is_some(), "{err:#}");
        let err = run(&tree.config, &writer, confirmed(path, path), "owner").unwrap_err();
        let message = format!("{err:#}");
        assert!(err.downcast_ref::<Refused>().is_some(), "{message}");
        assert!(
            message.contains("Delete") && message.contains("theirs.md"),
            "{message}"
        );
        assert!(tree.notes.join("journal/theirs.md").is_file());
        assert_eq!(
            tree.count("SELECT COUNT(*) FROM docs WHERE path = ?1", path),
            1
        );
        assert_eq!(
            tree.count("SELECT COUNT(*) FROM ledger WHERE kind = ?1", LEDGER_KIND),
            0
        );
    }

    #[test]
    fn a_wrong_confirm_or_a_stale_rev_purges_nothing() {
        let tree = Tree::new();
        let writer = tree.writer();
        let path = "vault/global/gone.md";
        let plan = plan(&tree.config, path).unwrap();
        let err = run(
            &tree.config,
            &writer,
            confirmed(path, "vault/global/stay.md"),
            "owner",
        )
        .unwrap_err();
        assert!(err.downcast_ref::<BadQuery>().is_some(), "{err:#}");
        let stale = PurgeReq {
            rev: Some(plan.rev + 1),
            ..confirmed(path, &plan.id)
        };
        let err = run(&tree.config, &writer, stale, "owner").unwrap_err();
        assert!(err.downcast_ref::<Conflict>().is_some(), "{err:#}");
        assert!(tree.config.vault.join("global/gone.md").is_file());
        assert_eq!(
            tree.count("SELECT COUNT(*) FROM docs WHERE path = ?1", path),
            1
        );
    }

    #[test]
    fn a_session_purge_removes_its_archive_and_rows_and_keeps_the_collector_from_sending_it() {
        let tree = Tree::new();
        let writer = tree.writer();
        writer
            .set_checkpoint(CHECKPOINT_SOURCE, "claude:sess-1", "abc".into(), 7)
            .unwrap();
        let path = "sessions/claude/2026-11/sess-1.md";
        assert_eq!(
            tree.count(
                "SELECT COUNT(*) FROM session_fts WHERE session_fts MATCH ?1",
                "quokkaflint"
            ),
            1
        );

        let plan = plan(&tree.config, "claude:sess-1").unwrap();
        assert_eq!((plan.kind, plan.path.as_str()), (Kind::Session, path));
        assert_eq!(plan, super::plan(&tree.config, "sess-1").unwrap());
        run(
            &tree.config,
            &writer,
            confirmed("sess-1", &plan.id),
            "owner",
        )
        .unwrap();

        assert!(
            !tree
                .config
                .raw_dir()
                .join("claude/2026-11/sess-1.md")
                .exists()
        );
        assert_eq!(
            tree.count("SELECT COUNT(*) FROM docs WHERE path = ?1", path),
            0
        );
        assert_eq!(
            tree.count(
                "SELECT COUNT(*) FROM session_fts WHERE session_fts MATCH ?1",
                "quokkaflint"
            ),
            0
        );
        assert_eq!(
            tree.count(
                "SELECT COUNT(*) FROM checkpoints WHERE external_id = ?1 AND hash = 'ignored'",
                "claude:sess-1"
            ),
            1
        );
        assert!(
            unreached(&plan)
                .iter()
                .any(|line| line.contains("session file")),
            "{:?}",
            unreached(&plan)
        );
    }

    #[test]
    fn restore_refuses_a_note_purged_after_its_prune() {
        let tree = Tree::new();
        let writer = tree.writer();
        let path = "vault/global/gone.md";
        let plan = plan(&tree.config, path).unwrap();
        // An earlier prune left a line that restore would read the note back from git with
        rusqlite::Connection::open(tree.config.index_db())
            .unwrap()
            .execute(
                "INSERT INTO ledger (ts, kind, path, payload) VALUES (datetime('now'), 'prune', ?1, ?2)",
                params![
                    path,
                    serde_json::json!({
                        "id": plan.id,
                        "path": path,
                        "from": "archived",
                        "to": "pruned",
                        "reason": "test",
                    })
                    .to_string()
                ],
            )
            .unwrap();
        run(&tree.config, &writer, confirmed(path, &plan.id), "owner").unwrap();

        let err = decay::restore(&writer, &plan.id).unwrap_err();
        assert!(format!("{err:#}").contains("purged"), "{err:#}");
        assert!(!tree.config.vault.join("global/gone.md").exists());
    }

    #[test]
    fn the_unreached_list_names_the_git_history_and_backups() {
        let tree = Tree::new();
        fs::create_dir_all(tree.config.vault.join(".git")).unwrap();
        let writer = tree.writer();
        let plan = plan(&tree.config, "vault/global/gone.md").unwrap();
        drop(writer);
        assert_eq!(plan.history.as_deref(), Some(tree.config.vault.as_path()));
        let lines = unreached(&plan).join("\n");
        assert!(
            lines.contains("filter-repo --invert-paths --path 'global/gone.md'"),
            "{lines}"
        );
        assert!(lines.contains("push --force"), "{lines}");
        assert!(lines.contains("Backups"), "{lines}");
        assert!(lines.contains("already read"), "{lines}");
    }
}
