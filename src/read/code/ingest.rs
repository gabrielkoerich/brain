//! Writes to `code.db`: new blobs parsed into tags, views saved, and the blobs no view names pruned

use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use anyhow::{Result, bail};
use rusqlite::{Connection, params};

use super::{
    BATCH, COMMENTS, GENERATED, MARKER_BYTES, MAX_BYTES, READ_MAX, VIEWS_KEPT, View, git,
    indexable, missing, now_nanos, tags,
};

/**
 * Parses the view's new blobs into `blob_tags`, one transaction per batch, and counts them and the
 * bytes read from git. A blob over `MAX_BYTES` is marked skipped by its size alone, never read
 **/
pub(super) fn ingest(
    conn: &Connection,
    view: &View,
    deadline: impl Fn() -> Instant,
    batches: usize,
) -> Result<(usize, usize)> {
    let missing = missing(conn, view)?;
    let mut parsed = 0;
    let mut bytes = 0;
    for (n, batch) in missing.chunks(BATCH).enumerate() {
        if n == batches {
            bail!("stopped after {n} batches");
        }

        let clean: Vec<&str> = batch
            .iter()
            .map(|(oid, _)| oid.as_str())
            .filter(|oid| !view.dirty.contains_key(*oid))
            .collect();
        let sizes = git::sizes(&view.worktree, &clean, deadline())?;
        for batch in split_by_size(batch, &sizes) {
            let clean: Vec<&str> = batch
                .iter()
                .map(|(oid, _)| oid.as_str())
                .filter(|oid| !view.dirty.contains_key(*oid))
                .collect();
            let small: Vec<&str> = clean
                .iter()
                .copied()
                .filter(|oid| sizes.get(*oid).is_some_and(|size| *size <= MAX_BYTES))
                .collect();
            let contents = git::cat_blobs(&view.worktree, &small, deadline())?;
            bytes += contents.values().map(Vec::len).sum::<usize>();
            let tx = conn.unchecked_transaction()?;
            {
                let mut blob = tx.prepare_cached(
                    "INSERT OR REPLACE INTO blobs (oid, lang, skipped) VALUES (?1, ?2, ?3)",
                )?;
                let mut tag = tx.prepare_cached(
                "INSERT INTO blob_tags (blob_oid, lang, role, kind, name, line, end_line, sig) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
                for (oid, path) in batch {
                    let Some(lang) = indexable(path) else {
                        continue;
                    };
                    if sizes.get(oid).is_some_and(|size| *size > MAX_BYTES) {
                        tx.execute("DELETE FROM blob_tags WHERE blob_oid = ?1", [oid])?;
                        parsed += 1;
                        blob.execute(params![oid, lang.name(), "over 1 MB"])?;
                        continue;
                    }

                    let Some(content) = view.dirty.get(oid).or_else(|| contents.get(oid)) else {
                        continue;
                    };
                    tx.execute("DELETE FROM blob_tags WHERE blob_oid = ?1", [oid])?;
                    parsed += 1;
                    if let Some(reason) = skip_reason(content) {
                        blob.execute(params![oid, lang.name(), reason])?;
                        continue;
                    }

                    let tags = match tags::extract(lang, content) {
                        Ok(tags) => tags,
                        Err(err) => {
                            blob.execute(params![oid, lang.name(), format!("{err:#}")])?;
                            continue;
                        }
                    };
                    for found in tags {
                        tag.execute(params![
                            oid,
                            lang.name(),
                            found.role.name(),
                            found.kind,
                            found.name,
                            found.line,
                            found.end_line,
                            found.sig
                        ])?;
                    }
                    blob.execute(params![oid, lang.name(), Option::<String>::None])?;
                }
            }
            tx.commit()?;
        }
    }
    Ok((parsed, bytes))
}

/// Splits a batch so the blobs of one group, read from git together, total at most `READ_MAX`
fn split_by_size<'a>(
    batch: &'a [(String, String)],
    sizes: &HashMap<String, usize>,
) -> Vec<&'a [(String, String)]> {
    let mut groups = Vec::new();
    let mut start = 0;
    let mut total = 0;
    for (n, (oid, _)) in batch.iter().enumerate() {
        let size = sizes
            .get(oid)
            .copied()
            .filter(|size| *size <= MAX_BYTES)
            .unwrap_or(0);
        if total + size > READ_MAX {
            groups.push(&batch[start..n]);
            start = n;
            total = 0;
        }

        total += size;
    }
    groups.push(&batch[start..]);
    groups
}

pub(super) fn skip_reason(content: &[u8]) -> Option<&'static str> {
    if content.len() > MAX_BYTES {
        return Some("over 1 MB");
    }

    // A marker counts only in a comment, so code that names the markers is still indexed
    let head = String::from_utf8_lossy(&content[..content.len().min(MARKER_BYTES)]);
    head.lines()
        .map(str::trim_start)
        .filter(|line| COMMENTS.iter().any(|start| line.starts_with(start)))
        .any(|line| GENERATED.iter().any(|marker| line.contains(marker)))
        .then_some("generated")
}

/// Saves the view and keeps the newest `VIEWS_KEPT` of its worktree. It touches no other worktree
pub(super) fn save_view(conn: &Connection, view: &View) -> Result<()> {
    let now = now_nanos();
    let worktree = view.worktree.to_string_lossy();
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT OR REPLACE INTO views (worktree, repo, head, index_mtime, tracked, files, used_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            worktree,
            view.repo.to_string_lossy(),
            view.head,
            view.index_mtime,
            serde_json::to_string(&view.tracked)?,
            serde_json::to_string(&view.files)?,
            now
        ],
    )?;
    tx.execute(
        "DELETE FROM views WHERE worktree = ?1 AND rowid NOT IN (
            SELECT rowid FROM views WHERE worktree = ?1 ORDER BY used_at DESC LIMIT ?2
        )",
        params![worktree, VIEWS_KEPT],
    )?;
    tx.commit()?;
    Ok(())
}

/**
 * Drops the views of worktrees that are gone and deletes the blobs no view names. It reads every
 * view, so only the indexer runs it, never a query. Blob rows never change, so this is the only
 * delete
 **/
pub(super) fn prune(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    let worktrees: Vec<String> = tx
        .prepare("SELECT DISTINCT worktree FROM views")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for worktree in worktrees {
        if !Path::new(&worktree).is_dir() {
            tx.execute("DELETE FROM views WHERE worktree = ?1", [&worktree])?;
        }
    }
    tx.execute(
        "DELETE FROM ranks WHERE worktree NOT IN (SELECT worktree FROM views)",
        [],
    )?;
    tx.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS live (oid TEXT PRIMARY KEY) WITHOUT ROWID;
         DELETE FROM temp.live;
         INSERT OR IGNORE INTO temp.live SELECT j.value FROM views, json_each(views.files) AS j;
         DELETE FROM blob_tags WHERE blob_oid NOT IN (SELECT oid FROM temp.live);
         DELETE FROM blobs WHERE oid NOT IN (SELECT oid FROM temp.live);
         DELETE FROM temp.live;",
    )?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_of_big_blobs_is_split_by_size() {
        let batch: Vec<(String, String)> = (0..100)
            .map(|i| (format!("o{i}"), "a.rs".to_string()))
            .collect();
        let sizes: HashMap<String, usize> = batch
            .iter()
            .map(|(oid, _)| (oid.clone(), MAX_BYTES))
            .collect();
        let groups = split_by_size(&batch, &sizes);
        assert!(groups.len() >= 3, "{} groups", groups.len());
        assert!(
            groups
                .iter()
                .all(|group| group.len() * MAX_BYTES <= READ_MAX)
        );
        assert_eq!(groups.iter().map(|g| g.len()).sum::<usize>(), 100);
    }
}
