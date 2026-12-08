use anyhow::Result;
use rusqlite::params_from_iter;
use serde::{Deserialize, Serialize};

use crate::config::{Config, SESSIONS};
use crate::store::acl::{Access, AclDeny};
use crate::store::filters::{hide_sql, source_prefix};
use crate::store::sqlite::open_reader;

pub const SINCE_LIMIT: usize = 50;
pub const SINCE_MAX: usize = 500;

/// The kind of a change that is an agent session saved or updated
pub const SESSION_KIND: &str = "session";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Change {
    pub ts: String,
    pub kind: String,
    pub id: String,
    pub path: String,
    pub title: String,
    pub scope: String,
    pub project: Option<String>,
}

/// The newest changes since a time, oldest first, and how many older ones the limit left out
#[derive(Debug, Clone)]
pub struct Since {
    pub changes: Vec<Change>,
    pub omitted: usize,
}

impl Since {
    /// What the limit left out, for the caller to ask again. `None` when nothing was left out
    pub fn left_out(&self, since: &str) -> Option<String> {
        if self.omitted == 0 {
            return None;
        }

        let first = self.changes.first().map_or("", |change| change.ts.as_str());
        let changes = if self.omitted == 1 {
            "change"
        } else {
            "changes"
        };
        let kept = self.changes.len();
        let next = if kept < SINCE_MAX {
            format!("Pass a higher limit, at most {SINCE_MAX}, to see more")
        } else {
            "The limit is at its most, so pass a later since for a span that fits".to_string()
        };
        Some(format!(
            "{} older {changes} left out, from {since} up to {first}. These are the newest {kept}. {next}",
            self.omitted
        ))
    }
}

/// Writes logged in `events` and sessions saved at or after `since`, within the grants, the newest `limit` oldest first
pub fn since(
    config: &Config,
    since: &str,
    project: Option<&str>,
    source: Option<&str>,
    limit: usize,
    access: &Access,
) -> Result<Since> {
    let (mut changes, total) = changes(
        config,
        since,
        (project, source),
        limit,
        Total::Count,
        access,
    )?;
    changes.reverse();
    let omitted = total.saturating_sub(changes.len());
    Ok(Since { changes, omitted })
}

/// The latest writes and agent sessions, newest first, within the grants
pub fn recent(
    config: &Config,
    project: Option<&str>,
    source: Option<&str>,
    limit: usize,
    access: &Access,
) -> Result<Vec<Change>> {
    let filters = (project, source);
    Ok(changes(config, "0000-01-01", filters, limit, Total::Skip, access)?.0)
}

/// Whether a half that fills `limit` counts what it left out, which `recent` never needs
#[derive(Clone, Copy, PartialEq, Eq)]
enum Total {
    Count,
    Skip,
}

/// An unparsable `updated` falls back to `created` instead of dropping the session
const SESSION_TS: &str = "COALESCE(datetime(d.updated), datetime(d.created))";
const SESSION_TS_KIND: &str = "COALESCE(datetime(d.updated), datetime(d.created)), 'session'";

/// The newest `limit` changes at or after `since`, newest first, and with `count` how many matched in all
fn changes(
    config: &Config,
    since: &str,
    (project, source): (Option<&str>, Option<&str>),
    limit: usize,
    total_of: Total,
    access: &Access,
) -> Result<(Vec<Change>, usize)> {
    let prefix = source_prefix(config, source)?;
    access.check_filters(None, project)?;
    if !access.has_read() {
        return Err(AclDeny.into());
    }
    let limit = limit.clamp(1, SINCE_MAX);
    let mut dbs = Vec::new();
    if access.opens_index() {
        dbs.push(("index", config.index_db()));
    }
    if access.opens_personal() {
        dbs.push(("personal", config.personal_db()));
    }
    if dbs.is_empty() {
        return Err(AclDeny.into());
    }
    // events.ts comes from datetime('now'), so an ISO 8601 argument loses its T and Z to compare
    let mut clauses = String::from(" >= replace(replace(?, 'T', ' '), 'Z', '')");
    let mut args = vec![since.to_string()];
    if let Some(project) = project {
        clauses.push_str(" AND d.project = ?");
        args.push(project.to_string());
    }
    // A configured agent's stream stays out of the changes, unless the caller asked for its folder
    let hidden: Vec<String> = config
        .hidden_agents()
        .into_iter()
        .filter(|name| {
            prefix
                .as_deref()
                .is_none_or(|prefix| !prefix.starts_with(&format!("{SESSIONS}/{name}")))
        })
        .collect();
    let (hide, hide_args) = hide_sql(&hidden);
    if let Some(prefix) = prefix {
        clauses.push_str(" AND instr(d.path, ?) = 1");
        args.push(prefix);
    }
    clauses.push_str(&hide);
    args.extend(hide_args);
    let (grant, grant_args) = access.sql();
    clauses.push_str(&grant);
    args.extend(grant_args);
    // A session is saved every turn and logs no event, so its row is its doc at its last update,
    // and the events that name a session, its redactions, stay out so it shows once
    let halves = [
        (
            "e.ts, e.kind",
            format!(
                "FROM events e JOIN docs d ON d.path = json_extract(e.payload, '$.path')
                 WHERE d.type <> 'session' AND e.ts{clauses}"
            ),
            "e.id DESC",
        ),
        (
            SESSION_TS_KIND,
            format!("FROM docs d WHERE d.type = 'session' AND {SESSION_TS}{clauses}"),
            "1 DESC",
        ),
    ];
    let mut out = Vec::new();
    let mut total = 0;
    for (name, path) in dbs {
        let conn = open_reader(&path)?;
        for (head, from, order) in &halves {
            // Each half stops at `limit`, so `recent` never sorts all of `events`
            let sql = format!(
                "SELECT {head}, d.id, d.path, d.title, d.scope, d.project {from}
                 ORDER BY {order} LIMIT {limit}"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(&args), |row| {
                Ok(Change {
                    ts: row.get(0)?,
                    kind: row.get(1)?,
                    id: format!("{name}:{}", row.get::<_, i64>(2)?),
                    path: row.get(3)?,
                    title: row.get(4)?,
                    scope: row.get(5)?,
                    project: row.get(6)?,
                })
            })?;
            let before = out.len();
            for row in rows {
                out.push(row?);
            }
            let got = out.len() - before;
            total += if total_of == Total::Count && got == limit {
                let matched: i64 = conn.query_row(
                    &format!("SELECT COUNT(*) {from}"),
                    params_from_iter(&args),
                    |row| row.get(0),
                )?;
                usize::try_from(matched).unwrap_or(got)
            } else {
                got
            };
        }
    }
    // A stable sort keeps each half's own order inside one second
    out.sort_by(|left, right| right.ts.cmp(&left.ts));
    out.truncate(limit);
    Ok((out, total))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;
    use crate::store::acl::Acl;
    use crate::store::db::Writer;
    use crate::vault::write::{self, Remember};
    use crate::{config, text::redact, upkeep::ingest};

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn config_at(dir: &Path) -> Config {
        let vault = dir.join("vault");
        let data = dir.join("data");
        fs::create_dir_all(&vault).unwrap();
        fs::create_dir_all(&data).unwrap();
        config::parse(&format!(
            r#"
            vault = "{vault}"
            data_dir = "{data}"
            [[sources]]
            name = "vault"
            path = "{vault}"
            glob = "**/*.md"
            scope = "global"
            read_only = false
            "#,
            vault = vault.display(),
            data = data.display(),
        ))
        .unwrap()
    }

    fn agent_access() -> Access {
        Acl::parse(
            r#"
            [client.agent]
            grants = [
              { scope = "global", perm = "read" },
              { scope = "project", project = "shop", perm = "write" },
            ]
            "#,
        )
        .unwrap()
        .access_for("agent")
    }

    fn session(config: &Config, id: &str, scope: &str, project: &str, updated: &str) {
        write(
            &config.raw_dir().join(format!("claude/2026-11/{id}.md")),
            &format!(
                "---\nname: {id}\ntitle: Session {id}\ntype: session\nscope: {scope}\nproject: {project}\nagent: claude\ncreated: 2026-11-18T09:00:00Z\nupdated: {updated}\n---\n\n## user\n\nhello at {updated}\n"
            ),
        );
    }

    fn remember(writer: &Writer, name: &str) {
        write::remember(
            writer,
            &Access::all(),
            Remember {
                name: name.into(),
                title: None,
                body: format!("{name} body\n"),
                doc_type: None,
                scope: "global".into(),
                project: None,
                topic: None,
                agent: "test".into(),
                session: "s".into(),
                idempotency_key: name.into(),
                propose_always: false,
                always: false,
            },
        )
        .unwrap();
    }

    #[test]
    fn a_session_saved_after_since_shows_once_at_its_latest_update() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        session(
            &config,
            "old",
            "project",
            "workbench",
            "2026-11-03T10:00:00Z",
        );
        for updated in [
            "2026-11-18T09:10:00Z",
            "2026-11-18T09:40:00.250Z",
            "2026-11-18T10:05:00Z",
        ] {
            session(&config, "fc41cd0a", "project", "workbench", updated);
            ingest::run(&config).unwrap();
        }

        let got = since(
            &config,
            "2026-11-04T00:00:00Z",
            Some("workbench"),
            None,
            20,
            &Access::all(),
        )
        .unwrap();
        let paths: Vec<_> = got
            .changes
            .iter()
            .map(|change| change.path.as_str())
            .collect();
        assert_eq!(paths, ["sessions/claude/2026-11/fc41cd0a.md"], "{got:?}");
        assert_eq!(got.changes[0].kind, SESSION_KIND);
        assert_eq!(got.changes[0].ts, "2026-11-18 10:05:00");
        assert_eq!(got.changes[0].title, "Session fc41cd0a");
        assert_eq!(got.omitted, 0);
        assert!(got.left_out("2026-11-04T00:00:00Z").is_none());

        let sessions = since(
            &config,
            "2026-11-04T00:00:00Z",
            None,
            Some("sessions"),
            20,
            &Access::all(),
        )
        .unwrap();
        assert_eq!(sessions.changes.len(), 1, "{sessions:?}");
        let vault = since(
            &config,
            "2026-11-04T00:00:00Z",
            None,
            Some("vault"),
            20,
            &Access::all(),
        )
        .unwrap();
        assert!(vault.changes.is_empty(), "{vault:?}");

        let latest = recent(&config, Some("workbench"), None, 10, &Access::all()).unwrap();
        let paths: Vec<_> = latest.iter().map(|change| change.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "sessions/claude/2026-11/fc41cd0a.md",
                "sessions/claude/2026-11/old.md"
            ]
        );
    }

    #[test]
    fn a_cut_keeps_the_newest_in_time_order_and_reports_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        let writer = Writer::open(&config).unwrap();
        for n in 0..5 {
            remember(&writer, &format!("note-{n}"));
        }

        let got = since(
            &config,
            "2000-01-01T00:00:00Z",
            None,
            None,
            3,
            &Access::all(),
        )
        .unwrap();
        let paths: Vec<_> = got
            .changes
            .iter()
            .map(|change| change.path.as_str())
            .collect();
        assert_eq!(
            paths,
            [
                "vault/global/note-2.md",
                "vault/global/note-3.md",
                "vault/global/note-4.md"
            ],
            "{got:?}"
        );
        assert_eq!(got.omitted, 2);
        let note = got.left_out("2000-01-01T00:00:00Z").unwrap();
        assert!(
            note.starts_with("2 older changes left out, from 2000-01-01T00:00:00Z up to "),
            "{note}"
        );
        assert!(note.contains(&got.changes[0].ts), "{note}");
        assert!(note.contains("newest 3"), "{note}");

        let all = since(
            &config,
            "2000-01-01T00:00:00Z",
            None,
            None,
            10,
            &Access::all(),
        )
        .unwrap();
        assert_eq!(all.changes.len(), 5);
        assert_eq!(all.omitted, 0);
    }

    #[test]
    fn a_redacted_session_shows_once() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        let (body, _) = redact::fixture_body();
        write(
            &config.raw_dir().join("claude/2026-11/leaky.md"),
            &format!(
                "---\nname: leaky\ntitle: Leaky\ntype: session\nscope: project\nproject: shop\nupdated: 2026-11-18T10:00:00Z\n---\n\n## user\n\n{body}\n"
            ),
        );
        ingest::run(&config).unwrap();
        let redactions: i64 = open_reader(&config.index_db())
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind = 'redact' AND json_extract(payload, '$.path') = 'sessions/claude/2026-11/leaky.md'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(redactions > 0);

        let got = since(
            &config,
            "2026-11-18T00:00:00Z",
            None,
            None,
            20,
            &Access::all(),
        )
        .unwrap();
        let kinds: Vec<_> = got
            .changes
            .iter()
            .map(|change| change.kind.as_str())
            .collect();
        assert_eq!(kinds, [SESSION_KIND], "{got:?}");
        assert_eq!(got.omitted, 0);
    }

    #[test]
    fn an_unparsable_updated_falls_back_to_created() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        session(&config, "odd", "project", "shop", "last tuesday");
        ingest::run(&config).unwrap();

        let got = since(
            &config,
            "2026-11-18T00:00:00Z",
            None,
            None,
            20,
            &Access::all(),
        )
        .unwrap();
        let times: Vec<_> = got
            .changes
            .iter()
            .map(|change| change.ts.as_str())
            .collect();
        assert_eq!(times, ["2026-11-18 09:00:00"], "{got:?}");
    }

    #[test]
    fn a_session_the_caller_cannot_read_stays_out() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        session(&config, "shop-1", "project", "shop", "2026-11-18T10:00:00Z");
        session(
            &config,
            "tenor-1",
            "project",
            "tenor",
            "2026-11-18T10:01:00Z",
        );
        session(
            &config,
            "mine-1",
            "personal",
            "shop",
            "2026-11-18T10:02:00Z",
        );
        ingest::run(&config).unwrap();

        let owner = since(
            &config,
            "2026-11-18T00:00:00Z",
            None,
            None,
            20,
            &Access::all(),
        )
        .unwrap();
        assert_eq!(owner.changes.len(), 3, "{owner:?}");
        assert!(
            owner
                .changes
                .iter()
                .any(|change| change.id.starts_with("personal:")),
            "{owner:?}"
        );

        let agent = agent_access();
        let got = since(&config, "2026-11-18T00:00:00Z", None, None, 20, &agent).unwrap();
        let paths: Vec<_> = got
            .changes
            .iter()
            .map(|change| change.path.as_str())
            .collect();
        assert_eq!(paths, ["sessions/claude/2026-11/shop-1.md"], "{got:?}");
        assert_eq!(got.omitted, 0);
        let shop = since(
            &config,
            "2026-11-18T00:00:00Z",
            Some("shop"),
            None,
            20,
            &agent,
        )
        .unwrap();
        assert_eq!(shop.changes.len(), 1, "{shop:?}");
        if let Ok(tenor) = since(
            &config,
            "2026-11-18T00:00:00Z",
            Some("tenor"),
            None,
            20,
            &agent,
        ) {
            assert!(tenor.changes.is_empty(), "{tenor:?}");
        }
        let latest = recent(&config, None, None, 20, &agent).unwrap();
        assert_eq!(latest.len(), 1, "{latest:?}");
    }
}
