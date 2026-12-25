//! Runs the real `delp` binary: `send` and `recv` over loopback UDP.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_delp");

/// Transfer `data`; returns both outputs and the path `recv` was to write.
fn transfer(name: &str, data: &[u8], send_args: &[&str]) -> (Output, Output, PathBuf) {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let input = dir.join(format!("{name}.in"));
    let output = dir.join(format!("{name}.out"));
    std::fs::write(&input, data).unwrap();
    let _ = std::fs::remove_file(&output);

    let mut recv = Command::new(BIN)
        .args(["recv", "--bind", "127.0.0.1:0", "--timeout-secs", "10"])
        .arg("--output")
        .arg(&output)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // "delp recv  listening on 127.0.0.1:PORT → ..."
    let mut stdout = BufReader::new(recv.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let dest = line
        .split_whitespace()
        .find(|w| w.starts_with("127.0.0.1:"))
        .unwrap_or_else(|| panic!("no address in {line:?}"));

    let send = Command::new(BIN)
        .args(["send", "--dest", dest])
        .arg("--file")
        .arg(&input)
        .args(send_args)
        .output()
        .unwrap();
    // Keep the pipe open until recv is done printing.
    std::io::copy(&mut stdout, &mut std::io::sink()).unwrap();
    (send, recv.wait_with_output().unwrap(), output)
}

fn data(len: usize) -> Vec<u8> {
    let mut x = 1u32;
    (0..len)
        .map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 24) as u8
        })
        .collect()
}

fn assert_transfers(name: &str, len: usize, send_args: &[&str]) {
    let data = data(len);
    let (send, recv, output) = transfer(name, &data, send_args);
    assert!(send.status.success(), "{send:?}");
    assert!(recv.status.success(), "{recv:?}");
    assert!(std::fs::read(output).unwrap() == data, "contents differ");
}

#[test]
fn lossy_transfer_vandermonde() {
    let args = ["--fec", "1:1", "--window", "64", "--loss-rate", "0.1"];
    assert_transfers("vandermonde", 300_001, &args);
}

#[test]
fn lossy_transfer_cauchy_per_receiver() {
    let mut args = vec!["--fec", "1:1", "--window", "64", "--loss-rate", "0.1"];
    args.extend(["--strategy", "cauchy", "--altc", "per-receiver"]);
    assert_transfers("per_receiver", 300_001, &args);
}

#[test]
fn lossy_transfer_altc_recent() {
    let mut args = vec!["--fec", "1:1", "--window", "64", "--loss-rate", "0.1"];
    args.extend(["--altc", "recent", "--altc-recent", "8"]);
    assert_transfers("recent", 300_001, &args);
}

#[test]
fn empty_file() {
    assert_transfers("empty", 0, &[]);
}

/// What redundancy does not cover must be repaired after feedback.
#[test]
fn lossy_transfer_without_proactive_redundancy() {
    let args = ["--fec", "0:1", "--window", "16", "--loss-rate", "0.3"];
    assert_transfers("no_fec", 300_000, &args);
}

#[test]
fn heavy_loss_adaptive() {
    assert_transfers("heavy", 200_000, &["--loss-rate", "0.6"]);
}

/// If nothing gets through, both sides must say so, and `recv` must not leave
/// a damaged file behind.
#[test]
fn incomplete_transfer_writes_nothing() {
    let args = ["--loss-rate", "1.0", "--timeout-secs", "1"];
    let (send, recv, output) = transfer("incomplete", &data(200_000), &args);
    assert!(!send.status.success());
    assert!(!recv.status.success());
    assert!(!output.exists());
}

#[test]
fn bad_arguments_are_errors_not_panics() {
    for args in [
        ["--symbol-size", "0"],
        ["--symbol-size", "65535"],
        ["--window", "2041"],
    ] {
        let out = Command::new(BIN)
            .args(["send", "--dest", "127.0.0.1:9", "--file", file!()])
            .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.."))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
    }
}

#[test]
fn lossy_transfer_with_a_wide_window() {
    let args = ["--window", "2040", "--loss-rate", "0.2"];
    assert_transfers("wide", 4_000_000, &args);
}

/// Loss alone must not make the sender slow down until it stops.
#[test]
fn extreme_loss_does_not_stall() {
    let start = std::time::Instant::now();
    assert_transfers(
        "extreme",
        500_000,
        &["--loss-rate", "0.7", "--window", "128"],
    );
    assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
}
