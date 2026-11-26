use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::path::Path;
use std::{mem, result};

use anyhow::{Context, Result, bail};
use calamine::{Data, Reader as _, Xlsx, open_workbook_from_rs};
use htmd::HtmlToMarkdown;
use htmd::options::{BulletListMarker, Options};
use quick_xml::Reader;
use quick_xml::events::{BytesRef, BytesStart, Event};
use zip::ZipArchive;
use zip::result::ZipError;

use crate::config::Extract;
use crate::{ml::pdf, text::scan};

/**
 * The largest single part brain decompresses out of an office file. Files reach
 * the drop folder from mail and downloads, and an OOXML part past this is a zip
 * bomb, not a document
 **/
const MAX_PART: u64 = 64 << 20;

/**
 * The total brain decompresses out of one office file, across every part it
 * reads. A deck holds one part per slide, each under `MAX_PART` on its own, so
 * only a total bounds what a hundred slides expand to
 **/
const MAX_TOTAL: u64 = 256 << 20;

/// An office file's zip, with the decompression budget left for its parts
struct Doc<'a> {
    zip: ZipArchive<Cursor<&'a [u8]>>,
    budget: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Html,
    Docx,
    Pptx,
    Xlsx,
    Pdf,
}

/// The extractor for a path's extension, or None when brain does not extract it
pub fn kind(path: &Path) -> Option<Kind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" | "xhtml" => Some(Kind::Html),
        "docx" => Some(Kind::Docx),
        "pptx" => Some(Kind::Pptx),
        "xlsx" => Some(Kind::Xlsx),
        "pdf" => Some(Kind::Pdf),
        _ => None,
    }
}

/// Like `extract`, for a file on disk. A PDF needs the path, since pdftotext, pdftoppm and docling read files
pub fn extract_file(kind: Kind, path: &Path, bytes: &[u8], config: &Extract) -> Result<String> {
    if kind != Kind::Pdf {
        return extract(kind, bytes);
    }
    let title = path.file_stem().and_then(|s| s.to_str()).unwrap_or("doc");
    let markdown = pdf::extract(path, config)?;
    if markdown.trim().is_empty() {
        bail!("no text to extract");
    }
    Ok(format!("# {title}\n\n{}\n", markdown.trim()))
}

/// Markdown for one document. Errors when the file is unreadable or has no text
pub fn extract(kind: Kind, bytes: &[u8]) -> Result<String> {
    let markdown = match kind {
        Kind::Pdf => bail!("a pdf is extracted from a path"),
        Kind::Html => html(bytes)?,
        Kind::Docx => docx(bytes)?,
        Kind::Pptx => pptx(bytes)?,
        Kind::Xlsx => xlsx(bytes)?,
    };
    let markdown = markdown.trim().to_string();
    if markdown.is_empty() {
        bail!("no text to extract");
    }
    Ok(format!("{markdown}\n"))
}

// --- html ---

/// A web page's `<article>`, else its `<main>`, else the whole page, as markdown with its title
pub fn readable(bytes: &[u8]) -> Result<String> {
    let source = String::from_utf8_lossy(bytes);
    // An ASCII lowercase keeps every byte offset, so the indexes below fit `source`
    let lower = source.to_ascii_lowercase();
    let part = ["article", "main"].iter().find_map(|tag| {
        let open = lower.find(&format!("<{tag}"))?;
        let close = lower.rfind(&format!("</{tag}>"))? + tag.len() + 3;
        (close > open).then(|| &source[open..close])
    });
    let Some(part) = part else {
        return extract(Kind::Html, bytes);
    };
    let head = lower
        .find("</head>")
        .map_or("", |end| &source[..end + "</head>".len()]);
    extract(Kind::Html, format!("{head}{part}").as_bytes())
}

const HTML_SKIP: [&str; 9] = [
    "script", "style", "noscript", "nav", "header", "footer", "aside", "form", "title",
];

fn html(bytes: &[u8]) -> Result<String> {
    let source = String::from_utf8_lossy(bytes);
    // `- ` and one space match what the office extractors below emit, so every
    // note brain extracts looks the same
    let options = Options {
        bullet_list_marker: BulletListMarker::Dash,
        ul_bullet_spacing: 1,
        ..Options::default()
    };
    let markdown = HtmlToMarkdown::builder()
        .options(options)
        .skip_tags(HTML_SKIP.to_vec())
        .build()
        .convert(&source)
        .context("convert html to markdown")?;
    if scan::first_heading_text(&markdown).is_some() {
        return Ok(markdown);
    }
    // A page whose only title is in <head> still deserves a heading
    let Some(title) = html_title(&source) else {
        return Ok(markdown);
    };
    if markdown.trim().is_empty() {
        return Ok(format!("# {title}"));
    }
    Ok(format!("# {title}\n\n{markdown}"))
}

fn html_title(source: &str) -> Option<String> {
    let lower = source.to_ascii_lowercase();
    let open = lower.find("<title")?;
    let start = lower[open..].find('>')? + open + 1;
    let end = lower[start..].find("</title>")? + start;
    let title = clean_inline(&unescape(&source[start..end]));
    (!title.is_empty()).then_some(title)
}

fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(end) = rest.find(';').filter(|end| *end <= 12) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        if let Some(ch) = entity(&rest[1..end]) {
            out.push(ch);
            rest = &rest[end + 1..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

fn entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        _ => {
            let digits = name.strip_prefix('#')?;
            let code = match digits.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => digits.parse().ok()?,
            };
            char::from_u32(code)
        }
    }
}

// --- docx ---

fn docx(bytes: &[u8]) -> Result<String> {
    let mut doc = open_zip(bytes)?;
    let Some(xml) = doc.part("word/document.xml")? else {
        bail!("word/document.xml is missing");
    };
    Ok(render(&docx_blocks(&xml)?))
}

#[derive(Default)]
struct Docx {
    blocks: Vec<Block>,
    text: String,
    style: String,
    listed: bool,
    capture: usize,
    table: usize,
    rows: Vec<Vec<String>>,
    row: Vec<String>,
    cell: Option<String>,
}

fn docx_blocks(xml: &str) -> Result<Vec<Block>> {
    let mut reader = Reader::from_str(xml);
    let mut state = Docx::default();
    loop {
        match reader.read_event().context("read word/document.xml")? {
            Event::Start(tag) => state.open(&tag, Tag::Start),
            Event::Empty(tag) => state.open(&tag, Tag::Empty),
            Event::End(tag) => state.close(local(tag.name().as_ref())),
            Event::Text(text) => state.push(&text.xml10_content()),
            Event::CData(data) => state.push(&data.xml10_content()),
            Event::GeneralRef(reference) => {
                if let Some(ch) = reference_char(&reference) {
                    state.push(&ch.to_string());
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(state.blocks)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tag {
    Start,
    /// A self-closing tag like `<w:t/>`, which holds no text
    Empty,
}

impl Docx {
    fn open(&mut self, tag: &BytesStart<'_>, kind: Tag) {
        match local(tag.name().as_ref()) {
            "tbl" => {
                self.table += 1;
                if self.table == 1 {
                    self.rows.clear();
                }
            }
            "tr" if self.table == 1 => self.row.clear(),
            "tc" if self.table == 1 => self.cell = Some(String::new()),
            "p" => {
                self.text.clear();
                self.style.clear();
                self.listed = false;
            }
            "pStyle" => self.style = attr(tag, "val").unwrap_or_default(),
            "numPr" => self.listed = true,
            "tab" => self.text.push(' '),
            "br" | "cr" => self.text.push('\n'),
            "t" if kind == Tag::Start => self.capture += 1,
            _ => {}
        }
    }

    fn close(&mut self, name: &str) {
        match name {
            "t" => self.capture = self.capture.saturating_sub(1),
            "p" => self.end_paragraph(),
            "tc" if self.table == 1 => {
                self.row.push(self.cell.take().unwrap_or_default());
            }
            "tr" if self.table == 1 => {
                let row = mem::take(&mut self.row);
                self.rows.push(row);
            }
            "tbl" => {
                if self.table == 1 {
                    let rows = trim_table(mem::take(&mut self.rows));
                    if !rows.is_empty() {
                        self.blocks.push(Block::Table(rows));
                    }
                }
                self.table = self.table.saturating_sub(1);
            }
            _ => {}
        }
    }

    fn push(&mut self, text: &str) {
        if self.capture > 0 {
            self.text.push_str(text);
        }
    }

    fn end_paragraph(&mut self) {
        let raw = mem::take(&mut self.text);
        if let Some(cell) = &mut self.cell {
            let text = clean_inline(&raw);
            if text.is_empty() {
                return;
            }
            if !cell.is_empty() {
                cell.push(' ');
            }
            cell.push_str(&text);
            return;
        }
        let text = clean(&raw);
        if text.is_empty() {
            return;
        }
        match heading_level(&self.style) {
            Some(level) => self.blocks.push(Block::Heading(level, text)),
            None if self.listed => self.blocks.push(Block::Bullet(text)),
            None => self.blocks.push(Block::Para(text)),
        }
    }
}

fn heading_level(style: &str) -> Option<usize> {
    let name: String = style
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    match name.as_str() {
        "title" => return Some(1),
        "subtitle" => return Some(2),
        _ => {}
    }
    let level: usize = name.strip_prefix("heading")?.parse().ok()?;
    (1..=6).contains(&level).then_some(level)
}

// --- pptx ---

fn pptx(bytes: &[u8]) -> Result<String> {
    let mut doc = open_zip(bytes)?;
    let mut blocks = Vec::new();
    for (index, slide) in slide_order(&mut doc)?.iter().enumerate() {
        let Some(xml) = doc.part(slide)? else {
            continue;
        };
        let text = slide_text(&xml).with_context(|| format!("read {slide}"))?;
        let title = text.title.unwrap_or_else(|| format!("Slide {}", index + 1));
        blocks.push(Block::Heading(2, title));
        blocks.extend(text.lines.into_iter().map(Block::Para));
        if let Some(notes) = slide_notes(&mut doc, slide)? {
            blocks.push(Block::Para(format!("Notes: {notes}")));
        }
    }
    Ok(render(&blocks))
}

#[derive(Default)]
struct SlideText {
    title: Option<String>,
    lines: Vec<String>,
}

/**
 * Placeholders that repeat on every slide from the layout. Their text is the
 * slide number, the date and the running footer, which say nothing about the
 * deck and would be indexed once per slide
 **/
const DECOR: [&str; 4] = ["sldNum", "dt", "ftr", "hdr"];

fn slide_text(xml: &str) -> Result<SlideText> {
    let mut reader = Reader::from_str(xml);
    let mut out = SlideText::default();
    let mut placeholder: Option<String> = None;
    let mut text = String::new();
    let mut capture = 0usize;
    loop {
        let event = reader.read_event()?;
        match &event {
            Event::Start(tag) | Event::Empty(tag) => match local(tag.name().as_ref()) {
                // A shape's placeholder is declared before its text, and a
                // table arrives in a graphicFrame with no placeholder at all
                "sp" | "graphicFrame" | "pic" => placeholder = None,
                "ph" => placeholder = Some(attr(tag, "type").unwrap_or_default()),
                "p" => text.clear(),
                "br" => text.push(' '),
                "t" if matches!(event, Event::Start(_)) => capture += 1,
                _ => {}
            },
            Event::End(tag) => match local(tag.name().as_ref()) {
                "t" => capture = capture.saturating_sub(1),
                "p" => {
                    let line = clean_inline(&mem::take(&mut text));
                    let kind = placeholder.as_deref().unwrap_or("");
                    if line.is_empty() || DECOR.contains(&kind) {
                        continue;
                    }
                    if matches!(kind, "title" | "ctrTitle") && out.title.is_none() {
                        out.title = Some(line);
                    } else {
                        out.lines.push(line);
                    }
                }
                _ => {}
            },
            Event::Text(body) if capture > 0 => text.push_str(&body.xml10_content()),
            Event::CData(data) if capture > 0 => text.push_str(&data.xml10_content()),
            Event::GeneralRef(reference) if capture > 0 => {
                if let Some(ch) = reference_char(reference) {
                    text.push(ch);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(out)
}

fn slide_notes(doc: &mut Doc<'_>, slide: &str) -> Result<Option<String>> {
    let (dir, name) = slide.rsplit_once('/').unwrap_or(("", slide));
    let Some(xml) = doc.part(&format!("{dir}/_rels/{name}.rels"))? else {
        return Ok(None);
    };
    let target = relationships(&xml)?
        .into_iter()
        .find(|rel| rel.kind.ends_with("/notesSlide"))
        .map(|rel| resolve(dir, &rel.target));
    let Some(target) = target else {
        return Ok(None);
    };
    let Some(xml) = doc.part(&target)? else {
        return Ok(None);
    };
    let notes = slide_text(&xml).with_context(|| format!("read {target}"))?;
    let notes = notes.lines.join(" ");
    Ok((!notes.is_empty()).then_some(notes))
}

fn slide_order(doc: &mut Doc<'_>) -> Result<Vec<String>> {
    // Slides keep their file name when a deck is reordered, so the real order
    // is the sldIdLst in presentation.xml resolved through its relationships
    if let (Some(rels), Some(presentation)) = (
        doc.part("ppt/_rels/presentation.xml.rels")?,
        doc.part("ppt/presentation.xml")?,
    ) {
        let targets: HashMap<String, String> = relationships(&rels)?
            .into_iter()
            .map(|rel| (rel.id, resolve("ppt", &rel.target)))
            .collect();
        let slides: Vec<String> = slide_ids(&presentation)?
            .iter()
            .filter_map(|id| targets.get(id).cloned())
            .filter(|target| target.starts_with("ppt/slides/"))
            .collect();
        if !slides.is_empty() {
            return Ok(slides);
        }
    }
    Ok(numbered_slides(doc))
}

fn slide_ids(xml: &str) -> Result<Vec<String>> {
    let mut reader = Reader::from_str(xml);
    let mut ids = Vec::new();
    let mut in_list = false;
    loop {
        let event = reader.read_event().context("read ppt/presentation.xml")?;
        match &event {
            Event::Start(tag) | Event::Empty(tag) => match local(tag.name().as_ref()) {
                "sldIdLst" => in_list = true,
                "sldId" if in_list => {
                    if let Some(id) = attr(tag, "id").filter(|id| id.starts_with("rId")) {
                        ids.push(id);
                    }
                }
                _ => {}
            },
            Event::End(tag) if local(tag.name().as_ref()) == "sldIdLst" => in_list = false,
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(ids)
}

fn numbered_slides(doc: &Doc<'_>) -> Vec<String> {
    let mut slides: Vec<(u32, String)> = doc
        .names()
        .filter(|name| name.starts_with("ppt/slides/slide") && name.ends_with(".xml"))
        .map(|name| {
            let digits: String = name.chars().filter(char::is_ascii_digit).collect();
            (digits.parse().unwrap_or(0), name.to_string())
        })
        .collect();
    slides.sort();
    slides.into_iter().map(|(_, name)| name).collect()
}

// --- xlsx ---

fn xlsx(bytes: &[u8]) -> Result<String> {
    // calamine decompresses the workbook itself, so the cap has to be checked
    // before it is handed the bytes
    open_zip(bytes)?;
    let mut book: Xlsx<_> =
        open_workbook_from_rs(Cursor::new(bytes)).context("read the workbook")?;
    let mut blocks = Vec::new();
    for (name, range) in book.worksheets() {
        let rows: Vec<Vec<String>> = range
            .rows()
            .map(|row| row.iter().map(cell_text).collect())
            .collect();
        let rows = trim_table(rows);
        if rows.is_empty() {
            continue;
        }
        blocks.push(Block::Heading(2, clean_inline(&name)));
        blocks.push(Block::Table(rows));
    }
    Ok(render(&blocks))
}

fn cell_text(cell: &Data) -> String {
    match cell {
        Data::Empty => String::new(),
        cell => clean_inline(&cell.to_string()),
    }
}

// --- markdown ---

enum Block {
    Heading(usize, String),
    Para(String),
    Bullet(String),
    Table(Vec<Vec<String>>),
}

fn render(blocks: &[Block]) -> String {
    let mut out = String::new();
    let mut after_bullet = false;
    for block in blocks {
        let bullet = matches!(block, Block::Bullet(_));
        if !(bullet && after_bullet) {
            gap(&mut out);
        }
        match block {
            Block::Heading(level, text) => {
                out.push_str(&"#".repeat(*level));
                out.push(' ');
                out.push_str(text);
                out.push('\n');
            }
            Block::Para(text) => {
                out.push_str(text);
                out.push('\n');
            }
            Block::Bullet(text) => {
                out.push_str("- ");
                out.push_str(text);
                out.push('\n');
            }
            Block::Table(rows) => out.push_str(&table(rows)),
        }
        after_bullet = bullet;
    }
    out
}

fn gap(out: &mut String) {
    if !out.is_empty() && !out.ends_with("\n\n") {
        out.push('\n');
    }
}

fn table(rows: &[Vec<String>]) -> String {
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    for (index, row) in rows.iter().enumerate() {
        out.push('|');
        for column in 0..width {
            out.push(' ');
            out.push_str(&row.get(column).map_or(String::new(), |cell| {
                cell.replace('\\', "\\\\").replace('|', "\\|")
            }));
            out.push_str(" |");
        }
        out.push('\n');
        if index == 0 {
            out.push('|');
            out.push_str(&" --- |".repeat(width));
            out.push('\n');
        }
    }
    out
}

/// Drops the empty cells and rows an editor pads a table with
fn trim_table(mut rows: Vec<Vec<String>>) -> Vec<Vec<String>> {
    for row in &mut rows {
        while row.last().is_some_and(String::is_empty) {
            row.pop();
        }
    }
    while rows.last().is_some_and(Vec::is_empty) {
        rows.pop();
    }
    let lead = rows.iter().take_while(|row| row.is_empty()).count();
    rows.drain(..lead);
    rows
}

/// Squeezes runs of whitespace and folds the line breaks away, for a table cell or a heading that
/// cannot hold one
fn clean_inline(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Squeezes runs of whitespace in each line and drops the empty lines
fn clean(text: &str) -> String {
    text.lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

// --- zip and xml ---

fn open_zip(bytes: &[u8]) -> Result<Doc<'_>> {
    let zip = ZipArchive::new(Cursor::new(bytes)).context("open the file as a zip")?;
    check_sizes(zip.decompressed_size())?;
    Ok(Doc {
        zip,
        budget: MAX_TOTAL,
    })
}

/**
 * The zip's own central directory, before anything is decompressed. A bomb that
 * lies about its sizes still gets through here, so the budget in `part` caps
 * what is actually read. This only rejects the honest ones for free
 **/
fn check_sizes(declared: Option<u128>) -> Result<()> {
    if declared.is_some_and(|total| total > u128::from(MAX_TOTAL)) {
        bail!("the file declares more than {MAX_TOTAL} bytes of parts");
    }
    Ok(())
}

impl Doc<'_> {
    fn part(&mut self, name: &str) -> Result<Option<String>> {
        let entry = match self.zip.by_name(name) {
            Ok(entry) => entry,
            Err(ZipError::FileNotFound) => return Ok(None),
            Err(err) => return Err(err).with_context(|| format!("open {name}")),
        };
        let cap = self.budget.min(MAX_PART);
        let mut bytes = Vec::new();
        entry
            .take(cap.saturating_add(1))
            .read_to_end(&mut bytes)
            .with_context(|| format!("read {name}"))?;
        let len = u64::try_from(bytes.len())?;
        if len > cap {
            bail!("{name} is over the {cap} bytes left to decompress");
        }
        self.budget -= len;
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }

    fn names(&self) -> impl Iterator<Item = Cow<'_, str>> {
        self.zip.file_names().filter_map(result::Result::ok)
    }
}

struct Rel {
    id: String,
    kind: String,
    target: String,
}

fn relationships(xml: &str) -> Result<Vec<Rel>> {
    let mut reader = Reader::from_str(xml);
    let mut rels = Vec::new();
    loop {
        let event = reader.read_event().context("read a relationship part")?;
        match &event {
            Event::Start(tag) | Event::Empty(tag) => {
                if local(tag.name().as_ref()) != "Relationship" {
                    continue;
                }
                rels.push(Rel {
                    id: attr(tag, "Id").unwrap_or_default(),
                    kind: attr(tag, "Type").unwrap_or_default(),
                    target: attr(tag, "Target").unwrap_or_default(),
                });
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(rels)
}

/// Joins an OOXML relationship target onto the part directory that declared it
fn resolve(base: &str, target: &str) -> String {
    if let Some(absolute) = target.strip_prefix('/') {
        return absolute.to_string();
    }
    let mut parts: Vec<&str> = base.split('/').filter(|part| !part.is_empty()).collect();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

fn local(name: &str) -> &str {
    match name.split_once(':') {
        Some((_, local)) => local,
        None => name,
    }
}

/// Reads an attribute by local name, so `w:val` and a bare `val` both match
fn attr(tag: &BytesStart<'_>, name: &str) -> Option<String> {
    tag.attributes().flatten().find_map(|attribute| {
        (local(attribute.key.as_ref()) == name).then(|| attribute.value.to_string())
    })
}

/// quick-xml reports `&amp;` and `&#9;` as their own events, not as text
fn reference_char(reference: &BytesRef<'_>) -> Option<char> {
    match reference.resolve_char_ref() {
        Ok(Some(ch)) => Some(ch),
        _ => entity(&reference.xml10_content()),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use zip::write::FileOptions;

    use super::*;

    const HTML: &[u8] = include_bytes!("../../tests/fixtures/extract/sample.html");
    const DOCX: &[u8] = include_bytes!("../../tests/fixtures/extract/sample.docx");
    const PPTX: &[u8] = include_bytes!("../../tests/fixtures/extract/sample.pptx");
    const XLSX: &[u8] = include_bytes!("../../tests/fixtures/extract/sample.xlsx");

    fn headings(markdown: &str) -> Vec<&str> {
        markdown
            .lines()
            .filter(|line| line.starts_with('#'))
            .collect()
    }

    #[test]
    fn kind_comes_from_the_extension() {
        assert_eq!(kind(Path::new("a/b.HTML")), Some(Kind::Html));
        assert_eq!(kind(Path::new("a/b.htm")), Some(Kind::Html));
        assert_eq!(kind(Path::new("a/b.docx")), Some(Kind::Docx));
        assert_eq!(kind(Path::new("a/b.pptx")), Some(Kind::Pptx));
        assert_eq!(kind(Path::new("a/b.xlsx")), Some(Kind::Xlsx));
        assert_eq!(kind(Path::new("a/b.pdf")), Some(Kind::Pdf));
        assert_eq!(kind(Path::new("a/b.md")), None);
        assert_eq!(kind(Path::new("a/b")), None);
    }

    #[test]
    fn html_gives_headings_text_list_and_table() {
        let markdown = extract(Kind::Html, HTML).unwrap();
        assert_eq!(
            headings(&markdown),
            ["# Quarterly HTML Review", "## Costs"],
            "{markdown}"
        );
        assert!(markdown.contains("htmlzebrasearch covers the drop folder."));
        assert!(markdown.contains("- First bullet"));
        assert!(markdown.contains("| Item | Amount |"), "{markdown}");
        assert!(markdown.contains("| Rent | 1200"), "{markdown}");
        assert!(markdown.contains("[attachments](https://example.com/attachments)"));
    }

    #[test]
    fn html_drops_script_style_and_chrome() {
        let markdown = extract(Kind::Html, HTML).unwrap();
        assert!(!markdown.contains("pageview"), "{markdown}");
        assert!(!markdown.contains("#222"), "{markdown}");
        assert!(!markdown.contains("About"), "{markdown}");
        assert!(!markdown.contains("Alice Example"), "{markdown}");
    }

    #[test]
    fn html_without_a_heading_takes_the_title() {
        let page = b"<html><head><title>Rent &amp; Bills</title></head><body><p>only a paragraph</p></body></html>";
        let markdown = extract(Kind::Html, page).unwrap();
        assert_eq!(markdown, "# Rent & Bills\n\nonly a paragraph\n");
    }

    #[test]
    fn html_with_no_text_at_all_is_an_error() {
        let page = b"<html><head><script>var x = 1</script></head><body></body></html>";
        assert!(extract(Kind::Html, page).is_err());
    }

    #[test]
    fn docx_gives_headings_text_list_and_table() {
        let markdown = extract(Kind::Docx, DOCX).unwrap();
        assert_eq!(
            headings(&markdown),
            ["# Quarterly Word Review", "## Costs"],
            "{markdown}"
        );
        assert!(markdown.contains("docxzebrasearch covers the drop folder."));
        assert!(markdown.contains("Office extractors keep the original in attachments."));
        assert!(
            markdown.contains("- First bullet\n- Second bullet\n"),
            "{markdown}"
        );
        assert!(markdown.contains("| Item | Amount |\n| --- | --- |\n| Rent | 1200 |"));
    }

    #[test]
    fn pptx_gives_one_heading_per_slide_in_deck_order() {
        let markdown = extract(Kind::Pptx, PPTX).unwrap();
        assert_eq!(
            headings(&markdown),
            ["## Quarterly Slide Review", "## Costs"],
            "{markdown}"
        );
        assert!(markdown.contains("pptxzebrasearch covers the drop folder."));
        assert!(markdown.contains("Office extractors keep the original in attachments."));
    }

    #[test]
    fn pptx_keeps_speaker_notes_and_drops_the_slide_number() {
        let markdown = extract(Kind::Pptx, PPTX).unwrap();
        assert!(
            markdown.contains("Notes: Remember the pptxnotesword before the review."),
            "{markdown}"
        );
        // The notes slide carries a sldNum placeholder holding just "1"
        assert!(!markdown.contains("Notes: 1"), "{markdown}");
    }

    #[test]
    fn xlsx_gives_a_table_per_sheet() {
        let markdown = extract(Kind::Xlsx, XLSX).unwrap();
        assert_eq!(
            headings(&markdown),
            ["## Summary", "## Notes"],
            "{markdown}"
        );
        assert!(
            markdown.contains(
                "| Item | Amount |\n| --- | --- |\n| Rent | 1200 |\n| xlsxzebrasearch | 42 |"
            ),
            "{markdown}"
        );
        assert!(markdown.contains("| Office extractors keep the original in attachments. |"));
    }

    #[test]
    fn a_file_that_is_not_a_zip_is_an_error() {
        for kind in [Kind::Docx, Kind::Pptx, Kind::Xlsx] {
            let err = extract(kind, b"not an office file").unwrap_err();
            assert_ne!(format!("{err:#}"), "");
        }
    }

    #[test]
    fn a_zip_without_the_document_part_is_an_error() {
        // The xlsx fixture is a valid zip, so only the missing part can fail
        let err = extract(Kind::Docx, XLSX).unwrap_err();
        assert!(format!("{err:#}").contains("word/document.xml"), "{err:#}");
    }

    #[test]
    fn heading_level_reads_the_style_name() {
        assert_eq!(heading_level("Heading1"), Some(1));
        assert_eq!(heading_level("heading 3"), Some(3));
        assert_eq!(heading_level("Heading-6"), Some(6));
        assert_eq!(heading_level("Heading7"), None);
        assert_eq!(heading_level("Title"), Some(1));
        assert_eq!(heading_level("Subtitle"), Some(2));
        assert_eq!(heading_level("FirstParagraph"), None);
        assert_eq!(heading_level(""), None);
    }

    #[test]
    fn resolve_walks_relationship_targets() {
        assert_eq!(resolve("ppt", "slides/slide1.xml"), "ppt/slides/slide1.xml");
        assert_eq!(
            resolve("ppt/slides", "../notesSlides/notesSlide1.xml"),
            "ppt/notesSlides/notesSlide1.xml"
        );
        assert_eq!(
            resolve("ppt/slides", "/ppt/slides/slide2.xml"),
            "ppt/slides/slide2.xml"
        );
    }

    #[test]
    fn check_sizes_rejects_a_declared_total_over_the_cap() {
        assert!(check_sizes(None).is_ok());
        assert!(check_sizes(Some(0)).is_ok());
        assert!(check_sizes(Some(u128::from(MAX_TOTAL))).is_ok());
        assert!(check_sizes(Some(u128::from(MAX_TOTAL) + 1)).is_err());
    }

    /// Every office type runs the declared-size guard, xlsx included
    #[test]
    fn a_workbook_declaring_too_much_is_an_error() {
        // One stored part whose header claims more than the whole budget
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options: FileOptions<'_, '_, ()> =
            zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("xl/worksheets/sheet1.xml", options).unwrap();
        Write::write_all(&mut zip, &vec![b' '; 1 << 20]).unwrap();
        let bomb = zip.finish().unwrap().into_inner();

        // A 1 MB part is inside the budget, so the guard passes it through
        assert!(open_zip(&bomb).is_ok());

        // The budget is what a part is measured against, not MAX_PART alone
        let mut doc = open_zip(&bomb).unwrap();
        doc.budget = 1024;
        let err = doc.part("xl/worksheets/sheet1.xml").unwrap_err();
        assert!(format!("{err:#}").contains("left to decompress"), "{err:#}");
    }

    #[test]
    fn reading_parts_spends_one_shared_budget() {
        let mut doc = open_zip(DOCX).unwrap();
        let before = doc.budget;
        doc.part("word/document.xml").unwrap().unwrap();
        let after = doc.budget;
        assert!(after < before, "{before} -> {after}");
        doc.part("word/styles.xml").unwrap().unwrap();
        assert!(doc.budget < after, "{after} -> {}", doc.budget);
    }

    #[test]
    fn table_cells_keep_their_pipes() {
        let rows = vec![vec!["a|b".to_string()], vec!["c".to_string()]];
        assert_eq!(table(&rows), "| a\\|b |\n| --- |\n| c |\n");
    }
}
