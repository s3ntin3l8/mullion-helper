//! Runs one of Mullion's own programs (its installer, `mullion-host`) with a
//! hard deadline, streaming its stdout line by line.
//!
//! Secrets reach the child **only on stdin**: [`run`] writes `stdin` and then
//! closes the pipe. The caller never puts a secret in the command's argv or
//! environment, and nothing here logs a line the child printed.
//!
//! The deadline does not depend on the child closing its pipes: an installer
//! run through `sh`/PowerShell starts grandchildren that inherit stdout, so
//! killing the direct child alone would leave the pipe open. Output is read on
//! helper threads that report through a channel, the return path never joins
//! them, and on timeout the whole process tree is killed.

use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// The longest a line may be before it is cut (a runaway child can't grow
/// the Helper's memory without bound).
const MAX_LINE: usize = 64 * 1024;
/// How many stderr lines are kept (the last ones) for an error message.
const STDERR_TAIL: usize = 20;

#[derive(Debug, PartialEq, Eq)]
pub struct Finished {
    /// `None` when the child was ended by a signal.
    pub code: Option<i32>,
    /// The last few stderr lines. Child-controlled: scrub before showing.
    pub stderr_tail: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RunError {
    Spawn(String),
    /// The deadline passed; the process tree was killed.
    TimedOut,
}

enum Event {
    Line(String),
    StdoutClosed,
}

/// Spawns `command` (stdin/stdout/stderr are set here), writes `stdin` to it
/// and closes it, and calls `on_line` for each stdout line until the child
/// exits or `deadline` passes.
pub fn run(
    mut command: Command,
    stdin: Option<&[u8]>,
    deadline: Duration,
    on_line: &mut dyn FnMut(&str),
) -> Result<Finished, RunError> {
    let started = Instant::now();
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    own_process_group(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| RunError::Spawn(error.to_string()))?;

    if let Some(bytes) = stdin {
        if let Some(mut pipe) = child.stdin.take() {
            // On its own thread: a child that never reads must not hold the
            // deadline loop. A child that exits before reading closes the
            // pipe; that is its exit status's business, not an error here.
            let bytes = bytes.to_vec();
            thread::spawn(move || {
                let _ = pipe.write_all(&bytes);
                let _ = pipe.flush();
            });
        }
    }

    let (tx, rx) = mpsc::channel();
    if let Some(stdout) = child.stdout.take() {
        let tx = tx.clone();
        thread::spawn(move || {
            read_lines(stdout, |line| {
                let _ = tx.send(Event::Line(line));
            });
            let _ = tx.send(Event::StdoutClosed);
        });
    }
    drop(tx);
    let (err_tx, err_rx) = mpsc::channel();
    if let Some(stderr) = child.stderr.take() {
        thread::spawn(move || {
            let mut tail = std::collections::VecDeque::new();
            read_lines(stderr, |line| {
                if tail.len() == STDERR_TAIL {
                    tail.pop_front();
                }
                tail.push_back(line);
            });
            let _ = err_tx.send(tail.into_iter().collect::<Vec<_>>());
        });
    }

    let mut stdout_open = true;
    let status = loop {
        let left = deadline.saturating_sub(started.elapsed());
        if left.is_zero() {
            kill_tree(&mut child);
            return Err(RunError::TimedOut);
        }
        if stdout_open {
            match rx.recv_timeout(left.min(Duration::from_millis(100))) {
                Ok(Event::Line(line)) => {
                    on_line(&line);
                    continue;
                }
                Ok(Event::StdoutClosed) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    stdout_open = false;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        } else {
            thread::sleep(left.min(Duration::from_millis(50)));
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(error) => {
                kill_tree(&mut child);
                return Err(RunError::Spawn(error.to_string()));
            }
        }
    };
    // The child is gone. Lines it printed just before exiting may still be in
    // the channel; a grandchild still holding the pipe must not hold us, so
    // only wait a moment for the rest.
    let drain_until = Instant::now() + Duration::from_millis(500);
    while stdout_open {
        let left = drain_until.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(Event::Line(line)) => on_line(&line),
            _ => stdout_open = false,
        }
    }
    let stderr_tail = err_rx
        .recv_timeout(Duration::from_millis(200))
        .unwrap_or_default();
    Ok(Finished {
        code: status.code(),
        stderr_tail,
    })
}

fn read_lines(stream: impl Read, mut each: impl FnMut(String)) {
    let mut reader = BufReader::new(stream);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        match reader
            .by_ref()
            .take(MAX_LINE as u64)
            .read_until(b'\n', &mut buffer)
        {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buffer);
                each(line.trim_end_matches(['\r', '\n']).to_owned());
            }
        }
    }
}

#[cfg(unix)]
fn own_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
fn own_process_group(_command: &mut Command) {}

/// Kills the child and everything it started, then reaps the child.
fn kill_tree(child: &mut Child) {
    let pid = child.id();
    #[cfg(unix)]
    {
        // The child leads its own process group (see `own_process_group`).
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let _ = crate::headless_process::command("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn streams_lines_and_reports_the_exit_code() {
        let mut lines = Vec::new();
        let finished = run(
            sh("echo one; echo two; echo oops >&2; exit 3"),
            None,
            Duration::from_secs(10),
            &mut |line| lines.push(line.to_owned()),
        )
        .unwrap();
        assert_eq!(lines, ["one", "two"]);
        assert_eq!(finished.code, Some(3));
        assert_eq!(finished.stderr_tail, ["oops"]);
    }

    #[test]
    fn stdin_is_written_and_closed() {
        let mut lines = Vec::new();
        let finished = run(
            sh("read first; echo \"got $first\"; cat >/dev/null; echo eof"),
            Some(b"secret\n"),
            Duration::from_secs(10),
            &mut |line| lines.push(line.to_owned()),
        )
        .unwrap();
        assert_eq!(lines, ["got secret", "eof"]);
        assert_eq!(finished.code, Some(0));
    }

    #[test]
    fn a_child_that_never_reads_stdin_is_fine() {
        let finished = run(
            sh("exit 0"),
            Some(&[b'x'; 256 * 1024]),
            Duration::from_secs(10),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(finished.code, Some(0));
    }

    fn alive(pid: &str) -> bool {
        Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    #[test]
    fn the_deadline_kills_a_hung_child_and_its_grandchildren() {
        let dir = std::env::temp_dir().join(format!(
            "helper-child-run-{}-{:?}",
            std::process::id(),
            Instant::now()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("grandchild.pid");
        let started = Instant::now();
        let result = run(
            // The grandchild inherits stdout, so waiting for EOF would hang.
            sh(&format!(
                "sleep 600 & echo $! > '{}'; echo started; sleep 600",
                pid_file.display()
            )),
            None,
            Duration::from_millis(500),
            &mut |_| {},
        );
        assert_eq!(result, Err(RunError::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(5));
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        let pid = pid.trim();
        assert!(!pid.is_empty());
        // The kill is synchronous, but give the kernel a moment to reap.
        let gone = (0..50).any(|_| {
            if alive(pid) {
                thread::sleep(Duration::from_millis(20));
                false
            } else {
                true
            }
        });
        assert!(gone, "grandchild {pid} survived the deadline");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_exited_child_with_a_lingering_grandchild_returns_promptly() {
        let started = Instant::now();
        let mut lines = Vec::new();
        let finished = run(
            sh("echo done; (sleep 20 &) ; exit 0"),
            None,
            Duration::from_secs(30),
            &mut |line| lines.push(line.to_owned()),
        )
        .unwrap();
        assert_eq!(finished.code, Some(0));
        assert_eq!(lines, ["done"]);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_child_that_never_drains_stdin_still_meets_the_deadline() {
        let started = Instant::now();
        let result = run(
            sh("sleep 600"),
            Some(&[b'x'; 1024 * 1024]),
            Duration::from_millis(400),
            &mut |_| {},
        );
        assert_eq!(result, Err(RunError::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_missing_program_is_a_spawn_error() {
        assert!(matches!(
            run(
                Command::new("/nonexistent/mullion-host"),
                None,
                Duration::from_secs(1),
                &mut |_| {}
            ),
            Err(RunError::Spawn(_))
        ));
    }
}
