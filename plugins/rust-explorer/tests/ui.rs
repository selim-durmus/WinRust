//! Runs every script in tests/ui in the real window (`rust-explorer --script`, see src/auto.rs): each one in a fresh
//! process, off the screen. Needs a desktop session (a normal login or the CI runner's).
//! A script may start with `# args: ...` lines (more arguments for rust-explorer, split at spaces: pick mode's) and
//! `# expect: ...` lines (text its output must contain: pick mode's answer).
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
        let text = fs::read_to_string(s).unwrap();
        let args: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("# args:")).flat_map(str::split_whitespace).collect();
        let expect: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("# expect:")).map(str::trim).collect();
        let out = Command::new(exe).args(&args).arg("--script").arg(s).output().unwrap();
        let name = s.file_name().unwrap().to_string_lossy().into_owned();
        let stdout = String::from_utf8_lossy(&out.stdout);
        println!("== {name}\n{stdout}");
        let missing: Vec<&&str> = expect.iter().filter(|e| !stdout.contains(**e)).collect();
        if !missing.is_empty() { println!("   missing from the output: {missing:?}"); }
        if !out.status.success() { println!("   exit code {:?}", out.status.code()); }
        if !out.status.success() || !missing.is_empty() { failed.push(name); }
    }
    assert!(failed.is_empty(), "failed: {}", failed.join(", "));
}
