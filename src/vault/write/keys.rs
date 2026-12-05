use std::fmt::{Display, Formatter};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{error, fmt, fs, thread};

use anyhow::Result;
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use super::WriteDeny;
use super::files::{check_token, sha256_hex};
use crate::config::Config;
use crate::store::acl::{Access, AclDeny};
use crate::store::db::{ApplyOut, Writer, Written};
use crate::store::errors::{BadQuery, Exists};
use crate::store::sqlite;

/// The idempotency key of a write that has no key of its own, as `once` hands it to the write
#[derive(Debug, Clone)]
pub struct Key {
    id: String,
    kind: String,
    /// The earlier claim is stale and its change is not on disk, so this write takes it over
    retake: bool,
}

impl Key {
    /// True when an earlier write holds the key, so this one must not run
    pub fn taken(&self, index: &rusqlite::Connection) -> Result<bool> {
        Ok(sqlite::run_schema(|| {
            index
                .query_row(
                    "SELECT 1 FROM idempotency WHERE key = ?1
                     AND NOT (?2 AND result = '' AND created < datetime('now', ?3))",
                    params![self.id, self.retake, CLAIM_LOST],
                    |_| Ok(()),
                )
                .optional()
        })?
        .is_some())
    }

    /// Stores the key with no result yet and the change it guards, committed before the file changes
    pub fn claim(&self, index: &rusqlite::Connection, change: &Claimed) -> Result<()> {
        if self.retake {
            sqlite::run_schema(|| {
                index.execute(
                    "DELETE FROM idempotency WHERE key = ?1 AND result = '' AND created < datetime('now', ?2)",
                    params![self.id, CLAIM_LOST],
                )
            })?;
        }

        if self.taken(index)? {
            return Err(Replayed.into());
        }

        let body = serde_json::to_string(change)?;
        sqlite::run_schema(|| {
            index.execute(
                "INSERT INTO idempotency (key, kind, result, created, claim) VALUES (?1, ?2, '', datetime('now'), ?3)",
                params![self.id, self.kind, &body],
            )
        })?;
        Ok(())
    }

    /// Frees the claim of a write that failed before it changed a file, so a retry runs it
    pub fn release(&self, index: &rusqlite::Connection) {
        if let Err(err) = sqlite::run_schema(|| {
            index.execute(
                "DELETE FROM idempotency WHERE key = ?1 AND result = ''",
                [&self.id],
            )
        }) {
            eprintln!("release idempotency key: {err:#}");
        }
    }
}

/// The file change a claim guards, so a replay after a crash can tell whether it reached the disk
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claimed {
    /// The file the write renames into place, then a file the change can move to after it landed
    files: Vec<PathBuf>,
    before: Option<String>,
    after: String,
    /// The hash of the lines the write adds or changes, never their text, which can hold a secret
    #[serde(default)]
    added: String,
    // A claim from before migration 013 has none of these three, so it counts no copies
    #[serde(default)]
    lines: usize,
    /// How many times the added lines sit in the file before the write, so an old copy is not the write
    #[serde(default)]
    seen: usize,
}

impl Claimed {
    pub fn new(file: &Path, before: Option<&[u8]>, after: &[u8]) -> Self {
        let added = added_lines(before.unwrap_or_default(), after);
        let hash = sha256_hex(&added.concat());
        Self {
            files: vec![file.to_path_buf()],
            before: before.map(sha256_hex),
            after: sha256_hex(after),
            seen: runs(before.unwrap_or_default(), added.len(), &hash),
            added: hash,
            lines: added.len(),
        }
    }

    /// A file the change can sit in once it landed, such as the attachment of a filed inbox note
    #[must_use]
    pub fn or_at(mut self, file: PathBuf) -> Self {
        self.files.push(file);
        self
    }

    /// True when the change is on disk, so the write must not run again
    fn landed(&self) -> bool {
        let read: Vec<Option<Vec<u8>>> =
            self.files.iter().map(|file| fs::read(file).ok()).collect();
        if read
            .iter()
            .flatten()
            .any(|bytes| sha256_hex(bytes) == self.after)
        {
            return true;
        }

        let Some(Some(current)) = read.first() else {
            return false;
        };
        if self.before.as_deref() == Some(sha256_hex(current).as_str()) {
            return false;
        }

        // A later write changed the file, so count the copies of the lines this write adds
        self.lines > 0 && runs(current, self.lines, &self.added) > self.seen
    }
}

/// The lines of `after` between the lines it shares with `before` at the start and at the end
fn added_lines<'a>(before: &[u8], after: &'a [u8]) -> Vec<&'a [u8]> {
    let old: Vec<&[u8]> = before.split_inclusive(|byte| *byte == b'\n').collect();
    let new: Vec<&[u8]> = after.split_inclusive(|byte| *byte == b'\n').collect();
    let head = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let tail = old[head..]
        .iter()
        .rev()
        .zip(new[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    new[head..new.len() - tail].to_vec()
}

/// How many runs of `lines` whole lines in `text` hash to `hash`
fn runs(text: &[u8], lines: usize, hash: &str) -> usize {
    let all: Vec<&[u8]> = text.split_inclusive(|byte| *byte == b'\n').collect();
    if lines == 0 || lines > all.len() {
        return 0;
    }

    all.windows(lines)
        .filter(|run| sha256_hex(&run.concat()) == hash)
        .count()
}

/// An earlier write with the same idempotency key already ran, so this one wrote nothing
#[derive(Debug)]
pub struct Replayed;

impl Display for Replayed {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("an earlier write with this idempotency_key already ran")
    }
}

impl error::Error for Replayed {}

/// The earlier write with this key has not stored its result yet. A spooled copy retries later
#[derive(Debug)]
pub struct Pending;

impl Display for Pending {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("an earlier write with this idempotency_key is still running")
    }
}

impl error::Error for Pending {}

/// How long a replay waits for the first write's result, under the client's 10 s timeout
const PENDING_WAIT: Duration = Duration::from_secs(5);

/// A claim with no result after this long belongs to a write that stopped
const CLAIM_LOST: &str = "-10 minutes";

/// The answer to a replay whose write landed and whose result was lost, so the spool drops its copy
pub const LOST: &str = r#"{"status":"applied","result":"lost"}"#;

/**
 * Runs a write that has no key of its own at most once per key, and replays its result after
 * that. The write checks and claims the key in its own writer job, so a replay that arrives while
 * the first write runs finds the claim and waits for the result instead of writing again. The key
 * is stored under the client's name, so one client never reads another client's result
 **/
pub fn once(
    config: &Config,
    writer: &Writer,
    client: &str,
    key: Option<&str>,
    kind: &str,
    job: impl FnOnce(Option<&Key>) -> Result<String>,
) -> Result<String> {
    let Some(key) = key.filter(|key| !key.is_empty()) else {
        return job(None);
    };
    check_token(key, "idempotency_key")?;
    let mut key = Key {
        id: format!("{}:{key}", sha256_hex(client.as_bytes())),
        kind: kind.to_string(),
        retake: false,
    };
    match settled(config, &key)? {
        Settled::Free => {}
        Settled::Done(result) => return Ok(result),
        // The write stopped after its claim, and the file shows whether its change landed
        Settled::Stale(claimed) => {
            if claimed.as_ref().is_none_or(Claimed::landed) {
                writer.put_key(&key.id, kind, LOST)?;
                return Ok(LOST.into());
            }

            key.retake = true;
        }
    }

    match job(Some(&key)) {
        Ok(result) => {
            writer.put_key(&key.id, kind, &result)?;
            Ok(result)
        }
        Err(err) if err.downcast_ref::<Replayed>().is_some() => match settled(config, &key)? {
            Settled::Done(result) => Ok(result),
            _ => Err(Pending.into()),
        },
        // The note the stale claim created is there, edited since, so the create landed
        Err(err) if key.retake && err.downcast_ref::<Exists>().is_some() => {
            writer.put_key(&key.id, kind, LOST)?;
            Ok(LOST.into())
        }
        Err(err) => Err(err),
    }
}

enum Settled {
    /// No write holds the key
    Free,
    Done(String),
    /// A claim with no result after `CLAIM_LOST`, with the change it guards when it recorded one
    Stale(Option<Claimed>),
}

/// The stored result of the key, waiting a while for a claim to get one
fn settled(config: &Config, key: &Key) -> Result<Settled> {
    let deadline = Instant::now() + PENDING_WAIT;
    let conn = sqlite::open_reader(&config.index_db())?;
    loop {
        let row: Option<(String, String, bool, String)> = sqlite::run_schema(|| {
            conn.query_row(
                "SELECT kind, result, created < datetime('now', ?2), claim FROM idempotency WHERE key = ?1",
                params![key.id, CLAIM_LOST],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
        })?;
        match row {
            None => return Ok(Settled::Free),
            Some((kind, ..)) if kind != key.kind => {
                return Err(BadQuery("idempotency_key belongs to another write".into()).into());
            }
            Some((_, result, ..)) if !result.is_empty() => return Ok(Settled::Done(result)),
            Some((_, _, true, claim)) => {
                return Ok(Settled::Stale(serde_json::from_str(&claim).ok()));
            }
            Some(_) if Instant::now() >= deadline => return Err(Pending.into()),
            Some(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn replay(tx: &Transaction<'_>, key: &str) -> Result<Option<Written>> {
    let json: Option<String> = tx
        .query_row(
            "SELECT result FROM idempotency WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()?;
    match json {
        Some(json) => Ok(Some(serde_json::from_str(&json)?)),
        None => Ok(None),
    }
}

/// The grant a replayed write needs
#[derive(Clone, Copy)]
pub(super) enum Grant {
    Write,
    Admin,
}

pub(super) fn cached(
    tx: &Transaction<'_>,
    key: &str,
    access: &Access,
    grant: Grant,
) -> Result<Option<Written>> {
    let Some(written) = replay(tx, key)? else {
        return Ok(None);
    };
    let project = written.project.as_deref();
    let allowed = match grant {
        Grant::Write => access.allows_write(&written.scope, project),
        Grant::Admin => access.allows_admin(&written.scope, project),
    };
    if !allowed {
        return Err(match grant {
            Grant::Write => AclDeny.into(),
            Grant::Admin => WriteDeny("always-rule").into(),
        });
    }
    Ok(Some(written))
}

pub(super) fn replay_out(written: Written) -> ApplyOut {
    ApplyOut {
        result: Ok(written),
        embeds: Vec::new(),
        changed: false,
    }
}

pub(super) fn store_key(
    tx: &Transaction<'_>,
    key: &str,
    kind: &str,
    written: &Written,
) -> Result<()> {
    tx.execute(
        "INSERT INTO idempotency (key, kind, result, created) VALUES (?1, ?2, ?3, datetime('now'))",
        params![key, kind, serde_json::to_string(written)?],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use rusqlite::Connection;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    use super::{Claimed, Key, once};
    use crate::store::acl::Access;
    use crate::store::sqlite;
    use crate::vault::write::files::file_of;
    use crate::vault::write::remember::remember;
    use crate::vault::write::tests::{Tree, remember_req};

    #[test]
    fn a_write_without_its_own_key_runs_once_per_key() {
        let tree = Tree::new();
        let mut runs = 0;
        for _ in 0..2 {
            let out = once(
                &tree.config,
                &tree.writer,
                "a",
                Some("once-1"),
                "task_add",
                |_| {
                    runs += 1;
                    Ok(format!("run {runs}"))
                },
            )
            .unwrap();
            assert_eq!(out, "run 1");
        }
        assert_eq!(runs, 1);
        let err = once(
            &tree.config,
            &tree.writer,
            "a",
            Some("once-1"),
            "daily_append",
            |_| Ok("x".into()),
        );
        assert!(err.is_err());
        // Another client with the same key runs its own write and never sees the first result
        let other = once(
            &tree.config,
            &tree.writer,
            "b",
            Some("once-1"),
            "task_add",
            |_| Ok("other".into()),
        )
        .unwrap();
        assert_eq!(other, "other");
        let fresh = once(&tree.config, &tree.writer, "a", None, "task_add", |_| {
            Ok("free".into())
        })
        .unwrap();
        assert_eq!(fresh, "free");
    }

    #[test]
    fn the_same_idempotency_key_changes_nothing() {
        let tree = Tree::new();
        let access = Access::all();
        let first = remember(
            &tree.writer,
            &access,
            remember_req("once", "alpha uniquekiwi\n", "same-key"),
        )
        .unwrap();
        let mut again = remember_req("once", "beta uniquekiwi\n", "same-key");
        again.name = "other".into();
        let second = remember(&tree.writer, &access, again).unwrap();
        assert_eq!(first, second);
        let file = fs::read_to_string(file_of(&tree.config, &first.path).unwrap()).unwrap();
        assert!(file.contains("alpha uniquekiwi"), "{file}");
        assert!(!file.contains("beta"), "{file}");
        assert!(file.contains("agent: claude"), "{file}");
        assert!(file.contains("session/sess-1"), "{file}");
        let conn = sqlite::open_reader(&tree.config.index_db()).unwrap();
        let events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind = 'remember'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(events, 1);
    }

    /// Past SQLite's own 50 reprepares the step returns `SQLITE_SCHEMA`, which the claim prepares again after
    #[test]
    fn a_claim_succeeds_when_the_schema_changes_between_prepare_and_step() {
        let tree = Tree::new();
        let mut conn = Connection::open(tree.config.index_db()).unwrap();
        let other = Connection::open(tree.config.index_db()).unwrap();
        let mut bumps = 0;
        // Each compile of the claim's insert changes the schema before its step checks it
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if let AuthAction::Insert {
                table_name: "idempotency",
            } = ctx.action
                && bumps < 60
            {
                bumps += 1;
                other
                    .execute_batch(&format!("CREATE TABLE schema_bump_{bumps} (x)"))
                    .unwrap();
            }
            Authorization::Allow
        }))
        .unwrap();
        let key = Key {
            id: "schema-claim".into(),
            kind: "task_add".into(),
            retake: false,
        };
        let claimed = Claimed::new(Path::new("a.md"), None, b"hello\n");
        key.claim(&conn, &claimed).unwrap();
        let n: i64 = conn
            .query_row(
                "SELECT count(*) FROM idempotency WHERE key = 'schema-claim' AND result = ''",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
    }
}
