//! Only a launch owns a child. Attach sessions never signal a Bazel process.
use std::io::Read;
use std::net::TcpListener;
use std::process::Child;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use anyhow::bail;
use crossbeam_channel::Sender;

use super::SessionEvent;
use crate::dap::protocol::LaunchArgs;

pub(super) struct Launched {
    child: Option<Child>,
    open_pipes: usize,
    exited_at: Option<Instant>,
}

impl Launched {
    pub(super) fn spawn(
        args: LaunchArgs,
        default_bazel_path: &str,
        epoch: u64,
        events: &Sender<SessionEvent>,
    ) -> Result<(Self, u16)> {
        let mut targets = args.targets;
        if let Some(t) = args.target
            && !t.is_empty()
            && !targets.contains(&t)
        {
            targets.push(t);
        }
        if targets.is_empty() {
            bail!("launch configuration requires at least one target in `targets` or `target`");
        }

        // Bazel 8 and 9 expose a debug port, but no bind-address option.
        if !matches!(args.host.as_str(), "127.0.0.1" | "localhost") {
            bail!(
                "Launch requires host 127.0.0.1 or localhost. Use attach to connect to a remote Bazel debug server."
            );
        }
        let port = match args.port {
            Some(p) if p != 0 => p,
            _ => {
                let listener = TcpListener::bind((args.host.as_str(), 0))?;
                listener.local_addr()?.port()
            }
        };

        let bazel_bin = args.bazel_path.as_deref().unwrap_or(default_bazel_path);
        let mut cmd = Command::new(bazel_bin);
        if let Some(cwd) = &args.cwd
            && !cwd.is_empty()
        {
            cmd.current_dir(cwd);
        }
        cmd.args(&args.startup_args);
        cmd.arg(&args.bazel_command);
        cmd.arg("--experimental_skylark_debug");
        cmd.arg(format!("--experimental_skylark_debug_server_port={port}"));
        if args.reset_analysis {
            cmd.arg("--experimental_skylark_debug_reset_analysis");
        }
        if args.verbose_logging {
            cmd.arg("--experimental_skylark_debug_verbose_logging");
        }
        if args.nobuild {
            cmd.arg("--nobuild");
        }
        cmd.args(&args.bazel_args);
        cmd.args(&targets);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let mut owned = Self {
            child: Some(cmd.spawn()?),
            open_pipes: 0,
            exited_at: None,
        };
        let child = owned.child.as_mut().unwrap();
        if let Some(stdout) = child.stdout.take() {
            forward(stdout, "stdout", epoch, events.clone())?;
            owned.open_pipes += 1;
        }
        if let Some(stderr) = child.stderr.take() {
            forward(stderr, "stderr", epoch, events.clone())?;
            owned.open_pipes += 1;
        }
        Ok((owned, port))
    }

    pub(super) fn pipe_closed(&mut self) {
        self.open_pipes -= 1;
    }

    pub(super) fn poll(&mut self) -> std::io::Result<Option<ExitStatus>> {
        let status = self.child.as_mut().unwrap().try_wait()?;
        if status.is_some() {
            // Each reader enqueues its EOF behind the final output chunk.
            // A descendant can inherit a pipe, so never wait indefinitely.
            let exited = self.exited_at.get_or_insert_with(Instant::now);
            if self.open_pipes != 0 && exited.elapsed() < Duration::from_secs(1) {
                return Ok(None);
            }
            self.child.take();
        }
        Ok(status)
    }

    pub(super) fn detach(mut self) {
        if let Some(mut child) = self.child.take() {
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

impl Drop for Launched {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn forward(
    mut pipe: impl Read + Send + 'static,
    category: &'static str,
    epoch: u64,
    events: Sender<SessionEvent>,
) -> std::io::Result<()> {
    thread::Builder::new()
        .name(format!("pesto-dap-{category}"))
        .spawn(move || {
            let mut buffer = [0; 8192];
            let mut carry = 0;
            loop {
                let size = match pipe.read(&mut buffer[carry..]) {
                    Ok(0) if carry == 0 => break,
                    Ok(n) => n,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                let total = carry + size;
                // Keep up to three bytes of an incomplete code point. At EOF
                // any remaining invalid bytes become a replacement character.
                let end = match std::str::from_utf8(&buffer[..total]) {
                    Err(e) if size > 0 && e.error_len().is_none() => e.valid_up_to(),
                    _ => total,
                };
                carry = total - end;
                if end == 0 {
                    continue;
                }
                let output = String::from_utf8_lossy(&buffer[..end]).into_owned();
                buffer.copy_within(end..total, 0);
                if events
                    .send(SessionEvent::Output(epoch, category, output))
                    .is_err()
                {
                    break;
                }
            }
            let _ = events.send(SessionEvent::PipeClosed(epoch));
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::SessionEvent;
    use super::forward;

    #[test]
    fn output_preserves_utf8_split_across_reads() {
        let data = "stderr ⚠️\n".as_bytes();
        let pipe = data[..8].chain(&data[8..]);
        let (tx, rx) = crossbeam_channel::bounded(8);
        forward(pipe, "stderr", 2, tx).unwrap();
        let mut text = String::new();
        let mut events = rx.into_iter();
        for event in events.by_ref() {
            match event {
                SessionEvent::Output(2, "stderr", chunk) => text.push_str(&chunk),
                SessionEvent::PipeClosed(2) => break,
                _ => panic!(),
            }
        }
        assert!(events.next().is_none());
        assert_eq!(text.as_bytes(), data);
    }
}
