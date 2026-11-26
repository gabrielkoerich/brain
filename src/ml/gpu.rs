use std::ffi::OsString;
use std::fs::{File, TryLockError};
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
#[cfg(test)]
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::Gpu;
#[cfg(test)]
use crate::testing::BLOCKED;

/// Room left on the card past brain's own cap, so less free than cap plus this means another job holds it
const FREE_MARGIN_MB: i64 = 512;
/// What the CUDA context holds on the card outside the arena `cap_mb` limits
pub(crate) const CONTEXT_MB: u64 = 512;
/// A stuck driver hangs `nvidia-smi`, and the writer waits on it
pub(crate) const CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// `nvidia-smi` costs tens of milliseconds, so one check covers a run of batches
const CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// With no embed or rerank waiting the slow checks run this rarely, the yield lock still on every call
const IDLE_INTERVAL: Duration = Duration::from_mins(1);
/// brain goes back to the GPU only after this long with no signal, so a job between steps keeps it
pub(crate) const QUIET: Duration = Duration::from_mins(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// brain may use the GPU
    Free,
    /// A training job owns the GPU, so brain stays on the CPU and skips rerank
    Training,
}

/// Which models sit on CUDA now
#[derive(Debug, Clone, Copy)]
pub struct OnCuda {
    pub embed: bool,
    pub rerank: bool,
}

/// Whether embed or rerank work waits, which sets how often the slow checks run
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Work {
    Waits,
    Idle,
}

/// Why brain embeds on the CPU, as `/health` shows it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    NoGpu,
    YieldLock,
    GpuFull,
    /// The CUDA provider failed to load or to run
    Error,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoGpu => "no gpu",
            Self::YieldLock => "yield lock held",
            Self::GpuFull => "gpu full",
            Self::Error => "error",
        }
    }
}

pub struct Probe {
    path: Option<OsString>,
    yield_lock: Option<PathBuf>,
    interval: Duration,
    idle_interval: Duration,
    /// Set by the writer, the slow checks use `idle_interval` while no work waits
    work: Work,
    quiet: Duration,
    checked: Option<Instant>,
    /// What `nvidia-smi` said at `checked`
    slow: Option<Reason>,
    /// The last signal and when it was seen
    seen: Option<(Instant, Reason)>,
    mode: Mode,
    reason: Option<Reason>,
    used_mb: Option<u64>,
    /// The yield lock could not be opened or locked, which is logged once
    warned: bool,
    /// `[gpu] vram_mb`, what brain's models hold on the card at most
    cap_mb: u64,
    /// The embedder's and the reranker's parts of `cap_mb`
    embed_mb: u64,
    rerank_mb: u64,
    /// What brain's models hold now, shared by every probe in the process
    held_mb: Arc<AtomicU64>,
    /// This probe moves the models, so its mode decides `held_mb`
    holder: bool,
    timeout: Duration,
    smi_stuck: Arc<Stuck>,
    /// Seconds a test adds to the clock the quiet window reads
    #[cfg(test)]
    skew: Arc<AtomicU64>,
}

/// A call whose child outlived its timeout. It stays set until the reap thread has waited on the
/// child, and no new child starts meanwhile
#[derive(Default)]
struct Stuck {
    set: AtomicBool,
    /// How many reap threads this call started
    reaps: AtomicUsize,
    /// A test holds this to keep the child unreaped, the way an unkillable one stays
    #[cfg(test)]
    gate: Mutex<()>,
}

/// One per process, so the writer's and the learn budget's probes share one stuck child
fn process_stuck() -> Arc<Stuck> {
    static STUCK: OnceLock<Arc<Stuck>> = OnceLock::new();
    Arc::clone(STUCK.get_or_init(Arc::default))
}

/// One per process, so the distiller's and whisper's probes see what the writer's models hold
fn process_held() -> Arc<AtomicU64> {
    static HELD: OnceLock<Arc<AtomicU64>> = OnceLock::new();
    Arc::clone(HELD.get_or_init(Arc::default))
}

/// What a bounded call of `nvidia-smi` gave
enum Ran {
    Out(String),
    /// A missing binary, a driver error or a non-zero exit, which is no signal
    Failed,
    /// Past `CALL_TIMEOUT`, so the child was killed
    Late,
}

impl Default for Probe {
    fn default() -> Self {
        Self {
            path: None,
            yield_lock: None,
            interval: CHECK_INTERVAL,
            idle_interval: IDLE_INTERVAL,
            work: Work::Waits,
            quiet: QUIET,
            checked: None,
            slow: None,
            seen: None,
            mode: Mode::Free,
            reason: None,
            used_mb: None,
            warned: false,
            cap_mb: 0,
            embed_mb: 0,
            rerank_mb: 0,
            held_mb: Arc::default(),
            holder: false,
            timeout: CALL_TIMEOUT,
            smi_stuck: Arc::default(),
            #[cfg(test)]
            skew: Arc::default(),
        }
    }
}

impl Probe {
    pub fn new(config: &Gpu) -> Self {
        Self {
            yield_lock: config.yield_lock.clone(),
            cap_mb: config.vram_mb,
            embed_mb: config.embed_mb(),
            rerank_mb: config.rerank_mb(),
            held_mb: process_held(),
            smi_stuck: process_stuck(),
            ..Self::default()
        }
    }

    /// The writer's probe holds the models, so it counts what they hold as brain's own
    pub fn hold(&mut self) {
        self.holder = true;
    }

    /// The loaded models' shares of `cap_mb` and the context are brain's own, the rest is not
    pub fn loaded(&mut self, models: OnCuda) {
        if self.holder {
            let mut held = CONTEXT_MB;
            if models.embed {
                held += self.embed_mb;
            }
            if models.rerank {
                held += self.rerank_mb;
            }
            self.held_mb.store(held, Ordering::SeqCst);
        }
    }

    #[cfg(test)]
    pub(crate) fn held_mb(&self) -> u64 {
        self.held_mb.load(Ordering::SeqCst)
    }

    /// No model is on CUDA, so nothing on the card is brain's own
    pub fn unloaded(&mut self) {
        if self.holder {
            self.held_mb.store(0, Ordering::SeqCst);
        }
    }

    /// The mode for what the caller has to do, which sets how often the slow checks run
    pub fn mode_for(&mut self, work: Work) -> Mode {
        self.work = work;
        self.mode()
    }

    /// The mode now. The yield lock is checked on every call, the slow checks once per interval
    pub fn mode(&mut self) -> Mode {
        let now = self.now();
        let interval = match self.work {
            Work::Waits => self.interval,
            Work::Idle => self.idle_interval,
        };
        if self.checked.is_none_or(|at| at.elapsed() >= interval) {
            self.slow = self.slow_checks();
            self.checked = Some(now);
        }
        let signal = if self.lock_held() {
            Some(Reason::YieldLock)
        } else {
            self.slow
        };
        if let Some(reason) = signal {
            self.seen = Some((now, reason));
        }
        let reason = signal.or_else(|| {
            self.seen
                .filter(|(at, _)| now.duration_since(*at) < self.quiet)
                .map(|(_, reason)| reason)
        });
        let mode = if reason.is_some() {
            Mode::Training
        } else {
            Mode::Free
        };
        if mode != self.mode || reason != self.reason {
            match reason {
                None => eprintln!("gpu: free"),
                Some(reason) => eprintln!("gpu: {}, staying on the cpu", reason.as_str()),
            }
        }
        self.mode = mode;
        self.reason = reason;
        mode
    }

    #[cfg(test)]
    fn now(&self) -> Instant {
        Instant::now() + Duration::from_secs(self.skew.load(Ordering::SeqCst))
    }

    #[cfg(not(test))]
    #[expect(clippy::unused_self, reason = "the test build reads a skew from self")]
    fn now(&self) -> Instant {
        Instant::now()
    }

    /// Why the last `mode` was training
    pub fn reason(&self) -> Option<Reason> {
        self.reason
    }

    /// GPU memory in use on the card at the last `nvidia-smi` check, by every process
    pub fn used_mb(&self) -> Option<u64> {
        self.used_mb
    }

    /// A fresh `nvidia-smi` read of the memory in use on the card
    pub fn read_used_mb(&mut self) -> Option<u64> {
        self.gpu_is_full();
        self.used_mb
    }

    /// Search leaves hits in RRF order while a training job holds the GPU
    pub fn skip_rerank(&mut self) -> bool {
        self.mode() == Mode::Training
    }

    /// One fresh check of every signal, with no cache and no quiet window
    pub fn detect(&mut self) -> Mode {
        if self.lock_held() || self.slow_checks().is_some() {
            Mode::Training
        } else {
            Mode::Free
        }
    }

    #[cfg(test)]
    fn with_path(path: impl Into<OsString>, interval: Duration) -> Self {
        Self {
            path: Some(path.into()),
            interval,
            quiet: Duration::ZERO,
            // A fake's shell script can take seconds to start on a busy test machine
            timeout: BLOCKED,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_cap(mut self, cap_mb: u64) -> Self {
        let shares = Gpu {
            vram_mb: cap_mb,
            ..Default::default()
        };
        self.cap_mb = cap_mb;
        self.embed_mb = shares.embed_mb();
        self.rerank_mb = shares.rerank_mb();
        self
    }

    #[cfg(test)]
    pub(crate) fn with_yield_lock(mut self, lock: &Path, quiet: Duration) -> Self {
        self.yield_lock = Some(lock.to_path_buf());
        self.quiet = quiet;
        self
    }

    /// A handle that moves the quiet window's clock forward, so a test never waits for it
    #[cfg(test)]
    pub(crate) fn clock(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.skew)
    }

    fn slow_checks(&mut self) -> Option<Reason> {
        self.gpu_is_full().then_some(Reason::GpuFull)
    }

    pub(crate) fn yield_lock(&self) -> Option<&Path> {
        self.yield_lock.as_deref()
    }

    fn lock_held(&mut self) -> bool {
        let Some(path) = self.yield_lock.clone() else {
            return false;
        };
        match yield_lock_held(&path) {
            Ok(held) => held,
            Err(err) => {
                if !self.warned {
                    eprintln!(
                        "gpu: yield lock {}: {err}, using the other checks",
                        path.display()
                    );
                    self.warned = true;
                }
                false
            }
        }
    }

    /// Free memory plus what brain's own models hold, against what they need plus a margin
    fn gpu_is_full(&mut self) -> bool {
        let out = match self.run(
            "nvidia-smi",
            &[
                "--query-gpu=memory.free,memory.used",
                "--format=csv,noheader,nounits",
            ],
        ) {
            Ran::Out(out) => out,
            Ran::Failed => {
                self.used_mb = None;
                return false;
            }
            // A hung driver is a card brain cannot trust, so it stays on the CPU
            Ran::Late => {
                eprintln!(
                    "gpu: nvidia-smi gave no answer in {}s",
                    self.timeout.as_secs()
                );
                self.used_mb = None;
                return true;
            }
        };
        let held = i64::try_from(self.held_mb.load(Ordering::SeqCst)).unwrap_or(i64::MAX);
        let need = i64::try_from(self.cap_mb)
            .unwrap_or(i64::MAX)
            .saturating_add(FREE_MARGIN_MB);
        let mut full = false;
        let mut used = None;
        for line in out.lines() {
            let mut fields = line.split(',').map(str::trim);
            if let Some(free) = fields.next().and_then(|free| free.parse::<i64>().ok()) {
                full |= free.saturating_add(held) < need;
            }
            if let Some(mb) = fields.next().and_then(|mb| mb.parse::<u64>().ok()) {
                used = Some(used.unwrap_or(0) + mb);
            }
        }
        self.used_mb = used;
        full
    }

    fn run(&self, program: &str, args: &[&str]) -> Ran {
        // Command looks up PATH on the parent, so a test bin has to be an absolute path
        let mut command = if let Some(dir) = &self.path {
            Command::new(Path::new(dir).join(program))
        } else {
            Command::new(program)
        };
        // A file, since a child spawned on another thread can inherit a pipe and hold off its EOF
        let Ok(mut stdout) = tempfile::tempfile() else {
            return Ran::Failed;
        };
        let Ok(sink) = stdout.try_clone() else {
            return Ran::Failed;
        };
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(sink)
            .stderr(Stdio::null());
        let stuck = &self.smi_stuck;
        if stuck.set.load(Ordering::SeqCst) {
            return Ran::Late;
        }
        let Ok(mut child) = command.spawn() else {
            return Ran::Failed;
        };
        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() >= deadline => {
                    stuck.set.store(true, Ordering::SeqCst);
                    stuck.reaps.fetch_add(1, Ordering::SeqCst);
                    let stuck = Arc::clone(stuck);
                    thread::spawn(move || reap(child, &stuck));
                    return Ran::Late;
                }
                Ok(None) => thread::sleep(Duration::from_millis(5)),
                Err(_) => return Ran::Failed,
            }
        };
        let mut out = String::new();
        if !status.success()
            || stdout.seek(SeekFrom::Start(0)).is_err()
            || stdout.read_to_string(&mut out).is_err()
        {
            return Ran::Failed;
        }

        Ran::Out(out)
    }
}

/// A child stuck in the driver can outlive SIGKILL, so the reap runs off the writer
/// A shared lock on a read-only open fails only while a job holds the exclusive `flock`
pub(crate) fn yield_lock_held(path: &Path) -> io::Result<bool> {
    let file = File::open(path)?;
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

fn reap(mut child: Child, stuck: &Stuck) {
    #[cfg(test)]
    drop(stuck.gate.lock());
    let _ = child.kill();
    let _ = child.wait();
    stuck.set.store(false, Ordering::SeqCst);
}

#[cfg(test)]
pub(crate) mod fake {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use super::Probe;

    /// A `bin` with an `nvidia-smi` that reports `free_mb`
    pub(crate) struct Fake {
        pub(crate) bin: PathBuf,
    }

    impl Fake {
        pub(crate) fn new(root: &Path, free_mb: i64) -> Self {
            let bin = root.join("bin");
            fs::create_dir_all(&bin).unwrap();
            write_bin(&bin, "nvidia-smi", &format!("echo '{free_mb}, 640'"));
            Self { bin }
        }

        /// An `nvidia-smi` that reports `free_mb` from now on
        pub(crate) fn free(&self, free_mb: i64) {
            write_bin(&self.bin, "nvidia-smi", &format!("echo '{free_mb}, 640'"));
        }

        /// An `nvidia-smi` that reports `free_mb` and appends a line to `calls` on each run
        pub(crate) fn counted(&self, free_mb: i64, calls: &Path) {
            write_bin(
                &self.bin,
                "nvidia-smi",
                &format!("echo >> '{}'\necho '{free_mb}, 640'", calls.display()),
            );
        }

        /// An `nvidia-smi` stuck in the driver, the way an Xid fault leaves it
        pub(crate) fn hang(&self) {
            write_bin(&self.bin, "nvidia-smi", "exec sleep 60");
        }

        /// A stuck `nvidia-smi` that appends its pid to `pids` when it starts
        pub(crate) fn hang_logged(&self, pids: &Path) {
            write_bin(
                &self.bin,
                "nvidia-smi",
                &format!("echo $$ >> '{}'\nexec sleep 60", pids.display()),
            );
        }

        pub(crate) fn probe(&self, interval: Duration) -> Probe {
            Probe::with_path(&self.bin, interval)
        }
    }

    fn write_bin(bin: &Path, name: &str, body: &str) {
        let path = bin.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, thread};

    use super::fake::Fake;
    use super::*;
    use crate::testing::{BLOCKED, NO_WAIT};

    #[test]
    fn a_full_gpu_is_training_and_the_answer_is_cached() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::new(dir.path(), FREE_MARGIN_MB - 1);
        assert_eq!(fake.probe(Duration::ZERO).mode(), Mode::Training);

        let mut probe = fake.probe(Duration::from_secs(600));
        assert_eq!(probe.mode(), Mode::Training);
        assert_eq!(probe.reason(), Some(Reason::GpuFull));
        assert_eq!(probe.used_mb(), Some(640));
        Fake::new(dir.path(), 5412);
        assert_eq!(probe.mode(), Mode::Training);
        assert_eq!(probe.detect(), Mode::Free);
    }

    #[test]
    fn a_hung_nvidia_smi_is_a_full_gpu_within_its_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::new(dir.path(), 5412);
        fake.hang();
        let mut probe = fake.probe(Duration::ZERO).with_timeout(CALL_TIMEOUT);
        let started = Instant::now();
        assert_eq!(probe.mode(), Mode::Training);
        assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
        assert_eq!(probe.reason(), Some(Reason::GpuFull));
        assert_eq!(probe.used_mb(), None);
    }

    #[test]
    fn a_stuck_nvidia_smi_starts_one_child_and_one_reap_thread() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::new(dir.path(), 5412);
        let pids = dir.path().join("pids");
        fake.hang_logged(&pids);
        let mut probe = fake
            .probe(Duration::ZERO)
            .with_timeout(Duration::from_millis(100));
        let gate = Arc::clone(&probe.smi_stuck);
        // The guard drops on a panic too, so the reap thread never waits forever
        let held = gate.gate.lock().unwrap();
        for _ in 0..20 {
            assert_eq!(probe.detect(), Mode::Training);
        }
        assert_eq!(gate.reaps.load(Ordering::SeqCst), 1);
        let deadline = Instant::now() + BLOCKED;
        while fs::read_to_string(&pids)
            .unwrap_or_default()
            .lines()
            .count()
            < 1
        {
            assert!(Instant::now() < deadline, "the child never started");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fs::read_to_string(&pids).unwrap().lines().count(), 1);
        drop(held);
        while gate.set.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "the stuck flag never cleared");
            thread::sleep(Duration::from_millis(10));
        }
        // Once the child is reaped, the probe runs the command again
        fake.free(5412);
        assert_eq!(probe.detect(), Mode::Free);
    }

    #[test]
    fn brains_own_models_do_not_fill_the_gpu() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::new(dir.path(), 1000);
        let mut probe = fake.probe(Duration::ZERO).with_cap(2304);
        probe.hold();
        // Unloaded, the models need their cap and the margin
        assert_eq!(probe.mode(), Mode::Training);
        fake.free(3000);
        assert_eq!(probe.mode(), Mode::Free);
        // Free mode alone holds nothing, so 600 MB free is no room for a load
        fake.free(600);
        assert_eq!(probe.mode(), Mode::Training);
        // Loaded, the arena and the context are brain's own
        probe.loaded(OnCuda {
            embed: true,
            rerank: true,
        });
        assert_eq!(probe.held_mb(), 2304 + CONTEXT_MB);
        fake.free(1000);
        assert_eq!(probe.mode(), Mode::Free);
        fake.free(FREE_MARGIN_MB - 1 - 512);
        assert_eq!(probe.mode(), Mode::Training);
        assert_eq!(probe.reason(), Some(Reason::GpuFull));
        // A probe that moves no models counts nothing as brain's own
        let mut observer = fake.probe(Duration::ZERO).with_cap(2304);
        fake.free(1000);
        assert_eq!(observer.mode(), Mode::Training);
    }

    #[test]
    fn an_idle_probe_runs_the_slow_checks_once_per_idle_interval() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::new(dir.path(), 5412);
        let calls = dir.path().join("calls");
        fake.counted(5412, &calls);
        let count = || {
            fs::read_to_string(&calls)
                .unwrap_or_default()
                .lines()
                .count()
        };
        let mut probe = fake.probe(Duration::ZERO);
        for _ in 0..5 {
            assert_eq!(probe.mode_for(Work::Idle), Mode::Free);
        }
        assert_eq!(count(), 1);
        assert_eq!(probe.mode_for(Work::Waits), Mode::Free);
        assert_eq!(count(), 2);
    }

    #[test]
    fn a_held_yield_lock_is_seen_at_once_and_waits_out_the_quiet_window() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::new(dir.path(), 5412);
        let lock = dir.path().join("ml.lock");
        fs::write(&lock, "").unwrap();
        let quiet = Duration::from_hours(1);
        // A long interval shows the lock skips the cache the slow checks use
        let mut probe = fake
            .probe(Duration::from_secs(600))
            .with_yield_lock(&lock, quiet);
        let clock = probe.clock();
        assert_eq!(probe.mode(), Mode::Free);

        let job = File::open(&lock).unwrap();
        job.lock().unwrap();
        assert_eq!(probe.mode(), Mode::Training);
        assert_eq!(probe.reason(), Some(Reason::YieldLock));

        job.unlock().unwrap();
        assert_eq!(probe.mode(), Mode::Training, "free before the quiet window");
        assert_eq!(probe.reason(), Some(Reason::YieldLock));
        clock.fetch_add(quiet.as_secs() - 1, Ordering::SeqCst);
        assert_eq!(probe.mode(), Mode::Training, "free before the quiet window");
        clock.fetch_add(2, Ordering::SeqCst);
        assert_eq!(probe.mode(), Mode::Free);
        assert_eq!(probe.reason(), None);
    }

    #[test]
    fn a_missing_yield_lock_is_no_signal() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::new(dir.path(), 5412);
        let mut probe = fake
            .probe(Duration::ZERO)
            .with_yield_lock(&dir.path().join("absent.lock"), QUIET);
        assert_eq!(probe.mode(), Mode::Free);
        assert_eq!(probe.mode(), Mode::Free);
    }

    #[test]
    fn no_nvidia_smi_leaves_the_gpu_free() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert_eq!(Probe::with_path(&empty, Duration::ZERO).mode(), Mode::Free);
        assert_eq!(Probe::with_path(&empty, Duration::ZERO).used_mb(), None);
    }
}
