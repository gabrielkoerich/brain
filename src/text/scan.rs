use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Heading {
    pub offset: usize,
    pub level: u8,
    pub text: String,
}

pub(crate) fn lines_with_offsets(text: &str) -> impl Iterator<Item = (usize, &str, usize)> {
    let mut offset = 0;
    text.split_inclusive('\n').map(move |line| {
        let start = offset;
        offset += line.len();
        let content = line.trim_end_matches(['\n', '\r']);
        (start, content, line.len())
    })
}

pub(crate) fn code_fence_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut open: Option<(usize, char, usize)> = None;
    for (start, content, line_len) in lines_with_offsets(text) {
        if let Some((open_start, fence_char, fence_len)) = open {
            if is_closing_fence(content, fence_char, fence_len) {
                ranges.push(open_start..start + line_len);
                open = None;
            }
        } else if let Some((ch, n)) = opening_fence(content) {
            open = Some((start, ch, n));
        }
    }

    if let Some((open_start, _, _)) = open {
        ranges.push(open_start..text.len());
    }

    ranges
}

fn opening_fence(line: &str) -> Option<(char, usize)> {
    let rest = strip_fence_indent(line);
    let ch = rest.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }

    let n = rest.chars().take_while(|c| *c == ch).count();
    if n < 3 {
        return None;
    }

    let after = rest.get(n..)?;
    if ch == '`' && after.contains('`') {
        return None;
    }

    Some((ch, n))
}

fn is_closing_fence(line: &str, fence_char: char, fence_len: usize) -> bool {
    let rest = strip_fence_indent(line);

    let n = rest.chars().take_while(|c| *c == fence_char).count();
    if n < fence_len {
        return false;
    }

    rest.get(n..).is_some_and(|after| after.trim().is_empty())
}

fn strip_fence_indent(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && i < 3 && bytes[i] == b' ' {
        i += 1;
    }
    &line[i..]
}

/// `ranges` must be sorted by start and must not overlap
pub(crate) fn contains_offset(ranges: &[Range<usize>], offset: usize) -> bool {
    let after = ranges.partition_point(|r| r.start <= offset);
    after > 0 && offset < ranges[after - 1].end
}

pub(crate) fn headings(text: &str) -> Vec<Heading> {
    let fences = code_fence_ranges(text);
    let mut out = Vec::new();
    for (offset, line, _) in lines_with_offsets(text) {
        if contains_offset(&fences, offset) {
            continue;
        }

        if let Some((level, heading_text)) = parse_atx_heading(line) {
            out.push(Heading {
                offset,
                level,
                text: heading_text.to_string(),
            });
        }
    }

    out
}

pub(crate) fn parse_atx_heading(line: &str) -> Option<(u8, &str)> {
    let rest = strip_heading_indent(line);
    let hashes = rest.chars().take_while(|c| *c == '#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }

    let after = rest.get(hashes..)?;
    if !after.is_empty() && !after.starts_with([' ', '\t']) {
        return None;
    }

    let text = after.trim().trim_end_matches('#').trim();
    Some((u8::try_from(hashes).ok()?, text))
}

fn strip_heading_indent(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && i < 3 && bytes[i] == b' ' {
        i += 1;
    }
    &line[i..]
}

pub(crate) fn heading_path_at(headings: &[Heading], offset: usize) -> Vec<String> {
    let mut stack: Vec<&Heading> = Vec::new();
    for heading in headings {
        if heading.offset > offset {
            break;
        }

        while stack.last().is_some_and(|prev| prev.level >= heading.level) {
            stack.pop();
        }

        stack.push(heading);
    }

    stack.iter().map(|h| h.text.clone()).collect()
}

pub(crate) fn first_heading_text(text: &str) -> Option<String> {
    headings(text).into_iter().next().map(|h| h.text)
}

pub(crate) fn inline_code_ranges(text: &str, fences: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut i = 0;
    while i < text.len() {
        if !text.is_char_boundary(i) {
            i += 1;
            continue;
        }

        if contains_offset(fences, i) {
            i += 1;
            continue;
        }

        if text.as_bytes()[i] == b'`' {
            let n = count_char(text, i, '`');
            if let Some(end) = find_closing_backticks(text, i + n, n) {
                ranges.push(i..end);
                i = end;
                continue;
            }
        }

        i += 1;
    }

    ranges
}

fn count_char(text: &str, start: usize, ch: char) -> usize {
    text[start..].chars().take_while(|c| *c == ch).count()
}

fn find_closing_backticks(text: &str, from: usize, n: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        if !text.is_char_boundary(i) {
            i += 1;
            continue;
        }

        if bytes[i] == b'`' {
            let run = count_char(text, i, '`');
            if run == n {
                return Some(i + run);
            }
            i += run;
            continue;
        }

        if bytes[i] == b'\n' {
            return None;
        }

        i += 1;
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_headings_inside_fences() {
        let text = "# Real\n\n```\n# Fake\n```\n\n## Also real\n";
        let found = headings(text);
        assert_eq!(
            found
                .iter()
                .map(|h| (h.level, h.text.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, "Real"), (2, "Also real")]
        );
    }

    #[test]
    fn heading_path_nests_by_level() {
        let text = "# Top\n\n## Mid\n\n### Leaf\n\n## Other\n";
        let found = headings(text);
        let leaf = found.iter().find(|h| h.text == "Leaf").unwrap();
        assert_eq!(
            heading_path_at(&found, leaf.offset),
            vec!["Top", "Mid", "Leaf"]
        );
        let other = found.iter().find(|h| h.text == "Other").unwrap();
        assert_eq!(heading_path_at(&found, other.offset), vec!["Top", "Other"]);
    }
}
