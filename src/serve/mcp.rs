use std::result;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use axum::http::request::Parts;
use rmcp::handler::server::tool::{Extension, ToolCallContext};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
    MetaObject, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer, ServerHandler, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::task::spawn_blocking;

use crate::config::{Config, ToolGroup};
use crate::read::code::TOOLS as CODE_TOOLS;
use crate::read::search::{self, Part, RELATED_DEFAULT, RelatedQuery, SearchHit};
use crate::read::since::SINCE_LIMIT;
use crate::store::acl::{Access, AclDeny, refused_line};
use crate::store::db::{Writer, Written};
use crate::store::errors::{BadQuery, DocMissing};
use crate::store::filters::{Ask, Asker, Filters, QUERY_VECTOR_WAIT};
use crate::text::marks::REVIEW_TOOL;
use crate::text::operators::DocFilter;
use crate::vault::task::{self, Filter, TaskStale};
use crate::vault::write::{
    self, Conflict, Edit, Forget, Handoff, Remember, Review, ReviewChanged, WriteDeny,
};
use crate::{
    clock,
    read::{context, query, since},
    text::{frontmatter, redact},
    vault::{daily, edit},
};

const SEARCH_MAX: usize = 50;
const SESSION: &str = "mcp";

/**
 * The public MCP surface. The core tools are listed to every client and are stable from v1: their
 * names, required arguments and the meaning of their fields do not change. The groups are optional,
 * `[mcp] tools` in brain.toml turns each on, and they may change between releases. The test
 * `the_core_surface_is_pinned` holds the core list, so a change to it is a change to that test
 **/
pub const CORE_TOOLS: &[&str] = &[
    "search", "get", "related", "context", "remember", "edit", "forget", "handoff", "since",
];

/// The tools of each optional group. `Owner` is listed to the owner's token only, since it fails for any other
pub const GROUPS: &[(ToolGroup, &[&str])] = &[
    (ToolGroup::Tasks, &["tasks", "task_add", "task_done"]),
    (ToolGroup::Query, &["query"]),
    (ToolGroup::Owner, &["daily_append", "note_create"]),
    (ToolGroup::Code, &CODE_TOOLS),
    (ToolGroup::Reviews, &[REVIEW_TOOL]),
];

/// What an agent reads of the `search` tool, which the answer judge reads too
pub const SEARCH_DESCRIPTION: &str = "Search notes and past agent sessions. Each hit has an id, a title, a date and a snippet. A session hit shows the turn that matched, and the first hits add the turns around it in evidence. A sub-agent's hit names its parent session in parent, and reruns counts the sessions with the same title folded into the hit. Answer from the hits when they state the answer or support a conclusion, and prefer the newer of two hits that disagree. Pass detail: \"full\" for the turns around every hit, or call get for a whole body. The query takes Obsidian operators such as tag:work path:projects/ [status:done] -file:draft section:\"Next steps\" task-todo:, and an operator alone is a valid query";

/// What an agent reads of the `get` tool, which the two-step answer judge reads too
pub const GET_DESCRIPTION: &str = "Get a note by id with its body, rev and links. With section, the body is only that heading's section or ^id block. With lines, such as 120-180, it is only those lines of a note, and with turns, such as 40-60, only those turns of a session, at most 60. A ranged get reports the range served and the total. cite is the [[path#section]] link to paste";

/// The `_meta` key of `initialize` and `tools/list` that names the groups this server has on
pub const GROUPS_META: &str = "brain/groups";

/// Tools that only read. The bridge fails these while the server is down
pub const READ_TOOLS: &[&str] = &[
    "search", "get", "related", "context", "since", "tasks", "query",
];

/// Tools that change state. The bridge gives each a key and spools it. `handoff` with no body is a read
pub const WRITE_TOOLS: &[&str] = &[
    "remember",
    "edit",
    "forget",
    "handoff",
    "daily_append",
    "note_create",
    "task_add",
    "task_done",
    REVIEW_TOOL,
];

/// The token's client and grants, put in the request by the auth layer before rmcp sees it
#[derive(Clone)]
pub struct Caller {
    pub client: String,
    pub access: Access,
}

#[derive(Clone)]
pub struct Brain {
    config: Config,
    writer: Writer,
}

pub fn service(
    config: Config,
    writer: Writer,
) -> StreamableHttpService<Brain, NeverSessionManager> {
    StreamableHttpService::new(
        move || Ok(Brain::new(config.clone(), writer.clone())),
        Arc::new(NeverSessionManager::default()),
        // A request has a token, or `http::trusted_gate` checked its Host and Origin, else `mcp_auth` answers 401
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_sse_keep_alive(None)
            .disable_allowed_hosts(),
    )
}

#[derive(Deserialize, JsonSchema)]
pub struct SearchArgs {
    /// Words to search for. Operators narrow it: path:projects/, <file:name>, tag:work (also
    /// #work/sub), [key] and [key:value] for frontmatter properties, line:(a b) for words on one
    /// line, section:"Next steps" for words under one heading, task:, task-todo: and task-done:
    /// for task lines. "a phrase" matches the phrase, a leading - negates a word or an operator,
    /// and OR joins alternatives. Any other word:text is searched as plain text
    pub query: String,
    /// Keep only notes of this project
    pub project: Option<String>,
    /// Keep only notes from this source, such as vault
    pub source: Option<String>,
    /// Keep only this scope: global, project, personal or finance
    pub scope: Option<String>,
    /// Keep only this note type
    #[serde(rename = "type")]
    pub doc_type: Option<String>,
    /// Rank this project's notes higher without dropping other projects
    pub boost_project: Option<String>,
    /// Number of hits, 10 by default
    pub limit: Option<usize>,
    /// Skip the reranker for this call, on by default
    pub rerank: Option<bool>,
    /// `full` shows the turns around every session hit, not only the first three, for a question
    /// that needs more context. It serves about twice the tokens. `brief` is the default
    pub detail: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct IdArgs {
    /// Note id from search, such as index:42
    pub id: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct GetArgs {
    /// Note id from search, such as index:42
    pub id: String,
    /// Return only this part of the body: a heading's text, such as Setup, or a block id, such as ^key
    pub section: Option<String>,
    /// Return only these lines of a note's file, such as 120-180, the line numbers a search hit reports
    pub lines: Option<String>,
    /// Return only these turns of a session, such as 40-60, the turn numbers a search hit reports. At most 60 turns per read
    pub turns: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct RelatedArgs {
    /// Note id from search, such as index:42
    pub id: String,
    /// Keep only notes of this project
    pub project: Option<String>,
    /// Keep only notes from this source
    pub source: Option<String>,
    /// Number of similar notes, 8 by default
    pub limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ContextArgs {
    /// Repository name, adds its rules, memory and handoff
    pub project: Option<String>,
    /// Keep only notes from this source
    pub source: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct RememberArgs {
    /// Slug for the file name, such as deploy-on-friday
    pub name: String,
    /// Markdown body
    pub body: String,
    pub title: Option<String>,
    /// Note type, such as feedback, learning or reference
    #[serde(rename = "type")]
    pub doc_type: Option<String>,
    /// global or project, project when `project` is set and global otherwise
    pub scope: Option<String>,
    pub project: Option<String>,
    /// With type learning, append the body as an entry to this topic's learnings, such as deploy
    pub topic: Option<String>,
    /// Ask the owner to make this an always-rule
    #[serde(default)]
    pub propose_always: bool,
    pub session: Option<String>,
    /// Retries with the same key return the first result
    pub idempotency_key: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct EditArgs {
    pub id: String,
    /// The rev from get, a stale rev fails with a conflict
    pub rev: i64,
    /// Heading of the section to replace, the whole body when absent
    pub section: Option<String>,
    pub body: String,
    #[serde(default)]
    pub force: bool,
    pub session: Option<String>,
    pub idempotency_key: Option<String>,
    /// Set by the bridge on a spooled edit
    #[serde(default)]
    #[schemars(skip)]
    pub spooled: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct ForgetArgs {
    pub id: String,
    /// The rev from get, a stale rev fails with a conflict
    pub rev: i64,
    pub reason: String,
    pub session: Option<String>,
    pub idempotency_key: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct HandoffArgs {
    pub project: String,
    /// Markdown body, replaces the project's handoff note. Leave it out to read the handoff
    pub body: Option<String>,
    pub session: Option<String>,
    pub idempotency_key: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReviewArgs {
    pub project: String,
    /// This session's id, as the session start names it. With none named, make one up and keep it for an update
    pub session: String,
    /// claude, codex, opencode or your own name
    pub agent: String,
    /// Your model, such as claude-opus-5
    pub model: String,
    /// What went well, what was frustrating, what you got wrong
    pub went: String,
    /// What you are unsure of or left unfinished
    pub worries: Option<String>,
    /// The one thing that matters most next, two at most, and why. An opinion, not a task list
    pub next: Option<String>,
    /// What the next session should know about working with the owner
    pub together: Option<String>,
    /// Only after a conflict, the rev from get
    pub rev: Option<i64>,
    pub idempotency_key: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct SinceArgs {
    /// UTC time, such as 2026-10-29T08:00:00Z
    pub since: String,
    pub project: Option<String>,
    pub source: Option<String>,
    /// Number of changes, 50 by default
    pub limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
pub struct TasksArgs {
    /// Keep only tasks in notes of this project
    pub project: Option<String>,
    /// Keep only tasks with this tag inline or in the note's frontmatter
    pub tag: Option<String>,
    /// Keep only tasks in notes whose path starts with this, such as vault/projects/shop
    pub path: Option<String>,
    /// Also list done tasks, open ones only by default
    #[serde(default)]
    pub done: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct QueryArgs {
    /// A query block, one key per line: from (notes or tasks, then path:, file:, tag: and
    /// [property] operators), where (comparisons with =, !=, <, <=, >, >=, contains, joined by
    /// and, or, not), sort (field asc|desc, ...), group (field), show (field, ...) and limit.
    /// Fields are frontmatter keys and file.name, file.path, file.mtime, file.tags, and for tasks
    /// task, done, due, tags and heading. Values: today, today-7d, numbers, "quoted text"
    pub text: String,
    /// The note the block would sit in, for this.<field> in where
    pub path: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct TaskAddArgs {
    /// Note path such as vault/projects/shop/todo.md, created when missing, or daily for today's daily note
    pub target: String,
    /// One line of text
    pub text: String,
    /// Due date, such as 2026-11-05
    pub due: Option<String>,
    /// Retries with the same key return the first result
    pub idempotency_key: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct TaskDoneArgs {
    /// The path from tasks
    pub path: String,
    /// The line from tasks
    pub line: i64,
    /// The hash from tasks, a changed line fails with a conflict
    pub hash: String,
    /// Retries with the same key return the first result
    pub idempotency_key: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct DailyAppendArgs {
    /// Markdown to add at the end of the daily note, such as a `- ` bullet
    pub text: String,
    /// YYYY-MM-DD, today in UTC when absent
    pub date: Option<String>,
    /// Retries with the same key return the first result
    pub idempotency_key: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct NoteCreateArgs {
    /// <source>/<path>.md, in a source the owner writes from the UI
    pub path: String,
    /// <source>/templates/<name>.md to start from
    pub template: Option<String>,
    /// Frontmatter keys to set, such as `{"tags": ["idea"]}`
    pub props: Option<serde_json::Map<String, serde_json::Value>>,
    /// Retries with the same key return the first result
    pub idempotency_key: Option<String>,
}

type ToolResult = result::Result<String, String>;

#[tool_router]
impl Brain {
    fn new(config: Config, writer: Writer) -> Self {
        Self { config, writer }
    }

    /// A core tool, or a tool of a group `[mcp] tools` turns on. Any other name is an unknown tool
    fn enabled(&self, name: &str) -> bool {
        CORE_TOOLS.contains(&name)
            || group_of(name).is_some_and(|group| self.config.mcp.tools.contains(&group))
    }

    /// An enabled tool the caller can use. The owner tools fail for every other token, so they are left out
    fn offered(&self, name: &str, caller: Option<&Caller>) -> bool {
        self.enabled(name)
            && (group_of(name) != Some(ToolGroup::Owner)
                || caller.is_some_and(|caller| caller.access.is_owner()))
    }

    fn meta(&self) -> MetaObject {
        let groups = self
            .config
            .mcp
            .tools
            .iter()
            .map(|group| Value::String(group.as_str().to_string()))
            .collect();
        let mut meta = Map::new();
        meta.insert(GROUPS_META.to_string(), Value::Array(groups));
        MetaObject(meta)
    }

    async fn run<T: Send + 'static>(
        &self,
        parts: &Parts,
        job: impl FnOnce(&Config, &Writer, &Caller) -> Result<T> + Send + 'static,
    ) -> result::Result<T, String> {
        let Some(caller) = parts.extensions.get::<Caller>().cloned() else {
            return Err("unauthorized: no bearer token".into());
        };
        let config = self.config.clone();
        let writer = self.writer.clone();
        let client = caller.client.clone();
        match spawn_blocking(move || job(&config, &writer, &caller)).await {
            Ok(Ok(text)) => Ok(text),
            Ok(Err(err)) => {
                // A refused tool call answers 200 with an error text, so no HTTP layer logs it
                if refused(&err) {
                    let tool = parts
                        .extensions
                        .get::<ToolName>()
                        .map_or("-", |tool| tool.0.as_str());
                    eprintln!("{}", refused_line(&client, &format!("mcp {tool}")));
                }

                Err(message(err))
            }
            Err(err) => {
                eprintln!("mcp: {err}");
                Err("internal error".into())
            }
        }
    }

    #[tool(
        description = SEARCH_DESCRIPTION
    )]
    async fn search(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<SearchArgs>,
    ) -> ToolResult {
        self.run(&parts, move |config, writer, caller| {
            let limit = args.limit.unwrap_or(10).clamp(1, SEARCH_MAX);
            let filters = Filters {
                hide_agents: Vec::new(),
                reviews: false,
                scope: args.scope,
                project: args.project,
                source: args.source,
                doc_type: args.doc_type,
                status: None,
                boost_project: args.boost_project,
                limit,
                rerank: args.rerank.unwrap_or(true),
                ops: DocFilter::default(),
                evidence: true,
                vector_wait: QUERY_VECTOR_WAIT,
                detailed: search::detailed(args.detail.as_deref(), limit)?,
                debug: Ask {
                    rows: None,
                    lists: None,
                    caller: Asker::Mcp,
                },
            };
            let found = search::search_with(config, writer, &args.query, &filters, &caller.access)?;
            let hits: Vec<SearchHit> = found.hits.into_iter().map(SearchHit::from).collect();
            Ok(serde_json::to_string(&hits)?)
        })
        .await
    }

    #[tool(
        description = GET_DESCRIPTION
    )]
    async fn get(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<GetArgs>,
    ) -> ToolResult {
        self.run(&parts, move |config, writer, caller| {
            let part = Part {
                section: args.section.as_deref(),
                lines: args.lines.as_deref(),
                turns: args.turns.as_deref(),
            };
            let note = search::get_part(config, writer, &args.id, part, &caller.access)?;
            Ok(serde_json::to_string(&note)?)
        })
        .await
    }

    #[tool(description = "A note's linked notes and its most similar notes")]
    async fn related(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<RelatedArgs>,
    ) -> ToolResult {
        self.run(&parts, move |config, _, caller| {
            let related = search::related(
                config,
                &RelatedQuery {
                    id: &args.id,
                    project: args.project.as_deref(),
                    source: args.source.as_deref(),
                    limit: args.limit.unwrap_or(RELATED_DEFAULT),
                },
                &caller.access,
            )?;
            Ok(serde_json::to_string(&related)?)
        })
        .await
    }

    #[tool(
        description = "Session context: always-rules, the profile, the project memory index, the handoff note and the project's recent sessions"
    )]
    async fn context(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<ContextArgs>,
    ) -> ToolResult {
        self.run(&parts, move |config, _, caller| {
            context::context_text(
                config,
                args.project.as_deref(),
                args.source.as_deref(),
                None,
                &caller.access,
            )
        })
        .await
    }

    #[tool(description = "Write a new note to the vault")]
    async fn remember(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<RememberArgs>,
    ) -> ToolResult {
        self.run(&parts, move |_, writer, caller| {
            let scope = args.scope.unwrap_or_else(|| {
                if args.project.is_some() {
                    "project"
                } else {
                    "global"
                }
                .to_string()
            });
            let req = Remember {
                name: args.name,
                title: args.title,
                body: args.body,
                doc_type: args.doc_type,
                scope,
                project: args.project,
                topic: args.topic,
                agent: caller.client.clone(),
                session: args.session.unwrap_or_else(|| SESSION.into()),
                idempotency_key: key(args.idempotency_key),
                propose_always: args.propose_always,
                always: false,
            };
            written(&write::remember(writer, &caller.access, req)?)
        })
        .await
    }

    #[tool(description = "Replace one section of a note, with the rev read from get")]
    async fn edit(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<EditArgs>,
    ) -> ToolResult {
        self.run(&parts, move |_, writer, caller| {
            let req = Edit {
                id: args.id,
                rev: args.rev,
                section: args.section,
                body: args.body,
                force: args.force,
                agent: caller.client.clone(),
                session: args.session.unwrap_or_else(|| SESSION.into()),
                idempotency_key: key(args.idempotency_key),
                spooled: args.spooled,
            };
            written(&write::edit(writer, &caller.access, req)?)
        })
        .await
    }

    #[tool(description = "Mark a note superseded and record why in the ledger")]
    async fn forget(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<ForgetArgs>,
    ) -> ToolResult {
        self.run(&parts, move |_, writer, caller| {
            let req = Forget {
                id: args.id,
                rev: args.rev,
                reason: args.reason,
                agent: caller.client.clone(),
                session: args.session.unwrap_or_else(|| SESSION.into()),
                idempotency_key: key(args.idempotency_key),
            };
            written(&write::forget(writer, &caller.access, req)?)
        })
        .await
    }

    #[tool(
        description = "With body, replace the project's handoff note: the old one is gone. Without body, write nothing and return the project's current handoff with its rev, date and agent. It holds the state, not your opinion of the session"
    )]
    async fn handoff(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<HandoffArgs>,
    ) -> ToolResult {
        self.run(&parts, move |config, writer, caller| {
            let Some(body) = args.body else {
                return Ok(
                    match context::handoff(config, writer, &args.project, &caller.access)? {
                        Some(note) => serde_json::to_string(&note)?,
                        None => context::no_handoff(&args.project),
                    },
                );
            };
            let req = Handoff {
                project: args.project,
                body,
                agent: caller.client.clone(),
                session: args.session.unwrap_or_else(|| SESSION.into()),
                idempotency_key: key(args.idempotency_key),
            };
            written(&write::handoff(writer, &caller.access, req)?)
        })
        .await
    }

    #[tool(
        description = "Before you stop, leave a short review of this session, if something happened in it. The handoff says what is done and pending, the review what you think of it, so repeat nothing. One or two lines an answer. Name a mistake with what happened, \"all went well\" is no review, and leave out an answer with nothing to say. Write it by yourself: never ask the owner or wait for them. No secrets and no private details, such as home security or when the owner is away. Another call in the same session replaces it. A sub-agent writes none"
    )]
    async fn session_review(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<ReviewArgs>,
    ) -> ToolResult {
        self.run(&parts, move |_, writer, caller| {
            let req = Review {
                project: args.project,
                session: args.session,
                agent: args.agent,
                model: args.model,
                went: args.went,
                worries: args.worries,
                next: args.next,
                together: args.together,
                rev: args.rev,
                idempotency_key: key(args.idempotency_key),
            };
            written(&write::review(writer, &caller.access, req)?)
        })
        .await
    }

    #[tool(
        description = "Open tasks across notes, grouped as overdue, today, upcoming and no_date, each with the path, line and hash task_done needs"
    )]
    async fn tasks(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<TasksArgs>,
    ) -> ToolResult {
        self.run(&parts, move |config, _, caller| {
            let filter = Filter {
                project: args.project,
                tag: args.tag,
                path: args.path,
                done: args.done,
            }
            .normalized();
            let items = task::list(config, &caller.access, &filter)?;
            let groups = task::group(items, &clock::today_date());
            Ok(serde_json::to_string(&groups)?)
        })
        .await
    }

    #[tool(
        description = "Run a query block, as a note's ```query fence renders it, and return its columns and rows as JSON. Use it to test a block before writing it into a note"
    )]
    async fn query(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<QueryArgs>,
    ) -> ToolResult {
        self.run(&parts, move |config, _, caller| {
            let out = query::run(config, &caller.access, &args.text, args.path.as_deref())?;
            Ok(serde_json::to_string(&out)?)
        })
        .await
    }

    #[tool(
        description = "Append a `- [ ]` task to a vault note, or to daily for the owner. A project's vault/projects/<project>/todo.md is created when missing, any other missing note is refused"
    )]
    async fn task_add(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<TaskAddArgs>,
    ) -> ToolResult {
        self.run(&parts, move |config, writer, caller| {
            write::once(
                config,
                writer,
                &caller.client,
                args.idempotency_key.as_deref(),
                "task_add",
                |key| {
                    let added = task::add(
                        config,
                        writer,
                        &caller.access,
                        &args.target,
                        &args.text,
                        args.due.as_deref(),
                        key,
                    )?;
                    Ok(serde_json::to_string(&added)?)
                },
            )
        })
        .await
    }

    #[tool(description = "Mark a task done, with the path, line and hash from tasks")]
    async fn task_done(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<TaskDoneArgs>,
    ) -> ToolResult {
        self.run(&parts, move |config, writer, caller| {
            write::once(
                config,
                writer,
                &caller.client,
                args.idempotency_key.as_deref(),
                "task_done",
                |key| {
                    let done = task::done(
                        config,
                        writer,
                        &caller.access,
                        &args.path,
                        args.line,
                        &args.hash,
                        key,
                    )?;
                    Ok(serde_json::to_string(&done)?)
                },
            )
        })
        .await
    }

    #[tool(
        description = "Append to a daily note, created from the daily template when missing. Owner token only"
    )]
    async fn daily_append(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<DailyAppendArgs>,
    ) -> ToolResult {
        self.run(&parts, move |config, writer, caller| {
            write::once(
                config,
                writer,
                &caller.client,
                args.idempotency_key.as_deref(),
                "daily_append",
                |key| {
                    let text = redact::redact(&args.text).text;
                    let saved = daily::append(
                        config,
                        writer,
                        &caller.access,
                        args.date.as_deref(),
                        &text,
                        key,
                    )?;
                    Ok(serde_json::to_string(&saved)?)
                },
            )
        })
        .await
    }

    #[tool(
        description = "Create a note in a UI-writable source from a template, with frontmatter props. Owner token only"
    )]
    async fn note_create(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<NoteCreateArgs>,
    ) -> ToolResult {
        self.run(&parts, move |config, writer, caller| {
            write::once(
                config,
                writer,
                &caller.client,
                args.idempotency_key.as_deref(),
                "note_create",
                |key| {
                    let mut props = Vec::new();
                    for (key, value) in args.props.unwrap_or_default() {
                        props.push((prop_key(&key)?, prop_value(&value)));
                    }
                    let new = crate::vault::edit::New {
                        template: args.template.as_deref(),
                        date: None,
                        props,
                    };
                    let saved =
                        edit::create(config, writer, &caller.access, &args.path, &new, key)?;
                    Ok(serde_json::to_string(&saved)?)
                },
            )
        })
        .await
    }

    #[tool(
        description = "Notes written and agent sessions saved since a time, oldest first. A session shows once, with kind session, at its last update. When more changed than the limit, the newest are kept and a second text says how many older ones were left out"
    )]
    async fn since(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<SinceArgs>,
    ) -> result::Result<CallToolResult, String> {
        self.run(&parts, move |config, _, caller| {
            let got = since::since(
                config,
                &args.since,
                args.project.as_deref(),
                args.source.as_deref(),
                args.limit.unwrap_or(SINCE_LIMIT),
                &caller.access,
            )?;
            // The list stays the first text, so a caller that reads only it keeps working
            let mut content = vec![ContentBlock::text(serde_json::to_string(&got.changes)?)];
            if let Some(note) = got.left_out(&args.since) {
                content.push(ContentBlock::text(note));
            }
            Ok(CallToolResult::success(content))
        })
        .await
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "list_tools answers at once, and the trait wants a future"
)]
impl ServerHandler for Brain {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
        info.meta = Some(self.meta());
        info
    }

    // The list depends on the token, so it carries no cache hint
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let caller = context
            .extensions
            .get::<Parts>()
            .and_then(|parts| parts.extensions.get::<Caller>());
        let tools = Self::tool_router()
            .list_all()
            .into_iter()
            .filter(|tool| self.offered(&tool.name, caller))
            .collect();
        let mut list = ListToolsResult::with_all_items(tools);
        list.meta = Some(self.meta());
        Ok(list)
    }

    // A tool of a group that is off answers as a name the server does not know
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if !self.enabled(&request.name) {
            return Err(ErrorData::invalid_params("tool not found", None));
        }

        let mut context = context;
        if let Some(parts) = context.extensions.get_mut::<Parts>() {
            parts.extensions.insert(ToolName(request.name.to_string()));
        }

        Self::tool_router()
            .call(ToolCallContext::new(self, request, context))
            .await
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        if !self.enabled(name) {
            return None;
        }

        Self::tool_router().get(name).cloned()
    }
}

/// The optional group a tool belongs to, None for a core tool
fn group_of(name: &str) -> Option<ToolGroup> {
    GROUPS
        .iter()
        .find(|(_, tools)| tools.contains(&name))
        .map(|(group, _)| *group)
}

fn prop_key(key: &str) -> Result<String> {
    let ok = !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !ok {
        return Err(BadQuery(format!("prop {key:?} is not a plain key")).into());
    }

    Ok(key.to_string())
}

/// A string as a YAML scalar, anything else as JSON, which YAML reads as flow style
fn prop_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => frontmatter::yaml_scalar(&redact::redact(text).text),
        other => redact::redact(&other.to_string()).text,
    }
}

fn written(written: &Written) -> Result<String> {
    Ok(serde_json::to_string(written)?)
}

/// A call without a key gets a fresh one, so it is never replayed from another call's result
fn key(given: Option<String>) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    given.filter(|key| !key.is_empty()).unwrap_or_else(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_nanos());
        format!("mcp-{nanos}-{}", NEXT.fetch_add(1, Ordering::Relaxed))
    })
}

/// The tool a call names, kept beside the caller so a refused call is logged with it
#[derive(Clone)]
struct ToolName(String);

fn refused(err: &anyhow::Error) -> bool {
    err.downcast_ref::<AclDeny>().is_some() || err.downcast_ref::<WriteDeny>().is_some()
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "callers hand the error over with Err(err)"
)]
fn message(err: anyhow::Error) -> String {
    if err.downcast_ref::<AclDeny>().is_some() {
        return "forbidden: outside this token's grants".into();
    }
    if let Some(deny) = err.downcast_ref::<WriteDeny>() {
        return format!("forbidden: {deny}");
    }
    if let Some(conflict) = err.downcast_ref::<Conflict>() {
        return format!(
            "conflict: the note is at rev {}, get it again and retry",
            conflict.rev
        );
    }
    if let Some(changed) = err.downcast_ref::<ReviewChanged>() {
        return format!("conflict: {changed}");
    }
    if err.downcast_ref::<TaskStale>().is_some() {
        return "conflict: the task line changed, call tasks again and retry".into();
    }
    if let Some(missing) = err.downcast_ref::<DocMissing>() {
        return format!("not found: {missing}");
    }
    if let Some(bad) = err.downcast_ref::<BadQuery>() {
        return format!("bad request: {bad}");
    }
    eprintln!("mcp: {err:#}");
    format!("error: {err}")
}

#[cfg(test)]
mod tests {
    use rmcp::model::Tool;
    use serde_json::Value;

    use super::*;

    #[test]
    fn every_tool_is_either_a_read_or_a_write() {
        let tools = Brain::tool_router().list_all();
        assert_ne!(tools, Vec::<Tool>::new());
        for tool in &tools {
            let name = tool.name.as_ref();
            let read = READ_TOOLS.contains(&name);
            let write = WRITE_TOOLS.contains(&name);
            assert!(
                read != write,
                "class the MCP tool {name} as a read or a write in src/serve/mcp.rs"
            );
        }
        let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
        for name in READ_TOOLS.iter().chain(WRITE_TOOLS) {
            assert!(names.contains(name), "{name} is listed but is not a tool");
        }
    }

    /// The stable MCP surface: each core tool and its required arguments. Edit it only to change v1 on purpose
    const CORE_SURFACE: &[(&str, &[&str])] = &[
        ("context", &[]),
        ("edit", &["body", "id", "rev"]),
        ("forget", &["id", "reason", "rev"]),
        ("get", &["id"]),
        ("handoff", &["project"]),
        ("related", &["id"]),
        ("remember", &["body", "name"]),
        ("search", &["query"]),
        ("since", &["since"]),
    ];

    #[test]
    fn the_core_surface_is_pinned() {
        let tools = Brain::tool_router().list_all();
        let mut served = Vec::new();
        for name in CORE_TOOLS {
            let tool = tools
                .iter()
                .find(|tool| tool.name == *name)
                .unwrap_or_else(|| panic!("the core tool {name} is gone"));
            let mut required: Vec<String> = tool
                .input_schema
                .get("required")
                .and_then(Value::as_array)
                .map(|names| {
                    names
                        .iter()
                        .map(|name| name.as_str().unwrap().to_string())
                        .collect()
                })
                .unwrap_or_default();
            required.sort_unstable();
            served.push(((*name).to_string(), required));
        }
        served.sort_unstable();
        let pinned: Vec<(String, Vec<String>)> = CORE_SURFACE
            .iter()
            .map(|(name, required)| {
                let required = required.iter().map(|arg| (*arg).to_string());
                ((*name).to_string(), required.collect())
            })
            .collect();
        assert_eq!(
            served, pinned,
            "the core MCP surface changed, see CORE_SURFACE"
        );
    }

    #[test]
    fn every_tool_is_core_or_in_one_group() {
        let names: Vec<String> = Brain::tool_router()
            .list_all()
            .iter()
            .map(|tool| tool.name.to_string())
            .chain(CODE_TOOLS.iter().map(|name| (*name).to_string()))
            .collect();
        for name in &names {
            let groups = GROUPS
                .iter()
                .filter(|(_, tools)| tools.contains(&name.as_str()))
                .count();
            let core = usize::from(CORE_TOOLS.contains(&name.as_str()));
            assert_eq!(
                groups + core,
                1,
                "put {name} in CORE_TOOLS or one of GROUPS"
            );
        }
        let grouped: Vec<ToolGroup> = GROUPS.iter().map(|(group, _)| *group).collect();
        assert_eq!(grouped, ToolGroup::ALL.to_vec());
    }

    #[test]
    fn search_and_get_serve_the_descriptions_the_answer_judge_reads() {
        let tools = Brain::tool_router().list_all();
        let described = |name: &str| {
            tools
                .iter()
                .find(|tool| tool.name == name)
                .and_then(|tool| tool.description.as_deref())
                .map(str::to_string)
        };
        assert_eq!(described("search").as_deref(), Some(SEARCH_DESCRIPTION));
        assert_eq!(described("get").as_deref(), Some(GET_DESCRIPTION));
    }

    #[test]
    fn no_tool_purges() {
        let tools = Brain::tool_router().list_all();
        for tool in &tools {
            let text = format!(
                "{} {}",
                tool.name,
                tool.description.as_deref().unwrap_or("")
            );
            assert!(
                !text.to_lowercase().contains("purge"),
                "purge is owner only and never an MCP tool: {text}"
            );
        }
        assert!(!WRITE_TOOLS.contains(&"purge"), "{WRITE_TOOLS:?}");
    }
}
