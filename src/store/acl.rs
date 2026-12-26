use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::{error, fmt};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::config::Scope;

/// A request the caller's grants do not allow
#[derive(Debug)]
pub struct AclDeny;

impl fmt::Display for AclDeny {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("forbidden")
    }
}

impl error::Error for AclDeny {}

/**
 * The log line for one refused request. `request` is a method and a route pattern, or `mcp` and
 * a tool name, and never holds a token, a query, an argument or note text
 **/
pub fn refused_line(client: &str, request: &str) -> String {
    let client: String = client
        .chars()
        .filter(|ch| !ch.is_control() && !ch.is_whitespace())
        .collect();
    let client = if client.is_empty() { "-" } else { &client };
    format!("auth: 403 client={client} {request}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Perm {
    Read,
    Write,
    Admin,
}

impl Perm {
    fn allows(self, need: Perm) -> bool {
        matches!(
            (self, need),
            (_, Perm::Read) | (Perm::Write | Perm::Admin, Perm::Write) | (Perm::Admin, Perm::Admin)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Grant {
    all_scopes: bool,
    scopes: Vec<String>,
    /// None allows every project. `project = "*"` is stored the same way
    project: Option<String>,
    perm: Perm,
}

impl Grant {
    fn readable(&self) -> bool {
        self.perm.allows(Perm::Read)
    }

    fn covers_scope(&self, scope: &str) -> bool {
        self.all_scopes || self.scopes.iter().any(|item| item == scope)
    }

    fn covers_project(&self, project: &str) -> bool {
        self.project.as_deref().is_none_or(|item| item == project)
    }

    fn meet(&self, other: &Self) -> Option<Self> {
        let project = match (&self.project, &other.project) {
            (Some(one), Some(two)) if one != two => return None,
            (one, two) => one.clone().or_else(|| two.clone()),
        };
        let scopes: Vec<String> = if self.all_scopes {
            other.scopes.clone()
        } else {
            self.scopes
                .iter()
                .filter(|scope| other.covers_scope(scope))
                .cloned()
                .collect()
        };
        let all_scopes = self.all_scopes && other.all_scopes;
        (all_scopes || !scopes.is_empty()).then(|| Self {
            all_scopes,
            scopes,
            project,
            perm: if self.perm.allows(other.perm) {
                other.perm
            } else {
                self.perm
            },
        })
    }

    fn opens_index(&self) -> bool {
        self.all_scopes
            || self
                .scopes
                .iter()
                .any(|scope| scope == "global" || scope == "project")
    }

    fn opens_personal(&self) -> bool {
        self.all_scopes
            || self
                .scopes
                .iter()
                .any(|scope| scope == "personal" || scope == "finance")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Access {
    unrestricted: bool,
    grants: Vec<Grant>,
}

impl Access {
    /// Local CLI with no server in front of it
    pub fn all() -> Self {
        Self {
            unrestricted: true,
            grants: Vec::new(),
        }
    }

    /// Write on the notes of one project, the least a caller that may push its sessions has
    pub fn project(project: &str) -> Self {
        Self {
            unrestricted: false,
            grants: vec![Grant {
                all_scopes: false,
                scopes: vec!["project".into()],
                project: Some(project.to_string()),
                perm: Perm::Write,
            }],
        }
    }

    /// Read on the `global` notes, which every caller that may write to `global` has
    pub fn global() -> Self {
        Self {
            unrestricted: false,
            grants: vec![Grant {
                all_scopes: false,
                scopes: vec!["global".into()],
                project: None,
                perm: Perm::Read,
            }],
        }
    }

    /// What both callers may do, for one write made from the input of two
    #[must_use]
    pub fn meet(&self, other: &Self) -> Self {
        if self.unrestricted || self == other {
            return other.clone();
        }
        if other.unrestricted {
            return self.clone();
        }

        let mut grants = Vec::new();
        for one in &self.grants {
            for two in &other.grants {
                if let Some(grant) = one.meet(two)
                    && !grants.contains(&grant)
                {
                    grants.push(grant);
                }
            }
        }
        Self {
            unrestricted: false,
            grants,
        }
    }

    pub fn has_read(&self) -> bool {
        self.unrestricted || self.grants.iter().any(Grant::readable)
    }

    pub fn has_admin(&self) -> bool {
        self.unrestricted
            || self
                .grants
                .iter()
                .any(|grant| grant.perm.allows(Perm::Admin))
    }

    /// An admin grant on every scope and project, the owner's own access
    pub fn is_owner(&self) -> bool {
        self.unrestricted
            || self.grants.iter().any(|grant| {
                grant.all_scopes && grant.project.is_none() && grant.perm.allows(Perm::Admin)
            })
    }

    /// True when the grants hide part of index.db from this caller. Read grants on every project
    /// of `global` and `project` leave it whole
    pub fn restricts(&self) -> bool {
        if self.unrestricted {
            return false;
        }
        let whole = |scope: &str| {
            self.grants.iter().any(|grant| {
                grant.readable() && grant.project.is_none() && grant.covers_scope(scope)
            })
        };
        !(whole("global") && whole("project"))
    }

    pub fn opens_index(&self) -> bool {
        self.unrestricted
            || self
                .grants
                .iter()
                .any(|grant| grant.readable() && grant.opens_index())
    }

    pub fn opens_personal(&self) -> bool {
        self.unrestricted
            || self
                .grants
                .iter()
                .any(|grant| grant.readable() && grant.opens_personal())
    }

    pub fn allows_row(&self, scope: &str, project: Option<&str>) -> bool {
        if self.unrestricted {
            return true;
        }
        self.grants.iter().any(|grant| {
            grant.readable()
                && grant.covers_scope(scope)
                && match (&grant.project, project) {
                    (None, _) => true,
                    (Some(want), Some(got)) => want == got,
                    (Some(_), None) => false,
                }
        })
    }

    pub fn allows_write(&self, scope: &str, project: Option<&str>) -> bool {
        self.allows_perm(Perm::Write, scope, project)
    }

    pub fn allows_admin(&self, scope: &str, project: Option<&str>) -> bool {
        self.allows_perm(Perm::Admin, scope, project)
    }

    fn allows_perm(&self, need: Perm, scope: &str, project: Option<&str>) -> bool {
        if self.unrestricted {
            return true;
        }
        self.grants.iter().any(|grant| {
            grant.perm.allows(need)
                && grant.covers_scope(scope)
                && match (&grant.project, project) {
                    (None, _) => true,
                    (Some(_), None) => false,
                    (Some(want), Some(got)) => want == got,
                }
        })
    }

    /// An explicit scope or project the caller cannot read is forbidden.
    /// A search with no such filter is narrowed in SQL instead
    pub fn check_filters(&self, scope: Option<&str>, project: Option<&str>) -> Result<()> {
        if self.unrestricted {
            return Ok(());
        }
        if let Some(scope) = scope
            && !self.grants.iter().any(|grant| {
                grant.readable()
                    && grant.covers_scope(scope)
                    && project.is_none_or(|project| grant.covers_project(project))
            })
        {
            return Err(AclDeny.into());
        }
        if let Some(project) = project
            && !self.grants.iter().any(|grant| {
                grant.readable()
                    && grant.covers_project(project)
                    && scope.is_none_or(|scope| grant.covers_scope(scope))
            })
        {
            return Err(AclDeny.into());
        }
        Ok(())
    }

    /// SQL AND clause that keeps rows inside the grants. Bound args follow the clause
    pub fn sql(&self) -> (String, Vec<String>) {
        if self.unrestricted {
            return (String::new(), Vec::new());
        }
        let mut parts = Vec::new();
        let mut args = Vec::new();
        for grant in self.grants.iter().filter(|grant| grant.readable()) {
            let mut clause = String::new();
            if !grant.all_scopes {
                let marks = vec!["?"; grant.scopes.len()].join(", ");
                let _ = write!(clause, "d.scope IN ({marks})");
                args.extend(grant.scopes.iter().cloned());
            }
            if let Some(project) = &grant.project {
                if !clause.is_empty() {
                    clause.push_str(" AND ");
                }
                clause.push_str("d.project = ?");
                args.push(project.clone());
            }
            if clause.is_empty() {
                clause.push('1');
            }
            parts.push(format!("({clause})"));
        }
        if parts.is_empty() {
            return (" AND 0".into(), Vec::new());
        }
        (format!(" AND ({})", parts.join(" OR ")), args)
    }
}

#[derive(Debug, Clone)]
pub struct Acl {
    clients: HashMap<String, Vec<Grant>>,
    /// Simple mode: no acl file was loaded, so every client gets the owner's grant
    open: bool,
}

impl Acl {
    /**
     * Simple mode starts only from a file that does not exist. A file that exists is used as is,
     * so an empty one grants nothing and one that does not parse is an error. The caller decides
     * whether a missing path may start simple mode: `brain serve` refuses a missing `--acl` path
     **/
    pub fn load(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => parse(&text).with_context(|| format!("invalid acl {}", path.display())),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Self::open()),
            Err(err) => Err(err).with_context(|| format!("failed to read {}", path.display())),
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        parse(text)
    }

    /// Every client gets the grant `{ scope = "*", perm = "admin" }`, the owner's own access
    pub fn open() -> Self {
        Self {
            clients: HashMap::new(),
            open: true,
        }
    }

    /// No client has a grant
    pub fn closed() -> Self {
        Self {
            clients: HashMap::new(),
            open: false,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn access_for(&self, client: &str) -> Access {
        if self.open {
            return Access {
                unrestricted: false,
                grants: vec![Grant {
                    all_scopes: true,
                    scopes: Vec::new(),
                    project: None,
                    perm: Perm::Admin,
                }],
            };
        }

        Access {
            unrestricted: false,
            grants: self.clients.get(client).cloned().unwrap_or_default(),
        }
    }
}

pub fn parse(text: &str) -> Result<Acl> {
    let file: File = toml::from_str(text)?;
    let mut clients = HashMap::new();
    for (name, client) in file.client {
        let mut grants = Vec::new();
        for grant in client.grants {
            grants.push(parse_grant(grant)?);
        }
        clients.insert(name, grants);
    }
    Ok(Acl {
        clients,
        open: false,
    })
}

fn parse_grant(raw: GrantRaw) -> Result<Grant> {
    let items = match raw.scope {
        ScopeField::One(scope) => vec![scope],
        ScopeField::Many(scopes) => scopes,
    };
    if items.is_empty() {
        bail!("scope is missing");
    }
    let all_scopes = items.iter().any(|scope| scope == "*");
    if all_scopes && items.len() != 1 {
        bail!("scope * cannot be combined with other scopes");
    }
    let mut scopes = Vec::new();
    if !all_scopes {
        for scope in items {
            if Scope::parse_name(&scope).is_none() {
                bail!("unknown scope {scope}");
            }
            scopes.push(scope);
        }
    }
    let project = match raw.project.as_deref() {
        None | Some("*") => None,
        Some("") => bail!("project is missing"),
        Some(project) => Some(project.to_string()),
    };
    Ok(Grant {
        all_scopes,
        scopes,
        project,
        perm: parse_perm(&raw.perm)?,
    })
}

fn parse_perm(perm: &str) -> Result<Perm> {
    match perm {
        "read" => Ok(Perm::Read),
        "write" => Ok(Perm::Write),
        "admin" => Ok(Perm::Admin),
        other => bail!("unknown perm {other}"),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    client: HashMap<String, ClientRaw>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientRaw {
    grants: Vec<GrantRaw>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantRaw {
    scope: ScopeField,
    #[serde(default)]
    project: Option<String>,
    perm: String,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ScopeField {
    One(String),
    Many(Vec<String>),
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[client.alice-cli]
grants = [{ scope = "*", perm = "admin" }]

[client.webapp-jobs]
grants = [{ scope = ["personal", "finance", "global"], perm = "write" }]

[client.agents]
grants = [
  { scope = "global", perm = "read" },
  { scope = "project", project = "*", perm = "write" },
]

[client.shop]
grants = [{ scope = ["global", "project"], project = "*", perm = "write" }]
"#;

    #[test]
    fn a_refused_line_names_the_client_and_the_route_or_the_tool() {
        assert_eq!(
            refused_line("agents", "POST /api/sessions"),
            "auth: 403 client=agents POST /api/sessions"
        );
        assert_eq!(
            refused_line("agents", "mcp remember"),
            "auth: 403 client=agents mcp remember"
        );
        assert_eq!(
            refused_line("two words\n", "GET /ui/edit/{*path}"),
            "auth: 403 client=twowords GET /ui/edit/{*path}"
        );
        assert_eq!(refused_line(" ", "GET /ui"), "auth: 403 client=- GET /ui");
    }

    #[test]
    fn the_example_acl_has_an_owner_and_agents_only() {
        let acl = parse(include_str!("../../acl.toml.example")).unwrap();
        let owner = acl.access_for("owner");
        assert!(owner.is_owner());
        assert!(owner.opens_personal());
        let agents = acl.access_for("agents");
        assert!(!agents.has_admin());
        assert!(agents.allows_row("project", Some("demo")));
        assert!(!agents.allows_row("personal", None));
        assert!(!acl.access_for("jobs").has_read());
    }

    #[test]
    fn plan_sample_parses_and_denies_by_default() {
        let acl = parse(SAMPLE).unwrap();
        let owner = acl.access_for("alice-cli");
        assert!(owner.allows_row("personal", None));
        assert!(owner.allows_row("finance", Some("x")));
        assert!(owner.opens_personal());
        assert!(owner.opens_index());
        assert!(owner.has_admin());
        assert!(owner.is_owner());

        let jobs = acl.access_for("webapp-jobs");
        assert!(jobs.allows_row("personal", None));
        assert!(jobs.allows_row("finance", Some("house")));
        assert!(jobs.allows_row("global", None));
        assert!(!jobs.allows_row("project", Some("shop")));
        assert!(jobs.opens_index());
        assert!(!jobs.has_admin());
        assert!(!jobs.is_owner());

        let agents = acl.access_for("agents");
        assert!(agents.allows_row("global", None));
        assert!(agents.allows_row("project", Some("shop")));
        assert!(agents.allows_row("project", Some("webapp")));
        assert!(!agents.allows_row("personal", None));
        assert!(!agents.allows_row("finance", None));
        assert!(!agents.opens_personal());
        assert!(agents.check_filters(Some("personal"), None).is_err());
        assert!(agents.check_filters(Some("project"), Some("shop")).is_ok());

        let shop = acl.access_for("shop");
        let (sql, args) = shop.sql();
        assert!(sql.contains("d.scope IN (?, ?)"), "{sql}");
        assert_eq!(args, ["global", "project"]);
        assert!(!sql.contains("personal"), "{sql}");

        let missing = acl.access_for("no-such-client");
        assert!(!missing.has_read());
        assert!(!missing.has_admin());
        assert_eq!(missing.sql().0, " AND 0");
        assert!(missing.check_filters(None, None).is_ok());
        assert!(missing.check_filters(Some("global"), None).is_err());
    }

    /// The property types filter rows in memory with `allows_row`, so it must agree with the SQL
    #[test]
    fn the_in_memory_row_filter_matches_the_sql_filter() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE docs (id INTEGER PRIMARY KEY, scope TEXT, project TEXT)")
            .unwrap();
        let scopes = ["global", "project", "personal", "finance"];
        let projects = [None, Some("shop"), Some("tenor")];
        let mut rows = Vec::new();
        for scope in scopes {
            for project in projects {
                conn.execute(
                    "INSERT INTO docs (scope, project) VALUES (?1, ?2)",
                    rusqlite::params![scope, project],
                )
                .unwrap();
                rows.push((scope, project));
            }
        }
        let mut grants = Vec::new();
        let scope_sets = [
            "\"*\"",
            "\"global\"",
            "\"project\"",
            "\"personal\"",
            "\"finance\"",
            "[\"global\", \"project\"]",
            "[\"personal\", \"finance\", \"global\"]",
        ];
        for scope in scope_sets {
            for project in ["", ", project = \"*\"", ", project = \"shop\""] {
                for perm in ["read", "write", "admin"] {
                    grants.push(format!("{{ scope = {scope}{project}, perm = \"{perm}\" }}"));
                }
            }
        }
        // Each grant alone, and each pair, as one client
        let mut clients = vec![Vec::new()];
        for (at, first) in grants.iter().enumerate() {
            clients.push(vec![first.clone()]);
            for second in grants.iter().skip(at + 1).step_by(7) {
                clients.push(vec![first.clone(), second.clone()]);
            }
        }
        for client in &clients {
            let text = format!("[client.c]\ngrants = [{}]\n", client.join(", "));
            let access = parse(&text).unwrap().access_for("c");
            for access in [access, Access::all()] {
                let (filter, args) = access.sql();
                let mut stmt = conn
                    .prepare(&format!(
                        "SELECT scope, project FROM docs d WHERE 1{filter}"
                    ))
                    .unwrap();
                let mut by_sql: Vec<(String, Option<String>)> = stmt
                    .query_map(rusqlite::params_from_iter(&args), |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap();
                by_sql.sort();
                let mut in_memory: Vec<(String, Option<String>)> = rows
                    .iter()
                    .filter(|(scope, project)| access.allows_row(scope, *project))
                    .map(|(scope, project)| (scope.to_string(), project.map(str::to_string)))
                    .collect();
                in_memory.sort();
                assert_eq!(by_sql, in_memory, "{text}");
            }
        }
    }

    #[test]
    fn a_meet_allows_exactly_what_both_callers_may_do() {
        let mut all = vec![Access::all(), Access::project("shop")];
        for grants in [
            "",
            r#"{ scope = "*", perm = "admin" }"#,
            r#"{ scope = "*", project = "shop", perm = "write" }"#,
            r#"{ scope = ["global", "personal"], perm = "admin" }, { scope = "project", perm = "read" }"#,
            r#"{ scope = "project", project = "shop", perm = "admin" }, { scope = "project", project = "tenor", perm = "write" }"#,
        ] {
            let acl = parse(&format!("[client.c]\ngrants = [{grants}]\n")).unwrap();
            all.push(acl.access_for("c"));
        }
        for one in &all {
            for two in &all {
                let both = one.meet(two);
                for scope in ["global", "project", "personal", "finance"] {
                    for project in [None, Some("shop"), Some("tenor")] {
                        for allows in [
                            Access::allows_row,
                            Access::allows_write,
                            Access::allows_admin,
                        ] {
                            assert_eq!(
                                allows(&both, scope, project),
                                allows(one, scope, project) && allows(two, scope, project),
                                "{one:?} {two:?} {scope} {project:?}"
                            );
                        }
                    }
                }
                assert_eq!(both.meet(two), both.meet(two).meet(two), "it grew");
            }
        }
    }

    #[test]
    fn restricts_holds_only_when_the_grants_hide_part_of_the_index() {
        let acl = parse(SAMPLE).unwrap();
        assert!(!Access::all().restricts());
        assert!(!acl.access_for("alice-cli").restricts());
        assert!(!acl.access_for("agents").restricts());
        assert!(!acl.access_for("shop").restricts());
        assert!(acl.access_for("webapp-jobs").restricts());
        assert!(acl.access_for("no-such-client").restricts());
        let one = parse(
            r#"
            [client.agent]
            grants = [
              { scope = "global", perm = "read" },
              { scope = "project", project = "shop", perm = "read" },
            ]
            "#,
        )
        .unwrap();
        assert!(one.access_for("agent").restricts());
    }

    #[test]
    fn a_project_grant_rejects_other_projects() {
        let acl = parse(
            r#"
            [client.agent]
            grants = [{ scope = "project", project = "shop", perm = "write" }]
            "#,
        )
        .unwrap();
        let access = acl.access_for("agent");
        assert!(access.allows_row("project", Some("shop")));
        assert!(!access.allows_row("project", Some("tenor")));
        assert!(!access.allows_row("project", None));
        assert!(access.check_filters(Some("project"), Some("shop")).is_ok());
        assert!(
            access
                .check_filters(Some("project"), Some("tenor"))
                .is_err()
        );
        assert!(access.check_filters(None, Some("tenor")).is_err());
        assert!(access.check_filters(Some("project"), None).is_ok());
        let (sql, args) = access.sql();
        assert!(sql.contains("d.scope IN (?)"), "{sql}");
        assert!(sql.contains("d.project = ?"), "{sql}");
        assert_eq!(args, ["project", "shop"]);
    }

    #[test]
    fn a_global_grant_still_rejects_another_project() {
        let acl = parse(
            r#"
            [client.agent]
            grants = [
              { scope = "global", perm = "read" },
              { scope = "project", project = "shop", perm = "write" },
            ]
            "#,
        )
        .unwrap();
        let access = acl.access_for("agent");
        assert!(access.check_filters(None, Some("tenor")).is_ok());
        assert!(
            access
                .check_filters(Some("project"), Some("tenor"))
                .is_err()
        );
        assert!(access.check_filters(Some("project"), Some("shop")).is_ok());
        assert!(!access.allows_row("project", Some("tenor")));
        assert!(access.allows_row("global", Some("tenor")));
        let (sql, args) = access.sql();
        assert!(sql.contains("d.project = ?"), "{sql}");
        assert_eq!(args, ["global", "project", "shop"]);
    }

    #[test]
    fn unknown_perm_and_scope_fail() {
        let perm = parse(
            r#"
            [client.a]
            grants = [{ scope = "global", perm = "owner" }]
            "#,
        )
        .unwrap_err()
        .to_string();
        assert!(perm.contains("unknown perm"), "{perm}");
        let scope = parse(
            r#"
            [client.a]
            grants = [{ scope = "secret", perm = "read" }]
            "#,
        )
        .unwrap_err()
        .to_string();
        assert!(scope.contains("unknown scope"), "{scope}");
    }

    #[test]
    fn a_missing_file_gives_every_client_the_owner_access_and_an_empty_one_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("acl.toml");
        let open = Acl::load(&path).unwrap();
        assert!(open.is_open());
        let access = open.access_for("any-name");
        assert!(access.is_owner());
        assert!(access.opens_personal());
        assert!(access.allows_admin("finance", Some("x")));
        assert!(!access.restricts());
        let (sql, args) = access.sql();
        assert_eq!(sql, " AND ((1))");
        assert_eq!(args, Vec::<String>::new());

        fs::write(&path, "").unwrap();
        let empty = Acl::load(&path).unwrap();
        assert!(!empty.is_open());
        assert!(!empty.access_for("any-name").has_read());
        fs::write(&path, "not toml {{{").unwrap();
        assert!(Acl::load(&path).is_err());
    }

    #[test]
    fn every_access_example_parses_and_grants_what_its_readme_says() {
        let everything = parse(include_str!("../../examples/access/everything.toml")).unwrap();
        for client in ["owner", "agents", "jobs"] {
            assert!(everything.access_for(client).is_owner(), "{client}");
        }

        let private = parse(include_str!("../../examples/access/private-notes.toml")).unwrap();
        let agents = private.access_for("agents");
        assert!(agents.allows_write("global", None));
        assert!(agents.allows_write("project", Some("shop")));
        assert!(!agents.opens_personal());
        assert!(!agents.has_admin());
        assert!(private.access_for("collector").is_owner());

        let one = parse(include_str!("../../examples/access/one-project.toml")).unwrap();
        let agent = one.access_for("shop-agent");
        assert!(agent.has_read());
        assert!(agent.allows_write("project", Some("shop")));
        assert!(!agent.allows_write("project", Some("blog")));
        assert!(!agent.allows_write("global", None));
    }

    #[test]
    fn empty_file_grants_nothing() {
        let acl = parse("").unwrap();
        assert!(!acl.access_for("alice-cli").has_read());
    }
}
