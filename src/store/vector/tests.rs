use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{result, thread};

use super::slots::{slot, slot_loads, slots};
use super::*;
use crate::ml::device::Device;
use crate::ml::embed::{self, HashEmbedder, MODEL_DIM, MODEL_NAME};
use crate::store::acl::{Access, Acl};
use crate::store::db::{Chunk, Doc, Writer};
use crate::store::sqlite::{Db, open_reader};
use crate::testing;
use crate::testing::NO_WAIT;
use crate::text::props::Props;

const MODEL: &str = "test-model";
const DIM: usize = 16;

struct Fixture {
    writer: Writer,
    index: PathBuf,
    model: &'static str,
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self::with_model(MODEL)
    }

    fn with_model(model: &'static str) -> Self {
        Self::in_dir(tempfile::tempdir().unwrap(), model)
    }

    fn in_dir(dir: tempfile::TempDir, model: &'static str) -> Self {
        let index = dir.path().join("index.db");
        let personal = dir.path().join("personal.db");
        let embedder = HashEmbedder::new(model, i32::try_from(DIM).unwrap(), Device::Cpu);
        let writer =
            Writer::spawn_with(&index, &personal, Some(Box::new(embedder)), None, None).unwrap();
        Self {
            writer,
            index,
            model,
            dir,
        }
    }

    fn add(&self, path: &str, project: &str, texts: &[&str]) {
        self.add_doc(path, "project", Some(project), "active", texts);
    }

    fn add_doc(
        &self,
        path: &str,
        scope: &str,
        project: Option<&str>,
        status: &str,
        texts: &[&str],
    ) {
        let chunks = texts
            .iter()
            .enumerate()
            .map(|(ordinal, text)| Chunk {
                ordinal: i64::try_from(ordinal).unwrap(),
                heading: None,
                text: (*text).to_string(),
                start: None,
            })
            .collect();
        let doc = Doc {
            path: path.to_string(),
            hash: path.to_string(),
            rev: 1,
            title: path.to_string(),
            doc_type: "note".into(),
            scope: scope.into(),
            project: project.map(str::to_string),
            status: status.into(),
            created: None,
            updated: None,
            agent: None,
            source: None,
            name: None,
            always: false,
            props: Props::default(),
        };
        self.writer
            .upsert_doc(Db::Index, doc, chunks, vec![])
            .unwrap();
    }

    /// Waits for the writer to finish embedding, which is what flips `embed_state`, and for
    /// the vectors in memory to match
    fn wait_for_vectors(&self, n: i64) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let conn = open_reader(&self.index).unwrap();
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM vectors WHERE model = ?1",
                    [self.model],
                    |row| row.get(0),
                )
                .unwrap();
            let held = held_len(&self.index);
            if count == n && held == usize::try_from(n).ok() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{count} of {n} vectors, {held:?} in memory"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn held_len(path: &Path) -> Option<usize> {
    snapshot(path).unwrap().map(|snapshot| snapshot.len())
}

fn rows(n: usize, dim: usize) -> Vec<(i64, Vec<i8>)> {
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 33).to_le_bytes()[0]
            .cast_signed()
            .saturating_abs()
            - 63
    };
    (0..n)
        .map(|i| {
            (
                i64::try_from(i).unwrap() + 1,
                (0..dim).map(|_| next()).collect(),
            )
        })
        .collect()
}

/// The reference the acceptance asks for: score everything, then sort
#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "a dot product of i8 vectors needs no more than f32 precision for a score"
)]
fn naive(rows: &[(i64, Vec<i8>)], query: &[i8], allowed: Option<&[i64]>, k: usize) -> Vec<Match> {
    let scale = norm(query);
    if k == 0 || scale == 0.0 {
        return Vec::new();
    }
    let mut all: Vec<Match> = rows
        .iter()
        .filter(|(id, vector)| allowed.is_none_or(|ids| ids.contains(id)) && norm(vector) != 0.0)
        .map(|(chunk_id, vector)| Match {
            chunk_id: *chunk_id,
            score: dot(query, vector) as f32 / (scale * norm(vector)),
        })
        .collect();
    all.sort_by(closer);
    all.truncate(k);
    all
}

#[test]
fn knn_matches_a_naive_scan_with_and_without_a_filter() {
    let rows = rows(400, DIM);
    let query: Vec<i8> = rows[7].1.iter().map(|v| v.saturating_add(3)).collect();
    let store = Store::new(MODEL.into(), DIM, rows.clone()).unwrap();
    let every: Vec<i64> = rows.iter().map(|(id, _)| *id).collect();
    let odd: Vec<i64> = every.iter().copied().filter(|id| id % 2 == 1).collect();
    for allowed in [None, Some(every.as_slice()), Some(odd.as_slice())] {
        for k in [1, 10, 500] {
            assert_eq!(
                store.knn(&query, allowed, k).unwrap(),
                naive(&rows, &query, allowed, k),
                "allowed {:?} k {k}",
                allowed.map(<[i64]>::len)
            );
        }
    }
    // The nearest neighbour of a near copy is the chunk it was copied from
    assert_eq!(store.knn(&query, None, 1).unwrap()[0].chunk_id, 8);
}

#[test]
fn ties_cut_at_the_lowest_chunk_id() {
    let vector: Vec<i8> = (0..DIM).map(|i| i8::try_from(i).unwrap() + 1).collect();
    let rows: Vec<(i64, Vec<i8>)> = (1..=4).map(|id| (id, vector.clone())).collect();
    let store = Store::new(MODEL.into(), DIM, rows).unwrap();
    let hits = store.knn(&vector, None, 2).unwrap();
    assert_eq!(
        hits.iter().map(|hit| hit.chunk_id).collect::<Vec<_>>(),
        [1, 2]
    );
}

#[test]
fn a_chunk_scores_as_its_closest_window_and_comes_back_once() {
    let near: Vec<i8> = (0..DIM).map(|i| i8::try_from(i).unwrap() + 1).collect();
    let far: Vec<i8> = near.iter().map(|value| -value).collect();
    let half: Vec<i8> = near
        .iter()
        .enumerate()
        .map(|(i, value)| if i % 2 == 0 { *value } else { 0 })
        .collect();
    // The mean of chunk 1's two windows is zero, so a pooled vector would never find it
    let rows = vec![(1, [far, near.clone()].concat()), (2, half)];
    let store = Store::new(MODEL.into(), DIM, rows).unwrap();
    let hits = store.knn(&near, None, 5).unwrap();
    assert_eq!(
        hits.iter().map(|hit| hit.chunk_id).collect::<Vec<_>>(),
        [1, 2]
    );
    let alone = Store::new(MODEL.into(), DIM, vec![(1, near.clone())]).unwrap();
    assert_eq!(hits[0].score, alone.knn(&near, None, 1).unwrap()[0].score);
}

#[test]
fn a_put_replaces_every_window_and_a_drop_removes_them_all() {
    let all = rows(6, DIM);
    let two = [all[0].1.clone(), all[1].1.clone()].concat();
    let base = Store::new(MODEL.into(), DIM, vec![(1, two), (2, all[2].1.clone())]).unwrap();
    let mut snapshot = Snapshot::new(base);
    let three = [all[3].1.clone(), all[4].1.clone(), all[5].1.clone()].concat();
    snapshot = snapshot
        .apply(&Change::Put {
            model: MODEL.into(),
            dim: DIM,
            rows: vec![(1, three.clone())],
        })
        .unwrap();
    let merged = snapshot.merged();
    assert_eq!(merged.rows_of(1).len(), 3);
    assert_eq!(merged.data[..3 * DIM], three[..]);
    for (_, window) in &all[3..6] {
        assert_eq!(snapshot.knn(&[window], None, 1).unwrap()[0].chunk_id, 1);
    }

    snapshot = snapshot.apply(&Change::Drop(vec![1])).unwrap();
    let ids: Vec<i64> = snapshot
        .knn(&[&all[3].1], None, 10)
        .unwrap()
        .iter()
        .map(|hit| hit.chunk_id)
        .collect();
    assert_eq!(ids, [2]);
    assert!(snapshot.vector(1).is_none());
    assert_eq!(snapshot.merged().len(), 1);
}

#[test]
fn a_chunk_vector_is_the_mean_of_its_windows() {
    let mut first = vec![0; DIM];
    let mut second = vec![0; DIM];
    first[0] = 127;
    second[1] = 127;
    let store = Store::new(MODEL.into(), DIM, vec![(1, [first, second].concat())]).unwrap();
    let mut mean = vec![0; DIM];
    mean[0] = 90;
    mean[1] = 90;
    assert_eq!(store.vector(1), Some(mean));
    assert_eq!(store.vector(2), None);
}

#[test]
fn a_stored_vector_of_two_windows_loads_as_two_rows() {
    let fixture = Fixture::new();
    fixture.add("notes/a.md", "p", &["only chunk"]);
    fixture.wait_for_vectors(1);
    let conn = Connection::open(&fixture.index).unwrap();
    let blob: Vec<u8> = conn
        .query_row("SELECT vec FROM vectors", [], |row| row.get(0))
        .unwrap();
    conn.execute(
        "UPDATE vectors SET vec = ?1",
        [[blob.clone(), blob].concat()],
    )
    .unwrap();

    let store = Store::load(&open_reader(&fixture.index).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(store.len(), 2);
    assert_eq!(store.ids[0], store.ids[1]);
}

#[test]
fn a_query_of_another_width_is_an_error() {
    let store = Store::new(MODEL.into(), DIM, rows(4, DIM)).unwrap();
    let err = store.knn(&[1; DIM + 1], None, 5).unwrap_err();
    assert!(err.to_string().contains("17 dims"), "{err:#}");
    assert_eq!(store.knn(&[0; DIM], None, 5).unwrap(), Vec::<Match>::new());
    assert_eq!(store.knn(&[1; DIM], None, 0).unwrap(), Vec::<Match>::new());
}

#[test]
fn filters_keep_a_project_and_a_scope_out_of_the_results() {
    let fx = Fixture::new();
    fx.add("vault/shop/a.md", "shop", &["alpha", "beta"]);
    fx.add("vault/tenor/b.md", "tenor", &["gamma"]);
    fx.add_doc("vault/global/c.md", "global", None, "active", &["delta"]);
    fx.add_doc(
        "vault/shop/old.md",
        "project",
        Some("shop"),
        "archived",
        &["gamma"],
    );
    fx.wait_for_vectors(5);

    let query = embed::reference_vector(MODEL, "gamma", i32::try_from(DIM).unwrap(), Device::Cpu);
    let hits = knn(&fx.index, &query, &Filters::default(), &Access::all(), 10)
        .unwrap()
        .expect("an active vector set");
    let ids: Vec<i64> = hits.iter().map(|hit| hit.chunk_id).collect();
    assert_eq!(ids[0], 3);
    assert_eq!(ids.len(), 4);
    assert!(!ids.contains(&5));

    let only_orch = knn(
        &fx.index,
        &query,
        &Filters {
            project: Some("shop".into()),
            ..Filters::default()
        },
        &Access::all(),
        10,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        only_orch.iter().map(|hit| hit.chunk_id).collect::<Vec<_>>(),
        [1, 2]
    );

    let only_global = knn(
        &fx.index,
        &query,
        &Filters {
            scope: Some("global".into()),
            ..Filters::default()
        },
        &Access::all(),
        10,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        only_global
            .iter()
            .map(|hit| hit.chunk_id)
            .collect::<Vec<_>>(),
        [4]
    );
}

#[test]
fn hidden_chunks_that_fill_the_overfetch_fall_back_to_the_allowed_list() {
    let fx = Fixture::new();
    for i in 0..=OVERFETCH {
        let path = format!("vault/shop/old-{i}.md");
        fx.add_doc(&path, "project", Some("shop"), "archived", &["gamma"]);
    }
    fx.add_doc("vault/global/new.md", "global", None, "active", &["gamma"]);
    let n = i64::try_from(OVERFETCH).unwrap() + 2;
    fx.wait_for_vectors(n);

    let query = embed::reference_vector(MODEL, "gamma", i32::try_from(DIM).unwrap(), Device::Cpu);
    let before = scans();
    let hits = knn(&fx.index, &query, &Filters::default(), &Access::all(), 1)
        .unwrap()
        .unwrap();
    assert_eq!(hits.iter().map(|hit| hit.chunk_id).collect::<Vec<_>>(), [n]);
    assert_eq!(scans() - before, 2, "the wide pass found no allowed chunk");

    let before = scans();
    let hits = knn(&fx.index, &query, &Filters::default(), &Access::all(), 10)
        .unwrap()
        .unwrap();
    assert_eq!(hits.iter().map(|hit| hit.chunk_id).collect::<Vec<_>>(), [n]);
    assert_eq!(scans() - before, 1, "the wide pass read every vector");
}

#[test]
fn a_narrow_allowed_list_stays_off_the_chunks_table() {
    let fx = Fixture::new();
    fx.add("vault/shop/a.md", "shop", &["gamma"]);
    fx.add("vault/tenor/b.md", "tenor", &["gamma"]);
    fx.add("vault/tenor/c.md", "tenor", &["gamma"]);
    fx.wait_for_vectors(3);
    let conn = open_reader(&fx.index).unwrap();
    let filters = Filters {
        project: Some("tenor".into()),
        ..Filters::default()
    };
    let access = Access::all();
    assert_eq!(
        allowed_chunks(&conn, &filters, &access).unwrap(),
        vec![2, 3]
    );

    let (clauses, args) = filter_sql(&filters, &access);
    let sql = format!(
        "EXPLAIN QUERY PLAN SELECT c.id FROM docs d CROSS JOIN chunks c ON c.doc_id = d.id
         WHERE 1 = 1{clauses}"
    );
    let mut stmt = conn.prepare(&sql).unwrap();
    let plan: Vec<String> = stmt
        .query_map(rusqlite::params_from_iter(args), |row| row.get(3))
        .unwrap()
        .collect::<result::Result<_, _>>()
        .unwrap();
    let plan = plan.join("\n");
    assert!(plan.contains("COVERING INDEX chunks_doc_id"), "{plan}");
    assert!(!plan.contains("SCAN c"), "{plan}");
}

#[test]
fn a_project_token_takes_one_pass_over_the_allowed_chunks() {
    let fx = Fixture::new();
    for i in 0..=OVERFETCH {
        fx.add(&format!("vault/tenor/near-{i}.md"), "tenor", &["gamma"]);
    }
    fx.add("vault/shop/mine.md", "shop", &["gamma"]);
    let n = i64::try_from(OVERFETCH).unwrap() + 2;
    fx.wait_for_vectors(n);
    let access = Acl::parse(
        r#"
        [client.agent]
        grants = [{ scope = "project", project = "shop", perm = "read" }]
        "#,
    )
    .unwrap()
    .access_for("agent");

    let query = embed::reference_vector(MODEL, "gamma", i32::try_from(DIM).unwrap(), Device::Cpu);
    let before = scans();
    let hits = knn(&fx.index, &query, &Filters::default(), &access, 1)
        .unwrap()
        .unwrap();
    assert_eq!(hits.iter().map(|hit| hit.chunk_id).collect::<Vec<_>>(), [n]);
    assert_eq!(
        scans() - before,
        1,
        "a restricted token skips the wide pass"
    );
}

#[test]
fn a_large_narrowed_set_far_from_the_query_takes_one_scan() {
    let fx = Fixture::new();
    for i in 0..=OVERFETCH {
        fx.add(&format!("vault/tenor/near-{i}.md"), "tenor", &["gamma"]);
    }
    fx.wait_for_vectors(i64::try_from(OVERFETCH).unwrap() + 1);
    // Seeded in SQL, since embedding 50k chunks through the writer is a throughput test
    let Fixture { writer, dir, .. } = fx;
    drop(writer);
    let far: Vec<u8> =
        embed::reference_vector(MODEL, "delta", i32::try_from(DIM).unwrap(), Device::Cpu)
            .iter()
            .map(|value| value.cast_unsigned())
            .collect();
    let conn = Connection::open(dir.path().join("index.db")).unwrap();
    conn.execute_batch(
        "INSERT INTO docs (id, path, hash, type, scope, project)
         VALUES (1000, 'vault/shop/far.md', 'far', 'note', 'project', 'shop');",
    )
    .unwrap();
    conn.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50000)
         INSERT INTO chunks (id, doc_id, ordinal, text) SELECT 1000000 + i, 1000, i, 'delta' FROM n",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO vectors (chunk_id, model, dim, vec)
         SELECT id, ?1, ?2, ?3 FROM chunks WHERE doc_id = 1000",
        rusqlite::params![MODEL, i64::try_from(DIM).unwrap(), far],
    )
    .unwrap();
    drop(conn);
    // The writer loads once per file, so a replaced file is what makes the next one load the rows
    let index = dir.path().join("index.db");
    let copy = dir.path().join("index.copy");
    fs::copy(&index, &copy).unwrap();
    fs::rename(&copy, &index).unwrap();
    let fx = Fixture::in_dir(dir, MODEL);
    let n = i64::try_from(OVERFETCH).unwrap() + 1 + 50_000;
    fx.wait_for_vectors(n);
    let access = Acl::parse(
        r#"
        [client.agent]
        grants = [{ scope = "project", project = "shop", perm = "read" }]
        "#,
    )
    .unwrap()
    .access_for("agent");

    let query = embed::reference_vector(MODEL, "gamma", i32::try_from(DIM).unwrap(), Device::Cpu);
    let before = scans();
    let hits = knn(&fx.index, &query, &Filters::default(), &access, 1)
        .unwrap()
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(scans() - before, 1, "a narrowed search scans once");
}

#[test]
fn a_write_refreshes_the_store() {
    let fx = Fixture::new();
    fx.add("vault/shop/a.md", "shop", &["alpha"]);
    fx.wait_for_vectors(1);
    let query = embed::reference_vector(MODEL, "beta", i32::try_from(DIM).unwrap(), Device::Cpu);
    let before = knn(&fx.index, &query, &Filters::default(), &Access::all(), 10)
        .unwrap()
        .unwrap();
    assert_eq!(before.len(), 1);

    fx.add("vault/shop/b.md", "shop", &["beta"]);
    fx.wait_for_vectors(2);
    let after = knn(&fx.index, &query, &Filters::default(), &Access::all(), 10)
        .unwrap()
        .unwrap();
    assert_eq!(after.len(), 2);
    assert_eq!(after[0].chunk_id, 2);
}

#[test]
fn a_deleted_index_leaves_the_cache() {
    let cached = |path: &Path| {
        let path = testing::real(path);
        slots().values().any(|slot| slot.path == path)
    };
    let fx = Fixture::new();
    fx.add("vault/shop/a.md", "shop", &["alpha"]);
    fx.wait_for_vectors(1);
    let query = [1; DIM];
    knn(&fx.index, &query, &Filters::default(), &Access::all(), 10).unwrap();
    assert!(cached(&fx.index));
    let gone = fx.index.clone();
    drop(fx);

    let other = Fixture::new();
    knn(
        &other.index,
        &query,
        &Filters::default(),
        &Access::all(),
        10,
    )
    .unwrap();
    assert!(!cached(&gone));
    assert!(cached(&other.index));
}

fn search(fx: &Fixture, text: &str) -> Vec<i64> {
    let query = embed::reference_vector(fx.model, text, i32::try_from(DIM).unwrap(), Device::Cpu);
    knn(&fx.index, &query, &Filters::default(), &Access::all(), 50)
        .unwrap()
        .expect("an active vector set")
        .iter()
        .map(|hit| hit.chunk_id)
        .collect()
}

fn held(fx: &Fixture, chunk_id: i64) -> bool {
    !chunk_vectors(&fx.index, &[chunk_id]).unwrap().is_empty()
}

#[test]
fn a_commit_between_two_searches_updates_the_store_without_a_load() {
    let fx = Fixture::new();
    fx.add("vault/shop/a.md", "shop", &["alpha"]);
    fx.wait_for_vectors(1);
    assert_eq!(search(&fx, "beta"), [1]);
    let loads = slot_loads(&fx.index);

    fx.add("vault/shop/b.md", "shop", &["beta", "gamma"]);
    fx.wait_for_vectors(3);
    let ids = search(&fx, "beta");
    assert_eq!(ids.len(), 3);
    assert_eq!(ids[0], 2);
    assert!(held(&fx, 3));
    assert_eq!(slot_loads(&fx.index), loads);
}

#[test]
fn a_deleted_chunk_leaves_the_store_at_its_commit() {
    let fx = Fixture::new();
    fx.add("vault/shop/a.md", "shop", &["alpha", "beta"]);
    fx.add("vault/shop/b.md", "shop", &["gamma"]);
    fx.wait_for_vectors(3);
    assert_eq!(search(&fx, "beta").len(), 3);
    let loads = slot_loads(&fx.index);

    // A changed note deletes its chunks, and a deleted note deletes them through the cascade
    fx.add("vault/shop/a.md", "shop", &["delta"]);
    fx.wait_for_vectors(2);
    assert!(!held(&fx, 1) && !held(&fx, 2));
    fx.writer
        .delete_doc(Db::Index, "vault/shop/b.md")
        .unwrap()
        .unwrap();
    assert!(!held(&fx, 3));
    let ids = search(&fx, "gamma");
    assert_eq!(ids.len(), 1);
    assert!(!ids.contains(&3));
    assert_eq!(slot_loads(&fx.index), loads);
}

#[test]
fn searches_keep_the_vectors_loaded_while_the_writer_commits_in_a_loop() {
    struct Stop(Arc<AtomicBool>);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.store(true, AtomicOrdering::SeqCst);
        }
    }

    let fx = Fixture::new();
    for n in 0..50 {
        fx.add(&format!("vault/shop/seed-{n}.md"), "shop", &["seed text"]);
    }
    fx.wait_for_vectors(50);
    search(&fx, "seed");
    let run_for = Duration::from_secs(5);

    // A commit held inside its hook has not reached the WAL, and searches must not wait for it
    let hold = hold::set(format!("commit:{}", testing::real(&fx.index).display()));
    thread::scope(|scope| {
        scope.spawn(|| fx.add("vault/shop/held.md", "shop", &["held text"]));
        hold.wait_reached();
        let (tx, rx) = mpsc::channel();
        let fx = &fx;
        scope.spawn(move || tx.send(search(fx, "seed")));
        let answer = rx.recv_timeout(NO_WAIT);
        hold.release();
        assert!(answer.is_ok(), "a search waited for a held commit");
    });
    fx.wait_for_vectors(51);
    let loads = slot_loads(&fx.index);
    thread::scope(|scope| {
        // Inside the scope, so a panic below stops the searches before the scope joins them
        let stop = Stop(Arc::default());
        let searches: Vec<_> = (0..4)
            .map(|_| {
                let (fx, stop) = (&fx, Arc::clone(&stop.0));
                scope.spawn(move || {
                    while !stop.load(AtomicOrdering::SeqCst) {
                        assert_ne!(search(fx, "batch"), Vec::<i64>::new());
                    }
                })
            })
            .collect();
        let started = Instant::now();
        let mut batch = 0;
        while started.elapsed() < run_for {
            fx.add(
                &format!("vault/shop/batch-{}.md", batch % 20),
                "shop",
                &[&format!("batch {batch} one"), &format!("batch {batch} two")],
            );
            batch += 1;
        }
        stop.0.store(true, AtomicOrdering::SeqCst);
        for search in searches {
            search.join().unwrap();
        }
    });
    assert_eq!(slot_loads(&fx.index), loads);
}

/// Deletes b.md while the writer is held where it applies the delete to the vectors in memory
fn delete_held(fx: &Fixture, while_held: impl FnOnce()) {
    fx.add("vault/shop/a.md", "shop", &["alpha"]);
    fx.add("vault/shop/b.md", "shop", &["beta"]);
    fx.wait_for_vectors(2);
    thread::scope(|scope| {
        let hold = hold::set(format!("apply:{}", fx.model));
        let delete = scope.spawn(|| {
            fx.writer
                .delete_doc(Db::Index, "vault/shop/b.md")
                .unwrap()
                .unwrap();
        });
        hold.wait_reached();
        while_held();
        hold.release();
        delete.join().unwrap();
    });
    assert!(!held(fx, 2));
}

#[test]
fn a_search_answers_while_a_delete_applies_in_the_writer() {
    let fx = Fixture::with_model("held-delete");
    delete_held(&fx, || {
        let (tx, rx) = mpsc::channel();
        let fx = &fx;
        thread::scope(|scope| {
            scope.spawn(move || tx.send(search(fx, "alpha")));
            let ids = rx
                .recv_timeout(NO_WAIT)
                .expect("the search waited for the writer");
            assert!(ids.contains(&1), "{ids:?}");
        });
    });
}

#[test]
fn a_search_answers_while_an_add_applies_in_the_writer() {
    let fx = Fixture::with_model("held-add");
    fx.add("vault/shop/a.md", "shop", &["alpha"]);
    fx.wait_for_vectors(1);
    thread::scope(|scope| {
        let hold = hold::set(format!("apply:{}", fx.model));
        let add = scope.spawn(|| fx.add("vault/shop/b.md", "shop", &["beta"]));
        hold.wait_reached();
        let (tx, rx) = mpsc::channel();
        let fx = &fx;
        scope.spawn(move || tx.send(search(fx, "alpha")));
        let ids = rx
            .recv_timeout(NO_WAIT)
            .expect("the search waited for the writer commit");
        assert!(ids.contains(&1), "{ids:?}");
        hold.release();
        add.join().unwrap();
    });
    fx.wait_for_vectors(2);
}

#[test]
fn a_deleted_vector_leaves_memory_only_once_its_commit_lands() {
    let fx = Fixture::with_model("held-commit");
    delete_held(&fx, || {
        let left: i64 = open_reader(&fx.index)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM chunks WHERE id = 2", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(left, 0, "the vector left memory before its commit");
    });
}

#[test]
fn a_model_switch_during_the_first_load_ends_on_the_new_model() {
    let dir = tempfile::tempdir().unwrap();
    let hold = hold::set(format!(
        "load:{}",
        testing::real(&dir.path().join("index.db")).display()
    ));
    let fx = Fixture::in_dir(dir, MODEL);
    // The writer's first load read no active model and waits to install it
    hold.wait_reached();
    fx.add("vault/shop/a.md", "shop", &["alpha"]);
    fx.wait_for_vectors(1);
    hold.release();
    let slot = slot(&fx.index).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while lock(&slot.edits).running > 0 {
        assert!(Instant::now() < deadline, "the first load never ended");
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(held_len(&fx.index), Some(1));
    assert_eq!(search(&fx, "alpha"), [1]);
}

#[test]
fn the_stamp_of_a_file_moves_with_each_commit_of_its_writer() {
    let fx = Fixture::new();
    let conn = open_reader(&fx.index).unwrap();
    fx.add("vault/shop/a.md", "shop", &["alpha"]);
    fx.wait_for_vectors(1);
    let before = stamp(&conn).expect("the writer reports its commits");
    fx.add("vault/shop/b.md", "shop", &["beta"]);
    let after = stamp(&conn).expect("the writer reports its commits");
    assert_ne!(before, after);
    // A copy has no writer in this process, so nothing reports its commits
    let copy = fx.dir.path().join("copy.db");
    conn.execute("VACUUM INTO ?1", [copy.to_str().unwrap()])
        .unwrap();
    assert_eq!(stamp(&open_reader(&copy).unwrap()), None);
}

#[test]
fn concurrent_first_searches_load_once() {
    let fx = Fixture::new();
    fx.add("vault/shop/a.md", "shop", &["alpha"]);
    fx.wait_for_vectors(1);
    // A copy has no writer in this process, so a search must load it
    let copy = fx.dir.path().join("copy.db");
    Connection::open(&fx.index)
        .unwrap()
        .execute("VACUUM INTO ?1", [copy.to_str().unwrap()])
        .unwrap();
    let query = embed::reference_vector(MODEL, "alpha", i32::try_from(DIM).unwrap(), Device::Cpu);
    let (copy_ref, query) = (&copy, &query);
    thread::scope(|scope| {
        let hold = hold::set(format!("load:{}", copy_ref.display()));
        let (tx, rx) = mpsc::channel();
        for _ in 0..8 {
            let tx = tx.clone();
            scope.spawn(move || {
                let found = knn(copy_ref, query, &Filters::default(), &Access::all(), 10)
                    .unwrap()
                    .is_some();
                tx.send(found)
            });
        }
        hold.wait_reached();
        for _ in 0..7 {
            let found = rx
                .recv_timeout(NO_WAIT)
                .expect("a search waited for another search's load");
            assert!(!found, "a second search loaded the vectors");
        }
        hold.release();
        let found = rx.recv_timeout(Duration::from_secs(60)).unwrap();
        assert!(found, "the loading search found no vectors");
    });
    assert_eq!(slot_loads(&copy), 1);
}

#[test]
fn merged_changes_match_a_fresh_store() {
    let all = rows(MERGE_AT * 3, DIM);
    let (first, rest) = all.split_at(MERGE_AT);
    let mut snapshot = Snapshot::new(Store::new(MODEL.into(), DIM, first.to_vec()).unwrap());
    for row in rest {
        snapshot = snapshot
            .apply(&Change::Put {
                model: MODEL.into(),
                dim: DIM,
                rows: vec![row.clone()],
            })
            .unwrap();
    }
    let dropped: Vec<i64> = all
        .iter()
        .map(|(id, _)| *id)
        .filter(|id| id % 3 == 0)
        .collect();
    snapshot = snapshot.apply(&Change::Drop(dropped.clone())).unwrap();
    let other = Change::Put {
        model: "other".into(),
        dim: DIM,
        rows: vec![all[0].clone()],
    };
    assert!(snapshot.apply(&other).is_none());

    let kept: Vec<(i64, Vec<i8>)> = all
        .iter()
        .filter(|(id, _)| !dropped.contains(id))
        .cloned()
        .collect();
    let query = all[10].1.clone();
    assert_eq!(
        snapshot.knn(&[&query], None, 20).unwrap(),
        naive(&kept, &query, None, 20)
    );
    assert!(snapshot.vector(3).is_none());
    assert_eq!(snapshot.vector(4), Some(all[3].1.clone()));
}

#[test]
fn window_scores_give_each_window_of_a_chunk_its_own_cosine() {
    let unit = |at: usize| -> Vec<i8> {
        let mut row = vec![0; DIM];
        row[at] = 100;
        row
    };
    // Chunk 1 has three windows, chunk 2 one, laid end to end as a chunk's vector is stored
    let three = [unit(0), unit(1), unit(2)].concat();
    let base = Store::new(MODEL.into(), DIM, vec![(1, three), (2, unit(3))]).unwrap();
    let mut snapshot = Snapshot::new(base);
    let query = unit(1);
    let scale = norm(&query);
    assert_eq!(
        snapshot.window_scores(&query, scale, 1),
        Some(vec![0.0, 1.0, 0.0])
    );
    assert_eq!(snapshot.window_scores(&query, scale, 2), Some(vec![0.0]));
    assert_eq!(snapshot.window_scores(&query, scale, 9), None);
    // A changed chunk reads its new windows, a dropped one has none
    snapshot = snapshot
        .apply(&Change::Put {
            model: MODEL.into(),
            dim: DIM,
            rows: vec![(2, [unit(1), unit(3)].concat())],
        })
        .unwrap();
    snapshot = snapshot.apply(&Change::Drop(vec![1])).unwrap();
    assert_eq!(
        snapshot.window_scores(&query, scale, 2),
        Some(vec![1.0, 0.0])
    );
    assert_eq!(snapshot.window_scores(&query, scale, 1), None);
}

#[test]
fn no_vectors_yet_is_none_and_a_missing_index_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let index = dir.path().join("index.db");
    let err = knn(&index, &[1; DIM], &Filters::default(), &Access::all(), 5).unwrap_err();
    assert!(err.to_string().contains("missing index"), "{err:#}");

    let writer = Writer::spawn(&index, &dir.path().join("personal.db")).unwrap();
    drop(writer);
    assert!(
        knn(&index, &[1; DIM], &Filters::default(), &Access::all(), 5)
            .unwrap()
            .is_none()
    );
}

/// A uniform value in `-range..=range`, from an xorshift state
fn spread(state: &mut u64, range: i8) -> i8 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    let span = u64::from(range.unsigned_abs()) * 2 + 1;
    i8::try_from(i64::try_from((*state >> 33) % span).unwrap() - i64::from(range)).unwrap()
}

/// Groups of `GROUP` chunks that are noisy copies of one base vector. The first chunk of each
/// group also has a second, unrelated window. Returns the rows and the bases
const GROUP: i64 = 8;

type Row = (i64, Vec<i8>);

fn grouped(groups: usize, dim: usize) -> (Vec<Row>, Vec<Vec<i8>>) {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut rows = Vec::new();
    let mut bases = Vec::new();
    for group in 0..groups {
        let base: Vec<i8> = (0..dim).map(|_| spread(&mut state, 60)).collect();
        for member in 0..GROUP {
            let id = i64::try_from(group).unwrap() * GROUP + member + 1;
            let mut vector: Vec<i8> = base
                .iter()
                .map(|value| value.saturating_add(spread(&mut state, 5)))
                .collect();
            if member == 0 {
                vector.extend((0..dim).map(|_| spread(&mut state, 60)));
            }
            rows.push((id, vector));
        }
        bases.push(base);
    }
    (rows, bases)
}

fn two_stage_pair(
    store: &Store,
    queries: &[&[i8]],
    allowed: Option<&[i64]>,
    hidden: &[i64],
    k: usize,
) -> (Vec<Match>, Vec<Match>) {
    let scaled = scaled(queries);
    let mut exact = Vec::new();
    store.scan_exact(&scaled, allowed, hidden, k, &mut exact);
    let mut fast = Vec::new();
    store.scan_two_stage(&scaled, allowed, hidden, k, &mut fast);
    (exact, fast)
}

#[test]
fn the_two_stage_scan_returns_what_the_exact_scan_returns() {
    let dim = 64;
    let (rows, bases) = grouped(PREFILTER_ROWS / 8 + 100, dim);
    let store = Store::new(MODEL.into(), dim, rows).unwrap();
    assert!(store.len() >= PREFILTER_ROWS);
    let every: Vec<i64> = (1..=i64::try_from(store.len()).unwrap()).collect();
    let allowed: Vec<i64> = every.iter().copied().filter(|id| id % GROUP != 2).collect();
    let hidden: Vec<i64> = every.iter().copied().filter(|id| id % GROUP == 0).collect();
    for group in [0, 1, 77, 3000, 6000] {
        let query = &bases[group];
        let other = &bases[group + 3];
        for (allowed, hidden) in [
            (None, &[][..]),
            (Some(allowed.as_slice()), &[][..]),
            (None, hidden.as_slice()),
            (Some(allowed.as_slice()), hidden.as_slice()),
        ] {
            for queries in [
                vec![query.as_slice()],
                vec![query.as_slice(), other.as_slice()],
            ] {
                let (exact, fast) = two_stage_pair(&store, &queries, allowed, hidden, 5);
                assert_eq!(exact.len(), 5);
                assert_eq!(fast, exact, "group {group} queries {}", queries.len());
            }
        }
    }
    // The first chunk of a group has two windows and comes back once, as its closest one
    let (exact, fast) = two_stage_pair(&store, &[&bases[5]], None, &[], 8);
    assert_eq!(fast, exact);
    assert_eq!(fast.iter().filter(|hit| hit.chunk_id == 41).count(), 1);
}

#[test]
fn a_store_above_the_threshold_prefilters_and_one_below_scans_exactly() {
    let dim = 64;
    let (rows, bases) = grouped(PREFILTER_ROWS / 8 + 10, dim);
    let small_rows = rows[..800].to_vec();
    let large = Store::new(MODEL.into(), dim, rows).unwrap();
    let small = Store::new(MODEL.into(), dim, small_rows).unwrap();
    let before = PREFILTERS.with(Cell::get);
    let hits = small.knn(&bases[3], None, 5).unwrap();
    assert_eq!(PREFILTERS.with(Cell::get), before);
    let mut exact = Vec::new();
    small.scan_exact(&scaled(&[&bases[3]]), None, &[], 5, &mut exact);
    assert_eq!(hits, exact);
    large.knn(&bases[3], None, 5).unwrap();
    assert_eq!(PREFILTERS.with(Cell::get), before + 1);
}

/// Every row's code must be the code of its int8 row
fn assert_codes_in_step(store: &Store) {
    let mut want = Vec::new();
    for i in 0..store.len() {
        push_code(&mut want, store.row(i));
    }
    assert_eq!(store.codes, want);
    assert_eq!(store.codes.len(), store.len() * store.words());
}

#[test]
fn sign_codes_stay_in_step_with_rows_through_put_remove_apply_and_merge() {
    // 70 dimensions fill one word and spill 6 bits into a second
    let dim = 70;
    let mut state = 7_u64;
    let mut vector = |windows: usize| -> Vec<i8> {
        (0..dim * windows).map(|_| spread(&mut state, 50)).collect()
    };
    let rows: Vec<(i64, Vec<i8>)> = vec![
        (10, vector(1)),
        (20, vector(2)),
        (30, vector(1)),
        (40, vector(3)),
    ];
    let mut store = Store::new(MODEL.into(), dim, rows.clone()).unwrap();
    assert_codes_in_step(&store);
    assert_eq!(store.words(), 2);
    store.put(20, &vector(3));
    assert_codes_in_step(&store);
    store.put(25, &vector(2));
    assert_codes_in_step(&store);
    store.remove(40);
    store.remove(99);
    assert_codes_in_step(&store);
    let loaded = Store::new(MODEL.into(), dim, rows).unwrap();
    let mut snapshot = Snapshot::new(loaded);
    for change in [
        Change::Put {
            model: MODEL.into(),
            dim,
            rows: vec![(20, vector(1)), (35, vector(2))],
        },
        Change::Drop(vec![10, 35]),
        Change::Put {
            model: MODEL.into(),
            dim,
            rows: vec![(35, vector(1))],
        },
    ] {
        snapshot = snapshot.apply(&change).unwrap();
        assert_codes_in_step(&snapshot.added);
        assert_codes_in_step(&snapshot.base);
    }
    let merged = snapshot.merged();
    assert_codes_in_step(&merged);
    assert!(merged.ids.is_sorted());
}

/// Clustered, off-centre vectors the way embeddings sit: a shared mean, a few hundred topic
/// centres and per-text noise, normalised and quantised like `embed::quantize`
struct Corpus {
    state: u64,
    mean: Vec<f32>,
    centres: Vec<Vec<f32>>,
    noise: f32,
}

impl Corpus {
    fn new(dim: usize, centres: usize, noise: f32) -> Self {
        let mut corpus = Self {
            state: 0x1234_5678_9abc_def1,
            mean: Vec::new(),
            centres: Vec::new(),
            noise,
        };
        corpus.mean = (0..dim).map(|_| corpus.gauss() * 0.5).collect();
        corpus.centres = (0..centres)
            .map(|_| (0..dim).map(|_| corpus.gauss()).collect())
            .collect();
        corpus
    }

    fn gauss(&mut self) -> f32 {
        let sum: f32 = (0..4)
            .map(|_| f32::from(spread(&mut self.state, 100)))
            .sum();
        sum / 115.5
    }

    fn sample(&mut self) -> Vec<i8> {
        let _ = self.gauss();
        let pick = usize::try_from(self.state >> 20).unwrap() % self.centres.len();
        let noise = self.noise;
        let raw: Vec<f32> = (0..self.mean.len())
            .map(|d| self.mean[d] + self.centres[pick][d] + noise * self.gauss())
            .collect();
        embed::quantize(&raw)
    }
}

#[test]
#[ignore = "benchmark, run with: cargo test --release -- --ignored vector_prefilter_recall --nocapture"]
#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "a benchmark prints its numbers and averages counts as floats"
)]
fn vector_prefilter_recall() {
    let dim = usize::try_from(MODEL_DIM).unwrap();
    for noise in [0.7, 1.1] {
        let mut corpus = Corpus::new(dim, 400, noise);
        let all: Vec<(i64, Vec<i8>)> = (1..=600_000).map(|id| (id, corpus.sample())).collect();
        let queries: Vec<Vec<i8>> = (0..100).map(|_| corpus.sample()).collect();
        for size in [200_000_usize, 400_000, 600_000] {
            let store = Store::new(MODEL_NAME.into(), dim, all[..size].to_vec()).unwrap();
            let (mut exact_ms, mut fast_ms) = (Vec::new(), Vec::new());
            let (mut found10, mut found50) = (0.0, 0.0);
            for query in &queries {
                let scaled = scaled(&[query]);
                let start = Instant::now();
                let mut exact = Vec::new();
                store.scan_exact(&scaled, None, &[], 50, &mut exact);
                exact_ms.push(start.elapsed().as_secs_f64() * 1000.0);
                let start = Instant::now();
                let mut fast10 = Vec::new();
                store.scan_two_stage(&scaled, None, &[], 10, &mut fast10);
                fast_ms.push(start.elapsed().as_secs_f64() * 1000.0);
                let mut fast50 = Vec::new();
                store.scan_two_stage(&scaled, None, &[], 50, &mut fast50);
                let share = |got: &[Match], want: &[Match]| {
                    let hits = want.iter().filter(|w| got.contains(w)).count();
                    hits as f64 / want.len() as f64
                };
                found10 += share(&fast10, &exact[..10]);
                found50 += share(&fast50, &exact);
            }
            exact_ms.sort_by(f64::total_cmp);
            fast_ms.sort_by(f64::total_cmp);
            let n = queries.len() as f64;
            println!(
                "noise {noise} rows {size}: exact p50 {:.1} ms, two-stage p50 {:.1} ms, recall@10 {:.4}, recall@50 {:.4}",
                exact_ms[exact_ms.len() / 2],
                fast_ms[fast_ms.len() / 2],
                found10 / n,
                found50 / n
            );
            assert!(found10 / n >= 0.99, "recall@10 {}", found10 / n);
            assert!(found50 / n >= 0.98, "recall@50 {}", found50 / n);
        }
    }
}
