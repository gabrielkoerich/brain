//! Dedup and reduce: merge near-identical learnings, then append them to the learnings topics

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

use crate::store::acl::{Access, AclDeny};
use crate::store::db::{Writer, Written};
use crate::text::entries::{Candidate, Learnings, MERGE_SIMILARITY, similarity};
use crate::vault::write::{AppendEntries, WriteDeny, append_entries};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRef {
    pub name: String,
    pub project: Option<String>,
}

#[derive(Debug, Default)]
pub struct Reduced {
    pub candidates: usize,
    pub merged: usize,
    pub written: Vec<Written>,
}

/// Name and project from a raw session file's frontmatter
pub fn session_ref(path: &Path) -> Result<SessionRef> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let doc = crate::parse(path, &text);
    let name = doc.name.unwrap_or_else(|| {
        path.file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("session")
            .to_string()
    });
    Ok(SessionRef {
        name,
        project: doc.project,
    })
}

/// One candidate per learning. Facts are about the owner, so they go to `personal`
pub fn candidates(rows: &[(SessionRef, Learnings)]) -> Vec<Candidate> {
    let mut out = Vec::new();
    for (session, learnings) in rows {
        for (topic, items) in [
            ("decisions", &learnings.decisions),
            ("corrections", &learnings.corrections),
            ("gotchas", &learnings.gotchas),
            ("commands", &learnings.commands),
            ("facts", &learnings.facts),
            ("open-threads", &learnings.open_threads),
        ] {
            let (scope, project) = match (topic, &session.project) {
                ("facts", _) => ("personal", None),
                (_, Some(project)) => ("project", Some(project.clone())),
                (_, None) => ("global", None),
            };
            for item in items {
                let text = one_line(item);
                if text.is_empty() {
                    continue;
                }
                out.push(Candidate {
                    scope: scope.to_string(),
                    project: project.clone(),
                    topic: topic.to_string(),
                    text,
                    sessions: vec![session.name.clone()],
                });
            }
        }
    }
    out
}

/// Merge candidates of one topic that are at least `MERGE_SIMILARITY` alike, keeping every session
pub fn dedup(candidates: Vec<Candidate>) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    for cand in candidates {
        let same = out.iter_mut().find(|kept| {
            kept.scope == cand.scope
                && kept.project == cand.project
                && kept.topic == cand.topic
                && similarity(&kept.text, &cand.text) >= MERGE_SIMILARITY
        });
        match same {
            Some(kept) => {
                for session in cand.sessions {
                    if !kept.sessions.contains(&session) {
                        kept.sessions.push(session);
                    }
                }
            }
            None => out.push(cand),
        }
    }
    out
}

/// Scope, project and topic of one `entries.md`
type TopicKey = (String, Option<String>, String);

/// Dedup the mapped sessions and append what is new to each topic's `entries.md`
pub fn reduce(
    writer: &Writer,
    access: &Access,
    run: &str,
    rows: &[(SessionRef, Learnings)],
) -> Result<Reduced> {
    let all = candidates(rows);
    let count = all.len();
    let merged = dedup(all);
    let mut groups: Vec<(TopicKey, Vec<Candidate>)> = Vec::new();
    for cand in merged.iter().cloned() {
        let key = (cand.scope.clone(), cand.project.clone(), cand.topic.clone());
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, list)) => list.push(cand),
            None => groups.push((key, vec![cand])),
        }
    }
    let mut written = Vec::new();
    for ((scope, project, topic), list) in groups {
        let key = idempotency_key(run, &scope, project.as_deref(), &topic, &list);
        let name = format!("{scope} {} {topic}", project.as_deref().unwrap_or("-"));
        let result = append_entries(
            writer,
            access,
            AppendEntries {
                scope,
                project,
                topic,
                candidates: list,
                agent: "brain".into(),
                session: run.to_string(),
                idempotency_key: key,
            },
        );
        match result {
            Ok(note) => written.push(note),
            // The owner gave this file to others, and the other topics still land
            Err(err) if err.is::<AclDeny>() || err.is::<WriteDeny>() => {
                eprintln!("learnings of {name} refused: {err:#}");
            }
            Err(err) => return Err(err),
        }
    }
    Ok(Reduced {
        candidates: count,
        merged: count - merged.len(),
        written,
    })
}

fn idempotency_key(
    run: &str,
    scope: &str,
    project: Option<&str>,
    topic: &str,
    list: &[Candidate],
) -> String {
    let mut hash = Sha256::new();
    for cand in list {
        hash.update(cand.text.as_bytes());
        hash.update(cand.sessions.join(",").as_bytes());
    }
    let digest = format!("{:x}", hash.finalize());
    format!(
        "reduce:{run}:{scope}:{}:{topic}:{}",
        project.unwrap_or("-"),
        &digest[..16]
    )
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{self, Config};
    use crate::text::entries::parse_entries;
    use crate::vault::write;
    use crate::vault::write::Remember;

    struct Tree {
        writer: Writer,
        config: Config,
        _dir: tempfile::TempDir,
    }

    fn tree() -> Tree {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let data = dir.path().join("data");
        fs::create_dir_all(&vault).unwrap();
        fs::create_dir_all(&data).unwrap();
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
            "#,
            vault = vault.display(),
            data = data.display(),
        ))
        .unwrap();
        let writer = Writer::spawn_configured(&config, None, None, None).unwrap();
        Tree {
            writer,
            config,
            _dir: dir,
        }
    }

    fn owner() -> Access {
        Access::all()
    }

    fn session(name: &str, gotcha: &str) -> (SessionRef, Learnings) {
        (
            SessionRef {
                name: name.into(),
                project: Some("webapp".into()),
            },
            Learnings {
                gotchas: vec![gotcha.into()],
                ..Learnings::default()
            },
        )
    }

    fn entries(tree: &Tree, topic: &str) -> String {
        let path = tree
            .config
            .vault
            .join(format!("projects/webapp/learnings/{topic}/entries.md"));
        fs::read_to_string(path).unwrap()
    }

    #[test]
    fn near_identical_learnings_from_two_sessions_become_one_note() {
        let tree = tree();
        let rows = vec![
            session(
                "sess-a",
                "The report page stalls when the Binance websocket reconnects without a backoff",
            ),
            session(
                "sess-b",
                "the report page stalls when the binance websocket reconnects without a backoff.",
            ),
        ];
        let reduced = reduce(&tree.writer, &owner(), "run-1", &rows).unwrap();
        assert_eq!(reduced.candidates, 2);
        assert_eq!(reduced.merged, 1);
        assert_eq!(reduced.written.len(), 1);

        let text = entries(&tree, "gotchas");
        assert_eq!(text.matches("\n## ").count(), 1, "{text}");
        assert!(text.contains("Sources: [[sess-a]], [[sess-b]]"), "{text}");
        assert!(text.contains("type: learning-entry"), "{text}");
    }

    #[test]
    fn a_topic_the_owner_moved_never_stops_the_other_topics() {
        let tree = tree();
        let moved = tree
            .config
            .vault
            .join("projects/webapp/learnings/gotchas/entries.md");
        fs::create_dir_all(moved.parent().unwrap()).unwrap();
        fs::write(&moved, "---\nscope: personal\n---\n\nprivate\n").unwrap();
        let (name, mut learnings) = session("sess-a", "The first learning of the session");
        learnings.open_threads = vec!["The last topic of the session".into()];
        let reduced = reduce(&tree.writer, &owner(), "run-1", &[(name, learnings)]).unwrap();
        assert_eq!(reduced.written.len(), 1);
        assert!(entries(&tree, "open-threads").contains("The last topic"));
        assert!(!entries(&tree, "gotchas").contains("The first learning"));
    }

    #[test]
    fn a_later_session_with_a_known_learning_adds_only_its_source() {
        let tree = tree();
        let first = vec![session(
            "sess-a",
            "Run the linter before every commit in brain",
        )];
        reduce(&tree.writer, &owner(), "run-1", &first).unwrap();
        let second = vec![session(
            "sess-c",
            "run the linter before every commit in brain",
        )];
        reduce(&tree.writer, &owner(), "run-2", &second).unwrap();
        reduce(&tree.writer, &owner(), "run-3", &second).unwrap();

        let text = entries(&tree, "gotchas");
        let parsed = parse_entries(&write::body_of(&text));
        assert_eq!(parsed.len(), 1, "{text}");
        assert_eq!(parsed[0].sessions, vec!["sess-a", "sess-c"], "{text}");
        assert_eq!(text.matches("Same as").count(), 1, "{text}");
    }

    #[test]
    fn a_new_entry_links_its_strongest_related_note() {
        let tree = tree();
        write::remember(
            &tree.writer,
            &owner(),
            Remember {
                name: "binance-websocket".into(),
                title: None,
                body: "The Binance websocket drops after 24 hours and reconnects".into(),
                doc_type: Some("reference".into()),
                scope: "project".into(),
                project: Some("webapp".into()),
                topic: None,
                agent: "claude".into(),
                session: "s0".into(),
                idempotency_key: "k0".into(),
                propose_always: false,
                always: false,
            },
        )
        .unwrap();
        let rows = vec![session(
            "sess-a",
            "The Binance websocket reconnects every 24 hours",
        )];
        reduce(&tree.writer, &owner(), "run-1", &rows).unwrap();
        let text = entries(&tree, "gotchas");
        assert!(text.contains("Related: [[binance-websocket]]"), "{text}");
    }

    #[test]
    fn facts_go_to_personal_and_different_learnings_stay_apart() {
        let rows = vec![(
            SessionRef {
                name: "s1".into(),
                project: Some("webapp".into()),
            },
            Learnings {
                facts: vec!["Lives in Atlantis".into()],
                gotchas: vec!["sqlite needs WAL".into(), "ollama needs keep_alive".into()],
                ..Learnings::default()
            },
        )];
        let merged = dedup(candidates(&rows));
        assert_eq!(merged.len(), 3);
        let fact = merged.iter().find(|c| c.topic == "facts").unwrap();
        assert_eq!(fact.scope, "personal");
        assert_eq!(fact.project, None);
    }
}
