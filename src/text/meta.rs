use std::collections::BTreeSet;

use rusqlite::{Connection, params};

use crate::ParsedDoc;
use crate::text::scan::{code_fence_ranges, contains_offset, inline_code_ranges};

/// What the search operators `tag:` and `[key:value]` read, kept apart from the chunks
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Meta {
    pub tags: Vec<String>,
    pub props: Vec<(String, String)>,
}

pub fn meta_of(parsed: &ParsedDoc) -> Meta {
    let mut tags: BTreeSet<String> = parsed
        .tags
        .iter()
        .filter_map(|tag| normalize_tag(tag))
        .collect();
    tags.extend(inline_tags(&parsed.body));
    let tags = tags.into_iter().collect();
    let mut props = parsed.props.clone();
    props.sort();
    props.dedup();
    Meta { tags, props }
}

/// A tag without its `#`, in lower case, or None when it holds a space or only digits
pub fn normalize_tag(tag: &str) -> Option<String> {
    let tag = tag.trim().trim_start_matches('#').trim_matches('/');
    if tag.is_empty()
        || tag.chars().any(char::is_whitespace)
        || tag.chars().all(|c| c.is_ascii_digit() || c == '/')
        || tag.split('/').any(str::is_empty)
    {
        return None;
    }
    Some(tag.to_lowercase())
}

fn tag_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '/')
}

/// The `#tags` in a body, outside code. A `#` counts at the start of a word only, so headings,
/// URL fragments and `&#123;` are not tags
fn inline_tags(body: &str) -> Vec<String> {
    let fences = code_fence_ranges(body);
    let mut protected = inline_code_ranges(body, &fences);
    protected.extend(fences);
    protected.sort_unstable_by_key(|r| r.start);
    let mut out = BTreeSet::new();
    let mut prev: Option<char> = None;
    for (at, c) in body.char_indices() {
        let starts_word = prev.is_none_or(|p| p.is_whitespace() || p == '(');
        prev = Some(c);
        if c != '#' || !starts_word || contains_offset(&protected, at) {
            continue;
        }

        let rest = &body[at + 1..];
        let end = rest.find(|c: char| !tag_char(c)).unwrap_or(rest.len());
        if let Some(tag) = normalize_tag(&rest[..end]) {
            out.insert(tag);
        }
    }
    out.into_iter().collect()
}

pub(crate) fn store(conn: &Connection, doc_id: i64, meta: &Meta) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM doc_tags WHERE doc_id = ?", [doc_id])?;
    conn.execute("DELETE FROM doc_props WHERE doc_id = ?", [doc_id])?;
    for tag in &meta.tags {
        conn.execute(
            "INSERT OR IGNORE INTO doc_tags (doc_id, tag) VALUES (?1, ?2)",
            params![doc_id, tag],
        )?;
    }
    for (key, value) in &meta.props {
        conn.execute(
            "INSERT OR IGNORE INTO doc_props (doc_id, key, value) VALUES (?1, ?2, ?3)",
            params![doc_id, key, value],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_and_props_come_from_frontmatter_and_the_body() {
        let parsed = crate::parse(
            "a.md",
            "---\ntags: [Work, \"#ops/deploy\"]\nstatus: Done\naliases: [A, B]\n---\n# Title\n\nSee #inbox and (#a/b) and issue #123.\n\n```\n#notatag\n```\n",
        );
        let meta = meta_of(&parsed);
        assert_eq!(meta.tags, ["a/b", "inbox", "ops/deploy", "work"]);
        assert!(meta.props.contains(&("status".into(), "done".into())));
        assert!(meta.props.contains(&("aliases".into(), "b".into())));
    }

    #[test]
    fn inline_tags_skip_code_headings_and_fragments() {
        let body = "# Heading\n\nA #Project/Brain note and #idea, not #123 or #a//b.\n\n`#code` and https://x.example/#frag and &#123;\n\n```\n#fenced\n```\n(#paren)\n";
        assert_eq!(inline_tags(body), ["idea", "paren", "project/brain"]);
    }
}
