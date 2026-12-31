//! CLI stdout: a closed reader must not panic.

use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static FIXTURE_SEQ: AtomicU64 = AtomicU64::new(0);

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_spacetree")
}

fn fixture_dir() -> PathBuf {
    let n = FIXTURE_SEQ.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("spacetree-cli-{}-{}", std::process::id(), n));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("nest")).unwrap();
    // Enough rows that the report cannot fit in a closed pipe's leftover buffer
    // after `head` takes the first lines.
    for i in 0..4_000 {
        fs::write(root.join(format!("f{i:04}.txt")), b"x").unwrap();
    }
    fs::write(root.join("nest/inner.txt"), b"y").unwrap();
    root
}

fn assert_quiet_broken_pipe(args: &[&str]) {
    let mut child = Command::new(bin())
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn spacetree");
    // Drop the reader immediately so the first stdout write sees BrokenPipe.
    drop(child.stdout.take());
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut stderr)
        .unwrap();
    let status = child.wait().expect("wait");
    assert!(
        status.success(),
        "closed stdout should exit 0, got {status:?}; stderr={stderr:?}"
    );
    assert!(
        !stderr.contains("Broken pipe") && !stderr.contains("panicked"),
        "closed stdout panicked or reported a broken pipe: {stderr:?}"
    );
}

#[test]
fn scan_exits_quietly_when_stdout_closes() {
    let root = fixture_dir();
    assert_quiet_broken_pipe(&["--scan", root.to_str().unwrap()]);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn volumes_exits_quietly_when_stdout_closes() {
    assert_quiet_broken_pipe(&["--volumes"]);
}

#[test]
fn scan_piped_to_head_exits_quietly() {
    let root = fixture_dir();
    let mut child = Command::new(bin())
        .args(["--scan", root.to_str().unwrap()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn spacetree");
    let mut stdout = child.stdout.take().expect("stdout");
    let mut seen = Vec::new();
    let mut buf = [0u8; 256];
    let mut lines = 0usize;
    while lines < 3 {
        let n = stdout.read(&mut buf).expect("read scan output");
        if n == 0 {
            break;
        }
        seen.extend_from_slice(&buf[..n]);
        lines = seen.iter().filter(|&&b| b == b'\n').count();
    }
    drop(stdout);
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut stderr)
        .unwrap();
    let status = child.wait().expect("wait");
    let _ = fs::remove_dir_all(&root);
    let text = String::from_utf8_lossy(&seen);
    assert!(
        text.contains("volume_total_bytes=") && text.contains("root_size_bytes="),
        "stable headers missing from first lines: {text:?}"
    );
    assert!(
        status.success(),
        "scan | head should exit 0, got {status:?}; stderr={stderr:?}"
    );
    assert!(
        !stderr.contains("Broken pipe") && !stderr.contains("panicked"),
        "scan | head panicked: {stderr:?}"
    );
}
