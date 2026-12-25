//! Builds C programs against the header and the static library, and runs them.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;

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

/// Cargo puts the library next to the test programs or one directory above.
fn library() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let candidates = exe.ancestors().skip(1).take(2);
    let mut found: Vec<_> = candidates
        .map(|dir| dir.join("libdelp_c.a"))
        .filter(|path| path.exists())
        .collect();
    found.sort_by_key(|path| path.metadata().unwrap().modified().unwrap());
    found.pop().expect("no libdelp_c.a")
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
fn header_is_valid_cpp() {
    let header = Path::new(env!("CARGO_MANIFEST_DIR")).join("include/delp.h");
    run(Command::new("c++")
        .args(["-std=c++11", "-Wall", "-Wextra", "-Werror", "-fsyntax-only"])
        .args(["-x", "c++"])
        .arg(header));
}
