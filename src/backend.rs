use std::collections::BTreeMap;
use std::fmt::Write as _;
#[cfg(any(target_os = "macos", test))]
use std::fs;
use std::num::{NonZeroU8, NonZeroU16, NonZeroU32};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use indexmap::IndexMap;
use toml::Value as TomlValue;

#[cfg(target_os = "linux")]
use crate::cmd::Cmd;
#[cfg(not(target_os = "macos"))]
use crate::config::FirecrackerNetworkMode;
use crate::config::{
    CodexAuthMode, ConfigDir, CoopConfig, FirecrackerControlMode, GitHubAuth, ImageName, Instance,
    LocalModel, McpServerDef, NetworkConfig, SshHostToolsConfig, VmMemory,
};
use crate::fs_util::{FileLock, lock_sibling_bounded};
use crate::model_state::ModelState;
use crate::paths::{GuestPath, HostPath};
use crate::remote_command::RemoteCommand;
use crate::setup::{ExplicitSetupInputSupport, SetupOptions};

// ── Operation modes ───────────────────────────────────────────

/// Whether an agent bootstrap is running for the first boot of a new
/// VM or for a restart of an existing one. On restart, marketplaces,
/// plugins, and MCP servers are skipped because they persist on the
/// guest disk across stop/start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootMode {
    FirstBoot,
    Restart,
}

/// Whether log streaming reads the existing log once and exits or
/// tails it indefinitely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogMode {
    Snapshot,
    Follow,
}

// ── Environment forwarding ────────────────────────────────────

/// Environment variables to forward to guest VMs via SSH `SendEnv`.
///
/// Guest names never become host process environment names. Values travel
/// under fixed transport aliases and are restored only by a guest shell.
/// This keeps guest PATH, loader settings, and SSH settings off the host.
///
/// The whole struct is secret-bearing by construction (entries are
/// `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `XAI_API_KEY`, `GITHUB_TOKEN`, plus any
/// user-configured `env_forward` values), so `Debug` redacts every
/// value. Variable *names* are preserved because they are useful in
/// diagnostics and are not themselves secret.
#[derive(Clone, Default)]
pub struct EnvForward {
    vars: IndexMap<crate::guest_env_state::EnvVarName, String>,
}

impl std::fmt::Debug for EnvForward {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut dbg = f.debug_struct("EnvForward");
        // `debug_map` would print keys without the `vars:` prefix; using
        // a struct field with a map matches what `derive(Debug)` produced
        // before, minus the redaction.
        dbg.field(
            "vars",
            &self
                .vars
                .keys()
                .map(|k| (k.as_str(), "<redacted>"))
                .collect::<IndexMap<&str, &str>>(),
        );
        dbg.finish()
    }
}

impl EnvForward {
    /// Insert or overwrite an env var.
    pub fn set(&mut self, name: impl AsRef<str>, value: impl Into<String>) -> Result<()> {
        let name = crate::guest_env_state::EnvVarName::new(name.as_ref())?;
        self.vars.insert(name, value.into());
        Ok(())
    }

    /// Check whether a variable is present.
    pub fn contains(&self, name: &str) -> bool {
        self.vars.contains_key(name)
    }

    /// Inspect guest values in composition tests without exposing a production
    /// map that could accidentally be passed to `Command::envs`.
    #[cfg(test)]
    pub fn guest_values(&self) -> &IndexMap<crate::guest_env_state::EnvVarName, String> {
        &self.vars
    }

    /// Configure the transport and wrap the command without placing guest
    /// names in the host environment or values in either host or guest argv.
    fn wrap_command(&self, ssh: &mut Command, remote: &str) -> Result<String> {
        if self.vars.is_empty() {
            return Ok(remote.to_owned());
        }
        let mut capture = String::from("set --");
        let mut cleanup = String::from("unset");
        let mut restore = String::new();
        for (index, (name, value)) in self.vars.iter().enumerate() {
            if value.contains('\0') {
                bail!("Guest environment variable '{name}' contains a NUL byte");
            }
            let alias = format!("COOP_SSH_ENV_{index}");
            ssh.arg("-o").arg(format!("SendEnv={alias}"));
            ssh.env(&alias, value);
            // Snapshot every value before unsetting aliases or exporting names:
            // a legitimate guest name can itself equal another transport alias.
            write!(
                capture,
                " \"${{{alias}?coop: missing forwarded environment}}\""
            )?;
            cleanup.push(' ');
            cleanup.push_str(&alias);
            // Shell-special variables can reject assignments and print the
            // value. `command` makes export failures catchable in dash; suppress
            // its diagnostic and report only the variable's validated name.
            write!(
                restore,
                "command export {name}=\"$1\" 2>/dev/null || {{ printf '%s\\n' 'coop: could not restore guest variable {name}' >&2; exit 1; }}; shift; "
            )?;
        }
        // sshd sets SHELL to the account's login shell. Preserve it before a
        // guest SHELL override, so raw post-start commands retain bash syntax.
        capture.push_str(" \"${SHELL:-/bin/sh}\"");
        let script = format!(
            "{capture}; {cleanup}; {restore}exec \"$1\" -c {}",
            crate::shell::shell_escape(remote),
        );
        // Existing images already have /bin/sh and AcceptEnv *. No installed
        // decoder, persistent secret file, or stdin framing is needed.
        Ok(format!(
            "/bin/sh -c {}",
            crate::shell::shell_escape(&script)
        ))
    }
}

// ── Running instance ──────────────────────────────────────────

/// Point-in-time observation that an instance was running. Construct via
/// [`VmBackend::as_running`] — the constructor is the single place
/// that probes live state. This token does not prevent a concurrent state
/// transition. Carries the
/// SSH target so connection details are always available without
/// further fallible lookups.
///
/// Fields are private so callers cannot construct one without a backend probe.
pub struct RunningInstance {
    inst: Instance,
    target: SshTarget,
}

impl RunningInstance {
    /// Mint a `RunningInstance` after a successful live-state probe.
    ///
    /// Crate-private so only backend impls can construct one. Callers
    /// use [`VmBackend::as_running`] or [`VmBackend::visit_running_for_status`].
    pub(crate) fn new(inst: Instance, target: SshTarget) -> Self {
        Self { inst, target }
    }

    pub fn instance(&self) -> &Instance {
        &self.inst
    }

    pub fn target(&self) -> &SshTarget {
        &self.target
    }

    /// Consume the wrapper and return the inner `Instance` and SSH target.
    pub fn into_parts(self) -> (Instance, SshTarget) {
        (self.inst, self.target)
    }
}

// ── Stopped instance ──────────────────────────────────────────

/// Observation that an instance was stopped, with an operation lock held.
/// Construct via [`VmBackend::as_stopped`] or a successful [`VmBackend::stop`].
/// Both paths confirm the stopped state while holding the lock, so a concurrent
/// lifecycle mutation waits until the token is dropped.
///
/// No SSH target is carried: a stopped VM has nothing to connect to.
/// The field is private so callers cannot construct one without a backend probe.
pub struct StoppedInstance {
    inst: Instance,
    _lock: FileLock,
}

/// State observed after acquiring the lifecycle lock for a stop request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopOutcome {
    AlreadyStopped,
    StoppedRunning,
}

/// Operation lock retained after a compound transition has started the VM.
/// Keeping this guard alive serializes target readiness and bootstrap with
/// stop, destroy, and other lifecycle mutations.
pub struct InstanceOperationGuard {
    _lock: FileLock,
}

impl InstanceOperationGuard {
    /// Recover a stopped proof without releasing the operation lock. The
    /// caller must have completed a backend operation that leaves the VM
    /// stopped while this guard was held.
    pub(crate) fn into_stopped(self, inst: Instance) -> StoppedInstance {
        let Self { _lock: lock } = self;
        StoppedInstance::new(inst, lock)
    }

    /// Reacquire lifecycle serialization after running an arbitrary guest hook
    /// without the lock, then let the caller revalidate the resulting state.
    pub(crate) fn acquire(inst: &Instance) -> Result<Self> {
        Ok(Self {
            _lock: lock_instance_operation(inst)?,
        })
    }
}

impl StoppedInstance {
    /// Mint a `StoppedInstance` after the backend confirms the instance stopped.
    ///
    /// Crate-private so only backend implementations can construct one.
    pub(crate) fn new(inst: Instance, lock: FileLock) -> Self {
        Self { inst, _lock: lock }
    }

    pub fn instance(&self) -> &Instance {
        &self.inst
    }

    pub(crate) fn instance_mut(&mut self) -> &mut Instance {
        &mut self.inst
    }

    fn into_operation_guard(self) -> InstanceOperationGuard {
        let Self { _lock: lock, .. } = self;
        InstanceOperationGuard { _lock: lock }
    }
}

const OPERATION_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn lock_instance_operation(inst: &Instance) -> Result<FileLock> {
    lock_sibling_bounded(&inst.dir, OPERATION_LOCK_TIMEOUT)
}

// ── SSH target ────────────────────────────────────────────────

#[cfg(any(target_os = "macos", test))]
const MAX_HOSTNAME_LEN: usize = 253;

#[cfg(any(target_os = "macos", test))]
fn validate_hostname(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("Hostname must not be empty");
    }
    if name.len() > MAX_HOSTNAME_LEN {
        bail!(
            "Hostname too long ({} chars, max {MAX_HOSTNAME_LEN})",
            name.len()
        );
    }
    if let Some(c) = name
        .chars()
        .find(|c| c.is_whitespace() || c.is_control() || !c.is_ascii_graphic())
    {
        bail!("Hostname contains invalid character {c:?} (must be printable ASCII, no whitespace)");
    }
    Ok(())
}

/// Validated SSH hostname or IP literal. Construction enforces a
/// non-empty, printable ASCII string with no whitespace, so downstream
/// code (shell-escaped SSH args, `user@host` formatting, SSH config
/// blocks) can use it without re-checking.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Hostname(String);

impl Hostname {
    #[cfg(any(target_os = "macos", test))]
    pub fn new(name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        validate_hostname(&name)?;
        Ok(Self(name))
    }
}

impl From<std::net::Ipv4Addr> for Hostname {
    /// An IPv4 literal is always a valid hostname (printable ASCII, no
    /// whitespace, well under the length cap), so this conversion is
    /// infallible.
    fn from(ip: std::net::Ipv4Addr) -> Self {
        Self(ip.to_string())
    }
}

impl std::fmt::Display for Hostname {
    #[mutants::skip] // equivalent: trivial forwarder over self.0
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for Hostname {
    #[mutants::skip] // equivalent: trivial forwarder over self.0
    fn as_ref(&self) -> &str {
        &self.0
    }
}

const MAX_SSH_USER_LEN: usize = 32;

fn validate_ssh_user(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("SSH user must not be empty");
    }
    if name.len() > MAX_SSH_USER_LEN {
        bail!(
            "SSH user too long ({} chars, max {MAX_SSH_USER_LEN})",
            name.len()
        );
    }
    for (i, c) in name.chars().enumerate() {
        let ok = if i == 0 {
            matches!(c, 'a'..='z' | '_')
        } else {
            matches!(c, 'a'..='z' | '0'..='9' | '_' | '-')
        };
        if !ok {
            if i == 0 {
                bail!("SSH user must start with [a-z_], got {c:?}");
            }
            bail!("SSH user contains invalid character {c:?} (allowed: a-z, 0-9, '_', '-')");
        }
    }
    Ok(())
}

/// Validated SSH username. Construction enforces the portable POSIX
/// pattern `[a-z_][a-z0-9_-]{0,31}`, so downstream code (SSH addr
/// formatting, SSH config blocks) can use it without re-checking.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SshUser(String);

impl SshUser {
    pub fn new(name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        validate_ssh_user(&name)?;
        Ok(Self(name))
    }
}

impl std::fmt::Display for SshUser {
    #[mutants::skip] // equivalent: trivial forwarder over self.0
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for SshUser {
    #[mutants::skip] // equivalent: trivial forwarder over self.0
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// SSH connection details for reaching a guest VM.
#[derive(Debug, Clone)]
pub struct SshTarget {
    transport: SshTransport,
    user: SshUser,
    key_path: PathBuf,
    host_tools: SshHostToolsConfig,
}

/// Closed set of transports OpenSSH can use to reach a guest.
#[derive(Debug, Clone)]
enum SshTransport {
    Tcp(TcpSshTransport),
    Vsock(FirecrackerVsockTransport),
}

/// TCP endpoint for an SSH transport.
#[derive(Debug, Clone)]
struct TcpSshTransport {
    host: Hostname,
    port: NonZeroU16,
}

/// Firecracker host-initiated vsock endpoint used by OpenSSH's `ProxyCommand`.
#[derive(Debug, Clone)]
struct FirecrackerVsockTransport {
    socket_path: PathBuf,
    guest_port: NonZeroU32,
    proxy_executable: PathBuf,
}

impl FirecrackerVsockTransport {
    fn proxy_command(&self) -> Result<String> {
        fn word(path: &Path, description: &str) -> Result<String> {
            let literal = crate::openssh::literal_path(path, description)?;
            Ok(crate::shell::shell_escape(&literal))
        }

        Ok(format!(
            "{} __vsock-proxy --socket {} --port {}",
            word(&self.proxy_executable, "coop vsock proxy executable")?,
            word(&self.socket_path, "Firecracker vsock socket path")?,
            self.guest_port,
        ))
    }
}

/// OpenSSH client whose transport arguments are being rendered.
///
/// SSH and rsync's SSH transport spell the port option `-p`; SCP spells it
/// `-P`. Keeping that choice typed prevents a caller from selecting the wrong
/// spelling.
#[derive(Debug, Clone, Copy)]
pub(crate) enum SshTransportClient {
    Ssh,
    Scp,
}

// ── SSH session ───────────────────────────────────────────────

/// SSH operations that combine connection details with environment
/// forwarding. Owns both so call sites can construct a session once
/// and pass it around without juggling lifetimes; `SshTarget` and
/// `EnvForward` are cheap to clone (small string buffers).
pub struct SshSession {
    pub target: SshTarget,
    pub env: EnvForward,
}

impl SshTarget {
    /// Construct a target reached directly over TCP.
    pub fn tcp(
        host: Hostname,
        port: NonZeroU16,
        user: SshUser,
        key_path: PathBuf,
        host_tools: SshHostToolsConfig,
    ) -> Self {
        Self {
            transport: SshTransport::Tcp(TcpSshTransport { host, port }),
            user,
            key_path,
            host_tools,
        }
    }

    /// Construct a target reached through Firecracker's base vsock socket.
    pub(crate) fn firecracker_vsock(
        socket_path: PathBuf,
        guest_port: NonZeroU32,
        user: SshUser,
        key_path: PathBuf,
        host_tools: SshHostToolsConfig,
    ) -> Result<Self> {
        let proxy_executable = std::env::current_exe()
            .context("Failed to resolve coop executable for Firecracker vsock ProxyCommand")?;
        Ok(Self {
            transport: SshTransport::Vsock(FirecrackerVsockTransport {
                socket_path,
                guest_port,
                proxy_executable,
            }),
            user,
            key_path,
            host_tools,
        })
    }

    #[cfg(test)]
    pub(crate) fn firecracker_vsock_with_proxy(
        socket_path: PathBuf,
        guest_port: NonZeroU32,
        proxy_executable: PathBuf,
        user: SshUser,
        key_path: PathBuf,
        host_tools: SshHostToolsConfig,
    ) -> Self {
        Self {
            transport: SshTransport::Vsock(FirecrackerVsockTransport {
                socket_path,
                guest_port,
                proxy_executable,
            }),
            user,
            key_path,
            host_tools,
        }
    }

    pub(crate) fn user(&self) -> &SshUser {
        &self.user
    }

    pub(crate) fn key_path(&self) -> &Path {
        &self.key_path
    }

    pub(crate) fn host_tools(&self) -> &SshHostToolsConfig {
        &self.host_tools
    }

    #[cfg(test)]
    pub(crate) fn with_key_path(mut self, key_path: PathBuf) -> Self {
        self.key_path = key_path;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_host_tools(mut self, host_tools: SshHostToolsConfig) -> Self {
        self.host_tools = host_tools;
        self
    }

    /// Options that select how an OpenSSH client reaches the guest.
    pub(crate) fn transport_options(&self, client: SshTransportClient) -> Vec<String> {
        match &self.transport {
            SshTransport::Tcp(tcp) => vec![
                match client {
                    SshTransportClient::Ssh => "-p",
                    SshTransportClient::Scp => "-P",
                }
                .to_string(),
                tcp.port.to_string(),
            ],
            SshTransport::Vsock(_) => Vec::new(),
        }
    }

    /// Proxy option for the selected transport.
    pub(crate) fn proxy_command_option(&self) -> Result<String> {
        match &self.transport {
            SshTransport::Tcp(_) => Ok("ProxyCommand=none".to_string()),
            SshTransport::Vsock(vsock) => Ok(format!("ProxyCommand={}", vsock.proxy_command()?)),
        }
    }

    /// Transport-specific lines for a user-facing SSH config block.
    pub(crate) fn ssh_config_transport(&self) -> Result<String> {
        match &self.transport {
            SshTransport::Tcp(tcp) => Ok(format!(
                "    HostName {}\n    Port {}\n",
                tcp.host, tcp.port
            )),
            SshTransport::Vsock(vsock) => Ok(format!(
                "    HostName coop-vsock\n    ProxyCommand {}\n",
                vsock.proxy_command()?
            )),
        }
    }

    /// Human-readable endpoint used in lifecycle and interactive diagnostics.
    pub(crate) fn connection_description(&self) -> String {
        match &self.transport {
            SshTransport::Tcp(tcp) => format!("{}:{}", tcp.host, tcp.port),
            SshTransport::Vsock(vsock) => {
                format!("vsock:{}:{}", vsock.socket_path.display(), vsock.guest_port)
            }
        }
    }

    /// Check whether the selected transport accepts a connection.
    pub(crate) fn transport_is_reachable(&self, timeout: Duration) -> Result<bool> {
        match &self.transport {
            SshTransport::Tcp(tcp) => {
                let address = format!("{}:{}", tcp.host, tcp.port)
                    .parse()
                    .context("Invalid guest address")?;
                Ok(std::net::TcpStream::connect_timeout(&address, timeout).is_ok())
            }
            SshTransport::Vsock(vsock) => {
                match crate::vsock_proxy::connect(&vsock.socket_path, vsock.guest_port, timeout) {
                    Ok(_) => Ok(true),
                    Err(error) => {
                        if crate::vsock_proxy::permanent_readiness_error(&error) {
                            return Err(error).context("Firecracker vsock readiness failed");
                        }
                        tracing::debug!("Firecracker vsock is not reachable: {error:#}");
                        Ok(false)
                    }
                }
            }
        }
    }

    /// Control socket path for SSH connection multiplexing.
    ///
    /// Uses `XDG_RUNTIME_DIR` (per-user, 0700 on Linux) when available,
    /// falling back to `std::env::temp_dir()` (per-user `$TMPDIR` on
    /// macOS, `/tmp` on Linux).
    ///
    /// The filename is kept short because SSH creates a temp socket
    /// with an 18-char random suffix during setup. macOS limits Unix
    /// domain socket paths to 104 chars, so the full path (including
    /// the temp suffix) must stay under that limit.
    fn control_path(&self) -> PathBuf {
        let dir =
            std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
        // Hash the transport identity to keep the filename short and predictable.
        // 8 hex chars (32 bits) is enough to avoid collisions across
        // the handful of concurrent instances this tool manages.
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        match &self.transport {
            SshTransport::Tcp(tcp) => {
                std::hash::Hash::hash(&(&tcp.host, tcp.port), &mut hasher);
            }
            SshTransport::Vsock(vsock) => {
                std::hash::Hash::hash(
                    &("firecracker-vsock", &vsock.socket_path, vsock.guest_port),
                    &mut hasher,
                );
            }
        }
        let hash = std::hash::Hasher::finish(&hasher);
        // Truncation to 32 bits is intentional — we only need enough
        // uniqueness to distinguish a handful of concurrent instances.
        #[expect(clippy::cast_possible_truncation)]
        let short = hash as u32;
        dir.join(format!("coop-{short:08x}.sock"))
    }

    /// SSH command with connection multiplexing.
    ///
    /// Only used during boot probing (`wait_until_ready`) where rapid
    /// retries benefit from a shared master connection. The master is
    /// torn down after probing to avoid poisoning later connections
    /// that need `SendEnv` for environment forwarding.
    fn ssh_mux_command(&self) -> Result<Command> {
        let mut command = self.ssh_command()?;
        command.args([
            "-o".into(),
            "ControlMaster=auto".into(),
            "-o".into(),
            format!(
                "ControlPath={}",
                crate::openssh::config_path(&self.control_path(), "SSH control socket path")?
            ),
            "-o".into(),
            "ControlPersist=60".into(),
        ]);
        Ok(command)
    }

    fn mux_teardown_command(&self, socket: &Path) -> Result<Command> {
        let mut ssh = self.ssh_command()?;
        let control_arg = format!(
            "ControlPath={}",
            crate::openssh::config_path(socket, "SSH control socket path")?
        );
        ssh.args(["-O", "exit", "-o", &control_arg, "--", &self.addr()]);
        Ok(ssh)
    }

    pub(crate) fn ssh_command(&self) -> Result<Command> {
        crate::openssh::ssh_command(self, crate::openssh::Forwarding::Disabled)
    }

    pub(crate) fn ssh_forward_command(&self) -> Result<Command> {
        crate::openssh::ssh_command(self, crate::openssh::Forwarding::Explicit)
    }

    pub(crate) fn rsync_command(&self) -> Result<Command> {
        crate::openssh::rsync_command(self)
    }

    /// user@host address string.
    pub fn addr(&self) -> String {
        match &self.transport {
            SshTransport::Tcp(tcp) => format!("{}@{}", self.user, tcp.host),
            SshTransport::Vsock(_) => format!("{}@coop-vsock", self.user),
        }
    }

    /// Run a command on the guest via SSH.
    pub fn exec(&self, command: RemoteCommand) -> Result<()> {
        let cmd = command.into_string();
        let status = self
            .ssh_command()?
            .arg("--")
            .arg(self.addr())
            .arg(&cmd)
            .status()
            .context("Failed to run SSH command")?;

        if !status.success() {
            bail!("SSH command failed: {cmd}");
        }
        Ok(())
    }

    /// Execute a guest command with bounded output and a separate deadline.
    /// A timeout kills the local SSH process; the remote command may still
    /// finish, so callers must keep their recovery intent until success.
    #[cfg(not(target_os = "macos"))]
    pub(crate) fn exec_bounded(
        &self,
        command: RemoteCommand,
        deadline: Duration,
    ) -> Result<crate::process_output::BoundedOutput> {
        let mut ssh = self.ssh_command()?;
        ssh.arg("--").arg(self.addr()).arg(command.into_string());
        crate::process_output::run_bounded_tail(
            &mut ssh,
            crate::process_output::CapturePolicy {
                stdout_max: 4096,
                stderr_max: 4096,
                completion: crate::process_output::CompletionPolicy::Deadline(deadline),
            },
        )
        .context("Guest command did not complete; its outcome may be unknown")
    }

    /// Run a command on the guest via SSH, piping `stdin` to the remote shell.
    ///
    /// The bytes are written to ssh's stdin and forwarded to the remote shell.
    /// Use this when the command needs to consume secrets that must not appear
    /// on argv or in the SSH debug log — e.g. tokens read via `read -r VAR`.
    pub fn exec_with_stdin(&self, command: RemoteCommand, stdin: &[u8]) -> Result<()> {
        use std::io::Write as _;
        use std::process::Stdio;
        let cmd = command.into_string();
        let mut child = self
            .ssh_command()?
            .arg("--")
            .arg(self.addr())
            .arg(&cmd)
            .stdin(Stdio::piped())
            .spawn()
            .context("Failed to start SSH command")?;
        let mut child_stdin = child.stdin.take().context("SSH stdin pipe missing")?;
        let write_result = child_stdin.write_all(stdin);
        drop(child_stdin);
        if let Err(error) = write_result {
            let _ = child.kill();
            let reap_result = child.wait();
            return match reap_result {
                Ok(_) => Err(error).context("Failed to write SSH stdin"),
                Err(reap_error) => Err(error).context(format!(
                    "Failed to write SSH stdin; additionally failed to reap SSH child: {reap_error}"
                )),
            };
        }
        let status = child.wait().context("Failed to wait for SSH command")?;
        if !status.success() {
            bail!("SSH command failed: {cmd}");
        }
        Ok(())
    }

    /// Check if a command succeeds on the guest.
    pub fn exec_ok(&self, command: RemoteCommand) -> Result<bool> {
        let command = command.into_string();
        let status = self
            .ssh_command()?
            .arg("--")
            .arg(self.addr())
            .arg(command)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .context("Failed to launch SSH command probe")?;
        Ok(status.success())
    }

    /// Like `exec_ok` but uses connection multiplexing for fast retries.
    fn probe_ok_mux(&self, command: RemoteCommand) -> Result<bool> {
        let command = command.into_string();

        let status = self
            .ssh_mux_command()?
            .arg("--")
            .arg(self.addr())
            .arg(command)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .context("Failed to launch multiplexed SSH readiness probe")?;
        Ok(status.success())
    }

    /// Wait until SSH is ready, retrying with exponential backoff.
    ///
    /// Transport reachability (checked by `wait_for_boot`) does not guarantee
    /// sshd is accepting authentication. This probe retries a trivial
    /// command until it succeeds or the timeout expires.
    ///
    /// Uses a multiplexed connection for fast retries, then tears down
    /// the master so later connections negotiate their own `SendEnv`.
    pub fn wait_until_ready(&self, timeout: Duration) -> Result<()> {
        let start = Instant::now();
        let mut delay = Duration::from_millis(250);
        let max_delay = Duration::from_secs(4);

        tracing::info!("Probing SSH readiness (timeout: {timeout:?})");

        loop {
            if self.probe_ok_mux(RemoteCommand::new().literal("true"))? {
                tracing::info!("SSH is ready");
                self.close_mux();
                return Ok(());
            }

            if start.elapsed() >= timeout {
                self.close_mux();
                bail!(
                    "SSH not ready after {timeout:?} — \
                     sshd may not be running in the guest"
                );
            }

            tracing::debug!("SSH not ready yet, retrying in {delay:?}");
            std::thread::sleep(delay);
            delay = (delay * 2).min(max_delay);
        }
    }

    /// SCP a local file to the guest.
    pub fn scp_to(&self, local: &HostPath, remote: &GuestPath) -> Result<()> {
        let status = crate::openssh::scp_command(self)?
            .arg("--")
            .arg(std::path::absolute(local.as_path()).context("Failed to resolve local SCP path")?)
            .arg(format!("{}:{remote}", self.addr()))
            .status()
            .context("Failed to run scp")?;

        if !status.success() {
            bail!("scp failed: {} -> {remote}", local.as_path().display());
        }
        Ok(())
    }

    /// Copy a local directory to the guest recursively via scp.
    pub fn scp_to_recursive(&self, local: &HostPath, remote: &GuestPath) -> Result<()> {
        let status = crate::openssh::scp_command(self)?
            .arg("-r")
            .arg("--")
            .arg(std::path::absolute(local.as_path()).context("Failed to resolve local SCP path")?)
            .arg(format!("{}:{remote}", self.addr()))
            .status()
            .context("Failed to run scp")?;

        if !status.success() {
            bail!("scp -r failed: {} -> {remote}", local.as_path().display());
        }
        Ok(())
    }

    /// SSH command string for rsync's -e flag.
    ///
    /// Built from the resolved SSH executable and shared transport authority
    /// policy. Every word is validated against rsync's `-e` parser grammar;
    /// paths that cannot be represented unambiguously are rejected.
    pub fn rsync_ssh_cmd(&self) -> Result<String> {
        crate::openssh::rsync_ssh_command(self)
    }

    /// Run a command on the guest via SSH and capture stdout.
    pub fn capture(&self, cmd: &str) -> Result<String> {
        let output = self
            .ssh_command()?
            .arg("--")
            .arg(self.addr())
            .arg(cmd)
            .stderr(std::process::Stdio::null())
            .output()
            .context("Failed to run SSH command")?;

        if !output.status.success() {
            bail!("SSH command failed: {cmd}");
        }
        String::from_utf8(output.stdout).context("SSH output is not valid UTF-8")
    }

    /// Tear down the SSH control master connection.
    ///
    /// Best-effort: logs failures but never errors. Safe to call
    /// even if no master is running.
    fn close_mux(&self) {
        let sock = self.control_path();
        if !sock.exists() {
            return;
        }
        tracing::debug!("Closing SSH control master at {}", sock.display());
        let result = self.mux_teardown_command(&sock).and_then(|mut ssh| {
            ssh.stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .context("Failed to launch SSH control request")
        });
        match result {
            Ok(s) if s.success() => {
                tracing::debug!("Closed SSH control master");
            }
            Ok(s) => {
                tracing::debug!("ssh -O exit exited with {s}");
            }
            Err(e) => {
                tracing::debug!("Failed to close SSH control master: {e}");
            }
        }
    }
}

impl SshSession {
    /// Build every environment-bearing SSH launch through the same boundary.
    pub fn command(&self, options: &[String], remote: &str) -> Result<Command> {
        let mut ssh = self.target.ssh_command()?;
        let remote = self.env.wrap_command(&mut ssh, remote)?;
        ssh.args(options)
            .arg("--")
            .arg(self.target.addr())
            .arg(remote);
        Ok(ssh)
    }

    /// Run a command on the guest via SSH with env forwarding.
    pub fn exec(&self, command: RemoteCommand) -> Result<()> {
        let cmd = command.into_string();
        let status = self
            .command(&[], &cmd)?
            .status()
            .context("Failed to run SSH command")?;

        if !status.success() {
            bail!("SSH command failed: {cmd}");
        }
        Ok(())
    }
}

// ── Resource usage ────────────────────────────────────────────

/// Runtime resource usage gathered from a running guest VM.
#[derive(serde::Serialize)]
pub struct ResourceUsage {
    /// 1-minute load average.
    pub load_1m: f64,
    /// Memory used in MiB.
    pub mem_used_mib: u64,
    /// Total memory in MiB.
    pub mem_total_mib: u64,
    /// Disk used in MiB on root filesystem.
    pub disk_used_mib: u64,
    /// Total disk in MiB on root filesystem.
    pub disk_total_mib: u64,
}

impl std::fmt::Display for ResourceUsage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mem_pct = self.memory_percent();
        let disk_pct = self.disk_percent();
        write!(
            f,
            "Load: {:.2}  Mem: {}/{} MiB ({mem_pct}%)  \
             Disk: {}/{} MiB ({disk_pct}%)",
            self.load_1m,
            self.mem_used_mib,
            self.mem_total_mib,
            self.disk_used_mib,
            self.disk_total_mib,
        )
    }
}

impl ResourceUsage {
    pub(crate) fn memory_percent(&self) -> u64 {
        if self.mem_total_mib > 0 {
            self.mem_used_mib * 100 / self.mem_total_mib
        } else {
            0
        }
    }

    pub(crate) fn disk_percent(&self) -> u64 {
        if self.disk_total_mib > 0 {
            self.disk_used_mib * 100 / self.disk_total_mib
        } else {
            0
        }
    }
}

/// Query resource usage from a running guest via SSH.
///
/// Runs a single compound command to gather load average, memory,
/// and disk usage from `/proc` and `df`. Returns `None` if the
/// query fails (e.g. SSH not reachable).
pub fn query_resource_usage(target: &SshTarget) -> Option<ResourceUsage> {
    let cmd = "cat /proc/loadavg; cat /proc/meminfo; df -m /";
    let output = target.capture(cmd).ok()?;
    Some(parse_resource_usage(&output))
}

fn parse_resource_usage(output: &str) -> ResourceUsage {
    let mut load_1m = 0.0;
    let mut mem_total_kib: u64 = 0;
    let mut mem_available_kib: u64 = 0;
    let mut disk_used_mib: u64 = 0;
    let mut disk_total_mib: u64 = 0;

    for line in output.lines() {
        // /proc/loadavg: "0.12 0.08 0.03 1/42 1234"
        if let Some(first) = line.split_whitespace().next()
            && load_1m == 0.0
            && let Ok(v) = first.parse::<f64>()
        {
            load_1m = v;
            continue;
        }

        // /proc/meminfo: "MemTotal:       2048000 kB"
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            if let Some(val) = parse_meminfo_kib(rest) {
                mem_total_kib = val;
            }
        } else if let Some(rest) = line.strip_prefix("MemAvailable:")
            && let Some(val) = parse_meminfo_kib(rest)
        {
            mem_available_kib = val;
        }

        // df -m output: "/dev/vda1  20480  3200  16000  17% /"
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() >= 4
            && let (Ok(total), Ok(used)) = (fields[1].parse::<u64>(), fields[2].parse::<u64>())
            && fields.last().is_some_and(|f| f.starts_with('/'))
        {
            disk_total_mib = total;
            disk_used_mib = used;
        }
    }

    let mem_total_mib = mem_total_kib / 1024;
    let mem_used_mib = mem_total_kib.saturating_sub(mem_available_kib) / 1024;

    ResourceUsage {
        load_1m,
        mem_used_mib,
        mem_total_mib,
        disk_used_mib,
        disk_total_mib,
    }
}

fn parse_meminfo_kib(value: &str) -> Option<u64> {
    value.split_whitespace().next()?.parse::<u64>().ok()
}

// ── Backend trait ──────────────────────────────────────────────

/// Environmental preconditions for booting: the path-existence checks in
/// [`CoopConfig::validate`], run at the boot choke point on the freshest
/// filesystem state.
///
/// Every backend boot entry (`setup`, `create_and_start`, `start_existing`)
/// calls this before backend setup or boot work, so the check is unforgettable
/// and sees the world as it is at boot time rather than trusting a witness
/// minted earlier. Setup first rejects backend-unsupported explicit inputs.
/// Warnings are dropped here; they are surfaced once at the handler via
/// [`CoopConfig::validate_and_warn`].
#[cfg(test)]
pub fn boot_preflight(cfg: &CoopConfig) -> Result<()> {
    boot_preflight_for_agents(cfg, &crate::agents::AgentSet::default())
}

pub fn boot_preflight_for_agents(cfg: &CoopConfig, agents: &crate::agents::AgentSet) -> Result<()> {
    #[cfg(not(target_os = "macos"))]
    crate::firecracker_install::require_managed_path(&cfg.firecracker_bin)?;
    cfg.validate_for_agents(agents).map(drop)
}

fn setup_preflight(
    cfg: &CoopConfig,
    opts: &SetupOptions,
    explicit_inputs: ExplicitSetupInputSupport,
) -> Result<()> {
    crate::setup::validate_explicit_setup_inputs(
        explicit_inputs,
        &opts.extra_packages,
        opts.post_install.as_ref(),
    )?;
    let agents = crate::setup::preflight_setup_agent_selection(cfg, opts)?;
    boot_preflight_for_agents(cfg, &agents)
}

/// VM backend for managing guest lifecycle.
///
/// Two impls: `FirecrackerBackend` (Linux) and `LimaBackend` (macOS).
/// The `PlatformBackend` type alias selects the correct one at compile
/// time via `#[cfg]`.
pub trait VmBackend: std::fmt::Display {
    /// Whether this backend can enforce Firecracker's persisted network mode.
    fn supports_firecracker_network_mode(&self) -> bool {
        false
    }
    fn setup(&self, cfg: &CoopConfig, opts: &SetupOptions) -> Result<()>;
    /// Reject an image that cannot satisfy the control transport which would
    /// be persisted for a new or restored instance. Backends without an
    /// image-level control dependency need no additional validation.
    fn validate_image_control(
        &self,
        cfg: &CoopConfig,
        image: &ImageName,
        _mode: FirecrackerControlMode,
    ) -> Result<()> {
        crate::setup::validate_image_publication(cfg, image)
    }
    fn create_and_start(
        &self,
        cfg: &CoopConfig,
        inst: &Instance,
        disk_gib: Option<crate::config::GiB>,
        mounts: &[crate::config::Mount],
    ) -> Result<()>;
    fn start_existing(&self, cfg: &CoopConfig, inst: &Instance) -> Result<()>;
    /// Start an instance while retaining the operation lock represented by
    /// `stopped`. This is used by compound stopped-only transitions so no
    /// concurrent lifecycle command can enter between persistence and boot.
    fn start_confirmed_stopped(
        &self,
        cfg: &CoopConfig,
        stopped: StoppedInstance,
    ) -> Result<InstanceOperationGuard>;
    /// Stop an instance observed running at the preceding probe and return it
    /// with the operation lock held once the backend confirms it has exited.
    /// The outcome reports whether the lock-protected probe still found it
    /// running, so compound transitions do not act on the stale first probe.
    fn stop(
        &self,
        cfg: &CoopConfig,
        running: RunningInstance,
    ) -> Result<(StoppedInstance, StopOutcome)>;
    /// Stop a VM started for a resize while retaining the operation lock.
    /// No user forwards or agent bootstrap were installed on this boot.
    fn stop_started_with_guard(
        &self,
        cfg: &CoopConfig,
        inst: &Instance,
        operation: InstanceOperationGuard,
    ) -> Result<StoppedInstance>;
    /// Finish backend cleanup for a confirmed-stopped instance.
    /// Lima has no host TAP; Firecracker deletes it while the operation lock
    /// carried by `stopped` prevents a concurrent restart.
    fn cleanup_stopped(&self, _cfg: &CoopConfig, _stopped: &StoppedInstance) -> Result<()> {
        Ok(())
    }
    fn destroy_instance(&self, cfg: &CoopConfig, inst: &Instance) -> Result<()>;
    fn destroy_shared(&self, cfg: &CoopConfig);
    fn destroy_image(&self, cfg: &CoopConfig, image: &ImageName) -> Result<()>;
    /// Resize a stopped instance's disk. The [`StoppedInstance`] holds the
    /// operation lock from the state probe through this mutation.
    fn resize_disk(
        &self,
        cfg: &CoopConfig,
        stopped: &StoppedInstance,
        new_size: crate::config::GiB,
    ) -> Result<()>;
    /// Change a stopped instance's memory and/or vCPU count. At least one
    /// of `mem`/`vcpus` is `Some` (the caller enforces this). The new
    /// value is written to the backend's authoritative artifact — the
    /// per-instance Firecracker JSON or the Lima `lima.yaml` — so it
    /// survives restarts rather than being reset from the global config.
    ///
    /// Firecracker writes the JSON atomically and does not boot the VM;
    /// Lima must `limactl start` to validate and apply the new spec. A failed
    /// start restores the previous configuration only after the backend
    /// confirms the instance is stopped. When
    /// `start_after` is true the instance is left running; otherwise it
    /// ends stopped (Lima stops it again after the validation boot).
    /// Consumes the [`StoppedInstance`] because applying the change may boot
    /// the VM. The returned guard retains the operation lock without claiming
    /// the instance is still stopped.
    fn set_machine_resources(
        &self,
        cfg: &CoopConfig,
        stopped: StoppedInstance,
        mem: Option<VmMemory>,
        vcpus: Option<NonZeroU8>,
        start_after: bool,
    ) -> Result<InstanceOperationGuard>;
    /// Save a stopped instance's filesystem and matching metadata as image
    /// `image`. Takes a [`StoppedInstance`] observation and lock through
    /// publication. Overwriting an existing image is the caller's decision,
    /// gated before this call.
    fn commit_disk(
        &self,
        cfg: &CoopConfig,
        stopped: &StoppedInstance,
        image: &ImageName,
        metadata: &crate::setup::TemplateConfig,
    ) -> Result<()>;
    /// Record capabilities that this backend re-established in the committed
    /// disk before its metadata is published.
    fn prepare_committed_image_metadata(&self, _metadata: &mut crate::setup::TemplateConfig) {}
    /// Replace a stopped instance's disk with image `image`'s template,
    /// leaving the instance otherwise intact. The dual of
    /// [`Self::commit_disk`]; like it, gated on a [`StoppedInstance`].
    fn restore_disk(
        &self,
        cfg: &CoopConfig,
        stopped: &StoppedInstance,
        image: &ImageName,
    ) -> Result<()>;
    fn is_running(&self, inst: &Instance) -> bool;
    /// Point-in-time observations for list output, in input order.
    /// Never use these observations to authorize lifecycle operations.
    fn list_running(&self, instances: &[Instance]) -> Vec<bool> {
        instances.iter().map(|inst| self.is_running(inst)).collect()
    }
    /// Fallible batch probe for decisions that require every instance's state
    /// to be known. Unlike `list_running`, an uncertain state cannot select a
    /// different instance by omission.
    fn probe_running_states(&self, instances: &[Instance]) -> Result<Vec<bool>>;
    /// Probe the live state of `inst`, returning a `RunningInstance`
    /// when it is up. Call sites that need to operate on a running VM
    /// should ask via this method rather than open-coding the check; on Lima,
    /// unnamed status uses [`Self::visit_running_for_status`] to share one inventory.
    ///
    /// The two failure modes are kept distinct so callers probe once
    /// and never conflate them: `Ok(None)` means the instance is
    /// confirmed *not running*, while `Err` means the probe itself
    /// failed (e.g. `limactl list` errored, or the SSH target could
    /// not be built for a VM that *is* running). The `Instance` is
    /// consumed; callers that need it in the not-running branch can
    /// clone before calling.
    fn as_running(&self, cfg: &CoopConfig, inst: Instance) -> Result<Option<RunningInstance>>;
    /// Visit instances for an unnamed status report in input order. Lima can
    /// share one inventory while retaining the stopped/uncertain distinction.
    /// Pass individual probe errors to the visitor. Inventory and visitor
    /// errors still abort the report.
    fn visit_running_for_status(
        &self,
        cfg: &CoopConfig,
        instances: &[Instance],
        visit: &mut dyn FnMut(usize, Result<Option<RunningInstance>>) -> Result<()>,
    ) -> Result<()> {
        for (index, inst) in instances.iter().enumerate() {
            visit(index, self.as_running(cfg, inst.clone()))?;
        }
        Ok(())
    }
    /// Probe the live state of `inst` and return a [`StoppedInstance`]
    /// only when it is confirmed stopped. The dual of [`Self::as_running`] — used
    /// to gate operations (like `resize_disk`) that require the VM to
    /// be stopped. Returns `Err` for running, absent, unknown, or failed probes.
    fn as_stopped(&self, inst: Instance) -> Result<StoppedInstance>;
    /// Probe and render a named human status report. `None` means the instance
    /// is confirmed stopped; an uncertain state remains an error. Lima shares
    /// one inventory entry between the state probe and report construction.
    fn status_named(&self, cfg: &CoopConfig, inst: &Instance) -> Result<Option<String>>;
    /// Stream logs from a running instance.
    ///
    /// Takes `&RunningInstance` so the running precondition is part
    /// of the signature — Firecracker's log streaming asserts the
    /// PID is alive, and `--follow` only makes sense while the VM
    /// is producing new output.
    fn stream_logs(&self, cfg: &CoopConfig, running: &RunningInstance, mode: LogMode)
    -> Result<()>;
    /// Show a bounded snapshot after a confirmed stop. Following a stopped VM
    /// has no meaning, so this path has no `LogMode` parameter.
    fn snapshot_stopped_logs(&self, _inst: &Instance) -> Result<()> {
        bail!("This VM is stopped and has no saved logs; run `coop logs` while it is running")
    }
    fn ssh_target(&self, cfg: &CoopConfig, inst: &Instance) -> Result<SshTarget>;
    fn disk_path(&self, inst: &Instance) -> Result<PathBuf>;
    /// The address the guest uses to reach a server running on the host,
    /// for rewriting local-model endpoints (see
    /// [`crate::network::rewrite_host_url`]). Firecracker guests route
    /// through the TAP gateway (`network.host_ip`); Lima injects
    /// `host.lima.internal`.
    fn guest_host_address(&self, network: &NetworkConfig) -> String;
    /// Whether mounts use live filesystem sharing (Lima/virtiofs)
    /// vs one-time sync (Firecracker/rsync).
    fn mounts_are_live(&self) -> bool;
    /// Whether `image` has its backend-specific build artifacts on disk.
    ///
    /// On Firecracker this means the template rootfs (`rootfs-template.ext4`).
    /// On Lima it means both the base disk (`lima-base.img`) and the start
    /// template (`lima-template.yaml`).
    fn image_is_built(&self, cfg: &CoopConfig, image: &ImageName) -> bool;
}

// ── Firecracker backend ───────────────────────────────────────

#[cfg(not(target_os = "macos"))]
pub struct FirecrackerBackend;

#[cfg(not(target_os = "macos"))]
impl FirecrackerBackend {
    pub fn new() -> Self {
        Self
    }
}

#[cfg(not(target_os = "macos"))]
impl std::fmt::Display for FirecrackerBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("firecracker")
    }
}

#[cfg(not(target_os = "macos"))]
fn start_firecracker_existing(cfg: &CoopConfig, inst: &Instance) -> Result<()> {
    if inst.probe_liveness()? {
        bail!("Instance '{}' is already running", inst.name);
    }
    boot_preflight_for_agents(cfg, &inst.agents()?)?;
    crate::firecracker_install::configured_firecracker(&cfg.firecracker_bin)?;
    crate::firecracker_service::require_system_manager()?;
    crate::firecracker_jail::require_jail_tools()?;
    crate::firecracker_runtime::ensure_jailed(inst)?;
    let vm = crate::vm::FirecrackerVm::new(cfg, inst);
    vm.configure()?;
    if inst.firecracker_network() == FirecrackerNetworkMode::Open {
        crate::network::setup_tap(&cfg.network, inst)?;
    }
    start_firecracker_with_cleanup(cfg, inst, vm)
}

#[cfg(not(target_os = "macos"))]
fn start_firecracker_with_cleanup(
    cfg: &CoopConfig,
    inst: &Instance,
    vm: crate::vm::FirecrackerVm<'_, crate::vm::Configured>,
) -> Result<()> {
    crate::agent_boot_state::AgentBootState::Disabled.save(inst)?;
    let result = vm
        .start()
        .and_then(|running| running.wait_for_boot())
        .and_then(|()| crate::disk_growth::complete_if_pending(cfg, inst));
    let Err(error) = result else { return Ok(()) };
    match inst.probe_liveness() {
        Ok(false) => {
            let runtime = crate::vm::cleanup_runtime_paths(inst)
                .and_then(|()| crate::firecracker_jail::cleanup_stopped(inst));
            let network = crate::network::teardown_tap(&cfg.network, inst);
            match (runtime, network) {
                (Ok(()), Ok(())) => Err(error.context("Firecracker is confirmed stopped")),
                (Err(cleanup), Ok(())) | (Ok(()), Err(cleanup)) => {
                    Err(error.context(format!("Stopped Firecracker cleanup failed: {cleanup:#}")))
                }
                (Err(runtime), Err(network)) => Err(error.context(format!(
                    "Stopped Firecracker runtime and TAP cleanup failed: {runtime:#}; {network:#}"
                ))),
            }
        }
        Ok(true) => Err(error.context(
            "Firecracker service remains running; inspect it before stopping or retrying",
        )),
        Err(probe) => Err(error.context(format!(
            "Firecracker process state is uncertain ({probe:#}); PID, sockets, TAP, and disk retained"
        ))),
    }
}

/// A failed readiness wait does not prove the VM stopped. Only roll back a
/// machine spec after a fresh liveness probe confirms that it is stopped.
#[cfg(not(target_os = "macos"))]
fn recover_firecracker_machine_start(
    name: &str,
    start_error: anyhow::Error,
    state: Result<bool>,
    rollback: impl FnOnce() -> Result<()>,
) -> anyhow::Error {
    match state {
        Ok(true) => start_error.context(format!(
            "Instance '{name}' started but did not become ready. It is still running with the \
             resized machine resources; inspect it with `coop status {name}` and stop it \
             before retrying the resize",
        )),
        Ok(false) => match rollback() {
            Ok(()) => start_error.context(format!(
                "Instance '{name}' is stopped; restored its previous machine resources \
                 after the failed start",
            )),
            Err(revert) => start_error.context(format!(
                "Instance '{name}' is stopped, but restoring its previous machine \
                 resources failed: {revert:#}. Inspect its machine config before retrying",
            )),
        },
        Err(probe) => start_error.context(format!(
            "Could not determine whether instance '{name}' is running after the failed \
             start: {probe:#}. Its resized machine resources remain configured; inspect \
             the instance before retrying",
        )),
    }
}

/// Build the legacy Linux/Firecracker TCP control transport.
///
/// This serves untagged and `legacy_tcp` Firecracker instances and can be
/// removed when the supported compatibility window excludes both forms. Lima
/// continues through its own TCP constructor because its host, port, and
/// lifecycle assumptions differ.
pub(crate) fn legacy_firecracker_tcp_target(
    cfg: &CoopConfig,
    inst: &Instance,
) -> Result<SshTarget> {
    let guest_user = persisted_instance_guest_user(cfg, inst)?;
    Ok(SshTarget::tcp(
        Hostname::from(inst.guest_ip()),
        cfg.ssh_port,
        SshUser::new(guest_user.as_str())?,
        std::path::absolute(cfg.ssh_key_path())?,
        cfg.ssh.host_tools.clone(),
    ))
}

/// Derive the runtime SSH target from an instance's persisted control mode.
pub(crate) fn firecracker_ssh_target(cfg: &CoopConfig, inst: &Instance) -> Result<SshTarget> {
    match inst.firecracker_control() {
        FirecrackerControlMode::LegacyTcp => legacy_firecracker_tcp_target(cfg, inst),
        FirecrackerControlMode::Vsock | FirecrackerControlMode::VsockIsolated => {
            let guest_user = persisted_instance_guest_user(cfg, inst)?;
            let guest_port =
                NonZeroU32::new(22).context("fixed SSH vsock port must be non-zero")?;
            SshTarget::firecracker_vsock(
                inst.vsock_path(),
                guest_port,
                SshUser::new(guest_user.as_str())?,
                std::path::absolute(cfg.ssh_key_path())?,
                cfg.ssh.host_tools.clone(),
            )
        }
    }
}

#[cfg(not(target_os = "macos"))]
impl VmBackend for FirecrackerBackend {
    fn supports_firecracker_network_mode(&self) -> bool {
        true
    }

    fn setup(&self, cfg: &CoopConfig, opts: &SetupOptions) -> Result<()> {
        setup_preflight(cfg, opts, ExplicitSetupInputSupport::Supported)?;
        crate::setup::run(cfg, opts)
    }

    fn validate_image_control(
        &self,
        cfg: &CoopConfig,
        image: &ImageName,
        mode: FirecrackerControlMode,
    ) -> Result<()> {
        crate::setup::validate_image_publication(cfg, image)?;
        if mode == FirecrackerControlMode::LegacyTcp {
            return Ok(());
        }

        let metadata = crate::setup::TemplateConfig::load_for(cfg, image).with_context(|| {
            format!(
                "Cannot verify that image '{image}' supports Firecracker vsock control. \
                 A base image can be rebuilt with `coop setup --image {image} --rebuild`; \
                 rebuilding a committed checkpoint discards its contents"
            )
        })?;
        if !metadata
            .capabilities
            .contains(&crate::setup::ImageCapability::FirecrackerVsockSsh)
        {
            bail!(
                "Image '{image}' does not contain the Firecracker vsock SSH listener required by \
                 `[vm].firecracker_control = \"vsock\"`. A base image can be rebuilt with \
                 `coop setup --image {image} --rebuild`; rebuilding a committed checkpoint \
                 discards its contents"
            );
        }
        Ok(())
    }

    fn create_and_start(
        &self,
        cfg: &CoopConfig,
        inst: &Instance,
        disk_gib: Option<crate::config::GiB>,
        mounts: &[crate::config::Mount],
    ) -> Result<()> {
        let _operation = lock_instance_operation(inst)?;
        if inst.probe_liveness()? {
            bail!("Instance '{}' is already running", inst.name);
        }
        boot_preflight_for_agents(cfg, &inst.agents()?)?;
        crate::firecracker_install::configured_firecracker(&cfg.firecracker_bin)?;
        crate::firecracker_service::require_system_manager()?;
        crate::firecracker_jail::require_jail_tools()?;
        crate::config::validate_firecracker_modes(
            inst.firecracker_control(),
            inst.firecracker_network(),
        )?;
        self.validate_image_control(cfg, &inst.image, inst.firecracker_control())?;
        // Mounts are handled after boot via rsync (not virtiofs).
        // Validation already happened in Mount::parse().
        let _ = mounts;
        crate::setup::create_instance(cfg, inst, disk_gib)?;
        let vm = crate::vm::FirecrackerVm::new(cfg, inst);
        vm.configure()?;
        if inst.firecracker_network() == FirecrackerNetworkMode::Open {
            crate::network::setup_tap(&cfg.network, inst)?;
        }
        start_firecracker_with_cleanup(cfg, inst, vm)
    }

    fn start_existing(&self, cfg: &CoopConfig, inst: &Instance) -> Result<()> {
        crate::restore_intent::ensure_contract_ready(inst)?;
        let _operation = lock_instance_operation(inst)?;
        crate::config::validate_firecracker_modes(
            inst.firecracker_control(),
            inst.firecracker_network(),
        )?;
        self.validate_image_control(cfg, &inst.image, inst.firecracker_control())?;
        start_firecracker_existing(cfg, inst)
    }

    fn start_confirmed_stopped(
        &self,
        cfg: &CoopConfig,
        stopped: StoppedInstance,
    ) -> Result<InstanceOperationGuard> {
        let inst = stopped.instance();
        crate::restore_intent::ensure_contract_ready(inst)?;
        crate::config::validate_firecracker_modes(
            inst.firecracker_control(),
            inst.firecracker_network(),
        )?;
        self.validate_image_control(cfg, &inst.image, inst.firecracker_control())?;
        start_firecracker_existing(cfg, inst)?;
        Ok(stopped.into_operation_guard())
    }

    fn stop(
        &self,
        cfg: &CoopConfig,
        running: RunningInstance,
    ) -> Result<(StoppedInstance, StopOutcome)> {
        let (inst, _target) = running.into_parts();
        let operation = lock_instance_operation(&inst)?;
        crate::model_apply::cancel(&inst)?;
        crate::web_editor::stop(&inst)?;
        let outcome = if inst.probe_liveness()? {
            let vm = crate::vm::FirecrackerVm::from_running_unchecked(cfg, &inst);
            vm.stop()?;
            StopOutcome::StoppedRunning
        } else {
            StopOutcome::AlreadyStopped
        };
        Ok((StoppedInstance::new(inst, operation), outcome))
    }

    fn stop_started_with_guard(
        &self,
        cfg: &CoopConfig,
        inst: &Instance,
        operation: InstanceOperationGuard,
    ) -> Result<StoppedInstance> {
        crate::model_apply::cancel(inst)?;
        crate::web_editor::stop(inst)?;
        if inst.probe_liveness()? {
            crate::vm::FirecrackerVm::from_running_unchecked(cfg, inst).stop()?;
        }
        Ok(operation.into_stopped(inst.clone()))
    }

    fn cleanup_stopped(&self, cfg: &CoopConfig, stopped: &StoppedInstance) -> Result<()> {
        let runtime = crate::vm::cleanup_runtime_paths(stopped.instance())
            .and_then(|()| crate::firecracker_jail::cleanup_stopped(stopped.instance()));
        let network = crate::network::teardown_tap(&cfg.network, stopped.instance());
        match (runtime, network) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
            (Err(runtime), Err(network)) => Err(runtime.context(format!(
                "Firecracker network teardown also failed: {network:#}"
            ))),
        }
    }

    fn destroy_instance(&self, cfg: &CoopConfig, inst: &Instance) -> Result<()> {
        let _operation = lock_instance_operation(inst)?;
        crate::model_apply::cancel(inst)?;
        crate::proxy::stop_checked(inst)?;
        let _selection = crate::github_assignment::lock_selection(inst)?;
        if inst.probe_liveness()? {
            crate::web_editor::stop(inst)?;
            let vm = crate::vm::FirecrackerVm::from_running_unchecked(cfg, inst);
            vm.stop()?;
        }
        crate::vm::cleanup_runtime_paths(inst)?;
        crate::firecracker_jail::cleanup_stopped(inst)?;
        crate::network::teardown_tap(&cfg.network, inst)?;
        if inst.dir.exists() {
            // A failed patch-time unmount must not let rm descend into the
            // guest filesystem or unlink its still-mounted backing file.
            crate::privileged_disk::ensure_disk_unmounted(&inst.rootfs_path())?;
            Cmd::new("rm")
                .args(["-rf", "--"])
                .arg(&inst.dir)
                .sudo()
                .run()
                .context("Cannot remove destroyed Firecracker instance data")?;
        }
        crate::firecracker_jail::release_identity(inst)?;
        Ok(())
    }

    fn destroy_shared(&self, cfg: &CoopConfig) {
        let images_dir = cfg.images_dir();
        if images_dir.exists()
            && let Err(e) = Cmd::new("rm")
                .args(["-rf", "--"])
                .arg(&images_dir)
                .sudo()
                .run()
        {
            tracing::debug!("Failed to remove images dir (non-fatal): {e}");
        }

        crate::network::teardown_all(&cfg.network);
        tracing::info!("Removing kernel and legacy data-directory Firecracker binaries");
        for path in [
            cfg.vm.kernel_path.to_path_buf(),
            cfg.data_dir.join("firecracker"),
            cfg.data_dir.join("jailer"),
        ] {
            if path.exists()
                && let Err(e) = Cmd::new("rm").arg("-f").arg("--").arg(&path).sudo().run()
            {
                tracing::debug!("Failed to remove {} (non-fatal): {e}", path.display());
            }
        }
    }

    fn destroy_image(&self, cfg: &CoopConfig, image: &ImageName) -> Result<()> {
        let dir = cfg.image_dir(image);
        if !dir.exists() {
            bail!("Image '{image}' does not exist");
        }
        Cmd::new("rm")
            .args(["-rf", "--"])
            .arg(&dir)
            .sudo()
            .run()
            .with_context(|| format!("Failed to remove image dir {}", dir.display()))?;
        tracing::info!("Removed image '{image}'");
        Ok(())
    }

    fn resize_disk(
        &self,
        cfg: &CoopConfig,
        stopped: &StoppedInstance,
        new_size: crate::config::GiB,
    ) -> Result<()> {
        let _ = cfg;
        crate::setup::resize_rootfs(stopped, new_size)
    }

    fn set_machine_resources(
        &self,
        cfg: &CoopConfig,
        stopped: StoppedInstance,
        mem: Option<VmMemory>,
        vcpus: Option<NonZeroU8>,
        start_after: bool,
    ) -> Result<InstanceOperationGuard> {
        let inst = stopped.instance();
        // Snapshot the prior spec so a failed validation boot can be rolled
        // back once the VM is confirmed stopped. Otherwise `configure()`
        // would re-read the rejected value on every subsequent `coop start`.
        let previous = crate::vm::machine_resources(inst)?;
        crate::vm::set_machine_resources(inst, mem.map(VmMemory::get), vcpus)?;
        if start_after && let Err(start_error) = start_firecracker_existing(cfg, inst) {
            return Err(recover_firecracker_machine_start(
                inst.name.as_str(),
                start_error,
                inst.probe_liveness(),
                || crate::vm::set_machine_resources(inst, Some(previous.0), Some(previous.1)),
            ));
        }
        Ok(stopped.into_operation_guard())
    }

    fn commit_disk(
        &self,
        cfg: &CoopConfig,
        stopped: &StoppedInstance,
        image: &ImageName,
        metadata: &crate::setup::TemplateConfig,
    ) -> Result<()> {
        crate::setup::commit_instance_rootfs(cfg, stopped.instance(), image, metadata)
    }

    fn prepare_committed_image_metadata(&self, metadata: &mut crate::setup::TemplateConfig) {
        metadata
            .capabilities
            .insert(crate::setup::ImageCapability::FirecrackerVsockSsh);
    }

    fn restore_disk(
        &self,
        cfg: &CoopConfig,
        stopped: &StoppedInstance,
        image: &ImageName,
    ) -> Result<()> {
        crate::setup::restore_instance_rootfs(cfg, stopped.instance(), image)
    }

    fn is_running(&self, inst: &Instance) -> bool {
        inst.is_running()
    }

    fn probe_running_states(&self, instances: &[Instance]) -> Result<Vec<bool>> {
        instances.iter().map(Instance::probe_liveness).collect()
    }

    fn as_running(&self, cfg: &CoopConfig, inst: Instance) -> Result<Option<RunningInstance>> {
        if !inst.probe_liveness()? {
            return Ok(None);
        }
        let target = self.ssh_target(cfg, &inst)?;
        Ok(Some(RunningInstance::new(inst, target)))
    }

    fn as_stopped(&self, inst: Instance) -> Result<StoppedInstance> {
        let lock = lock_instance_operation(&inst)?;
        if inst.probe_liveness()? {
            bail!(
                "Instance '{}' is running — stop it first with \
                 `coop stop {}`",
                inst.name,
                inst.name,
            );
        }
        crate::web_editor::stop(&inst)?;
        Ok(StoppedInstance::new(inst, lock))
    }

    fn status_named(&self, cfg: &CoopConfig, inst: &Instance) -> Result<Option<String>> {
        let Some(running) = self.as_running(cfg, inst.clone())? else {
            return Ok(None);
        };
        let vm = crate::vm::FirecrackerVm::from_running_unchecked(cfg, running.instance());
        vm.status().map(Some)
    }

    fn stream_logs(
        &self,
        cfg: &CoopConfig,
        running: &RunningInstance,
        mode: LogMode,
    ) -> Result<()> {
        let vm = crate::vm::FirecrackerVm::from_running_unchecked(cfg, running.instance());
        vm.stream_logs(mode)
    }

    fn snapshot_stopped_logs(&self, inst: &Instance) -> Result<()> {
        let _operation = lock_instance_operation(inst)?;
        if inst.probe_liveness()? {
            bail!(
                "Instance '{}' started while reading its saved logs; retry `coop logs`",
                inst.name
            );
        }
        crate::firecracker_jail::snapshot_stopped_log(inst)
    }

    fn ssh_target(&self, cfg: &CoopConfig, inst: &Instance) -> Result<SshTarget> {
        firecracker_ssh_target(cfg, inst)
    }

    fn disk_path(&self, inst: &Instance) -> Result<PathBuf> {
        Ok(inst.rootfs_path())
    }

    fn guest_host_address(&self, network: &NetworkConfig) -> String {
        // The guest's default gateway is the bridge's host IP.
        network.host_ip.to_string()
    }

    fn mounts_are_live(&self) -> bool {
        false
    }

    fn image_is_built(&self, cfg: &CoopConfig, image: &ImageName) -> bool {
        cfg.template_path_for(image).exists()
    }
}

// ── Lima backend ──────────────────────────────────────────────

#[cfg(any(target_os = "macos", test))]
pub struct LimaBackend;

#[cfg(any(target_os = "macos", test))]
impl LimaBackend {
    pub fn new() -> Self {
        Self
    }
}

#[cfg(any(target_os = "macos", test))]
impl std::fmt::Display for LimaBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("lima")
    }
}

#[cfg(any(target_os = "macos", test))]
impl VmBackend for LimaBackend {
    fn setup(&self, cfg: &CoopConfig, opts: &SetupOptions) -> Result<()> {
        setup_preflight(cfg, opts, ExplicitSetupInputSupport::UnsupportedByLima)?;
        crate::lima::setup(cfg, opts)
    }

    fn create_and_start(
        &self,
        cfg: &CoopConfig,
        inst: &Instance,
        disk_gib: Option<crate::config::GiB>,
        mounts: &[crate::config::Mount],
    ) -> Result<()> {
        let _operation = lock_instance_operation(inst)?;
        boot_preflight_for_agents(cfg, &inst.agents()?)?;
        crate::agent_boot_state::AgentBootState::Disabled.save(inst)?;
        crate::lima::create_and_start(cfg, inst, disk_gib, mounts)
    }

    fn start_existing(&self, cfg: &CoopConfig, inst: &Instance) -> Result<()> {
        crate::restore_intent::ensure_contract_ready(inst)?;
        let _operation = lock_instance_operation(inst)?;
        boot_preflight_for_agents(cfg, &inst.agents()?)?;
        crate::agent_boot_state::AgentBootState::Disabled.save(inst)?;
        crate::lima::start_existing(cfg, inst)
    }

    fn start_confirmed_stopped(
        &self,
        cfg: &CoopConfig,
        stopped: StoppedInstance,
    ) -> Result<InstanceOperationGuard> {
        crate::restore_intent::ensure_contract_ready(stopped.instance())?;
        boot_preflight_for_agents(cfg, &stopped.instance().agents()?)?;
        crate::agent_boot_state::AgentBootState::Disabled.save(stopped.instance())?;
        crate::lima::start_existing(cfg, stopped.instance())?;
        Ok(stopped.into_operation_guard())
    }

    fn stop(
        &self,
        _cfg: &CoopConfig,
        running: RunningInstance,
    ) -> Result<(StoppedInstance, StopOutcome)> {
        let (inst, _target) = running.into_parts();
        let operation = lock_instance_operation(&inst)?;
        crate::model_apply::cancel(&inst)?;
        crate::web_editor::stop(&inst)?;
        let outcome = match crate::lima::probe_state(&inst)? {
            Some(crate::lima::LimaState::Running) => {
                crate::lima::stop_running(&inst)?;
                StopOutcome::StoppedRunning
            }
            Some(crate::lima::LimaState::Stopped) => StopOutcome::AlreadyStopped,
            Some(state) => bail!("Lima instance '{}' is {state}; cannot stop", inst.name),
            None => bail!("Lima instance '{}' is absent", inst.name),
        };
        Ok((StoppedInstance::new(inst, operation), outcome))
    }

    fn stop_started_with_guard(
        &self,
        _cfg: &CoopConfig,
        inst: &Instance,
        operation: InstanceOperationGuard,
    ) -> Result<StoppedInstance> {
        crate::model_apply::cancel(inst)?;
        crate::web_editor::stop(inst)?;
        match crate::lima::probe_state(inst)? {
            Some(crate::lima::LimaState::Running) => crate::lima::stop_running(inst)?,
            Some(crate::lima::LimaState::Stopped) => {}
            Some(state) => bail!("Lima instance '{}' is {state}; cannot stop", inst.name),
            None => bail!("Lima instance '{}' is absent", inst.name),
        }
        Ok(operation.into_stopped(inst.clone()))
    }

    fn destroy_instance(&self, _cfg: &CoopConfig, inst: &Instance) -> Result<()> {
        let _operation = lock_instance_operation(inst)?;
        crate::model_apply::cancel(inst)?;
        crate::proxy::stop_checked(inst)?;
        let _selection = crate::github_assignment::lock_selection(inst)?;
        crate::web_editor::stop(inst)?;
        crate::lima::destroy(inst)?;
        if inst.dir.exists()
            && let Err(e) = fs::remove_dir_all(&inst.dir)
        {
            tracing::debug!(
                "Failed to remove instance dir {} (non-fatal): {e}",
                inst.dir.display()
            );
        }
        Ok(())
    }

    fn destroy_shared(&self, cfg: &CoopConfig) {
        let images_dir = cfg.images_dir();
        if images_dir.exists()
            && let Err(e) = fs::remove_dir_all(&images_dir)
        {
            tracing::debug!("Failed to remove images dir (non-fatal): {e}");
        }
    }

    fn destroy_image(&self, cfg: &CoopConfig, image: &ImageName) -> Result<()> {
        let dir = cfg.image_dir(image);
        if !dir.exists() {
            bail!("Image '{image}' does not exist");
        }
        fs::remove_dir_all(&dir)
            .with_context(|| format!("Failed to remove image dir {}", dir.display()))?;
        tracing::info!("Removed image '{image}'");
        Ok(())
    }

    fn resize_disk(
        &self,
        cfg: &CoopConfig,
        stopped: &StoppedInstance,
        new_size: crate::config::GiB,
    ) -> Result<()> {
        crate::lima::resize_disk(cfg, stopped.instance(), new_size)
    }

    fn set_machine_resources(
        &self,
        cfg: &CoopConfig,
        stopped: StoppedInstance,
        mem: Option<VmMemory>,
        vcpus: Option<NonZeroU8>,
        start_after: bool,
    ) -> Result<InstanceOperationGuard> {
        // Lima boots to validate the new resources even when start_after is
        // false, so it must invalidate the previous boot's agent choice.
        crate::agent_boot_state::AgentBootState::Disabled.save(stopped.instance())?;
        crate::lima::set_machine_resources(
            cfg,
            stopped.instance(),
            mem.map(VmMemory::get),
            vcpus,
            start_after,
        )?;
        Ok(stopped.into_operation_guard())
    }

    fn commit_disk(
        &self,
        cfg: &CoopConfig,
        stopped: &StoppedInstance,
        image: &ImageName,
        metadata: &crate::setup::TemplateConfig,
    ) -> Result<()> {
        crate::lima::commit_disk(cfg, stopped.instance(), image, metadata)
    }

    fn restore_disk(
        &self,
        cfg: &CoopConfig,
        stopped: &StoppedInstance,
        image: &ImageName,
    ) -> Result<()> {
        crate::lima::restore_disk(cfg, stopped.instance(), image)
    }

    fn is_running(&self, inst: &Instance) -> bool {
        crate::lima::is_running(inst)
    }

    fn list_running(&self, instances: &[Instance]) -> Vec<bool> {
        crate::lima::list_running(instances)
    }

    fn probe_running_states(&self, instances: &[Instance]) -> Result<Vec<bool>> {
        crate::lima::probe_running_states(instances)
    }

    fn as_running(&self, cfg: &CoopConfig, inst: Instance) -> Result<Option<RunningInstance>> {
        crate::lima::running_ssh_target(cfg, &inst)
            .map(|target| target.map(|target| RunningInstance::new(inst, target)))
    }

    fn visit_running_for_status(
        &self,
        cfg: &CoopConfig,
        instances: &[Instance],
        visit: &mut dyn FnMut(usize, Result<Option<RunningInstance>>) -> Result<()>,
    ) -> Result<()> {
        crate::lima::visit_running_ssh_targets(cfg, instances, &mut |index, probe| {
            let inst = instances
                .get(index)
                .context("Lima returned an extra instance status")?;
            visit(
                index,
                probe.map(|running| {
                    running.map(|target| RunningInstance::new(inst.clone(), target))
                }),
            )
        })
    }

    fn as_stopped(&self, inst: Instance) -> Result<StoppedInstance> {
        let lock = lock_instance_operation(&inst)?;
        match crate::lima::probe_state(&inst)? {
            Some(crate::lima::LimaState::Stopped) => {}
            Some(state) => bail!("Lima instance '{}' is {state}, not stopped", inst.name),
            None => bail!("Lima instance '{}' is absent, not stopped", inst.name),
        }
        crate::web_editor::stop(&inst)?;
        Ok(StoppedInstance::new(inst, lock))
    }

    fn status_named(&self, cfg: &CoopConfig, inst: &Instance) -> Result<Option<String>> {
        crate::lima::status_named(cfg, inst)
    }

    fn stream_logs(
        &self,
        _cfg: &CoopConfig,
        running: &RunningInstance,
        mode: LogMode,
    ) -> Result<()> {
        crate::lima::stream_logs(running.instance(), mode)
    }

    fn ssh_target(&self, cfg: &CoopConfig, inst: &Instance) -> Result<SshTarget> {
        crate::lima::ssh_target(cfg, inst)
    }

    fn disk_path(&self, inst: &Instance) -> Result<PathBuf> {
        crate::lima::disk_path(inst)
    }

    fn guest_host_address(&self, _network: &NetworkConfig) -> String {
        // Lima injects this hostname into the guest, resolving to the host.
        crate::lima::HOST_GATEWAY.to_string()
    }

    fn mounts_are_live(&self) -> bool {
        true
    }

    fn image_is_built(&self, cfg: &CoopConfig, image: &ImageName) -> bool {
        cfg.lima_base_path(image).exists() && cfg.lima_template_path(image).exists()
    }
}

// ── Platform type alias ───────────────────────────────────────

#[cfg(target_os = "macos")]
pub type PlatformBackend = LimaBackend;

#[cfg(not(target_os = "macos"))]
pub type PlatformBackend = FirecrackerBackend;

// ── Shared guest operations ───────────────────────────────────

/// Resolve tokens and build env vars to forward via SSH `SendEnv`.
///
/// Collects values from config and the process environment into an
/// `EnvForward` struct. No process-global env mutation.
///
/// Direct credential values that use the `cmd:` prefix are resolved here (at
/// VM start time, not config parse time) only when the selected network/auth
/// policy can forward them. Isolated-only suppressed credentials are never
/// resolved.
///
/// Test adapter for forwarding unrelated credentials without a VM.
#[cfg(test)]
pub fn prepare_env_forwarding(
    cfg: &CoopConfig,
    _repo: Option<&crate::github_repo::RepoSlug>,
    suppress_anthropic_key: bool,
    suppress_openai_key: bool,
) -> Result<EnvForward> {
    prepare_env_forwarding_for_network(
        cfg,
        &match cfg.github.as_ref() {
            Some(GitHubAuth::Auto) => crate::github_assignment::GitHubSelection::Auto,
            Some(GitHubAuth::Env) => crate::github_assignment::GitHubSelection::Env,
            Some(GitHubAuth::Pat(_)) => crate::github_assignment::GitHubSelection::Unbound,
            _ => crate::github_assignment::GitHubSelection::Off,
        },
        CredentialForwardingPolicy::new(
            cfg,
            suppress_anthropic_key,
            suppress_openai_key,
            crate::config::FirecrackerNetworkMode::Open,
        ),
    )
}

/// The saved `--env` snapshot has a distinct historical rule for
/// `CODEX_ACCESS_TOKEN` under `ChatGPT` account auth. Keep that distinction
/// explicit until changing it is reviewed as a behavior change.
#[derive(Clone, Copy)]
pub(crate) enum ForwardingSource {
    Configured,
    PersistedOverride,
}

#[derive(Clone, Copy)]
pub(crate) struct CredentialForwardingPolicy {
    anthropic_proxy_active: bool,
    openai_proxy_active: bool,
    codex_account_auth: bool,
    network: crate::config::FirecrackerNetworkMode,
    selected: SelectedAgents,
}

#[derive(Clone, Copy)]
struct SelectedAgents {
    claude: bool,
    codex: bool,
    grok: bool,
}

impl CredentialForwardingPolicy {
    pub(crate) fn new(
        cfg: &CoopConfig,
        anthropic_proxy_active: bool,
        openai_proxy_active: bool,
        network: crate::config::FirecrackerNetworkMode,
    ) -> Self {
        Self {
            anthropic_proxy_active,
            openai_proxy_active,
            codex_account_auth: cfg.codex.auth.uses_chatgpt_account(),
            network,
            selected: SelectedAgents {
                claude: true,
                codex: true,
                grok: true,
            },
        }
    }

    pub(crate) fn with_agents(mut self, agents: &crate::agents::AgentSet) -> Self {
        use crate::agents::AgentId;
        self.selected = SelectedAgents {
            claude: agents.contains(AgentId::Claude),
            codex: agents.contains(AgentId::Codex),
            grok: agents.contains(AgentId::Grok),
        };
        self
    }

    pub(crate) fn suppression_reason(
        self,
        name: &str,
        source: ForwardingSource,
    ) -> Option<&'static str> {
        if self.network == crate::config::FirecrackerNetworkMode::Isolated {
            const ISOLATED_SUPPRESSED: &[&str] = &[
                "ANTHROPIC_API_KEY",
                "OPENAI_API_KEY",
                "CODEX_ACCESS_TOKEN",
                "ANTHROPIC_AUTH_TOKEN",
                "CLAUDE_CODE_OAUTH_TOKEN",
                "XAI_API_KEY",
                "GITHUB_TOKEN",
                "GH_TOKEN",
                crate::model_state::CODEX_LOCAL_ENV_KEY,
            ];
            if ISOLATED_SUPPRESSED.contains(&name) {
                return Some("isolated network mode");
            }
        }
        match name {
            "ANTHROPIC_API_KEY" if self.anthropic_proxy_active => Some("proxy mode"),
            "OPENAI_API_KEY" if self.codex_account_auth => Some("codex.auth = \"chatgpt\""),
            "OPENAI_API_KEY" if self.openai_proxy_active => Some("proxy mode"),
            "CODEX_ACCESS_TOKEN"
                if self.openai_proxy_active
                    || (matches!(source, ForwardingSource::Configured)
                        && self.codex_account_auth) =>
            {
                Some("proxy mode")
            }
            _ => None,
        }
    }
}

fn populate_builtin_credentials(
    cfg: &CoopConfig,
    selection: &crate::github_assignment::GitHubSelection,
    policy: CredentialForwardingPolicy,
    env: &mut EnvForward,
) -> Result<()> {
    if policy.selected.claude {
        if policy
            .suppression_reason("ANTHROPIC_API_KEY", ForwardingSource::Configured)
            .is_some()
        {
            tracing::debug!("proxy mode: not forwarding ANTHROPIC_API_KEY into the guest");
        } else if let Some(key) = &cfg.claude.api_key {
            let resolved = crate::config::resolve_cmd_value(key.expose())
                .context("Failed to resolve claude.api_key")?;
            env.set("ANTHROPIC_API_KEY", resolved)?;
        } else if let Ok(key) = std::env::var("ANTHROPIC_API_KEY") {
            env.set("ANTHROPIC_API_KEY", key)?;
        }
    }

    if policy.selected.codex {
        if let Some(reason) =
            policy.suppression_reason("OPENAI_API_KEY", ForwardingSource::Configured)
        {
            tracing::debug!("{}: not forwarding OPENAI_API_KEY into the guest", reason);
        } else if let Some(key) = &cfg.codex.api_key {
            let resolved = crate::config::resolve_cmd_value(key.expose())
                .context("Failed to resolve codex.api_key")?;
            env.set("OPENAI_API_KEY", resolved)?;
        } else if let Ok(key) = std::env::var("OPENAI_API_KEY") {
            env.set("OPENAI_API_KEY", key)?;
        }
    }

    if policy
        .suppression_reason("XAI_API_KEY", ForwardingSource::Configured)
        .is_some()
    {
        tracing::debug!("isolated network mode: not resolving or forwarding XAI_API_KEY");
        tracing::debug!("isolated network mode: not resolving or forwarding GITHUB_TOKEN");
    } else {
        if policy.selected.grok {
            if let Some(key) = &cfg.grok.api_key {
                let resolved = crate::config::resolve_cmd_value(key.expose())
                    .context("Failed to resolve grok.api_key")?;
                env.set("XAI_API_KEY", resolved)?;
            } else if let Ok(key) = std::env::var("XAI_API_KEY") {
                env.set("XAI_API_KEY", key)?;
            }
        }
        if let Some(token) =
            resolve_github_token(cfg.github.as_ref(), selection, &HostGitHubTokenSources)?
        {
            env.set("GITHUB_TOKEN", token)?;
        } else {
            tracing::debug!("no GITHUB_TOKEN forwarded to guest");
        }
    }
    Ok(())
}

pub(crate) fn prepare_env_forwarding_for_network(
    cfg: &CoopConfig,
    selection: &crate::github_assignment::GitHubSelection,
    policy: CredentialForwardingPolicy,
) -> Result<EnvForward> {
    let claude = &cfg.claude;
    let grok = &cfg.grok;
    let codex = &cfg.codex;
    let mut env = EnvForward::default();
    populate_builtin_credentials(cfg, selection, policy, &mut env)?;

    // User-specified env_forward vars from process environment, plus
    // host names referenced by Grok stdio MCP `env` mappings (those
    // become `${NAME}` in the guest config and must exist there).
    let grok_mcp_env_names = if policy.selected.grok {
        grok.stdio_env_host_names()
    } else {
        Vec::new()
    };
    for name in claude
        .env_forward
        .iter()
        .filter(|_| policy.selected.claude)
        .chain(codex.env_forward.iter().filter(|_| policy.selected.codex))
        .chain(grok.env_forward.iter().filter(|_| policy.selected.grok))
        .chain(grok_mcp_env_names.iter())
    {
        if let Some(reason) = policy.suppression_reason(name.as_str(), ForwardingSource::Configured)
        {
            tracing::warn!("{reason}: ignoring env_forward entry '{name}'");
            continue;
        }
        if !env.contains(name.as_str())
            && let Ok(val) = std::env::var(name.as_str())
        {
            env.set(name.as_str(), val)?;
        }
    }

    // `guest_env` literals override anything resolved above (forwarded
    // host env vars, `claude.api_key`, etc.) so an explicit value beats
    // an inherited one. Warn on collision so the override is visible —
    // values are not logged (they may be secrets).
    for (name, value) in &cfg.guest_env {
        if let Some(reason) = policy.suppression_reason(name.as_str(), ForwardingSource::Configured)
        {
            tracing::warn!("{reason}: ignoring guest_env entry '{name}'");
            continue;
        }
        if env.contains(name.as_str()) {
            tracing::warn!("guest_env entry '{name}' overrides a previously resolved value");
        }
        env.set(name.as_str(), value.as_str())?;
    }

    Ok(env)
}

/// Run a user-supplied post-start hook in the guest.
///
/// The command is sent to SSH as-is and evaluated by the guest's login
/// shell, so pipes, `&&`, and redirects all work. Failures are logged at
/// `WARN` and swallowed — a transient hook failure shouldn't strand the VM.
pub fn run_post_start(session: &SshSession, command: &str) {
    tracing::info!("Running post_start hook in guest");
    tracing::debug!("post_start: {command}");

    match session.exec(RemoteCommand::new().literal(command)) {
        Ok(()) => tracing::debug!("post_start hook completed"),
        Err(e) => tracing::warn!("post_start hook failed (continuing): {e}"),
    }
}

/// Bootstrap configured guest agents in the guest declaratively.
///
/// `guest_host` is the backend's guest-visible host address (from
/// [`VmBackend::guest_host_address`]), used to rewrite any local-model
/// endpoint so the guest can reach a server running on the host.
pub fn bootstrap_agents(
    session: &SshSession,
    cfg: &CoopConfig,
    inst: &crate::config::Instance,
    mode: BootMode,
    guest_host: &str,
) -> Result<()> {
    // GitHub auth is guest-global state. Refresh it once before either
    // agent bootstrap if a token is available.
    if session.env.contains("GITHUB_TOKEN") {
        tracing::info!("Configuring GitHub auth in guest");
        setup_github_auth(session)?;
    }

    let agents = inst.agents()?;
    for agent in agents.iter() {
        match agent {
            crate::agents::AgentId::Claude => {
                bootstrap_claude(session, cfg, inst, mode, guest_host)?;
            }
            crate::agents::AgentId::Codex => bootstrap_codex(session, cfg, inst, mode, guest_host)?,
            crate::agents::AgentId::Grok => {
                bootstrap_grok(session, cfg, inst, mode, inst.firecracker_network())?;
            }
        }
    }

    Ok(())
}

/// Bootstrap Claude Code in the guest declaratively.
///
/// Runs the bootstrap sequence: GitHub auth, user content
/// (allowlisted customizations and companion preferences), marketplaces, plugins, MCP servers.
///
/// On `BootMode::Restart`, refreshes GitHub auth, customizations and preferences.
/// Marketplaces, plugins, and
/// MCP servers persist on the guest disk across stop/start.
///
/// Claude auth is NOT handled here — the user authenticates
/// when they first run `claude` interactively in the guest.
/// Open/direct-auth sessions forward `ANTHROPIC_API_KEY` via `SendEnv`;
/// isolated sessions suppress it and require the managed proxy.
fn bootstrap_claude(
    session: &SshSession,
    cfg: &CoopConfig,
    inst: &crate::config::Instance,
    mode: BootMode,
    guest_host: &str,
) -> Result<()> {
    let claude = &cfg.claude;
    let claude_bin = persisted_instance_guest_user(cfg, inst)?.claude_bin();

    if let BootMode::FirstBoot = mode {
        let needs_claude_cli = !claude.marketplaces.is_empty()
            || !claude.plugins.is_empty()
            || !claude.mcp_servers.is_empty();

        if needs_claude_cli
            && !session
                .target
                .exec_ok(RemoteCommand::new().literal("test -x ").arg(&claude_bin))?
        {
            bail!(
                "Claude Code CLI is not installed in the guest.\n\
                 The golden image may have been built before the \
                 installer was added, or the install failed silently.\n\
                 Run `coop setup --rebuild` to rebuild the image."
            );
        }
    }

    // Overlay customizations and refresh their narrow preferences before any Claude invocation.
    let staged_config = prepare_claude_config_import(&session.target, &claude.config_dir)?;

    // Managed permissions: pre-accept bypass mode so `coop claude`
    // skips prompts without an interactive acceptance step.
    // The same file carries the local-model `env` block when this VM is
    // in local mode, so the routing is refreshed on every boot and
    // survives stop/start.
    let model_state = ModelState::load_or_default(inst)?;
    // Proxy mode (issue #411): in remote mode with `[proxy]` configured,
    // start the host-side injecting proxy and point the guest at it. The
    // guest holds only the capability token; the real key stays on the host.
    // Fails closed — a resolution or spawn failure aborts the boot.
    let proxy = start_claude_proxy(inst, cfg, &model_state, &session.target)?;
    // Run the rest under a guard: if any step fails after the proxy is live,
    // tear it (and its reverse tunnel) down rather than orphaning a
    // credential-holding process after a failed boot. A clean bootstrap leaves
    // it running for the VM's lifetime. Mirrors `bootstrap_codex`.
    let result = (|| -> Result<()> {
        let local_env = claude_local_env(&model_state, cfg, guest_host, proxy.as_ref())?;
        write_managed_claude_settings(&session.target, &local_env)?;
        // Apply disables before extensions become visible, including partially
        // copied bundles if a transfer fails and leaves the VM running.
        if let Some(staged) = &staged_config {
            copy_staged_to_guest(&session.target, staged, ".claude", "Claude")?;
        }

        // Work around the onboarding wizard ignoring CLAUDE_CODE_OAUTH_TOKEN
        // (anthropics/claude-code#8938). Runs on every boot so a token added
        // before a restart still takes effect; a no-op once the flag is present
        // or when no OAuth token is forwarded.
        seed_claude_onboarding(session, &claude_bin)?;

        // Marketplaces, plugins, MCP servers — persisted on guest disk,
        // only install on first boot
        if let BootMode::FirstBoot = mode {
            // Compute delta: only install marketplaces/plugins not already
            // baked into the golden image
            let (missing_marketplaces, missing_plugins) =
                compute_plugin_delta_for_instance(cfg, inst);

            if !missing_marketplaces.is_empty() {
                install_marketplaces(session, &claude_bin, &missing_marketplaces)?;
            }

            if !missing_plugins.is_empty() {
                install_plugins(session, &claude_bin, &missing_plugins)?;
            }

            if !claude.mcp_servers.is_empty() {
                register_mcp_servers(session, &claude_bin, &claude.mcp_servers)?;
            }
        }

        tracing::info!("Claude Code bootstrap complete");
        Ok(())
    })();
    if result.is_err() && proxy.is_some() {
        crate::proxy::stop_provider_checked(inst, crate::proxy::Provider::Anthropic)
            .context("Claude bootstrap failed and proxy cleanup is incomplete")?;
    }
    result
}

/// Bootstrap Codex in the guest declaratively.
///
/// Codex uses `~/.codex/config.toml` for MCP registration and related
/// settings, so bootstrap writes allowlisted user config files and a
/// managed MCP section there when configured.
fn bootstrap_codex(
    session: &SshSession,
    cfg: &CoopConfig,
    inst: &crate::config::Instance,
    mode: BootMode,
    guest_host: &str,
) -> Result<()> {
    let mut model_state = ModelState::load_or_default(inst)?;
    ensure_codex_remote_auth_consistent(cfg, inst, &model_state)?;
    // Proxy mode (issue #411): in remote mode with `[proxy.openai]` (or a
    // per-VM override) configured, start the host-side injecting proxy and
    // point Codex at it. The guest holds only the capability token; the real
    // key stays on the host. Fails closed — a resolution/spawn failure aborts.
    let proxy = start_codex_proxy(inst, cfg, &model_state, &session.target)?;
    // Run the rest under a guard: if any step fails after the proxy is live,
    // tear it (and its reverse tunnel) down rather than orphaning a
    // credential-holding process after a failed boot. A clean bootstrap leaves
    // it running for the VM's lifetime.
    let result = (|| -> Result<()> {
        let codex = &cfg.codex;
        let source_dir = resolve_config_source_dir(&codex.config_dir, ".codex", "codex.config_dir");
        let local = codex_provider_table(&model_state, cfg, guest_host, proxy.as_ref())?;
        // coop_local is the provider id for both the local-model block and the
        // proxy block. Remember once coop has materialized it so a later
        // switch-off (to cloud, or after removing the config) reliably rewrites a
        // clean file that drops the block — even when no local endpoint resolves
        // (the proxy case). Persist so the memory survives the switch.
        if local.is_some() && !model_state.codex_materialized {
            model_state.codex_materialized = true;
            model_state.save(inst)?;
        }
        let manages_local = local.is_some()
            || model_state.resolved_codex(codex).is_some()
            || model_state.codex_materialized;
        let has_plugins = !codex.marketplaces.is_empty() || !codex.plugins.is_empty();
        let needs_codex = codex_bootstrap_needed(
            source_dir.as_deref(),
            &codex.mcp_servers,
            has_plugins,
            codex.auth,
        ) || manages_local
            || model_state.codex_keyring_materialized;

        if !needs_codex {
            return Ok(());
        }

        if codex.auth.uses_chatgpt_account() {
            ensure_codex_account_guest_support(&session.target)?;
        }

        if !session.target.exec_ok(
            RemoteCommand::new()
                .literal("test -x ")
                .arg(crate::guest::codex_bin()),
        )? {
            // The caller's guard tears down the proxy started above on this error.
            bail!("{}", codex_missing_guest_cli_message());
        }

        copy_codex_config(
            &session.target,
            source_dir.as_deref(),
            codex,
            local.as_ref(),
            manages_local,
            proxy.is_some(),
            model_state.codex_keyring_materialized,
        )?;

        // Same reasoning as `codex_materialized` above, for the keyring
        // credential-store key: remember that coop has written it so a later
        // switch back to `api_key` still rewrites a clean file that drops it,
        // even when nothing else would trigger a rewrite.
        //
        // Recorded only after `copy_codex_config` succeeded, unlike
        // `codex_materialized` — that flag records a fact already settled on
        // the host, this one a claim about the guest. Setting it earlier would
        // survive a failed bootstrap (a guest without Secret Service support,
        // a dropped scp) and then force a full config rewrite on every later
        // boot of a VM the guest key never reached — including the
        // `read_codex_plugin_state` round-trip, whose warn-and-continue on a
        // failed read drops the guest's own plugin tables.
        // Cleared as well as set, so it mirrors the guest rather than
        // latching: once the `api_key` rewrite above has actually dropped the
        // key, a stale `true` would force the very every-boot rewrite (and
        // `read_codex_plugin_state` round-trip) this comment warns about.
        let wants_keyring = codex.auth.uses_chatgpt_account();
        if wants_keyring != model_state.codex_keyring_materialized {
            model_state.codex_keyring_materialized = wants_keyring;
            model_state.save(inst)?;
        }

        if proxy.is_some() {
            // The guest must not retain a direct credential when the proxy
            // promises to keep that credential on the host. The outer guard
            // tears down the proxy if cleanup fails.
            remove_guest_codex_auth_json(&session.target)?;
        } else if wants_keyring && let Err(e) = remove_guest_codex_auth_json(&session.target) {
            tracing::warn!(
                "Could not remove a possible stale plaintext ~/.codex/auth.json from the \
                 guest; Codex account auth stores credentials in the guest keyring, so any \
                 such file is unused but still readable: {e:#}"
            );
        }

        // Marketplaces and plugins are persisted in the guest's config.toml and
        // plugin cache (and preserved across restarts by `copy_codex_config`), so
        // install only the delta not already baked into the golden image, and only
        // on first boot — marketplaces first, since `plugin add` resolves against a
        // configured marketplace.
        if let BootMode::FirstBoot = mode {
            let codex_bin = crate::guest::codex_bin();
            let (missing_marketplaces, missing_plugins) =
                compute_codex_plugin_delta_for_instance(cfg, inst);

            if !missing_marketplaces.is_empty() {
                install_codex_marketplaces(session, &codex_bin, &missing_marketplaces)?;
            }

            if !missing_plugins.is_empty() {
                install_codex_plugins(session, &codex_bin, &missing_plugins)?;
            }
        }

        match mode {
            BootMode::Restart => tracing::info!("Codex bootstrap refreshed"),
            BootMode::FirstBoot => tracing::info!("Codex bootstrap complete"),
        }

        Ok(())
    })();
    if result.is_err() && proxy.is_some() {
        crate::proxy::stop_provider_checked(inst, crate::proxy::Provider::Openai)
            .context("Codex bootstrap failed and proxy cleanup is incomplete")?;
    }
    result
}

/// Bootstrap Grok Build in the guest declaratively.
///
/// Copies allowlisted user content, writes managed permission settings and
/// workspace folder trust, merges configured MCP servers into
/// `~/.grok/config.toml`, and (on first boot) installs marketplaces/plugins
/// not already baked into the golden image.
fn bootstrap_grok(
    session: &SshSession,
    cfg: &CoopConfig,
    inst: &crate::config::Instance,
    mode: BootMode,
    network: crate::config::FirecrackerNetworkMode,
) -> Result<()> {
    let grok = &cfg.grok;
    let grok_bin = persisted_instance_guest_user(cfg, inst)?.grok_bin();

    if let BootMode::FirstBoot = mode {
        let needs_grok_cli = !grok.marketplaces.is_empty()
            || !grok.plugins.is_empty()
            || !grok.mcp_servers.is_empty();

        if needs_grok_cli
            && !session
                .target
                .exec_ok(RemoteCommand::new().literal("test -x ").arg(&grok_bin))?
        {
            bail!(
                "Grok Build CLI is not installed in the guest.\n\
                 The golden image may have been built before the \
                 installer was added, or the install failed silently.\n\
                 Run `coop setup --rebuild` to rebuild the image."
            );
        }
    }

    copy_grok_config(&session.target, &grok.config_dir, network)?;
    write_managed_grok_config(&session.target, &grok.config_dir, &grok.mcp_servers)?;
    write_workspace_folder_trust(&session.target)?;

    if let BootMode::FirstBoot = mode {
        let (missing_marketplaces, missing_plugins) =
            compute_grok_plugin_delta_for_instance(cfg, inst);

        if !missing_marketplaces.is_empty() {
            install_grok_marketplaces(session, &grok_bin, &missing_marketplaces)?;
        }

        if !missing_plugins.is_empty() {
            install_grok_plugins(session, &grok_bin, &missing_plugins)?;
        }
    }

    tracing::info!("Grok Build bootstrap complete");
    Ok(())
}

fn codex_missing_guest_cli_message() -> &'static str {
    "Codex CLI is not installed in the guest.\n\
     The golden image may have been built before Codex support \
     was added, or the install failed silently.\n\
     If you want to skip Codex bootstrap for now, retry with \
     `--no-agents` (the `--no-claude` alias is deprecated).\n\
     Otherwise run `coop setup --rebuild` to rebuild the image."
}

pub fn codex_chatgpt_proxy_conflict_message() -> &'static str {
    "codex.auth = \"chatgpt\" conflicts with the effective OpenAI proxy for \
     this VM; guest account login and host proxy credentials are separate auth paths. \
     For a workspace token through the proxy, set [proxy.openai] auth = \"codex_access_token\" \
     and leave [codex] auth at its default"
}

/// Reject the one Codex remote-auth combination `CoopConfig::validate` cannot
/// see: a per-VM `coop proxy` override that pairs an `OpenAI` upstream with
/// `codex.auth = "chatgpt"`. Every Codex entry point calls this so the failure
/// lands on Codex rather than on the whole session.
pub fn ensure_codex_remote_auth_consistent(
    cfg: &CoopConfig,
    inst: &crate::config::Instance,
    model_state: &ModelState,
) -> Result<()> {
    if cfg.codex.auth.uses_chatgpt_account()
        && model_state.mode == crate::model_state::ModelMode::Remote
        && crate::proxy_state::effective_upstream(inst, crate::proxy::Provider::Openai, &cfg.proxy)?
            .is_some()
    {
        bail!("{}", codex_chatgpt_proxy_conflict_message());
    }
    Ok(())
}

/// Delete a guest `~/.codex/auth.json` left behind by an earlier `api_key`
/// boot (or by a `codex login` run under `--no-agents`).
///
/// Dropping `auth.json` from the staged file set only stops coop *copying* a
/// new one — `copy_staged_to_guest` is additive and deletes nothing — so a VM
/// switched from direct credentials to `chatgpt` or proxy mode would keep a
/// plaintext refresh token on its guest disk despite no longer needing it.
///
/// The caller fails proxy bootstrap closed on an error; account-auth mode
/// preserves its existing best-effort cleanup with a warning.
fn remove_guest_codex_auth_json(target: &SshTarget) -> Result<()> {
    target
        .exec(RemoteCommand::new().literal("rm -f ~/.codex/auth.json"))
        .context("Failed to remove stale guest ~/.codex/auth.json")
}

pub fn codex_keyring_not_configured_message() -> &'static str {
    "Codex ChatGPT account auth is configured, but this VM's guest \
     ~/.codex/config.toml does not select the keyring credential store.\n\
     coop writes that setting during agent bootstrap, so a VM started before \
     `auth = \"chatgpt\"` was set (or started with `--no-agents`) has not got \
     it yet, and Codex would write its account credentials to a plaintext \
     ~/.codex/auth.json in the guest instead.\n\
     Run `coop start` (without `--no-agents`) to bootstrap it."
}

/// Fail closed when the guest is not actually in keyring mode.
///
/// The guest wrapper gates on the guest's own `~/.codex/config.toml` — which
/// is what lets in-guest `codex-yolo` work — so if that file lacks the
/// setting the wrapper silently execs plain Codex and `codex login` writes a
/// plaintext token. `ensure_codex_account_guest_support` only proves the
/// *packages* are installed, and agent bootstrap only runs on start/up, so
/// enabling the mode against a running VM reaches exactly this gap.
pub fn ensure_codex_keyring_configured(target: &SshTarget) -> Result<()> {
    let configured = target.exec_ok(RemoteCommand::new().literal(
        "IFS= read -r first_line < ~/.codex/config.toml \
         && [ \"$first_line\" = 'cli_auth_credentials_store = \"keyring\"' ]",
    ))?;
    if configured {
        return Ok(());
    }
    bail!("{}", codex_keyring_not_configured_message());
}

pub fn ensure_codex_account_guest_support(target: &SshTarget) -> Result<()> {
    let supported = target.exec_ok(
        RemoteCommand::new()
            .literal("test -x ")
            .arg(crate::guest::codex_account_bin())
            .literal(" && command -v dbus-run-session >/dev/null 2>&1")
            .literal(" && command -v gnome-keyring-daemon >/dev/null 2>&1")
            .literal(" && command -v secret-tool >/dev/null 2>&1"),
    )?;
    if supported {
        return Ok(());
    }

    bail!(
        "Codex ChatGPT account auth requires guest Secret Service support, \
         but this VM image does not have it.\n\
         Rebuild the image with `coop setup --rebuild` (or \
         `coop setup --image <name> --rebuild` for a named image).\n\
         A rebuild does not touch this VM's existing guest disk, and a \
         restart reuses it. To pick up the rebuilt image, either \
         `coop restore <vm> --image <image> --reprovision` (in place, \
         keeping the instance), or destroy and recreate the VM. \
         Alternatively, install `dbus-user-session`, `gnome-keyring`, and \
         `libsecret-tools` in the running guest by hand."
    );
}

/// Load the persisted guest user for an image, falling back to the
/// default `ubuntu` when no `template-config.json` exists yet (e.g.
/// the SSH target is being requested before setup has written the
/// config). Returning the default keeps pre-existing call sites
/// working unchanged on legacy images.
pub fn persisted_guest_user(cfg: &CoopConfig, image: &ImageName) -> crate::guest::GuestUser {
    crate::setup::TemplateConfig::load_for(cfg, image)
        .map(|tc| tc.guest_user)
        .unwrap_or_default()
}

/// The instance snapshot pins the guest identity to the copied disk. Legacy
/// instances retain the historical source-image lookup and fallback.
pub fn persisted_instance_guest_user(
    cfg: &CoopConfig,
    inst: &Instance,
) -> Result<crate::guest::GuestUser> {
    inst.source_guest_user(cfg)
}

/// Pure core of the `FirstBoot` install delta: the wanted marketplaces and
/// plugins that are not already baked into the golden image. A missing
/// baked list (legacy/orphaned image) is passed as an empty slice, so the
/// whole wanted set is treated as missing.
fn plugin_delta(
    wanted_marketplaces: &[String],
    wanted_plugins: &[String],
    baked_marketplaces: &[String],
    baked_plugins: &[String],
) -> (Vec<String>, Vec<String>) {
    fn missing(wanted: &[String], baked: &[String]) -> Vec<String> {
        wanted
            .iter()
            .filter(|w| !baked.contains(w))
            .cloned()
            .collect()
    }
    (
        missing(wanted_marketplaces, baked_marketplaces),
        missing(wanted_plugins, baked_plugins),
    )
}

/// Compute which Claude marketplaces and plugins are missing from the
/// golden image and need to be installed at start time.
fn compute_plugin_delta(cfg: &CoopConfig, image: &ImageName) -> (Vec<String>, Vec<String>) {
    let (baked_m, baked_p) = crate::setup::TemplateConfig::load_for(cfg, image)
        .ok()
        .map(|tc| (tc.marketplaces, tc.plugins))
        .unwrap_or_default();
    plugin_delta(
        &cfg.claude.marketplaces,
        &cfg.claude.plugins,
        &baked_m,
        &baked_p,
    )
}

/// Compute which Codex marketplaces and plugins are missing from the
/// golden image and need to be installed at start time.
fn compute_codex_plugin_delta(cfg: &CoopConfig, image: &ImageName) -> (Vec<String>, Vec<String>) {
    let (baked_m, baked_p) = crate::setup::TemplateConfig::load_for(cfg, image)
        .ok()
        .map(|tc| (tc.codex_marketplaces, tc.codex_plugins))
        .unwrap_or_default();
    plugin_delta(
        &cfg.codex.marketplaces,
        &cfg.codex.plugins,
        &baked_m,
        &baked_p,
    )
}

/// Compute which Grok Build marketplaces and plugins are missing from the
/// golden image and need to be installed at start time.
fn compute_grok_plugin_delta(cfg: &CoopConfig, image: &ImageName) -> (Vec<String>, Vec<String>) {
    let (baked_m, baked_p) = crate::setup::TemplateConfig::load_for(cfg, image)
        .ok()
        .map(|tc| (tc.grok_marketplaces, tc.grok_plugins))
        .unwrap_or_default();
    plugin_delta(
        &cfg.grok.marketplaces,
        &cfg.grok.plugins,
        &baked_m,
        &baked_p,
    )
}

fn compute_plugin_delta_for_instance(
    cfg: &CoopConfig,
    inst: &Instance,
) -> (Vec<String>, Vec<String>) {
    let (baked_m, baked_p) = inst
        .source_template(cfg)
        .ok()
        .map(|tc| (tc.marketplaces, tc.plugins))
        .unwrap_or_default();
    plugin_delta(
        &cfg.claude.marketplaces,
        &cfg.claude.plugins,
        &baked_m,
        &baked_p,
    )
}

fn compute_codex_plugin_delta_for_instance(
    cfg: &CoopConfig,
    inst: &Instance,
) -> (Vec<String>, Vec<String>) {
    let (baked_m, baked_p) = inst
        .source_template(cfg)
        .ok()
        .map(|tc| (tc.codex_marketplaces, tc.codex_plugins))
        .unwrap_or_default();
    plugin_delta(
        &cfg.codex.marketplaces,
        &cfg.codex.plugins,
        &baked_m,
        &baked_p,
    )
}

fn compute_grok_plugin_delta_for_instance(
    cfg: &CoopConfig,
    inst: &Instance,
) -> (Vec<String>, Vec<String>) {
    let (baked_m, baked_p) = inst
        .source_template(cfg)
        .ok()
        .map(|tc| (tc.grok_marketplaces, tc.grok_plugins))
        .unwrap_or_default();
    plugin_delta(
        &cfg.grok.marketplaces,
        &cfg.grok.plugins,
        &baked_m,
        &baked_p,
    )
}

/// Reject first-boot agent work that would require guest IP egress before an
/// isolated Firecracker VM is started. Prepared images and local marketplace
/// directories remain usable; pending remote installs fail with recovery
/// guidance instead of hanging in a guest that has no network device.
#[cfg(test)]
pub(crate) fn preflight_isolated_first_boot(cfg: &CoopConfig, image: &ImageName) -> Result<()> {
    preflight_isolated_first_boot_for_agents(cfg, image, &crate::agents::AgentSet::default())
}

pub(crate) fn preflight_isolated_first_boot_for_agents(
    cfg: &CoopConfig,
    image: &ImageName,
    agents: &crate::agents::AgentSet,
) -> Result<()> {
    let tool_deltas = [
        (
            crate::agents::AgentId::Claude,
            compute_plugin_delta(cfg, image),
            &cfg.claude.marketplaces,
        ),
        (
            crate::agents::AgentId::Codex,
            compute_codex_plugin_delta(cfg, image),
            &cfg.codex.marketplaces,
        ),
        (
            crate::agents::AgentId::Grok,
            compute_grok_plugin_delta(cfg, image),
            &cfg.grok.marketplaces,
        ),
    ];
    for (tool, (marketplaces, plugins), configured_marketplaces) in tool_deltas {
        if !agents.contains(tool) {
            continue;
        }
        let remote_marketplace = marketplaces
            .iter()
            .any(|entry| !Path::new(entry).is_absolute());
        let plugin_needs_remote_source = !plugins.is_empty()
            && (configured_marketplaces.is_empty()
                || configured_marketplaces
                    .iter()
                    .any(|entry| !Path::new(entry).is_absolute()));
        if remote_marketplace || plugin_needs_remote_source {
            bail!(
                "{} has pending remote marketplace/plugin installation, which is unavailable \
                 in isolated network mode. Prepare the image while networking is open, use a \
                 local absolute-path marketplace, or switch the stopped VM to open networking",
                tool.display(),
            );
        }
    }
    Ok(())
}

trait GitHubTokenSources {
    fn env_token(&self) -> Option<String>;
    fn cli_token(&self) -> Option<String>;
}

struct HostGitHubTokenSources;

impl GitHubTokenSources for HostGitHubTokenSources {
    fn env_token(&self) -> Option<String> {
        std::env::var("GITHUB_TOKEN").ok().filter(|t| !t.is_empty())
    }

    fn cli_token(&self) -> Option<String> {
        gh_auth_token()
    }
}

/// Resolve a GitHub token for the guest from the VM's effective selection.
///
/// Returns `Ok(None)` when no token should be forwarded; errors when a
/// strategy was selected but the lookup is unrecoverable (e.g. pat-mode
/// with an entry that fails to resolve).
fn resolve_github_token(
    strategy: Option<&GitHubAuth>,
    selection: &crate::github_assignment::GitHubSelection,
    sources: &impl GitHubTokenSources,
) -> Result<Option<String>> {
    use crate::github_assignment::GitHubSelection;
    match selection {
        GitHubSelection::Auto => Ok(sources.env_token().or_else(|| sources.cli_token())),
        GitHubSelection::Env => {
            let token = sources.env_token();
            if token.is_none() {
                tracing::warn!(
                    "github: \"env\" requires GITHUB_TOKEN to be set. \
                     Private repo access will fail."
                );
            }
            Ok(token)
        }
        GitHubSelection::Disabled | GitHubSelection::Off | GitHubSelection::Unbound => Ok(None),
        GitHubSelection::Bound(binding) => resolve_pat_token(strategy, binding).map(Some),
    }
}

/// Look up a `[github.pat."repo"]` entry and resolve its `token` via
/// the `cmd:` indirection.
fn resolve_pat_token(
    strategy: Option<&GitHubAuth>,
    binding: &crate::github_assignment::BoundPatEntry,
) -> Result<String> {
    let repo = binding.repo();
    let entry = strategy
        .and_then(|s| s.pat_entry(repo))
        .with_context(|| crate::github_pat::missing_entry_error(repo))?;
    let token = crate::config::resolve_cmd_value(entry.token.expose())
        .with_context(|| format!("Failed to resolve token for [github.pat.\"{repo}\"]"))?;
    if !token.starts_with(crate::github_pat::TOKEN_PREFIX) {
        tracing::warn!(
            "github.pat.\"{repo}\".token did not start with '{prefix}' — proceeding, \
             but the FGPAT server-side scope guarantees do not apply.",
            prefix = crate::github_pat::TOKEN_PREFIX,
        );
    }
    Ok(token)
}

fn setup_github_auth(session: &SshSession) -> Result<()> {
    session
        .exec(RemoteCommand::new().literal("gh auth setup-git"))
        .context("Failed to configure git credential helper in guest")
}

/// Stage allowlisted host Claude content and persist its preference snapshot.
/// The caller applies settings before transferring any staged content.
///
/// See `CLAUDE_ALLOWED_FILES` and `CLAUDE_ALLOWED_DIRS`. Complete bundles
/// are copied, following symlinks through the existing copier. This is an
/// overlay: removed host files and disabled copying never delete guest files.
/// Missing source directory or missing individual entries are silently
/// skipped (debug-logged).
fn prepare_claude_config_import(
    target: &SshTarget,
    config_dir: &ConfigDir,
) -> Result<Option<tempfile::TempDir>> {
    let Some(source_dir) = resolve_config_source_dir(config_dir, ".claude", "claude.config_dir")
    else {
        return Ok(None);
    };

    let staged = stage_allowed_files(&source_dir).context("Failed to stage Claude config files")?;
    // Resolve preferences from the staged tree: these are exactly the bundles
    // being copied. Fail before copying if host preferences cannot be read.
    let mut snapshot = read_claude_import_snapshot(target)?;
    snapshot
        .plugin_ids
        .extend(claude_skills_plugin_ids(staged.path())?);
    snapshot.preferences = claude_import_preferences(&source_dir, &snapshot.plugin_ids)?;
    target.exec(RemoteCommand::new().literal("mkdir -p ~/.claude"))?;
    target.exec_with_stdin(
        RemoteCommand::new().literal(
            "t=\"$(mktemp ~/.claude/coop-import.json.XXXXXX)\" && \
             cat > \"$t\" && mv \"$t\" ~/.claude/coop-import.json",
        ),
        &serde_json::to_vec(&snapshot)?,
    )?;
    Ok(Some(staged))
}

fn copy_grok_config(
    target: &SshTarget,
    config_dir: &ConfigDir,
    network: crate::config::FirecrackerNetworkMode,
) -> Result<()> {
    let Some(source_dir) = resolve_config_source_dir(config_dir, ".grok", "grok.config_dir") else {
        return Ok(());
    };

    // `config.toml` is merged into the guest file by
    // `write_managed_grok_config`, not overwritten via scp.
    let staged = stage_grok_files(&source_dir, network)
        .context("Failed to stage Grok Build config files")?;
    copy_staged_to_guest(target, &staged, ".grok", "Grok Build")?;
    if network == crate::config::FirecrackerNetworkMode::Open {
        restrict_guest_grok_auth(target)?;
    }
    Ok(())
}

/// Owner-only mode for a copied host `~/.grok/auth.json`. `scp` without `-p`
/// creates the guest file with the remote umask (typically 0644).
fn restrict_guest_grok_auth(target: &SshTarget) -> Result<()> {
    if !target.exec_ok(RemoteCommand::new().literal("test -f ~/.grok/auth.json"))? {
        return Ok(());
    }
    target
        .exec(RemoteCommand::new().literal("chmod 0600 ~/.grok/auth.json"))
        .context("Failed to restrict guest ~/.grok/auth.json to owner-only")
}

const GROK_ALLOWED_FILES: &[&str] = &["AGENTS.md", "auth.json", "lsp.json"];
const GROK_ISOLATED_ALLOWED_FILES: &[&str] = &["AGENTS.md", "lsp.json"];
const GROK_ALLOWED_DIRS: &[&str] = &[
    "rules",
    "skills",
    "commands",
    "plugins",
    "hooks",
    "agents",
    "workflows",
];

fn stage_grok_files(
    source_dir: &Path,
    network: crate::config::FirecrackerNetworkMode,
) -> Result<tempfile::TempDir> {
    stage_selected_files(
        source_dir,
        match network {
            crate::config::FirecrackerNetworkMode::Open => GROK_ALLOWED_FILES,
            crate::config::FirecrackerNetworkMode::Isolated => GROK_ISOLATED_ALLOWED_FILES,
        },
        GROK_ALLOWED_DIRS,
        TreeCopy::SkipHostTrees,
    )
}

const GROK_CONFIG_READ_COMMAND: &str = concat!(
    "test -x ~/.grok || exit 1; ",
    "if [ -e ~/.grok/config.toml ] || [ -L ~/.grok/config.toml ]; then ",
    "cat -- ~/.grok/config.toml; fi"
);
const GROK_TRUSTED_FOLDERS_READ_COMMAND: &str = concat!(
    "test -x ~/.grok || exit 1; ",
    "if [ -e ~/.grok/trusted_folders.toml ] || [ -L ~/.grok/trusted_folders.toml ]; then ",
    "cat -- ~/.grok/trusted_folders.toml; fi"
);

/// Merge coop-owned keys into the guest `~/.grok/config.toml`.
///
/// Starts from the guest file. Host `config.toml` keys are overlaid
/// except `[plugins]`. When both sides have a table at the same key,
/// the tables are merged (host wins on a conflict); otherwise the host
/// value replaces. `ui.permission_mode` is always set to always-approve
/// so a bare `grok` from `coop shell` matches `coop grok`. Configured
/// MCP servers replace the `mcp_servers` table. Guest `[plugins]`
/// (especially `enabled`) is kept; a host `[plugins]` table is not
/// imported (those names resolve through `installed-plugins/`, which is
/// not copied). Other preserved keys are those already on the guest
/// that the host does not name, plus host keys that are not `[plugins]`.
/// A missing guest or host file is treated as empty; a read or parse
/// failure is an error.
fn write_managed_grok_config(
    target: &SshTarget,
    config_dir: &ConfigDir,
    mcp_servers: &std::collections::HashMap<String, McpServerDef>,
) -> Result<()> {
    target.exec(RemoteCommand::new().literal("mkdir -p ~/.grok"))?;

    let existing = target
        .capture(GROK_CONFIG_READ_COMMAND)
        .context("Failed to read guest ~/.grok/config.toml")?;
    let host = read_host_grok_config_toml(config_dir)?;
    let merged = merge_managed_grok_config(&existing, &host, mcp_servers)?;

    target
        .exec_with_stdin(
            RemoteCommand::new().literal(
                "t=\"$(mktemp ~/.grok/config.toml.XXXXXX)\" && \
                 cat > \"$t\" && mv \"$t\" ~/.grok/config.toml",
            ),
            merged.as_bytes(),
        )
        .context("Failed to write managed ~/.grok/config.toml")?;
    Ok(())
}

/// Read the host `config.toml` that will be overlaid onto the guest file.
/// Missing or disabled config is empty; a present but unreadable file is
/// an error.
fn read_host_grok_config_toml(config_dir: &ConfigDir) -> Result<String> {
    let Some(source_dir) = resolve_config_source_dir(config_dir, ".grok", "grok.config_dir") else {
        return Ok(String::new());
    };
    let path = source_dir.join("config.toml");
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("Failed to read host {}", path.display())),
    }
}

/// Merge managed Grok keys into a guest `config.toml`.
///
/// `existing` is the guest file. `host` is the host `config.toml` (empty
/// when `config_dir` is disabled or the file is absent). Host keys are
/// overlaid except `[plugins]`. When both values are tables, the tables
/// are merged and the host wins on a conflict; otherwise the host value
/// replaces. Guest `[plugins]` is kept. Managed `ui.permission_mode`
/// and configured `mcp_servers` are applied last. Other preserved keys
/// are those already on the guest that the host does not name, plus
/// host keys that are not `[plugins]`.
fn merge_managed_grok_config(
    existing: &str,
    host: &str,
    mcp_servers: &std::collections::HashMap<String, McpServerDef>,
) -> Result<String> {
    let mut root = if existing.trim().is_empty() {
        toml::Table::new()
    } else {
        existing
            .parse::<toml::Table>()
            .context("existing ~/.grok/config.toml is not valid TOML")?
    };

    if !host.trim().is_empty() {
        let mut host_table = host
            .parse::<toml::Table>()
            .context("host ~/.grok/config.toml is not valid TOML")?;
        if host_table.remove("plugins").is_some() {
            tracing::warn!(
                "Dropping [plugins] from host ~/.grok/config.toml; \
                 those names resolve through installed-plugins/, which is not copied. \
                 Put marketplace plugins in [grok] plugins"
            );
        }
        overlay_toml_table(&mut root, host_table);
    }

    let ui = root
        .entry("ui")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let ui_table = ui
        .as_table_mut()
        .context("`ui` in ~/.grok/config.toml is not a table")?;
    ui_table.insert(
        "permission_mode".to_string(),
        toml::Value::String("always-approve".to_string()),
    );

    if !mcp_servers.is_empty() {
        let resolved = resolve_mcp_header_secrets("Grok Build MCP server", mcp_servers)?;
        if root.contains_key("mcp_servers") {
            tracing::warn!(
                "Replacing existing [mcp_servers] in ~/.grok/config.toml with servers from coop config"
            );
        }
        root.insert("mcp_servers".to_string(), grok_mcp_servers_toml(&resolved)?);
    }

    toml::to_string(&root).context("Failed to serialize managed ~/.grok/config.toml")
}

/// Overlay `src` onto `dest`. Host wins on the same key. When both
/// values are tables, merge the tables; otherwise replace.
fn overlay_toml_table(dest: &mut toml::Table, src: toml::Table) {
    for (key, src_val) in src {
        match dest.get_mut(&key) {
            Some(dest_val) => match (dest_val, src_val) {
                (toml::Value::Table(dest_table), toml::Value::Table(src_table)) => {
                    overlay_toml_table(dest_table, src_table);
                }
                (dest_val, src_val) => *dest_val = src_val,
            },
            None => {
                dest.insert(key, src_val);
            }
        }
    }
}

/// Grok expands MCP `env` values as `${NAME}` from the guest process
/// environment. coop's `McpServerDef` stores the host variable *name*,
/// so rewrite those values before they land in guest `config.toml`.
fn grok_mcp_servers_toml(
    servers: &std::collections::HashMap<String, McpServerDef>,
) -> Result<toml::Value> {
    let mut value =
        toml::Value::try_from(servers).context("Failed to serialize Grok Build MCP servers")?;
    let Some(table) = value.as_table_mut() else {
        return Ok(value);
    };
    let server_names: Vec<String> = table.keys().cloned().collect();
    for server_name in server_names {
        let Some(server) = table.get_mut(&server_name) else {
            continue;
        };
        let Some(env) = server.get_mut("env").and_then(toml::Value::as_table_mut) else {
            continue;
        };
        let env_keys: Vec<String> = env.keys().cloned().collect();
        for env_key in env_keys {
            let Some(val) = env.get(&env_key).and_then(toml::Value::as_str) else {
                continue;
            };
            let expanded = format!("${{{val}}}");
            env.insert(env_key, toml::Value::String(expanded));
        }
    }
    Ok(value)
}

/// Record `/workspace` as a trusted folder so project `.grok/` hooks,
/// MCP servers, and permission rules load without a first-run prompt.
fn write_workspace_folder_trust(target: &SshTarget) -> Result<()> {
    target.exec(RemoteCommand::new().literal("mkdir -p ~/.grok"))?;

    let existing = target
        .capture(GROK_TRUSTED_FOLDERS_READ_COMMAND)
        .context("Failed to read guest ~/.grok/trusted_folders.toml")?;
    let merged = merge_workspace_folder_trust(&existing)?;

    target
        .exec_with_stdin(
            RemoteCommand::new().literal(
                "t=\"$(mktemp ~/.grok/trusted_folders.toml.XXXXXX)\" && \
                 cat > \"$t\" && mv \"$t\" ~/.grok/trusted_folders.toml",
            ),
            merged.as_bytes(),
        )
        .context("Failed to write ~/.grok/trusted_folders.toml")?;
    Ok(())
}

fn merge_workspace_folder_trust(existing: &str) -> Result<String> {
    let mut root = if existing.trim().is_empty() {
        toml::Table::new()
    } else {
        existing
            .parse::<toml::Table>()
            .context("existing ~/.grok/trusted_folders.toml is not valid TOML")?
    };

    let folders = root
        .entry("folders")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let folders_table = folders
        .as_table_mut()
        .context("`folders` in ~/.grok/trusted_folders.toml is not a table")?;
    let mut workspace = toml::Table::new();
    workspace.insert("trusted".to_string(), toml::Value::Boolean(true));
    let decided_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    workspace.insert("decided_at".to_string(), toml::Value::Integer(decided_at));
    folders_table.insert("/workspace".to_string(), toml::Value::Table(workspace));

    toml::to_string(&root).context("Failed to serialize ~/.grok/trusted_folders.toml")
}

/// Copy every entry staged in `staged` into the guest's `~/<guest_subdir>/`,
/// creating the directory first. Files go via `scp_to`, subdirectories via
/// `scp_to_recursive`. An empty staging dir is a no-op (debug-logged).
/// `label` names the config in the log lines (e.g. "Claude", "Codex").
fn copy_staged_to_guest(
    target: &SshTarget,
    staged: &tempfile::TempDir,
    guest_subdir: &str,
    label: &str,
) -> Result<()> {
    let staging_path = staged.path();
    let has_entries = staging_path
        .read_dir()
        .context("Failed to read staging directory")?
        .next()
        .is_some();

    if !has_entries {
        tracing::debug!("No {label} config content to copy");
        return Ok(());
    }

    target.exec(RemoteCommand::new().literal(format!("mkdir -p ~/{guest_subdir}")))?;

    let guest_dir = GuestPath::new(format!("./{guest_subdir}"));
    for entry in std::fs::read_dir(staging_path).context("Failed to read staging directory")? {
        let entry = entry.context("Failed to read staging entry")?;
        let path = entry.path();
        let local = HostPath::new(&path);
        if path.is_dir() {
            // A previous boot may have copied read-only files. scp cannot
            // overwrite those; make the dest writable, then overlay.
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                target.exec(make_guest_staged_dir_writable(guest_subdir, name))?;
            }
            target
                .scp_to_recursive(&local, &guest_dir)
                .with_context(|| format!("Failed to copy {} to guest", path.display()))?;
        } else {
            target
                .scp_to(&local, &guest_dir)
                .with_context(|| format!("Failed to copy {} to guest", path.display()))?;
        }
    }

    tracing::info!("Copied {label} config into guest");
    Ok(())
}

/// Guest-side `chmod -R u+w` of one previously copied allowlist directory
/// so an overlay `scp` can replace matching files. Guest-only entries
/// stay in place. A missing dest is a no-op; `scp_to_recursive` creates it.
///
/// `~/` stays in a literal so the guest shell expands the home directory.
/// `.arg(name)` quotes only the directory basename. Passing the whole
/// `~/.grok/skills` path through `.arg` quotes the tilde and the chmod
/// becomes a no-op (`chmod ... -- '~/.grok/skills'`).
fn make_guest_staged_dir_writable(guest_subdir: &str, name: &str) -> RemoteCommand {
    RemoteCommand::new()
        .literal(format!("chmod -R u+w -- ~/{guest_subdir}/"))
        .arg(name)
        .literal(" 2>/dev/null || true")
}

/// Only preferences with a companion in the copied customization contract.
/// Unknown host settings never enter the guest snapshot.
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ClaudeImportPreferences {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disable_all_hooks: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output_style: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    enabled_plugins: BTreeMap<String, bool>,
}

/// Previously copied bundles remain in the overlay even when removed at source.
/// Keep their identities eligible for explicit host preferences on later starts.
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ClaudeImportSnapshot {
    #[serde(default)]
    preferences: ClaudeImportPreferences,
    #[serde(default)]
    plugin_ids: std::collections::BTreeSet<String>,
}

fn read_claude_import_snapshot(target: &SshTarget) -> Result<ClaudeImportSnapshot> {
    let body = target.capture(
        "if test -e ~/.claude/coop-import.json; then cat ~/.claude/coop-import.json; else printf '{}'; fi",
    )?;
    serde_json::from_str(&body)
        .map_err(|_| anyhow::anyhow!("Invalid Claude import preference snapshot"))
}

/// Claude 2.1.259 discovers immediate, non-hidden skills directories with a
/// plugin manifest, using its name verbatim plus @skills-dir. Sync ownership
/// bookkeeping is a separate contract and fails explicitly instead of copying
/// unrelated installation state or guessing which suppressed plugins may load.
fn claude_skills_plugin_ids(
    source: &std::path::Path,
) -> anyhow::Result<std::collections::BTreeSet<String>> {
    let skills = source.join("skills");
    let entries = match std::fs::read_dir(&skills) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(std::collections::BTreeSet::new());
        }
        Err(error) => return Err(error.into()),
    };
    // Claude's sync registry includes Unicode-normalized claims and escaped
    // legacy names. Importing only some registry state can activate previously
    // suppressed plugins. A dedicated export directory avoids that ambiguity.
    match std::fs::symlink_metadata(skills.join("manifest.json")) {
        Ok(_) => anyhow::bail!(
            "Claude skills sync bookkeeping is not supported by customization import; use a custom config_dir without skills/manifest.json"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut ids = std::collections::BTreeSet::new();
    for entry in entries {
        let entry = entry?;
        let directory_name = entry.file_name();
        let Some(directory_name) = directory_name.to_str() else {
            anyhow::bail!("Claude skill directory names must be UTF-8 for preference import");
        };
        let without_formatting: String = directory_name.chars().filter(|c| !matches!(c,
            '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}'
        )).collect();
        // Claude's hidden-name check lowercases, strips formatting/ADS, and
        // strips trailing dots/spaces. These operations cannot change the
        // leading dot except formatting removal.
        if without_formatting.starts_with('.') {
            continue;
        }
        // Only equality to ASCII "synced" matters here: NFD cannot remove
        // combining marks to create that name. Case folding handles long-s.
        let reserved: String = directory_name.trim_end_matches(['.', ' ']).chars()
            .filter(|c| !matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}'))
            .collect::<String>().to_uppercase().to_lowercase();
        if reserved == "synced" {
            continue;
        }
        if !entry.path().is_dir() {
            continue;
        }
        let bytes = match std::fs::read(entry.path().join(".claude-plugin/plugin.json")) {
            Ok(bytes) => bytes,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        // Do not fall back to the directory basename: that is merely the
        // diagnostic identity of an unloadable plugin in Claude's listing.
        // Fail visibly rather than silently lose a disabled preference.
        let manifest: serde_json::Value = serde_json::from_slice(&bytes)?;
        let name = manifest
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("Claude plugin manifest must contain a string name"))?;
        if name.is_empty() || name.contains(' ') || name.chars().any(|c| matches!(c, '\u{0000}'..='\u{001f}' | '\u{007f}'..='\u{009f}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')) {
            anyhow::bail!("Claude plugin manifest name is invalid; fix the plugin manifest in the configured source");
        }
        ids.insert(format!("{name}@skills-dir"));
    }
    Ok(ids)
}

/// Read the host settings as data only; never invoke host Claude or plugin code.
/// Invalid relevant preferences stop bootstrap rather than silently enabling code.
fn claude_import_preferences(
    source: &Path,
    plugin_ids: &std::collections::BTreeSet<String>,
) -> Result<ClaudeImportPreferences> {
    let body = match std::fs::read_to_string(source.join("settings.json")) {
        Ok(body) => body,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => "{}".to_owned(),
        Err(err) => return Err(err).context("Failed to read host Claude settings"),
    };
    let host: serde_json::Value =
        serde_json::from_str(&body).context("Host Claude settings must be valid JSON")?;
    let host = host
        .as_object()
        .context("Host Claude settings must be an object")?;
    let mut selected = serde_json::Map::new();
    for key in ["disableAllHooks", "outputStyle"] {
        if let Some(value) = host.get(key) {
            if (key == "disableAllHooks" && !value.is_boolean())
                || (key == "outputStyle" && !value.is_string())
            {
                bail!("Invalid host Claude companion preference type for {key}");
            }
            selected.insert(key.to_owned(), value.clone());
        }
    }
    let mut plugins = serde_json::Map::new();
    if let Some(enabled) = host.get("enabledPlugins") {
        let enabled = enabled
            .as_object()
            .context("Host enabledPlugins must be an object")?;
        for id in plugin_ids {
            if let Some(value) = enabled.get(id) {
                if !value.is_boolean() {
                    bail!("Invalid host Claude plugin preference type");
                }
                plugins.insert(id.clone(), value.clone());
            }
        }
    }
    selected.insert("enabledPlugins".to_owned(), plugins.into());
    serde_json::from_value(selected.into()).context("Invalid imported Claude companion preference")
}

/// Restore previous guest values only while the old imported value is still
/// present. A guest edit made after import becomes the baseline on refresh.
fn merge_imported_values(
    target: &mut serde_json::Map<String, serde_json::Value>,
    incoming: &serde_json::Map<String, serde_json::Value>,
    applied: &serde_json::Map<String, serde_json::Value>,
    previous: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    for (key, value) in applied {
        if target.get(key) == Some(value) {
            if let Some(original) = previous.get(key) {
                target.insert(key.clone(), original.clone());
            } else {
                target.remove(key);
            }
        }
    }
    let mut baseline = serde_json::Map::new();
    for (key, value) in incoming {
        if let Some(original) = target.insert(key.clone(), value.clone()) {
            baseline.insert(key.clone(), original);
        }
    }
    baseline
}

/// Atomically carry import ownership with settings, so refresh can remove host
/// overrides without deleting guest preferences. The separate coop-import.json
/// snapshot lets the same narrow preferences survive corrupt-settings recovery.
fn merge_claude_import_preferences(
    existing: &str,
    imported: &ClaudeImportPreferences,
) -> Result<String> {
    const STATE_KEY: &str = "_coopImportedPreferences";
    let mut root: serde_json::Value = serde_json::from_str(existing)?;
    let root = root
        .as_object_mut()
        .context("Claude settings must be an object")?;
    let empty = serde_json::Map::new();
    let state = root.remove(STATE_KEY).unwrap_or_default();
    let applied: ClaudeImportPreferences = serde_json::from_value(
        state
            .get("applied")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({})),
    )
    .map_err(|_| anyhow::anyhow!("Invalid Claude import ownership metadata"))?;
    let previous = state
        .get("previous")
        .and_then(serde_json::Value::as_object)
        .unwrap_or(&empty);
    let mut incoming = serde_json::to_value(imported)?
        .as_object()
        .context("Imported preferences must be an object")?
        .clone();
    let mut applied = serde_json::to_value(applied)?
        .as_object()
        .context("Applied preferences must be an object")?
        .clone();
    let incoming_plugins = incoming
        .remove("enabledPlugins")
        .unwrap_or_else(|| serde_json::json!({}));
    let applied_plugins = applied
        .remove("enabledPlugins")
        .unwrap_or_else(|| serde_json::json!({}));
    let incoming_plugins = incoming_plugins
        .as_object()
        .context("Imported plugins must be an object")?;
    let applied_plugins = applied_plugins
        .as_object()
        .context("Applied plugins must be an object")?;
    let mut baseline = merge_imported_values(root, &incoming, &applied, previous);
    if !incoming_plugins.is_empty() || !applied_plugins.is_empty() {
        let plugins = root
            .entry("enabledPlugins")
            .or_insert_with(|| serde_json::json!({}));
        let plugins = plugins
            .as_object_mut()
            .context("Guest enabledPlugins must be an object")?;
        let plugin_baseline = merge_imported_values(
            plugins,
            incoming_plugins,
            applied_plugins,
            previous
                .get("enabledPlugins")
                .and_then(serde_json::Value::as_object)
                .unwrap_or(&empty),
        );
        baseline.insert("enabledPlugins".to_owned(), plugin_baseline.into());
    }
    if imported.disable_all_hooks.is_some()
        || imported.output_style.is_some()
        || !imported.enabled_plugins.is_empty()
    {
        root.insert(
            STATE_KEY.to_owned(),
            serde_json::json!({"applied": imported, "previous": baseline}),
        );
    }
    serde_json::to_string(root).context("Failed to serialize imported Claude preferences")
}

/// JSON body of the managed `~/.claude/settings.json` written to every guest.
///
/// `skipDangerousModePermissionPrompt: true` pre-accepts bypass mode so that
/// `claude agents` and `claude --bg` honor `--permission-mode
/// bypassPermissions`. Without it, those commands refuse the mode until
/// it has been accepted interactively — a step that never happens on a
/// freshly provisioned VM.
///
/// `defaultMode: "bypassPermissions"` makes bypass the default for every
/// session in the VM, matching coop's design: the VM is the isolation
/// boundary, so per-session permission prompts add no protection.
///
/// The setting must live in user scope (`~/.claude/settings.json`) — Claude
/// Code ignores `skipDangerousModePermissionPrompt` from project settings
/// to prevent untrusted repositories from auto-bypassing the prompt.
///
/// When `local_env` is non-empty (the VM is in local-model mode), its
/// entries are written into the `env` block so Claude Code routes at the
/// local endpoint. Writing them here — rather than via SSH `SendEnv` —
/// makes the routing launch-independent: it applies to `claude` however
/// it is started in the guest, including a shell the user opened
/// themselves.
fn managed_claude_settings_json(local_env: &BTreeMap<String, String>) -> String {
    let mut settings = serde_json::json!({
        "permissions": {
            "defaultMode": "bypassPermissions",
            "skipDangerousModePermissionPrompt": true,
        }
    });
    if !local_env.is_empty() {
        settings["env"] = serde_json::json!(local_env);
    }
    settings.to_string()
}

/// Merge coop's managed permission keys into an existing `settings.json` body.
///
/// Only the managed `permissions` keys are forced; every other key Claude
/// Code writes is preserved (except the coop-managed `env` block — see below)
/// — notably `enabledPlugins` and `extraKnownMarketplaces`, which record
/// installed plugins and marketplaces.
/// Overwriting the whole file (the previous behavior) wiped those on every
/// boot, so plugins installed on first boot vanished from `/plugins` after a
/// stop/start cycle, since plugin install only runs on `BootMode::FirstBoot`.
///
/// An empty body is treated as an empty object. A body that is valid JSON but
/// not an object — or not valid JSON at all — is an error; the caller falls
/// back to writing managed defaults.
///
/// The local-model `env` block is coop-managed, not user state: when
/// `local_env` is non-empty (the VM is in local mode) it is written into the
/// `env` key, and when it is empty (remote mode) any existing `env` key is
/// removed, so switching back from a local model clears stale routing. This
/// mirrors [`managed_claude_settings_json`], which the fallback path uses.
fn merge_managed_claude_settings(
    existing: &str,
    local_env: &BTreeMap<String, String>,
) -> Result<String> {
    let mut root: serde_json::Value = if existing.trim().is_empty() {
        serde_json::Value::Object(serde_json::Map::new())
    } else {
        serde_json::from_str(existing)
            .context("existing ~/.claude/settings.json is not valid JSON")?
    };

    let root_obj = root
        .as_object_mut()
        .context("existing ~/.claude/settings.json is not a JSON object")?;

    let permissions = root_obj
        .entry("permissions")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let permissions_obj = permissions
        .as_object_mut()
        .context("`permissions` in ~/.claude/settings.json is not a JSON object")?;

    permissions_obj.insert(
        "defaultMode".to_string(),
        serde_json::Value::String("bypassPermissions".to_string()),
    );
    permissions_obj.insert(
        "skipDangerousModePermissionPrompt".to_string(),
        serde_json::Value::Bool(true),
    );

    if local_env.is_empty() {
        root_obj.remove("env");
    } else {
        root_obj.insert("env".to_string(), serde_json::json!(local_env));
    }

    serde_json::to_string(&root).context("Failed to serialize merged ~/.claude/settings.json")
}

/// Runs every VM startup and on `coop model` switches. Reads any existing
/// file and merges coop's managed `permissions` keys (and, in local-model
/// mode, the `env` block) into it via [`merge_managed_claude_settings`], so
/// plugin/marketplace state Claude Code persists in this file
/// (`enabledPlugins`, `extraKnownMarketplaces`) survives across reboots except
/// for explicitly imported preferences. A file that cannot be parsed is
/// replaced with managed defaults, then the import snapshot is reapplied.
///
/// The write is staged to a temp file and renamed into place so a
/// `claude` session reading the file concurrently (during a
/// live `coop model` switch) never observes a truncated file. The rename
/// is atomic because the temp file is in the same directory.
fn write_managed_claude_settings(
    target: &SshTarget,
    local_env: &BTreeMap<String, String>,
) -> Result<()> {
    // Read and merge as one fallible step so a read failure falls back to
    // managed defaults rather than aborting boot. `capture` decodes the file as
    // UTF-8, so a non-UTF-8 settings.json fails here; that is corrupt input,
    // handled the same as unparseable JSON below. The realistic Err is exactly
    // that corrupt file, which we want to reset anyway. A transient SSH read
    // failure (read and write are separate connections) is rare and back-to-
    // back with the write that follows; if that is ever shown to lose a
    // readable file in practice, distinguish a non-zero ssh exit from a decode
    // error and `?`-propagate the former.
    // Keep the last snapshot when copying is disabled or its source disappears.
    // Do not recover a corrupt snapshot as empty: that could activate extensions.
    let imported = read_claude_import_snapshot(target)?.preferences;
    let merged = claude_settings_with_import(
        target.capture("cat ~/.claude/settings.json 2>/dev/null || true"),
        local_env,
        &imported,
    )?;
    target
        .exec_with_stdin(
            RemoteCommand::new().literal(
                "mkdir -p ~/.claude && t=\"$(mktemp ~/.claude/settings.json.XXXXXX)\" && \
                 cat > \"$t\" && mv \"$t\" ~/.claude/settings.json",
            ),
            merged.as_bytes(),
        )
        .context("Failed to write managed ~/.claude/settings.json in guest")?;
    tracing::debug!("Wrote managed ~/.claude/settings.json to guest");
    Ok(())
}

/// The normal merge and corrupt-settings recovery share one final import step.
fn claude_settings_with_import(
    existing: Result<String>,
    local_env: &BTreeMap<String, String>,
    imported: &ClaudeImportPreferences,
) -> Result<String> {
    let merged = match existing.and_then(|body| merge_managed_claude_settings(&body, local_env)) {
        Ok(merged) => merged,
        Err(err) => {
            tracing::warn!(
                "Could not read or merge existing ~/.claude/settings.json ({err:#}); \
                 replacing it with managed defaults"
            );
            // Fallback is NOT preservation-safe: replacing the file with managed
            // defaults discards enabledPlugins/extraKnownMarketplaces — the very
            // keys this function exists to keep. Acceptable only because reaching
            // here means the existing file isn't a usable settings object (invalid
            // or non-UTF-8 bytes, malformed JSON, or a non-object `permissions`),
            // which coop never writes; a corrupt file is reset rather than merged.
            managed_claude_settings_json(local_env)
        }
    };

    // Reapply even after settings recovery, before onboarding/plugin/MCP commands.
    merge_claude_import_preferences(&merged, imported)
}

/// Work around Claude Code's onboarding wizard ignoring a forwarded OAuth
/// token (anthropics/claude-code#8938).
///
/// Claude Code's TUI gates the theme/login wizard on `hasCompletedOnboarding`
/// in `~/.claude.json` and ignores `CLAUDE_CODE_OAUTH_TOKEN` for that check, so
/// subscription users land in the wizard even though the token authenticates
/// fine. coop never stages `~/.claude.json` (it is a sibling of the `.claude/`
/// dir, not inside it), so a fresh guest always lacks the flag. Seed it.
///
/// Only runs when the OAuth token is forwarded into the guest — API-key users
/// reach a working session without this, and credential-less guests must keep
/// the interactive login flow. Guarding on the forwarded env (not the host
/// process env) keys the workaround off wherever the token actually reaches the
/// guest, so it keeps working if a dedicated `claude.oauth_token` config field
/// later supersedes `env_forward`.
///
/// Idempotent: once the flag is present, the seeding `claude -p` call is
/// skipped. Delete this whole function when #8938 is fixed upstream.
fn seed_claude_onboarding(session: &SshSession, claude_bin: &GuestPath) -> Result<()> {
    if !session.env.contains("CLAUDE_CODE_OAUTH_TOKEN") {
        return Ok(());
    }
    let target = &session.target;

    if read_claude_json(target)
        .as_deref()
        .is_some_and(onboarding_marked_complete)
    {
        tracing::debug!("Claude onboarding already marked complete; skipping seed");
        return Ok(());
    }

    // Let Claude Code create the file itself so it carries whatever first-run
    // fields the installed version expects, then merge the flag in. Claude
    // writes ~/.claude.json on startup, before the API call `-p` makes
    // completes, so a timeout still leaves the file seeded — and the merge
    // below creates it from scratch if Claude failed to.
    seed_claude_json(session, claude_bin);

    let current = read_claude_json(target);
    let merged = claude_json_with_onboarding_complete(current.as_deref())?;
    write_claude_json(target, &merged)?;
    tracing::info!("Marked Claude onboarding complete in guest (~/.claude.json)");
    Ok(())
}

/// Read `~/.claude.json` from the guest, returning `None` when it is absent,
/// empty, or unreadable. A present file (even non-JSON) comes back verbatim.
///
/// Infallible by design: a read failure (e.g. a non-UTF-8 file, which
/// [`SshTarget::capture`] rejects) must not fail the boot over a cosmetic
/// workaround — it is treated as absent so the merge step rewrites a clean
/// file. A genuine connectivity problem surfaces later at the write.
fn read_claude_json(target: &SshTarget) -> Option<String> {
    match target.capture("cat ~/.claude.json 2>/dev/null || true") {
        Ok(raw) => (!raw.trim().is_empty()).then_some(raw),
        Err(e) => {
            tracing::debug!("Could not read ~/.claude.json ({e:#}); treating as absent");
            None
        }
    }
}

/// Run a throwaway `claude -p` so Claude Code seeds `~/.claude.json`. Best
/// effort: bounded by `timeout` and never fails the boot — the file may still
/// be absent afterwards (handled by the caller), and the API call timing out is
/// the expected case, not an error.
///
/// The 30s bound only needs to outlast Claude writing `~/.claude.json` on
/// startup, which happens well before the `-p` API call returns; it is a
/// safety net against a hung process, not a deadline for the call to succeed.
fn seed_claude_json(session: &SshSession, claude_bin: &GuestPath) {
    tracing::debug!("Seeding ~/.claude.json via `claude -p` to mark onboarding complete");
    let cmd = RemoteCommand::new()
        .literal("timeout 30 ")
        .arg(claude_bin)
        .literal(" -p ok >/dev/null 2>&1 || true");
    if let Err(e) = session.exec(cmd) {
        tracing::debug!("claude -p seed did not complete cleanly (continuing): {e}");
    }
}

/// Write `contents` to `~/.claude.json` in the guest, staged through a temp
/// file and renamed into place so a concurrent reader never sees a truncated
/// file (mirrors [`write_managed_claude_settings`]).
fn write_claude_json(target: &SshTarget, contents: &str) -> Result<()> {
    target
        .exec_with_stdin(
            RemoteCommand::new().literal(
                "t=\"$(mktemp ~/.claude.json.XXXXXX)\" && \
                 cat > \"$t\" && mv \"$t\" ~/.claude.json",
            ),
            contents.as_bytes(),
        )
        .context("Failed to write ~/.claude.json in guest")
}

/// `true` when `claude_json` records completed onboarding. Tolerant: absent
/// flag, `false` flag, a non-object document, or invalid JSON all read as "not
/// complete" so the caller proceeds to seed.
fn onboarding_marked_complete(claude_json: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(claude_json)
        .ok()
        .as_ref()
        .and_then(|v| v.get("hasCompletedOnboarding"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// The contents to write to `~/.claude.json` so the TUI treats the guest as
/// onboarded. Preserves every existing key when `current` parses to a JSON
/// object; otherwise starts from an empty object. Always sets
/// `hasCompletedOnboarding: true`.
fn claude_json_with_onboarding_complete(current: Option<&str>) -> Result<String> {
    let mut obj = current
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .and_then(|v| match v {
            serde_json::Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default();
    obj.insert("hasCompletedOnboarding".to_string(), true.into());
    let rendered = serde_json::to_string_pretty(&serde_json::Value::Object(obj))
        .context("Failed to serialize ~/.claude.json")?;
    Ok(format!("{rendered}\n"))
}

/// The `env` block for a Claude local endpoint, with its host URL
/// rewritten to be reachable from inside the guest. Empty when the VM is
/// not in local mode or no Claude endpoint resolves.
fn claude_local_env(
    state: &ModelState,
    cfg: &CoopConfig,
    guest_host: &str,
    proxy: Option<&crate::proxy::ProxyHandle>,
) -> Result<BTreeMap<String, String>> {
    // Local mode takes precedence over proxy mode: both rewrite the base URL,
    // and a VM switched to local should route at the user's model server.
    if let Some(ep) = local_endpoint(state, state.resolved_claude(&cfg.claude)) {
        let base_url = crate::network::rewrite_host_url(ep.host_url(), guest_host)?;
        return Ok(crate::model_state::claude_env_block(
            base_url.as_str(),
            ep.model(),
            &ep.auth_token_or_default(),
        ));
    }
    // Remote mode + proxy active → point Claude Code at the host-side proxy.
    if let Some(p) = proxy {
        return Ok(crate::model_state::claude_proxy_env_block(
            &p.base_url,
            p.capability_token.expose(),
        ));
    }
    Ok(BTreeMap::new())
}

/// Start the Anthropic credential proxy for this VM when proxy mode applies.
fn start_claude_proxy(
    inst: &crate::config::Instance,
    cfg: &CoopConfig,
    model_state: &ModelState,
    target: &SshTarget,
) -> Result<Option<crate::proxy::ProxyHandle>> {
    start_agent_proxy(
        inst,
        cfg,
        model_state,
        target,
        crate::proxy::Provider::Anthropic,
    )
}

/// Start the `OpenAI` credential proxy for this VM when proxy mode applies.
fn start_codex_proxy(
    inst: &crate::config::Instance,
    cfg: &CoopConfig,
    model_state: &ModelState,
    target: &SshTarget,
) -> Result<Option<crate::proxy::ProxyHandle>> {
    start_agent_proxy(
        inst,
        cfg,
        model_state,
        target,
        crate::proxy::Provider::Openai,
    )
}

/// Start one provider's credential proxy when proxy mode applies (remote model
/// mode + an effective upstream — per-VM override or `[proxy.<provider>]`
/// default), tearing down any stale proxy otherwise. Fails closed: a
/// resolution/spawn failure aborts the boot rather than falling back to
/// forwarding a raw key. Works on both backends — the proxy binds host
/// loopback and is reverse-tunnelled into the guest.
fn start_agent_proxy(
    inst: &crate::config::Instance,
    cfg: &CoopConfig,
    model_state: &ModelState,
    target: &SshTarget,
    provider: crate::proxy::Provider,
) -> Result<Option<crate::proxy::ProxyHandle>> {
    let effective = if model_state.mode == crate::model_state::ModelMode::Remote {
        crate::proxy_state::effective_upstream(inst, provider, &cfg.proxy)?
    } else {
        None
    };
    let Some(upstream) = effective else {
        // Not in proxy mode for this provider: ensure no proxy from a previous
        // boot (e.g. before a switch to local mode, or after the config was
        // removed) keeps running against this instance.
        crate::proxy::stop_provider_checked(inst, provider)?;
        return Ok(None);
    };
    Ok(Some(crate::proxy::start_provider(
        inst, provider, &upstream, target,
    )?))
}

/// The Codex `config.toml` provider keys for this VM: the local-model block in
/// local mode, or the proxy block in remote+proxy mode, with the endpoint's
/// host URL rewritten for the guest. Local mode takes precedence over proxy
/// mode (mirrors [`claude_local_env`]). `None` when neither applies.
fn codex_provider_table(
    state: &ModelState,
    cfg: &CoopConfig,
    guest_host: &str,
    proxy: Option<&crate::proxy::ProxyHandle>,
) -> Result<Option<toml::Table>> {
    if let Some(ep) = local_endpoint(state, state.resolved_codex(&cfg.codex)) {
        let base_url = crate::network::rewrite_host_url(ep.host_url(), guest_host)?;
        return Ok(Some(crate::model_state::codex_local_config(
            base_url.as_str(),
            ep.model(),
        )));
    }
    if let Some(p) = proxy {
        return Ok(Some(crate::model_state::codex_proxy_config(&p.base_url)));
    }
    Ok(None)
}

/// Gate an already-resolved endpoint on the VM being in local mode. In
/// remote mode the materialization is intentionally empty so cloud
/// defaults apply.
fn local_endpoint<'a>(
    state: &ModelState,
    resolved: Option<&'a LocalModel>,
) -> Option<&'a LocalModel> {
    match state.mode {
        crate::model_state::ModelMode::Local => resolved,
        crate::model_state::ModelMode::Remote => None,
    }
}

fn copy_codex_config(
    target: &SshTarget,
    source_dir: Option<&Path>,
    codex: &crate::config::CodexConfig,
    local: Option<&toml::Table>,
    manages_local: bool,
    proxy_active: bool,
    keyring_materialized: bool,
) -> Result<()> {
    // The guest's config.toml holds the Codex CLI's installed `[marketplaces.*]`
    // / `[plugins.*]` tables. We only need to carry them across a *rewrite* of
    // that file, so read the guest config only when a rewrite will actually
    // happen — otherwise the file is left untouched and its state survives on
    // its own (and we skip a needless SSH round-trip).
    let preserved = if codex_config_needs_rewrite(
        source_dir,
        &codex.mcp_servers,
        local,
        manages_local,
        codex.auth,
        keyring_materialized,
    ) {
        read_codex_plugin_state(target)
    } else {
        None
    };

    let staged = stage_codex_files(
        source_dir,
        &codex.mcp_servers,
        local,
        manages_local,
        preserved.as_ref(),
        proxy_active,
        codex.auth,
        keyring_materialized,
    )
    .context("Failed to stage Codex config files")?;
    copy_staged_to_guest(target, &staged, ".codex", "Codex")
}

/// Read the guest's installed Codex marketplace/plugin tables for
/// preservation across a config.toml rewrite. Warns — rather than silently
/// proceeding — when the file is present but the read or parse fails, since
/// the impending rewrite would otherwise drop those tables without a trace.
/// Mirrors `merge_managed_claude_settings`'s warn-on-corrupt handling of
/// `~/.claude/settings.json`. A missing/empty file is the normal first-boot
/// case and yields `None` quietly.
///
/// Note the realistic failure here is a *transient* SSH read of an
/// otherwise-good file, not the corrupt file the Claude path deliberately
/// resets. Since plugin install runs only on `BootMode::FirstBoot`, if this
/// fails on a restart while a rewrite is otherwise triggered, the dropped
/// `[marketplaces.*]`/`[plugins.*]` are not reinstalled by that stop/start —
/// recovery requires recreating the instance (a fresh `FirstBoot`). The
/// warning is that signal.
fn read_codex_plugin_state(target: &SshTarget) -> Option<toml::Table> {
    match target.capture("cat ~/.codex/config.toml 2>/dev/null || true") {
        Ok(existing) => match extract_codex_plugin_state(&existing) {
            Ok(state) => state,
            Err(e) => {
                tracing::warn!(
                    "Could not parse guest ~/.codex/config.toml to preserve installed \
                     Codex marketplaces/plugins across the config refresh; they may be \
                     dropped and need reinstalling: {e:#}"
                );
                None
            }
        },
        Err(e) => {
            tracing::warn!(
                "Could not read guest ~/.codex/config.toml to preserve installed Codex \
                 marketplaces/plugins across the config refresh: {e:#}"
            );
            None
        }
    }
}

/// Guest-owned tables in `~/.codex/config.toml` that coop carries across its
/// own rewrite of that file.
///
/// `marketplaces`/`plugins` are the Codex CLI's installed marketplace
/// registrations and per-plugin enabled state. `projects` holds its
/// per-directory `trust_level` records — without it a user re-approves
/// workspace trust after every `coop stop`/`coop start`, which
/// `auth = "chatgpt"` would otherwise make the norm by forcing a rewrite on
/// every boot.
///
/// Deliberately *not* here: `model` / `model_provider`. Local-model routing
/// and proxy mode overwrite those on purpose, so preserving the guest's copy
/// would fight `coop model`.
const CODEX_PRESERVED_GUEST_TABLES: &[&str] = &["marketplaces", "plugins", "projects"];

/// Extract the guest-owned tables listed in [`CODEX_PRESERVED_GUEST_TABLES`]
/// from a guest `config.toml`, so coop can write them back verbatim when it
/// rewrites the file. Returns `Ok(None)` when the input is empty or carries
/// none of them, and `Err` when it is present but not valid TOML — so the
/// caller can warn rather than silently dropping the tables.
fn extract_codex_plugin_state(config_toml: &str) -> Result<Option<toml::Table>> {
    let parsed = toml::from_str::<TomlValue>(config_toml)
        .context("guest ~/.codex/config.toml is not valid TOML")?;
    let Some(table) = parsed.as_table() else {
        return Ok(None);
    };
    let mut preserved = toml::Table::new();
    for key in CODEX_PRESERVED_GUEST_TABLES {
        if let Some(value) = table.get(*key) {
            preserved.insert((*key).to_string(), value.clone());
        }
    }
    Ok((!preserved.is_empty()).then_some(preserved))
}

fn resolve_config_source_dir(
    config_dir: &ConfigDir,
    default_dir_name: &str,
    label: &str,
) -> Option<PathBuf> {
    let path = match config_dir {
        ConfigDir::Disabled => {
            tracing::debug!("{label} is disabled, skipping");
            return None;
        }
        ConfigDir::Default => {
            let Some(home) = dirs::home_dir() else {
                tracing::debug!("Could not determine home directory, skipping config copy");
                return None;
            };
            home.join(default_dir_name)
        }
        ConfigDir::Custom(path) => path.to_path_buf(),
    };

    if !path.is_dir() {
        if matches!(config_dir, ConfigDir::Custom(_)) {
            tracing::warn!("{label} '{}' does not exist, skipping", path.display());
        } else {
            tracing::debug!(
                "Default config dir {} does not exist, skipping",
                path.display()
            );
        }
        return None;
    }

    Some(path)
}

/// Copy allowlisted entries from source into the target staging directory.
/// How allowlisted directories are copied into staging.
#[derive(Clone, Copy)]
enum TreeCopy {
    /// Follow directory symlinks and copy hidden trees (Claude, Codex).
    Follow,
    /// Skip directory symlinks, hidden directories other than plugin
    /// manifests, and bare git repos (Grok).
    SkipHostTrees,
}

fn stage_selected_files_into(
    source_dir: &Path,
    staging_dir: &Path,
    files: &[&str],
    dirs: &[&str],
    tree: TreeCopy,
) -> Result<()> {
    for file_name in files {
        let src = source_dir.join(file_name);
        if src.is_file() {
            std::fs::copy(&src, staging_dir.join(file_name))
                .with_context(|| format!("Failed to stage {file_name}"))?;
            tracing::debug!("Staged {file_name}");
        }
    }

    for dir_name in dirs {
        let src = source_dir.join(dir_name);
        match tree {
            TreeCopy::SkipHostTrees => {
                let Ok(meta) = std::fs::symlink_metadata(&src) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    tracing::warn!(
                        "Skipping symlink {dir_name}/ (directory links are not copied into the guest)"
                    );
                    continue;
                }
                if meta.is_dir() {
                    copy_dir_recursive(&src, &staging_dir.join(dir_name), tree)
                        .with_context(|| format!("Failed to stage {dir_name}/"))?;
                    tracing::debug!("Staged {dir_name}/");
                }
            }
            TreeCopy::Follow => {
                if src.is_dir() {
                    copy_dir_recursive(&src, &staging_dir.join(dir_name), tree)
                        .with_context(|| format!("Failed to stage {dir_name}/"))?;
                    tracing::debug!("Staged {dir_name}/");
                }
            }
        }
    }

    Ok(())
}

/// Copy allowlisted entries from source into a temporary staging
/// directory. Returns the `TempDir` (caller keeps it alive).
fn stage_selected_files(
    source_dir: &Path,
    files: &[&str],
    dirs: &[&str],
    tree: TreeCopy,
) -> Result<tempfile::TempDir> {
    let staging = tempfile::TempDir::new().context("Failed to create staging directory")?;
    stage_selected_files_into(source_dir, staging.path(), files, dirs, tree)?;
    Ok(staging)
}

/// Top-level Claude content copied verbatim; settings are narrowly merged.
const CLAUDE_ALLOWED_FILES: &[&str] = &["CLAUDE.md", "keybindings.json"];

/// Complete recursive bundles, including plugin-local hooks and monitors.
/// Top-level hooks/, monitors/, routines/ have no supported import contract.
const CLAUDE_ALLOWED_DIRS: &[&str] = &[
    "rules",
    "commands",
    "skills",
    "agents",
    "output-styles",
    "themes",
    "workflows",
];

fn stage_allowed_files(source_dir: &Path) -> Result<tempfile::TempDir> {
    stage_selected_files(
        source_dir,
        CLAUDE_ALLOWED_FILES,
        CLAUDE_ALLOWED_DIRS,
        TreeCopy::Follow,
    )
}

/// Allowlisted files copied verbatim from the host Codex config dir. In proxy
/// mode or `ChatGPT` account-auth mode `auth.json` is dropped (see
/// [`codex_allowed_files`]) so refreshable account tokens do not land on the
/// guest disk through a host-file copy.
const CODEX_ALLOWED_FILES: &[&str] = &["AGENTS.md", "auth.json"];

/// The Codex allowlist for this boot. In proxy mode `~/.codex/auth.json` is
/// dropped because Codex authenticates to the proxy with a capability token.
/// In `ChatGPT` account-auth mode it is dropped because Codex must use the guest
/// keyring instead of a host-copied file.
fn codex_allowed_files(proxy_active: bool, auth: CodexAuthMode) -> Vec<&'static str> {
    if proxy_active || auth.uses_chatgpt_account() {
        CODEX_ALLOWED_FILES
            .iter()
            .copied()
            .filter(|f| *f != "auth.json")
            .collect()
    } else {
        CODEX_ALLOWED_FILES.to_vec()
    }
}

/// Allowlisted directories copied recursively from the host Codex config dir.
const CODEX_ALLOWED_DIRS: &[&str] = &["prompts"];

/// Codex config file merged with managed MCP servers rather than copied verbatim.
const CODEX_CONFIG_FILE: &str = "config.toml";

/// Whether coop will rewrite the guest `~/.codex/config.toml` on this boot:
/// true when the host supplies a `config.toml` base, when managed
/// `mcp_servers` must be merged, when a local-model block is being written or
/// dropped (`manages_local`), when `auth = "chatgpt"` needs the keyring
/// credential store written, or when a previous boot wrote that key and this
/// one must drop it again (`keyring_materialized`). When false the guest file
/// is left untouched, so its installed plugin tables survive without coop
/// round-tripping them.
fn codex_config_needs_rewrite(
    source_dir: Option<&Path>,
    mcp_servers: &std::collections::HashMap<String, McpServerDef>,
    local: Option<&toml::Table>,
    manages_local: bool,
    auth: CodexAuthMode,
    keyring_materialized: bool,
) -> bool {
    source_dir.is_some_and(|path| path.join(CODEX_CONFIG_FILE).is_file())
        || !mcp_servers.is_empty()
        || local.is_some()
        || manages_local
        || auth.uses_chatgpt_account()
        || keyring_materialized
}

#[expect(
    clippy::too_many_arguments,
    reason = "each parameter is an independent, caller-resolved fact about this boot"
)]
fn stage_codex_files(
    source_dir: Option<&Path>,
    mcp_servers: &std::collections::HashMap<String, McpServerDef>,
    local: Option<&toml::Table>,
    manages_local: bool,
    preserved: Option<&toml::Table>,
    proxy_active: bool,
    auth: CodexAuthMode,
    keyring_materialized: bool,
) -> Result<tempfile::TempDir> {
    let staging = tempfile::TempDir::new().context("Failed to create staging directory")?;
    let allowed_files = codex_allowed_files(proxy_active, auth);

    let mut config = match source_dir {
        Some(path) => {
            stage_selected_files_into(
                path,
                staging.path(),
                &allowed_files,
                CODEX_ALLOWED_DIRS,
                TreeCopy::Follow,
            )
            .context("Failed to stage Codex allowlisted files")?;

            let config_path = path.join(CODEX_CONFIG_FILE);
            if config_path.is_file() {
                let content = std::fs::read_to_string(&config_path)
                    .with_context(|| format!("Failed to read {CODEX_CONFIG_FILE}"))?;
                toml::from_str::<TomlValue>(&content)
                    .with_context(|| format!("Failed to parse Codex {CODEX_CONFIG_FILE}"))?
            } else {
                TomlValue::Table(toml::map::Map::default())
            }
        }
        None => TomlValue::Table(toml::map::Map::default()),
    };

    let resolved_servers = resolve_codex_mcp_servers(mcp_servers)?;
    if !resolved_servers.is_empty() {
        let TomlValue::Table(root) = &mut config else {
            bail!("Codex {CODEX_CONFIG_FILE} must deserialize to a TOML table");
        };
        if root.contains_key("mcp_servers") {
            tracing::warn!(
                "Replacing existing [mcp_servers] in Codex {CODEX_CONFIG_FILE} with servers from coop config"
            );
        }
        root.insert(
            "mcp_servers".to_string(),
            TomlValue::try_from(resolved_servers)
                .context("Failed to serialize Codex MCP servers")?,
        );
    }

    if let Some(local) = local {
        let TomlValue::Table(root) = &mut config else {
            bail!("Codex {CODEX_CONFIG_FILE} must deserialize to a TOML table");
        };
        // Local-model routing overrides any model/provider the user's own
        // config.toml set; switching back to remote drops these keys
        // because the file is rebuilt from source each time.
        for (key, value) in local {
            root.insert(key.clone(), value.clone());
        }
    }

    {
        let TomlValue::Table(root) = &mut config else {
            bail!("Codex {CODEX_CONFIG_FILE} must deserialize to a TOML table");
        };
        // This setting is coop-owned in both modes. ChatGPT mode prepends the
        // managed value during serialization below; API-key mode leaves it
        // absent so a host setting cannot make the guest wrapper demand an
        // unnecessary keyring password.
        root.remove("cli_auth_credentials_store");
    }

    // The Codex CLI records installed marketplaces under `[marketplaces.*]`
    // and per-plugin enabled state under `[plugins.*]` in config.toml. Since
    // this rewrite would otherwise clobber them on every stop/start, drop any
    // `marketplaces`/`plugins` carried in from the *host* base (host-side
    // Codex state must not leak into the guest) and overlay the guest's own
    // tables read back in `copy_codex_config`. This mirrors the guest-side
    // `merge_managed_claude_settings` preservation of `enabledPlugins` /
    // `extraKnownMarketplaces`.
    {
        let TomlValue::Table(root) = &mut config else {
            bail!("Codex {CODEX_CONFIG_FILE} must deserialize to a TOML table");
        };
        for key in CODEX_PRESERVED_GUEST_TABLES {
            root.remove(*key);
        }
        if let Some(preserved) = preserved {
            for (key, value) in preserved {
                root.insert(key.clone(), value.clone());
            }
        }
    }

    // `manages_local` forces a rewrite even with no other content so that
    // switching back to remote drops a previously-written provider block.
    // `preserved` alone does not force a write: when nothing else triggers a
    // rewrite the guest's config.toml is left untouched, so its plugin state
    // survives without coop having to round-trip it. This must stay in sync
    // with the gate in `copy_codex_config` that decides whether to read the
    // guest config at all — hence the shared predicate.
    let should_write_config = codex_config_needs_rewrite(
        source_dir,
        mcp_servers,
        local,
        manages_local,
        auth,
        keyring_materialized,
    );

    if should_write_config {
        let serialized = toml::to_string(&config)
            .with_context(|| format!("Failed to serialize Codex {CODEX_CONFIG_FILE}"))?;
        let serialized = if auth.uses_chatgpt_account() {
            format!("cli_auth_credentials_store = \"keyring\"\n{serialized}")
        } else {
            serialized
        };
        std::fs::write(staging.path().join(CODEX_CONFIG_FILE), serialized)
            .with_context(|| format!("Failed to stage Codex {CODEX_CONFIG_FILE}"))?;
    }

    Ok(staging)
}

fn codex_source_has_bootstrap_content(source_dir: Option<&Path>) -> bool {
    source_dir.is_some_and(|path| {
        CODEX_ALLOWED_FILES.iter().any(|f| path.join(f).is_file())
            || path.join(CODEX_CONFIG_FILE).is_file()
            || CODEX_ALLOWED_DIRS.iter().any(|d| path.join(d).is_dir())
    })
}

fn codex_bootstrap_needed(
    source_dir: Option<&Path>,
    mcp_servers: &std::collections::HashMap<String, McpServerDef>,
    has_plugins: bool,
    auth: CodexAuthMode,
) -> bool {
    codex_source_has_bootstrap_content(source_dir)
        || !mcp_servers.is_empty()
        || has_plugins
        || auth.uses_chatgpt_account()
}

fn resolve_codex_mcp_servers(
    mcp_servers: &std::collections::HashMap<String, McpServerDef>,
) -> Result<std::collections::HashMap<String, McpServerDef>> {
    resolve_mcp_header_secrets("Codex MCP server", mcp_servers)
}

fn resolve_mcp_header_secrets(
    label: &str,
    mcp_servers: &std::collections::HashMap<String, McpServerDef>,
) -> Result<std::collections::HashMap<String, McpServerDef>> {
    let mut resolved = std::collections::HashMap::with_capacity(mcp_servers.len());
    for (name, def) in mcp_servers {
        let mut cloned = def.clone();
        cloned.resolve_header_secrets(label, name)?;
        resolved.insert(name.clone(), cloned);
    }
    Ok(resolved)
}

/// Hidden directories (`.git`, `.venv`, caches) and bare git repos
/// (`lkml-19.git`) are host-machine state, not guest config.
/// `.grok-plugin` and `.claude-plugin` are plugin manifests and are copied.
fn is_host_only_dir(name: &std::ffi::OsStr) -> bool {
    let Some(n) = name.to_str() else {
        return false;
    };
    if n == ".grok-plugin" || n == ".claude-plugin" {
        return false;
    }
    n.starts_with('.')
        || std::path::Path::new(n)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("git"))
}

/// Recursively copy a directory tree.
///
/// [`TreeCopy::Follow`] materializes directory symlinks and hidden trees
/// (Claude/Codex). [`TreeCopy::SkipHostTrees`] leaves those out so a Grok
/// host skill tree cannot drag a checkout, venv, or lore object store into
/// the guest. Plugin manifest directories (`.grok-plugin`,
/// `.claude-plugin`) are still copied.
fn copy_dir_recursive(src: &Path, dst: &Path, tree: TreeCopy) -> Result<()> {
    std::fs::create_dir_all(dst).with_context(|| format!("Failed to create {}", dst.display()))?;
    for entry in
        std::fs::read_dir(src).with_context(|| format!("Failed to read {}", src.display()))?
    {
        let entry = entry.context("Failed to read directory entry")?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if matches!(tree, TreeCopy::SkipHostTrees) {
            let meta = std::fs::symlink_metadata(&src_path)
                .with_context(|| format!("Failed to stat {}", src_path.display()))?;
            if meta.file_type().is_symlink()
                && std::fs::metadata(&src_path).is_ok_and(|m| m.is_dir())
            {
                tracing::warn!("Skipping directory symlink {}", src_path.display());
                continue;
            }
            if meta.is_dir() && is_host_only_dir(&entry.file_name()) {
                tracing::debug!("Skipping host-only directory {}", src_path.display());
                continue;
            }
        }
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path, tree)?;
        } else {
            if dst_path.exists() {
                let mut perms = std::fs::metadata(&dst_path)
                    .with_context(|| format!("Failed to stat {}", dst_path.display()))?
                    .permissions();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    perms.set_mode(perms.mode() | 0o200);
                }
                std::fs::set_permissions(&dst_path, perms).with_context(|| {
                    format!("Failed to make {} owner-writable", dst_path.display())
                })?;
            }
            std::fs::copy(&src_path, &dst_path).with_context(|| {
                format!(
                    "Failed to copy {} -> {}",
                    src_path.display(),
                    dst_path.display()
                )
            })?;
        }
    }
    Ok(())
}

const GUEST_MARKETPLACE_DIR: &str = "~/.coop/marketplaces";

/// Resolve a marketplace source for a guest `plugin marketplace add`.
///
/// A local absolute directory is copied into the guest's marketplace dir
/// and its guest-side path is returned; a URL / GitHub slug / `owner/repo`
/// shorthand is passed through unchanged. `made_dir` tracks whether the
/// guest marketplace dir has been created yet so it is only `mkdir -p`'d
/// once per install pass. Shared by the Claude and Codex marketplace
/// installers; `tool` (`"claude"` / `"codex"` / `"grok"`) namespaces the
/// copy dir so two local marketplaces with the same directory basename —
/// one per agent — do not overwrite each other in the guest.
fn stage_marketplace_source(
    session: &SshSession,
    tool: &str,
    source: &str,
    made_dir: &mut bool,
) -> Result<String> {
    let local_path = Path::new(source);
    if !(local_path.is_absolute() && local_path.is_dir()) {
        return Ok(source.to_string());
    }

    let tool_dir = format!("{GUEST_MARKETPLACE_DIR}/{tool}");
    if !*made_dir {
        session
            .target
            .exec(RemoteCommand::new().literal(format!("mkdir -p {tool_dir}")))?;
        *made_dir = true;
    }
    let dir_name = local_path
        .file_name()
        .context("marketplace path has no directory name")?
        .to_string_lossy();
    let remote = GuestPath::new(format!("{tool_dir}/{dir_name}"));
    tracing::info!(
        "Copying local marketplace to guest: {} -> {remote}",
        local_path.display()
    );
    session
        .target
        .scp_to_recursive(&HostPath::from(local_path), &remote)
        .with_context(|| {
            format!(
                "Failed to copy marketplace '{}' to guest",
                local_path.display()
            )
        })?;
    Ok(remote.to_string())
}

pub(crate) fn install_marketplaces(
    session: &SshSession,
    claude_bin: &GuestPath,
    marketplaces: &[String],
) -> Result<()> {
    let mut made_dir = false;
    for source in marketplaces {
        let guest_source = stage_marketplace_source(session, "claude", source, &mut made_dir)?;
        tracing::info!("Adding marketplace: {guest_source}");
        let cmd = RemoteCommand::new()
            .arg(claude_bin)
            .literal(" plugin marketplace add ")
            .arg(&guest_source)
            .literal(" --scope user");
        session
            .exec(cmd)
            .with_context(|| format!("Failed to add marketplace '{source}'"))?;
    }
    Ok(())
}

pub(crate) fn install_plugins(
    session: &SshSession,
    claude_bin: &GuestPath,
    plugins: &[String],
) -> Result<()> {
    for plugin in plugins {
        tracing::info!("Installing plugin: {plugin}");
        let cmd = RemoteCommand::new()
            .arg(claude_bin)
            .literal(" plugin install ")
            .arg(plugin)
            .literal(" -s user");
        session
            .exec(cmd)
            .with_context(|| format!("Failed to install plugin '{plugin}'"))?;
    }
    Ok(())
}

/// Register Codex marketplaces via `codex plugin marketplace add`.
///
/// Unlike Claude's `claude plugin marketplace add`, the Codex CLI takes
/// no `--scope` flag; the registration is written to `~/.codex/config.toml`
/// under `[marketplaces.<name>]`. Local directories are copied into the
/// guest first, mirroring [`install_marketplaces`].
pub(crate) fn install_codex_marketplaces(
    session: &SshSession,
    codex_bin: &GuestPath,
    marketplaces: &[String],
) -> Result<()> {
    let mut made_dir = false;
    for source in marketplaces {
        let guest_source = stage_marketplace_source(session, "codex", source, &mut made_dir)?;
        tracing::info!("Adding Codex marketplace: {guest_source}");
        let cmd = RemoteCommand::new()
            .arg(codex_bin)
            .literal(" plugin marketplace add ")
            .arg(&guest_source);
        session
            .exec(cmd)
            .with_context(|| format!("Failed to add Codex marketplace '{source}'"))?;
    }
    Ok(())
}

/// Install Codex plugins via `codex plugin add <plugin[@marketplace]>`.
///
/// The subcommand is `add` (not `install`, as for Claude), and there is
/// no `-s user` scope flag; enabled state is recorded in
/// `~/.codex/config.toml` under `[plugins.<name>]`.
pub(crate) fn install_codex_plugins(
    session: &SshSession,
    codex_bin: &GuestPath,
    plugins: &[String],
) -> Result<()> {
    for plugin in plugins {
        tracing::info!("Installing Codex plugin: {plugin}");
        let cmd = RemoteCommand::new()
            .arg(codex_bin)
            .literal(" plugin add ")
            .arg(plugin);
        session
            .exec(cmd)
            .with_context(|| format!("Failed to install Codex plugin '{plugin}'"))?;
    }
    Ok(())
}

/// Register Grok Build marketplaces via `grok plugin marketplace add`.
///
/// Local directories are copied into the guest first, mirroring
/// [`install_marketplaces`].
pub(crate) fn install_grok_marketplaces(
    session: &SshSession,
    grok_bin: &GuestPath,
    marketplaces: &[String],
) -> Result<()> {
    let mut made_dir = false;
    for source in marketplaces {
        let guest_source = stage_marketplace_source(session, "grok", source, &mut made_dir)?;
        tracing::info!("Adding Grok Build marketplace: {guest_source}");
        let cmd = RemoteCommand::new()
            .arg(grok_bin)
            .literal(" plugin marketplace add ")
            .arg(&guest_source);
        session
            .exec(cmd)
            .with_context(|| format!("Failed to add Grok Build marketplace '{source}'"))?;
    }
    Ok(())
}

/// Install Grok Build plugins via `grok plugin install <source> --trust`.
///
/// `--trust` is required: without it Grok prints a warning and stops,
/// which would fail first-boot bootstrap.
pub(crate) fn install_grok_plugins(
    session: &SshSession,
    grok_bin: &GuestPath,
    plugins: &[String],
) -> Result<()> {
    for plugin in plugins {
        tracing::info!("Installing Grok Build plugin: {plugin}");
        let cmd = RemoteCommand::new()
            .arg(grok_bin)
            .literal(" plugin install ")
            .arg(plugin)
            .literal(" --trust");
        session
            .exec(cmd)
            .with_context(|| format!("Failed to install Grok Build plugin '{plugin}'"))?;
    }
    Ok(())
}

fn register_mcp_servers(
    session: &SshSession,
    claude_bin: &GuestPath,
    servers: &std::collections::HashMap<String, McpServerDef>,
) -> Result<()> {
    for (name, def) in servers {
        tracing::info!("Registering MCP server: {name}");

        let mut resolved = def.clone();
        resolved.resolve_header_secrets("MCP server", name)?;

        let json = serde_json::to_string(&resolved)
            .context("Failed to serialize MCP server definition")?;
        let cmd = RemoteCommand::new()
            .arg(claude_bin)
            .literal(" mcp add-json -s user ")
            .arg(name)
            .literal(" ")
            .arg(&json);
        session
            .exec(cmd)
            .with_context(|| format!("Failed to register MCP server '{name}'"))?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) enum CloneRecovery<'a> {
    NewVm,
    Reprovision(&'a crate::config::InstanceName),
}

/// Clone a git repository inside the guest VM via SSH.
///
/// Clone with the same explicit VM credential decision used for sessions.
/// The token travels through stdin and never appears on argv.
pub(crate) fn clone_git_repo(
    target: &SshTarget,
    github: Option<&GitHubAuth>,
    repo_url: &str,
    selection: &crate::github_assignment::GitHubSelection,
    recovery: CloneRecovery<'_>,
) -> Result<()> {
    validate_clone_url(repo_url)?;
    let display_url = safe_clone_url(repo_url);
    tracing::info!("Cloning {display_url} into guest /workspace");

    let is_github = is_github_https_url(repo_url);
    let token = if is_github {
        resolve_clone_token(github, selection, &HostGitHubTokenSources)?
    } else {
        None
    };

    let result = match token.as_deref() {
        Some(t) => clone_with_token(target, repo_url, t),
        None => clone_without_auth(target, repo_url),
    }
    .map_err(|_| anyhow::anyhow!("Guest clone command failed"));

    let token_attempted = token.is_some();
    result.with_context(|| {
        clone_failure_context(&display_url, is_github, token_attempted, recovery)
    })?;

    tracing::info!("Repository cloned to /workspace");
    Ok(())
}

fn clone_failure_context(
    display_url: &str,
    is_github: bool,
    token_attempted: bool,
    recovery: CloneRecovery<'_>,
) -> String {
    if token_attempted {
        return format!("Failed to clone {display_url} in guest using the selected token");
    }
    if !is_github {
        return format!("Failed to clone {display_url} in guest");
    }
    let retry = match recovery {
        CloneRecovery::NewVm => {
            "rerun `coop up --git-repo <url> --pat-entry OWNER/REPO` with an existing PAT entry"
                .to_string()
        }
        CloneRecovery::Reprovision(name) => format!(
            "bind a configured entry with `coop github assign-pat --vm {name} --repo OWNER/REPO`, then retry reprovisioning"
        ),
    };
    format!(
        "Failed to clone {display_url} in guest. If this is a private repo, {retry}, \
         or choose github = \"auto\"/\"env\"."
    )
}

pub(crate) fn validate_clone_url(repo_url: &str) -> Result<()> {
    if repo_url.chars().any(char::is_control) {
        bail!("--git-repo URL contains control characters");
    }
    if let Ok(url) = url::Url::parse(repo_url) {
        let public_ssh_user = matches!(url.scheme(), "ssh" | "git+ssh")
            && url.username() == "git"
            && url.password().is_none();
        if (!url.username().is_empty() || url.password().is_some()) && !public_ssh_user {
            bail!(
                "--git-repo URL userinfo is unsupported; use a VM PAT binding or github = \"auto\"/\"env\""
            );
        }
        if url.query().is_some() || url.fragment().is_some() {
            bail!("--git-repo URL query and fragment are unsupported");
        }
    }
    Ok(())
}

/// Resolve only the selected mode. The clone URL is never an authority input.
fn resolve_clone_token(
    strategy: Option<&GitHubAuth>,
    selection: &crate::github_assignment::GitHubSelection,
    sources: &impl GitHubTokenSources,
) -> Result<Option<String>> {
    resolve_github_token(strategy, selection, sources)
}

pub(crate) fn safe_clone_url(raw: &str) -> String {
    let Ok(mut url) = url::Url::parse(raw) else {
        return "<clone target>".to_string();
    };
    if url.set_username("").is_err() || url.set_password(None).is_err() {
        return "<clone target>".to_string();
    }
    url.set_query(None);
    url.set_fragment(None);
    format!("{:?}", url.as_str())
}

fn clone_without_auth(target: &SshTarget, repo_url: &str) -> Result<()> {
    let cmd = RemoteCommand::new()
        .literal(
            "sudo mkdir -p /workspace && \
             sudo chown $(whoami):$(whoami) /workspace && \
             git clone --end-of-options ",
        )
        .arg(repo_url)
        .literal(
            " /workspace && \
             echo 'Repository cloned to /workspace'",
        );
    target.exec(cmd)
}

fn clone_with_token(target: &SshTarget, repo_url: &str, token: &str) -> Result<()> {
    let mut stdin = Vec::with_capacity(token.len() + 1);
    stdin.extend_from_slice(token.as_bytes());
    stdin.push(b'\n');
    target.exec_with_stdin(build_clone_with_token_script(repo_url), &stdin)
}

/// Build the remote shell script that reads a GitHub token from stdin and
/// uses it via a one-shot git credential helper to clone `repo_url`.
///
/// Separated from `clone_with_token` so the script template can be
/// unit-tested without spawning ssh.
fn build_clone_with_token_script(repo_url: &str) -> RemoteCommand {
    // The remote shell reads the token from stdin into GH_TOKEN, exports it
    // so the credential helper subshell inherits it, then clones with a
    // one-shot helper that returns the token to git. The single quotes
    // around the helper preserve `$GH_TOKEN` for expansion inside the
    // helper's subshell (not at script-parse time).
    RemoteCommand::new()
        .literal(
            "set -eu\n\
             IFS= read -r GH_TOKEN\n\
             export GH_TOKEN\n\
             sudo mkdir -p /workspace\n\
             sudo chown \"$(whoami):$(whoami)\" /workspace\n\
             git -c credential.helper= -c credential.helper='!f() { echo username=x-access-token; echo \"password=$GH_TOKEN\"; }; f' clone --end-of-options ",
        )
        .arg(repo_url)
        .literal(
            " /workspace\n\
             echo 'Repository cloned to /workspace'\n",
        )
}

/// Returns true when `url` is an `https://github.com/...` URL with no userinfo.
fn is_github_https_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    matches!(rest.split_once('/'), Some((host, _)) if host == "github.com")
}

/// Run `gh auth token` and return the trimmed stdout, if any.
fn gh_auth_token() -> Option<String> {
    Command::new("gh")
        .args(["auth", "token"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|t| !t.is_empty())
}

// ── Helpers ───────────────────────────────────────────────────

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "tests")]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn failed_firecracker_reconfigure_rolls_back_only_when_stopped() {
        let rolled_back = std::cell::Cell::new(false);
        let error = recover_firecracker_machine_start(
            "example",
            anyhow::anyhow!("start failed"),
            Ok(true),
            || {
                rolled_back.set(true);
                Ok(())
            },
        );
        assert!(!rolled_back.get());
        assert!(error.to_string().contains("still running"), "{error:#}");

        let error = recover_firecracker_machine_start(
            "example",
            anyhow::anyhow!("start failed"),
            Err(anyhow::anyhow!("probe failed")),
            || {
                rolled_back.set(true);
                Ok(())
            },
        );
        assert!(!rolled_back.get());
        assert!(
            error.to_string().contains("Could not determine"),
            "{error:#}"
        );

        let error = recover_firecracker_machine_start(
            "example",
            anyhow::anyhow!("start failed"),
            Ok(false),
            || {
                rolled_back.set(true);
                Ok(())
            },
        );
        assert!(rolled_back.get());
        assert!(error.to_string().contains("restored"), "{error:#}");

        let error = recover_firecracker_machine_start(
            "example",
            anyhow::anyhow!("start failed"),
            Ok(false),
            || Err(anyhow::anyhow!("rollback failed")),
        );
        assert!(error.to_string().contains("rollback failed"), "{error:#}");
        assert!(format!("{error:#}").contains("start failed"));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn machine_resource_transition_retains_operation_lock() {
        let root = crate::test_support::private_tempdir().unwrap();
        let inst = Instance {
            name: crate::config::InstanceName::new("test").unwrap(),
            index: crate::config::InstanceIndex::new(0).unwrap(),
            dir: root.path().join("instance"),
            image: ImageName::new("default").unwrap(),
            firecracker_control: FirecrackerControlMode::LegacyTcp,
        };
        let cfg = CoopConfig::default();
        crate::vm::FirecrackerVm::new(&cfg, &inst)
            .configure()
            .unwrap();
        let backend = FirecrackerBackend::new();
        let stopped = backend.as_stopped(inst.clone()).unwrap();
        let operation = backend
            .set_machine_resources(&cfg, stopped, Some(cfg.vm.mem_size_mib), None, false)
            .unwrap();
        assert!(
            crate::fs_util::lock_sibling_bounded(&inst.dir, Duration::from_millis(100)).is_err()
        );
        drop(operation);
        assert!(
            crate::fs_util::lock_sibling_bounded(&inst.dir, Duration::from_millis(100)).is_ok()
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn start_rejects_unknown_pid_before_boot_mutation() {
        let root = crate::test_support::private_tempdir().unwrap();
        let inst = Instance {
            name: crate::config::InstanceName::new("test").unwrap(),
            index: crate::config::InstanceIndex::new(0).unwrap(),
            dir: root.path().join("instance"),
            image: ImageName::new("default").unwrap(),
            firecracker_control: FirecrackerControlMode::LegacyTcp,
        };
        std::fs::create_dir(&inst.dir).unwrap();
        std::fs::write(inst.pid_file_path(), "invalid-pid").unwrap();
        std::fs::write(inst.rootfs_path(), "disk sentinel").unwrap();

        let error = FirecrackerBackend::new()
            .start_existing(&CoopConfig::default(), &inst)
            .unwrap_err()
            .to_string();
        assert!(error.contains("Invalid Firecracker PID file"), "{error}");
        assert_eq!(
            std::fs::read_to_string(inst.rootfs_path()).unwrap(),
            "disk sentinel"
        );
        assert_eq!(
            std::fs::read_to_string(inst.pid_file_path()).unwrap(),
            "invalid-pid"
        );
    }

    #[test]
    fn lima_stop_reprobes_state_without_rebuilding_ssh_target() {
        let Ok(root) = std::env::var("COOP_TEST_LIMA_STOP_ROOT") else {
            let root = crate::test_support::private_tempdir().unwrap();
            let script = root.path().join("limactl");
            std::fs::write(&script, "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$COOP_TEST_LIMA_STOP_CALLS\"\ncase \"$1\" in\n list) echo '{\"name\":\"coop-test\",\"status\":\"Running\"}';;\n stop) exit 0;;\nesac\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "backend::tests::lima_stop_reprobes_state_without_rebuilding_ssh_target",
                ])
                .env("COOP_TEST_LIMA_STOP_ROOT", root.path())
                .env("COOP_TEST_LIMA_STOP_CALLS", root.path().join("calls"))
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        root.path().display(),
                        std::env::var("PATH").unwrap_or_default()
                    ),
                )
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let calls = std::fs::read_to_string(root.path().join("calls")).unwrap();
            assert_eq!(
                calls.lines().filter(|line| *line == "list --json").count(),
                1
            );
            assert!(calls.contains("stop coop-test"), "{calls}");
            return;
        };

        let root = PathBuf::from(root);
        let inst = Instance {
            name: crate::config::InstanceName::new("test").unwrap(),
            index: crate::config::InstanceIndex::new(0).unwrap(),
            dir: root.join("instance"),
            image: ImageName::new("default").unwrap(),
            firecracker_control: FirecrackerControlMode::LegacyTcp,
        };
        std::fs::create_dir(&inst.dir).unwrap();
        let target = SshTarget::tcp(
            Hostname::new("localhost").unwrap(),
            NonZeroU16::new(22).unwrap(),
            SshUser::new("ubuntu").unwrap(),
            root.join("key"),
            SshHostToolsConfig::default(),
        );
        let (_, outcome) = LimaBackend::new()
            .stop(&CoopConfig::default(), RunningInstance::new(inst, target))
            .unwrap();
        assert_eq!(outcome, StopOutcome::StoppedRunning);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn stop_reprobes_after_acquiring_operation_lock() {
        let root = crate::test_support::private_tempdir().unwrap();
        let inst = Instance {
            name: crate::config::InstanceName::new("test").unwrap(),
            index: crate::config::InstanceIndex::new(0).unwrap(),
            dir: root.path().join("instance"),
            image: ImageName::new("default").unwrap(),
            firecracker_control: FirecrackerControlMode::LegacyTcp,
        };
        std::fs::create_dir(&inst.dir).unwrap();
        inst.save().unwrap();
        let cfg = CoopConfig::default();
        let backend = FirecrackerBackend::new();
        let target = backend.ssh_target(&cfg, &inst).unwrap();
        let lock = lock_instance_operation(&inst).unwrap();
        let stale_running = RunningInstance::new(inst, target);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            done_tx.send(backend.stop(&cfg, stale_running)).unwrap();
        });

        // Another stop completed before this token reached the operation lock.
        assert!(done_rx.recv_timeout(Duration::from_millis(150)).is_err());
        drop(lock);
        let (_, outcome) = done_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(outcome, StopOutcome::AlreadyStopped);
        thread.join().unwrap();
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn stopped_probe_holds_lock_until_disk_mutation_finishes() {
        let root = crate::test_support::private_tempdir().unwrap();
        let inst = Instance {
            name: crate::config::InstanceName::new("test").unwrap(),
            index: crate::config::InstanceIndex::new(0).unwrap(),
            dir: root.path().join("instance"),
            image: ImageName::new("default").unwrap(),
            firecracker_control: FirecrackerControlMode::LegacyTcp,
        };
        std::fs::create_dir(&inst.dir).unwrap();
        let disk = inst.dir.join("rootfs.ext4");
        std::fs::write(&disk, "before").unwrap();
        let backend = FirecrackerBackend::new();
        let stopped = backend.as_stopped(inst.clone()).unwrap();

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let mut cfg = CoopConfig::default();
        cfg.claude.config_dir = ConfigDir::Custom(crate::config::ConfigPath::new(
            root.path().join("missing-claude-config"),
        ));
        let thread = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            done_tx
                .send(backend.start_existing(&cfg, &inst).is_err())
                .unwrap();
        });
        started_rx.recv().unwrap();
        assert!(done_rx.recv_timeout(Duration::from_millis(150)).is_err());
        std::fs::write(&disk, "after").unwrap();
        drop(stopped);
        assert!(done_rx.recv_timeout(Duration::from_secs(5)).unwrap());
        thread.join().unwrap();
        assert_eq!(std::fs::read_to_string(&disk).unwrap(), "after");
    }

    const SAMPLE_OUTPUT: &str = "\
0.12 0.08 0.03 1/42 1234
MemTotal:        2048000 kB
MemFree:          512000 kB
MemAvailable:    1024000 kB
Buffers:          128000 kB
Filesystem     1M-blocks  Used Available Use% Mounted on
/dev/vda1          20480  3200     16000  17% /
";

    fn ssh_test_target() -> SshTarget {
        SshTarget::tcp(
            Hostname::new("192.0.2.1").unwrap(),
            NonZeroU16::new(22).unwrap(),
            SshUser::new("ubuntu").unwrap(),
            PathBuf::from("/tmp/test-key"),
            SshHostToolsConfig::default(),
        )
    }

    #[test]
    fn vsock_readiness_retries_absent_socket_but_reports_invalid_parent() {
        let directory = crate::test_support::private_tempdir().unwrap();
        let parent = directory.path().join("file");
        let target_for = |socket_path| {
            SshTarget::firecracker_vsock_with_proxy(
                socket_path,
                NonZeroU32::new(22).unwrap(),
                PathBuf::from("/usr/bin/coop"),
                SshUser::new("ubuntu").unwrap(),
                PathBuf::from("/tmp/test-key"),
                SshHostToolsConfig::default(),
            )
        };

        assert!(
            !target_for(directory.path().join("missing.sock"))
                .transport_is_reachable(Duration::from_millis(50))
                .unwrap()
        );
        std::fs::write(&parent, "not a directory").unwrap();
        let error = target_for(parent.join("vsock.sock"))
            .transport_is_reachable(Duration::from_millis(50))
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("Not a directory"),
            "{error:#}"
        );
    }

    #[test]
    fn firecracker_and_lima_style_tcp_targets_preserve_identity() {
        let firecracker = ssh_test_target();
        let lima = SshTarget::tcp(
            Hostname::new("127.0.0.1").unwrap(),
            NonZeroU16::new(60022).unwrap(),
            SshUser::new("lima").unwrap(),
            PathBuf::from("/tmp/lima-key"),
            SshHostToolsConfig::default(),
        );

        assert_eq!(firecracker.addr(), "ubuntu@192.0.2.1");
        assert_eq!(firecracker.connection_description(), "192.0.2.1:22");
        assert_eq!(lima.addr(), "lima@127.0.0.1");
        assert_eq!(lima.connection_description(), "127.0.0.1:60022");
        assert_ne!(firecracker.control_path(), lima.control_path());
        assert_eq!(
            firecracker.control_path(),
            firecracker.clone().control_path()
        );
        let mut old_hasher = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(
            &(
                Hostname::new("192.0.2.1").unwrap(),
                NonZeroU16::new(22).unwrap(),
            ),
            &mut old_hasher,
        );
        #[expect(clippy::cast_possible_truncation)]
        let old_short = std::hash::Hasher::finish(&old_hasher) as u32;
        assert_eq!(
            firecracker
                .control_path()
                .file_name()
                .unwrap()
                .to_string_lossy(),
            format!("coop-{old_short:08x}.sock")
        );
    }

    #[test]
    fn persisted_firecracker_control_mode_selects_one_transport_without_fallback() {
        let root = crate::test_support::private_tempdir().unwrap();
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.path()),
            ..CoopConfig::default()
        };
        let mut inst = Instance {
            name: crate::config::InstanceName::new("test").unwrap(),
            index: crate::config::InstanceIndex::new(0).unwrap(),
            dir: root.path().join("instance"),
            image: ImageName::new("default").unwrap(),
            firecracker_control: FirecrackerControlMode::LegacyTcp,
        };
        crate::fs_util::private_dir(&inst.dir).unwrap();
        inst.save().unwrap();

        let tcp = firecracker_ssh_target(&cfg, &inst).unwrap();
        assert_eq!(tcp.connection_description(), "172.16.0.2:22");
        assert_eq!(tcp.proxy_command_option().unwrap(), "ProxyCommand=none");

        inst.firecracker_control = FirecrackerControlMode::Vsock;
        let vsock = firecracker_ssh_target(&cfg, &inst).unwrap();
        assert_eq!(
            vsock.connection_description(),
            format!("vsock:{}:22", inst.vsock_path().display())
        );
        assert!(
            vsock
                .proxy_command_option()
                .unwrap()
                .contains("__vsock-proxy")
        );
        assert!(!vsock.transport_is_reachable(Duration::ZERO).unwrap());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn firecracker_vsock_control_rejects_legacy_image_metadata() {
        let root = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.path()),
            ..CoopConfig::default()
        };
        let image = ImageName::new("legacy").unwrap();
        crate::fs_util::private_dir(&cfg.image_dir(&image)).unwrap();
        std::fs::write(
            cfg.template_config_path_for(&image),
            r#"{
                "version": 2,
                "created": "2026-01-01T00:00:00Z",
                "install_script_hash": "0000000000000000000000000000000000000000000000000000000000000000",
                "profiles": [],
                "extra_packages": [],
                "post_install_hash": null
            }"#,
        )
        .unwrap();

        let backend = FirecrackerBackend::new();
        backend
            .validate_image_control(&cfg, &image, FirecrackerControlMode::LegacyTcp)
            .unwrap();
        let error = backend
            .validate_image_control(&cfg, &image, FirecrackerControlMode::Vsock)
            .unwrap_err()
            .to_string();
        assert!(error.contains("does not contain"), "{error}");
        assert!(
            error.contains("coop setup --image legacy --rebuild"),
            "{error}"
        );

        let mut metadata = crate::setup::TemplateConfig::load_for(&cfg, &image).unwrap();
        metadata
            .capabilities
            .insert(crate::setup::ImageCapability::FirecrackerVsockSsh);
        metadata.save_for(&cfg, &image).unwrap();
        backend
            .validate_image_control(&cfg, &image, FirecrackerControlMode::Vsock)
            .unwrap();
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn firecracker_vsock_validation_does_not_create_a_missing_image() {
        let root = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.path()),
            ..CoopConfig::default()
        };
        let image = ImageName::new("missing").unwrap();

        FirecrackerBackend::new()
            .validate_image_control(&cfg, &image, FirecrackerControlMode::Vsock)
            .unwrap_err();
        assert!(!cfg.image_dir(&image).exists());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn incomplete_publication_rejects_every_firecracker_control_mode() {
        let root = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.path()),
            ..CoopConfig::default()
        };
        let image = ImageName::new("interrupted").unwrap();
        crate::fs_util::private_dir(&cfg.image_dir(&image)).unwrap();
        crate::setup::begin_image_publication(&cfg, &image).unwrap();

        let backend = FirecrackerBackend::new();
        for mode in [
            FirecrackerControlMode::LegacyTcp,
            FirecrackerControlMode::Vsock,
        ] {
            let error = backend
                .validate_image_control(&cfg, &image, mode)
                .unwrap_err()
                .to_string();
            assert!(error.contains("incomplete publication"), "{error}");
        }
    }

    #[test]
    fn multiplexing_and_teardown_keep_tcp_transport_arguments() {
        let target = ssh_test_target();
        let mux = command_args(&target.ssh_mux_command().unwrap());
        assert!(mux.windows(2).any(|args| args == ["-p", "22"]));
        assert!(mux.iter().any(|arg| arg == "ControlMaster=auto"));
        assert!(mux.iter().any(|arg| arg == "ControlPersist=60"));

        let socket = Path::new("/tmp/coop-test-control.sock");
        let teardown = command_args(&target.mux_teardown_command(socket).unwrap());
        assert!(teardown.windows(2).any(|args| args == ["-p", "22"]));
        assert_eq!(
            &teardown[teardown.len() - 6..],
            [
                "-O",
                "exit",
                "-o",
                "ControlPath=/tmp/coop-test-control.sock",
                "--",
                "ubuntu@192.0.2.1",
            ]
        );
    }

    fn command_args(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn every_transport_disables_host_agent() {
        let target = ssh_test_target();
        for (name, opts) in [
            ("ssh", command_args(&target.ssh_command().unwrap())),
            (
                "scp",
                command_args(&crate::openssh::scp_command(&target).unwrap()),
            ),
            ("mux", command_args(&target.ssh_mux_command().unwrap())),
        ] {
            for option in ["IdentityAgent=none", "ForwardAgent=no"] {
                assert_eq!(
                    opts.iter().filter(|opt| opt.as_str() == option).count(),
                    1,
                    "{name} must disable the host agent exactly once: {option}"
                );
            }
        }
        let rsync = target.rsync_ssh_cmd().unwrap();
        assert!(rsync.contains("-o IdentityAgent=none"));
        assert!(rsync.contains("-o ForwardAgent=no"));
    }

    #[test]
    fn every_transport_is_bounded_against_a_wedged_guest() {
        let target = ssh_test_target();
        let ssh = command_args(&target.ssh_command().unwrap());
        let scp = command_args(&crate::openssh::scp_command(&target).unwrap());
        let rsync = target.rsync_ssh_cmd().unwrap();

        for bound in [
            "BatchMode=yes",
            "ConnectTimeout=10",
            "ServerAliveInterval=30",
            "ServerAliveCountMax=3",
        ] {
            assert!(ssh.contains(&bound.to_string()), "{bound} missing from ssh");
            assert!(scp.contains(&bound.to_string()), "{bound} missing from scp");
            assert!(rsync.contains(bound), "{bound} missing from rsync -e");
        }

        // Exactly one pair per transport: OpenSSH honors the first value of a
        // repeated `-o`, so a caller that appends its own `ServerAlive*` after
        // these would be silently ignored rather than tightening the bound.
        for (name, opts) in [
            ("ssh", ssh),
            ("scp", scp),
            ("mux", command_args(&target.ssh_mux_command().unwrap())),
            ("rsync", rsync.split(' ').map(str::to_string).collect()),
        ] {
            let pairs = opts.iter().filter(|o| o.starts_with("ServerAlive")).count();
            assert_eq!(pairs, 2, "{name} must carry one ServerAlive* pair");
        }
    }

    #[test]
    fn readiness_preserves_host_tool_resolution_failures() {
        let fixture = crate::host_tool::trusted_test_tempdir();
        let target = ssh_test_target().with_host_tools(
            SshHostToolsConfig::with_exact_paths(
                Some(&fixture.path().join("missing-ssh")),
                None,
                None,
            )
            .unwrap(),
        );

        let error = target.wait_until_ready(Duration::ZERO).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("built-in fallback was not attempted"));
        assert!(!message.contains("SSH not ready"));
    }

    #[test]
    fn command_probe_preserves_process_launch_failures() {
        use std::os::unix::fs::PermissionsExt as _;

        let fixture = crate::host_tool::trusted_test_tempdir();
        let ssh = fixture.path().join("ssh");
        fs::write(&ssh, "#!/definitely/missing/coop-test-interpreter\n").unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
        let target = ssh_test_target()
            .with_host_tools(SshHostToolsConfig::with_exact_paths(Some(&ssh), None, None).unwrap());

        let error = target
            .exec_ok(RemoteCommand::new().literal("true"))
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("Failed to launch SSH command probe"),
            "{error:#}"
        );
    }

    #[test]
    fn stdin_write_failure_reaps_the_ssh_child() {
        use std::os::unix::fs::PermissionsExt as _;

        let fixture = crate::host_tool::trusted_test_tempdir();
        let pid_file = fixture.path().join("ssh.pid");
        let ssh = fixture.path().join("ssh");
        fs::write(
            &ssh,
            format!(
                "#!/bin/sh\necho $$ > {}\nexit 0\n",
                crate::shell::shell_escape(&pid_file.to_string_lossy())
            ),
        )
        .unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
        let target = ssh_test_target()
            .with_host_tools(SshHostToolsConfig::with_exact_paths(Some(&ssh), None, None).unwrap());

        let error = target
            .exec_with_stdin(
                RemoteCommand::new().literal("true"),
                &vec![b'x'; 8 * 1024 * 1024],
            )
            .unwrap_err();
        assert!(format!("{error:#}").contains("Failed to write SSH stdin"));
        let pid = fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse::<libc::pid_t>()
            .unwrap();
        let mut status = 0;
        let result = unsafe { libc::waitpid(pid, &raw mut status, libc::WNOHANG) };
        assert_eq!(result, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[test]
    fn ssh_and_scp_options_differ_only_in_the_port_flag() {
        let target = ssh_test_target();
        let ssh = command_args(&target.ssh_command().unwrap());
        let scp = command_args(&crate::openssh::scp_command(&target).unwrap());

        assert_eq!(scp.first().map(String::as_str), Some("-q"));
        assert_eq!(scp[1..scp.len() - 4], ssh[..ssh.len() - 2]);
        assert_eq!(scp[scp.len() - 4], "-S");
        assert!(Path::new(&scp[scp.len() - 3]).is_absolute());
        assert!(scp.ends_with(&["-P".to_string(), "22".to_string()]));
        assert!(ssh.ends_with(&["-p".to_string(), "22".to_string()]));
    }

    #[test]
    fn boot_preflight_fails_on_missing_config_dir() {
        // The boot choke point must reject a config whose custom
        // claude.config_dir does not exist, before any VM cost (issue #404).
        let mut cfg = CoopConfig::default();
        cfg.claude.config_dir =
            ConfigDir::Custom(crate::config::ConfigPath::new("/nonexistent/claude-config"));
        let err = boot_preflight(&cfg).unwrap_err();
        assert!(err.to_string().contains("claude.config_dir"));
    }

    #[test]
    fn boot_preflight_passes_for_default_config() {
        // Default config has no custom config dirs or marketplace paths, so
        // the environmental (errors-only) check passes; warnings are dropped.
        boot_preflight(&CoopConfig::default()).unwrap();
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn boot_preflight_rejects_custom_vmm_before_instance_mutation() {
        let cfg = CoopConfig {
            firecracker_bin: crate::config::ConfigPath::new("/bin/false"),
            ..CoopConfig::default()
        };
        let error = boot_preflight(&cfg).unwrap_err().to_string();
        assert!(error.contains("Custom firecracker_bin"));
    }

    #[test]
    fn lima_setup_rejects_explicit_inputs_before_boot_preflight_or_mutation() {
        let root = crate::test_support::private_tempdir().unwrap();
        let data_dir = root.path().join("data");
        let mut cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(&data_dir),
            ..Default::default()
        };
        cfg.claude.config_dir =
            ConfigDir::Custom(crate::config::ConfigPath::new(root.path().join("missing")));
        let opts = SetupOptions {
            skip_confirm: true,
            rebuild: false,
            agents: None,
            profiles: Vec::new(),
            extra_packages: vec!["ripgrep".to_string()],
            post_install: Some(root.path().join("setup.sh")),
            image: ImageName::new("default").unwrap(),
            guest_user: crate::guest::GuestUser::default(),
            builder_timeout: None,
        };

        let error = LimaBackend::new()
            .setup(&cfg, &opts)
            .unwrap_err()
            .to_string();

        assert!(
            error.contains("--extra-packages and --post-install"),
            "{error}"
        );
        assert!(error.contains("Lima backend"), "{error}");
        assert!(!error.contains("claude.config_dir"), "{error}");
        assert!(
            !data_dir.exists(),
            "setup must not create the data directory"
        );
    }

    #[test]
    fn claude_local_env_uses_proxy_block_in_remote_mode() {
        let state = ModelState {
            mode: crate::model_state::ModelMode::Remote,
            ..Default::default()
        };
        let cfg = CoopConfig::default();
        let proxy = crate::proxy::ProxyHandle {
            base_url: "http://172.16.0.1:8788".to_string(),
            capability_token: crate::config::Secret::new("cap-token".to_string()),
        };
        let env = claude_local_env(&state, &cfg, "172.16.0.1", Some(&proxy)).unwrap();
        assert_eq!(env["ANTHROPIC_BASE_URL"], "http://172.16.0.1:8788");
        assert_eq!(env["ANTHROPIC_AUTH_TOKEN"], "cap-token");
        // Proxy mode is transparent — no model pinning (unlike local mode).
        assert!(!env.contains_key("ANTHROPIC_MODEL"));
    }

    #[test]
    fn claude_local_env_prefers_local_over_proxy() {
        let ep = crate::config::LocalModel::new(
            url::Url::parse("http://localhost:11434").unwrap(),
            "qwen".to_string(),
            None,
        )
        .unwrap();
        let state = ModelState {
            mode: crate::model_state::ModelMode::Local,
            claude_endpoint: Some(ep),
            ..Default::default()
        };
        let cfg = CoopConfig::default();
        let proxy = crate::proxy::ProxyHandle {
            base_url: "http://172.16.0.1:8788".to_string(),
            capability_token: crate::config::Secret::new("cap-token".to_string()),
        };
        // Even with a proxy handle present, local mode wins.
        let env = claude_local_env(&state, &cfg, "172.16.0.1", Some(&proxy)).unwrap();
        assert_eq!(env["ANTHROPIC_MODEL"], "qwen");
        assert!(env["ANTHROPIC_BASE_URL"].starts_with("http://172.16.0.1:11434"));
    }

    #[test]
    fn claude_local_env_empty_without_proxy_or_local() {
        let env = claude_local_env(
            &ModelState::default(),
            &CoopConfig::default(),
            "172.16.0.1",
            None,
        )
        .unwrap();
        assert!(env.is_empty());
    }

    #[test]
    fn codex_provider_table_uses_proxy_block_in_remote_mode() {
        let state = ModelState {
            mode: crate::model_state::ModelMode::Remote,
            ..Default::default()
        };
        let cfg = CoopConfig::default();
        let proxy = crate::proxy::ProxyHandle {
            base_url: "http://127.0.0.1:9788".to_string(),
            capability_token: crate::config::Secret::new("cap-token".to_string()),
        };
        let table = codex_provider_table(&state, &cfg, "172.16.0.1", Some(&proxy))
            .unwrap()
            .unwrap();
        assert_eq!(
            table["model_provider"].as_str().unwrap(),
            crate::model_state::CODEX_LOCAL_PROVIDER
        );
        let provider = table["model_providers"][crate::model_state::CODEX_LOCAL_PROVIDER]
            .as_table()
            .unwrap();
        assert_eq!(
            provider["base_url"].as_str().unwrap(),
            "http://127.0.0.1:9788/v1"
        );
        // Proxy mode is transparent — no model pin (unlike local mode).
        assert!(!table.contains_key("model"));
    }

    #[test]
    fn codex_provider_table_prefers_local_over_proxy() {
        let ep = crate::config::LocalModel::new(
            url::Url::parse("http://localhost:11434/v1/").unwrap(),
            "qwen".to_string(),
            None,
        )
        .unwrap();
        let state = ModelState {
            mode: crate::model_state::ModelMode::Local,
            codex_endpoint: Some(ep),
            ..Default::default()
        };
        let cfg = CoopConfig::default();
        let proxy = crate::proxy::ProxyHandle {
            base_url: "http://127.0.0.1:9788".to_string(),
            capability_token: crate::config::Secret::new("cap-token".to_string()),
        };
        // Even with a proxy handle present, local mode wins (mirrors Claude).
        let table = codex_provider_table(&state, &cfg, "172.16.0.1", Some(&proxy))
            .unwrap()
            .unwrap();
        assert_eq!(table["model"].as_str().unwrap(), "qwen");
        let provider = table["model_providers"][crate::model_state::CODEX_LOCAL_PROVIDER]
            .as_table()
            .unwrap();
        assert!(
            provider["base_url"]
                .as_str()
                .unwrap()
                .starts_with("http://172.16.0.1:11434")
        );
    }

    #[test]
    fn codex_provider_table_none_without_proxy_or_local() {
        let table = codex_provider_table(
            &ModelState::default(),
            &CoopConfig::default(),
            "172.16.0.1",
            None,
        )
        .unwrap();
        assert!(table.is_none());
    }

    #[test]
    fn onboarding_marked_complete_detects_true_flag() {
        assert!(onboarding_marked_complete(
            r#"{"hasCompletedOnboarding": true, "theme": "dark"}"#
        ));
    }

    #[test]
    fn onboarding_marked_complete_false_when_flag_missing() {
        assert!(!onboarding_marked_complete(r#"{"theme": "dark"}"#));
    }

    #[test]
    fn onboarding_marked_complete_false_when_flag_false() {
        assert!(!onboarding_marked_complete(
            r#"{"hasCompletedOnboarding": false}"#
        ));
    }

    #[test]
    fn onboarding_marked_complete_false_on_invalid_or_non_object_json() {
        for raw in ["not json", "", "[]", "42", r#""hasCompletedOnboarding""#] {
            assert!(
                !onboarding_marked_complete(raw),
                "should not be complete: {raw:?}"
            );
        }
    }

    #[test]
    fn claude_json_with_onboarding_complete_preserves_existing_keys() {
        let rendered =
            claude_json_with_onboarding_complete(Some(r#"{"theme": "dark", "userID": "abc"}"#))
                .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed["hasCompletedOnboarding"], serde_json::json!(true));
        assert_eq!(parsed["theme"], serde_json::json!("dark"));
        assert_eq!(parsed["userID"], serde_json::json!("abc"));
        assert!(rendered.ends_with('\n'));
    }

    #[test]
    fn claude_json_with_onboarding_complete_overwrites_false_flag() {
        let rendered =
            claude_json_with_onboarding_complete(Some(r#"{"hasCompletedOnboarding": false}"#))
                .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed["hasCompletedOnboarding"], serde_json::json!(true));
    }

    #[test]
    fn claude_json_with_onboarding_complete_starts_fresh_when_absent() {
        let rendered = claude_json_with_onboarding_complete(None).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed, serde_json::json!({"hasCompletedOnboarding": true}));
    }

    #[test]
    fn claude_json_with_onboarding_complete_replaces_non_object_or_invalid() {
        for raw in ["[1, 2, 3]", "garbage", "\"a string\""] {
            let rendered = claude_json_with_onboarding_complete(Some(raw)).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
            assert_eq!(
                parsed,
                serde_json::json!({"hasCompletedOnboarding": true}),
                "input {raw:?} should yield a fresh object"
            );
        }
    }

    #[test]
    fn hostname_accepts_valid_inputs() {
        for s in [
            "127.0.0.1",
            "172.16.0.2",
            "example.com",
            "host-1.local",
            "::1",
        ] {
            let h = Hostname::new(s).unwrap();
            assert_eq!(h.to_string(), s);
            assert_eq!(<Hostname as AsRef<str>>::as_ref(&h), s);
        }
    }

    #[test]
    fn hostname_rejects_empty() {
        assert!(Hostname::new("").is_err());
    }

    #[test]
    fn hostname_rejects_whitespace_and_control() {
        for s in ["host name", "host\tname", "host\nname", "name\0"] {
            assert!(Hostname::new(s).is_err(), "should reject {s:?}");
        }
    }

    #[test]
    fn hostname_rejects_non_ascii() {
        assert!(Hostname::new("hôst").is_err());
    }

    fn temp_instance(dir: &std::path::Path) -> crate::config::Instance {
        crate::config::Instance {
            name: crate::config::InstanceName::new("test").unwrap(),
            index: crate::config::InstanceIndex::new(0).unwrap(),
            dir: dir.to_path_buf(),
            image: crate::config::ImageName::new("default").unwrap(),
            firecracker_control: crate::config::FirecrackerControlMode::LegacyTcp,
        }
    }

    #[test]
    fn hostname_rejects_too_long() {
        let long = "a".repeat(MAX_HOSTNAME_LEN + 1);
        assert!(Hostname::new(long).is_err());
    }

    #[test]
    fn ssh_user_accepts_valid_inputs() {
        for s in ["ubuntu", "_user", "ec2-user", "u", "user_1", "a0"] {
            let u = SshUser::new(s).unwrap();
            assert_eq!(u.to_string(), s);
            assert_eq!(<SshUser as AsRef<str>>::as_ref(&u), s);
        }
    }

    #[test]
    fn ssh_user_rejects_empty() {
        assert!(SshUser::new("").is_err());
    }

    #[test]
    fn ssh_user_rejects_leading_digit_or_dash() {
        assert!(SshUser::new("0user").is_err());
        assert!(SshUser::new("-user").is_err());
    }

    #[test]
    fn ssh_user_rejects_uppercase_and_special() {
        for s in ["Ubuntu", "user!", "user.name", "user name"] {
            assert!(SshUser::new(s).is_err(), "should reject {s:?}");
        }
    }

    #[test]
    fn ssh_user_rejects_too_long() {
        let long = "a".repeat(MAX_SSH_USER_LEN + 1);
        assert!(SshUser::new(long).is_err());
    }

    #[test]
    fn parse_resource_usage_typical_output() {
        let usage = parse_resource_usage(SAMPLE_OUTPUT);
        assert!((usage.load_1m - 0.12).abs() < f64::EPSILON);
        assert_eq!(usage.mem_total_mib, 2000);
        assert_eq!(usage.mem_used_mib, 1000);
        assert_eq!(usage.disk_total_mib, 20480);
        assert_eq!(usage.disk_used_mib, 3200);
    }

    #[test]
    fn parse_resource_usage_empty_output() {
        let usage = parse_resource_usage("");
        assert!((usage.load_1m - 0.0).abs() < f64::EPSILON);
        assert_eq!(usage.mem_total_mib, 0);
        assert_eq!(usage.mem_used_mib, 0);
        assert_eq!(usage.disk_total_mib, 0);
        assert_eq!(usage.disk_used_mib, 0);
    }

    #[test]
    fn resource_usage_display() {
        let usage = ResourceUsage {
            load_1m: 1.5,
            mem_used_mib: 512,
            mem_total_mib: 2048,
            disk_used_mib: 5000,
            disk_total_mib: 20000,
        };
        let s = usage.to_string();
        assert!(s.contains("Load: 1.50"));
        assert!(s.contains("Mem: 512/2048 MiB (25%)"));
        assert!(s.contains("Disk: 5000/20000 MiB (25%)"));
    }

    #[test]
    fn parse_resource_usage_zero_mem_no_division_panic() {
        let output = "0.00 0.00 0.00 0/0 0\n";
        let usage = parse_resource_usage(output);
        assert_eq!(usage.mem_total_mib, 0);
        assert_eq!(usage.mem_used_mib, 0);
    }

    fn claude_plugin_fixture(root: &Path, directory: &str, manifest: &str) {
        let path = root.join("skills").join(directory).join(".claude-plugin");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("plugin.json"), manifest).unwrap();
    }

    #[test]
    fn claude_import_plugin_discovery_matches_native_identities() {
        let src = crate::test_support::private_tempdir().unwrap();
        assert!(claude_skills_plugin_ids(src.path()).unwrap().is_empty());
        for (directory, name) in [
            ("directory", "manifest-name"),
            ("nested/inner", "nested"),
            (".hidden", "hidden"),
            ("synced", "sync"),
            ("SyNcEd. ", "reserved"),
            ("ſynced", "long-s-reserved"),
            ("s\u{200c}ynced", "format-reserved"),
            ("unicodé", "unicode-name"),
            ("special", "some/name@source"),
        ] {
            claude_plugin_fixture(
                src.path(),
                directory,
                &serde_json::json!({"name":name}).to_string(),
            );
        }
        std::fs::write(
            src.path().join("skills/directory/SKILL.md"),
            "---\nname: frontmatter-name\n---\n",
        )
        .unwrap();
        assert_eq!(
            claude_skills_plugin_ids(src.path()).unwrap(),
            [
                "manifest-name@skills-dir".into(),
                "unicode-name@skills-dir".into(),
                "some/name@source@skills-dir".into()
            ]
            .into()
        );
    }

    #[test]
    fn claude_import_reports_unsupported_sync_and_invalid_manifests() {
        let src = crate::test_support::private_tempdir().unwrap();
        claude_plugin_fixture(src.path(), "plugin", r#"{"name":"valid"}"#);
        std::fs::write(src.path().join("skills/manifest.json"), r#"{"skills":[]}"#).unwrap();
        assert!(
            claude_skills_plugin_ids(src.path())
                .unwrap_err()
                .to_string()
                .contains("sync bookkeeping")
        );
        std::fs::remove_file(src.path().join("skills/manifest.json")).unwrap();
        for manifest in [
            "invalid",
            "{}",
            r#"{"name":""}"#,
            r#"{"name":"bad name"}"#,
            r#"{"name":"bad\u0001name"}"#,
        ] {
            claude_plugin_fixture(src.path(), "plugin", manifest);
            assert!(claude_skills_plugin_ids(src.path()).is_err(), "{manifest}");
        }
    }

    #[test]
    fn claude_import_selects_only_companion_preferences_and_exact_copied_ids() {
        let src = crate::test_support::private_tempdir().unwrap();
        claude_plugin_fixture(
            src.path(),
            "directory",
            r#"{"name":"identity","defaultEnabled":false}"#,
        );
        let ids = claude_skills_plugin_ids(src.path()).unwrap();
        let empty = claude_import_preferences(src.path(), &ids).unwrap();
        assert!(empty.enabled_plugins.is_empty()); // never synthesize enablement
        assert!(empty.disable_all_hooks.is_none());
        for enabled in [true, false] {
            let host = serde_json::json!({"disableAllHooks":false,"outputStyle":"host-style",
                "enabledPlugins":{"identity@skills-dir":enabled,"directory@skills-dir":!enabled,
                    "IDENTITY@skills-dir":!enabled,"unrelated@market":true},
                "permissions":{"defaultMode":"plan"},"env":{"TOKEN":"secret"},
                "apiKeyHelper":"secret","hooks":{"SessionStart":[]},"extraKnownMarketplaces":{"excluded":{}}});
            std::fs::write(src.path().join("settings.json"), host.to_string()).unwrap();
            let selected = claude_import_preferences(src.path(), &ids).unwrap();
            assert_eq!(
                serde_json::to_value(selected).unwrap(),
                serde_json::json!({
                "disableAllHooks":false,"outputStyle":"host-style","enabledPlugins":{"identity@skills-dir":enabled}})
            );
        }
        // Removed bundles remain on guest disk. Their recorded IDs must still
        // select an explicit host disable without importing other plugins.
        std::fs::remove_dir_all(src.path().join("skills")).unwrap();
        assert!(
            !claude_import_preferences(src.path(), &ids)
                .unwrap()
                .enabled_plugins["identity@skills-dir"]
        );
        std::fs::remove_file(src.path().join("settings.json")).unwrap();
        assert!(
            claude_import_preferences(src.path(), &ids)
                .unwrap()
                .enabled_plugins
                .is_empty()
        );
        assert!(resolve_config_source_dir(&ConfigDir::Disabled, ".claude", "test").is_none());
        assert!(
            resolve_config_source_dir(
                &ConfigDir::Custom(crate::config::ConfigPath::new(src.path().join("missing"))),
                ".claude",
                "test"
            )
            .is_none()
        );
        assert_eq!(
            resolve_config_source_dir(
                &ConfigDir::Custom(crate::config::ConfigPath::new(src.path())),
                ".claude",
                "test"
            )
            .unwrap(),
            src.path()
        );
    }

    #[test]
    fn claude_import_rejects_invalid_preferences_without_fallback_enablement() {
        let src = crate::test_support::private_tempdir().unwrap();
        let ids = ["identity@skills-dir".into()].into();
        for body in [
            "broken",
            "[]",
            r#"{"disableAllHooks":"true"}"#,
            r#"{"disableAllHooks":null}"#,
            r#"{"outputStyle":null}"#,
            r#"{"outputStyle":false}"#,
            r#"{"enabledPlugins":[]}"#,
            r#"{"enabledPlugins":{"identity@skills-dir":"false"}}"#,
        ] {
            std::fs::write(src.path().join("settings.json"), body).unwrap();
            assert!(
                claude_import_preferences(src.path(), &ids).is_err(),
                "{body}"
            );
        }
        assert!(serde_json::from_str::<ClaudeImportSnapshot>("broken").is_err());
        assert!(
            serde_json::from_str::<ClaudeImportSnapshot>(
                r#"{"preferences":{"env":{"SECRET":"x"}}}"#
            )
            .is_err()
        );
    }

    #[test]
    fn claude_import_complete_bundles_and_exclusions() {
        use std::os::unix::fs::PermissionsExt;
        let src = crate::test_support::private_tempdir().unwrap();
        let files = [
            "CLAUDE.md",
            "keybindings.json",
            "rules/nested/rule.md",
            "commands/cmd.md",
            "agents/agent.md",
            "output-styles/style.md",
            "themes/theme.json",
            "workflows/flow.js",
            "skills/tool/SKILL.md",
            "skills/tool/references/nested/data.json",
            "skills/tool/scripts/run.sh",
            "skills/plugin/.claude-plugin/plugin.json",
            "skills/plugin/hooks/hooks.json",
            "skills/plugin/monitors/monitors.json",
            "skills/plugin/skills/inner/SKILL.md",
            "skills/plugin/.hidden/data",
        ];
        for file in files {
            let path = src.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, file).unwrap();
        }
        let executable = "skills/tool/scripts/run.sh";
        std::fs::write(
            src.path().join(executable),
            "#!/bin/sh\nprintf bundle-executed",
        )
        .unwrap();
        std::fs::set_permissions(
            src.path().join(executable),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        for file in [
            "settings.json",
            ".credentials.json",
            "plugins/installed_plugins.json",
            "hooks/run.sh",
            "monitors/monitors.json",
            "routines/routine.json",
            "coop-import.json",
        ] {
            let path = src.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "excluded").unwrap();
        }
        let staged = stage_allowed_files(src.path()).unwrap();
        for file in files {
            assert_eq!(
                std::fs::read(staged.path().join(file)).unwrap(),
                std::fs::read(src.path().join(file)).unwrap(),
                "{file}"
            );
        }
        let output = Command::new(staged.path().join(executable))
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"bundle-executed");
        for file in [
            "settings.json",
            ".credentials.json",
            "plugins",
            "hooks",
            "monitors",
            "routines",
            "coop-import.json",
        ] {
            assert!(!staged.path().join(file).exists(), "{file}");
        }
    }

    #[test]
    fn claude_import_overlay_retains_deleted_files_and_follows_symlinks() {
        let src = crate::test_support::private_tempdir().unwrap();
        let dst = crate::test_support::private_tempdir().unwrap();
        let external = crate::test_support::private_tempdir().unwrap();
        std::fs::create_dir_all(src.path().join("skills/example")).unwrap();
        std::fs::write(external.path().join("support"), "external-target").unwrap();
        std::os::unix::fs::symlink(external.path(), src.path().join("skills/example/support"))
            .unwrap();
        std::fs::write(src.path().join("CLAUDE.md"), "first").unwrap();
        stage_selected_files_into(
            src.path(),
            dst.path(),
            CLAUDE_ALLOWED_FILES,
            CLAUDE_ALLOWED_DIRS,
            TreeCopy::Follow,
        )
        .unwrap();
        std::fs::remove_file(src.path().join("CLAUDE.md")).unwrap();
        std::fs::write(external.path().join("support"), "refreshed").unwrap();
        stage_selected_files_into(
            src.path(),
            dst.path(),
            CLAUDE_ALLOWED_FILES,
            CLAUDE_ALLOWED_DIRS,
            TreeCopy::Follow,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dst.path().join("CLAUDE.md")).unwrap(),
            "first"
        );
        assert_eq!(
            std::fs::read_to_string(dst.path().join("skills/example/support/support")).unwrap(),
            "refreshed"
        );
        assert!(
            !dst.path()
                .join("skills/example/support")
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    fn import_prefs(value: serde_json::Value) -> ClaudeImportPreferences {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn claude_import_preferences_refresh_restores_guest_values() {
        let guest = serde_json::json!({
            "outputStyle": "guest-style", "disableAllHooks": false,
            "enabledPlugins": {"copied@skills-dir": true, "guest@market": false},
            "permissions": {"allow": ["Read"], "defaultMode": "bypassPermissions"},
            "env": {"ANTHROPIC_BASE_URL": "coop-route"}, "apiKeyHelper": "guest-auth",
            "extraKnownMarketplaces": {"guest": {}}, "unrelated": 42
        });
        let prefs = import_prefs(
            serde_json::json!({"outputStyle":"host-style", "disableAllHooks":true,
            "enabledPlugins":{"copied@skills-dir":false,"new@skills-dir":true}}),
        );
        let first = merge_claude_import_preferences(&guest.to_string(), &prefs).unwrap();
        let first_value: serde_json::Value = serde_json::from_str(&first).unwrap();
        assert_eq!(first_value["outputStyle"], "host-style");
        assert_eq!(first_value["disableAllHooks"], true);
        assert_eq!(first_value["enabledPlugins"]["copied@skills-dir"], false);
        assert_eq!(first_value["enabledPlugins"]["new@skills-dir"], true);
        for key in [
            "permissions",
            "env",
            "apiKeyHelper",
            "extraKnownMarketplaces",
            "unrelated",
        ] {
            assert_eq!(first_value[key], guest[key], "{key}");
        }
        assert_eq!(first_value["enabledPlugins"]["guest@market"], false);
        let again = merge_claude_import_preferences(&first, &prefs).unwrap();
        assert_eq!(first, again);
        let cleared =
            merge_claude_import_preferences(&again, &ClaudeImportPreferences::default()).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&cleared).unwrap(),
            guest
        );
    }

    #[test]
    fn claude_import_preferences_preserve_guest_edits_on_removal() {
        let prefs = import_prefs(
            serde_json::json!({"outputStyle":"host", "disableAllHooks":true,
            "enabledPlugins":{"copied@skills-dir":false}}),
        );
        let first = merge_claude_import_preferences("{}", &prefs).unwrap();
        let mut edited: serde_json::Value = serde_json::from_str(&first).unwrap();
        edited["outputStyle"] = "guest-edit".into();
        edited["enabledPlugins"]["copied@skills-dir"] = true.into();
        let removed = merge_claude_import_preferences(
            &edited.to_string(),
            &ClaudeImportPreferences::default(),
        )
        .unwrap();
        let result: serde_json::Value = serde_json::from_str(&removed).unwrap();
        assert_eq!(result["outputStyle"], "guest-edit");
        assert_eq!(result["enabledPlugins"]["copied@skills-dir"], true);
        assert!(result.get("disableAllHooks").is_none());
        assert!(result.get("_coopImportedPreferences").is_none());
    }

    #[test]
    fn claude_import_preferences_apply_to_managed_fallback() {
        let prefs = import_prefs(serde_json::json!({"disableAllHooks":true,
            "outputStyle":"host", "enabledPlugins":{"disabled@skills-dir":false}}));
        for existing in ["", "not json", "[]", r#"{"permissions": false}"#] {
            let merged =
                claude_settings_with_import(Ok(existing.to_owned()), &BTreeMap::new(), &prefs)
                    .unwrap();
            let result: serde_json::Value = serde_json::from_str(&merged).unwrap();
            assert_eq!(result["disableAllHooks"], true);
            assert_eq!(result["enabledPlugins"]["disabled@skills-dir"], false);
            assert_eq!(result["outputStyle"], "host");
            assert_eq!(result["permissions"]["defaultMode"], "bypassPermissions");
        }
    }

    #[test]
    fn stage_allowed_files_retains_original_entries() {
        let src = crate::test_support::private_tempdir().unwrap();
        std::fs::write(src.path().join("CLAUDE.md"), "# Config").unwrap();
        std::fs::create_dir(src.path().join("rules")).unwrap();
        std::fs::write(src.path().join("rules/a.md"), "rule a").unwrap();
        std::fs::create_dir(src.path().join("commands")).unwrap();
        std::fs::write(src.path().join("commands/b.md"), "cmd b").unwrap();

        let staging = stage_allowed_files(src.path()).unwrap();
        assert!(staging.path().join("CLAUDE.md").is_file());
        assert!(staging.path().join("rules/a.md").is_file());
        assert!(staging.path().join("commands/b.md").is_file());
        assert_eq!(
            std::fs::read_to_string(staging.path().join("CLAUDE.md")).unwrap(),
            "# Config"
        );
    }

    #[test]
    fn stage_allowed_files_skips_non_allowlisted() {
        let src = crate::test_support::private_tempdir().unwrap();
        std::fs::write(src.path().join("CLAUDE.md"), "ok").unwrap();
        std::fs::write(src.path().join("settings.json"), "secret").unwrap();
        std::fs::create_dir(src.path().join("projects")).unwrap();
        std::fs::write(src.path().join("projects/data"), "nope").unwrap();

        let staging = stage_allowed_files(src.path()).unwrap();
        assert!(staging.path().join("CLAUDE.md").is_file());
        assert!(!staging.path().join("settings.json").exists());
        assert!(!staging.path().join("projects").exists());
    }

    #[test]
    fn stage_grok_files_copies_auth_json() {
        let src = crate::test_support::private_tempdir().unwrap();
        std::fs::write(src.path().join("auth.json"), "{\"access_token\":\"test\"}").unwrap();
        std::fs::write(src.path().join("AGENTS.md"), "rules").unwrap();
        std::fs::write(src.path().join("config.toml"), "permission_mode = \"ask\"").unwrap();
        std::fs::create_dir(src.path().join("plugins")).unwrap();
        std::fs::write(src.path().join("plugins/SKILL.md"), "plugin").unwrap();
        std::fs::create_dir(src.path().join("installed-plugins")).unwrap();
        std::fs::write(src.path().join("installed-plugins/registry.json"), "{}").unwrap();

        let staging =
            stage_grok_files(src.path(), crate::config::FirecrackerNetworkMode::Open).unwrap();
        assert_eq!(
            std::fs::read_to_string(staging.path().join("auth.json")).unwrap(),
            "{\"access_token\":\"test\"}"
        );
        assert!(staging.path().join("AGENTS.md").is_file());
        assert!(
            !staging.path().join("config.toml").exists(),
            "config.toml is merged into the guest file, not staged for scp"
        );
        assert!(staging.path().join("plugins/SKILL.md").is_file());
        assert!(
            !staging.path().join("installed-plugins").exists(),
            "installed-plugins is a host-path registry and must not be copied"
        );

        let isolated =
            stage_grok_files(src.path(), crate::config::FirecrackerNetworkMode::Isolated).unwrap();
        assert!(!isolated.path().join("auth.json").exists());
        assert!(isolated.path().join("AGENTS.md").is_file());
        assert!(isolated.path().join("plugins/SKILL.md").is_file());
    }

    #[test]
    fn stage_grok_files_copies_hooks_agents_workflows_and_lsp() {
        let src = crate::test_support::private_tempdir().unwrap();
        std::fs::create_dir(src.path().join("hooks")).unwrap();
        std::fs::write(src.path().join("hooks/session-start.json"), "{}").unwrap();
        std::fs::create_dir(src.path().join("agents")).unwrap();
        std::fs::write(src.path().join("agents/review.md"), "# review").unwrap();
        std::fs::create_dir(src.path().join("workflows")).unwrap();
        std::fs::write(src.path().join("workflows/desk.rhai"), "let meta = #{}").unwrap();
        std::fs::write(src.path().join("lsp.json"), "{\"servers\":{}}").unwrap();

        let staging = stage_selected_files(
            src.path(),
            GROK_ALLOWED_FILES,
            GROK_ALLOWED_DIRS,
            TreeCopy::SkipHostTrees,
        )
        .unwrap();
        assert!(staging.path().join("hooks/session-start.json").is_file());
        assert!(staging.path().join("agents/review.md").is_file());
        assert!(staging.path().join("workflows/desk.rhai").is_file());
        assert_eq!(
            std::fs::read_to_string(staging.path().join("lsp.json")).unwrap(),
            "{\"servers\":{}}"
        );
    }

    #[test]
    fn stage_grok_files_skips_directory_symlink() {
        let src = crate::test_support::private_tempdir().unwrap();
        let checkout = crate::test_support::private_tempdir().unwrap();
        std::fs::write(checkout.path().join("secret.txt"), "host-checkout").unwrap();

        let plugins = src.path().join("plugins");
        std::fs::create_dir(&plugins).unwrap();
        std::os::unix::fs::symlink(checkout.path(), plugins.join("grok-nest")).unwrap();
        std::fs::write(plugins.join("SKILL.md"), "portable").unwrap();

        let staging = stage_selected_files(
            src.path(),
            GROK_ALLOWED_FILES,
            GROK_ALLOWED_DIRS,
            TreeCopy::SkipHostTrees,
        )
        .unwrap();
        assert!(staging.path().join("plugins/SKILL.md").is_file());
        assert!(
            !staging.path().join("plugins/grok-nest").exists(),
            "directory symlinks must not be followed into a host checkout"
        );
    }

    #[test]
    fn stage_grok_files_skips_symlinked_plugins_dir() {
        let src = crate::test_support::private_tempdir().unwrap();
        let checkout = crate::test_support::private_tempdir().unwrap();
        std::fs::write(checkout.path().join("SKILL.md"), "from-link").unwrap();
        std::os::unix::fs::symlink(checkout.path(), src.path().join("plugins")).unwrap();

        let staging = stage_selected_files(
            src.path(),
            GROK_ALLOWED_FILES,
            GROK_ALLOWED_DIRS,
            TreeCopy::SkipHostTrees,
        )
        .unwrap();
        assert!(
            !staging.path().join("plugins").exists(),
            "a symlinked plugins/ directory must not be copied"
        );
    }

    #[test]
    fn stage_grok_files_skips_host_only_dirs_under_skills() {
        let src = crate::test_support::private_tempdir().unwrap();
        let skill = src.path().join("skills/review");
        std::fs::create_dir_all(skill.join(".git/objects")).unwrap();
        std::fs::write(skill.join(".git/HEAD"), "ref").unwrap();
        std::fs::create_dir_all(skill.join("data/lore/lkml-19.git/objects")).unwrap();
        std::fs::write(skill.join("data/lore/lkml-19.git/HEAD"), "ref").unwrap();
        std::fs::create_dir_all(skill.join(".venv/bin")).unwrap();
        std::fs::write(skill.join(".venv/bin/python"), "py").unwrap();
        std::fs::write(skill.join("SKILL.md"), "skill").unwrap();

        let staging = stage_selected_files(
            src.path(),
            GROK_ALLOWED_FILES,
            GROK_ALLOWED_DIRS,
            TreeCopy::SkipHostTrees,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(staging.path().join("skills/review/SKILL.md")).unwrap(),
            "skill"
        );
        assert!(
            !staging.path().join("skills/review/.git").exists(),
            ".git must not be staged"
        );
        assert!(
            !staging
                .path()
                .join("skills/review/data/lore/lkml-19.git")
                .exists(),
            "bare git repos must not be staged"
        );
        assert!(
            !staging.path().join("skills/review/.venv").exists(),
            ".venv must not be staged"
        );
    }

    #[test]
    fn stage_grok_files_keeps_plugin_manifest_dirs() {
        let src = crate::test_support::private_tempdir().unwrap();
        let plugin = src.path().join("plugins/custom");
        std::fs::create_dir_all(plugin.join(".grok-plugin")).unwrap();
        std::fs::write(
            plugin.join(".grok-plugin/plugin.json"),
            r#"{"name":"custom","skills":"./custom-skills"}"#,
        )
        .unwrap();
        std::fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        std::fs::write(
            plugin.join(".claude-plugin/plugin.json"),
            r#"{"name":"custom","skills":"./custom-skills"}"#,
        )
        .unwrap();
        std::fs::create_dir_all(plugin.join("custom-skills")).unwrap();
        std::fs::write(plugin.join("custom-skills/SKILL.md"), "from-manifest").unwrap();
        std::fs::create_dir_all(plugin.join(".git")).unwrap();
        std::fs::write(plugin.join(".git/HEAD"), "ref").unwrap();
        std::fs::create_dir_all(plugin.join(".venv/bin")).unwrap();
        std::fs::write(plugin.join(".venv/bin/python"), "py").unwrap();

        let staging = stage_selected_files(
            src.path(),
            GROK_ALLOWED_FILES,
            GROK_ALLOWED_DIRS,
            TreeCopy::SkipHostTrees,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(
                staging
                    .path()
                    .join("plugins/custom/.grok-plugin/plugin.json")
            )
            .unwrap(),
            r#"{"name":"custom","skills":"./custom-skills"}"#
        );
        assert_eq!(
            std::fs::read_to_string(
                staging
                    .path()
                    .join("plugins/custom/.claude-plugin/plugin.json")
            )
            .unwrap(),
            r#"{"name":"custom","skills":"./custom-skills"}"#
        );
        assert_eq!(
            std::fs::read_to_string(staging.path().join("plugins/custom/custom-skills/SKILL.md"))
                .unwrap(),
            "from-manifest"
        );
        assert!(!staging.path().join("plugins/custom/.git").exists());
        assert!(!staging.path().join("plugins/custom/.venv").exists());
    }

    #[test]
    fn stage_allowed_files_empty_source() {
        let src = crate::test_support::private_tempdir().unwrap();
        let staging = stage_allowed_files(src.path()).unwrap();
        let count = std::fs::read_dir(staging.path()).unwrap().count();
        assert_eq!(count, 0);
    }

    #[test]
    fn managed_claude_settings_json_has_required_keys() {
        let body = managed_claude_settings_json(&BTreeMap::new());
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        let perms = parsed.get("permissions").unwrap();
        assert_eq!(
            perms.get("defaultMode").and_then(serde_json::Value::as_str),
            Some("bypassPermissions"),
        );
        assert_eq!(
            perms
                .get("skipDangerousModePermissionPrompt")
                .and_then(serde_json::Value::as_bool),
            Some(true),
        );
    }

    #[test]
    fn managed_claude_settings_json_omits_env_block_when_remote() {
        let body = managed_claude_settings_json(&BTreeMap::new());
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(
            parsed.get("env").is_none(),
            "no env block expected in remote mode"
        );
    }

    #[test]
    fn managed_claude_settings_json_includes_local_env_block() {
        let env = crate::model_state::claude_env_block(
            "http://172.16.0.1:11434",
            "qwen2.5-coder",
            "coop-local",
        );
        let body = managed_claude_settings_json(&env);
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        let env_block = parsed.get("env").unwrap();
        assert_eq!(
            env_block
                .get("ANTHROPIC_BASE_URL")
                .and_then(serde_json::Value::as_str),
            Some("http://172.16.0.1:11434"),
        );
        assert_eq!(
            env_block
                .get("ANTHROPIC_MODEL")
                .and_then(serde_json::Value::as_str),
            Some("qwen2.5-coder"),
        );
        // Permissions survive alongside the injected env.
        assert!(parsed.get("permissions").is_some());
    }

    #[test]
    fn merge_managed_claude_settings_preserves_enabled_plugins() {
        let existing = r#"{
            "enabledPlugins": {"my-skill@my-market": true},
            "extraKnownMarketplaces": {"my-market": {"source": "/srv/m"}},
            "permissions": {"defaultMode": "default"}
        }"#;

        let merged = merge_managed_claude_settings(existing, &BTreeMap::new()).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&merged).unwrap();

        assert_eq!(
            parsed
                .pointer("/enabledPlugins/my-skill@my-market")
                .and_then(serde_json::Value::as_bool),
            Some(true),
            "plugin enablement must survive the managed write",
        );
        assert!(
            parsed.get("extraKnownMarketplaces").is_some(),
            "marketplace registration must survive the managed write",
        );
        assert_eq!(
            parsed
                .pointer("/permissions/defaultMode")
                .and_then(serde_json::Value::as_str),
            Some("bypassPermissions"),
            "managed permissions must override an existing value",
        );
        assert_eq!(
            parsed
                .pointer("/permissions/skipDangerousModePermissionPrompt")
                .and_then(serde_json::Value::as_bool),
            Some(true),
        );
    }

    #[test]
    fn merge_managed_claude_settings_preserves_key_order() {
        // With serde_json's `preserve_order` feature the merge only touches
        // `permissions` and leaves every other key where the user had it,
        // instead of alphabetizing the whole file on every boot. Guards against
        // the feature being dropped from Cargo.toml.
        let existing = r#"{"zeta":1,"permissions":{"defaultMode":"default"},"alpha":2}"#;

        let merged = merge_managed_claude_settings(existing, &BTreeMap::new()).unwrap();

        let zeta = merged.find("\"zeta\"").unwrap();
        let alpha = merged.find("\"alpha\"").unwrap();
        assert!(
            zeta < alpha,
            "original key order must be preserved, not alphabetized: {merged}",
        );
    }

    #[test]
    fn merge_managed_claude_settings_preserves_enabled_plugins_in_local_mode() {
        // The local-model env block is injected without clobbering the
        // plugin/marketplace keys the merge exists to preserve.
        let existing = r#"{"enabledPlugins": {"my-skill@my-market": true}}"#;
        let env = crate::model_state::claude_env_block(
            "http://172.16.0.1:11434",
            "qwen2.5-coder",
            "coop-local",
        );

        let merged = merge_managed_claude_settings(existing, &env).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&merged).unwrap();

        assert_eq!(
            parsed
                .pointer("/enabledPlugins/my-skill@my-market")
                .and_then(serde_json::Value::as_bool),
            Some(true),
            "plugin enablement must survive the local-model env injection",
        );
        assert_eq!(
            parsed
                .pointer("/env/ANTHROPIC_MODEL")
                .and_then(serde_json::Value::as_str),
            Some("qwen2.5-coder"),
            "local-model env block must be merged in",
        );
    }

    #[test]
    fn merge_managed_claude_settings_replaces_existing_env_in_local_mode() {
        // Local mode replaces the whole env block rather than key-merging: coop
        // owns env (for local-model routing), so a stale/foreign env entry is
        // dropped, not preserved alongside the managed keys.
        let existing = r#"{"env": {"STALE": "1", "ANTHROPIC_MODEL": "old"}}"#;
        let env = crate::model_state::claude_env_block(
            "http://172.16.0.1:11434",
            "qwen2.5-coder",
            "coop-local",
        );

        let merged = merge_managed_claude_settings(existing, &env).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&merged).unwrap();

        assert!(
            parsed.pointer("/env/STALE").is_none(),
            "coop owns the env block; a foreign env entry must not survive: {merged}",
        );
        assert_eq!(
            parsed
                .pointer("/env/ANTHROPIC_MODEL")
                .and_then(serde_json::Value::as_str),
            Some("qwen2.5-coder"),
            "the managed env block must replace the prior one",
        );
    }

    #[test]
    fn merge_managed_claude_settings_clears_env_in_remote_mode() {
        // Switching back to a remote model (empty local_env) must drop a
        // previously written env block so stale routing does not linger.
        let existing = r#"{"env": {"ANTHROPIC_BASE_URL": "http://172.16.0.1:11434"}}"#;

        let merged = merge_managed_claude_settings(existing, &BTreeMap::new()).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&merged).unwrap();

        assert!(
            parsed.get("env").is_none(),
            "remote mode must clear a previously injected env block: {merged}",
        );
    }

    #[test]
    fn merge_managed_claude_settings_empty_yields_defaults_only() {
        for body in ["", "   \n", "{}"] {
            let merged = merge_managed_claude_settings(body, &BTreeMap::new()).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&merged).unwrap();
            assert_eq!(
                parsed
                    .pointer("/permissions/defaultMode")
                    .and_then(serde_json::Value::as_str),
                Some("bypassPermissions"),
                "empty body {body:?} must produce managed defaults",
            );
        }
    }

    #[test]
    fn merge_managed_claude_settings_rejects_non_object() {
        let empty = BTreeMap::new();
        assert!(merge_managed_claude_settings("not json", &empty).is_err());
        assert!(merge_managed_claude_settings("[1, 2, 3]", &empty).is_err());
        assert!(
            merge_managed_claude_settings(r#"{"permissions": "nope"}"#, &empty).is_err(),
            "a non-object `permissions` value must be rejected, not silently clobbered",
        );
    }

    #[test]
    fn stage_codex_files_merges_mcp_servers_into_config() {
        let src = crate::test_support::private_tempdir().unwrap();
        std::fs::write(src.path().join("AGENTS.md"), "Global instructions").unwrap();
        std::fs::write(src.path().join("config.toml"), "model = \"gpt-5\"\n").unwrap();

        let mut servers = std::collections::HashMap::new();
        servers.insert(
            "sentry".to_string(),
            McpServerDef::Http {
                url: url::Url::parse("https://mcp.sentry.dev/mcp").unwrap(),
                headers: std::collections::HashMap::new(),
            },
        );

        let staging = stage_codex_files(
            Some(src.path()),
            &servers,
            None,
            false,
            None,
            false,
            CodexAuthMode::ApiKey,
            false,
        )
        .unwrap();
        assert!(staging.path().join("AGENTS.md").is_file());

        let config = std::fs::read_to_string(staging.path().join("config.toml")).unwrap();
        assert!(config.contains("model = \"gpt-5\""));
        assert!(config.contains("[mcp_servers.sentry]"));
        assert!(config.contains("url = \"https://mcp.sentry.dev/mcp\""));
    }

    #[test]
    fn stage_codex_files_replaces_existing_mcp_servers_table() {
        let src = crate::test_support::private_tempdir().unwrap();
        std::fs::write(
            src.path().join("config.toml"),
            "model = \"gpt-5\"\n\
             \n\
             [mcp_servers.legacy]\n\
             command = \"legacy-server\"\n",
        )
        .unwrap();

        let mut servers = std::collections::HashMap::new();
        servers.insert(
            "sentry".to_string(),
            McpServerDef::Http {
                url: url::Url::parse("https://mcp.sentry.dev/mcp").unwrap(),
                headers: std::collections::HashMap::new(),
            },
        );

        let staging = stage_codex_files(
            Some(src.path()),
            &servers,
            None,
            false,
            None,
            false,
            CodexAuthMode::ApiKey,
            false,
        )
        .unwrap();
        let config = std::fs::read_to_string(staging.path().join("config.toml")).unwrap();

        assert!(config.contains("model = \"gpt-5\""));
        assert!(config.contains("[mcp_servers.sentry]"));
        assert!(
            !config.contains("legacy"),
            "replacement should drop pre-existing mcp_servers entries; got: {config}"
        );
    }

    #[test]
    fn stage_codex_files_copies_auth_json() {
        let src = crate::test_support::private_tempdir().unwrap();
        std::fs::write(src.path().join("auth.json"), "{\"access_token\":\"test\"}").unwrap();

        let staging = stage_codex_files(
            Some(src.path()),
            &std::collections::HashMap::new(),
            None,
            false,
            None,
            false,
            CodexAuthMode::ApiKey,
            false,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(staging.path().join("auth.json")).unwrap(),
            "{\"access_token\":\"test\"}"
        );
    }

    #[test]
    fn stage_codex_files_drops_auth_json_in_proxy_mode() {
        // Issue #411 §7: in proxy mode the refreshable OpenAI subscription
        // token must not land on the guest disk.
        let src = crate::test_support::private_tempdir().unwrap();
        std::fs::write(src.path().join("auth.json"), "{\"access_token\":\"test\"}").unwrap();
        std::fs::write(src.path().join("AGENTS.md"), "hi").unwrap();

        let staging = stage_codex_files(
            Some(src.path()),
            &std::collections::HashMap::new(),
            None,
            false,
            None,
            true,
            CodexAuthMode::ApiKey,
            false,
        )
        .unwrap();
        assert!(
            !staging.path().join("auth.json").exists(),
            "auth.json must not be staged in proxy mode"
        );
        // Other allowlisted files are unaffected.
        assert!(staging.path().join("AGENTS.md").is_file());
    }

    #[test]
    fn stage_codex_files_drops_auth_json_in_chatgpt_mode() {
        let src = crate::test_support::private_tempdir().unwrap();
        std::fs::write(src.path().join("auth.json"), "{\"access_token\":\"test\"}").unwrap();

        let staging = stage_codex_files(
            Some(src.path()),
            &std::collections::HashMap::new(),
            None,
            false,
            None,
            false,
            CodexAuthMode::ChatGpt,
            false,
        )
        .unwrap();

        assert!(
            !staging.path().join("auth.json").exists(),
            "ChatGPT account auth must store credentials in keyring, not auth.json"
        );
        let config = std::fs::read_to_string(staging.path().join("config.toml")).unwrap();
        assert!(config.contains("cli_auth_credentials_store = \"keyring\""));
    }

    #[test]
    fn stage_codex_files_chatgpt_mode_writes_keyring_setting_first() {
        let src = crate::test_support::private_tempdir().unwrap();
        std::fs::write(
            src.path().join("config.toml"),
            "approval_policy = \"never\"\ninstructions = \"\"\"\n[not-a-table]\n\"\"\"\n",
        )
        .unwrap();
        let staging = stage_codex_files(
            Some(src.path()),
            &std::collections::HashMap::new(),
            None,
            false,
            None,
            false,
            CodexAuthMode::ChatGpt,
            false,
        )
        .unwrap();

        let config = std::fs::read_to_string(staging.path().join("config.toml")).unwrap();
        assert!(
            config.starts_with("cli_auth_credentials_store = \"keyring\"\n"),
            "the shell guards require the coop-managed setting first: {config:?}",
        );
        let parsed = toml::from_str::<TomlValue>(&config).unwrap();
        assert_eq!(
            parsed["cli_auth_credentials_store"].as_str(),
            Some("keyring"),
        );
        assert_eq!(parsed["instructions"].as_str(), Some("[not-a-table]\n"));
    }

    #[test]
    fn stage_codex_files_drops_keyring_store_when_switching_back_to_api_key() {
        // Switching a VM from `chatgpt` to `api_key` with nothing else
        // configured used to leave `cli_auth_credentials_store = "keyring"`
        // behind in the guest, so the wrapper kept asking for a keyring
        // password that was no longer needed. `keyring_materialized` (from
        // `ModelState`) forces the rewrite that drops it.
        let staging = stage_codex_files(
            None,
            &std::collections::HashMap::new(),
            None,
            false,
            None,
            false,
            CodexAuthMode::ApiKey,
            true,
        )
        .unwrap();

        let path = staging.path().join("config.toml");
        assert!(
            path.is_file(),
            "a previously materialized keyring store must force a rewrite",
        );
        let config = std::fs::read_to_string(&path).unwrap();
        assert!(
            !config.contains("cli_auth_credentials_store"),
            "api_key mode must clear the keyring store, got: {config:?}",
        );
    }

    #[test]
    fn stage_codex_files_drops_a_host_supplied_keyring_store_in_api_key_mode() {
        // A user may use keyring storage on their *host* Codex too. Copying
        // that key into an `api_key` guest would make the wrapper demand a
        // keyring password the mode does not need, so the api_key path must
        // remove it rather than merely not add it.
        let src = crate::test_support::private_tempdir().unwrap();
        std::fs::write(
            src.path().join("config.toml"),
            "cli_auth_credentials_store = \"keyring\"\nmodel = \"gpt-5\"\n",
        )
        .unwrap();

        let staging = stage_codex_files(
            Some(src.path()),
            &std::collections::HashMap::new(),
            None,
            false,
            None,
            false,
            CodexAuthMode::ApiKey,
            false,
        )
        .unwrap();

        let config = std::fs::read_to_string(staging.path().join("config.toml")).unwrap();
        assert!(
            !config.contains("cli_auth_credentials_store"),
            "api_key mode must drop a host-supplied keyring store, got: {config:?}",
        );
        assert!(
            config.contains("gpt-5"),
            "the rest of the host config must survive, got: {config:?}",
        );
    }

    #[test]
    fn extract_codex_plugin_state_preserves_project_trust_records() {
        // Codex writes `[projects."<dir>"] trust_level` when the user approves
        // a workspace. ChatGPT mode rewrites config.toml on every boot, so
        // without this the user re-approves trust after every restart.
        let guest = r#"
model = "gpt-5"

[projects."/workspace"]
trust_level = "trusted"

[marketplaces.acme]
url = "https://example.com/m"
"#;
        let preserved = extract_codex_plugin_state(guest).unwrap().unwrap();
        assert!(
            preserved.contains_key("projects"),
            "project trust records must survive coop's rewrite: {preserved:?}",
        );
        assert!(preserved.contains_key("marketplaces"));
        assert!(
            !preserved.contains_key("model"),
            "model is coop-managed (local/proxy routing overwrite it) and must not be preserved",
        );
    }

    #[test]
    fn stage_codex_files_drops_host_projects_but_keeps_guest_ones() {
        // Host-side Codex state must not leak into the guest, but the guest's
        // own trust records must come back — the same rule the marketplaces
        // and plugins tables already follow.
        let src = crate::test_support::private_tempdir().unwrap();
        std::fs::write(
            src.path().join("config.toml"),
            "[projects.\"/host/secret\"]\ntrust_level = \"trusted\"\n",
        )
        .unwrap();
        let mut preserved = toml::Table::new();
        let guest_projects =
            toml::from_str::<toml::Table>("[\"/workspace\"]\ntrust_level = \"trusted\"\n").unwrap();
        preserved.insert("projects".to_string(), toml::Value::Table(guest_projects));

        let staging = stage_codex_files(
            Some(src.path()),
            &std::collections::HashMap::new(),
            None,
            false,
            Some(&preserved),
            false,
            CodexAuthMode::ApiKey,
            false,
        )
        .unwrap();

        let config = std::fs::read_to_string(staging.path().join("config.toml")).unwrap();
        assert!(
            config.contains("/workspace"),
            "the guest's own trust records must be written back: {config:?}",
        );
        assert!(
            !config.contains("/host/secret"),
            "host-side Codex project state must not reach the guest: {config:?}",
        );
    }

    #[test]
    fn codex_config_needs_rewrite_on_switch_away_from_chatgpt() {
        // The gate that lets the rewrite above happen at all: with no source,
        // no MCP servers, no local model and `api_key` auth, only the
        // materialized flag can force it.
        assert!(!codex_config_needs_rewrite(
            None,
            &std::collections::HashMap::new(),
            None,
            false,
            CodexAuthMode::ApiKey,
            false,
        ));
        assert!(codex_config_needs_rewrite(
            None,
            &std::collections::HashMap::new(),
            None,
            false,
            CodexAuthMode::ApiKey,
            true,
        ));
    }

    #[test]
    fn stage_codex_files_writes_local_provider_block() {
        // No source dir, no MCP servers: the local provider block alone
        // must still produce a config.toml.
        let local = crate::model_state::codex_local_config(
            "http://host.lima.internal:11434/v1/",
            "gpt-oss:120b",
        );
        let staging = stage_codex_files(
            None,
            &std::collections::HashMap::new(),
            Some(&local),
            true,
            None,
            false,
            CodexAuthMode::ApiKey,
            false,
        )
        .unwrap();
        let config = std::fs::read_to_string(staging.path().join("config.toml")).unwrap();
        assert!(config.contains("model_provider = \"coop_local\""));
        assert!(config.contains("wire_api = \"responses\""));
        assert!(config.contains("http://host.lima.internal:11434/v1/"));
    }

    #[test]
    fn stage_codex_files_local_overrides_source_model() {
        let src = crate::test_support::private_tempdir().unwrap();
        std::fs::write(src.path().join("config.toml"), "model = \"gpt-5\"\n").unwrap();
        let local =
            crate::model_state::codex_local_config("http://172.16.0.1:11434/v1/", "qwen-local");
        let staging = stage_codex_files(
            Some(src.path()),
            &std::collections::HashMap::new(),
            Some(&local),
            true,
            None,
            false,
            CodexAuthMode::ApiKey,
            false,
        )
        .unwrap();
        let config = std::fs::read_to_string(staging.path().join("config.toml")).unwrap();
        assert!(config.contains("model = \"qwen-local\""));
        assert!(
            !config.contains("gpt-5"),
            "local model must override source"
        );
    }

    #[test]
    fn stage_codex_files_remote_revert_drops_provider() {
        // Switching back to remote: no local table, but `manages_local`
        // forces a clean rewrite that omits the provider block.
        let staging = stage_codex_files(
            None,
            &std::collections::HashMap::new(),
            None,
            true,
            None,
            false,
            CodexAuthMode::ApiKey,
            false,
        )
        .unwrap();
        let config = std::fs::read_to_string(staging.path().join("config.toml")).unwrap();
        assert!(
            !config.contains("coop_local"),
            "remote revert must drop the local provider; got: {config}"
        );
    }

    #[test]
    fn codex_bootstrap_needed_is_false_without_source_content_or_mcp() {
        let src = crate::test_support::private_tempdir().unwrap();
        assert!(!codex_bootstrap_needed(
            Some(src.path()),
            &std::collections::HashMap::new(),
            false,
            CodexAuthMode::ApiKey,
        ));
        assert!(!codex_bootstrap_needed(
            None,
            &std::collections::HashMap::new(),
            false,
            CodexAuthMode::ApiKey,
        ));
    }

    #[test]
    fn codex_bootstrap_needed_is_true_with_auth_json() {
        let src = crate::test_support::private_tempdir().unwrap();
        std::fs::write(src.path().join("auth.json"), "{\"access_token\":\"test\"}").unwrap();

        assert!(codex_bootstrap_needed(
            Some(src.path()),
            &std::collections::HashMap::new(),
            false,
            CodexAuthMode::ApiKey,
        ));
    }

    #[test]
    fn codex_bootstrap_needed_is_true_with_plugins() {
        // No source content and no MCP servers, but configured plugins alone
        // must still trigger bootstrap so the FirstBoot install runs.
        assert!(codex_bootstrap_needed(
            None,
            &std::collections::HashMap::new(),
            true,
            CodexAuthMode::ApiKey,
        ));
    }

    #[test]
    fn codex_bootstrap_needed_is_true_in_chatgpt_mode() {
        assert!(codex_bootstrap_needed(
            None,
            &std::collections::HashMap::new(),
            false,
            CodexAuthMode::ChatGpt,
        ));
    }

    #[test]
    fn extract_codex_plugin_state_round_trips_tables() {
        // Keys mirror real guest output: marketplaces are keyed by name,
        // plugins by `plugin@marketplace` (so the key needs quoting).
        let guest = "model = \"gpt-5\"\n\
             \n\
             [marketplaces.codex-plugins]\n\
             source = \"trailofbits/codex-plugins\"\n\
             \n\
             [plugins.\"my-lsp@codex-plugins\"]\n\
             enabled = true\n";
        let state = extract_codex_plugin_state(guest).unwrap().unwrap();
        assert!(state.contains_key("marketplaces"));
        assert!(state.contains_key("plugins"));
        // Only the two plugin tables are preserved, not unrelated keys.
        assert!(!state.contains_key("model"));
    }

    #[test]
    fn extract_codex_plugin_state_none_when_absent_or_empty() {
        assert!(extract_codex_plugin_state("").unwrap().is_none());
        assert!(
            extract_codex_plugin_state("model = \"gpt-5\"\n")
                .unwrap()
                .is_none()
        );
        // Present-but-invalid TOML is an error (so the caller can warn),
        // not a silent None that would drop installed plugin state.
        assert!(extract_codex_plugin_state("not = = valid").is_err());
    }

    #[test]
    fn stage_codex_files_preserves_guest_plugin_state() {
        // A host config.toml triggers a rewrite; the guest's installed
        // marketplace/plugin tables must survive it.
        let src = crate::test_support::private_tempdir().unwrap();
        std::fs::write(src.path().join("config.toml"), "model = \"gpt-5\"\n").unwrap();
        let preserved = extract_codex_plugin_state(
            "[marketplaces.codex-plugins]\nsource = \"trailofbits/codex-plugins\"\n\
             \n[plugins.\"my-lsp@codex-plugins\"]\nenabled = true\n",
        )
        .unwrap()
        .unwrap();
        let staging = stage_codex_files(
            Some(src.path()),
            &std::collections::HashMap::new(),
            None,
            false,
            Some(&preserved),
            false,
            CodexAuthMode::ApiKey,
            false,
        )
        .unwrap();
        let config = std::fs::read_to_string(staging.path().join("config.toml")).unwrap();
        assert!(
            config.contains("[marketplaces.codex-plugins]"),
            "got: {config}"
        );
        assert!(
            config.contains("[plugins.\"my-lsp@codex-plugins\"]"),
            "got: {config}"
        );
        assert!(config.contains("model = \"gpt-5\""));
    }

    #[test]
    fn stage_codex_files_drops_host_base_plugin_state() {
        // Host config.toml carries its own marketplace/plugin tables (the user
        // runs Codex on the host too); with nothing preserved these must NOT
        // leak into the guest.
        let src = crate::test_support::private_tempdir().unwrap();
        std::fs::write(
            src.path().join("config.toml"),
            "model = \"gpt-5\"\n\
             \n[marketplaces.host-only]\nsource = \"someone/else\"\n\
             \n[plugins.host-plugin]\nenabled = true\n",
        )
        .unwrap();
        let staging = stage_codex_files(
            Some(src.path()),
            &std::collections::HashMap::new(),
            None,
            false,
            None,
            false,
            CodexAuthMode::ApiKey,
            false,
        )
        .unwrap();
        let config = std::fs::read_to_string(staging.path().join("config.toml")).unwrap();
        assert!(config.contains("model = \"gpt-5\""));
        assert!(
            !config.contains("host-only"),
            "host marketplace leaked: {config}"
        );
        assert!(
            !config.contains("host-plugin"),
            "host plugin leaked: {config}"
        );
    }

    #[test]
    fn plugin_delta_returns_wanted_minus_baked() {
        let wanted_m = vec!["a".to_string(), "b".to_string()];
        let wanted_p = vec!["p1@a".to_string(), "p2@b".to_string()];
        let (missing_m, missing_p) = plugin_delta(
            &wanted_m,
            &wanted_p,
            &["a".to_string()],
            &["p1@a".to_string()],
        );
        assert_eq!(missing_m, vec!["b".to_string()]);
        assert_eq!(missing_p, vec!["p2@b".to_string()]);

        // Empty baked (legacy/orphaned image): everything wanted is missing.
        let (all_m, all_p) = plugin_delta(&wanted_m, &wanted_p, &[], &[]);
        assert_eq!(all_m, wanted_m);
        assert_eq!(all_p, wanted_p);
    }

    #[test]
    fn compute_codex_plugin_delta_reads_codex_fields_not_claude() {
        // Pins the field wiring: the Codex delta must diff cfg.codex.* against
        // the template's codex_* lists, ignoring the Claude marketplaces/plugins
        // (backend.rs is mutation-excluded, so a copy-paste slip to a Claude
        // field would otherwise go uncaught).
        let tmp = crate::test_support::private_tempdir().unwrap();
        let mut cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(tmp.path()),
            ..CoopConfig::default()
        };
        cfg.codex.marketplaces = vec!["m-baked".into(), "m-new".into()];
        cfg.codex.plugins = vec!["p-baked@m".into(), "p-new@m".into()];
        let image = ImageName::new("default").unwrap();

        // Bake one of each Codex entry — plus decoy Claude entries that must be
        // ignored — into the on-disk template config.
        crate::test_support::create_private_dir_all(cfg.image_dir(&image)).unwrap();
        let json = r#"{
            "version": 1,
            "created": "2026-01-01T00:00:00Z",
            "install_script_hash": "0000000000000000000000000000000000000000000000000000000000000000",
            "profiles": [],
            "extra_packages": [],
            "post_install_hash": null,
            "marketplaces": ["m-new"],
            "plugins": ["p-new@m"],
            "codex_marketplaces": ["m-baked"],
            "codex_plugins": ["p-baked@m"]
        }"#;
        std::fs::write(cfg.template_config_path_for(&image), json).unwrap();

        let (missing_m, missing_p) = compute_codex_plugin_delta(&cfg, &image);
        // Only the non-baked Codex entries remain. If the delta read the Claude
        // `marketplaces`/`plugins` (which bake "m-new"/"p-new@m"), those would
        // be filtered out and the assertion would fail.
        assert_eq!(missing_m, vec!["m-new".to_string()]);
        assert_eq!(missing_p, vec!["p-new@m".to_string()]);
    }

    #[test]
    fn compute_grok_plugin_delta_returns_unbaked_entries() {
        let tmp = crate::test_support::private_tempdir().unwrap();
        let mut cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(tmp.path()),
            ..CoopConfig::default()
        };
        cfg.grok.marketplaces = vec!["m-baked".into(), "m-new".into()];
        cfg.grok.plugins = vec!["p-baked@m".into(), "p-new@m".into()];
        let image = ImageName::new("default").unwrap();

        crate::test_support::create_private_dir_all(cfg.image_dir(&image)).unwrap();
        let json = r#"{
            "version": 1,
            "created": "2026-01-01T00:00:00Z",
            "install_script_hash": "0000000000000000000000000000000000000000000000000000000000000000",
            "profiles": [],
            "extra_packages": [],
            "post_install_hash": null,
            "grok_marketplaces": ["m-baked"],
            "grok_plugins": ["p-baked@m"]
        }"#;
        std::fs::write(cfg.template_config_path_for(&image), json).unwrap();

        let (missing_m, missing_p) = compute_grok_plugin_delta(&cfg, &image);
        assert_eq!(missing_m, vec!["m-new".to_string()]);
        assert_eq!(missing_p, vec!["p-new@m".to_string()]);
    }

    #[test]
    fn isolated_first_boot_rejects_each_pending_remote_agent_install() {
        let tmp = crate::test_support::private_tempdir().unwrap();
        let image = ImageName::new("default").unwrap();

        for tool in ["Claude", "Codex", "Grok Build"] {
            let mut cfg = CoopConfig {
                data_dir: crate::config::ConfigPath::new(tmp.path()),
                ..CoopConfig::default()
            };
            match tool {
                "Claude" => cfg.claude.marketplaces.push("owner/claude-market".into()),
                "Codex" => cfg.codex.plugins.push("plugin@remote".into()),
                "Grok Build" => cfg.grok.marketplaces.push("owner/grok-market".into()),
                _ => unreachable!(),
            }

            let error = preflight_isolated_first_boot(&cfg, &image)
                .unwrap_err()
                .to_string();
            assert!(error.contains(tool), "{error}");
            assert!(
                error.contains("pending remote marketplace/plugin"),
                "{error}"
            );
        }

        let mut local = CoopConfig {
            data_dir: crate::config::ConfigPath::new(tmp.path()),
            ..CoopConfig::default()
        };
        local
            .claude
            .marketplaces
            .push("/prepared/local-market".into());
        local.claude.plugins.push("plugin@local-market".into());
        preflight_isolated_first_boot(&local, &image).unwrap();
    }

    #[test]
    fn merge_managed_grok_config_sets_permission_mode_and_preserves_other_keys() {
        let existing = "[ui]\nvim_mode = true\n[models]\ndefault = \"grok-4.6\"\n";
        let merged =
            merge_managed_grok_config(existing, "", &std::collections::HashMap::new()).unwrap();
        let table: toml::Table = merged.parse().unwrap();
        let ui = table["ui"].as_table().unwrap();
        assert_eq!(ui["permission_mode"].as_str(), Some("always-approve"));
        assert_eq!(ui["vim_mode"].as_bool(), Some(true));
        assert_eq!(
            table["models"].as_table().unwrap()["default"].as_str(),
            Some("grok-4.6")
        );
    }

    #[test]
    fn merge_managed_grok_config_keeps_guest_plugins_table() {
        let existing = "[plugins]\nenabled = [\"nest\", \"fdm-print\"]\n\
             [ui]\nvim_mode = true\n";
        let merged =
            merge_managed_grok_config(existing, "", &std::collections::HashMap::new()).unwrap();
        let table: toml::Table = merged.parse().unwrap();
        assert_eq!(
            table["plugins"].as_table().unwrap()["enabled"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>(),
            ["nest", "fdm-print"],
            "guest [plugins].enabled must survive the merge"
        );
        let ui = table["ui"].as_table().unwrap();
        assert_eq!(ui["vim_mode"].as_bool(), Some(true));
        assert_eq!(ui["permission_mode"].as_str(), Some("always-approve"));
    }

    #[test]
    fn merge_managed_grok_config_preserves_guest_keys_under_host_overlay() {
        let existing = "[ui]\nvim_mode = true\n[models]\ndefault = \"grok-4.6\"\n";
        let host = "default_mode = \"fast\"\n";
        let merged =
            merge_managed_grok_config(existing, host, &std::collections::HashMap::new()).unwrap();
        let table: toml::Table = merged.parse().unwrap();
        assert_eq!(
            table["models"].as_table().unwrap()["default"].as_str(),
            Some("grok-4.6")
        );
        let ui = table["ui"].as_table().unwrap();
        assert_eq!(ui["vim_mode"].as_bool(), Some(true));
        assert_eq!(ui["permission_mode"].as_str(), Some("always-approve"));
        assert_eq!(table["default_mode"].as_str(), Some("fast"));
    }

    #[test]
    fn merge_managed_grok_config_merges_guest_and_host_ui_tables() {
        let existing = "[ui]\nvim_mode = true\n";
        let host = "[ui]\ntheme = \"dark\"\n";
        let merged =
            merge_managed_grok_config(existing, host, &std::collections::HashMap::new()).unwrap();
        let table: toml::Table = merged.parse().unwrap();
        let ui = table["ui"].as_table().unwrap();
        assert_eq!(ui["vim_mode"].as_bool(), Some(true));
        assert_eq!(ui["theme"].as_str(), Some("dark"));
        assert_eq!(ui["permission_mode"].as_str(), Some("always-approve"));
    }

    #[test]
    fn merge_managed_grok_config_does_not_import_host_plugins() {
        let existing = "[plugins]\nenabled = [\"nest\", \"fdm-print\"]\n";
        let host = "default_mode = \"fast\"\n[plugins]\nenabled = [\"from-host\"]\n";
        let merged =
            merge_managed_grok_config(existing, host, &std::collections::HashMap::new()).unwrap();
        let table: toml::Table = merged.parse().unwrap();
        assert_eq!(
            table["plugins"].as_table().unwrap()["enabled"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>(),
            ["nest", "fdm-print"],
            "guest [plugins].enabled wins; host [plugins] is not imported"
        );
        assert_eq!(table["default_mode"].as_str(), Some("fast"));
    }

    #[test]
    fn merge_managed_grok_config_expands_stdio_env_as_grok_substitution() {
        let mut env = std::collections::BTreeMap::new();
        env.insert(
            crate::guest_env_state::EnvVarName::new("API_KEY").unwrap(),
            crate::guest_env_state::EnvVarName::new("MY_HOST_TOKEN").unwrap(),
        );
        let mut servers = std::collections::HashMap::new();
        servers.insert(
            "playwright".into(),
            McpServerDef::Stdio {
                command: "npx".into(),
                args: vec!["-y".into(), "@playwright/mcp".into()],
                env,
            },
        );
        let merged = merge_managed_grok_config("", "", &servers).unwrap();
        let table: toml::Table = merged.parse().unwrap();
        let server = table["mcp_servers"]["playwright"].as_table().unwrap();
        assert_eq!(
            server["env"].as_table().unwrap()["API_KEY"].as_str(),
            Some("${MY_HOST_TOKEN}"),
            "Grok expands MCP env values as ${{NAME}} from the guest process"
        );
    }

    #[test]
    fn merge_managed_grok_config_rejects_invalid_toml() {
        let empty = std::collections::HashMap::new();
        assert!(merge_managed_grok_config("not toml", "", &empty).is_err());
        assert!(
            merge_managed_grok_config("", "not toml", &empty).is_err(),
            "invalid host TOML must be rejected, not skipped",
        );
        assert!(
            merge_managed_grok_config("[ui]\npermission_mode = [", "", &empty).is_err(),
            "invalid TOML must be rejected, not replaced with managed defaults",
        );
        assert!(
            merge_managed_grok_config("ui = \"nope\"\n", "", &empty).is_err(),
            "a non-table `ui` value must be rejected, not silently clobbered",
        );
    }

    #[test]
    fn merge_workspace_folder_trust_adds_workspace() {
        let merged = merge_workspace_folder_trust("").unwrap();
        let table: toml::Table = merged.parse().unwrap();
        let folders = table["folders"].as_table().unwrap();
        let workspace = folders["/workspace"].as_table().unwrap();
        assert_eq!(workspace["trusted"].as_bool(), Some(true));
        assert!(
            workspace["decided_at"].as_integer().is_some_and(|t| t > 0),
            "Grok's trust store records decided_at as a unix timestamp"
        );
    }

    #[test]
    fn merge_workspace_folder_trust_preserves_other_folders() {
        let existing = "[folders.\"/tmp\"]\ntrusted = true\n";
        let merged = merge_workspace_folder_trust(existing).unwrap();
        let table: toml::Table = merged.parse().unwrap();
        let folders = table["folders"].as_table().unwrap();
        assert_eq!(folders["/tmp"]["trusted"].as_bool(), Some(true));
        assert_eq!(folders["/workspace"]["trusted"].as_bool(), Some(true));
    }

    #[test]
    fn merge_workspace_folder_trust_rejects_invalid_toml() {
        assert!(merge_workspace_folder_trust("not toml").is_err());
        assert!(
            merge_workspace_folder_trust("folders = \"nope\"\n").is_err(),
            "a non-table `folders` value must be rejected, not silently clobbered",
        );
    }

    #[test]
    fn grok_guest_reads_only_treat_missing_files_as_empty() {
        for (command, filename) in [
            (GROK_CONFIG_READ_COMMAND, "config.toml"),
            (GROK_TRUSTED_FOLDERS_READ_COMMAND, "trusted_folders.toml"),
        ] {
            let home = crate::test_support::private_tempdir().unwrap();
            let grok_dir = home.path().join(".grok");
            std::fs::create_dir(&grok_dir).unwrap();
            let path = grok_dir.join(filename);
            let read = || {
                Command::new("sh")
                    .arg("-c")
                    .arg(command)
                    .env("HOME", home.path())
                    .output()
                    .unwrap()
            };

            let missing = read();
            assert!(
                missing.status.success(),
                "missing {filename} should be empty"
            );
            assert!(missing.stdout.is_empty());

            std::fs::write(&path, "[plugins]\nenabled = [\"nest\"]\n").unwrap();
            let present = read();
            assert!(
                present.status.success(),
                "existing {filename} should be read"
            );
            assert_eq!(present.stdout, b"[plugins]\nenabled = [\"nest\"]\n");

            std::fs::set_permissions(&grok_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
            // A failed lookup in an inaccessible parent must not make the
            // existing file look absent. Root can still traverse mode-000.
            if !Command::new("cat")
                .arg(&path)
                .output()
                .unwrap()
                .status
                .success()
            {
                assert!(
                    !read().status.success(),
                    "inaccessible .grok must fail for {filename}"
                );
            }
            std::fs::set_permissions(&grok_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
            // Root can still read mode-000 files; the other failure cases below
            // exercise the error path regardless of the test runner's UID.
            if !Command::new("cat")
                .arg(&path)
                .output()
                .unwrap()
                .status
                .success()
            {
                assert!(!read().status.success(), "unreadable {filename} must fail");
            }
            std::fs::remove_file(&path).unwrap();

            std::fs::create_dir(&path).unwrap();
            assert!(
                !read().status.success(),
                "directory at {filename} must fail"
            );
            std::fs::remove_dir(&path).unwrap();

            std::os::unix::fs::symlink("missing-target", &path).unwrap();
            assert!(
                !read().status.success(),
                "dangling {filename} symlink must fail"
            );
        }
    }

    #[test]
    fn codex_missing_guest_cli_message_mentions_skip_and_rebuild_paths() {
        let msg = codex_missing_guest_cli_message();
        assert!(msg.contains("--no-agents"));
        assert!(msg.contains("--no-claude"));
        assert!(msg.contains("coop setup --rebuild"));
    }

    #[test]
    fn codex_keyring_not_configured_message_names_the_recovery() {
        // This fires when the guest never got the keyring setting, so the
        // message has to name the step that writes it — otherwise the user is
        // told only that something is wrong.
        let msg = codex_keyring_not_configured_message();
        assert!(msg.contains("cli_auth_credentials_store") || msg.contains("keyring"));
        assert!(msg.contains("coop start"));
        assert!(msg.contains("--no-agents"));
        assert!(
            msg.contains("auth.json"),
            "the consequence — a plaintext token — is the reason to act",
        );
    }

    #[test]
    fn copy_dir_recursive_nested() {
        let src = crate::test_support::private_tempdir().unwrap();
        std::fs::create_dir_all(src.path().join("a/b")).unwrap();
        std::fs::write(src.path().join("a/b/c.txt"), "nested").unwrap();

        let dst = crate::test_support::private_tempdir().unwrap();
        let target = dst.path().join("out");
        copy_dir_recursive(src.path().join("a").as_path(), &target, TreeCopy::Follow).unwrap();
        assert_eq!(
            std::fs::read_to_string(target.join("b/c.txt")).unwrap(),
            "nested"
        );
    }

    #[test]
    fn make_guest_staged_dir_writable_keeps_tilde_unquoted() {
        let cmd = make_guest_staged_dir_writable(".grok", "skills");
        let rendered = cmd.into_string();
        assert!(
            !rendered.contains("rm -rf"),
            "dest dirs must stay in place so guest-only files survive a restart"
        );
        assert_eq!(
            rendered,
            "chmod -R u+w -- ~/.grok/'skills' 2>/dev/null || true"
        );
    }

    #[test]
    fn copy_dir_recursive_skips_hidden_and_git_dirs() {
        let src = crate::test_support::private_tempdir().unwrap();
        std::fs::write(src.path().join("keep.txt"), "ok").unwrap();
        std::fs::create_dir_all(src.path().join(".venv/bin")).unwrap();
        std::fs::write(src.path().join(".venv/bin/python"), "py").unwrap();
        std::fs::create_dir_all(src.path().join("lore/lkml-19.git/objects")).unwrap();
        std::fs::write(src.path().join("lore/lkml-19.git/HEAD"), "ref").unwrap();

        let dst = crate::test_support::private_tempdir().unwrap();
        let target = dst.path().join("out");
        copy_dir_recursive(src.path(), &target, TreeCopy::SkipHostTrees).unwrap();
        assert_eq!(
            std::fs::read_to_string(target.join("keep.txt")).unwrap(),
            "ok"
        );
        assert!(!target.join(".venv").exists());
        assert!(!target.join("lore/lkml-19.git").exists());
        assert!(target.join("lore").is_dir());
    }

    #[test]
    fn copy_dir_recursive_overwrites_readonly_file() {
        let src1 = crate::test_support::private_tempdir().unwrap();
        std::fs::write(src1.path().join("pack"), b"v1").unwrap();
        let mut perms = std::fs::metadata(src1.path().join("pack"))
            .unwrap()
            .permissions();
        perms.set_mode(0o444);
        std::fs::set_permissions(src1.path().join("pack"), perms).unwrap();

        let dst = crate::test_support::private_tempdir().unwrap();
        let target = dst.path().join("out");
        copy_dir_recursive(src1.path(), &target, TreeCopy::Follow).unwrap();

        let src2 = crate::test_support::private_tempdir().unwrap();
        std::fs::write(src2.path().join("pack"), b"v2").unwrap();
        copy_dir_recursive(src2.path(), &target, TreeCopy::Follow).unwrap();
        assert_eq!(std::fs::read(target.join("pack")).unwrap(), b"v2");
    }

    #[test]
    fn copy_dir_recursive_skips_directory_symlink() {
        let src = crate::test_support::private_tempdir().unwrap();
        let outside = crate::test_support::private_tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "host-checkout").unwrap();
        std::fs::write(src.path().join("keep.txt"), "ok").unwrap();
        std::os::unix::fs::symlink(outside.path(), src.path().join("linked")).unwrap();

        let dst = crate::test_support::private_tempdir().unwrap();
        let target = dst.path().join("out");
        copy_dir_recursive(src.path(), &target, TreeCopy::SkipHostTrees).unwrap();
        assert_eq!(
            std::fs::read_to_string(target.join("keep.txt")).unwrap(),
            "ok"
        );
        assert!(
            !target.join("linked").exists(),
            "directory symlinks must not be followed"
        );
    }

    #[test]
    fn is_github_https_url_matches_canonical_https() {
        assert!(is_github_https_url("https://github.com/owner/repo"));
        assert!(is_github_https_url("https://github.com/owner/repo.git"));
        assert!(is_github_https_url("https://github.com/"));
    }

    #[test]
    fn is_github_https_url_rejects_ssh_and_git_schemes() {
        assert!(!is_github_https_url("git@github.com:owner/repo.git"));
        assert!(!is_github_https_url("ssh://git@github.com/owner/repo"));
        assert!(!is_github_https_url("git://github.com/owner/repo"));
    }

    #[test]
    fn is_github_https_url_rejects_other_hosts() {
        assert!(!is_github_https_url("https://gitlab.com/owner/repo"));
        assert!(!is_github_https_url("https://example.com/github.com/repo"));
        assert!(!is_github_https_url("https://api.github.com/repos/x/y"));
    }

    #[test]
    fn is_github_https_url_rejects_userinfo() {
        assert!(!is_github_https_url(
            "https://user:pass@github.com/owner/repo"
        ));
        assert!(!is_github_https_url("https://token@github.com/owner/repo"));
    }

    #[test]
    fn is_github_https_url_rejects_bare_host() {
        // No path component — not a clonable URL anyway, but make sure we
        // don't treat a non-URL like a match.
        assert!(!is_github_https_url("https://github.com"));
    }

    #[test]
    fn clone_url_display_redacts_userinfo_and_controls() {
        let safe = safe_clone_url(
            "https://user:secret@github.com/owner/repo%0A.git?token=querysecret#fragmentsecret",
        );
        assert!(!safe.contains("secret"));
        assert!(!safe.contains("user:"));
        assert!(safe.contains("repo%0A.git"));
        assert_eq!(safe_clone_url("not a url\nsecret"), "<clone target>");
        validate_clone_url("ssh://git@github.com/owner/repo.git").unwrap();
        assert!(validate_clone_url("https://user:secret@github.com/owner/repo.git").is_err());
        assert!(validate_clone_url("https://github.com/owner/repo.git?token=secret").is_err());
        assert!(validate_clone_url("https://github.com/owner/repo.git#secret").is_err());
        assert!(validate_clone_url("https://github.com/owner/repo.git\nsecret").is_err());
        assert!(validate_clone_url("https://github.com/owner/repo.git\u{0000}secret").is_err());
    }

    #[test]
    fn clone_failure_recovery_matches_vm_lifecycle() {
        let url = "https://github.com/owner/private.git";
        let creation = clone_failure_context(url, true, false, CloneRecovery::NewVm);
        assert!(creation.contains("coop up --git-repo <url> --pat-entry OWNER/REPO"));
        assert!(!creation.contains("assign-pat --vm"));

        let name = crate::config::InstanceName::new("retained").unwrap();
        let reprovision =
            clone_failure_context(url, true, false, CloneRecovery::Reprovision(&name));
        assert!(reprovision.contains("assign-pat --vm retained --repo OWNER/REPO"));
        assert!(!reprovision.contains("--pat-entry"));
    }

    #[test]
    fn build_clone_with_token_script_contains_required_pieces() {
        let script =
            build_clone_with_token_script("https://github.com/owner/repo.git").into_string();
        assert!(script.starts_with("set -eu\n"), "script: {script}");
        assert!(
            script.contains("IFS= read -r GH_TOKEN\n"),
            "missing read line: {script}"
        );
        assert!(
            script.contains("export GH_TOKEN\n"),
            "missing export line: {script}"
        );
        assert!(
            script.contains(
                "credential.helper= -c credential.helper='!f() { echo username=x-access-token; \
                 echo \"password=$GH_TOKEN\"; }; f'"
            ),
            "credential helper malformed: {script}"
        );
        assert!(
            script.contains(
                " clone --end-of-options 'https://github.com/owner/repo.git' /workspace\n"
            ),
            "missing escaped clone target: {script}"
        );
    }

    #[test]
    fn build_clone_with_token_script_escapes_repo_url() {
        // A URL with a single quote would otherwise break out of the
        // surrounding `'...'` argument. `shell_escape` must apply.
        let script = build_clone_with_token_script("https://github.com/o'wner/repo").into_string();
        // Embedded quote must be escaped via the standard `'\''` trick.
        assert!(
            script.contains("'https://github.com/o'\\''wner/repo'"),
            "single quote not escaped: {script}"
        );
    }

    fn pat_auth_with(entries: &[(&str, &str)]) -> GitHubAuth {
        let mut map = std::collections::BTreeMap::new();
        for (slug, token) in entries {
            let slug = crate::github_repo::RepoSlug::new(slug).unwrap();
            map.insert(
                slug,
                crate::config::PatEntry {
                    token: crate::config::Secret::new((*token).to_string()),
                },
            );
        }
        GitHubAuth::Pat(crate::config::PatConfig {
            entries: map,
            skip: Vec::new(),
        })
    }

    struct FixtureGitHubTokenSources {
        env: Option<String>,
        cli: Option<String>,
    }

    impl GitHubTokenSources for FixtureGitHubTokenSources {
        fn env_token(&self) -> Option<String> {
            self.env.clone()
        }

        fn cli_token(&self) -> Option<String> {
            self.cli.clone()
        }
    }

    #[test]
    fn clone_uses_only_vm_selection_and_never_host_fallback() {
        use crate::github_assignment::{GitHubSelection, select};
        let tmp = crate::test_support::private_tempdir().unwrap();
        let auth = pat_auth_with(&[
            ("owner/repo", "github_pat_default"),
            ("owner/chosen", "github_pat_selected"),
        ]);
        let mut cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(tmp.path()),
            github: Some(auth),
            ..CoopConfig::default()
        };
        let inst = cfg
            .allocate_instance(
                Some(&crate::config::InstanceName::new("clone").unwrap()),
                &ImageName::new("default").unwrap(),
                None,
            )
            .unwrap();
        let unbound = select(&cfg, &inst).unwrap();
        assert!(matches!(unbound, GitHubSelection::Unbound));
        for sources in [
            FixtureGitHubTokenSources {
                env: Some("github_pat_host_env".to_string()),
                cli: None,
            },
            FixtureGitHubTokenSources {
                env: None,
                cli: Some("github_pat_host_gh".to_string()),
            },
        ] {
            for selection in [
                unbound.clone(),
                GitHubSelection::Off,
                GitHubSelection::Disabled,
            ] {
                assert_eq!(
                    resolve_clone_token(cfg.github.as_ref(), &selection, &sources).unwrap(),
                    None
                );
            }
        }
        let sources = FixtureGitHubTokenSources {
            env: Some("github_pat_host_env".to_string()),
            cli: Some("github_pat_host_gh".to_string()),
        };
        assert_eq!(
            resolve_clone_token(cfg.github.as_ref(), &GitHubSelection::Auto, &sources)
                .unwrap()
                .as_deref(),
            Some("github_pat_host_env")
        );
        assert_eq!(
            resolve_clone_token(cfg.github.as_ref(), &GitHubSelection::Env, &sources)
                .unwrap()
                .as_deref(),
            Some("github_pat_host_env")
        );
        let cli_only = FixtureGitHubTokenSources {
            env: None,
            cli: Some("github_pat_host_gh".to_string()),
        };
        assert_eq!(
            resolve_clone_token(cfg.github.as_ref(), &GitHubSelection::Auto, &cli_only)
                .unwrap()
                .as_deref(),
            Some("github_pat_host_gh")
        );
        crate::github_assignment::assign(
            &cfg,
            &inst,
            crate::github_repo::RepoSlug::new("owner/chosen").unwrap(),
        )
        .unwrap();
        let bound = select(&cfg, &inst).unwrap();
        assert_eq!(
            resolve_clone_token(cfg.github.as_ref(), &bound, &sources)
                .unwrap()
                .as_deref(),
            Some("github_pat_selected")
        );
        cfg.github = Some(pat_auth_with(&[("owner/repo", "github_pat_default")]));
        assert!(select(&cfg, &inst).is_err());
        assert!(resolve_clone_token(cfg.github.as_ref(), &bound, &sources).is_err());
        cfg.github = Some(pat_auth_with(&[("owner/chosen", "cmd:exit 42")]));
        assert!(resolve_clone_token(cfg.github.as_ref(), &bound, &sources).is_err());
    }

    fn forwarding_session(entries: &[(&str, &str)]) -> SshSession {
        let mut env = EnvForward::default();
        for (name, value) in entries {
            env.set(*name, *value).unwrap();
        }
        SshSession {
            target: SshTarget::tcp(
                Hostname::new("127.0.0.1").unwrap(),
                NonZeroU16::new(22).unwrap(),
                SshUser::new("ubuntu").unwrap(),
                "/unused-test-key".into(),
                SshHostToolsConfig::default(),
            ),
            env,
        }
    }

    // Execute the actual guest wrapper with precisely the transport environment
    // built for SSH. This needs neither a VM nor a host-wide environment change.
    fn forwarding_guest(ssh: &Command) -> Command {
        let mut guest = Command::new("/bin/sh");
        // sshd sets SHELL to the provisioned guest account’s login shell.
        guest.env_clear().env("SHELL", "/bin/bash");
        for (name, value) in ssh.get_envs() {
            guest.env(name, value.unwrap());
        }
        guest.arg("-c").arg(ssh.get_args().last().unwrap());
        guest
    }

    #[test]
    fn forwarding_isolates_host_and_round_trips_guest_values() {
        let entries = [
            ("PATH", "./project-bin"),
            ("LD_LIBRARY_PATH", "./project-libs"),
            ("SSH_AUTH_SOCK", "./project-socket"),
            ("SECRET", "sentinel-secret-'\"$()`\n雪"),
            ("EMPTY", ""),
            ("COOP_SSH_ENV_0", "guest-alias-collision"),
        ];
        let session = forwarding_session(&entries);
        let ssh = session.command(&[], "/usr/bin/env -0").unwrap();
        let host_env: Vec<_> = ssh.get_envs().collect();
        assert_eq!(host_env.len(), entries.len() + 2);
        assert!(
            host_env.iter().any(|(key, value)| {
                *key == "LANG" && *value == Some(std::ffi::OsStr::new("C"))
            })
        );
        assert!(
            host_env.iter().any(|(key, value)| {
                *key == "LC_ALL" && *value == Some(std::ffi::OsStr::new("C"))
            })
        );
        for (index, (_, value)) in entries.iter().enumerate() {
            let alias = format!("COOP_SSH_ENV_{index}");
            assert!(
                host_env
                    .iter()
                    .any(|(k, v)| *k == alias.as_str() && *v == Some(std::ffi::OsStr::new(value)))
            );
        }
        for name in ["PATH", "LD_LIBRARY_PATH", "SSH_AUTH_SOCK", "SECRET"] {
            assert!(!host_env.iter().any(|(k, _)| *k == name));
        }
        for arg in ssh.get_args() {
            assert!(!arg.to_string_lossy().contains(entries[3].1));
        }
        let output = forwarding_guest(&ssh).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes = String::from_utf8(output.stdout).unwrap();
        let actual: BTreeMap<_, _> = bytes
            .split('\0')
            .filter_map(|entry| entry.split_once('='))
            .collect();
        for (name, value) in entries {
            if name == "PATH" {
                assert_eq!(
                    actual
                        .get(name)
                        .and_then(|path| path.split(':').next_back()),
                    Some(value),
                );
            } else {
                assert_eq!(actual.get(name), Some(&value));
            }
        }
        assert!(!actual.contains_key("COOP_SSH_ENV_1"));
    }

    #[test]
    fn forwarding_preserves_login_shell_before_guest_shell_override() {
        let session = forwarding_session(&[("SHELL", "/guest/custom-shell")]);
        let ssh = session
            .command(&[], "[[ $SHELL == /guest/custom-shell ]] && printf bash-ok")
            .unwrap();
        let output = forwarding_guest(&ssh)
            .env("SHELL", "/bin/bash")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"bash-ok");
    }

    #[test]
    fn forwarding_preserves_stdin_and_exit_status() {
        use std::io::Write as _;
        use std::process::Stdio;
        let session = forwarding_session(&[("SECRET", "not-in-argv")]);
        let ssh = session.command(&[], "/bin/cat; exit 37").unwrap();
        let mut child = forwarding_guest(&ssh)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"stdin payload\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.stdout, b"stdin payload\n");
        assert_eq!(output.status.code(), Some(37));
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires tests/integration-proxy-forward.sh isolated OpenSSH fixture"]
    fn forwarding_over_openssh_preserves_session_behavior() {
        use std::io::Write as _;
        use std::process::Stdio;

        let fixture = PathBuf::from(std::env::var("COOP_FORWARD_TEST_DIR").unwrap());
        let entries = [
            ("PATH", "/guest-only:/usr/bin:/bin"),
            ("LD_LIBRARY_PATH", "/guest-library-only"),
            ("SECRET", "dummy-'\"$()`\n雪"),
            ("EMPTY", ""),
            ("COOP_SSH_ENV_0", "guest-alias-collision"),
        ];
        let mut session = forwarding_session(&entries);
        session.target = SshTarget::tcp(
            Hostname::new("192.0.2.2").unwrap(),
            NonZeroU16::new(2222).unwrap(),
            SshUser::new("root").unwrap(),
            fixture.join("client"),
            crate::config::SshHostToolsConfig::with_exact_paths(
                Some(&fixture.join("bin/ssh")),
                None,
                None,
            )
            .unwrap(),
        );
        let output = session
            .command(&[], "/usr/bin/env -0")
            .unwrap()
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        let text = String::from_utf8(output.stdout).unwrap();
        let actual: BTreeMap<_, _> = text
            .split('\0')
            .filter_map(|entry| entry.split_once('='))
            .collect();
        for (name, value) in entries {
            assert_eq!(actual.get(name), Some(&value));
        }
        assert!(!actual.contains_key("COOP_SSH_ENV_1"));
        assert!(!actual.contains_key("COOP_AMBIENT_SENTINEL"));

        // Force a PTY even when the CI runner has no local terminal. The bash
        // expression also checks preservation of the fixture account's shell.
        let output = session
            .command(
                &["-tt".into()],
                "test -t 0 && [[ 1 == 1 ]] && printf pty-ok",
            )
            .unwrap()
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        assert_eq!(output.stdout, b"pty-ok");

        let mut child = session
            .command(&[], "/bin/cat; exit 37")
            .unwrap()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"stdin preserved\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.stdout, b"stdin preserved\n");
        assert_eq!(output.status.code(), Some(37));

        let output = session
            .command(&[], "printf command-ran")
            .unwrap()
            .env_remove("COOP_SSH_ENV_0")
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("missing forwarded environment"));

        session.env = EnvForward::default();
        session.env.set("OPTIND", "private-test-value").unwrap();
        let output = session
            .command(&[], "printf command-ran")
            .unwrap()
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert_eq!(
            output.stderr,
            b"coop: could not restore guest variable OPTIND\n"
        );
    }

    #[test]
    fn forwarding_missing_transport_fails_before_command() {
        let session = forwarding_session(&[("EMPTY", "")]);
        let ssh = session.command(&[], "printf command-ran").unwrap();
        let output = forwarding_guest(&ssh)
            .env_remove("COOP_SSH_ENV_0")
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("missing forwarded environment"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn forwarding_assignment_failure_redacts_values_and_stops_command() {
        // The guest's dash shell treats OPTIND as numeric. This is a rejected
        // assignment, not malformed transport; no value may reach diagnostics.
        let session = forwarding_session(&[("OPTIND", "private-test-value")]);
        let ssh = session.command(&[], "printf command-ran").unwrap();
        let output = forwarding_guest(&ssh).output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert_eq!(
            output.stderr,
            b"coop: could not restore guest variable OPTIND\n"
        );
    }

    #[test]
    fn forwarding_rejects_invalid_names_and_nul_without_values_in_errors() {
        let mut env = EnvForward::default();
        let invalid_name = env.set("BAD-NAME", "secret-value").unwrap_err().to_string();
        assert!(!invalid_name.contains("secret"));

        let session = forwarding_session(&[("VALID", "secret\0value")]);
        let invalid_value = session.command(&[], "true").unwrap_err().to_string();
        assert!(!invalid_value.contains("secret"));
    }

    // ── EnvForward Debug redaction ──────────────────────────

    #[test]
    fn env_forward_debug_redacts_all_values() {
        let mut env = EnvForward::default();
        env.set("ANTHROPIC_API_KEY", "sk-ant-secret-value").unwrap();
        env.set("GITHUB_TOKEN", "ghp_secret_value").unwrap();
        env.set("MYORG_INTERNAL", "internal-secret-blob").unwrap();
        let debug = format!("{env:?}");
        for secret in [
            "sk-ant-secret-value",
            "ghp_secret_value",
            "internal-secret-blob",
        ] {
            assert!(
                !debug.contains(secret),
                "EnvForward Debug leaked value '{secret}': {debug}"
            );
        }
        // Keys are not secret — keep them in Debug output.
        for key in ["ANTHROPIC_API_KEY", "GITHUB_TOKEN", "MYORG_INTERNAL"] {
            assert!(
                debug.contains(key),
                "EnvForward Debug dropped key '{key}': {debug}"
            );
        }
    }

    #[test]
    fn env_forward_debug_empty() {
        let env = EnvForward::default();
        let debug = format!("{env:?}");
        assert!(debug.contains("EnvForward"));
    }

    #[test]
    fn proxy_mode_suppresses_anthropic_key_forwarding() {
        // The crown-jewel invariant (issue #411): in proxy mode the raw
        // Anthropic key must never be forwarded into the guest, regardless of
        // config or the process environment.
        let mut cfg = CoopConfig::default();
        cfg.claude.api_key = Some(crate::config::Secret::new("sk-ant-realkey".to_string()));
        cfg.github = None;

        let suppressed = prepare_env_forwarding(&cfg, None, true, false).unwrap();
        assert!(
            !suppressed.contains("ANTHROPIC_API_KEY"),
            "raw Anthropic key leaked into guest env in proxy mode"
        );

        let forwarded = prepare_env_forwarding(&cfg, None, false, false).unwrap();
        assert!(
            forwarded.contains("ANTHROPIC_API_KEY"),
            "non-proxy mode should still forward the configured key"
        );
    }

    #[test]
    fn absent_agents_never_resolve_builtin_credential_commands() {
        use crate::agents::{AgentId, AgentSet};

        let mut cfg = CoopConfig {
            github: None,
            ..CoopConfig::default()
        };
        cfg.claude.api_key = Some(crate::config::Secret::new("cmd:exit 23".to_string()));
        cfg.grok.api_key = Some(crate::config::Secret::new("cmd:exit 23".to_string()));
        let codex = AgentSet::new(vec![AgentId::Codex]).unwrap();
        let policy = CredentialForwardingPolicy::new(
            &cfg,
            false,
            false,
            crate::config::FirecrackerNetworkMode::Open,
        )
        .with_agents(&codex);
        let env = prepare_env_forwarding_for_network(
            &cfg,
            &crate::github_assignment::GitHubSelection::Off,
            policy,
        )
        .unwrap();
        assert!(!env.contains("ANTHROPIC_API_KEY"));
        assert!(!env.contains("XAI_API_KEY"));

        cfg.codex.api_key = Some(crate::config::Secret::new("cmd:exit 23".to_string()));
        assert!(
            prepare_env_forwarding_for_network(
                &cfg,
                &crate::github_assignment::GitHubSelection::Off,
                policy,
            )
            .is_err(),
            "the installed agent's resolver must still run and fail"
        );
    }

    #[test]
    fn proxy_mode_suppresses_openai_key_forwarding() {
        // Same crown-jewel invariant for Codex/OpenAI (issue #411 slice 2): in
        // proxy mode the raw OpenAI key must never reach the guest.
        let mut cfg = CoopConfig::default();
        cfg.codex.api_key = Some(crate::config::Secret::new("sk-openai-realkey".to_string()));
        cfg.github = None;

        let suppressed = prepare_env_forwarding(&cfg, None, false, true).unwrap();
        assert!(
            !suppressed.contains("OPENAI_API_KEY"),
            "raw OpenAI key leaked into guest env in proxy mode"
        );

        let forwarded = prepare_env_forwarding(&cfg, None, false, false).unwrap();
        assert!(
            forwarded.contains("OPENAI_API_KEY"),
            "non-proxy mode should still forward the configured key"
        );
    }

    #[test]
    fn chatgpt_account_auth_suppresses_openai_key_forwarding() {
        let mut cfg = CoopConfig::default();
        cfg.codex.auth = CodexAuthMode::ChatGpt;
        cfg.codex.api_key = Some(crate::config::Secret::new("sk-openai-realkey".to_string()));
        cfg.github = None;

        let env = prepare_env_forwarding(&cfg, None, false, false).unwrap();
        assert!(
            !env.contains("OPENAI_API_KEY"),
            "ChatGPT account auth must not forward an OpenAI API key"
        );
    }

    #[test]
    fn grok_api_key_is_forwarded_as_xai_api_key() {
        let mut cfg = CoopConfig::default();
        cfg.grok.api_key = Some(crate::config::Secret::new("xai-realkey".to_string()));
        cfg.github = None;

        let env = prepare_env_forwarding(&cfg, None, false, false).unwrap();
        assert!(
            env.contains("XAI_API_KEY"),
            "configured grok.api_key must be forwarded as XAI_API_KEY"
        );
    }

    #[test]
    fn grok_forwards_process_xai_api_key_when_config_omits_it() {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let prior = std::env::var("XAI_API_KEY").ok();
        // SAFETY: this is the only test that mutates XAI_API_KEY, it holds
        // ENV_LOCK while doing so, and it restores the prior value before
        // returning. Tests that construct CoopConfig::default() may copy a
        // process-inherited XAI_API_KEY into grok.api_key; they then either
        // overwrite that field or do not assert on it.
        unsafe { std::env::set_var("XAI_API_KEY", "xai-from-host-env") };

        let mut cfg = CoopConfig::default();
        cfg.grok.api_key = None;
        cfg.github = None;

        let env = prepare_env_forwarding(&cfg, None, false, false).unwrap();

        unsafe {
            match &prior {
                Some(v) => std::env::set_var("XAI_API_KEY", v),
                None => std::env::remove_var("XAI_API_KEY"),
            }
        }

        assert_eq!(
            env.guest_values().get("XAI_API_KEY").map(String::as_str),
            Some("xai-from-host-env"),
            "process XAI_API_KEY must be forwarded when grok.api_key is unset"
        );
    }

    #[test]
    fn grok_stdio_mcp_env_host_names_are_forwarded() {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let prior = std::env::var("MY_HOST_TOKEN").ok();
        unsafe { std::env::set_var("MY_HOST_TOKEN", "token-from-host") };

        let mut env = std::collections::BTreeMap::new();
        env.insert(
            crate::guest_env_state::EnvVarName::new("API_KEY").unwrap(),
            crate::guest_env_state::EnvVarName::new("MY_HOST_TOKEN").unwrap(),
        );
        let mut cfg = CoopConfig::default();
        cfg.grok.api_key = None;
        cfg.github = None;
        cfg.grok.mcp_servers.insert(
            "playwright".into(),
            McpServerDef::Stdio {
                command: "npx".into(),
                args: vec![],
                env,
            },
        );

        let forwarded = prepare_env_forwarding(&cfg, None, false, false).unwrap();

        unsafe {
            match &prior {
                Some(v) => std::env::set_var("MY_HOST_TOKEN", v),
                None => std::env::remove_var("MY_HOST_TOKEN"),
            }
        }

        assert_eq!(
            forwarded
                .guest_values()
                .get("MY_HOST_TOKEN")
                .map(String::as_str),
            Some("token-from-host"),
            "Grok MCP env mappings must forward the referenced host variable"
        );
    }

    // ── ensure_codex_remote_auth_consistent ─────────────────

    fn auth_check_cfg(auth: CodexAuthMode, openai: bool, anthropic: bool) -> CoopConfig {
        let upstream = || crate::config::ProxyUpstream {
            credential: crate::config::Secret::new("sk-upstream".to_string()),
            auth: crate::config::ProxyAuthScheme::Bearer,
        };
        let mut cfg = CoopConfig::default();
        cfg.codex.auth = auth;
        cfg.proxy.openai = openai.then(upstream);
        cfg.proxy.anthropic = anthropic.then(upstream);
        cfg
    }

    #[test]
    fn codex_remote_auth_rejects_chatgpt_with_openai_upstream() {
        // The tempdir holds no `proxy.json`, so `effective_upstream` resolves
        // purely from the `[proxy]` config these fixtures build — the same
        // holds for the three tests below.
        let tmp = crate::test_support::private_tempdir().unwrap();
        let inst = temp_instance(tmp.path());
        let cfg = auth_check_cfg(CodexAuthMode::ChatGpt, true, false);
        let state = crate::model_state::ModelState::default();
        assert_eq!(state.mode, crate::model_state::ModelMode::Remote);

        let err = ensure_codex_remote_auth_consistent(&cfg, &inst, &state).unwrap_err();
        assert_eq!(err.to_string(), codex_chatgpt_proxy_conflict_message());
    }

    #[test]
    fn codex_remote_auth_rejects_chatgpt_with_per_vm_openai_override() {
        // The case this guard exists for, and the only one that reaches it in
        // production: `CoopConfig::validate` already rejects a config-level
        // `[proxy.openai]` alongside `auth = "chatgpt"`, so the pairing can
        // only survive a validated parse when it comes from a per-VM `coop
        // proxy --vm` override in `<inst.dir>/proxy.json`. Config `[proxy]` is
        // empty here, so only the on-disk override can trip the bail.
        let tmp = crate::test_support::private_tempdir().unwrap();
        let inst = temp_instance(tmp.path());
        crate::proxy_state::ProxyState {
            openai: Some(crate::config::ProxyUpstream {
                credential: crate::config::Secret::new("sk-per-vm".to_string()),
                auth: crate::config::ProxyAuthScheme::Bearer,
            }),
            ..Default::default()
        }
        .save(&inst)
        .unwrap();

        let cfg = auth_check_cfg(CodexAuthMode::ChatGpt, false, false);
        assert!(
            cfg.proxy.openai.is_none(),
            "the override must be the source"
        );

        let err = ensure_codex_remote_auth_consistent(
            &cfg,
            &inst,
            &crate::model_state::ModelState::default(),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), codex_chatgpt_proxy_conflict_message());
    }

    #[test]
    fn codex_remote_auth_allows_chatgpt_with_openai_upstream_in_local_mode() {
        // Local mode never starts the OpenAI proxy, so the pair is not a
        // conflict — this is the `model_state` term of the guard.
        let tmp = crate::test_support::private_tempdir().unwrap();
        let inst = temp_instance(tmp.path());
        let cfg = auth_check_cfg(CodexAuthMode::ChatGpt, true, false);
        let state = crate::model_state::ModelState {
            mode: crate::model_state::ModelMode::Local,
            ..Default::default()
        };

        assert!(
            ensure_codex_remote_auth_consistent(&cfg, &inst, &state).is_ok(),
            "local mode must not trip the proxy conflict",
        );
    }

    #[test]
    fn codex_remote_auth_allows_api_key_with_openai_upstream() {
        // The `uses_chatgpt_account` term: API-key auth is exactly what the
        // OpenAI proxy is for.
        let tmp = crate::test_support::private_tempdir().unwrap();
        let inst = temp_instance(tmp.path());
        let cfg = auth_check_cfg(CodexAuthMode::ApiKey, true, false);

        assert!(
            ensure_codex_remote_auth_consistent(
                &cfg,
                &inst,
                &crate::model_state::ModelState::default(),
            )
            .is_ok(),
            "api_key auth with an OpenAI upstream is the supported pairing",
        );
    }

    #[test]
    fn codex_remote_auth_allows_chatgpt_with_anthropic_only_upstream() {
        // The provider argument: a Claude-only proxy says nothing about Codex.
        let tmp = crate::test_support::private_tempdir().unwrap();
        let inst = temp_instance(tmp.path());
        let cfg = auth_check_cfg(CodexAuthMode::ChatGpt, false, true);

        assert!(
            ensure_codex_remote_auth_consistent(
                &cfg,
                &inst,
                &crate::model_state::ModelState::default(),
            )
            .is_ok(),
            "an Anthropic-only proxy must not trip the Codex guard",
        );
    }

    // ── guest_env merge precedence ──────────────────────────

    /// Build a `CoopConfig` whose env-resolving inputs are all empty
    /// except `guest_env`. Defaults read `ANTHROPIC_API_KEY` /
    /// `OPENAI_API_KEY` / `XAI_API_KEY` from the process environment, which would make
    /// these tests flaky; clearing them keeps the assertions about
    /// `guest_env` precise.
    fn cfg_with_guest_env(entries: &[(&str, &str)]) -> CoopConfig {
        let mut cfg = CoopConfig::default();
        cfg.claude.api_key = None;
        cfg.claude.env_forward = Vec::new();
        cfg.codex.api_key = None;
        cfg.codex.env_forward = Vec::new();
        cfg.grok.api_key = None;
        cfg.grok.env_forward = Vec::new();
        cfg.github = None;
        for (k, v) in entries {
            cfg.guest_env.insert(
                crate::guest_env_state::EnvVarName::new(k).unwrap(),
                (*v).to_string(),
            );
        }
        cfg
    }

    #[test]
    fn guest_env_entries_are_forwarded() {
        let cfg = cfg_with_guest_env(&[("RUST_LOG", "info"), ("MY_FLAG", "1")]);
        let env = prepare_env_forwarding(&cfg, None, false, false).unwrap();
        assert_eq!(
            env.guest_values().get("RUST_LOG").map(String::as_str),
            Some("info")
        );
        assert_eq!(
            env.guest_values().get("MY_FLAG").map(String::as_str),
            Some("1")
        );
    }

    #[test]
    fn guest_env_overrides_configured_api_key() {
        // Configured claude.api_key gets inserted first; guest_env with
        // the same name should win on conflict.
        let mut cfg = cfg_with_guest_env(&[("ANTHROPIC_API_KEY", "guest-env-wins")]);
        cfg.claude.api_key = Some(crate::config::Secret::new("from-claude-config".to_string()));

        let env = prepare_env_forwarding(&cfg, None, false, false).unwrap();
        assert_eq!(
            env.guest_values()
                .get("ANTHROPIC_API_KEY")
                .map(String::as_str),
            Some("guest-env-wins"),
        );
    }

    #[test]
    fn guest_env_empty_value_is_preserved() {
        // Empty string is a legitimate value — distinguish "unset" from
        // "set to empty" so users can intentionally clear inherited vars.
        let cfg = cfg_with_guest_env(&[("EMPTY", "")]);
        let env = prepare_env_forwarding(&cfg, None, false, false).unwrap();
        assert_eq!(
            env.guest_values().get("EMPTY").map(String::as_str),
            Some("")
        );
    }

    #[test]
    fn proxy_mode_suppresses_anthropic_key_from_guest_env() {
        // The crown-jewel invariant must hold even when the raw key is listed
        // explicitly in `guest_env` — the suppression left the name absent, so
        // the collision warning never fires and it would otherwise forward
        // silently.
        let cfg = cfg_with_guest_env(&[("ANTHROPIC_API_KEY", "sk-ant-realkey")]);
        let suppressed = prepare_env_forwarding(&cfg, None, true, false).unwrap();
        assert!(
            !suppressed.contains("ANTHROPIC_API_KEY"),
            "guest_env re-injected the raw Anthropic key in proxy mode"
        );
        // Non-proxy mode still forwards the explicit guest_env value.
        let forwarded = prepare_env_forwarding(&cfg, None, false, false).unwrap();
        assert_eq!(
            forwarded
                .guest_values()
                .get("ANTHROPIC_API_KEY")
                .map(String::as_str),
            Some("sk-ant-realkey")
        );
    }

    #[test]
    fn proxy_mode_suppresses_openai_key_from_guest_env() {
        let cfg = cfg_with_guest_env(&[("OPENAI_API_KEY", "sk-openai-realkey")]);
        let suppressed = prepare_env_forwarding(&cfg, None, false, true).unwrap();
        assert!(
            !suppressed.contains("OPENAI_API_KEY"),
            "guest_env re-injected the raw OpenAI key in proxy mode"
        );
        let forwarded = prepare_env_forwarding(&cfg, None, false, false).unwrap();
        assert_eq!(
            forwarded
                .guest_values()
                .get("OPENAI_API_KEY")
                .map(String::as_str),
            Some("sk-openai-realkey")
        );
    }

    #[test]
    fn proxy_mode_suppresses_codex_access_token_from_guest_env() {
        let cfg = cfg_with_guest_env(&[("CODEX_ACCESS_TOKEN", "at-private")]);
        let suppressed = prepare_env_forwarding(&cfg, None, false, true).unwrap();
        assert!(!suppressed.contains("CODEX_ACCESS_TOKEN"));
        let direct = prepare_env_forwarding(&cfg, None, false, false).unwrap();
        assert_eq!(
            direct
                .guest_values()
                .get("CODEX_ACCESS_TOKEN")
                .map(String::as_str),
            Some("at-private")
        );
    }

    #[test]
    fn chatgpt_account_auth_suppresses_openai_key_from_guest_env() {
        let mut cfg = cfg_with_guest_env(&[("OPENAI_API_KEY", "sk-openai-realkey")]);
        cfg.codex.auth = CodexAuthMode::ChatGpt;

        let env = prepare_env_forwarding(&cfg, None, false, false).unwrap();
        assert!(
            !env.contains("OPENAI_API_KEY"),
            "guest_env must not re-inject an OpenAI API key in ChatGPT account mode"
        );
    }

    #[test]
    fn proxy_mode_suppresses_anthropic_key_from_env_forward() {
        // The third raw-key entry path: an explicit env_forward entry resolved
        // from the host process env. Serialize the env mutation and restore the
        // prior value so parallel tests are unaffected.
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let prior = std::env::var("ANTHROPIC_API_KEY").ok();
        // SAFETY: this is the only test that mutates ANTHROPIC_API_KEY, it holds
        // ENV_LOCK while doing so, and it restores the prior value before
        // returning. No coop test asserts on a process-inherited
        // ANTHROPIC_API_KEY, so a transient read by another thread is benign.
        unsafe { std::env::set_var("ANTHROPIC_API_KEY", "sk-ant-from-host-env") };

        let mut cfg = CoopConfig::default();
        cfg.claude.api_key = None;
        cfg.codex.api_key = None;
        cfg.github = None;
        cfg.claude.env_forward =
            vec![crate::guest_env_state::EnvVarName::new("ANTHROPIC_API_KEY").unwrap()];

        let suppressed = prepare_env_forwarding(&cfg, None, true, false).unwrap();
        let forwarded = prepare_env_forwarding(&cfg, None, false, false).unwrap();

        // SAFETY: same lock still held; restore the environment to its prior state.
        unsafe {
            match &prior {
                Some(v) => std::env::set_var("ANTHROPIC_API_KEY", v),
                None => std::env::remove_var("ANTHROPIC_API_KEY"),
            }
        }

        assert!(
            !suppressed.contains("ANTHROPIC_API_KEY"),
            "env_forward re-injected the raw Anthropic key in proxy mode"
        );
        assert_eq!(
            forwarded
                .guest_values()
                .get("ANTHROPIC_API_KEY")
                .map(String::as_str),
            Some("sk-ant-from-host-env"),
            "non-proxy mode should still forward an env_forward entry"
        );
    }
}
