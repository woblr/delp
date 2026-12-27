//! Builds C programs against the header and the static library, and runs them.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

fn run(command: &mut Command) -> String {
    let out = command.output().expect("cannot run it");
    assert!(
        out.status.success(),
        "{command:?}: {}\n{}{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// Build the library, as Cargo does not say where it is when it builds it for
/// the tests.  In a directory of its own, because the usual one may be locked.
fn library() -> &'static Path {
    static LIBRARY: OnceLock<PathBuf> = OnceLock::new();
    LIBRARY.get_or_init(|| {
        let target = Path::new(env!("CARGO_TARGET_TMPDIR")).join("library");
        run(Command::new(env!("CARGO"))
            .args(["build", "--locked", "--offline", "--manifest-path"])
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
            .arg("--target-dir")
            .arg(&target)
            .env_remove("CARGO_BUILD_TARGET"));
        target.join("debug/libdelp_c.a")
    })
}

fn build_and_run(source: &str) -> String {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let name = Path::new(source).file_stem().unwrap();
    let program = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    run(Command::new("cc")
        .args([
            "-std=c99",
            "-Wall",
            "-Wextra",
            "-Wpedantic",
            "-Werror",
            "-g",
        ])
        .arg("-fsanitize=address,undefined")
        .arg("-fno-sanitize-recover=all")
        .arg("-I")
        .arg(dir.join("include"))
        .arg(dir.join(source))
        .arg(library())
        .args(["-lm", "-lpthread", "-ldl", "-o"])
        .arg(&program));
    run(&mut Command::new(program))
}

#[test]
fn every_function() {
    assert_eq!(build_and_run("tests/api.c"), "ok\n");
}

#[test]
fn messages_over_a_lossy_link() {
    let out = build_and_run("examples/lossy.c");
    assert!(out.starts_with("1000 messages received"), "{out}");
    println!("{out}");
}

#[test]
fn pacing_does_not_flood_a_slow_link() {
    let out = build_and_run("tests/pacing.c");
    assert!(out.ends_with("ok\n"), "{out}");
    println!("{out}");
}

#[test]
fn several_receivers() {
    let out = build_and_run("tests/receivers.c");
    assert!(out.ends_with("ok\n"), "{out}");
    println!("{out}");
}

#[test]
fn header_is_valid_cpp() {
    let header = Path::new(env!("CARGO_MANIFEST_DIR")).join("include/delp.h");
    run(Command::new("c++")
        .args(["-std=c++11", "-Wall", "-Wextra", "-Werror", "-fsyntax-only"])
        .args(["-x", "c++"])
        .arg(header));
}
