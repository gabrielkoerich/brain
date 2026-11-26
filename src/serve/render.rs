use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, LinkType, Options, Parser, Tag, TagEnd};
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use serde_yaml::Value as Yaml;

use crate::config::Config;
use crate::read::query::Output;
use crate::store::acl::Access;
use crate::store::catalog::{Snapshot, join_rel, percent_decode};
use crate::store::errors::BadQuery;
use crate::store::index::path_project;
use crate::store::sqlite::{Db, open_reader};
use crate::text::calc::{Calc, LineKind, Rates};
use crate::text::props::{PropType, Types};
use crate::text::section::{self, slugify};
use crate::{
    LinkKind, clock,
    read::query,
    store::catalog,
    text::{frontmatter, links, meta, props},
    vault::edit,
};

/// Turns the targets a note links to into UI addresses
pub trait Links {
    /// The id of the doc a link names, when it exists and the viewer can read it
    fn doc(&self, target: &str, kind: LinkKind) -> Option<String>;
    /// The `/ui/files/` address of a file in a source the viewer can read
    fn file(&self, target: &str, kind: LinkKind) -> Option<String>;
    /// Where a missing wikilink target can be created, when the viewer may write beside the note
    fn create(&self, _target: &str) -> Option<String> {
        None
    }
    /// The calculator for the note's `calc` blocks, with rates when the viewer's host has them
    fn calc(&self) -> Calc {
        Calc::new()
    }
    /// The note an embed names, when it exists and the viewer can read it
    fn note(&self, _target: &str, _kind: LinkKind) -> Option<Embed> {
        None
    }
    /// The same links, resolved from the note at `from`, for the text of an embed
    fn at<'b>(&'b self, _from: &str) -> Box<dyn Links + 'b> {
        Box::new(NoLinks)
    }
    /// The path of the note the links resolve from
    #[expect(
        clippy::unnecessary_literal_bound,
        reason = "the implementations return a path they own"
    )]
    fn from(&self) -> &str {
        ""
    }
    /// True when the viewer may give the note's blocks ids, so each block carries its index
    fn blocks(&self) -> bool {
        false
    }
    /// The type of each frontmatter key, for the properties table
    fn types(&self) -> Types {
        Types::new()
    }
    /// The rows of a `query` block under the viewer's grants, None where blocks do not run
    fn query(&self, _text: &str) -> Option<anyhow::Result<Output>> {
        None
    }
}

/// A note shown inside another
pub struct Embed {
    pub id: String,
    pub path: String,
    pub title: String,
    /// The whole file, with its frontmatter
    pub text: String,
}

/// How deep embeds nest. A note embedded deeper shows as a link
pub const EMBED_DEPTH: usize = 3;

/// No link resolves, for text that has no doc behind it
pub struct NoLinks;

impl Links for NoLinks {
    fn doc(&self, _: &str, _: LinkKind) -> Option<String> {
        None
    }

    fn file(&self, _: &str, _: LinkKind) -> Option<String> {
        None
    }
}

/// Resolves links the way the index does, then keeps only targets the viewer can read
pub struct DocLinks<'a> {
    config: &'a Config,
    access: &'a Access,
    from: String,
    snapshot: Arc<Snapshot>,
    index: Option<Connection>,
    personal: Option<Connection>,
}

impl<'a> DocLinks<'a> {
    pub fn new(config: &'a Config, access: &'a Access, from: &str) -> anyhow::Result<Self> {
        let open = |opens: bool, path: PathBuf| -> anyhow::Result<Option<Connection>> {
            Ok(if opens {
                Some(open_reader(&path)?)
            } else {
                None
            })
        };
        Ok(Self {
            config,
            access,
            from: from.to_string(),
            snapshot: catalog::read(config)?,
            index: open(access.opens_index(), config.index_db())?,
            personal: open(access.opens_personal(), config.personal_db())?,
        })
    }
}

impl DocLinks<'_> {
    /// The readable doc a link from `from` names, with its path and title
    fn find(&self, from: &str, target: &str, kind: LinkKind) -> Option<(String, String, String)> {
        if climbs_out(from, target) {
            return None;
        }

        let (db, id) = self.snapshot.resolve_from(from, target, kind)?;
        let conn = match db {
            Db::Index => self.index.as_ref(),
            Db::Personal => self.personal.as_ref(),
        }?;
        let (scope, project, path, title): (String, Option<String>, String, String) = conn
            .query_row(
                "SELECT scope, project, path, title FROM docs WHERE id = ?",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .ok()??;
        self.access
            .allows_row(&scope, project.as_deref())
            .then(|| (format!("{}:{id}", db.as_str()), path, title))
    }

    fn note_from(&self, from: &str, target: &str, kind: LinkKind) -> Option<Embed> {
        let (id, path, title) = self.find(from, target, kind)?;
        let (name, rel) = path.split_once('/')?;
        let file = self.config.source_named(name)?.path.join(rel);
        let text = fs::read_to_string(file).ok()?;
        Some(Embed {
            id,
            path,
            title,
            text,
        })
    }

    fn file_from(&self, from: &str, target: &str, kind: LinkKind) -> Option<String> {
        if climbs_out(from, target) {
            return None;
        }

        let target = percent_decode(target);
        let mut tries = Vec::new();
        tries.extend(join_rel(from, &target));
        // An embed like ![[diagram.png]] may also name a file from the root of its source
        if kind == LinkKind::Wiki
            && let Some((source, _)) = from.split_once('/')
        {
            tries.extend(join_rel(&format!("{source}/x"), &target));
        }
        tries.into_iter().find_map(|path| {
            let (name, rel) = path.split_once('/')?;
            readable_file(self.config, self.access, name, rel)?;
            Some(format!("/ui/files/{}", path_enc(&path)))
        })
    }

    fn create_from(&self, from: &str, target: &str) -> Option<String> {
        if !edit::writable(self.config, self.access, from) {
            return None;
        }

        let dir = from.rsplit_once('/').map(|(dir, _)| dir)?;
        let name = target.rsplit('/').next()?.trim().trim_end_matches(".md");
        if name.is_empty() {
            return None;
        }

        Some(format!("/ui/new?dir={}&name={}", encode(dir), encode(name)))
    }
}

impl Links for DocLinks<'_> {
    fn calc(&self) -> Calc {
        rates_calc(&self.config.data_dir)
    }

    fn types(&self) -> Types {
        self.snapshot
            .types(self.config, self.access)
            .unwrap_or_else(|err| {
                eprintln!("property types: {err:#}");
                Types::new()
            })
    }

    fn doc(&self, target: &str, kind: LinkKind) -> Option<String> {
        self.find(&self.from, target, kind).map(|(id, _, _)| id)
    }

    fn file(&self, target: &str, kind: LinkKind) -> Option<String> {
        self.file_from(&self.from, target, kind)
    }

    fn create(&self, target: &str) -> Option<String> {
        self.create_from(&self.from, target)
    }

    fn note(&self, target: &str, kind: LinkKind) -> Option<Embed> {
        self.note_from(&self.from, target, kind)
    }

    fn at<'b>(&'b self, from: &str) -> Box<dyn Links + 'b> {
        Box::new(DocLinksAt {
            base: self,
            from: from.to_string(),
        })
    }

    fn from(&self) -> &str {
        &self.from
    }

    fn blocks(&self) -> bool {
        edit::writable(self.config, self.access, &self.from)
    }

    fn query(&self, text: &str) -> Option<anyhow::Result<Output>> {
        let host = Some(self.from.as_str()).filter(|from| !from.is_empty());
        Some(query::run(self.config, self.access, text, host))
    }
}

/// The links of a note embedded in the page, which resolve from the embedded note
struct DocLinksAt<'b> {
    base: &'b DocLinks<'b>,
    from: String,
}

impl Links for DocLinksAt<'_> {
    fn calc(&self) -> Calc {
        self.base.calc()
    }

    fn types(&self) -> Types {
        self.base.types()
    }

    fn doc(&self, target: &str, kind: LinkKind) -> Option<String> {
        self.base
            .find(&self.from, target, kind)
            .map(|(id, _, _)| id)
    }

    fn file(&self, target: &str, kind: LinkKind) -> Option<String> {
        self.base.file_from(&self.from, target, kind)
    }

    fn create(&self, target: &str) -> Option<String> {
        self.base.create_from(&self.from, target)
    }

    fn note(&self, target: &str, kind: LinkKind) -> Option<Embed> {
        self.base.note_from(&self.from, target, kind)
    }

    fn at<'c>(&'c self, from: &str) -> Box<dyn Links + 'c> {
        self.base.at(from)
    }

    fn query(&self, text: &str) -> Option<anyhow::Result<Output>> {
        Some(query::run(
            self.base.config,
            self.base.access,
            text,
            Some(&self.from),
        ))
    }

    fn from(&self) -> &str {
        &self.from
    }
}

type RatesCache = HashMap<PathBuf, ((SystemTime, u64), Option<Rates>)>;

/// A calculator with the rates in `<data_dir>/rates.json`. The parsed file is cached by its
/// modification time and size, so a new file is picked up and an unchanged one is not read again.
/// A missing or invalid file gives a calculator with no rates
pub fn rates_calc(data_dir: &Path) -> Calc {
    static CACHE: Mutex<Option<RatesCache>> = Mutex::new(None);
    let path = data_dir.join("rates.json");
    let mut guard = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    let cache = guard.get_or_insert_with(HashMap::new);
    let stamp = fs::metadata(&path)
        .and_then(|meta| Ok((meta.modified()?, meta.len())))
        .ok();
    let rates = match stamp {
        None => {
            cache.remove(&path);
            None
        }
        Some(stamp) => match cache.get(&path) {
            Some((seen, rates)) if *seen == stamp => rates.clone(),
            _ => {
                let rates = Rates::load(&path).ok();
                cache.insert(path, (stamp, rates.clone()));
                rates
            }
        },
    };
    drop(guard);
    Calc::with_rates(rates, clock::now_secs())
}

/// The file at `rel` in source `name`, when it sits inside the source and the viewer may read it.
/// The scope and project come from the source and the path, as for a note without frontmatter
pub fn readable_file(config: &Config, access: &Access, name: &str, rel: &str) -> Option<PathBuf> {
    let source = config.source_named(name)?;
    if rel
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return None;
    }

    let file = source.path.join(rel);
    let scope = source.scope_for(&file);
    if !access.allows_row(scope.as_str(), path_project(&source, rel).as_deref()) {
        return None;
    }

    // A symlink must not lead out of the source
    let root = source.path.canonicalize().ok()?;
    let real = file.canonicalize().ok()?;
    (real.starts_with(&root) && real.is_file()).then_some(real)
}

/// Content type of a file the UI serves, None for any file that is not an image
pub fn image_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        _ => return None,
    })
}

/// The frontmatter as a typed table, then the body as HTML
pub fn note(content: &str, links: &dyn Links) -> String {
    match frontmatter::split_raw(content) {
        Some((yaml, body)) => format!(
            "{}{}",
            properties(yaml, &links.types(), links),
            markdown(body, links)
        ),
        None => markdown(content, links),
    }
}

/// Percent-encodes a query value, keeping `/` readable
pub(crate) fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(char::from(b));
            }
            _ => _ = write!(out, "%{b:02X}"),
        }
    }
    out
}

/// True when a `..` in `target` climbs above the root of the source the note at `from` sits in
fn climbs_out(from: &str, target: &str) -> bool {
    let target = percent_decode(target);
    let path = target.split('#').next().unwrap_or_default();
    // The first part of `from` names the source and the last one the file
    let mut depth = from.split('/').count().saturating_sub(2);
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => match depth.checked_sub(1) {
                Some(up) => depth = up,
                None => return true,
            },
            _ => depth += 1,
        }
    }
    false
}

/// The longest start of `source` within `max` chars that ends at a block or list item, and whether
/// it cut. A first block longer than `max` is cut at a space outside any link
pub fn cut(source: &str, max: usize) -> (&str, bool) {
    let limit = source
        .char_indices()
        .nth(max)
        .map_or(source.len(), |(at, _)| at);
    if limit == source.len() {
        return (source, false);
    }

    let mut block = 0;
    let mut inline = 0;
    let mut links = 0_usize;
    for (event, range) in Parser::new_ext(source, options()).into_offset_iter() {
        if range.start >= limit {
            break;
        }

        let fits = range.end <= limit;
        match event {
            Event::Start(Tag::Link { .. } | Tag::Image { .. }) => links += 1,
            Event::End(TagEnd::Link | TagEnd::Image) => {
                links = links.saturating_sub(1);
                if fits && links == 0 {
                    inline = range.end;
                }
            }
            // A heading is no place to stop, the text under it would be cut away
            Event::End(
                TagEnd::Paragraph
                | TagEnd::BlockQuote(_)
                | TagEnd::CodeBlock
                | TagEnd::HtmlBlock
                | TagEnd::List(_)
                | TagEnd::Item
                | TagEnd::Table,
            ) if fits => block = range.end,
            Event::Text(_) | Event::Code(_) if links == 0 && fits => inline = range.end,
            Event::Text(_) if links == 0 => {
                if let Some(space) = source[range.start..limit].rfind(char::is_whitespace) {
                    inline = range.start + space;
                }
            }
            _ => {}
        }
    }
    let at = if block > 0 { block } else { inline };
    (source[..at].trim_end(), true)
}

pub fn frontmatter(yaml: &str) -> String {
    properties(yaml, &Types::new(), &NoLinks)
}

/// Each key with its value shown by its type. A key with no known type takes the type of its value
pub fn properties(yaml: &str, types: &Types, links: &dyn Links) -> String {
    match property_rows(yaml, types, links, &[]) {
        None => format!("<pre class=\"fm\">{}</pre>", esc(yaml.trim())),
        Some(rows) if rows.is_empty() => String::new(),
        Some(rows) => format!("<table class=\"fm\"><tbody>{rows}</tbody></table>"),
    }
}

/// The `<tr>` rows of `properties` without the keys in `skip`, and `None` when the YAML is not a map
pub fn property_rows(
    yaml: &str,
    types: &Types,
    links: &dyn Links,
    skip: &[&str],
) -> Option<String> {
    let Ok(Yaml::Mapping(map)) = serde_yaml::from_str::<Yaml>(yaml) else {
        return None;
    };

    let mut out = String::new();
    for (key, value) in &map {
        let key = scalar(key);
        if skip.contains(&key.as_str()) {
            continue;
        }

        let value = props::json_of(value);
        let kind = types
            .get(&key)
            .copied()
            .or_else(|| props::value_type(&key, &value));
        let _ = write!(
            out,
            "<tr><th>{}</th><td>{}</td></tr>",
            esc(&key),
            property(kind, &value, links)
        );
    }
    Some(out)
}

/// One property value as HTML. A value that does not fit its type shows as text
pub fn property(kind: Option<PropType>, value: &serde_json::Value, links: &dyn Links) -> String {
    match (kind, value) {
        (_, Value::Null) => String::new(),
        (Some(PropType::Tags), _) => {
            let tags: Vec<String> = match value {
                Value::Array(items) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
                Value::String(s) => s.split(',').map(str::to_string).collect(),
                _ => Vec::new(),
            };
            let items: Vec<String> = tags
                .iter()
                .filter_map(|tag| meta::normalize_tag(tag))
                .map(|tag| {
                    format!(
                        "<li><a class=\"tag\" href=\"/ui/tags/{}\">#{}</a></li>",
                        esc(&path_enc(&tag)),
                        esc(&tag)
                    )
                })
                .collect();
            format!("<ul class=\"items\">{}</ul>", items.concat())
        }
        (Some(PropType::List), _) if wikilink(value).is_none() => {
            let items: Vec<String> = match value {
                Value::Array(items) => items.iter().collect::<Vec<_>>(),
                other => vec![other],
            }
            .into_iter()
            .map(|item| format!("<li>{}</li>", text_value(item, links)))
            .collect();
            format!("<ul class=\"items\">{}</ul>", items.concat())
        }
        (Some(PropType::Number), Value::Number(n)) => format!("<span class=\"num\">{n}</span>"),
        (Some(PropType::Checkbox), Value::Bool(flag)) => format!(
            "<input type=\"checkbox\" disabled{}>",
            if *flag { " checked" } else { "" }
        ),
        (Some(PropType::Date | PropType::Datetime), Value::String(s)) => match human_date(s) {
            Some(shown) => format!(
                "<time datetime=\"{}\">{}</time>",
                esc(s.trim()),
                esc(&shown)
            ),
            None => esc(s),
        },
        _ => text_value(value, links),
    }
}

/// `[[target]]` or `[[target|text]]` as a string, or as YAML reads it unquoted: a list in a list
fn wikilink(value: &serde_json::Value) -> Option<(String, String)> {
    let inner = match value {
        Value::String(s) => s.trim().strip_prefix("[[")?.strip_suffix("]]")?.to_string(),
        Value::Array(outer) if outer.len() == 1 => match &outer[0] {
            Value::Array(inner) if inner.len() == 1 => inner[0].as_str()?.to_string(),
            _ => return None,
        },
        _ => return None,
    };
    let (target, text) = inner.split_once('|').unwrap_or((&inner, &inner));
    let target = target.trim();
    (!target.is_empty()).then(|| (target.to_string(), text.trim().to_string()))
}

fn text_value(value: &serde_json::Value, links: &dyn Links) -> String {
    if let Some((target, text)) = wikilink(value) {
        let path = target.split('#').next().unwrap_or_default();
        return match links.doc(path, LinkKind::Wiki) {
            Some(id) => format!(
                "<a class=\"wiki\" href=\"/ui/docs/{}\">{}</a>",
                esc(&url_attr(&id)),
                esc(&text)
            ),
            None => format!(
                "<span class=\"broken\" title=\"Broken link: no note you can read matches {}\">{}</span>",
                esc(&target),
                esc(&text)
            ),
        };
    }
    match value {
        Value::String(s) if is_web(s.trim()) => format!(
            "<a class=\"ext\" href=\"{}\" rel=\"noopener noreferrer\">{}</a>",
            url_attr(s.trim()),
            esc(s.trim())
        ),
        Value::String(s) => esc(s),
        Value::Array(items) => items
            .iter()
            .map(|item| text_value(item, links))
            .collect::<Vec<_>>()
            .join(", "),
        Value::Null => String::new(),
        other => esc(&other.to_string()),
    }
}

/// `2026-10-31` as `31 Oct 2026`, with the time after it for a datetime
fn human_date(s: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let s = s.trim();
    let date = s.get(..10)?;
    let mut parts = date.split('-');
    let year = parts.next()?;
    let month: usize = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    let name = MONTHS.get(month.checked_sub(1)?)?;
    let mut out = format!("{day} {name} {year}");
    if let Some(time) = s.get(11..16) {
        out.push(' ');
        out.push_str(time);
    }
    Some(out)
}

fn scalar(value: &Yaml) -> String {
    match value {
        Yaml::Null => String::new(),
        Yaml::Bool(b) => b.to_string(),
        Yaml::Number(n) => n.to_string(),
        Yaml::String(s) => s.clone(),
        Yaml::Sequence(items) => items.iter().map(scalar).collect::<Vec<_>>().join(", "),
        other => serde_yaml::to_string(other)
            .unwrap_or_default()
            .trim()
            .to_string(),
    }
}

/// One heading of a note, with the id `markdown` gives it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heading {
    pub level: u8,
    pub id: String,
    pub text: String,
}

/// The headings of a note body, with the same ids the rendered page carries
pub fn headings(source: &str) -> Vec<Heading> {
    Writer::new(source, &NoLinks, Nest::default()).headings()
}

fn options() -> Options {
    section::options()
}

/// Markdown to HTML. Raw HTML in the source comes out as text, never as markup
pub fn markdown(source: &str, links: &dyn Links) -> String {
    let stack = Some(links.from())
        .filter(|from| !from.is_empty())
        .map(str::to_string)
        .into_iter()
        .collect();
    let nest = Nest {
        stack,
        top: true,
        blocks: links.blocks(),
        ..Nest::default()
    };
    render(source, links, nest)
}

fn render(source: &str, links: &dyn Links, nest: Nest) -> String {
    let mut w = Writer::new(source, links, nest);
    for (i, block) in section::blocks(source).into_iter().enumerate() {
        w.blocks.insert(block.range.start, (i, block.id));
        w.hide.extend(block.id_range);
    }
    for (event, range) in Parser::new_ext(source, options()).into_offset_iter() {
        w.range = range;
        w.event(event);
    }
    w.out
}

/// Where a rendering sits among embeds
#[derive(Default)]
struct Nest {
    /// The path of the page's note and of each note embedded around this one
    stack: Vec<String>,
    /// How many embeds hold this one
    depth: usize,
    /// The page's own note, whose headings and blocks get ids and copy-link targets
    top: bool,
    /// The embedded note's address, which its `#heading` links point at
    href: Option<String>,
    /// Each block of the page's note carries its index, for a copy-link button that adds an id
    blocks: bool,
}

struct Writer<'a> {
    out: String,
    source: &'a str,
    links: &'a dyn Links,
    nest: Nest,
    /// The source range of the event being written
    range: Range<usize>,
    /// Each block's index and `^id` by where it starts
    blocks: HashMap<usize, (usize, Option<String>)>,
    /// The ` ^id` texts, which do not show
    hide: Vec<Range<usize>>,
    /// The open paragraph: where its tag starts and where its text starts
    para: Option<(usize, usize)>,
    slugs: HashMap<String, usize>,
    /// Where the open heading's tag goes, and its text so far
    heading: Option<(usize, String)>,
    /// The open image: whether it is an embed, where it points and its alt text so far
    image: Option<(bool, String, String)>,
    /// The closing tag of each open link
    anchors: Vec<&'static str>,
    aligns: Vec<Alignment>,
    cell: usize,
    in_head: bool,
    /// One context for every `calc` block of the note, made at the first one
    calc: Option<Calc>,
    /// The text of the open `calc` block
    calc_block: Option<String>,
    /// The text of the open `query` block
    query_block: Option<String>,
}

impl<'a> Writer<'a> {
    fn new(source: &'a str, links: &'a dyn Links, nest: Nest) -> Self {
        Writer {
            out: String::with_capacity(source.len() * 3 / 2),
            source,
            links,
            nest,
            range: 0..0,
            blocks: HashMap::new(),
            hide: Vec::new(),
            para: None,
            slugs: HashMap::new(),
            heading: None,
            image: None,
            anchors: Vec::new(),
            aligns: Vec::new(),
            cell: 0,
            in_head: false,
            calc: None,
            calc_block: None,
            query_block: None,
        }
    }

    fn headings(mut self) -> Vec<Heading> {
        let mut out = Vec::new();
        let mut level = 0;
        for event in Parser::new_ext(self.source, options()) {
            match event {
                Event::Start(Tag::Heading { level: at, .. }) => {
                    #[expect(
                        clippy::as_conversions,
                        reason = "HeadingLevel is a fieldless enum from 1 to 6"
                    )]
                    let at = at as u8;
                    level = at;
                    self.heading = Some((0, String::new()));
                }
                Event::End(TagEnd::Heading(_)) => {
                    let (_, text) = self.heading.take().unwrap_or_default();
                    let id = self.slug(&text);
                    out.push(Heading {
                        level,
                        id,
                        text: text.trim().to_string(),
                    });
                }
                Event::Text(text) | Event::Code(text) => self.heading_text(&text),
                _ => {}
            }
        }
        out
    }

    fn event(&mut self, event: Event<'_>) {
        if let Some((_, _, alt)) = &mut self.image {
            match event {
                Event::End(TagEnd::Image) => {}
                Event::Text(text) | Event::Code(text) => {
                    alt.push_str(&text);
                    return;
                }
                _ => return,
            }
        }

        if let Some(block) = &mut self.calc_block {
            match event {
                Event::End(TagEnd::CodeBlock) => self.calc_end(),
                Event::Text(text) => block.push_str(&text),
                _ => {}
            }
            return;
        }

        if let Some(block) = &mut self.query_block {
            match event {
                Event::End(TagEnd::CodeBlock) => self.query_end(),
                Event::Text(text) => block.push_str(&text),
                _ => {}
            }
            return;
        }

        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => {
                let shown = self.visible(&text).to_string();
                self.text(&shown);
            }
            Event::Code(text) => {
                self.heading_text(&text);
                let _ = write!(self.out, "<code>{}</code>", esc(&text));
            }
            Event::Html(text)
            | Event::InlineHtml(text)
            | Event::InlineMath(text)
            | Event::DisplayMath(text) => self.text(&text),
            Event::SoftBreak => self.out.push('\n'),
            Event::HardBreak => self.out.push_str("<br>\n"),
            Event::Rule => self.out.push_str("<hr>\n"),
            Event::TaskListMarker(done) => self.out.push_str(if done {
                "<input type=\"checkbox\" disabled checked> "
            } else {
                "<input type=\"checkbox\" disabled> "
            }),
            Event::FootnoteReference(name) => self.text(&format!("[^{name}]")),
        }
    }

    /// Each line of the block with its result beside it. The editor's script builds the same markup
    fn calc_end(&mut self) {
        let block = self.calc_block.take().unwrap_or_default();
        let lines = self
            .calc
            .get_or_insert_with(|| self.links.calc())
            .eval_block(&block);
        self.out
            .push_str("<pre class=\"calc\"><code class=\"language-calc\">");
        for line in lines {
            let _ = write!(
                self.out,
                "<span class=\"line\"><span class=\"expr\">{}</span>",
                esc(&line.source)
            );
            if let Some(output) = &line.output {
                // An error is cut to fit, so its title holds all of it
                let attrs = match line.kind {
                    LineKind::Error => {
                        format!("class=\"error\" title=\"{}\"", esc(output))
                    }
                    _ => "class=\"value\"".to_string(),
                };
                let _ = write!(self.out, "<output {attrs}>{}</output>", esc(output));
            }
            if let Some(date) = &line.rate_date {
                let (class, label) = if line.stale {
                    ("rate stale", format!("rates {date}, stale"))
                } else {
                    ("rate", format!("rates {date}"))
                };
                let _ = write!(self.out, "<span class=\"{class}\">{}</span>", esc(&label));
            }
            self.out.push_str("</span>");
        }
        self.out.push_str("</code></pre>\n");
    }

    /// The block's rows as tables, or its error in place of them
    fn query_end(&mut self) {
        let block = self.query_block.take().unwrap_or_default();
        let code = format!(
            "<pre><code class=\"language-query\">{}</code></pre>\n",
            esc(&block)
        );
        match self.links.query(&block) {
            None => self.out.push_str(&code),
            Some(Ok(out)) => self.out.push_str(&query_html(&out, self.links)),
            Some(Err(err)) => {
                let message = match err.downcast_ref::<BadQuery>() {
                    Some(bad) => bad.to_string(),
                    None => format!("{err:#}"),
                };
                let _ = write!(
                    self.out,
                    "<div class=\"query-error\" role=\"alert\"><strong>query:</strong> {}</div>\n{code}",
                    esc(&message)
                );
            }
        }
    }

    fn text(&mut self, text: &str) {
        self.heading_text(text);
        self.out.push_str(&esc(text));
    }

    /// The text without a ` ^id` it ends with
    fn visible<'t>(&self, text: &'t str) -> &'t str {
        let range = &self.range;
        if self.source.get(range.clone()) != Some(text) {
            return text;
        }

        match self
            .hide
            .iter()
            .find(|hide| hide.start < range.end && hide.end > range.start)
        {
            Some(hide) => &text[..hide.start.saturating_sub(range.start)],
            None => text,
        }
    }

    /// The id and copy-link index of the block that starts here, on the page's own note
    fn block_attrs(&self) -> String {
        if !self.nest.top {
            return String::new();
        }

        let Some((index, id)) = self.blocks.get(&self.range.start) else {
            return String::new();
        };
        let mut attrs = String::new();
        if let Some(id) = id {
            let _ = write!(attrs, " id=\"^{}\"", esc(id));
        }
        if self.nest.blocks {
            let _ = write!(attrs, " data-block=\"{index}\"");
        }
        attrs
    }

    /// Ends the open paragraph before an embed, which is a block. True when one was open
    fn break_para(&mut self) -> bool {
        let Some((tag_at, text_at)) = self.para.take() else {
            return false;
        };
        if self.out[text_at..].trim().is_empty() {
            self.out.truncate(tag_at);
        } else {
            self.out.push_str("</p>\n");
        }
        true
    }

    fn open_para(&mut self, attrs: &str) {
        let tag_at = self.out.len();
        let _ = write!(self.out, "<p{attrs}>");
        self.para = Some((tag_at, self.out.len()));
    }

    fn anchor(fragment: Option<&str>) -> String {
        let Some(fragment) = fragment else {
            return String::new();
        };
        let fragment = percent_decode(fragment);
        match fragment.strip_prefix('^') {
            Some(id) if section::valid_id(id) => format!("#^{id}"),
            _ => {
                let last = fragment.rsplit('#').next().unwrap_or_default();
                format!("#{}", url_attr(&slugify(last)))
            }
        }
    }

    fn heading_text(&mut self, text: &str) {
        if let Some((_, heading)) = &mut self.heading {
            heading.push_str(text);
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                let attrs = self.block_attrs();
                self.open_para(&attrs);
            }
            Tag::Heading { .. } => self.heading = Some((self.out.len(), String::new())),
            Tag::BlockQuote(_) => self.out.push_str("<blockquote>\n"),
            Tag::CodeBlock(CodeBlockKind::Fenced(info))
                if info.split_whitespace().next() == Some("calc") =>
            {
                self.calc_block = Some(String::new());
            }
            Tag::CodeBlock(CodeBlockKind::Fenced(info))
                if info.split_whitespace().next() == Some("query") =>
            {
                self.query_block = Some(String::new());
            }
            Tag::CodeBlock(CodeBlockKind::Fenced(lang)) => {
                let lang = lang.split([' ', ',']).next().unwrap_or_default();
                if lang.is_empty() {
                    self.out.push_str("<pre><code>");
                } else {
                    let _ = write!(self.out, "<pre><code class=\"language-{}\">", esc(lang));
                }
            }
            Tag::CodeBlock(CodeBlockKind::Indented) => self.out.push_str("<pre><code>"),
            Tag::List(Some(1)) => self.out.push_str("<ol>\n"),
            Tag::List(Some(start)) => _ = writeln!(self.out, "<ol start=\"{start}\">"),
            Tag::List(None) => self.out.push_str("<ul>\n"),
            Tag::Item => {
                let attrs = self.block_attrs();
                let _ = write!(self.out, "<li{attrs}>");
            }
            Tag::Table(aligns) => {
                self.aligns = aligns;
                self.out.push_str("<div class=\"scroll\"><table>");
            }
            Tag::TableHead => {
                self.in_head = true;
                self.cell = 0;
                self.out.push_str("<thead><tr>");
            }
            Tag::TableRow => {
                self.cell = 0;
                self.out.push_str("<tr>");
            }
            Tag::TableCell => {
                let cell = if self.in_head { "th" } else { "td" };
                let align = match self.aligns.get(self.cell) {
                    Some(Alignment::Left) => " style=\"text-align:left\"",
                    Some(Alignment::Center) => " style=\"text-align:center\"",
                    Some(Alignment::Right) => " style=\"text-align:right\"",
                    _ => "",
                };
                let _ = write!(self.out, "<{cell}{align}>");
            }
            Tag::Emphasis => self.out.push_str("<em>"),
            Tag::Strong => self.out.push_str("<strong>"),
            Tag::Strikethrough => self.out.push_str("<del>"),
            Tag::Superscript => self.out.push_str("<sup>"),
            Tag::Subscript => self.out.push_str("<sub>"),
            Tag::Link {
                link_type,
                dest_url,
                title,
                ..
            } => self.link(link_type, &dest_url, &title),
            Tag::Image {
                link_type,
                dest_url,
                ..
            } => {
                let wiki = matches!(link_type, LinkType::WikiLink { .. });
                self.image = Some((wiki, dest_url.to_string(), String::new()));
            }
            Tag::HtmlBlock
            | Tag::FootnoteDefinition(_)
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
            | Tag::MetadataBlock(_) => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => match self.para.take() {
                Some((tag_at, text_at)) if self.out[text_at..].trim().is_empty() => {
                    self.out.truncate(tag_at);
                }
                _ => self.out.push_str("</p>\n"),
            },
            TagEnd::Heading(level) => {
                let (at, text) = self.heading.take().unwrap_or_default();
                if !self.nest.top {
                    // An embedded heading gets no id, the page's own headings own them
                    self.out.insert_str(at, &format!("<{level}>"));
                    let _ = writeln!(self.out, "</{level}>");
                    return;
                }

                let id = self.slug(&text);
                self.out
                    .insert_str(at, &format!("<{level} id=\"{}\">", esc(&id)));
                let _ = writeln!(
                    self.out,
                    "<a class=\"anchor\" href=\"#{}\" aria-label=\"link to this heading\">#</a></{level}>",
                    esc(&id)
                );
            }
            TagEnd::BlockQuote(_) => self.out.push_str("</blockquote>\n"),
            TagEnd::CodeBlock => self.out.push_str("</code></pre>\n"),
            TagEnd::List(true) => self.out.push_str("</ol>\n"),
            TagEnd::List(false) => self.out.push_str("</ul>\n"),
            TagEnd::Item => self.out.push_str("</li>\n"),
            TagEnd::Table => self.out.push_str("</tbody></table></div>\n"),
            TagEnd::TableHead => {
                self.in_head = false;
                self.out.push_str("</tr></thead><tbody>");
            }
            TagEnd::TableRow => self.out.push_str("</tr>"),
            TagEnd::TableCell => {
                self.out
                    .push_str(if self.in_head { "</th>" } else { "</td>" });
                self.cell += 1;
            }
            TagEnd::Emphasis => self.out.push_str("</em>"),
            TagEnd::Strong => self.out.push_str("</strong>"),
            TagEnd::Strikethrough => self.out.push_str("</del>"),
            TagEnd::Superscript => self.out.push_str("</sup>"),
            TagEnd::Subscript => self.out.push_str("</sub>"),
            TagEnd::Link => {
                let close = self.anchors.pop().unwrap_or("</a>");
                self.out.push_str(close);
            }
            TagEnd::Image => self.image_end(),
            TagEnd::HtmlBlock
            | TagEnd::FootnoteDefinition
            | TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition
            | TagEnd::MetadataBlock(_) => {}
        }
    }

    fn link(&mut self, link_type: LinkType, dest: &str, title: &str) {
        let title = if title.is_empty() {
            String::new()
        } else {
            format!(" title=\"{}\"", esc(title))
        };
        let wiki = matches!(link_type, LinkType::WikiLink { .. });
        let (path, fragment) = match dest.split_once('#') {
            Some((path, fragment)) => (path, Some(fragment)),
            None => (dest, None),
        };
        let anchor = Self::anchor(fragment);

        let href = if path.is_empty() && fragment.is_some() {
            // Inside an embed, a link to a heading of its note leads to that note
            Some(format!(
                "{}{anchor}",
                self.nest.href.as_deref().unwrap_or_default()
            ))
        } else if wiki {
            let found = self
                .links
                .doc(path, LinkKind::Wiki)
                .map(|id| format!("/ui/docs/{}{anchor}", url_attr(&id)));
            if let Some(href) = found {
                let _ = write!(
                    self.out,
                    "<a class=\"wiki\" href=\"{}\"{title}>",
                    esc(&href)
                );
                self.anchors.push("</a>");
                return;
            }

            if let Some(href) = self.links.create(path) {
                let _ = write!(
                    self.out,
                    "<a class=\"broken\" href=\"{}\" title=\"No note named {} yet, open to create it\">",
                    esc(&href),
                    esc(path)
                );
                self.anchors.push("</a>");
                return;
            }

            None
        } else if is_web(dest) {
            let _ = write!(
                self.out,
                "<a class=\"ext\" href=\"{}\" rel=\"noopener noreferrer\"{title}>",
                url_attr(dest)
            );
            self.anchors.push("</a>");
            return;
        } else if link_type == LinkType::Email || dest.starts_with("mailto:") {
            let dest = dest.strip_prefix("mailto:").unwrap_or(dest);
            Some(format!("mailto:{}", url_attr(dest)))
        } else if has_scheme(dest) {
            None
        } else {
            self.links
                .doc(dest, LinkKind::Markdown)
                .map(|id| format!("/ui/docs/{}{anchor}", url_attr(&id)))
                .or_else(|| self.links.file(path, LinkKind::Markdown))
        };

        if let Some(href) = href {
            let _ = write!(self.out, "<a href=\"{}\"{title}>", esc(&href));
            self.anchors.push("</a>");
        } else {
            let _ = write!(
                self.out,
                "<a class=\"broken\" title=\"Broken link: no note you can read matches {}\">",
                esc(dest)
            );
            self.anchors.push("</a>");
        }
    }

    /// Images from the web become links, so a note cannot make the viewer fetch a tracker
    fn image_end(&mut self) {
        let Some((wiki, dest, alt)) = self.image.take() else {
            return;
        };
        let alt = if alt.is_empty() { dest.clone() } else { alt };
        if is_web(&dest) {
            let _ = write!(
                self.out,
                "<a href=\"{}\" rel=\"noopener noreferrer\">{}</a>",
                url_attr(&dest),
                esc(&alt)
            );
            return;
        }

        let (path, fragment) = match dest.split_once('#') {
            Some((path, fragment)) => (path, Some(fragment)),
            None => (dest.as_str(), None),
        };
        let kind = if wiki {
            LinkKind::Wiki
        } else {
            LinkKind::Markdown
        };
        let names_note = !has_scheme(&dest)
            && image_type(Path::new(&percent_decode(path))).is_none()
            && links::names_note(&dest);
        if names_note {
            if let Some(embed) = self.links.note(path, kind) {
                self.embed(&embed, fragment, &alt);
                return;
            }

            if self.links.file(&dest, kind).is_none() {
                let _ = write!(
                    self.out,
                    "<a class=\"broken\" title=\"Broken embed: no note you can read matches {}\">{}</a>",
                    esc(&dest),
                    esc(&alt)
                );
                return;
            }
        }

        let file = if has_scheme(&dest) {
            None
        } else {
            self.links.file(&dest, kind)
        };
        match file {
            Some(src) => {
                _ = write!(
                    self.out,
                    "<img src=\"{}\" alt=\"{}\" loading=\"lazy\">",
                    esc(&src),
                    esc(&alt)
                );
            }
            None => {
                _ = write!(
                    self.out,
                    "<span class=\"broken\" title=\"Broken image: no file you can read matches {}\">{}</span>",
                    esc(&dest),
                    esc(&alt)
                );
            }
        }
    }

    /// The embedded note or section in a bordered block that links to it. A note already shown
    /// around this one, or one past the depth limit, shows as a link with a notice
    fn embed(&mut self, embed: &Embed, fragment: Option<&str>, label: &str) {
        let href = format!("/ui/docs/{}", url_attr(&embed.id));
        let head = format!(
            "<a class=\"wiki\" href=\"{}{}\">{}</a>",
            esc(&href),
            Self::anchor(fragment),
            esc(label)
        );
        let text = frontmatter::body(&embed.text);
        let section = match fragment {
            Some(fragment) => section::find(text, fragment),
            None => Some(text),
        };
        let Some(section) = section else {
            let _ = write!(
                self.out,
                "<a class=\"broken\" href=\"{}\" title=\"Broken embed: {} has no section {}\">{}</a>",
                esc(&href),
                esc(&embed.title),
                esc(fragment.unwrap_or_default()),
                esc(label)
            );
            return;
        };
        // A block cannot sit in a heading or a link, so the embed stays a link there
        if self.heading.is_some() || !self.anchors.is_empty() {
            self.out.push_str(&head);
            return;
        }

        let reopen = self.break_para();
        if self.nest.stack.contains(&embed.path) {
            let _ = writeln!(
                self.out,
                "<div class=\"embed cycle\"><p class=\"embed-src\">{head}</p><p class=\"notice\">This note is already shown above, so it is not embedded again.</p></div>"
            );
        } else if self.nest.depth >= EMBED_DEPTH {
            let _ = writeln!(
                self.out,
                "<div class=\"embed deep\"><p class=\"embed-src\">{head}</p><p class=\"notice\">Embeds nest at most {EMBED_DEPTH} deep, open the note to read it.</p></div>"
            );
        } else {
            let links = self.links.at(&embed.path);
            let mut stack = self.nest.stack.clone();
            stack.push(embed.path.clone());
            let nest = Nest {
                stack,
                depth: self.nest.depth + 1,
                top: false,
                href: Some(href),
                blocks: false,
            };
            let html = render(section, &*links, nest);
            let _ = writeln!(
                self.out,
                "<div class=\"embed\"><p class=\"embed-src\">{head}</p><div class=\"embed-body\">{html}</div></div>"
            );
        }
        if reopen {
            self.open_para("");
        }
    }

    fn slug(&mut self, text: &str) -> String {
        let base = slugify(text);
        let base = if base.is_empty() {
            "section".to_string()
        } else {
            base
        };
        let seen = self.slugs.entry(base.clone()).or_insert(0);
        let id = if *seen == 0 {
            base
        } else {
            format!("{base}-{seen}")
        };
        *seen += 1;
        id
    }
}

fn is_web(dest: &str) -> bool {
    let lower = dest.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn has_scheme(dest: &str) -> bool {
    dest.split_once(':').is_some_and(|(scheme, _)| {
        !scheme.is_empty()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    })
}

/// Escapes a URL for an attribute, and encodes the bytes a URL may not hold as they are
fn url_attr(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for byte in url.bytes() {
        if byte.is_ascii_graphic() && !matches!(byte, b'"' | b'<' | b'>' | b'\'' | b'`' | b'\\') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    esc(&out)
}

/// Percent-encodes each segment of a path and keeps the slashes
pub fn path_enc(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// A query block's groups, each a table with one column per `show` field
pub fn query_html(out: &Output, links: &dyn Links) -> String {
    let mut html = String::from("<div class=\"query\">");
    if out.total == 0 {
        html.push_str("<p class=\"empty\">No results.</p></div>\n");
        return html;
    }

    for group in &out.groups {
        if let Some(key) = &group.key {
            let shown = match key {
                serde_json::Value::Null => "None".to_string(),
                other => property(props::value_type("", other), other, links),
            };
            let _ = write!(
                html,
                "<h4 class=\"query-group\">{shown} <span class=\"count\">{}</span></h4>",
                group.rows.len()
            );
        }
        html.push_str("<div class=\"scroll\"><table class=\"query\"><thead><tr>");
        for column in &out.columns {
            let _ = write!(html, "<th>{}</th>", esc(column));
        }
        html.push_str("</tr></thead><tbody>");
        for row in &group.rows {
            html.push_str("<tr>");
            for (column, value) in out.columns.iter().zip(&row.values) {
                let cell = match column.as_str() {
                    "file" | "file.link" => format!(
                        "<a href=\"/ui/docs/{}\">{}</a>",
                        esc(&row.id),
                        esc(&row.title)
                    ),
                    "task" if out.from == "tasks" => format!(
                        "<input type=\"checkbox\" disabled{}> {}",
                        if row.done == Some(true) {
                            " checked"
                        } else {
                            ""
                        },
                        esc(value.as_str().unwrap_or_default())
                    ),
                    "file.tags" => property(Some(PropType::Tags), value, links),
                    _ => property(props::value_type(column, value), value, links),
                };
                let _ = write!(html, "<td>{cell}</td>");
            }
            html.push_str("</tr>");
        }
        html.push_str("</tbody></table></div>");
    }
    let shown: usize = out.groups.iter().map(|group| group.rows.len()).sum();
    if shown < out.total {
        let _ = write!(html, "<p class=\"meta\">{shown} of {} rows</p>", out.total);
    }
    html.push_str("</div>\n");
    html
}

pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use crate::clock;
    use crate::text::calc::Calc;
    use crate::text::props::Types;

    struct Fake;

    impl Links for Fake {
        fn doc(&self, target: &str, _: LinkKind) -> Option<String> {
            (target.split('#').next() == Some("known")).then(|| "index:7".to_string())
        }

        fn file(&self, target: &str, _: LinkKind) -> Option<String> {
            (target == "a.png").then(|| "/ui/files/vault/a.png".to_string())
        }
    }

    struct AtDir(PathBuf);

    impl Links for AtDir {
        fn doc(&self, _: &str, _: LinkKind) -> Option<String> {
            None
        }

        fn file(&self, _: &str, _: LinkKind) -> Option<String> {
            None
        }

        fn calc(&self) -> Calc {
            rates_calc(&self.0)
        }
    }

    fn date_ago(days: u64) -> String {
        clock::format_utc(clock::now_secs() - days * 86_400)[..10].to_string()
    }

    /// The shape of Frankfurter's `latest?base=USD`, with its `amount` field
    fn write_rates(dir: &Path, date: &str, brl: f64) {
        let text = format!(
            "{{\"amount\":1.0,\"base\":\"USD\",\"date\":\"{date}\",\"rates\":{{\"BRL\":{brl},\"EUR\":0.9}}}}"
        );
        fs::write(dir.join("rates.json"), text).unwrap();
    }

    #[test]
    fn calc_blocks_use_rates_from_the_data_dir() {
        let dir = tempfile::tempdir().unwrap();
        let links = AtDir(dir.path().to_path_buf());
        let note = "```calc\n100 USD to BRL\n```\n";

        let html = markdown(note, &links);
        assert!(html.contains("rates not available"), "{html}");

        let today = date_ago(0);
        write_rates(dir.path(), &today, 5.0);
        let html = markdown(note, &links);
        assert!(html.contains("500 BRL"), "{html}");
        assert!(html.contains(&format!("rates {today}")), "{html}");
        assert!(!html.contains("stale"), "{html}");

        // A different size, so the cache sees a new file even if the mtime tick is the same
        write_rates(dir.path(), &today, 6.25);
        let html = markdown(note, &links);
        assert!(html.contains("625 BRL"), "{html}");

        let old = date_ago(4);
        write_rates(dir.path(), &old, 5.0);
        let html = markdown(note, &links);
        assert!(html.contains(&format!("rates {old}, stale")), "{html}");
        assert!(html.contains("class=\"rate stale\""), "{html}");

        fs::write(dir.path().join("rates.json"), "{not json").unwrap();
        let html = markdown(note, &links);
        assert!(html.contains("rates not available"), "{html}");

        fs::remove_file(dir.path().join("rates.json")).unwrap();
        let html = markdown(note, &links);
        assert!(html.contains("rates not available"), "{html}");
    }

    #[test]
    fn headings_get_unique_ids_and_anchor_links_point_at_them() {
        let html = markdown(
            "## Same\n\n## Same\n\n[[#Same]] [[known#Same]] [x](#same)\n",
            &Fake,
        );
        assert!(html.contains("<h2 id=\"same\">"), "{html}");
        assert!(html.contains("<h2 id=\"same-1\">"), "{html}");
        assert!(html.contains("<a href=\"#same\">"), "{html}");
        assert!(
            html.contains("<a class=\"wiki\" href=\"/ui/docs/index:7#same\">"),
            "{html}"
        );
    }

    #[test]
    fn a_cut_ends_at_a_block_or_item_and_never_inside_a_link() {
        let list = "- [One](one.md) first\n- [Two](two.md) second\n- [Three](three.md) third\n";
        assert_eq!(cut(list, 500), (list, false));
        let inside_third = list.find("three.md").unwrap();
        assert_eq!(
            cut(list, inside_third),
            ("- [One](one.md) first\n- [Two](two.md) second", true)
        );

        let paragraph = "Some words before [a long link text](far/away.md) and after.";
        let inside_link = paragraph.find("long").unwrap();
        assert_eq!(cut(paragraph, inside_link), ("Some words before", true));
        let after_link = paragraph.find(" and").unwrap() + 3;
        assert_eq!(
            cut(paragraph, after_link),
            ("Some words before [a long link text](far/away.md)", true)
        );
    }

    #[test]
    fn a_relative_path_that_climbs_above_its_source_is_out() {
        let from = "vault/projects/workbench/memory/MEMORY.md";
        assert!(!climbs_out(from, "note.md"));
        assert!(!climbs_out(from, "../../../top.md"));
        assert!(!climbs_out(from, "a/../../b.md#part"));
        assert!(climbs_out(from, "../../../../vault/top.md"));
        assert!(climbs_out(from, "%2E%2E/%2E%2E/%2E%2E/%2E%2E/x.md"));
        assert!(climbs_out("vault/a.md", "../blog/post.md"));
    }

    #[test]
    fn raw_html_and_unsafe_links_never_pass_through() {
        let html = markdown(
            "<script>alert(1)</script>\n\nhi <b onclick=\"x\">b</b> [x](javascript:alert(1)) [y](data:text/html,hi) ![p](javascript:x)\n",
            &Fake,
        );
        assert!(!html.contains("<script"), "{html}");
        assert!(!html.contains("<b "), "{html}");
        assert!(!html.contains("href=\"javascript"), "{html}");
        assert!(!html.contains("href=\"data"), "{html}");
        assert!(!html.contains("src=\"javascript"), "{html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");
    }

    #[test]
    fn web_images_become_links_and_local_images_use_the_file_route() {
        let html = markdown(
            "![a](a.png) ![t](https://t.example/p.gif) ![m](gone.png)",
            &Fake,
        );
        assert!(
            html.contains("<img src=\"/ui/files/vault/a.png\" alt=\"a\""),
            "{html}"
        );
        assert!(
            html.contains("<a href=\"https://t.example/p.gif\" rel=\"noopener noreferrer\">t</a>"),
            "{html}"
        );
        assert!(html.contains("<span class=\"broken\""), "{html}");
        assert!(!html.contains("<img src=\"https"), "{html}");
    }

    /// Notes by path, each with the id `index:<n>` from its place in the list
    struct Vault {
        notes: &'static [(&'static str, &'static str)],
        from: String,
    }

    impl Vault {
        fn new(notes: &'static [(&'static str, &'static str)], from: &str) -> Self {
            Vault {
                notes,
                from: from.to_string(),
            }
        }
    }

    impl Links for Vault {
        fn doc(&self, target: &str, _: LinkKind) -> Option<String> {
            let target = target.split('#').next()?;
            let at = self.notes.iter().position(|(path, _)| *path == target)?;
            Some(format!("index:{at}"))
        }

        fn file(&self, _: &str, _: LinkKind) -> Option<String> {
            None
        }

        fn note(&self, target: &str, kind: LinkKind) -> Option<Embed> {
            let id = self.doc(target, kind)?;
            let (path, text) = self.notes.iter().find(|(path, _)| *path == target)?;
            Some(Embed {
                id,
                path: path.to_string(),
                title: path.to_string(),
                text: text.to_string(),
            })
        }

        fn at<'b>(&'b self, from: &str) -> Box<dyn Links + 'b> {
            Box::new(Vault::new(self.notes, from))
        }

        fn from(&self) -> &str {
            &self.from
        }

        fn blocks(&self) -> bool {
            true
        }
    }

    #[test]
    fn an_embed_shows_only_the_heading_section_it_names() {
        static NOTES: &[(&str, &str)] = &[
            ("a", "Before ![[b#Setup]] after\n"),
            (
                "b",
                "---\ntitle: B\n---\n# B\n\nIntro.\n\n## Setup\n\nInstall it. See [[#Other]].\n\n### Deep\n\nStill setup.\n\n## Other\n\nNot shown.\n",
            ),
        ];
        let html = markdown(NOTES[0].1, &Vault::new(NOTES, "a"));
        assert!(
            html.contains("<p data-block=\"0\">Before </p>\n<div class=\"embed\">"),
            "{html}"
        );
        assert!(
            html.contains("<a class=\"wiki\" href=\"/ui/docs/index:1#setup\">b#Setup</a>"),
            "{html}"
        );
        assert!(html.contains("<h2>Setup</h2>"), "{html}");
        assert!(html.contains("Still setup."), "{html}");
        assert!(
            html.contains("<a href=\"/ui/docs/index:1#other\">"),
            "{html}"
        );
        assert!(!html.contains("Intro."), "{html}");
        assert!(!html.contains("Not shown."), "{html}");
        assert!(!html.contains("title: B"), "{html}");
        assert!(html.contains("</div></div>\n<p> after</p>"), "{html}");
    }

    #[test]
    fn a_block_embed_shows_the_block_and_hides_its_id() {
        static NOTES: &[(&str, &str)] = &[
            ("a", "![[b#^key]]\n\n![[b#^gone]]\n\n![[nowhere]]\n"),
            ("b", "First.\n\nThe key point. ^key\n\n- item ^li\n"),
        ];
        let html = markdown(NOTES[0].1, &Vault::new(NOTES, "a"));
        assert!(html.contains("<p>The key point.</p>"), "{html}");
        assert!(!html.contains("First."), "{html}");
        assert!(!html.contains("^key</p>"), "{html}");
        assert!(
            html.contains("title=\"Broken embed: b has no section ^gone\""),
            "{html}"
        );
        assert!(
            html.contains("title=\"Broken embed: no note you can read matches nowhere\""),
            "{html}"
        );

        let html = markdown(NOTES[1].1, &Vault::new(NOTES, "b"));
        assert!(html.contains("<p data-block=\"0\">First.</p>"), "{html}");
        assert!(
            html.contains("<p id=\"^key\" data-block=\"1\">The key point.</p>"),
            "{html}"
        );
        assert!(
            html.contains("<li id=\"^li\" data-block=\"2\">item</li>"),
            "{html}"
        );
        let html = markdown("[[b#^key]]", &Vault::new(NOTES, "a"));
        assert!(html.contains("href=\"/ui/docs/index:1#^key\""), "{html}");
    }

    #[test]
    fn a_cycle_renders_once_with_a_notice() {
        static NOTES: &[(&str, &str)] = &[("a", "A text\n\n![[b]]\n"), ("b", "B text\n\n![[a]]\n")];
        let html = markdown(NOTES[0].1, &Vault::new(NOTES, "a"));
        assert_eq!(html.matches("B text").count(), 1, "{html}");
        assert_eq!(html.matches("A text").count(), 1, "{html}");
        assert!(html.contains("<div class=\"embed cycle\">"), "{html}");
        assert!(html.contains("already shown above"), "{html}");
    }

    #[test]
    fn embeds_stop_at_the_depth_limit() {
        static NOTES: &[(&str, &str)] = &[
            ("n0", "![[n1]]"),
            ("n1", "one ![[n2]]"),
            ("n2", "two ![[n3]]"),
            ("n3", "three ![[n4]]"),
            ("n4", "four"),
        ];
        let html = markdown(NOTES[0].1, &Vault::new(NOTES, "n0"));
        assert!(html.contains("three"), "{html}");
        assert!(!html.contains("four"), "{html}");
        assert!(html.contains("<div class=\"embed deep\">"), "{html}");
    }

    #[test]
    fn frontmatter_is_a_table_and_bad_yaml_stays_text() {
        let html = note(
            "---\ntitle: <b>x</b>\ntags: [a, b]\n---\n\nbody\n",
            &NoLinks,
        );
        assert!(
            html.contains("<tr><th>title</th><td>&lt;b&gt;x&lt;/b&gt;</td></tr>"),
            "{html}"
        );
        assert!(
            html.contains("<tr><th>tags</th><td><ul class=\"items\"><li><a class=\"tag\" href=\"/ui/tags/a\">#a</a></li><li><a class=\"tag\" href=\"/ui/tags/b\">#b</a></li></ul></td></tr>"),
            "{html}"
        );
        assert!(html.contains("<p>body</p>"), "{html}");
        assert!(frontmatter(": : [").starts_with("<pre class=\"fm\">"));
    }

    #[test]
    fn properties_show_by_their_type() {
        struct One;
        impl Links for One {
            fn doc(&self, target: &str, _: LinkKind) -> Option<String> {
                (target == "big plan").then(|| "index:3".to_string())
            }
            fn file(&self, _: &str, _: LinkKind) -> Option<String> {
                None
            }
        }
        let yaml = "due: 2026-10-31\nat: 2026-10-31T14:05\nrating: 4\ndone: true\nauthors: [Ann, \"[[big plan]]\"]\nplan: [[big plan|the plan]]\nsite: https://example.com\ncode: 7\nmissing: \"[[nope]]\"\n";
        let mut types = Types::new();
        types.insert("code".into(), PropType::Text);
        let html = properties(yaml, &types, &One);
        for want in [
            "<tr><th>due</th><td><time datetime=\"2026-10-31\">31 Oct 2026</time></td></tr>",
            "<time datetime=\"2026-10-31T14:05\">31 Oct 2026 14:05</time>",
            "<td><span class=\"num\">4</span></td>",
            "<td><input type=\"checkbox\" disabled checked></td>",
            "<ul class=\"items\"><li>Ann</li><li><a class=\"wiki\" href=\"/ui/docs/index:3\">big plan</a></li></ul>",
            "<tr><th>plan</th><td><a class=\"wiki\" href=\"/ui/docs/index:3\">the plan</a></td></tr>",
            "<a class=\"ext\" href=\"https://example.com\" rel=\"noopener noreferrer\">",
            "<tr><th>code</th><td>7</td></tr>",
            "<span class=\"broken\" title=\"Broken link: no note you can read matches nope\">nope</span>",
        ] {
            assert!(html.contains(want), "{want}: {html}");
        }
    }
}
