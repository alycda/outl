//! Run a child process to a deadline: the strong form of termination
//! for runtimes that live outside this process.
//!
//! An in-process interpreter without a cancellation point can only be
//! *abandoned* at `ctx.timeout` (see [`crate::sandbox`]); its thread
//! keeps burning a core. A child process can be killed, so a runtime
//! that shells out stops for real. This module owns that, and three
//! things a naive `Command::output()` gets wrong:
//!
//! - **No deadline.** `output()` blocks until the child exits, which for
//!   `while true end` is never — and the caller is the TUI event loop,
//!   the desktop holding the workspace mutex, or `outl mcp serve`.
//! - **Grandchildren.** Killing the child does not kill what it spawned,
//!   and a grandchild that inherited stdout keeps the pipe open, so a
//!   reader waiting for EOF waits as long as the grandchild lives. On
//!   Unix the child leads its own process group and the deadline kills
//!   the whole group. On Windows only the child is killed (a job object
//!   would be the fix); a surviving grandchild there keeps one reader
//!   thread alive, never the caller, because the caller does not join
//!   readers on the timeout path.
//! - **Unbounded output.** `while true print("x") end` writes as fast as
//!   the pipe drains until the deadline. Each stream is captured up to a
//!   cap and drained-and-discarded past it, so the host-side cost of a
//!   block is bounded even where the child's own heap is not.
//!
//! "Done" means the child exited **and** both pipes reached EOF, all
//! inside the deadline. A child that exits but leaves a background
//! process holding stdout is not done, and is killed with its group at
//! the deadline like any other overrun.

use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::runtime::{ExecError, ExecOutput, ExitStatus, OutputFormat};

/// How often the exit status is polled while no output arrives.
///
/// `Child` offers no blocking wait with a timeout, and `wait()` takes
/// `&mut`, so a waiter thread could not share it with the killer. A
/// subprocess runtime pays process startup on every run (hundreds of
/// milliseconds for Julia), so a few milliseconds of poll latency is
/// noise.
const POLL: Duration = Duration::from_millis(5);

/// Marker appended to a stream that hit the capture cap, so a truncated
/// result never reads as the whole output.
pub(crate) const TRUNCATED: &str = "\n[outl: output truncated]";

/// What the caller hands the child, and the limits it runs under.
pub(crate) struct Limits {
    /// Wall-clock budget, measured from the call to [`run_to_deadline`].
    pub timeout: Duration,
    /// Most bytes kept per stream; the rest is read and dropped.
    pub output_cap: usize,
}

/// Spawn `cmd`, write `stdin` to it (then close it), and collect stdout
/// and stderr until the child exits or `limits.timeout` passes.
///
/// `cmd` must not have its stdio configured; this function owns it.
/// `on_spawn_error` turns a spawn failure into the runtime's own
/// message (a missing interpreter is a user-facing setup problem, not
/// an I/O error).
pub(crate) fn run_to_deadline(
    mut cmd: Command,
    stdin: Vec<u8>,
    limits: &Limits,
    on_spawn_error: impl FnOnce(std::io::Error) -> ExecError,
) -> Result<ExecOutput, ExecError> {
    let start = Instant::now();
    let deadline = start + limits.timeout;

    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Leader of a new group whose id is the child's pid, so the
        // deadline can signal everything the block spawned at once.
        cmd.process_group(0);
    }

    let mut child = cmd.spawn().map_err(on_spawn_error)?;

    // Feed stdin on its own thread: a child that prints before reading
    // would otherwise fill its stdout pipe while we block writing its
    // stdin, and neither side moves. A child that exits without reading
    // closes the pipe, and the write error that follows is expected.
    if let Some(mut pipe) = child.stdin.take() {
        thread::Builder::new()
            .name("outl-exec-stdin".into())
            .spawn(move || {
                let _ = pipe.write_all(&stdin);
            })
            .map_err(|e| ExecError::Sandbox(format!("spawn stdin writer: {e}")))?;
    }

    let (tx, rx) = mpsc::channel::<(Stream, Captured)>();
    for (stream, pipe) in [
        (Stream::Out, child.stdout.take().map(PipeReader::Out)),
        (Stream::Err, child.stderr.take().map(PipeReader::Err)),
    ] {
        let Some(pipe) = pipe else {
            // `Stdio::piped()` above guarantees both; an absent pipe is
            // an empty stream rather than a reason to hang.
            let _ = tx.send((stream, Captured::default()));
            continue;
        };
        let tx = tx.clone();
        let cap = limits.output_cap;
        thread::Builder::new()
            .name(format!("outl-exec-{stream:?}").to_lowercase())
            .spawn(move || {
                let _ = tx.send((stream, drain(pipe, cap)));
            })
            .map_err(|e| ExecError::Sandbox(format!("spawn output reader: {e}")))?;
    }
    drop(tx);

    let mut stdout: Option<Captured> = None;
    let mut stderr: Option<Captured> = None;
    let mut status = None;

    loop {
        if status.is_none() {
            status = child.try_wait()?;
        }
        if status.is_some() && stdout.is_some() && stderr.is_some() {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            kill_tree(&mut child);
            // Reap the child so it does not linger as a zombie. Readers
            // are not joined: on Windows a surviving grandchild can hold
            // a pipe, and that must cost a thread, not the caller.
            let _ = child.wait();
            return Err(ExecError::Timeout(limits.timeout));
        }
        match rx.recv_timeout(POLL.min(deadline - now)) {
            Ok((Stream::Out, c)) => stdout = Some(c),
            Ok((Stream::Err, c)) => stderr = Some(c),
            // Both readers reported; only the exit status is left.
            Err(mpsc::RecvTimeoutError::Disconnected) => thread::sleep(POLL.min(deadline - now)),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }

    let status = status.expect("loop exits only once the status is known");
    Ok(ExecOutput {
        stdout: stdout.unwrap_or_default().into_string(),
        stderr: stderr.unwrap_or_default().into_string(),
        duration: start.elapsed(),
        exit: exit_status(status),
        format: OutputFormat::Text,
    })
}

#[derive(Debug, Clone, Copy)]
enum Stream {
    Out,
    Err,
}

/// The two pipe types differ, and a reader thread takes either.
enum PipeReader {
    Out(std::process::ChildStdout),
    Err(std::process::ChildStderr),
}

impl Read for PipeReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            PipeReader::Out(p) => p.read(buf),
            PipeReader::Err(p) => p.read(buf),
        }
    }
}

#[derive(Default)]
struct Captured {
    bytes: Vec<u8>,
    truncated: bool,
}

impl Captured {
    fn into_string(self) -> String {
        let mut s = String::from_utf8_lossy(&self.bytes).into_owned();
        if self.truncated {
            s.push_str(TRUNCATED);
        }
        s
    }
}

/// Read `pipe` to EOF, keeping at most `cap` bytes.
///
/// Past the cap the reader keeps draining, because a child blocked on a
/// full pipe never exits and would turn an output flood into a timeout.
fn drain(mut pipe: impl Read, cap: usize) -> Captured {
    let mut out = Captured::default();
    let mut buf = [0u8; 8192];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let room = cap.saturating_sub(out.bytes.len());
                if n > room {
                    out.truncated = true;
                }
                out.bytes.extend_from_slice(&buf[..n.min(room)]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    out
}

/// Kill the child and, on Unix, every process in its group.
fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        use rustix::process::{kill_process_group, Pid, Signal};
        // The group id is the child's pid (`process_group(0)` at spawn).
        // The group may already be empty (the child exited and its last
        // descendant with it); `ESRCH` is success here.
        let _ = kill_process_group(Pid::from_child(child), Signal::KILL);
    }
    // Also the direct kill: covers Windows, and a Unix child that left
    // the group with `setpgid` before the deadline.
    let _ = child.kill();
}

fn exit_status(status: std::process::ExitStatus) -> ExitStatus {
    if let Some(code) = status.code() {
        return if code == 0 {
            ExitStatus::Ok
        } else {
            ExitStatus::NonZero(code)
        };
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return ExitStatus::Trap(format!("killed by signal {sig}"));
        }
    }
    ExitStatus::Trap("terminated without an exit code".into())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(script);
        cmd
    }

    fn limits(ms: u64) -> Limits {
        Limits {
            timeout: Duration::from_millis(ms),
            output_cap: 1024,
        }
    }

    fn spawn_err(e: std::io::Error) -> ExecError {
        ExecError::Sandbox(format!("spawn: {e}"))
    }

    #[test]
    fn collects_stdout_stderr_and_exit_code() {
        let out = run_to_deadline(
            sh("echo out; echo err >&2; exit 3"),
            Vec::new(),
            &limits(5_000),
            spawn_err,
        )
        .expect("a finishing child is not an infrastructure error");
        assert_eq!(out.stdout, "out\n");
        assert_eq!(out.stderr, "err\n");
        assert_eq!(out.exit, ExitStatus::NonZero(3));
    }

    #[test]
    fn stdin_reaches_the_child() {
        let out = run_to_deadline(sh("cat"), b"hello".to_vec(), &limits(5_000), spawn_err)
            .expect("cat finishes");
        assert_eq!(out.stdout, "hello");
        assert_eq!(out.exit, ExitStatus::Ok);
    }

    #[test]
    fn a_spinning_child_is_killed_at_the_deadline() {
        let started = Instant::now();
        let err = run_to_deadline(
            sh("while :; do :; done"),
            Vec::new(),
            &limits(200),
            spawn_err,
        )
        .expect_err("a child that never exits must time out");
        assert!(matches!(err, ExecError::Timeout(_)), "got {err:?}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    /// The child exits at once but leaves a grandchild holding stdout.
    /// Without the group kill the reader waits for that grandchild's
    /// EOF, which here is 30 s away — longer than the test's patience.
    #[test]
    fn a_grandchild_holding_the_pipe_is_killed_with_the_group() {
        let marker = std::env::temp_dir().join(format!(
            "outl-exec-grandchild-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        let _ = std::fs::remove_file(&marker);
        let script = format!("(sleep 2; touch '{}') & exit 0", marker.display());
        let started = Instant::now();
        let err = run_to_deadline(sh(&script), Vec::new(), &limits(300), spawn_err)
            .expect_err("a pipe held open past the deadline is an overrun");
        assert!(matches!(err, ExecError::Timeout(_)), "got {err:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
        // Had the grandchild survived, it would create the marker.
        thread::sleep(Duration::from_millis(2_500));
        assert!(
            !marker.exists(),
            "the grandchild outlived the deadline: the process group was not killed"
        );
    }

    #[test]
    fn output_past_the_cap_is_dropped_and_marked() {
        let out = run_to_deadline(
            sh("i=0; while [ $i -lt 500 ]; do echo 0123456789; i=$((i+1)); done"),
            Vec::new(),
            &limits(5_000),
            spawn_err,
        )
        .expect("the child finishes; the cap must not turn it into a timeout");
        assert!(out.stdout.ends_with(TRUNCATED), "{:?}", out.stdout);
        assert_eq!(out.stdout.len(), 1024 + TRUNCATED.len());
        assert_eq!(out.exit, ExitStatus::Ok);
    }

    #[test]
    fn a_signal_is_a_trap() {
        let out = run_to_deadline(sh("kill -9 $$"), Vec::new(), &limits(5_000), spawn_err)
            .expect("a child killed by a signal still finished");
        assert_eq!(out.exit, ExitStatus::Trap("killed by signal 9".into()));
    }

    #[test]
    fn a_missing_program_goes_through_the_callers_error() {
        let err = run_to_deadline(
            Command::new("/nonexistent/outl-exec-test-binary"),
            Vec::new(),
            &limits(1_000),
            |e| ExecError::Sandbox(format!("custom: {}", e.kind())),
        )
        .expect_err("spawning a missing binary fails");
        assert!(err.to_string().contains("custom: "), "{err}");
    }
}
