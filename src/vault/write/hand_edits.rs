//! Every vault writer against a file changed by hand, mostly before the index saw it

use std::path::PathBuf;
use std::sync::{Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};
use std::{fs, mem, thread};

use anyhow::Result;
use rusqlite::Connection;

use super::files::file_of;
use super::tests::{Tree, VECTOR_MODEL, edit_req, remember_req, statuses};
use super::{
    AppendEntries, Approve, Conflict, Edit, Forget, Handoff, HandoffBy, HandoffJob, MemoryFile,
    WriteDeny, Written, append_entries, approve, caught_up, distilled_handoff, edit, finish,
    forget, handoff, memory, nothing_written, remember, rewrite, sha256_hex, summary_handoff,
};
use crate::clock::today;
use crate::config::Scope;
use crate::store::acl::{Access, Acl, AclDeny};
use crate::store::db::{Apply, ApplyCx, ApplyOut, Writer};
use crate::store::index::index_paths;
use crate::store::index::tests::prepared;
use crate::store::sqlite::open_reader;
use crate::text::entries::Candidate;
use crate::text::frontmatter::upsert_fields;
use crate::text::redact::github_token;
use crate::upkeep::ingest::{Missing, ingest, reindex};
use crate::upkeep::{consolidate, decay};
use crate::vault::task;

const HANDOFF: &str = "vault/projects/shop/handoff.md";

impl Tree {
    fn file(&self, path: &str) -> PathBuf {
        file_of(&self.config, path).unwrap()
    }

    fn text(&self, path: &str) -> String {
        fs::read_to_string(self.file(path)).unwrap()
    }

    /// Writes a file as the owner's editor does, with no ingest after it
    fn put(&self, path: &str, text: impl AsRef<[u8]>) {
        let file = self.file(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    fn replace(&self, path: &str, from: &str, to: &str) -> String {
        let text = self.text(path);
        assert!(text.contains(from), "{text}");
        let text = text.replace(from, to);
        self.put(path, &text);
        text
    }

    /// The rev, hash and scope of a path in each database that holds it
    fn rows(&self, path: &str) -> Vec<(i64, String, String)> {
        [self.config.index_db(), self.config.personal_db()]
            .iter()
            .filter_map(|db| {
                open_reader(db)
                    .unwrap()
                    .query_row(
                        "SELECT rev, hash, scope FROM docs WHERE path = ?1",
                        [path],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .ok()
            })
            .collect()
    }

    /// The one row of the path was made from the file as it is on disk
    fn assert_indexed(&self, path: &str) {
        let hash = sha256_hex(&fs::read(self.file(path)).unwrap());
        let rows = self.rows(path);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].1, hash, "{rows:?}");
    }

    fn finds(&self, word: &str) -> bool {
        open_reader(&self.config.index_db())
            .unwrap()
            .query_row(
                "SELECT COUNT(*) > 0 FROM chunks WHERE instr(text, ?1) > 0",
                [word],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn wait_for_vectors(&self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let missing = || -> i64 {
            open_reader(&self.config.index_db())
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM chunks WHERE id NOT IN (SELECT chunk_id FROM vectors WHERE model = ?1)",
                    [VECTOR_MODEL],
                    |row| row.get(0),
                )
                .unwrap()
        };
        while missing() > 0 {
            assert!(Instant::now() < deadline, "a chunk has no vector");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn inbox(&self) -> Vec<String> {
        let Ok(files) = fs::read_dir(self.config.vault.join("inbox")) else {
            return Vec::new();
        };
        files
            .map(|file| fs::read_to_string(file.unwrap().path()).unwrap())
            .collect()
    }

    fn index(&self) {
        ingest(&self.config, &self.writer).unwrap();
    }

    fn reindex(&mut self) {
        drop(mem::replace(&mut self.writer, Writer::reader_only()));
        reindex(&self.config, Missing::Refuse).unwrap();
        self.writer = Writer::spawn_configured(&self.config, None, None, None).unwrap();
    }

    fn sql(&self, statements: &str) {
        Connection::open(self.config.index_db())
            .unwrap()
            .execute_batch(statements)
            .unwrap();
    }

    /// The kept texts, in the inbox or in `docs/` once an ingest filed them
    fn copies(&self) -> usize {
        let mut dirs = vec![
            self.config.vault.join("inbox"),
            self.config.vault.join("docs"),
        ];
        let mut found = 0;
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).into_iter().flatten() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if String::from_utf8_lossy(&fs::read(path).unwrap())
                    .contains("conflict_target")
                {
                    found += 1;
                }
            }
        }
        found
    }

    /// Turns the note into one a version before the marks wrote, at the same rev
    fn unmark(&self, path: &str) {
        let text = self.text(path);
        let old: String = text
            .split_inclusive('\n')
            .filter(|line| !line.contains("_hash: "))
            .collect();
        assert_ne!(old, text);
        self.put(path, &old);
        let hash = sha256_hex(old.as_bytes());
        self.sql(&format!(
            "UPDATE docs SET hash = '{hash}' WHERE path = '{path}'"
        ));
    }

    fn note(&self, name: &str) -> Written {
        remember(
            &self.writer,
            &Access::all(),
            remember_req(name, "## Note\n\nold\n\n## Rest\n\nstays\n", name),
        )
        .unwrap()
    }

    fn hand_off(&self, body: &str, key: &str) -> Result<Written> {
        handoff(&self.writer, &Access::all(), handoff_req(body, key))
    }
}

fn handoff_req(body: &str, key: &str) -> Handoff {
    Handoff {
        project: "shop".into(),
        body: body.into(),
        agent: "claude".into(),
        session: "sess-1".into(),
        idempotency_key: key.into(),
    }
}

fn forget_req(id: &str, rev: i64, key: &str) -> Forget {
    Forget {
        id: id.into(),
        rev,
        reason: "gone".into(),
        agent: "claude".into(),
        session: "sess-1".into(),
        idempotency_key: key.into(),
    }
}

fn conflict_rev(result: Result<Written>) -> i64 {
    let err = result.unwrap_err();
    err.downcast_ref::<Conflict>()
        .unwrap_or_else(|| panic!("{err:#}"))
        .rev
}

#[test]
fn an_edit_over_an_unindexed_hand_edit_conflicts_and_lands_on_the_new_rev() {
    let tree = Tree::new();
    for force in [false, true] {
        let name = if force { "whole" } else { "section" };
        let note = tree.note(name);
        let edited = tree.replace(&note.path, "old", "old\n\nThe owner wrote kiwiword");
        let req = |rev, key: &str| Edit {
            force,
            ..edit_req(
                &note.id,
                rev,
                "Note",
                "the agent's text",
                &format!("{name}-{key}"),
            )
        };

        let rev = conflict_rev(edit(&tree.writer, &Access::all(), req(note.rev, "a")));
        assert_eq!(rev, note.rev + 1);
        assert_eq!(tree.text(&note.path), edited);
        tree.assert_indexed(&note.path);
        assert!(tree.finds("kiwiword"));

        // The conflict committed the rev it names, so the retry an agent makes with it lands
        let landed = edit(&tree.writer, &Access::all(), req(rev, "b")).unwrap();
        assert_eq!(landed.rev, rev + 1);
        assert!(tree.text(&note.path).contains("the agent's text"));
    }
}

#[test]
fn a_spooled_edit_over_an_unindexed_hand_edit_waits_in_the_inbox_and_replays_once() {
    let tree = Tree::new();
    let note = tree.note("spooled");
    let edited = tree.replace(&note.path, "old", "The owner wrote this");
    let req = Edit {
        spooled: true,
        ..edit_req(&note.id, note.rev, "Note", "late words", "late")
    };
    let parked = edit(&tree.writer, &Access::all(), req.clone()).unwrap();
    assert_eq!((parked.status.as_str(), parked.rev), ("conflict", 2));
    assert_eq!(tree.text(&note.path), edited);

    tree.replace(&note.path, "The owner wrote this", "And once more");
    assert_eq!(edit(&tree.writer, &Access::all(), req).unwrap(), parked);
    assert_eq!(tree.inbox().len(), 1);
    assert!(tree.text(&note.path).contains("And once more"));
}

#[test]
fn a_conflict_still_embeds_the_hand_edit_it_indexed() {
    let tree = Tree::with_embedder();
    let note = tree.note("embedded");
    tree.wait_for_vectors();
    tree.replace(&note.path, "old", "The owner wrote this");
    conflict_rev(edit(
        &tree.writer,
        &Access::all(),
        edit_req(&note.id, note.rev, "Note", "new", "e1"),
    ));
    tree.wait_for_vectors();
}

#[test]
fn a_forget_over_an_unindexed_hand_edit_conflicts() {
    let tree = Tree::new();
    let note = tree.note("forgotten");
    let edited = tree.replace(&note.path, "old", "The owner still needs this");
    let rev = conflict_rev(forget(
        &tree.writer,
        &Access::all(),
        forget_req(&note.id, note.rev, "f1"),
    ));
    assert_eq!(tree.text(&note.path), edited);
    let gone = forget(
        &tree.writer,
        &Access::all(),
        forget_req(&note.id, rev, "f2"),
    )
    .unwrap();
    assert_eq!(gone.status, "superseded");
}

#[test]
fn a_file_that_is_not_text_is_never_replaced_by_an_empty_note() {
    let tree = Tree::new();
    let bytes = b"---\nname: raw\n---\n\nThe owner wrote caf\xe9\n";
    let note = tree.note("raw");
    tree.put(&note.path, bytes);
    forget(
        &tree.writer,
        &Access::all(),
        forget_req(&note.id, note.rev, "f1"),
    )
    .unwrap_err();
    let other = tree.note("raw-rule");
    tree.put(&other.path, bytes);
    approve(
        &tree.writer,
        &Access::all(),
        Approve {
            id: other.id,
            agent: "owner".into(),
            session: "o".into(),
            idempotency_key: String::new(),
        },
    )
    .unwrap_err();
    tree.put(HANDOFF, bytes);
    tree.hand_off("new state\n", "h1").unwrap_err();
    for path in [&note.path, &other.path, HANDOFF] {
        assert_eq!(fs::read(tree.file(path)).unwrap(), bytes, "{path}");
    }
}

#[test]
fn a_handoff_keeps_an_unindexed_hand_edit_in_the_inbox() {
    let tree = Tree::new();
    tree.hand_off("first state\n", "h1").unwrap();
    tree.replace(HANDOFF, "status: active", "status: active\npinned: true");
    tree.replace(HANDOFF, "first state", "first state\n\nCall the kiwi shop");

    let second = tree.hand_off("second state\n", "h2").unwrap();
    assert_eq!((second.status.as_str(), second.rev), ("active", 3));
    tree.assert_indexed(HANDOFF);
    let text = tree.text(HANDOFF);
    assert!(
        text.contains("second state") && !text.contains("kiwi"),
        "{text}"
    );
    let [copy] = tree.inbox().try_into().unwrap();
    for want in [
        "first state\n\nCall the kiwi shop\n",
        "pinned: true\n",
        "scope: project\nproject: shop\n",
        "conflict_target: vault/projects/shop/handoff.md\n",
    ] {
        assert!(copy.contains(want), "{want}: {copy}");
    }

    // A replay from the spool writes nothing, and a second edit gets its own copy
    assert_eq!(tree.hand_off("second state\n", "h2").unwrap(), second);
    assert_eq!(tree.inbox().len(), 1);
    tree.replace(HANDOFF, "second state", "Another line");
    tree.hand_off("third state\n", "h3").unwrap();
    assert_eq!(tree.inbox().len(), 2);
}

#[test]
fn a_handoff_keeps_a_file_the_owner_made_before_the_first_one() {
    let tree = Tree::new();
    tree.put(HANDOFF, "The owner planned the kiwi release\n");
    tree.hand_off("first state\n", "h1").unwrap();
    assert!(tree.text(HANDOFF).contains("first state"));
    tree.assert_indexed(HANDOFF);
    let [copy] = tree.inbox().try_into().unwrap();
    assert!(
        copy.contains("The owner planned the kiwi release"),
        "{copy}"
    );
    // The text names no scope, and who may read it is the owner's to say
    assert!(
        copy.contains("\nscope: personal\nconflict_target"),
        "{copy}"
    );
}

#[test]
fn a_hand_edit_the_index_holds_gives_one_copy_and_an_agents_handoff_none() {
    let tree = Tree::new();
    tree.hand_off("first state\n", "h1").unwrap();
    tree.hand_off("second state\n", "h2").unwrap();
    assert_eq!(tree.copies(), 0);

    tree.replace(
        HANDOFF,
        "second state",
        "second state\n\nCall the kiwi shop",
    );
    tree.index();
    tree.hand_off("third state\n", "h3").unwrap();
    let [copy] = tree.inbox().try_into().unwrap();
    assert!(copy.contains("Call the kiwi shop"), "{copy}");
    for n in 4..=6 {
        tree.index();
        tree.hand_off(&format!("state {n}\n"), &format!("h{n}"))
            .unwrap();
    }
    assert_eq!(tree.copies(), 1);
}

#[test]
fn an_agents_edit_of_a_handoff_is_brains_text_and_hides_no_hand_edit_under_it() {
    let tree = Tree::new();
    let body = "## State\n\nfirst\n\n## Next\n\nship\n";
    let agent_edits = |id: &str, key: &str| {
        let rev = tree.rows(HANDOFF)[0].0;
        let req = edit_req(id, rev, "State", key, key);
        edit(&tree.writer, &Access::all(), req).unwrap();
    };
    let id = tree.hand_off(body, "h1").unwrap().id;
    agent_edits(&id, "e1");
    tree.hand_off(body, "h2").unwrap();
    assert_eq!(tree.copies(), 0);

    tree.replace(HANDOFF, "ship", "ship and call the kiwi shop");
    tree.index();
    agent_edits(&id, "e2");
    tree.hand_off(body, "h3").unwrap();
    let [copy] = tree.inbox().try_into().unwrap();
    assert!(copy.contains("call the kiwi shop"), "{copy}");
}

#[test]
fn ingest_reindex_consolidate_and_git_never_make_brains_handoff_look_edited() {
    let mut tree = Tree::new();
    tree.hand_off("first state\n", "h1").unwrap();
    let first = tree.text(HANDOFF);
    tree.hand_off("second state\n", "h2").unwrap();

    // A checkout of an older version, then one with Windows line endings
    tree.put(HANDOFF, &first);
    tree.index();
    tree.hand_off("third state\n\nin two parts\n", "h3")
        .unwrap();
    let text = tree.text(HANDOFF);
    tree.put(HANDOFF, text.replace('\n', "\r\n"));
    tree.index();
    tree.hand_off("fourth state, ready tomorrow\n", "h4")
        .unwrap();
    assert_eq!(tree.copies(), 0);

    consolidate::run(
        &tree.writer,
        &tree.config,
        consolidate::Options {
            dry_run: false,
            today: 20_000,
        },
    )
    .unwrap();
    assert!(!tree.text(HANDOFF).contains("tomorrow"));
    tree.hand_off("fifth state\n", "h5").unwrap();
    assert_eq!(tree.copies(), 0);

    // The events are gone after a reindex, and the mark in the file is not
    tree.reindex();
    tree.hand_off("sixth state\n", "h6").unwrap();
    assert_eq!(tree.copies(), 0);
}

#[test]
fn a_handoff_from_before_the_mark_is_kept_only_when_brain_may_not_have_written_it() {
    let tree = Tree::new();
    let mut n = 0;
    let mut next = || {
        n += 1;
        tree.hand_off(&format!("state {n}\n"), &format!("h{n}"))
            .unwrap();
        tree.copies()
    };
    next();
    tree.unmark(HANDOFF);
    assert_eq!(next(), 0, "the newest handoff event vouches for the text");

    tree.unmark(HANDOFF);
    tree.replace(HANDOFF, "state 2", "The owner wrote this");
    tree.index();
    assert_eq!(next(), 1, "an edit raised the rev past the event");

    tree.unmark(HANDOFF);
    tree.sql("DELETE FROM events");
    assert_eq!(next(), 2, "nothing vouches for the text");
    assert_eq!(next(), 2, "the new handoff has the mark");
}

#[test]
fn a_handoff_the_owner_made_after_removing_brains_is_kept_at_the_same_rev() {
    let tree = Tree::new();
    tree.hand_off("first state\n", "h1").unwrap();
    fs::remove_file(tree.file(HANDOFF)).unwrap();
    tree.put("vault/global/other.md", "# Other\n");
    tree.index();
    tree.put(HANDOFF, "The owner started over\n");
    tree.index();
    assert_eq!(tree.rows(HANDOFF)[0].0, 1);
    tree.hand_off("second state\n", "h2").unwrap();
    assert_eq!(tree.copies(), 1);
}

#[test]
fn a_changed_memory_file_with_no_rev_replaces_only_a_body_brain_wrote() {
    let tree = Tree::new();
    let first = land(&tree, "a fact\n", None, "m1").unwrap();
    assert_eq!(
        land(&tree, "a fact\n", None, "m2").unwrap().status,
        "unchanged"
    );
    let second = land(&tree, "a second fact\n", None, "m3").unwrap();
    assert_eq!((second.status.as_str(), second.rev), ("active", 2));

    // A note from before the mark, vouched for by its event
    tree.unmark(&first.path);
    let third = land(&tree, "a third fact\n", None, "m4").unwrap();
    assert_eq!((third.status.as_str(), third.rev), ("active", 3));

    for marked in [true, false] {
        if !marked {
            tree.unmark(&first.path);
        }
        let edited = tree.replace(&first.path, "a third fact", "a third fact\n\nThe owner's");
        tree.index();
        let parked = land(&tree, "a newer fact\n", None, &format!("m5-{marked}")).unwrap();
        assert_eq!(parked.status, "conflict", "{marked}");
        assert_eq!(tree.text(&first.path), edited);
    }
}

#[test]
fn a_memory_note_edited_before_a_reindex_is_still_kept() {
    let mut tree = Tree::new();
    let first = land(&tree, "a fact\n", None, "m1").unwrap();
    let edited = tree.replace(&first.path, "a fact", "The owner's fact");
    tree.reindex();
    assert_eq!(tree.rows(&first.path)[0].0, 1);
    let parked = land(&tree, "a newer fact\n", None, "m2").unwrap();
    assert_eq!(parked.status, "conflict");
    assert_eq!(tree.text(&first.path), edited);
}

#[test]
fn a_memory_file_replaces_the_note_an_import_wrote() {
    let tree = Tree::new();
    let path = "vault/projects/shop/memory/fact.md";
    let imported = super::memory_note("-src-shop", "fact.md", "shop", "a fact\n");
    tree.put(path, &imported.text);
    tree.index();
    let same = land(&tree, "a fact\n", None, "m1").unwrap();
    assert_eq!(same.status, "unchanged");
    let next = land(&tree, "a newer fact\n", None, "m2").unwrap();
    assert_eq!((next.status.as_str(), next.rev), ("active", 2));
}

#[test]
fn a_write_never_replaces_a_note_the_owner_moved_to_another_scope() {
    let tree = Tree::new();
    let entries = "vault/projects/shop/learnings/deploy/entries.md";
    let memory_path = "vault/projects/shop/memory/fact.md";
    for indexed in [false, true] {
        let text = format!("---\nscope: personal\n---\n\nprivate {indexed}\n");
        for path in [HANDOFF, entries, memory_path] {
            tree.put(path, &text);
        }
        if indexed {
            ingest(&tree.config, &tree.writer).unwrap();
        }
        let key = |kind: &str| format!("{kind}-{indexed}");
        for result in [
            tree.hand_off("state\n", &key("h")),
            append(&tree, "a learning", &key("e")),
            land(&tree, "a fact\n", None, &key("m")),
        ] {
            assert!(result.unwrap_err().is::<AclDeny>());
        }
        for path in [HANDOFF, entries, memory_path] {
            assert_eq!(tree.text(path), text, "{path}");
            tree.assert_indexed(path);
        }
    }
}

#[test]
fn brains_own_writes_and_an_indexed_file_never_look_like_a_hand_edit() {
    let tree = Tree::new();
    for n in 1..=3 {
        let written = tree
            .hand_off(&format!("state {n}\n"), &format!("h{n}"))
            .unwrap();
        assert_eq!(written.rev, n);
    }
    let note = tree.note("own");
    let mut rev = note.rev;
    for n in 0..3 {
        let req = edit_req(
            &note.id,
            rev,
            "Note",
            &format!("text {n}"),
            &format!("e{n}"),
        );
        rev = edit(&tree.writer, &Access::all(), req).unwrap().rev;
    }
    assert_eq!(rev, note.rev + 3);

    // Windows line endings and a missing last line break are bytes like any other
    let path = "vault/global/windows.md";
    tree.put(
        path,
        "---\r\nname: windows\r\n---\r\n\r\n## Note\r\n\r\nold",
    );
    ingest(&tree.config, &tree.writer).unwrap();
    let id: i64 = open_reader(&tree.config.index_db())
        .unwrap()
        .query_row("SELECT id FROM docs WHERE path = ?1", [path], |row| {
            row.get(0)
        })
        .unwrap();
    let req = edit_req(&format!("index:{id}"), 1, "Note", "new", "win");
    assert_eq!(edit(&tree.writer, &Access::all(), req).unwrap().rev, 2);

    // With its file gone a handoff has nothing to keep
    fs::remove_file(tree.file(HANDOFF)).unwrap();
    assert_eq!(tree.hand_off("state 4\n", "h4").unwrap().rev, 4);
    assert_eq!(tree.inbox(), Vec::<String>::new());
}

#[test]
fn a_replay_after_a_crash_between_the_file_and_the_index_keeps_no_copy() {
    let tree = Tree::new();
    tree.hand_off("first state\n", "h1").unwrap();
    remember(
        &tree.writer,
        &Access::all(),
        remember_req("fact", "a fact\n", "r1"),
    )
    .unwrap();
    // The files are renamed and the transaction that held the rows and the keys is lost
    Connection::open(tree.config.index_db())
        .unwrap()
        .execute_batch(
            "UPDATE docs SET hash = 'before' WHERE name = 'handoff';
             DELETE FROM docs WHERE name = 'fact';
             DELETE FROM idempotency;",
        )
        .unwrap();
    tree.hand_off("first state\n", "h1").unwrap();
    assert_eq!(tree.inbox(), Vec::<String>::new());
    let again = remember(
        &tree.writer,
        &Access::all(),
        remember_req("fact", "a fact\n", "r1"),
    )
    .unwrap();
    assert_eq!(again.path, "vault/projects/shop/memory/fact.md");

    // A replay with a lost key keeps each text the owner wrote since, never one copy over another
    for (n, text) in ["one edit", "another edit"].into_iter().enumerate() {
        tree.replace(HANDOFF, "first state", text);
        Connection::open(tree.config.index_db())
            .unwrap()
            .execute("DELETE FROM idempotency", [])
            .unwrap();
        tree.hand_off("first state\n", "h1").unwrap();
        assert_eq!(tree.inbox().len(), n + 1);
    }
}

fn append(tree: &Tree, text: &str, key: &str) -> Result<Written> {
    append_as(tree, &Access::all(), text, key)
}

fn append_as(tree: &Tree, access: &Access, text: &str, key: &str) -> Result<Written> {
    append_in(tree, access, ("project", Some("shop")), text, key)
}

fn append_in(
    tree: &Tree,
    access: &Access,
    (scope, project): (&str, Option<&str>),
    text: &str,
    key: &str,
) -> Result<Written> {
    append_entries(
        &tree.writer,
        access,
        AppendEntries {
            scope: scope.into(),
            project: project.map(str::to_string),
            topic: "deploy".into(),
            candidates: vec![Candidate {
                scope: scope.into(),
                project: project.map(str::to_string),
                topic: "deploy".into(),
                text: text.into(),
                sessions: vec!["sess-1".into()],
            }],
            agent: "claude".into(),
            session: "sess-1".into(),
            idempotency_key: key.into(),
        },
    )
}

#[test]
fn a_learning_is_added_to_entries_the_owner_started_by_hand() {
    let tree = Tree::new();
    let path = "vault/projects/shop/learnings/deploy/entries.md";
    let own = "# deploy entries\n\nThe owner wrote kiwiword\n";
    tree.put(path, own);
    // A file that names no scope is refused, since its text could be private
    let err = append(&tree, "Deploys fail when the vault is locked", "a0").unwrap_err();
    assert!(err.is::<AclDeny>(), "{err}");
    assert_eq!(tree.text(path), own);
    tree.put(path, format!("---\nscope: project\n---\n\n{own}"));
    append(&tree, "Deploys fail when the vault is locked", "a1").unwrap();
    let text = tree.text(path);
    assert!(text.contains("The owner wrote kiwiword"), "{text}");
    assert!(text.contains("Deploys fail when"), "{text}");
    tree.assert_indexed(path);
}

fn land(tree: &Tree, text: &str, rev: Option<i64>, key: &str) -> Result<Written> {
    memory(&tree.writer, &Access::all(), memory_req(text, rev, key))
}

fn memory_req(text: &str, rev: Option<i64>, key: &str) -> MemoryFile {
    MemoryFile {
        project: "shop".into(),
        dir: "-src-shop".into(),
        name: "fact.md".into(),
        text: text.into(),
        rev,
        idempotency_key: key.into(),
    }
}

#[test]
fn a_changed_memory_file_waits_in_the_inbox_beside_an_unindexed_hand_edit() {
    for known in [true, false] {
        let tree = Tree::new();
        let first = land(&tree, "a fact\n", None, "m1").unwrap();
        let edited = tree.replace(&first.path, "a fact", "The owner's fact");
        let parked = land(&tree, "a newer fact\n", known.then_some(first.rev), "m2").unwrap();
        assert_eq!(parked.status, "conflict", "{known}");
        assert_eq!(tree.text(&first.path), edited);
    }
}

#[test]
fn remember_never_replaces_a_file_the_index_has_not_seen() {
    let tree = Tree::new();
    let path = "vault/projects/shop/memory/fact.md";
    let own = "---\nname: other\n---\n\nThe owner wrote this\n";
    tree.put(path, own);
    tree.put(
        "vault/projects/shop/memory/fact--proposal.md",
        "The owner's second\n",
    );
    let written = remember(
        &tree.writer,
        &Access::all(),
        remember_req("fact", "the agent's fact\n", "r1"),
    )
    .unwrap();
    assert_eq!(
        written.path,
        "vault/projects/shop/memory/fact--proposal-2.md"
    );
    assert_eq!(tree.text(path), own);
}

#[test]
fn remember_sees_an_always_flag_set_by_hand_before_the_index_does() {
    let tree = Tree::new();
    let rule = tree.note("rule");
    tree.replace(&rule.path, "status: active", "status: active\nalways: true");
    let written = remember(
        &tree.writer,
        &Access::all(),
        remember_req("rule", "another rule\n", "r2"),
    )
    .unwrap();
    assert_eq!(written.superseded, Vec::<String>::new());
    assert!(written.path.ends_with("rule--proposal.md"), "{written:?}");
    assert!(statuses(&tree.config, "rule").contains(&(rule.path, "active".into(), 1)));
}

#[test]
fn an_approved_rule_is_indexed_with_the_hand_edit_it_holds() {
    let tree = Tree::new();
    let rule = tree.note("approved");
    tree.replace(&rule.path, "old", "The owner wrote kiwiword");
    approve(
        &tree.writer,
        &Access::all(),
        Approve {
            id: rule.id,
            agent: "owner".into(),
            session: "o".into(),
            idempotency_key: String::new(),
        },
    )
    .unwrap();
    assert!(tree.text(&rule.path).contains("always: true"));
    assert!(tree.finds("kiwiword"));
    tree.assert_indexed(&rule.path);
}

#[test]
fn a_task_write_takes_the_scope_the_owner_just_set() {
    let tree = Tree::new();
    let path = "vault/projects/shop/todo.md";
    let add = |text: &str| {
        task::add(
            &tree.config,
            &tree.writer,
            &Access::all(),
            path,
            text,
            None,
            None,
        )
        .unwrap()
    };
    add("first");
    tree.replace(path, "scope: project", "scope: personal");
    add("second");
    let rows = tree.rows(path);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].2, "personal");
    tree.assert_indexed(path);
}

/// Holds the writer until the test lets go of the sender, or for 20 s
struct Gate(Mutex<mpsc::Receiver<()>>);

impl Apply for Gate {
    fn apply(self: Box<Self>, _cx: &ApplyCx<'_>) -> ApplyOut {
        let gate = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = gate.recv_timeout(Duration::from_secs(20));
        ApplyOut {
            result: Err(anyhow::anyhow!("gate")),
            embeds: Vec::new(),
            changed: false,
        }
    }
}

/// Saves a file as the owner does, at its turn in the writer's queue
struct OwnerSaves(PathBuf, &'static str);

impl Apply for OwnerSaves {
    fn apply(self: Box<Self>, _cx: &ApplyCx<'_>) -> ApplyOut {
        ApplyOut {
            result: fs::write(self.0, self.1)
                .map_err(Into::into)
                .and_then(|()| Err(anyhow::anyhow!("no note"))),
            embeds: Vec::new(),
            changed: false,
        }
    }
}

#[test]
fn an_ingest_that_read_a_file_before_a_write_indexes_what_the_file_holds() {
    race(None);
    race(Some("The owner saved again\n"));
}

fn race(saved_after: Option<&'static str>) {
    let tree = Tree::new();
    tree.hand_off("first state\n", "h1").unwrap();
    let edited = tree.replace(HANDOFF, "first state", "The owner wrote this");
    let (release, gate) = mpsc::channel();
    tree.writer
        .apply_nowait(Box::new(Gate(Mutex::new(gate))))
        .unwrap();
    // The handoff waits for the writer ahead of the ingest, which reads the edit it replaces
    tree.writer
        .apply_nowait(Box::new(HandoffJob {
            req: handoff_req("second state\n", "h2"),
            access: Access::all(),
            by: HandoffBy::Agent,
        }))
        .unwrap();
    if let Some(text) = saved_after {
        let job = OwnerSaves(tree.file(HANDOFF), text);
        tree.writer.apply_nowait(Box::new(job)).unwrap();
    }
    let before = prepared(&tree.config.vault);
    thread::scope(|scope| {
        let pass = scope.spawn(|| ingest(&tree.config, &tree.writer).unwrap());
        let deadline = Instant::now() + Duration::from_secs(10);
        while prepared(&tree.config.vault) == before {
            assert!(Instant::now() < deadline, "the ingest read no file");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(tree.text(HANDOFF), edited);
        drop(release);
        pass.join().unwrap();
    });
    tree.assert_indexed(HANDOFF);
    if let Some(text) = saved_after {
        assert_eq!(tree.text(HANDOFF), text);
        return;
    }

    assert!(tree.text(HANDOFF).contains("second state"));
    assert_eq!(tree.rows(HANDOFF)[0].0, 3);

    // So the next write meets no edit, and only the owner's text was kept
    tree.hand_off("third state\n", "h3").unwrap();
    assert_eq!(tree.inbox().len(), 1);
}

#[test]
fn a_frontmatter_edit_gets_one_copy_and_a_stale_mark_from_decay_none() {
    for indexed in [true, false] {
        let tree = Tree::new();
        tree.hand_off("first state\n", "h1").unwrap();
        tree.replace(HANDOFF, "status: active", "status: active\npinned: true");
        if indexed {
            tree.index();
        }
        tree.hand_off("second state\n", "h2").unwrap();
        let [copy] = tree.inbox().try_into().unwrap();
        assert!(copy.contains("pinned: true"), "{copy}");

        let options = decay::Options {
            dry_run: false,
            today: today() + 60,
            repos: None,
            scan: None,
        };
        decay::run(&tree.writer, &tree.config, &options).unwrap();
        let text = tree.text(HANDOFF);
        assert!(text.contains("status: stale"), "{text}");
        tree.hand_off("third state\n", "h3").unwrap();
        assert_eq!(tree.copies(), 1);
    }
}

#[test]
fn a_memory_file_with_the_rev_a_reindex_gave_back_never_replaces_a_hand_edit() {
    let mut tree = Tree::new();
    let first = land(&tree, "a fact\n", None, "m1").unwrap();
    let edited = tree.replace(&first.path, "a fact", "The owner's fact");
    tree.reindex();
    assert_eq!(tree.rows(&first.path)[0].0, first.rev);
    let parked = land(&tree, "a newer fact\n", Some(first.rev), "m2").unwrap();
    assert_eq!(parked.status, "conflict");
    assert_eq!(tree.text(&first.path), edited);
}

#[test]
fn a_copy_of_a_handoff_that_names_no_scope_brain_knows_is_private() {
    for (from, to) in [
        ("scope: project\n", ""),
        ("scope: project", "scope: Project"),
        ("---\nname: handoff", "--- \nname: handoff"),
        ("---\nname: handoff", "name: handoff"),
    ] {
        for indexed in [true, false] {
            let tree = Tree::new();
            tree.hand_off("first state\n", "h1").unwrap();
            tree.replace(HANDOFF, from, to);
            if indexed {
                tree.index();
            }
            // The row may hold the wider scope of the folder, and the project's agent still lands
            let req = handoff_req("second state\n", "h2");
            handoff(&tree.writer, &agent_of_shop(), req).unwrap();
            let [copy] = tree.inbox().try_into().unwrap();
            assert!(
                copy.contains("\nscope: personal\nconflict_target"),
                "{to} {indexed}: {copy}"
            );
        }
    }
}

#[test]
fn a_memory_note_nobody_vouches_for_is_kept_also_at_the_rev_the_client_knows() {
    for (from, to) in [
        ("scope: project", "scope: project\ntags: [open"),
        ("memory_hash: ", "note: "),
        ("---\n", "--- \n"),
    ] {
        for known in [true, false] {
            let mut tree = Tree::new();
            let first = land(&tree, "a fact\n", None, "m1").unwrap();
            // The first write leaves one row at rev 1, and the owner's note comes back at rev 2
            tree.reindex();
            tree.replace(&first.path, "a fact", "The owner's fact");
            let edited = tree.replace(&first.path, from, to);
            tree.index();
            let rev = tree.rows(&first.path)[0].0;
            assert_eq!(rev, 2);
            let parked = land(&tree, "a newer fact\n", known.then_some(rev), "m2").unwrap();
            assert_eq!(parked.status, "conflict", "{to} {known}");
            assert_eq!(tree.text(&first.path), edited);
        }
    }
}

#[test]
fn a_damaged_memory_note_a_reindex_took_in_is_kept() {
    let mut tree = Tree::new();
    let first = land(&tree, "a fact\n", None, "m1").unwrap();
    tree.replace(&first.path, "a fact", "The owner's fact");
    let edited = tree.replace(&first.path, "scope: project", "scope: project\ntags: [open");
    tree.reindex();
    assert_eq!(tree.rows(&first.path)[0].0, first.rev);
    let parked = land(&tree, "a newer fact\n", Some(first.rev), "m2").unwrap();
    assert_eq!(parked.status, "conflict");
    assert_eq!(tree.text(&first.path), edited);
}

#[test]
fn the_first_save_after_an_upgrade_lands_with_the_rev_the_client_knows() {
    // A note an older version landed, vouched for by its event
    let tree = Tree::new();
    land(&tree, "a fact\n", None, "m1").unwrap();
    let second = land(&tree, "a second fact\n", Some(1), "m2").unwrap();
    tree.unmark(&second.path);
    let third = land(&tree, "a third fact\n", Some(2), "m3").unwrap();
    assert_eq!((third.status.as_str(), third.rev), ("active", 3));

    // A note an import wrote twice, whose rev the client learned from an unchanged file
    let tree = Tree::new();
    let path = "vault/projects/shop/memory/fact.md";
    for text in ["a fact\n", "a second fact\n"] {
        let imported = super::memory_note("-src-shop", "fact.md", "shop", text);
        tree.put(path, &imported.text);
        tree.index();
    }
    let same = land(&tree, "a second fact\n", None, "m1").unwrap();
    assert_eq!((same.status.as_str(), same.rev), ("unchanged", 2));
    // Nothing in the file or the events tells it from a note the owner wrote, so it is kept once
    let next = land(&tree, "a third fact\n", Some(2), "m2").unwrap();
    assert_eq!(next.status, "conflict");
}

fn agent_of_shop() -> Access {
    access("{ scope = \"project\", project = \"shop\", perm = \"write\" }")
}

#[test]
fn a_learning_keeps_the_frontmatter_the_owner_wrote() {
    let tree = Tree::new();
    let path = "vault/projects/shop/learnings/deploy/entries.md";
    append(&tree, "Deploys fail when the vault is locked", "a1").unwrap();
    tree.replace(path, "status: active", "status: active\npinned: true");
    tree.replace(path, "title: \"deploy entries\"", "title: Lessons");
    let second = append(&tree, "The nightly job needs a writable folder", "a2").unwrap();
    assert_eq!(second.rev, 3);
    let text = tree.text(path);
    assert!(text.contains("pinned: true\n"), "{text}");
    assert!(text.contains("title: Lessons\n"), "{text}");
    assert_eq!(text.matches("\n## ").count(), 2, "{text}");
    tree.assert_indexed(path);
}

#[test]
fn a_learning_is_refused_when_the_owner_gave_its_file_to_others_or_made_it_a_rule() {
    let path = "vault/projects/shop/learnings/deploy/entries.md";
    for (from, to) in [
        ("scope: project", "scope: global"),
        ("project: shop", "project: tenor"),
        ("scope: project", "scope: project\ntags: [open"),
        ("scope: project\n", ""),
        ("scope: project", "scope: Personal"),
        ("---\nname: ", "--- \nname: "),
        ("status: active", "status: active\nalways: true"),
    ] {
        let tree = Tree::new();
        append(&tree, "Deploys fail when the vault is locked", "a1").unwrap();
        let edited = tree.replace(path, from, to);
        let err = append_as(&tree, &agent_of_shop(), "Another learning here", "a2").unwrap_err();
        assert_eq!(err.is::<WriteDeny>(), to.contains("always"), "{to}: {err}");
        assert_eq!(err.is::<AclDeny>(), !to.contains("always"), "{to}: {err}");
        assert_eq!(tree.text(path), edited);
    }
}

#[test]
fn remember_never_replaces_a_file_with_the_same_text_that_is_not_its_own() {
    let path = "vault/projects/shop/memory/fact.md";
    for (from, to) in [
        ("scope: project", "scope: personal"),
        ("source: ", "source: mine # "),
    ] {
        for indexed in [true, false] {
            let tree = Tree::new();
            let req = |key: &str| remember_req("fact", "the same fact\n", key);
            remember(&tree.writer, &Access::all(), req("r1")).unwrap();
            let edited = tree
                .replace(path, from, to)
                .replace("name: fact", "name: other")
                .replace("\ntype: ", "\ntype: other-");
            tree.put(path, &edited);
            if indexed {
                tree.index();
            } else {
                tree.sql("DELETE FROM docs");
            }
            let again = remember(&tree.writer, &Access::all(), req("r2")).unwrap();
            assert_ne!(again.path, path, "{to} {indexed}");
            assert_eq!(tree.text(path), edited, "{to} {indexed}");
        }
    }
}

fn access(grants: &str) -> Access {
    Acl::parse(&format!("[client.a]\ngrants = [{grants}]"))
        .unwrap()
        .access_for("a")
}

#[test]
fn a_learning_needs_the_grant_of_the_global_or_personal_note_it_is_added_to() {
    for scope in ["global", "personal"] {
        let tree = Tree::new();
        let path = format!("vault/{scope}/learnings/deploy/entries.md");
        let at = |access: &Access, project: Option<&str>, text: &str, key: &str| {
            append_in(&tree, access, (scope, project), text, key)
        };
        at(
            &Access::all(),
            Some("tenor"),
            "Deploys fail when the vault is locked",
            "a1",
        )
        .unwrap();
        let before = tree.text(&path);
        let shop = access(&format!(
            "{{ scope = \"{scope}\", project = \"shop\", perm = \"admin\" }}"
        ));
        let err = at(&shop, Some("shop"), "Another learning here", "a2").unwrap_err();
        assert!(err.is::<AclDeny>(), "{err}");
        assert_eq!(tree.text(&path), before);

        // Whoever may write the note adds to it, and the note stays in its project
        let whole = access(&format!("{{ scope = \"{scope}\", perm = \"write\" }}"));
        at(&whole, Some("shop"), "Another learning here", "a3").unwrap();
        let text = tree.text(&path);
        assert!(text.contains("project: tenor\n"), "{text}");
        assert_eq!(text.matches("\n## ").count(), 2, "{text}");

        // An admin of the project the request names is no admin of the note
        tree.replace(&path, "status: active", "status: active\nalways: true");
        let mixed = access(&format!(
            "{{ scope = \"{scope}\", perm = \"write\" }}, {{ scope = \"{scope}\", project = \"shop\", perm = \"admin\" }}"
        ));
        let err = at(&mixed, Some("shop"), "A third learning now", "a4").unwrap_err();
        assert!(err.is::<WriteDeny>(), "{err}");
    }
}

#[test]
fn a_note_the_owner_gave_to_another_project_or_scope_needs_a_grant_there() {
    let memory_path = "vault/projects/shop/memory/fact.md";
    for (from, to) in [
        ("project: shop", "project: tenor"),
        ("scope: project", "scope: global"),
    ] {
        let tree = Tree::new();
        tree.hand_off("first state\n", "h1").unwrap();
        land(&tree, "a fact\n", None, "m1").unwrap();
        let handoff_text = tree.replace(HANDOFF, from, to);
        let memory_text = tree.replace(memory_path, from, to);
        let agent = agent_of_shop();
        let req = handoff_req("second state\n", "h2");
        let err = handoff(&tree.writer, &agent, req).unwrap_err();
        assert!(err.is::<AclDeny>(), "{to}: {err}");
        let err = memory(
            &tree.writer,
            &agent,
            memory_req("a newer fact\n", None, "m2"),
        );
        assert!(err.unwrap_err().is::<AclDeny>(), "{to}");
        assert_eq!(tree.text(HANDOFF), handoff_text);
        assert_eq!(tree.text(memory_path), memory_text);

        tree.hand_off("third state\n", "h3").unwrap();
        assert_eq!(tree.copies(), 1, "{to}");
    }
}

#[test]
fn a_parked_memory_file_keeps_its_own_scope() {
    let tree = Tree::new();
    let first = land(&tree, "a fact\n", None, "m1").unwrap();
    tree.replace(&first.path, "scope: project", "scope: global");
    tree.index();
    assert_eq!(tree.rows(&first.path)[0].2, "global");
    let parked = land(&tree, "a newer fact\n", None, "m2").unwrap();
    assert_eq!(
        (parked.status.as_str(), parked.scope.as_str()),
        ("conflict", "project")
    );
    let [copy] = tree.inbox().try_into().unwrap();
    assert!(copy.contains("\nscope: project\nproject: shop\n"), "{copy}");
}

/// Catches up with the given paths and writes nothing
struct CatchUp(Vec<String>);

impl Apply for CatchUp {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        finish(caught_up(cx, &self.0, || Ok(nothing_written())))
    }
}

#[test]
fn an_edit_indexed_before_another_file_fails_still_gets_its_vectors() {
    let tree = Tree::with_embedder();
    let note = tree.note("first");
    tree.replace(&note.path, "old", "The owner wrote kiwiword");
    let folder = "vault/global/folder.md";
    fs::create_dir_all(tree.file(folder)).unwrap();
    let job = CatchUp(vec![note.path, folder.into()]);
    tree.writer.apply(Box::new(job)).unwrap_err();
    assert!(tree.finds("kiwiword"));
    tree.wait_for_vectors();
}

#[test]
fn a_caller_without_a_grant_never_makes_brain_read_or_index_a_note() {
    let tree = Tree::new();
    let mut req = remember_req("secret", "## Note\n\nold\n", "p1");
    (req.scope, req.project) = ("personal".into(), None);
    let note = remember(&tree.writer, &Access::all(), req).unwrap();
    tree.replace(&note.path, "old", "The owner wrote this");
    let before = tree.rows(&note.path);
    let access = agent_of_shop();
    let edited = edit(
        &tree.writer,
        &access,
        edit_req(&note.id, note.rev, "Note", "new", "e1"),
    );
    let forgotten = forget(&tree.writer, &access, forget_req(&note.id, note.rev, "f1"));
    let added = task::add(
        &tree.config,
        &tree.writer,
        &access,
        &note.path,
        "a task",
        None,
        None,
    );
    for result in [edited, forgotten] {
        assert!(result.unwrap_err().is::<AclDeny>());
    }
    added.unwrap_err();
    assert_eq!(tree.rows(&note.path), before);
}

#[test]
fn an_agents_task_write_is_brains_text_and_the_owners_is_not() {
    let tree = Tree::new();
    tree.hand_off("## Next\n\n- [ ] ship\n", "h1").unwrap();
    let add = |access: &Access, text: &str| {
        task::add(
            &tree.config,
            &tree.writer,
            access,
            HANDOFF,
            text,
            None,
            None,
        )
        .unwrap();
        tree.assert_indexed(HANDOFF);
    };
    add(&agent_of_shop(), "an agent's task");
    tree.hand_off("second state\n", "h2").unwrap();
    assert_eq!(tree.copies(), 0);
    add(&Access::all(), "the owner's task");
    tree.hand_off("third state\n", "h3").unwrap();
    assert_eq!(tree.copies(), 1);
}

#[test]
fn a_file_that_is_not_text_answers_like_a_missing_grant() {
    let entries = "vault/projects/shop/learnings/deploy/entries.md";
    let memory_path = "vault/projects/shop/memory/fact.md";
    for known in [true, false] {
        let tree = Tree::new();
        if known {
            tree.hand_off("state\n", "h0").unwrap();
            append(&tree, "Deploys fail when the vault is locked", "e0").unwrap();
            land(&tree, "a fact\n", None, "m0").unwrap();
        }
        let bytes = b"The owner wrote caf\xe9\n";
        for path in [HANDOFF, entries, memory_path] {
            tree.put(path, bytes);
        }
        for result in [
            tree.hand_off("new state\n", "h1"),
            append(&tree, "Another learning here", "e1"),
            land(&tree, "a newer fact\n", known.then_some(1), "m1"),
        ] {
            let err = result.unwrap_err();
            assert!(err.is::<AclDeny>(), "{known}: {err:#}");
        }
        for path in [HANDOFF, entries, memory_path] {
            assert_eq!(fs::read(tree.file(path)).unwrap(), bytes, "{path}");
        }
    }
}

#[test]
fn only_an_admin_replaces_a_handoff_or_memory_note_the_owner_made_a_rule() {
    for indexed in [true, false] {
        let tree = Tree::new();
        let agent = agent_of_shop();
        handoff(&tree.writer, &agent, handoff_req("first state\n", "h1")).unwrap();
        // The next normal handoff of the same agent always lands
        handoff(&tree.writer, &agent, handoff_req("second state\n", "h2")).unwrap();
        let first = land(&tree, "a fact\n", None, "m1").unwrap();
        let rule = "status: active\nalways: true";
        let texts = [HANDOFF, &first.path].map(|path| {
            if path == HANDOFF {
                tree.replace(path, "status: active", rule)
            } else {
                tree.replace(path, "scope: project", "scope: project\nalways: true")
            }
        });
        if indexed {
            tree.index();
        }
        let refused = [
            handoff(&tree.writer, &agent, handoff_req("third state\n", "h3")),
            memory(
                &tree.writer,
                &agent,
                memory_req("a newer fact\n", Some(2), "m2"),
            ),
        ];
        for result in refused {
            let err = result.unwrap_err();
            assert!(err.is::<WriteDeny>(), "{indexed}: {err:#}");
        }
        assert_eq!([HANDOFF, &first.path].map(|path| tree.text(path)), texts);

        tree.hand_off("fourth state\n", "h4").unwrap();
        let [copy] = tree.inbox().try_into().unwrap();
        assert!(copy.contains("always: true"), "{copy}");
    }
}

#[test]
fn an_old_answer_never_vouches_for_a_note_the_owner_made_at_its_path_and_rev() {
    let tree = Tree::new();
    let path = "vault/projects/shop/memory/fact.md";
    let write = |text: &str| {
        tree.put(
            path,
            super::memory_note("-src-shop", "fact.md", "shop", text).text,
        );
        tree.index();
    };
    write("a fact\n");
    write("a second fact\n");
    let same = land(&tree, "a second fact\n", None, "m1").unwrap();
    assert_eq!((same.status.as_str(), same.rev), ("unchanged", 2));

    fs::remove_file(tree.file(path)).unwrap();
    tree.put("vault/global/other.md", "# Other\n");
    tree.index();
    write("The owner started over\n");
    write("The owner wrote more\n");
    let own = tree.text(path);
    assert_eq!(tree.rows(path)[0].0, 2);
    let parked = land(&tree, "a third fact\n", Some(2), "m2").unwrap();
    assert_eq!(parked.status, "conflict");
    assert_eq!(tree.text(path), own);
}

#[test]
fn an_unreadable_file_fails_every_write_and_never_shows_its_path() {
    let tree = Tree::new();
    let note = tree.note("locked");
    let entries = "vault/projects/shop/learnings/deploy/entries.md";
    let memory_path = "vault/projects/shop/memory/fact.md";
    // A folder at the path fails to read for root too, unlike a file with no permission
    let folder = |path: &str| {
        let _ = fs::remove_file(tree.file(path));
        fs::create_dir_all(tree.file(path)).unwrap();
    };
    for path in [&note.path, HANDOFF, entries, memory_path] {
        folder(path);
    }
    for result in [
        edit(
            &tree.writer,
            &Access::all(),
            edit_req(&note.id, note.rev, "Note", "new", "e1"),
        ),
        forget(
            &tree.writer,
            &Access::all(),
            forget_req(&note.id, note.rev, "f1"),
        ),
        tree.hand_off("state\n", "h1"),
        append(&tree, "Another learning here", "a1"),
        land(&tree, "a fact\n", None, "m1"),
    ] {
        let err = result.unwrap_err();
        assert_eq!(err.to_string(), "the note's file cannot be read");
    }
}

#[test]
fn a_write_by_id_or_path_obeys_the_scope_and_rule_the_owner_just_set() {
    for (from, to) in [
        ("scope: project", "scope: personal"),
        ("project: shop", "project: tenor"),
        ("status: active", "status: active\nalways: true"),
    ] {
        let rule = to.contains("always");
        let tree = Tree::new();
        let agent = agent_of_shop();
        let note = tree.note("guarded");
        let edited = tree.replace(&note.path, from, to);
        // The rev after the catch-up, so only the scope and the rule can refuse
        for rev in [note.rev, note.rev + 1] {
            let key = |kind: &str| format!("{kind}-{rev}");
            let add = task::add(
                &tree.config,
                &tree.writer,
                &agent,
                &note.path,
                "a task",
                None,
                None,
            );
            let results = [
                edit(
                    &tree.writer,
                    &agent,
                    edit_req(&note.id, rev, "Note", "new", &key("e")),
                ),
                forget(&tree.writer, &agent, forget_req(&note.id, rev, &key("f"))),
            ];
            for err in results
                .into_iter()
                .map(Result::unwrap_err)
                .chain([add.err().unwrap()])
            {
                assert_eq!(err.is::<WriteDeny>(), rule, "{to}: {err:#}");
                assert!(!err.is::<Conflict>(), "{to}: a refusal names the rev");
            }
        }
        assert_eq!(tree.text(&note.path), edited, "{to}");
    }
}

#[test]
fn a_secret_in_a_hand_edit_never_reaches_the_index_an_event_or_a_copy() {
    let mut tree = Tree::new();
    let entries = "vault/projects/shop/learnings/deploy/entries.md";
    let secret = github_token();
    tree.hand_off("state\n", "h0").unwrap();
    append(&tree, "Deploys fail when the vault is locked", "a0").unwrap();
    let fact = land(&tree, "a fact\n", None, "m0").unwrap();
    let notes = ["edited", "gone", "rule", "tasked"].map(|name| {
        let req = remember_req(name, &format!("## Note\n\n{name} {name}\n"), name);
        remember(&tree.writer, &Access::all(), req).unwrap()
    });
    let paths: Vec<&str> = notes
        .iter()
        .map(|note| note.path.as_str())
        .chain([HANDOFF, entries, &fact.path])
        .collect();
    for path in &paths {
        let text = tree.text(path);
        tree.put(path, format!("{text}\nThe key is {secret}\n"));
    }

    let all = Access::all();
    let [edited, gone, rule, tasked] = &notes;
    for note in [edited, gone] {
        let req = edit_req(&note.id, note.rev, "Note", "new", &note.path);
        assert_eq!(conflict_rev(edit(&tree.writer, &all, req)), 2);
    }
    let req = edit_req(&edited.id, 2, "Note", "new", "e2");
    edit(&tree.writer, &all, req).unwrap();
    forget(&tree.writer, &all, forget_req(&gone.id, 2, "f2")).unwrap();
    let approved = Approve {
        id: rule.id.clone(),
        agent: "owner".into(),
        session: "o".into(),
        idempotency_key: String::new(),
    };
    approve(&tree.writer, &all, approved).unwrap();
    task::add(
        &tree.config,
        &tree.writer,
        &all,
        &tasked.path,
        "a task",
        None,
        None,
    )
    .unwrap();
    tree.hand_off("next\n", "h1").unwrap();
    append(&tree, "Another learning here", "a1").unwrap();
    land(&tree, "a newer fact\n", None, "m1").unwrap();

    let [copy, parked] = tree.inbox().try_into().unwrap();
    for text in [copy, parked] {
        assert!(!text.contains(&secret), "{text}");
    }
    drop(mem::replace(&mut tree.writer, Writer::reader_only()));
    for db in [tree.config.index_db(), tree.config.personal_db()] {
        let conn = open_reader(&db).unwrap();
        let found: i64 = conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM chunks WHERE instr(text, ?1))
                      + (SELECT COUNT(*) FROM events WHERE instr(payload, ?1))
                      + (SELECT COUNT(*) FROM ledger WHERE instr(payload, ?1))
                      + (SELECT COUNT(*) FROM idempotency WHERE instr(result, ?1))",
                [&secret],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(found, 0);
    }
}

/// The handoff a compaction summary far in the future gives
struct Summary;

impl Apply for Summary {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        let req = handoff_req("a summary\n", "s1");
        finish(summary_handoff(
            cx,
            &req,
            4_000_000_000,
            "claude:session/s".into(),
        ))
    }
}

#[test]
fn no_automatic_write_changes_a_note_the_owner_made_a_rule() {
    let entries = "vault/projects/shop/learnings/deploy/entries.md";
    for indexed in [true, false] {
        let tree = Tree::new();
        tree.hand_off("state\n", "h1").unwrap();
        append(&tree, "Deploys fail when the vault is locked", "a1").unwrap();
        let rules = [HANDOFF, entries]
            .map(|path| tree.replace(path, "status: active", "status: active\nalways: true"));
        if indexed {
            tree.index();
        }
        let summary = tree.writer.apply(Box::new(Summary)).unwrap();
        let req = Handoff {
            agent: "claude".into(),
            ..handoff_req("distilled\n", "d1")
        };
        let distilled = distilled_handoff(&tree.writer, &Access::all(), req, None).unwrap();
        assert_eq!([summary.status, distilled.status], ["kept", "kept"]);
        let err = append(&tree, "Another learning here", "a2").unwrap_err();
        assert!(err.is::<WriteDeny>(), "{err:#}");
        assert_eq!([HANDOFF, entries].map(|path| tree.text(path)), rules);
        assert_eq!(tree.copies(), 0);
    }
}

#[test]
fn a_caller_with_every_grant_never_adds_a_learning_to_a_file_that_is_not_its_topics() {
    for (scope, project, from, to) in [
        ("project", Some("shop"), "project: shop", "project: tenor"),
        ("global", None, "scope: global\n", ""),
    ] {
        let tree = Tree::new();
        let all = Access::all();
        let first = append_in(
            &tree,
            &all,
            (scope, project),
            "Deploys fail on a full disk",
            "a1",
        );
        let path = first.unwrap().path;
        let edited = tree.replace(&path, from, to);
        let err = append_in(&tree, &all, (scope, project), "Another learning here", "a2");
        assert!(err.unwrap_err().is::<AclDeny>(), "{scope}");
        assert_eq!(tree.text(&path), edited);
    }
}

#[test]
fn a_memory_file_never_replaces_an_agents_write_made_since_it_landed() {
    let tree = Tree::new();
    let first = land(&tree, "a fact\n", None, "m1").unwrap();
    // The mark follows an agent's task and the source stays, so only the rev tells of it
    task::add(
        &tree.config,
        &tree.writer,
        &agent_of_shop(),
        &first.path,
        "the agent's task",
        None,
        None,
    )
    .unwrap();
    let parked = land(&tree, "a newer fact\n", Some(first.rev), "m2").unwrap();
    assert_eq!(parked.status, "conflict");
    assert!(tree.text(&first.path).contains("the agent's task"));
}

#[test]
fn a_memory_file_never_replaces_a_note_from_another_source_at_its_path() {
    let tree = Tree::new();
    let note = tree.note("fact");
    assert_eq!(note.path, "vault/projects/shop/memory/fact.md");
    let before = tree.text(&note.path);
    let parked = land(&tree, "a newer fact\n", None, "m1").unwrap();
    assert_eq!(parked.status, "conflict");
    assert_eq!(tree.text(&note.path), before);
}

#[test]
fn remember_never_takes_a_path_the_other_database_holds() {
    let tree = Tree::new();
    let paths = ["fact.md", "fact--proposal.md"].map(|name| {
        let path = format!("vault/projects/shop/memory/{name}");
        tree.put(&path, "---\nname: mine\nscope: personal\n---\n\nprivate\n");
        path
    });
    tree.index();
    // The files are gone, and the watcher has not dropped their rows yet
    for path in &paths {
        fs::remove_file(tree.file(path)).unwrap();
    }
    let req = remember_req("fact", "the agent's fact\n", "r1");
    let written = remember(&tree.writer, &agent_of_shop(), req).unwrap();
    assert_eq!(
        written.path,
        "vault/projects/shop/memory/fact--proposal-2.md"
    );
    for path in &paths {
        assert_eq!(tree.rows(path).len(), 1, "{path}");
    }
}

const LIST: &str = "vault/inbox/proposed-always.md";

fn propose_as(tree: &Tree, access: &Access, name: &str) -> Written {
    let mut req = remember_req(name, &format!("the {name} rule\n"), name);
    req.propose_always = true;
    remember(&tree.writer, access, req).unwrap()
}

fn approve_as(tree: &Tree, access: &Access, id: &str) {
    let req = Approve {
        id: id.into(),
        agent: "claude".into(),
        session: "sess-1".into(),
        idempotency_key: String::new(),
    };
    approve(&tree.writer, access, req).unwrap();
}

fn admin_of_shop() -> Access {
    Acl::parse(
        "[client.a]\ngrants = [{ scope = \"project\", project = \"shop\", perm = \"admin\" }]\n",
    )
    .unwrap()
    .access_for("a")
}

#[test]
fn the_proposal_list_keeps_the_owners_text_and_loses_only_the_line_of_an_approved_note() {
    for indexed in [true, false] {
        let mut tree = Tree::new();
        let one = propose_as(&tree, &agent_of_shop(), "one");
        assert_eq!(tree.rows(LIST)[0].2, "global");
        let two = propose_as(&tree, &agent_of_shop(), "two");
        tree.replace(
            LIST,
            &format!("- {} two\n", two.id),
            &format!(
                "- {} two, ask about kiwiword first\n\nThe owner's plumword\n\n- not a proposal\n",
                two.id
            ),
        );
        tree.replace(LIST, "title: \"Proposed always-rules\"", "title: Mine");
        if indexed {
            tree.index();
        }
        let three = propose_as(&tree, &agent_of_shop(), "three");
        for id in [&one.id, &three.id] {
            approve_as(&tree, &admin_of_shop(), id);
        }
        approve_as(&tree, &admin_of_shop(), &two.id);
        let text = tree.text(LIST);
        for kept in [
            "two, ask about kiwiword first",
            "The owner's plumword",
            "- not a proposal",
            "title: Mine",
            "scope: global",
        ] {
            assert!(text.contains(kept), "{kept}: {text}");
        }
        for gone in [format!("- {} one", one.id), format!("- {} three", three.id)] {
            assert!(!text.contains(&gone), "{gone}: {text}");
        }
        tree.assert_indexed(LIST);
        assert!(tree.finds("plumword"));
        tree.reindex();
        tree.assert_indexed(LIST);
        assert_eq!(tree.copies(), 0);
    }
}

#[test]
fn a_secret_in_the_proposal_list_is_redacted_before_it_is_stored_or_indexed() {
    let tree = Tree::new();
    let one = propose_as(&tree, &agent_of_shop(), "one");
    let secret = github_token();
    for approved in [false, true] {
        tree.replace(
            LIST,
            "Proposed always-rules.",
            &format!("Proposed always-rules.\n- use {secret}"),
        );
        if approved {
            approve_as(&tree, &admin_of_shop(), &one.id);
        } else {
            propose_as(&tree, &agent_of_shop(), "two");
        }
        assert!(!tree.text(LIST).contains(&secret), "{approved}");
        assert!(!tree.finds(&secret), "{approved}");
        tree.assert_indexed(LIST);
        tree.replace(LIST, "- use ", "- used ");
    }
}

#[test]
fn a_proposal_never_changes_the_place_the_owner_gave_the_list() {
    for (front, scope, agent_may) in [
        ("scope: personal\n", "personal", false),
        ("scope: project\nproject: tenor\n", "project", false),
        ("scope: project\nproject: shop\n", "project", true),
        ("scope: global\nproject: tenor\n", "global", false),
        ("scope: global\nalways: true\n", "global", false),
        ("", "global", true),
    ] {
        for indexed in [true, false] {
            let tree = Tree::new();
            let first = propose_as(&tree, &admin_of_shop(), "first");
            let moved = format!(
                "---\n{front}status: active\n---\n\n- {} first\n\nplumword\n",
                first.id
            );
            tree.put(LIST, &moved);
            if indexed {
                tree.index();
            }
            let rows = tree.rows(LIST);

            let note = propose_as(&tree, &admin_of_shop(), "agents");
            assert_eq!(tree.text(LIST).contains(&note.id), agent_may, "{front}");
            approve_as(&tree, &admin_of_shop(), &first.id);
            assert_eq!(tree.text(LIST).contains(&first.id), !agent_may, "{front}");
            if !agent_may {
                assert_eq!(tree.text(LIST), moved);
                assert_eq!(tree.rows(LIST), rows, "the caller made an index write");
                let kept = tree
                    .inbox()
                    .into_iter()
                    .find(|text| text.contains(&note.id))
                    .unwrap();
                assert!(kept.contains("scope: personal\n"), "{kept}");
            }

            let owners = propose_as(&tree, &Access::all(), "owners");
            let text = tree.text(LIST);
            assert!(
                text.contains(&owners.id) && text.contains("plumword"),
                "{text}"
            );
            assert!(text.contains(front), "{text}");
            tree.assert_indexed(LIST);
            assert_eq!(tree.rows(LIST)[0].2, scope);
        }
    }
}

#[test]
fn a_proposal_list_whose_place_cannot_be_read_is_left_as_it_is() {
    for text in [
        &b"---\nscope: personal\n\nplumword\n"[..],
        b"---\nscope: personal\ntitle: [\n---\n\nplumword\n",
        b"---\nscope: Privat\n---\n\nplumword\n",
        b"---\nscope: [personal]\n---\n\nplumword\n",
        b"---\nscope: personal\n---\n\n\xff\n",
    ] {
        let tree = Tree::new();
        let first = propose_as(&tree, &Access::all(), "first");
        tree.put(LIST, text);
        let note = propose_as(&tree, &Access::all(), "second");
        approve_as(&tree, &Access::all(), &first.id);
        assert_eq!(fs::read(tree.file(LIST)).unwrap(), text);
        assert!(!tree.finds("plumword"));
        assert_eq!(tree.copies(), 1, "{}", note.id);
    }
}

#[test]
fn the_proposal_list_never_names_a_private_note() {
    let tree = Tree::new();
    let mut req = remember_req("plumword", "a private rule\n", "p1");
    req.propose_always = true;
    req.scope = "personal".into();
    req.project = None;
    let note = remember(&tree.writer, &Access::all(), req).unwrap();
    let text = tree.text(LIST);
    assert!(text.contains(&format!("- {}\n", note.id)), "{text}");
    assert!(!text.contains("plumword"), "{text}");
    tree.assert_indexed(LIST);
    approve_as(&tree, &Access::all(), &note.id);
    assert!(!tree.text(LIST).contains(&note.id));
    tree.assert_indexed(LIST);
}

/// The top of a file, then its scope in a `global` folder, a private folder and a repository, first
/// on main before brain read a wrong scope at all, as a run of that release gave it, and then now
type Form = (&'static str, [&'static str; 3], [&'static str; 3]);

const FORMS: [Form; 64] = [
    // The frontmatter parses, and the name is a known one in another case or no scope at all
    (
        "---\nscope: Personal\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "personal"],
    ),
    (
        "---\nScope: finance\n---\n",
        ["global", "personal", "project"],
        ["finance", "personal", "project"],
    ),
    (
        "---\nscope: PROJECT\nproject: shop\n---\n",
        ["global", "personal", "project"],
        ["project", "personal", "project"],
    ),
    (
        "---\nscope: Global\n---\n",
        ["global", "personal", "project"],
        ["global", "personal", "project"],
    ),
    (
        "---\nscope: Privat\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\nscope: \"-\"\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\nscope: not global\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\nscope: [personal]\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\nscope: [global, project]\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\nscope: [personal, finance]\n---\n",
        ["global", "personal", "project"],
        ["finance", "personal", "project"],
    ),
    (
        "---\nscope: global\n  finance\n---\n",
        ["global", "personal", "project"],
        ["finance", "personal", "project"],
    ),
    (
        "---\nscope: global\n  personal\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    // The block is damaged, and the line holds one known word with a key or the end after it
    (
        "---\nscope: personal\ntags: [open\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "personal"],
    ),
    (
        "---\ntags: [open\nscope: finance\n---\n",
        ["global", "personal", "project"],
        ["finance", "personal", "finance"],
    ),
    (
        "---\ntitle: [\nscope: global\n---\n",
        ["global", "personal", "project"],
        ["global", "personal", "project"],
    ),
    (
        "---\nname: x\n scope: personal\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "personal"],
    ),
    (
        "---\nname: x\nscope personal\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "personal"],
    ),
    (
        "---\nscope: personal\n----\n",
        ["global", "personal", "project"],
        ["personal", "personal", "personal"],
    ),
    (
        "--- \nscope: personal\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "personal"],
    ),
    (
        "\n---\nscope: personal\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "personal"],
    ),
    (
        "tags:\n- one\nscope: personal\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "personal"],
    ),
    // The block is damaged and the scope cannot be read
    (
        "---\nscope: personal # mine\n\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\nscope: # mine\n  finance\n\n",
        ["global", "personal", "project"],
        ["finance", "personal", "project"],
    ),
    (
        "---\nscope: personal\nscope: global\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "personal"],
    ),
    (
        "---\nscope personal # mine\ntags: [\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\nscope finance # mine\ntags: [\n---\n",
        ["global", "personal", "project"],
        ["finance", "personal", "project"],
    ),
    (
        "---\nscope - personal\ntags: [\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\ntags: [\nscope\n  personal\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\nscope: global\nscope: finance\n---\n",
        ["global", "personal", "project"],
        ["finance", "personal", "project"],
    ),
    (
        "---\ntitle: [\nscope: global\n  finance\n---\n",
        ["global", "personal", "project"],
        ["finance", "personal", "project"],
    ),
    (
        "---\ntitle: [\nscope: global\n  personal\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\ntitle: [\nscope: global\npersonal\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\ntitle: [\nscope:\n  personal\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\ntitle: [\nscope:\n  finance\n---\n",
        ["global", "personal", "project"],
        ["finance", "personal", "project"],
    ),
    (
        "---\nscope:\n- personal\ntitle: [\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\ntitle: [\nscope: -\n  personal\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\ntitle: [\nscope: \" \"\n  finance\n---\n",
        ["global", "personal", "project"],
        ["finance", "personal", "project"],
    ),
    (
        "---\nscope: >\n  personal\n\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\nscope: [personal,\n  finance]\ntitle: [\n---\n",
        ["global", "personal", "project"],
        ["finance", "personal", "project"],
    ),
    (
        "---\nscope: \"personal\n  finance\"\ntitle: [\n---\n",
        ["global", "personal", "project"],
        ["finance", "personal", "project"],
    ),
    (
        "---\ntitle: [\nscope: \"personal\"\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\ntitle: [\nscope: Privat\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\n{scope: personal, tags: [}\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\ntitle: [\nscope:\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\n\"scope\": personal\ntags: [\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "personal"],
    ),
    (
        "---\n'scope': finance\ntags: [\n---\n",
        ["global", "personal", "project"],
        ["finance", "personal", "finance"],
    ),
    (
        "---\nscope: personal\n- scope\ntags: [\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\nscope: finance\ntags: [\n- scope\n---\n",
        ["global", "personal", "project"],
        ["finance", "personal", "finance"],
    ),
    (
        "---\nscope: personal\nscope: finance\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "personal"],
    ),
    (
        "---\nscope:\n- api\n- web\ntitle: [\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\nscope: [api,\n  web]\ntitle: [\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    (
        "---\nscope: api\n---\n",
        ["global", "personal", "project"],
        ["personal", "personal", "project"],
    ),
    // The scope is an exact name in frontmatter that parses
    (
        "---\nscope: global\n---\n",
        ["global", "global", "global"],
        ["global", "global", "global"],
    ),
    (
        "---\nscope: project\n---\n",
        ["project", "project", "project"],
        ["project", "project", "project"],
    ),
    (
        "---\nscope: personal\n---\n",
        ["personal", "personal", "personal"],
        ["personal", "personal", "personal"],
    ),
    (
        "---\nscope: finance\n---\n",
        ["finance", "finance", "finance"],
        ["finance", "finance", "finance"],
    ),
    (
        "---\nscope:\n  finance\n---\n",
        ["finance", "finance", "finance"],
        ["finance", "finance", "finance"],
    ),
    (
        "---\n\"scope\": \"personal\"\n---\n",
        ["personal", "personal", "personal"],
        ["personal", "personal", "personal"],
    ),
    // No scope is named
    (
        "",
        ["global", "personal", "project"],
        ["global", "personal", "project"],
    ),
    (
        "---\nscope:\n---\n",
        ["global", "personal", "project"],
        ["global", "personal", "project"],
    ),
    (
        "---\nscope: \"\"\n---\n",
        ["global", "personal", "project"],
        ["global", "personal", "project"],
    ),
    (
        "---\ntitle: [\n---\n",
        ["global", "personal", "project"],
        ["global", "personal", "project"],
    ),
    (
        "---\n\nThe scope of this plan is personal\n\n",
        ["global", "personal", "project"],
        ["global", "personal", "project"],
    ),
    (
        "Scope: this plan\n\nmore\n\n---\n",
        ["global", "personal", "project"],
        ["global", "personal", "project"],
    ),
];

/// Whether every reader of `now` could read `before`. `personal` and `finance` are separate grants
fn no_wider(before: &str, now: &str) -> bool {
    now == before || before == "global" || (before == "project" && now != "global")
}

#[test]
fn no_form_of_a_scope_is_read_more_widely_than_before_brain_read_it() {
    let mut tree = Tree::new();
    let repo = tree.config.vault.with_file_name("repo");
    fs::create_dir_all(&repo).unwrap();
    let mut source = tree.config.source("notes").unwrap().clone();
    source.name = "repo".into();
    source.path = repo;
    source.scope = Scope::Project;
    source.project = Some("shop".into());
    tree.config.sources.push(source);
    let folders = ["vault/notes", "notes", "repo"];
    for (at, (front, ..)) in FORMS.iter().enumerate() {
        for folder in folders {
            tree.put(&format!("{folder}/n{at}.md"), format!("{front}\nword\n"));
        }
    }
    for reindex in [false, true] {
        if reindex {
            tree.reindex();
        } else {
            tree.index();
        }
        for (at, (front, before, now)) in FORMS.iter().enumerate() {
            for (place, folder) in folders.iter().enumerate() {
                let rows = tree.rows(&format!("{folder}/n{at}.md"));
                assert_eq!(rows.len(), 1, "{folder} {front}");
                assert_eq!(rows[0].2, now[place], "{folder} {front}");
                assert!(no_wider(before[place], &rows[0].2), "{folder} {front}");
            }
        }
    }
}

#[test]
fn a_word_of_a_repository_is_no_scope_and_a_private_one_still_narrows() {
    let mut tree = Tree::new();
    let repo = tree.config.vault.with_file_name("repo");
    fs::create_dir_all(&repo).unwrap();
    let mut source = tree.config.source("notes").unwrap().clone();
    source.name = "repo".into();
    source.path = repo.clone();
    source.scope = Scope::Project;
    source.project = Some("shop".into());
    tree.config.sources.push(source);
    for (word, scope) in [
        ("api", "project"),
        ("Personal", "personal"),
        ("Global", "project"),
    ] {
        fs::write(
            repo.join("a.md"),
            format!("---\nscope: {word}\n---\n\nword\n"),
        )
        .unwrap();
        tree.index();
        assert_eq!(tree.rows("repo/a.md")[0].2, scope, "{word}");
    }
    // A list of packages in broken YAML looks like a scope on the next lines, so it keeps the folder's
    for (front, scope) in [
        ("scope:\n- api\n- web\ntitle: [", "project"),
        ("scope:\n  finance\ntitle: [", "project"),
        ("scope: [api,\n  web]\ntitle: [", "project"),
        ("scope: personal\ntitle: [", "personal"),
    ] {
        fs::write(repo.join("a.md"), format!("---\n{front}\n---\n\nword\n")).unwrap();
        tree.index();
        assert_eq!(tree.rows("repo/a.md")[0].2, scope, "{front}");
    }
    // In a source the UI edits, or one that is no repository, a word is the owner's mistake
    for ui_writable in [true, false] {
        let source = tree.config.sources.last_mut().unwrap();
        source.ui_writable = ui_writable;
        source.project = ui_writable.then(|| "shop".into());
        fs::write(repo.join("a.md"), "---\nscope: api\n---\n\nword\n").unwrap();
        tree.index();
        assert_eq!(tree.rows("repo/a.md")[0].2, "personal", "{ui_writable}");
        fs::write(repo.join("a.md"), "word\n").unwrap();
        tree.index();
    }
    tree.config.sources.last_mut().unwrap().scope = Scope::Finance;
    for front in [
        "scope: Privat",
        "scope: Personal",
        "scope:\n  personal\ntitle: [",
    ] {
        fs::write(repo.join("a.md"), format!("---\n{front}\n---\n\nword\n")).unwrap();
        tree.index();
        assert_eq!(tree.rows("repo/a.md")[0].2, "finance", "{front}");
    }
}

#[test]
fn the_first_pass_after_an_upgrade_corrects_a_row_an_older_release_made() {
    let tree = Tree::new();
    let (note, rule) = ("vault/notes/a.md", "vault/notes/b.md");
    tree.put(note, "---\nscope: Personal\n---\n\nprivate\n");
    tree.put(rule, "---\nalways: true\ntags: [\n---\n\nA rule\n");
    tree.index();
    Connection::open(tree.config.personal_db())
        .unwrap()
        .execute("DELETE FROM docs WHERE path = ?1", [note])
        .unwrap();
    let hash = sha256_hex(tree.text(note).as_bytes());
    tree.sql(&format!(
        "INSERT INTO docs (path, hash, rev, title, type, scope, status, always)
         VALUES ('{note}', '{hash}', 1, 'a', 'doc', 'global', 'active', 0);
         UPDATE docs SET always = 0 WHERE path = '{rule}'"
    ));
    tree.index();
    let rows = tree.rows(note);
    assert_eq!((rows.len(), rows[0].2.as_str()), (1, "personal"));
    assert_eq!(statuses(&tree.config, "b")[0].2, 1);
    let prepared_before = prepared(&tree.config.vault);
    tree.index();
    assert_eq!(prepared(&tree.config.vault), prepared_before);
}

#[test]
fn a_crash_between_the_two_databases_leaves_no_row_a_wider_client_reads() {
    let note = "vault/notes/a.md";
    let leave_both = |tree: &Tree| {
        let hash = sha256_hex(tree.text(note).as_bytes());
        tree.sql(&format!(
            "INSERT INTO docs (path, hash, rev, title, type, scope, status, always)
             VALUES ('{note}', '{hash}', 1, 'a', 'doc', 'global', 'active', 0)"
        ));
        assert_eq!(tree.rows(note).len(), 2);
    };
    let tree = Tree::new();
    tree.put(note, "---\nscope: personal\n---\n\nprivate\n");
    tree.index();
    leave_both(&tree);
    tree.index();
    let rows = tree.rows(note);
    assert_eq!((rows.len(), rows[0].2.as_str()), (1, "personal"));

    // The same when a write indexes the file
    leave_both(&tree);
    let source = tree.config.source("vault").unwrap();
    let index = Connection::open(tree.config.index_db()).unwrap();
    let personal = Connection::open(tree.config.personal_db()).unwrap();
    index_paths(&index, &personal, &tree.config, source, &[tree.file(note)]).unwrap();
    let rows = tree.rows(note);
    assert_eq!((rows.len(), rows[0].2.as_str()), (1, "personal"));
}

#[test]
fn a_write_meets_the_scope_and_the_rule_a_broken_note_hides() {
    for indexed in [true, false] {
        for (from, to) in [
            ("scope: project", "scope: Personal"),
            ("scope: project", "scope: personal\ntags: [open"),
            (
                "scope: project\nproject: shop",
                "scope: Project\nproject: tenor",
            ),
        ] {
            let tree = Tree::new();
            tree.hand_off("first state\n", "h1").unwrap();
            let moved = tree.replace(HANDOFF, from, to);
            if indexed {
                tree.index();
            }
            let req = handoff_req("second state\n", "h2");
            let err = handoff(&tree.writer, &agent_of_shop(), req).unwrap_err();
            assert!(err.is::<AclDeny>(), "{err:#}");
            assert_eq!(tree.text(HANDOFF), moved);
        }

        let tree = Tree::new();
        let note = tree.note("rule");
        let broken = "status: active\nalways: true\ntags: [open";
        let text = tree.replace(&note.path, "status: active", broken);
        if indexed {
            tree.index();
        }
        let rev = note.rev + 1;
        let req = edit_req(&note.id, rev, "Note", "the agent's text", "e1");
        let err = edit(&tree.writer, &agent_of_shop(), req).unwrap_err();
        assert!(err.is::<WriteDeny>(), "{err:#}");
        let err = forget(
            &tree.writer,
            &agent_of_shop(),
            forget_req(&note.id, rev, "f1"),
        );
        assert!(err.unwrap_err().is::<WriteDeny>());
        assert_eq!(tree.text(&note.path), text);
    }
}

#[test]
fn a_new_block_above_a_broken_one_keeps_its_scope_and_its_rule() {
    let tree = Tree::new();
    let path = "vault/notes/a.md";
    for (front, scope) in [
        ("---\nscope: personal\nalways: true\n\n", "personal"),
        ("---\nscope: project\nalways: true\n\n", "project"),
        ("--- \nscope: Privat\nalways: true\n---\n\n", "personal"),
    ] {
        let old = format!("{front}word\n");
        for new in [
            rewrite(&old, &[("status", "stale".into())], None),
            rewrite(&old, &[("status", "stale".into())], Some("a new body\n")),
            upsert_fields(&old, &[("status", "stale")]),
        ] {
            tree.put(path, &new);
            tree.index();
            assert_eq!(tree.rows(path)[0].2, scope, "{new}");
            let always = if scope == "personal" {
                &tree.config.personal_db()
            } else {
                &tree.config.index_db()
            };
            let always: bool = open_reader(always)
                .unwrap()
                .query_row("SELECT always FROM docs WHERE path = ?1", [path], |row| {
                    row.get(0)
                })
                .unwrap();
            assert!(always, "{new}");
        }
        assert!(!upsert_fields(&old, &[("scope", "global")]).contains("scope: \""));
    }
}
