use std::io::Read;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// Generous for a process that should fail during startup; reaching it means
/// stask got past opening the database.
const EXIT_DEADLINE: Duration = Duration::from_secs(10);

/// Polls instead of blocking on `wait`, so a stask that wrongly starts the
/// TUI fails the test instead of hanging the whole suite.
fn wait_with_deadline(child: &mut Child, deadline: Duration) -> ExitStatus {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if start.elapsed() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("stask did not exit within {deadline:?}; it likely reached the TUI");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn read_pipe(pipe: Option<impl Read>) -> String {
    let mut text = String::new();
    pipe.unwrap().read_to_string(&mut text).unwrap();
    text
}

// Tests that opening a database from a newer stask is reported readably.
// Given: a database file stamped with user_version = 2, which this stask
//        does not know, a fresh config path in a temp directory, and stdin
//        closed so a wrongly started TUI cannot read keys
// When: the stask binary is started against it
// Then: it exits within the deadline with status 1, writes nothing to stdout
//       (no terminal escape sequences, so it never touched the terminal),
//       and stderr is exactly the error chain naming the found version
#[test]
fn newer_schema_error_is_printed_as_error_chain() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("stask.db");
    let config_path = dir.path().join("config.toml");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch("PRAGMA user_version = 2").unwrap();
    drop(conn);

    let mut child = Command::new(env!("CARGO_BIN_EXE_stask"))
        .arg("--config")
        .arg(&config_path)
        .arg("--db")
        .arg(&db_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Reading only after exit is safe because the expected output is a few
    // lines, far below the pipe buffer, so the child cannot block on it.
    let status = wait_with_deadline(&mut child, EXIT_DEADLINE);
    let stdout = read_pipe(child.stdout.take());
    let stderr = read_pipe(child.stderr.take());

    assert_eq!(status.code(), Some(1), "stderr was: {stderr}");
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        concat!(
            "error: sqlite error\n",
            "  caused by: database schema version 2 is newer than this stask supports (max 1)\n",
            "  caused by: Error code 14: unable to open database file\n",
        )
    );
}
