use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use serde::{Deserialize, Serialize};

use crate::backend::{RunningInstance, SshTarget};
use crate::config::{Instance, Mount};
use crate::paths::GuestPath;
use crate::process_output::{CapturePolicy, CompletionPolicy, run_bounded};
use crate::remote_command::RemoteCommand;

const GUEST_WORKSPACE: &str = "/workspace";

/// Default exclusions for transfers — reproducible build/cache directories
/// only. Project metadata uses a direction-specific policy below.
const DEFAULT_EXCLUDES: &[&str] = &[
    "node_modules/",
    "target/",
    "__pycache__/",
    ".venv/",
    ".coop/",
];

/// VCS administration names excluded on every pull.
///
/// macOS filesystems are commonly case-insensitive, so allowing a guest `.GIT`
/// entry through a case-sensitive filter can still overwrite the host's
/// `.git`. The bracket globs built below match at every directory depth.
/// They reduce accidental transfer but are not a security boundary.
const PULL_VCS_NAMES: &[&str] = &[".git", ".hg", ".svn"];
// Known project-local tool directories, not an exhaustive list of active
// configuration paths. Pull exclusions are defense-in-depth, not a boundary.
const PULL_CONFIG_DIR_NAMES: &[&str] = &[
    ".claude",
    ".codex",
    ".cursor",
    ".vscode",
    ".agents",
    ".gemini",
    ".opencode",
    ".continue",
    ".idea",
    ".zed",
    ".devcontainer",
];

fn ascii_case_glob(name: &str) -> String {
    let mut pattern = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphabetic() {
            pattern.push('[');
            pattern.push(char::from(byte.to_ascii_lowercase()));
            pattern.push(char::from(byte.to_ascii_uppercase()));
            pattern.push(']');
        } else {
            pattern.push(char::from(byte));
        }
    }
    pattern
}

fn pull_excludes() -> Vec<String> {
    PULL_VCS_NAMES
        .iter()
        .map(|name| ascii_case_glob(name))
        .chain(
            PULL_CONFIG_DIR_NAMES
                .iter()
                .map(|name| ascii_case_glob(name)),
        )
        .collect()
}

const PULL_UNTRUSTED_WARNING: &str = "Pull copies files controlled by the untrusted guest. \
Treat the result as potentially malicious: review it before executing files or interpreting \
it with Git, editors, build tools, shells, or other host applications. Pull exclusions \
are best effort, not a security boundary.";

/// Persisted workspace metadata written during `start`.
#[derive(Debug, Serialize, Deserialize)]
pub struct WorkspaceState {
    /// Path inside the guest VM. Always absolute — enforced on
    /// deserialize so a hand-edited or pre-migration `workspace.json`
    /// with a relative path is rejected at load time rather than
    /// flowing into the remote shell commands that interpolate it.
    #[serde(deserialize_with = "deserialize_absolute_guest_path")]
    pub guest_path: GuestPath,
    /// How the workspace was created. Variant-specific fields (host
    /// path, original repo URL) live inside the source so invalid
    /// combinations can't be expressed.
    pub source: WorkspaceSource,
}

/// How the workspace contents arrived in the guest.
///
/// `Workspace` and `Mount` always have a host directory (pushed/synced
/// or live-mounted). `GitRepo` clones happen entirely inside the guest
/// — there is no host-side copy, only the original URL used to
/// re-derive the `owner/repo` slug for follow-up commands.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkspaceSource {
    Workspace { host_path: PathBuf },
    GitRepo { url: crate::github_repo::GitRepoUrl },
    Mount { host_path: PathBuf },
}

impl WorkspaceSource {
    /// Return the host path associated with this source, if any.
    ///
    /// `GitRepo` has no host path: the clone exists only inside the
    /// guest.
    pub fn host_path(&self) -> Option<&Path> {
        match self {
            Self::Workspace { host_path } | Self::Mount { host_path } => Some(host_path),
            Self::GitRepo { .. } => None,
        }
    }
}

/// Deserialize a `guest_path`, routing through [`GuestPath::absolute`].
///
/// `GuestPath` deserializes transparently (any string), which would let a
/// relative or empty `guest_path` in a hand-edited `workspace.json` bypass
/// the absolute-path invariant the rest of the code relies on. Enforcing it
/// here keeps the invariant true for every loaded `WorkspaceState`.
fn deserialize_absolute_guest_path<'de, D>(deserializer: D) -> Result<GuestPath, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let raw = String::deserialize(deserializer)?;
    GuestPath::absolute(raw).map_err(D::Error::custom)
}

impl WorkspaceState {
    pub fn save(&self, inst: &Instance) -> Result<()> {
        let path = inst.workspace_state_path();
        let json =
            serde_json::to_string_pretty(self).context("Failed to serialize workspace state")?;
        crate::fs_util::atomic_write_json(&path, &json)
            .context("Failed to write workspace.json")?;
        tracing::debug!("Wrote workspace state to {}", path.display());
        Ok(())
    }

    pub fn try_load(inst: &Instance) -> Result<Option<Self>> {
        let path = inst.workspace_state_path();
        let content = match crate::fs_util::read_optional_private(&path) {
            Ok(Some(content)) => content,
            Ok(None) => return Ok(None),
            Err(e) => {
                return Err(e.context(format!("Failed to read {}", path.display())));
            }
        };
        serde_json::from_str(&content)
            .with_context(|| {
                format!(
                    "Failed to parse {}.\n\
                     If this file was written by a pre-#147 coop the on-disk \
                     shape changed; delete it and run `coop up` again to \
                     regenerate, or `coop destroy <name>` if the instance is \
                     no longer needed.",
                    path.display()
                )
            })
            .map(Some)
    }
}

/// Load `workspace.json`, logging a `WARN` on parse errors.
///
/// Returns `None` when no state file exists (the instance simply hasn't
/// been started, or was started by a coop too old to write one) and also
/// when the file exists but cannot be deserialized — typically a pre-#147
/// shape that the current loader rejects. The parse-error case logs a
/// warning that includes the loader's migration hint and the supplied
/// `consequence` so the user can see which feature degraded (pat-mode
/// token forwarding, workspace-affinity matching, etc.) rather than the
/// failure being silently swallowed.
pub fn try_load_or_warn(inst: &Instance, consequence: &str) -> Option<WorkspaceState> {
    match WorkspaceState::try_load(inst) {
        Ok(state) => state,
        Err(e) => {
            tracing::warn!(
                "Could not read workspace state for '{}'; {consequence}. {e:#}",
                inst.name,
            );
            None
        }
    }
}

/// Copy a local workspace to the guest without deleting existing guest files.
pub fn copy_workspace(target: &SshTarget, source_dir: &Path, filters: PushFilters) -> Result<()> {
    rsync_to_guest(
        target,
        source_dir,
        &default_workspace_path(),
        filters,
        SyncMode::Copy,
    )
}

/// The coop convention for where a workspace lands inside the guest.
///
/// Use this in preference to constructing `GuestPath::absolute("/workspace")`
/// at call sites: it's the single source of truth for the default mount
/// target and never fails (the underlying constant is a static absolute path).
#[expect(
    clippy::expect_used,
    reason = "GUEST_WORKSPACE is a const literal starting with '/'; invariant holds at compile time"
)]
pub(crate) fn default_workspace_path() -> GuestPath {
    GuestPath::absolute(GUEST_WORKSPACE).expect("GUEST_WORKSPACE constant is absolute")
}

/// A start-time mount set that has passed collection-level validation: no
/// two mounts target the same guest path, and no extra mount collides with a
/// copied or cloned project's `/workspace`.
#[derive(Debug)]
pub(crate) struct ValidatedMounts(Vec<Mount>);

impl ValidatedMounts {
    /// Extra mounts for a project copied into `/workspace`.
    pub(crate) fn copied_project(extra_mounts: Vec<Mount>) -> Result<Self> {
        Self::with_reserved_workspace(
            extra_mounts,
            "`coop up --copy` already uses /workspace for the project. \
             Give --extra-mount an explicit non-/workspace guest path, or use \
             `coop up --mount` to mount the project itself.",
        )
    }

    /// Extra mounts for a repository cloned into `/workspace`.
    pub(crate) fn git_repo_clone(extra_mounts: Vec<Mount>) -> Result<Self> {
        Self::with_reserved_workspace(
            extra_mounts,
            "`coop up --git-repo` clones into /workspace. \
             Give --extra-mount an explicit non-/workspace guest path.",
        )
    }

    /// Include the project mount at `/workspace` before validating extras.
    pub(crate) fn mounted_project(
        project_dir: &Path,
        mut extra_mounts: Vec<Mount>,
    ) -> Result<Self> {
        extra_mounts.insert(
            0,
            Mount {
                host_path: project_dir.to_path_buf(),
                guest_path: default_workspace_path(),
            },
        );
        Self::unique(extra_mounts)
    }

    fn with_reserved_workspace(extra_mounts: Vec<Mount>, message: &str) -> Result<Self> {
        let workspace_path = default_workspace_path();
        if extra_mounts
            .iter()
            .any(|mount| mount.guest_path == workspace_path)
        {
            bail!("{message}");
        }
        Self::unique(extra_mounts)
    }

    fn unique(mounts: Vec<Mount>) -> Result<Self> {
        crate::config::validate_unique_guest_paths(&mounts)?;
        Ok(Self(mounts))
    }

    /// The validated mount set, ready to hand to [`crate::commands::StartOpts`].
    pub(crate) fn into_vec(self) -> Vec<Mount> {
        self.0
    }
}

fn load_or_default(inst: &Instance, dir: Option<&str>, cmd: &str) -> Result<WorkspaceState> {
    if let Some(state) = WorkspaceState::try_load(inst)? {
        return Ok(state);
    }
    if let Some(d) = dir {
        return Ok(WorkspaceState {
            guest_path: default_workspace_path(),
            source: WorkspaceSource::Workspace {
                host_path: PathBuf::from(d),
            },
        });
    }
    bail!(
        "No workspace.json found and no --dir given.\n\
         Either create/reconnect with `coop up <PATH>` or provide a path: \
         coop {cmd} --dir ./my-project"
    )
}

/// Push a local directory to the guest via rsync.
///
/// Takes a `RunningInstance` so the caller's recent live-state observation is
/// visible in the signature. The guest can still stop before SSH connects.
pub fn push(
    running: &RunningInstance,
    dir: Option<&str>,
    force: bool,
    filters: PushFilters,
) -> Result<()> {
    let inst = running.instance();
    let target = running.target();
    let state = load_or_default(inst, dir, "push")?;
    let source_dir = resolve_host_dir(dir, &state, "push")?;

    if !source_dir.is_dir() {
        bail!("Source directory {} does not exist", source_dir.display());
    }

    if !force {
        check_guest_dirty(target, &state.guest_path)?;
    }

    tracing::info!(
        "Pushing {} -> guest:{}",
        source_dir.display(),
        state.guest_path
    );

    rsync_push(target, &source_dir, &state.guest_path, filters)?;

    tracing::info!("Push complete");
    Ok(())
}

/// Pull the guest workspace to a local directory via rsync.
///
/// Takes a `RunningInstance` so the caller's recent live-state observation is
/// visible in the signature. The guest can still stop before SSH connects.
pub fn pull(running: &RunningInstance, dir: Option<&str>, force: bool) -> Result<()> {
    let inst = running.instance();
    let target = running.target();
    let state = load_or_default(inst, dir, "pull")?;
    let dest_dir = resolve_host_dir(dir, &state, "pull")?;
    let operation = PullOperation::new(pull_staging_path(inst)?)?;

    if !force && pull_destination_is_nonempty(&dest_dir)? {
        bail!(
            "Refusing to pull into non-empty destination '{}'.\n\
             coop does not inspect the destination with Git because its files and repository \
             metadata may be untrusted. Review the destination, then rerun with --force to \
             authorize overwriting matching files. --force does not make pulled content trusted.",
            dest_dir.display()
        );
    }

    fs::create_dir_all(&dest_dir)
        .with_context(|| format!("Failed to create {}", dest_dir.display()))?;

    tracing::warn!("{PULL_UNTRUSTED_WARNING}");

    tracing::info!(
        "Pulling guest:{} -> {}",
        state.guest_path,
        dest_dir.display()
    );

    rsync_pull(target, &state.guest_path, &dest_dir, &operation)?;

    tracing::info!("Pull complete");
    Ok(())
}

/// Sync mount directories to the guest via rsync (Firecracker only).
///
/// Creates guest directories, transfers files, and saves workspace
/// state so `push`/`pull` work for ongoing sync.
pub fn sync_mounts(
    target: &SshTarget,
    inst: &Instance,
    mounts: &[crate::config::Mount],
    filters: PushFilters,
) -> Result<()> {
    sync_mount_contents(target, mounts, filters)?;
    record_mount_state(inst, mounts)
}

/// Sync mount directories to the guest without changing workspace metadata.
pub fn sync_mount_contents(
    target: &SshTarget,
    mounts: &[crate::config::Mount],
    filters: PushFilters,
) -> Result<()> {
    for m in mounts {
        let guest = &m.guest_path;
        target.exec(
            RemoteCommand::new()
                .literal("sudo mkdir -p ")
                .arg(guest)
                .literal(" && sudo chown -- ")
                .arg(format!("{}:", target.user()))
                .literal(" ")
                .arg(guest),
        )?;

        tracing::info!("Syncing {} -> guest:{guest}", m.host_path.display(),);

        rsync_push(target, &m.host_path, guest, filters)?;
    }
    Ok(())
}

/// Persist mount metadata to `workspace.json`.
///
/// Records the first mount's host path as the canonical workspace so
/// that `push`/`pull` and an unverified Git-origin suggestion
/// work on follow-up commands. Used by `sync_mounts` after a Firecracker
/// rsync, and directly on Lima where mounts are live (no sync step).
pub fn record_mount_state(inst: &Instance, mounts: &[crate::config::Mount]) -> Result<()> {
    if let Some(m) = mounts.first() {
        let state = WorkspaceState {
            guest_path: m.guest_path.clone(),
            source: WorkspaceSource::Mount {
                host_path: m.host_path.clone(),
            },
        };
        state.save(inst)?;
    }
    Ok(())
}

/// Editor that can attach to the guest over SSH remote development.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum EditorKind {
    /// VS Code, via the Remote-SSH extension
    Code,
    /// Zed, via `ssh://` remoting
    Zed,
}

/// Generate SSH config and launch an editor connected over SSH.
///
/// Takes a `RunningInstance` so the caller's recent live-state observation is
/// visible in the signature — the editor needs an SSH target.
pub fn open_editor(
    running: &RunningInstance,
    project: Option<&str>,
    editor: Option<EditorKind>,
) -> Result<()> {
    let inst = running.instance();
    let remote_path = match project {
        Some(p) => GuestPath::absolute(p)
            .with_context(|| format!("--project must be an absolute guest path: {p:?}"))?,
        None => default_workspace_path(),
    };

    write_ssh_config(running)?;
    tracing::warn!(
        "Connecting a host editor to the VM may allow a compromised guest to execute commands \
on your host. Only connect to guests you trust."
    );
    launch_editor(inst, &remote_path, editor)?;
    Ok(())
}

/// Install (or refresh) the `coop-<name>` SSH alias and print it.
///
/// Writes the `Host coop-<name>` block to `~/.ssh/config` idempotently,
/// then prints the block plus `ssh`/`scp`/`rsync` usage hints to stderr.
/// Shared by `coop editor` (which also launches an editor) and the
/// standalone `coop ssh-config` command.
///
/// Takes a `RunningInstance` so the SSH target is proven live by the
/// type — a stale alias is worse than none.
pub fn write_ssh_config(running: &RunningInstance) -> Result<()> {
    let inst = running.instance();
    let target = running.target();

    update_ssh_config(target, inst, MissingAlias::Install)?;

    let host = ssh_config_host(inst);
    let block = ssh_config_block(target, inst)?;
    writeln!(
        std::io::stderr(),
        "\nSSH alias '{host}' is ready:\n\n{block}\n\n\
         Use it with ssh/scp/rsync, e.g.:\n\
         \x20   ssh {host}\n\
         \x20   scp ./file {host}:/workspace/\n\
         \x20   rsync -az ./dir/ {host}:/workspace/dir/\n\n\
         These connections skip host-key verification \
         (the VM's keys are ephemeral)."
    )
    .context("Failed to write SSH config info")?;

    Ok(())
}

/// Refresh an already-installed `coop-<name>` alias after a restart.
///
/// Only rewrites the block if one already exists for this instance, so a
/// restart never installs SSH config for a user who never ran
/// `coop ssh-config`. Keeps a Lima alias current across stop/start, where
/// the forwarded port changes (Firecracker ports are stable, so this is a
/// no-op rewrite there).
pub fn refresh_ssh_config_if_present(target: &SshTarget, inst: &Instance) -> Result<()> {
    update_ssh_config(target, inst, MissingAlias::Ignore)
}

/// Whether `~/.ssh/config` content already holds a coop block for `host`.
fn marker_block_present(content: &str, host: &str) -> bool {
    let marker = format!("{MARKER_PREFIX}{host}");
    content.lines().any(|line| line.trim() == marker)
}

/// Remove SSH config blocks for all instances from ~/.ssh/config.
pub fn remove_all_ssh_config() -> Result<()> {
    remove_all_ssh_config_at(&ssh_config_path()?)
}

fn remove_all_ssh_config_at(path: &Path) -> Result<()> {
    edit_ssh_config(path, |existing| Ok(remove_ssh_blocks(existing, None)))
}

/// Remove SSH config block for a specific instance.
pub fn remove_ssh_config(inst: &Instance) -> Result<()> {
    remove_ssh_config_at(&ssh_config_path()?, inst)
}

fn remove_ssh_config_at(path: &Path, inst: &Instance) -> Result<()> {
    let host = ssh_config_host(inst);
    edit_ssh_config(path, |existing| {
        Ok(remove_ssh_blocks(existing, Some(&host)))
    })
}

// ── Transport: rsync ──────────────────────────────────────────

/// Selection for host-to-guest rsync transfers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PushFilters {
    Default,
    ExcludeLocalConfig,
}

impl PushFilters {
    pub(crate) fn from_flag(exclude_local_config: bool) -> Self {
        if exclude_local_config {
            Self::ExcludeLocalConfig
        } else {
            Self::Default
        }
    }
}

#[derive(Clone, Copy)]
enum TransferFilters {
    Push(PushFilters),
    Pull,
}

fn rsync_base_args(target: &SshTarget, filters: TransferFilters) -> Result<Vec<String>> {
    let mut args = vec!["-az".to_string(), "-e".to_string(), target.rsync_ssh_cmd()?];
    // Put transfer-specific rules before the per-directory `.gitignore` merge.
    // Rsync uses first-match-wins; a push that includes Git must protect it
    // from a repository's own `.gitignore` rules.
    match filters {
        TransferFilters::Push(PushFilters::Default) => {
            // `/.git/***` matches the directory itself and everything inside.
            args.push("--filter=+ /.git/***".to_string());
        }
        TransferFilters::Push(PushFilters::ExcludeLocalConfig) | TransferFilters::Pull => {
            args.extend(
                pull_excludes()
                    .into_iter()
                    .map(|exclude| format!("--exclude={exclude}")),
            );
        }
    }
    args.push("--filter=:- .gitignore".to_string());
    for exc in DEFAULT_EXCLUDES {
        args.push(format!("--exclude={exc}"));
    }
    Ok(args)
}

fn rsync_local_operand(path: &Path) -> Result<OsString> {
    // A colon before the first slash selects a remote rsync endpoint.
    let absolute = std::path::absolute(path)
        .with_context(|| format!("Failed to resolve local rsync path {}", path.display()))?;
    let mut operand = absolute.into_os_string();
    operand.push("/");
    Ok(operand)
}

pub(crate) fn rsync_push(
    target: &SshTarget,
    source: &Path,
    guest_path: &GuestPath,
    filters: PushFilters,
) -> Result<()> {
    rsync_to_guest(target, source, guest_path, filters, SyncMode::Mirror)
}

#[derive(Clone, Copy)]
enum SyncMode {
    Copy,
    Mirror,
}

fn require_guest_rsync(target: &SshTarget) -> Result<()> {
    target.exec(RemoteCommand::new().literal(
        "command -v rsync >/dev/null || { printf '%s\\n' \
         'Workspace transfers require rsync on the guest. Install rsync and retry.' >&2; exit 127; }",
    )).context("Cannot transfer workspace: guest rsync check failed")
}

fn rsync_to_guest(
    target: &SshTarget,
    source: &Path,
    guest_path: &GuestPath,
    filters: PushFilters,
    mode: SyncMode,
) -> Result<()> {
    let mut command = target
        .rsync_command()
        .context("Workspace transfers require rsync on the host")?;
    require_guest_rsync(target)?;
    let mut args = rsync_base_args(target, TransferFilters::Push(filters))?;
    if matches!(mode, SyncMode::Mirror) {
        args.push("--delete".to_string());
    }
    let status = command
        .args(args)
        .arg("--")
        .arg(rsync_local_operand(source)?)
        .arg(format!("{}:{guest_path}/", target.addr()))
        .status()
        .context("Failed to run rsync")?;

    if !status.success() {
        bail!("rsync push failed");
    }
    Ok(())
}

fn rsync_pull(
    target: &SshTarget,
    guest_path: &GuestPath,
    dest: &Path,
    operation: &PullOperation,
) -> Result<()> {
    require_guest_rsync(target)?;
    let args = rsync_pull_args(target)?;
    // A compromised guest controls the remote rsync sender. Stage its file
    // list away from the destination, then apply the pull exclusions again
    // with the trusted host rsync during installation.
    let mut staging = operation.staging()?;

    let result = (|| {
        let inventory = enumerate_pull_paths(target, guest_path, staging.path()?, operation);
        crate::signal::check_shutdown()?;
        let offered = match inventory {
            Ok(paths) => Some(paths),
            Err(error) => {
                tracing::warn!("Skipped-path report unavailable: {error:#}");
                None
            }
        };
        let mut command = locked_rsync_command(target, &args, operation)?;
        if offered.is_some() {
            command.arg(RSYNC_LIST_FORMAT).stdout(Stdio::piped());
        }
        command
            .arg("--")
            .arg(format!("{}:{guest_path}/", target.addr()))
            .arg(rsync_local_operand(staging.path()?)?);
        let mut child = command.spawn().context("Failed to run rsync")?;
        let received = child.stdout.take().map(read_received_pull_paths);

        if !child.wait().context("Failed to wait for rsync")?.success() {
            bail!("rsync pull failed");
        }
        match (offered, received) {
            (Some(offered), Some(Ok(received))) => report_uncopied_pull_paths(&offered, &received),
            (_, Some(Err(error))) => tracing::warn!("Skipped-path report unavailable: {error:#}"),
            _ => {}
        }
        install_staged_pull(target, staging.path()?, dest, operation)
    })();
    staging.finish(result)
}

const RSYNC_LIST_FORMAT: &str = "--out-format=coop-pull-entry:%n";
const RSYNC_LIST_PREFIX: &[u8] = b"coop-pull-entry:";
const PULL_FILE_LIST_LIMIT: usize = 4 * 1024 * 1024;
const MAX_REPORTED_PULL_ROOTS: usize = 20;
const MAX_REPORTED_PULL_ENTRIES: usize = 10;
const MAX_REPORTED_PULL_PATH_BYTES: usize = 512;

fn enumerate_pull_paths(
    target: &SshTarget,
    guest_path: &GuestPath,
    staging: &Path,
    operation: &PullOperation,
) -> Result<Vec<u8>> {
    let args = vec![
        "-az".to_string(),
        "-e".to_string(),
        target.rsync_ssh_cmd()?,
        "--dry-run".to_string(),
        RSYNC_LIST_FORMAT.to_string(),
    ];
    let mut command = locked_rsync_command(target, &args, operation)?;
    command
        .arg("--")
        .arg(format!("{}:{guest_path}/", target.addr()))
        .arg(rsync_local_operand(staging)?);
    let output = run_bounded(
        &mut command,
        CapturePolicy {
            stdout_max: PULL_FILE_LIST_LIMIT,
            stderr_max: 64 * 1024,
            completion: CompletionPolicy::Deadline(Duration::from_secs(15)),
        },
    )
    .context("Could not enumerate guest files before pull")?;
    if !output.status.success() {
        bail!("Guest file enumeration failed ({})", output.status);
    }
    Ok(output.stdout)
}

fn read_received_pull_paths(mut stdout: impl std::io::Read) -> Result<Vec<u8>> {
    let mut paths = Vec::new();
    (&mut stdout)
        .take(PULL_FILE_LIST_LIMIT as u64 + 1)
        .read_to_end(&mut paths)
        .context("Could not read received file list")?;
    if paths.len() > PULL_FILE_LIST_LIMIT {
        // Keep draining stdout so the transfer can finish after reporting hits its limit.
        std::io::copy(&mut stdout, &mut std::io::sink()).context("Could not drain rsync output")?;
        bail!("Received file list exceeded the {PULL_FILE_LIST_LIMIT}-byte limit");
    }
    Ok(paths)
}

fn escape_untrusted_pull_path(path: &[u8]) -> String {
    let mut escaped = String::new();
    for byte in path {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'.' | b'_' | b'-' => {
                escaped.push(char::from(*byte));
            }
            _ => {
                let _ = write!(escaped, "\\x{byte:02X}");
            }
        }
    }
    escaped
}

fn escaped_pull_path(path: &Path) -> String {
    escape_untrusted_pull_path(path.as_os_str().as_bytes())
}

fn rsync_list_paths(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output
        .split(|&byte| byte == b'\n')
        .filter_map(|line| line.strip_prefix(RSYNC_LIST_PREFIX))
        .map(|name| name.strip_prefix(b"./").unwrap_or(name))
        .map(|name| name.strip_suffix(b"/").unwrap_or(name))
        .filter(|name| !name.is_empty() && *name != b".")
}

fn display_skipped_pull_path(path: &[u8]) -> String {
    let mut escaped =
        escape_untrusted_pull_path(&path[..path.len().min(MAX_REPORTED_PULL_PATH_BYTES)]);
    if path.len() > MAX_REPORTED_PULL_PATH_BYTES {
        escaped.push_str("...");
    }
    escaped
}

#[derive(Default)]
struct SkippedPullRoot<'a> {
    entries: Vec<&'a [u8]>,
    entry_count: usize,
}

fn report_uncopied_pull_paths(offered: &[u8], received: &[u8]) {
    let received_paths: HashSet<_> = rsync_list_paths(received).collect();
    let mut skipped = BTreeMap::<_, SkippedPullRoot<'_>>::new();
    let mut more_roots = false;
    let mut skipped_count = 0;
    for path in rsync_list_paths(offered) {
        if received_paths.contains(path) {
            continue;
        }
        skipped_count += 1;
        // Group each skipped entry under the first ancestor rsync omitted.
        let root = path
            .iter()
            .enumerate()
            .filter(|&(_, &byte)| byte == b'/')
            .map(|(index, _)| &path[..index])
            .find(|ancestor| !received_paths.contains(ancestor))
            .unwrap_or(path);
        if skipped.len() == MAX_REPORTED_PULL_ROOTS && !skipped.contains_key(root) {
            more_roots = true;
            continue;
        }
        let summary = skipped.entry(root).or_default();
        if path != root {
            summary.entry_count += 1;
            if summary.entries.len() < MAX_REPORTED_PULL_ENTRIES {
                summary.entries.push(path);
            }
        }
    }
    for (root, summary) in skipped {
        let mut message = format!("Pull skipped {}", display_skipped_pull_path(root));
        for path in &summary.entries {
            let _ = write!(message, "\n  {}", display_skipped_pull_path(path));
        }
        let shown = summary.entries.len();
        if shown < summary.entry_count {
            let _ = write!(
                message,
                "\n  Showing the first {shown} of {} skipped entries.",
                summary.entry_count
            );
        }
        tracing::warn!("{message}");
    }
    if more_roots {
        tracing::warn!(
            "Showing the first {MAX_REPORTED_PULL_ROOTS} groups. Pull skipped {skipped_count} paths in total."
        );
    }
}

fn rsync_pull_args(target: &SshTarget) -> Result<Vec<String>> {
    // Exclude common configuration names during receipt and again when
    // installing from staging. The dry-run comparison is diagnostic only.
    rsync_base_args(target, TransferFilters::Pull)
}

fn locked_rsync_command(
    target: &SshTarget,
    args: &[impl AsRef<OsStr>],
    operation: &PullOperation,
) -> Result<Command> {
    let mut command = target.rsync_command()?;
    command.args(args);
    operation.inherit_lock_in(&mut command);
    Ok(command)
}

fn install_staged_pull(
    target: &SshTarget,
    source: &Path,
    dest: &Path,
    operation: &PullOperation,
) -> Result<()> {
    if matches!(
        skip_embedded_git_repositories(source, dest)?,
        StagedPullContents::SkippedAll
    ) {
        return Ok(());
    }
    let args = install_staged_pull_args(source, dest)?;
    let mut command = locked_rsync_command(target, &args, operation)?;
    let status = command.status().context("Failed to install staged pull")?;

    if !status.success() {
        bail!("Failed to install staged pull");
    }
    Ok(())
}

enum StagedPullContents {
    Install,
    SkippedAll,
}

/// Skip Git directories that would be discovered without a `.git` entry.
/// Include the destination's existing entries because `--force` may combine
/// guest and host files into a repository that neither tree contains alone.
/// This shape check is best-effort, not a security boundary: Git formats,
/// filesystem aliases, and concurrent host changes can evade it. Pulled files
/// remain untrusted even when no repository shape is detected.
fn skip_embedded_git_repositories(source: &Path, dest: &Path) -> Result<StagedPullContents> {
    let mut pending = vec![(source.to_path_buf(), dest.to_path_buf())];
    while let Some((source_dir, dest_dir)) = pending.pop() {
        let source_entries = fs::read_dir(&source_dir)
            .with_context(|| {
                format!(
                    "Failed to inspect staged pull directory {}",
                    escaped_pull_path(&source_dir)
                )
            })?
            .collect::<std::io::Result<Vec<_>>>()?;
        let dest_entries = match fs::metadata(&dest_dir) {
            Ok(metadata) if metadata.is_dir() => fs::read_dir(&dest_dir)
                .with_context(|| {
                    format!(
                        "Failed to inspect pull destination {}",
                        escaped_pull_path(&dest_dir)
                    )
                })?
                .collect::<std::io::Result<Vec<_>>>()?,
            Ok(_) => Vec::new(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "Failed to inspect pull destination {}",
                        escaped_pull_path(&dest_dir)
                    )
                });
            }
        };

        let mut has_head = false;
        let mut has_refs = false;
        let mut has_objects = false;
        let mut has_commondir = false;
        for entry in source_entries.iter().chain(dest_entries.iter()) {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            has_head |= name.eq_ignore_ascii_case("HEAD");
            has_refs |= name.eq_ignore_ascii_case("refs");
            has_objects |= name.eq_ignore_ascii_case("objects");
            has_commondir |= name.eq_ignore_ascii_case("commondir");
        }
        if has_head && (has_refs || has_objects || has_commondir) {
            let relative = source_dir
                .strip_prefix(source)
                .context("Staged pull path escaped its source directory")?;
            if source_dir.as_path() == source {
                tracing::warn!(
                    "Skipped all pulled files because the workspace root resembles Git metadata"
                );
                return Ok(StagedPullContents::SkippedAll);
            }
            remove_staging_directory(&source_dir).with_context(|| {
                format!(
                    "Failed to skip embedded Git directory {}",
                    escaped_pull_path(&source_dir)
                )
            })?;
            tracing::warn!(path = %escaped_pull_path(relative), "Skipped embedded Git repository from pull");
            continue;
        }

        for entry in source_entries {
            let name = entry.file_name();
            if entry.file_type()?.is_dir() {
                pending.push((entry.path(), dest_dir.join(name)));
            }
        }
    }
    Ok(StagedPullContents::Install)
}

fn install_staged_pull_args(source: &Path, dest: &Path) -> Result<Vec<OsString>> {
    let mut args = vec![OsString::from("-a")];
    for exclude in pull_excludes() {
        args.push(format!("--exclude={exclude}").into());
    }
    args.push("--".into());
    args.push(rsync_local_operand(source)?);
    args.push(rsync_local_operand(dest)?);
    Ok(args)
}

// ── Helpers ───────────────────────────────────────────────────

fn pull_staging_path(inst: &Instance) -> Result<PathBuf> {
    let instances_dir = inst
        .dir
        .parent()
        .context("Instance directory has no parent for pull staging")?;
    let data_dir = instances_dir
        .parent()
        .context("Instances directory has no parent for pull staging")?;
    Ok(data_dir.join("pull-staging/work"))
}

/// Host-owned staging directory for data received from an untrusted guest.
///
/// The stable outer directory is private and never exposed to the transfer
/// tools. They receive into its `contents` child, whose mode the guest may
/// replace. A global lock serializes pulls sharing the coop data directory. If the process
/// dies before cleanup, the next pull removes the same bounded staging tree
/// before recreating it. Cleanup restores owner traversal permissions without
/// following symlinks. `Drop` is only a panic fallback; normal paths report a
/// cleanup failure to the caller.
struct PullOperation {
    staging_root: PathBuf,
    lock: crate::fs_util::FileLock,
}

impl PullOperation {
    fn new(staging_root: PathBuf) -> Result<Self> {
        let parent = staging_root
            .parent()
            .context("Pull staging path has no parent")?;
        let _parent = crate::fs_util::PrivateDir::create(parent)
            .context("Failed to prepare private pull staging storage")?;
        // Serialize every pull that shares this private coop data directory,
        // not just pulls from one instance. Otherwise two instances could
        // both authorize the same empty destination before either installs.
        let lock = crate::fs_util::lock_sibling_bounded(
            &parent.join("pull"),
            std::time::Duration::from_secs(30),
        )
        .context("Failed to lock pull staging directory")?;
        Ok(Self { staging_root, lock })
    }

    fn staging(&self) -> Result<PullStaging> {
        PullStaging::new(&self.staging_root)
    }

    fn inherit_lock_in(&self, command: &mut Command) {
        self.lock.inherit_in(command);
    }
}

struct PullStaging {
    root: Option<PathBuf>,
    contents: PathBuf,
}

impl PullStaging {
    fn new(root: &Path) -> Result<Self> {
        remove_staging_directory(root).context("Failed to remove stale pull staging directory")?;

        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(root).with_context(|| {
            format!("Failed to create pull staging directory {}", root.display())
        })?;

        let contents = root.join("contents");
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        if let Err(error) = builder.create(&contents) {
            let cleanup = fs::remove_dir(root);
            return match cleanup {
                Ok(()) => Err(error).with_context(|| {
                    format!(
                        "Failed to create pull staging contents directory {}",
                        contents.display()
                    )
                }),
                Err(cleanup_error) => Err(anyhow::Error::new(error).context(format!(
                    "Failed to create pull staging contents directory {}; additionally failed to remove {}: {cleanup_error}",
                    contents.display(),
                    root.display()
                ))),
            };
        }

        Ok(Self {
            root: Some(root.to_path_buf()),
            contents,
        })
    }

    fn path(&self) -> Result<&Path> {
        self.root
            .as_ref()
            .map(|_| self.contents.as_path())
            .context("Pull staging directory is no longer available")
    }

    fn finish(&mut self, operation: Result<()>) -> Result<()> {
        let cleanup = self.cleanup();
        match (operation, cleanup) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) => Err(error),
            (Ok(()), Err(cleanup_error)) => Err(cleanup_error),
            (Err(error), Err(cleanup_error)) => Err(error.context(format!(
                "Additionally failed to remove pull staging directory: {cleanup_error:#}"
            ))),
        }
    }

    fn cleanup(&mut self) -> Result<()> {
        let root = self
            .root
            .take()
            .context("Pull staging directory was already cleaned")?;
        remove_staging_directory(&root).context("Failed to remove pull staging directory")
    }
}

impl Drop for PullStaging {
    fn drop(&mut self) {
        let Some(root) = self.root.take() else {
            return;
        };
        let _ = remove_staging_directory(&root);
    }
}

fn remove_staging_directory(path: &Path) -> Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("Failed to inspect staging path {}", escaped_pull_path(path))
            });
        }
    };

    if metadata.file_type().is_dir() {
        let permissions = make_staging_directories_traversable(path);
        let removal = fs::remove_dir_all(path)
            .with_context(|| format!("Failed to remove staging path {}", escaped_pull_path(path)));
        match (permissions, removal) {
            (_, Ok(())) => Ok(()),
            (Ok(()), Err(error)) => Err(error),
            (Err(permission_error), Err(removal_error)) => Err(removal_error.context(format!(
                "Failed to restore staged directory permissions before removal: \
                 {permission_error:#}"
            ))),
        }
    } else {
        fs::remove_file(path).with_context(|| {
            format!(
                "Failed to remove non-directory staging path {}",
                escaped_pull_path(path)
            )
        })
    }
}

fn make_staging_directories_traversable(path: &Path) -> Result<()> {
    let mut pending = vec![path.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let metadata = fs::symlink_metadata(&directory).with_context(|| {
            format!(
                "Failed to inspect staged path {}",
                escaped_pull_path(&directory)
            )
        })?;
        if !metadata.file_type().is_dir() {
            continue;
        }

        let mode = metadata.permissions().mode();
        fs::set_permissions(&directory, fs::Permissions::from_mode(mode | 0o700)).with_context(
            || {
                format!(
                    "Failed to restore owner permissions on staged directory {}",
                    escaped_pull_path(&directory)
                )
            },
        )?;
        for entry in fs::read_dir(&directory).with_context(|| {
            format!(
                "Failed to traverse staged directory {}",
                escaped_pull_path(&directory)
            )
        })? {
            let entry = entry.with_context(|| {
                format!(
                    "Failed to inspect entry in staged directory {}",
                    escaped_pull_path(&directory)
                )
            })?;
            pending.push(entry.path());
        }
    }
    Ok(())
}

fn resolve_host_dir(explicit: Option<&str>, state: &WorkspaceState, cmd: &str) -> Result<PathBuf> {
    let path = if let Some(d) = explicit {
        PathBuf::from(d)
    } else {
        state
            .source
            .host_path()
            .map(Path::to_path_buf)
            .with_context(|| {
                format!(
                    "No host_path in workspace.json and no --dir given.\n\
                     Provide a directory: coop {cmd} --dir ./my-project"
                )
            })?
    };
    std::path::absolute(&path)
        .with_context(|| format!("Failed to make workspace path {} absolute", path.display()))
}

fn check_guest_dirty(target: &SshTarget, guest_path: &GuestPath) -> Result<()> {
    // Untracked files are excluded — they're almost always host-side noise
    // (build artifacts, editor state) that was copied in at start time, not
    // edits made inside the guest. Modified tracked files and unpushed
    // commits are the real signal that an agent has done work the host
    // doesn't yet know about.
    let check_cmd = RemoteCommand::new()
        .literal("if [ -e ")
        .arg(guest_path)
        .literal("/.git ]; then cd ")
        .arg(guest_path)
        .literal(
            " || exit 20; \
             git status --porcelain --untracked-files=no || exit 21; \
             if git rev-parse --abbrev-ref '@{u}' >/dev/null 2>&1; then \
                 ahead=$(git rev-list --count '@{u}..HEAD' 2>/dev/null) || exit 22; \
                 if [ \"${ahead:-0}\" -gt 0 ]; then \
                     echo \"AHEAD $ahead\"; \
                 fi; \
             fi; \
          fi",
        );

    let output = target
        .ssh_command()?
        .arg("--")
        .arg(target.addr())
        .arg(check_cmd.into_string())
        .output()
        .context("Failed to check guest workspace status")?;

    if !output.status.success() {
        let reason = match output.status.code() {
            Some(20) => "guest workspace directory could not be opened",
            Some(21) => "guest git status failed",
            Some(22) => "guest git rev-list failed",
            _ => "SSH or guest workspace status probe failed",
        };
        bail!(
            "Cannot determine guest workspace cleanliness: {reason}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    if !stdout.trim().is_empty() {
        bail!(
            "Guest workspace has changes the host does not know about:\n{stdout}\n\
             Pull them into a missing or empty review directory with \
             `coop pull --dir <new-directory>`, or overwrite with `coop push --force`."
        );
    }

    Ok(())
}

fn pull_destination_is_nonempty(dest: &Path) -> Result<bool> {
    let mut entries = match fs::read_dir(dest) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to inspect pull destination {}", dest.display()));
        }
    };

    match entries.next() {
        None => Ok(false),
        Some(Ok(_)) => Ok(true),
        Some(Err(error)) => Err(error)
            .with_context(|| format!("Failed to inspect pull destination {}", dest.display())),
    }
}

// ── SSH config / VS Code ──────────────────────────────────────

const MARKER_PREFIX: &str = "# coop START ";
const MARKER_END: &str = "# coop END";

fn ssh_config_host(inst: &Instance) -> String {
    format!("coop-{}", inst.name)
}

#[mutants::skip] // equivalent: constant getter ($HOME/.ssh/config); no caller asserts the returned PathBuf
fn ssh_config_path() -> Result<PathBuf> {
    let home = dirs::home_dir().context("Could not determine home directory")?;
    Ok(home.join(".ssh/config"))
}

fn ssh_config_block(target: &SshTarget, inst: &Instance) -> Result<String> {
    let host = ssh_config_host(inst);
    let transport = target.ssh_config_transport()?;
    Ok(format!(
        "{MARKER_PREFIX}{host}\n\
         Host {host}\n\
         {transport}\
         \x20   User {}\n\
         \x20   IdentityFile {}\n\
         \x20   IdentitiesOnly yes\n\
         \x20   IdentityAgent none\n\
         \x20   ForwardAgent no\n\
         \x20   StrictHostKeyChecking no\n\
         \x20   UserKnownHostsFile /dev/null\n\
         \x20   LogLevel ERROR\n\
         {MARKER_END}",
        target.user(),
        crate::openssh::config_path(target.key_path(), "SSH alias identity path")?,
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MissingAlias {
    Install,
    Ignore,
}

fn update_ssh_config(target: &SshTarget, inst: &Instance, missing: MissingAlias) -> Result<()> {
    let path = ssh_config_path()?;
    if missing == MissingAlias::Install
        && let Some(parent) = path.parent()
    {
        fs::create_dir_all(parent).context("Failed to create ~/.ssh directory")?;
    }
    let host = ssh_config_host(inst);
    edit_ssh_config(&path, |existing| {
        if missing == MissingAlias::Ignore && !marker_block_present(existing, &host) {
            return Ok(existing.to_string());
        }
        let mut updated = remove_ssh_blocks(existing, Some(&host));
        if marker_block_present(&updated, &host) {
            bail!("Incomplete SSH config block for {host}; repair its markers in ~/.ssh/config");
        }
        if !updated.is_empty() && !updated.ends_with('\n') {
            updated.push('\n');
        }
        updated.push_str(&ssh_config_block(target, inst)?);
        updated.push('\n');
        Ok(updated)
    })
}

fn edit_ssh_config(path: &Path, edit: impl FnOnce(&str) -> Result<String>) -> Result<()> {
    let directory = path
        .parent()
        .context("SSH config has no parent directory")?;
    if !directory.try_exists()? {
        return Ok(());
    }
    // Renaming the config replaces its inode. The directory lock serializes
    // coop writers for every instance, including refresh and uninstall.
    let _lock =
        crate::fs_util::lock_existing_dir_bounded(directory, std::time::Duration::from_secs(30))?;
    let existing = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).context("Failed to read ~/.ssh/config"),
    };
    let updated = edit(&existing)?;
    if updated != existing {
        crate::fs_util::atomic_write_ssh(path, &updated)
            .context("Failed to write ~/.ssh/config")?;
    }
    Ok(())
}

/// Remove complete coop blocks and preserve all other bytes of the user's SSH config.
fn remove_ssh_blocks(content: &str, host: Option<&str>) -> String {
    let mut result = String::with_capacity(content.len());
    let mut block_start = None;
    for line in content.split_inclusive('\n') {
        let marker = line.trim();
        if let Some(block_host) = marker.strip_prefix(MARKER_PREFIX)
            && let Some(name) = block_host.strip_prefix("coop-")
            && crate::config::InstanceName::new(name).is_ok()
        {
            // A new opener leaves an earlier unterminated block untouched.
            block_start = host
                .is_none_or(|target| target == block_host)
                .then_some(result.len());
        } else if marker == MARKER_END
            && let Some(start) = block_start.take()
        {
            result.truncate(start);
            continue;
        }
        result.push_str(line);
    }
    result
}

const CODE_INSTALL_HINT: &str =
    "To install the `code` CLI: open VS Code, Cmd+Shift+P, 'Shell Command: Install'";
const ZED_INSTALL_HINT: &str = "To install the `zed` CLI: open Zed, Cmd+Shift+P, 'cli: install'";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NonzeroExit {
    EditorFailure,
    LauncherMiss,
}

struct LaunchStrategy {
    editor: EditorKind,
    nonzero_exit: NonzeroExit,
    name: &'static str,
    cmd: String,
    args: Vec<String>,
}

/// Bytes escaped before a guest path is interpolated into an editor URL.
/// `--project` is only checked for a leading `/` ([`GuestPath::absolute`]), so
/// the path can carry URL-significant bytes: unescaped, `#` reads as a fragment
/// and silently truncates the target. `%` is escaped too, so a path that merely
/// looks pre-encoded is not decoded a second time.
const URL_PATH: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}');

fn vscode_strategies(host: &str, remote_path: &GuestPath) -> Vec<LaunchStrategy> {
    let remote_arg = format!("ssh-remote+{host}");
    let path_arg = remote_path.to_string();
    let mut strategies = vec![LaunchStrategy {
        editor: EditorKind::Code,
        nonzero_exit: NonzeroExit::EditorFailure,
        name: "code CLI",
        cmd: "code".into(),
        args: vec!["--remote".into(), remote_arg.clone(), path_arg.clone()],
    }];
    if cfg!(target_os = "macos") {
        strategies.push(LaunchStrategy {
            editor: EditorKind::Code,
            nonzero_exit: NonzeroExit::LauncherMiss,
            name: "macOS open -a 'Visual Studio Code'",
            cmd: "open".into(),
            args: vec![
                "-a".into(),
                "Visual Studio Code".into(),
                "--args".into(),
                "--remote".into(),
                remote_arg,
                path_arg,
            ],
        });
    }
    strategies
}

fn zed_strategies(host: &str, remote_path: &GuestPath) -> Vec<LaunchStrategy> {
    // Zed shells out to the system `ssh`, so the `coop-<name>` alias in
    // ~/.ssh/config supplies host, port, user, and key. Unlike the VS Code
    // strategies (argv), the path lands in a URL, so it needs escaping.
    let path = utf8_percent_encode(remote_path.as_ref(), URL_PATH).to_string();
    let mut strategies = vec![LaunchStrategy {
        editor: EditorKind::Zed,
        nonzero_exit: NonzeroExit::EditorFailure,
        name: "zed CLI",
        cmd: "zed".into(),
        args: vec![format!("ssh://{host}{path}")],
    }];
    if cfg!(target_os = "macos") {
        strategies.push(LaunchStrategy {
            editor: EditorKind::Zed,
            nonzero_exit: NonzeroExit::LauncherMiss,
            name: "macOS open zed:// URL",
            cmd: "open".into(),
            args: vec![format!("zed://ssh/{host}{path}")],
        });
    }
    strategies
}

/// Launch order for `editor`: an explicit choice pins its strategies;
/// no choice tries VS Code first, then falls through to Zed.
fn editor_strategies(
    editor: Option<EditorKind>,
    host: &str,
    remote_path: &GuestPath,
) -> Vec<LaunchStrategy> {
    match editor {
        Some(EditorKind::Code) => vscode_strategies(host, remote_path),
        Some(EditorKind::Zed) => zed_strategies(host, remote_path),
        None => {
            let mut strategies = vscode_strategies(host, remote_path);
            strategies.extend(zed_strategies(host, remote_path));
            strategies
        }
    }
}

/// CLI-install hints to print when every strategy for `editor` missed.
fn install_hints(editor: Option<EditorKind>) -> &'static [&'static str] {
    match editor {
        Some(EditorKind::Code) => &[CODE_INSTALL_HINT],
        Some(EditorKind::Zed) => &[ZED_INSTALL_HINT],
        None => &[CODE_INSTALL_HINT, ZED_INSTALL_HINT],
    }
}

/// A non-zero editor exit means it declined the request. Its remaining launch
/// strategies may still recover, but a different editor must not open
/// unexpectedly. Spawn failures and launcher misses do not set `failed_editor`,
/// so auto detection can continue when an editor is merely unavailable.
fn may_try_after_nonzero_exit(failed_editor: Option<EditorKind>, candidate: EditorKind) -> bool {
    failed_editor.is_none_or(|editor| editor == candidate)
}

fn launch_editor(
    inst: &Instance,
    remote_path: &GuestPath,
    editor: Option<EditorKind>,
) -> Result<()> {
    let host = ssh_config_host(inst);
    let strategies = editor_strategies(editor, &host, remote_path);

    let mut tried = Vec::new();
    let mut failed_editor = None;
    for strategy in &strategies {
        if !may_try_after_nonzero_exit(failed_editor, strategy.editor) {
            break;
        }
        tracing::info!(
            "Trying {}: {} {}",
            strategy.name,
            strategy.cmd,
            strategy.args.join(" ")
        );
        match Command::new(&strategy.cmd)
            .args(&strategy.args)
            .stdin(std::process::Stdio::inherit())
            .status()
        {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => {
                tracing::debug!("{} exited with {status}", strategy.name);
                tried.push(format!("{} exited with {status}", strategy.name));
                if strategy.nonzero_exit == NonzeroExit::EditorFailure {
                    failed_editor = Some(strategy.editor);
                }
            }
            // Every spawn failure counts as a miss, not a hard stop: in the
            // auto-detect chain an unusable earlier binary (missing, or present
            // but not executable) must not shadow a working later editor.
            Err(e) => {
                tracing::debug!("{}: {e}", strategy.name);
                tried.push(format!("{} ({e})", strategy.name));
            }
        }
    }

    let hints = install_hints(editor);
    bail!(
        "Could not open an editor. Tried:\n{}\n\n{}",
        tried
            .iter()
            .map(|n| format!("  - {n}"))
            .collect::<Vec<_>>()
            .join("\n"),
        hints.join("\n")
    );
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use std::num::{NonZeroU16, NonZeroU32};
    use std::process::Stdio;

    use super::*;
    use crate::backend::{Hostname, SshTarget, SshUser};
    use crate::config::{ImageName, InstanceIndex, InstanceName};
    use proptest::prelude::*;

    fn temp_instance(dir: &Path) -> Instance {
        Instance {
            name: InstanceName::new("test").expect("valid name"),
            index: InstanceIndex::new(0).expect("0 is in range"),
            dir: dir.to_path_buf(),
            image: ImageName::new("default").expect("valid image name"),
            firecracker_control: crate::config::FirecrackerControlMode::LegacyTcp,
        }
    }

    fn test_pull_operation(parent: &Path) -> PullOperation {
        PullOperation::new(parent.join("pull-staging/work")).unwrap()
    }

    fn assert_writer_child_holds_pull_lock(
        operation: PullOperation,
        child: &mut std::process::Child,
        lock_path: &Path,
    ) {
        use std::os::fd::AsRawFd as _;

        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            child.try_wait().unwrap().is_none(),
            "writer exited too early"
        );
        drop(operation);

        let probe = fs::OpenOptions::new().write(true).open(lock_path).unwrap();
        // SAFETY: probe owns a valid descriptor for the duration of the call.
        let lock_result = unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        let lock_error = std::io::Error::last_os_error();
        let process_group = i32::try_from(child.id()).unwrap();
        // SAFETY: the fixture puts the writer in a process group whose ID is
        // the child's PID. Killing the group also terminates rsync helpers that
        // inherited the lock descriptor.
        assert_eq!(unsafe { libc::kill(-process_group, libc::SIGKILL) }, 0);
        child.wait().unwrap();
        assert_eq!(
            lock_result, -1,
            "writer child did not retain the pull operation lock"
        );
        assert_eq!(lock_error.kind(), std::io::ErrorKind::WouldBlock);

        let mut released = false;
        for _ in 0..50 {
            // SAFETY: probe owns a valid descriptor for every attempt.
            if unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                released = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            released,
            "writer process group did not release the pull lock"
        );
    }

    fn assert_missing_guest_rsync_stops_transfer(operation: &str) {
        let temp = crate::host_tool::trusted_test_tempdir();
        let root = temp.path();
        let capture = root.join("calls");
        let ssh = root.join("ssh");
        fs::write(&ssh, format!(
            "#!/bin/sh\nfor last do :; done\nprintf '%s\\n' \"$last\" >> {}\ncase \"$last\" in\n *'which rsync'*|*'command -v rsync'*) exit 127;;\n *'tar xf'*) cat >/dev/null;;\n *) exit 0;;\nesac\n",
            crate::shell::shell_escape(capture.to_str().unwrap()),
        )).unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
        let rsync = root.join("rsync");
        fs::write(
            &rsync,
            format!(
                "#!/bin/sh\nprintf 'rsync-transfer\\n' >> {}\n",
                crate::shell::shell_escape(capture.to_str().unwrap())
            ),
        )
        .unwrap();
        fs::set_permissions(&rsync, fs::Permissions::from_mode(0o755)).unwrap();
        let source = root.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("keep"), "content").unwrap();
        let inst = temp_instance(&root.join("instance"));
        let guest = GuestPath::absolute("/workspace").unwrap();
        WorkspaceState {
            guest_path: guest.clone(),
            source: WorkspaceSource::Workspace {
                host_path: source.clone(),
            },
        }
        .save(&inst)
        .unwrap();
        let target = fake_ssh_target().with_host_tools(
            crate::config::SshHostToolsConfig::with_exact_paths(Some(&ssh), None, Some(&rsync))
                .unwrap(),
        );
        let running = RunningInstance::new(inst, target);
        let result = match operation {
            "copy" => copy_workspace(running.target(), &source, PushFilters::Default),
            "push" => push(&running, None, true, PushFilters::Default),
            "pull" => pull(&running, Some(root.join("dest").to_str().unwrap()), true),
            "mount" => sync_mount_contents(
                running.target(),
                &[Mount {
                    host_path: source,
                    guest_path: guest,
                }],
                PushFilters::Default,
            ),
            _ => unreachable!(),
        };
        let error = result.expect_err("transfer must require guest rsync");
        assert!(format!("{error:#}").contains("rsync"), "{error:#}");
        let calls = fs::read_to_string(capture).unwrap();
        assert!(calls.contains("command -v rsync"), "{calls}");
        assert!(!calls.contains("tar "), "{calls}");
        assert!(!calls.contains("rsync-transfer"), "{calls}");
    }

    #[test]
    fn missing_guest_rsync_stops_initial_copy() {
        assert_missing_guest_rsync_stops_transfer("copy");
    }

    #[test]
    fn missing_guest_rsync_stops_push() {
        assert_missing_guest_rsync_stops_transfer("push");
    }

    #[test]
    fn missing_guest_rsync_stops_pull() {
        assert_missing_guest_rsync_stops_transfer("pull");
    }

    #[test]
    fn missing_guest_rsync_stops_mount_sync() {
        assert_missing_guest_rsync_stops_transfer("mount");
    }

    #[test]
    fn copy_and_push_share_filters_but_only_push_deletes() {
        let temp = crate::host_tool::trusted_test_tempdir();
        let root = temp.path();
        let ssh = root.join("ssh");
        fs::write(&ssh, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
        let capture = root.join("argv");
        let rsync = root.join("rsync");
        fs::write(
            &rsync,
            format!(
                "#!/bin/sh\nprintf '%s\\0' \"$@\" > {}\n",
                crate::shell::shell_escape(capture.to_str().unwrap())
            ),
        )
        .unwrap();
        fs::set_permissions(&rsync, fs::Permissions::from_mode(0o755)).unwrap();
        let target = fake_ssh_target().with_host_tools(
            crate::config::SshHostToolsConfig::with_exact_paths(Some(&ssh), None, Some(&rsync))
                .unwrap(),
        );
        let source = root.join("source with spaces");
        fs::create_dir(&source).unwrap();
        let read_args = || {
            fs::read(&capture)
                .unwrap()
                .split(|b| *b == 0)
                .filter(|arg| !arg.is_empty())
                .map(|arg| String::from_utf8(arg.to_vec()).unwrap())
                .collect::<Vec<_>>()
        };
        for filters in [PushFilters::Default, PushFilters::ExcludeLocalConfig] {
            copy_workspace(&target, &source, filters).unwrap();
            let copied = read_args();
            assert!(!copied.iter().any(|arg| arg == "--delete"));
            assert_eq!(
                &copied[..copied.len() - 3],
                rsync_base_args(&target, TransferFilters::Push(filters)).unwrap()
            );
            assert_eq!(copied[copied.len() - 3], "--");
            rsync_push(&target, &source, &default_workspace_path(), filters).unwrap();
            let mirrored = read_args();
            assert!(mirrored.iter().any(|arg| arg == "--delete"));
            assert_eq!(
                copied,
                mirrored
                    .into_iter()
                    .filter(|arg| arg != "--delete")
                    .collect::<Vec<_>>()
            );
        }
        let custom = GuestPath::absolute("/custom workspace").unwrap();
        rsync_push(&target, &source, &custom, PushFilters::ExcludeLocalConfig).unwrap();
        assert_eq!(
            read_args().last().unwrap(),
            &format!("{}:{custom}/", target.addr())
        );
    }

    #[test]
    fn rsync_default_exclusions_are_directory_only() {
        use std::os::unix::fs::symlink;

        let temp = crate::test_support::private_tempdir().unwrap();
        let source = temp.path().join("source");
        let dest = temp.path().join("dest");
        fs::create_dir_all(source.join("files")).unwrap();
        fs::create_dir_all(source.join("links")).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(source.join("keep"), "keep").unwrap();
        for exclude in DEFAULT_EXCLUDES {
            let name = exclude.trim_end_matches('/');
            for parent in ["", "nested"] {
                let dir = source.join(parent).join(name);
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("marker"), "excluded").unwrap();
            }
            fs::write(source.join("files").join(name), "ordinary file").unwrap();
            symlink("../nested", source.join("links").join(name)).unwrap();
            fs::write(source.join(format!("{name}.txt")), "near miss").unwrap();
        }
        let target = fake_ssh_target();
        let status = target
            .rsync_command()
            .unwrap()
            .args(
                rsync_base_args(
                    &target,
                    TransferFilters::Push(PushFilters::ExcludeLocalConfig),
                )
                .unwrap(),
            )
            .arg(format!("{}/", source.display()))
            .arg(format!("{}/", dest.display()))
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(fs::read_to_string(dest.join("keep")).unwrap(), "keep");
        for exclude in DEFAULT_EXCLUDES {
            let name = exclude.trim_end_matches('/');
            assert!(!dest.join(name).exists());
            assert!(!dest.join("nested").join(name).exists());
            assert_eq!(
                fs::read_to_string(dest.join("files").join(name)).unwrap(),
                "ordinary file"
            );
            assert_eq!(
                fs::read_link(dest.join("links").join(name)).unwrap(),
                Path::new("../nested")
            );
            assert!(dest.join(format!("{name}.txt")).is_file());
        }
    }

    #[test]
    fn failed_or_dirty_status_prevents_transfer() {
        use std::os::unix::fs::PermissionsExt as _;

        let Ok(mode) = std::env::var("COOP_TEST_CLEANLINESS_MODE") else {
            for mode in [
                "guest_git_failure",
                "guest_git_file_failure",
                "ssh_failure",
                "guest_dirty",
                "clean",
                "force",
            ] {
                let temp = crate::host_tool::trusted_test_tempdir();
                let ssh = temp.path().join("ssh");
                let capture = temp.path().join("ssh-calls");
                let script = format!(
                    "#!/bin/sh\nCOOP_TEST_CLEANLINESS_MODE={}\nCOOP_TEST_CAPTURE={}\nPATH={}:$PATH\nexport COOP_TEST_CLEANLINESS_MODE COOP_TEST_CAPTURE PATH\nprintf '%s\\n' \"$*\" >> \"$COOP_TEST_CAPTURE\"\ncase \"$COOP_TEST_CLEANLINESS_MODE\" in\n guest_git_failure|guest_git_file_failure) for last; do :; done; exec sh -c \"$last\";;\n ssh_failure) exit 255;;\n guest_dirty) echo ' M guest-file'; exit 0;;\n clean|force) exit 0;;\nesac\n",
                    crate::shell::shell_escape(mode),
                    crate::shell::shell_escape(&capture.to_string_lossy()),
                    crate::shell::shell_escape(&temp.path().to_string_lossy()),
                );
                fs::write(&ssh, script).unwrap();
                fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
                let rsync = temp.path().join("rsync");
                fs::write(
                    &rsync,
                    format!(
                        "#!/bin/sh\nprintf 'rsync-transfer\\n' >> {}\n",
                        crate::shell::shell_escape(capture.to_str().unwrap())
                    ),
                )
                .unwrap();
                fs::set_permissions(&rsync, fs::Permissions::from_mode(0o755)).unwrap();
                let git = temp.path().join("git");
                fs::write(&git, "#!/bin/sh\ncase \"$COOP_TEST_CLEANLINESS_MODE\" in\n guest_git_failure|guest_git_file_failure) exit 42;;\nesac\n").unwrap();
                fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).unwrap();
                let path = format!(
                    "{}:{}",
                    temp.path().display(),
                    std::env::var("PATH").unwrap_or_default()
                );
                let output = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "workspace::tests::failed_or_dirty_status_prevents_transfer",
                    ])
                    .env("COOP_TEST_CLEANLINESS_MODE", mode)
                    .env("COOP_TEST_CLEANLINESS_ROOT", temp.path())
                    .env("COOP_TEST_CAPTURE", &capture)
                    .env("PATH", path)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{mode}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let calls = fs::read_to_string(temp.path().join("ssh-calls")).unwrap_or_default();
                if mode == "clean" || mode == "force" {
                    assert!(calls.contains("rsync-transfer"), "{calls}");
                    if mode == "force" {
                        assert!(!calls.contains("git status"), "{calls}");
                    }
                } else {
                    assert!(!calls.contains("rsync-transfer"), "{mode}: {calls}");
                    assert!(!calls.contains("command -v rsync"), "{mode}: {calls}");
                }
            }
            return;
        };

        let root = PathBuf::from(std::env::var("COOP_TEST_CLEANLINESS_ROOT").unwrap());
        run_cleanliness_case(&root, &mode);
    }

    fn run_cleanliness_case(root: &Path, mode: &str) {
        let source = root.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("file"), "content").unwrap();
        let guest = root.join("guest");
        fs::create_dir(&guest).unwrap();
        if mode == "guest_git_file_failure" {
            fs::write(guest.join(".git"), "gitdir: /tmp/worktree\n").unwrap();
        } else {
            fs::create_dir_all(guest.join(".git")).unwrap();
        }
        let inst = temp_instance(&root.join("instance"));
        WorkspaceState {
            guest_path: GuestPath::absolute(guest.to_string_lossy().into_owned()).unwrap(),
            source: WorkspaceSource::Workspace {
                host_path: source.clone(),
            },
        }
        .save(&inst)
        .unwrap();
        let target = SshTarget::tcp(
            Hostname::new("localhost").unwrap(),
            NonZeroU16::new(2222).unwrap(),
            SshUser::new("ubuntu").unwrap(),
            root.join("key"),
            crate::config::SshHostToolsConfig::with_exact_paths(
                Some(&root.join("ssh")),
                None,
                Some(&root.join("rsync")),
            )
            .unwrap(),
        );
        let running = RunningInstance::new(inst, target);
        let result = push(&running, None, mode == "force", PushFilters::Default);
        match mode {
            "clean" | "force" => assert!(result.is_ok(), "{result:?}"),
            "guest_git_failure" | "guest_git_file_failure" => assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("guest git status failed")
            ),
            "ssh_failure" => assert!(result.unwrap_err().to_string().contains("SSH or guest")),
            "guest_dirty" => {
                let message = result.unwrap_err().to_string();
                assert!(message.contains("Guest workspace has changes"), "{message}");
                assert!(
                    message.contains("coop pull --dir <new-directory>"),
                    "{message}"
                );
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn vscode_strategies_first_is_code_cli() {
        let path = GuestPath::new("/workspace");
        let strategies = vscode_strategies("coop-test", &path);
        // The `code` CLI strategy is present on every platform (the macOS
        // `open -a` fallback is appended after it).
        let code = &strategies[0];
        assert_eq!(code.name, "code CLI");
        assert_eq!(code.cmd, "code");
        assert_eq!(code.nonzero_exit, NonzeroExit::EditorFailure);
        let args: Vec<&str> = code.args.iter().map(String::as_str).collect();
        assert_eq!(args, ["--remote", "ssh-remote+coop-test", "/workspace"]);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn vscode_strategies_macos_launcher_nonzero_is_a_miss() {
        let strategies = vscode_strategies("coop-test", &GuestPath::new("/workspace"));
        assert_eq!(strategies[1].nonzero_exit, NonzeroExit::LauncherMiss);
    }

    #[test]
    fn zed_strategies_first_is_zed_cli() {
        let path = GuestPath::new("/workspace");
        let strategies = zed_strategies("coop-test", &path);
        // The `zed` CLI strategy is present on every platform (the macOS
        // `open zed://` fallback is appended after it).
        let zed = &strategies[0];
        assert_eq!(zed.name, "zed CLI");
        assert_eq!(zed.cmd, "zed");
        assert_eq!(zed.nonzero_exit, NonzeroExit::EditorFailure);
        let args: Vec<&str> = zed.args.iter().map(String::as_str).collect();
        assert_eq!(args, ["ssh://coop-test/workspace"]);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn zed_strategies_macos_fallback_is_open_zed_url() {
        let path = GuestPath::new("/workspace");
        let strategies = zed_strategies("coop-test", &path);
        // Different scheme *and* shape from the CLI arm (`zed://ssh/<host><path>`
        // vs `ssh://<host><path>`), so it needs its own assertion.
        let open = &strategies[1];
        assert_eq!(open.cmd, "open");
        assert_eq!(open.nonzero_exit, NonzeroExit::LauncherMiss);
        let args: Vec<&str> = open.args.iter().map(String::as_str).collect();
        assert_eq!(args, ["zed://ssh/coop-test/workspace"]);
    }

    #[test]
    fn zed_strategies_escape_url_significant_path_bytes() {
        // `#` would otherwise read as a fragment and open `/a` instead.
        let strategies = zed_strategies("coop-test", &GuestPath::new("/a#b c%d?e"));
        assert_eq!(strategies[0].args, ["ssh://coop-test/a%23b%20c%25d%3Fe"]);
    }

    #[test]
    fn editor_strategies_explicit_choice_pins_editor() {
        let path = GuestPath::new("/workspace");
        let code = editor_strategies(Some(EditorKind::Code), "coop-test", &path);
        assert_eq!(code[0].cmd, "code");
        assert!(code.iter().all(|s| s.editor == EditorKind::Code));
        let zed = editor_strategies(Some(EditorKind::Zed), "coop-test", &path);
        assert_eq!(zed[0].cmd, "zed");
        assert!(zed.iter().all(|s| s.editor == EditorKind::Zed));
    }

    #[test]
    fn nonzero_exit_only_allows_same_editor_fallbacks() {
        assert!(may_try_after_nonzero_exit(None, EditorKind::Zed));
        assert!(may_try_after_nonzero_exit(
            Some(EditorKind::Code),
            EditorKind::Code
        ));
        assert!(!may_try_after_nonzero_exit(
            Some(EditorKind::Code),
            EditorKind::Zed
        ));
    }

    #[test]
    fn install_hints_match_the_pinned_editor() {
        assert_eq!(install_hints(Some(EditorKind::Code)), [CODE_INSTALL_HINT]);
        assert_eq!(install_hints(Some(EditorKind::Zed)), [ZED_INSTALL_HINT]);
        assert_eq!(install_hints(None), [CODE_INSTALL_HINT, ZED_INSTALL_HINT]);
    }

    #[test]
    fn editor_strategies_default_tries_code_before_zed() {
        let path = GuestPath::new("/workspace");
        let strategies = editor_strategies(None, "coop-test", &path);
        let code_pos = strategies.iter().position(|s| s.cmd == "code");
        let zed_pos = strategies.iter().position(|s| s.cmd == "zed");
        assert!(code_pos.expect("code present") < zed_pos.expect("zed present"));
    }

    #[test]
    fn resolve_host_dir_prefers_explicit_over_state() {
        let state = WorkspaceState {
            guest_path: GuestPath::absolute("/workspace").unwrap(),
            source: WorkspaceSource::Workspace {
                host_path: PathBuf::from("/from/state"),
            },
        };
        let dir = resolve_host_dir(Some("/from/cli"), &state, "push").expect("explicit dir");
        assert_eq!(dir, PathBuf::from("/from/cli"));
    }

    #[test]
    fn resolve_host_dir_makes_relative_transport_paths_absolute() {
        let state = WorkspaceState {
            guest_path: GuestPath::absolute("/workspace").unwrap(),
            source: WorkspaceSource::Workspace {
                host_path: PathBuf::from("/from/state"),
            },
        };
        let dir = resolve_host_dir(Some("relative-workspace"), &state, "push").unwrap();
        assert_eq!(
            dir,
            std::env::current_dir().unwrap().join("relative-workspace")
        );
    }

    #[test]
    fn resolve_host_dir_falls_back_to_state_host_path() {
        let state = WorkspaceState {
            guest_path: GuestPath::absolute("/workspace").unwrap(),
            source: WorkspaceSource::Mount {
                host_path: PathBuf::from("/from/state"),
            },
        };
        let dir = resolve_host_dir(None, &state, "push").expect("state host_path");
        assert_eq!(dir, PathBuf::from("/from/state"));
    }

    #[test]
    fn resolve_host_dir_errors_when_no_host_path_and_no_explicit() {
        let state = WorkspaceState {
            guest_path: GuestPath::absolute("/workspace").unwrap(),
            source: WorkspaceSource::GitRepo {
                url: crate::github_repo::GitRepoUrl::new("https://github.com/x/y.git"),
            },
        };
        let err = resolve_host_dir(None, &state, "push").expect_err("no host_path");
        assert!(format!("{err}").contains("No host_path"));
    }

    #[test]
    fn rsync_local_operands_keep_special_relative_names_local() {
        use std::os::unix::ffi::OsStrExt as _;

        let cwd = std::env::current_dir().unwrap();
        for name in [
            OsStr::new("-workspace"),
            OsStr::new("host:workspace"),
            OsStr::new("workspace with spaces"),
            OsStr::from_bytes(b"workspace-\xff"),
        ] {
            let operand = rsync_local_operand(Path::new(name)).unwrap();
            assert_eq!(operand, cwd.join(name).join("").into_os_string());
        }
        assert_eq!(
            rsync_local_operand(Path::new("/already/absolute")).unwrap(),
            "/already/absolute/"
        );
        assert_eq!(
            rsync_local_operand(Path::new("/already/link/../workspace")).unwrap(),
            "/already/link/../workspace/"
        );
        assert!(rsync_local_operand(Path::new("")).is_err());
    }

    #[test]
    fn staged_pull_operands_follow_rsync_option_terminator() {
        let args = install_staged_pull_args(Path::new("-source"), Path::new("host:dest")).unwrap();
        let boundary = args.iter().position(|arg| arg == "--").unwrap();
        assert_eq!(args.len() - boundary, 3);
        assert!(args[..boundary].iter().any(|arg| arg == "-a"));
        assert!(
            args[..boundary]
                .iter()
                .any(|arg| arg == "--exclude=.[gG][iI][tT]")
        );
        assert_eq!(
            args[boundary + 1],
            rsync_local_operand(Path::new("-source")).unwrap()
        );
        assert_eq!(
            args[boundary + 2],
            rsync_local_operand(Path::new("host:dest")).unwrap()
        );
        assert!(install_staged_pull_args(Path::new(""), Path::new("dest")).is_err());
        assert!(install_staged_pull_args(Path::new("source"), Path::new("")).is_err());
    }

    #[test]
    fn git_repo_rejects_extra_mount_at_workspace() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let data = tmp.path().join("data");
        std::fs::create_dir(&data).expect("data");
        let mounts = vec![Mount::parse(data.to_str().unwrap()).expect("mount")];

        let err =
            ValidatedMounts::git_repo_clone(mounts).expect_err("expected /workspace collision");
        assert!(format!("{err}").contains("/workspace"));
    }

    #[test]
    fn mounted_project_includes_workspace_mount() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let data = tmp.path().join("proj");
        std::fs::create_dir(&data).expect("data");
        let mounts = ValidatedMounts::mounted_project(&data, Vec::new())
            .expect("project mount is valid")
            .into_vec();
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].host_path, data);
        assert_eq!(mounts[0].guest_path, default_workspace_path());
    }

    #[test]
    fn mounted_project_rejects_extra_workspace_mount() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let project = tmp.path().join("proj");
        let extra = tmp.path().join("extra");
        std::fs::create_dir(&project).expect("project");
        std::fs::create_dir(&extra).expect("extra");
        let mounts = vec![Mount::parse(extra.to_str().unwrap()).expect("extra mount")];
        let err = ValidatedMounts::mounted_project(&project, mounts)
            .expect_err("duplicate workspace mount");
        assert!(format!("{err}").contains("Duplicate mount guest path"));
    }

    #[test]
    fn constructors_reject_duplicate_guest_paths() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        std::fs::create_dir(&a).expect("a");
        std::fs::create_dir(&b).expect("b");
        // Two distinct hosts, same guest path — a duplicate the uniqueness
        // check must catch regardless of the workspace rule.
        let dup = || {
            vec![
                Mount::parse(&format!("{}:/data", a.to_str().unwrap())).expect("a"),
                Mount::parse(&format!("{}:/data", b.to_str().unwrap())).expect("b"),
            ]
        };
        for result in [
            ValidatedMounts::copied_project(dup()),
            ValidatedMounts::git_repo_clone(dup()),
            ValidatedMounts::mounted_project(&a, dup()),
        ] {
            let err = result.expect_err("duplicate guest path");
            assert!(format!("{err}").contains("Duplicate mount guest path"));
        }
    }

    /// Run `f` with a thread-local WARN-level subscriber and return its
    /// result alongside the captured log output. Lets a test assert that a
    /// warning was emitted, not just that an error was swallowed.
    fn capture_warn<T>(f: impl FnOnce() -> T) -> (T, String) {
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::fmt::MakeWriter;

        #[derive(Clone)]
        struct SharedBuf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .expect("log buffer lock")
                    .extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> MakeWriter<'a> for SharedBuf {
            type Writer = SharedBuf;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let buf = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(SharedBuf(Arc::clone(&buf)))
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let result = tracing::subscriber::with_default(subscriber, f);
        let logs = String::from_utf8(buf.lock().expect("log buffer lock").clone())
            .expect("log output is utf-8");
        (result, logs)
    }

    #[test]
    fn try_load_returns_none_when_missing() {
        let dir = crate::test_support::private_tempdir().expect("tempdir");
        let inst = temp_instance(dir.path());
        let result = WorkspaceState::try_load(&inst).expect("no IO error");
        assert!(result.is_none());
    }

    #[test]
    fn try_load_errors_on_invalid_json() {
        let dir = crate::test_support::private_tempdir().expect("tempdir");
        let inst = temp_instance(dir.path());
        fs::write(inst.workspace_state_path(), "not json").expect("write");
        let result = WorkspaceState::try_load(&inst);
        assert!(result.is_err());
    }

    #[test]
    fn try_load_or_warn_swallows_parse_error_and_warns() {
        // `try_load_or_warn` wraps `try_load`: it must pass a present state
        // through untouched, and turn a parse error into `None` while logging
        // a WARN that names the degraded feature (`consequence`) and the
        // instance. Both arms are pinned here so a mutant that drops either
        // the pass-through or the warning is caught.
        let dir = crate::test_support::private_tempdir().expect("tempdir");
        let inst = temp_instance(dir.path());

        // Present: the loaded state flows through unchanged, no warning.
        let saved = WorkspaceState {
            guest_path: GuestPath::absolute("/workspace").unwrap(),
            source: WorkspaceSource::Workspace {
                host_path: PathBuf::from("/host/dir"),
            },
        };
        saved.save(&inst).expect("save");
        let (loaded, ok_logs) =
            capture_warn(|| try_load_or_warn(&inst, "token forwarding skipped"));
        let loaded = loaded.expect("present state must pass through");
        assert!(matches!(
            loaded.source,
            WorkspaceSource::Workspace { ref host_path } if host_path == Path::new("/host/dir")
        ));
        assert!(
            !ok_logs.contains("WARN"),
            "successful load must not warn: {ok_logs}"
        );

        // Parse error: swallowed to `None`, with an actionable warning.
        fs::write(inst.workspace_state_path(), "not json").expect("write");
        let (result, logs) = capture_warn(|| try_load_or_warn(&inst, "token forwarding skipped"));

        assert!(result.is_none(), "parse error must not propagate");
        assert!(
            logs.contains("token forwarding skipped"),
            "warning must name the degraded feature: {logs}"
        );
        assert!(
            logs.contains(&inst.name.to_string()),
            "warning must name the instance: {logs}"
        );
    }

    #[test]
    fn load_or_default_uses_saved_state() {
        let dir = crate::test_support::private_tempdir().expect("tempdir");
        let inst = temp_instance(dir.path());
        let state = WorkspaceState {
            guest_path: GuestPath::absolute("/custom").unwrap(),
            source: WorkspaceSource::GitRepo {
                url: crate::github_repo::GitRepoUrl::new("https://github.com/x/y.git"),
            },
        };
        state.save(&inst).expect("save");
        let loaded = load_or_default(&inst, None, "push").expect("load");
        assert_eq!(loaded.guest_path.to_string(), "/custom");
        assert!(matches!(
            loaded.source,
            WorkspaceSource::GitRepo { ref url } if url.as_str() == "https://github.com/x/y.git"
        ));
    }

    #[test]
    fn load_or_default_falls_back_with_dir_arg() {
        let dir = crate::test_support::private_tempdir().expect("tempdir");
        let inst = temp_instance(dir.path());
        // No workspace.json exists; the synthetic state carries the
        // explicit --dir as its host_path so consumers can read it
        // uniformly.
        let loaded = load_or_default(&inst, Some("./project"), "push").expect("load");
        assert_eq!(loaded.guest_path.to_string(), GUEST_WORKSPACE);
        assert!(matches!(
            loaded.source,
            WorkspaceSource::Workspace { ref host_path } if host_path == Path::new("./project")
        ));
    }

    #[test]
    fn record_mount_state_persists_first_mount() {
        let dir = crate::test_support::private_tempdir().expect("tempdir");
        let inst = temp_instance(dir.path());
        let primary = crate::test_support::private_tempdir().expect("primary");
        let secondary = crate::test_support::private_tempdir().expect("secondary");
        let mounts = vec![
            crate::config::Mount {
                host_path: primary.path().to_path_buf(),
                guest_path: default_workspace_path(),
            },
            crate::config::Mount {
                host_path: secondary.path().to_path_buf(),
                guest_path: crate::paths::GuestPath::absolute("/data").unwrap(),
            },
        ];
        record_mount_state(&inst, &mounts).expect("save");
        let loaded = WorkspaceState::try_load(&inst)
            .expect("no IO error")
            .expect("state should exist");
        assert!(matches!(
            loaded.source,
            WorkspaceSource::Mount { ref host_path } if host_path == primary.path()
        ));
        assert_eq!(loaded.guest_path.to_string(), "/workspace");
    }

    #[test]
    fn record_mount_state_noop_on_empty() {
        let dir = crate::test_support::private_tempdir().expect("tempdir");
        let inst = temp_instance(dir.path());
        record_mount_state(&inst, &[]).expect("ok");
        assert!(
            WorkspaceState::try_load(&inst)
                .expect("no IO error")
                .is_none(),
            "empty mounts should not write state"
        );
    }

    fn arb_mount() -> impl Strategy<Value = crate::config::Mount> {
        // `record_mount_state` copies fields verbatim; it never touches the
        // filesystem, so arbitrary (but absolute) paths are fine here.
        ("/[A-Za-z0-9_/]{0,16}", "[A-Za-z0-9_/.-]{0,16}").prop_map(|(guest, host)| {
            crate::config::Mount {
                host_path: PathBuf::from(host),
                guest_path: GuestPath::absolute(format!("/m{guest}")).expect("absolute"),
            }
        })
    }

    fn read_state_json(inst: &Instance) -> String {
        fs::read_to_string(inst.workspace_state_path()).expect("state file present")
    }

    proptest! {
        /// Recording mount state is an idempotent overwrite: recording the
        /// same primary mount twice yields the same on-disk bytes, and
        /// recording a different mount replaces the previous one wholesale.
        #[test]
        fn record_mount_state_is_idempotent_and_replacing(
            m1 in arb_mount(),
            m2 in arb_mount(),
        ) {
            let dir = crate::test_support::private_tempdir().expect("tempdir");
            let inst = temp_instance(dir.path());

            record_mount_state(&inst, std::slice::from_ref(&m1)).expect("record m1");
            let after_first = read_state_json(&inst);
            record_mount_state(&inst, std::slice::from_ref(&m1)).expect("record m1 again");
            prop_assert_eq!(&after_first, &read_state_json(&inst));

            record_mount_state(&inst, std::slice::from_ref(&m2)).expect("record m2");
            let replaced = WorkspaceState::try_load(&inst)
                .expect("no IO error")
                .expect("state present");
            prop_assert_eq!(&replaced.guest_path, &m2.guest_path);
            prop_assert_eq!(replaced.source.host_path(), Some(m2.host_path.as_path()));
        }
    }

    #[test]
    fn load_or_default_errors_without_dir_or_state() {
        let dir = crate::test_support::private_tempdir().expect("tempdir");
        let inst = temp_instance(dir.path());
        let result = load_or_default(&inst, None, "pull");
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("No workspace.json found"), "unexpected: {msg}");
        assert!(msg.contains("coop pull"), "should mention command: {msg}");
    }

    #[test]
    fn remove_all_blocks() {
        let input = "\
Host other\n\
    HostName 1.2.3.4\n\
# coop START coop-0\n\
Host coop-0\n\
    HostName 172.16.0.2\n\
# coop END\n\
Host another\n\
    HostName 5.6.7.8\n\
# coop START coop-1\n\
Host coop-1\n\
    HostName 172.16.0.3\n\
# coop END\n";

        let result = remove_ssh_blocks(input, None);
        assert!(!result.contains("coop-0"));
        assert!(!result.contains("coop-1"));
        assert!(result.contains("Host other"));
        assert!(result.contains("Host another"));
    }

    #[test]
    fn remove_named_block_leaves_others() {
        let input = "\
# coop START coop-a\n\
Host coop-a\n\
    HostName 172.16.0.2\n\
# coop END\n\
# coop START coop-b\n\
Host coop-b\n\
    HostName 172.16.0.3\n\
# coop END\n";

        let result = remove_ssh_blocks(input, Some("coop-a"));
        assert!(!result.contains("coop-a"));
        assert!(result.contains("coop-b"));
        assert!(result.contains("172.16.0.3"));
    }

    #[test]
    fn remove_named_block_noop_when_missing() {
        let input = "Host something\n    HostName 1.2.3.4\n";
        let result = remove_ssh_blocks(input, Some("coop-x"));
        assert_eq!(result, input);
    }

    #[test]
    fn marker_block_present_detects_matching_host() {
        let input = "\
# coop START coop-a\n\
Host coop-a\n\
    HostName 172.16.0.2\n\
# coop END\n";
        assert!(marker_block_present(input, "coop-a"));
    }

    #[test]
    fn marker_block_present_false_for_other_host() {
        let input = "\
# coop START coop-a\n\
Host coop-a\n\
    HostName 172.16.0.2\n\
# coop END\n";
        // A different instance's block must not count as present, or
        // restart would refresh an alias the user never installed.
        assert!(!marker_block_present(input, "coop-b"));
    }

    #[test]
    fn marker_block_present_false_for_empty_config() {
        assert!(!marker_block_present("", "coop-a"));
    }

    #[test]
    fn marker_block_present_ignores_host_substring() {
        // `coop-a` is a prefix of `coop-app`; a substring match would
        // wrongly report the block present.
        let input = "\
# coop START coop-app\n\
Host coop-app\n\
    HostName 172.16.0.2\n\
# coop END\n";
        assert!(!marker_block_present(input, "coop-a"));
    }

    #[test]
    fn ssh_config_block_has_expected_fields() {
        let dir = crate::test_support::private_tempdir().expect("tempdir");
        let inst = temp_instance(dir.path());
        let block = ssh_config_block(&fake_ssh_target(), &inst).unwrap();

        assert_eq!(
            block,
            concat!(
                "# coop START coop-test\n",
                "Host coop-test\n",
                "    HostName 127.0.0.1\n",
                "    Port 2222\n",
                "    User ubuntu\n",
                "    IdentityFile /tmp/key\n",
                "    IdentitiesOnly yes\n",
                "    IdentityAgent none\n",
                "    ForwardAgent no\n",
                "    StrictHostKeyChecking no\n",
                "    UserKnownHostsFile /dev/null\n",
                "    LogLevel ERROR\n",
                "# coop END",
            )
        );
    }

    #[test]
    fn ssh_config_block_uses_firecracker_vsock_proxy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let inst = temp_instance(dir.path());
        let target = SshTarget::firecracker_vsock_with_proxy(
            PathBuf::from("/tmp/instance path/vsock.sock"),
            NonZeroU32::new(22).unwrap(),
            PathBuf::from("/opt/coop bin/coop"),
            SshUser::new("ubuntu").unwrap(),
            PathBuf::from("/tmp/key"),
            crate::config::SshHostToolsConfig::default(),
        );
        let block = ssh_config_block(&target, &inst).unwrap();

        assert!(block.contains("    HostName coop-vsock\n"));
        assert!(block.contains(
            "    ProxyCommand '/opt/coop bin/coop' __vsock-proxy --socket '/tmp/instance path/vsock.sock' --port 22\n"
        ));
        assert!(!block.contains("    Port "));
    }

    #[test]
    fn remove_all_from_only_moat_blocks_returns_empty() {
        let input = "\
# coop START coop-0\n\
Host coop-0\n\
    HostName 172.16.0.2\n\
# coop END\n";

        let result = remove_ssh_blocks(input, None);
        assert!(result.is_empty());
    }

    #[test]
    fn remove_named_marker_block_removes_only_the_named_block() {
        let input = "\
Host before\n\
    HostName 1.1.1.1\n\
# coop START coop-target\n\
Host coop-target\n\
    HostName 2.2.2.2\n\
# coop END\n\
Host after\n\
    HostName 3.3.3.3\n\
# coop START coop-other\n\
Host coop-other\n\
    HostName 4.4.4.4\n\
# coop END\n";

        let result = remove_ssh_blocks(input, Some("coop-target"));

        let expected = "\
Host before\n\
    HostName 1.1.1.1\n\
Host after\n\
    HostName 3.3.3.3\n\
# coop START coop-other\n\
Host coop-other\n\
    HostName 4.4.4.4\n\
# coop END\n";
        assert_eq!(result, expected);
    }

    #[test]
    fn concurrent_ssh_config_edits_preserve_both_updates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for host in ["first", "second"] {
                let path = &path;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    edit_ssh_config(path, |existing| {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        Ok(format!("{existing}Host {host}\n"))
                    })
                    .unwrap();
                });
            }
        });
        let config = fs::read_to_string(path).unwrap();
        let mut hosts: Vec<_> = config.lines().collect();
        hosts.sort_unstable();
        assert_eq!(hosts, ["Host first", "Host second"]);
    }

    #[test]
    fn ssh_cleanup_preserves_incomplete_markers_and_unrelated_bytes() {
        let keep = "# coop START coop-test\r\nHost keep\r\n\r\n";
        let block = "# coop START coop-other\nHost coop-other\n# coop END\n";
        let tail = "# coop STARTED\n# coop END\nHost last";
        let input = format!("{keep}{block}{tail}");
        assert_eq!(remove_ssh_blocks(&input, None), format!("{keep}{tail}"));
        assert_eq!(remove_ssh_blocks(&input, Some("coop-test")), input);
    }

    #[test]
    fn ssh_alias_quotes_identity_path() {
        let dir = crate::test_support::private_tempdir().unwrap();
        let target = fake_ssh_target().with_key_path(PathBuf::from("/tmp/coop user's data/%h"));
        let block = ssh_config_block(&target, &temp_instance(dir.path())).unwrap();
        assert!(block.contains("    IdentityFile \"/tmp/coop user's data/%%h\"\n"));
    }

    #[test]
    fn remove_all_ssh_config_at_strips_coop_keeps_rest() {
        let dir = crate::test_support::private_tempdir().expect("tempdir");
        let path = dir.path().join("config");
        let original = "\
Host keep\n\
    HostName 9.9.9.9\n\
# coop START coop-test\n\
Host coop-test\n\
    HostName 172.16.0.2\n\
# coop END\n";
        std::fs::write(&path, original).expect("write config");

        remove_all_ssh_config_at(&path).expect("remove all");

        let rewritten = std::fs::read_to_string(&path).expect("read back");
        assert!(
            rewritten.contains("Host keep"),
            "non-coop block dropped: {rewritten}"
        );
        assert!(
            !rewritten.contains("coop-test"),
            "coop block survived removal: {rewritten}"
        );
    }

    #[test]
    fn remove_all_ssh_config_at_leaves_unrelated_file_byte_identical() {
        let dir = crate::test_support::private_tempdir().expect("tempdir");
        let path = dir.path().join("config");
        let original = "Host keep\n    HostName 9.9.9.9\n";
        std::fs::write(&path, original).expect("write config");

        remove_all_ssh_config_at(&path).expect("remove all");

        let rewritten = std::fs::read_to_string(&path).expect("read back");
        assert_eq!(
            rewritten, original,
            "file with no coop block must be untouched"
        );
    }

    #[test]
    fn remove_ssh_config_at_removes_only_target_instance() {
        let dir = crate::test_support::private_tempdir().expect("tempdir");
        let path = dir.path().join("config");
        let inst = temp_instance(dir.path()); // host coop-test
        let original = "\
# coop START coop-test\n\
Host coop-test\n\
    HostName 172.16.0.2\n\
# coop END\n\
# coop START coop-other\n\
Host coop-other\n\
    HostName 172.16.0.3\n\
# coop END\n";
        std::fs::write(&path, original).expect("write config");

        remove_ssh_config_at(&path, &inst).expect("remove one");

        let rewritten = std::fs::read_to_string(&path).expect("read back");
        assert!(
            !rewritten.contains("coop-test"),
            "target instance block survived: {rewritten}"
        );
        assert!(
            rewritten.contains("# coop START coop-other"),
            "other instance block was dropped: {rewritten}"
        );
        assert!(
            rewritten.contains("HostName 172.16.0.3"),
            "other block body dropped: {rewritten}"
        );
    }

    #[test]
    fn remove_ssh_config_at_leaves_file_byte_identical_when_host_absent() {
        let dir = crate::test_support::private_tempdir().expect("tempdir");
        let path = dir.path().join("config");
        let inst = temp_instance(dir.path()); // host coop-test, absent below
        let original = "\
# coop START coop-other\n\
Host coop-other\n\
    HostName 172.16.0.3\n\
# coop END\n";
        std::fs::write(&path, original).expect("write config");

        remove_ssh_config_at(&path, &inst).expect("remove one");

        let rewritten = std::fs::read_to_string(&path).expect("read back");
        assert_eq!(
            rewritten, original,
            "removing an absent host must not rewrite the file"
        );
    }

    // ── transfer exclusion policy ────────────────────────────

    fn fake_ssh_target() -> SshTarget {
        use crate::backend::{Hostname, SshUser};
        SshTarget::tcp(
            Hostname::new("127.0.0.1").expect("valid host"),
            std::num::NonZeroU16::new(2222).unwrap(),
            SshUser::new("ubuntu").expect("valid user"),
            PathBuf::from("/tmp/key"),
            crate::config::SshHostToolsConfig::default(),
        )
    }

    #[test]
    fn default_excludes_omit_git() {
        // Host-to-guest transfers include Git metadata by default so agents
        // receive repository history. Pulls enforce their stricter policy at
        // the direction-specific call sites.
        assert!(
            !DEFAULT_EXCLUDES.iter().any(|e| e.contains(".git")),
            "DEFAULT_EXCLUDES must not contain a .git pattern; got {DEFAULT_EXCLUDES:?}"
        );
        assert_eq!(ascii_case_glob(".git"), ".[gG][iI][tT]");
    }

    proptest! {
        /// Both push modes include the default exclusions and select a Git
        /// rule before the per-directory `.gitignore` merge.
        #[test]
        fn rsync_base_args_membership_and_git_filter_ordering(exclude_local_config in any::<bool>()) {
            let filters = PushFilters::from_flag(exclude_local_config);
            let args = rsync_base_args(&fake_ssh_target(), TransferFilters::Push(filters)).unwrap();

            for exc in DEFAULT_EXCLUDES {
                let needle = format!("--exclude={exc}");
                prop_assert!(
                    args.iter().any(|a| a == &needle),
                    "missing default exclude {needle:?}: {args:?}"
                );
            }

            let has_protect = args.iter().any(|a| a == "--filter=+ /.git/***");
            let has_git_exclude = args
                .iter()
                .any(|a| a == "--exclude=.[gG][iI][tT]");
            // Exactly one git rule, selected by the flag.
            prop_assert_eq!(has_protect, !exclude_local_config);
            prop_assert_eq!(has_git_exclude, exclude_local_config);

            let gitignore_idx = args
                .iter()
                .position(|a| a == "--filter=:- .gitignore")
                .expect("expected .gitignore merge filter");
            let git_rule_idx = args
                .iter()
                .position(|a| {
                    a == "--filter=+ /.git/***" || a == "--exclude=.[gG][iI][tT]"
                })
                .expect("expected a git rule");
            prop_assert!(
                git_rule_idx < gitignore_idx,
                "git rule must precede the .gitignore merge: {:?}",
                args
            );
        }
    }

    #[test]
    fn pull_transports_apply_common_exclusions() {
        let target = fake_ssh_target();
        let rsync_args = rsync_pull_args(&target).unwrap();
        let broad_push = rsync_base_args(
            &target,
            TransferFilters::Push(PushFilters::ExcludeLocalConfig),
        )
        .unwrap();
        assert_eq!(broad_push, rsync_args);
        assert_eq!(ascii_case_glob(".claude"), ".[cC][lL][aA][uU][dD][eE]");
        let excludes = pull_excludes();
        assert!(excludes.iter().any(|pattern| pattern == ".[gG][iI][tT]"));
        assert!(
            excludes
                .iter()
                .any(|pattern| pattern == ".[vV][sS][cC][oO][dD][eE]")
        );
        assert!(!rsync_args.iter().any(|arg| arg == "--filter=+ /.git/***"));
        let gitignore_idx = rsync_args
            .iter()
            .position(|arg| arg == "--filter=:- .gitignore")
            .unwrap();
        for exclude in &excludes {
            let index = rsync_args
                .iter()
                .position(|arg| arg == &format!("--exclude={exclude}"))
                .unwrap();
            assert!(index < gitignore_idx, "{rsync_args:?}");
        }

        let staged_args =
            install_staged_pull_args(Path::new("/pull-staging"), Path::new("/host/workspace"))
                .unwrap();
        for exclude in &excludes {
            let rule = OsString::from(format!("--exclude={exclude}"));
            assert!(staged_args.contains(&rule), "{staged_args:?}");
        }
    }

    #[test]
    fn pull_receive_excludes_named_entries_from_staging() {
        let temp = crate::test_support::private_tempdir().unwrap();
        let source = temp.path().join("source");
        let staging = temp.path().join("staging");
        let dest = temp.path().join("dest");
        fs::create_dir_all(source.join("nested/.GiT")).unwrap();
        fs::create_dir_all(source.join("nested/.GiT/.GiT")).unwrap();
        fs::create_dir_all(source.join("nested/.HG")).unwrap();
        fs::create_dir_all(source.join("nested/.ClAuDe")).unwrap();
        fs::create_dir_all(source.join("nested/payload")).unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(source.join("nested/.GiT/config"), "guest-controlled\n").unwrap();
        fs::write(source.join("nested/.GiT/.GiT/leaf"), "guest-controlled\n").unwrap();
        fs::write(source.join("nested/.HG/hgrc"), "guest-controlled\n").unwrap();
        fs::write(source.join("nested/.ClAuDe/settings.json"), "{}\n").unwrap();
        fs::write(source.join("nested/payload/settings.json"), "{}\n").unwrap();
        std::os::unix::fs::symlink("payload", source.join("nested/.VSCode")).unwrap();
        fs::write(source.join("nested/file.txt"), "worktree\n").unwrap();

        let target = fake_ssh_target();
        let filters = rsync_pull_args(&target).unwrap();
        let mut rsync = target.rsync_command().unwrap();
        rsync.arg("-a");
        for filter in filters
            .iter()
            .filter(|arg| arg.starts_with("--filter=") || arg.starts_with("--exclude="))
        {
            rsync.arg(filter);
        }
        let status = rsync
            .arg(format!("{}/", source.display()))
            .arg(format!("{}/", staging.display()))
            .status()
            .unwrap();
        assert!(status.success());
        assert!(!staging.join("nested/.GiT").exists());
        assert!(!staging.join("nested/.HG").exists());
        assert!(!staging.join("nested/.ClAuDe").exists());
        assert!(
            fs::symlink_metadata(staging.join("nested/.VSCode"))
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        );
        assert_eq!(
            fs::read_to_string(staging.join("nested/file.txt")).unwrap(),
            "worktree\n"
        );

        let status = target
            .rsync_command()
            .unwrap()
            .args(install_staged_pull_args(&staging, &dest).unwrap())
            .status()
            .unwrap();
        assert!(status.success());
        assert!(
            fs::symlink_metadata(dest.join("nested/.VSCode"))
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        );
        assert!(dest.join("nested/payload/settings.json").is_file());
    }

    #[test]
    fn rsync_pull_reports_truncated_exclusions_and_copies_kept_file() {
        let temp = crate::host_tool::trusted_test_tempdir();
        let source = temp.path().join("source");
        let dest = temp.path().join("dest");
        let excluded = source.join("nested/node_modules");
        fs::create_dir_all(&excluded).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(source.join("nested/keep.txt"), "worktree\n").unwrap();
        for index in 0..12 {
            fs::write(excluded.join(format!("entry-{index:02}")), "excluded\n").unwrap();
        }

        let target = fake_ssh_target();
        let rsync = target.rsync_command().unwrap();
        let rsync_path = Path::new(rsync.get_program());
        let ssh = temp.path().join("ssh");
        fs::write(
            &ssh,
            format!(
                "#!/bin/sh\n\
                 while [ \"$#\" -gt 0 ]; do\n\
                     case \"$1\" in\n\
                         rsync) shift; exec {} \"$@\" ;;\n\
                         *'command -v rsync'*) exit 0 ;;\n\
                     esac\n\
                     shift\n\
                 done\n\
                 exit 1\n",
                crate::shell::shell_escape(rsync_path.to_str().unwrap()),
            ),
        )
        .unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
        let target = target.with_host_tools(
            crate::config::SshHostToolsConfig::with_exact_paths(Some(&ssh), None, None).unwrap(),
        );
        let operation = test_pull_operation(temp.path());
        let guest_path = GuestPath::absolute(source.to_str().unwrap()).unwrap();

        let (result, logs) = capture_warn(|| rsync_pull(&target, &guest_path, &dest, &operation));

        result.unwrap();
        assert_eq!(
            fs::read_to_string(dest.join("nested/keep.txt")).unwrap(),
            "worktree\n"
        );
        assert!(!dest.join("nested/node_modules").exists());
        assert_eq!(logs.matches("Pull skipped ").count(), 1, "{logs}");
        assert!(logs.contains("Pull skipped nested/node_modules"), "{logs}");
        assert_eq!(logs.matches("nested/node_modules/entry-").count(), 10);
        assert!(
            logs.contains("Showing the first 10 of 12 skipped entries."),
            "{logs}"
        );
    }

    #[test]
    fn skipped_pull_report_caps_groups_but_counts_every_omitted_path() {
        let received = b"coop-pull-entry:keep.txt\n";
        let mut offered = String::from("coop-pull-entry:keep.txt\n");
        for index in 0..20 {
            writeln!(offered, "coop-pull-entry:root-{index:02}/").unwrap();
        }
        offered.push_str("coop-pull-entry:root-00/child\n");
        let ((), logs) = capture_warn(|| report_uncopied_pull_paths(offered.as_bytes(), received));
        assert_eq!(logs.matches("Pull skipped root-").count(), 20, "{logs}");
        assert!(logs.contains("  root-00/child"), "{logs}");
        assert!(!logs.contains("paths in total"), "{logs}");

        offered.push_str("coop-pull-entry:root-20/\ncoop-pull-entry:root-20/child\n");
        let ((), logs) = capture_warn(|| report_uncopied_pull_paths(offered.as_bytes(), received));
        assert_eq!(logs.matches("Pull skipped root-").count(), 20, "{logs}");
        for index in 0..20 {
            assert!(
                logs.contains(&format!("Pull skipped root-{index:02}\n")),
                "{logs}"
            );
        }
        assert!(!logs.contains("root-20"), "{logs}");
        assert!(
            logs.contains("Showing the first 20 groups. Pull skipped 23 paths in total."),
            "{logs}"
        );
    }

    #[test]
    fn pull_staging_cleanup_repairs_guest_directory_modes_without_following_symlinks() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let parent = crate::test_support::private_tempdir().unwrap();
        let outside = crate::test_support::private_tempdir().unwrap();
        let operation = test_pull_operation(parent.path());
        let mut staging = operation.staging().unwrap();
        let staging_path = staging.path().unwrap().to_path_buf();
        let locked = staging.path().unwrap().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("guest-file"), "untrusted").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        symlink(outside.path(), staging.path().unwrap().join("outside-link")).unwrap();
        fs::set_permissions(outside.path(), fs::Permissions::from_mode(0o000)).unwrap();

        let result = staging.finish(Err(anyhow::anyhow!("receive failed")));

        assert_eq!(result.unwrap_err().to_string(), "receive failed");
        assert!(!staging_path.exists());
        assert_eq!(
            fs::symlink_metadata(outside.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o000,
            "cleanup must not follow a staged symlink"
        );
        fs::set_permissions(outside.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn pull_staging_path_is_a_stable_private_storage_sibling() {
        let temp = crate::test_support::private_tempdir().unwrap();
        let instances = temp.path().join("instances");
        let inst = temp_instance(&instances.join("test"));

        assert_eq!(
            pull_staging_path(&inst).unwrap(),
            temp.path().join("pull-staging/work")
        );
    }

    #[test]
    fn pull_staging_outer_directory_stays_private_under_permissive_umask() {
        use std::os::unix::fs::PermissionsExt as _;

        const CHILD: &str = "COOP_PULL_STAGING_PRIVATE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "workspace::tests::pull_staging_outer_directory_stays_private_under_permissive_umask",
                ])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        // SAFETY: only this isolated child test changes the process umask.
        unsafe {
            libc::umask(0);
        }
        let parent = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let operation = test_pull_operation(parent.path());
        let mut staging = operation.staging().unwrap();
        fs::set_permissions(staging.path().unwrap(), fs::Permissions::from_mode(0o777)).unwrap();

        let outer = parent.path().join("pull-staging/work");
        assert_eq!(
            fs::metadata(&outer).unwrap().permissions().mode() & 0o777,
            0o700,
            "guest-controlled modes below staging must not expose its outer boundary"
        );
        staging.finish(Ok(())).unwrap();
    }

    #[test]
    fn pull_staging_replaces_the_bounded_tree_left_by_an_interrupted_pull() {
        use std::os::unix::fs::PermissionsExt as _;

        let parent = crate::test_support::private_tempdir().unwrap();
        let root = parent.path().join("pull-staging/work");
        let stale = root.join("contents/locked");
        fs::create_dir_all(&stale).unwrap();
        fs::write(stale.join("guest-file"), "stale").unwrap();
        fs::set_permissions(&stale, fs::Permissions::from_mode(0o000)).unwrap();

        let operation = test_pull_operation(parent.path());
        let mut staging = operation.staging().unwrap();

        assert_eq!(staging.path().unwrap(), root.join("contents"));
        assert_eq!(fs::read_dir(staging.path().unwrap()).unwrap().count(), 0);
        staging.finish(Ok(())).unwrap();
        assert!(!root.exists());
    }

    #[test]
    fn pull_staging_cleanup_propagates_inspection_errors_other_than_missing() {
        let parent = crate::test_support::private_tempdir().unwrap();
        let non_directory = parent.path().join("file");
        fs::write(&non_directory, "not a directory").unwrap();

        let error = remove_staging_directory(&non_directory.join("child")).unwrap_err();

        assert!(
            format!("{error:#}").contains("Failed to inspect staging path"),
            "{error:#}"
        );
    }

    #[test]
    fn pull_rsync_writer_keeps_operation_lock_after_parent_guard_drops() {
        use std::os::unix::process::CommandExt as _;

        let parent = crate::test_support::private_tempdir().unwrap();
        let source = parent.path().join("source");
        let dest = parent.path().join("dest");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(source.join("large"), vec![0; 1024 * 1024]).unwrap();

        let operation = test_pull_operation(parent.path());
        let args = vec![
            "-a".to_string(),
            "--bwlimit=1".to_string(),
            format!("{}/", source.display()),
            format!("{}/", dest.display()),
        ];
        let mut command = locked_rsync_command(&fake_ssh_target(), &args, &operation).unwrap();
        command.stdout(Stdio::null()).stderr(Stdio::null());
        command.process_group(0);
        let mut child = command.spawn().unwrap();

        assert_writer_child_holds_pull_lock(
            operation,
            &mut child,
            &parent.path().join("pull-staging/.pull.operation.lock"),
        );
    }

    #[test]
    fn pull_staging_drop_is_a_cleanup_fallback() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let parent = crate::test_support::private_tempdir().unwrap();
        let outside = crate::test_support::private_tempdir().unwrap();
        let operation = test_pull_operation(parent.path());
        let staging_path = {
            let staging = operation.staging().unwrap();
            let staging_path = staging.path().unwrap().to_path_buf();
            let locked = staging.path().unwrap().join("locked");
            fs::create_dir(&locked).unwrap();
            fs::write(locked.join("guest-file"), "untrusted").unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            symlink(outside.path(), staging.path().unwrap().join("outside-link")).unwrap();
            fs::set_permissions(outside.path(), fs::Permissions::from_mode(0o000)).unwrap();
            staging_path
        };

        assert!(!staging_path.exists());
        assert_eq!(
            fs::symlink_metadata(outside.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o000,
            "drop cleanup must not follow a staged symlink"
        );
        fs::set_permissions(outside.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn rsync_pull_stages_a_malicious_sender_before_installation() {
        use std::os::unix::fs::PermissionsExt as _;

        const ROOT_ENV: &str = "COOP_TEST_RSYNC_PULL_STAGING_ROOT";
        const REAL_RSYNC_ENV: &str = "COOP_TEST_RSYNC_PULL_REAL_RSYNC";

        let Ok(root) = std::env::var(ROOT_ENV) else {
            let temp = crate::host_tool::trusted_test_tempdir();
            let dest = temp.path().join("dest");
            let bin = temp.path().join("bin");
            let staging_parent = temp.path().join("pull-tmp");
            crate::test_support::create_private_dir_all(dest.join(".git")).unwrap();
            crate::test_support::create_private_dir_all(&bin).unwrap();
            crate::test_support::create_private_dir_all(&staging_parent).unwrap();
            fs::write(dest.join(".git/config"), "host-owned\n").unwrap();

            let real_rsync = Command::new("sh")
                .args(["-c", "command -v rsync"])
                .output()
                .unwrap();
            assert!(real_rsync.status.success());
            let real_rsync = String::from_utf8(real_rsync.stdout).unwrap();
            let real_rsync = crate::shell::shell_escape(real_rsync.trim());

            let ssh = bin.join("ssh");
            fs::write(&ssh, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
            let rsync = bin.join("rsync");
            fs::write(
                &rsync,
                format!(
                    "#!/bin/sh\n\
                 case \"$*\" in\n\
                   *:/workspace/*)\n\
                     for last do :; done\n\
                     mkdir -p \"$last/.git\"\n\
                     printf 'guest-controlled\\n' > \"$last/.git/config\"\n\
                     printf 'worktree\\n' > \"$last/workspace-file\"\n\
                     ;;\n\
                   *) exec {real_rsync} \"$@\" ;;\n\
                 esac\n"
                ),
            )
            .unwrap();
            fs::set_permissions(&rsync, fs::Permissions::from_mode(0o755)).unwrap();
            let path = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "workspace::tests::rsync_pull_stages_a_malicious_sender_before_installation",
                ])
                .env(ROOT_ENV, temp.path())
                .env(REAL_RSYNC_ENV, "/unused-explicit-environment-sentinel")
                .env("TMPDIR", &staging_parent)
                .env("PATH", path)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        };

        let root = PathBuf::from(root);
        let dest = root.join("dest");
        let staging = root.join("pull-tmp/staging");
        let operation = PullOperation::new(staging.clone()).unwrap();
        let target = fake_ssh_target().with_host_tools(
            crate::config::SshHostToolsConfig::with_exact_paths(
                Some(&root.join("bin/ssh")),
                None,
                Some(&root.join("bin/rsync")),
            )
            .unwrap(),
        );
        rsync_pull(
            &target,
            &GuestPath::absolute("/workspace").unwrap(),
            &dest,
            &operation,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(dest.join("workspace-file")).unwrap(),
            "worktree\n"
        );
        assert_eq!(
            fs::read_to_string(dest.join(".git/config")).unwrap(),
            "host-owned\n"
        );
        assert!(!staging.exists());
    }

    #[test]
    fn staged_pull_best_effort_filter_leaves_common_host_git_path_untouched() {
        let temp = crate::test_support::private_tempdir().unwrap();
        let staging = temp.path().join("staging");
        let dest = temp.path().join("dest");
        fs::create_dir_all(staging.join(".GiT")).unwrap();
        fs::create_dir_all(dest.join(".git")).unwrap();
        fs::write(staging.join("workspace-file"), "worktree\n").unwrap();
        fs::write(staging.join(".GiT/config"), "guest-controlled\n").unwrap();
        fs::write(dest.join(".git/config"), "host-owned\n").unwrap();

        let operation = PullOperation::new(temp.path().join("pull-operation/test")).unwrap();
        install_staged_pull(&fake_ssh_target(), &staging, &dest, &operation).unwrap();

        assert_eq!(
            fs::read_to_string(dest.join("workspace-file")).unwrap(),
            "worktree\n"
        );
        assert_eq!(
            fs::read_to_string(dest.join(".git/config")).unwrap(),
            "host-owned\n"
        );
    }

    #[test]
    fn staged_pull_skips_embedded_git_repository() {
        let temp = crate::test_support::private_tempdir().unwrap();
        let staging = temp.path().join("staging");
        let dest = temp.path().join("dest");
        let repo = staging.join("nested/cache");
        fs::create_dir_all(repo.join("objects")).unwrap();
        fs::create_dir_all(repo.join("refs")).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(staging.join("safe.txt"), "safe\n").unwrap();
        fs::write(staging.join("nested/sibling.txt"), "sibling\n").unwrap();
        fs::write(repo.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(
            repo.join("config"),
            "[core]\n\tbare = false\n\tworktree = ..\n\tfsmonitor = ./payload\n",
        )
        .unwrap();

        let operation = PullOperation::new(temp.path().join("pull-operation/test")).unwrap();
        install_staged_pull(&fake_ssh_target(), &staging, &dest, &operation).unwrap();
        assert!(!dest.join("nested/cache").exists());
        assert_eq!(fs::read_to_string(dest.join("safe.txt")).unwrap(), "safe\n");
        assert_eq!(
            fs::read_to_string(dest.join("nested/sibling.txt")).unwrap(),
            "sibling\n"
        );
    }

    #[test]
    fn staged_pull_skips_repository_assembled_with_destination() {
        let temp = crate::test_support::private_tempdir().unwrap();
        let staging = temp.path().join("staging");
        let dest = temp.path().join("dest");
        fs::create_dir_all(staging.join("cache/objects")).unwrap();
        fs::create_dir_all(staging.join("cache/refs")).unwrap();
        fs::create_dir_all(dest.join("cache")).unwrap();
        fs::write(staging.join("safe.txt"), "safe\n").unwrap();
        fs::write(dest.join("cache/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(
            staging.join("cache/config"),
            "[core]\n\tfsmonitor = ./payload\n",
        )
        .unwrap();

        let operation = PullOperation::new(temp.path().join("pull-operation/test")).unwrap();
        install_staged_pull(&fake_ssh_target(), &staging, &dest, &operation).unwrap();
        assert!(!dest.join("cache/config").exists());
        assert_eq!(fs::read_to_string(dest.join("safe.txt")).unwrap(), "safe\n");
    }

    #[test]
    fn staged_pull_checks_symlinked_destination() {
        use std::os::unix::fs::symlink;

        let temp = crate::test_support::private_tempdir().unwrap();
        let staging = temp.path().join("staging");
        let actual_dest = temp.path().join("actual-dest");
        let dest = temp.path().join("dest-link");
        fs::create_dir_all(staging.join("objects")).unwrap();
        fs::create_dir_all(staging.join("refs")).unwrap();
        fs::create_dir_all(&actual_dest).unwrap();
        fs::write(actual_dest.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        symlink(&actual_dest, &dest).unwrap();

        let operation = PullOperation::new(temp.path().join("pull-operation/test")).unwrap();
        install_staged_pull(&fake_ssh_target(), &staging, &dest, &operation).unwrap();
        assert!(!actual_dest.join("refs").exists());
    }

    #[test]
    fn staged_pull_skips_all_files_when_destination_root_is_git_shaped() {
        let temp = crate::test_support::private_tempdir().unwrap();
        let staging = temp.path().join("staging");
        let dest = temp.path().join("dest");
        fs::create_dir_all(staging.join("objects")).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(staging.join("safe.txt"), "safe\n").unwrap();

        let operation = PullOperation::new(temp.path().join("pull-operation/test")).unwrap();
        install_staged_pull(&fake_ssh_target(), &staging, &dest, &operation).unwrap();
        assert!(!dest.join("safe.txt").exists());
        assert!(!dest.join("objects").exists());
    }

    #[test]
    fn staged_pull_escapes_guest_names_in_destination_errors() {
        let temp = crate::test_support::private_tempdir().unwrap();
        let staging = temp.path().join("staging");
        let dest = temp.path().join("dest");
        let name = "guest\nname";
        fs::create_dir_all(staging.join(name)).unwrap();
        fs::create_dir(&dest).unwrap();
        // A self-referential destination link makes metadata fail even when run as root.
        std::os::unix::fs::symlink(name, dest.join(name)).unwrap();

        let operation = test_pull_operation(temp.path());
        let error =
            install_staged_pull(&fake_ssh_target(), &staging, &dest, &operation).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains(r"guest\x0Aname"), "{message:?}");
        assert!(!message.contains(name), "{message:?}");
    }

    #[test]
    fn skipped_pull_paths_escape_terminal_controls() {
        assert_eq!(
            escape_untrusted_pull_path(b"nested/\x1b[31m.git\n"),
            "nested/\\x1B\\x5B31m.git\\x0A"
        );
    }

    #[test]
    fn pull_destination_requires_force_based_only_on_directory_contents() {
        let temp = crate::test_support::private_tempdir().unwrap();
        let missing = temp.path().join("missing");
        let empty = temp.path().join("empty");
        let nonempty = temp.path().join("nonempty");
        let not_directory = temp.path().join("not-directory");
        fs::create_dir(&empty).unwrap();
        fs::create_dir(&nonempty).unwrap();
        fs::write(nonempty.join("guest-controlled"), "data").unwrap();
        fs::write(&not_directory, "data").unwrap();

        assert!(!pull_destination_is_nonempty(&missing).unwrap());
        assert!(!pull_destination_is_nonempty(&empty).unwrap());
        assert!(pull_destination_is_nonempty(&nonempty).unwrap());
        assert!(pull_destination_is_nonempty(&not_directory).is_err());
    }

    #[test]
    fn pull_warning_states_the_actual_trust_boundary() {
        assert!(PULL_UNTRUSTED_WARNING.contains("untrusted guest"));
        assert!(PULL_UNTRUSTED_WARNING.contains("potentially malicious"));
        assert!(PULL_UNTRUSTED_WARNING.contains("best effort"));
        assert!(PULL_UNTRUSTED_WARNING.contains("not a security boundary"));
    }

    // ── WorkspaceState serialization ──────────────────────────

    #[test]
    fn try_load_rejects_relative_guest_path() {
        // A hand-edited or pre-migration workspace.json with a relative
        // guest_path must be rejected at load — `GuestPath`'s transparent
        // deserialize would otherwise accept it and let it flow into the
        // remote shell commands that interpolate the path.
        let dir = crate::test_support::private_tempdir().expect("tempdir");
        let inst = temp_instance(dir.path());
        fs::write(
            inst.workspace_state_path(),
            r#"{"guest_path": "relative/dir", "source": {"kind": "workspace", "host_path": "/h"}}"#,
        )
        .expect("write");

        let err =
            WorkspaceState::try_load(&inst).expect_err("relative guest_path must be rejected");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("absolute"),
            "expected absolute-path error: {msg}"
        );
    }

    #[test]
    fn try_load_legacy_shape_emits_migration_hint() {
        // The pre-#147 flat shape no longer parses; the error context
        // points the user at the remediation.
        let dir = crate::test_support::private_tempdir().expect("tempdir");
        let inst = temp_instance(dir.path());
        fs::write(
            inst.workspace_state_path(),
            r#"{
                "host_path": "/legacy/project",
                "guest_path": "/workspace",
                "source": "workspace"
            }"#,
        )
        .expect("write");

        let err = WorkspaceState::try_load(&inst).expect_err("legacy shape must error");
        let msg = format!("{err:#}");
        assert!(msg.contains("pre-#147"), "expected migration hint: {msg}");
        assert!(
            msg.contains("coop start") || msg.contains("coop destroy"),
            "expected remediation pointer: {msg}"
        );
    }

    #[test]
    fn git_repo_source_persists_url_as_bare_string() {
        // The on-disk format must not change when the url field became a
        // `GitRepoUrl` newtype: it must still serialize as the tagged
        // enum with a bare `url` string, and a file written in that exact
        // shape must still load.
        let state = WorkspaceState {
            guest_path: GuestPath::absolute(GUEST_WORKSPACE).unwrap(),
            source: WorkspaceSource::GitRepo {
                url: crate::github_repo::GitRepoUrl::new("https://github.com/x/y.git"),
            },
        };
        let value: serde_json::Value = serde_json::to_value(&state).expect("serialize to value");
        assert_eq!(value["source"]["kind"], "git_repo");
        assert_eq!(value["source"]["url"], "https://github.com/x/y.git");

        let from_disk: WorkspaceState = serde_json::from_str(&format!(
            r#"{{"guest_path": "{GUEST_WORKSPACE}", "source": {{"kind": "git_repo", "url": "https://github.com/x/y.git"}}}}"#
        ))
        .expect("load on-disk shape");
        assert!(matches!(
            from_disk.source,
            WorkspaceSource::GitRepo { ref url } if url.as_str() == "https://github.com/x/y.git"
        ));
    }
}
