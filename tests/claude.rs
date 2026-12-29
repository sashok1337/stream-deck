use chrono::Utc;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, symlink},
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::tempdir;

fn invoke(dir: &Path, input: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_neo"))
        .arg("claude-status")
        .env("NEO_CACHE_DIR", dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("PRIVATE-IGNORED"));
    out
}

fn run(dir: &Path, value: &Value) {
    let out = invoke(dir, &serde_json::to_vec(value).unwrap());
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty());
}

#[test]
fn helper_writes_only_private_numbers_and_merges_partial_updates() {
    let root = tempdir().unwrap();
    let dir = root.path().join("cache with spaces");
    let path = dir.join("claude.json");
    run(&dir, &json!({"context_window":{"used_percentage":42}}));
    assert!(!dir.exists());
    let mut fixture: Value = serde_json::from_str(include_str!("fixtures/claude.json")).unwrap();
    let now = Utc::now().timestamp();
    fixture["rate_limits"]["five_hour"]["resets_at"] = json!(now + 3600);
    fixture["rate_limits"]["seven_day"]["resets_at"] = json!(now + 86400);
    run(&dir, &fixture);
    assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    let read = || serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap();
    let first = read();
    let observed = first["five_hour"]["observed_ms"].as_i64().unwrap();
    assert!(observed >= now * 1000);
    assert_eq!(
        first,
        json!({
            "five_hour":{"used":16.0,"reset":now+3600,"observed_ms":observed},
            "seven_day":{"used":92.0,"reset":now+86400,"observed_ms":observed}
        })
    );
    run(
        &dir,
        &json!({"rate_limits":{"five_hour":{"used_percentage":100,"resets_at":now+3600}}}),
    );
    let second = read();
    assert_eq!(second["five_hour"]["used"], 100.0);
    assert_eq!(second["seven_day"], first["seven_day"]);
    assert!(
        !invoke(&dir, br#"{"rate_limits":"PRIVATE-IGNORED"}"#)
            .status
            .success()
    );
    assert_eq!(read(), second);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
}

#[test]
fn cache_must_be_a_private_directory() {
    let root = tempdir().unwrap();
    let dir = root.path().join("redirect");
    symlink(root.path(), &dir).unwrap();
    let input = json!({"rate_limits":{"five_hour":{"used_percentage":0,"resets_at":Utc::now().timestamp()+3600}}});
    assert!(
        !invoke(&dir, &serde_json::to_vec(&input).unwrap())
            .status
            .success()
    );
    assert!(!root.path().join("claude.json").exists());
    assert!(
        !invoke(Path::new("relative"), &serde_json::to_vec(&input).unwrap())
            .status
            .success()
    );
}

#[test]
fn helper_does_not_replace_an_unreadable_existing_cache() {
    let root = tempdir().unwrap();
    let dir = root.path().join("cache");
    let input = json!({"rate_limits":{"five_hour":{"used_percentage":2,"resets_at":Utc::now().timestamp()+3600}}});
    run(&dir, &input);
    let path = dir.join("claude.json");
    let original = dir.join("original");
    fs::rename(&path, &original).unwrap();
    symlink(&original, &path).unwrap();
    assert!(
        !invoke(&dir, &serde_json::to_vec(&input).unwrap())
            .status
            .success()
    );
    assert!(path.is_symlink());
}
