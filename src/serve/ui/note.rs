use std::fmt::Write as _;

use axum::response::Html;

use super::day::{day_links, day_notes, month_grid};
use super::session::session_body;
use super::{
    NoteView, Page, Side, crumbs, doc_link, esc, highlight, layout, project_link, version,
};
use crate::read::search::{Note, Ref};
use crate::serve::browse::Mention;
use crate::serve::render::{self, Links};
use crate::text::frontmatter;
use crate::text::marks::strip_marks;
use crate::vault::edit::{self, Loaded};

/// Frontmatter keys About already shows from the index, and the title the heading shows
const ABOUT_KEYS: &[&str] = &["title", "type", "scope", "project", "created", "updated"];

pub(crate) fn note(note: &Note, view: &NoteView, links: &dyn Links, side: &Side) -> Html<String> {
    let session = note.doc_type == "session";
    let mut main = format!("<h1>{}</h1>", esc(&note.title));
    let mut meta = vec![esc(&note.doc_type)];
    if let Some(project) = &note.project {
        meta.push(project_link(project));
    }
    if note.status != "active" {
        meta.push(esc(&note.status));
    }
    if let Some(date) = note.updated.as_deref().or(note.created.as_deref()) {
        meta.push(esc(&date.chars().take(10).collect::<String>()));
    }
    if view.edit {
        meta.push(format!(
            "<a href=\"/ui/edit/{}\">edit</a>",
            esc(&render::path_enc(&note.path))
        ));
    }
    let _ = write!(main, "<p class=\"meta\">{}</p>", meta.join(" · "));
    if let Some(url) = &note.url {
        let _ = write!(
            main,
            "<p class=\"meta\"><a class=\"ext\" href=\"{}\" rel=\"noopener noreferrer\">{}</a></p>",
            esc(url),
            esc(url)
        );
    }

    // The properties show once, in About, and frontmatter that is not a map stays in the page
    let yaml = frontmatter::split_raw(&note.body).map_or("", |(yaml, _)| yaml);
    let props = render::property_rows(yaml, &links.types(), links, ABOUT_KEYS);
    let bad_yaml = match props {
        None if !yaml.trim().is_empty() => format!("<pre class=\"fm\">{}</pre>", esc(yaml.trim())),
        _ => String::new(),
    };
    let mut info = String::new();
    if let Some(nav) = &view.daily {
        main.push_str(&day_links(nav));
        info.push_str(&month_grid(&nav.month, &nav.date));
        info.push_str(&day_notes(nav, &note.id));
    }
    if session {
        main.push_str(&bad_yaml);
        main.push_str(&session_body(&strip_marks(&note.body).text, links));
    } else {
        // The hash lets the copy-link button add a block id to the file the page shows
        let hash = if view.edit {
            format!(" data-hash=\"{}\"", edit::hash(note.body.as_bytes()))
        } else {
            String::new()
        };
        let body = without_title(&note.body, &note.title);
        let _ = write!(
            main,
            "<div class=\"md\"{hash}>{}{}</div>",
            bad_yaml,
            render::markdown(frontmatter::body(&body), links)
        );
        let headings: Vec<_> = render::headings(frontmatter::body(&note.body))
            .into_iter()
            .filter(|heading| (2..=4).contains(&heading.level))
            .collect();
        if headings.len() > 1 {
            info.push_str("<div class=\"outline-box\"><h2>On this page</h2><ul class=\"outline\">");
            for heading in headings {
                let _ = write!(
                    info,
                    "<li class=\"h{}\"><a href=\"#{}\">{}</a></li>",
                    heading.level,
                    esc(&heading.id),
                    esc(&heading.text)
                );
            }
            info.push_str("</ul></div>");
        }
        main.push_str(&backlinks_html(view));
    }

    if session {
        refs("Distilled notes", &note.backlinks, &mut info);
    } else if !view.backlinks.is_empty() {
        let _ = write!(
            info,
            "<div class=\"linked\"><h2>Linked from ({})</h2><ul>",
            view.backlinks.len()
        );
        for link in &view.backlinks {
            let _ = write!(info, "<li>{}</li>", doc_link(&link.id, &link.title));
        }
        info.push_str("</ul></div>");
    }
    refs("Links", &note.links, &mut info);
    if !view.similar.is_empty() {
        info.push_str("<h2>Similar</h2><ul>");
        for hit in &view.similar {
            let _ = write!(info, "<li>{}</li>", doc_link(&hit.id, &hit.title));
        }
        info.push_str("</ul>");
    }
    info.push_str("<h2>About</h2><table class=\"fm\"><tbody>");
    let mut about = vec![
        // A long path breaks after a slash before it breaks inside a name
        ("path", esc(&note.path).replace('/', "/<wbr>")),
        ("type", esc(&note.doc_type)),
        ("scope", esc(&note.scope)),
    ];
    if let Some(project) = &note.project {
        about.push(("project", project_link(project)));
    }
    for (label, value) in [("created", &note.created), ("updated", &note.updated)] {
        if let Some(value) = value {
            about.push((label, esc(value)));
        }
    }
    for (label, value) in about {
        let _ = write!(info, "<tr><th>{label}</th><td>{value}</td></tr>");
    }
    info.push_str(props.as_deref().unwrap_or_default());
    info.push_str("</tbody></table>");

    let mut page = Page::new(&note.title, main);
    page.crumbs = crumbs(&note.path);
    page.info = info;
    page.doc = Some((&note.id, &note.title, &note.path));
    if session {
        page.class = "session-page";
    }
    layout(&page, side)
}

/// Drops a first `# heading` that repeats the title, since the page already shows the title
pub(super) fn without_title(content: &str, title: &str) -> String {
    let body = frontmatter::body(content);
    let head = &content[..content.len() - body.len()];
    let trimmed = body.trim_start();
    match trimmed.split_once('\n') {
        Some((first, rest)) if first.trim_end() == format!("# {}", title.trim()) => {
            format!("{head}{rest}")
        }
        None if trimmed.trim_end() == format!("# {}", title.trim()) => head.to_string(),
        _ => content.to_string(),
    }
}

fn backlinks_html(view: &NoteView) -> String {
    let mut out = String::from("<section class=\"backlinks\">");
    let _ = write!(out, "<h2>Linked from ({})</h2>", view.backlinks.len());
    if view.backlinks.is_empty() {
        out.push_str("<p class=\"empty\">No note links here.</p>");
    } else {
        out.push_str(&mention_list(&view.backlinks));
    }
    if !view.mentions.is_empty() {
        let _ = write!(
            out,
            "<details><summary>Unlinked mentions ({})</summary>{}</details>",
            view.mentions.len(),
            mention_list(&view.mentions)
        );
    }
    out.push_str("</section>");
    out
}

fn mention_list(items: &[Mention]) -> String {
    let mut out = String::from("<ul>");
    for item in items {
        let embed = if item.embed {
            " <span class=\"meta\">embeds it</span>"
        } else {
            ""
        };
        let _ = write!(
            out,
            "<li>{}{embed}<span class=\"ctx\">{}</span></li>",
            doc_link(&item.id, &item.title),
            highlight(&item.context, &item.marks)
        );
    }
    out.push_str("</ul>");
    out
}

/// The editor posts JSON, so a cross-site post fails its CORS preflight like the upload
pub(crate) fn editor(loaded: &Loaded, side: &Side) -> Html<String> {
    let main = format!(
        "<h1>{}</h1>\
<div id=\"editor\" class=\"editor\" data-path=\"{}\" data-hash=\"{}\" data-calc=\"/ui/assets/calc.wasm?v={}\">\
<div class=\"bar\"><button id=\"save\" type=\"button\">Save</button>\
<button id=\"rename\" type=\"button\">Rename or move</button>\
<button id=\"delete\" type=\"button\">Delete</button>\
<span id=\"edit-status\" class=\"meta\" role=\"status\"></span></div>\
<div id=\"conflict\" class=\"conflict\" hidden>\
<div><h2>The file now</h2><pre id=\"theirs\"></pre><button id=\"keep-theirs\" type=\"button\">Keep this version</button></div>\
<div><h2>Your edit</h2><pre id=\"mine\"></pre><button id=\"keep-mine\" type=\"button\">Keep my version</button></div>\
</div>\
<div class=\"panes\"><div class=\"write\">\
<textarea id=\"text\" spellcheck=\"true\" aria-label=\"Note text\">{}</textarea>\
<div id=\"picker\" class=\"picker\" role=\"listbox\" hidden></div></div>\
<div id=\"preview\" class=\"md\"></div></div></div>{EDITOR}",
        esc(loaded.path.rsplit('/').next().unwrap_or(&loaded.path)),
        esc(&loaded.path),
        esc(&loaded.hash),
        version(),
        esc(&loaded.text),
    );
    let mut page = Page::new(&loaded.path, main);
    page.crumbs = crumbs(&loaded.path);
    page.class = "editor-page";
    layout(&page, side)
}

pub(crate) fn new_note(dir: &str, name: &str, templates: &[String], side: &Side) -> Html<String> {
    let picker = if templates.is_empty() {
        String::new()
    } else {
        let mut out = String::from(
            "<select id=\"template\" aria-label=\"Template\"><option value=\"\">Folder template</option>",
        );
        for path in templates {
            let label = path
                .rsplit('/')
                .next()
                .unwrap_or(path)
                .trim_end_matches(".md");
            let _ = write!(
                out,
                "<option value=\"{}\">{}</option>",
                esc(path),
                esc(label)
            );
        }
        out.push_str("</select>");
        out
    };
    let main = format!(
        "<h1>New note</h1><p class=\"path\">{}</p>\
<form id=\"new\" class=\"bar\" data-dir=\"{}\">\
<input id=\"name\" type=\"text\" placeholder=\"Note name (optional)\" aria-label=\"Note name\" value=\"{}\" autofocus>\
{picker}<button type=\"submit\">Create</button>\
<span id=\"new-status\" class=\"meta\" role=\"status\"></span></form>{NEW}",
        crumbs(dir),
        esc(dir),
        esc(name),
    );
    let mut page = Page::new("New note", main);
    page.crumbs = crumbs(dir);
    layout(&page, side)
}

/// What the capture page starts with, from the bookmarklet's query
#[derive(Debug, Default, Clone, serde::Deserialize)]
pub(crate) struct CaptureForm {
    pub text: Option<String>,
    pub url: Option<String>,
    pub title: Option<String>,
    pub selection: Option<String>,
}

pub(crate) fn capture(form: &CaptureForm, side: &Side) -> Html<String> {
    let value = |field: &Option<String>| esc(field.as_deref().unwrap_or_default());
    let inbox = form.url.as_deref().is_some_and(|url| !url.is_empty());
    let checked = |on: bool| if on { " checked" } else { "" };
    let main = format!(
        "<h1>Capture</h1>\
<form id=\"capture\" class=\"capture\">\
<p><textarea id=\"capture-text\" aria-label=\"Text\" placeholder=\"A thought, a task, a link\" autofocus>{text}</textarea></p>\
<p><input id=\"capture-url\" type=\"text\" aria-label=\"Link\" placeholder=\"Link\" value=\"{url}\"></p>\
<p><input id=\"capture-title\" type=\"text\" aria-label=\"Link title\" placeholder=\"Link title\" value=\"{title}\"></p>\
<p><textarea id=\"capture-selection\" aria-label=\"Selection\" placeholder=\"Quote\">{selection}</textarea></p>\
<p class=\"bar\"><label><input type=\"radio\" name=\"target\" value=\"daily\"{daily}> Today's note</label> \
<label><input type=\"radio\" name=\"target\" value=\"inbox\"{inbox}> Inbox</label> \
<button type=\"submit\">Save</button> <span id=\"capture-status\" class=\"meta\" role=\"status\"></span></p>\
</form>\
<p class=\"meta\">Drag this to the bookmarks bar to capture any page: <a id=\"bookmarklet\" href=\"#\">Capture to brain</a></p>{CAPTURE}",
        text = value(&form.text),
        url = value(&form.url),
        title = value(&form.title),
        selection = value(&form.selection),
        daily = checked(!inbox),
        inbox = checked(inbox),
    );
    layout(&Page::new("Capture", main), side)
}

const CAPTURE: &str = r#"<script>
(() => {
  const form = document.getElementById("capture");
  const status = document.getElementById("capture-status");
  const field = (id) => document.getElementById("capture-" + id).value;
  const open = "window.open('" + location.origin + "/ui/capture?'+new URLSearchParams({url:location.href,title:document.title,selection:String(getSelection())}),'brain','width=560,height=640')";
  document.getElementById("bookmarklet").href = "javascript:(()=>{" + open + "})()";
  async function save() {
    status.textContent = "Saving";
    const res = await fetch("/ui/api/capture", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        text: field("text"),
        url: field("url"),
        title: field("title"),
        selection: field("selection"),
        target: form.querySelector("input[name=target]:checked").value,
      }),
    });
    if (!res.ok) {
      status.textContent = "Capture failed with " + res.status;
      return;
    }

    status.textContent = "Saved to " + (await res.json()).path;
    form.reset();
    if (window.opener) {
      setTimeout(() => window.close(), 800);
    }
  }
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    save();
  });
  form.addEventListener("keydown", (event) => {
    if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
      event.preventDefault();
      save();
    }
  });
})();
</script>"#;

const NEW: &str = r#"<script>
(() => {
  const form = document.getElementById("new");
  const status = document.getElementById("new-status");
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const res = await fetch("/ui/api/create", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        dir: form.dataset.dir,
        name: document.getElementById("name").value,
        template: document.getElementById("template")?.value || null,
      }),
    });
    if (res.ok) {
      const saved = await res.json();
      location.href = "/ui/edit/" + saved.path.split("/").map(encodeURIComponent).join("/");
      return;
    }

    status.textContent = res.status === 409 ? "A note with that name is already there" : "Create failed with " + res.status;
  });
})();
</script>"#;

const EDITOR: &str = r#"<script>
(() => {
  const root = document.getElementById("editor");
  const text = document.getElementById("text");
  const preview = document.getElementById("preview");
  const status = document.getElementById("edit-status");
  const picker = document.getElementById("picker");
  const conflict = document.getElementById("conflict");
  const path = root.dataset.path;
  let hash = root.dataset.hash;
  let saved = text.value;
  // Unsaved text stays in this browser until the server confirms the save, so a timeout loses nothing
  const DRAFT = "brain.draft:" + path;
  let previewTimer = null;
  let suggestTimer = null;
  let choices = [];
  let picked = 0;

  const encodePath = (value) => value.split("/").map(encodeURIComponent).join("/");

  async function post(url, body) {
    const res = await fetch(url, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
    });
    let data = null;
    try {
      data = await res.json();
    } catch (err) {
      data = null;
    }

    return { ok: res.ok, status: res.status, data };
  }

  async function render() {
    const res = await post("/ui/api/preview", { path, text: text.value });
    if (res.ok) {
      preview.innerHTML = res.data.html;
    }
  }

  // Loaded at the first `calc` block, so a note with no math fetches nothing
  let calc = null;

  function loadCalc() {
    if (calc === null) {
      calc = WebAssembly.instantiateStreaming(fetch(root.dataset.calc), { env: { now: () => performance.now() } })
        .then((loaded) => loaded.instance.exports);
    }

    return calc;
  }

  // The text of each fenced `calc` block, as the server's markdown parser finds them in most notes
  function calcBlocks(value) {
    const blocks = [];
    let fence = null;
    let lines = [];
    for (const line of value.split("\n")) {
      if (fence === null) {
        const open = line.match(/^ {0,3}(`{3,}|~{3,})(.*)$/);
        if (open) {
          fence = { mark: open[1], calc: open[2].trim().split(/\s+/)[0] === "calc" };
          lines = [];
        }

        continue;
      }

      const close = line.match(/^ {0,3}(`{3,}|~{3,})\s*$/);
      if (close && close[1][0] === fence.mark[0] && close[1].length >= fence.mark.length) {
        if (fence.calc) {
          blocks.push(lines.join("\n"));
        }

        fence = null;
        continue;
      }

      lines.push(line);
    }

    if (fence !== null && fence.calc) {
      blocks.push(lines.join("\n"));
    }

    return blocks;
  }

  // The same markup as the server's `calc_end` in src/serve/render.rs
  function calcLine(record) {
    const [kind, output, source] = record.split("\x1f");
    const line = document.createElement("span");
    line.className = "line";
    const expr = document.createElement("span");
    expr.className = "expr";
    expr.textContent = source;
    line.append(expr);
    if (kind === "v" || kind === "e") {
      const result = document.createElement("output");
      result.className = kind === "v" ? "value" : "error";
      if (kind === "e") {
        result.title = output;
      }

      result.textContent = output;
      line.append(result);
    }

    return line;
  }

  // Shows results on each keystroke, before the server's preview catches up
  async function liveCalc() {
    const blocks = calcBlocks(text.value);
    if (blocks.length === 0) {
      return;
    }

    const engine = await loadCalc();
    const shown = preview.querySelectorAll("pre.calc > code");
    if (shown.length !== blocks.length) {
      return;
    }

    const input = new TextEncoder().encode(blocks.join("\0"));
    const at = engine.alloc(input.length);
    new Uint8Array(engine.memory.buffer, at, input.length).set(input);
    const length = engine.eval(at, input.length);
    const out = new TextDecoder().decode(new Uint8Array(engine.memory.buffer, engine.out(), length));
    out.split("\x1d").slice(0, -1).forEach((block, index) => {
      const kept = Array.from(shown[index].children);
      const lines = block.split("\x1e").slice(0, -1).map((record, at) => {
        // The wasm engine has no rates, so the server's result for a conversion stays
        const [kind, output, source] = record.split("\x1f");
        const old = kept[at];
        if (kind === "e" && output === "rates not available" && old && old.querySelector(".expr").textContent === source && old.querySelector("output.value")) {
          return old;
        }

        return calcLine(record);
      });
      shown[index].replaceChildren(...lines);
    });
  }

  function keepDraft() {
    try {
      if (text.value === saved) {
        localStorage.removeItem(DRAFT);
      } else {
        localStorage.setItem(DRAFT, JSON.stringify({ text: text.value, hash }));
      }
    } catch (err) {
      // Private mode or a full store, the page still saves
    }
  }

  // A draft from an earlier visit comes back in the box. When the file changed since, both show
  function restoreDraft() {
    let draft = null;
    try {
      draft = JSON.parse(localStorage.getItem(DRAFT));
    } catch (err) {
      draft = null;
    }
    if (!draft || typeof draft.text !== "string" || draft.text === text.value) {
      keepDraft();
      return;
    }

    if (draft.hash === hash) {
      text.value = draft.text;
      status.textContent = "Restored unsaved text from this browser";
      return;
    }

    showConflict({ text: text.value, hash });
    text.value = draft.text;
    document.getElementById("mine").textContent = draft.text;
    status.textContent = "This browser kept an unsaved edit, and the file changed since. Keep one version";
  }

  async function save() {
    status.textContent = "Saving";
    const value = text.value;
    keepDraft();
    let res = null;
    try {
      res = await post("/ui/api/save", { path, text: value, hash });
    } catch (err) {
      status.textContent = "Save failed, the text is kept in this browser";
      return;
    }
    if (res.ok) {
      hash = res.data.hash;
      saved = value;
      conflict.hidden = true;
      keepDraft();
      status.textContent = text.value === value ? "Saved" : "Saved, newer text is not saved yet";
      return;
    }

    if (res.status === 409 && res.data && res.data.error === "conflict") {
      showConflict(res.data);
      return;
    }

    status.textContent = "Save failed with " + res.status + ", the text is kept in this browser";
  }

  function showConflict(now) {
    conflict.hidden = false;
    document.getElementById("theirs").textContent = now.text;
    document.getElementById("mine").textContent = text.value;
    status.textContent = "The file changed since you opened it. Keep one version";
    document.getElementById("keep-mine").onclick = () => {
      hash = now.hash;
      save();
    };
    document.getElementById("keep-theirs").onclick = () => {
      hash = now.hash;
      text.value = now.text;
      saved = now.text;
      keepDraft();
      conflict.hidden = true;
      status.textContent = "Loaded the file as it is now";
      render();
    };
  }

  async function rename() {
    if (text.value !== saved) {
      status.textContent = "Save before you rename";
      return;
    }

    const to = prompt("New path, with the source first", path);
    if (!to || to === path) {
      return;
    }

    const res = await post("/ui/api/rename", { from: path, to, hash });
    if (res.ok) {
      location.href = "/ui/edit/" + encodePath(res.data.path);
      return;
    }

    status.textContent = res.status === 409 ? "That path is taken, or the file changed" : "Rename failed with " + res.status;
  }

  async function remove() {
    if (!confirm("Move " + path + " to the trash?")) {
      return;
    }

    const res = await post("/ui/api/delete", { path, hash });
    if (res.ok) {
      try {
        localStorage.removeItem(DRAFT);
      } catch (err) {
        // The draft only matters to this page
      }
      location.href = "/ui/tree?open=" + encodeURIComponent(path.slice(0, path.lastIndexOf("/")));
      return;
    }

    status.textContent = res.status === 409 ? "The file changed since you opened it" : "Delete failed with " + res.status;
  }

  function typedLink() {
    const before = text.value.slice(0, text.selectionStart);
    const match = before.match(/\[\[([^\]\n|#]*)$/);
    return match ? match[1] : null;
  }

  function closePicker() {
    picker.hidden = true;
    choices = [];
  }

  function mark() {
    choices.forEach((row, at) => row.classList.toggle("on", at === picked));
    if (choices[picked]) {
      choices[picked].scrollIntoView({ block: "nearest" });
    }
  }

  function pick(at) {
    const typed = typedLink();
    if (typed === null || !choices[at]) {
      closePicker();
      return;
    }

    const caret = text.selectionStart;
    const start = caret - typed.length;
    const insert = choices[at].dataset.link + "]]";
    const after = text.value.slice(caret).startsWith("]]") ? text.value.slice(caret + 2) : text.value.slice(caret);
    text.value = text.value.slice(0, start) + insert + after;
    text.selectionStart = text.selectionEnd = start + insert.length;
    closePicker();
    render();
  }

  async function suggest() {
    const typed = typedLink();
    if (typed === null || typed.trim() === "") {
      closePicker();
      return;
    }

    const query = "/ui/api/complete?q=" + encodeURIComponent(typed) + "&from=" + encodeURIComponent(path);
    const res = await fetch(query);
    if (!res.ok || typedLink() !== typed) {
      return;
    }

    picker.innerHTML = await res.text();
    choices = Array.from(picker.querySelectorAll(".row[data-link]"));
    choices.forEach((row, at) => {
      row.addEventListener("mousedown", (event) => {
        event.preventDefault();
        pick(at);
      });
    });
    picked = 0;
    picker.hidden = choices.length === 0;
    mark();
  }

  text.addEventListener("input", () => {
    keepDraft();
    liveCalc().catch(() => {});
    clearTimeout(previewTimer);
    previewTimer = setTimeout(render, 250);
    clearTimeout(suggestTimer);
    suggestTimer = setTimeout(suggest, 150);
  });
  text.addEventListener("keydown", (event) => {
    if ((event.metaKey || event.ctrlKey) && event.key === "s") {
      event.preventDefault();
      save();
      return;
    }

    if (picker.hidden) {
      return;
    }

    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      picked = (picked + (event.key === "ArrowDown" ? 1 : choices.length - 1)) % choices.length;
      mark();
    } else if (event.key === "Enter" || event.key === "Tab") {
      event.preventDefault();
      pick(picked);
    } else if (event.key === "Escape") {
      closePicker();
    }
  });
  text.addEventListener("blur", closePicker);
  window.addEventListener("beforeunload", (event) => {
    if (text.value !== saved) {
      event.preventDefault();
    }
  });
  document.getElementById("save").addEventListener("click", save);
  document.getElementById("rename").addEventListener("click", rename);
  document.getElementById("delete").addEventListener("click", remove);
  restoreDraft();
  render();
})();
</script>"#;

fn refs(title: &str, items: &[Ref], out: &mut String) {
    if items.is_empty() {
        return;
    }
    let _ = write!(out, "<h2>{}</h2><ul>", esc(title));
    for item in items {
        let _ = write!(out, "<li>{}</li>", doc_link(&item.id, &item.title));
    }
    out.push_str("</ul>");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serve::ui::tests::sample_note;

    #[test]
    fn a_note_page_shows_the_outline_backlinks_with_context_and_metadata() {
        let note = sample_note(
            "learning",
            "---\ntags: [a, b]\n---\n\n## First\n\ntext\n\n## Second\n\n### Deeper\n",
        );
        let view = NoteView {
            backlinks: vec![Mention {
                id: "index:7".into(),
                title: "Gamma".into(),
                path: "vault/g.md".into(),
                context: "see [[a]] for this".into(),
                marks: vec!["a".into()],
                embed: false,
            }],
            mentions: vec![Mention {
                id: "index:8".into(),
                title: "Delta".into(),
                path: "vault/d.md".into(),
                context: "Alpha came up".into(),
                marks: vec!["Alpha".into()],
                embed: false,
            }],
            edit: true,
            ..NoteView::default()
        };
        let html = super::note(&note, &view, &render::NoLinks, &Side::default()).0;
        for want in [
            "<h2>On this page</h2>",
            "<li class=\"h2\"><a href=\"#first\">First</a></li>",
            "<li class=\"h3\"><a href=\"#deeper\">Deeper</a></li>",
            "<h2>Linked from (1)</h2>",
            "see [[<mark>a</mark>]] for this",
            "<details><summary>Unlinked mentions (1)</summary>",
            "<mark>Alpha</mark> came up",
            "<tr><th>tags</th><td><ul class=\"items\"><li><a class=\"tag\" href=\"/ui/tags/a\">#a</a></li>",
            "href=\"/ui/edit/vault/a.md\"",
            "/ui/docs/index:2",
            "data-doc=\"index:1\"",
            "<th>path</th><td>vault/<wbr>a.md</td>",
        ] {
            assert!(html.contains(want), "{want}: {html}");
        }

        let html = super::note(
            &note,
            &NoteView::default(),
            &render::NoLinks,
            &Side::default(),
        )
        .0;
        assert!(!html.contains("/ui/edit/"));
        assert!(html.contains("No note links here."));

        let repeated = sample_note(
            "note",
            "---\ntitle: Alpha\ntype: note\nstatus: draft\n---\n\n# Alpha\n\nbody\n",
        );
        let html = super::note(
            &repeated,
            &NoteView::default(),
            &render::NoLinks,
            &Side::default(),
        )
        .0;
        assert_eq!(html.matches("<h1").count(), 1, "{html}");
        assert!(html.contains("<p>body</p>"), "{html}");
        assert!(!html.contains("<th>title</th>"), "{html}");
        assert_eq!(html.matches("<th>type</th>").count(), 1, "{html}");
        assert_eq!(
            html.matches("<tr><th>status</th><td>draft</td></tr>")
                .count(),
            1,
            "{html}"
        );
        let about = html.find("<h2>About</h2>").unwrap();
        assert!(html.find("<th>status</th>").unwrap() > about, "{html}");
    }

    #[test]
    fn frontmatter_that_is_not_a_map_stays_on_the_page() {
        let note = sample_note("note", "---\n- a\n- b\n---\n\nbody\n");
        let html = super::note(
            &note,
            &NoteView::default(),
            &render::NoLinks,
            &Side::default(),
        )
        .0;
        assert!(html.contains("<pre class=\"fm\">- a\n- b</pre>"), "{html}");
    }
}
