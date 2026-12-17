#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    // The only executable on the child's PATH returns a fixed disk report.
    let ssh = root.path().join("ssh");
    fs::write(
        &ssh,
        r#"#!/bin/sh
read -r _ || :
echo '{"check":"disk","summary":"disk ok"}'
"#,
    )
    .unwrap();
    fs::set_permissions(ssh, fs::Permissions::from_mode(0o700)).unwrap();
    root
}

fn diag(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aish"));
    cmd.env_clear()
        .env("HOME", root)
        .env("XDG_DATA_HOME", root)
        .env("PATH", root)
        .env("AISH_REMOTE_BIN", "aish")
        .args(["remote", "diag"]);
    cmd
}

#[test]
fn save_failure_keeps_the_report_without_claiming_the_task_was_saved() {
    let root = fixture();
    let data = root.path();
    #[cfg(target_os = "macos")]
    let data = data.join("Library/Application Support");
    fs::create_dir_all(data.join("aish")).unwrap();
    fs::write(data.join("aish/diag-tasks"), "not a directory").unwrap();

    for json in [false, true] {
        let mut cmd = diag(root.path());
        cmd.args(["run", "--host", "test.invalid", "--checks", "disk"]);
        if json {
            cmd.arg("--json");
        }
        let output = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(
            stderr.contains("failed to save") && stderr.contains("cannot create"),
            "{stderr}"
        );
        if json {
            let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["hosts"][0]["results"][0]["summary"], "disk ok");
        } else {
            assert!(stdout.contains("disk: disk ok"), "{stdout}");
            assert!(!stdout.contains("saved"), "{stdout}");
        }
    }
}

#[test]
fn saved_task_can_be_read_by_another_process() {
    let root = fixture();
    let output = diag(root.path())
        .args(["run", "--host", "test.invalid", "--checks", "disk"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (_, tip) = stdout
        .split_once("saved; see 'aish remote diag status ")
        .unwrap();
    let (id, _) = tip.split_once('\'').unwrap();
    let status = diag(root.path())
        .args(["status", id, "--json"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    let task: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(task["id"], id);
    assert_eq!(
        task["results"]["test.invalid"]["results"][0]["summary"],
        "disk ok"
    );
}
