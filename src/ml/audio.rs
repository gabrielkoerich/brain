use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use std::{mem, thread};

use anyhow::{Context, Result, bail};

use crate::config::{Audio, Config, Gpu};
use crate::ml::gpu;

/// Extensions whisper.cpp can reach once ffmpeg has decoded them
const EXTENSIONS: [&str; 10] = [
    "aac", "aif", "aiff", "flac", "m4a", "mp3", "oga", "ogg", "opus", "wav",
];

/// whisper.cpp needs 16 kHz mono 16-bit PCM, so every input goes through ffmpeg first
const SAMPLE_RATE: &str = "16000";

/// A transcript segment is one line. Long recordings chunk better as paragraphs, so segments
/// join until the paragraph passes this many characters
const PARAGRAPH_CHARS: usize = 600;

const POLL: Duration = Duration::from_millis(50);

pub(crate) fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            EXTENSIONS
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
}

/// The transcript of `file` as markdown paragraphs. Errors when whisper.cpp is not configured,
/// fails, times out or hears nothing, and the caller then leaves the file in the inbox
pub(crate) fn transcribe(config: &Config, file: &Path) -> Result<String> {
    let audio = &config.audio;
    let Some(model) = audio.model.as_ref() else {
        bail!("[audio].model is not set, so there is no whisper.cpp model to transcribe with");
    };
    if !model.is_file() {
        bail!("[audio].model {} is missing", model.display());
    }

    let work = WorkDir::new(&config.data_dir.join("tmp"))?;
    let wav = to_wav(audio, file, work.path())?;
    let text = whisper(audio, &config.gpu, model, &wav, work.path())?;
    let body = paragraphs(&text);
    if body.is_empty() {
        bail!("whisper heard no speech in {}", file.display());
    }
    // The office extractors end their markdown the same way, and the inbox writes both as they are
    Ok(format!("{body}\n"))
}

fn to_wav(audio: &Audio, file: &Path, work: &Path) -> Result<PathBuf> {
    let wav = work.join("audio.wav");
    let mut command = Command::new(&audio.ffmpeg);
    command.args(["-nostdin", "-loglevel", "error", "-y", "-i"]);
    command.arg(file);
    command.args(["-vn", "-ac", "1", "-ar", SAMPLE_RATE, "-c:a", "pcm_s16le"]);
    command.arg(&wav);
    match run(command, work, "ffmpeg", audio.timeout())? {
        Ran::Ok => Ok(wav),
        // A 16 kHz wav is the one input whisper.cpp reads on its own, so it is worth a try
        Ran::Missing if is_wav(file) => Ok(file.to_path_buf()),
        Ran::Missing => bail!(
            "{} is not on PATH, and whisper.cpp cannot read {} without it",
            audio.ffmpeg,
            file.display()
        ),
    }
}

fn whisper(audio: &Audio, limits: &Gpu, model: &Path, wav: &Path, work: &Path) -> Result<String> {
    let prefix = work.join("transcript");
    let mut command = Command::new(&audio.whisper);
    command.arg("-m");
    command.arg(model);
    command.arg("-f");
    command.arg(wav);
    command.args(["-l", &audio.language, "-otxt"]);
    // whisper.cpp appends `.txt` to this path as it is, so the prefix must carry no extension
    command.arg("-of");
    command.arg(&prefix);
    command.arg("-np");
    if let Some(threads) = audio.threads {
        command.args(["-t", &threads.to_string()]);
    }
    // The ML training jobs own the GPU while one runs, so whisper stays on the CPU then
    if gpu::Probe::new(limits).detect() == gpu::Mode::Training {
        command.arg("-ng");
    }
    match run(command, work, &audio.whisper, audio.timeout())? {
        Ran::Ok => {}
        Ran::Missing => bail!("{} is not on PATH", audio.whisper),
    }

    let txt = prefix.with_extension("txt");
    fs::read_to_string(&txt)
        .with_context(|| format!("{} wrote no {}", audio.whisper, txt.display()))
}

enum Ran {
    Ok,
    Missing,
}

/// Output goes to files, not pipes, because a child that fills a pipe while this loop waits on
/// the clock would deadlock
fn run(mut command: Command, work: &Path, what: &str, timeout: Duration) -> Result<Ran> {
    let err_path = work.join(format!("{}.err", stem_of(what)));
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(
            File::create(&err_path).with_context(|| format!("create {}", err_path.display()))?,
        ));

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Ran::Missing),
        Err(err) => return Err(err).with_context(|| format!("failed to run {what}")),
    };
    let start = Instant::now();
    loop {
        match child
            .try_wait()
            .with_context(|| format!("wait for {what}"))?
        {
            Some(status) if status.success() => return Ok(Ran::Ok),
            Some(status) => bail!("{what} failed ({status}): {}", tail(&err_path)),
            None => {}
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{what} timed out after {}s", timeout.as_secs());
        }
        thread::sleep(POLL);
    }
}

fn tail(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let last: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .rev()
        .take(3)
        .collect();
    last.into_iter().rev().collect::<Vec<_>>().join(" / ")
}

fn stem_of(program: &str) -> String {
    Path::new(program).file_name().map_or_else(
        || "child".into(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn is_wav(file: &Path) -> bool {
    file.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"))
}

fn paragraphs(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut para = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if !para.is_empty() {
            para.push(' ');
        }
        para.push_str(line);
        if para.chars().count() >= PARAGRAPH_CHARS {
            out.push(mem::take(&mut para));
        }
    }
    if !para.is_empty() {
        out.push(para);
    }
    out.join("\n\n")
}

/// A scratch directory on the data volume, since a 16 kHz wav of a long recording is large.
/// It is removed on every path out of `transcribe`, including an error
struct WorkDir(PathBuf);

impl WorkDir {
    fn new(root: &Path) -> Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = root.join(format!("audio-{}-{n}", process::id()));
        if path.exists() {
            fs::remove_dir_all(&path).with_context(|| format!("remove {}", path.display()))?;
        }
        fs::create_dir_all(&path).with_context(|| format!("create {}", path.display()))?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    /// A `bin` with an `ffmpeg` that writes an empty wav and a `whisper-cli` that writes
    /// `transcript`, both recording their arguments in `args`
    pub(crate) struct Fake {
        pub(crate) bin: PathBuf,
        pub(crate) args: PathBuf,
        pub(crate) model: PathBuf,
    }

    impl Fake {
        pub(crate) fn new(root: &Path, transcript: &str) -> Self {
            let bin = root.join("bin");
            let args = root.join("args");
            let model = root.join("ggml-test.bin");
            fs::create_dir_all(&bin).unwrap();
            fs::write(&model, "model").unwrap();
            let log = format!("echo \"$0 $*\" >> '{}'", args.display());
            // ffmpeg writes to its last argument, whisper to <-of>.txt
            write_bin(
                &bin,
                "ffmpeg",
                &format!("{log}\nfor a in \"$@\"; do out=\"$a\"; done\n: > \"$out\""),
            );
            write_bin(
                &bin,
                "whisper-cli",
                &format!(
                    "{log}\nof=\"\"\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = -of ]; then of=\"$2\"; fi\n  shift\ndone\ncat > \"$of.txt\" <<'TRANSCRIPT'\n{transcript}\nTRANSCRIPT"
                ),
            );
            Self { bin, args, model }
        }

        /// A `[audio]` block for `config::parse` that points at these stubs
        pub(crate) fn config(&self, language: &str) -> String {
            format!(
                "[audio]\nwhisper = \"{}/whisper-cli\"\nmodel = \"{}\"\nlanguage = \"{language}\"\nffmpeg = \"{}/ffmpeg\"\n",
                self.bin.display(),
                self.model.display(),
                self.bin.display()
            )
        }

        pub(crate) fn args(&self) -> String {
            fs::read_to_string(&self.args).unwrap_or_default()
        }

        pub(crate) fn write_bin(&self, name: &str, body: &str) {
            write_bin(&self.bin, name, body);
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
    use super::fake::Fake;
    use super::*;
    use crate::config;

    struct Tree {
        _dir: tempfile::TempDir,
        fake: Fake,
        config: Config,
        audio: PathBuf,
    }

    impl Tree {
        fn new(transcript: &str) -> Self {
            Self::with_language(transcript, "pt")
        }

        fn with_language(transcript: &str, language: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let vault = dir.path().join("vault");
            let data = dir.path().join("data");
            fs::create_dir_all(&vault).unwrap();
            fs::create_dir_all(&data).unwrap();
            let fake = Fake::new(dir.path(), transcript);
            let config = config::parse(&format!(
                r#"
vault = "{}"
data_dir = "{}"
sources = []
{}
"#,
                vault.display(),
                data.display(),
                fake.config(language)
            ))
            .unwrap();
            let audio = dir.path().join("gravacao.m4a");
            fs::write(&audio, b"fake audio bytes").unwrap();
            Self {
                _dir: dir,
                fake,
                config,
                audio,
            }
        }
    }

    #[test]
    fn audio_extensions_are_recognised() {
        assert!(is_audio(Path::new("a/b/voice.m4a")));
        assert!(is_audio(Path::new("VOICE.WAV")));
        assert!(is_audio(Path::new("call.opus")));
        assert!(!is_audio(Path::new("note.md")));
        assert!(!is_audio(Path::new("scan.pdf")));
        assert!(!is_audio(Path::new("clip.mp4")));
        assert!(!is_audio(Path::new("noext")));
    }

    #[test]
    fn transcribe_returns_the_whisper_text() {
        let tree =
            Tree::new("Bom dia, isto e uma gravacao de teste.\nA palavra secreta e jabuticaba.");
        let text = transcribe(&tree.config, &tree.audio).unwrap();
        assert_eq!(
            text,
            "Bom dia, isto e uma gravacao de teste. A palavra secreta e jabuticaba.\n"
        );
    }

    #[test]
    fn whisper_gets_the_model_language_and_a_16k_mono_wav() {
        let tree = Tree::new("ola");
        transcribe(&tree.config, &tree.audio).unwrap();
        let args = tree.fake.args();
        let ffmpeg = args.lines().find(|line| line.contains("ffmpeg")).unwrap();
        assert!(ffmpeg.contains("-ar 16000"), "{ffmpeg}");
        assert!(ffmpeg.contains("-ac 1"), "{ffmpeg}");
        assert!(ffmpeg.contains("pcm_s16le"), "{ffmpeg}");
        assert!(ffmpeg.contains("gravacao.m4a"), "{ffmpeg}");

        let whisper = args
            .lines()
            .find(|line| line.contains("whisper-cli"))
            .unwrap();
        assert!(whisper.contains("-l pt"), "{whisper}");
        assert!(whisper.contains("-otxt"), "{whisper}");
        assert!(
            whisper.contains(&format!("-m {}", tree.fake.model.display())),
            "{whisper}"
        );
        assert!(whisper.contains("audio.wav"), "{whisper}");
    }

    #[test]
    fn the_language_comes_from_the_config() {
        let tree = Tree::with_language("hello", "auto");
        transcribe(&tree.config, &tree.audio).unwrap();
        assert!(tree.fake.args().contains("-l auto"));
    }

    #[test]
    fn a_missing_model_is_an_error() {
        let tree = Tree::new("ola");
        fs::remove_file(&tree.fake.model).unwrap();
        let err = format!("{:#}", transcribe(&tree.config, &tree.audio).unwrap_err());
        assert!(err.contains("ggml-test.bin"), "{err}");
        assert!(err.contains("missing"), "{err}");
    }

    #[test]
    fn no_model_in_the_config_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let config = config::parse(&format!(
            "vault = \"{0}\"\ndata_dir = \"{0}\"\nsources = []\n",
            dir.path().display()
        ))
        .unwrap();
        let err = format!("{:#}", transcribe(&config, Path::new("a.m4a")).unwrap_err());
        assert!(err.contains("[audio].model"), "{err}");
    }

    #[test]
    fn a_failing_whisper_reports_its_last_output() {
        let tree = Tree::new("ola");
        tree.fake
            .write_bin("whisper-cli", "echo 'failed to load model' >&2\nexit 1");
        let err = format!("{:#}", transcribe(&tree.config, &tree.audio).unwrap_err());
        assert!(err.contains("failed to load model"), "{err}");
    }

    #[test]
    fn silence_is_an_error_so_the_file_can_be_retried() {
        let tree = Tree::new("");
        let err = format!("{:#}", transcribe(&tree.config, &tree.audio).unwrap_err());
        assert!(err.contains("no speech"), "{err}");
    }

    #[test]
    fn a_slow_whisper_times_out() {
        let tree = Tree::with_language("ola", "pt");
        let config = config::parse(&format!(
            r#"
vault = "{}"
data_dir = "{}"
sources = []
{}timeout_seconds = 1
"#,
            tree.config.vault.display(),
            tree.config.data_dir.display(),
            tree.fake.config("pt")
        ))
        .unwrap();
        tree.fake.write_bin("whisper-cli", "sleep 30");
        let start = Instant::now();
        let err = format!("{:#}", transcribe(&config, &tree.audio).unwrap_err());
        assert!(err.contains("timed out"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(10), "{err}");
    }

    #[test]
    fn the_work_directory_is_gone_afterwards() {
        let tree = Tree::new("ola");
        transcribe(&tree.config, &tree.audio).unwrap();
        let tmp = tree.config.data_dir.join("tmp");
        let left: Vec<_> = fs::read_dir(&tmp)
            .map(|dir| dir.filter_map(Result::ok).collect())
            .unwrap_or_default();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn a_wav_survives_a_missing_ffmpeg() {
        let tree = Tree::new("ola");
        let wav = tree.config.data_dir.join("voice.wav");
        fs::write(&wav, b"RIFF").unwrap();
        fs::remove_file(tree.fake.bin.join("ffmpeg")).unwrap();
        assert_eq!(transcribe(&tree.config, &wav).unwrap(), "ola\n");
        assert!(tree.fake.args().contains("voice.wav"));
    }

    #[test]
    fn another_format_needs_ffmpeg() {
        let tree = Tree::new("ola");
        fs::remove_file(tree.fake.bin.join("ffmpeg")).unwrap();
        let err = format!("{:#}", transcribe(&tree.config, &tree.audio).unwrap_err());
        assert!(err.contains("ffmpeg"), "{err}");
    }

    #[test]
    fn segments_join_into_paragraphs() {
        let line = "frase de teste com algumas palavras.";
        let many = vec![line; 40].join("\n");
        let out = paragraphs(&many);
        assert!(out.contains("\n\n"), "{out}");
        for para in out.split("\n\n") {
            assert!(
                para.chars().count() < PARAGRAPH_CHARS + line.len(),
                "{para}"
            );
            assert!(!para.contains('\n'), "{para}");
        }
        assert_eq!(
            out.replace("\n\n", " ").matches(line).count(),
            40,
            "every segment is kept"
        );
    }

    #[test]
    fn blank_lines_do_not_make_empty_paragraphs() {
        assert_eq!(paragraphs("\n\n  ola \n\n mundo\n\n"), "ola mundo");
        assert_eq!(paragraphs("   \n\n"), "");
    }
}
