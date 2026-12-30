use std::ops::Range;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

/// A paragraph or a list item, the parts of a note a `^id` can name
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// The whole block, with its children for a list item
    pub range: Range<usize>,
    /// Where the block's own text ends, which is where a ` ^id` goes
    pub end: usize,
    pub id: Option<String>,
    /// The ` ^id` text, with the space before it
    pub id_range: Option<Range<usize>>,
}

/// A heading with the text of its section
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heading {
    pub level: u8,
    pub text: String,
    pub range: Range<usize>,
}

pub fn options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_WIKILINKS
}

/// The paragraphs and list items of a note body in document order. A paragraph that is the text of
/// a list item belongs to the item, so it is not a block of its own
pub fn blocks(body: &str) -> Vec<Block> {
    let mut out = Vec::new();
    // Each open tag, with the index in `out` of the block it opened
    let mut open: Vec<(bool, Option<usize>)> = Vec::new();
    for (event, range) in Parser::new_ext(body, options()).into_offset_iter() {
        match event {
            Event::Start(tag) => {
                let item = matches!(tag, Tag::Item);
                let in_item = open.last().is_some_and(|(item, _)| *item);
                let starts = match tag {
                    Tag::Item => true,
                    Tag::Paragraph => !in_item,
                    _ => false,
                };
                // An item's own text stops at its first nested block
                let nested = matches!(
                    tag,
                    Tag::List(_)
                        | Tag::CodeBlock(_)
                        | Tag::BlockQuote(_)
                        | Tag::Table(_)
                        | Tag::HtmlBlock
                        | Tag::Heading { .. }
                );
                if in_item
                    && nested
                    && let Some((_, Some(at))) = open.last()
                {
                    close_text(&mut out[*at], body, range.start);
                }
                let index = starts.then(|| {
                    out.push(Block {
                        range: range.clone(),
                        end: range.end,
                        id: None,
                        id_range: None,
                    });
                    out.len() - 1
                });
                open.push((item, index));
            }
            Event::End(tag) => {
                if matches!(tag, TagEnd::Paragraph)
                    && let Some((true, Some(at))) = open.iter().rev().nth(1)
                {
                    close_text(&mut out[*at], body, range.end);
                }
                if let Some((_, Some(at))) = open.pop() {
                    close_text(&mut out[at], body, range.end);
                }
            }
            _ => {}
        }
    }
    for block in &mut out {
        block.end = trim_end(body, block.range.start, block.end);
        if let Some((id, at)) = trailing_id(&body[block.range.start..block.end]) {
            block.id = Some(id.to_string());
            block.id_range = Some(block.range.start + at..block.end);
        }
    }
    out
}

/// Sets where a block's own text ends, the first time it is known
fn close_text(block: &mut Block, body: &str, at: usize) {
    if block.end == block.range.end {
        block.end = trim_end(body, block.range.start, at.min(block.range.end));
    }
}

fn trim_end(body: &str, start: usize, end: usize) -> usize {
    start + body[start..end].trim_end().len()
}

/// The id at the end of a block's text and the offset of the space before it
fn trailing_id(text: &str) -> Option<(&str, usize)> {
    let at = text.rfind(|c: char| c.is_whitespace())?;
    let id = text[at..].trim_start().strip_prefix('^')?;
    valid_id(id).then_some((id, at))
}

/// True for an id a ` ^id` may carry: Latin letters, digits and dashes
pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Each heading with its section, which runs to the next heading of the same or a higher level
pub fn headings(body: &str) -> Vec<Heading> {
    let mut out: Vec<Heading> = Vec::new();
    let mut open: Option<(u8, usize, String)> = None;
    for (event, range) in Parser::new_ext(body, options()).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                #[expect(
                    clippy::as_conversions,
                    reason = "HeadingLevel is a fieldless enum from 1 to 6"
                )]
                let level = level as u8;
                open = Some((level, range.start, String::new()));
            }
            Event::Text(text) | Event::Code(text) => {
                if let Some((_, _, heading)) = &mut open {
                    heading.push_str(&text);
                }
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some((level, start, text)) = open.take() {
                    out.push(Heading {
                        level,
                        text: text.trim().to_string(),
                        range: start..body.len(),
                    });
                }
            }
            _ => {}
        }
    }
    for i in 0..out.len() {
        let level = out[i].level;
        if let Some(next) = out[i + 1..].iter().find(|next| next.level <= level) {
            out[i].range.end = next.range.start;
        }
    }
    out
}

/// The part of a note body that `fragment` names: `^id` for a block, else a heading by its text or
/// its slug. `A#B` names heading B, as in Obsidian
pub fn find<'a>(body: &'a str, fragment: &str) -> Option<&'a str> {
    let fragment = fragment.trim();
    if let Some(id) = fragment.strip_prefix('^') {
        let block = blocks(body)
            .into_iter()
            .find(|block| block.id.as_deref() == Some(id))?;
        return Some(body[block.range].trim_end());
    }

    Some(body[heading(body, fragment)?.range].trim_end())
}

/// The heading `fragment` names, by its text or its slug
pub(crate) fn heading(body: &str, fragment: &str) -> Option<Heading> {
    let last = fragment.rsplit('#').next().unwrap_or(fragment).trim();
    let slug = slugify(last);
    headings(body)
        .into_iter()
        .find(|heading| heading.text.eq_ignore_ascii_case(last) || slugify(&heading.text) == slug)
}

/// GitHub's heading ids: lowercase, spaces become dashes, punctuation goes
pub fn slugify(text: &str) -> String {
    text.trim()
        .chars()
        .filter_map(|c| match c {
            ' ' | '-' => Some('-'),
            '_' => Some('_'),
            c if c.is_alphanumeric() => Some(c),
            _ => None,
        })
        .flat_map(char::to_lowercase)
        .collect()
}

/// Gives block `index` an id when it has none, and returns the new body with the block's id
pub fn add_id(body: &str, index: usize, id: &str) -> Option<(String, String)> {
    let block = blocks(body).into_iter().nth(index)?;
    if let Some(id) = block.id {
        return Some((body.to_string(), id));
    }

    let mut out = String::with_capacity(body.len() + id.len() + 2);
    out.push_str(&body[..block.end]);
    out.push_str(" ^");
    out.push_str(id);
    out.push_str(&body[block.end..]);
    Some((out, id.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTE: &str = "# Title\n\nIntro *bold* ^intro\n\n## Setup\n\nSteps here.\n\n### Detail\n\nDeep.\n\n## Other\n\n- one ^first\n- two\n  - nested ^inner\n\nLast paragraph\nover two lines ^last\n";

    #[test]
    fn a_heading_section_runs_to_the_next_heading_of_its_level() {
        assert_eq!(
            find(NOTE, "Setup"),
            Some("## Setup\n\nSteps here.\n\n### Detail\n\nDeep.")
        );
        assert_eq!(find(NOTE, "detail"), Some("### Detail\n\nDeep."));
        assert_eq!(find(NOTE, "Title#Setup").map(|s| &s[..8]), Some("## Setup"));
        assert_eq!(find(NOTE, "Missing"), None);
    }

    #[test]
    fn block_ids_name_paragraphs_and_list_items() {
        assert_eq!(find(NOTE, "^intro"), Some("Intro *bold* ^intro"));
        assert_eq!(find(NOTE, "^first"), Some("- one ^first"));
        assert_eq!(find(NOTE, "^inner"), Some("- nested ^inner"));
        assert_eq!(
            find(NOTE, "^last"),
            Some("Last paragraph\nover two lines ^last")
        );
        assert_eq!(find(NOTE, "^nope"), None);
        assert_eq!(find("not ^an_id", "^an_id"), None);
        assert_eq!(find("```\ncode ^fake\n```\n", "^fake"), None);
    }

    #[test]
    fn an_id_goes_at_the_end_of_the_blocks_own_text() {
        let blocks = blocks(NOTE);
        let two = blocks
            .iter()
            .position(|block| NOTE[block.range.clone()].starts_with("- two"))
            .unwrap();
        let (text, id) = add_id(NOTE, two, "abc").unwrap();
        assert_eq!(id, "abc");
        assert!(text.contains("- two ^abc\n  - nested ^inner"), "{text}");
        assert_eq!(add_id(&text, two, "zzz").unwrap().1, "abc");

        let (text, _) = add_id("Para one.\n\nPara two.\n", 1, "x1").unwrap();
        assert_eq!(text, "Para one.\n\nPara two. ^x1\n");
    }
}
