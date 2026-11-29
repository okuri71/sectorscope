//! End-to-end read-only check against a small FAT12 image.
//!
//! Skipped when `mkfs.fat` or `fsck.fat` is not installed, so the suite stays
//! green on hosts (and CI images) without dosfstools.

use std::fs::File;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use sectorscope_core::util;

fn scratch_image() -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "sectorscope-check-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create scratch directory");
    dir.join("fat12.img")
}

#[test]
fn read_only_check_runs_fsck_fat_on_a_small_fat_image() {
    let Some(mkfs) = util::which("mkfs.fat") else {
        eprintln!("skipping: mkfs.fat is not installed");
        return;
    };
    if util::which("fsck.fat").is_none() {
        eprintln!("skipping: fsck.fat is not installed");
        return;
    }

    let image = scratch_image();
    File::create(&image)
        .expect("create image")
        .set_len(4 * 1024 * 1024)
        .expect("size image");
    let status = Command::new(&mkfs)
        .args(["-F", "12"])
        .arg(&image)
        .status()
        .expect("run mkfs.fat");
    if !status.success() {
        let _ = std::fs::remove_dir_all(image.parent().unwrap());
        panic!("mkfs.fat failed");
    }

    let output = Command::new(env!("CARGO_BIN_EXE_sectorscope-cli"))
        .arg("check")
        .arg(&image)
        .args(["--run", "--json"])
        .output()
        .expect("run check");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let _ = std::fs::remove_dir_all(image.parent().unwrap());

    assert!(
        output.status.success(),
        "check failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("check JSON");
    let outcome = &value["outcome"];
    assert_eq!(outcome["read_only"], true);
    assert_eq!(outcome["success"], true);
    let command = outcome["command"].as_str().expect("command string");
    assert!(command.contains("fsck.fat"), "command was {command}");
    assert!(command.contains("fat12.img"), "command was {command}");
}
