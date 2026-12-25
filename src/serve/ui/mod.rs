mod day;
mod eval;
mod lists;
mod note;
mod session;
#[cfg(test)]
mod tests;

use std::fmt::Write as _;
use std::sync::OnceLock;

use axum::response::Html;

use crate::clock;
use crate::read::search::Similar;
use crate::read::tree::Node;
use crate::serve::browse::{self, Mention};
use crate::serve::render::encode;
use crate::store::jobs::HealthReport;
use crate::vault::daily::Nav;

pub(crate) use self::day::today_missing;
pub(crate) use self::eval::eval;
#[cfg(test)]
pub(crate) use self::lists::project;
use self::lists::tree_items;
pub(crate) use self::lists::{
    Lines, Vectors, complete, home, inbox, project_page, projects, recent, reviews, tag, tags,
    tasks, tree,
};
pub(crate) use self::note::{CaptureForm, capture, editor, new_note, note};

const CSS: &str = include_str!("app.css");

const JS: &str = include_str!("app.js");

/// Sets the theme and the reading options from `localStorage` before the first paint
const PREFS: &str = include_str!("prefs.js");

/// Schibsted Grotesk, SIL Open Font License 1.1, subset to Latin. The license is `ui/schibsted-grotesk-OFL.txt`
const FONT_ROMAN: &[u8] = include_bytes!("schibsted-grotesk.woff2");

const FONT_ITALIC: &[u8] = include_bytes!("schibsted-grotesk-italic.woff2");

/// Built by `just wasm` from `src/text/calc.rs`, and served as it is with `content-encoding: gzip`
const CALC_WASM: &[u8] = include_bytes!("calc.wasm.gz");

fn fnv(parts: &[&[u8]]) -> u32 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in parts.iter().copied().flatten() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
    }
    u32::try_from(hash & 0xffff_ffff).expect("the mask keeps 32 bits")
}

/// The two font files, named by their content so a browser keeps them for good
pub(crate) fn fonts() -> [(String, &'static [u8]); 2] {
    [
        (
            format!("schibsted-grotesk-{:08x}.woff2", fnv(&[FONT_ROMAN])),
            FONT_ROMAN,
        ),
        (
            format!("schibsted-grotesk-italic-{:08x}.woff2", fnv(&[FONT_ITALIC])),
            FONT_ITALIC,
        ),
    ]
}

pub(crate) fn font(name: &str) -> Option<&'static [u8]> {
    fonts()
        .into_iter()
        .find(|(file, _)| file == name)
        .map(|(_, bytes)| bytes)
}

pub(crate) fn css() -> &'static str {
    static HASHED: OnceLock<String> = OnceLock::new();
    HASHED.get_or_init(|| {
        let [(roman, _), (italic, _)] = fonts();
        CSS.replace("{{font-roman}}", &roman)
            .replace("{{font-italic}}", &italic)
    })
}

pub(crate) fn js() -> &'static str {
    JS
}

pub(crate) fn calc_wasm() -> &'static [u8] {
    CALC_WASM
}

/// Changes with the assets, so a browser fetches them again after an upgrade
fn version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| {
        format!(
            "{:x}",
            fnv(&[
                CSS.as_bytes(),
                JS.as_bytes(),
                PREFS.as_bytes(),
                FONT_ROMAN,
                FONT_ITALIC,
                CALC_WASM
            ])
        )
    })
}

fn prefs_script() -> String {
    format!("<script>try{{{PREFS}}}catch(e){{}}</script>")
}

const PREFS_MENU: &str = "<div class=\"prefs\">\
<button class=\"theme\" type=\"button\" aria-label=\"Theme and reading options\" aria-haspopup=\"true\" aria-expanded=\"false\" hidden>Aa</button>\
<div class=\"prefs-menu\" role=\"group\" aria-label=\"Theme and reading options\" hidden>\
<label>Theme<select data-pref=\"theme\"><option value=\"catppuccin\">Catppuccin</option><option value=\"navy\">Navy</option><option value=\"neutral\">Neutral</option></select></label>\
<label>Mode<select data-pref=\"mode\"><option value=\"system\">System</option><option value=\"light\">Light</option><option value=\"dark\">Dark</option></select></label>\
<label class=\"flavor\">Dark flavor<select data-pref=\"flavor\"><option value=\"mocha\">Mocha</option><option value=\"macchiato\">Macchiato</option><option value=\"frappe\">Frappé</option></select></label>\
<label>Body font<select data-pref=\"font\"><option value=\"sans\">Schibsted Grotesk</option><option value=\"serif\">Serif</option><option value=\"mono\">Mono</option></select></label>\
<label>Text size<select data-pref=\"size\"><option value=\"s\">Small</option><option value=\"m\">Medium</option><option value=\"l\">Large</option></select></label>\
<label>Line width<select data-pref=\"width\"><option value=\"narrow\">Narrow (60ch)</option><option value=\"normal\">Normal (68ch)</option><option value=\"wide\">Wide (80ch)</option></select></label>\
</div></div>";

/// A `details` element, so logging out works before the script loads or without it
const ACCOUNT_MENU: &str = "<details class=\"account\">\
<summary aria-label=\"Account\" title=\"Account\">\
<svg width=\"18\" height=\"18\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\" aria-hidden=\"true\">\
<circle cx=\"12\" cy=\"8\" r=\"4\"/><path d=\"M4 21c0-4 4-6 8-6s8 2 8 6\"/></svg></summary>\
<div class=\"account-menu\">\
<form class=\"logout\" method=\"post\" action=\"/ui/logout\"><button type=\"submit\">Log out</button></form>\
</div></details>";

/// What the left column shows on every page
#[derive(Debug, Default, Clone)]
pub(crate) struct Side {
    pub tree: Vec<Node>,
    pub projects: Vec<String>,
    /// The sources the viewer may create notes in
    pub writable: Vec<String>,
    /// The id of the note on the page, marked in the tree
    pub current: Option<String>,
}

/// The search and recent filters, as they arrive in the URL. An empty value means any
#[derive(Debug, Default, Clone, serde::Deserialize)]
pub(crate) struct UiFilters {
    pub project: Option<String>,
    pub source: Option<String>,
    #[serde(rename = "type")]
    pub doc_type: Option<String>,
    pub scope: Option<String>,
}

impl UiFilters {
    /// A select left on "any" sends an empty value
    pub(crate) fn normalized(self) -> Self {
        let keep = |value: Option<String>| value.filter(|value| !value.trim().is_empty());
        Self {
            project: keep(self.project),
            source: keep(self.source),
            doc_type: keep(self.doc_type),
            scope: keep(self.scope),
        }
    }
}

/// What a note page shows beside the note itself
#[derive(Debug, Default)]
pub(crate) struct NoteView {
    pub similar: Vec<Similar>,
    pub backlinks: Vec<Mention>,
    pub mentions: Vec<Mention>,
    pub edit: bool,
    /// Set on a daily note
    pub daily: Option<Nav>,
}

struct Page<'a> {
    title: &'a str,
    crumbs: String,
    query: &'a str,
    main: String,
    info: String,
    class: &'static str,
    /// The note on the page, kept in the browser's list of recently opened notes
    doc: Option<(&'a str, &'a str, &'a str)>,
}

impl<'a> Page<'a> {
    fn new(title: &'a str, main: String) -> Self {
        Self {
            title,
            crumbs: esc(title),
            query: "",
            main,
            info: String::new(),
            class: "",
            doc: None,
        }
    }
}

fn layout(page: &Page<'_>, side: &Side) -> Html<String> {
    let doc = page
        .doc
        .map(|(id, title, path)| {
            format!(
                " data-doc=\"{}\" data-title=\"{}\" data-path=\"{}\"",
                esc(id),
                esc(title),
                esc(path)
            )
        })
        .unwrap_or_default();
    let info = if page.info.is_empty() {
        String::new()
    } else {
        format!(
            "<aside class=\"info\" aria-label=\"About this page\"><div>{}</div></aside>",
            page.info
        )
    };
    let v = version();
    Html(format!(
        "<!doctype html>\
<html lang=\"en\">\
<head>\
<meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<meta name=\"color-scheme\" content=\"light dark\">\
<title>{title} · brain</title>\
{prefs}\
<link rel=\"stylesheet\" href=\"/ui/assets/app.css?v={v}\">\
<script src=\"/ui/assets/app.js?v={v}\" defer></script>\
</head>\
<body class=\"{class}\">\
<header class=\"top\">\
<a class=\"menu\" href=\"/ui/tree\" aria-label=\"Show the notes\" aria-controls=\"side\">☰</a>\
<a class=\"site\" href=\"/ui\">brain</a>\
<nav class=\"crumbs\" aria-label=\"Breadcrumb\">{crumbs}</nav>\
<span class=\"title\">{title}</span>\
<form class=\"search\" action=\"/ui\" method=\"get\" role=\"search\">\
<input id=\"q\" type=\"search\" name=\"q\" value=\"{query}\" placeholder=\"Search  /\" autocomplete=\"off\" spellcheck=\"false\" \
aria-label=\"Search notes\" aria-autocomplete=\"list\" aria-controls=\"complete\" aria-expanded=\"false\">\
<div id=\"complete\" class=\"complete\" role=\"listbox\" hidden></div>\
</form>\
<a class=\"find\" href=\"/ui\" aria-label=\"Search\">⌕</a>\
{PREFS_MENU}\
{ACCOUNT_MENU}\
</header>\
<div class=\"shell\">\
{side}\
<main class=\"main\"{doc}><div class=\"doc\">{main}</div></main>\
{info}\
</div>\
</body>\
</html>",
        title = esc(page.title),
        prefs = prefs_script(),
        class = page.class,
        crumbs = page.crumbs,
        query = esc(page.query),
        side = side_html(side),
        main = page.main,
    ))
}

fn side_html(side: &Side) -> String {
    let mut out = String::from(
        "<nav id=\"side\" class=\"side\" aria-label=\"Notes\"><ul>\
<li><a href=\"/ui/tree/today\" data-today>Today</a></li>\
<li><a href=\"/ui/tasks\">Tasks</a></li>\
<li><a href=\"/ui/capture\">Capture</a></li>\
<li><a href=\"/ui/recent\">Recent</a></li>\
<li><a href=\"/ui/reviews\">Reviews</a></li>\
<li><a href=\"/ui/inbox\">Inbox</a></li>\
<li><a href=\"/ui/tags\">Tags</a></li>\
<li><a href=\"/ui/eval\">Eval</a></li>\
<li><a href=\"/ui/status\">Status</a></li></ul>",
    );
    if side.tree.is_empty() {
        out.push_str("<h2><a href=\"/ui/tree\">Notes</a></h2>");
    } else {
        // The stylesheet shows the button on a phone with scripts on, and the link everywhere else
        let _ = write!(
            out,
            "<h2 class=\"notes\"><a href=\"/ui/tree\">Notes</a>\
<button type=\"button\" aria-expanded=\"true\" aria-controls=\"side-tree\">Notes</button></h2>\
<ul id=\"side-tree\" class=\"tree\">{}</ul>",
            tree_items(&side.tree, &side.writable, side.current.as_deref())
        );
    }
    out.push_str("<h2><a href=\"/ui/projects\">Projects</a></h2><ul>");
    for name in &side.projects {
        let _ = write!(out, "<li>{}</li>", project_link(name));
    }
    out.push_str("</ul></nav>");
    out
}

/// Escapes `text` and wraps each place one of `terms` appears in `<mark>`, ignoring case
pub(crate) fn highlight(text: &str, terms: &[String]) -> String {
    let chars: Vec<char> = text.chars().collect();
    let lower: Vec<char> = chars.iter().map(|c| browse::fold(*c)).collect();
    let terms: Vec<Vec<char>> = terms
        .iter()
        .map(|term| term.chars().map(browse::fold).collect::<Vec<_>>())
        .filter(|term| !term.is_empty())
        .collect();
    let mut out = String::with_capacity(text.len());
    let mut plain = String::new();
    let mut at = 0;
    while at < chars.len() {
        let hit = terms
            .iter()
            .filter(|term| lower[at..].starts_with(term))
            .map(Vec::len)
            .max();
        if let Some(len) = hit {
            out.push_str(&esc(&plain));
            plain.clear();
            let word: String = chars[at..at + len].iter().collect();
            let _ = write!(out, "<mark>{}</mark>", esc(&word));
            at += len;
        } else {
            plain.push(chars[at]);
            at += 1;
        }
    }
    out.push_str(&esc(&plain));
    out
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// The path of a note as folder links into the tree, then the file name
fn crumbs(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').collect();
    let mut out = Vec::new();
    let mut dir = String::new();
    for (at, part) in parts.iter().enumerate() {
        if at + 1 == parts.len() {
            out.push(esc(part));
            break;
        }
        if !dir.is_empty() {
            dir.push('/');
        }
        dir.push_str(part);
        out.push(format!(
            "<a href=\"/ui/tree?open={}\">{}</a>",
            encode(&dir),
            esc(part)
        ));
    }
    out.join(" / ")
}

pub(crate) fn status(report: &HealthReport, side: &Side) -> Html<String> {
    let mut body = format!(
        "<h1>Status</h1><p class=\"{}\">{}</p>",
        if report.status == "ok" {
            "meta"
        } else {
            "fail"
        },
        esc(report.status)
    );
    if report.access == "simple" {
        body.push_str(
            "<p class=\"note\">No acl file, the default: every valid token has full access. An acl.toml gives each client its own grants.</p>",
        );
    }
    body.push_str("<div class=\"metrics\">");
    let share = report
        .vector_share
        .map_or("none".to_string(), |share| format!("{:.1}%", share * 100.0));
    let rates = match &report.rates {
        Some(rates) if rates.stale => format!("{}, stale", rates.date),
        Some(rates) => rates.date.clone(),
        None => "none".to_string(),
    };
    let embed = &report.embed;
    let device = match (&embed.device, embed.chunks_per_sec) {
        (Some(device), Some(rate)) => format!("{device}, {rate:.1}/s"),
        (Some(device), None) => device.clone(),
        (None, _) => "none".to_string(),
    };
    let waiting = match embed.eta_secs {
        Some(secs) => format!("{}, about {} min", embed.waiting, secs.div_ceil(60)),
        None => embed.waiting.to_string(),
    };
    for (label, value) in [
        ("docs", report.docs.to_string()),
        ("chunks", report.chunks.to_string()),
        ("with vectors", share),
        ("embeds on", device),
        ("waiting for a vector", waiting),
        ("rates", rates),
        ("indexing", report.indexing.to_string()),
    ] {
        let _ = write!(
            body,
            "<div><b>{}</b><span>{}</span></div>",
            esc(&value),
            esc(label)
        );
    }
    body.push_str("</div><h2>Jobs</h2>");
    if report.jobs.is_empty() {
        body.push_str("<p class=\"empty\">No job has run yet.</p>");
    } else {
        body.push_str("<table><tr><th>Job</th><th>Last success</th><th>Last error</th></tr>");
        for (name, job) in &report.jobs {
            let ok = job.last_ok.map_or("never".to_string(), clock::format_utc);
            let error = job.last_error.as_ref().map_or(String::new(), |err| {
                format!("{}: {}", clock::format_utc(err.at), err.message)
            });
            let _ = write!(
                body,
                "<tr><td>{}</td><td>{}</td><td>{}</td></tr>",
                esc(name),
                esc(&ok),
                esc(&error)
            );
        }
        body.push_str("</table>");
    }
    layout(&Page::new("Status", body), side)
}

/// The login form posts the token in the body, so it never lands in a URL or a server log
pub(crate) fn login(next: &str, error: Option<&str>) -> Html<String> {
    let error = error
        .map(|text| format!("<p class=\"login-error\" role=\"alert\">{}</p>", esc(text)))
        .unwrap_or_default();
    let v = version();
    Html(format!(
        "<!doctype html>\
<html lang=\"en\">\
<head>\
<meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<meta name=\"color-scheme\" content=\"light dark\">\
<title>Log in · brain</title>\
{prefs}\
<link rel=\"stylesheet\" href=\"/ui/assets/app.css?v={v}\">\
</head>\
<body class=\"login\">\
<header class=\"top\"><a class=\"site\" href=\"/ui\">brain</a></header>\
<main class=\"main\"><div class=\"doc\">\
<h1>Log in</h1>\
<p>Paste a token. <code>brain token add &lt;client&gt;</code> prints one.</p>\
{error}\
<form class=\"bar\" method=\"post\" action=\"/ui/login\">\
<input type=\"hidden\" name=\"next\" value=\"{next}\">\
<input type=\"password\" name=\"token\" aria-label=\"Token\" placeholder=\"Token\" autocomplete=\"current-password\" required autofocus>\
<button type=\"submit\">Log in</button>\
</form>\
</div></main>\
</body>\
</html>",
        prefs = prefs_script(),
        next = esc(next),
    ))
}

pub(crate) fn missing_note(side: &Side) -> Html<String> {
    layout(
        &Page::new(
            "Not found",
            "<h1>Not found</h1><p class=\"empty\">No note has that id.</p>".into(),
        ),
        side,
    )
}

fn doc_link(id: &str, title: &str) -> String {
    format!("<a href=\"/ui/docs/{}\">{}</a>", esc(id), esc(title))
}

fn project_link(name: &str) -> String {
    format!(
        "<a href=\"/ui/projects/{}\">{}</a>",
        url_enc(name),
        esc(name)
    )
}

fn select(name: &str, any: &str, values: &[String], current: Option<&str>) -> String {
    let mut out = format!(
        "<select name=\"{name}\" aria-label=\"{name}\"><option value=\"\">{}</option>",
        esc(any)
    );
    let mut options: Vec<&str> = values.iter().map(String::as_str).collect();
    // A bookmarked value the index no longer holds still shows as chosen
    if let Some(current) = current
        && !options.contains(&current)
    {
        options.push(current);
    }
    for value in options {
        let chosen = if Some(value) == current {
            " selected"
        } else {
            ""
        };
        let _ = write!(
            out,
            "<option value=\"{}\"{chosen}>{}</option>",
            esc(value),
            esc(value)
        );
    }
    out.push_str("</select>");
    out
}

fn url_enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn esc(s: &str) -> String {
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
