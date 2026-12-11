//! `coop` library crate.
//!
//! Owns every module declaration and the CLI dispatch (`run`). The binary
//! (`src/main.rs`) is a thin shim that calls [`run`]. Splitting the crate this
//! way lets fuzz targets and integration tests depend on `coop` directly
//! (e.g. `coop::config::CoopConfig`) instead of `#[path]`-including modules.

mod agent_boot_state;
mod agents;
mod backend;
mod cmd;
mod codex_token;
mod commands;
mod completions;
pub mod config;
mod creation_hooks;
mod firecracker_install;
#[cfg_attr(target_os = "macos", expect(dead_code, reason = "Firecracker-only"))]
mod firecracker_jail;
#[cfg(target_os = "linux")]
mod firecracker_runtime;
#[cfg_attr(target_os = "macos", expect(dead_code, reason = "Firecracker-only"))]
mod firecracker_service;
mod fs_util;
mod github_assignment;
mod github_pat;
pub mod github_repo;
mod github_submodules;
mod guest;
mod guest_env_state;
pub mod guest_files;
mod host_tool;
mod instance_name;
mod model_apply;
mod model_state;
mod naming;
mod openssh;
mod pat_prompt;
mod paths;
mod port_forward;
mod private_storage;
#[cfg(target_os = "linux")]
mod privileged_disk;
mod process_output;
mod proxy;
mod proxy_state;
mod remote_command;
mod restore_intent;
mod secret_store;
mod sha256_hash;
// Lima is an interactive CLI workflow — stderr output is intentional user communication.
#[cfg(any(target_os = "macos", test))]
#[expect(
    clippy::print_stderr,
    reason = "lima setup is interactive CLI — stderr is user communication"
)]
mod lima;
#[cfg_attr(target_os = "macos", expect(dead_code, reason = "Firecracker-only"))]
mod network;
mod prompt;
mod signal;
// Setup is an interactive CLI workflow — stderr output is intentional user communication.
mod disk_growth;
#[cfg_attr(
    target_os = "macos",
    expect(dead_code, reason = "Firecracker setup functions unused on macOS")
)]
#[expect(
    clippy::print_stderr,
    reason = "setup is interactive CLI — stderr is user communication"
)]
mod setup;
mod setup_tool;
mod shell;
mod ssh;
pub use ssh::SshExit;
#[cfg(test)]
mod test_support;
mod update;
mod update_policy;
#[cfg_attr(target_os = "macos", expect(dead_code, reason = "Firecracker-only"))]
mod vm;
mod vsock_proxy;
mod web_editor;
mod workspace;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use clap_complete::engine::ArgValueCandidates;

use backend::VmBackend as _;
use commands::{
    Agent, AgentKind, AgentSelection, ProfileImageTarget, ProjectTransport, ReprovisionOpts,
    ResizeOpts, RestoreMode, RestoreOpts, StartOpts, UninstallOpts, UpOpts, UpRuntimeOpts,
    apply_runtime_guest_env, apply_vm_overrides, cmd_agent_status, cmd_agent_update, cmd_commit,
    cmd_destroy, cmd_exec, cmd_github, cmd_images, cmd_init, cmd_list, cmd_model, cmd_network,
    cmd_profiles, cmd_proxy, cmd_resize, cmd_restore, cmd_shell, cmd_start, cmd_status, cmd_stop,
    cmd_uninstall, cmd_up, cmd_validate, codex_launch_args, grok_launch_args, open_agent_session,
    preflight_start_target, prepend_binary, resolve_running,
};

#[derive(Parser)]
#[command(name = "coop", version = env!("COOP_VERSION_STR"))]
#[command(about = "Isolated VM environment for running Claude Code, Codex, and Grok Build")]
pub(crate) struct Cli {
    /// Path to coop config file
    #[arg(long, default_value_os_t = config::CoopConfig::default_path())]
    config: PathBuf,

    /// Increase verbosity
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Internal OpenSSH `ProxyCommand` for Firecracker vsock.
    #[command(name = "__vsock-proxy", hide = true)]
    VsockProxy {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        port: std::num::NonZeroU32,
    },
    /// Internal privileged Firecracker socket liveness probe.
    #[cfg(target_os = "linux")]
    #[command(name = "__probe-firecracker-socket", hide = true)]
    ProbeFirecrackerSocket { path: PathBuf },
    /// Internal descriptor-bound operations on Firecracker disk images.
    #[cfg(target_os = "linux")]
    #[command(name = "__disk-op", hide = true)]
    DiskOp {
        operation: String,
        root: PathBuf,
        path: PathBuf,
        argument: Option<String>,
    },
    /// Internal privileged helper for a mounted Firecracker rootfs.
    #[cfg(target_os = "linux")]
    #[command(name = "__patch-guest-network", hide = true)]
    PatchGuestNetwork {
        mount: PathBuf,
        #[arg(value_parser = instance_name::GuestHostname::parse)]
        hostname: instance_name::GuestHostname,
        ip: std::net::Ipv4Addr,
    },
    /// Internal privileged repair for a committed Firecracker rootfs.
    #[cfg(target_os = "linux")]
    #[command(name = "__patch-guest-vsock-listener", hide = true)]
    PatchGuestVsockListener { mount: PathBuf },

    /// Ensure an environment for a project directory exists and is running.
    ///
    /// Re-runnable: if an instance already exists for DIR it is reused
    /// (running) or restarted (stopped) instead of being recreated.
    Up {
        /// Project directory (default: current directory)
        dir: Option<String>,
        /// Instance name to use when creating the project environment
        #[arg(long, value_parser = config::InstanceName::new)]
        name: Option<config::InstanceName>,
        /// Create a separate named instance even when DIR already has one
        #[arg(long, requires = "name")]
        new_instance: bool,
        /// Copy/sync DIR into the guest as /workspace (default)
        #[arg(long, conflicts_with = "mount")]
        copy: bool,
        /// Mount DIR at /workspace instead of using --copy
        #[arg(long)]
        mount: bool,
        /// Additional host directory to mount into the guest (`HOST_PATH[:GUEST_PATH]`, repeatable)
        #[arg(long, value_parser = config::Mount::parse)]
        extra_mount: Vec<config::Mount>,
        /// Clone a git repository into /workspace instead of copying a local project directory
        #[arg(long, conflicts_with_all = ["dir", "copy", "mount"])]
        git_repo: Option<String>,
        /// Bind this stored PAT entry to a newly created VM before its first clone
        #[arg(long, value_parser = github_repo::RepoSlug::parse_cli, conflicts_with = "no_github")]
        pat_entry: Option<github_repo::RepoSlug>,
        /// Number of vCPUs (overrides config when creating a new instance)
        #[arg(long)]
        vcpus: Option<u8>,
        /// Memory in MiB, bare or with MiB suffix (overrides config for a new instance)
        #[arg(long, value_parser = config::VmMemory::parse_cli)]
        mem: Option<config::VmMemory>,
        /// Instance disk in GiB: bare, G/g, or GiB (new instances only)
        #[arg(long, value_parser = config::GiB::parse_cli)]
        disk: Option<config::GiB>,
        /// Skip injecting Claude Code, Codex, and Grok Build credentials/config into the VM
        #[arg(long, alias = "no-claude")]
        no_agents: bool,
        /// Use github = "off" for this invocation and skip the GitHub PAT prompt
        #[arg(long)]
        no_github: bool,
        /// Named image to use when creating a new instance (default: "default")
        #[arg(
            long,
            value_parser = config::ImageName::new,
            add = ArgValueCandidates::new(completions::image_candidates),
        )]
        image: Option<config::ImageName>,
        /// Build or reuse a profile-derived image when creating a new instance
        #[arg(
            long,
            value_delimiter = ',',
            add = ArgValueCandidates::new(completions::profile_candidates),
        )]
        profile: Vec<String>,
        /// Skip common VCS metadata and project-local tool settings when copying/syncing
        #[arg(long)]
        exclude_local_config: bool,
        #[arg(long, hide = true)]
        exclude_git: bool,
        /// Suppress the interactive VM PAT binding prompt; keep an existing binding
        #[arg(long)]
        no_prompt: bool,
        /// Forward a guest port to the host (`GUEST[:HOST]`, repeatable).
        #[arg(long, value_parser = config::PortForward::parse)]
        forward_port: Vec<config::PortForward>,
        /// Shell command to run inside the guest after boot (overrides
        /// `post_start` from `config.toml`). Failure is logged but does
        /// not fail the start.
        #[arg(long, value_name = "CMD")]
        post_start: Option<String>,
        /// Literal env var to set in the guest (`KEY=VALUE`, repeatable).
        /// Overrides `guest_env` entries from config and any forwarded
        /// values with the same name.
        #[arg(long = "env", value_name = "KEY=VALUE")]
        guest_env: Vec<String>,
    },
    /// Check prerequisites and prepare a VM image for this platform
    Setup {
        /// Skip confirmation prompts (accept all)
        #[arg(short = 'y', long)]
        yes: bool,
        /// Number of vCPUs (overrides config)
        #[arg(long)]
        vcpus: Option<u8>,
        /// Memory in MiB, bare or with MiB suffix (overrides config)
        #[arg(long, value_parser = config::VmMemory::parse_cli)]
        mem: Option<config::VmMemory>,
        /// Force rebuild of template rootfs
        #[arg(long)]
        rebuild: bool,
        /// Coding agents to install (repeatable; default: all on new images).
        #[arg(long = "agent", value_enum)]
        agent: Vec<agents::AgentId>,
        /// Install profiles (comma-separated: python,node,c,fuzz,rust,go)
        #[arg(
            long,
            value_delimiter = ',',
            add = ArgValueCandidates::new(completions::profile_candidates),
        )]
        profile: Vec<String>,
        /// Extra apt packages to install (comma-separated; Linux/Firecracker only)
        #[arg(long, value_delimiter = ',')]
        extra_packages: Vec<String>,
        /// Path to a post-install script to run in the chroot (Linux/Firecracker only)
        #[arg(long)]
        post_install: Option<String>,
        /// Template rootfs size in GiB: bare, G/g, or GiB (default: 8)
        #[arg(long, value_parser = config::GiB::parse_cli)]
        template_size: Option<config::GiB>,
        /// Named image to build (default: "default")
        #[arg(
            long,
            default_value = config::DEFAULT_IMAGE,
            value_parser = config::ImageName::new,
            add = ArgValueCandidates::new(completions::image_candidates),
        )]
        image: config::ImageName,
        /// Guest username to create in the image (default: "ubuntu").
        /// Baked into the image at setup time and immutable for its lifetime.
        #[arg(long, value_name = "NAME", value_parser = guest::GuestUser::parse)]
        guest_user: Option<guest::GuestUser>,
        /// Duration to wait for setup image build commands before timing
        /// out. Accepts seconds by default, or an `s`/`m`/`h` suffix
        /// (e.g. `90s`, `30m`, `2h`).
        #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
        builder_timeout: Option<Duration>,
    },
    /// Restart a stopped VM
    Start {
        /// Stopped instance name (optional only when exactly one stopped instance exists)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::stopped_instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// Project directory used to select an associated stopped instance
        #[arg(long)]
        workspace: Option<String>,
        /// Skip injecting Claude Code, Codex, and Grok Build credentials/config into the VM
        #[arg(long, alias = "no-claude")]
        no_agents: bool,
        /// Use github = "off" for this invocation and skip the GitHub PAT prompt
        #[arg(long)]
        no_github: bool,
        /// Forward a guest port to the host (`GUEST[:HOST]`, repeatable).
        /// `--forward-port 3000` forwards guest 3000 to host 3000;
        /// `--forward-port 3000:3001` forwards guest 3000 to host 3001.
        #[arg(long, value_parser = config::PortForward::parse)]
        forward_port: Vec<config::PortForward>,
        /// Suppress the interactive VM PAT binding prompt; keep an existing binding
        #[arg(long)]
        no_prompt: bool,
        /// Shell command to run inside the guest after boot (overrides
        /// `post_start` from `config.toml`). Failure is logged but does
        /// not fail the start.
        #[arg(long, value_name = "CMD")]
        post_start: Option<String>,
        /// Literal env var to set in the guest (`KEY=VALUE`, repeatable).
        /// Overrides `guest_env` entries from config and any forwarded
        /// values with the same name.
        #[arg(long = "env", value_name = "KEY=VALUE")]
        guest_env: Vec<String>,
    },
    /// Open an interactive shell in the VM (or run a command non-interactively)
    Shell {
        /// Instance name (required if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::running_instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// Command to run (non-interactive, no PTY)
        #[arg(allow_hyphen_values = true, last = true)]
        command: Vec<String>,
    },
    /// Launch Claude Code inside the VM (skips permissions by default)
    Claude {
        /// Instance name (required if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::running_instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// Prompt for permissions instead of skipping them
        #[arg(long)]
        ask: bool,
        /// Extra arguments passed to `claude`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Launch Codex inside the VM (bypasses the sandbox and approvals by default)
    Codex {
        /// Instance name (required if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::running_instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// Keep Codex's sandbox and approval prompts instead of bypassing them
        #[arg(long)]
        ask: bool,
        /// Extra arguments passed to `codex`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Launch Grok Build inside the VM (always-approve by default)
    Grok {
        /// Instance name (required if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::running_instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// Prompt for permissions instead of skipping them
        #[arg(long)]
        ask: bool,
        /// Extra arguments passed to `grok`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Gracefully stop the VM
    Stop {
        /// Instance name (required if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::instance_candidates),
        )]
        name: Option<config::InstanceName>,
    },
    /// Stop and clean up instance resources (keeps template)
    Destroy {
        /// Instance name (required if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// Destroy every instance and remove shared images, SSH keys, and backend data
        #[arg(long, conflicts_with = "name")]
        all: bool,
    },
    /// List instances by name, state, and network mode
    List {
        /// Emit machine-readable JSON instead of the text table
        #[arg(long)]
        json: bool,
    },
    /// Show VM status
    Status {
        /// Instance name (shows all if omitted)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// Emit machine-readable JSON instead of the text output
        #[arg(long)]
        json: bool,
    },
    /// Show or change a Firecracker VM's persisted network mode.
    Network {
        /// Instance name (required for mode changes or if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// Target mode; omit to show the selected mode
        #[arg(value_enum)]
        mode: Option<config::FirecrackerNetworkMode>,
        /// Stop a running VM, apply the mode, and start it again
        #[arg(long, requires = "mode")]
        restart: bool,
        /// Restart without agent bootstrap (allows a control-only isolated VM)
        #[arg(long, requires = "restart")]
        no_agents: bool,
    },
    /// Manage the coding agents installed inside a VM
    Agent {
        #[command(subcommand)]
        action: AgentAction,
    },
    /// Show or switch a VM's model backend (cloud vs. local)
    Model {
        /// Instance name (required if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// `local` to route at a host-side model, `remote` for cloud
        /// defaults; omit to show the current selection
        #[command(subcommand)]
        action: Option<ModelAction>,
    },
    /// Show VM console logs
    Logs {
        /// Instance name (required if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// Follow log output (requires a running VM)
        #[arg(short, long)]
        follow: bool,
    },
    /// Push local workspace into the running VM
    Push {
        /// Instance name (required if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::running_instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// Local directory to push (defaults to `workspace.json` `host_path`)
        #[arg(long)]
        dir: Option<String>,
        /// Overwrite guest changes without confirmation
        #[arg(long)]
        force: bool,
        /// Skip common VCS metadata and project-local tool settings in this transfer
        #[arg(long)]
        exclude_local_config: bool,
        #[arg(long, hide = true)]
        exclude_git: bool,
    },
    /// Pull the untrusted guest workspace to a local directory
    ///
    /// Pulled files may be malicious. Review them before executing them or
    /// interpreting them with Git, editors, build tools, or other host apps.
    Pull {
        /// Instance name (required if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::running_instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// Local directory to pull into (defaults to `workspace.json` `host_path`)
        #[arg(long)]
        dir: Option<String>,
        /// Allow pull into a non-empty destination, overwriting matching files
        #[arg(long)]
        force: bool,
    },
    /// Run a command in the VM and return its output (non-interactive)
    ///
    /// The command and its arguments must follow `--` to avoid conflicting
    /// with the optional instance name positional, e.g.
    /// `coop exec my-vm -- ls -la` or `coop exec -- ls -la`.
    Exec {
        /// Instance name (required if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::running_instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// Command and arguments to run (after `--`)
        #[arg(required = true, last = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Open a host editor over SSH, or a browser editor with --web
    Editor {
        /// Instance name (required if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// Remote path to open in the editor
        #[arg(long, default_value = "/workspace")]
        project: String,
        /// Editor to launch. Omitted: try VS Code first, then Zed
        #[arg(long)]
        editor: Option<workspace::EditorKind>,
        /// Remove the SSH config entry for this instance and exit
        #[arg(long)]
        clean: bool,
        /// Run code-server inside the VM and print a browser URL
        #[arg(long, conflicts_with_all = ["editor", "clean"])]
        web: bool,
        /// Browser editor's host loopback port (default: select a free port)
        #[arg(long, requires = "web")]
        port: Option<std::num::NonZeroU16>,
    },
    /// Install a `coop-<name>` SSH alias for ad-hoc ssh/scp/rsync
    SshConfig {
        /// Instance name (required if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// Remove the SSH config entry for this instance and exit
        #[arg(long)]
        clean: bool,
    },
    /// List or manage golden images
    Images {
        /// Delete a named image
        #[arg(
            long,
            value_parser = config::ImageName::new,
            add = ArgValueCandidates::new(completions::image_candidates),
        )]
        delete: Option<config::ImageName>,
        /// Emit machine-readable JSON instead of the text table
        #[arg(long)]
        json: bool,
    },
    /// Resize an instance's disk, memory, or vCPU count, preserving its running state
    #[command(group(clap::ArgGroup::new("resize_targets")
        .required(true)
        .multiple(true)
        .args(["size", "mem", "vcpus"])))]
    Resize {
        /// Instance name (required if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// New disk in GiB: absolute (150, 150G, 150GiB) or relative (+20, +20G, +20GiB)
        #[arg(long, value_parser = config::DiskSize::parse)]
        size: Option<config::DiskSize>,
        /// New memory in MiB, bare or with MiB suffix (minimum 128)
        #[arg(long, value_parser = config::VmMemory::parse_cli)]
        mem: Option<config::VmMemory>,
        /// New vCPU count
        #[arg(long)]
        vcpus: Option<std::num::NonZeroU8>,
        /// Leave the instance running after applying the change
        #[arg(long)]
        start: bool,
    },
    /// Save a stopped instance's filesystem as a reusable image
    Commit {
        /// Instance name (required if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// Name of the image to create
        #[arg(long, required = true, value_parser = config::ImageName::new)]
        image: config::ImageName,
        /// Overwrite an existing image with the same name
        #[arg(long)]
        force: bool,
    },
    /// Replace an instance's filesystem with an image's, in place
    ///
    /// Keeps the name, index, IP and workspace association; only the disk
    /// changes.
    ///
    /// Needs a stopped instance, and leaves it stopped: the `coop commit` loop.
    ///
    /// --reprovision instead runs the first-boot path and leaves it running.
    ///
    /// It also accepts a running instance, stopping it itself.
    ///
    /// Use it for a base image, where `coop start` leaves /workspace empty.
    ///
    /// See docs/commands.md for what --reprovision does not replay.
    Restore {
        /// Instance name (required if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// Image to restore from (--reprovision defaults to the recorded one)
        #[arg(
            long,
            required_unless_present = "reprovision",
            value_parser = config::ImageName::new,
            add = ArgValueCandidates::new(completions::image_candidates),
        )]
        image: Option<config::ImageName>,
        /// Provision the new disk as a first boot and leave the instance running
        #[arg(long)]
        reprovision: bool,
        /// Skip the --reprovision confirmation prompt (required off a TTY)
        #[arg(short = 'y', long, requires = "reprovision")]
        yes: bool,
        /// Skip injecting Claude Code, Codex, and Grok Build credentials/config into the VM
        #[arg(long, alias = "no-claude", requires = "reprovision")]
        no_agents: bool,
        /// Suppress the interactive prompt to set up a scoped GitHub PAT
        #[arg(long, requires = "reprovision")]
        no_prompt: bool,
    },
    /// List or inspect available profiles
    Profiles {
        #[command(subcommand)]
        action: Option<ProfilesAction>,
    },
    /// Manage GitHub PAT entries and VM assignments
    Github {
        #[command(subcommand)]
        action: GithubAction,
    },
    /// Manage the credential-injecting proxy
    Proxy {
        #[command(subcommand)]
        action: ProxyAction,
    },
    /// Validate configuration and check prerequisites
    Validate {
        /// Probe live state for each `[github.pat]` entry (talks to api.github.com)
        #[arg(long)]
        probe: bool,
    },
    /// Generate a starter config file at ~/.coop/config.toml
    Init,
    /// Replace the running coop binary with the latest GitHub release
    Update {
        /// Only check for an available update — do not download or install
        #[arg(long)]
        check: bool,
        /// Reinstall even if the current binary is already up to date
        #[arg(long)]
        force: bool,
        /// Install a specific version (e.g. `v0.3.2` or `0.3.2`)
        #[arg(long = "version", value_name = "VERSION")]
        target_version: Option<String>,
        /// Skip the interactive confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Remove the coop binary and (optionally) its data directories
    Uninstall {
        /// Skip interactive confirmation prompts (removes data unless --keep-data)
        #[arg(short = 'y', long)]
        yes: bool,
        /// Remove only the binary, keep ~/.coop and update-check state
        #[arg(long, conflicts_with = "purge")]
        keep_data: bool,
        /// Also remove data without prompting (pairs with --yes for CI)
        #[arg(long, conflicts_with = "keep_data")]
        purge: bool,
    },
    /// Print a shell completion script (run `coop completions --help` for setup)
    #[command(after_help = COMPLETIONS_AFTER_HELP)]
    Completions {
        /// Shell to generate completions for
        shell: clap_complete::Shell,
    },
}

const COMPLETIONS_AFTER_HELP: &str = "\
Examples:
  # bash — system-wide
  coop completions bash | sudo tee /etc/bash_completion.d/coop > /dev/null

  # bash — user
  coop completions bash > ~/.local/share/bash-completion/completions/coop

  # zsh — user (ensure dir is on $fpath; restart shell)
  coop completions zsh > ~/.zfunc/_coop

  # fish — user
  coop completions fish > ~/.config/fish/completions/coop.fish

All scripts include live instance / image / profile names. Regenerate saved
scripts after upgrading coop. Alternatively, generate them on shell startup:

  bash:  source /dev/stdin <<<\"$(coop completions bash)\"
  zsh:   source <(coop completions zsh)  # after compinit
  fish:  coop completions fish | source
";

#[derive(Subcommand)]
enum AgentAction {
    /// Update coding agent(s) to the latest version inside the VM.
    ///
    /// With no --agent selector, every agent included in the VM image is updated.
    /// The VM must be running.
    Update {
        /// Instance name (required if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::running_instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// Agent to update (repeatable; default: every agent in the VM image)
        #[arg(long, value_enum)]
        agent: Vec<Agent>,
    },
    /// Report installed and latest coding-agent versions without changing them.
    ///
    /// With no --agent selector, every agent included in the VM image is reported.
    /// The VM must be running.
    Status {
        /// Instance name (required if multiple instances exist)
        #[arg(
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::running_instance_candidates),
        )]
        name: Option<config::InstanceName>,
        /// Agent to report (repeatable; default: every agent in the VM image)
        #[arg(long, value_enum)]
        agent: Vec<Agent>,
    },
}

#[derive(Subcommand, Clone, Copy)]
enum ModelAction {
    /// Route this VM's agents at a host-side local model server
    Local,
    /// Restore cloud defaults (Anthropic / `OpenAI`)
    Remote,
}

impl From<ModelAction> for model_state::ModelMode {
    fn from(action: ModelAction) -> Self {
        match action {
            ModelAction::Local => model_state::ModelMode::Local,
            ModelAction::Remote => model_state::ModelMode::Remote,
        }
    }
}

#[derive(Subcommand)]
enum ProfilesAction {
    /// List all available profiles (builtin and custom)
    List {
        /// Emit machine-readable JSON instead of the text listing
        #[arg(long)]
        json: bool,
    },
    /// Show the full definition of a profile
    Show {
        /// Profile name to inspect
        #[arg(add = ArgValueCandidates::new(completions::profile_candidates))]
        name: String,
    },
}

#[derive(Subcommand)]
enum GithubAction {
    /// Select an existing stored PAT entry for subsequent VM sessions
    AssignPat {
        #[arg(
            long,
            value_name = "NAME",
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::instance_candidates)
        )]
        vm: config::InstanceName,
        /// Stored entry key, not the workspace or the token's permission scope
        #[arg(long, value_parser = github_repo::RepoSlug::parse_cli)]
        repo: github_repo::RepoSlug,
    },
    /// Remove only the VM association; keep the shared stored credential
    UnassignPat {
        #[arg(
            long,
            value_name = "NAME",
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::instance_candidates)
        )]
        vm: config::InstanceName,
    },
    /// Run the fine-grained PAT wizard for a repo
    SetupPat {
        /// Repo slug to scope to (auto-detected if omitted)
        #[arg(long, value_parser = github_repo::RepoSlug::parse_cli)]
        repo: Option<github_repo::RepoSlug>,
    },
    /// Re-run the wizard against an existing entry
    RotatePat {
        /// Repo slug to rotate
        #[arg(long, required = true, value_parser = github_repo::RepoSlug::parse_cli)]
        repo: github_repo::RepoSlug,
    },
    /// Print configured PAT entries and their validation state
    Status {
        /// Also show this VM's assigned entry and effective selection source
        #[arg(
            long,
            value_name = "NAME",
            value_parser = config::InstanceName::new,
            add = ArgValueCandidates::new(completions::instance_candidates)
        )]
        vm: Option<config::InstanceName>,
        /// Resolve each entry's `cmd:` invocation (may trigger Keychain /
        /// 1Password prompts) to confirm the secret store still serves it.
        #[arg(long)]
        probe: bool,
        /// Emit machine-readable JSON instead of the text report
        #[arg(long)]
        json: bool,
    },
    /// Remove a configured PAT entry and its stored secret
    ForgetPat {
        /// Repo slug whose entry should be removed
        #[arg(long, required = true, value_parser = github_repo::RepoSlug::parse_cli)]
        repo: github_repo::RepoSlug,
    },
}

#[derive(Subcommand)]
enum ProxyAction {
    /// Store a provider credential in a secret backend and wire it into
    /// `[proxy.<provider>]` (the default) or a per-VM override. Anthropic
    /// (Claude) is the default provider; pass `--openai` for Codex.
    Setup {
        /// Configure the `OpenAI` (Codex) upstream instead of Anthropic. `OpenAI`
        /// keys are always injected as `Authorization: Bearer`.
        #[arg(long, conflicts_with = "anthropic")]
        openai: bool,
        /// Configure the Anthropic (Claude) upstream (the default provider).
        #[arg(long)]
        anthropic: bool,
        /// Store the credential as a per-VM override for this instance instead
        /// of the global `[proxy.<provider>]` default.
        #[arg(
            long,
            value_name = "NAME",
            add = ArgValueCandidates::new(completions::instance_candidates)
        )]
        vm: Option<String>,
        /// Anthropic only: store an API key (`x-api-key`) instead of a Claude
        /// `setup-token`. Ignored for `--openai` (always Bearer).
        #[arg(long)]
        api_key: bool,
        /// `OpenAI` only: use a Codex-scoped workspace access token and its
        /// `ChatGPT` plan entitlements instead of a Platform API key.
        #[arg(long, requires = "openai", conflicts_with_all = ["api_key", "anthropic"])]
        codex_access_token: bool,
    },
    /// Show what each VM's agents resolve to (per-VM override → default → off),
    /// with credentials redacted.
    Status {
        /// Show the effective resolution for a single VM instead of all.
        #[arg(
            long,
            value_name = "NAME",
            add = ArgValueCandidates::new(completions::instance_candidates)
        )]
        vm: Option<String>,
    },
}

impl Commands {
    fn apply_github_override(&self, cfg: &mut config::CoopConfig) {
        if matches!(
            self,
            Self::Up {
                no_github: true,
                ..
            } | Self::Start {
                no_github: true,
                ..
            }
        ) {
            cfg.github_disabled = true;
            cfg.github = Some(config::GitHubAuth::Off);
            // Off alone is eligible for the PAT wizard, which can replace
            // cfg.github after writing a new credential to the config file.
            cfg.setup.prompt_for_pat = false;
        }
    }
}

fn init_tracing(verbosity: u8) {
    let filter = match verbosity {
        0 => "coop=info",
        1 => "coop=debug",
        _ => "coop=trace",
    };
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| filter.into()),
        )
        .init();
}

/// Returns true if the raw argv contains the deprecated `--no-claude`
/// alias. Clap rewrites the alias to `--no-agents` before the `Start`
/// variant is matched, so we inspect the raw args to emit a one-time
/// deprecation warning.
fn raw_args_use_deprecated_no_claude<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter()
        .any(|a| a.as_ref() == "--no-claude" || a.as_ref().starts_with("--no-claude="))
}

/// Parse CLI arguments and dispatch to the matching command.
///
/// # Errors
///
/// Returns any error surfaced by the dispatched command — config load
/// failures, backend/VM operations, SSH, network, and filesystem errors all
/// bubble up here for `main` to report.
#[expect(clippy::too_many_lines, reason = "CLI dispatch — flat match arms")]
// Backend dispatch and CLI output cannot be observed by library mutation tests.
// Command tests cover argument parsing; integration tests cover execution.
#[mutants::skip]
pub fn run() -> Result<()> {
    // Dynamic shell completion: when invoked with COMPLETE=<shell>, compute
    // candidates and exit before doing anything else (no tracing init, no
    // config load — completion is expected to be cheap).
    clap_complete::CompleteEnv::with_factory(<Cli as clap::CommandFactory>::command).complete();

    let cli = Cli::parse();
    // Clap echoes a rejected value in its error, so parse secret-bearing
    // --env entries after clap and before any config or VM work.
    let parsed_guest_env = match &cli.command {
        Commands::Up { guest_env, .. } | Commands::Start { guest_env, .. } => {
            guest_env_state::parse_cli_env_args(guest_env)?
        }
        _ => Vec::new(),
    };
    validate_pre_config_command_inputs(&cli.command, setup::PLATFORM_EXPLICIT_SETUP_INPUT_SUPPORT)?;
    init_tracing(cli.verbose);
    if matches!(
        &cli.command,
        Commands::Up {
            exclude_git: true,
            ..
        } | Commands::Push {
            exclude_git: true,
            ..
        }
    ) {
        tracing::warn!(
            "--exclude-git is deprecated and will be removed in a future release. \
             Use --exclude-local-config instead. Both flags skip common VCS metadata and project-local tool settings."
        );
    }

    if let Commands::VsockProxy { ref socket, port } = cli.command {
        return vsock_proxy::run(socket, port);
    }

    #[cfg(target_os = "linux")]
    if let Commands::ProbeFirecrackerSocket { ref path } = cli.command {
        return config::probe_firecracker_socket(path);
    }

    #[cfg(target_os = "linux")]
    if let Commands::DiskOp {
        ref operation,
        ref root,
        ref path,
        ref argument,
    } = cli.command
    {
        return privileged_disk::run(operation, root, path, argument.as_deref());
    }

    #[cfg(target_os = "linux")]
    if let Commands::PatchGuestNetwork {
        ref mount,
        ref hostname,
        ip,
    } = cli.command
    {
        return setup::patch_guest_network_files(mount, hostname, ip);
    }

    #[cfg(target_os = "linux")]
    if let Commands::PatchGuestVsockListener { ref mount } = cli.command {
        return setup::patch_guest_vsock_listener_files(mount);
    }

    if let Commands::Completions { shell } = cli.command {
        completions::emit(shell)?;
        return Ok(());
    }
    if matches!(cli.command, Commands::Init) {
        return cmd_init(&cli.config);
    }
    if let Commands::Update {
        check,
        force,
        target_version,
        yes,
    } = cli.command
    {
        return update::run(&update::UpdateOpts {
            check_only: check,
            force,
            pinned_version: target_version,
            skip_confirm: yes,
        });
    }
    if let Commands::Uninstall {
        yes,
        keep_data,
        purge,
    } = cli.command
    {
        let config = if cli.config == config::CoopConfig::default_path() {
            config::CoopConfig::load(&cli.config)
        } else {
            config::CoopConfig::load_required(&cli.config)
        };
        let cfg = match config {
            Ok(cfg) => cfg,
            Err(e) if keep_data => {
                tracing::warn!("Could not load {}: {e}. Preserving data.", cli.config.display());
                config::CoopConfig::default()
            }
            Err(e) => return Err(e).context(
                "Cannot determine which data directory to remove. Repair the config or pass --keep-data.",
            ),
        };
        let be: backend::PlatformBackend = backend::PlatformBackend::new();
        return cmd_uninstall(
            &be,
            &cfg,
            &cli.config,
            &UninstallOpts {
                yes,
                keep_data,
                purge,
            },
        );
    }

    // Recovery must remain available when a saved Lima specification is
    // unsafe or damaged. These commands do not start a guest or resolve
    // `cmd:` credentials from the configuration.
    #[cfg(target_os = "macos")]
    let recovery_command = matches!(
        &cli.command,
        Commands::Stop { .. }
            | Commands::Destroy { all: false, .. }
            | Commands::List { .. }
            | Commands::Status { .. }
    );
    let mut cfg = config::CoopConfig::load(&cli.config)?;
    #[cfg(target_os = "macos")]
    if !recovery_command {
        lima::check_writable_mounts(&cfg, &[])?;
    }
    #[cfg(target_os = "linux")]
    if matches!(&cli.command, Commands::Setup { .. }) {
        setup::preflight_bootstrap(&cfg)?;
    }
    #[cfg(target_os = "linux")]
    if !matches!(&cli.command, Commands::Setup { .. }) {
        private_storage::prepare(&cfg).context("Failed to prepare private coop storage")?;
    }
    #[cfg(target_os = "macos")]
    if !recovery_command {
        private_storage::prepare(&cfg).context("Failed to prepare private coop storage")?;
    }
    cli.command.apply_github_override(&mut cfg);
    update::maybe_print_notify(&cfg.updates);
    #[cfg(target_os = "linux")]
    if !matches!(&cli.command, Commands::Setup { .. }) {
        update::maybe_run_background_check(&cfg.updates);
    }
    #[cfg(target_os = "macos")]
    update::maybe_run_background_check(&cfg.updates);
    let be: backend::PlatformBackend = backend::PlatformBackend::new();
    tracing::debug!("Using backend: {be}");

    let raw_args: Vec<String> = std::env::args().collect();
    match cli.command {
        Commands::VsockProxy { .. } => unreachable!("handled before config loading"),
        #[cfg(target_os = "linux")]
        Commands::ProbeFirecrackerSocket { .. } => unreachable!("handled before config loading"),
        #[cfg(target_os = "linux")]
        Commands::DiskOp { .. } => unreachable!("handled before config loading"),
        #[cfg(target_os = "linux")]
        Commands::PatchGuestNetwork { .. } => unreachable!("handled before config loading"),
        #[cfg(target_os = "linux")]
        Commands::PatchGuestVsockListener { .. } => {
            unreachable!("handled before config loading")
        }
        Commands::Up {
            dir,
            name,
            new_instance,
            copy,
            mount,
            extra_mount,
            git_repo,
            pat_entry,
            vcpus,
            mem,
            disk,
            no_agents,
            no_github,
            image,
            profile,
            exclude_local_config,
            exclude_git,
            no_prompt,
            forward_port,
            post_start,
            guest_env: _,
        } => {
            cfg.validate_host_only_and_warn()?;
            let transport = match (copy, mount) {
                (_, true) => ProjectTransport::Mount,
                (_, false) => ProjectTransport::Copy,
            };
            let profile_target = if profile.is_empty() {
                None
            } else {
                if let Some(image) = &image {
                    bail!(
                        "`coop up --profile` derives the image name from the sorted profile list; \
                         use `coop setup --image {image} --profile ...` and then `coop up --image {image}` \
                         for an explicit named image."
                    );
                }
                Some(ProfileImageTarget::new(&profile)?)
            };
            let opts = UpOpts {
                dir: dir.as_deref(),
                name: name.as_ref(),
                new_instance,
                transport,
                extra_mount,
                git_repo: git_repo.as_deref(),
                pat_entry: pat_entry.as_ref(),
                vcpus,
                mem,
                disk,
                image,
                profile_target,
                runtime: UpRuntimeOpts {
                    no_agents,
                    no_github,
                    push_filters: workspace::PushFilters::from_flag(
                        exclude_local_config || exclude_git,
                    ),
                    no_prompt,
                    forward_ports: forward_port,
                    post_start,
                    guest_env: parsed_guest_env,
                },
            };
            cmd_up(&be, &mut cfg, &cli.config, &opts)
        }
        Commands::Setup {
            yes,
            vcpus,
            mem,
            rebuild,
            agent,
            profile,
            extra_packages,
            post_install,
            template_size,
            image,
            guest_user,
            builder_timeout,
        } => {
            apply_vm_overrides(&mut cfg, vcpus, mem, template_size)?;
            // Resolve profile names once at the CLI boundary.
            let resolved_profiles = guest::resolve_profiles(&profile, &cfg.profiles)?;
            let resolved_guest_user = guest_user.unwrap_or_default();
            let _guard = signal::install_handlers();
            let setup_options = setup::SetupOptions {
                skip_confirm: yes,
                rebuild,
                agents: if agent.is_empty() {
                    None
                } else {
                    Some(agents::AgentSet::new(agent)?)
                },
                profiles: resolved_profiles,
                extra_packages,
                post_install: post_install.map(PathBuf::from),
                image,
                guest_user: resolved_guest_user,
                builder_timeout,
            };
            let effective_agents = setup::preflight_setup_agent_selection(&cfg, &setup_options)?;
            cfg.validate_and_warn_for_agents(&effective_agents)?;
            be.setup(&cfg, &setup_options)
        }
        Commands::Start {
            name,
            workspace,
            no_agents,
            no_github: _,
            no_prompt,
            post_start,
            guest_env: _,
            forward_port: forward_ports,
        } => {
            cfg.validate_host_only_and_warn()?;
            if raw_args_use_deprecated_no_claude(&raw_args) {
                tracing::warn!(
                    "--no-claude is deprecated and will be removed in a future release; use --no-agents"
                );
            }
            let mut start_opts = StartOpts {
                name: name.as_ref(),
                workspace_dir: workspace.as_deref(),
                git_repo: None,
                pat_entry: None,
                no_agents,
                no_prompt,
                disk: None,
                mounts: Vec::new(),
                push_filters: workspace::PushFilters::Default,
                forward_ports,
                config_path: &cli.config,
                post_start_override: post_start.as_deref(),
                persisted_guest_env: std::collections::BTreeMap::new(),
            };
            preflight_start_target(&be, &cfg, &start_opts)?;
            apply_runtime_guest_env(&mut cfg, &parsed_guest_env, &mut start_opts);
            cmd_start(&be, &mut cfg, &start_opts).map(|_| ())
        }
        Commands::Shell { name, command } => cmd_shell(&be, &cfg, name.as_ref(), &command),
        Commands::Claude {
            name,
            ask,
            mut args,
        } => {
            let sess = open_agent_session(&be, &cfg, name.as_ref(), AgentKind::Claude)?;
            // Guest user settings set `defaultMode: bypassPermissions`. Opting in
            // to prompts means overriding that default explicitly.
            if ask {
                args.insert(0, "default".to_string());
                args.insert(0, "--permission-mode".to_string());
            }
            let claude_bin = guest::GuestUser::new(sess.target.user().as_ref())?.claude_bin();
            ssh::run_agent_interactive(
                &sess,
                &prepend_binary(claude_bin.as_ref(), args),
                ssh::AgentProgram::Claude,
            )
        }
        Commands::Codex { name, ask, args } => {
            let sess = open_agent_session(&be, &cfg, name.as_ref(), AgentKind::Codex)?;
            let args = codex_launch_args(ask, args);
            let codex_bin = if cfg.codex.auth.uses_chatgpt_account() {
                let inst = cfg.resolve_instance(name.as_ref())?;
                let model_state = model_state::ModelState::load_or_default(&inst)?;
                backend::ensure_codex_remote_auth_consistent(&cfg, &inst, &model_state)?;
                backend::ensure_codex_account_guest_support(&sess.target)?;
                // The wrapper gates on the guest's own config, so a guest that
                // never got the keyring setting would silently pass through and
                // write a plaintext token. Fail closed instead.
                backend::ensure_codex_keyring_configured(&sess.target)?;
                guest::codex_account_bin()
            } else {
                guest::codex_bin()
            };
            ssh::run_agent_interactive(
                &sess,
                &prepend_binary(codex_bin.as_ref(), args),
                ssh::AgentProgram::Codex,
            )
        }
        Commands::Grok { name, ask, args } => {
            let sess = open_agent_session(&be, &cfg, name.as_ref(), AgentKind::Grok)?;
            let args = grok_launch_args(ask, args);
            let grok_bin = guest::GuestUser::new(sess.target.user().as_ref())?.grok_bin();
            ssh::run_agent_interactive(
                &sess,
                &prepend_binary(grok_bin.as_ref(), args),
                ssh::AgentProgram::Grok,
            )
        }
        Commands::Stop { name } => {
            let inst = cfg.resolve_instance(name.as_ref())?;
            cmd_stop(&be, &cfg, &inst)
        }
        Commands::Destroy { name, all } => {
            let _guard = signal::install_handlers();
            cmd_destroy(&be, &cfg, name.as_ref(), all)
        }
        Commands::List { json } => cmd_list(&be, &cfg, json),
        Commands::Status { name, json } => cmd_status(&be, &cfg, name.as_ref(), json),
        Commands::Network {
            name,
            mode,
            restart,
            no_agents,
        } => cmd_network(
            &be,
            &mut cfg,
            &cli.config,
            name.as_ref(),
            mode,
            restart,
            no_agents,
        ),
        Commands::Agent {
            action: AgentAction::Update { name, agent },
        } => cmd_agent_update(&be, &cfg, name.as_ref(), &AgentSelection::new(agent)),
        Commands::Agent {
            action: AgentAction::Status { name, agent },
        } => cmd_agent_status(&be, &cfg, name.as_ref(), &AgentSelection::new(agent)),
        Commands::Model { name, action } => {
            cmd_model(&be, &cfg, name.as_ref(), action.map(Into::into))
        }
        Commands::Logs { name, follow } => {
            if follow {
                let running = resolve_running(&be, &cfg, name.as_ref())?;
                be.stream_logs(&cfg, &running, backend::LogMode::Follow)
            } else {
                let mut instances = cfg.list_instances()?;
                let selected = if let Some(name) = name.as_ref() {
                    instances.into_iter().find(|inst| &inst.name == name)
                } else if instances.len() == 1 {
                    instances.pop()
                } else {
                    None
                };
                if let Some(inst) = selected {
                    if let Some(running) = be.as_running(&cfg, inst.clone())? {
                        be.stream_logs(&cfg, &running, backend::LogMode::Snapshot)
                    } else {
                        be.snapshot_stopped_logs(&inst)
                    }
                } else {
                    let running = resolve_running(&be, &cfg, name.as_ref())?;
                    be.stream_logs(&cfg, &running, backend::LogMode::Snapshot)
                }
            }
        }
        Commands::Push {
            name,
            dir,
            force,
            exclude_local_config,
            exclude_git,
        } => {
            let running = resolve_running(&be, &cfg, name.as_ref())?;
            workspace::push(
                &running,
                dir.as_deref(),
                force,
                workspace::PushFilters::from_flag(exclude_local_config || exclude_git),
            )
        }
        Commands::Pull { name, dir, force } => {
            let running = resolve_running(&be, &cfg, name.as_ref())?;
            workspace::pull(&running, dir.as_deref(), force)
        }
        Commands::Exec { name, command } => cmd_exec(&be, &cfg, name.as_ref(), &command),
        Commands::Editor {
            name,
            project,
            editor,
            clean,
            web,
            port,
        } => {
            if clean {
                let inst = cfg.resolve_instance(name.as_ref())?;
                workspace::remove_ssh_config(&inst)?;
                tracing::info!("Removed SSH config for '{}'", inst.name);
                return Ok(());
            }
            if web {
                let project = paths::GuestPath::absolute(project)
                    .context("--project must be an absolute guest path")?;
                return web_editor::run(&be, &cfg, name.as_ref(), &project, port);
            }
            let running = resolve_running(&be, &cfg, name.as_ref())?;
            workspace::open_editor(&running, Some(&project), editor)
        }
        Commands::SshConfig { name, clean } => {
            if clean {
                let inst = cfg.resolve_instance(name.as_ref())?;
                workspace::remove_ssh_config(&inst)?;
                tracing::info!("Removed SSH config for '{}'", inst.name);
                return Ok(());
            }
            let running = resolve_running(&be, &cfg, name.as_ref())?;
            workspace::write_ssh_config(&running)
        }
        Commands::Images { delete, json } => cmd_images(&be, &cfg, delete.as_ref(), json),
        Commands::Resize {
            name,
            size,
            mem,
            vcpus,
            start,
        } => cmd_resize(
            &be,
            &mut cfg,
            &ResizeOpts {
                name: name.as_ref(),
                disk: size,
                mem,
                vcpus,
                start,
                config_path: &cli.config,
            },
        ),
        Commands::Commit { name, image, force } => {
            cmd_commit(&be, &cfg, name.as_ref(), &image, force)
        }
        Commands::Restore {
            name,
            image,
            reprovision,
            yes,
            no_agents,
            no_prompt,
        } => {
            // Collapse clap's `Option<ImageName>` into the shape each mode
            // actually needs, once, here at the boundary: `--image` is
            // `required_unless_present = "reprovision"`, so a `DiskOnly`
            // restore always has one and the handler never has to guess.
            let mode = if reprovision {
                RestoreMode::Reprovision(ReprovisionOpts {
                    image: image.as_ref(),
                    yes,
                    no_agents,
                    no_prompt,
                    config_path: &cli.config,
                })
            } else {
                let Some(image) = image.as_ref() else {
                    bail!("`--image` is required without `--reprovision`");
                };
                RestoreMode::DiskOnly { image }
            };
            cmd_restore(
                &be,
                &mut cfg,
                &RestoreOpts {
                    name: name.as_ref(),
                    mode,
                },
            )
        }
        Commands::Profiles { action } => cmd_profiles(
            &cfg,
            &action.unwrap_or(ProfilesAction::List { json: false }),
        ),
        Commands::Github { action } => cmd_github(&cfg, &cli.config, action),
        Commands::Proxy { action } => cmd_proxy(&cfg, &cli.config, &action),
        Commands::Validate { probe } => cmd_validate(&cfg, &be, probe),
        Commands::Init
        | Commands::Update { .. }
        | Commands::Uninstall { .. }
        | Commands::Completions { .. } => {
            unreachable!("handled before config loading")
        }
    }
}

fn validate_pre_config_command_inputs(
    command: &Commands,
    explicit_setup_inputs: setup::ExplicitSetupInputSupport,
) -> Result<()> {
    let Commands::Setup {
        extra_packages,
        post_install,
        ..
    } = command
    else {
        return Ok(());
    };

    setup::validate_explicit_setup_inputs(
        explicit_setup_inputs,
        extra_packages,
        post_install.as_ref(),
    )
}

fn parse_duration(value: &str) -> std::result::Result<Duration, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("duration cannot be empty".to_string());
    }

    let (number, multiplier) = if let Some(number) = value.strip_suffix('s') {
        (number, 1)
    } else if let Some(number) = value.strip_suffix('m') {
        (number, 60)
    } else if let Some(number) = value.strip_suffix('h') {
        (number, 60 * 60)
    } else {
        (value, 1)
    };

    let number = number
        .parse::<u64>()
        .map_err(|_| format!("invalid duration {value:?}; use seconds, or suffix s/m/h"))?;
    let seconds = number
        .checked_mul(multiplier)
        .ok_or_else(|| format!("duration {value:?} is too large"))?;
    if seconds == 0 {
        return Err("duration must be greater than zero".to_string());
    }
    Ok(Duration::from_secs(seconds))
}

fn format_duration(duration: Duration) -> String {
    format!("{}s", duration.as_secs())
}

#[cfg(test)]
#[expect(clippy::panic, reason = "tests use panic for unreachable branches")]
#[expect(clippy::unwrap_used, reason = "test code — panics are assertions")]
#[expect(clippy::expect_used, reason = "test code — panics are assertions")]
mod tests {
    use std::time::Duration;

    use clap::Parser;

    use super::Cli;

    fn parse(args: &[&str]) -> Cli {
        Cli::parse_from(std::iter::once("coop").chain(args.iter().copied()))
    }

    #[test]
    fn parses_internal_vsock_proxy_command() {
        let cli = parse(&[
            "__vsock-proxy",
            "--socket",
            "/tmp/vsock.sock",
            "--port",
            "22",
        ]);
        let super::Commands::VsockProxy { socket, port } = cli.command else {
            panic!("expected vsock proxy command");
        };
        assert_eq!(socket, std::path::PathBuf::from("/tmp/vsock.sock"));
        assert_eq!(port.get(), 22);
    }

    fn parse_err(args: &[&str]) -> clap::Error {
        match Cli::try_parse_from(std::iter::once("coop").chain(args.iter().copied())) {
            Err(e) => e,
            Ok(_) => panic!("expected parse failure"),
        }
    }

    #[test]
    fn destroy_all_conflicts_with_a_named_instance() {
        for args in [
            ["destroy", "example", "--all"],
            ["destroy", "--all", "example"],
        ] {
            assert_eq!(
                parse_err(&args).kind(),
                clap::error::ErrorKind::ArgumentConflict
            );
        }
        assert!(matches!(
            parse(&["destroy", "--all"]).command,
            super::Commands::Destroy {
                name: None,
                all: true
            }
        ));
        assert!(matches!(
            parse(&["destroy", "example"]).command,
            super::Commands::Destroy {
                name: Some(_),
                all: false
            }
        ));
    }

    #[test]
    fn codex_proxy_token_flag_requires_openai_and_excludes_api_key() {
        let cli = parse(&[
            "proxy",
            "setup",
            "--openai",
            "--codex-access-token",
            "--vm",
            "my-vm",
        ]);
        let super::Commands::Proxy {
            action:
                super::ProxyAction::Setup {
                    openai,
                    codex_access_token,
                    vm,
                    ..
                },
        } = cli.command
        else {
            panic!("expected proxy setup");
        };
        assert!(openai);
        assert!(codex_access_token);
        assert_eq!(vm.as_deref(), Some("my-vm"));
        for args in [
            &["proxy", "setup", "--codex-access-token"][..],
            &["proxy", "setup", "--anthropic", "--codex-access-token"][..],
            &[
                "proxy",
                "setup",
                "--openai",
                "--codex-access-token",
                "--api-key",
            ][..],
        ] {
            assert!(
                Cli::try_parse_from(std::iter::once("coop").chain(args.iter().copied())).is_err(),
                "expected parse failure for {args:?}"
            );
        }
    }

    #[test]
    fn editor_web_cli_accepts_instance_project_and_port() {
        let cli = parse(&[
            "editor",
            "projects",
            "--web",
            "--project",
            "/workspace/app",
            "--port",
            "12345",
        ]);
        let crate::Commands::Editor {
            name,
            project,
            web,
            port,
            editor,
            clean,
        } = cli.command
        else {
            panic!("expected web editor")
        };
        assert_eq!(name.expect("instance name").as_str(), "projects");
        assert_eq!(project, "/workspace/app");
        assert!(web);
        assert_eq!(port.expect("host port").get(), 12345);
        assert!(editor.is_none());
        assert!(!clean);
        assert!(matches!(
            parse(&["editor", "--web"]).command,
            crate::Commands::Editor {
                name: None,
                web: true,
                port: None,
                ..
            }
        ));
    }

    #[test]
    fn editor_web_flags_enforce_mode_constraints() {
        for args in [
            vec!["editor", "--web", "--editor", "code"],
            vec!["editor", "--editor", "zed", "--web"],
            vec!["editor", "--web", "--clean"],
            vec!["editor", "--clean", "--web"],
            vec!["editor", "--port", "12345"],
            vec!["editor", "--web", "--port", "0"],
            vec!["editor", "--web", "--port", "65536"],
            vec!["web-editor"],
        ] {
            assert!(Cli::try_parse_from(std::iter::once("coop").chain(args)).is_err());
        }
        assert!(matches!(
            parse(&["editor"]).command,
            crate::Commands::Editor {
                editor: None,
                web: false,
                port: None,
                ..
            }
        ));
        assert!(matches!(
            parse(&["editor", "--web"]).command,
            crate::Commands::Editor { web: true, .. }
        ));
    }

    #[test]
    fn github_assignment_cli_requires_valid_vm_and_entry() {
        let cli = parse(&[
            "github",
            "assign-pat",
            "--vm",
            "projects",
            "--repo",
            "org/entry",
        ]);
        let crate::Commands::Github {
            action: crate::GithubAction::AssignPat { vm, repo },
        } = cli.command
        else {
            panic!("expected assignment")
        };
        assert_eq!(vm.as_str(), "projects");
        assert_eq!(repo.as_str(), "org/entry");
        for args in [
            vec!["coop", "github", "assign-pat", "--repo", "org/entry"],
            vec!["coop", "github", "assign-pat", "--vm", "projects"],
            vec![
                "coop",
                "github",
                "assign-pat",
                "--vm",
                "../escape",
                "--repo",
                "org/entry",
            ],
            vec![
                "coop",
                "github",
                "assign-pat",
                "--vm",
                "projects",
                "--repo",
                "bad",
            ],
            vec!["coop", "github", "unassign-pat"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn no_github_overrides_each_mode_without_changing_other_settings() {
        use crate::config::{CoopConfig, GitHubAuth};
        use crate::pat_prompt::{Decision, PromptContext};

        let repo = crate::github_repo::RepoSlug::new("owner/repo").unwrap();
        for command in ["up", "start"] {
            for github in [
                "",
                "github = \"off\"",
                "github = \"auto\"",
                "github = \"env\"",
                "[github]\nmode = \"pat\"\n[github.pat.\"owner/repo\"]\ntoken = \"cmd:exit 42\"",
            ] {
                let mut cfg: CoopConfig = toml::from_str(github).unwrap();
                cfg.claude.api_key =
                    Some(crate::config::Secret::new("test-claude-key".to_string()));
                cfg.codex.api_key = Some(crate::config::Secret::new("test-codex-key".to_string()));
                cfg.setup.prompt_for_pat = true;
                let original = serde_json::to_value(&cfg).unwrap();

                parse(&[command]).command.apply_github_override(&mut cfg);
                assert_eq!(serde_json::to_value(&cfg).unwrap(), original);

                let cli = parse(&[command, "--no-github"]);
                match &cli.command {
                    crate::Commands::Up { no_agents, .. }
                    | crate::Commands::Start { no_agents, .. } => assert!(!no_agents),
                    _ => panic!("expected a boot command"),
                }
                cli.command.apply_github_override(&mut cfg);
                assert!(matches!(cfg.github, Some(GitHubAuth::Off)));
                assert!(cfg.github_disabled);
                assert_eq!(
                    Decision::resolve(
                        &cfg,
                        &crate::pat_prompt::RepoHint::for_start(Some(repo.clone()), None, None),
                        false,
                        PromptContext {
                            is_tty: true,
                            is_ci: false,
                            no_prompt: false,
                        },
                    ),
                    Decision::Skip,
                );
                // The failing PAT command must never be evaluated. Model
                // credentials still reach the same forwarding builder.
                let env = crate::backend::prepare_env_forwarding(&cfg, Some(&repo), false, false)
                    .unwrap();
                assert!(!env.contains("GITHUB_TOKEN"));
                assert!(env.contains("ANTHROPIC_API_KEY"));
                assert!(env.contains("OPENAI_API_KEY"));

                let mut expected = original;
                expected["github"] = serde_json::to_value(GitHubAuth::Off).unwrap();
                expected["setup"]["prompt_for_pat"] = false.into();
                assert_eq!(serde_json::to_value(&cfg).unwrap(), expected);
            }
        }
    }

    #[test]
    fn setup_builder_timeout_parses() {
        let cli = parse(&["setup", "--builder-timeout", "60m"]);
        let super::Commands::Setup {
            builder_timeout, ..
        } = cli.command
        else {
            panic!("expected Setup variant");
        };
        assert_eq!(builder_timeout, Some(Duration::from_secs(3600)));
    }

    #[test]
    fn setup_cli_rejects_unsupported_inputs_at_pre_config_boundary() {
        let cli = parse(&[
            "setup",
            "--extra-packages",
            "ripgrep",
            "--post-install",
            "setup.sh",
        ]);
        let error = super::validate_pre_config_command_inputs(
            &cli.command,
            crate::setup::ExplicitSetupInputSupport::UnsupportedByLima,
        )
        .unwrap_err()
        .to_string();

        assert!(
            error.contains("--extra-packages and --post-install"),
            "{error}"
        );
        assert!(error.contains("Lima backend"), "{error}");
    }

    #[test]
    fn setup_cli_accepts_normal_inputs_at_pre_config_boundary() {
        let cli = parse(&["setup", "--profile", "python", "--rebuild"]);
        super::validate_pre_config_command_inputs(
            &cli.command,
            crate::setup::ExplicitSetupInputSupport::UnsupportedByLima,
        )
        .unwrap();
    }

    #[test]
    fn parse_duration_accepts_suffixes_and_bare_seconds() {
        assert_eq!(super::parse_duration("600"), Ok(Duration::from_secs(600)));
        assert_eq!(super::parse_duration("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(super::parse_duration("5m"), Ok(Duration::from_secs(300)));
        assert_eq!(super::parse_duration("2h"), Ok(Duration::from_secs(7200)));
        assert_eq!(super::parse_duration(" 30s "), Ok(Duration::from_secs(30)));
    }

    #[test]
    fn setup_builder_timeout_rejects_invalid_durations() {
        for value in ["", "0m", "abc", "1.5h", "18446744073709551615h"] {
            assert!(
                super::parse_duration(value).is_err(),
                "{value:?} should not parse as a duration",
            );
        }
    }

    #[test]
    fn format_duration_outputs_seconds() {
        assert_eq!(super::format_duration(Duration::from_secs(90)), "90s");
    }

    #[test]
    fn parse_then_format_normalizes_to_seconds() {
        let parsed = super::parse_duration("1h").expect("1h parses");
        assert_eq!(super::format_duration(parsed), "3600s");
    }

    #[test]
    fn agent_update_parses_name_and_repeatable_selector() {
        let cli = parse(&[
            "agent", "update", "myvm", "--agent", "codex", "--agent", "claude",
        ]);
        let super::Commands::Agent {
            action: super::AgentAction::Update { name, agent },
        } = cli.command
        else {
            panic!("expected Agent::Update variant");
        };
        assert_eq!(
            name.as_ref().map(super::config::InstanceName::as_str),
            Some("myvm")
        );
        assert_eq!(agent, vec![super::Agent::Codex, super::Agent::Claude]);
    }

    #[test]
    fn agent_update_defaults_to_empty_selector() {
        let cli = parse(&["agent", "update"]);
        let super::Commands::Agent {
            action: super::AgentAction::Update { name, agent },
        } = cli.command
        else {
            panic!("expected Agent::Update variant");
        };
        assert!(name.is_none());
        assert!(agent.is_empty());
    }

    #[test]
    fn agent_status_parses_name_and_selector() {
        let cli = parse(&["agent", "status", "myvm", "--agent", "grok"]);
        let super::Commands::Agent {
            action: super::AgentAction::Status { name, agent },
        } = cli.command
        else {
            panic!("expected Agent::Status variant");
        };
        assert_eq!(
            name.as_ref().map(super::config::InstanceName::as_str),
            Some("myvm")
        );
        assert_eq!(agent, vec![super::Agent::Grok]);
    }

    #[test]
    fn agent_update_rejects_removed_flags() {
        for flag in ["--claude", "--codex", "--grok", "--check", "--yes", "-y"] {
            let err = parse_err(&["agent", "update", flag]);
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::UnknownArgument,
                "{flag}"
            );
        }
    }

    #[test]
    fn agent_commands_reject_unknown_selector() {
        for action in ["update", "status"] {
            let err = parse_err(&["agent", action, "--agent", "unknown"]);
            assert_eq!(err.kind(), clap::error::ErrorKind::InvalidValue, "{action}");
        }
    }

    #[test]
    fn model_action_maps_to_mode() {
        use crate::model_state::ModelMode;

        use super::ModelAction;
        assert_eq!(ModelMode::from(ModelAction::Local), ModelMode::Local);
        assert_eq!(ModelMode::from(ModelAction::Remote), ModelMode::Remote);
    }

    #[test]
    fn shell_subcommand_parses() {
        let cli = parse(&["shell"]);
        assert!(matches!(cli.command, super::Commands::Shell { .. }));
    }

    #[test]
    fn vscode_alias_is_removed() {
        assert_eq!(
            parse_err(&["vscode"]).kind(),
            clap::error::ErrorKind::InvalidSubcommand
        );
    }

    #[test]
    fn editor_kind_values_parse() {
        for (value, kind) in [
            ("code", super::workspace::EditorKind::Code),
            ("zed", super::workspace::EditorKind::Zed),
        ] {
            let cli = parse(&["editor", "--editor", value]);
            let super::Commands::Editor { editor, .. } = cli.command else {
                panic!("expected Editor variant");
            };
            assert_eq!(editor, Some(kind));
        }
    }

    #[test]
    fn ssh_config_subcommand_parses() {
        let cli = parse(&["ssh-config", "myvm"]);
        let super::Commands::SshConfig { name, clean } = cli.command else {
            panic!("expected SshConfig variant");
        };
        assert_eq!(name.expect("name").as_str(), "myvm");
        assert!(!clean);
    }

    #[test]
    fn ssh_config_clean_flag_parses() {
        let cli = parse(&["ssh-config", "--clean"]);
        let super::Commands::SshConfig { name, clean } = cli.command else {
            panic!("expected SshConfig variant");
        };
        assert!(name.is_none());
        assert!(clean);
    }

    #[test]
    fn commit_parses_name_image_and_force() {
        let cli = parse(&["commit", "myvm", "--image", "safe-point", "--force"]);
        let super::Commands::Commit { name, image, force } = cli.command else {
            panic!("expected Commit variant");
        };
        assert_eq!(
            name.as_ref().map(super::config::InstanceName::as_str),
            Some("myvm")
        );
        assert_eq!(image.as_str(), "safe-point");
        assert!(force);
    }

    #[test]
    fn commit_force_defaults_off_and_image_required() {
        let cli = parse(&["commit", "--image", "snap"]);
        let super::Commands::Commit { name, force, .. } = cli.command else {
            panic!("expected Commit variant");
        };
        assert!(name.is_none());
        assert!(!force);
        // `--image` is mandatory.
        assert!(
            parse_err(&["commit", "myvm"]).kind()
                == clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn restore_parses_name_and_image() {
        let cli = parse(&["restore", "myvm", "--image", "safe-point"]);
        let super::Commands::Restore {
            name,
            image,
            reprovision,
            yes,
            no_agents,
            no_prompt,
        } = cli.command
        else {
            panic!("expected Restore variant");
        };
        assert_eq!(
            name.as_ref().map(super::config::InstanceName::as_str),
            Some("myvm")
        );
        assert_eq!(
            image.as_ref().map(super::config::ImageName::as_str),
            Some("safe-point")
        );
        // The checkpoint-rollback default: swap the disk and stop there.
        assert!(!reprovision);
        assert!(!yes);
        assert!(!no_agents);
        assert!(!no_prompt);
    }

    #[test]
    fn restore_requires_image_without_reprovision() {
        // Without `--reprovision` there is no image to fall back to, so the
        // bare form must not silently restore from the recorded image.
        assert!(
            parse_err(&["restore", "myvm"]).kind()
                == clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn restore_reprovision_defaults_image_to_none() {
        // With `--reprovision`, omitting `--image` reuses the image the
        // instance already records.
        let cli = parse(&["restore", "myvm", "--reprovision"]);
        let super::Commands::Restore {
            image, reprovision, ..
        } = cli.command
        else {
            panic!("expected Restore variant");
        };
        assert!(image.is_none());
        assert!(reprovision);
    }

    #[test]
    fn restore_reprovision_parses_all_flags() {
        let cli = parse(&[
            "restore",
            "myvm",
            "--image",
            "rust",
            "--reprovision",
            "-y",
            "--no-agents",
            "--no-prompt",
        ]);
        let super::Commands::Restore {
            name,
            image,
            reprovision,
            yes,
            no_agents,
            no_prompt,
        } = cli.command
        else {
            panic!("expected Restore variant");
        };
        assert_eq!(
            name.as_ref().map(super::config::InstanceName::as_str),
            Some("myvm")
        );
        assert_eq!(
            image.as_ref().map(super::config::ImageName::as_str),
            Some("rust")
        );
        assert!(reprovision);
        assert!(yes);
        assert!(no_agents);
        assert!(no_prompt);
    }

    #[test]
    fn restore_reprovision_accepts_no_claude_alias_and_bare_invocation() {
        // `--no-claude` is the legacy spelling `up`/`start` still accept.
        let cli = parse(&["restore", "--reprovision", "--no-claude"]);
        let super::Commands::Restore {
            name, no_agents, ..
        } = cli.command
        else {
            panic!("expected Restore variant");
        };
        // NAME is optional — resolved to the single instance at run time.
        assert!(name.is_none());
        assert!(no_agents);
    }

    /// The reprovision-only flags must not attach to a plain checkpoint
    /// rollback: `-y` there would suggest a prompt that never appears, and
    /// `--no-agents` a bootstrap that never runs.
    #[test]
    fn restore_rejects_reprovision_flags_without_reprovision() {
        for flag in ["-y", "--no-agents", "--no-prompt"] {
            let err = parse_err(&["restore", "myvm", "--image", "safe-point", flag]);
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "{flag} should require --reprovision"
            );
        }
    }

    #[test]
    fn claude_name_and_trailing_args_parse() {
        let cli = parse(&["claude", "myvm", "--", "--model", "opus"]);
        let super::Commands::Claude { name, args, .. } = cli.command else {
            panic!("expected Claude variant");
        };
        assert_eq!(
            name.as_ref().map(super::config::InstanceName::as_str),
            Some("myvm")
        );
        assert_eq!(args, vec!["--model", "opus"]);
    }

    #[test]
    fn claude_agent_view_name_and_trailing_args_parse() {
        let cli = parse(&["claude", "myvm", "--", "agents", "--cwd", "/workspace"]);
        let super::Commands::Claude {
            name, ask, args, ..
        } = cli.command
        else {
            panic!("expected Claude variant");
        };
        assert!(!ask);
        assert_eq!(
            name.as_ref().map(super::config::InstanceName::as_str),
            Some("myvm")
        );
        assert_eq!(args, vec!["agents", "--cwd", "/workspace"]);

        let cli = parse(&["claude", "myvm", "--ask", "--", "agents"]);
        let super::Commands::Claude { name, ask, args } = cli.command else {
            panic!("expected Claude variant");
        };
        assert_eq!(
            name.as_ref().map(super::config::InstanceName::as_str),
            Some("myvm")
        );
        assert!(ask);
        assert_eq!(args, vec!["agents"]);
    }

    #[test]
    fn codex_name_and_trailing_args_parse() {
        let cli = parse(&["codex", "myvm", "--", "--model", "gpt-5"]);
        let super::Commands::Codex { name, ask, args } = cli.command else {
            panic!("expected Codex variant");
        };
        assert_eq!(
            name.as_ref().map(super::config::InstanceName::as_str),
            Some("myvm")
        );
        assert!(!ask, "ask defaults to false (sandbox bypassed)");
        assert_eq!(args, vec!["--model", "gpt-5"]);
    }

    #[test]
    fn codex_ask_flag_parses() {
        let cli = parse(&["codex", "myvm", "--ask", "--", "--model", "gpt-5"]);
        let super::Commands::Codex { ask, args, .. } = cli.command else {
            panic!("expected Codex variant");
        };
        assert!(ask, "--ask keeps Codex's sandbox and approvals");
        assert_eq!(args, vec!["--model", "gpt-5"]);
    }

    #[test]
    fn grok_name_and_trailing_args_parse() {
        let cli = parse(&["grok", "myvm", "--", "--model", "grok-4.6"]);
        let super::Commands::Grok { name, ask, args } = cli.command else {
            panic!("expected Grok variant");
        };
        assert_eq!(
            name.as_ref().map(super::config::InstanceName::as_str),
            Some("myvm")
        );
        assert!(!ask, "ask defaults to false (always-approve)");
        assert_eq!(args, vec!["--model", "grok-4.6"]);
    }

    #[test]
    fn grok_ask_flag_parses() {
        let cli = parse(&["grok", "myvm", "--ask", "--", "--model", "grok-4.6"]);
        let super::Commands::Grok { ask, args, .. } = cli.command else {
            panic!("expected Grok variant");
        };
        assert!(ask, "--ask restores permission prompts");
        assert_eq!(args, vec!["--model", "grok-4.6"]);
    }

    #[test]
    fn start_no_agents_flag_parses() {
        let cli = parse(&["start", "--no-agents"]);
        let super::Commands::Start { no_agents, .. } = cli.command else {
            panic!("expected Start variant");
        };
        assert!(no_agents);
    }

    #[test]
    fn up_profile_flag_parses_comma_list() {
        let cli = parse(&["up", "--profile", "python,node"]);
        let super::Commands::Up { profile, .. } = cli.command else {
            panic!("expected Up variant");
        };
        assert_eq!(profile, vec!["python", "node"]);
    }

    #[test]
    fn start_rejects_creation_flags_at_clap_time() {
        use clap::Parser as _;
        for flag in [
            ["--profile", "python"],
            ["--git-repo", "https://github.com/o/r"],
            ["--vcpus", "4"],
            ["--mem", "2048"],
            ["--disk", "16"],
            ["--mount", "/tmp"],
            ["--image", "default"],
        ] {
            let argv = ["coop", "start", flag[0], flag[1]];
            assert!(
                super::Cli::try_parse_from(argv).is_err(),
                "`coop start {}` should be rejected by clap",
                flag[0],
            );
        }
    }

    #[test]
    fn start_post_start_flag_parses() {
        let cli = parse(&["start", "--post-start", "touch /tmp/x"]);
        let super::Commands::Start { post_start, .. } = cli.command else {
            panic!("expected Start variant");
        };
        assert_eq!(post_start.as_deref(), Some("touch /tmp/x"));
    }

    #[test]
    fn start_no_claude_alias_parses() {
        let cli = parse(&["start", "--no-claude"]);
        let super::Commands::Start { no_agents, .. } = cli.command else {
            panic!("expected Start variant");
        };
        assert!(no_agents);
    }

    #[test]
    fn detect_deprecated_no_claude_flag() {
        assert!(super::raw_args_use_deprecated_no_claude([
            "coop",
            "start",
            "--no-claude"
        ]));
        assert!(!super::raw_args_use_deprecated_no_claude([
            "coop",
            "start",
            "--no-agents"
        ]));
        assert!(!super::raw_args_use_deprecated_no_claude([
            "coop",
            "start",
            "--name",
            "--no-claude-work"
        ]));
    }

    #[test]
    fn start_env_flag_parses_repeatable() {
        let cli = parse(&["start", "--env", "FOO=bar", "--env", "BAZ=qux"]);
        let super::Commands::Start { guest_env, .. } = cli.command else {
            panic!("expected Start variant");
        };
        let pairs: Vec<(String, String)> = super::guest_env_state::parse_cli_env_args(&guest_env)
            .unwrap()
            .into_iter()
            .map(|(k, v)| (k.as_str().to_string(), v))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("FOO".to_string(), "bar".to_string()),
                ("BAZ".to_string(), "qux".to_string()),
            ]
        );
    }

    #[test]
    fn start_env_flag_validates_after_clap_without_echoing_value() {
        use clap::Parser as _;
        let cli =
            super::Cli::try_parse_from(["coop", "start", "--env", "1BAD=secret-sentinel"]).unwrap();
        let super::Commands::Start { guest_env, .. } = cli.command else {
            panic!("expected Start variant");
        };
        let error = super::guest_env_state::parse_cli_env_args(&guest_env).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("--env KEY is invalid"));
        assert!(!message.contains("secret-sentinel"));
    }

    #[test]
    fn start_forward_port_rejects_invalid_spec_at_clap_time() {
        use clap::Parser as _;
        let argv = ["coop", "start", "--forward-port", "abc"];
        let Err(err) = super::Cli::try_parse_from(argv) else {
            panic!("expected --forward-port to reject invalid spec");
        };
        assert!(format!("{err}").contains("forward-port"));
    }

    #[test]
    fn push_positional_name_and_dir_flag_parse() {
        let cli = parse(&["push", "myvm", "--dir", "./src", "--force"]);
        let super::Commands::Push {
            name, dir, force, ..
        } = cli.command
        else {
            panic!("expected Push variant");
        };
        assert_eq!(
            name.as_ref().map(super::config::InstanceName::as_str),
            Some("myvm")
        );
        assert_eq!(dir.as_deref(), Some("./src"));
        assert!(force);
    }

    #[test]
    fn push_single_positional_is_name_not_dir() {
        let cli = parse(&["push", "myvm"]);
        let super::Commands::Push {
            name, dir, force, ..
        } = cli.command
        else {
            panic!("expected Push variant");
        };
        assert_eq!(
            name.as_ref().map(super::config::InstanceName::as_str),
            Some("myvm")
        );
        assert!(dir.is_none());
        assert!(!force);
    }

    #[test]
    fn push_bare_parses() {
        let cli = parse(&["push"]);
        let super::Commands::Push {
            name, dir, force, ..
        } = cli.command
        else {
            panic!("expected Push variant");
        };
        assert!(name.is_none());
        assert!(dir.is_none());
        assert!(!force);
    }

    #[test]
    fn pull_positional_name_and_dir_flag_parse() {
        let cli = parse(&["pull", "myvm", "--dir", "./out", "--force"]);
        let super::Commands::Pull { name, dir, force } = cli.command else {
            panic!("expected Pull variant");
        };
        assert_eq!(
            name.as_ref().map(super::config::InstanceName::as_str),
            Some("myvm")
        );
        assert_eq!(dir.as_deref(), Some("./out"));
        assert!(force);
    }

    #[test]
    fn deprecated_exclude_git_flag_is_available_only_for_up_and_push() {
        assert!(matches!(
            parse(&["up", "--exclude-git"]).command,
            super::Commands::Up {
                exclude_git: true,
                ..
            }
        ));
        assert!(matches!(
            parse(&["push", "--exclude-git"]).command,
            super::Commands::Push {
                exclude_git: true,
                ..
            }
        ));
        for command in ["start", "pull"] {
            assert!(
                super::Cli::try_parse_from(["coop", command, "--exclude-git"]).is_err(),
                "{command} accepted --exclude-git"
            );
        }
    }

    #[test]
    fn exclude_local_config_is_available_only_for_up_and_push() {
        let up = parse(&["up", "--exclude-local-config"]);
        assert!(matches!(
            up.command,
            super::Commands::Up {
                exclude_local_config: true,
                ..
            }
        ));
        let push = parse(&["push", "--exclude-local-config"]);
        assert!(matches!(
            push.command,
            super::Commands::Push {
                exclude_local_config: true,
                ..
            }
        ));
        for command in ["start", "pull"] {
            assert!(
                super::Cli::try_parse_from(["coop", command, "--exclude-local-config"]).is_err(),
                "{command} accepted --exclude-local-config"
            );
        }
    }

    #[test]
    fn pull_help_states_overwrite_and_untrusted_content_semantics() {
        let mut command = <super::Cli as clap::CommandFactory>::command();
        let pull = command
            .find_subcommand_mut("pull")
            .expect("pull subcommand");
        let help = pull.render_long_help().to_string();

        assert!(help.contains("untrusted guest"), "{help}");
        assert!(help.contains("may be malicious"), "{help}");
        assert!(help.contains("non-empty destination"), "{help}");
        assert!(!help.contains("--exclude-git"), "{help}");
        assert!(!help.contains("--exclude-local-config"), "{help}");
    }

    #[test]
    fn exec_positional_name_and_command_parse() {
        let cli = parse(&["exec", "myvm", "--", "ls", "-la"]);
        let super::Commands::Exec { name, command } = cli.command else {
            panic!("expected Exec variant");
        };
        assert_eq!(
            name.as_ref().map(super::config::InstanceName::as_str),
            Some("myvm")
        );
        assert_eq!(command, vec!["ls", "-la"]);
    }

    #[test]
    fn exec_without_name_parses() {
        let cli = parse(&["exec", "--", "ls", "-la"]);
        let super::Commands::Exec { name, command } = cli.command else {
            panic!("expected Exec variant");
        };
        assert!(name.is_none());
        assert_eq!(command, vec!["ls", "-la"]);
    }

    #[test]
    fn exec_requires_command_after_separator() {
        let err = parse_err(&["exec", "myvm"]);
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn list_subcommand_parses() {
        let cli = parse(&["list"]);
        assert!(matches!(cli.command, super::Commands::List { json: false }));
    }

    #[test]
    fn list_json_flag_parses() {
        let cli = parse(&["list", "--json"]);
        assert!(matches!(cli.command, super::Commands::List { json: true }));
    }

    #[test]
    fn status_json_flag_parses() {
        let cli = parse(&["status", "--json"]);
        let super::Commands::Status { json, .. } = cli.command else {
            panic!("expected Status variant");
        };
        assert!(json);
    }

    #[test]
    fn network_query_and_transition_parse() {
        let cli = parse(&["network", "vm"]);
        let super::Commands::Network {
            name,
            mode,
            restart,
            no_agents,
        } = cli.command
        else {
            panic!("expected Network variant");
        };
        assert_eq!(
            name.as_ref().map(super::config::InstanceName::as_str),
            Some("vm")
        );
        assert!(mode.is_none());
        assert!(!restart);
        assert!(!no_agents);

        let cli = parse(&["network", "vm", "isolated", "--restart", "--no-agents"]);
        let super::Commands::Network { mode, restart, .. } = cli.command else {
            panic!("expected Network variant");
        };
        assert_eq!(mode, Some(super::config::FirecrackerNetworkMode::Isolated));
        assert!(restart);
    }

    #[test]
    fn network_rejects_invalid_or_incomplete_transitions() {
        assert!(super::Cli::try_parse_from(["coop", "network", "vm", "offline"]).is_err());
        assert!(super::Cli::try_parse_from(["coop", "network", "vm", "--restart"]).is_err());
        assert!(
            super::Cli::try_parse_from(["coop", "network", "vm", "isolated", "--no-agents",])
                .is_err()
        );
    }

    #[test]
    fn profiles_list_parses() {
        let cli = parse(&["profiles", "list"]);
        let super::Commands::Profiles { action } = cli.command else {
            panic!("expected Profiles variant");
        };
        assert!(matches!(
            action,
            Some(super::ProfilesAction::List { json: false })
        ));
    }

    #[test]
    fn profiles_list_json_flag_parses() {
        let cli = parse(&["profiles", "list", "--json"]);
        let super::Commands::Profiles { action } = cli.command else {
            panic!("expected Profiles variant");
        };
        assert!(matches!(
            action,
            Some(super::ProfilesAction::List { json: true })
        ));
    }

    #[test]
    fn profiles_bare_defaults_to_list() {
        let cli = parse(&["profiles"]);
        let super::Commands::Profiles { action } = cli.command else {
            panic!("expected Profiles variant");
        };
        assert!(
            action.is_none(),
            "bare `profiles` should have no action (defaults to List at dispatch)"
        );
    }

    #[test]
    fn profiles_show_parses() {
        let cli = parse(&["profiles", "show", "rust"]);
        let super::Commands::Profiles { action } = cli.command else {
            panic!("expected Profiles variant");
        };
        let Some(super::ProfilesAction::Show { name }) = action else {
            panic!("expected Show variant");
        };
        assert_eq!(name, "rust");
    }

    #[test]
    fn profiles_show_requires_name() {
        let err = parse_err(&["profiles", "show"]);
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn uninstall_subcommand_parses() {
        let cli = parse(&["uninstall"]);
        let super::Commands::Uninstall {
            yes,
            keep_data,
            purge,
        } = cli.command
        else {
            panic!("expected Uninstall variant");
        };
        assert!(!yes);
        assert!(!keep_data);
        assert!(!purge);
    }

    #[test]
    fn uninstall_yes_flag_parses() {
        let cli = parse(&["uninstall", "--yes"]);
        let super::Commands::Uninstall { yes, .. } = cli.command else {
            panic!("expected Uninstall variant");
        };
        assert!(yes);
    }

    #[test]
    fn uninstall_short_y_flag_parses() {
        let cli = parse(&["uninstall", "-y"]);
        let super::Commands::Uninstall { yes, .. } = cli.command else {
            panic!("expected Uninstall variant");
        };
        assert!(yes);
    }

    #[test]
    fn uninstall_keep_data_flag_parses() {
        let cli = parse(&["uninstall", "--keep-data"]);
        let super::Commands::Uninstall { keep_data, .. } = cli.command else {
            panic!("expected Uninstall variant");
        };
        assert!(keep_data);
    }

    #[test]
    fn uninstall_purge_flag_parses() {
        let cli = parse(&["uninstall", "--purge"]);
        let super::Commands::Uninstall { purge, .. } = cli.command else {
            panic!("expected Uninstall variant");
        };
        assert!(purge);
    }

    #[test]
    fn uninstall_keep_data_and_purge_conflict() {
        let err = parse_err(&["uninstall", "--keep-data", "--purge"]);
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn completions_subcommand_parses_each_shell() {
        for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
            let cli = parse(&["completions", shell]);
            let super::Commands::Completions { shell: parsed } = cli.command else {
                panic!("expected Completions variant for {shell}");
            };
            assert_eq!(parsed.to_string(), shell);
        }
    }

    #[test]
    fn completions_subcommand_requires_shell() {
        let err = parse_err(&["completions"]);
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn up_subcommand_parses_defaults() {
        let cli = parse(&["up"]);
        let super::Commands::Up {
            dir,
            name,
            copy,
            mount,
            extra_mount,
            ..
        } = cli.command
        else {
            panic!("expected Up variant");
        };
        assert_eq!(dir, None);
        assert!(name.is_none());
        assert!(!copy);
        assert!(!mount);
        assert!(extra_mount.is_empty());
    }

    #[test]
    fn up_subcommand_parses_project_and_mount_mode() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cli = parse(&[
            "up",
            tmp.path().to_str().unwrap(),
            "--mount",
            "--name",
            "named-project",
        ]);
        let super::Commands::Up {
            dir, name, mount, ..
        } = cli.command
        else {
            panic!("expected Up variant");
        };
        assert_eq!(dir.as_deref(), tmp.path().to_str());
        assert_eq!(
            name.as_ref().map(super::config::InstanceName::as_str),
            Some("named-project")
        );
        assert!(mount);
    }

    #[test]
    fn up_copy_and_mount_conflict() {
        let err = parse_err(&["up", "--copy", "--mount"]);
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn up_new_instance_parses_with_explicit_name() {
        let cli = parse(&["up", "--name", "worker-2", "--new-instance"]);
        let super::Commands::Up {
            name, new_instance, ..
        } = cli.command
        else {
            panic!("expected Up variant");
        };
        assert_eq!(
            name.as_ref().map(super::config::InstanceName::as_str),
            Some("worker-2")
        );
        assert!(new_instance);
    }

    #[test]
    fn up_rejects_option_shaped_instance_name() {
        let err = parse_err(&["up", "--name=--all"]);
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        assert!(err.to_string().contains("must not start with '-'"));
    }

    #[test]
    fn up_rejects_leading_underscore_instance_name() {
        let err = parse_err(&["up", "--name", "_worker"]);
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        assert!(err.to_string().contains("invalid character '_'"));
    }

    #[test]
    fn up_new_instance_requires_explicit_name() {
        let err = parse_err(&["up", "--new-instance"]);
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn up_git_repo_parses_as_workspace_source() {
        let cli = parse(&[
            "up",
            "--git-repo",
            "https://github.com/trailofbits/coop.git",
        ]);
        let super::Commands::Up { git_repo, .. } = cli.command else {
            panic!("expected Up variant");
        };
        assert_eq!(
            git_repo.as_deref(),
            Some("https://github.com/trailofbits/coop.git")
        );
    }

    #[test]
    fn up_pat_entry_is_validated_and_conflicts_with_no_github() {
        let cli = parse(&[
            "up",
            "--git-repo",
            "https://github.com/a/b.git",
            "--pat-entry",
            "a/b",
        ]);
        let super::Commands::Up { pat_entry, .. } = cli.command else {
            panic!("expected Up")
        };
        assert_eq!(
            pat_entry.as_ref().map(super::github_repo::RepoSlug::as_str),
            Some("a/b")
        );
        assert!(
            parse_err(&["up", "--pat-entry", "invalid"]).kind()
                == clap::error::ErrorKind::ValueValidation
        );
        assert!(
            parse_err(&["up", "--pat-entry", "a/b", "--no-github"]).kind()
                == clap::error::ErrorKind::ArgumentConflict
        );
    }

    #[test]
    fn up_git_repo_conflicts_with_local_workspace_sources() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let err = parse_err(&[
            "up",
            tmp.path().to_str().unwrap(),
            "--git-repo",
            "https://github.com/trailofbits/coop.git",
        ]);
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);

        let err = parse_err(&[
            "up",
            "--git-repo",
            "https://github.com/trailofbits/coop.git",
            "--mount",
        ]);
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn devcontainer_interface_is_removed() {
        assert!(matches!(parse(&["up"]).command, super::Commands::Up { .. }));
        for (args, expected) in [
            (
                &["devcontainer", "check", "file.json"][..],
                clap::error::ErrorKind::InvalidSubcommand,
            ),
            (
                &["up", "--devcontainer", "file.json"][..],
                clap::error::ErrorKind::UnknownArgument,
            ),
            (
                &["up", "--no-devcontainer"][..],
                clap::error::ErrorKind::UnknownArgument,
            ),
            (
                &["up", "--dry-run"][..],
                clap::error::ErrorKind::UnknownArgument,
            ),
            (
                &["up", "--json"][..],
                clap::error::ErrorKind::UnknownArgument,
            ),
            (
                &["setup", "--workspace", "."][..],
                clap::error::ErrorKind::UnknownArgument,
            ),
            (
                &["setup", "--devcontainer", "file.json"][..],
                clap::error::ErrorKind::UnknownArgument,
            ),
            (
                &["setup", "--no-devcontainer"][..],
                clap::error::ErrorKind::UnknownArgument,
            ),
            (
                &["setup", "--dry-run"][..],
                clap::error::ErrorKind::UnknownArgument,
            ),
            (
                &["start", "--devcontainer", "file.json"][..],
                clap::error::ErrorKind::UnknownArgument,
            ),
            (
                &["start", "--no-devcontainer"][..],
                clap::error::ErrorKind::UnknownArgument,
            ),
            (
                &["start", "--dry-run"][..],
                clap::error::ErrorKind::UnknownArgument,
            ),
            (
                &["start", "--json"][..],
                clap::error::ErrorKind::UnknownArgument,
            ),
        ] {
            let kind = parse_err(args).kind();
            assert_eq!(kind, expected, "unexpected clap error for {args:?}");
        }
    }
}
