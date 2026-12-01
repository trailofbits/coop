//! Bounded output capture for host subprocesses.

use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::process::CommandExt as _;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use thiserror::Error;

#[derive(Clone, Copy, Debug)]
pub(crate) struct CapturePolicy {
    pub(crate) stdout_max: usize,
    pub(crate) stderr_max: usize,
    pub(crate) completion: CompletionPolicy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CompletionPolicy {
    Deadline(Duration),
    UntilExit,
}

#[derive(Debug)]
pub(crate) struct BoundedOutput {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

#[derive(Debug, Error)]
pub(crate) enum CaptureError {
    #[error("process interrupted by signal")]
    Interrupted,
    #[error("process timed out after {0:?}")]
    Timeout(Duration),
    #[error("process stdout exceeded the {0}-byte limit")]
    StdoutLimit(usize),
    #[error("process stderr exceeded the {0}-byte limit")]
    StderrLimit(usize),
    #[error("failed to spawn process")]
    Spawn(#[source] std::io::Error),
    #[error("failed while capturing process output")]
    Io(#[source] std::io::Error),
    #[error("process identifier cannot be represented as a process group")]
    InvalidPid,
    #[error("process stdin payload exceeds the 4096-byte setup limit")]
    InputLimit,
}

/// Run a setup child with inherited output, closed or bounded input, and a
/// process-group deadline. This keeps package and extraction progress visible.
pub(crate) fn run_status_bounded(
    command: &mut Command,
    deadline: Duration,
    input: Option<&[u8]>,
) -> Result<ExitStatus, CaptureError> {
    let _signals = crate::signal::install_handlers();
    run_status_bounded_with_shutdown(
        command,
        deadline,
        input,
        None,
        crate::signal::shutdown_requested,
    )
}

/// Keep the process-group cleanup while allowing an interactive launcher such
/// as sudo to use the controlling terminal for its password prompt.
pub(crate) fn run_status_bounded_terminal(
    command: &mut Command,
    deadline: Duration,
    input: Option<&[u8]>,
    stdin: Option<Stdio>,
) -> Result<ExitStatus, CaptureError> {
    let _signals = crate::signal::install_handlers();
    run_status_bounded_with_terminal(
        command,
        deadline,
        input,
        stdin,
        true,
        crate::signal::shutdown_requested,
    )
}

/// Run a bounded command with an already-open input file. The child receives
/// the descriptor, so privileged tools do not reopen a user-controlled path.
pub(crate) fn run_status_bounded_with_file(
    command: &mut Command,
    deadline: Duration,
    file: File,
) -> Result<ExitStatus, CaptureError> {
    let _signals = crate::signal::install_handlers();
    run_status_bounded_with_shutdown(
        command,
        deadline,
        None,
        Some(Stdio::from(file)),
        crate::signal::shutdown_requested,
    )
}

fn run_status_bounded_with_shutdown(
    command: &mut Command,
    deadline: Duration,
    input: Option<&[u8]>,
    stdin: Option<Stdio>,
    shutdown_requested: impl Fn() -> bool,
) -> Result<ExitStatus, CaptureError> {
    run_status_bounded_with_terminal(command, deadline, input, stdin, false, shutdown_requested)
}

fn run_status_bounded_with_terminal(
    command: &mut Command,
    deadline: Duration,
    input: Option<&[u8]>,
    stdin: Option<Stdio>,
    terminal: bool,
    shutdown_requested: impl Fn() -> bool,
) -> Result<ExitStatus, CaptureError> {
    if input.is_some_and(|bytes| bytes.len() > 4096) {
        return Err(CaptureError::InputLimit);
    }
    command.process_group(0);
    command.stdin(stdin.unwrap_or_else(|| {
        if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        }
    }));
    let mut terminal = if terminal {
        TerminalHandoff::prepare().map_err(CaptureError::Io)?
    } else {
        None
    };
    let mut child = command.spawn().map_err(CaptureError::Spawn)?;
    let Ok(pid) = i32::try_from(child.id()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(CaptureError::InvalidPid);
    };
    if let Some(handoff) = terminal.as_mut()
        && let Err(error) = handoff.activate(pid)
    {
        kill_group(pid, &mut child);
        let _ = child.wait();
        return Err(CaptureError::Io(error));
    }
    if let Some(bytes) = input {
        let Some(mut stdin) = child.stdin.take() else {
            kill_group(pid, &mut child);
            let _ = child.wait();
            return Err(CaptureError::Io(std::io::Error::other(
                "child stdin pipe was not created",
            )));
        };
        if let Err(error) = stdin.write_all(bytes) {
            kill_group(pid, &mut child);
            let _ = child.wait();
            return Err(CaptureError::Io(error));
        }
    }
    let started = Instant::now();
    loop {
        if shutdown_requested() {
            terminate_group(pid, &mut child);
            return Err(CaptureError::Interrupted);
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(error) => {
                kill_group(pid, &mut child);
                let _ = child.wait();
                return Err(CaptureError::Io(error));
            }
        }
        if started.elapsed() >= deadline {
            terminate_group(pid, &mut child);
            return Err(CaptureError::Timeout(deadline));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct TerminalHandoff {
    tty: File,
    original_group: libc::pid_t,
    original_settings: libc::termios,
    active: bool,
}

impl TerminalHandoff {
    fn prepare() -> io::Result<Option<Self>> {
        let tty = match OpenOptions::new().read(true).write(true).open("/dev/tty") {
            Ok(tty) => tty,
            Err(error) if matches!(error.raw_os_error(), Some(libc::ENXIO | libc::ENOTTY)) => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let fd = tty.as_raw_fd();
        // A background coop process must not seize its caller's terminal.
        let original_group = unsafe { libc::tcgetpgrp(fd) };
        if original_group <= 0 {
            return Err(io::Error::last_os_error());
        }
        if original_group != unsafe { libc::getpgrp() } {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "coop is not in the terminal's foreground process group",
            ));
        }
        let mut original_settings = unsafe { std::mem::zeroed::<libc::termios>() };
        if unsafe { libc::tcgetattr(fd, &raw mut original_settings) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(Self {
            tty,
            original_group,
            original_settings,
            active: false,
        }))
    }

    fn activate(&mut self, pid: i32) -> io::Result<()> {
        if unsafe { libc::tcsetpgrp(self.tty.as_raw_fd(), pid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        self.active = true;
        // The child can reach a tty read before the parent hands over the
        // foreground group and stop with SIGTTIN. Resume it after handoff.
        let _ = unsafe { libc::kill(-pid, libc::SIGCONT) };
        Ok(())
    }
}

impl Drop for TerminalHandoff {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        // The parent is in the background until the original group is restored.
        let mut block = unsafe { std::mem::zeroed::<libc::sigset_t>() };
        let mut previous = unsafe { std::mem::zeroed::<libc::sigset_t>() };
        unsafe {
            libc::sigemptyset(&raw mut block);
            libc::sigaddset(&raw mut block, libc::SIGTTOU);
            libc::pthread_sigmask(libc::SIG_BLOCK, &raw const block, &raw mut previous);
            libc::tcsetpgrp(self.tty.as_raw_fd(), self.original_group);
            libc::tcsetattr(
                self.tty.as_raw_fd(),
                libc::TCSANOW,
                &raw const self.original_settings,
            );
            libc::pthread_sigmask(libc::SIG_SETMASK, &raw const previous, std::ptr::null_mut());
        }
    }
}

fn terminate_group(pid: i32, child: &mut std::process::Child) {
    // Give wrappers such as sudo time to forward a catchable termination
    // signal to a privileged child before the wrapper is killed.
    let _ = unsafe { libc::kill(-pid, libc::SIGTERM) }; // SAFETY: pid is our positive group leader.
    // Keep the direct child unreaped, so its PID cannot be reused before the
    // final group signal. A descendant may outlive a wrapper that exits early.
    std::thread::sleep(Duration::from_secs(3));
    kill_group(pid, child);
    let _ = child.wait();
}

pub(crate) fn run_bounded(
    command: &mut Command,
    policy: CapturePolicy,
) -> Result<BoundedOutput, CaptureError> {
    let _signals = crate::signal::install_handlers();
    run_bounded_with_shutdown(
        command,
        policy,
        StdoutMode::Head,
        crate::signal::shutdown_requested,
    )
}

pub(crate) fn run_bounded_terminal(
    command: &mut Command,
    policy: CapturePolicy,
) -> Result<BoundedOutput, CaptureError> {
    let _signals = crate::signal::install_handlers();
    run_bounded_with_terminal(
        command,
        policy,
        StdoutMode::Head,
        true,
        crate::signal::shutdown_requested,
    )
}

/// Drain all stdout while retaining only its last `stdout_max` bytes. The
/// child still runs to completion, so a large journal cannot erase its tail.
pub(crate) fn run_bounded_tail(
    command: &mut Command,
    policy: CapturePolicy,
) -> Result<BoundedOutput, CaptureError> {
    let _signals = crate::signal::install_handlers();
    run_bounded_with_shutdown(
        command,
        policy,
        StdoutMode::Tail,
        crate::signal::shutdown_requested,
    )
}

#[derive(Clone, Copy)]
enum StdoutMode {
    Head,
    Tail,
}

fn run_bounded_with_shutdown(
    command: &mut Command,
    policy: CapturePolicy,
    stdout_mode: StdoutMode,
    shutdown_requested: impl Fn() -> bool,
) -> Result<BoundedOutput, CaptureError> {
    run_bounded_with_terminal(command, policy, stdout_mode, false, shutdown_requested)
}

#[expect(
    clippy::too_many_lines,
    reason = "capture and cleanup share one process lifetime"
)]
fn run_bounded_with_terminal(
    command: &mut Command,
    policy: CapturePolicy,
    stdout_mode: StdoutMode,
    terminal: bool,
    shutdown_requested: impl Fn() -> bool,
) -> Result<BoundedOutput, CaptureError> {
    let mut terminal = if terminal {
        TerminalHandoff::prepare().map_err(CaptureError::Io)?
    } else {
        None
    };
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(CaptureError::Spawn)?;
    let Ok(pid) = i32::try_from(child.id()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(CaptureError::InvalidPid);
    };
    if let Some(handoff) = terminal.as_mut()
        && let Err(error) = handoff.activate(pid)
    {
        kill_group(pid, &mut child);
        let _ = child.wait();
        return Err(CaptureError::Io(error));
    }
    let Some(mut stdout) = child.stdout.take() else {
        kill_group(pid, &mut child);
        let _ = child.wait();
        return Err(CaptureError::Io(std::io::Error::other(
            "child stdout pipe was not created",
        )));
    };
    let Some(mut stderr) = child.stderr.take() else {
        kill_group(pid, &mut child);
        drop(stdout);
        let _ = child.wait();
        return Err(CaptureError::Io(std::io::Error::other(
            "child stderr pipe was not created",
        )));
    };
    if let Err(error) =
        set_nonblocking(stdout.as_raw_fd()).and_then(|()| set_nonblocking(stderr.as_raw_fd()))
    {
        kill_group(pid, &mut child);
        let _ = child.wait();
        return Err(CaptureError::Io(error));
    }
    let mut stdout_bytes = Vec::with_capacity(policy.stdout_max.min(8192));
    let mut stdout_next = 0;
    let mut stderr_bytes = Vec::with_capacity(policy.stderr_max.min(8192));
    let mut stdout_eof = false;
    let mut stderr_eof = false;
    let started = Instant::now();
    let mut status = None;
    let failure = loop {
        match drain_stdout(
            &mut stdout,
            &mut stdout_bytes,
            &mut stdout_next,
            policy.stdout_max,
            stdout_mode,
        ) {
            Ok(Drain::Eof) => stdout_eof = true,
            Ok(Drain::Pending) => {}
            Ok(Drain::Overflow) => {
                break Some(CaptureError::StdoutLimit(policy.stdout_max));
            }
            Err(error) => break Some(CaptureError::Io(error)),
        }
        match drain_available(&mut stderr, &mut stderr_bytes, policy.stderr_max) {
            Ok(Drain::Eof) => stderr_eof = true,
            Ok(Drain::Pending) => {}
            Ok(Drain::Overflow) => {
                break Some(CaptureError::StderrLimit(policy.stderr_max));
            }
            Err(error) => break Some(CaptureError::Io(error)),
        }
        if shutdown_requested() {
            break Some(CaptureError::Interrupted);
        }
        // Do not reap the group leader while a detached descendant still
        // holds a pipe open. Its unreaped PID pins the numeric group ID used
        // for timeout and cancellation cleanup.
        if stdout_eof && stderr_eof {
            if status.is_none() {
                match child.try_wait() {
                    Ok(observed) => status = observed,
                    Err(error) => break Some(CaptureError::Io(error)),
                }
            }
            if status.is_some() {
                break None;
            }
        }
        if let CompletionPolicy::Deadline(timeout) = policy.completion
            && started.elapsed() >= timeout
        {
            break Some(CaptureError::Timeout(timeout));
        }
        std::thread::sleep(Duration::from_millis(5));
    };

    if let Some(error) = failure {
        kill_group(pid, &mut child);
        drop(stdout);
        drop(stderr);
        let _ = child.wait();
        return Err(error);
    }

    let status = status.map_or_else(|| child.wait().map_err(CaptureError::Io), Ok)?;
    let stdout_bytes = finish_stdout(stdout_bytes, stdout_next, stdout_mode);
    Ok(BoundedOutput {
        status,
        stdout: stdout_bytes,
        stderr: stderr_bytes,
    })
}

fn finish_stdout(mut captured: Vec<u8>, next: usize, mode: StdoutMode) -> Vec<u8> {
    if matches!(mode, StdoutMode::Tail) {
        captured.rotate_left(next);
    }
    captured
}

fn drain_stdout(
    stream: &mut impl std::io::Read,
    captured: &mut Vec<u8>,
    next: &mut usize,
    limit: usize,
    mode: StdoutMode,
) -> std::io::Result<Drain> {
    match mode {
        StdoutMode::Head => drain_available(stream, captured, limit),
        StdoutMode::Tail => drain_available_tail(stream, captured, next, limit),
    }
}

fn drain_available_tail(
    stream: &mut impl std::io::Read,
    captured: &mut Vec<u8>,
    next: &mut usize,
    limit: usize,
) -> std::io::Result<Drain> {
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(Drain::Eof),
            Ok(read) => {
                if limit == 0 {
                    continue;
                }
                let remaining = limit - captured.len();
                let appended = read.min(remaining);
                captured.extend_from_slice(&chunk[..appended]);
                for &byte in &chunk[appended..read] {
                    captured[*next] = byte;
                    *next = (*next + 1) % limit;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                return Ok(Drain::Pending);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Drain {
    Pending,
    Eof,
    Overflow,
}

fn drain_available(
    stream: &mut impl std::io::Read,
    captured: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<Drain> {
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(Drain::Eof),
            Ok(read) => {
                let remaining = limit.saturating_sub(captured.len());
                captured.extend_from_slice(&chunk[..read.min(remaining)]);
                if read > remaining {
                    return Ok(Drain::Overflow);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                return Ok(Drain::Pending);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn set_nonblocking(fd: std::os::fd::RawFd) -> std::io::Result<()> {
    // SAFETY: F_GETFL/F_SETFL operate on the live pipe descriptor and do not
    // dereference pointers. The original flags are preserved.
    let flags = require_fcntl_success(unsafe { libc::fcntl(fd, libc::F_GETFL) })?;
    // SAFETY: same live descriptor; O_NONBLOCK is valid for pipe read ends.
    require_fcntl_success(unsafe { libc::fcntl(fd, libc::F_SETFL, with_nonblocking(flags)) })?;
    Ok(())
}

fn with_nonblocking(flags: i32) -> i32 {
    flags | libc::O_NONBLOCK
}

fn require_fcntl_success(result: i32) -> std::io::Result<i32> {
    if result == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn kill_group(pid: i32, child: &mut std::process::Child) {
    // SAFETY: `pid` is the positive direct-child PID and process_group(0)
    // made it the leader of a new group. A negative PID targets that group.
    let _ = unsafe { libc::kill(-pid, libc::SIGKILL) };
    // Always target the direct child as well. This keeps cleanup correct if
    // the group signal fails or the child later changed its own group.
    let _ = child.kill();
}

#[cfg(test)]
#[expect(clippy::panic, clippy::unwrap_used, reason = "process fixtures")]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "PTY driver exercises handoff and cleanup"
    )]
    fn terminal_runner_hands_off_and_restores_a_pty() {
        use std::ffi::CString;
        use std::os::fd::FromRawFd as _;
        use std::os::unix::ffi::OsStrExt as _;

        const ROLE: &str = "COOP_TERMINAL_HANDOFF_TEST_ROLE";
        match std::env::var(ROLE).as_deref() {
            Ok("probe") => {
                let tty = File::open("/dev/tty").unwrap();
                assert_eq!(unsafe { libc::tcgetpgrp(tty.as_raw_fd()) }, unsafe {
                    libc::getpgrp()
                });
                return;
            }
            Ok("echo_probe") => {
                let tty = File::open("/dev/tty").unwrap();
                assert_eq!(unsafe { libc::tcgetpgrp(tty.as_raw_fd()) }, unsafe {
                    libc::getpgrp()
                });
                let mut settings = unsafe { std::mem::zeroed::<libc::termios>() };
                assert_eq!(
                    unsafe { libc::tcgetattr(tty.as_raw_fd(), &raw mut settings) },
                    0
                );
                settings.c_lflag &= !libc::ECHO;
                assert_eq!(
                    unsafe { libc::tcsetattr(tty.as_raw_fd(), libc::TCSANOW, &raw const settings) },
                    0
                );
                std::fs::write(std::env::var("COOP_TERMINAL_MARKER").unwrap(), b"ready").unwrap();
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            Ok("driver") => {
                let tty = File::open("/dev/tty").unwrap();
                let group = unsafe { libc::getpgrp() };
                let status = run_status_bounded_terminal(
                    Command::new(std::env::current_exe().unwrap())
                        .args([
                            "--exact",
                            "process_output::tests::terminal_runner_hands_off_and_restores_a_pty",
                        ])
                        .env(ROLE, "probe"),
                    Duration::from_secs(5),
                    None,
                    None,
                )
                .unwrap();
                assert!(status.success());
                assert_eq!(unsafe { libc::tcgetpgrp(tty.as_raw_fd()) }, group);

                let marker_dir = tempfile::tempdir().unwrap();
                let marker = marker_dir.path().join("ready");
                let error = run_status_bounded_with_terminal(
                    Command::new(std::env::current_exe().unwrap())
                        .args([
                            "--exact",
                            "process_output::tests::terminal_runner_hands_off_and_restores_a_pty",
                        ])
                        .env(ROLE, "echo_probe")
                        .env("COOP_TERMINAL_MARKER", &marker),
                    Duration::from_secs(5),
                    None,
                    None,
                    true,
                    || marker.exists(),
                )
                .unwrap_err();
                assert!(matches!(error, CaptureError::Interrupted));
                assert_eq!(unsafe { libc::tcgetpgrp(tty.as_raw_fd()) }, group);
                let mut settings = unsafe { std::mem::zeroed::<libc::termios>() };
                assert_eq!(
                    unsafe { libc::tcgetattr(tty.as_raw_fd(), &raw mut settings) },
                    0
                );
                assert_ne!(settings.c_lflag & libc::ECHO, 0);
                return;
            }
            _ => {}
        }

        let mut master = -1;
        let env_path = CString::new("/usr/bin/env").unwrap();
        let role = CString::new(format!("{ROLE}=driver")).unwrap();
        let executable =
            CString::new(std::env::current_exe().unwrap().as_os_str().as_bytes()).unwrap();
        let exact = CString::new("--exact").unwrap();
        let name =
            CString::new("process_output::tests::terminal_runner_hands_off_and_restores_a_pty")
                .unwrap();
        let argv = [
            env_path.as_ptr(),
            role.as_ptr(),
            executable.as_ptr(),
            exact.as_ptr(),
            name.as_ptr(),
            std::ptr::null(),
        ];
        let pid = unsafe {
            libc::forkpty(
                &raw mut master,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert!(pid >= 0);
        if pid == 0 {
            unsafe {
                libc::execv(env_path.as_ptr(), argv.as_ptr());
                libc::_exit(127);
            }
        }
        let mut master = unsafe { File::from_raw_fd(master) };
        let started = Instant::now();
        let status = loop {
            let mut status = 0;
            if unsafe { libc::waitpid(pid, &raw mut status, libc::WNOHANG) } == pid {
                break status;
            }
            if started.elapsed() > Duration::from_secs(10) {
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                    libc::waitpid(pid, std::ptr::null_mut(), 0);
                }
                panic!("terminal handoff test timed out");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        set_nonblocking(master.as_raw_fd()).unwrap();
        let mut output = String::new();
        let _ = std::io::Read::read_to_string(&mut master, &mut output);
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "{output}"
        );
    }

    #[test]
    fn status_runner_distinguishes_exit_timeout_and_cancellation() {
        let success = run_status_bounded_with_shutdown(
            &mut Command::new("/usr/bin/true"),
            Duration::from_secs(1),
            None,
            None,
            || false,
        )
        .unwrap();
        assert!(success.success());

        let exit = run_status_bounded_with_shutdown(
            &mut Command::new("/usr/bin/false"),
            Duration::from_secs(1),
            None,
            None,
            || false,
        )
        .unwrap();
        assert_eq!(exit.code(), Some(1));

        let timeout = run_status_bounded_with_shutdown(
            Command::new("/bin/sleep").arg("2"),
            Duration::from_millis(20),
            None,
            None,
            || false,
        )
        .unwrap_err();
        assert!(matches!(timeout, CaptureError::Timeout(_)));

        let cancelled = run_status_bounded_with_shutdown(
            Command::new("/bin/sleep").arg("2"),
            Duration::from_secs(1),
            None,
            None,
            || true,
        )
        .unwrap_err();
        assert!(matches!(cancelled, CaptureError::Interrupted));
    }

    #[test]
    fn status_runner_closes_bounded_stdin_after_the_payload() {
        let fixture = tempfile::tempdir().unwrap();
        let target = fixture.path().join("payload");
        let status = run_status_bounded_with_shutdown(
            Command::new("/usr/bin/tee")
                .arg(&target)
                .stdout(Stdio::null()),
            Duration::from_secs(1),
            Some(b"fixed payload"),
            None,
            || false,
        )
        .unwrap();
        assert!(status.success());
        assert_eq!(std::fs::read(&target).unwrap(), b"fixed payload");
        let too_long = run_status_bounded_with_shutdown(
            &mut Command::new("/usr/bin/true"),
            Duration::from_secs(1),
            Some(&[0; 4097]),
            None,
            || false,
        )
        .unwrap_err();
        assert!(matches!(too_long, CaptureError::InputLimit));
    }

    #[test]
    fn status_runner_reads_pinned_file_after_path_replacement() {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("source");
        let target = fixture.path().join("installed");
        let original = vec![b'a'; 8192];
        std::fs::write(&source, &original).unwrap();
        let file = File::open(&source).unwrap();
        std::fs::rename(&source, fixture.path().join("old-source")).unwrap();
        std::fs::write(&source, b"replacement").unwrap();
        let status = run_status_bounded_with_file(
            Command::new("/usr/bin/install")
                .args(["-m", "0755", "/dev/stdin"])
                .arg(&target),
            Duration::from_secs(1),
            file,
        )
        .unwrap();
        assert!(status.success());
        assert_eq!(std::fs::read(&target).unwrap(), original);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn status_runner_cancels_a_privileged_sudo_child_when_available() {
        if !Command::new("/usr/bin/sudo")
            .args(["-n", "/bin/true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
        {
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let marker = fixture.path().join("child-pid");
        let script = format!(
            "trap '' TERM; echo $$ > {}; exec /bin/sleep 30",
            marker.display()
        );
        let mut command = crate::setup_tool::SetupTool::sudo_command(Duration::from_secs(5))
            .unwrap()
            .args(["/bin/sh", "-c", &script])
            .build();
        let error = run_status_bounded_with_shutdown(
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
            Duration::from_secs(5),
            None,
            None,
            || marker.exists(),
        )
        .unwrap_err();
        assert!(matches!(error, CaptureError::Interrupted));
        let pid: i32 = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut gone = false;
        for _ in 0..100 {
            if unsafe { libc::kill(pid, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(gone, "sudo's privileged child remained after cancellation");
    }

    struct InterruptedThenData(u8);

    impl std::io::Read for InterruptedThenData {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            match self.0 {
                0 => {
                    self.0 = 1;
                    Err(std::io::ErrorKind::Interrupted.into())
                }
                1 => {
                    self.0 = 2;
                    buffer[0] = b'x';
                    Ok(1)
                }
                _ => Ok(0),
            }
        }
    }

    struct PermissionDenied;

    impl std::io::Read for PermissionDenied {
        fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::PermissionDenied.into())
        }
    }

    fn policy(limit: usize) -> CapturePolicy {
        CapturePolicy {
            stdout_max: limit,
            stderr_max: limit,
            completion: CompletionPolicy::Deadline(Duration::from_secs(2)),
        }
    }

    fn until_exit_policy(limit: usize) -> CapturePolicy {
        CapturePolicy {
            stdout_max: limit,
            stderr_max: limit,
            completion: CompletionPolicy::UntilExit,
        }
    }

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    fn assert_pid_gone(pid: i32) {
        for _ in 0..100 {
            // SAFETY: signal 0 only probes a PID written by this test's fixture.
            if unsafe { libc::kill(pid, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("fixture process {pid} still exists after cleanup");
    }

    #[test]
    fn terminate_group_signals_descendants_before_forced_cleanup() {
        let temp = crate::test_support::private_tempdir().unwrap();
        let term_file = temp.path().join("descendant-terminated");
        let pid_file = temp.path().join("descendant-pid");
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                concat!(
                    "trap '' TERM; ",
                    "(trap 'printf terminated > \"$1\"; exit 0' TERM; ",
                    "while :; do sleep 1; done) & ",
                    "descendant=$!; ",
                    "printf '%s\n' \"$descendant\" > \"$2.tmp\"; ",
                    "mv \"$2.tmp\" \"$2\"; ",
                    "wait \"$descendant\"",
                ),
                "sh",
            ])
            .arg(&term_file)
            .arg(&pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let mut child = command.spawn().unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        let mut descendant_pid = None;
        for _ in 0..200 {
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = text.trim().parse()
            {
                descendant_pid = Some(pid);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let Some(descendant_pid) = descendant_pid else {
            kill_group(pid, &mut child);
            let _ = child.wait();
            panic!("fixture did not publish its descendant PID");
        };

        terminate_group(pid, &mut child);
        let child_reaped = child.try_wait().unwrap().is_some();
        let descendant_received_term =
            std::fs::read(&term_file).is_ok_and(|bytes| bytes == b"terminated");

        // Keep deliberate terminate_group mutants from leaking the fixture.
        kill_group(pid, &mut child);
        let _ = child.wait();
        assert!(child_reaped, "the process-group leader was not reaped");
        assert!(
            descendant_received_term,
            "SIGTERM did not reach the process-group descendant"
        );
        assert_pid_gone(descendant_pid);
    }

    #[test]
    fn concurrently_drains_both_streams_at_the_exact_limit() {
        let mut command = shell("(head -c 65536 /dev/zero >&2) & head -c 65536 /dev/zero; wait");
        let output = run_bounded(&mut command, policy(65_536)).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), 65_536);
        assert_eq!(output.stderr.len(), 65_536);
    }

    #[test]
    fn rejects_each_stream_one_byte_over_its_limit() {
        for _ in 0..100 {
            let mut stdout = shell("head -c 65 /dev/zero");
            assert!(matches!(
                run_bounded(&mut stdout, policy(64)),
                Err(CaptureError::StdoutLimit(64))
            ));
        }

        let mut stderr = shell("head -c 65 /dev/zero >&2");
        assert!(matches!(
            run_bounded(&mut stderr, policy(64)),
            Err(CaptureError::StderrLimit(64))
        ));
    }

    #[test]
    fn retains_recent_stdout_after_the_capture_limit() {
        let mut command = shell("printf 'discarded-'; printf 'latest-diagnostics'");
        let output = run_bounded_tail(&mut command, policy(18)).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"latest-diagnostics");

        let mut command = shell("printf 'small'");
        let output = run_bounded_tail(&mut command, policy(18)).unwrap();
        assert_eq!(output.stdout, b"small");

        let mut command = shell("head -c 20000 /dev/zero; printf 'recent'");
        let output = run_bounded_tail(&mut command, policy(6)).unwrap();
        assert_eq!(output.stdout, b"recent");

        let mut command = shell("printf 'discarded'");
        let output = run_bounded_tail(&mut command, policy(0)).unwrap();
        assert!(output.stdout.is_empty());
    }

    #[test]
    fn timeout_kills_a_descendant_that_keeps_the_pipes_open() {
        let temp = crate::test_support::private_tempdir().unwrap();
        let pid_file = temp.path().join("descendant-pid");
        let mut command = shell(&format!(
            "sleep 30 & descendant=$!; echo \"$descendant\" > {}; wait",
            crate::shell::shell_escape(&pid_file.to_string_lossy())
        ));
        let started = Instant::now();
        let error = run_bounded(
            &mut command,
            CapturePolicy {
                stdout_max: 64,
                stderr_max: 64,
                completion: CompletionPolicy::Deadline(Duration::from_secs(3)),
            },
        )
        .unwrap_err();
        assert!(matches!(error, CaptureError::Timeout(_)));
        assert!(started.elapsed() < Duration::from_secs(5));
        let pid = std::fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_pid_gone(pid);
    }

    #[test]
    fn completion_waits_for_each_pipe_independently() {
        for script in [
            "(exec 1>&-; sleep 0.2) & exec 2>&-",
            "(exec 2>&-; sleep 0.2) & exec 1>&-",
        ] {
            let mut command = shell(script);
            let started = Instant::now();
            let output = run_bounded(&mut command, policy(64)).unwrap();
            assert!(output.status.success());
            assert!(started.elapsed() >= Duration::from_millis(150));
        }
    }

    #[test]
    fn detached_pipe_holder_keeps_the_group_leader_unreaped_until_eof() {
        let temp = crate::test_support::private_tempdir().unwrap();
        let pid_file = temp.path().join("leader-pid");
        let mut command = shell(&format!(
            "echo $$ > {}; (exec 2>&-; sleep 0.2; printf descendant) & exit 0",
            crate::shell::shell_escape(&pid_file.to_string_lossy())
        ));
        let leader_reaped_early = std::cell::Cell::new(false);
        let started = Instant::now();

        let output = run_bounded_with_shutdown(&mut command, policy(64), StdoutMode::Head, || {
            let Ok(pid) = std::fs::read_to_string(&pid_file) else {
                return false;
            };
            let Ok(pid) = pid.trim().parse() else {
                return false;
            };
            // SAFETY: signal 0 only probes the PID written by this test's fixture.
            if unsafe { libc::kill(pid, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                leader_reaped_early.set(true);
            }
            false
        })
        .unwrap();

        assert!(output.status.success());
        assert_eq!(output.stdout, b"descendant");
        assert!(started.elapsed() >= Duration::from_millis(150));
        assert!(
            !leader_reaped_early.get(),
            "group leader was reaped while a descendant still held stdout open"
        );
    }

    #[test]
    fn until_exit_allows_user_mediated_delay() {
        let mut command = shell("sleep 0.1; printf credential");
        let output = run_bounded(&mut command, until_exit_policy(64)).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"credential");
    }

    #[test]
    fn interruption_kills_the_group_and_reaps_the_direct_child() {
        let temp = crate::test_support::private_tempdir().unwrap();
        let pid_file = temp.path().join("descendant-pid");
        let mut command = shell(&format!(
            "sleep 30 & descendant=$!; echo \"$descendant\" > {}; wait",
            crate::shell::shell_escape(&pid_file.to_string_lossy())
        ));
        let started = Instant::now();
        let error = run_bounded_with_shutdown(
            &mut command,
            until_exit_policy(64),
            StdoutMode::Head,
            || pid_file.exists() && started.elapsed() >= Duration::from_millis(100),
        )
        .unwrap_err();
        assert!(matches!(error, CaptureError::Interrupted));
        let pid = std::fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_pid_gone(pid);
    }

    #[test]
    fn signal_interrupts_until_exit_and_cleans_up_the_process_group() {
        const HELPER: &str = "COOP_CAPTURE_SIGNAL_HELPER";
        const PID_FILE: &str = "COOP_CAPTURE_SIGNAL_PID_FILE";
        if std::env::var_os(HELPER).is_some() {
            let pid_file = std::path::PathBuf::from(std::env::var_os(PID_FILE).unwrap());
            let mut command = shell(&format!(
                "sleep 30 & descendant=$!; echo \"$descendant\" > {}; wait",
                crate::shell::shell_escape(&pid_file.to_string_lossy())
            ));
            let error = run_bounded(&mut command, until_exit_policy(64)).unwrap_err();
            assert!(matches!(error, CaptureError::Interrupted));
            let pid = std::fs::read_to_string(pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert_pid_gone(pid);
            return;
        }

        let temp = crate::test_support::private_tempdir().unwrap();
        let pid_file = temp.path().join("descendant-pid");
        let executable = std::env::current_exe().unwrap();
        let mut helper = Command::new(executable)
            .args([
                "--exact",
                "process_output::tests::signal_interrupts_until_exit_and_cleans_up_the_process_group",
                "--nocapture",
            ])
            .env(HELPER, "1")
            .env(PID_FILE, &pid_file)
            .spawn()
            .unwrap();
        for _ in 0..100 {
            if pid_file.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(pid_file.exists(), "helper did not start its process group");
        let helper_pid = i32::try_from(helper.id()).unwrap();
        // SAFETY: signal only the test helper PID spawned immediately above.
        assert_eq!(unsafe { libc::kill(helper_pid, libc::SIGTERM) }, 0);
        assert!(helper.wait().unwrap().success());
    }

    #[test]
    fn timeout_reaps_the_direct_child() {
        let temp = crate::test_support::private_tempdir().unwrap();
        let pid_file = temp.path().join("pid");
        let mut command = shell(&format!(
            "echo $$ > {}; sleep 30",
            crate::shell::shell_escape(&pid_file.to_string_lossy())
        ));
        let error = run_bounded(
            &mut command,
            CapturePolicy {
                stdout_max: 64,
                stderr_max: 64,
                completion: CompletionPolicy::Deadline(Duration::from_secs(3)),
            },
        )
        .unwrap_err();
        assert!(matches!(error, CaptureError::Timeout(_)));
        let pid: i32 = std::fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_pid_gone(pid);
    }

    #[test]
    fn detached_descendant_cannot_extend_the_return_deadline() {
        const HELPER: &str = "COOP_CAPTURE_SETSID_HELPER";
        const PID_FILE: &str = "COOP_CAPTURE_SETSID_PID_FILE";
        if std::env::var_os(HELPER).is_some() {
            // SAFETY: the nested fixture is not a process-group leader and
            // intentionally detaches to model a hostile resolver descendant.
            assert!(unsafe { libc::setsid() } > 0);
            std::fs::write(
                std::env::var_os(PID_FILE).unwrap(),
                std::process::id().to_string(),
            )
            .unwrap();
            std::thread::sleep(Duration::from_secs(30));
            return;
        }

        let temp = crate::test_support::private_tempdir().unwrap();
        let pid_file = temp.path().join("detached-pid");
        let executable = std::env::current_exe().unwrap();
        let script = format!(
            "{} --exact process_output::tests::detached_descendant_cannot_extend_the_return_deadline --nocapture &",
            crate::shell::shell_escape(&executable.to_string_lossy())
        );
        let mut command = shell(&script);
        command.env(HELPER, "1").env(PID_FILE, &pid_file);
        let started = Instant::now();
        let error = run_bounded(
            &mut command,
            CapturePolicy {
                stdout_max: 1024,
                stderr_max: 1024,
                completion: CompletionPolicy::Deadline(Duration::from_secs(3)),
            },
        )
        .unwrap_err();
        assert!(matches!(error, CaptureError::Timeout(_)));
        assert!(started.elapsed() < Duration::from_secs(5));
        let pid: i32 = std::fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: terminate only the PID written by this test's detached fixture.
        let _ = unsafe { libc::kill(pid, libc::SIGKILL) };
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn capture_keeps_group_leader_unreaped_until_pipes_close() {
        let temp = crate::test_support::private_tempdir().unwrap();
        let leader_file = temp.path().join("leader-pid");
        let detached_file = temp.path().join("detached-pid");
        let executable = std::env::current_exe().unwrap();
        let script = format!(
            "echo $$ > {}; {} --exact process_output::tests::detached_descendant_cannot_extend_the_return_deadline --nocapture &",
            crate::shell::shell_escape(&leader_file.to_string_lossy()),
            crate::shell::shell_escape(&executable.to_string_lossy()),
        );
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", &script])
            .env("COOP_CAPTURE_SETSID_HELPER", "1")
            .env("COOP_CAPTURE_SETSID_PID_FILE", &detached_file);
        let worker = std::thread::spawn(move || {
            run_bounded(
                &mut command,
                CapturePolicy {
                    stdout_max: 1024,
                    stderr_max: 1024,
                    completion: CompletionPolicy::Deadline(Duration::from_secs(2)),
                },
            )
        });
        for _ in 0..200 {
            if leader_file.exists() && detached_file.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let leader_pid = std::fs::read_to_string(&leader_file).unwrap();
        let mut unreaped = false;
        for _ in 0..200 {
            let stat = std::fs::read_to_string(format!("/proc/{}/stat", leader_pid.trim()));
            if stat.is_ok_and(|stat| {
                stat.rsplit(')')
                    .next()
                    .is_some_and(|tail| tail.split_whitespace().next() == Some("Z"))
            }) {
                unreaped = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let result = worker.join().unwrap();
        let detached_pid = std::fs::read_to_string(detached_file).unwrap();
        let detached_pid: i32 = detached_pid.trim().parse().unwrap();
        // SAFETY: terminate only the PID written by this test's detached fixture.
        let _ = unsafe { libc::kill(detached_pid, libc::SIGKILL) };
        assert!(matches!(result, Err(CaptureError::Timeout(_))));
        assert!(unreaped, "the group leader was reaped before pipe EOF");
    }

    #[test]
    fn preserves_nonzero_status_and_invalid_utf8_as_bounded_bytes() {
        let mut command = shell("printf '\\377' >&1; printf diagnostic >&2; exit 7");
        let output = run_bounded(&mut command, policy(64)).unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(output.stdout, [0xff]);
        assert_eq!(output.stderr, b"diagnostic");
    }

    #[test]
    fn drain_retries_interrupts_and_preserves_other_io_errors() {
        let mut captured = Vec::new();
        assert_eq!(
            drain_available(&mut InterruptedThenData(0), &mut captured, 8).unwrap(),
            Drain::Eof
        );
        assert_eq!(captured, b"x");

        let error = drain_available(&mut PermissionDenied, &mut Vec::new(), 8).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);

        let mut captured = Vec::new();
        let mut next = 0;
        assert_eq!(
            drain_available_tail(&mut InterruptedThenData(0), &mut captured, &mut next, 8).unwrap(),
            Drain::Eof
        );
        assert_eq!(captured, b"x");
        let error =
            drain_available_tail(&mut PermissionDenied, &mut captured, &mut next, 8).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn fcntl_result_rejects_only_the_error_sentinel() {
        assert_eq!(require_fcntl_success(0).unwrap(), 0);
        assert_eq!(require_fcntl_success(1).unwrap(), 1);
        assert!(require_fcntl_success(-1).is_err());
    }

    #[test]
    fn adding_nonblocking_preserves_existing_flags() {
        assert_eq!(with_nonblocking(0), libc::O_NONBLOCK);
        assert_eq!(
            with_nonblocking(libc::O_APPEND),
            libc::O_APPEND | libc::O_NONBLOCK
        );
        assert_eq!(
            with_nonblocking(libc::O_APPEND | libc::O_NONBLOCK),
            libc::O_APPEND | libc::O_NONBLOCK
        );
    }
}
