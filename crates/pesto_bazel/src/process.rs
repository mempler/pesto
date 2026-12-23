//! Supervise one tool invocation on an admitted I/O worker.
//!
//! The worker owns the child until it has been reaped. Pipe threads run
//! concurrently so a full stdout cannot deadlock a large stdin write. Only
//! the three completion messages can be pending at once.
//!
//! Tools that launch detached services must close inherited stdio. A
//! descendant outside the process group (or Windows process tree) cannot
//! be terminated here and can delay pipe joins if it keeps a descriptor.

use std::io;
use std::io::Read;
use std::io::Write;
use std::process::Child;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

enum Pipe {
    Stdin,
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
}

fn read_limited(reader: impl Read, max_bytes: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "tool output exceeded limit",
        ));
    }
    Ok(bytes)
}

// Keep the leader unreaped until its pipes close. A helper may inherit a
// pipe and outlive its parent. We must still be able to stop the group on
// timeout, without the leader's process ID having been reused.
fn terminate(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(child.id())
        && pid > 1
    {
        unsafe extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        // SAFETY: kill takes only integers. The child started in a new
        // process group with its own PID as group ID. Signal 9 is SIGKILL.
        unsafe {
            kill(-pid, 9);
        }
    }
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        // Avoid resolving taskkill via a workspace-controlled working directory.
        let _ = Command::new(std::path::PathBuf::from(root).join("System32/taskkill.exe"))
            .args(["/F", "/T", "/PID", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Run a tool with bounded stdout and stderr. The timeout covers pipe I/O
/// and child exit. A failure never returns a truncated, usable result.
pub fn run(
    command: &mut Command,
    input: Option<&[u8]>,
    timeout: Duration,
    max_bytes: usize,
    cancelled: impl Fn() -> bool,
) -> io::Result<Output> {
    let start = Instant::now();
    let remaining = || {
        if cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "tool cancelled"));
        }
        timeout
            .checked_sub(start.elapsed())
            .filter(|time| !time.is_zero())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "tool timed out"))
    };
    remaining()?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    thread::scope(|scope| {
        let mut supervise = || {
            let (send, receive) = mpsc::channel();
            let stdout = child.stdout.take().unwrap();
            let stderr = child.stderr.take().unwrap();
            let out = send.clone();
            thread::Builder::new().spawn_scoped(scope, move || {
                let _ = out.send(read_limited(stdout, max_bytes).map(Pipe::Stdout));
            })?;
            let err = send.clone();
            thread::Builder::new().spawn_scoped(scope, move || {
                let _ = err.send(read_limited(stderr, max_bytes).map(Pipe::Stderr));
            })?;
            if let Some(input) = input {
                let mut stdin = child.stdin.take().unwrap();
                thread::Builder::new().spawn_scoped(scope, move || {
                    let _ = send.send(stdin.write_all(input).map(|()| Pipe::Stdin));
                })?;
            }

            let mut open = 2 + usize::from(input.is_some());
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            loop {
                let wait = remaining()?.min(Duration::from_millis(5));
                if open == 0 {
                    if let Some(status) = child.try_wait()? {
                        return Ok(Output {
                            status,
                            stdout,
                            stderr,
                        });
                    }
                    thread::sleep(wait);
                    continue;
                }
                let pipe = match receive.recv_timeout(wait) {
                    Ok(pipe) => pipe?,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(io::Error::other("tool pipe disconnected"));
                    }
                };
                match pipe {
                    Pipe::Stdin => {}
                    Pipe::Stdout(bytes) => stdout = bytes,
                    Pipe::Stderr(bytes) => stderr = bytes,
                }
                open -= 1;
            }
        };
        let result = supervise();
        if result.is_err() {
            // Close all endpoints *before* scope waits for the pipe threads.
            terminate(&mut child);
        }
        result
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn cancelled_or_expired_work_does_not_spawn() {
        let mut missing = Command::new("/nonexistent/pesto-missing-tool");
        let err = run(&mut missing, None, Duration::ZERO, 10, || false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        let err = run(&mut missing, None, Duration::from_secs(5), 10, || true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn concurrent_pipes_and_bounded_output() {
        let timeout = Duration::from_secs(5);
        let input = vec![b'x'; 512 * 1024];
        let output = run(
            &mut shell("dd if=/dev/zero bs=1024 count=512 2>/dev/null; cat >&2"),
            Some(&input),
            timeout,
            input.len(),
            || false,
        )
        .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), input.len());
        assert_eq!(output.stderr, input);

        for script in ["echo 123", "echo 123 >&2"] {
            let err = run(&mut shell(script), None, timeout, 3, || false).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::FileTooLarge);
        }
    }

    #[test]
    fn deadline_covers_child_and_inherited_pipes() {
        for script in [
            "exec sleep 5",
            "sleep 5 & exit 0",
            "exec >/dev/null 2>&1; exec sleep 5",
        ] {
            let start = Instant::now();
            let err = run(
                &mut shell(script),
                None,
                Duration::from_millis(100),
                1024,
                || false,
            )
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            assert!(start.elapsed() < Duration::from_secs(3), "{script}");
        }
    }
}
