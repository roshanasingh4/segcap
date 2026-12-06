//! The log on stderr is plain text when stderr is not a terminal: no
//! colour escapes in a file or a pipe, where they would be read as part
//! of the text. segcap-rec, segcap-bench and segcap-server set up their
//! logs the same way.

use std::process::{Command, Stdio};

#[test]
fn the_log_written_to_a_pipe_has_no_colour_escapes() {
    let dir = tempfile::tempdir().unwrap();
    let stop = dir.path().join("stop");
    // Stops at its first look; trace level logs while it starts.
    std::fs::write(&stop, b"").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_segcap-e2e"))
        .args(["upload", "--server", "http://127.0.0.1:9", "--token", "t"])
        .arg("--data-dir")
        .arg(dir.path().join("data"))
        .arg("--stop-file")
        .arg(&stop)
        .env("RUST_LOG", "trace")
        // Colours are left out under NO_COLOR whatever the output; without
        // it, only the check of the output stands between them and the pipe.
        .env_remove("NO_COLOR")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        !log.trim().is_empty(),
        "nothing was logged, so nothing was checked"
    );
    assert!(
        !out.stderr.contains(&0x1b),
        "the log holds escape sequences:\n{log}"
    );
}
