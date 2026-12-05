use std::ops::Not;

use anyhow::Result;
use serde::Serialize;

use super::{Evidence, Hit, PlacedTurn, Ref, SessionTurn};
use crate::config::is_session_archive;

/**
 * A hit as an agent reads it, which leaves out what carries nothing: a heading that repeats the
 * title, the path of a raw session (its file name is an id, and `get` takes the hit's `id`), the
 * digits of the score past the third decimal, and every empty part of the evidence. The JSON of
 * `/api/search` keeps every field of `Hit` for the UI
 **/
#[derive(Serialize)]
pub(crate) struct SearchHit {
    id: String,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    heading: Option<String>,
    snippet: String,
    score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    evidence: Option<ServedEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent: Option<ServedParent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reruns: Option<usize>,
}

/// The parent session of a sub-agent hit, the id `get` takes and the title that names the task
#[derive(Serialize)]
struct ServedParent {
    id: String,
    title: String,
}

/// `Evidence` without its empty fields
#[derive(Serialize)]
struct ServedEvidence {
    #[serde(skip_serializing_if = "Option::is_none")]
    turn: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    also: Option<ServedAlso>,
    #[serde(skip_serializing_if = "Option::is_none")]
    before: Option<SessionTurn>,
    #[serde(skip_serializing_if = "Option::is_none")]
    after: Option<SessionTurn>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    earlier: Vec<SessionTurn>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    later: Vec<SessionTurn>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    distilled: Vec<Ref>,
    #[serde(skip_serializing_if = "Not::not")]
    skipped: bool,
}

/// `also` is one turn, or a list when the hit serves several
#[derive(Serialize)]
#[serde(untagged)]
enum ServedAlso {
    One(PlacedTurn),
    Many(Vec<PlacedTurn>),
}

impl ServedEvidence {
    fn from_shown(evidence: Evidence) -> Option<Self> {
        let empty = evidence.also.is_none()
            && evidence.also_list.is_empty()
            && evidence.before.is_none()
            && evidence.after.is_none()
            && evidence.earlier.is_empty()
            && evidence.later.is_empty()
            && evidence.distilled.is_empty()
            && !evidence.skipped;
        (!empty).then_some(Self {
            turn: evidence.turn,
            also: if evidence.also_list.is_empty() {
                evidence.also.map(ServedAlso::One)
            } else {
                Some(ServedAlso::Many(evidence.also_list))
            },
            before: evidence.before,
            after: evidence.after,
            earlier: evidence.earlier,
            later: evidence.later,
            distilled: evidence.distilled,
            skipped: evidence.skipped,
        })
    }
}

impl From<Hit> for SearchHit {
    fn from(hit: Hit) -> Self {
        let heading = hit.shown_heading().map(str::to_string);
        Self {
            id: hit.id,
            title: hit.title,
            line: hit.line,
            path: (!is_session_archive(&hit.path)).then_some(hit.path),
            heading,
            snippet: hit.snippet,
            score: (hit.score * 1000.0).round() / 1000.0,
            date: hit.date,
            evidence: hit.evidence.and_then(ServedEvidence::from_shown),
            parent: hit.parent.map(|parent| ServedParent {
                id: parent.id,
                title: parent.title,
            }),
            reruns: (hit.reruns > 0).then_some(hit.reruns),
        }
    }
}

/// One hit as the `search` tool serves it, which the `LoCoMo` eval records for the answer judge
pub(crate) fn served_json(hit: Hit) -> Result<String> {
    Ok(serde_json::to_string(&SearchHit::from(hit))?)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::text::chunk;

    const TITLE: &str = "claude session 0b6f3c1e-7a52-4e0f-9d1b-2f4c8a9e6d31";
    const SNIPPET: &str = "why does the tail of a search lose the answer";

    fn session_hit() -> Hit {
        Hit {
            id: "index:48211".into(),
            chunk_id: 7,
            path: "sessions/claude/2026-11/0b6f3c1e-7a52-4e0f-9d1b-2f4c8a9e6d31.md".into(),
            title: TITLE.into(),
            doc_type: "session".into(),
            scope: "project".into(),
            project: Some("brain".into()),
            status: "active".into(),
            heading: Some(format!("{TITLE} / user")),
            snippet: SNIPPET.into(),
            score: 0.016_393_442_622_950_82,
            url: None,
            date: Some("2026-11-09".into()),
            line: None,
            evidence: Some(Evidence::default()),
            role: None,
            parent: None,
            reruns: 0,
        }
    }

    #[test]
    fn a_served_session_hit_leaves_out_what_carries_nothing() {
        let served = served_json(session_hit()).unwrap();
        assert_eq!(
            served,
            json!({"id": "index:48211", "title": TITLE, "snippet": SNIPPET, "score": 0.016, "date": "2026-11-09"})
                .to_string()
        );
        // The same hit as the tool served it before, with its path, heading, score and evidence
        let before = json!({
            "id": "index:48211",
            "title": TITLE,
            "path": "sessions/claude/2026-11/0b6f3c1e-7a52-4e0f-9d1b-2f4c8a9e6d31.md",
            "heading": format!("{TITLE} / user"),
            "snippet": SNIPPET,
            "score": 0.016_393_442_622_950_82,
            "date": "2026-11-09",
            "evidence": {"before": null, "after": null, "distilled": []},
        })
        .to_string();
        assert_eq!(
            (chunk::count_tokens(&before), chunk::count_tokens(&served)),
            (189, 77)
        );
        // The UI's JSON keeps every field
        let full = serde_json::to_value(session_hit()).unwrap();
        for key in ["path", "heading", "evidence", "type", "scope", "status"] {
            assert!(full.get(key).is_some(), "{key}: {full}");
        }
        assert_eq!(full["score"], json!(0.016_393_442_622_950_82));
    }

    #[test]
    fn a_served_hit_keeps_the_evidence_it_has_and_a_note_its_path_and_section() {
        let turn = |role: &str, text: &str| SessionTurn {
            role: role.into(),
            text: text.into(),
        };
        let mut hit = session_hit();
        hit.evidence = Some(Evidence {
            after: Some(turn("assistant", "the tail gets no turns")),
            distilled: vec![Ref {
                id: "index:9".into(),
                path: "vault/projects/brain/tail.md".into(),
                title: "Tail".into(),
                kind: None,
            }],
            ..Evidence::default()
        });
        let served: Value = serde_json::from_str(&served_json(hit).unwrap()).unwrap();
        assert_eq!(
            served["evidence"],
            json!({
                "after": {"role": "assistant", "text": "the tail gets no turns"},
                "distilled": [{"id": "index:9", "path": "vault/projects/brain/tail.md", "title": "Tail"}],
            })
        );

        let mut skipped = session_hit();
        skipped.evidence = Some(Evidence {
            skipped: true,
            ..Evidence::default()
        });
        let served: Value = serde_json::from_str(&served_json(skipped).unwrap()).unwrap();
        assert_eq!(served["evidence"], json!({"skipped": true}));

        let mut note = session_hit();
        note.path = "vault/projects/brain/search.md".into();
        note.title = "Search".into();
        note.heading = Some("Search / Budget".into());
        note.evidence = None;
        note.line = Some(12);
        let served: Value = serde_json::from_str(&served_json(note).unwrap()).unwrap();
        assert_eq!(served["line"], json!(12));
        assert_eq!(served["path"], json!("vault/projects/brain/search.md"));
        assert_eq!(served["heading"], json!("Search / Budget"));
        assert!(served.get("evidence").is_none(), "{served}");
    }

    #[test]
    fn a_served_sub_agent_hit_names_its_parent_and_a_folded_hit_its_reruns() {
        let mut hit = session_hit();
        hit.parent = Some(Ref {
            id: "index:7".into(),
            path: "sessions/claude/2026-11/8ad69dfb.md".into(),
            title: "Review the parser".into(),
            kind: None,
        });
        hit.reruns = 2;
        let served: Value = serde_json::from_str(&served_json(hit.clone()).unwrap()).unwrap();
        assert_eq!(
            served["parent"],
            json!({"id": "index:7", "title": "Review the parser"})
        );
        assert_eq!(served["reruns"], json!(2));
        let full = serde_json::to_value(hit).unwrap();
        assert_eq!(
            full["parent"]["path"],
            json!("sessions/claude/2026-11/8ad69dfb.md")
        );
        assert_eq!(full["reruns"], json!(2));
    }
}
