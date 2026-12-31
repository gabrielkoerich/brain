use std::fmt::Write as _;

use axum::response::Html;

use super::note::without_title;
use super::{
    Page, Side, UiFilters, doc_link, esc, highlight, layout, parent, project_link, select, url_enc,
};
use crate::read::context::Recent;
use crate::read::search::Hit;
use crate::read::since::Change;
use crate::read::tree::Node;
use crate::serve::browse::{self, Facets, Inbox, Item, Project, Row, TagCount, Tagged};
use crate::serve::render::{self, Links, encode};
use crate::text::marks::REVIEW_TYPE;
use crate::text::props::Types;
use crate::vault::task::{Filter, Groups};
use crate::{
    text::{operators, props},
    vault::task,
};

/// Whether meaning search ran beside keyword search
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Vectors {
    Searched,
    Skipped,
}

pub(crate) fn home(
    query: &str,
    filters: &UiFilters,
    facets: &Facets,
    hits: Option<&[Hit]>,
    vectors: Vectors,
    side: &Side,
) -> Html<String> {
    let mut results = match hits {
        None => String::new(),
        Some([]) => "<p class=\"empty\">No notes matched.</p>".to_string(),
        Some(hits) => {
            let rows: Vec<Row> = hits.iter().map(Row::from).collect();
            format!("<div class=\"results\">{}</div>", rows_html(&rows, query))
        }
    };
    if vectors == Vectors::Skipped && hits.is_some() {
        results.insert_str(
            0,
            "<p class=\"note\">Keyword results only. The index is busy embedding, so meaning search was skipped.</p>",
        );
    }
    let main = format!(
        "<h1>Search</h1>\
<form class=\"find-page\" action=\"/ui\" method=\"get\" role=\"search\">\
<input type=\"search\" name=\"q\" value=\"{}\" placeholder=\"Search notes\" aria-label=\"Search notes\"{}>\
<button type=\"submit\">Search</button>\
<div class=\"filters\">{}{}{}{}</div></form>{results}",
        esc(query),
        if query.is_empty() { " autofocus" } else { "" },
        select(
            "project",
            "any project",
            &facets.projects,
            filters.project.as_deref()
        ),
        select(
            "source",
            "any source",
            &facets.sources,
            filters.source.as_deref()
        ),
        select(
            "type",
            "any type",
            &facets.types,
            filters.doc_type.as_deref()
        ),
        select(
            "scope",
            "any scope",
            &facets.scopes,
            filters.scope.as_deref()
        ),
    );
    let mut page = Page::new("Search", main);
    page.query = query;
    layout(&page, side)
}

/// The dropdown under the search box, and the editor's `[[` picker when `from` names the note
/// being edited. `create` is where a note named after the query can be made
pub(crate) fn complete(
    rows: &[Row],
    query: &str,
    create: Option<&str>,
    from: Option<&str>,
) -> Html<String> {
    let mut out = match from {
        Some(from) => {
            let prefix = from.split_once('/').map(|(source, _)| format!("{source}/"));
            rows_html_linked(rows, query, prefix.as_deref())
        }
        None => format!("{}{}", chips_html(query), rows_html(rows, query)),
    };
    if rows.is_empty()
        && let Some(href) = create
    {
        let _ = write!(
            out,
            "<ul class=\"rows\"><li class=\"row create\" role=\"option\"><a class=\"go\" href=\"{}\">Create note ‘{}’</a></li></ul>",
            esc(href),
            esc(query.trim())
        );
    }
    Html(out)
}

/// One chip for each search operator the query holds, so the owner sees what the server read
fn chips_html(query: &str) -> String {
    let chips = operators::parse(query).chips();
    if chips.is_empty() {
        return String::new();
    }

    let mut out = String::from("<div class=\"chips\">");
    for chip in chips {
        let class = if chip.negated { "chip not" } else { "chip" };
        let _ = write!(
            out,
            "<span class=\"{class}\" data-op=\"{}\">{}</span>",
            chip.kind,
            esc(&chip.text)
        );
    }
    out.push_str("</div>");
    out
}

/// The group a row is listed under, in the order the groups show
fn group(row: &Row) -> (usize, &'static str) {
    let path = row.path.to_ascii_lowercase();
    if row.doc_type == "session" {
        (3, "Sessions")
    } else if row.doc_type == "memory" || path.contains("/memory/") || path.ends_with("/memory.md")
    {
        (1, "Memory")
    } else if row.doc_type == "learning" || path.contains("/learnings/") {
        (2, "Learnings")
    } else if row.doc_type == "document" || path.starts_with("vault/docs/") {
        (4, "Documents")
    } else {
        (0, "Notes")
    }
}

fn rows_html(rows: &[Row], query: &str) -> String {
    grouped(rows, query, |_| String::new())
}

/// Rows for the `[[` picker carry the link text to insert, relative to the source of the note
fn rows_html_linked(rows: &[Row], query: &str, prefix: Option<&str>) -> String {
    grouped(rows, query, |row| {
        let bare = row.path.trim_end_matches(".md");
        let link = prefix
            .and_then(|prefix| bare.strip_prefix(prefix))
            .unwrap_or(bare);
        format!(" data-link=\"{}\"", esc(link))
    })
}

fn grouped(rows: &[Row], query: &str, extra: impl Fn(&Row) -> String) -> String {
    let terms = browse::terms(query);
    let mut order: Vec<&Row> = rows.iter().collect();
    order.sort_by_key(|row| group(row).0);
    let mut out = String::new();
    let mut open: Option<usize> = None;
    for row in order {
        let (at, name) = group(row);
        if open != Some(at) {
            if open.is_some() {
                out.push_str("</ul>");
            }
            let _ = write!(out, "<h2 class=\"group\">{name}</h2><ul class=\"rows\">");
            open = Some(at);
        }
        out.push_str(&row_html(row, &terms, &extra(row)));
    }
    if open.is_some() {
        out.push_str("</ul>");
    }
    out
}

/// One search result, the same in the dropdown, the picker and the results page
fn row_html(row: &Row, terms: &[String], extra: &str) -> String {
    let source = row.path.split('/').next().unwrap_or_default();
    let place = match &row.project {
        Some(project) => format!("{source} · {project}"),
        None => source.to_string(),
    };
    let title = if row.title.trim().is_empty() {
        &row.path
    } else {
        &row.title
    };
    format!(
        "<li class=\"row\" role=\"option\"{extra}><a class=\"go\" href=\"/ui/docs/{}\">{}</a>\
<span class=\"src\">{}</span><div class=\"path\">{}</div><div class=\"snip\">{}</div></li>",
        esc(&row.id),
        highlight(title, terms),
        esc(&place),
        esc(&row.path),
        highlight(&row.snippet, terms),
    )
}

pub(crate) fn projects(facets: &Facets, side: &Side) -> Html<String> {
    let mut main = String::from("<h1>Projects</h1>");
    if facets.projects.is_empty() {
        main.push_str("<p class=\"empty\">No projects.</p>");
    } else {
        main.push_str("<ul class=\"list\">");
        for name in &facets.projects {
            let _ = write!(main, "<li>{}</li>", project_link(name));
        }
        main.push_str("</ul>");
    }
    layout(&Page::new("Projects", main), side)
}

/// The page with no links resolved, for tests that read only its text
#[cfg(test)]
pub(crate) fn project(project: &Project, side: &Side) -> Html<String> {
    project_page(project, &render::NoLinks, side)
}

/// `links` resolves the links of each note the page previews, from that note's folder
pub(crate) fn project_page(project: &Project, links: &dyn Links, side: &Side) -> Html<String> {
    let name = &project.name;
    let mut main = format!(
        "<h1>{}</h1><p class=\"meta\"><a href=\"/ui?project={}\">search</a> · <a href=\"/ui/recent?project={}\">recent changes</a></p>",
        esc(name),
        url_enc(name),
        url_enc(name)
    );

    main.push_str("<section><h2>Always rules</h2>");
    if project.rules.is_empty() {
        main.push_str("<p class=\"empty\">No always rules.</p>");
    }
    for rule in &project.rules {
        main.push_str(&item_block(rule, links));
    }
    main.push_str("</section>");

    main.push_str("<section><h2>Handoff</h2>");
    match &project.handoff {
        Some(handoff) => main.push_str(&item_block(handoff, links)),
        None => main.push_str("<p class=\"empty\">No handoff.</p>"),
    }
    main.push_str("</section>");

    if !project.sessions.is_empty() {
        main.push_str("<section><h2>Recent sessions</h2>");
        main.push_str(&session_list(&project.sessions));
        main.push_str("</section>");
    }

    main.push_str("<section><h2>Memory and learnings</h2>");
    if let Some(index) = &project.memory_index {
        main.push_str(&item_block(index, links));
    }
    main.push_str(&timeline(project, links));
    main.push_str("</section>");

    main.push_str("<section><h2>Latest changes</h2>");
    main.push_str(&change_list(&project.changes));
    main.push_str("</section>");
    layout(&Page::new(name, main), side)
}

/// Every tag, each nested tag under its parent, with the number of notes under it
pub(crate) fn tags(tags: &[TagCount], side: &Side) -> Html<String> {
    let mut main = String::from("<h1>Tags</h1>");
    if tags.is_empty() {
        main.push_str("<p class=\"empty\">No tags.</p>");
    } else {
        let _ = write!(
            main,
            "<ul class=\"tag-tree\">{}</ul>",
            tag_items(tags, None)
        );
    }
    layout(&Page::new("Tags", main), side)
}

fn tag_items(tags: &[TagCount], parent: Option<&str>) -> String {
    let mut out = String::new();
    for tag in tags {
        let (up, leaf) = match tag.tag.rsplit_once('/') {
            Some((up, leaf)) => (Some(up), leaf),
            None => (None, tag.tag.as_str()),
        };
        if up != parent {
            continue;
        }

        let children = tag_items(tags, Some(&tag.tag));
        let _ = write!(
            out,
            "<li>{}<span class=\"count\">{}</span>{}</li>",
            tag_link(&tag.tag, leaf),
            tag.count,
            if children.is_empty() {
                String::new()
            } else {
                format!("<ul>{children}</ul>")
            }
        );
    }
    out
}

fn tag_link(tag: &str, text: &str) -> String {
    format!(
        "<a class=\"tag\" href=\"/ui/tags/{}\">#{}</a>",
        esc(&render::path_enc(tag)),
        esc(text)
    )
}

/// The notes under a tag as a table of their properties
pub(crate) fn tag(tagged: &Tagged, types: &Types, links: &dyn Links, side: &Side) -> Html<String> {
    let title = format!("#{}", tagged.tag);
    let mut main = format!("<h1>{}</h1>", esc(&title));
    let mut meta = vec!["<a href=\"/ui/tags\">all tags</a>".to_string()];
    if let Some((up, _)) = tagged.tag.rsplit_once('/') {
        meta.push(tag_link(up, up));
    }
    if let Some(id) = &tagged.schema {
        meta.push(doc_link(id, "schema"));
    }
    let _ = write!(main, "<p class=\"meta\">{}</p>", meta.join(" · "));
    if tagged.notes.is_empty() {
        main.push_str("<p class=\"empty\">No notes carry this tag.</p>");
        return layout(&Page::new(&title, main), side);
    }

    main.push_str("<table class=\"tagged\"><thead><tr><th>note</th>");
    for (key, _) in &tagged.columns {
        let _ = write!(main, "<th>{}</th>", esc(key));
    }
    main.push_str("</tr></thead><tbody>");
    for note in &tagged.notes {
        let title = if note.title.trim().is_empty() {
            &note.path
        } else {
            &note.title
        };
        let _ = write!(main, "<tr><td>{}</td>", doc_link(&note.id, title));
        for (key, kind) in &tagged.columns {
            let value = note.props.get(key).cloned().unwrap_or_default();
            let kind = kind
                .or_else(|| types.get(key).copied())
                .or_else(|| props::value_type(key, &value));
            let _ = write!(main, "<td>{}</td>", render::property(kind, &value, links));
        }
        main.push_str("</tr>");
    }
    main.push_str("</tbody></table>");
    layout(&Page::new(&title, main), side)
}

/// Memory notes and learning topics, newest first
fn timeline(project: &Project, links: &dyn Links) -> String {
    let mut entries: Vec<(Option<&str>, String)> = Vec::new();
    for item in &project.memory {
        entries.push((item.updated.as_deref(), entry("memory", item, None, links)));
    }
    for topic in &project.learnings {
        let Some(main) = topic.compiled.as_ref().or(topic.entries.as_ref()) else {
            continue;
        };
        let label = format!("learning · {}", topic.name);
        let more = topic
            .entries
            .as_ref()
            .filter(|_| topic.compiled.is_some())
            .map(|entries| doc_link(&entries.id, "entries"));
        entries.push((main.updated.as_deref(), entry(&label, main, more, links)));
    }
    if entries.is_empty() {
        return "<p class=\"empty\">No memory notes or learnings.</p>".into();
    }

    entries.sort_by(|left, right| right.0.cmp(&left.0));
    let mut out = String::from("<ol class=\"timeline\">");
    for (_, html) in entries {
        out.push_str(&html);
    }
    out.push_str("</ol>");
    out
}

const TIMELINE_CHARS: usize = 400;

fn entry(kind: &str, item: &Item, more: Option<String>, links: &dyn Links) -> String {
    let when = item
        .updated
        .as_deref()
        .map(|date| date.chars().take(10).collect::<String>())
        .unwrap_or_default();
    format!(
        "<li><span class=\"when\">{}</span><div><span class=\"kind\">{}</span>{}{}{}</div></li>",
        esc(&when),
        esc(kind),
        doc_link(&item.id, &item.title),
        more.map(|link| format!(" · {link}")).unwrap_or_default(),
        preview(item, Some(TIMELINE_CHARS), links),
    )
}

/// The note's text rendered as its own page renders it, with links resolved from its folder
fn preview(item: &Item, max: Option<usize>, links: &dyn Links) -> String {
    let body = without_title(&item.body, &item.title);
    let (text, cut) = match max {
        Some(max) => render::cut(body.trim(), max),
        None => (body.trim(), false),
    };
    format!(
        "<div class=\"md preview\">{}{}</div>",
        render::markdown(text, &*links.at(&item.path)),
        if cut { "<p class=\"cut\">…</p>" } else { "" }
    )
}

pub(crate) fn recent(
    changes: &[Change],
    filters: &UiFilters,
    facets: &Facets,
    side: &Side,
) -> Html<String> {
    let mut main = String::from("<h1>Recent changes</h1>");
    let _ = write!(
        main,
        "<form class=\"filters\" action=\"/ui/recent\" method=\"get\">{}{}<button type=\"submit\">Filter</button></form>",
        select(
            "project",
            "any project",
            &facets.projects,
            filters.project.as_deref()
        ),
        select(
            "source",
            "any source",
            &facets.sources,
            filters.source.as_deref()
        ),
    );
    main.push_str(&change_list(changes));
    layout(&Page::new("Recent", main), side)
}

/// Whether a toggle found its line changed since the page loaded
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lines {
    AsLoaded,
    Changed,
}

/// `lines` says a toggle found its line changed, so the page shows the file as it is now
pub(crate) fn tasks(
    groups: &Groups,
    filter: &Filter,
    facets: &Facets,
    today: &str,
    lines: Lines,
    side: &Side,
) -> Html<String> {
    let mut main = String::from("<h1>Tasks</h1>");
    let _ = write!(
        main,
        "<form class=\"filters\" action=\"/ui/tasks\" method=\"get\">{}\
<input type=\"text\" name=\"tag\" value=\"{}\" placeholder=\"tag\" aria-label=\"tag\">\
<input type=\"text\" name=\"path\" value=\"{}\" placeholder=\"path\" aria-label=\"path\">\
<label><input type=\"checkbox\" name=\"done\" value=\"true\"{}> done</label>\
<button type=\"submit\">Filter</button></form>",
        select(
            "project",
            "any project",
            &facets.projects,
            filter.project.as_deref()
        ),
        esc(filter.tag.as_deref().unwrap_or_default()),
        esc(filter.path.as_deref().unwrap_or_default()),
        if filter.done { " checked" } else { "" },
    );
    if lines == Lines::Changed {
        main.push_str("<p class=\"fail\">A task changed since the page loaded, so this is the list as it is now.</p>");
    }

    let sections = [
        ("Overdue", &groups.overdue),
        ("Today", &groups.today),
        ("Upcoming", &groups.upcoming),
        ("No date", &groups.no_date),
        ("Done", &groups.done),
    ];
    let mut any = false;
    for (name, items) in sections {
        if items.is_empty() {
            continue;
        }

        any = true;
        let _ = write!(
            main,
            "<section><h2 class=\"group\">{name}</h2><ul class=\"list tasks\">"
        );
        for item in items {
            main.push_str(&task_html(item, today));
        }
        main.push_str("</ul></section>");
    }
    if !any {
        main.push_str("<p class=\"empty\">No open tasks.</p>");
    }

    layout(&Page::new("Tasks", main), side)
}

fn task_html(item: &task::Item, today: &str) -> String {
    let due = item
        .due
        .as_deref()
        .map(|due| {
            let late = if !item.done && due < today {
                " late"
            } else {
                ""
            };
            format!(" <span class=\"due{late}\">{}</span>", esc(due))
        })
        .unwrap_or_default();
    let heading = item
        .heading
        .as_deref()
        .map(|heading| format!(" · {}", esc(heading)))
        .unwrap_or_default();
    format!(
        "<li class=\"task{done}\"><label><input type=\"checkbox\" data-path=\"{path}\" data-line=\"{line}\" data-hash=\"{hash}\"{checked}{disabled}> \
<span class=\"text\">{text}</span></label>{due}\
<div class=\"meta\">{link}{heading} · <span class=\"path\">{path}:{line}</span></div></li>",
        done = if item.done { " done" } else { "" },
        path = esc(&item.path),
        line = item.line,
        hash = esc(&item.hash),
        checked = if item.done { " checked" } else { "" },
        disabled = if item.writable { "" } else { " disabled" },
        text = esc(&item.text),
        link = doc_link(&item.id, &item.title),
    )
}

/// `uploaded` names the files the last upload stored, to say where each one went
pub(crate) fn inbox(inbox: &Inbox, uploaded: &[String], side: &Side) -> Html<String> {
    let mut main = String::from("<h1>Inbox</h1>");
    main.push_str(UPLOAD);
    if !uploaded.is_empty() {
        main.push_str("<section><h2>Uploaded</h2><ul class=\"list\">");
        for name in uploaded {
            let prefix = format!("{name}: ");
            let state = match inbox.filed.iter().find(|line| line.starts_with(&prefix)) {
                Some(line) => format!("filed: {}", esc(&line[prefix.len()..])),
                None if inbox.waiting.iter().flatten().any(|at| at == name) => {
                    "waiting for the labeler".into()
                }
                None => "stored".into(),
            };
            let _ = write!(
                main,
                "<li>{}<div class=\"meta\">{state}</div></li>",
                esc(name)
            );
        }
        main.push_str("</ul></section>");
    }

    if let Some(waiting) = &inbox.waiting {
        main.push_str("<section><h2>Waiting</h2>");
        if waiting.is_empty() {
            main.push_str("<p class=\"empty\">Nothing waits in the inbox.</p>");
        } else {
            main.push_str("<ul class=\"list\">");
            for name in waiting {
                let _ = write!(main, "<li class=\"path\">{}</li>", esc(name));
            }
            main.push_str("</ul>");
        }
        main.push_str("</section>");
    }
    main.push_str("<section><h2>Filed</h2>");
    if inbox.filed.is_empty() {
        main.push_str("<p class=\"empty\">The labeler has filed nothing yet.</p>");
    } else {
        main.push_str("<ul class=\"list\">");
        for line in &inbox.filed {
            let _ = write!(main, "<li class=\"path\">{}</li>", esc(line));
        }
        main.push_str("</ul>");
    }
    main.push_str("</section>");
    layout(&Page::new("Inbox", main), side)
}

/// The same tree as the left column, which hides its copy here except in the phone's drawer
pub(crate) fn tree(side: &Side) -> Html<String> {
    let main = if side.tree.is_empty() {
        "<h1>Notes</h1><p class=\"empty\">No notes to show.</p>".to_string()
    } else {
        format!(
            "<h1>Notes</h1><ul class=\"tree\">{}</ul>",
            tree_items(&side.tree, &side.writable, None)
        )
    };
    let mut page = Page::new("Notes", main);
    page.class = "tree-page";
    layout(&page, side)
}

/// `writable` names the sources the viewer may create notes in, and an open folder there links to a new note
pub(super) fn tree_items(nodes: &[Node], writable: &[String], current: Option<&str>) -> String {
    let mut out = String::new();
    for node in nodes {
        if let Some(id) = &node.id {
            let label = if node.title.is_empty() {
                &node.name
            } else {
                &node.title
            };
            let here = if current == Some(id.as_str()) {
                " aria-current=\"page\""
            } else {
                ""
            };
            let _ = write!(
                out,
                "<li><a href=\"/ui/docs/{}\"{here}>{}</a></li>",
                esc(id),
                esc(label)
            );
            continue;
        }
        // An open folder links to its parent, so a second click collapses it
        let (mark, target) = match &node.children {
            Some(_) => ("▾", parent(&node.path)),
            None => ("▸", node.path.as_str()),
        };
        let href = if target.is_empty() {
            "/ui/tree".to_string()
        } else {
            format!("/ui/tree?open={}", encode(target))
        };
        let _ = write!(
            out,
            "<li><a href=\"{}\" data-dir=\"{}\" aria-expanded=\"{}\">{} {}<span class=\"count\">{}</span></a>",
            href,
            esc(&node.path),
            node.children.is_some(),
            mark,
            esc(&node.name),
            node.count
        );
        let source = node.path.split('/').next().unwrap_or_default();
        if let Some(children) = &node.children {
            out.push_str("<ul>");
            if writable.iter().any(|name| name == source) {
                let _ = write!(
                    out,
                    "<li><a class=\"new\" href=\"/ui/new?dir={}\">+ new note</a></li>",
                    encode(&node.path)
                );
            }
            out.push_str(&tree_items(children, writable, current));
            out.push_str("</ul>");
        }
        out.push_str("</li>");
    }
    out
}

const UPLOAD: &str = r#"<form id="upload" class="drop" action="/ui/inbox" method="post">
<label>Drop files here, or pick them: <input type="file" name="file" multiple></label>
<button type="submit">Upload</button>
<p id="upload-status" class="meta" role="status"></p>
</form>
<script>
(() => {
  const form = document.getElementById("upload");
  const input = form.querySelector("input[type=file]");
  const status = document.getElementById("upload-status");
  async function send(files) {
    const stored = [];
    for (const file of files) {
      status.textContent = "Uploading " + file.name;
      const res = await fetch("/ui/inbox", {
        method: "POST",
        headers: { "x-filename": encodeURIComponent(file.name) },
        body: file,
      });
      if (!res.ok) {
        status.textContent = file.name + ": upload failed with " + res.status;
        return;
      }

      stored.push((await res.json()).name);
    }

    if (stored.length > 0) {
      location.href = "/ui/inbox?uploaded=" + encodeURIComponent(stored.join("/"));
    }
  }
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    send(input.files);
  });
  form.addEventListener("dragover", (event) => {
    event.preventDefault();
    form.classList.add("over");
  });
  form.addEventListener("dragleave", () => form.classList.remove("over"));
  form.addEventListener("drop", (event) => {
    event.preventDefault();
    form.classList.remove("over");
    send(event.dataTransfer.files);
  });
})();
</script>"#;

fn change_list(changes: &[Change]) -> String {
    if changes.is_empty() {
        return "<p class=\"empty\">No changes.</p>".into();
    }
    let mut out = String::from("<ol class=\"timeline\">");
    for change in changes {
        let project = change
            .project
            .as_deref()
            .map(|p| format!(" · {}", project_link(p)))
            .unwrap_or_default();
        let _ = write!(
            out,
            "<li><span class=\"when\">{}</span><div><span class=\"kind\">{}</span>{}<div class=\"path\">{}</div><div class=\"meta\">{}{project}</div></div></li>",
            esc(&change.ts.chars().take(10).collect::<String>()),
            esc(&change.kind),
            doc_link(&change.id, &change.title),
            esc(&change.path),
            esc(&change.scope)
        );
    }
    out.push_str("</ol>");
    out
}

/// Every session review as a diary: one heading per day, the newest first
pub(crate) fn reviews(
    (items, older): &(Vec<Item>, bool),
    project: Option<&str>,
    skip: usize,
    facets: &Facets,
    links: &dyn Links,
    side: &Side,
) -> Html<String> {
    let mut main = format!(
        "<h1>Session reviews</h1>\
<form class=\"filters\" action=\"/ui/reviews\" method=\"get\">{}<button type=\"submit\">Filter</button></form>\
<form class=\"find-page\" action=\"/ui\" method=\"get\" role=\"search\"><input type=\"hidden\" name=\"type\" value=\"{REVIEW_TYPE}\">\
<input type=\"search\" name=\"q\" placeholder=\"Search reviews\" aria-label=\"Search reviews\"><button type=\"submit\">Search</button></form>",
        select("project", "any project", &facets.projects, project)
    );
    if items.is_empty() {
        main.push_str("<p class=\"empty\">No session reviews.</p>");
    }

    let mut open = String::new();
    for item in items {
        let day: String = item
            .updated
            .iter()
            .flat_map(|at| at.chars().take(10))
            .collect();
        if day != open {
            let _ = write!(main, "<h2>{}</h2>", esc(&day));
            open = day;
        }
        main.push_str(&item_block(item, links));
    }
    if *older {
        let _ = write!(
            main,
            "<p><a rel=\"next\" href=\"/ui/reviews?project={}&amp;skip={}\">Older</a></p>",
            url_enc(project.unwrap_or_default()),
            skip.saturating_add(browse::REVIEWS_PAGE)
        );
    }
    layout(&Page::new("Session reviews", main), side)
}

fn session_list(sessions: &[Recent]) -> String {
    let mut out = String::from("<ol class=\"timeline\">");
    for session in sessions {
        let _ = write!(
            out,
            "<li><span class=\"when\">{}</span><div><span class=\"kind\">{}</span>{}",
            esc(&session.when),
            esc(&session.agent),
            doc_link(&session.id, &session.title)
        );
        for (label, text) in session.page_turns() {
            let _ = write!(
                out,
                "<span class=\"ctx\">{}: {}</span>",
                esc(label),
                esc(&text)
            );
        }
        out.push_str("</div></li>");
    }
    out.push_str("</ol>");
    out
}

fn item_block(item: &Item, links: &dyn Links) -> String {
    format!(
        "<div>{}<div class=\"path\">{}</div>{}</div>",
        doc_link(&item.id, &item.title),
        esc(&item.path),
        preview(item, None, links)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serve::ui::tests::{hit, item};

    #[test]
    fn a_long_memory_note_previews_as_markdown_cut_at_a_list_item() {
        let line = |n: usize| format!("- [Note {n}](note-{n}.md) {}\n", "word ".repeat(12));
        let mut long = item("long", "2026-10-01");
        long.body = (1..=10).map(line).collect();
        let project = Project {
            name: "shop".into(),
            rules: Vec::new(),
            memory_index: None,
            memory: vec![long],
            learnings: Vec::new(),
            handoff: None,
            sessions: Vec::new(),
            changes: Vec::new(),
        };
        let html = project_page(&project, &render::NoLinks, &Side::default()).0;
        assert!(
            html.contains("<div class=\"md preview\"><ul>\n<li>"),
            "{html}"
        );
        assert!(html.contains(">Note 1</a>"), "{html}");
        assert!(!html.contains(">Note 10</a>"), "{html}");
        assert!(
            html.contains("</ul>\n<p class=\"cut\">…</p></div>"),
            "{html}"
        );
        assert!(!html.contains("]("), "{html}");
    }

    #[test]
    fn search_hits_escape_titles_and_mark_the_query() {
        let html = home(
            "b",
            &UiFilters::default(),
            &Facets::default(),
            Some(&[hit()]),
            Vectors::Searched,
            &Side::default(),
        )
        .0;
        assert!(!html.contains("Keyword results only"));
        let skipped = home(
            "b",
            &UiFilters::default(),
            &Facets::default(),
            Some(&[hit()]),
            Vectors::Skipped,
            &Side::default(),
        )
        .0;
        assert!(skipped.contains("Keyword results only"), "{skipped}");
        assert!(html.contains("&lt;script&gt;"));
        assert!(!html.contains("<script>alert"));
        assert!(html.contains("a &amp; <mark>b</mark>"), "{html}");
        assert!(html.contains("/ui/docs/index:1"));
        assert!(html.contains("<h2 class=\"group\">Notes</h2>"), "{html}");
    }

    #[test]
    fn the_dropdown_groups_rows_and_offers_to_create_when_nothing_matches() {
        let row = |id: &str, path: &str, doc_type: &str| Row {
            id: id.into(),
            title: format!("Deploy {id}"),
            path: path.into(),
            doc_type: doc_type.into(),
            project: Some("infra".into()),
            snippet: "how we deploy".into(),
        };
        let rows = [
            row("index:3", "sessions/claude/x.md", "session"),
            row("index:1", "notes/deploy.md", "note"),
            row(
                "index:2",
                "vault/projects/infra/learnings/deploy/README.md",
                "learning",
            ),
        ];
        let html = complete(&rows, "deploy", Some("/ui/new?dir=notes&name=deploy"), None).0;
        let notes = html.find(">Notes<").unwrap();
        let learnings = html.find(">Learnings<").unwrap();
        let sessions = html.find(">Sessions<").unwrap();
        assert!(notes < learnings && learnings < sessions, "{html}");
        assert!(
            html.contains("<span class=\"src\">notes · infra</span>"),
            "{html}"
        );
        assert!(html.contains("<mark>deploy</mark>"), "{html}");
        assert!(!html.contains("Create note"), "{html}");
        assert!(!html.contains("data-link"), "{html}");

        let html = complete(&rows, "deploy", None, Some("notes/journal/today.md")).0;
        assert!(html.contains("data-link=\"deploy\""), "{html}");
        assert!(
            html.contains("data-link=\"vault/projects/infra/learnings/deploy/README\""),
            "{html}"
        );

        let html = complete(
            &[],
            "fresh idea",
            Some("/ui/new?dir=notes&name=fresh%20idea"),
            None,
        )
        .0;
        assert!(html.contains("Create note ‘fresh idea’"), "{html}");
        assert!(
            html.contains("href=\"/ui/new?dir=notes&amp;name=fresh%20idea\""),
            "{html}"
        );
        assert_eq!(complete(&[], "x", None, None).0, "");
    }
}
