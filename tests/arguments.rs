use std::{ffi::OsStr, os::unix::ffi::OsStrExt, process::Command};

#[test]
fn non_unicode_arguments_report_usage_without_panicking() {
    let output = Command::new(env!("CARGO_BIN_EXE_neo"))
        .arg(OsStr::from_bytes(b"\xff"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Usage: neo"));
}
