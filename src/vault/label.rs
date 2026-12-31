//! Labels a dropped document from its nearest already-labeled notes, with no LLM. The vote is
//! in `vote`, the lookup of neighbors in `neighbors`.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params_from_iter};

use crate::config::{self, Config, Scope, Source};
use crate::store::acl::Access;
use crate::store::db::{QueryVector, Writer};
use crate::store::filters::Filters;
use crate::store::sqlite::{Db, open_reader};
use crate::text::frontmatter::split_and_parse;
use crate::{
    ml::{audio, image},
    store::vector,
};

pub(crate) const NEIGHBORS: &str = "neighbors";
pub(crate) const UNSORTED: &str = "unsorted";

/// Labeled notes one vote reads
const K: usize = 10;
/// Chunks the vector pass reads to find `K` labeled notes
const CHUNK_POOL: usize = 100;
/// Chunks the keyword pass reads to find candidate notes
const KEYWORD_POOL: usize = 200;
/// Words of the document that go into the keyword query
const QUERY_TERMS: usize = 32;
/// The embedder reads about 2k tokens, so the rest of a long document changes nothing
const EMBED_CHARS: usize = 6000;
/// A background job, so it waits longer for its vector than a search does
const VECTOR_WAIT: Duration = Duration::from_millis(1500);
/// A neighbor below these similarities is not close enough to vote
const VECTOR_MIN: f64 = 0.5;
const KEYWORD_MIN: f64 = 0.15;
/// The winning topic needs more than this share of the neighbors' weight
pub(crate) const TOPIC_SHARE: f64 = 0.5;
/// More than this share of finance weight makes the document finance
pub(crate) const FINANCE_SHARE: f64 = 0.3;
const TAG_SHARE: f64 = 0.5;
const MAX_TAGS: usize = 5;
/// Bytes of a topic
const MAX_TOPIC: usize = 100;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Neighbor {
    pub path: String,
    pub score: f64,
    pub topic: String,
    pub tags: Vec<String>,
    pub scope: Scope,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Labels {
    /// `None` when no topic passes `TOPIC_SHARE`
    pub topic: Option<String>,
    pub tags: Vec<String>,
    /// `Personal` or `Finance`, never wider
    pub scope: Scope,
    pub confidence: f64,
    pub neighbors: Vec<String>,
}

/// Labels from the notes `access` may read
pub(crate) fn label(
    config: &Config,
    writer: Option<&Writer>,
    text: &str,
    access: &Access,
) -> Result<Labels> {
    Ok(vote(&neighbors(config, writer, text, access)?))
}

/// The vector pass runs when the writer has an embedder and the index has a full vector set,
/// otherwise the keyword pass does, so labeling works with no model
pub(crate) fn neighbors(
    config: &Config,
    writer: Option<&Writer>,
    text: &str,
    access: &Access,
) -> Result<Vec<Neighbor>> {
    if let Some(writer) = writer
        && let Some(found) = by_vector(config, writer, text, access)?
        && !found.is_empty()
    {
        return Ok(found);
    }

    by_keyword(config, text, access)
}

pub(crate) fn vote(neighbors: &[Neighbor]) -> Labels {
    let total: f64 = neighbors.iter().map(|n| n.score).sum();
    if neighbors.is_empty() || total <= 0.0 {
        return Labels {
            topic: None,
            tags: Vec::new(),
            scope: Scope::Personal,
            confidence: 0.0,
            neighbors: Vec::new(),
        };
    }

    let mut topics: BTreeMap<&str, f64> = BTreeMap::new();
    let mut tags: BTreeMap<&str, f64> = BTreeMap::new();
    let mut finance = 0.0;
    for n in neighbors {
        *topics.entry(n.topic.as_str()).or_default() += n.score;
        let mut seen: Vec<&str> = n.tags.iter().map(String::as_str).collect();
        seen.sort_unstable();
        seen.dedup();
        for tag in seen {
            *tags.entry(tag).or_default() += n.score;
        }
        if n.scope == Scope::Finance {
            finance += n.score;
        }
    }
    // BTreeMap order breaks a tie toward the first name, so one input always gives one topic
    let (best, weight) = topics.iter().fold(
        ("", 0.0),
        |acc, (topic, w)| if *w > acc.1 { (*topic, *w) } else { acc },
    );
    let confidence = weight / total;
    let mut shared: Vec<(&str, f64)> = tags
        .into_iter()
        .filter(|(_, w)| w / total >= TAG_SHARE)
        .collect();
    shared.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(b.0)));
    Labels {
        topic: (confidence > TOPIC_SHARE).then(|| best.to_string()),
        tags: shared
            .into_iter()
            .take(MAX_TAGS)
            .map(|(tag, _)| tag.to_string())
            .collect(),
        scope: if finance / total > FINANCE_SHARE {
            Scope::Finance
        } else {
            Scope::Personal
        },
        confidence: (confidence * 100.0).round() / 100.0,
        neighbors: neighbors.iter().map(|n| n.path.clone()).collect(),
    }
}

/// A topic becomes a folder name under `docs/`, so only word characters and `-` stay, and a file
/// system takes no name over 255 bytes
pub(crate) fn slug(raw: &str) -> Option<String> {
    let out: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let out = out.trim_matches('-');
    let out = out[..out.floor_char_boundary(MAX_TOPIC)].trim_end_matches('-');
    (!out.is_empty()).then(|| out.to_string())
}

/// The type from the file and a few words of its text. `doc` when nothing matches
pub(crate) fn kind(rel: &str, text: &str) -> &'static str {
    let ext = rel
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "pptx" | "ppt" | "key" | "odp" => return "slides",
        "xlsx" | "xls" | "ods" | "csv" => return "sheet",
        _ => {}
    }

    let head: String = text.chars().take(8000).collect::<String>().to_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| head.contains(word));
    if has(&["abstract"]) && has(&["references", "arxiv", "doi:", "bibliography"]) {
        return "paper";
    }

    if has(&["invoice", "fatura", "nota fiscal", "amount due", "bill to"]) {
        return "invoice";
    }

    if has(&["statement", "extrato", "brokerage", "account summary"]) {
        return "statement";
    }

    if has(&["agreement", "contrato", "the parties", "hereby"]) {
        return "contract";
    }

    if has(&[
        "user manual",
        "user guide",
        "manual do usuário",
        "instructions",
    ]) {
        return "manual";
    }

    match ext.as_str() {
        "md" | "txt" => "note",
        _ if audio::is_audio(Path::new(rel)) || image::is_image(Path::new(rel)) => "note",
        _ => "doc",
    }
}

fn by_vector(
    config: &Config,
    writer: &Writer,
    text: &str,
    access: &Access,
) -> Result<Option<Vec<Neighbor>>> {
    let head: String = text.chars().take(EMBED_CHARS).collect();
    // The writer embeds the backlog in the same loop, so a late vector falls back to keywords
    let Ok(QueryVector::Ready(query)) = writer.embed_query_within(&head, VECTOR_WAIT) else {
        return Ok(None);
    };
    let mut scores = HashMap::new();
    let mut complete = false;
    for (db, path) in dbs(config) {
        let Some(hits) = vector::knn(
            &path,
            &query,
            // A configured agent's stream never votes, and would only crowd the pool
            &Filters {
                hide_agents: config.hidden_agents(),
                ..Filters::default()
            },
            access,
            CHUNK_POOL,
        )?
        else {
            continue;
        };
        complete = true;
        let conn = open_reader(&path)?;
        for hit in hits {
            let Some(doc_id) = conn
                .query_row(
                    "SELECT doc_id FROM chunks WHERE id = ?",
                    [hit.chunk_id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
            else {
                continue;
            };
            let slot = scores.entry((db, doc_id)).or_insert(f64::MIN);
            *slot = slot.max(f64::from(hit.score));
        }
    }
    if !complete {
        return Ok(None);
    }

    Ok(Some(collect(config, scores, VECTOR_MIN)?))
}

/// Term-frequency cosine against each note the keyword query finds. No idf, since the pool is
/// too small to estimate it, so stopwords and short words are dropped instead
fn by_keyword(config: &Config, text: &str, access: &Access) -> Result<Vec<Neighbor>> {
    let drop = terms(text);
    let mut top: Vec<(&String, &usize)> = drop.iter().collect();
    top.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let query = top
        .iter()
        .take(QUERY_TERMS)
        .map(|(term, _)| format!("\"{term}\""))
        .collect::<Vec<_>>()
        .join(" OR ");
    if query.is_empty() {
        return Ok(Vec::new());
    }

    let (readable, args) = access.sql();
    let mut scores = HashMap::new();
    for (db, path) in dbs(config) {
        let conn = open_reader(&path)?;
        let mut stmt = conn.prepare(&format!(
            "SELECT c.doc_id FROM chunks_fts JOIN chunks c ON c.id = chunks_fts.rowid
             JOIN docs d ON d.id = c.doc_id
             WHERE chunks_fts MATCH ?{readable} ORDER BY rank LIMIT {KEYWORD_POOL}"
        ))?;
        let ids = stmt
            .query_map(params_from_iter([&query].into_iter().chain(&args)), |row| {
                row.get::<_, i64>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for doc_id in ids {
            if scores.contains_key(&(db, doc_id)) {
                continue;
            }
            let body = doc_text(&conn, doc_id)?;
            scores.insert((db, doc_id), cosine(&drop, &terms(&body)));
        }
    }
    collect(config, scores, KEYWORD_MIN)
}

/// A database that does not exist yet holds no labeled note, so it is skipped
fn dbs(config: &Config) -> Vec<(Db, PathBuf)> {
    [
        (Db::Index, config.index_db()),
        (Db::Personal, config.personal_db()),
    ]
    .into_iter()
    .filter(|(_, path)| path.exists())
    .collect()
}

fn collect(config: &Config, scores: HashMap<(Db, i64), f64>, min: f64) -> Result<Vec<Neighbor>> {
    let sources = config.indexed_sources();
    let mut conns: HashMap<Db, Connection> = HashMap::new();
    for (db, path) in dbs(config) {
        conns.insert(db, open_reader(&path)?);
    }
    let mut out = Vec::new();
    for ((db, doc_id), score) in scores {
        if score < min {
            continue;
        }
        let Some(conn) = conns.get(&db) else {
            continue;
        };
        let row = conn
            .query_row(
                "SELECT path, scope FROM docs WHERE id = ?",
                [doc_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((path, scope)) = row else {
            continue;
        };
        let Some((topic, tags)) = label_of(config, &sources, &path) else {
            continue;
        };
        out.push(Neighbor {
            path,
            score,
            topic,
            tags,
            scope: Scope::parse_name(&scope).unwrap_or(Scope::Personal),
        });
    }
    out.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.path.cmp(&b.path)));
    out.truncate(K);
    Ok(out)
}

/// The label a note carries: the folder of an external note (`trading/` in a notes source), the topic
/// of a vault learnings file, or the topic of a document filed before
fn label_of(config: &Config, sources: &[Source], path: &str) -> Option<(String, Vec<String>)> {
    let (name, rel) = path.split_once('/')?;
    if name == config::SESSIONS {
        return None;
    }

    let source = sources.iter().find(|source| source.name == name)?;
    let text = fs::read_to_string(source.path.join(rel)).ok()?;
    let (fm, _) = split_and_parse(&text);
    let parts: Vec<&str> = rel.split('/').collect();
    let topic = if source.path == config.vault {
        match parts.as_slice() {
            ["docs", rest @ ..] => fm
                .topic
                .clone()
                .or_else(|| (rest.len() >= 2).then(|| rest[0].to_string())),
            ["projects", _, "learnings", file] => file.strip_suffix(".md").map(str::to_string),
            _ => None,
        }
    } else if parts.len() >= 2 {
        Some(parts[0].to_string())
    } else {
        None
    };
    let topic = slug(&topic?).filter(|topic| topic != UNSORTED)?;
    Some((topic, fm.tags))
}

fn doc_text(conn: &Connection, doc_id: i64) -> Result<String> {
    let mut stmt = conn.prepare("SELECT text FROM chunks WHERE doc_id = ? ORDER BY ordinal")?;
    let parts = stmt
        .query_map([doc_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(parts.join("\n"))
}

const STOPWORDS: &[&str] = &[
    "about", "after", "also", "been", "before", "being", "between", "both", "could", "does",
    "each", "from", "have", "here", "into", "just", "like", "more", "most", "much", "only",
    "other", "over", "same", "should", "some", "such", "than", "that", "their", "them", "then",
    "there", "these", "they", "this", "those", "through", "under", "very", "were", "what", "when",
    "where", "which", "while", "will", "with", "would", "your", "como", "para", "pela", "pelo",
    "mais", "uma", "isso", "esse", "essa", "este", "esta", "foram", "sobre", "entre", "quando",
    "onde", "ainda", "muito", "também", "seus", "suas", "pelos", "pelas",
];

fn terms(text: &str) -> HashMap<String, usize> {
    let mut out = HashMap::new();
    for word in text.split(|c: char| !c.is_alphanumeric()) {
        if word.chars().count() < 4 || word.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let word = word.to_lowercase();
        if STOPWORDS.contains(&word.as_str()) {
            continue;
        }
        *out.entry(word).or_default() += 1;
    }
    out
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "term counts are far below 2^52, so they convert to f64 exactly"
)]
fn cosine(left: &HashMap<String, usize>, right: &HashMap<String, usize>) -> f64 {
    let norm = |map: &HashMap<String, usize>| {
        map.values()
            .map(|n| (*n as f64).powi(2))
            .sum::<f64>()
            .sqrt()
    };
    let scale = norm(left) * norm(right);
    if scale == 0.0 {
        return 0.0;
    }

    let dot: f64 = left
        .iter()
        .filter_map(|(term, n)| right.get(term).map(|m| (*n * *m) as f64))
        .sum();
    dot / scale
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    use std::{string, thread};

    use super::*;
    use crate::ml::device::Device;
    use crate::ml::embed::{Embedder, HashEmbedder};
    use crate::store::db::{Chunk, Doc};
    use crate::store::filters::QUERY_VECTOR_WAIT;
    use crate::testing::NO_WAIT;
    use crate::text::props::Props;
    use crate::{store::vector, upkeep::ingest};

    fn near(path: &str, score: f64, topic: &str, scope: Scope, tags: &[&str]) -> Neighbor {
        Neighbor {
            path: path.into(),
            score,
            topic: topic.into(),
            tags: tags.iter().map(string::ToString::to_string).collect(),
            scope,
        }
    }

    #[test]
    fn only_global_neighbors_give_a_personal_document() {
        let labels = vote(&[
            near("blog/rust/a.md", 0.9, "rust", Scope::Global, &["rust"]),
            near("blog/rust/b.md", 0.8, "rust", Scope::Global, &["rust"]),
            near("blog/rust/c.md", 0.7, "rust", Scope::Project, &[]),
        ]);
        assert_eq!(labels.topic.as_deref(), Some("rust"));
        assert_eq!(labels.scope, Scope::Personal);
        assert_eq!(labels.tags, ["rust"]);
        assert_eq!(labels.confidence, 1.0);
    }

    #[test]
    fn a_finance_share_over_the_threshold_makes_finance() {
        let labels = vote(&[
            near("notes/research/a.md", 0.6, "research", Scope::Personal, &[]),
            near("notes/trading/a.md", 0.4, "trading", Scope::Finance, &[]),
        ]);
        assert_eq!(labels.topic.as_deref(), Some("research"));
        assert_eq!(labels.scope, Scope::Finance);
    }

    #[test]
    fn a_split_vote_has_no_topic() {
        let labels = vote(&[
            near("notes/work/a.md", 0.5, "work", Scope::Personal, &[]),
            near("notes/journal/a.md", 0.5, "journal", Scope::Personal, &[]),
        ]);
        assert_eq!(labels.topic, None);
        assert_eq!(labels.confidence, 0.5);
        assert_eq!(vote(&[]).topic, None);
        assert_eq!(vote(&[]).scope, Scope::Personal);
    }

    #[test]
    fn the_type_comes_from_the_file_and_its_words() {
        assert_eq!(kind("deck.pptx", "statement"), "slides");
        assert_eq!(kind("book.xlsx", ""), "sheet");
        assert_eq!(kind("a.pdf", "Abstract\n...\nReferences"), "paper");
        assert_eq!(kind("a.pdf", "Brokerage account statement"), "statement");
        assert_eq!(kind("a.pdf", "Invoice 12, amount due"), "invoice");
        assert_eq!(
            kind("a.docx", "This agreement between the parties"),
            "contract"
        );
        assert_eq!(kind("a.md", "just a note"), "note");
        assert_eq!(kind("a.html", "a page"), "doc");
    }

    #[test]
    fn a_topic_slug_cannot_leave_docs() {
        assert_eq!(slug("../etc").as_deref(), Some("etc"));
        assert_eq!(slug("my topic").as_deref(), Some("my-topic"));
        assert_eq!(slug("/"), None);
        assert_eq!(slug(&"é".repeat(300)), Some("é".repeat(50)));
    }

    /// Holds every query embed for `hold`, or until the test ends
    struct StuckQuery {
        inner: HashEmbedder,
        release: Arc<AtomicBool>,
        hold: Duration,
    }

    impl Embedder for StuckQuery {
        fn model_name(&self) -> &str {
            self.inner.model_name()
        }

        fn dim(&self) -> i32 {
            self.inner.dim()
        }

        fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<i8>>> {
            self.inner.embed(texts)
        }

        fn embed_query(&mut self, text: &str) -> Result<Vec<i8>> {
            let deadline = Instant::now() + self.hold;
            while !self.release.load(Ordering::SeqCst) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            self.inner.embed_query(text)
        }
    }

    struct Release(Arc<AtomicBool>);

    impl Drop for Release {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn a_busy_writer_labels_by_keyword_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let data = dir.path().join("data");
        fs::create_dir_all(vault.join("docs/trading")).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(
            vault.join("docs/trading/futures.md"),
            "# Futures\n\nMargin calls on leveraged futures positions.\n",
        )
        .unwrap();
        let config = config::parse(&format!(
            "vault = \"{0}\"\ndata_dir = \"{1}\"\n[[sources]]\nname = \"vault\"\npath = \"{0}\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n",
            vault.display(),
            data.display()
        ))
        .unwrap();
        ingest::run(&config).unwrap();

        let release = Arc::new(AtomicBool::new(false));
        let writer = Writer::spawn_with(
            &config.index_db(),
            &config.personal_db(),
            Some(Box::new(StuckQuery {
                inner: HashEmbedder::new("test-model", 16, Device::Cpu),
                release: Arc::clone(&release),
                hold: Duration::from_secs(10),
            })),
            None,
            None,
        )
        .unwrap();
        let _release = Release(release);
        let started = Instant::now();
        let found = neighbors(
            &config,
            Some(&writer),
            "leveraged futures margin positions",
            &Access::all(),
        )
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(found[0].path, "vault/docs/trading/futures.md");
    }

    #[test]
    fn both_passes_read_only_the_notes_the_access_opens() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let data = dir.path().join("data");
        fs::create_dir_all(&data).unwrap();
        for (topic, scope) in [
            ("trading", "personal"),
            ("shop", "project"),
            ("markets", "global"),
        ] {
            let folder = vault.join("docs").join(topic);
            fs::create_dir_all(&folder).unwrap();
            let text = format!("---\nscope: {scope}\n---\nMargin calls on leveraged futures.\n");
            fs::write(folder.join("futures.md"), text).unwrap();
        }
        let config = config::parse(&format!(
            "vault = \"{0}\"\ndata_dir = \"{1}\"\n[[sources]]\nname = \"vault\"\npath = \"{0}\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n",
            vault.display(),
            data.display()
        ))
        .unwrap();
        let embedder = HashEmbedder::new("test-model", 16, Device::Cpu);
        let writer = Writer::spawn_with(
            &config.index_db(),
            &config.personal_db(),
            Some(Box::new(embedder)),
            None,
            None,
        )
        .unwrap();
        ingest::ingest(&config, &writer).unwrap();

        let text = "Margin calls on leveraged futures.";
        let started = Instant::now();
        while by_vector(&config, &writer, text, &Access::all())
            .unwrap()
            .is_none_or(|found| found.len() < 3)
        {
            assert!(started.elapsed() < NO_WAIT, "vectors never loaded");
            thread::sleep(Duration::from_millis(10));
        }
        let global = Access::global();
        let vectors = by_vector(&config, &writer, text, &global).unwrap().unwrap();
        for found in [vectors, by_keyword(&config, text, &global).unwrap()] {
            let paths: Vec<&str> = found.iter().map(|near| near.path.as_str()).collect();
            assert_eq!(paths, ["vault/docs/markets/futures.md"]);
        }
    }

    #[test]
    fn the_labeler_waits_for_a_vector_longer_than_a_search_does() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let data = dir.path().join("data");
        fs::create_dir_all(&vault).unwrap();
        fs::create_dir_all(&data).unwrap();
        let config = config::parse(&format!(
            "vault = \"{0}\"\ndata_dir = \"{1}\"\n[[sources]]\nname = \"vault\"\npath = \"{0}\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n",
            vault.display(),
            data.display()
        ))
        .unwrap();
        let release = Arc::new(AtomicBool::new(false));
        let writer = Writer::spawn_with(
            &config.index_db(),
            &config.personal_db(),
            Some(Box::new(StuckQuery {
                inner: HashEmbedder::new("test-model", 16, Device::Cpu),
                release: Arc::clone(&release),
                hold: QUERY_VECTOR_WAIT * 3,
            })),
            None,
            None,
        )
        .unwrap();
        writer
            .upsert_doc(
                Db::Index,
                Doc {
                    path: "vault/docs/trading/futures.md".into(),
                    hash: "h".into(),
                    rev: 1,
                    title: "Futures".into(),
                    doc_type: "note".into(),
                    scope: "global".into(),
                    project: None,
                    status: "active".into(),
                    created: None,
                    updated: None,
                    agent: None,
                    source: None,
                    name: None,
                    always: false,
                    props: Props::default(),
                },
                vec![Chunk {
                    ordinal: 0,
                    heading: None,
                    text: "Margin calls".into(),
                    start: None,
                }],
                vec![],
            )
            .unwrap();
        let _release = Release(release);
        let query = vec![0i8; 16];
        let started = Instant::now();
        // One complete set is enough, and the personal file has no vectors
        let path = config.index_db();
        while vector::knn(&path, &query, &Filters::default(), &Access::all(), 1)
            .unwrap()
            .is_none()
        {
            assert!(started.elapsed() < NO_WAIT, "vectors never loaded");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            by_vector(&config, &writer, "a slow query", &Access::all())
                .unwrap()
                .is_some()
        );
    }
}
