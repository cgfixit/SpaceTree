//! The screenshot tool must not overwrite an occupied output directory.

use std::process::Command;

#[test]
fn capture_outputs_stay_put_until_a_staged_run_finishes() {
    let script = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("scripts/test_capture_outputs.py");
    let status = Command::new("python3")
        .arg(script)
        .status()
        .expect("python3");
    assert!(status.success(), "screenshot capture output tests failed");
}
