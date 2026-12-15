// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

#![cfg(target_os = "windows")]

use std::path::Path;
use std::process::{Command, Output};

fn run_agentsight(args: &[&str]) -> Output {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir.parent().unwrap_or(manifest_dir);
    Command::new(env!("CARGO_BIN_EXE_agentsight"))
        .args(args)
        .current_dir(repo_root)
        .output()
        .expect("agentsight command should run")
}

#[test]
fn windows_record_rejects_command_launch_without_creating_db() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("launch-rejected.db");
    let output = run_agentsight(&[
        "record",
        "--no-server",
        "--db",
        db.to_str().unwrap(),
        "--",
        "cmd",
        "/C",
        "echo",
        "hi",
    ]);

    assert!(!output.status.success());
    assert!(!db.exists(), "failed launch must not create DB");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("attach-only"), "stderr: {stderr}");
    assert!(stderr.contains("never elevated"), "stderr: {stderr}");
}

#[test]
fn windows_record_rejects_comm_attach_without_creating_db() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("comm-rejected.db");
    let output = run_agentsight(&[
        "record",
        "--no-server",
        "--db",
        db.to_str().unwrap(),
        "-c",
        "notepad",
    ]);

    assert!(!output.status.success());
    assert!(!db.exists(), "failed -c attach must not create DB");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("-c/--comm"), "stderr: {stderr}");
}

#[test]
fn windows_record_rejects_binary_path_without_creating_db() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("binary-path-rejected.db");
    let pid = std::process::id().to_string();
    let output = run_agentsight(&[
        "record",
        "--no-server",
        "--db",
        db.to_str().unwrap(),
        "-p",
        &pid,
        "--binary-path",
        r"C:\bin\node.exe",
    ]);

    assert!(!output.status.success());
    assert!(!db.exists(), "failed --binary-path must not create DB");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--binary-path"), "stderr: {stderr}");
}

#[test]
fn windows_record_requires_pid_and_rejects_zero_pid_without_creating_db() {
    let temp = tempfile::tempdir().unwrap();
    let missing_db = temp.path().join("missing-pid.db");
    let missing_out = run_agentsight(&[
        "record",
        "--no-server",
        "--db",
        missing_db.to_str().unwrap(),
    ]);
    assert!(!missing_out.status.success());
    assert!(!missing_db.exists());
    let missing_stderr = String::from_utf8_lossy(&missing_out.stderr);
    assert!(
        missing_stderr.contains("explicit target PID"),
        "stderr: {missing_stderr}"
    );

    let zero_db = temp.path().join("zero-pid.db");
    let zero_out = run_agentsight(&[
        "record",
        "--no-server",
        "--db",
        zero_db.to_str().unwrap(),
        "-p",
        "0",
    ]);
    assert!(!zero_out.status.success());
    assert!(!zero_db.exists());
    let zero_stderr = String::from_utf8_lossy(&zero_out.stderr);
    assert!(
        zero_stderr.contains("nonzero target PID"),
        "stderr: {zero_stderr}"
    );
}

#[test]
fn windows_record_non_elevated_fails_closed_without_creating_db() {
    if matches!(
        agentsight_capture_core::runners::current_process_token_is_elevated(),
        Ok(true)
    ) {
        eprintln!("skipping non-elevated check because process token is already elevated");
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("non-elevated.db");
    let pid = std::process::id().to_string();
    let output = run_agentsight(&[
        "record",
        "--no-server",
        "--db",
        db.to_str().unwrap(),
        "-p",
        &pid,
    ]);

    assert!(!output.status.success());
    assert!(!db.exists(), "non-elevated failure must not create DB");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("elevated"), "stderr: {stderr}");
}
