//! Runs every script in tests/ui in the real window (`rust-explorer --script`, see src/auto.rs): each one in a fresh
//! process, off the screen. Needs a desktop session (a normal login or the CI runner's).
use std::{fs, path::Path, process::Command};

#[test]
fn ui_scripts() {
    let exe = env!("CARGO_BIN_EXE_rust-explorer");
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("ui");
    let mut scripts: Vec<_> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "test")).collect();
    scripts.sort();
    assert!(!scripts.is_empty(), "no scripts in {}", dir.display());
    let mut failed = vec![];
    for s in &scripts {
        let out = Command::new(exe).arg("--script").arg(s).output().unwrap();
        let name = s.file_name().unwrap().to_string_lossy().into_owned();
        println!("== {name}\n{}", String::from_utf8_lossy(&out.stdout));
        if !out.status.success() { failed.push(name); }
    }
    assert!(failed.is_empty(), "failed: {}", failed.join(", "));
}
