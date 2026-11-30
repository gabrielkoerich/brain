use crate::text::scan::{code_fence_ranges, contains_offset, inline_code_ranges};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    Wiki,
    Markdown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub kind: LinkKind,
    pub target: String,
    pub text: String,
    /// `![[note]]` or `![text](note)`, which shows the target inside the note
    pub embed: bool,
}

impl Link {
    /// The `links.kind` of the link
    pub fn stored_kind(&self) -> &'static str {
        if self.embed { "embed" } else { "link" }
    }
}

pub(crate) fn extract_links(body: &str) -> Vec<Link> {
    let fences = code_fence_ranges(body);
    let inline = inline_code_ranges(body, &fences);
    let mut protected = fences;
    protected.extend(inline);
    protected.sort_unstable_by_key(|r| r.start);

    let mut links = Vec::new();
    let mut i = 0;
    while i < body.len() {
        if !body.is_char_boundary(i) {
            i += 1;
            continue;
        }

        if contains_offset(&protected, i) {
            i += 1;
            continue;
        }

        if body[i..].starts_with("[[")
            && let Some((link, end)) = parse_wikilink(body, i)
        {
            links.push(link);
            i = end;
            continue;
        }

        if body[i..].starts_with("![") {
            let embed = if body[i + 1..].starts_with("[[") {
                parse_wikilink(body, i + 1)
            } else {
                parse_markdown_link(body, i + 1)
            };
            match embed {
                Some((mut link, end)) if names_note(&link.target) => {
                    link.embed = true;
                    links.push(link);
                    i = end;
                }
                _ => i += 2,
            }
            continue;
        }

        if body.as_bytes()[i] == b'['
            && let Some((link, end)) = parse_markdown_link(body, i)
        {
            links.push(link);
            i = end;
            continue;
        }

        i += 1;
    }

    links
}

fn parse_wikilink(body: &str, start: usize) -> Option<(Link, usize)> {
    let inner_start = start + 2;
    let rest = &body[inner_start..];
    let end_rel = rest.find("]]")?;
    let inner = &rest[..end_rel];
    if inner.contains('\n') || inner.is_empty() {
        return None;
    }

    let (target, text) = match inner.split_once('|') {
        Some((target, text)) => (target.trim(), text.trim()),
        None => (inner.trim(), inner.trim()),
    };

    if target.is_empty() {
        return None;
    }

    Some((
        Link {
            kind: LinkKind::Wiki,
            target: target.to_string(),
            text: text.to_string(),
            embed: false,
        },
        inner_start + end_rel + 2,
    ))
}

fn parse_markdown_link(body: &str, start: usize) -> Option<(Link, usize)> {
    let after_open = start + 1;
    let close_bracket = find_link_text_end(body, after_open)?;
    let text = &body[after_open..close_bracket];
    if text.contains('\n') {
        return None;
    }

    let after_text = close_bracket + 1;
    if !body[after_text..].starts_with('(') {
        return None;
    }

    let (target, end) = parse_destination(body, after_text + 1)?;
    if target.is_empty() {
        return None;
    }

    Some((
        Link {
            kind: LinkKind::Markdown,
            target,
            text: text.to_string(),
            embed: false,
        },
        end,
    ))
}

/// True when an embed names a note, false for an image or another file. A dot followed by spaces,
/// as in `v1.2 plan`, is part of a note name
pub(crate) fn names_note(target: &str) -> bool {
    if target.contains("://") || target.starts_with("mailto:") {
        return false;
    }

    let path = target.split('#').next().unwrap_or_default();
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => {
            ext.eq_ignore_ascii_case("md")
                || ext.is_empty()
                || ext.len() > 5
                || !ext.chars().all(|c| c.is_ascii_alphanumeric())
        }
        _ => true,
    }
}

fn find_link_text_end(body: &str, from: usize) -> Option<usize> {
    let bytes = body.as_bytes();
    let mut i = from;
    let mut depth = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            b'\n' => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

fn parse_destination(body: &str, from: usize) -> Option<(String, usize)> {
    let rest = body.get(from..)?;
    if rest.starts_with('<') {
        let end = rest.find('>')?;
        let target = rest[1..end].trim().to_string();
        let after = from + end + 1;
        let close = skip_title_and_close(body, after)?;
        return Some((target, close));
    }

    let bytes = rest.as_bytes();
    let mut i = 0;
    let mut depth = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    let dest = rest[..i].trim();
                    let (target, _) = dest.split_once([' ', '\t']).unwrap_or((dest, ""));
                    return Some((target.trim_matches('"').trim().to_string(), from + i + 1));
                }
            }
            b'\n' => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

fn skip_title_and_close(body: &str, from: usize) -> Option<usize> {
    let rest = body.get(from..)?;
    let trimmed_start = rest.len() - rest.trim_start().len();
    let at = from + trimmed_start;
    if body.as_bytes().get(at) == Some(&b')') {
        return Some(at + 1);
    }
    body[at..].find(')').map(|rel| at + rel + 1)
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;
    use std::time::Instant;

    use super::*;
    use crate::text::scan;

    #[test]
    fn extracts_wiki_and_markdown_links() {
        let body = "See [[path|text]] and [[name]] plus [site](https://example.com).";
        let links = extract_links(body);
        assert_eq!(
            links,
            vec![
                Link {
                    kind: LinkKind::Wiki,
                    target: "path".into(),
                    text: "text".into(),
                    embed: false,
                },
                Link {
                    kind: LinkKind::Wiki,
                    target: "name".into(),
                    text: "name".into(),
                    embed: false,
                },
                Link {
                    kind: LinkKind::Markdown,
                    target: "https://example.com".into(),
                    text: "site".into(),
                    embed: false,
                },
            ]
        );
    }

    #[test]
    fn skips_links_in_code() {
        let body = "ok [[keep]]\n\n```\n[[nope]]\n[also](https://nope.example)\n```\n\nand `[[inline]]`.\n";
        let links = extract_links(body);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target, "keep");
    }

    #[test]
    fn skips_images() {
        let body = "![alt](https://img.example) and [ok](https://ok.example)";
        let links = extract_links(body);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target, "https://ok.example");
    }

    #[test]
    fn embeds_of_notes_are_links_and_embeds_of_files_are_not() {
        let body =
            "![[Note#Heading]] ![[diagram.png]] ![sb](<page#header>) ![[v1.2 plan]] ![i](a.jpg)";
        let links = extract_links(body);
        let found: Vec<_> = links
            .iter()
            .map(|l| (l.kind, l.target.as_str(), l.embed))
            .collect();
        assert_eq!(
            found,
            vec![
                (LinkKind::Wiki, "Note#Heading", true),
                (LinkKind::Markdown, "page#header", true),
                (LinkKind::Wiki, "v1.2 plan", true),
            ]
        );
    }

    #[test]
    fn a_large_body_parses_in_linear_time() {
        let body = |sections: usize| {
            let mut body = String::new();
            for i in 0..sections {
                let _ = writeln!(body, "# H{i}\n```\n[[fenced]] #fenced\n```");
                for j in 0..3 {
                    let _ = write!(body, "`[[code{j}]]` ");
                }
                body.push_str("[[real]]\n");
                while body.len() < (i + 1) * 1000 {
                    body.push_str("filler text\n");
                }
            }
            body
        };
        // The best of three runs, so a busy machine slows both sizes and not just one
        let time = |body: &str| {
            (0..3)
                .map(|_| {
                    let started = Instant::now();
                    let links = extract_links(body);
                    let headings = scan::headings(body);
                    (started.elapsed(), links, headings)
                })
                .min_by_key(|(took, _, _)| *took)
                .expect("three runs")
        };
        let (small, _, _) = time(&body(750));
        let large = body(3_000);
        assert!(large.len() > 2_900_000);
        let (took, links, headings) = time(&large);
        // Four times the body is four times the work when linear and sixteen when quadratic
        assert!(
            took < small * 8,
            "750 sections {small:?}, 3000 sections {took:?}"
        );
        assert_eq!(links.len(), 3_000);
        assert!(links.iter().all(|l| l.target == "real"));
        assert_eq!(headings.len(), 3_000);
    }

    #[test]
    fn contains_offset_matches_a_linear_scan() {
        let ranges = vec![2..5, 7..8, 10..20];
        for offset in 0..25 {
            let naive = ranges.iter().any(|r| r.contains(&offset));
            assert_eq!(scan::contains_offset(&ranges, offset), naive, "{offset}");
        }
    }
}
