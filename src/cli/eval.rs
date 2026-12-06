use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{env, fs, io};

use anyhow::Context;
use brain::config::{Config, Gpu};
use brain::eval::copy::{self, Kind};
use brain::eval::preflight::{self, Limits, Load, Policy, Seen};
use brain::eval::{self, Outcome, codemap};
use brain::ml::device::Device;
use brain::{config, read::hook};
use clap::builder::RangedU64ValueParser;
use clap::{Args, Subcommand};

#[derive(Args)]
pub(crate) struct PartFlags {
    /// Skip the sealed fifth of the questions, for tuning
    #[arg(long, conflicts_with = "sealed")]
    open: bool,
    /// Run only the sealed fifth of the questions, for the number that is reported
    #[arg(long)]
    sealed: bool,
}

impl PartFlags {
    pub(crate) fn part(&self) -> eval::judge::Part {
        if self.sealed {
            eval::judge::Part::Sealed
        } else if self.open {
            eval::judge::Part::Open
        } else {
            eval::judge::Part::All
        }
    }
}

#[derive(Args)]
pub(crate) struct IndexFlags {
    /// Keep the eval's index in this folder and reuse it on the next run, which then skips the
    /// ingest and the embedding. It is built again when the dataset, the selection, the embedding
    /// model, the chunker, the schema or the form of the documents changed
    #[arg(long)]
    index: Option<PathBuf>,
    /// Build the index in `--index` again. The old contents move to its `.trash` folder
    #[arg(long, requires = "index")]
    index_rebuild: bool,
}

impl IndexFlags {
    fn options(&self) -> eval::index::Options {
        eval::index::Options {
            dir: self.index.clone(),
            rebuild: if self.index_rebuild {
                eval::index::Rebuild::Always
            } else {
                eval::index::Rebuild::Stale
            },
        }
    }
}

#[derive(Args)]
pub(crate) struct CopyFlags {
    /// Run on a copy of this folder, made in a new folder under `--copy-dir` and removed when the
    /// run ends, also on an error, SIGINT or SIGTERM. For `sessions`, `queries` and `memory` it is
    /// a data folder, which a running server may be writing. For `locomo` and `longmemeval` it is
    /// a folder an earlier `--index` kept
    #[arg(long, value_name = "DIR", conflicts_with = "index")]
    copy_of: Option<PathBuf>,
    /// Where the copy goes. It needs twice the size of the index free. Default: the system temp folder
    #[arg(long, value_name = "DIR", requires = "copy_of")]
    copy_dir: Option<PathBuf>,
}

impl CopyFlags {
    /// The copy `--copy-of` asks for, made after the handler that removes it on a signal is in place
    pub(crate) fn make(&self, kind: Kind) -> anyhow::Result<Option<copy::Copy>> {
        let Some(source) = &self.copy_of else {
            return Ok(None);
        };

        copy::remove_on_signal()?;
        let dir = self.copy_dir.clone().unwrap_or_else(env::temp_dir);
        copy::make(&copy::Request {
            source,
            kind,
            dir: &dir,
            free: &copy::free_bytes,
        })
        .map(Some)
    }
}

#[derive(Args)]
pub(crate) struct DebugFlags {
    /// Write each question's whole search trace here, one JSON line per question, for `brain eval lost`
    #[arg(long)]
    trace: Option<PathBuf>,
    /// Do not write the debug log. By default every run writes one beside `--out`, as
    /// `<out>.debug.jsonl`, or under `eval/logs` in brain's state folder
    #[arg(long)]
    no_debug: bool,
    /// Rank each gold item down to this row of every list. Each list fetches at least this many
    /// rows for the log, the hits and the scores stay those of a run without it. Default: 50
    #[arg(long, value_name = "N", value_parser = RangedU64ValueParser::<usize>::new().range(1..))]
    pub(crate) depth: Option<usize>,
}

impl DebugFlags {
    pub(crate) fn paths(&self, out: Option<&Path>, set: &str) -> eval::debug::Paths {
        eval::debug::Paths {
            debug: if self.no_debug {
                None
            } else {
                eval::debug::debug_path(out, hook::state_dir().as_deref(), set)
            },
            trace: self.trace.clone(),
        }
    }
}

#[derive(Args)]
pub(crate) struct LoadFlags {
    /// The 1 minute load average per CPU above which the machine is busy and the run stops
    #[arg(long, default_value_t = preflight::MAX_LOAD, allow_negative_numbers = true)]
    max_load: f64,
    /// On a busy machine, look again every 10 s for this many minutes before giving up
    #[arg(long, conflicts_with = "force")]
    wait_idle: Option<u64>,
    /// Run on a busy machine and mark the run as loaded, which is not a number to report
    #[arg(long)]
    force: bool,
    /// A lock file other GPU jobs hold while they run, so a run waits for them. Off by default
    #[arg(long)]
    ml_lock: Option<PathBuf>,
}

impl LoadFlags {
    /// Checks the machine before any work. Returns what it saw and how to read the load again
    pub(crate) fn check(&self) -> anyhow::Result<(Seen, Box<dyn Fn() -> Load>)> {
        let device = Device::auto();
        let lock = self.ml_lock.clone();
        let read = move || preflight::read(device, lock.as_deref());
        let policy = match (self.force, self.wait_idle) {
            (true, _) => Policy::Force,
            (false, Some(minutes)) => Policy::Wait(Duration::from_secs(minutes.saturating_mul(60))),
            (false, None) => Policy::Fail,
        };
        // The evals build their own config, which has the default `[gpu]`
        let limits = Limits::new(self.max_load, &Gpu::default());
        let seen = preflight::gate(&limits, policy, preflight::POLL, &mut || read())?;
        Ok((seen, Box::new(read)))
    }
}

/// Ends a run's debug log and prints where it is and its totals
pub(crate) fn finish_debug(log: eval::debug::Log) -> anyhow::Result<()> {
    if let Some(load) = log.load_summary() {
        eprintln!("{load}");
    }
    if let Some((path, footer)) = log.finish()? {
        eprintln!("debug log: {} ({})", path.display(), footer.summary());
    }
    Ok(())
}

#[derive(Subcommand)]
pub(crate) enum EvalAction {
    /// Measure the code map against no code map on real tasks, each agent in the sandbox
    Codemap {
        #[command(subcommand)]
        action: CodemapAction,
    },
    /// Score recall on the `LoCoMo` conversations, loaded as agent sessions into a temp index, or into the one `--index` keeps
    Locomo {
        /// The `LoCoMo` file `locomo10.json`, checked against its pinned sha256
        data: PathBuf,
        /// Write the full report, with each question's hits, as JSON here
        #[arg(long)]
        out: Option<PathBuf>,
        /// Stop after this many questions
        #[arg(long)]
        limit: Option<usize>,
        /// A report of an earlier run: count the questions found in the top 10 now and not then, and the reverse
        #[arg(long)]
        base: Option<PathBuf>,
        /// Wait for each query vector only as long as the served search does, 120 ms, to measure
        /// that path under this machine's load. Without it a search waits up to 30 s
        #[arg(long)]
        live_wait: bool,
        #[command(flatten)]
        part: PartFlags,
        #[command(flatten)]
        index: IndexFlags,
        #[command(flatten)]
        copy: CopyFlags,
        #[command(flatten)]
        debug: DebugFlags,
        #[command(flatten)]
        load: LoadFlags,
    },
    /// Score recall on `LongMemEval-S`, each question's haystack loaded as agent sessions into a temp index,
    /// or into the one `--index` keeps.
    /// `recall` is the share of answer sessions in the top k, `recall_all` counts a question when all of them
    /// are in the top k, `hit` when any is
    Longmemeval {
        /// The `LongMemEval-S` file `longmemeval_s`, checked against its pinned sha256
        data: PathBuf,
        /// Write the full report, with each question's hits, as JSON here
        #[arg(long)]
        out: Option<PathBuf>,
        /// Stop after this many questions, and ingest only their sessions
        #[arg(long, conflicts_with = "sample")]
        limit: Option<usize>,
        /// Wait for each query vector only as long as the served search does, 120 ms, to measure
        /// that path under this machine's load. Without it a search waits up to 30 s
        #[arg(long)]
        live_wait: bool,
        /// Search this many questions of each type, the same ones on every run, and ingest only
        /// their sessions. For a first look: a sampled run is not a number to report
        #[arg(long)]
        sample: Option<usize>,
        #[command(flatten)]
        index: IndexFlags,
        #[command(flatten)]
        copy: CopyFlags,
        #[command(flatten)]
        debug: DebugFlags,
        #[command(flatten)]
        load: LoadFlags,
    },
    /// Read a run's debug log or `--trace` file: per category, the lists that held the gold items
    /// of the lost questions. With `--base`, the questions that run found and this one lost
    Lost {
        /// The debug log or the `--trace` file of `brain eval locomo`, `longmemeval` or `sessions`
        run: PathBuf,
        /// The same file of an earlier run
        #[arg(long)]
        base: Option<PathBuf>,
    },
    /// Whether brain answers what Claude Code's memory files hold as well as the files do, the
    /// bar for turning auto memory off
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
    /// Score your own session questions: whether the search finds the session each one came from
    /// in the top 10 and top 3 (strict), or a session of the same title (by task)
    Sessions {
        /// The set, one JSON object per line with `question`, `path` and `title`
        set: PathBuf,
        /// The data folder to search, such as a copy of the live index. Default: the config's
        #[arg(long)]
        index: Option<PathBuf>,
        #[command(flatten)]
        copy: CopyFlags,
        /// Write the full report, with each question's hits, as JSON here
        #[arg(long)]
        out: Option<PathBuf>,
        /// Sessions from a month before this one, as `YYYY-MM`, count as older
        #[arg(long)]
        older_than: String,
        /// Wait for each query vector only as long as the served search does, 120 ms. Without it
        /// a search waits up to 30 s
        #[arg(long)]
        live_wait: bool,
        #[command(flatten)]
        debug: DebugFlags,
        #[command(flatten)]
        load: LoadFlags,
    },
    /// Score a list of note queries: recall@10 and MRR of brain and each `--also` system
    /// against one pool of their top 10, each note marked relevant or not
    Queries {
        /// The queries, one per line. Default: `eval/notes/queries.txt` in brain's state folder
        file: Option<PathBuf>,
        /// The data folder to search, such as a copy of the live index. Default: the config's
        #[arg(long)]
        index: Option<PathBuf>,
        #[command(flatten)]
        copy: CopyFlags,
        /// Write the full report, with each query's hits, as JSON here
        #[arg(long)]
        out: Option<PathBuf>,
        /// The source the queries search
        #[arg(long, default_value = "notes")]
        source: String,
        /// Another system's answers as `name=<file>`, one JSON line per query: an array of hits
        /// with a `path` or `file`, or a brain `/api/search` response. Repeat for more
        #[arg(long, value_name = "NAME=FILE")]
        also: Vec<String>,
        /// The relevance judgement: the pool and the marks. Without `--command` the run scores
        /// against it with no model. Default: `eval/notes/judged.json` in brain's state folder
        #[arg(long)]
        judged: Option<PathBuf>,
        /// The agent command that marks each pooled note, which gets each prompt as its last
        /// argument. It judges the pool of this run and writes `--judged`
        #[arg(long)]
        command: Option<String>,
        /// Replies already given, by command and prompt. Default: `judge-cache` in brain's state folder
        #[arg(long)]
        cache: Option<PathBuf>,
        /// Agent calls at once
        #[arg(long, default_value_t = 4)]
        jobs: usize,
        /// Wait for each query vector only as long as the served search does, 120 ms. Without it
        /// a search waits up to 30 s
        #[arg(long)]
        live_wait: bool,
        #[command(flatten)]
        load: LoadFlags,
    },
    /// Answer each question of a `LoCoMo` or `LongMemEval` report from its hits with an agent, and grade the answers
    Judge {
        /// The report `brain eval locomo --out` or `brain eval longmemeval --out` wrote
        report: PathBuf,
        /// The agent command, which gets each prompt as its last argument, such as
        /// "claude -p --no-session-persistence"
        #[arg(long)]
        command: String,
        /// Whose prompts answer and grade. A score is reported with its protocol and its commands
        #[arg(long, value_enum, default_value_t = eval::protocol::Protocol::Brain)]
        protocol: eval::protocol::Protocol,
        /// The command that grades the answers, when it is not the one that answers
        #[arg(long)]
        judge_command: Option<String>,
        /// Write every question's answer and grade as JSON here
        #[arg(long)]
        out: Option<PathBuf>,
        /// Replies already given, by command and prompt. Defaults to `judge-cache` in brain's state
        /// folder, so later runs and other reports reuse them
        #[arg(long)]
        cache: Option<PathBuf>,
        /// Judge every answerable question, not 50 per category
        #[arg(long)]
        all: bool,
        /// Agent calls at once
        #[arg(long, default_value_t = 4)]
        jobs: usize,
        /// Answer from the hits as the MCP `search` tool serves them, not their whole chunks
        #[arg(long)]
        served: bool,
        /// Show each hit in a compact form, let the reader open up to two, and answer from what
        /// `get` returns for them. Takes a `LoCoMo` report with `opened` and reads served hits
        #[arg(long, conflicts_with = "search_loop")]
        two_step: bool,
        /// Show the served hits, then let the reader search again or get a range from the brain at
        /// `--url`, up to `--steps` calls, before it answers. Takes a report with served hits
        #[arg(long = "loop", requires = "url")]
        search_loop: bool,
        /// The running brain the loop searches, which serves the index the report searched. The
        /// token is `BRAIN_TOKEN`, else the credentials file
        #[arg(long)]
        url: Option<String>,
        /// Reader calls per question in the loop, the answer included
        #[arg(long, default_value_t = eval::judge::STEPS)]
        steps: usize,
        /// The verdicts of an earlier run (`--out`): count the questions right now and wrong then, and the reverse
        #[arg(long)]
        base: Option<PathBuf>,
        #[command(flatten)]
        part: PartFlags,
        /// Do not write the debug log, which holds each question's calls, their time and cache use
        #[arg(long)]
        no_debug: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum MemoryAction {
    /// Write the question set from Claude Code's memory files, into brain's state folder
    Questions {
        /// The Claude projects folder. Default: `~/.claude/projects`
        #[arg(long)]
        memory: Option<PathBuf>,
        /// The agent command that writes two questions and their answers from each file, such as
        /// "claude -p --model haiku". Without it each file's description is its one question,
        /// which `run` scores by recall alone
        #[arg(long)]
        command: Option<String>,
        /// Where the set goes. Default: `eval/memory/questions.json` in brain's state folder
        #[arg(long)]
        out: Option<PathBuf>,
        /// Replies already given, by command and prompt. Default: `judge-cache` in brain's state folder
        #[arg(long)]
        cache: Option<PathBuf>,
        /// Agent calls at once
        #[arg(long, default_value_t = 4)]
        jobs: usize,
    },
    /// Read each question's context in both arms with no model: `MEMORY.md` and the question's
    /// file, and what `brain context` injects plus one search for the question
    Run {
        /// The set `questions` wrote. Default: `eval/memory/questions.json` in brain's state folder
        #[arg(long)]
        questions: Option<PathBuf>,
        /// Where the report goes. Default: `eval/memory/report.json` in brain's state folder
        #[arg(long)]
        out: Option<PathBuf>,
        /// The data folder to search, such as a copy of the live index. Default: the config's
        #[arg(long)]
        index: Option<PathBuf>,
        #[command(flatten)]
        copy: CopyFlags,
        /// Wait for each query vector only as long as the served search does, 120 ms. Without it
        /// a search waits up to 30 s
        #[arg(long)]
        live_wait: bool,
        #[command(flatten)]
        load: LoadFlags,
    },
    /// Answer each question of a run from each arm's context with an agent, grade the answers, and
    /// check the bar: brain at or above the files' accuracy at no more tokens
    Judge {
        /// The report `run` wrote. Default: `eval/memory/report.json` in brain's state folder
        #[arg(long)]
        report: Option<PathBuf>,
        /// The agent command, which gets each prompt as its last argument, such as
        /// "claude -p --model haiku"
        #[arg(long)]
        command: String,
        /// The command that grades the answers, when it is not the one that answers
        #[arg(long)]
        judge_command: Option<String>,
        /// Where the verdicts go. Default: `eval/memory/verdicts.json` in brain's state folder
        #[arg(long)]
        out: Option<PathBuf>,
        /// Replies already given, by command and prompt. Default: `judge-cache` in brain's state folder
        #[arg(long)]
        cache: Option<PathBuf>,
        /// Agent calls at once
        #[arg(long, default_value_t = 4)]
        jobs: usize,
    },
}

#[derive(Subcommand)]
pub(crate) enum CodemapAction {
    /// Add real tasks from a repo's history to the task file
    Tasks {
        /// The task file, which this adds to
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, default_value = "main")]
        branch: String,
        /// Globs of test files, comma separated
        #[arg(long, value_delimiter = ',', required = true)]
        tests: Vec<String>,
        /// Test paths that contain one of these are skipped, comma separated
        #[arg(long, value_delimiter = ',')]
        skip: Vec<String>,
        /// The check per test file, with {path} and {stem}
        #[arg(long)]
        check: String,
        #[arg(long, default_value = "rust")]
        lang: String,
        #[arg(long, default_value_t = 300)]
        scan: u32,
        #[arg(long, default_value_t = 10)]
        limit: usize,
        #[arg(long, default_value_t = 400)]
        max_lines: u64,
    },
    /// Run the tasks in every arm and write the results table
    Run {
        /// The task file `brain eval codemap tasks` writes
        #[arg(long)]
        file: PathBuf,
        /// Task ids, comma separated. Default: every task
        #[arg(long, value_delimiter = ',')]
        tasks: Vec<String>,
        #[arg(long, value_delimiter = ',', default_value = "off,tools,on")]
        arms: Vec<String>,
        #[arg(long, default_value_t = 3)]
        reps: u32,
        #[arg(long, default_value = "sonnet")]
        model: String,
        /// The brain binary the agents run. Default: this one
        #[arg(long)]
        brain: Option<PathBuf>,
        /// Where the build output of each repo is kept between runs
        #[arg(long)]
        state: Option<PathBuf>,
        /// Seconds an agent may run
        #[arg(long, default_value_t = 1800)]
        timeout: u64,
        /// Seconds a check may run
        #[arg(long, default_value_t = 1200)]
        check_timeout: u64,
        /// The most an agent run may spend in USD, 0 for no cap
        #[arg(long, default_value_t = 0.0)]
        budget: f64,
        /// A results file to resume
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Write the table of a results file
    Table { path: PathBuf },
}

pub(crate) fn codemap(action: CodemapAction) -> anyhow::Result<()> {
    let out = &mut io::stdout();
    match action {
        CodemapAction::Tasks {
            file,
            repo,
            branch,
            tests,
            skip,
            check,
            lang,
            scan,
            limit,
            max_lines,
        } => codemap::build_tasks(
            &codemap::TasksArgs {
                file,
                repo,
                branch,
                tests,
                skip,
                check,
                lang,
                scan,
                limit,
                max_lines,
            },
            out,
        ),
        CodemapAction::Run {
            file,
            tasks,
            arms,
            reps,
            model,
            brain,
            state,
            timeout,
            check_timeout,
            budget,
            out: results,
        } => {
            let brain = match brain {
                Some(brain) => brain,
                None => env::current_exe().context("find the brain binary")?,
            };
            let state = match state {
                Some(state) => state,
                None => hook::state_dir()
                    .context("no state folder, HOME is not set")?
                    .join("codemap-eval"),
            };
            codemap::run(
                &codemap::RunArgs {
                    file,
                    tasks,
                    arms,
                    reps,
                    model,
                    brain,
                    state,
                    timeout: Duration::from_secs(timeout),
                    check_timeout: Duration::from_secs(check_timeout),
                    budget,
                    out: results,
                },
                out,
            )
        }
        CodemapAction::Table { path } => {
            print!("{}", codemap::table(&path)?);
            Ok(())
        }
    }
}

/// `<state>/eval/<name>`, where the private sets live
pub(crate) fn private_set(state: Option<&Path>, name: &str) -> anyhow::Result<PathBuf> {
    let state = state
        .context("brain has no state folder, set BRAIN_STATE_DIR or HOME, or name the file")?;
    Ok(state.join("eval").join(name))
}

/// The config with its data folder moved to `index` or to the copy `--copy-of` made, so a run can
/// search a copy of the live index
pub(crate) fn searched_config(
    config: &Config,
    index: Option<PathBuf>,
    copy: Option<&copy::Copy>,
) -> Config {
    if let Some(copy) = copy {
        return copy.config(config);
    }

    let mut searched = config.clone();
    if let Some(index) = index {
        searched.data_dir = index;
    }

    searched
}

/// `--index`, or the copy `--copy-of` made, which the run reuses when its key matches
pub(crate) fn kept_options(index: &IndexFlags, copy: Option<&copy::Copy>) -> eval::index::Options {
    let mut options = index.options();
    if let Some(copy) = copy {
        options.dir = Some(copy.root().to_path_buf());
    }

    options
}

pub(crate) fn write_report<T: serde::Serialize>(out: &Path, report: &T) -> anyhow::Result<()> {
    fs::write(out, serde_json::to_vec_pretty(report)?)
        .with_context(|| format!("write {}", out.display()))
}

/// Appends a run to the history of the brain the config names, which `/ui/eval` shows. An eval
/// with no config file runs all the same and says the run was not recorded
pub(crate) fn record_history(config_path: &Path, entry: &eval::history::Entry) {
    match config::load(config_path)
        .and_then(|config| eval::history::append(&config.data_dir, entry))
    {
        Ok(path) => eprintln!("history: {}", path.display()),
        Err(err) => eprintln!("history: not recorded, {err:#}"),
    }
}

pub(crate) fn print_eval(outcome: &Outcome) {
    for report in &outcome.reports {
        println!(
            "{}: {} queries  recall@10 {:.3}  MRR {:.3}  p50 {:.1} ms  p95 {:.1} ms",
            report.engine, report.queries, report.recall, report.mrr, report.p50_ms, report.p95_ms
        );
        for case in report.cases.iter().filter(|case| case.recall < 1.0) {
            println!(
                "  miss  recall {:.2}  {:?}  expected {}",
                case.recall,
                case.query,
                if case.expect.is_empty() {
                    "no hits".to_string()
                } else {
                    case.expect.join(", ")
                }
            );
        }
    }

    if let Some(newest) = &outcome.newest {
        print!("{}", eval::newest::table(newest));
    }
}
