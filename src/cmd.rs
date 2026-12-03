use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Write as _;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};

/// A command-line argument paired with its redaction status.
///
/// Pairing the value with the variant means a redacted arg cannot be
/// silently separated from its redaction marker by reordering or
/// insertion — the contract travels with the value.
enum Arg {
    Public(OsString),
    Redacted(OsString),
}

impl Arg {
    fn value(&self) -> &OsStr {
        match self {
            Self::Public(v) | Self::Redacted(v) => v,
        }
    }

    /// String form for human-facing output. Redacted args yield the
    /// placeholder, so the redaction policy lives with the type instead
    /// of being re-derived at every formatting site.
    ///
    /// Not `Display` on purpose: a `Display` impl that silently swaps
    /// content is a footgun for any future caller who reaches for `{}`.
    fn display(&self) -> Cow<'_, str> {
        match self {
            Self::Public(v) => v.to_string_lossy(),
            Self::Redacted(_) => Cow::Borrowed("<redacted>"),
        }
    }
}

/// Builder for running external commands with consistent logging,
/// error checking, and optional sudo elevation.
///
/// Replaces the scattered `run_cmd()`, `sudo()`, and inline
/// `Command::new()` patterns with a single fluent API.
pub struct Cmd {
    program: OsString,
    args: Vec<Arg>,
    sudo: bool,
    stdin: ChildStdin,
    env_clear: bool,
    env: Vec<(OsString, OsString)>,
    current_dir: Option<OsString>,
    bounded_launch: crate::process_output::LaunchMode,
}

/// Stdin authority granted to a child process.
///
/// Commands default to [`ChildStdin::Null`]. Callers may opt in when a command
/// consumes a fixed payload; interactive launch sites configure their raw
/// [`Command`] explicitly instead of going through `Cmd`.
enum ChildStdin {
    Null,
    Bytes(Vec<u8>),
}

impl Cmd {
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Self {
            program: program.as_ref().to_owned(),
            args: Vec::new(),
            sudo: false,
            stdin: ChildStdin::Null,
            env_clear: false,
            env: Vec::new(),
            current_dir: None,
            bounded_launch: crate::process_output::LaunchMode::Isolated,
        }
    }

    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(Arg::Public(arg.as_ref().to_owned()));
        self
    }

    /// Add an argument that holds a secret, redacted in [`Cmd::describe`]
    /// (and therefore in debug logs). The bytes still appear on argv —
    /// callers should prefer [`Cmd::stdin_input`] when the tool supports
    /// reading from stdin. Use this only for tools that have no
    /// stdin-friendly path (e.g. macOS `security add-generic-password -w`).
    pub fn redacted_arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(Arg::Redacted(arg.as_ref().to_owned()));
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|s| Arg::Public(s.as_ref().to_owned())));
        self
    }

    /// Run the command under `sudo`.
    pub fn sudo(mut self) -> Self {
        self.sudo = true;
        self
    }

    /// Keep a trusted sudo launcher in coop's foreground terminal group while
    /// it authenticates. Other bounded children retain isolated process groups.
    pub(crate) fn foreground_sudo(mut self) -> Self {
        self.bounded_launch = crate::process_output::LaunchMode::ForegroundSudo;
        self
    }

    /// Start the child with no inherited environment.
    pub fn env_clear(mut self) -> Self {
        self.env_clear = true;
        self
    }

    /// Add one explicit child environment value.
    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.env
            .push((key.as_ref().to_owned(), value.as_ref().to_owned()));
        self
    }

    /// Set the child's working directory explicitly.
    pub fn current_dir(mut self, dir: impl AsRef<OsStr>) -> Self {
        self.current_dir = Some(dir.as_ref().to_owned());
        self
    }

    /// Pipe a fixed payload to the child's stdin instead of keeping the
    /// default closed stdin.
    ///
    /// Use this for any data that must NOT appear on argv — secrets, tokens,
    /// or large payloads. The bytes are written and stdin is closed before
    /// the child exits, so the child sees EOF without further input.
    ///
    /// Compatible with [`Cmd::run`] and [`Cmd::capture`];
    /// [`Cmd::stdin_write_bounded`] takes its data per-call instead.
    pub fn stdin_input(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.stdin = ChildStdin::Bytes(bytes.into());
        self
    }

    /// Build the underlying `Command` for complex use cases that
    /// need custom stdio, spawn, or other `Command` methods.
    pub fn build(&self) -> Command {
        self.build_with_sudo_option(None)
    }

    fn build_with_sudo_option(&self, sudo_option: Option<&str>) -> Command {
        let raw_args = self.args.iter().map(Arg::value);
        let mut cmd = if self.sudo {
            let mut cmd = Command::new("sudo");
            if let Some(option) = sudo_option {
                cmd.arg(option);
            }
            cmd.arg(&self.program);
            cmd.args(raw_args);
            cmd
        } else {
            let mut cmd = Command::new(&self.program);
            if let Some(option) = sudo_option {
                cmd.arg(option);
            }
            cmd.args(raw_args);
            cmd
        };
        if self.env_clear {
            cmd.env_clear();
        }
        cmd.envs(self.env.iter().map(|(key, value)| (key, value)));
        if let Some(dir) = &self.current_dir {
            cmd.current_dir(dir);
        }
        match &self.stdin {
            ChildStdin::Null => {
                cmd.stdin(Stdio::null());
            }
            ChildStdin::Bytes(_) => {
                cmd.stdin(Stdio::piped());
            }
        }
        cmd
    }

    pub(crate) fn bounded_command(&self) -> Result<(Command, crate::process_output::LaunchMode)> {
        use crate::process_output::{LaunchMode, TerminalState};

        match self.bounded_launch {
            LaunchMode::Isolated => Ok((self.build(), LaunchMode::Isolated)),
            LaunchMode::ForegroundSudo => match crate::process_output::terminal_state()? {
                TerminalState::Foreground => Ok((self.build(), LaunchMode::ForegroundSudo)),
                TerminalState::Absent | TerminalState::Background => Ok((
                    self.build_with_sudo_option(Some("-n")),
                    LaunchMode::Isolated,
                )),
            },
        }
    }

    fn describe(&self) -> String {
        let prefix = if self.sudo { "sudo " } else { "" };
        let prog = self.program.to_string_lossy();
        if self.args.is_empty() {
            format!("{prefix}{prog}")
        } else {
            let args: Vec<Cow<'_, str>> = self.args.iter().map(Arg::display).collect();
            format!("{prefix}{prog} {}", args.join(" "))
        }
    }

    /// Run the command and check for a successful exit status.
    pub fn run(&self) -> Result<()> {
        let desc = self.describe();
        tracing::debug!("Running: {desc}");
        let status = match &self.stdin {
            ChildStdin::Null => self
                .build()
                .status()
                .with_context(|| format!("Failed to execute {desc}"))?,
            ChildStdin::Bytes(bytes) => {
                let mut child = self
                    .build()
                    .spawn()
                    .with_context(|| format!("Failed to start {desc}"))?;
                write_stdin_and_close(&mut child, bytes, &desc)?;
                child
                    .wait()
                    .with_context(|| format!("Failed to wait for {desc}"))?
            }
        };
        if !status.success() {
            bail!("{desc} exited with {status}");
        }
        Ok(())
    }

    /// Run a host command with a deadline and signal cancellation, retaining
    /// progress on the inherited streams. Authentication policy can still
    /// cause a launcher such as sudo to use its controlling terminal.
    pub(crate) fn run_bounded(&self, deadline: Duration) -> Result<()> {
        let desc = self.describe();
        tracing::debug!("Running: {desc}");
        let (mut command, mode) = self.bounded_command()?;
        let status =
            crate::process_output::run_status_bounded_with_mode(&mut command, deadline, None, mode)
                .with_context(|| format!("Failed to run {desc}"))?;
        if !status.success() {
            bail!("{desc} exited with {status}");
        }
        Ok(())
    }

    /// Run with a pre-opened input descriptor, preserving its object identity
    /// across a privilege boundary.
    pub(crate) fn run_bounded_with_file(&self, file: File, deadline: Duration) -> Result<()> {
        let desc = self.describe();
        tracing::debug!("Running (file stdin): {desc}");
        let (mut command, mode) = self.bounded_command()?;
        let status = crate::process_output::run_status_bounded_with_file_and_mode(
            &mut command,
            deadline,
            file,
            mode,
        )
        .with_context(|| format!("Failed to run {desc}"))?;
        if !status.success() {
            bail!("{desc} exited with {status}");
        }
        Ok(())
    }

    /// Supply a small fixed payload and close stdin before waiting.
    pub(crate) fn stdin_write_bounded(&self, data: &[u8], deadline: Duration) -> Result<()> {
        let desc = self.describe();
        tracing::debug!("Running (stdin pipe): {desc}");
        let (mut command, mode) = self.bounded_command()?;
        let status = crate::process_output::run_status_bounded_with_mode(
            command.stdout(Stdio::null()),
            deadline,
            Some(data),
            mode,
        )
        .with_context(|| format!("Failed to run {desc}"))?;
        if !status.success() {
            bail!("{desc} exited with {status}");
        }
        Ok(())
    }

    /// Run the command and return the full `Output` (stdout, stderr,
    /// exit status). Does not check exit status — the caller decides
    /// how to handle failure.
    pub fn output(&self) -> Result<std::process::Output> {
        let desc = self.describe();
        tracing::debug!("Running (output): {desc}");
        self.build()
            .output()
            .with_context(|| format!("Failed to execute {desc}"))
    }

    /// Run the command and capture stdout as a `String`.
    /// Fails if the command exits non-zero or stdout is not UTF-8.
    pub fn capture(&self) -> Result<String> {
        let desc = self.describe();
        tracing::debug!("Running (capture): {desc}");
        let output = match &self.stdin {
            ChildStdin::Null => self
                .build()
                .stderr(Stdio::null())
                .output()
                .with_context(|| format!("Failed to execute {desc}"))?,
            ChildStdin::Bytes(bytes) => {
                let mut child = self
                    .build()
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .with_context(|| format!("Failed to start {desc}"))?;
                write_stdin_and_close(&mut child, bytes, &desc)?;
                child
                    .wait_with_output()
                    .with_context(|| format!("Failed to wait for {desc}"))?
            }
        };
        if !output.status.success() {
            bail!("{desc} exited with {}", output.status);
        }
        String::from_utf8(output.stdout)
            .with_context(|| format!("{desc} produced non-UTF-8 output"))
    }

    pub(crate) fn capture_bounded(&self, deadline: Duration, max_output: usize) -> Result<String> {
        let desc = self.describe();
        let output = self.capture_bounded_output(crate::process_output::CapturePolicy {
            stdout_max: max_output,
            stderr_max: max_output,
            completion: crate::process_output::CompletionPolicy::Deadline(deadline),
        })?;
        if !output.status.success() {
            bail!("{desc} exited with {}", output.status);
        }
        String::from_utf8(output.stdout)
            .with_context(|| format!("{desc} produced non-UTF-8 output"))
    }

    pub(crate) fn capture_bounded_output(
        &self,
        policy: crate::process_output::CapturePolicy,
    ) -> Result<crate::process_output::BoundedOutput> {
        let desc = self.describe();
        let (mut command, mode) = self.bounded_command()?;
        crate::process_output::run_bounded_with_mode(&mut command, policy, mode)
            .with_context(|| format!("Failed to capture {desc}"))
    }

    /// Run the command with stdout and stderr suppressed.
    /// Returns `true` if the exit status is success.
    ///
    /// `stdin_input` is ignored here — `status_ok` is used for probes
    /// (`command -v gh`, `gh auth status`) that take no input. The child always
    /// receives closed stdin even if this builder was configured otherwise.
    pub fn status_ok(&self) -> bool {
        let desc = self.describe();
        tracing::debug!("Running (status_ok): {desc}");
        self.build()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

/// Returns `true` if `program` is found on the current `PATH`.
///
/// Uses the portable `command -v` shell builtin rather than the `which`
/// binary, which need not be installed on every host.
pub fn command_exists(program: &str) -> bool {
    Cmd::new("sh")
        .arg("-c")
        .arg(format!("command -v {program} >/dev/null 2>&1"))
        .status_ok()
}

/// Write `bytes` to the child's stdin, then close it so the child sees EOF.
///
/// Used by [`Cmd::run`] and [`Cmd::capture`] when [`Cmd::stdin_input`] was
/// configured. Closing the handle is what curl `-H @-` and similar idioms
/// rely on to know the input is complete.
fn write_stdin_and_close(child: &mut std::process::Child, bytes: &[u8], desc: &str) -> Result<()> {
    let mut stdin = child
        .stdin
        .take()
        .with_context(|| format!("stdin pipe missing for {desc}"))?;
    stdin
        .write_all(bytes)
        .with_context(|| format!("Failed to write stdin for {desc}"))?;
    // Dropping `stdin` closes the pipe so the child sees EOF.
    drop(stdin);
    Ok(())
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "test code — panics are assertions")]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::process::Stdio;

    use super::*;

    #[test]
    fn cmd_describe_without_sudo() {
        let cmd = Cmd::new("tar").args(["-xzf", "file.tar.gz"]);
        assert_eq!(cmd.describe(), "tar -xzf file.tar.gz");
    }

    #[test]
    fn cmd_describe_with_sudo() {
        let cmd = Cmd::new("mount").args(["-o", "loop"]).sudo();
        assert_eq!(cmd.describe(), "sudo mount -o loop");
    }

    #[test]
    fn cmd_describe_no_args() {
        let cmd = Cmd::new("ls");
        assert_eq!(cmd.describe(), "ls");
    }

    #[test]
    fn cmd_describe_redacts_only_redacted_arg() {
        let cmd = Cmd::new("op")
            .arg("item")
            .arg("create")
            .redacted_arg("password=hunter2")
            .arg("--title=demo");
        assert_eq!(cmd.describe(), "op item create <redacted> --title=demo");
    }

    #[test]
    fn cmd_describe_redacts_each_redacted_arg() {
        let cmd = Cmd::new("tool")
            .redacted_arg("secret-a")
            .arg("between")
            .redacted_arg("secret-b");
        assert_eq!(cmd.describe(), "tool <redacted> between <redacted>");
    }

    #[test]
    fn cmd_build_passes_redacted_value_to_command() {
        let cmd = Cmd::new("echo")
            .arg("public")
            .redacted_arg("sensitive-payload");
        let out = cmd.capture().expect("echo capture should succeed");
        assert!(
            out.contains("public") && out.contains("sensitive-payload"),
            "echo should receive both args verbatim: {out}",
        );
    }

    #[test]
    fn stdin_input_round_trips_through_capture() {
        // `cat` echoes stdin to stdout — verifies the pipe is wired and closed.
        let out = Cmd::new("cat").stdin_input(b"hello".to_vec()).capture();
        assert_eq!(out.expect("cat capture"), "hello");
    }

    #[test]
    fn stdin_input_run_succeeds_for_consumer_command() {
        // `cat` exits 0 after consuming stdin; closing the pipe must signal EOF
        // so it does not hang.
        Cmd::new("cat")
            .stdin_input(b"data".to_vec())
            .run()
            .expect("cat run");
    }

    /// Subprocess half of [`stdin_policy_is_closed_across_execution_paths`].
    ///
    /// The outer test gives this test process a sentinel pipe as fd 0. The
    /// nested command records either the first line or `EOF`, making the
    /// default-null paths observable without replacing the unit-test runner's
    /// stdin in-process.
    #[test]
    fn stdin_policy_child() {
        let Ok(mode) = std::env::var("COOP_TEST_STDIN_POLICY_CHILD") else {
            return;
        };
        let output = PathBuf::from(
            std::env::var_os("COOP_TEST_STDIN_POLICY_OUTPUT")
                .expect("child output path must be supplied"),
        );
        let script =
            "if IFS= read -r line; then printf '%s' \"$line\"; else printf EOF; fi > \"$1\"";
        let command = Cmd::new("sh").args(["-c", script, "sh"]).arg(&output);
        let status = match mode.as_str() {
            "run-default" => command.run().map(|()| true),
            "status-default" => Ok(command.status_ok()),
            "build-default" => command
                .build()
                .status()
                .map(|status| status.success())
                .map_err(anyhow::Error::from),
            other => unreachable!("unknown child stdin-policy mode: {other}"),
        };
        assert!(status.expect("run stdin-policy child"));

        // Keep the parent's pipe open until it writes, and prove that the
        // nested command did not consume the sentinel from that pipe.
        let mut sentinel = String::new();
        std::io::stdin()
            .read_line(&mut sentinel)
            .expect("read sentinel in child test");
        assert_eq!(sentinel, "sentinel\n");
    }

    #[test]
    fn stdin_policy_is_closed_across_execution_paths() {
        for mode in ["run-default", "status-default", "build-default"] {
            let temp = tempfile::tempdir().expect("tempdir");
            let output = temp.path().join("output");
            let mut child = std::process::Command::new(std::env::current_exe().expect("test exe"))
                .args(["--exact", "cmd::tests::stdin_policy_child", "--nocapture"])
                .env("COOP_TEST_STDIN_POLICY_CHILD", mode)
                .env("COOP_TEST_STDIN_POLICY_OUTPUT", &output)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn child test");
            child
                .stdin
                .take()
                .expect("child stdin")
                .write_all(b"sentinel\n")
                .expect("write sentinel");
            let result = child.wait_with_output().expect("wait for child test");
            assert!(
                result.status.success(),
                "stdin fixture {mode} failed: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert_eq!(
                fs::read_to_string(&output).expect("read child output"),
                "EOF"
            );
        }
    }

    #[test]
    fn command_exists_detects_present_and_absent_programs() {
        assert!(command_exists("sh"), "sh must be on PATH in any POSIX env");
        assert!(
            !command_exists("coop-definitely-not-a-real-binary-xyz"),
            "a nonexistent program must not be reported as present",
        );
    }
}
