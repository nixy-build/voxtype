//! Nixy never sends BackSpace. The unit tests keep Voxtype's own bookkeeping of
//! erased text covered, so only a test of the library as it ships can show that
//! nothing is erased. One test: it sets PATH for the whole process.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use voxtype::error::OutputError;
use voxtype::output::{StreamingSession, TextOutput};

struct Typed;

#[async_trait::async_trait]
impl TextOutput for Typed {
    async fn output(&self, _text: &str) -> Result<(), OutputError> {
        Ok(())
    }
    async fn is_available(&self) -> bool {
        true
    }
    fn name(&self) -> &'static str {
        "wtype"
    }
    async fn backspace(&self, _count: usize) -> Option<Result<usize, OutputError>> {
        panic!("a driver was asked to erase")
    }
}

/// Every tool that Voxtype can erase with, writing down that it was called.
#[tokio::test]
async fn a_cancelled_session_presses_no_key() {
    // A space, as TMPDIR may have one.
    let dir = tempfile::Builder::new()
        .prefix("nixy erase")
        .tempdir()
        .unwrap();
    let calls = dir.path().join("calls");
    for tool in ["wtype", "dotool", "dotoolc", "ydotool"] {
        let path = dir.path().join(tool);
        let script = format!("#!/bin/sh\necho {tool} \"$@\" >> \"$NIXY_TEST_CALLS\"\n");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{path}", dir.path().display()));
    std::env::set_var("NIXY_TEST_CALLS", &calls);

    // The tools do write down a call, or the check at the end proves nothing.
    let probe = std::process::Command::new("wtype").arg("probe").status();
    assert!(probe.unwrap().success());
    assert_eq!(std::fs::read_to_string(&calls).unwrap(), "wtype probe\n");
    std::fs::remove_file(&calls).unwrap();

    let with_driver: Vec<Box<dyn TextOutput>> = vec![Box::new(Typed)];
    for chain in [with_driver, Vec::new()] {
        let mut session = StreamingSession::new(0);
        let typed: Vec<Box<dyn TextOutput>> = vec![Box::new(Typed)];
        session
            .commit_segment(&typed, "some words", None, None, None)
            .await
            .unwrap();
        assert_eq!(session.typed_chars(), 10);
        assert!(session.rewind(&chain).await.is_err());
    }
    assert!(!calls.exists(), "{:?}", std::fs::read_to_string(&calls));
}
