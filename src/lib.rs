pub mod client;
pub mod clock;
pub mod config;
pub mod eval;
pub mod ml;
pub mod read;
pub mod serve;
pub mod store;
#[doc(hidden)]
pub mod testing;
pub mod text;
pub mod upkeep;
pub mod vault;

use std::ops::Range;
use std::path::Path;

use self::text::chunk::chunk_body_skipping;
pub use self::text::chunk::{CHUNK_OVERLAP, CHUNK_TOKENS, Chunk, chunk_body, chunk_body_with};
use self::text::frontmatter::split_and_parse;
use self::text::links::extract_links;
pub use self::text::links::{Link, LinkKind};
use self::text::marks::{summary_ranges, without_summaries};
use self::text::scan::first_heading_text;
use self::text::title::{dated, day_of, first_words, is_placeholder};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDoc {
    pub title: String,
    /// The title is the first words of the text, and the note names no day to go before them
    pub undated: bool,
    pub body: String,
    /// Bytes of the content before the body, so a chunk offset plus this is an offset in the file
    pub body_offset: usize,
    pub name: Option<String>,
    pub description: Option<String>,
    pub doc_type: Option<String>,
    pub scope: Option<String>,
    pub project: Option<String>,
    pub status: Option<String>,
    pub supersedes: Vec<String>,
    pub source: Option<String>,
    pub agent: Option<String>,
    pub created: Option<String>,
    pub updated: Option<String>,
    pub date: Option<String>,
    pub expires: Option<String>,
    pub pinned: Option<bool>,
    pub stale_since: Option<String>,
    pub status_at: Option<String>,
    pub always: Option<bool>,
    pub tags: Vec<String>,
    pub props: Vec<(String, String)>,
    pub aliases: Vec<String>,
    /// The whole frontmatter mapping as JSON, for typed properties
    pub frontmatter: serde_json::Map<String, serde_json::Value>,
    pub links: Vec<Link>,
    pub chunks: Vec<Chunk>,
    pub warnings: Vec<String>,
}

pub fn parse(path: impl AsRef<Path>, content: &str) -> ParsedDoc {
    parse_cut(path.as_ref(), content, |_| Vec::new())
}

/// `parse` for a session archive, whose compaction summaries stay in the file and out of the
/// index, links included. Only a session is cut, since a note may have a heading of that shape
pub fn parse_session(path: impl AsRef<Path>, content: &str) -> ParsedDoc {
    parse_cut(path.as_ref(), content, summary_ranges)
}

/// `cut` names the ranges of the body that no chunk and no link is read from
fn parse_cut(path: &Path, content: &str, cut: fn(&str) -> Vec<Range<usize>>) -> ParsedDoc {
    let (fm, body) = split_and_parse(content);
    let stem = title_from_path(path);
    let unnamed = is_placeholder(&stem);
    // A template fills the file name in, so a title or a heading can repeat a name that says nothing
    let says = |title: &String| !(title.trim().is_empty() || unnamed && *title == stem);
    let given = (fm.title.clone().filter(says))
        .or_else(|| fm.name.clone().filter(says))
        .or_else(|| first_heading_text(&body).filter(says));
    let (title, undated) = match given {
        Some(title) => (title, false),
        None if unnamed => {
            let day = [fm.created.as_deref(), fm.date.as_deref(), Some(&stem)]
                .into_iter()
                .flatten()
                .find_map(day_of);
            let words = first_words(&body);
            let title = dated(day.as_deref().unwrap_or_default(), &words);
            (if title.is_empty() { stem } else { title }, day.is_none())
        }
        None => (stem, false),
    };

    let summaries = cut(&body);
    let (links, mut chunks) = if summaries.is_empty() {
        (extract_links(&body), chunk_body(&body))
    } else {
        (
            extract_links(&without_summaries(&body)),
            chunk_body_skipping(&body, &summaries),
        )
    };
    // One more chunk carries the aliases, so search finds a note by any of its names
    if !fm.aliases.is_empty() {
        chunks.push(Chunk {
            ordinal: chunks.len(),
            text: format!("Aliases: {}", fm.aliases.join(", ")),
            heading_path: Vec::new(),
            start: body.len(),
            end: body.len(),
        });
    }
    let mut warnings = Vec::new();
    if let Some(warning) = fm.warning {
        warnings.push(warning);
    }

    let body_offset = content.len().saturating_sub(body.len());
    ParsedDoc {
        title,
        undated,
        body,
        body_offset,
        name: fm.name,
        description: fm.description,
        doc_type: fm.doc_type,
        scope: fm.scope,
        project: fm.project,
        status: fm.status,
        supersedes: fm.supersedes,
        source: fm.source,
        agent: fm.agent,
        created: fm.created,
        updated: fm.updated,
        date: fm.date,
        expires: fm.expires,
        pinned: fm.pinned,
        stale_since: fm.stale_since,
        status_at: fm.status_at,
        always: fm.always,
        tags: fm.tags,
        aliases: fm.aliases,
        props: fm.props,
        frontmatter: fm.mapping,
        links,
        chunks,
        warnings,
    }
}

fn title_from_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLAUDE_MEMORY: &str = include_str!("../tests/fixtures/claude-memory.md");
    const JOURNAL: &str = include_str!("../tests/fixtures/weekly-plan.md");
    const RESEARCH: &str = include_str!("../tests/fixtures/research-note.md");
    const MALFORMED: &str = include_str!("../tests/fixtures/malformed-frontmatter.md");

    #[test]
    fn a_note_with_a_heading_shaped_like_a_summary_indexes_all_its_text() {
        let note = "---\ntitle: Week\n---\n\n## summary at 2026-11-18\n\nThe kayak trip moved to May. See [[trip]].\n\n## Next\n\nBook the ferry.\n";
        let doc = parse("vault/global/week.md", note);
        let text: String = doc.chunks.iter().map(|chunk| chunk.text.as_str()).collect();
        assert!(text.contains("The kayak trip moved to May."), "{text}");
        assert!(text.contains("Book the ferry."), "{text}");
        assert_eq!(wiki_targets(&doc), ["trip"]);
        // The same heading in a session archive is a compaction summary, which is cut
        let session = parse_session("sessions/claude/2026-11/s.md", note);
        assert!(
            session
                .chunks
                .iter()
                .all(|chunk| !chunk.text.contains("kayak"))
        );
    }

    fn wiki_targets(doc: &ParsedDoc) -> Vec<&str> {
        doc.links
            .iter()
            .filter(|l| l.kind == LinkKind::Wiki)
            .map(|l| l.target.as_str())
            .collect()
    }

    fn markdown_targets(doc: &ParsedDoc) -> Vec<&str> {
        doc.links
            .iter()
            .filter(|l| l.kind == LinkKind::Markdown)
            .map(|l| l.target.as_str())
            .collect()
    }

    #[test]
    fn parses_claude_memory_fixture() {
        let doc = parse(
            "vault/projects/tenor/memory/run-tests-first.md",
            CLAUDE_MEMORY,
        );
        assert_eq!(doc.title, "run-tests-first");
        assert_eq!(doc.name.as_deref(), Some("run-tests-first"));
        assert_eq!(doc.doc_type.as_deref(), Some("feedback"));
        assert_eq!(doc.updated.as_deref(), Some("2026-09-21T16:44:41.247Z"));
        assert!(doc.date.is_none());
        assert_eq!(doc.tags, Vec::<String>::new());
        assert_eq!(wiki_targets(&doc), vec!["review-checklist", "flaky-tests"]);
        assert_eq!(doc.chunks.len(), 1);
        assert_eq!(doc.chunks[0].heading_path, Vec::<String>::new());
        assert!(doc.chunks[0].text.contains("Alice has gone through"));
        assert_eq!(doc.warnings, Vec::<String>::new());
    }

    #[test]
    fn parses_journal_fixture() {
        let doc = parse("notes/journal/2026-10-24-weekly-plan.md", JOURNAL);
        assert_eq!(doc.title, "Weekly plan 2026-10-24");
        assert_eq!(doc.date.as_deref(), Some("2026-10-24"));
        assert_eq!(
            doc.tags,
            vec!["type/journal".to_string(), "weekly-plan".to_string()]
        );
        assert_eq!(
            wiki_targets(&doc),
            vec![
                "notes/meetings/2026-10-23-review-prep",
                "notes/topics/cart",
                "notes/projects/acme/2026-10-24-release",
            ]
        );
        assert_eq!(doc.chunks.len(), 1);
        assert_eq!(doc.chunks[0].heading_path, vec!["Weekly plan 2026-10-24"]);
        assert!(doc.chunks[0].text.starts_with("# Weekly plan 2026-10-24"));
        assert!(doc.chunks[0].text.contains("## Calendar"));
        assert_eq!(doc.warnings, Vec::<String>::new());
    }

    #[test]
    fn parses_research_fixture_without_frontmatter() {
        let doc = parse("notes/research/2026-05-16-static-site-search.md", RESEARCH);
        assert_eq!(
            doc.title,
            "Static site search with a prebuilt index — exploratory notes"
        );
        assert_eq!(doc.date.as_deref(), Some("2026-05-16"));
        assert_eq!(doc.tags, Vec::<String>::new());
        assert_eq!(
            markdown_targets(&doc),
            vec!["https://example.com/docs/search"]
        );
        assert_eq!(wiki_targets(&doc), vec!["notes/topics/tools-and-workflows"]);
        assert_eq!(doc.chunks.len(), 1);
        assert_eq!(
            doc.chunks[0].heading_path,
            vec!["Static site search with a prebuilt index — exploratory notes"]
        );
        assert!(doc.chunks[0].text.contains("```python"));
        assert!(doc.chunks[0].text.contains("print(hits)"));
        assert_eq!(doc.chunks[0].text.matches("```").count() % 2, 0);
        assert!(
            !doc.links
                .iter()
                .any(|l| l.target.contains("should-not-index"))
        );
        assert_eq!(doc.warnings, Vec::<String>::new());
    }

    #[test]
    fn reports_malformed_frontmatter_and_indexes_the_body() {
        let doc = parse("vault/broken.md", MALFORMED);
        assert_eq!(doc.title, "Body still indexed");
        assert!(doc.warnings.iter().any(|w| w.contains("malformed")));
        assert!(doc.date.is_none());
        assert_eq!(doc.tags, Vec::<String>::new());
        assert_eq!(wiki_targets(&doc), vec!["other-note"]);
        assert_eq!(markdown_targets(&doc), vec!["https://example.com"]);
        assert_eq!(doc.chunks.len(), 1);
        assert_eq!(doc.chunks[0].heading_path, vec!["Body still indexed"]);
        assert!(doc.chunks[0].text.contains("searchable after a bad header"));
        assert!(!doc.body.contains("unterminated"));
    }

    #[test]
    fn title_falls_back_to_file_stem() {
        let doc = parse("notes/untitled-note.md", "just a paragraph\n");
        assert_eq!(doc.title, "untitled-note");
        assert_eq!(doc.chunks.len(), 1);
        assert_eq!(doc.chunks[0].heading_path, Vec::<String>::new());
    }

    #[test]
    fn a_note_nobody_named_is_called_by_its_day_and_first_words() {
        let words = "Call the accountant about the tax form today";
        for (path, content, title, undated) in [
            (
                "notes/Untitled 3.md",
                format!("---\ncreated: 2026-12-30T10:15:00Z\n---\n\n{words}\n"),
                "2026-12-30 · Call the accountant about the tax form today",
                false,
            ),
            (
                "notes/202612301015.md",
                words.to_string(),
                "2026-12-30 · Call the accountant about the tax form today",
                false,
            ),
            ("notes/Untitled.md", words.to_string(), words, true),
            ("notes/Untitled.md", String::new(), "Untitled", true),
            (
                "notes/Untitled.md",
                "---\ntitle: \"\"\n---\n\n# Taxes\n".into(),
                "Taxes",
                false,
            ),
            (
                "notes/Untitled 2.md",
                "---\ntitle: Untitled 2\ndate: 2026-12-30\n---\n\n# Untitled 2\n\nPaint the fence\n".into(),
                "2026-12-30 · Paint the fence",
                false,
            ),
            ("notes/Taxes.md", words.to_string(), "Taxes", false),
        ] {
            let doc = parse(path, &content);
            assert_eq!(
                (doc.title.as_str(), doc.undated),
                (title, undated),
                "{path}"
            );
        }
    }

    #[test]
    fn vault_title_wins_over_name_and_heading() {
        let content = "---\nname: never-guess\ntitle: Never guess\ntype: feedback\nscope: global\nproject: shop\nstatus: active\nalways: true\nsupersedes: [old-note]\nsource: claude:session/abc\nagent: claude\ncreated: 2026-10-01\nupdated: 2026-10-29\n---\n\n# Ignored heading\n\nBody.\n";
        let doc = parse("vault/global/never-guess.md", content);
        assert_eq!(doc.title, "Never guess");
        assert_eq!(doc.name.as_deref(), Some("never-guess"));
        assert_eq!(doc.doc_type.as_deref(), Some("feedback"));
        assert_eq!(doc.scope.as_deref(), Some("global"));
        assert_eq!(doc.project.as_deref(), Some("shop"));
        assert_eq!(doc.status.as_deref(), Some("active"));
        assert_eq!(doc.always, Some(true));
        assert_eq!(doc.supersedes, vec!["old-note"]);
        assert_eq!(doc.source.as_deref(), Some("claude:session/abc"));
        assert_eq!(doc.agent.as_deref(), Some("claude"));
        assert_eq!(doc.created.as_deref(), Some("2026-10-01"));
        assert_eq!(doc.updated.as_deref(), Some("2026-10-29"));
        assert_eq!(doc.chunks[0].heading_path, vec!["Ignored heading"]);
    }
}
