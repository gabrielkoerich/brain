use std::collections::HashMap;

use super::*;
use crate::eval::Outcome;
use crate::read::search::{Hit, Note, Ref};
use crate::serve::browse::{Facets, Inbox, Item, Project, TagCount, Tagged, Topic};
use crate::serve::render;
use crate::text::props::Types;
use crate::vault::edit::Loaded;
use crate::vault::task::{Filter, Groups};

pub(super) fn hit() -> Hit {
    Hit {
        id: "index:1".into(),
        chunk_id: 0,
        path: "vault/x.md".into(),
        title: "<script>alert(1)</script>".into(),
        doc_type: "note".into(),
        scope: "global".into(),
        project: None,
        status: "active".into(),
        heading: None,
        snippet: "a & b".into(),
        score: 1.0,
        url: None,
        date: None,
        line: None,
        evidence: None,
        role: None,
        parent: None,
        reruns: 0,
    }
}

pub(super) fn sample_note(doc_type: &str, body: &str) -> Note {
    Note {
        id: "index:1".into(),
        path: "vault/a.md".into(),
        title: "Alpha".into(),
        doc_type: doc_type.into(),
        scope: "project".into(),
        project: Some("shop".into()),
        status: "active".into(),
        rev: 1,
        created: None,
        updated: Some("2026-10-29T10:00:00Z".into()),
        url: None,
        links: vec![Ref {
            id: "index:2".into(),
            path: "vault/b.md".into(),
            title: "Beta".into(),
            kind: None,
        }],
        broken: Vec::new(),
        backlinks: Vec::new(),
        body: body.into(),
        section: None,
        lines: None,
        turns: None,
        total: None,
        cite: "[[vault/a]]".into(),
    }
}

pub(super) fn item(title: &str, updated: &str) -> Item {
    Item {
        id: "index:9".into(),
        path: format!("vault/projects/shop/memory/{title}.md"),
        title: title.into(),
        body: format!("{title} body"),
        updated: Some(updated.into()),
    }
}

/// Every page carries the top bar, the search box, the left column and the shared assets
fn assert_layout(name: &str, html: &str) {
    for want in [
        "<header class=\"top\">",
        "<input id=\"q\" type=\"search\" name=\"q\"",
        "<div id=\"complete\" class=\"complete\"",
        "<nav id=\"side\" class=\"side\"",
        "<main class=\"main\"",
        "/ui/assets/app.css?v=",
        "/ui/assets/app.js?v=",
        "localStorage.getItem(\"brain.prefs\")",
        "<button class=\"theme\"",
        "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">",
    ] {
        assert!(html.contains(want), "{name} lacks {want}: {html}");
    }
    assert!(!html.contains("<style>"), "{name} inlines its own styles");
    let between = |start: &str, end: &str| {
        let from = html.find(start).unwrap_or_else(|| panic!("{name}: {html}"));
        let to = from
            + html[from..]
                .find(end)
                .unwrap_or_else(|| panic!("{name}: {html}"));
        &html[from..to]
    };
    let logout = "<form class=\"logout\" method=\"post\" action=\"/ui/logout\">";
    assert!(
        between("<header class=\"top\">", "</header>").contains(logout),
        "{name} has no logout in the top bar: {html}"
    );
    assert!(
        !between("<nav id=\"side\"", "</nav>").contains("/ui/logout"),
        "{name} has a logout in the left column: {html}"
    );
    assert_eq!(html.matches("/ui/logout").count(), 1, "{name}: {html}");
}

#[test]
fn every_page_uses_the_shared_layout() {
    let side = Side {
        projects: vec!["shop".into()],
        ..Side::default()
    };
    let facets = Facets::default();
    let loaded = Loaded {
        path: "notes/a.md".into(),
        text: "hi".into(),
        hash: "abc".into(),
    };
    let project = Project {
        name: "shop".into(),
        rules: Vec::new(),
        memory_index: None,
        memory: vec![item("old", "2026-01-01"), item("new", "2026-10-01")],
        learnings: vec![Topic {
            name: "deploy".into(),
            compiled: Some(item("deploy", "2026-05-01")),
            entries: None,
        }],
        handoff: None,
        sessions: Vec::new(),
        changes: Vec::new(),
    };
    let outcome = Outcome {
        ran_at: "2026-10-30".into(),
        reports: Vec::new(),
        failures: vec!["recall below 0.9".into()],
        newest: None,
    };
    let pages = [
        (
            "home",
            home(
                "",
                &UiFilters::default(),
                &facets,
                None,
                Vectors::Searched,
                &side,
            )
            .0,
        ),
        (
            "results",
            home(
                "q",
                &UiFilters::default(),
                &facets,
                Some(&[hit()]),
                Vectors::Searched,
                &side,
            )
            .0,
        ),
        (
            "note",
            note(
                &sample_note("note", "hello"),
                &NoteView::default(),
                &render::NoLinks,
                &side,
            )
            .0,
        ),
        (
            "session",
            note(
                &sample_note("session", "## user\n\nhi\n"),
                &NoteView::default(),
                &render::NoLinks,
                &side,
            )
            .0,
        ),
        ("projects", projects(&facets, &side).0),
        ("project", super::project(&project, &side).0),
        (
            "recent",
            recent(&[], &UiFilters::default(), &facets, &side).0,
        ),
        ("inbox", inbox(&Inbox::default(), &[], &side).0),
        ("tree", tree(&[], &[], &side).0),
        ("editor", editor(&loaded, &side).0),
        ("new", new_note("notes/work", "fresh", &[], &side).0),
        ("eval", eval(None, &[], &side).0),
        ("eval run", eval(Some(&outcome), &[], &side).0),
        ("missing", missing_note(&side).0),
        (
            "tasks",
            tasks(
                &Groups::default(),
                &Filter::default(),
                &facets,
                "2026-10-31",
                Lines::AsLoaded,
                &side,
            )
            .0,
        ),
        (
            "tags",
            tags(
                &[
                    TagCount {
                        tag: "work".into(),
                        count: 2,
                    },
                    TagCount {
                        tag: "work/q4".into(),
                        count: 1,
                    },
                ],
                &side,
            )
            .0,
        ),
        (
            "tag",
            tag(
                &Tagged {
                    tag: "work/q4".into(),
                    columns: vec![("due".into(), None)],
                    schema: None,
                    notes: Vec::new(),
                },
                &Types::new(),
                &render::NoLinks,
                &side,
            )
            .0,
        ),
    ];
    for (name, html) in &pages {
        assert_layout(name, html);
        assert!(html.contains("/ui/projects/shop"), "{name}: {html}");
    }

    // Only the editor knows where the calc engine is, and only its script fetches it
    for (name, html) in &pages {
        assert_eq!(
            html.contains("/ui/assets/calc.wasm?v="),
            *name == "editor",
            "{name}"
        );
    }

    let nested = &pages.iter().find(|(name, _)| *name == "tags").unwrap().1;
    assert!(
        nested.contains("<li><a class=\"tag\" href=\"/ui/tags/work\">#work</a><span class=\"count\">2</span><ul><li><a class=\"tag\" href=\"/ui/tags/work/q4\">#q4</a><span class=\"count\">1</span></li></ul></li>"),
        "{nested}"
    );

    let project = &pages[5].1;
    let new = project.find(">new</a>").unwrap();
    let deploy = project.find(">deploy</a>").unwrap();
    let old = project.find(">old</a>").unwrap();
    assert!(new < deploy && deploy < old, "timeline is not newest first");
}

/// The contrast of two `#rrggbb` colors, as WCAG 2 defines it
fn contrast(left: &str, right: &str) -> f64 {
    let luminance = |hex: &str| {
        let hex = hex.trim_start_matches('#');
        let channel = |at: usize| {
            let value = f64::from(u8::from_str_radix(&hex[at..at + 2], 16).unwrap()) / 255.0;
            if value <= 0.03928 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(0) + 0.7152 * channel(2) + 0.0722 * channel(4)
    };
    let (a, b) = (luminance(left), luminance(right));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// The color tokens of each block in the stylesheet that sets `--bg`, by selector
fn themes() -> Vec<(String, HashMap<String, String>)> {
    CSS.split('}')
        .filter(|block| block.contains("--bg:"))
        .map(|block| {
            let (head, body) = block.rsplit_once('{').unwrap();
            let selector = head.lines().last().unwrap().trim().to_string();
            let tokens = body
                .lines()
                .filter_map(|line| {
                    let (name, value) = line.trim().strip_prefix("--")?.split_once(':')?;
                    let value = value.trim().trim_end_matches(';');
                    value
                        .starts_with('#')
                        .then(|| (name.to_string(), value.to_string()))
                })
                .collect();
            (selector, tokens)
        })
        .collect()
}

/**
 * Catppuccin Latte fails 4.5:1 on Crust for Blue (4.5 needed, 3.71), Red (4.10), Lavender (2.40)
 * and Subtext0 (3.73), so those tokens use Subtext1 and darkened steps of the same hues. Frappé
 * and Macchiato lower the Yellow mark to 25% because 30% leaves the text under 4.5:1 on it, and
 * Frappé comments use Overlay2 because Overlay1 is 4.45. Navy comments are one step lighter
 * than the site's #6b7a90, which is 4.49 on its code background
 **/
#[test]
fn every_theme_and_mode_meets_4_5_to_1() {
    let themes = themes();
    let selectors: Vec<&str> = themes
        .iter()
        .map(|(selector, _)| selector.as_str())
        .collect();
    assert_eq!(
        selectors,
        [
            ":root",
            ":root:not([data-scheme])",
            ":root[data-scheme=dark]",
            ":root[data-scheme=dark][data-flavor=macchiato]",
            ":root[data-scheme=dark][data-flavor=frappe]",
            ":root[data-scheme=dark][data-theme=navy]",
            ":root[data-scheme=light][data-theme=neutral]",
            ":root[data-scheme=dark][data-theme=neutral]",
        ]
    );
    assert_eq!(themes[0].1["bg"], "#eff1f5", "Latte is the light default");
    assert_eq!(
        themes[1].1, themes[2].1,
        "no script means Mocha in dark mode"
    );
    assert_eq!(themes[2].1["bg"], "#1e1e2e", "Mocha is the dark default");
    assert_eq!(themes[5].1["bg"], "#0a1424");
    for (selector, theme) in &themes {
        for text in ["text", "heading", "muted", "link", "link-missing", "hover"] {
            for back in ["bg", "surface", "code-bg"] {
                let ratio = contrast(&theme[text], &theme[back]);
                assert!(
                    ratio >= 4.5,
                    "--{text} on --{back} is {ratio:.2} in {selector}"
                );
            }
        }
        for code in [
            "syn-keyword",
            "syn-string",
            "syn-constant",
            "syn-function",
            "syn-comment",
        ] {
            let ratio = contrast(&theme[code], &theme["code-bg"]);
            assert!(
                ratio >= 4.5,
                "--{code} on --code-bg is {ratio:.2} in {selector}"
            );
        }
        // Text on a prompt bubble, and the bubble must stand out from the page
        let ratio = contrast(&theme["text"], &theme["user-bg"]);
        assert!(
            ratio >= 4.5,
            "--text on --user-bg is {ratio:.2} in {selector}"
        );
        let ratio = contrast(&theme["bg"], &theme["user-bg"]);
        assert!(
            ratio >= 1.25,
            "--user-bg on --bg is {ratio:.2} in {selector}"
        );
        let ratio = contrast(&theme["text"], &theme["mark"]);
        assert!(ratio >= 4.5, "--text on --mark is {ratio:.2} in {selector}");
        assert_ne!(theme["text"], "#000000");
        assert_ne!(theme["bg"], "#ffffff");
    }
}

#[test]
fn the_stylesheet_loads_nothing_from_outside() {
    assert!(!css().contains("{{"), "a font placeholder is left");
    for url in css().split("url(").skip(1) {
        assert!(url.starts_with("/ui/assets/fonts/"), "{url}");
    }
    assert!(!css().contains("@import"));
    assert!(css().contains("'Schibsted Grotesk', -apple-system"));
    assert!(css().contains("font-display: swap"));
}

#[test]
fn the_menu_offers_every_theme_and_reading_option() {
    for want in [
        "value=\"catppuccin\"",
        "value=\"navy\"",
        "value=\"neutral\"",
        "value=\"system\"",
        "value=\"macchiato\"",
        "value=\"frappe\"",
        "value=\"serif\"",
        "value=\"narrow\"",
        "value=\"wide\"",
    ] {
        assert!(PREFS_MENU.contains(want), "{want}");
    }
}

#[test]
fn highlight_marks_every_term_and_escapes_the_rest() {
    let terms = vec!["dep".to_string(), "<b>".to_string()];
    assert_eq!(
        highlight("Deploy <b> & deps", &terms),
        "<mark>Dep</mark>loy <mark>&lt;b&gt;</mark> &amp; <mark>dep</mark>s"
    );
}
