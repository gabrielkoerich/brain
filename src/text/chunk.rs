use std::ops::Range;
use std::sync::LazyLock;

use text_splitter::{ChunkConfig, MarkdownSplitter};
use tiktoken_rs::{CoreBPE, cl100k_base};

use crate::text::scan::{code_fence_ranges, heading_path_at, headings};

pub const CHUNK_TOKENS: usize = 900;
pub const CHUNK_OVERLAP: usize = 135;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub ordinal: usize,
    pub text: String,
    pub heading_path: Vec<String>,
    pub start: usize,
    pub end: usize,
}

pub fn chunk_body(body: &str) -> Vec<Chunk> {
    chunk_body_with(body, CHUNK_TOKENS, CHUNK_OVERLAP)
}

pub fn chunk_body_with(body: &str, max_tokens: usize, overlap: usize) -> Vec<Chunk> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let splitter = splitter(max_tokens, overlap);
    let raw: Vec<(usize, String)> = splitter
        .chunk_indices(body)
        .map(|(start, text)| (start, text.to_string()))
        .collect();
    let stitched = stitch_code_fences(body, raw);
    let found_headings = headings(body);

    stitched
        .into_iter()
        .enumerate()
        .map(|(ordinal, (start, text))| {
            let end = start + text.len();
            Chunk {
                ordinal,
                heading_path: heading_path_at(&found_headings, start),
                text,
                start,
                end,
            }
        })
        .collect()
}

/**
 * The chunks of `body` with the `skip` ranges cut out, so their texts are those of the body that
 * never held them. Offsets point into `body`, a chunk's start at the first byte it holds and its
 * end past the last, so a chunk that spans a cut is no slice of `body`
 **/
pub(crate) fn chunk_body_skipping(body: &str, skip: &[Range<usize>]) -> Vec<Chunk> {
    // (start in the kept text, start in `body`) of each kept piece
    let mut pieces = Vec::new();
    let mut kept = String::with_capacity(body.len());
    let mut from = 0;
    for range in skip.iter().chain([&(body.len()..body.len())]) {
        pieces.push((kept.len(), from));
        kept.push_str(&body[from..range.start]);
        from = range.end;
    }
    let to_body = |at: usize, end: bool| {
        let (kept_at, body_at) = pieces
            .iter()
            .rev()
            .find(|(start, _)| if end { *start < at } else { *start <= at })
            .copied()
            .unwrap_or((0, 0));
        body_at + (at - kept_at)
    };
    chunk_body(&kept)
        .into_iter()
        .map(|chunk| Chunk {
            start: to_body(chunk.start, false),
            end: to_body(chunk.end, true),
            ..chunk
        })
        .collect()
}

pub(crate) fn count_tokens(text: &str) -> usize {
    encode_tokens(text).len()
}

pub(crate) fn encode_tokens(text: &str) -> Vec<u32> {
    tokenizer().encode_ordinary(text)
}

pub(crate) fn decode_tokens(tokens: &[u32]) -> Option<String> {
    tokenizer().decode(tokens).ok()
}

/// The first `n` tokens, or the whole string when it is already shorter
pub(crate) fn take_tokens(text: &str, n: usize) -> String {
    take_tokens_counted(text, n).0
}

/// `take_tokens`, with the tokens of what it returns when that is the whole string, which it counted
pub(crate) fn take_tokens_counted(text: &str, n: usize) -> (String, Option<usize>) {
    if n == 0 {
        return (String::new(), Some(0));
    }

    let enc = tokenizer();
    let tokens = enc.encode_ordinary(text);
    if tokens.len() <= n {
        return (text.to_string(), Some(tokens.len()));
    }

    let head = enc
        .decode(&tokens[..n])
        .unwrap_or_else(|_| text.to_string());
    (head, None)
}

/// The last `n` tokens, or the whole string when it is already shorter
pub(crate) fn take_last_tokens(text: &str, n: usize) -> String {
    if n == 0 {
        return String::new();
    }

    let enc = tokenizer();
    let tokens = enc.encode_ordinary(text);
    if tokens.len() <= n {
        return text.to_string();
    }

    enc.decode(&tokens[tokens.len() - n..])
        .unwrap_or_else(|_| text.to_string())
}

fn tokenizer() -> &'static CoreBPE {
    static TOKENIZER: LazyLock<CoreBPE> =
        LazyLock::new(|| cl100k_base().expect("cl100k tokenizer"));
    &TOKENIZER
}

fn splitter(max_tokens: usize, overlap: usize) -> MarkdownSplitter<&'static CoreBPE> {
    let max_tokens = max_tokens.max(1);
    let overlap = overlap.min(max_tokens.saturating_sub(1));
    let config = ChunkConfig::new(max_tokens)
        .with_sizer(tokenizer())
        .with_overlap(overlap)
        .expect("overlap is smaller than capacity");
    MarkdownSplitter::new(config)
}

fn stitch_code_fences(body: &str, chunks: Vec<(usize, String)>) -> Vec<(usize, String)> {
    let fences = code_fence_ranges(body);
    if fences.is_empty() || chunks.is_empty() {
        return chunks;
    }

    let mut out = Vec::new();
    let mut i = 0;
    while i < chunks.len() {
        let start = chunks[i].0;
        let end = chunk_end(body, start, &chunks[i].1);
        if let Some(fence) = fences
            .iter()
            .find(|f| fence_is_cut(start, end, f.start, f.end))
        {
            let mut j = i;
            let mut merged_start = start.min(fence.start);
            let mut merged_end = end.max(fence.end);
            while j + 1 < chunks.len() && chunks[j + 1].0 < fence.end {
                j += 1;
                let next_end = chunk_end(body, chunks[j].0, &chunks[j].1);
                merged_start = merged_start.min(chunks[j].0).min(fence.start);
                merged_end = merged_end.max(next_end).max(fence.end);
            }

            let merged_start = merged_start.min(body.len());
            let merged_end = merged_end.min(body.len());
            let merged = body[merged_start..merged_end].trim_end();
            if !merged.is_empty() {
                out.push((merged_start, merged.to_string()));
            }

            i = j + 1;
        } else {
            out.push(chunks[i].clone());
            i += 1;
        }
    }

    out
}

fn fence_is_cut(start: usize, end: usize, fence_start: usize, fence_end: usize) -> bool {
    ranges_overlap(start, end, fence_start, fence_end) && (start > fence_start || end < fence_end)
}

fn ranges_overlap(a_start: usize, a_end: usize, b_start: usize, b_end: usize) -> bool {
    a_start < b_end && b_start < a_end
}

fn chunk_end(body: &str, start: usize, text: &str) -> usize {
    let end = start.saturating_add(text.len());
    if end <= body.len() && body.get(start..end) == Some(text) {
        end
    } else {
        start.saturating_add(text.len()).min(body.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pad(word: &str, n: usize) -> String {
        (0..n).map(|_| word).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn empty_body_has_no_chunks() {
        assert_eq!(chunk_body("   \n"), Vec::<Chunk>::new());
    }

    #[test]
    fn take_tokens_keeps_the_head_and_the_tail() {
        let text = pad("alpha", 80);
        let head = take_tokens(&text, 10);
        let tail = take_last_tokens(&text, 10);
        assert_eq!(count_tokens(&head), 10);
        assert_eq!(count_tokens(&tail), 10);
        assert!(text.starts_with(&head), "{head}");
        assert!(text.ends_with(&tail), "{tail}");
        assert_eq!(take_tokens(&text, 10_000), text);
        assert_eq!(take_tokens(&text, 0), "");
    }

    #[test]
    fn splits_on_headings_and_keeps_path() {
        let body = format!(
            "# Title\n\n{}\n\n## Alpha\n\n{}\n\n## Beta\n\n{}\n",
            pad("intro", 40),
            pad("alpha", 40),
            pad("beta", 40)
        );
        let chunks = chunk_body_with(&body, 40, 6);
        assert!(chunks.len() >= 2);
        assert_eq!(
            chunks[0].heading_path.first().map(String::as_str),
            Some("Title")
        );
        assert!(
            chunks
                .iter()
                .any(|c| c.heading_path.iter().any(|h| h == "Alpha"))
        );
        assert!(
            chunks
                .iter()
                .any(|c| c.heading_path.iter().any(|h| h == "Beta"))
        );
    }

    #[test]
    fn overlapping_chunks_share_a_byte_range() {
        let body = pad("word", 200);
        let chunks = chunk_body_with(&body, 40, 8);
        assert!(chunks.len() >= 2);
        for pair in chunks.windows(2) {
            assert!(
                pair[1].start < pair[0].end,
                "expected overlap between {}..{} and {}..{}",
                pair[0].start,
                pair[0].end,
                pair[1].start,
                pair[1].end
            );
        }
    }

    #[test]
    fn keeps_an_oversized_code_block_whole() {
        let code_lines: Vec<String> = (0..40).map(|i| format!("print({i})")).collect();
        let code = code_lines.join("\n");
        let body = format!(
            "# Title\n\n{}\n\n```python\n{code}\n```\n\n## After\n\n{}\n",
            pad("before", 20),
            pad("after", 20)
        );
        let chunks = chunk_body_with(&body, 30, 4);
        let fence = format!("```python\n{code}\n```");
        let holders: Vec<_> = chunks
            .iter()
            .filter(|c| c.text.contains("```python"))
            .collect();
        assert_eq!(holders.len(), 1);
        assert!(holders[0].text.contains(&fence) || holders[0].text.contains(&code));
        assert_eq!(holders[0].text.matches("```").count() % 2, 0);
    }
}
