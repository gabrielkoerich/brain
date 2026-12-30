use std::fmt::Write as _;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::store::acl::Access;
use crate::store::errors::BadQuery;
use crate::text::marks::REVIEW_TYPE;
use crate::text::operators::DocFilter;

/// Who asked for a search, which the slow-search warning names
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Asker {
    #[default]
    Cli,
    Http,
    Mcp,
}

/// What a caller asks of the trace. Set in code, never read from a request
#[derive(Clone, Copy, Debug, Default)]
pub struct Ask {
    /// Return the trace with this many rows per list. `None` returns no trace
    pub rows: Option<usize>,
    /// Each list fetches at least this many rows for the trace, an eval's `--depth`. The fusion
    /// still gets only the rows a search without it fetches, so the hits stay the same
    pub lists: Option<usize>,
    pub caller: Asker,
}

pub(crate) const DEFAULT_LIMIT: usize = 10;

/// The first hits of a search show this many turns on each side of their best turn, the rest none.
/// A specific query reads its answer in context, a broad one gets one turn from many sessions
pub const DETAILED_HITS: usize = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Filters {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub doc_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boost_project: Option<String>,
    pub limit: usize,
    #[serde(default = "default_rerank", skip_serializing_if = "rerank_is_on")]
    pub rerank: bool,
    /// Set by `search_with` from the operators in the query, never by a caller
    #[serde(skip)]
    pub ops: DocFilter,
    /// The neighboring turns and distilled notes of a raw session hit, which the UI does not show
    #[serde(skip, default = "default_evidence")]
    pub evidence: bool,
    /// How long the search waits for its query vector once full-text is done. Only an eval raises
    /// it, so its scores do not follow the load of the machine it runs on
    #[serde(skip, default = "default_vector_wait")]
    pub vector_wait: Duration,
    /// Whether the search returns its trace, and who asked. Set in code, never read from a request
    #[serde(skip)]
    pub debug: Ask,
    /// How many of the first hits show the turns around their best turn, see `detailed`
    #[serde(skip, default = "default_detailed")]
    pub detailed: usize,
    /// Session agents whose docs are left out. The server fills it from `[[session_agents]]`, and a
    /// request cannot set it
    #[serde(skip)]
    pub hide_agents: Vec<String>,
    /// Let session reviews in. A search sets it when its operators name them, and the type filter
    /// lets them in by itself, so their opinions never stand among the facts of another search
    #[serde(skip)]
    pub reviews: bool,
}

fn default_vector_wait() -> Duration {
    QUERY_VECTOR_WAIT
}

fn default_detailed() -> usize {
    DETAILED_HITS
}

fn default_evidence() -> bool {
    true
}

fn default_rerank() -> bool {
    true
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn rerank_is_on(value: &bool) -> bool {
    *value
}

impl Default for Filters {
    fn default() -> Self {
        Self {
            scope: None,
            project: None,
            source: None,
            doc_type: None,
            status: None,
            boost_project: None,
            limit: DEFAULT_LIMIT,
            rerank: true,
            ops: DocFilter::default(),
            evidence: true,
            vector_wait: QUERY_VECTOR_WAIT,
            detailed: DETAILED_HITS,
            debug: Ask::default(),
            hide_agents: Vec::new(),
            reviews: false,
        }
    }
}

/// `AND` the doc is no session review
pub(crate) fn no_reviews_sql() -> String {
    format!(" AND d.type != '{REVIEW_TYPE}'")
}

/// `AND` the doc is of none of these agents. Empty for an empty list, so a config with no hidden agent adds no SQL
pub(crate) fn hide_sql(agents: &[String]) -> (String, Vec<String>) {
    if agents.is_empty() {
        return (String::new(), Vec::new());
    }
    let marks = vec!["?"; agents.len()].join(", ");
    (
        format!(" AND ifnull(d.agent, '') NOT IN ({marks})"),
        agents.to_vec(),
    )
}

/// How long a search waits for its query vector once full-text is done, under the 150 ms budget of that stage
pub const QUERY_VECTOR_WAIT: Duration = Duration::from_millis(120);

pub(crate) fn source_prefix(config: &Config, source: Option<&str>) -> Result<Option<String>> {
    let Some(source) = source else {
        return Ok(None);
    };
    if config.source_named(source).is_none() {
        return Err(BadQuery(format!("unknown source {source}")).into());
    }
    Ok(Some(format!("{source}/")))
}

pub(crate) fn filter_sql(filters: &Filters, access: &Access) -> (String, Vec<String>) {
    let mut clauses = String::new();
    let mut args = Vec::new();
    for (column, value) in [
        ("scope", &filters.scope),
        ("project", &filters.project),
        ("type", &filters.doc_type),
    ] {
        if let Some(value) = value {
            let _ = write!(clauses, " AND d.{column} = ?");
            args.push(value.clone());
        }
    }

    if let Some(source) = &filters.source {
        clauses.push_str(" AND instr(d.path, ?) = 1");
        args.push(format!("{source}/"));
    }

    match filters.status.as_deref() {
        None => clauses.push_str(" AND d.status IN ('active', 'stale')"),
        Some("any") => {}
        Some(status) => {
            clauses.push_str(" AND d.status = ?");
            args.push(status.to_string());
        }
    }

    clauses.push_str(&filters.ops.clauses);
    args.extend(filters.ops.args.iter().cloned());

    if !filters.reviews && filters.doc_type.as_deref() != Some(REVIEW_TYPE) {
        clauses.push_str(&no_reviews_sql());
    }

    let (hide, hidden) = hide_sql(&filters.hide_agents);
    clauses.push_str(&hide);
    args.extend(hidden);

    let (grant_sql, grant_args) = access.sql();
    clauses.push_str(&grant_sql);
    args.extend(grant_args);
    (clauses, args)
}
