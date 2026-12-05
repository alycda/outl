//! `julia` runtime: a `julia` process on the host, one per run.
//!
//! # Trust: a `julia` fence is as trusted as a shell
//!
//! Every other runtime in this crate is an interpreter embedded in the
//! process, with a host surface we choose. Julia cannot be embedded that
//! way (no Rust or wasm implementation exists, and linking libjulia
//! brings one runtime per process that can never be re-initialised,
//! plus its own signal handlers and GC threads next to Tauri's). So this
//! runtime runs the user's own `julia` binary.
//!
//! That binary has no allowlist to build from. `run`, `open`,
//! `download`, `Libdl` and `ccall` are all reachable, and `ccall` is
//! language syntax rather than a binding, so it cannot be shadowed. The
//! crate's rule for an interpreter without an allowlist is that it
//! ships as a **non-default feature**, the same answer as `lang-lisp`:
//! `lang-julia` is for a build whose operator accepts that a fence
//! arriving over iroh, through `outl import` or from an agent over MCP
//! can do anything their user account can. `julia_reaches_the_host` in
//! `tests/sandbox.rs` pins that this is true, so nobody reads the
//! feature as sandboxed.
//!
//! # Termination: the strong form
//!
//! At `ctx.timeout` the process and everything it spawned are killed
//! (`crate::subprocess`), so unlike `python` / `js` / `lisp` nothing
//! keeps running after the caller is released.
//!
//! # Memory: not bounded
//!
//! `ctx.mem_limit` is ignored. Julia's `--heap-size-hint` is advisory
//! (it makes the GC more eager; it does not refuse an allocation), and
//! `RLIMIT_AS` would have to clear the address space Julia reserves at
//! startup, which is far above the 64 MiB default. What *is* bounded is
//! what a run costs this process: each output stream is captured up to
//! [`OUTPUT_CAP`].
//!
//! # How the source reaches Julia
//!
//! Over stdin, length-prefixed, evaluated by a fixed bootstrap passed
//! with `-e`:
//!
//! ```text
//! <byte length of source>\n<source><ctx.stdin, if any>
//! ```
//!
//! `include_string(Main, src, "block.jl")` evaluates it at top level in
//! `Main`, so an error reads `block.jl:3` rather than a temp path, no
//! source is written to disk, and the stream left after the prefix is
//! the block's own stdin. The one visible difference from running a
//! file: `PROGRAM_FILE` is empty, so the `abspath(PROGRAM_FILE) ==
//! @__FILE__` main-guard idiom is false.
//!
//! # Finding `julia`
//!
//! `PATH` first, then the places installers put it that a desktop app
//! launched from the macOS Dock does not have on its `PATH` (juliaup's
//! `~/.juliaup/bin`, Homebrew). See [`locate`].
//!
//! Gated behind the `lang-julia` feature.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::runtime::{ExecContext, ExecError, ExecOutput, Runtime};
use crate::subprocess::{run_to_deadline, Limits};

/// Most bytes kept from each of stdout and stderr.
///
/// A result block is outline text that syncs to every device; a
/// megabyte of it is already more than anyone reads. Past the cap the
/// output is drained and dropped, and the result says it was truncated.
pub const OUTPUT_CAP: usize = 1024 * 1024;

/// Name of the source in Julia's error messages and stack traces.
pub const SOURCE_NAME: &str = "block.jl";

/// Reads the length-prefixed source from stdin and evaluates it as
/// [`SOURCE_NAME`]. See the module doc for the framing.
const BOOTSTRAP: &str = "let n = parse(Int, readline(stdin)); \
     include_string(Main, String(read(stdin, n)), \"block.jl\"); end";

/// Runs a fence body with the host's `julia`.
#[derive(Debug, Clone, Default)]
pub struct JuliaRuntime {
    /// Explicit binary. `None` resolves with [`locate`] on every run, so
    /// installing Julia while outl is open needs no restart.
    program: Option<PathBuf>,
}

impl JuliaRuntime {
    /// A runtime that always runs `program`, skipping discovery.
    pub fn with_program(program: impl Into<PathBuf>) -> Self {
        Self {
            program: Some(program.into()),
        }
    }
}

impl Runtime for JuliaRuntime {
    fn language(&self) -> &'static str {
        "julia"
    }

    fn execute(&self, source: &str, ctx: &ExecContext<'_>) -> Result<ExecOutput, ExecError> {
        let program = match &self.program {
            Some(p) => p.clone(),
            None => locate().ok_or_else(not_found)?,
        };

        let mut cmd = Command::new(&program);
        cmd.args([
            "--startup-file=no",
            "--history-file=no",
            "--color=no",
            "-e",
            BOOTSTRAP,
        ])
        .current_dir(&ctx.workspace_root);

        let limits = Limits {
            timeout: ctx.timeout,
            output_cap: OUTPUT_CAP,
        };
        run_to_deadline(cmd, frame(source, ctx.stdin.as_deref()), &limits, |e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                not_found()
            } else {
                ExecError::Sandbox(format!("spawn {}: {e}", program.display()))
            }
        })
    }
}

/// `<len>\n<source><stdin>`: what [`BOOTSTRAP`] expects on stdin.
fn frame(source: &str, stdin: Option<&str>) -> Vec<u8> {
    let stdin = stdin.unwrap_or("");
    let mut buf = Vec::with_capacity(source.len() + stdin.len() + 24);
    buf.extend_from_slice(source.len().to_string().as_bytes());
    buf.push(b'\n');
    buf.extend_from_slice(source.as_bytes());
    buf.extend_from_slice(stdin.as_bytes());
    buf
}

fn not_found() -> ExecError {
    ExecError::Sandbox(
        "`julia` not found on PATH or in ~/.juliaup/bin, /opt/homebrew/bin, \
         /usr/local/bin. Install it from https://julialang.org/install \
         (juliaup) and run the block again."
            .into(),
    )
}

/// Where `julia` is, or `None`.
///
/// `PATH` wins, so a user's own choice of Julia is the one that runs.
/// The fallbacks exist because a GUI app launched from the macOS Dock
/// or Finder inherits launchd's `PATH` (`/usr/bin:/bin:/usr/sbin:/sbin`),
/// not the shell's, and none of Julia's installers write there.
pub fn locate() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "julia.exe" } else { "julia" };
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|dir| dir.join(exe));
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let fallbacks = [
        home.map(|h| h.join(".juliaup/bin").join(exe)),
        Some(PathBuf::from("/opt/homebrew/bin").join(exe)),
        Some(PathBuf::from("/usr/local/bin").join(exe)),
    ];
    on_path
        .chain(fallbacks.into_iter().flatten())
        .find(|p| is_executable_file(p))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::ExitStatus;
    use std::time::Duration;

    /// Julia's first run on a cold machine compiles; the default 5 s
    /// deadline is for a block, not for CI's first `julia` start.
    fn ctx() -> ExecContext<'static> {
        ExecContext {
            timeout: Duration::from_secs(60),
            ..ExecContext::default()
        }
    }

    fn run(source: &str) -> ExecOutput {
        JuliaRuntime::default()
            .execute(source, &ctx())
            .unwrap_or_else(|e| {
                panic!(
                    "julia did not run: {e}\n\
                     The `lang-julia` tests need a `julia` binary. Install one \
                     (https://julialang.org/install) or build without the feature."
                )
            })
    }

    #[test]
    fn frame_prefixes_the_byte_length_not_the_char_length() {
        assert_eq!(frame("π", None), b"2\n\xcf\x80".to_vec());
        assert_eq!(frame("x", Some("in")), b"1\nxin".to_vec());
    }

    #[test]
    fn a_missing_binary_says_how_to_install_one() {
        let err = JuliaRuntime::with_program("/nonexistent/julia")
            .execute("1", &ctx())
            .expect_err("no such binary");
        let msg = err.to_string();
        assert!(msg.contains("julialang.org/install"), "{msg}");
    }

    #[test]
    fn println_writes_stdout() {
        let out = run("println(1 + 2)");
        assert_eq!(out.stdout, "3\n");
        assert_eq!(out.exit, ExitStatus::Ok);
    }

    #[test]
    fn multibyte_source_is_framed_correctly() {
        let out = run("s = \"héllo π\"\nprintln(length(s))");
        assert_eq!(out.stdout.trim(), "7");
    }

    #[test]
    fn an_error_names_the_block_not_a_temp_file() {
        let out = run("x = 1\nerror(\"boom\")");
        assert_eq!(out.exit, ExitStatus::NonZero(1));
        assert!(out.stderr.contains("boom"), "{}", out.stderr);
        assert!(out.stderr.contains("block.jl:2"), "{}", out.stderr);
    }

    #[test]
    fn a_parse_error_is_a_failed_run_not_an_infrastructure_error() {
        let out = run("function (");
        assert_eq!(out.exit, ExitStatus::NonZero(1));
        assert!(out.stderr.contains("block.jl"), "{}", out.stderr);
    }

    #[test]
    fn exit_code_is_the_scripts() {
        assert_eq!(run("exit(7)").exit, ExitStatus::NonZero(7));
    }

    #[test]
    fn ctx_stdin_is_the_blocks_stdin() {
        let out = JuliaRuntime::default()
            .execute(
                "println(uppercase(readline()))",
                &ExecContext {
                    stdin: Some("hi\n".into()),
                    ..ctx()
                },
            )
            .expect("julia runs");
        assert_eq!(out.stdout, "HI\n");
    }

    #[test]
    fn runs_in_the_workspace_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("helper.jl"), "helper() = 42\n").expect("write helper");
        let out = JuliaRuntime::default()
            .execute(
                "include(\"helper.jl\"); println(helper())",
                &ExecContext {
                    workspace_root: dir.path().to_path_buf(),
                    ..ctx()
                },
            )
            .expect("julia runs");
        assert_eq!(out.stdout, "42\n", "stderr: {}", out.stderr);
    }

    #[test]
    fn top_level_definitions_live_in_main() {
        let out = run("f(x) = 2x\nprintln(f(21))\nprintln(@__MODULE__)");
        assert_eq!(out.stdout, "42\nMain\n");
    }
}
