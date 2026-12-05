use std::env;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

const INSTALL_SH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/install.sh");

const GLIBC_LDD: &str = "ldd (Ubuntu GLIBC 2.39-0ubuntu8.6) 2.39";
const MUSL_LDD: &str = "musl libc (aarch64)\nVersion 1.2.5";

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, Permissions::from_mode(0o755)).unwrap();
}

fn resolve(os: &str, arch: &str, ldd: Option<&str>) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    executable(
        &bin.join("uname"),
        "#!/bin/sh\ncase \"$1\" in\n-s) printf '%s\\n' \"$STUB_UNAME_S\" ;;\n-m) printf '%s\\n' \"$STUB_UNAME_M\" ;;\n*) exit 1 ;;\nesac\n",
    );
    executable(
        &bin.join("curl"),
        "#!/bin/sh\necho 'brain install test: curl should not run' >&2\nexit 1\n",
    );
    if let Some(text) = ldd {
        executable(&bin.join("ldd"), "#!/bin/sh\ncat \"$0.out\"\n");
        fs::write(bin.join("ldd.out"), text).unwrap();
    }

    let mut paths = vec![bin];
    if let Some(rest) = env::var_os("PATH") {
        paths.extend(env::split_paths(&rest));
    }
    let path = env::join_paths(paths).unwrap();

    Command::new("sh")
        .arg(INSTALL_SH)
        .env("PATH", &path)
        .env("BRAIN_INSTALL_PRINT_TARGET", "1")
        .env("STUB_UNAME_S", os)
        .env("STUB_UNAME_M", arch)
        .output()
        .unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

#[test]
fn darwin_arm64_selects_aarch64_apple_darwin() {
    let out = resolve("Darwin", "arm64", None);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "aarch64-apple-darwin", "{}", stderr(&out));
}

#[test]
fn linux_x86_64_selects_x86_64_unknown_linux_gnu() {
    let out = resolve("Linux", "x86_64", Some(GLIBC_LDD));
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "x86_64-unknown-linux-gnu", "{}", stderr(&out));
}

#[test]
fn linux_aarch64_selects_aarch64_unknown_linux_gnu() {
    let out = resolve("Linux", "aarch64", Some(GLIBC_LDD));
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "aarch64-unknown-linux-gnu",
        "{}",
        stderr(&out)
    );
}

#[test]
fn an_unsupported_pair_stops_with_the_system_and_machine() {
    let out = resolve("Darwin", "x86_64", None);
    assert!(!out.status.success(), "stdout={}", stdout(&out));
    let err = stderr(&out);
    assert!(err.contains("no release binary for Darwin x86_64"), "{err}");
    assert!(err.contains("build from source"), "{err}");
}

#[test]
fn linux_musl_stops_and_names_glibc() {
    let out = resolve("Linux", "aarch64", Some(MUSL_LDD));
    assert!(!out.status.success(), "stdout={}", stdout(&out));
    let err = stderr(&out);
    assert!(err.contains("no musl binary"), "{err}");
    assert!(err.contains("glibc"), "{err}");
}
