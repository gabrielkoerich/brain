use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, process, thread};

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

use crate::config::ToolGroup;
use crate::read::code::{CodeIndex, Mode, StartMap, TOOLS};
use crate::read::{code, hook};
use crate::serve::mcp::{GROUPS_META, WRITE_TOOLS};
use crate::text::marks::REVIEW_TOOL;
use crate::vault::session::{
    self, CONNECT_TIMEOUT, Fate, Parked, Rejected, ServerStatus, Spool, SpooledWrite, UNREACHABLE,
    Unreachable, messages, no_connection, queued_line, saved_line, unreachable, valid_protocol,
};
use crate::vault::write::Review;

const TIMEOUT: Duration = Duration::from_secs(30);
/// `initialize`, and `tools/list` with a saved list, wait this long before the local answer. A
/// healthy server answers in under a second, and the client's 30 s startup limit stays far off
const DEADLINE: Duration = Duration::from_secs(2);
/// While the server refuses connections, one read in this interval goes through as a probe
const PROBE: Duration = Duration::from_secs(5);
/// A probe of a down server connects for this long at most
const PROBE_CONNECT: Duration = Duration::from_millis(300);
/// The background sender retries a server that did not answer, waiting longer each time
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);
const PARSE_ERROR: i64 = -32700;
const METHOD_NOT_FOUND: i64 = -32601;
const INTERNAL_ERROR: i64 = -32603;
const BLANK_HANDOFF: &str =
    "handoff body is empty, nothing was saved. Leave body out to read the handoff";
const NO_REVIEWS: &str = "this brain server takes no session_review, nothing was saved. It is older than the tool or has it turned off, so do not try again";
/// Ends the answer to a queued write, see `Bridge::report_rejected`
const REFUSAL_NOTE: &str = "A refusal is reported on your next call";
/// The protocol version a local `initialize` answer names when the agent sent none
const PROTOCOL: &str = "2025-06-18";
/// A server error body can be an HTML page, and the agent only needs the first line of it
const BODY_CHARS: usize = 300;

/**
 * Forwards stdio MCP to the server's `/mcp`, one HTTP request per JSON-RPC message. A write tool
 * call is saved to the spool and answered at once, and a background thread sends the spool in
 * order. A read never sends the spool, so it can miss a write the sender has not sent yet
 **/
pub struct Bridge {
    base: String,
    token: String,
    project: Option<String>,
    agent: ureq::Agent,
    /// Same as `agent` with a short connect timeout, for the probe of a down server
    probe_agent: ureq::Agent,
    protocol: Option<String>,
    spool: Option<Spool>,
    /// Wakes the background sender. Dropping it stops the sender
    wake: Option<mpsc::Sender<()>>,
    /// Set when a connection to the server was refused or did not open. A 5xx or a slow answer
    /// never sets it, since the server is then up and reads can still work
    down: Arc<AtomicBool>,
    /// When the last read went through as a probe while `down`
    probed: Option<Instant>,
    /// The code index the `code_*` tools read, opened at the first call
    code: Option<CodeIndex>,
    code_mode: Mode,
    /// False once the server said its `[mcp] tools` leave out the code group
    code_served: bool,
    /// File stems of the writes this session spooled, until each is seen sent or told as refused
    sent: Vec<String>,
    /// Takes a server answer that came after `DEADLINE`, while `run` reads
    events: Option<mpsc::Sender<Event>>,
    /// The client got an `initialize` result that promised `notifications/tools/list_changed`
    list_changed: bool,
    /// The client sent `notifications/initialized`, so it takes notifications
    initialized: bool,
    /// The tool list this client last got, before the code tools. The spool is shared by every
    /// session of the machine, so it cannot tell what this client holds
    listed: Option<Value>,
}

/// What the `run` loop acts on, in the order it comes
enum Event {
    Line(String),
    /// The input ended, or failed to read
    End(Option<io::Error>),
    /// The server answer to a call the client already got a local answer to
    Late {
        method: String,
        posted: Result<Vec<Value>>,
    },
}

impl Bridge {
    pub fn new(base: &str, token: &str, project: Option<String>) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
            project,
            agent: session::no_redirects(TIMEOUT, CONNECT_TIMEOUT),
            probe_agent: session::no_redirects(TIMEOUT, PROBE_CONNECT),
            protocol: None,
            spool: None,
            wake: None,
            down: Arc::new(AtomicBool::new(false)),
            probed: None,
            code: None,
            code_mode: Mode::from_env(),
            code_served: true,
            sent: Vec::new(),
            events: None,
            list_changed: false,
            initialized: false,
            listed: None,
        }
    }

    #[must_use]
    pub fn with_spool(mut self, spool: Option<Spool>) -> Self {
        self.wake = spool.as_ref().map(|spool| {
            let (wake, woken) = mpsc::channel();
            let sender = Sender {
                base: self.base.clone(),
                token: self.token.clone(),
                agent: self.agent.clone(),
                spool: spool.clone(),
                down: Arc::clone(&self.down),
            };
            thread::spawn(move || sender.run(&woken));
            wake
        });
        self.spool = spool;
        self
    }

    /**
     * One JSON-RPC message per line in, one per line out. EOF on the input ends the run, and a
     * detached `brain save` sends what the spool still holds, so the agent never waits on it.
     * A thread reads the input, so a late server answer can reach the client while it is idle, and
     * this loop alone writes the output, so a notification never splits a reply
     **/
    pub fn run(&mut self, input: impl BufRead + Send + 'static, output: impl Write) -> Result<()> {
        let (events, inbox) = mpsc::channel();
        self.events = Some(events.clone());
        thread::spawn(move || {
            for line in input.lines() {
                let event = match line {
                    Ok(line) => Event::Line(line),
                    Err(err) => Event::End(Some(err)),
                };
                let end = matches!(event, Event::End(_));
                if events.send(event).is_err() || end {
                    return;
                }
            }
            let _ = events.send(Event::End(None));
        });
        self.wake();
        let served = self.serve(&inbox, output);
        self.events = None;
        if self.spool.as_ref().is_some_and(Spool::has_writes) {
            hook::send_later();
        }

        served
    }

    fn serve(&mut self, inbox: &mpsc::Receiver<Event>, mut output: impl Write) -> Result<()> {
        let mut first = true;
        loop {
            let replies = match inbox.recv() {
                Ok(Event::Line(line)) => {
                    // The first call starts the code index of the agent's repo, detached, so no call waits on it
                    if first && self.code_mode.tools() {
                        code::index_cwd_later();
                    }

                    first = false;
                    self.handle(&line)
                }
                Ok(Event::Late { method, posted }) => self.late(&method, posted),
                Ok(Event::End(None)) | Err(_) => return Ok(()),
                Ok(Event::End(Some(err))) => return Err(err).context("read stdin"),
            };
            for reply in replies {
                let text = serde_json::to_string(&reply)?;
                writeln!(output, "{text}").context("write stdout")?;
            }
            output.flush().context("flush stdout")?;
        }
    }

    fn wake(&self) {
        if let Some(wake) = &self.wake {
            let _ = wake.send(());
        }
    }

    fn handle(&mut self, line: &str) -> Vec<Value> {
        let line = line.trim();
        if line.is_empty() {
            return Vec::new();
        }

        let method = serde_json::from_str::<Value>(line)
            .ok()
            .and_then(|message| {
                message
                    .get("method")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        if method.as_deref() == Some("notifications/initialized") {
            self.initialized = true;
        }

        // The map computes beside the server call, and the reply gets it within the hook's limit
        let instruct = self.code_mode.tools() && unwired_initialize(line);
        let map = (instruct && self.code_mode.map())
            .then(env::current_dir)
            .and_then(Result::ok)
            .map(code::start_map);
        let mut replies = self.route(line);
        self.report_rejected(&mut replies);
        if method.as_deref() == Some("initialize") {
            self.promise_list_changed(&mut replies);
        }
        if instruct && self.code_served {
            let text = map.and_then(StartMap::finish).map_or_else(
                || CODE_INSTRUCTIONS.to_string(),
                |map| format!("{CODE_INSTRUCTIONS}\n\n{map}"),
            );
            for reply in &mut replies {
                add_instructions(reply, &text);
            }
        }

        replies
    }

    /**
     * Adds to a tool reply the writes of this session that the server refused, or parked as a stale
     * edit, since the last one. A write is answered before the server sees it, so this is where
     * the agent learns of it. Each is told once, and only in a reply that carries tool content
     **/
    fn report_rejected(&mut self, replies: &mut [Value]) {
        let Some(spool) = &self.spool else {
            return;
        };
        // `get_mut`, since indexing a `Value` mutably inserts the key, and an error reply that gains
        // a `result` is no longer JSON-RPC
        let Some(content) = replies
            .iter_mut()
            .find_map(|reply| reply.get_mut("result")?.get_mut("content")?.as_array_mut())
        else {
            return;
        };
        self.sent.retain(|stem| {
            let text = match spool.fate(stem) {
                Fate::Waiting => return true,
                Fate::Gone => return false,
                Fate::Rejected(rejected) => rejected_line(&rejected),
                Fate::Parked(parked) => {
                    spool.clear_parked(stem);
                    parked_line(&parked)
                }
            };
            content.push(json!({ "type": "text", "text": text }));
            false
        });
    }

    fn route(&mut self, line: &str) -> Vec<Value> {
        let mut message: Value = match serde_json::from_str(line) {
            Ok(message) => message,
            Err(err) => {
                return vec![fault(
                    &Value::Null,
                    PARSE_ERROR,
                    &format!("invalid JSON: {err}"),
                )];
            }
        };
        // Clients probe this before `initialize` and wait 3 s for it. The bridge speaks only the
        // `initialize` lifecycle, and a stalled server would hold the `initialize` queued behind it
        if message.get("method").and_then(Value::as_str) == Some("server/discover") {
            let id = message.get("id").cloned().unwrap_or(Value::Null);
            if id.is_null() {
                return Vec::new();
            }

            return vec![fault(
                &id,
                METHOD_NOT_FOUND,
                "server/discover is not supported",
            )];
        }

        if self.code_mode.tools()
            && self.code_served
            && let Some(name) = code_tool(&message)
        {
            let id = message.get("id").cloned().unwrap_or(Value::Null);
            return vec![self.code_call(&id, &name, &message["params"]["arguments"])];
        }

        if let Some(project) = &self.project {
            add_project(&mut message, project);
        }

        let write = is_write(&message);
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        if write {
            // The server would refuse this call, so the agent gets the error now and not a saved line
            let missing = self
                .spool
                .as_ref()
                .and_then(Spool::tools)
                .map(|list| missing_args(&list, &message))
                .unwrap_or_default();
            if !missing.is_empty() {
                let name = message["params"]["name"].as_str().unwrap_or_default();
                let text = format!("{name} needs {}, nothing was saved", missing.join(", "));
                return vec![tool_error(&id, &text)];
            }

            if let Some(text) = self.review_problem(&message) {
                return vec![tool_error(&id, &text)];
            }

            if blank_handoff(&message) {
                return vec![tool_error(&id, BLANK_HANDOFF)];
            }

            add_key(&mut message);
        }

        if write && self.spool.is_some() {
            match self.spool_write(message.clone()) {
                Ok(key) => {
                    self.wake();
                    // Only the bridge can promise this, the CLI has no next call
                    let text = format!("{}. {REFUSAL_NOTE}", queued_line(&key));
                    return vec![tool_text(&id, &text)];
                }
                Err(err) => {
                    eprintln!("brain mcp: cannot spool this write, sending it now: {err:#}");
                }
            }
        }

        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let mut probing = false;
        if !write {
            self.wake();
            // A refused server answers a read at once, and one read in `PROBE` checks it again
            if self.down.load(Ordering::SeqCst) {
                if self.probed.is_some_and(|at| at.elapsed() < PROBE) {
                    return self.offline(&message, &id, &anyhow::anyhow!(UNREACHABLE));
                }

                self.probed = Some(Instant::now());
                probing = true;
            }
        }
        let agent = if probing {
            &self.probe_agent
        } else {
            &self.agent
        };
        // A notification gets no answer, so a stalled server must not hold the next call behind it
        if id.is_null() && !write {
            let job = self.job(&message, agent);
            let down = Arc::clone(&self.down);
            thread::spawn(move || match job.send() {
                Ok(_) => down.store(false, Ordering::SeqCst),
                Err(err) => {
                    if no_connection(&err) {
                        down.store(true, Ordering::SeqCst);
                    }

                    eprintln!("brain mcp: {err:#}");
                }
            });
            return Vec::new();
        }

        // A stalled server must not hold the client's startup, and these two have a local answer
        let local = method == "initialize"
            || (method == "tools/list" && self.spool.as_ref().and_then(Spool::tools).is_some());
        let posted = if local && !id.is_null() {
            let Some(posted) = self.post_by(&message, agent, DEADLINE) else {
                let late = anyhow::anyhow!(
                    "brain server did not answer {method} in {DEADLINE:?}, answered locally"
                );
                let mut replies = self.offline(&message, &id, &late);
                // The server may only be slow, so the session must not start told brain is unreachable
                for reply in &mut replies {
                    if let Some(result) = reply.get_mut("result").and_then(Value::as_object_mut) {
                        result.remove("instructions");
                    }
                }
                return replies;
            };
            posted
        } else {
            self.post(&message, agent)
        };
        match &posted {
            Ok(_) => self.down.store(false, Ordering::SeqCst),
            Err(err) if no_connection(err) => {
                self.down.store(true, Ordering::SeqCst);
                // The read just checked the server, so the next one waits `PROBE` like after a probe
                if !write {
                    self.probed = Some(Instant::now());
                }
            }
            Err(_) => {}
        }
        match posted {
            Ok(replies) => {
                if let Some(served) = replies
                    .iter()
                    .find_map(|reply| serves_code(&reply["result"]))
                {
                    self.code_served = served;
                }
                if method == "initialize" {
                    self.protocol = chosen_protocol(&replies);
                    self.save_protocol();
                }
                if method == "tools/list"
                    && let Some(spool) = &self.spool
                    && let Some(list) = replies.iter().find_map(|reply| reply.get("result"))
                {
                    spool.save_tools(list);
                }
                if method == "tools/list" {
                    self.listed = replies
                        .iter()
                        .find_map(|reply| reply.get("result"))
                        .cloned();
                }
                let mut replies = replies;
                if method == "tools/list" && self.code_mode.tools() && self.code_served {
                    add_code_tools_to_replies(&mut replies);
                }
                replies
            }
            Err(err) if unreachable(&err) && write && self.spool.is_some() => {
                match self.spool_write(message) {
                    Ok(key) => vec![tool_text(&id, &saved_line(&key))],
                    Err(saved) => vec![fault(
                        &id,
                        INTERNAL_ERROR,
                        &format!("{UNREACHABLE}, but this write was not saved: {saved:#}"),
                    )],
                }
            }
            Err(err) if unreachable(&err) => self.offline(&message, &id, &err),
            Err(err) => {
                // A notification has no id, so there is nothing the agent could match an error to
                if id.is_null() {
                    eprintln!("brain mcp: {err:#}");
                    return Vec::new();
                }

                vec![fault(&id, INTERNAL_ERROR, &format!("{err:#}"))]
            }
        }
    }

    /**
     * The answer while the server is down. `initialize` and `tools/list` are answered here, from the
     * last tool list the server sent, so an agent that starts now still gets its write tools
     **/
    fn offline(&mut self, message: &Value, id: &Value, err: &anyhow::Error) -> Vec<Value> {
        eprintln!("brain mcp: {err:#}");
        if id.is_null() {
            return Vec::new();
        }

        match message.get("method").and_then(Value::as_str) {
            Some("initialize") => {
                let version = message["params"]["protocolVersion"]
                    .as_str()
                    .unwrap_or(PROTOCOL)
                    .to_string();
                // The client's version can be newer than the server knows, and the server answers
                // 400 to a header it does not know. With no header it assumes a version it knows
                self.protocol = self.spool.as_ref().and_then(Spool::protocol).map(|saved| {
                    if valid_protocol(&version) && version < saved {
                        version.clone()
                    } else {
                        saved
                    }
                });
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": version,
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "brain", "version": env!("CARGO_PKG_VERSION") },
                        "instructions": UNREACHABLE,
                    }
                })]
            }
            // With no saved list the client gets the outage, not a list of the code tools alone
            Some("tools/list") => match self.spool.as_ref().and_then(Spool::tools) {
                Some(mut list) => {
                    self.listed = Some(list.clone());
                    if let Some(served) = serves_code(&list) {
                        self.code_served = served;
                    }
                    if self.code_mode.tools() && self.code_served {
                        add_code_tools(&mut list);
                    }

                    vec![json!({ "jsonrpc": "2.0", "id": id, "result": list })]
                }
                None => vec![fault(id, INTERNAL_ERROR, UNREACHABLE)],
            },
            _ => vec![fault(id, INTERNAL_ERROR, UNREACHABLE)],
        }
    }

    /**
     * Why the server would refuse this `session_review`, which is often the last call of a session,
     * so a refusal on the next call would reach nobody. A server from before the tool, or one with
     * its group off, lists none
     **/
    fn review_problem(&self, message: &Value) -> Option<String> {
        if message["params"]["name"] != json!(REVIEW_TOOL) {
            return None;
        }

        let list = self.spool.as_ref().and_then(Spool::tools);
        let served = list
            .as_ref()
            .and_then(|list| list["tools"].as_array())
            .is_none_or(|tools| tools.iter().any(|tool| tool["name"] == json!(REVIEW_TOOL)));
        if !served {
            return Some(NO_REVIEWS.into());
        }

        serde_json::from_value::<Review>(message["params"]["arguments"].clone())
            .map_err(Into::into)
            .and_then(|review| review.check())
            .err()
            .map(|err| format!("{err:#}, nothing was saved"))
    }

    /// Answers a `code_*` tool from the local code index of the bridge's working directory
    fn code_call(&mut self, id: &Value, name: &str, args: &Value) -> Value {
        let answer = env::current_dir()
            .context("no current directory")
            .and_then(|dir| {
                let index = match self.code.take() {
                    Some(index) => index,
                    None => CodeIndex::local()?,
                };
                let answer = index.call_tool(&dir, name, args);
                self.code = Some(index);
                answer
            });
        match answer {
            Ok(text) => tool_text(id, &text),
            Err(err) => tool_error(id, &format!("{err:#}")),
        }
    }

    /// Spools the write, keeps its file stem to follow what becomes of it, and returns its key
    fn spool_write(&mut self, message: Value) -> Result<String> {
        let spool = self.spool.as_ref().context("no state folder")?;
        let key = message["params"]["arguments"]["idempotency_key"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let write = SpooledWrite {
            path: "mcp".into(),
            protocol: self.protocol.clone(),
            body: message,
        };
        self.sent.push(spool.store_write(&key, &write)?);
        Ok(key)
    }

    /**
     * Adds `listChanged` to an `initialize` result, since the bridge sends that notification
     * itself when a late `tools/list` answer differs from the list it served
     **/
    fn promise_list_changed(&mut self, replies: &mut [Value]) {
        for reply in replies {
            let Some(capabilities) = reply
                .get_mut("result")
                .and_then(|result| result.get_mut("capabilities"))
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            let tools = capabilities
                .entry("tools")
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(tools) = tools.as_object_mut() {
                tools.insert("listChanged".into(), Value::Bool(true));
                self.list_changed = true;
            }
        }
    }

    /**
     * A server answer that came after the client got the local one. A `tools/list` answer replaces
     * the saved list, and when it differs the client hears `notifications/tools/list_changed`
     **/
    fn late(&mut self, method: &str, posted: Result<Vec<Value>>) -> Vec<Value> {
        match &posted {
            Ok(_) => self.down.store(false, Ordering::SeqCst),
            Err(err) if no_connection(err) => self.down.store(true, Ordering::SeqCst),
            Err(_) => {}
        }
        let replies = match posted {
            Ok(replies) => replies,
            Err(err) => {
                eprintln!("brain mcp: late {method}: {err:#}");
                return Vec::new();
            }
        };
        if method == "initialize" {
            if let Some(version) = chosen_protocol(&replies) {
                self.protocol = Some(version);
                self.save_protocol();
            }

            return Vec::new();
        }

        if method != "tools/list" {
            return Vec::new();
        }

        let Some(spool) = &self.spool else {
            return Vec::new();
        };
        let Some(list) = replies.iter().find_map(|reply| reply.get("result")) else {
            return Vec::new();
        };
        spool.save_tools(list);
        if let Some(served) = serves_code(list) {
            self.code_served = served;
        }
        if !self.list_changed || !self.initialized || self.listed.as_ref() == Some(list) {
            return Vec::new();
        }

        vec![json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" })]
    }

    fn save_protocol(&self) {
        if let (Some(spool), Some(version)) = (&self.spool, &self.protocol) {
            spool.save_protocol(version);
        }
    }

    fn job(&self, message: &Value, agent: &ureq::Agent) -> Post {
        // The server refuses an `initialize` whose header names another version than its body
        let initialize = message.get("method").and_then(Value::as_str) == Some("initialize");
        Post {
            base: self.base.clone(),
            token: self.token.clone(),
            protocol: self.protocol.clone().filter(|_| !initialize),
            agent: agent.clone(),
            message: message.clone(),
        }
    }

    fn post(&self, message: &Value, agent: &ureq::Agent) -> Result<Vec<Value>> {
        self.job(message, agent).send()
    }

    /**
     * Posts on its own thread and waits until `deadline`. None means the deadline passed, and the
     * answer goes to the `run` loop as `Event::Late` when it comes. The thread sends on `direct`
     * under its lock, so once this side takes the sender the answer can only go the late way
     **/
    fn post_by(
        &self,
        message: &Value,
        agent: &ureq::Agent,
        deadline: Duration,
    ) -> Option<Result<Vec<Value>>> {
        let (answer, answered) = mpsc::channel();
        let direct = Arc::new(Mutex::new(Some(answer)));
        let job = self.job(message, agent);
        let method = message["method"].as_str().unwrap_or_default().to_string();
        let events = self.events.clone();
        let shared = Arc::clone(&direct);
        thread::spawn(move || {
            let posted = job.send();
            let waiting = shared.lock().unwrap_or_else(PoisonError::into_inner);
            let posted = match waiting.as_ref() {
                Some(answer) => match answer.send(posted) {
                    Ok(()) => return,
                    Err(mpsc::SendError(posted)) => posted,
                },
                None => posted,
            };
            drop(waiting);
            if let Some(events) = events {
                let _ = events.send(Event::Late { method, posted });
            }
        });
        if let Ok(posted) = answered.recv_timeout(deadline) {
            return Some(posted);
        }

        direct.lock().unwrap_or_else(PoisonError::into_inner).take();
        answered.try_recv().ok()
    }
}

/// One post to the server's `/mcp`, owned, so it can run on a thread of its own
struct Post {
    base: String,
    token: String,
    protocol: Option<String>,
    agent: ureq::Agent,
    message: Value,
}

impl Post {
    /**
     * The replies, each a JSON-RPC message. A body that is not, as from a proxy that answers 2xx in
     * brain's place, is `Unreachable`, so the client never reads it and the local answer applies
     **/
    fn send(self) -> Result<Vec<Value>> {
        let message = self.message;
        let write = SpooledWrite {
            path: "mcp".into(),
            protocol: self.protocol,
            body: message,
        };
        // 202 answers a notification with an empty body, and the server has nothing to say back
        let send = if is_write(&write.body) {
            session::send
        } else {
            session::send_read
        };
        let body =
            send(&self.agent, &self.base, &self.token, &write).map_err(|err| match err
                .downcast::<ServerStatus>()
            {
                Ok(status) => anyhow::anyhow!(
                    "brain server returned {}: {}",
                    status.code,
                    short(&status.body)
                ),
                Err(err) => err,
            })?;
        let id = write.body.get("id").cloned().unwrap_or(Value::Null);
        messages(&body)
            .and_then(|replies| answers(replies, &id))
            .map_err(|err| Unreachable(format!("{err:#}: {}", short(&body))).into())
    }
}

/**
 * Keeps `replies` when each is JSON-RPC 2.0, a notification or a reply to `id`, and a call with an
 * id gets a reply to it
 **/
fn answers(replies: Vec<Value>, id: &Value) -> Result<Vec<Value>> {
    let valid = |reply: &Value| {
        reply["jsonrpc"] == json!("2.0")
            && (reply["method"].is_string()
                || (&reply["id"] == id
                    && (reply.get("result").is_some() ^ reply.get("error").is_some())))
    };
    if let Some(bad) = replies.iter().find(|reply| !valid(reply)) {
        anyhow::bail!(
            "brain server sent a message that is not a JSON-RPC answer to {id}: {}",
            short(&bad.to_string())
        );
    }

    if !id.is_null() && !replies.iter().any(|reply| &reply["id"] == id) {
        anyhow::bail!("brain server sent no answer to {id}");
    }

    Ok(replies)
}

/// The protocol version the server chose in its `initialize` result
fn chosen_protocol(replies: &[Value]) -> Option<String> {
    replies
        .iter()
        .find_map(|reply| reply["result"]["protocolVersion"].as_str())
        .filter(|version| valid_protocol(version))
        .map(str::to_string)
}

/// Told to a client that has no session start hook, with its map
const CODE_INSTRUCTIONS: &str = "Code map: call code_map first in a repo you do not know, and try code_where, code_refs and code_related before a broad grep. Fall back to grep when an answer is partial or stale, or when you search by text and not by name.";

/// An `initialize` from a client that has no session start hook. The agents `brain setup` wires
/// get their map from the hook
fn unwired_initialize(line: &str) -> bool {
    let Ok(message) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    if message.get("method").and_then(Value::as_str) != Some("initialize") {
        return false;
    }

    let client = message["params"]["clientInfo"]["name"]
        .as_str()
        .unwrap_or_default()
        .to_lowercase();
    let wired = ["claude", "codex", "opencode"]
        .iter()
        .any(|agent| client.contains(agent))
        || client == "pi"
        || client.starts_with("pi-");
    !wired
}

/// Appends `text` to the instructions of an `initialize` result
fn add_instructions(reply: &mut Value, text: &str) {
    let Some(result) = reply.get_mut("result").and_then(Value::as_object_mut) else {
        return;
    };
    let next = match result.get("instructions").and_then(Value::as_str) {
        Some(old) if !old.is_empty() => format!("{old}\n\n{text}"),
        _ => text.to_string(),
    };
    result.insert("instructions".into(), Value::String(next));
}

/// What a server result says of the code group, None when it names no groups, as an older server
fn serves_code(result: &Value) -> Option<bool> {
    let groups = result["_meta"][GROUPS_META].as_array()?;
    Some(
        groups
            .iter()
            .any(|group| group.as_str() == Some(ToolGroup::Code.as_str())),
    )
}

/// The name of a `code_*` tool this call names, which the bridge answers itself
fn code_tool(message: &Value) -> Option<String> {
    if message.get("method").and_then(Value::as_str) != Some("tools/call") {
        return None;
    }

    let name = message["params"]["name"].as_str()?;
    TOOLS.contains(&name).then(|| name.to_string())
}

/// Extends the replies that carry a result, and leaves errors and notifications as they are
fn add_code_tools_to_replies(replies: &mut [Value]) {
    for reply in replies {
        if let Some(result) = reply.get_mut("result") {
            add_code_tools(result);
        }
    }
}

/// Adds the code tools to a `tools/list` result, once
fn add_code_tools(result: &mut Value) {
    let Some(tools) = result.get_mut("tools").and_then(Value::as_array_mut) else {
        return;
    };
    tools.retain(|tool| {
        tool["name"]
            .as_str()
            .is_none_or(|name| !TOOLS.contains(&name))
    });
    tools.extend(code::tool_list());
}

/// A call to a tool that changes state. `handoff` with no body reads the handoff, so it is not one
fn is_write(message: &Value) -> bool {
    if message.get("method").and_then(Value::as_str) != Some("tools/call") {
        return false;
    }

    let params = &message["params"];
    params["name"].as_str().is_some_and(|name| {
        WRITE_TOOLS.contains(&name) && (name != "handoff" || !params["arguments"]["body"].is_null())
    })
}

/// A write gets its key before the first try, so a write the server took before it failed is not
/// applied twice when the spool sends it again
fn add_key(message: &mut Value) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let Some(params) = message.get_mut("params").and_then(Value::as_object_mut) else {
        return;
    };
    let args = params
        .entry("arguments")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(args) = args.as_object_mut() else {
        return;
    };
    let given = args
        .get("idempotency_key")
        .and_then(Value::as_str)
        .is_some_and(|key| !key.is_empty());
    if given {
        return;
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_nanos());
    let key = format!(
        "bridge-{nanos}-{}-{}",
        process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    args.insert("idempotency_key".into(), Value::String(key));
}

/// Sends the spool on its own thread, so a slow or down server never holds up the agent
struct Sender {
    base: String,
    token: String,
    agent: ureq::Agent,
    spool: Spool,
    down: Arc<AtomicBool>,
}

impl Sender {
    fn run(&self, woken: &mpsc::Receiver<()>) {
        let mut retry: Option<Duration> = None;
        loop {
            let next = match retry {
                None => woken.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(wait) => woken.recv_timeout(wait),
            };
            if next == Err(RecvTimeoutError::Disconnected) {
                return;
            }

            while woken.try_recv().is_ok() {}
            let stats = self
                .spool
                .flush_writes(&|write| session::send(&self.agent, &self.base, &self.token, write));
            if stats.down {
                self.down.store(true, Ordering::SeqCst);
            } else if stats.sent > 0 {
                self.down.store(false, Ordering::SeqCst);
            }
            retry = if stats.failed > 0 && self.spool.has_writes() {
                Some(retry.map_or(RETRY_FIRST, |wait| (wait * 2).min(RETRY_MAX)))
            } else {
                None
            };
        }
    }
}

fn tool_text(id: &Value, text: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "content": [{ "type": "text", "text": text }], "isError": false }
    })
}

fn tool_error(id: &Value, text: &str) -> Value {
    let mut reply = tool_text(id, text);
    reply["result"]["isError"] = Value::Bool(true);
    reply
}

/// What the agent reads, on its next tool call, of a write the server refused
fn rejected_line(rejected: &Rejected) -> String {
    format!(
        "brain refused an earlier write of this session, it is not saved: {} {}: {}",
        rejected.tool, rejected.note, rejected.reason
    )
}

/// What the agent reads, on its next tool call, of a spooled edit whose rev was stale
fn parked_line(parked: &Parked) -> String {
    format!(
        "brain did not apply an earlier edit of this session, the note changed after the rev you read: edit {}. Its body is parked in {} for the owner to merge. Get the note again and edit it with the new rev",
        parked.note, parked.path
    )
}

/// A `handoff` with a blank body, which the server refuses. No body at all is a read
fn blank_handoff(message: &Value) -> bool {
    let params = &message["params"];
    params["name"] == json!("handoff")
        && params["arguments"]["body"]
            .as_str()
            .is_some_and(|body| body.trim().is_empty())
}

/// The required arguments a tool call lacks, by the tool's schema in the server's last tool list
fn missing_args(list: &Value, message: &Value) -> Vec<String> {
    let name = &message["params"]["name"];
    let args = &message["params"]["arguments"];
    let Some(tool) = list["tools"]
        .as_array()
        .and_then(|tools| tools.iter().find(|tool| &tool["name"] == name))
    else {
        return Vec::new();
    };
    tool["inputSchema"]["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|field| args.get(field).is_none_or(Value::is_null))
        .map(str::to_string)
        .collect()
}

/// The agent's call carries no project, so the bridge adds the one it detected: `search` boosts it
/// and `context` loads its rules. Filters stay out, since a default filter would hide notes
fn add_project(message: &mut Value, project: &str) {
    if message.get("method").and_then(Value::as_str) != Some("tools/call") {
        return;
    }

    let Some(params) = message.get_mut("params").and_then(Value::as_object_mut) else {
        return;
    };
    let field = match params.get("name").and_then(Value::as_str) {
        Some("search") => "boost_project",
        Some("context") => "project",
        _ => return,
    };
    let args = params
        .entry("arguments")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(args) = args.as_object_mut() else {
        return;
    };
    if is_set(args, "project") || is_set(args, field) {
        return;
    }

    args.insert(field.to_string(), Value::String(project.to_string()));
}

fn is_set(args: &Map<String, Value>, field: &str) -> bool {
    args.get(field).is_some_and(|value| !value.is_null())
}

fn fault(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn short(body: &str) -> String {
    let line = body.lines().next().unwrap_or("").trim();
    if line.chars().count() <= BODY_CHARS {
        return line.to_string();
    }

    line.chars().take(BODY_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;
    use crate::read::code;
    use crate::read::code::Mode;
    use crate::testing::NO_WAIT;

    fn with_project(message: Value) -> Value {
        let mut message = message;
        add_project(&mut message, "webapp");
        message
    }

    fn call(tool: &str, args: &Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": args }
        })
    }

    #[test]
    fn search_without_a_project_gets_the_boost() {
        let sent = with_project(call("search", &json!({ "query": "deploy" })));
        let args = &sent["params"]["arguments"];
        assert_eq!(args["boost_project"], json!("webapp"));
        assert!(args.get("project").is_none(), "{args}");
    }

    #[test]
    fn a_probe_connects_for_less_time_than_a_write() {
        let bridge = Bridge::new("http://127.0.0.1:1", "t", None);
        let connect = |agent: &ureq::Agent| agent.config().timeouts().connect;
        assert_eq!(connect(&bridge.agent), Some(CONNECT_TIMEOUT));
        assert_eq!(connect(&bridge.probe_agent), Some(PROBE_CONNECT));
        assert!(PROBE_CONNECT < CONNECT_TIMEOUT);
    }

    #[test]
    fn an_argument_the_agent_sent_is_never_replaced() {
        let sent = with_project(call(
            "search",
            &json!({ "query": "deploy", "project": "shop" }),
        ));
        assert_eq!(sent["params"]["arguments"]["project"], json!("shop"));
        assert!(
            sent["params"]["arguments"].get("boost_project").is_none(),
            "{sent}"
        );

        let sent = with_project(call(
            "search",
            &json!({ "query": "deploy", "boost_project": "shop" }),
        ));
        assert_eq!(sent["params"]["arguments"]["boost_project"], json!("shop"));

        let sent = with_project(call("context", &json!({ "project": "shop" })));
        assert_eq!(sent["params"]["arguments"]["project"], json!("shop"));
    }

    #[test]
    fn context_gets_the_project_and_the_other_tools_get_nothing() {
        let sent = with_project(call("context", &json!({})));
        assert_eq!(sent["params"]["arguments"]["project"], json!("webapp"));

        let sent = with_project(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "context" }
        }));
        assert_eq!(sent["params"]["arguments"]["project"], json!("webapp"));

        for tool in [
            "get", "related", "since", "remember", "edit", "forget", "handoff",
        ] {
            let sent = with_project(call(tool, &json!({ "id": "index:1" })));
            assert_eq!(
                sent["params"]["arguments"],
                json!({ "id": "index:1" }),
                "{tool}"
            );
        }

        let listed = with_project(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }));
        assert_eq!(
            listed,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })
        );
    }

    #[test]
    fn a_null_argument_counts_as_missing() {
        let sent = with_project(call(
            "search",
            &json!({ "query": "deploy", "project": null, "boost_project": null }),
        ));
        assert_eq!(
            sent["params"]["arguments"]["boost_project"],
            json!("webapp")
        );
    }

    #[test]
    fn the_code_map_switch_drops_the_map_or_the_tools() {
        let init = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "clientInfo": { "name": "shop-worker" } }
        })
        .to_string();
        let mut bridge = Bridge::new("http://127.0.0.1:1", "t", None);

        bridge.code_mode = Mode::Tools;
        let replies = bridge.handle(&init);
        let text = replies[0]["result"]["instructions"]
            .as_str()
            .unwrap_or_default();
        assert!(text.ends_with(CODE_INSTRUCTIONS), "{text}");

        bridge.code_mode = Mode::Off;
        let replies = bridge.handle(&init);
        assert_eq!(replies[0]["result"]["instructions"], json!(UNREACHABLE));
        let replies = bridge.handle(&call("code_where", &json!({ "name": "main" })).to_string());
        assert_eq!(replies[0]["error"]["message"], json!(UNREACHABLE));
    }

    #[test]
    fn a_server_without_the_code_group_gets_no_code_tools_from_the_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path().to_path_buf());
        let list_line = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }).to_string();
        let init = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "clientInfo": { "name": "shop-worker" } }
        })
        .to_string();
        let names = |reply: &Value| -> Vec<String> {
            reply["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap().to_string())
                .collect()
        };

        for (groups, served) in [(json!(["tasks"]), false), (json!(["code"]), true)] {
            spool.save_tools(&json!({
                "tools": [{ "name": "search", "inputSchema": { "type": "object" } }],
                "_meta": { GROUPS_META: groups },
            }));
            let mut bridge = Bridge::new("http://127.0.0.1:1", "t", None);
            bridge.code_mode = Mode::Tools;
            bridge.spool = Some(spool.clone());

            let listed = names(&bridge.handle(&list_line)[0]);
            assert_eq!(
                listed.iter().any(|name| name == "code_where"),
                served,
                "{listed:?}"
            );
            let replies = bridge.handle(&init);
            let text = replies[0]["result"]["instructions"].as_str().unwrap();
            assert_eq!(text.ends_with(CODE_INSTRUCTIONS), served, "{text}");
        }
        // The last bridge saw no code group, so a code call goes to the server, which is down
        let mut bridge = Bridge::new("http://127.0.0.1:1", "t", None);
        bridge.code_mode = Mode::Tools;
        bridge.spool = Some(spool.clone());
        spool.save_tools(&json!({ "tools": [], "_meta": { GROUPS_META: [] } }));
        bridge.handle(&list_line);
        let replies = bridge.handle(&call("code_where", &json!({ "symbol": "main" })).to_string());
        assert_eq!(
            replies[0]["error"]["message"],
            json!(UNREACHABLE),
            "{}",
            replies[0]
        );
    }

    #[test]
    fn an_error_reply_and_a_notification_never_gain_a_result() {
        let mut replies = vec![
            json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": -32603, "message": "down" } }),
            json!({ "jsonrpc": "2.0", "method": "notifications/progress", "params": {} }),
            json!({ "jsonrpc": "2.0", "id": 2, "result": { "tools": [] } }),
        ];
        let before = replies.clone();
        add_code_tools_to_replies(&mut replies);
        assert_eq!(replies[..2], before[..2]);
        assert!(replies[0].get("result").is_none(), "{}", replies[0]);
        assert!(replies[1].get("result").is_none(), "{}", replies[1]);
        assert_eq!(replies[2]["result"]["tools"], json!(code::tool_list()));
    }

    #[test]
    fn a_late_tool_list_is_told_once_promised_and_only_when_it_differs_from_the_clients() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path().to_path_buf());
        let old = json!({ "tools": [{ "name": "search" }] });
        let new = json!({ "tools": [{ "name": "search" }, { "name": "fresh" }] });
        spool.save_tools(&old);
        let mut bridge = Bridge::new("http://127.0.0.1:1", "t", None);
        bridge.spool = Some(spool.clone());
        let reply = |list: &Value| Ok(vec![json!({ "jsonrpc": "2.0", "id": 2, "result": list })]);
        let changed =
            vec![json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" })];

        // The server refuses, so the client gets the saved list
        bridge.handle(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }).to_string());
        bridge.initialized = true;
        assert!(
            bridge.late("tools/list", reply(&new)).is_empty(),
            "never promised"
        );
        bridge.list_changed = true;
        bridge.initialized = false;
        assert!(
            bridge.late("tools/list", reply(&new)).is_empty(),
            "not initialized"
        );
        bridge.initialized = true;
        assert!(
            bridge.late("tools/list", reply(&old)).is_empty(),
            "the list it got"
        );

        // Another session saved the new list first, and this client still holds the old one
        spool.save_tools(&new);
        assert_eq!(bridge.late("tools/list", reply(&new)), changed);
        assert_eq!(spool.tools(), Some(new));
    }

    #[test]
    fn a_stalled_server_gets_a_local_initialize_that_never_calls_it_unreachable() {
        // Bound and never accepted, so the connection opens and the request never gets an answer
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let mut bridge = Bridge::new(&base, "t", None);
        let initialize = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": PROTOCOL, "clientInfo": { "name": "claude-code" } }
        });
        let start = Instant::now();
        let replies = bridge.handle(&initialize.to_string());
        assert!(start.elapsed() < NO_WAIT, "took {:?}", start.elapsed());
        assert_eq!(replies.len(), 1);
        let result = &replies[0]["result"];
        assert_eq!(result["capabilities"]["tools"]["listChanged"], json!(true));
        assert!(result.get("instructions").is_none(), "{result}");
    }

    #[test]
    fn a_read_refused_while_brain_seemed_up_starts_the_probe_interval() {
        let mut bridge = Bridge::new("http://127.0.0.1:1", "t", None);
        let read = call("search", &json!({ "query": "deploy" })).to_string();
        let replies = bridge.handle(&read);
        assert_eq!(replies[0]["error"]["message"], json!(UNREACHABLE));

        // Bound and never accepted, so a request that goes out never gets an answer
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        bridge.base = format!("http://{}", listener.local_addr().unwrap());
        let start = Instant::now();
        let replies = bridge.handle(&read);
        assert!(start.elapsed() < NO_WAIT, "took {:?}", start.elapsed());
        assert_eq!(replies[0]["error"]["message"], json!(UNREACHABLE));
    }

    #[test]
    fn an_error_reply_never_gains_a_result() {
        let dir = tempfile::tempdir().unwrap();
        let mut bridge = Bridge::new("http://127.0.0.1:1", "t", None);
        bridge.spool = Some(Spool::new(dir.path().to_path_buf()));
        let replies = bridge.handle(&call("search", &json!({ "query": "deploy" })).to_string());
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["error"]["message"], json!(UNREACHABLE));
        assert!(replies[0].get("result").is_none(), "{}", replies[0]);
    }

    #[test]
    fn answers_keep_json_rpc_and_refuse_the_rest() {
        let id = json!(3);
        let reply = json!({ "jsonrpc": "2.0", "id": 3, "result": {} });
        let progress = json!({ "jsonrpc": "2.0", "method": "notifications/progress" });
        let kept = answers(vec![progress.clone(), reply.clone()], &id).unwrap();
        assert_eq!(kept, vec![progress, reply]);

        for bad in [
            json!({ "status": "ok" }),
            json!({ "jsonrpc": "2.0", "id": 4, "result": {} }),
            json!({ "jsonrpc": "2.0", "id": 3, "result": {}, "error": {} }),
            json!({ "jsonrpc": "2.0", "id": 3 }),
        ] {
            assert!(answers(vec![bad.clone()], &id).is_err(), "{bad}");
        }
        assert!(answers(Vec::new(), &id).is_err());
        assert!(answers(Vec::new(), &Value::Null).is_ok());
    }

    #[test]
    fn a_protocol_version_that_is_not_a_date_is_never_chosen() {
        let reply = |version: &str| {
            vec![json!({ "jsonrpc": "2.0", "id": 1, "result": { "protocolVersion": version } })]
        };
        assert_eq!(
            chosen_protocol(&reply("2025-06-18")).as_deref(),
            Some("2025-06-18")
        );
        for bad in ["2025-06-18\r\nx-evil: 1", "", "latest", "2025-6-18"] {
            assert_eq!(chosen_protocol(&reply(bad)), None, "{bad:?}");
        }
    }

    #[test]
    fn a_line_that_is_not_json_gets_a_parse_error() {
        let mut bridge = Bridge::new("http://127.0.0.1:1", "t", None);
        let replies = bridge.handle("not json");
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["error"]["code"], json!(PARSE_ERROR));
        assert_eq!(replies[0]["id"], Value::Null);
        assert_eq!(bridge.handle("   "), Vec::<serde_json::Value>::new());
    }
}
