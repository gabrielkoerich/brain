//! The load check an eval runs before it starts. A search waits 120 ms for its query vector, so on
//! a busy machine some questions rank on keywords alone and two runs do not compare

use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::Gpu;
use crate::eval::codemap::run_for;
use crate::ml::device::Device;
use crate::ml::gpu::{self, CALL_TIMEOUT, CONTEXT_MB};

/// Load per CPU above this is busy, unless `--max-load` says otherwise
pub const MAX_LOAD: f64 = 0.5;
/// GPU utilisation above this percentage is busy. An idle card with a desktop on it reads a few percent
const MAX_GPU_UTIL: u64 = 10;
/// How often `--wait-idle` looks again
pub const POLL: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuLoad {
    /// Percent
    pub util: u64,
    pub used_mb: u64,
    pub total_mb: u64,
}

/// What the machine was doing at one moment
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Load {
    /// The 1, 5 and 15 minute load averages of the host
    pub load: Option<[f64; 3]>,
    /// The host's CPUs, which the load average is spread over
    pub cpus: usize,
    /// The CPUs this process may use, fewer than `cpus` in a limited container
    pub cpus_allowed: usize,
    pub gpu: Option<GpuLoad>,
    /// Why the GPU was not checked
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_skipped: Option<String>,
    /// Whether an ML job holds the yield lock. `None` with no lock file
    pub ml_lock: Option<bool>,
}

pub struct Limits {
    pub max_load: f64,
    /// GPU memory in use above this means another job is on the card
    pub max_gpu_mb: u64,
}

impl Limits {
    /**
     * The memory limit is what one brain may hold on the card: `[gpu] vram_mb` for the embedder and
     * reranker arenas (3072 MB by default) plus the 512 MB CUDA context. More than that in use means
     * something else is on the card. Cost: an idle live brain passes, so stop it for the run
     **/
    pub fn new(max_load: f64, gpu: &Gpu) -> Self {
        Self {
            max_load,
            max_gpu_mb: gpu.vram_mb.saturating_add(CONTEXT_MB),
        }
    }
}

/// Why the machine is busy, empty when it is idle
#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "a CPU count is far below 2^52, so it converts to f64 exactly"
)]
pub fn busy(load: &Load, limits: &Limits) -> Vec<String> {
    let mut why = Vec::new();
    if let Some([one, _, _]) = load.load {
        let per_cpu = one / load.cpus.max(1) as f64;
        if per_cpu > limits.max_load {
            why.push(format!(
                "load {one:.2} on {} CPUs is {per_cpu:.2} per CPU, above {:.2}",
                load.cpus, limits.max_load
            ));
        }
    }
    if let Some(gpu) = load.gpu {
        if gpu.util > MAX_GPU_UTIL {
            why.push(format!(
                "GPU utilisation {}% is above {MAX_GPU_UTIL}%",
                gpu.util
            ));
        }
        if gpu.used_mb > limits.max_gpu_mb {
            why.push(format!(
                "GPU memory in use {} MB is above {} MB",
                gpu.used_mb, limits.max_gpu_mb
            ));
        }
    }
    if load.ml_lock == Some(true) {
        why.push("an ML job holds the yield lock".to_string());
    }
    why
}

fn three(mut numbers: impl Iterator<Item = f64>) -> Option<[f64; 3]> {
    Some([numbers.next()?, numbers.next()?, numbers.next()?])
}

/// `/proc/loadavg`, such as `0.52 0.41 0.37 2/1234 5678`
pub fn parse_proc_loadavg(line: &str) -> Option<[f64; 3]> {
    three(
        line.split_whitespace()
            .take(3)
            .map_while(|n| n.parse().ok()),
    )
}

/// `sysctl -n vm.loadavg` on macOS, such as `{ 2.64 3.38 3.73 }`
pub fn parse_vm_loadavg(line: &str) -> Option<[f64; 3]> {
    parse_proc_loadavg(line.trim().trim_start_matches('{').trim_end_matches('}'))
}

/// One line of `nvidia-smi --query-gpu=utilization.gpu,memory.used,memory.total`, such as `7, 3210, 12288`
pub fn parse_nvidia(line: &str) -> Option<GpuLoad> {
    let mut numbers = line.split(',').map(|n| n.trim().parse::<u64>().ok());
    Some(GpuLoad {
        util: numbers.next()??,
        used_mb: numbers.next()??,
        total_mb: numbers.next()??,
    })
}

fn output(program: &str, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    let ran = run_for(cmd, CALL_TIMEOUT).ok()?;
    ran.status
        .is_some_and(|status| status.success())
        .then_some(ran.stdout)
}

/// The first card's load, or why it could not be read. A missing `nvidia-smi` is a skip, not an error
pub fn gpu_load(program: &OsStr) -> Result<GpuLoad, String> {
    let mut cmd = Command::new(program);
    cmd.args([
        "--query-gpu=utilization.gpu,memory.used,memory.total",
        "--format=csv,noheader,nounits",
    ]);
    let name = program.to_string_lossy();
    let ran = run_for(cmd, CALL_TIMEOUT)
        .map_err(|_| format!("{name} is not on this machine, so the GPU was not checked"))?;
    let Some(status) = ran.status else {
        return Err(format!(
            "{name} gave no answer in {} s, so the GPU was not checked",
            CALL_TIMEOUT.as_secs()
        ));
    };
    if !status.success() {
        return Err(format!("{name} failed, so the GPU was not checked"));
    }
    ran.stdout
        .lines()
        .next()
        .and_then(parse_nvidia)
        .ok_or_else(|| format!("{name} printed no numbers, so the GPU was not checked"))
}

/**
 * Reads the machine's load now. On Linux the load average in `/proc/loadavg` is the host's, also
 * inside a container, so it is divided by the host's CPUs from `/proc/cpuinfo`. The eval's
 * container is limited to 2 CPUs on a larger host, and `available_parallelism` gives that limit:
 * dividing by it would call an idle host with a load of 1.2 busy. The limit is recorded beside it.
 * macOS has no `/proc`, so `sysctl` gives both numbers, each under a timeout
 **/
pub fn read(device: Device, ml_lock: Option<&Path>) -> Load {
    let cpus_allowed = thread::available_parallelism().map_or(1, usize::from);
    let (load, cpus) = match fs::read_to_string("/proc/loadavg") {
        Ok(line) => (
            parse_proc_loadavg(&line),
            fs::read_to_string("/proc/cpuinfo").map_or(0, |text| {
                text.lines()
                    .filter(|line| line.starts_with("processor"))
                    .count()
            }),
        ),
        Err(_) => (
            output("sysctl", &["-n", "vm.loadavg"]).and_then(|line| parse_vm_loadavg(&line)),
            output("sysctl", &["-n", "hw.ncpu"])
                .and_then(|line| line.trim().parse().ok())
                .unwrap_or(0),
        ),
    };
    let (gpu, gpu_skipped) = if device == Device::Cuda {
        match gpu_load(OsStr::new("nvidia-smi")) {
            Ok(gpu) => (Some(gpu), None),
            Err(why) => (None, Some(why)),
        }
    } else {
        (
            None,
            Some("the models run on the CPU, so the GPU was not checked".to_string()),
        )
    };
    Load {
        load,
        cpus: if cpus == 0 { cpus_allowed } else { cpus },
        cpus_allowed,
        gpu,
        gpu_skipped,
        ml_lock: ml_lock
            .filter(|path| path.exists())
            .and_then(|path| gpu::yield_lock_held(path).ok()),
    }
}

/// What an eval does on a busy machine
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// Stop before any work
    Fail,
    /// Look again every `POLL` for this long, then stop
    Wait(Duration),
    /// Run, and mark the run as loaded
    Force,
}

/// What the preflight saw, which the report and the debug log carry
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Seen {
    pub before: Load,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Load>,
    /// The machine was busy and the run was forced, or an ML job took the lock during the run.
    /// A loaded run is not a number to report
    pub loaded: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub why: Vec<String>,
}

impl Seen {
    /**
     * Records the load after the run. The eval's own work fills the CPUs and the card by then, so
     * only the ML lock is judged: a job that took it during the run marks the run as loaded
     **/
    pub fn finish(&mut self, after: Load) {
        if after.ml_lock == Some(true) && !self.loaded {
            self.loaded = true;
            self.why
                .push("an ML job took the yield lock during the run".to_string());
        }
        self.after = Some(after);
    }

    /// One line for the end of a run
    pub fn summary(&self) -> String {
        let after = self
            .after
            .as_ref()
            .map(|after| format!(", after: {}", describe(after)))
            .unwrap_or_default();
        format!(
            "load before: {}{after}, loaded: {}",
            describe(&self.before),
            self.loaded
        )
    }
}

fn describe(load: &Load) -> String {
    let cpu = load.load.map_or_else(
        || "load unknown".to_string(),
        |[one, five, fifteen]| {
            format!("load {one:.2} {five:.2} {fifteen:.2} on {} CPUs", load.cpus)
        },
    );
    let gpu = match (&load.gpu, &load.gpu_skipped) {
        (Some(gpu), _) => format!("GPU {}% {}/{} MB", gpu.util, gpu.used_mb, gpu.total_mb),
        (None, Some(why)) => why.clone(),
        (None, None) => "GPU not checked".to_string(),
    };
    let lock = match load.ml_lock {
        Some(true) => "ML lock held",
        Some(false) => "ML lock free",
        None => "no ML lock file",
    };
    format!("{cpu}, {gpu}, {lock}")
}

/// A warning when a run of a comparison was loaded, `None` when every run was idle
pub fn load_warning(runs: &[(&str, Option<bool>)]) -> Option<String> {
    let loaded: Vec<&str> = runs
        .iter()
        .filter(|(_, loaded)| *loaded == Some(true))
        .map(|(name, _)| *name)
        .collect();
    if loaded.is_empty() {
        return None;
    }
    let differ = runs.iter().any(|(_, loaded)| *loaded == Some(false));
    Some(format!(
        "WARNING: {} ran on a busy machine (loaded: true). {}",
        loaded.join(" and "),
        if differ {
            "The runs differ in load, so their numbers do not compare"
        } else {
            "A loaded run is not a number to report"
        }
    ))
}

/// Reads the load and applies `policy`. `poll` is how long `Policy::Wait` sleeps between reads
pub fn gate(
    limits: &Limits,
    policy: Policy,
    poll: Duration,
    read: &mut dyn FnMut() -> Load,
) -> Result<Seen> {
    let started = Instant::now();
    loop {
        let before = read();
        let why = busy(&before, limits);
        if why.is_empty() {
            return Ok(Seen {
                before,
                ..Seen::default()
            });
        }
        let seen = describe(&before);
        match policy {
            Policy::Force => {
                eprintln!(
                    "preflight: the machine is busy ({}), running anyway as a loaded run",
                    why.join("; ")
                );
                return Ok(Seen {
                    before,
                    after: None,
                    loaded: true,
                    why,
                });
            }
            Policy::Wait(within) if started.elapsed() < within => {
                eprintln!(
                    "preflight: waiting for an idle machine ({})",
                    why.join("; ")
                );
                thread::sleep(poll);
            }
            Policy::Wait(_) | Policy::Fail => bail!(
                "the machine is busy: {}. Saw {seen}. Run it when the machine is idle, wait with --wait-idle <minutes>, or run a loaded run with --force",
                why.join("; ")
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Change = fn(&mut Load);

    fn limits() -> Limits {
        Limits::new(MAX_LOAD, &Gpu::default())
    }

    fn idle() -> Load {
        Load {
            load: Some([1.0, 1.0, 1.0]),
            cpus: 8,
            cpus_allowed: 2,
            gpu: Some(GpuLoad {
                util: 3,
                used_mb: 3584,
                total_mb: 12288,
            }),
            gpu_skipped: None,
            ml_lock: Some(false),
        }
    }

    #[test]
    fn each_sign_of_load_alone_makes_the_machine_busy() {
        assert_eq!(limits().max_gpu_mb, 3584, "the arenas and the CUDA context");
        assert!(
            busy(&idle(), &limits()).is_empty(),
            "{:?}",
            busy(&idle(), &limits())
        );
        let cases: [(&str, Change); 4] = [
            ("per CPU", |load| load.load = Some([4.1, 1.0, 1.0])),
            ("GPU utilisation", |load| {
                load.gpu = Some(GpuLoad {
                    util: 11,
                    used_mb: 100,
                    total_mb: 12288,
                });
            }),
            ("GPU memory", |load| {
                load.gpu = Some(GpuLoad {
                    util: 0,
                    used_mb: 3585,
                    total_mb: 12288,
                });
            }),
            ("yield lock", |load| load.ml_lock = Some(true)),
        ];
        for (word, change) in cases {
            let mut load = idle();
            change(&mut load);
            let why = busy(&load, &limits());
            assert_eq!(why.len(), 1, "{why:?}");
            assert!(why[0].contains(word), "{why:?}");
        }
        // The load is the host's, so the host's 8 CPUs carry it, not the 2 the container may use
        let mut load = idle();
        load.load = Some([3.9, 9.0, 9.0]);
        assert!(
            busy(&load, &limits()).is_empty(),
            "only the 1 minute average counts"
        );
        // A machine that reports nothing is not called busy
        assert_eq!(busy(&Load::default(), &limits()), Vec::<String>::new());
        let strict = Limits {
            max_load: 0.1,
            ..limits()
        };
        assert_eq!(
            busy(&idle(), &strict).len(),
            1,
            "--max-load lowers the bound"
        );
    }

    #[test]
    fn the_load_and_gpu_lines_parse_and_a_bad_line_is_none() {
        assert_eq!(
            parse_proc_loadavg("0.52 0.41 0.37 2/1234 5678\n"),
            Some([0.52, 0.41, 0.37])
        );
        assert_eq!(parse_proc_loadavg("0.52 0.41"), None);
        assert_eq!(
            parse_vm_loadavg("{ 2.64 3.38 3.73 }\n"),
            Some([2.64, 3.38, 3.73])
        );
        assert_eq!(parse_vm_loadavg("{ }"), None);
        assert_eq!(
            parse_nvidia("7, 3210, 12288"),
            Some(GpuLoad {
                util: 7,
                used_mb: 3210,
                total_mb: 12288
            })
        );
        assert_eq!(parse_nvidia("[N/A], 3210, 12288"), None);
        assert_eq!(parse_nvidia("7, 3210"), None);
    }

    #[test]
    fn a_missing_nvidia_smi_is_a_skip_and_the_load_reads_without_it() {
        let skipped = gpu_load(OsStr::new("/no/such/dir/nvidia-smi")).unwrap_err();
        assert!(skipped.contains("GPU was not checked"), "{skipped}");
        let load = read(Device::Cpu, Some(Path::new("/no/such/ml.lock")));
        assert!(load.cpus > 0 && load.cpus_allowed > 0, "{load:?}");
        assert!(
            load.load.is_some(),
            "this machine has a load average: {load:?}"
        );
        assert_eq!(load.gpu, None);
        assert!(load.gpu_skipped.is_some(), "{load:?}");
        assert_eq!(load.ml_lock, None, "no lock file is no lock state");
    }

    #[test]
    fn a_busy_machine_stops_the_run_unless_it_is_forced_or_goes_idle_in_time() {
        let mut busy_load = idle();
        busy_load.ml_lock = Some(true);
        let poll = Duration::from_millis(1);

        let err = gate(&limits(), Policy::Fail, poll, &mut || busy_load.clone()).unwrap_err();
        assert!(err.to_string().contains("yield lock"), "{err}");
        assert!(err.to_string().contains("--force"), "{err}");

        let forced = gate(&limits(), Policy::Force, poll, &mut || busy_load.clone()).unwrap();
        assert!(forced.loaded, "a forced run is marked as loaded");
        assert_eq!(forced.why.len(), 1);

        let quiet = gate(&limits(), Policy::Fail, poll, &mut idle).unwrap();
        assert!(!quiet.loaded && quiet.why.is_empty());

        // Busy for two reads, then idle
        let mut reads = 0;
        let waited = gate(
            &limits(),
            Policy::Wait(Duration::from_secs(30)),
            poll,
            &mut || {
                reads += 1;
                if reads < 3 { busy_load.clone() } else { idle() }
            },
        )
        .unwrap();
        assert_eq!(reads, 3);
        assert!(
            !waited.loaded,
            "a run that waited for an idle machine is not loaded"
        );

        let gave_up = gate(&limits(), Policy::Wait(Duration::ZERO), poll, &mut || {
            busy_load.clone()
        });
        assert!(gave_up.is_err(), "the wait ran out on a busy machine");

        assert_eq!(
            load_warning(&[("this run", Some(false)), ("the base run", None)]),
            None
        );
        let one = load_warning(&[("this run", Some(true))]).unwrap();
        assert!(one.contains("this run ran on a busy machine"), "{one}");
        assert!(one.contains("not a number to report"), "{one}");
        let two = load_warning(&[("this run", Some(false)), ("the base run", Some(true))]).unwrap();
        assert!(
            two.contains("the base run ran") && two.contains("differ in load"),
            "{two}"
        );

        let mut seen = quiet;
        seen.finish(busy_load);
        assert!(
            seen.loaded,
            "an ML job that took the lock during the run marks it"
        );
        assert!(
            seen.summary().contains("loaded: true"),
            "{}",
            seen.summary()
        );
    }
}
