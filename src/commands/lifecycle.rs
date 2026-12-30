//! VM lifecycle commands: up / start / stop / destroy / shell / exec / status / list / resize.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::json;
use super::{merge_runtime_guest_env, purge_all_data};
use crate::backend::VmBackend as _;
use crate::{
    backend, config, github_repo, guest, guest_env_state, model_state, pat_prompt, port_forward,
    prompt, proxy, proxy_state, setup, signal, ssh, workspace,
};

pub(crate) struct UpOpts<'a> {
    pub(crate) dir: Option<&'a str>,
    pub(crate) name: Option<&'a config::InstanceName>,
    pub(crate) new_instance: bool,
    pub(crate) transport: ProjectTransport,
    pub(crate) extra_mount: Vec<config::Mount>,
    pub(crate) git_repo: Option<&'a str>,
    pub(crate) pat_entry: Option<&'a github_repo::RepoSlug>,
    pub(crate) vcpus: Option<u8>,
    pub(crate) mem: Option<config::VmMemory>,
    pub(crate) disk: Option<config::GiB>,
    /// Explicit `--image NAME`, or `None` when unset. `None` selects the
    /// profile-derived image when `--profile` is given, else the default.
    pub(crate) image: Option<config::ImageName>,
    pub(crate) profile_target: Option<ProfileImageTarget>,
    pub(crate) runtime: UpRuntimeOpts,
}

impl UpOpts<'_> {
    /// The image a newly-created instance should use: the profile-derived
    /// image if `--profile` was given, else the explicit `--image`, else the
    /// default image.
    fn effective_image(&self) -> config::ImageName {
        self.profile_target
            .as_ref()
            .map(|t| t.image.clone())
            .or_else(|| self.image.clone())
            .unwrap_or_else(config::default_image_name)
    }
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent CLI switches, not mutually exclusive lifecycle states"
)]
pub(crate) struct UpRuntimeOpts {
    pub(crate) no_agents: bool,
    pub(crate) no_github: bool,
    pub(crate) exclude_git: bool,
    pub(crate) no_prompt: bool,
    pub(crate) forward_ports: Vec<config::PortForward>,
    pub(crate) post_start: Option<String>,
    pub(crate) guest_env: Vec<(guest_env_state::EnvVarName, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProjectTransport {
    Copy,
    Mount,
}

pub(crate) struct ProfileImageTarget {
    profiles: Vec<String>,
    image: config::ImageName,
}

impl ProfileImageTarget {
    pub(crate) fn new(profiles: &[String]) -> Result<Self> {
        let profiles = canonical_profile_list(profiles);
        let image = config::ImageName::new(&profiles.join("-")).with_context(|| {
            format!(
                "Cannot derive an image name from profile list: {}",
                profiles.join(", ")
            )
        })?;
        Ok(Self { profiles, image })
    }
}

fn canonical_profile_list(profiles: &[String]) -> Vec<String> {
    let mut names = profiles.to_vec();
    names.sort();
    names.dedup();
    names
}

/// Project-oriented start: ensure DIR has a matching environment.
///
/// Unlike `start`, `up` treats the project directory as identity and keeps
/// transport explicit. Existing instances are found by their recorded
/// `workspace.json` host path unless `--new-instance` requests a separate,
/// explicitly named environment for the same source tree; creation-only
/// inputs are only applied when no matching instance exists.
pub(crate) fn cmd_up(
    be: &backend::PlatformBackend,
    cfg: &mut config::CoopConfig,
    config_path: &Path,
    opts: &UpOpts<'_>,
) -> Result<()> {
    if let Some(repo_url) = opts.git_repo {
        return cmd_up_git_repo(be, cfg, config_path, opts, repo_url);
    }

    let transport = opts.transport;
    let project_dir = resolve_project_dir(opts.dir)?;

    if !opts.new_instance
        && let Some(inst) = find_workspace_instance(cfg, &project_dir)?
    {
        if opts.pat_entry.is_some() {
            bail!(
                "--pat-entry applies only when creating a VM; use coop github assign-pat --vm {} --repo OWNER/REPO",
                inst.name
            );
        }
        ensure_up_project_name_matches(&inst, &project_dir, opts)?;
        ensure_up_existing_inputs_are_compatible(&inst, transport, opts)?;
        if be.is_running(&inst) {
            reject_running_up_restart_inputs(&inst, opts)?;
            ensure_running_disk_growth_complete(&inst)?;
            resume_running_creation(be, cfg, &inst)?;
            tracing::info!(
                "Instance '{}' is already running for {}",
                inst.name,
                project_dir.display()
            );
            return Ok(());
        }

        let mut restart_opts = runtime_start_opts_from_up(opts, config_path);
        apply_runtime_guest_env(cfg, &opts.runtime.guest_env, &mut restart_opts);
        restart_instance(be, cfg, &inst, &restart_opts)?;
        return Ok(());
    }

    ensure_profile_image(be, cfg, opts.profile_target.as_ref())?;

    create_up_instance(be, cfg, config_path, opts, &project_dir)
}

fn ensure_running_disk_growth_complete(inst: &config::Instance) -> Result<()> {
    anyhow::ensure!(
        !crate::disk_growth::is_pending(inst)?,
        "Disk growth is pending for running instance '{}'. Stop it with `coop stop {}`, then retry `coop start {}` before resuming setup",
        inst.name,
        inst.name,
        inst.name,
    );
    Ok(())
}

fn cmd_up_git_repo(
    be: &backend::PlatformBackend,
    cfg: &mut config::CoopConfig,
    config_path: &Path,
    opts: &UpOpts<'_>,
    repo_url: &str,
) -> Result<()> {
    backend::validate_clone_url(repo_url)?;
    if !opts.new_instance
        && let Some(inst) = find_git_repo_instance(cfg, repo_url)?
    {
        if opts.pat_entry.is_some() {
            bail!(
                "--pat-entry applies only when creating a VM; use coop github assign-pat --vm {} --repo OWNER/REPO",
                inst.name
            );
        }
        ensure_up_git_repo_name_matches(&inst, repo_url, opts)?;
        ensure_up_existing_inputs_are_compatible_for_git_repo(&inst, opts)?;
        if be.is_running(&inst) {
            reject_running_up_restart_inputs(&inst, opts)?;
            ensure_running_disk_growth_complete(&inst)?;
            resume_running_creation(be, cfg, &inst)?;
            tracing::info!(
                "Instance '{}' is already running for {}",
                inst.name,
                backend::safe_clone_url(repo_url)
            );
            return Ok(());
        }

        let mut restart_opts = runtime_start_opts_from_up(opts, config_path);
        apply_runtime_guest_env(cfg, &opts.runtime.guest_env, &mut restart_opts);
        restart_instance(be, cfg, &inst, &restart_opts)?;
        return Ok(());
    }

    ensure_profile_image(be, cfg, opts.profile_target.as_ref())?;
    create_git_repo_instance(be, cfg, config_path, opts, repo_url)
}

fn create_up_instance(
    be: &backend::PlatformBackend,
    cfg: &mut config::CoopConfig,
    config_path: &Path,
    opts: &UpOpts<'_>,
    project_dir: &Path,
) -> Result<()> {
    apply_vm_overrides(cfg, opts.vcpus, opts.mem, None)?;
    let persisted_guest_env = merge_runtime_guest_env(cfg, &opts.runtime.guest_env);
    let (workspace_dir, mounts) = match opts.transport {
        ProjectTransport::Copy => (
            Some(project_dir_to_str(project_dir)?),
            workspace::ValidatedMounts::copied_project(opts.extra_mount.clone())?,
        ),
        ProjectTransport::Mount => (
            None,
            workspace::ValidatedMounts::mounted_project(project_dir, opts.extra_mount.clone())?,
        ),
    };

    let start_opts = StartOpts {
        name: None,
        workspace_dir: workspace_dir.as_deref(),
        git_repo: None,
        pat_entry: opts.pat_entry,
        no_agents: opts.runtime.no_agents,
        no_prompt: opts.runtime.no_prompt,
        disk: opts.disk,
        mounts: mounts.into_vec(),
        exclude_git: opts.runtime.exclude_git,
        forward_ports: opts.runtime.forward_ports.clone(),
        config_path,
        post_start_override: opts.runtime.post_start.as_deref(),
        persisted_guest_env,
    };

    allocate_and_start(
        be,
        cfg,
        opts.name,
        &opts.effective_image(),
        Some(project_dir),
        &start_opts,
    )
    .map(|_| ())
}

fn create_git_repo_instance(
    be: &backend::PlatformBackend,
    cfg: &mut config::CoopConfig,
    config_path: &Path,
    opts: &UpOpts<'_>,
    repo_url: &str,
) -> Result<()> {
    apply_vm_overrides(cfg, opts.vcpus, opts.mem, None)?;
    let persisted_guest_env = merge_runtime_guest_env(cfg, &opts.runtime.guest_env);
    let mounts = workspace::ValidatedMounts::git_repo_clone(opts.extra_mount.clone())?.into_vec();

    let start_opts = StartOpts {
        name: None,
        workspace_dir: None,
        git_repo: Some(repo_url),
        pat_entry: opts.pat_entry,
        no_agents: opts.runtime.no_agents,
        no_prompt: opts.runtime.no_prompt,
        disk: opts.disk,
        mounts,
        exclude_git: opts.runtime.exclude_git,
        forward_ports: opts.runtime.forward_ports.clone(),
        config_path,
        post_start_override: opts.runtime.post_start.as_deref(),
        persisted_guest_env,
    };

    allocate_and_start(
        be,
        cfg,
        opts.name,
        &opts.effective_image(),
        None,
        &start_opts,
    )
    .map(|_| ())
}

fn ensure_profile_image(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    target: Option<&ProfileImageTarget>,
) -> Result<()> {
    let Some(target) = target else {
        return Ok(());
    };
    let resolved_profiles = guest::resolve_profiles(&target.profiles, &cfg.profiles)?;
    let _guard = signal::install_handlers();
    be.setup(
        cfg,
        &setup::SetupOptions {
            skip_confirm: true,
            rebuild: false,
            agents: None,
            profiles: resolved_profiles,
            extra_packages: Vec::new(),
            post_install: None,
            image: target.image.clone(),
            guest_user: guest::GuestUser::default(),
            builder_timeout: None,
        },
    )
}

fn resolve_project_dir(dir: Option<&str>) -> Result<PathBuf> {
    let path = match dir {
        Some(dir) => PathBuf::from(dir),
        None => std::env::current_dir().context("Failed to read current directory")?,
    };
    let canonical = path
        .canonicalize()
        .with_context(|| format!("Failed to resolve project directory {}", path.display()))?;
    anyhow::ensure!(
        canonical.is_dir(),
        "Project directory is not a directory: {}",
        canonical.display()
    );
    Ok(canonical)
}

fn project_dir_to_str(project_dir: &Path) -> Result<String> {
    project_dir
        .to_str()
        .map(ToOwned::to_owned)
        .with_context(|| format!("Project path is not valid UTF-8: {}", project_dir.display()))
}

fn runtime_start_opts_from_up<'a>(opts: &'a UpOpts<'_>, config_path: &'a Path) -> StartOpts<'a> {
    StartOpts {
        name: None,
        workspace_dir: None,
        git_repo: None,
        pat_entry: None,
        no_agents: opts.runtime.no_agents,
        no_prompt: opts.runtime.no_prompt,
        disk: None,
        mounts: Vec::new(),
        exclude_git: false,
        forward_ports: opts.runtime.forward_ports.clone(),
        config_path,
        post_start_override: opts.runtime.post_start.as_deref(),
        persisted_guest_env: std::collections::BTreeMap::new(),
    }
}

pub(crate) fn apply_runtime_guest_env(
    cfg: &mut config::CoopConfig,
    cli_guest_env: &[(guest_env_state::EnvVarName, String)],
    start_opts: &mut StartOpts<'_>,
) {
    start_opts.persisted_guest_env = merge_runtime_guest_env(cfg, cli_guest_env);
}

fn ensure_up_existing_inputs_are_compatible(
    inst: &config::Instance,
    transport: ProjectTransport,
    opts: &UpOpts<'_>,
) -> Result<()> {
    if let Some(image) = &opts.image
        && inst.image != *image
    {
        bail!(
            "Instance '{}' already exists for this project using image '{}'. \
             `coop up --image {}` only applies when creating a new instance.\n\
             Use `coop destroy {}` first to recreate it with a different image.",
            inst.name,
            inst.image,
            image,
            inst.name,
        );
    }
    if let Some(target) = &opts.profile_target
        && inst.image != target.image
    {
        bail!(
            "Instance '{}' already exists for this project using image '{}'. \
             `coop up --profile {}` would use image '{}', but profiles only apply when creating a new instance.\n\
             Use `coop destroy {}` first to recreate it with those profiles.",
            inst.name,
            inst.image,
            target.profiles.join(","),
            target.image,
            inst.name,
        );
    }
    if opts.disk.is_some()
        || opts.vcpus.is_some()
        || opts.mem.is_some()
        || !opts.extra_mount.is_empty()
        || opts.runtime.exclude_git
    {
        bail!(
            "Instance '{}' already exists for this project. \
             --vcpus, --mem, --disk, --extra-mount, and --exclude-git only apply when creating a new instance.\n\
             To change memory, vCPUs, or disk on the existing instance, \
             stop it and run `coop resize`. Otherwise `coop destroy {}` \
             first to recreate it with those options.",
            inst.name,
            inst.name,
        );
    }

    let Some(state) =
        workspace::try_load_or_warn(inst, "project transport check will skip this instance")
    else {
        return Ok(());
    };
    let existing = match state.source {
        workspace::WorkspaceSource::Workspace { .. } => ProjectTransport::Copy,
        workspace::WorkspaceSource::Mount { .. } => ProjectTransport::Mount,
        workspace::WorkspaceSource::GitRepo { .. } => return Ok(()),
    };
    if existing != transport {
        let existing = match existing {
            ProjectTransport::Copy => "copy",
            ProjectTransport::Mount => "mount",
        };
        let requested = match transport {
            ProjectTransport::Copy => "copy",
            ProjectTransport::Mount => "mount",
        };
        bail!(
            "Instance '{}' already exists for this project using {existing} transport, \
             but this command requested {requested}.\n\
             Re-run with the original transport, or `coop destroy {}` first to recreate it.",
            inst.name,
            inst.name,
        );
    }
    Ok(())
}

fn ensure_up_existing_inputs_are_compatible_for_git_repo(
    inst: &config::Instance,
    opts: &UpOpts<'_>,
) -> Result<()> {
    if let Some(image) = &opts.image
        && inst.image != *image
    {
        bail!(
            "Instance '{}' already exists for this git repo using image '{}'. \
             `coop up --image {}` only applies when creating a new instance.\n\
             Use `coop destroy {}` first to recreate it with a different image.",
            inst.name,
            inst.image,
            image,
            inst.name,
        );
    }
    if let Some(target) = &opts.profile_target
        && inst.image != target.image
    {
        bail!(
            "Instance '{}' already exists for this git repo using image '{}'. \
             `coop up --profile {}` would use image '{}', but profiles only apply when creating a new instance.\n\
             Use `coop destroy {}` first to recreate it with those profiles.",
            inst.name,
            inst.image,
            target.profiles.join(","),
            target.image,
            inst.name,
        );
    }
    if opts.disk.is_some()
        || opts.vcpus.is_some()
        || opts.mem.is_some()
        || !opts.extra_mount.is_empty()
    {
        bail!(
            "Instance '{}' already exists for this git repo. \
             --vcpus, --mem, --disk, and --extra-mount only \
             apply when creating a new instance.\n\
             To change memory, vCPUs, or disk on the existing instance, \
             stop it and run `coop resize`. Otherwise `coop destroy {}` \
             first to recreate it with those options.",
            inst.name,
            inst.name,
        );
    }
    Ok(())
}

fn ensure_up_project_name_matches(
    inst: &config::Instance,
    project_dir: &Path,
    opts: &UpOpts<'_>,
) -> Result<()> {
    if let Some(name) = opts.name {
        anyhow::ensure!(
            &inst.name == name,
            "Project {} is already associated with instance '{}', not '{}'.",
            project_dir.display(),
            inst.name,
            name,
        );
    }
    Ok(())
}

fn ensure_up_git_repo_name_matches(
    inst: &config::Instance,
    repo_url: &str,
    opts: &UpOpts<'_>,
) -> Result<()> {
    if let Some(name) = opts.name {
        anyhow::ensure!(
            &inst.name == name,
            "Git repo {} is already associated with instance '{}', not '{}'.",
            backend::safe_clone_url(repo_url),
            inst.name,
            name,
        );
    }
    Ok(())
}

fn up_has_restart_only_inputs(opts: &UpOpts<'_>) -> bool {
    opts.runtime.no_agents
        || opts.runtime.no_github
        || !opts.runtime.forward_ports.is_empty()
        || opts.runtime.post_start.is_some()
        || !opts.runtime.guest_env.is_empty()
}

fn reject_running_up_restart_inputs(inst: &config::Instance, opts: &UpOpts<'_>) -> Result<()> {
    if up_has_restart_only_inputs(opts) {
        bail!(
            "Instance '{}' is already running for this project. \
             --no-agents, --no-github, --forward-port, --post-start, and --env only take \
             effect during start or restart.\n\
             Run `coop stop {}` first, then repeat `coop up` with those options.",
            inst.name,
            inst.name,
        );
    }
    Ok(())
}

/// Find the (single) instance whose persisted workspace state's `host_path`
/// matches `workspace` (after canonicalisation). Returns `None` when no
/// instance has been started for this directory; bails when multiple do
/// (the caller has to pick one explicitly).
fn find_workspace_instance(
    cfg: &config::CoopConfig,
    workspace: &Path,
) -> Result<Option<config::Instance>> {
    let canonical = workspace
        .canonicalize()
        .with_context(|| format!("Failed to resolve workspace path {}", workspace.display()))?;
    let instances = cfg.list_instances()?;
    let mut matching: Vec<config::Instance> = instances
        .into_iter()
        .filter(|inst| {
            workspace::try_load_or_warn(inst, "workspace-affinity matching will skip this instance")
                .and_then(|s| s.source.host_path().map(Path::to_path_buf))
                .is_some_and(|hp| hp == canonical)
        })
        .collect();
    match matching.len() {
        0 => Ok(None),
        1 => Ok(Some(matching.swap_remove(0))),
        _ => {
            let names: Vec<_> = matching.iter().map(|i| i.name.as_str()).collect();
            bail!(
                "Multiple instances share workspace {}:\n  {}\n\
                 Pick one explicitly with `coop start <name>` (for a stopped\n\
                 instance) or `coop shell <name>` (for a running one).",
                canonical.display(),
                names.join(", "),
            )
        }
    }
}

fn find_git_repo_instance(
    cfg: &config::CoopConfig,
    repo_url: &str,
) -> Result<Option<config::Instance>> {
    let instances = cfg.list_instances()?;
    let mut matching: Vec<config::Instance> = instances
        .into_iter()
        .filter(|inst| {
            workspace::try_load_or_warn(inst, "git-repo matching will skip this instance")
                .is_some_and(|s| {
                    matches!(
                        s.source,
                        workspace::WorkspaceSource::GitRepo { ref url } if url.as_str() == repo_url
                    )
                })
        })
        .collect();
    match matching.len() {
        0 => Ok(None),
        1 => Ok(Some(matching.swap_remove(0))),
        _ => {
            let names: Vec<_> = matching.iter().map(|i| i.name.as_str()).collect();
            bail!(
                "Multiple instances share git repo {}:\n  {}\n\
                 Pick one explicitly with `coop start <name>` (for a stopped\n\
                 instance) or `coop shell <name>` (for a running one).",
                backend::safe_clone_url(repo_url),
                names.join(", "),
            )
        }
    }
}

pub(crate) fn apply_vm_overrides(
    cfg: &mut config::CoopConfig,
    vcpus: Option<u8>,
    mem: Option<config::VmMemory>,
    template_size: Option<config::GiB>,
) -> Result<()> {
    if let Some(v) = vcpus {
        cfg.vm.vcpu_count = std::num::NonZeroU8::new(v).context("--vcpus must be > 0")?;
    }
    if let Some(m) = mem {
        cfg.vm.mem_size_mib = m;
    }
    if let Some(ts) = template_size {
        cfg.vm.template_size_gib = ts;
    }
    Ok(())
}

pub(crate) struct StartOpts<'a> {
    pub(crate) name: Option<&'a config::InstanceName>,
    pub(crate) workspace_dir: Option<&'a str>,
    pub(crate) git_repo: Option<&'a str>,
    pub(crate) pat_entry: Option<&'a github_repo::RepoSlug>,
    pub(crate) no_agents: bool,
    /// Skip the interactive VM PAT binding prompt.
    pub(crate) no_prompt: bool,
    pub(crate) disk: Option<config::GiB>,
    pub(crate) mounts: Vec<config::Mount>,
    pub(crate) exclude_git: bool,
    /// Per-start forwards from `--forward-port`. Merged with
    /// `cfg.forward_ports` at start time (CLI overrides on guest-port
    /// collision).
    pub(crate) forward_ports: Vec<config::PortForward>,
    /// Path to the on-disk config file. Re-read after the binding prompt
    /// in case the wizard added a new `[github.pat."..."]` entry.
    pub(crate) config_path: &'a Path,
    /// CLI override for `post_start` from `config.toml`. `None` means
    /// "use the configured value (if any)"; `Some` always wins.
    pub(crate) post_start_override: Option<&'a str>,
    pub(crate) persisted_guest_env: std::collections::BTreeMap<guest_env_state::EnvVarName, String>,
}

fn restart_has_ignored_creation_flags(opts: &StartOpts<'_>) -> bool {
    let workspace_was_restart_key = opts.name.is_none() && opts.workspace_dir.is_some();
    opts.workspace_dir.is_some() && !workspace_was_restart_key
}

fn no_stopped_instance_message(opts: &StartOpts<'_>, workspace_path: Option<&Path>) -> String {
    let mut msg = if let Some(name) = opts.name {
        format!("No stopped instance named '{name}' exists.")
    } else if let Some(path) = workspace_path {
        format!(
            "No stopped instance is associated with workspace {}.",
            path.display()
        )
    } else {
        "No stopped instances exist.".to_string()
    };

    if let Some(path) = workspace_path {
        msg.push_str("\nCreate or reconnect to this project with:\n  coop up ");
        msg.push_str(&path.display().to_string());
    } else {
        msg.push_str("\nCreate or reconnect to a project with:\n  coop up [DIR]");
    }
    msg.push_str("\nUse `coop list` to see existing instances.");
    msg
}

fn creation_options_rejected_message(inst: &config::Instance) -> String {
    format!(
        "Instance '{}' already exists (stopped). These creation options \
         would be silently \
         ignored on restart.\n\
         To apply new options, destroy the instance first:\n  \
         coop destroy {0}\n  coop up [DIR]",
        inst.name,
    )
}

pub(crate) fn preflight_start_target(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    opts: &StartOpts<'_>,
) -> Result<()> {
    let ws_path = opts.workspace_dir.map(Path::new);

    let Some(inst) = find_stopped_instance(be, cfg, opts.name, ws_path)? else {
        bail!("{}", no_stopped_instance_message(opts, ws_path));
    };

    if restart_has_ignored_creation_flags(opts) {
        bail!("{}", creation_options_rejected_message(&inst));
    }

    Ok(())
}

pub(crate) fn cmd_start(
    be: &backend::PlatformBackend,
    cfg: &mut config::CoopConfig,
    opts: &StartOpts<'_>,
) -> Result<config::Instance> {
    let ws_path = opts.workspace_dir.map(Path::new);

    let Some(inst) = find_stopped_instance(be, cfg, opts.name, ws_path)? else {
        bail!("{}", no_stopped_instance_message(opts, ws_path));
    };

    let has_ignored_flags = restart_has_ignored_creation_flags(opts);
    if has_ignored_flags {
        bail!("{}", creation_options_rejected_message(&inst));
    }

    restart_instance(be, cfg, &inst, opts)?;
    Ok(inst)
}

/// Allocate a fresh instance and run the first-boot start, cleaning up any
/// partial state on error. Used by project-oriented `coop up` flows.
fn allocate_and_start(
    be: &backend::PlatformBackend,
    cfg: &mut config::CoopConfig,
    name: Option<&config::InstanceName>,
    image: &config::ImageName,
    workspace_path: Option<&Path>,
    opts: &StartOpts<'_>,
) -> Result<config::Instance> {
    {
        let _image_lock = setup::lock_image_publication(cfg, image)?;
        // Validate before persisting an instance: old Firecracker images do not
        // necessarily contain the guest listener required by vsock control.
        be.validate_image_control(cfg, image, cfg.vm.firecracker_control)?;
        cfg.validate_and_warn_for_agents(&setup::TemplateConfig::load_for(cfg, image)?.agents)?;
    }
    let (inst, _provisioning) =
        allocate_up_instance(cfg, name, image, workspace_path, opts.git_repo)?;
    tracing::info!("Starting instance '{}' (index {})", inst.name, inst.index);

    let _guard = signal::install_handlers();
    // Revalidate under the image lock before consuming the image. A commit
    // could have replaced it after the pre-allocation check.
    let result = start_instance(be, &mut *cfg, &inst, opts, Some(image));

    if let Err(error) = &result
        && error.is::<crate::creation_hooks::CreationIncomplete>()
    {
        return result.map(|()| inst);
    }
    if let Err(error) = &result {
        match crate::disk_growth::is_pending(&inst) {
            #[cfg(not(target_os = "macos"))]
            Ok(false) if error.is::<crate::disk_growth::GrowthGateError>() => {
                crate::proxy::stop_checked(&inst)?;
                return Err(anyhow::anyhow!(
                    "Failed to start instance '{}': {error:#}. Guest growth or its completion record is uncertain; the instance and disk were retained. Check `coop status {}` and `coop logs {}` before continuing",
                    inst.name,
                    inst.name,
                    inst.name,
                ));
            }
            Ok(true) => {
                crate::proxy::stop_checked(&inst).with_context(|| {
                    format!(
                        "Guest growth failed for '{}'; instance data was retained, but credential proxy cleanup is incomplete",
                        inst.name
                    )
                })?;
                return Err(anyhow::anyhow!(
                    "Failed to start instance '{}': {error:#}. Disk growth is still pending; the instance and its disk were retained. Check `coop status {}` and `coop logs {}`. If the VM is running, use `coop shell {}` for diagnosis; stop it before retrying growth",
                    inst.name,
                    inst.name,
                    inst.name,
                    inst.name,
                ));
            }
            Err(marker_error) => {
                return Err(anyhow::anyhow!(
                    "Failed to start instance '{}': {error:#}. Could not inspect its disk growth intent ({marker_error:#}); instance data was retained for inspection",
                    inst.name
                ));
            }
            Ok(false) => {}
        }
    }
    if let Err(e) = &result {
        tracing::error!("Failed to start instance '{}': {e}", inst.name);
        if let Ok(target) = be.ssh_target(cfg, &inst) {
            port_forward::teardown_ssh_forwards(&inst, &target);
        }
        if let Err(cleanup_err) = crate::proxy::stop_checked(&inst) {
            return Err(anyhow::anyhow!(
                "Failed to start instance '{}': {e:#}; credential proxy cleanup is incomplete: {cleanup_err:#}; instance records were retained for retry",
                inst.name,
            ));
        }
        if let Err(cleanup_err) = be.destroy_instance(cfg, &inst) {
            tracing::warn!(
                "Failed-start cleanup retained instance '{}': {cleanup_err}",
                inst.name
            );
        }
        if let Err(ssh_err) = workspace::remove_ssh_config(&inst) {
            tracing::debug!("SSH config cleanup failed (non-fatal): {ssh_err}");
        }
    }

    result.map(|()| inst)
}

fn allocate_up_instance(
    cfg: &config::CoopConfig,
    name: Option<&config::InstanceName>,
    image: &config::ImageName,
    workspace_path: Option<&Path>,
    repo_url: Option<&str>,
) -> Result<(config::Instance, crate::fs_util::FileLock)> {
    let generated_name = repo_url.and_then(github_repo::git_repo_default_instance_name);
    let allocation_name = if let Some(name) = name {
        config::AllocationName::Explicit(name)
    } else if let Some(path) = workspace_path {
        config::AllocationName::Workspace(path)
    } else if let Some(name) = generated_name.as_ref() {
        config::AllocationName::Generated(name)
    } else {
        config::AllocationName::Index
    };
    cfg.allocate_for_provisioning(allocation_name, image)
}

/// Find a stopped instance to restart, if applicable.
///
/// With a name: returns the instance if it exists and is stopped,
/// errors if it's running, returns None if it doesn't exist.
///
/// With a workspace path (no name): looks up instances by their stored
/// workspace `host_path`. If a match is found and running, errors with
/// a helpful message. If stopped, returns it for restart. If no match,
/// returns None so the caller can report that `start` is restart-only.
///
/// With neither: returns the single stopped instance if exactly one
/// exists, errors if multiple stopped instances exist, returns None
/// if none exist.
fn find_stopped_instance(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    name: Option<&config::InstanceName>,
    workspace_dir: Option<&Path>,
) -> Result<Option<config::Instance>> {
    let mut instances = cfg.list_instances()?;

    if let Some(name) = name {
        let Some(inst) = instances.into_iter().find(|i| &i.name == name) else {
            return Ok(None);
        };
        if be.is_running(&inst) {
            bail!(
                "Instance '{name}' is already running.\n\
                 Use `coop shell {name}` to connect, or \
                 `coop stop {name}` first."
            );
        }
        return Ok(Some(inst));
    }

    // Workspace affinity: find instance by stored workspace path
    if let Some(ws_dir) = workspace_dir {
        let canonical = ws_dir
            .canonicalize()
            .with_context(|| format!("Failed to resolve workspace path {}", ws_dir.display()))?;

        let matching: Vec<usize> = instances
            .iter()
            .enumerate()
            .filter(|(_, inst)| {
                workspace::try_load_or_warn(
                    inst,
                    "workspace-affinity matching will skip this instance",
                )
                .and_then(|s| s.source.host_path().map(Path::to_path_buf))
                .is_some_and(|hp| hp == canonical)
            })
            .map(|(i, _)| i)
            .collect();

        match matching.len() {
            0 => {} // No match — fall through to allocate new instance
            1 => {
                let idx = matching[0];
                if be.is_running(&instances[idx]) {
                    let name = &instances[idx].name;
                    bail!(
                        "Instance '{name}' is already running with this workspace.\n\
                         Use `coop shell {name}` to connect."
                    );
                }
                return Ok(Some(instances.swap_remove(idx)));
            }
            _ => {
                let names: Vec<_> = matching
                    .iter()
                    .map(|&i| instances[i].name.as_str())
                    .collect();
                bail!(
                    "Multiple instances share workspace {}:\n  {}\n\
                     Specify which to restart: coop start <name>",
                    canonical.display(),
                    names.join(", "),
                );
            }
        }

        // No existing instance for this workspace — return None to allocate new
        return Ok(None);
    }

    let stopped: Vec<_> = instances
        .into_iter()
        .filter(|i| !be.is_running(i))
        .collect();

    match stopped.len() {
        0 => Ok(None),
        1 => Ok(stopped.into_iter().next()),
        _ => {
            let names: Vec<_> = stopped.iter().map(|i| i.name.as_str()).collect();
            bail!(
                "Multiple stopped instances exist: {}\n\
                 Specify which to restart: coop start <name>",
                names.join(", "),
            );
        }
    }
}

/// Restart a stopped instance: boot VM, wait for SSH, re-bootstrap guest tools.
fn restart_instance(
    be: &backend::PlatformBackend,
    cfg: &mut config::CoopConfig,
    inst: &config::Instance,
    opts: &StartOpts<'_>,
) -> Result<()> {
    crate::restore_intent::ensure_contract_ready(inst)?;
    cfg.validate_and_warn_for_agents(&inst.agents()?)?;
    let _provisioning = crate::creation_hooks::lock_provisioning(inst)?;
    let stopped = be.as_stopped(inst.clone())?;
    drop(restart_confirmed_instance(
        be,
        cfg,
        stopped,
        opts,
        RestartPurpose::Normal,
    )?);
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RestartPurpose {
    Normal,
    Resize,
}

#[expect(
    clippy::too_many_lines,
    reason = "normal and maintenance restarts share one lock-sensitive boot and forward sequence"
)]
fn restart_confirmed_instance(
    be: &backend::PlatformBackend,
    cfg: &mut config::CoopConfig,
    stopped: backend::StoppedInstance,
    opts: &StartOpts<'_>,
    purpose: RestartPurpose,
) -> Result<backend::InstanceOperationGuard> {
    let mut inst = stopped.instance().clone();
    tracing::info!("Restarting stopped instance '{}'", inst.name);
    preflight_isolated_bootstrap(cfg, &inst, opts.no_agents, backend::BootMode::Restart)?;

    let _guard = signal::install_handlers();

    // Interactive PAT binding cannot hold the operation lock. A resize
    // restarts without a prompt, so it retains the lock across disk mutation
    // and boot. The provisioning lock serializes ordinary coop starts while
    // an interactive restart re-acquires its stopped proof.
    let mut stopped = if purpose == RestartPurpose::Resize {
        stopped
    } else {
        drop(stopped);
        // The recorded workspace supplies a suggestion, never credential authority.
        let hint = if pat_prompt::RepoHint::needed(cfg, &inst) {
            pat_prompt::RepoHint::for_instance(&inst)
                .unwrap_or_else(|_| pat_prompt::RepoHint::unrecorded())
        } else {
            pat_prompt::RepoHint::unrecorded()
        };
        if inst.firecracker_network() != config::FirecrackerNetworkMode::Isolated {
            pat_prompt::maybe_prompt_existing_vm(
                cfg,
                opts.config_path,
                &inst,
                &hint,
                &pat_prompt::SystemPromptIo::new(opts.no_prompt),
            )?;
        }
        be.as_stopped(inst.clone())?
    };
    let current = cfg.resolve_instance(Some(&inst.name))?;
    *stopped.instance_mut() = current.clone();
    inst = current;
    preflight_isolated_bootstrap(cfg, &inst, opts.no_agents, backend::BootMode::Restart)?;

    // Re-apply the forward set the instance was last started with.
    // CLI `--forward-port` on a restart appends/overrides; otherwise the
    // saved set carries forward untouched.
    let saved = port_forward::ForwardsState::try_load(&inst)?
        .map(|s| s.forwards)
        .unwrap_or_default();
    let forwards = config::merge_forward_ports(&saved, &opts.forward_ports);
    port_forward::check_host_port_collisions(&forwards)?;

    // Re-apply the persisted guest-env set from the initial start. Current
    // versions persist CLI `--env`; legacy snapshots can also contain values
    // translated from devcontainer `containerEnv`. New start-time entries on
    // restart override per-key; the merged result is what gets persisted (and
    // forwarded for this restart's bootstrap).
    let saved_guest_env = guest_env_state::GuestEnvState::try_load(&inst)?
        .map(|s| s.entries)
        .unwrap_or_default();
    let mut merged_guest_env = saved_guest_env;
    for (key, value) in &opts.persisted_guest_env {
        merged_guest_env.insert(key.clone(), value.clone());
    }
    for (key, value) in &merged_guest_env {
        cfg.guest_env.insert(key.clone(), value.clone());
    }

    let files = if purpose == RestartPurpose::Normal {
        Some(crate::guest_files::StagedFiles::prepare(
            &cfg.guest_files,
            &backend::persisted_instance_guest_user(cfg, &inst)?,
            &[],
        )?)
    } else {
        None
    };
    crate::github_assignment::select(cfg, &inst)?;
    if purpose == RestartPurpose::Normal {
        crate::creation_hooks::set_preparation(&inst, crate::creation_hooks::Preparation::Waiting)?;
    }
    let operation = be.start_confirmed_stopped(cfg, stopped)?;

    signal::check_shutdown()?;

    let target = be.ssh_target(cfg, &inst)?;
    target
        .wait_until_ready(std::time::Duration::from_secs(30))
        .context("Guest booted but SSH is not accepting connections")?;

    signal::check_shutdown()?;

    // Keep an already-installed `coop-<name>` alias current. On Lima the
    // forwarded port changes across stop/start; this is a no-op rewrite on
    // Firecracker. Never installs a block the user didn't ask for.
    if let Err(e) = workspace::refresh_ssh_config_if_present(&target, &inst) {
        tracing::warn!("Failed to refresh SSH config for '{}': {e}", inst.name);
    }

    port_forward::ForwardsState {
        forwards: forwards.clone(),
    }
    .save(&inst)?;
    port_forward::spawn_ssh_forwards(&inst, &target, &forwards)?;

    guest_env_state::GuestEnvState {
        entries: merged_guest_env,
    }
    .save(&inst)?;

    if let Some(files) = files {
        files.install(&target)?;
    }
    bootstrap_on_boot(
        be,
        cfg,
        &inst,
        &target,
        opts.no_agents,
        backend::BootMode::Restart,
        true,
    )?;
    if purpose == RestartPurpose::Resize {
        anyhow::ensure!(
            be.as_running(cfg, inst.clone())?.is_some(),
            "Instance '{}' stopped during resize restart; the disk change remains recorded",
            inst.name
        );
        tracing::info!("Instance '{}' restarted after resize", inst.name);
        return Ok(operation);
    }
    // User-supplied creation and post-start hooks are intentionally outside
    // the lifecycle lock: they are unbounded guest commands, and holding the
    // lock would prevent a concurrent stop/destroy from recovering a hung
    // hook. Reacquire and revalidate before reporting restart success.
    drop(operation);
    let command = creation_post_start(be, cfg, &inst, opts.post_start_override)?;
    run_configured_post_start(cfg, &inst, &target, command.as_deref())?;

    let operation = backend::InstanceOperationGuard::acquire(&inst)?;
    anyhow::ensure!(
        be.as_running(cfg, inst.clone())?.is_some(),
        "Instance '{}' stopped while its post-start hooks were running",
        inst.name
    );

    tracing::info!(
        "Instance '{}' restarted — SSH: {}",
        inst.name,
        target.connection_description(),
    );
    Ok(operation)
}

/// Best-effort GitHub repo resolution for `coop start`.
///
/// Order: `--git-repo` URL → `--workspace` `.git/config` origin → first
/// `--mount` host path's `.git/config` origin → `None`.
///
/// The mount fallback matches the "first mount is the workspace"
/// convention used by `push`/`pull`. The result is only a prompt hint;
/// session and clone credentials require a VM binding.
fn resolve_start_repo(opts: &StartOpts<'_>) -> Result<Option<github_repo::RepoSlug>> {
    if let Some(url) = opts.git_repo
        && let Some(slug) = github_repo::parse_repo_slug_from_url(url)
    {
        return Ok(Some(slug));
    }
    if let Some(ws_dir) = opts.workspace_dir {
        let path = Path::new(ws_dir);
        if path.is_dir()
            && let Some(slug) = github_repo::detect_workspace_repo(path)?
        {
            return Ok(Some(slug));
        }
    }
    if let Some(m) = opts.mounts.first()
        && let Some(slug) = github_repo::detect_workspace_repo(&m.host_path)?
    {
        return Ok(Some(slug));
    }
    Ok(None)
}

fn start_instance(
    be: &backend::PlatformBackend,
    cfg: &mut config::CoopConfig,
    inst: &config::Instance,
    opts: &StartOpts<'_>,
    image_to_consume: Option<&config::ImageName>,
) -> Result<()> {
    #[cfg(target_os = "macos")]
    crate::lima::check_requested_mounts(cfg, &opts.mounts)?;
    if inst.firecracker_network() == config::FirecrackerNetworkMode::Isolated
        && opts.git_repo.is_some()
    {
        bail!(
            "--git-repo requires guest network access and is unavailable in isolated mode; \
             clone on the host and use workspace copy, prepare the image, or switch to open"
        );
    }
    // Read a Git origin only to suggest an entry for an interactive binding.
    let hint = if !pat_prompt::RepoHint::needed(cfg, inst) || opts.pat_entry.is_some() {
        pat_prompt::RepoHint::unrecorded()
    } else {
        pat_prompt::RepoHint::for_start(
            resolve_start_repo(opts)?,
            opts.git_repo,
            opts.workspace_dir
                .map(Path::new)
                .or_else(|| opts.mounts.first().map(|m| m.host_path.as_path())),
        )
    };
    pat_prompt::maybe_prompt_new_vm(
        cfg,
        opts.config_path,
        inst,
        &hint,
        opts.pat_entry,
        &pat_prompt::SystemPromptIo::new(opts.no_prompt),
    )?;

    // Forwards are checked up-front so an in-use host port fails fast,
    // before any VM cost is incurred. The actual `-L` tunnels are
    // established after SSH is ready (below).
    let forwards = config::merge_forward_ports(&cfg.forward_ports, &opts.forward_ports);
    port_forward::check_host_port_collisions(&forwards)?;

    let image_lock = image_to_consume
        .map(|image| setup::lock_image_publication(cfg, image))
        .transpose()?;
    if let Some(image) = image_to_consume {
        be.validate_image_control(cfg, image, cfg.vm.firecracker_control)?;
        let template = setup::TemplateConfig::load_for(cfg, image)?;
        inst.set_source_template(template)?;
    }
    preflight_isolated_bootstrap(cfg, inst, opts.no_agents, backend::BootMode::FirstBoot)?;
    let payload = BootPayload::prepare(
        be,
        cfg,
        &backend::persisted_instance_guest_user(cfg, inst)?,
        &opts.mounts,
        forwards,
    )?;
    crate::creation_hooks::CreationState::select(cfg, opts.post_start_override)?.save(inst)?;
    be.create_and_start(cfg, inst, opts.disk, &opts.mounts)?;
    drop(image_lock);

    let inputs = FirstBootInputs {
        source: FirstBootSource::from_options(opts.workspace_dir, opts.git_repo),
        clone_recovery: backend::CloneRecovery::NewVm,
        mounts: &opts.mounts,
        exclude_git: opts.exclude_git,
        no_agents: opts.no_agents,
        post_start_override: opts.post_start_override,
        persisted_guest_env: &opts.persisted_guest_env,
    };
    provision_first_boot(be, cfg, inst, &inputs, &payload)
}

struct BootPayload {
    forwards: Vec<config::PortForward>,
    files: crate::guest_files::StagedFiles,
}

/// Inputs shared by a newly created VM and a restored blank disk. Creation
/// flags such as disk size and prompt policy cannot be read during provisioning.
struct FirstBootInputs<'a> {
    source: FirstBootSource<'a>,
    clone_recovery: backend::CloneRecovery<'a>,
    mounts: &'a [config::Mount],
    exclude_git: bool,
    no_agents: bool,
    post_start_override: Option<&'a str>,
    persisted_guest_env: &'a std::collections::BTreeMap<guest_env_state::EnvVarName, String>,
}

#[derive(Clone, Copy)]
enum FirstBootSource<'a> {
    None,
    Workspace(&'a str),
    GitRepo(&'a str),
}

impl<'a> FirstBootSource<'a> {
    fn from_options(workspace_dir: Option<&'a str>, git_repo: Option<&'a str>) -> Self {
        if let Some(path) = workspace_dir {
            Self::Workspace(path)
        } else if let Some(url) = git_repo {
            Self::GitRepo(url)
        } else {
            Self::None
        }
    }
}

impl BootPayload {
    fn prepare(
        be: &backend::PlatformBackend,
        cfg: &config::CoopConfig,
        guest_user: &crate::guest::GuestUser,
        mounts: &[config::Mount],
        forwards: Vec<config::PortForward>,
    ) -> Result<Self> {
        let live_mounts = if be.mounts_are_live() { mounts } else { &[] };
        let files =
            crate::guest_files::StagedFiles::prepare(&cfg.guest_files, guest_user, live_mounts)?;
        Ok(Self { forwards, files })
    }
}

/// Everything a first boot needs once the guest is up: port forwards,
/// guest-env state, the `FirstBoot` agent bootstrap, and
/// the workspace/mount sync that populates the guest filesystem.
///
/// Shared by [`start_instance`] (a freshly allocated instance) and
/// [`reprovision_instance`] (an existing instance whose disk was just reset to
/// its image). Both arrive with a guest carrying only the golden image, so both
/// need the full first-boot treatment rather than the cheaper
/// [`backend::BootMode::Restart`] path, which assumes plugins, MCP servers
/// and `/workspace` survived on the guest disk.
///
/// The resolved forward set arrives in `payload`, because callers merge it
/// differently. `FirstBootInputs` contains only fields both paths can supply.
fn provision_first_boot(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    inst: &config::Instance,
    inputs: &FirstBootInputs<'_>,
    payload: &BootPayload,
) -> Result<()> {
    let forwards = payload.forwards.as_slice();
    signal::check_shutdown()?;

    let target = be.ssh_target(cfg, inst)?;
    target
        .wait_until_ready(std::time::Duration::from_secs(30))
        .context("Guest booted but SSH is not accepting connections")?;

    signal::check_shutdown()?;

    // Keep an already-installed `coop-<name>` alias current. A brand-new
    // instance cannot have one (this is a no-op there), but `coop restore
    // --reprovision` restarts an existing instance, and on Lima the forwarded port changes
    // across stop/start. Never installs a block the user didn't ask for.
    if let Err(e) = workspace::refresh_ssh_config_if_present(&target, inst) {
        tracing::warn!("Failed to refresh SSH config for '{}': {e}", inst.name);
    }

    port_forward::ForwardsState {
        forwards: forwards.to_vec(),
    }
    .save(inst)?;
    port_forward::spawn_ssh_forwards(inst, &target, forwards)?;

    // Persist CLI `--env` entries for later commands that reload config.
    guest_env_state::GuestEnvState {
        entries: (*inputs.persisted_guest_env).clone(),
    }
    .save(inst)?;
    payload.files.install(&target)?;
    bootstrap_on_boot(
        be,
        cfg,
        inst,
        &target,
        inputs.no_agents,
        backend::BootMode::FirstBoot,
        false,
    )?;

    signal::check_shutdown()?;

    // Mounts may be additional data directories or the workspace source
    // itself. Only mount-only instances record the first mount as the
    // workspace identity.
    let workspace_state = if let FirstBootSource::Workspace(ws_dir) = inputs.source {
        let ws_path = std::path::Path::new(ws_dir);
        anyhow::ensure!(
            ws_path.is_dir(),
            "Workspace path {ws_dir} is not a directory"
        );

        let abs_path = ws_path
            .canonicalize()
            .with_context(|| format!("Failed to resolve {ws_dir}"))?;

        workspace::copy_workspace(&target, &abs_path, inputs.exclude_git)?;

        let state = workspace::WorkspaceState {
            guest_path: workspace::default_workspace_path(),
            source: workspace::WorkspaceSource::Workspace {
                host_path: abs_path,
            },
        };
        state.save(inst)?;
        Some(state)
    } else if let FirstBootSource::GitRepo(repo_url) = inputs.source {
        let selection = crate::github_assignment::select(cfg, inst)?;
        backend::clone_git_repo(
            &target,
            cfg.github.as_ref(),
            repo_url,
            &selection,
            inputs.clone_recovery,
        )?;

        let state = workspace::WorkspaceState {
            guest_path: workspace::default_workspace_path(),
            source: workspace::WorkspaceSource::GitRepo {
                url: github_repo::GitRepoUrl::new(repo_url),
            },
        };
        state.save(inst)?;
        Some(state)
    } else {
        None
    };

    if !inputs.mounts.is_empty() {
        if be.mounts_are_live() {
            // Lima: virtiofs already serves the host directory live. No
            // sync step, but we still record state so `push`/`pull` and
            // PAT slug detection work for follow-up commands.
            if workspace_state.is_none() {
                workspace::record_mount_state(inst, inputs.mounts)?;
            }
            warn_on_live_git_mounts(inputs.mounts);
        } else {
            if workspace_state.is_some() {
                workspace::sync_mount_contents(&target, inputs.mounts, inputs.exclude_git)?;
            } else {
                workspace::sync_mounts(&target, inst, inputs.mounts, inputs.exclude_git)?;
            }
            tracing::warn!(
                "Firecracker mounts use one-time sync, not live filesystem sharing. \
                 Use `coop push` to update the guest, or \
                 `coop pull --dir <new-directory>` to review guest changes."
            );
        }
    }

    let command = creation_post_start(be, cfg, inst, inputs.post_start_override)?;
    run_configured_post_start(cfg, inst, &target, command.as_deref())?;

    tracing::info!(
        "Instance '{}' started — SSH: {}",
        inst.name,
        target.connection_description(),
    );
    Ok(())
}

fn finish_restore_provisioning(inst: &config::Instance) -> Result<()> {
    // The replacement image, bootstrap, and workspace are ready. A failing
    // creation hook has its own retry state and leaves shell/exec available
    // so the user can repair the guest before retrying.
    if matches!(
        crate::restore_intent::RestoreIntent::load(inst)?.map(|intent| intent.phase),
        Some(crate::restore_intent::RestorePhase::ProvisioningPending)
    ) {
        crate::restore_intent::RestoreIntent::clear(inst)?;
    }
    Ok(())
}

/// Emit a warning for each live-mounted host directory that contains a
/// `.git` entry. Git operations inside the guest (worktree creation,
/// `prek install`, etc.) may write absolute `/workspace`-prefixed paths
/// into `.git/config`, which the host then sees and chokes on. See
/// issue #102.
fn warn_on_live_git_mounts(mounts: &[config::Mount]) {
    for m in mounts.iter().filter(|m| m.host_is_git_repo()) {
        tracing::warn!(
            "Live-mounting git repo '{}' at guest path '{}'. Avoid running \
             commands inside the guest that record absolute paths in \
             .git/config (in particular `git worktree add` and \
             `prek install`): they write '{}/...' values for \
             core.worktree / core.hooksPath that are visible on the host \
             through the live mount and break host-side `git` after the \
             VM exits.",
            m.host_path.display(),
            m.guest_path,
            m.guest_path,
        );
    }
}

/// Resolve an instance that must be running.
///
/// With a name: finds that instance and verifies it's running.
/// Without a name: auto-selects if exactly one instance is running.
/// Provides contextual error messages for every failure mode.
pub(crate) fn resolve_running(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    name: Option<&config::InstanceName>,
) -> Result<backend::RunningInstance> {
    let instances = cfg.list_instances()?;

    if let Some(name) = name {
        let inst = instances
            .into_iter()
            .find(|i| &i.name == name)
            .with_context(|| {
                format!(
                    "No instance named '{name}'.\n\
                     Create one with: coop up . --name {name}"
                )
            })?;
        crate::restore_intent::ensure_contract_ready(&inst)?;
        let Some(running) = be.as_running(cfg, inst)? else {
            bail!(
                "Instance '{name}' is not running.\n\
                 Start it with: coop start {name}"
            );
        };
        return Ok(running);
    }

    let states = be.probe_running_states(&instances)?;
    anyhow::ensure!(
        states.len() == instances.len(),
        "Backend returned an incomplete instance state inventory"
    );
    let (running, stopped): (Vec<_>, Vec<_>) = instances
        .into_iter()
        .zip(states)
        .partition(|(_, running)| *running);
    let running: Vec<_> = running.into_iter().map(|(inst, _)| inst).collect();
    let stopped: Vec<_> = stopped.into_iter().map(|(inst, _)| inst).collect();

    match running.len() {
        1 => {
            let inst = running
                .into_iter()
                .next()
                .context("Instance list unexpectedly empty")?;
            crate::restore_intent::ensure_contract_ready(&inst)?;
            be.as_running(cfg, inst)?
                .context("Instance stopped unexpectedly while resolving")
        }
        0 if stopped.len() == 1 => {
            let name = &stopped[0].name;
            bail!(
                "Instance '{name}' exists but is stopped.\n\
                 Start it with: coop start {name}"
            )
        }
        0 if stopped.is_empty() => {
            bail!(
                "No instances found.\n\
                 Create one with: coop up\n\
                 (Run `coop setup` first if you haven't \
                 built an image yet.)"
            )
        }
        0 => {
            let names: Vec<_> = stopped.iter().map(|i| i.name.as_str()).collect();
            bail!(
                "No running instances. Stopped: {}\n\
                 Start one with: coop start <name>",
                names.join(", "),
            )
        }
        _ => {
            let names: Vec<_> = running.iter().map(|i| i.name.as_str()).collect();
            bail!(
                "Multiple running instances. Specify one: {}",
                names.join(", "),
            )
        }
    }
}

pub(crate) fn cmd_shell(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    name: Option<&config::InstanceName>,
    command: &[String],
) -> Result<()> {
    let session = match recovery_shell_session(be, cfg, name)? {
        Some(session) => session,
        None => open_ssh_session(be, cfg, name)?,
    };
    if command.is_empty() {
        ssh::run_interactive(&session, &[])
    } else {
        ssh::run_command(&session, command, std::process::Stdio::inherit())
    }
}

/// A failed reprovision grow leaves the replacement guest running with an
/// incomplete restore contract. Permit a named recovery shell without loading
/// or forwarding any host credentials or guest environment state.
fn recovery_shell_session(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    name: Option<&config::InstanceName>,
) -> Result<Option<backend::SshSession>> {
    let Some(name) = name else {
        return Ok(None);
    };
    let Some(inst) = cfg
        .list_instances()?
        .into_iter()
        .find(|inst| &inst.name == name)
    else {
        return Ok(None);
    };
    let provisioning = matches!(
        crate::restore_intent::RestoreIntent::load(&inst)?.map(|intent| intent.phase),
        Some(crate::restore_intent::RestorePhase::ProvisioningPending)
    );
    if !provisioning || !crate::disk_growth::is_pending(&inst)? {
        return Ok(None);
    }
    let session = be
        .as_running(cfg, inst)?
        .map(backend::RunningInstance::into_parts)
        .map(|(_, target)| backend::SshSession {
            target,
            env: backend::EnvForward::default(),
        })
        .context("The reprovisioned VM is stopped; inspect its logs or retry restore")?;
    Ok(Some(session))
}

/// Build a remote command by prepending `binary` to `args`.
pub(crate) fn prepend_binary(binary: &str, args: Vec<String>) -> Vec<String> {
    let mut command = Vec::with_capacity(1 + args.len());
    command.push(binary.to_string());
    command.extend(args);
    command
}

/// Codex's flag for running fully unrestricted (no sandbox, no approvals).
const CODEX_BYPASS_FLAG: &str = "--dangerously-bypass-approvals-and-sandbox";

/// Codex subcommands that manage credentials rather than start an agent
/// session, so the sandbox-bypass flag is meaningless on them.
const CODEX_AUTH_SUBCOMMANDS: &[&str] = &["login", "logout"];

/// Prepend Codex's sandbox-bypass flag unless the user opted into approvals.
///
/// The VM is the isolation boundary, so Codex's own sandbox is redundant — and
/// broken in the guest, which lacks a working bubblewrap. Bypassing by default
/// gives `coop codex` parity with `coop claude`'s `bypassPermissions`. `ask`
/// (from `--ask`) keeps Codex's sandbox and approval prompts.
///
/// `codex login` / `codex logout` never start a session, so there is nothing
/// to sandbox and the flag is dropped regardless of `ask`. Codex does accept it
/// in the position this builds (root-level, before the subcommand); leaving it
/// off keeps the argv for the `ChatGPT` sign-in path free of a flag that says
/// nothing about it. Either way `coop codex -- login --device-auth` works
/// without `--ask`.
pub(crate) fn codex_launch_args(ask: bool, mut args: Vec<String>) -> Vec<String> {
    let is_auth_subcommand = args
        .first()
        .is_some_and(|arg| CODEX_AUTH_SUBCOMMANDS.contains(&arg.as_str()));
    if !ask && !is_auth_subcommand {
        args.insert(0, CODEX_BYPASS_FLAG.to_string());
    }
    args
}

/// Grok Build flags for running unrestricted (always-approve + folder trust).
const GROK_ALWAYS_APPROVE: &str = "--always-approve";
const GROK_TRUST: &str = "--trust";
const GROK_PERMISSION_MODE: &str = "--permission-mode";
const GROK_PERMISSION_ASK: &str = "default";
const GROK_AUTH_SUBCOMMANDS: &[&str] = &["login", "logout"];

/// Prepend Grok Build's always-approve and folder-trust flags, and pin
/// `--cwd /workspace`, unless the user opted into prompts or is running an
/// auth subcommand.
///
/// The VM is the isolation boundary, so Grok's own permission prompts add
/// no protection. `--trust` records `/workspace` as trusted so project
/// `.grok/` hooks and MCP servers load without a first-run question.
/// Guest `~/.grok/config.toml` also sets `ui.permission_mode =
/// "always-approve"`, so `--ask` must pass `--permission-mode default`
/// (Grok's ask mode). Omitting `--always-approve` alone leaves the
/// config default in force. `login` / `logout` never start a session, so
/// always-approve is dropped there (folder trust is still harmless and
/// kept).
pub(crate) fn grok_launch_args(ask: bool, mut args: Vec<String>) -> Vec<String> {
    let is_auth_subcommand = args
        .first()
        .is_some_and(|arg| GROK_AUTH_SUBCOMMANDS.contains(&arg.as_str()));
    let has_cwd = args
        .iter()
        .any(|arg| arg == "--cwd" || arg.starts_with("--cwd="));
    if !has_cwd && !is_auth_subcommand {
        args.insert(0, "/workspace".to_string());
        args.insert(0, "--cwd".to_string());
    }
    args.insert(0, GROK_TRUST.to_string());
    if ask {
        args.insert(0, GROK_PERMISSION_ASK.to_string());
        args.insert(0, GROK_PERMISSION_MODE.to_string());
    } else if !is_auth_subcommand {
        args.insert(0, GROK_ALWAYS_APPROVE.to_string());
    }
    args
}

pub(crate) fn cmd_exec(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    name: Option<&config::InstanceName>,
    command: &[String],
) -> Result<()> {
    let session = open_ssh_session(be, cfg, name)?;
    ssh::run_command(&session, command, std::process::Stdio::null())
}

/// Resolve a running instance and prepare an SSH session with env
/// forwarding in one step. Returns an owned session ready to pass to
/// `ssh::*` and `backend::*` helpers. Callers that also need the
/// `Instance` (e.g. for workspace push/pull) should call
/// `resolve_running` directly.
pub(crate) fn open_ssh_session(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    name: Option<&config::InstanceName>,
) -> Result<backend::SshSession> {
    let running = resolve_running(be, cfg, name)?;
    let (inst, target) = running.into_parts();
    prepare_session_from_target(cfg, &inst, target)
}

pub(crate) use crate::agents::AgentId as AgentKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IsolatedAgentPolicy {
    Allowed,
    GrokUnsupported,
    LocalModelUnsupported,
    ProxyRequired,
}

fn isolated_agent_policy(
    network: config::FirecrackerNetworkMode,
    agent: AgentKind,
    model: model_state::ModelMode,
    proxy_configured: bool,
) -> IsolatedAgentPolicy {
    if network != config::FirecrackerNetworkMode::Isolated {
        return IsolatedAgentPolicy::Allowed;
    }
    if agent == AgentKind::Grok {
        return IsolatedAgentPolicy::GrokUnsupported;
    }
    if model != model_state::ModelMode::Remote {
        return IsolatedAgentPolicy::LocalModelUnsupported;
    }
    if !proxy_configured {
        return IsolatedAgentPolicy::ProxyRequired;
    }
    IsolatedAgentPolicy::Allowed
}

#[derive(Clone, Copy)]
enum ProxyReadiness<'a> {
    Configured,
    Running(&'a backend::SshTarget),
}

pub(crate) fn open_agent_session(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    name: Option<&config::InstanceName>,
    agent: AgentKind,
) -> Result<backend::SshSession> {
    let running = resolve_running(be, cfg, name)?;
    if !running.instance().agents()?.contains(agent) {
        bail!(
            "Image '{}' for VM '{}' does not include {}; build another image with `--agent {}` and create or restore a VM from it",
            running.instance().image,
            running.instance().name,
            agent.display(),
            agent.name(),
        );
    }
    crate::model_apply::ensure_ready(running.instance())?;
    crate::creation_hooks::ensure_complete(running.instance())?;
    ensure_isolated_agent_supported(
        cfg,
        running.instance(),
        running.instance().firecracker_network(),
        agent,
        ProxyReadiness::Running(running.target()),
    )?;
    let (inst, target) = running.into_parts();
    prepare_session_from_target(cfg, &inst, target)
}

fn ensure_isolated_agent_supported(
    cfg: &config::CoopConfig,
    inst: &config::Instance,
    network: config::FirecrackerNetworkMode,
    agent: AgentKind,
    readiness: ProxyReadiness<'_>,
) -> Result<()> {
    if network != config::FirecrackerNetworkMode::Isolated {
        return Ok(());
    }
    let provider = match agent {
        AgentKind::Claude => Some(proxy::Provider::Anthropic),
        AgentKind::Codex => Some(proxy::Provider::Openai),
        AgentKind::Grok => None,
    };
    let model = if provider.is_some() {
        model_state::ModelState::load_or_default(inst)?.mode
    } else {
        model_state::ModelMode::Remote
    };
    let proxy_configured = match provider {
        Some(provider) if model == model_state::ModelMode::Remote => {
            proxy_state::effective_upstream(inst, provider, &cfg.proxy)?.is_some()
        }
        Some(_) | None => false,
    };
    match isolated_agent_policy(network, agent, model, proxy_configured) {
        IsolatedAgentPolicy::Allowed => {}
        IsolatedAgentPolicy::GrokUnsupported => bail!(
            "Grok Build is unsupported in isolated network mode because it has no managed \
             credential-proxy path; switch the stopped VM to open networking if needed"
        ),
        IsolatedAgentPolicy::LocalModelUnsupported => {
            bail!("local model routing is unavailable in isolated network mode")
        }
        IsolatedAgentPolicy::ProxyRequired => {
            let provider = provider.context("isolated agent proxy provider is missing")?;
            bail!(
                "{} requires a configured {} credential proxy in isolated network mode; \
                 run `coop proxy setup{} --vm {}` before launching it",
                match agent {
                    AgentKind::Claude => "Claude",
                    AgentKind::Codex => "Codex",
                    AgentKind::Grok => "Grok Build",
                },
                provider.name(),
                if matches!(provider, proxy::Provider::Openai) {
                    " --openai"
                } else {
                    ""
                },
                inst.name,
            );
        }
    }
    if let (ProxyReadiness::Running(target), Some(provider)) = (readiness, provider) {
        proxy::ensure_runtime_available(inst, provider, target).with_context(|| {
            format!(
                "{} proxy is unavailable in isolated network mode; restart the VM to restore \
                 its managed proxy and reverse tunnel",
                provider.name()
            )
        })?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IsolatedBootstrapPolicy {
    Skip,
    AgentsOnly,
    FirstBootAndAgents,
}

fn isolated_bootstrap_policy(
    network: config::FirecrackerNetworkMode,
    no_agents: bool,
    mode: backend::BootMode,
) -> IsolatedBootstrapPolicy {
    if no_agents || network != config::FirecrackerNetworkMode::Isolated {
        IsolatedBootstrapPolicy::Skip
    } else if mode == backend::BootMode::FirstBoot {
        IsolatedBootstrapPolicy::FirstBootAndAgents
    } else {
        IsolatedBootstrapPolicy::AgentsOnly
    }
}

fn preflight_isolated_bootstrap(
    cfg: &config::CoopConfig,
    inst: &config::Instance,
    no_agents: bool,
    mode: backend::BootMode,
) -> Result<()> {
    preflight_isolated_bootstrap_for_network(
        cfg,
        inst,
        &inst.image,
        inst.firecracker_network(),
        no_agents,
        mode,
        &inst.agents()?,
    )
}

fn preflight_isolated_bootstrap_for_network(
    cfg: &config::CoopConfig,
    inst: &config::Instance,
    image: &config::ImageName,
    network: config::FirecrackerNetworkMode,
    no_agents: bool,
    mode: backend::BootMode,
    agents: &crate::agents::AgentSet,
) -> Result<()> {
    match isolated_bootstrap_policy(network, no_agents, mode) {
        IsolatedBootstrapPolicy::Skip => return Ok(()),
        IsolatedBootstrapPolicy::AgentsOnly => {}
        IsolatedBootstrapPolicy::FirstBootAndAgents => {
            backend::preflight_isolated_first_boot_for_agents(cfg, image, agents)?;
        }
    }
    if model_state::ModelState::load_or_default(inst)?.mode != model_state::ModelMode::Remote {
        bail!("local model routing is unavailable in isolated network mode");
    }
    let mut has_proxy = false;
    for (agent, provider) in [
        (AgentKind::Claude, proxy::Provider::Anthropic),
        (AgentKind::Codex, proxy::Provider::Openai),
    ] {
        if !agents.contains(agent) {
            continue;
        }
        if proxy_state::effective_upstream(inst, provider, &cfg.proxy)?.is_some() {
            has_proxy = true;
            ensure_isolated_agent_supported(cfg, inst, network, agent, ProxyReadiness::Configured)?;
        }
    }
    anyhow::ensure!(
        has_proxy,
        "isolated agent bootstrap requires at least one configured Anthropic or OpenAI \
         credential proxy; configure one with `coop proxy setup --vm {}` or \
         `coop proxy setup --openai --vm {}`, or use --no-agents for a control-only VM",
        inst.name,
        inst.name,
    );
    Ok(())
}

fn creation_post_start(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    inst: &config::Instance,
    post_start_override: Option<&str>,
) -> Result<Option<String>> {
    crate::creation_hooks::set_preparation(inst, crate::creation_hooks::Preparation::Ready)?;
    finish_restore_provisioning(inst)?;
    Ok(resume_creation(be, cfg, inst)?.post_start(post_start_override, cfg.post_start.as_deref()))
}

fn resume_running_creation(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    inst: &config::Instance,
) -> Result<()> {
    let _provisioning = crate::creation_hooks::lock_provisioning(inst)?;
    if let crate::creation_hooks::CreationProgress::Finished(command) =
        resume_creation(be, cfg, inst)?
    {
        let target = be.ssh_target(cfg, inst)?;
        run_configured_post_start(cfg, inst, &target, command.as_deref())?;
    }
    Ok(())
}

fn resume_creation(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    inst: &config::Instance,
) -> Result<crate::creation_hooks::CreationProgress> {
    (|| {
        if !crate::creation_hooks::pending(inst)? {
            return Ok(crate::creation_hooks::CreationProgress::Unchanged);
        }
        let _guard = signal::install_handlers();
        let target = be.ssh_target(cfg, inst)?;
        let session = prepare_session_from_target(cfg, inst, target)?;
        crate::creation_hooks::run_pending(inst, &session, || {
            Ok(be.as_running(cfg, inst.clone())?.is_some())
        })
    })()
    .map_err(|source| crate::creation_hooks::CreationIncomplete::new(inst, source).into())
}

/// Bootstrap guest agents after boot, before workspace provisioning.
fn bootstrap_on_boot(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    inst: &config::Instance,
    target: &backend::SshTarget,
    no_agents: bool,
    mode: backend::BootMode,
    operation_held: bool,
) -> Result<()> {
    preflight_isolated_bootstrap(cfg, inst, no_agents, mode)?;
    let agents = inst.agents()?;
    let proxy_configured = (agents.contains(AgentKind::Claude)
        && proxy_state::effective_upstream(inst, proxy::Provider::Anthropic, &cfg.proxy)?
            .is_some())
        || (agents.contains(AgentKind::Codex)
            && proxy_state::effective_upstream(inst, proxy::Provider::Openai, &cfg.proxy)?
                .is_some());
    if no_agents && proxy_configured {
        // Proxy mode suppresses the raw API keys on every session, but the
        // proxy + guest base-URL override are only set up during agent
        // bootstrap — which --no-agents skips. Warn so the loud auth failure
        // isn't a mystery (contradictory config: proxy is about agent creds).
        tracing::warn!(
            "proxy mode is configured but --no-agents skips agent bootstrap; \
             agents will not be able to authenticate in this VM"
        );
    }
    // A failed read degrades to "not materialized", which at worst warns when
    // it need not. Aborting `--no-agents` — a path that otherwise never opens
    // this file — over an unreadable model.json would be the worse trade.
    if agents.contains(AgentKind::Codex)
        && no_agents_skips_codex_keyring(no_agents, cfg.codex.auth, || {
            model_state::ModelState::try_load(inst)
                .ok()
                .flatten()
                .is_some_and(|state| state.codex_keyring_materialized)
        })
    {
        tracing::warn!("{}", NO_AGENTS_CHATGPT_WARNING);
    }
    if no_agents {
        crate::proxy::stop_checked(inst)?;
        tracing::info!("Skipping guest agent bootstrap (--no-agents)");
        return Ok(());
    }
    let generation = {
        let _operation = (!operation_held)
            .then(|| backend::lock_instance_operation(inst))
            .transpose()?;
        anyhow::ensure!(
            be.as_running(cfg, inst.clone())?.is_some(),
            "VM '{}' stopped before agent bootstrap",
            inst.name
        );
        crate::model_apply::begin(inst)?
    };
    // Bootstrap uses this instance's proxy policy and persisted overlays too;
    // omitting them would forward the raw ANTHROPIC_API_KEY during bootstrap
    // and defeat proxy-mode non-exposure (issue #411).
    let session = prepare_session_from_target(cfg, inst, target.clone())?;
    let guest_host = be.guest_host_address(&cfg.network);
    crate::model_apply::with_generation(inst, generation, || {
        backend::bootstrap_agents(&session, cfg, inst, mode, &guest_host)
    })?;
    let _operation = (!operation_held)
        .then(|| backend::lock_instance_operation(inst))
        .transpose()?;
    anyhow::ensure!(
        be.as_running(cfg, inst.clone())?.is_some(),
        "VM '{}' stopped before its saved model configuration finished applying",
        inst.name
    );
    crate::model_apply::finish(inst, generation)?;
    crate::agent_boot_state::AgentBootState::Enabled.save(inst)?;
    Ok(())
}

/// Run the hook after bootstrap and workspace provisioning have succeeded.
fn run_configured_post_start(
    cfg: &config::CoopConfig,
    inst: &config::Instance,
    target: &backend::SshTarget,
    command: Option<&str>,
) -> Result<()> {
    let Some(command) = command else {
        return Ok(());
    };
    signal::check_shutdown()?;
    // Bootstrap may mint a proxy capability token; construct this session afterward.
    let session = prepare_session_from_target(cfg, inst, target.clone())?;
    backend::run_post_start(&session, command);
    Ok(())
}

/// Warning for `--no-agents` on a VM that wants Codex `ChatGPT` account auth.
pub(crate) const NO_AGENTS_CHATGPT_WARNING: &str = "codex.auth = \"chatgpt\" is configured but --no-agents skips agent bootstrap; \
     the guest keyring credential store will not be set up, so `coop codex -- login` \
     would store credentials in a plaintext ~/.codex/auth.json in the guest";

/// Whether `--no-agents` leaves this VM's Codex writing plaintext credentials.
///
/// `cli_auth_credentials_store = "keyring"` is written during agent bootstrap,
/// which `--no-agents` skips; without it the guest wrapper takes its
/// passthrough branch and `codex login` writes `~/.codex/auth.json` in the
/// clear instead of using the guest Secret Service — the one thing this mode
/// exists to avoid.
///
/// `keyring_materialized` is what keeps this from crying wolf on a restart: the
/// guest config lives on the guest disk and survives stop/start, so once an
/// earlier boot has written the key, skipping bootstrap changes nothing.
///
/// `keyring_materialized` is lazy: reading it costs an instance-state file
/// read, and the cheap terms decide the answer for every VM not in this mode.
pub(crate) fn no_agents_skips_codex_keyring(
    no_agents: bool,
    auth: config::CodexAuthMode,
    keyring_materialized: impl FnOnce() -> bool,
) -> bool {
    no_agents && auth.uses_chatgpt_account() && !keyring_materialized()
}

/// Build an `SshSession` from an already-resolved target.
///
/// Symmetric with [`open_ssh_session`], for paths that resolve the target
/// without going through `resolve_running` — namely the post-boot bootstrap in
/// fresh start and restart, where the instance isn't yet registered as running.
///
/// The instance is required because its persisted model, proxy, and guest
/// environment state determine which credentials may enter this SSH session.
pub(crate) fn prepare_session_from_target(
    cfg: &config::CoopConfig,
    inst: &config::Instance,
    target: backend::SshTarget,
) -> Result<backend::SshSession> {
    crate::restore_intent::ensure_contract_ready(inst)?;
    // Load the per-instance model selection once: it decides both the
    // proxy-mode key suppression and the Codex local-key forwarding below.
    let model = model_state::ModelState::load_or_default(inst)?;

    // In proxy mode (issue #411: an effective upstream — `[proxy.<provider>]`
    // default or a per-VM override — and the VM in remote model mode) the raw
    // key must never be forwarded into the guest; the host-side proxy holds it
    // and the guest gets only the capability token. Overrides live in the
    // instance state, so this is resolved per provider and needs `inst`.
    let remote = model.mode == model_state::ModelMode::Remote;
    let agents = inst.agents()?;
    let isolated = inst.firecracker_network() == config::FirecrackerNetworkMode::Isolated;
    let (proxy_anthropic, proxy_openai) = if remote {
        (
            agents.contains(AgentKind::Claude)
                && proxy_state::effective_upstream(inst, proxy::Provider::Anthropic, &cfg.proxy)?
                    .is_some(),
            agents.contains(AgentKind::Codex)
                && proxy_state::effective_upstream(inst, proxy::Provider::Openai, &cfg.proxy)?
                    .is_some(),
        )
    } else {
        (false, false)
    };
    let codex_account_auth = cfg.codex.auth.uses_chatgpt_account();
    let forwarding_policy = backend::CredentialForwardingPolicy::new(
        cfg,
        proxy_anthropic,
        proxy_openai,
        inst.firecracker_network(),
    )
    .with_agents(&agents);
    // A per-VM proxy override can pair an OpenAI upstream with ChatGPT account
    // auth even though `CoopConfig::validate` rejects that combination in the
    // config file. Warn here so the reason is visible on every session, and
    // let the Codex entry points fail hard via
    // `ensure_codex_remote_auth_consistent`. Note that agent bootstrap is one
    // of those entry points, so `coop start` on such a VM aborts too — only
    // `--no-agents` brings it up, and then shell/exec/`coop claude` work
    // normally while Codex does not.
    if codex_account_auth && proxy_openai {
        tracing::warn!("{}", backend::codex_chatgpt_proxy_conflict_message());
    }

    let selection = crate::github_assignment::select(cfg, inst)?;
    let mut env = backend::prepare_env_forwarding_for_network(cfg, &selection, forwarding_policy)?;
    if let Some(state) = guest_env_state::GuestEnvState::try_load(inst)? {
        for (name, value) in &state.entries {
            // A raw provider key snapshotted via `coop start --env` must
            // not re-enter the guest under either suppression mode: in
            // proxy mode the host-side proxy holds it, and under
            // `codex.auth = "chatgpt"` forwarding it would let Codex
            // silently fall back to API billing. Skip and warn, matching
            // `prepare_env_forwarding`.
            if let Some(reason) = forwarding_policy
                .suppression_reason(name.as_str(), backend::ForwardingSource::PersistedOverride)
            {
                tracing::warn!("{reason}: ignoring runtime --env entry '{}'", name.as_str());
                continue;
            }
            env.set(name.as_str(), value.as_str())?;
        }
    }
    // Codex reads its provider key from the env var named by `env_key`. In
    // local-model mode that is the local endpoint's token; in remote proxy
    // mode it is the per-instance capability token (the raw key stays on
    // the host). Claude's token rides in settings.json instead. The two
    // modes are mutually exclusive (mode is Local or Remote).
    if codex_local_key_enabled(&agents, isolated, model.mode)
        && let Some(ep) = model.resolved_codex(&cfg.codex)
    {
        env.set(model_state::CODEX_LOCAL_ENV_KEY, ep.auth_token_or_default())?;
    } else if proxy_openai
        && let Some(token) = proxy::read_capability_token(inst, proxy::Provider::Openai)
    {
        env.set(model_state::CODEX_LOCAL_ENV_KEY, token)?;
    }
    Ok(backend::SshSession { target, env })
}

fn codex_local_key_enabled(
    agents: &crate::agents::AgentSet,
    isolated: bool,
    mode: model_state::ModelMode,
) -> bool {
    agents.contains(AgentKind::Codex) && !isolated && mode == model_state::ModelMode::Local
}

pub(crate) fn cmd_stop(
    be: &impl backend::VmBackend,
    cfg: &config::CoopConfig,
    inst: &config::Instance,
) -> Result<()> {
    drop(stop_confirmed(be, cfg, inst, true)?.0);
    Ok(())
}

/// Stop and clean up an instance while retaining its lifecycle lock for a
/// caller that must perform a serialized stopped-only follow-up operation.
fn stop_confirmed(
    be: &impl backend::VmBackend,
    cfg: &config::CoopConfig,
    inst: &config::Instance,
    allow_running: bool,
) -> Result<(backend::StoppedInstance, backend::StopOutcome)> {
    tracing::info!("Stopping instance '{}'", inst.name);
    // `RunningInstance` records a point-in-time observation from this probe;
    // `be.stop` rechecks under the backend operation lock before mutating.
    let (stopped, outcome) = if allow_running {
        if let Some(running) = be.as_running(cfg, inst.clone())? {
            // Tear down forwards before shutting down the VM so the
            // control master can exit cleanly while SSH is still
            // reachable.
            port_forward::teardown_ssh_forwards(running.instance(), running.target());
            be.stop(cfg, running)?
        } else {
            tracing::debug!("Instance '{}' is not running", inst.name);
            let stopped = be.as_stopped(inst.clone())?;
            if let Ok(target) = be.ssh_target(cfg, inst) {
                port_forward::teardown_ssh_forwards(inst, &target);
            }
            (stopped, backend::StopOutcome::AlreadyStopped)
        }
    } else {
        let stopped = be.as_stopped(inst.clone())?;
        if let Ok(target) = be.ssh_target(cfg, inst) {
            port_forward::teardown_ssh_forwards(inst, &target);
        }
        (stopped, backend::StopOutcome::AlreadyStopped)
    };
    // Tear down the credential proxy (issue #411) — best-effort, no-op when
    // proxy mode was never on. Do this only after confirmed exit, but before
    // backend cleanup so TAP deletion errors do not leave stale credentials.
    cleanup_confirmed_stop(&stopped, |stopped| be.cleanup_stopped(cfg, stopped))?;
    // The `coop-<name>` SSH alias is left in place across stop: a stale
    // entry has no effect while the VM is down, and `coop start` refreshes
    // it (the Lima port changes per boot). `destroy`/`ssh-config --clean`
    // remove it.
    tracing::info!("Instance '{}' stopped", inst.name);
    Ok((stopped, outcome))
}

/// Show or change a Firecracker instance's persisted network-device policy.
///
/// Changes are stopped-only. `restart` explicitly permits stopping a running
/// guest, persisting the target mode, and starting it again; a failed target
/// boot leaves the requested mode selected and the instance stopped.
#[expect(
    clippy::too_many_lines,
    reason = "network mode transition and recovery checks share one serialized operation"
)]
pub(crate) fn cmd_network(
    be: &backend::PlatformBackend,
    cfg: &mut config::CoopConfig,
    config_path: &Path,
    name: Option<&config::InstanceName>,
    requested: Option<config::FirecrackerNetworkMode>,
    restart: bool,
    no_agents: bool,
) -> Result<()> {
    let inst = cfg.resolve_instance(name)?;
    if !be.supports_firecracker_network_mode() {
        if requested.is_some() {
            bail!("Firecracker network modes are unsupported by the Lima backend");
        }
        writeln!(
            std::io::stdout(),
            "Instance: {}\nNetwork:  unsupported (Lima)",
            inst.name
        )?;
        return Ok(());
    }

    let Some(target) = requested else {
        return render_network_status(be, cfg, &inst);
    };

    if target == inst.firecracker_network() {
        writeln!(
            std::io::stdout(),
            "Instance '{}' already uses network mode '{}'.",
            inst.name,
            target,
        )?;
        return Ok(());
    }

    config::validate_firecracker_modes(inst.firecracker_control(), target)?;
    if target == config::FirecrackerNetworkMode::Isolated {
        be.validate_image_control(cfg, &inst.image, inst.firecracker_control())?;
    }

    let was_running = be.as_running(cfg, inst.clone())?.is_some();
    if was_running && !restart {
        bail!(
            "Instance '{}' is running. Changing its network mode requires a stop/start; \
             re-run with `coop network {} {} --restart` to acknowledge terminating active \
             guest processes and agent sessions.",
            inst.name,
            inst.name,
            target,
        );
    }
    if was_running {
        backend::boot_preflight_for_agents(cfg, &inst.agents()?)?;
    }
    if was_running && target == config::FirecrackerNetworkMode::Isolated {
        preflight_isolated_bootstrap_for_network(
            cfg,
            &inst,
            &inst.image,
            target,
            no_agents,
            backend::BootMode::Restart,
            &inst.agents()?,
        )?;
    }

    if target == config::FirecrackerNetworkMode::Open {
        tracing::warn!(
            "open networking grants general network access to every process in guest '{}'",
            inst.name
        );
    }

    let _provisioning = crate::creation_hooks::lock_provisioning(&inst)?;
    let (mut stopped, stop_outcome) = stop_confirmed(be, cfg, &inst, was_running)?;
    let restart_after_change = restart_network_after_stop(stop_outcome);
    stopped.instance_mut().set_firecracker_network(target)?;
    let changed = stopped.instance().clone();

    let operation = if restart_after_change {
        let opts = network_restart_options(&changed.name, config_path, no_agents);
        match restart_confirmed_instance(be, cfg, stopped, &opts, RestartPurpose::Normal) {
            Ok(operation) => Some(operation),
            Err(start_error) => {
                let cleanup = cmd_stop(be, cfg, &changed);
                return match cleanup {
                    Ok(()) => Err(start_error.context(format!(
                        "Failed to restart '{}' in network mode '{}'; the requested mode remains \
                         selected and the instance was left stopped",
                        changed.name, target
                    ))),
                    Err(cleanup_error) => Err(start_error.context(format!(
                        "Failed to restart '{}' in network mode '{}'; cleanup also failed: \
                         {cleanup_error:#}",
                        changed.name, target
                    ))),
                };
            }
        }
    } else {
        drop(stopped);
        None
    };

    writeln!(
        std::io::stdout(),
        "Instance '{}' network mode is now '{}'.{}",
        changed.name,
        target,
        if restart_after_change {
            " Restarted."
        } else {
            ""
        },
    )?;
    drop(operation);
    Ok(())
}

fn restart_network_after_stop(outcome: backend::StopOutcome) -> bool {
    outcome == backend::StopOutcome::StoppedRunning
}

fn network_restart_options<'a>(
    name: &'a config::InstanceName,
    config_path: &'a Path,
    no_agents: bool,
) -> StartOpts<'a> {
    StartOpts {
        name: Some(name),
        workspace_dir: None,
        git_repo: None,
        pat_entry: None,
        no_agents,
        no_prompt: false,
        disk: None,
        mounts: Vec::new(),
        exclude_git: false,
        forward_ports: Vec::new(),
        config_path,
        post_start_override: None,
        persisted_guest_env: std::collections::BTreeMap::new(),
    }
}

fn render_network_status(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    inst: &config::Instance,
) -> Result<()> {
    let state = if be.as_running(cfg, inst.clone())?.is_some() {
        "running"
    } else {
        "stopped"
    };
    writeln!(
        std::io::stdout(),
        "Instance: {}\nNetwork:  {}\nState:    {state}",
        inst.name,
        inst.firecracker_network(),
    )?;
    Ok(())
}

fn cleanup_confirmed_stop(
    stopped: &backend::StoppedInstance,
    cleanup: impl FnOnce(&backend::StoppedInstance) -> Result<()>,
) -> Result<()> {
    crate::model_apply::cancel(stopped.instance())?;
    crate::proxy::stop_checked(stopped.instance())?;
    cleanup(stopped)
}

pub(crate) fn cmd_destroy(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    name: Option<&config::InstanceName>,
    all: bool,
) -> Result<()> {
    if all {
        purge_all_data(be, cfg)?;
        tracing::info!("All resources cleaned up");
    } else {
        let inst = cfg.resolve_instance(name)?;
        tracing::info!("Destroying instance '{}'", inst.name);
        if let Ok(target) = be.ssh_target(cfg, &inst) {
            port_forward::teardown_ssh_forwards(&inst, &target);
        }
        be.destroy_instance(cfg, &inst)?;
        workspace::remove_ssh_config(&inst)?;
        tracing::info!("Instance '{}' destroyed", inst.name);
    }

    Ok(())
}

pub(crate) fn cmd_list(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    json_out: bool,
) -> Result<()> {
    let mut instances = cfg.list_instances()?;
    instances.sort_by(|a, b| a.name.as_str().cmp(b.name.as_str()));
    let summaries: Vec<json::InstanceSummary<'_>> = instances
        .iter()
        .zip(be.list_running(&instances))
        .map(|(inst, running)| json::InstanceSummary {
            name: &inst.name,
            state: json::InstanceState::from_running(running),
            network: be
                .supports_firecracker_network_mode()
                .then_some(inst.firecracker_network()),
        })
        .collect();

    if json_out {
        return json::render_json(&summaries);
    }

    write_instance_list(std::io::stdout().lock(), &summaries)
        .map_err(|e| anyhow::anyhow!("Failed to write list: {e}"))
}

fn write_instance_list(
    mut out: impl std::io::Write,
    summaries: &[json::InstanceSummary<'_>],
) -> std::io::Result<()> {
    if summaries.is_empty() {
        return writeln!(out, "No instances found");
    }

    let mut separator = "";
    for (state, heading) in [
        (json::InstanceState::Running, "Running"),
        (json::InstanceState::Stopped, "Stopped"),
    ] {
        let mut group = summaries
            .iter()
            .filter(|summary| summary.state == state)
            .peekable();
        if group.peek().is_none() {
            continue;
        }
        writeln!(out, "{separator}{heading}\n{:<16} NETWORK", "NAME")?;
        for summary in group {
            writeln!(
                out,
                "{:<16} {}",
                summary.name.as_str(),
                summary
                    .network
                    .map_or("n/a", config::FirecrackerNetworkMode::as_str),
            )?;
        }
        separator = "\n";
    }
    Ok(())
}

/// Assemble the common JSON status shape for one instance. Runs the same
/// state/usage queries as the human path, so the shared fields agree.
fn instance_status<'a>(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    inst: &'a config::Instance,
) -> Result<json::InstanceStatus<'a>> {
    let running = be.as_running(cfg, inst.clone())?;
    instance_status_from_running(be, inst, running)
}

fn instance_status_from_running<'a>(
    be: &backend::PlatformBackend,
    inst: &'a config::Instance,
    running: Option<backend::RunningInstance>,
) -> Result<json::InstanceStatus<'a>> {
    let (state, usage) = match running {
        Some(running) => (
            json::InstanceState::Running,
            backend::query_resource_usage(running.target()),
        ),
        None => (json::InstanceState::Stopped, None),
    };
    Ok(json::InstanceStatus {
        name: &inst.name,
        state,
        image: &inst.image,
        agents: inst.agents()?,
        restore_pending: crate::restore_intent::RestoreIntent::load(inst)?
            .map(|intent| intent.phase),
        disk_growth_pending: crate::disk_growth::is_pending(inst)?,
        model_apply_pending: crate::model_apply::is_pending(inst)?,
        backend: json::BackendKind::of(be),
        network: be
            .supports_firecracker_network_mode()
            .then_some(inst.firecracker_network()),
        usage,
    })
}

pub(crate) fn cmd_status(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    name: Option<&config::InstanceName>,
    json_out: bool,
) -> Result<()> {
    if let Some(name) = name {
        let inst = cfg.resolve_instance(Some(name))?;
        if json_out {
            return json::render_json(&instance_status(be, cfg, &inst)?);
        }
        let named_status = be.status_named(cfg, &inst)?;
        let is_running = named_status.is_some();
        let report = match named_status {
            Some(report) => report,
            None => format!(
                "Instance '{}' (stopped)\n  Backend: {be}\n  Image: {}\n  Agents: {}\n  Network: {}",
                inst.name,
                inst.image,
                inst.agents()?.names(),
                if be.supports_firecracker_network_mode() {
                    inst.firecracker_network().as_str()
                } else {
                    "n/a"
                },
            ),
        };
        let report = if is_running {
            format!("{report}\n  Agents: {}", inst.agents()?.names())
        } else {
            report
        };
        let report = if let Some(intent) = crate::restore_intent::RestoreIntent::load(&inst)? {
            format!(
                "{report}\n  Restore: {:?} to {} (retry restore to recover)",
                intent.phase, intent.image
            )
        } else {
            report
        };
        let report = if crate::model_apply::is_pending(&inst)? {
            format!("{report}\n  Model apply: pending (restart to apply saved configuration)")
        } else {
            report
        };
        let report = if crate::disk_growth::is_pending(&inst)? {
            let next = if is_running {
                "stop, then start to retry ext4 growth"
            } else {
                "start to finish ext4 growth"
            };
            format!("{report}\n  Disk growth: pending ({next})")
        } else {
            report
        };
        writeln!(std::io::stdout(), "{report}")
            .map_err(|e| anyhow::anyhow!("Failed to write status: {e}"))?;
    } else {
        let instances = cfg.list_instances()?;
        let mut statuses = Vec::with_capacity(instances.len());
        let mut failures = Vec::new();
        be.visit_running_for_status(cfg, &instances, &mut |index, running| {
            anyhow::ensure!(
                index == statuses.len() + failures.len(),
                "Backend returned out-of-order instance status"
            );
            let inst = instances
                .get(index)
                .context("Backend returned an extra instance status")?;
            match running.and_then(|running| instance_status_from_running(be, inst, running)) {
                Ok(status) => statuses.push(status),
                Err(error) => failures.push(format!("{}: {error:#}", inst.name)),
            }
            Ok(())
        })?;
        anyhow::ensure!(
            statuses.len() + failures.len() == instances.len(),
            "Backend returned an incomplete instance status inventory"
        );

        if json_out {
            json::render_json(&statuses)?;
        } else if !statuses.is_empty() || instances.is_empty() {
            write_instance_status(std::io::stdout().lock(), &mut statuses, be)
                .context("Failed to write status")?;
        }
        if !failures.is_empty() {
            bail!("Failed to read instance status:\n{}", failures.join("\n"));
        }
    }
    Ok(())
}

fn write_instance_status(
    mut out: impl std::io::Write,
    statuses: &mut [json::InstanceStatus<'_>],
    backend: impl std::fmt::Display,
) -> std::io::Result<()> {
    if statuses.is_empty() {
        return writeln!(out, "No instances found");
    }

    statuses.sort_by(|a, b| a.name.as_str().cmp(b.name.as_str()));
    let show_network = statuses.iter().any(|status| status.network.is_some());
    let show_restore = statuses
        .iter()
        .any(|status| status.restore_pending.is_some());
    let show_growth = statuses.iter().any(|status| status.disk_growth_pending);
    let running_count = statuses
        .iter()
        .filter(|status| status.state == json::InstanceState::Running)
        .count();
    let stopped_count = statuses.len() - running_count;
    writeln!(
        out,
        "{backend} · {running_count} running · {stopped_count} stopped"
    )?;

    for (state, heading, count) in [
        (json::InstanceState::Running, "Running", running_count),
        (json::InstanceState::Stopped, "Stopped", stopped_count),
    ] {
        if count == 0 {
            continue;
        }
        let show_usage = state == json::InstanceState::Running;
        let mut headers = vec!["NAME", "IMAGE"];
        if show_restore {
            headers.push("RESTORE");
        }
        if show_growth {
            headers.push("DISK GROWTH");
        }
        if show_network {
            headers.push("NETWORK");
        }
        let usage_start = headers.len();
        if show_usage {
            headers.extend(["LOAD (1M)", "MEM", "DISK"]);
        }

        // Validated names and all other cells are ASCII, so byte length is
        // also the display width.
        let mut widths: Vec<_> = headers.iter().map(|header| header.len()).collect();
        let mut rows = Vec::with_capacity(count + 1);
        rows.push(headers.into_iter().map(str::to_owned).collect());
        for status in statuses.iter().filter(|status| status.state == state) {
            let mut row = vec![status.name.to_string(), status.image.to_string()];
            if show_restore {
                row.push(pending_cell(status.restore_pending.is_some()));
            }
            if show_growth {
                row.push(pending_cell(status.disk_growth_pending));
            }
            if show_network {
                row.push(
                    status
                        .network
                        .map_or("-", config::FirecrackerNetworkMode::as_str)
                        .to_owned(),
                );
            }
            if show_usage {
                let usage = status.usage.as_ref().map_or_else(
                    || ["-".to_owned(), "-".to_owned(), "-".to_owned()],
                    |usage| {
                        [
                            format!("{:.2}", usage.load_1m),
                            format!("{}%", usage.memory_percent()),
                            format!("{}%", usage.disk_percent()),
                        ]
                    },
                );
                row.extend(usage);
            }
            for (cell, width) in row.iter().zip(&mut widths) {
                *width = (*width).max(cell.len());
            }
            rows.push(row);
        }

        writeln!(out, "\n{heading}")?;
        for row in rows {
            for (index, (cell, width)) in row.iter().zip(&widths).enumerate() {
                if index > 0 {
                    write!(out, "  ")?;
                }
                if index >= usage_start {
                    write!(out, "{cell:>width$}", width = *width)?;
                } else if index + 1 < widths.len() {
                    write!(out, "{cell:<width$}", width = *width)?;
                } else {
                    write!(out, "{cell}")?;
                }
            }
            writeln!(out)?;
        }
    }

    Ok(())
}

fn pending_cell(pending: bool) -> String {
    if pending { "pending" } else { "-" }.to_owned()
}

/// Inputs to `coop resize`. At least one of `disk`/`mem`/`vcpus` is set;
/// that invariant is enforced at the CLI boundary by the `resize_targets`
/// arg group, so this is a plain data bundle (kept together to stay under
/// the positional-parameter limit, like [`UpOpts`]/[`StartOpts`]).
pub(crate) struct ResizeOpts<'a> {
    pub(crate) name: Option<&'a config::InstanceName>,
    pub(crate) disk: Option<config::DiskSize>,
    pub(crate) mem: Option<config::VmMemory>,
    pub(crate) vcpus: Option<std::num::NonZeroU8>,
    pub(crate) start: bool,
    pub(crate) config_path: &'a Path,
}

pub(crate) fn cmd_resize(
    be: &backend::PlatformBackend,
    cfg: &mut config::CoopConfig,
    opts: &ResizeOpts<'_>,
) -> Result<()> {
    // A below-minimum `--mem` is rejected at the CLI boundary by
    // `VmMemory::parse_cli`, so `opts.mem` is already provably bootable
    // here; no half-applied instance can result from a bad value. (The CLI
    // ArgGroup guarantees at least one of size/mem/vcpus is present.)
    let inst = cfg.resolve_instance(opts.name)?;
    crate::restore_intent::ensure_contract_ready(&inst)?;
    if let Some(disk_size) = opts.disk {
        let current = current_disk_bytes(be, &inst)?;
        let size = disk_size.resolve_from_bytes(current)?;
        anyhow::ensure!(
            size.as_bytes() >= current,
            "Shrinking is not supported (current image: {}; requested: {})",
            config::format_disk_bytes(current),
            config::format_disk_bytes(size.as_bytes())
        );
    }
    let _provisioning = crate::creation_hooks::lock_provisioning(&inst)?;
    let was_running = be.as_running(cfg, inst.clone())?.is_some();
    let boot_agents = if was_running {
        match crate::agent_boot_state::AgentBootState::load(&inst)? {
            Some(crate::agent_boot_state::AgentBootState::Enabled) => true,
            Some(crate::agent_boot_state::AgentBootState::Disabled) => false,
            None => {
                tracing::warn!(
                    "Instance '{}' predates recorded agent boot state; resize will restart it without agent bootstrap",
                    inst.name
                );
                false
            }
        }
    } else {
        false
    };
    if was_running {
        backend::boot_preflight_for_agents(cfg, &inst.agents()?)?;
    }
    let (stopped, stop_outcome) = if was_running {
        stop_confirmed(be, cfg, &inst, true)?
    } else {
        (be.as_stopped(inst)?, backend::StopOutcome::AlreadyStopped)
    };
    let restart = stop_outcome == backend::StopOutcome::StoppedRunning;
    let resized_inst = stopped.instance().clone();
    let name = resized_inst.name.clone();

    if let Some(disk_size) = opts.disk {
        let new_size = match disk_size {
            config::DiskSize::Absolute(size) => size,
            config::DiskSize::Relative(_) => {
                disk_size.resolve_from_bytes(current_disk_bytes(be, stopped.instance())?)?
            }
        };
        be.resize_disk(cfg, &stopped, new_size)?;
    }

    // A stopped Firecracker disk must boot once to complete online ext4
    // growth before resize can report success. A running instance returns to
    // running, while --start explicitly requests that state for any instance.
    let grow_now = cfg!(target_os = "linux") && opts.disk.is_some();
    let start_after = opts.start || restart || grow_now;
    if opts.mem.is_some() || opts.vcpus.is_some() {
        // A running VM needs the normal restart path to restore its forwards
        // and guest setup. For an initially stopped VM, the backend's start
        // also retains its machine-resource rollback on a failed boot.
        let backend_start = start_after && !restart;
        let operation = be
            .set_machine_resources(cfg, stopped, opts.mem, opts.vcpus, backend_start)
            .with_context(|| {
                format!(
                    "Resize of instance '{name}' reached the machine-resource step; \
                     inspect `coop status {name}` before retrying"
                )
            })?;
        if restart {
            let stopped = operation.into_stopped(resized_inst.clone());
            let restart_opts = network_restart_options(&name, opts.config_path, !boot_agents);
            restart_confirmed_instance(be, cfg, stopped, &restart_opts, RestartPurpose::Resize)
                .with_context(|| {
                format!("Resize changed instance '{name}', but restart failed; inspect `coop status {name}` before retrying")
            })?;
        } else if backend_start && !opts.start {
            finish_temporary_resize_boot(be, cfg, &resized_inst, operation)?;
        }
    } else if restart {
        let restart_opts = network_restart_options(&name, opts.config_path, !boot_agents);
        restart_confirmed_instance(be, cfg, stopped, &restart_opts, RestartPurpose::Resize)
            .with_context(|| {
            format!("Resize changed instance '{name}', but restart failed; inspect `coop status {name}` before retrying")
        })?;
    } else if start_after {
        let operation = be.start_confirmed_stopped(cfg, stopped).with_context(|| {
            format!(
                "Disk image resize for instance '{name}' completed before start failed. \
                 The VM may have started; inspect it with `coop status {name}` before retrying"
            )
        })?;
        if !opts.start {
            finish_temporary_resize_boot(be, cfg, &resized_inst, operation)?;
        }
    }

    Ok(())
}

fn finish_temporary_resize_boot(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    inst: &config::Instance,
    operation: backend::InstanceOperationGuard,
) -> Result<()> {
    if let Ok(target) = be.ssh_target(cfg, inst) {
        port_forward::teardown_ssh_forwards(inst, &target);
    }
    let stopped = be.stop_started_with_guard(cfg, inst, operation)?;
    cleanup_confirmed_stop(&stopped, |stopped| be.cleanup_stopped(cfg, stopped))
}

/// Save a stopped instance's filesystem as a reusable image.
///
/// The inverse of `coop up --image`: the committed image is an ordinary
/// coop image (`coop images` lists it, `coop up --image` relaunches it).
/// The instance must be stopped for filesystem consistency; overwriting
/// an existing image name requires `force`.
pub(crate) fn cmd_commit(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    name: Option<&config::InstanceName>,
    image: &config::ImageName,
    force: bool,
) -> Result<()> {
    let inst = cfg.resolve_instance(name)?;
    crate::restore_intent::ensure_contract_ready(&inst)?;
    let source_image = inst.image.clone();

    // Serialize disk/template/metadata publication as one image operation.
    // Firecracker setup uses the same sibling lock, so it cannot reuse the
    // fixed staging name while commit is repairing it.
    let _image_lock = setup::lock_image_publication(cfg, image)?;
    let destination_existed = cfg.image_dir(image).exists();

    // Refuse to clobber an existing image unless asked. Checked before
    // gating on stopped state so a typo'd or already-taken name fails fast.
    if be.image_is_built(cfg, image) && !force {
        bail!("Image '{image}' already exists. Pass --force to overwrite it.");
    }

    let stopped = be.as_stopped(inst)?;

    #[cfg(not(target_os = "macos"))]
    if crate::disk_growth::is_pending(stopped.instance())? {
        bail!(
            "Instance '{}' has disk growth pending; start it and finish ext4 growth before committing",
            stopped.instance().name
        );
    }

    // Carry the source image's template config over to the new image with a
    // fresh creation timestamp. This is the backend-agnostic half of the
    // image (guest_user, profiles, hashes) that `coop up` reads back. Load it
    // *before* writing any disk artifact so a missing or unreadable source
    // config fails fast, leaving no half-written image behind.
    let mut template_config = stopped.instance().source_template(cfg).with_context(|| {
        format!("Failed to load template config for source image '{source_image}'")
    })?;

    template_config.created = setup::utc_timestamp();
    template_config.capabilities.clear();
    be.prepare_committed_image_metadata(&mut template_config);
    if let Err(error) = be.commit_disk(cfg, &stopped, image, &template_config) {
        // A pre-publication failure for a new image may leave only the empty
        // private directory created for staging. Remove it so `coop images`
        // cannot report a phantom; a marker/disk from an interrupted
        // publication makes this intentionally fail with DirectoryNotEmpty.
        if !destination_existed {
            setup::cleanup_unpublished_image_dir(cfg, image);
        }
        return Err(error);
    }

    tracing::info!(
        "Committed instance '{}' to image '{image}'. \
         Relaunch with `coop up --image {image}`.",
        stopped.instance().name,
    );
    Ok(())
}

/// Inputs to `coop restore`.
pub(crate) struct RestoreOpts<'a> {
    pub(crate) name: Option<&'a config::InstanceName>,
    pub(crate) mode: RestoreMode<'a>,
}

/// What `coop restore` does with the disk once it has been replaced.
///
/// An enum rather than a `reprovision: bool` beside the flags that only mean
/// anything when it is set: this makes the illegal combinations
/// unrepresentable here, mirroring the `requires = "reprovision"` the CLI
/// enforces at the boundary. The image lives in the variants for the same
/// reason — it is optional only under `--reprovision`, so a single
/// `Option<&ImageName>` on `RestoreOpts` would let a caller ask for a
/// checkpoint rollback with no image to roll back to, and leave the handler
/// to guess.
pub(crate) enum RestoreMode<'a> {
    /// Replace the disk and stop there — the `coop commit` checkpoint loop.
    /// The restored disk already carries `/workspace` and the installed
    /// plugins, so the follow-up `coop start` must leave them alone.
    DiskOnly {
        /// Image to roll back to. Not optional: `--image` is required without
        /// `--reprovision`, and a rollback onto the image the instance already
        /// records would be a destructive no-op rather than a useful default.
        image: &'a config::ImageName,
    },
    /// Provision the replaced disk as a first boot and leave the instance
    /// running — a base image, with nothing on the new disk to preserve.
    Reprovision(ReprovisionOpts<'a>),
}

/// The `--reprovision`-only inputs to `coop restore`.
pub(crate) struct ReprovisionOpts<'a> {
    /// Image to reset onto. `None` keeps the image the instance already
    /// records — meaningful only here, which is why it is not on
    /// [`RestoreOpts`].
    pub(crate) image: Option<&'a config::ImageName>,
    /// Skip the destructive-action confirmation.
    pub(crate) yes: bool,
    pub(crate) no_agents: bool,
    pub(crate) no_prompt: bool,
    /// Path to the on-disk config file, forwarded to the PAT binding prompt.
    pub(crate) config_path: &'a Path,
}

/// Replace a stopped instance's filesystem with image `image`'s, in place.
///
/// The instance keeps its name, index, IP, and workspace association — only
/// the disk is replaced. Its recorded origin image is updated so the
/// guest-user lookup and status lineage track the restored image. Run
/// `coop start` afterwards to bring the instance back up.
///
/// That default is the `coop commit` checkpoint loop, where the restored disk
/// already carries `/workspace` and the installed plugins and a restart must
/// leave them alone. [`RestoreMode::Reprovision`] is the other case — a base
/// image, with nothing on the new disk to preserve — and routes to
/// [`reprovision_instance`] instead.
fn ensure_restore_image_usable(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    image: &config::ImageName,
    control: config::FirecrackerControlMode,
) -> Result<()> {
    if !be.image_is_built(cfg, image) {
        bail!("No image '{image}' found. Run `coop images` to list available images.");
    }
    be.validate_image_control(cfg, image, control)
}

pub(crate) fn cmd_restore(
    be: &backend::PlatformBackend,
    cfg: &mut config::CoopConfig,
    opts: &RestoreOpts<'_>,
) -> Result<()> {
    let image = match &opts.mode {
        RestoreMode::Reprovision(reprovision) => {
            return reprovision_instance(be, cfg, opts.name, reprovision);
        }
        RestoreMode::DiskOnly { image } => *image,
    };

    let inst = cfg.resolve_instance(opts.name)?;
    let _image_lock = setup::lock_image_publication(cfg, image)?;

    ensure_restore_image_usable(be, cfg, image, inst.firecracker_control())?;
    let target_template = setup::TemplateConfig::load_for(cfg, image)?;
    super::model::validate_restore_target(&inst, cfg, &target_template.agents)?;

    let stopped = be.as_stopped(inst)?;
    crate::model_apply::cancel(stopped.instance())?;
    crate::proxy::stop_checked(stopped.instance())?;
    crate::restore_intent::RestoreIntent {
        image: image.clone(),
        template: target_template.clone(),
        phase: crate::restore_intent::RestorePhase::DiskSwapPending,
    }
    .save(stopped.instance())?;
    crate::creation_hooks::restore_disk(
        stopped.instance(),
        &be.disk_path(stopped.instance())?,
        || be.restore_disk(cfg, &stopped, image),
    )?;
    #[cfg(not(target_os = "macos"))]
    crate::disk_growth::clear(stopped.instance())?;

    // Persist lineage only after replacement finishes. A failed copy or network
    // patch can leave a partial disk; re-running restore completes replacement.
    let mut restored = stopped.instance().clone();
    restored.set_image_with_template(image.clone(), target_template)?;
    crate::restore_intent::RestoreIntent::clear(&restored)?;

    tracing::info!(
        "Restored instance '{name}' from image '{image}'. \
         Run `coop start {name}` to bring it back up — or, if '{image}' is a \
         base image rather than a checkpoint, \
         `coop restore {name} --image {image} --reprovision` to re-sync \
         /workspace and reinstall plugins.",
        name = restored.name,
    );
    Ok(())
}

/// Wipe an instance's guest filesystem and bring it back with the same
/// settings it already had — `coop restore --reprovision`.
///
/// The inverse of "destroy it and remember every flag I passed": the
/// instance keeps its name, index, IP, image, disk size, workspace
/// association, port forwards and guest env, but its disk is replaced with a
/// fresh copy of its image and the guest is provisioned from scratch —
/// workspace re-synced, agents re-bootstrapped, plugins and MCP servers
/// reinstalled.
///
/// Only persisted settings can be replayed. The saved creation recipe is reset
/// and runs again after workspace provisioning, followed by its deferred startup
/// command when a creation hook was selected. Extra `--extra-mount` directories
/// and `--exclude-git` are not persisted.
///
/// The plain [`cmd_restore`] path replaces the disk but leaves the follow-up
/// `coop start` on the [`backend::BootMode::Restart`] path, which skips
/// exactly the work a blank disk needs. This runs the first-boot path instead.
#[expect(
    clippy::too_many_lines,
    reason = "reprovision coordinates image preflight, VM stop, disk swap, and guest recovery"
)]
fn reprovision_instance(
    be: &backend::PlatformBackend,
    cfg: &mut config::CoopConfig,
    name: Option<&config::InstanceName>,
    opts: &ReprovisionOpts<'_>,
) -> Result<()> {
    let inst = cfg.resolve_instance(name)?;
    let _provisioning = crate::creation_hooks::lock_provisioning(&inst)?;
    let image = opts.image.cloned().unwrap_or_else(|| inst.image.clone());

    preflight_reprovision_image(be, cfg, &inst, &image, opts.no_agents)?;

    // Load host-side settings before stopping the guest, so malformed state
    // aborts while it is still running. The image-dependent payload is prepared
    // under the image lock after the stop, before the disk is replaced.
    let workspace_state = workspace::WorkspaceState::try_load(&inst)?;
    let saved_forwards = port_forward::ForwardsState::try_load(&inst)?
        .map(|s| s.forwards)
        .unwrap_or_default();
    let saved_guest_env = guest_env_state::GuestEnvState::try_load(&inst)?
        .map(|s| s.entries)
        .unwrap_or_default();

    check_reprovision_workspace_source(
        &inst.name,
        inst.firecracker_network(),
        workspace_state.as_ref(),
    )?;

    // Resolved here rather than at the point of use: `Mount::from_parts`
    // canonicalizes and rejects a missing host directory.
    let ws_inputs = reprovision_workspace_inputs(workspace_state.as_ref())?;
    #[cfg(target_os = "macos")]
    crate::lima::check_requested_mounts(cfg, &ws_inputs.mounts)?;
    let forwards = config::merge_forward_ports(&cfg.forward_ports, &saved_forwards);

    confirm_reprovision(cfg, &inst, &image, workspace_state.as_ref(), opts)?;

    // Interactive work is complete. Snapshot the selected image contract and
    // keep its publication lock through stop, copy, and lineage publication so
    // a forced concurrent commit cannot invalidate either preflight.
    let image_lock = setup::lock_image_publication(cfg, &image)?;
    validate_reprovision_image(be, cfg, &inst, &image, opts.no_agents)?;
    let target_template = setup::TemplateConfig::load_for(cfg, &image)?;
    super::model::validate_restore_target(&inst, cfg, &target_template.agents)?;
    #[cfg(not(target_os = "macos"))]
    ensure_reprovision_growth_supported(
        cfg,
        &image,
        &target_template,
        current_disk_bytes(be, &inst)?,
    )?;

    // Installed before the stop, so a Ctrl-C during it is handled too.
    let _guard = signal::install_handlers();

    // Stop before the swap: `restore_disk` needs a stopped instance, and a
    // live guest would keep writing to the disk about to be replaced.
    // `cmd_stop` already does the whole sequence — forwards down before the
    // VM so the SSH control master exits while the guest is reachable, the
    // stale-forward teardown for an already-stopped VM, and the best-effort
    // `proxy::stop` (the guest's copy of the capability token dies with the
    // disk; the first-boot bootstrap reissues it).
    //
    // It swallows a failed `as_running` probe, which is fine here: the
    // `as_stopped` proof below is what actually gates the disk swap.
    cmd_stop(be, cfg, &inst)?;

    let payload = prepare_reprovision_payload(be, cfg, &inst, &image, &ws_inputs.mounts, forwards)?;

    // The instance's own forward set is authoritative — it already folded in
    // `cfg.forward_ports` at creation; merging again picks up forwards added
    // to `config.toml` since.
    //
    // Checked after the teardown rather than at the top:
    // `check_host_port_collisions` binds each host port to probe it, so while
    // the instance is still running its *own* forwarder holds them and every
    // forward would look taken.
    // The bail names `--forward-port`, which `restore` does not expose, and
    // the instance is stopped by now — so say both. Reachable without the
    // user having asked about ports at all: a `forward_ports` entry added to
    // `config.toml` since creation whose host port is busy, or two entries
    // with distinct guest ports sharing one host port (`merge_forward_ports`
    // dedupes on the guest port only).
    port_forward::check_host_port_collisions(&payload.forwards).with_context(|| {
        format!(
            "Instance '{}' is stopped and was not reprovisioned. Free the host port \
             or drop the conflicting `forward_ports` entry from config.toml, then \
             re-run `coop restore {} --reprovision` — or `coop start {}` to bring \
             it back as it was.",
            inst.name, inst.name, inst.name,
        )
    })?;

    // Prove the instance is stopped before reading or replacing its disk.
    // The name is copied out first: `as_stopped` consumes `inst`, and the
    // post-swap error context below needs it.
    let reprovisioned_name = inst.name.clone();
    let stopped = be.as_stopped(inst)?;
    crate::model_apply::cancel(stopped.instance())?;

    // The replacement can be smaller than a previously resized disk. Record
    // the exact old length before the swap so no partial GiB is lost.
    let previous_disk_bytes = current_disk_bytes(be, stopped.instance())?;
    let previous_disk = config::GiB::from_bytes_ceil(previous_disk_bytes)?;
    #[cfg(not(target_os = "macos"))]
    ensure_reprovision_growth_supported(cfg, &image, &target_template, previous_disk_bytes)?;

    // Last chance to honour a Ctrl-C. `install_handlers` only sets a sticky
    // flag, so the SIGINT that arrived during the stop above is recorded but
    // not acted on until a check site observes it — and the next one is past
    // the swap. This is the longest window before the point of no return.
    signal::check_shutdown()?;

    crate::restore_intent::RestoreIntent {
        image: image.clone(),
        template: target_template.clone(),
        phase: crate::restore_intent::RestorePhase::DiskSwapPending,
    }
    .save(stopped.instance())?;
    crate::creation_hooks::restore_disk(
        stopped.instance(),
        &be.disk_path(stopped.instance())?,
        || be.restore_disk(cfg, &stopped, &image),
    )?;
    #[cfg(not(target_os = "macos"))]
    crate::disk_growth::clear(stopped.instance())?;

    // Past this point the old disk is gone and there is nothing to roll back
    // to. Failures before creation preparation completes need disk-replacement
    // recovery advice. It carries `previous_disk`, which only this process
    // knows: a re-run measures the replacement image and skips the re-grow.
    let partial = || {
        reprovision_partial_message(
            &reprovisioned_name,
            &image,
            previous_disk_bytes,
            previous_disk,
        )
    };

    // Persist lineage only after replacement finishes.
    let mut inst = stopped.instance().clone();
    inst.set_image_with_template(image.clone(), target_template)
        .with_context(partial)?;
    let mut intent = crate::restore_intent::RestoreIntent::load(&inst)?
        .context("Restore intent disappeared during reprovision")?;
    intent.phase = crate::restore_intent::RestorePhase::ProvisioningPending;
    intent.save(&inst).with_context(partial)?;
    drop(image_lock);

    let replacement_bytes = current_disk_bytes(be, &inst).with_context(partial)?;
    if let Some(target) =
        reprovision_regrow_target(previous_disk_bytes, replacement_bytes, previous_disk)
    {
        be.resize_disk(cfg, &stopped, target)
            .with_context(partial)?;
    }

    drop(stopped);

    signal::check_shutdown().with_context(partial)?;

    // The bootstrap pass reads `cfg.guest_env`, so fold the persisted set in
    // the way a restart does.
    for (key, value) in &saved_guest_env {
        cfg.guest_env.insert(key.clone(), value.clone());
    }

    let inputs = FirstBootInputs {
        source: FirstBootSource::from_options(
            ws_inputs.workspace_dir.as_deref(),
            ws_inputs.git_repo.as_deref(),
        ),
        clone_recovery: backend::CloneRecovery::Reprovision(&inst.name),
        mounts: &ws_inputs.mounts,
        // No command persists `--exclude-git`, so it cannot be replayed: a
        // workspace originally pushed without `.git/` is re-synced with it.
        exclude_git: false,
        no_agents: opts.no_agents,
        post_start_override: None,
        persisted_guest_env: &saved_guest_env,
    };

    let provision_result = crate::restore_intent::with_provisioning_permit(&inst, || {
        be.start_existing(cfg, &inst)?;
        provision_first_boot(be, cfg, &inst, &inputs, &payload)
    });
    if let Err(error) = provision_result {
        return Err(reprovision_error_with_recovery(&inst, error, partial));
    }

    tracing::info!("Instance '{}' reprovisioned", inst.name);
    Ok(())
}

fn reprovision_error_with_recovery(
    inst: &config::Instance,
    error: anyhow::Error,
    partial: impl FnOnce() -> String,
) -> anyhow::Error {
    // Only confirmed marker absence means the creation recipe alone is pending.
    match crate::restore_intent::RestoreIntent::load(inst) {
        Ok(None) => error,
        Ok(Some(_)) => error.context(partial()),
        Err(marker_error) => error
            .context(format!(
                "Failed to inspect restore intent: {marker_error:#}"
            ))
            .context(partial()),
    }
}

fn preflight_reprovision_image(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    inst: &config::Instance,
    image: &config::ImageName,
    no_agents: bool,
) -> Result<()> {
    let image_lock = setup::lock_image_publication(cfg, image)?;
    validate_reprovision_image(be, cfg, inst, image, no_agents)?;
    drop(image_lock);
    Ok(())
}

fn validate_reprovision_image(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    inst: &config::Instance,
    image: &config::ImageName,
    no_agents: bool,
) -> Result<()> {
    ensure_restore_image_usable(be, cfg, image, inst.firecracker_control())?;
    let target_agents = setup::TemplateConfig::load_for(cfg, image)?.agents;
    preflight_isolated_bootstrap_for_network(
        cfg,
        inst,
        image,
        inst.firecracker_network(),
        no_agents,
        backend::BootMode::FirstBoot,
        &target_agents,
    )
}

fn confirm_reprovision(
    cfg: &mut config::CoopConfig,
    inst: &config::Instance,
    image: &config::ImageName,
    workspace_state: Option<&workspace::WorkspaceState>,
    opts: &ReprovisionOpts<'_>,
) -> Result<()> {
    if !opts.yes
        && !prompt::confirm(&reprovision_confirmation(
            &inst.name,
            image,
            workspace_state,
        ))?
    {
        bail!(
            "Aborted — instance '{}' left untouched.\n\
             Pass -y to reprovision without the prompt (required when stdin is \
             not a TTY).",
            inst.name,
        );
    }

    let hint = if pat_prompt::RepoHint::needed(cfg, inst) {
        pat_prompt::RepoHint::for_instance(inst)
            .unwrap_or_else(|_| pat_prompt::RepoHint::unrecorded())
    } else {
        pat_prompt::RepoHint::unrecorded()
    };
    if inst.firecracker_network() != config::FirecrackerNetworkMode::Isolated {
        pat_prompt::maybe_prompt_existing_vm(
            cfg,
            opts.config_path,
            inst,
            &hint,
            &pat_prompt::SystemPromptIo::new(opts.no_prompt),
        )?;
    }
    Ok(())
}

/// Reject a recorded workspace association that a reprovision could not act
/// on, while the guest is still intact.
///
/// Both failures would otherwise surface inside `provision_first_boot`, after
/// `restore_disk` has already destroyed the disk.
fn check_reprovision_workspace_source(
    name: &config::InstanceName,
    network: config::FirecrackerNetworkMode,
    state: Option<&workspace::WorkspaceState>,
) -> Result<()> {
    if let Some(workspace::WorkspaceState {
        source: workspace::WorkspaceSource::GitRepo { url },
        ..
    }) = state
    {
        backend::validate_clone_url(url.as_str())?;
    }
    if network == config::FirecrackerNetworkMode::Isolated
        && state.is_some_and(|state| {
            matches!(&state.source, workspace::WorkspaceSource::GitRepo { .. })
        })
    {
        bail!(
            "Instance '{name}' records a git-repo workspace that must be cloned inside the guest, \
             which is unavailable in isolated network mode. Switch the stopped VM to open before \
             reprovisioning, or recreate it from a host workspace copy"
        );
    }
    let Some(host_path) = state.and_then(|s| s.source.host_path()) else {
        return Ok(());
    };

    // The host directory moved or was deleted since creation, so there is
    // nothing to re-sync from.
    if !host_path.is_dir() {
        bail!(
            "Instance '{name}' records workspace {}, which is not a directory.\n\
             Put it back at that path, or `coop destroy {name}` and `coop up` \
             from the new location — reprovisioning now would leave the guest \
             with no workspace to sync back.\n\
             Nothing re-points an existing instance's recorded workspace: \
             `coop up` matches on the canonical path and would create a second \
             instance, and `coop push --dir` does not persist the new source.",
            host_path.display(),
        );
    }

    // Neither arm can carry a non-UTF-8 path back to the guest: the
    // `Workspace` arm goes through `FirstBootSource::Workspace`
    // (`&str`), and the `Mount` arm through `Mount::from_parts`,
    // which also takes `&str`. Both would see only a lossy rendering naming a
    // different (missing) directory, so both would bail *after* the swap — and
    // identically on every re-run, making the "re-run to finish" advice
    // unreachable. Rejecting here is what keeps that promise true.
    if host_path.to_str().is_none() {
        bail!(
            "Instance '{name}' records workspace {}, whose path is not valid UTF-8.\n\
             `coop restore --reprovision` cannot re-sync it, and moving the \
             directory would not help: nothing re-points an existing instance's \
             recorded workspace, so this would fail again on every run.\n\
             Recover with `coop destroy {name}` and a fresh `coop up` from a \
             UTF-8 path.",
            host_path.display(),
        );
    }

    Ok(())
}

/// The workspace inputs reconstructed for first-boot provisioning. Paths and
/// URLs are owned because `FirstBootInputs` borrows them during provisioning.
///
/// Named fields rather than a tuple: `workspace_dir` and `git_repo` are both
/// `Option<String>`, so positional slots would let a swap turn a re-sync into
/// a clone attempt with no compile error.
#[derive(Debug, Default)]
struct ReprovisionWorkspaceInputs {
    /// Host directory to re-sync into the guest.
    workspace_dir: Option<String>,
    /// Clone URL to re-clone into the guest.
    git_repo: Option<String>,
    /// Host directories to re-mount (Lima) or re-sync (Firecracker).
    mounts: Vec<config::Mount>,
}

fn prepare_reprovision_payload(
    be: &backend::PlatformBackend,
    cfg: &config::CoopConfig,
    inst: &config::Instance,
    image: &config::ImageName,
    mounts: &[config::Mount],
    forwards: Vec<config::PortForward>,
) -> Result<BootPayload> {
    BootPayload::prepare(be, cfg, &backend::persisted_guest_user(cfg, image), mounts, forwards).with_context(|| {
        format!(
            "Instance '{}' is stopped and was not reprovisioned. Fix the host input, then \
             re-run `coop restore {} --image {} --reprovision` or run `coop start {}` to bring it back as it was.",
            inst.name, inst.name, image, inst.name
        )
    })
}

/// Rebuild the first-boot workspace inputs from the association the
/// instance recorded at creation, so the first-boot sync repopulates the
/// blank disk from the same source it was originally filled from.
///
/// `WorkspaceState` records only the *primary* source, so extra
/// `--extra-mount` data directories are not replayed. What that costs is
/// backend-dependent: on Firecracker a mount is a one-time sync into the
/// rootfs, so `/data` comes back empty; on Lima it is declared in `lima.yaml`,
/// which `restore_disk` does not touch and `start_existing` re-reads, so it
/// may be served again. Either way coop does not re-establish it, and there is
/// no recovery short of `coop destroy` and a fresh `coop up`: `--extra-mount`
/// is creation-only (`coop up` against an existing instance rejects it), and
/// `coop push` writes to the recorded `guest_path`, not to an arbitrary mount
/// point.
fn reprovision_workspace_inputs(
    state: Option<&workspace::WorkspaceState>,
) -> Result<ReprovisionWorkspaceInputs> {
    let Some(state) = state else {
        return Ok(ReprovisionWorkspaceInputs::default());
    };
    Ok(match &state.source {
        workspace::WorkspaceSource::Workspace { host_path } => ReprovisionWorkspaceInputs {
            workspace_dir: Some(host_path.display().to_string()),
            git_repo: None,
            mounts: Vec::new(),
        },
        workspace::WorkspaceSource::GitRepo { url } => ReprovisionWorkspaceInputs {
            workspace_dir: None,
            git_repo: Some(url.as_str().to_string()),
            mounts: Vec::new(),
        },
        // Through `Mount::from_parts`, not a struct literal: it is the single
        // source of truth for the canonicalize / is-dir invariants, and this
        // path comes from `workspace.json` rather than a validated CLI
        // argument. On Firecracker the mount is re-synced with `rsync`, which
        // parses its own source argument, so an unvalidated path here would
        // reach a host-side command.
        workspace::WorkspaceSource::Mount { host_path } => ReprovisionWorkspaceInputs {
            workspace_dir: None,
            git_repo: None,
            mounts: vec![config::Mount::from_parts(
                &host_path.to_string_lossy(),
                state.guest_path.clone(),
            )?],
        },
    })
}

/// Advice attached to every failure after the disk has been replaced. The old
/// filesystem is gone by then, so the useful thing to say is what survived and
/// that re-running completes the job.
///
/// The recovery command names `--image` rather than leaning on the
/// `--reprovision` default, because `set_image` is one of the steps that can
/// fail here. If it does, `instance.json` still records the *previous* image,
/// and a defaulted re-run would wipe the disk back to that one instead of
/// finishing the reprovision that was asked for.
fn reprovision_partial_message(
    name: &config::InstanceName,
    image: &config::ImageName,
    previous_disk_bytes: u64,
    previous_disk: config::GiB,
) -> String {
    format!(
        "Instance '{name}' was reset but not fully provisioned. \
         Re-run `coop restore {name} --image {image} --reprovision` to finish.\n\
         Its disk was {} before the reset. Nothing persists \
         that, and a re-run measures the replacement image, so \
         check `coop status {name}` and run `coop resize {name} --size \
         {previous_disk}` if the re-grow did not complete.",
        config::format_disk_bytes(previous_disk_bytes),
    )
}

/// The destructive-action prompt, naming what is about to be lost and what
/// carries over, so the answer is an informed one.
fn reprovision_confirmation(
    name: &config::InstanceName,
    image: &config::ImageName,
    state: Option<&workspace::WorkspaceState>,
) -> String {
    let restored = match state.map(|s| &s.source) {
        Some(workspace::WorkspaceSource::Workspace { host_path }) => {
            format!(
                "\n/workspace will be re-synced from {}.",
                host_path.display()
            )
        }
        Some(workspace::WorkspaceSource::GitRepo { url }) => {
            format!("\n/workspace will be re-cloned from {}.", url.as_str())
        }
        // Deliberately neutral: on Lima the host dir is served live and is
        // genuinely untouched, but on Firecracker the guest copy is a
        // one-time rsync, so guest-side edits under it are lost either way.
        Some(workspace::WorkspaceSource::Mount { host_path }) => {
            format!("\n{} is re-mounted from the host.", host_path.display())
        }
        None => "\nThis instance has no recorded workspace to restore.".to_string(),
    };
    format!(
        "Reprovision instance '{name}' from image '{image}'?\n\
         Everything written inside the guest is destroyed.{restored}\n\
         Name, IP, disk size, port forwards and guest env are kept."
    )
}

fn current_disk_bytes(be: &backend::PlatformBackend, inst: &config::Instance) -> Result<u64> {
    let path = be.disk_path(inst)?;
    Ok(std::fs::metadata(&path)
        .with_context(|| format!("Failed to stat {}", path.display()))?
        .len())
}

#[cfg(not(target_os = "macos"))]
fn ensure_reprovision_growth_supported(
    cfg: &config::CoopConfig,
    image: &config::ImageName,
    metadata: &setup::TemplateConfig,
    previous_bytes: u64,
) -> Result<()> {
    let image_bytes = std::fs::metadata(cfg.template_path_for(image))
        .context("Cannot stat reprovision image")?
        .len();
    if previous_bytes > image_bytes
        && !metadata
            .capabilities
            .contains(&setup::ImageCapability::FirecrackerOnlineExt4Growth)
    {
        bail!(
            "Image '{image}' has not been verified to contain guest resize2fs. Reprovisioning would require regrowth. The current instance was not replaced; rebuild a base image or use an image committed with e2fsprogs installed"
        );
    }
    Ok(())
}

fn reprovision_regrow_target(
    previous_bytes: u64,
    replacement_bytes: u64,
    previous_disk: config::GiB,
) -> Option<config::GiB> {
    if replacement_bytes < previous_bytes {
        Some(previous_disk)
    } else {
        None
    }
}

#[cfg(kani)]
mod proofs {
    use super::{config, reprovision_regrow_target};

    /// The caller rounds the exact old byte length to GiB before choosing a
    /// regrow target. If the replacement is shorter, the chosen target can
    /// hold every byte of the old disk; otherwise no regrow is requested.
    #[kani::proof]
    fn reprovision_regrow_preserves_exact_old_length() {
        let previous_bytes: u64 = kani::any();
        let replacement_bytes: u64 = kani::any();
        let rounded = previous_bytes.div_ceil(config::GIB_BYTES);
        let Some(previous_disk) = u32::try_from(rounded).ok().and_then(config::GiB::new) else {
            return;
        };
        let target = reprovision_regrow_target(previous_bytes, replacement_bytes, previous_disk);
        if replacement_bytes < previous_bytes {
            let target = target.expect("shorter replacement must regrow");
            assert_eq!(u64::from(target.as_u32()), rounded);
            assert!(u128::from(target.as_bytes()) >= u128::from(previous_bytes));
        } else {
            assert!(target.is_none());
            assert!(replacement_bytes >= previous_bytes);
        }
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "test code — panics are assertions")]
#[expect(clippy::expect_used, reason = "test code — panics are assertions")]
mod tests {
    use crate::backend::VmBackend as _;

    #[test]
    fn codex_local_key_requires_codex_in_an_open_network_image() {
        use crate::agents::{AgentId, AgentSet};
        use crate::model_state::ModelMode;

        let claude = AgentSet::new(vec![AgentId::Claude]).unwrap();
        let codex = AgentSet::new(vec![AgentId::Codex]).unwrap();
        assert!(!super::codex_local_key_enabled(
            &claude,
            false,
            ModelMode::Local
        ));
        assert!(!super::codex_local_key_enabled(
            &codex,
            true,
            ModelMode::Local
        ));
        assert!(!super::codex_local_key_enabled(
            &codex,
            false,
            ModelMode::Remote
        ));
        assert!(super::codex_local_key_enabled(
            &codex,
            false,
            ModelMode::Local
        ));
    }

    #[test]
    fn instance_list_groups_running_before_stopped() {
        use crate::commands::json::{InstanceState, InstanceSummary};
        use crate::config::{FirecrackerNetworkMode, InstanceName};

        let alpha = InstanceName::new("alpha").unwrap();
        let beta = InstanceName::new("beta").unwrap();
        let gamma = InstanceName::new("gamma").unwrap();
        let summaries = [
            InstanceSummary {
                name: &alpha,
                state: InstanceState::Stopped,
                network: None,
            },
            InstanceSummary {
                name: &beta,
                state: InstanceState::Running,
                network: Some(FirecrackerNetworkMode::Open),
            },
            InstanceSummary {
                name: &gamma,
                state: InstanceState::Running,
                network: Some(FirecrackerNetworkMode::Isolated),
            },
        ];
        let mut out = Vec::new();
        super::write_instance_list(&mut out, &summaries).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Running\n\
             NAME             NETWORK\n\
             beta             open\n\
             gamma            isolated\n\n\
             Stopped\n\
             NAME             NETWORK\n\
             alpha            n/a\n"
        );
    }

    #[test]
    fn instance_list_reports_empty_inventory() {
        let mut out = Vec::new();
        super::write_instance_list(&mut out, &[]).unwrap();
        assert_eq!(out, b"No instances found\n");
    }

    #[test]
    fn instance_status_groups_and_aligns_instances() {
        use crate::backend::{PlatformBackend, ResourceUsage};
        use crate::commands::json::{BackendKind, InstanceState, InstanceStatus};
        use crate::config::{FirecrackerNetworkMode, InstanceName, default_image_name};

        let image = default_image_name();
        let names = ["zulu", "long-running-instance", "alpha", "beta"]
            .map(|name| InstanceName::new(name).unwrap());
        for (backend, network) in [
            ("lima", None),
            ("firecracker", Some(FirecrackerNetworkMode::Isolated)),
        ] {
            let mut statuses = [
                (&names[0], InstanceState::Stopped, None),
                (
                    &names[1],
                    InstanceState::Running,
                    Some(ResourceUsage {
                        load_1m: 0.42,
                        mem_used_mib: 512,
                        mem_total_mib: 1024,
                        disk_used_mib: 256,
                        disk_total_mib: 1024,
                    }),
                ),
                (&names[2], InstanceState::Stopped, None),
                (&names[3], InstanceState::Running, None),
            ]
            .map(|(name, state, usage)| InstanceStatus {
                name,
                state,
                image: &image,
                agents: crate::agents::AgentSet::default(),
                restore_pending: None,
                disk_growth_pending: false,
                model_apply_pending: false,
                backend: BackendKind::of(&PlatformBackend::new()),
                network,
                usage,
            });
            let mut out = Vec::new();
            super::write_instance_status(&mut out, &mut statuses, backend).unwrap();

            let (network_header, network_cell, stopped_network_header, stopped_network_cell) =
                match network {
                    Some(_) => ("NETWORK   ", "isolated  ", "    NETWORK", "  isolated"),
                    None => ("", "", "", ""),
                };
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!(
                    "{backend} · 2 running · 2 stopped\n\n\
                     Running\n\
                     {:<21}  IMAGE    {network_header}LOAD (1M)  MEM  DISK\n\
                     {:<21}  default  {network_cell}        -    -     -\n\
                     {:<21}  default  {network_cell}     0.42  50%   25%\n\n\
                     Stopped\n\
                     NAME   IMAGE{stopped_network_header}\n\
                     alpha  default{stopped_network_cell}\n\
                     zulu   default{stopped_network_cell}\n",
                    "NAME", "beta", "long-running-instance",
                ),
            );
        }
    }

    #[test]
    fn instance_status_omits_empty_groups() {
        use crate::backend::PlatformBackend;
        use crate::commands::json::{BackendKind, InstanceState, InstanceStatus};
        use crate::config::{InstanceName, default_image_name};

        let name = InstanceName::new("sample").unwrap();
        let image = default_image_name();
        let mut status = InstanceStatus {
            name: &name,
            state: InstanceState::Stopped,
            image: &image,
            agents: crate::agents::AgentSet::default(),
            restore_pending: None,
            disk_growth_pending: false,
            model_apply_pending: false,
            backend: BackendKind::of(&PlatformBackend::new()),
            network: None,
            usage: None,
        };
        let mut out = Vec::new();
        super::write_instance_status(&mut out, std::slice::from_mut(&mut status), "lima").unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "lima · 0 running · 1 stopped\n\nStopped\nNAME    IMAGE\nsample  default\n",
        );

        status.restore_pending = Some(crate::restore_intent::RestorePhase::DiskSwapPending);
        let mut out = Vec::new();
        super::write_instance_status(&mut out, std::slice::from_mut(&mut status), "lima").unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "lima · 0 running · 1 stopped\n\nStopped\nNAME    IMAGE    RESTORE\nsample  default  pending\n",
        );

        status.restore_pending = None;
        status.state = InstanceState::Running;
        let mut out = Vec::new();
        super::write_instance_status(&mut out, &mut [status], "lima").unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "lima · 1 running · 0 stopped\n\n\
             Running\n\
             NAME    IMAGE    LOAD (1M)  MEM  DISK\n\
             sample  default          -    -     -\n",
        );
    }

    #[test]
    fn instance_status_reports_empty_inventory() {
        let mut out = Vec::new();
        super::write_instance_status(&mut out, &mut [], "lima").unwrap();
        assert_eq!(out, b"No instances found\n");
    }

    #[test]
    fn restore_image_preflight_distinguishes_a_missing_image() {
        let tmp = crate::test_support::private_tempdir().unwrap();
        let cfg = super::config::CoopConfig {
            data_dir: super::config::ConfigPath::new(tmp.path()),
            ..super::config::CoopConfig::default()
        };
        let image = super::config::ImageName::new("missing").unwrap();
        let error = super::ensure_restore_image_usable(
            &super::backend::PlatformBackend::new(),
            &cfg,
            &image,
            super::config::FirecrackerControlMode::LegacyTcp,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("No image 'missing' found"), "{error}");
    }

    #[test]
    fn isolated_agent_policy_covers_every_agent_and_prerequisite() {
        use super::{AgentKind, IsolatedAgentPolicy, isolated_agent_policy};
        use crate::config::FirecrackerNetworkMode;
        use crate::model_state::ModelMode;

        assert_eq!(
            isolated_agent_policy(
                FirecrackerNetworkMode::Open,
                AgentKind::Grok,
                ModelMode::Local,
                false,
            ),
            IsolatedAgentPolicy::Allowed,
        );
        assert_eq!(
            isolated_agent_policy(
                FirecrackerNetworkMode::Isolated,
                AgentKind::Grok,
                ModelMode::Remote,
                true,
            ),
            IsolatedAgentPolicy::GrokUnsupported,
        );
        for agent in [AgentKind::Claude, AgentKind::Codex] {
            assert_eq!(
                isolated_agent_policy(
                    FirecrackerNetworkMode::Isolated,
                    agent,
                    ModelMode::Local,
                    true,
                ),
                IsolatedAgentPolicy::LocalModelUnsupported,
            );
            assert_eq!(
                isolated_agent_policy(
                    FirecrackerNetworkMode::Isolated,
                    agent,
                    ModelMode::Remote,
                    false,
                ),
                IsolatedAgentPolicy::ProxyRequired,
            );
            assert_eq!(
                isolated_agent_policy(
                    FirecrackerNetworkMode::Isolated,
                    agent,
                    ModelMode::Remote,
                    true,
                ),
                IsolatedAgentPolicy::Allowed,
            );
        }
    }

    #[test]
    fn isolated_bootstrap_policy_distinguishes_skip_first_boot_and_restart() {
        use super::{IsolatedBootstrapPolicy, isolated_bootstrap_policy};
        use crate::backend::BootMode;
        use crate::config::FirecrackerNetworkMode;

        assert_eq!(
            isolated_bootstrap_policy(FirecrackerNetworkMode::Open, false, BootMode::FirstBoot,),
            IsolatedBootstrapPolicy::Skip,
        );
        assert_eq!(
            isolated_bootstrap_policy(FirecrackerNetworkMode::Isolated, true, BootMode::FirstBoot,),
            IsolatedBootstrapPolicy::Skip,
        );
        assert_eq!(
            isolated_bootstrap_policy(FirecrackerNetworkMode::Isolated, false, BootMode::FirstBoot,),
            IsolatedBootstrapPolicy::FirstBootAndAgents,
        );
        assert_eq!(
            isolated_bootstrap_policy(FirecrackerNetworkMode::Isolated, false, BootMode::Restart,),
            IsolatedBootstrapPolicy::AgentsOnly,
        );
    }

    #[test]
    fn isolated_bootstrap_accepts_either_proxy_but_requires_one() {
        let tmp = crate::test_support::private_tempdir().unwrap();
        let inst = super::config::Instance {
            name: super::config::InstanceName::new("test").unwrap(),
            index: super::config::InstanceIndex::new(0).unwrap(),
            dir: tmp.path().to_path_buf(),
            image: super::config::ImageName::new(super::config::DEFAULT_IMAGE).unwrap(),
            firecracker_control: super::config::FirecrackerControlMode::VsockIsolated,
        };
        inst.save().unwrap();
        let mut cfg = super::config::CoopConfig::default();
        let upstream = super::config::ProxyUpstream {
            credential: super::config::Secret::new("test-credential".to_string()),
            auth: super::config::ProxyAuthScheme::ApiKey,
        };
        let preflight = |cfg: &super::config::CoopConfig| {
            super::preflight_isolated_bootstrap_for_network(
                cfg,
                &inst,
                &inst.image,
                super::config::FirecrackerNetworkMode::Isolated,
                false,
                crate::backend::BootMode::Restart,
                &crate::agents::AgentSet::default(),
            )
        };

        let missing = preflight(&cfg).unwrap_err().to_string();
        assert!(missing.contains("at least one configured"), "{missing}");
        cfg.proxy.anthropic = Some(upstream.clone());
        preflight(&cfg).unwrap();
        cfg.proxy.anthropic = None;
        cfg.proxy.openai = Some(upstream);
        preflight(&cfg).unwrap();

        crate::model_state::ModelState {
            mode: crate::model_state::ModelMode::Local,
            ..Default::default()
        }
        .save(&inst)
        .unwrap();
        let local = preflight(&cfg).unwrap_err().to_string();
        assert!(
            local.contains("local model routing is unavailable"),
            "{local}"
        );
    }

    #[test]
    fn network_restart_uses_the_lock_protected_stop_outcome() {
        assert!(super::restart_network_after_stop(
            crate::backend::StopOutcome::StoppedRunning
        ));
        assert!(!super::restart_network_after_stop(
            crate::backend::StopOutcome::AlreadyStopped
        ));
    }

    #[test]
    fn network_restart_options_forward_only_restart_inputs() {
        let name = crate::config::InstanceName::new("networked").unwrap();
        let config_path = std::path::Path::new("/tmp/coop-network-config.toml");

        for no_agents in [false, true] {
            let opts = super::network_restart_options(&name, config_path, no_agents);
            assert_eq!(opts.name, Some(&name));
            assert_eq!(opts.config_path, config_path);
            assert_eq!(opts.no_agents, no_agents);
            assert!(opts.workspace_dir.is_none());
            assert!(opts.git_repo.is_none());
            assert!(!opts.no_prompt);
            assert!(opts.disk.is_none());
            assert!(opts.mounts.is_empty());
            assert!(!opts.exclude_git);
            assert!(opts.forward_ports.is_empty());
            assert!(opts.post_start_override.is_none());
            assert!(opts.persisted_guest_env.is_empty());
        }
    }

    fn check_stale_restart_preserves_creation_progress(root: &std::path::Path) {
        let mut cfg = cfg_with_data_dir(root.join("data"));
        cfg.post_create = Some("true".into());
        let inst = crate::config::Instance {
            name: crate::config::InstanceName::new("test").unwrap(),
            index: crate::config::InstanceIndex::new(0).unwrap(),
            dir: root.join("instance"),
            image: crate::config::ImageName::new("default").unwrap(),
            firecracker_control: crate::config::FirecrackerControlMode::LegacyTcp,
        };
        inst.save().unwrap();
        crate::creation_hooks::CreationState::select(&cfg, None)
            .unwrap()
            .save(&inst)
            .unwrap();
        crate::creation_hooks::set_preparation(&inst, crate::creation_hooks::Preparation::Ready)
            .unwrap();
        let recipe = inst.dir.join("creation.json");
        let before = std::fs::read(&recipe).unwrap();
        #[cfg(target_os = "linux")]
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "read _", "custom-vmm"])
            .arg("--config-file")
            .arg(inst.vm_config_path())
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        #[cfg(target_os = "linux")]
        let pid = child.id();
        #[cfg(not(target_os = "linux"))]
        let pid = std::process::id();
        std::fs::write(inst.pid_file_path(), pid.to_string()).unwrap();
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt as _;
            use std::os::unix::fs::PermissionsExt as _;

            let cmdline_path = format!("/proc/{pid}/cmdline");
            let mut ready = false;
            for _ in 0..500 {
                if std::fs::read(&cmdline_path).is_ok_and(|bytes| {
                    bytes
                        .split(|byte| *byte == 0)
                        .any(|arg| arg == inst.vm_config_path().as_os_str().as_bytes())
                }) {
                    ready = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(ready, "fixture did not expose its instance config argument");

            // Inspect the real child without granting the fixture other privileged operations.
            let sudo = root.join("sudo");
            let script = format!(
                "#!/bin/bash\nset -euo pipefail\n\
                 [ \"$#\" -eq 2 ] && [ \"$1\" = cat ] && \\\n                 [ \"$2\" = /proc/{pid}/cmdline ] || exit 1\n\
                 exec /bin/cat -- \"$2\"\n"
            );
            std::fs::write(&sudo, script).unwrap();
            std::fs::set_permissions(sudo, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let backend = crate::backend::PlatformBackend::new();
        assert!(backend.is_running(&inst));
        let config_path = root.join("config.toml");
        let opts = start_opts(Vec::new(), &config_path);
        let error = crate::commands::lifecycle::restart_instance(&backend, &mut cfg, &inst, &opts)
            .expect_err("stale stopped observation must be rechecked");
        assert!(
            error.to_string().to_lowercase().contains("running"),
            "{error:#}"
        );
        assert_eq!(std::fs::read(recipe).unwrap(), before);
        #[cfg(target_os = "linux")]
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    #[test]
    fn stale_restart_preserves_ready_creation_progress() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::process::CommandExt as _;

        if let Some(root) = std::env::var_os("COOP_RESTART_FIXTURE") {
            check_stale_restart_preserves_creation_progress(std::path::Path::new(&root));
            return;
        }
        let root = crate::test_support::private_tempdir().unwrap();
        let controller = root.path().join("limactl");
        std::fs::write(
            &controller,
            "#!/bin/sh\nset -eu\nprintf '%s\\n' '{\"name\":\"coop-test\",\"status\":\"Running\"}'\n",
        )
        .unwrap();
        std::fs::set_permissions(controller, std::fs::Permissions::from_mode(0o700)).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg0("firecracker-restart-fixture")
            .args([
                "--exact",
                "commands::lifecycle::tests::stale_restart_preserves_ready_creation_progress",
                "--nocapture",
            ])
            .env_clear()
            .env("HOME", root.path())
            .env("LIMA_HOME", root.path().join("lima"))
            .env("PATH", root.path())
            .env("COOP_RESTART_FIXTURE", root.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stop_reports_unknown_process_state_and_preserves_pid_file() {
        let root = crate::test_support::private_tempdir().expect("tempdir");
        let inst = super::config::Instance {
            name: super::config::InstanceName::new("test").expect("name"),
            index: super::config::InstanceIndex::new(0).expect("index"),
            dir: root.path().join("instance"),
            image: super::config::ImageName::new("default").expect("image"),
            firecracker_control: super::config::FirecrackerControlMode::LegacyTcp,
        };
        std::fs::create_dir(&inst.dir).expect("instance dir");
        std::fs::write(inst.pid_file_path(), "invalid-pid").expect("pid file");
        let proxy_token = inst.dir.join("proxy-openai.token");
        std::fs::write(&proxy_token, "proxy sentinel").expect("proxy token");
        let disk = inst.rootfs_path();
        std::fs::write(&disk, "disk sentinel").expect("disk sentinel");
        let cfg = cfg_with_data_dir(root.path().to_path_buf());
        let backend = super::backend::FirecrackerBackend::new();

        let error = super::cmd_stop(&backend, &cfg, &inst)
            .expect_err("failed probe cannot report stopped")
            .to_string();
        assert!(error.contains("Invalid Firecracker PID file"), "{error}");
        assert_eq!(
            std::fs::read_to_string(inst.pid_file_path()).expect("retained pid"),
            "invalid-pid"
        );
        assert_eq!(
            std::fs::read_to_string(&proxy_token).expect("retained proxy token"),
            "proxy sentinel"
        );
        let error = backend
            .destroy_instance(&cfg, &inst)
            .expect_err("unknown liveness cannot authorize destroy")
            .to_string();
        assert!(error.contains("Invalid Firecracker PID file"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&disk).expect("retained disk"),
            "disk sentinel"
        );
        assert!(inst.dir.is_dir());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn confirmed_stop_removes_proxy_before_cleanup_error() {
        let root = crate::test_support::private_tempdir().expect("tempdir");
        let inst = super::config::Instance {
            name: super::config::InstanceName::new("test").expect("name"),
            index: super::config::InstanceIndex::new(0).expect("index"),
            dir: root.path().join("instance"),
            image: super::config::ImageName::new("default").expect("image"),
            firecracker_control: super::config::FirecrackerControlMode::LegacyTcp,
        };
        std::fs::create_dir(&inst.dir).expect("instance dir");
        let proxy_token = inst.dir.join("proxy-openai.token");
        std::fs::write(&proxy_token, "proxy sentinel").expect("proxy token");
        let backend = super::backend::FirecrackerBackend::new();
        let stopped = backend
            .as_stopped(inst)
            .expect("instance is confirmed stopped");

        let error = super::cleanup_confirmed_stop(&stopped, |_| {
            assert!(!proxy_token.exists(), "proxy token survived confirmed stop");
            Err(anyhow::anyhow!("cleanup failed"))
        })
        .expect_err("cleanup failure must propagate")
        .to_string();

        assert_eq!(error, "cleanup failed");
        assert!(!proxy_token.exists());
    }

    fn cfg_with_data_dir(dir: std::path::PathBuf) -> super::config::CoopConfig {
        super::config::CoopConfig {
            data_dir: super::config::ConfigPath::new(dir),
            ..super::config::CoopConfig::default()
        }
    }

    #[test]
    fn repo_names_colliding_after_normalization_get_unique_suffixes() {
        let tmp = crate::test_support::private_tempdir().unwrap();
        let cfg = cfg_with_data_dir(tmp.path().join("data"));
        let image = super::config::default_image_name();

        let (first, _first_provisioning) = super::allocate_up_instance(
            &cfg,
            None,
            &image,
            None,
            Some("https://example.com/org/a_b.git"),
        )
        .unwrap();
        let (second, _second_provisioning) = super::allocate_up_instance(
            &cfg,
            None,
            &image,
            None,
            Some("https://example.com/org/a-b.git"),
        )
        .unwrap();

        assert_eq!(first.name.as_str(), "a-b");
        assert_eq!(second.name.as_str(), "a-b-2");
        assert!(first.dir.is_dir());
        assert!(second.dir.is_dir());

        let explicit = super::config::InstanceName::new("a-b").unwrap();
        let error = super::allocate_up_instance(
            &cfg,
            Some(&explicit),
            &image,
            None,
            Some("https://example.com/org/a-b.git"),
        )
        .err()
        .expect("explicit duplicate name must fail allocation");
        assert!(error.to_string().contains("already exists"), "{error:#}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unnamed_running_selection_propagates_uncertain_pid_state() {
        let tmp = crate::test_support::private_tempdir().unwrap();
        let cfg = cfg_with_data_dir(tmp.path().join("data"));
        let name = super::config::InstanceName::new("uncertain").unwrap();
        let image = super::config::ImageName::new("default").unwrap();
        let inst = cfg.allocate_instance(Some(&name), &image, None).unwrap();
        std::fs::write(inst.pid_file_path(), "invalid-pid").unwrap();

        let error = super::resolve_running(&super::backend::PlatformBackend::new(), &cfg, None)
            .err()
            .expect("uncertain PID must stop automatic selection")
            .to_string();
        assert!(error.contains("Invalid Firecracker PID file"), "{error}");
    }

    #[cfg(target_os = "linux")]
    fn private_test_root() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt as _;

        tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap()
    }

    #[cfg(target_os = "linux")]
    fn write_legacy_firecracker_image(
        cfg: &super::config::CoopConfig,
        image: &super::config::ImageName,
    ) {
        crate::fs_util::private_dir(&cfg.image_dir(image)).unwrap();
        std::fs::write(cfg.template_path_for(image), b"legacy disk sentinel").unwrap();
        std::fs::write(
            cfg.template_config_path_for(image),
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
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reprovision_regrowth_rejects_unverified_image_before_disk_swap() {
        let root = private_test_root();
        let cfg = cfg_with_data_dir(root.path().join("data"));
        let image = super::config::ImageName::new("legacy").unwrap();
        write_legacy_firecracker_image(&cfg, &image);
        let metadata = super::setup::TemplateConfig::load_for(&cfg, &image).unwrap();
        let image_bytes = std::fs::metadata(cfg.template_path_for(&image))
            .unwrap()
            .len();

        let error =
            super::ensure_reprovision_growth_supported(&cfg, &image, &metadata, image_bytes + 1)
                .unwrap_err();
        assert!(format!("{error:#}").contains("not been verified to contain guest resize2fs"));
        super::ensure_reprovision_growth_supported(&cfg, &image, &metadata, image_bytes).unwrap();

        let mut verified = metadata;
        verified
            .capabilities
            .insert(super::setup::ImageCapability::FirecrackerOnlineExt4Growth);
        super::ensure_reprovision_growth_supported(&cfg, &image, &verified, image_bytes + 1)
            .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn running_up_cannot_resume_creation_while_growth_is_pending() {
        let root = private_test_root();
        let cfg = cfg_with_data_dir(root.path().join("data"));
        let image = super::config::ImageName::new("base").unwrap();
        let name = super::config::InstanceName::new("pending").unwrap();
        let inst = cfg.allocate_instance(Some(&name), &image, None).unwrap();

        super::ensure_running_disk_growth_complete(&inst).unwrap();
        crate::disk_growth::mark_pending(&inst, super::config::GIB_BYTES).unwrap();
        let error = super::ensure_running_disk_growth_complete(&inst).unwrap_err();
        assert!(format!("{error:#}").contains("Stop it with `coop stop pending`"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn vsock_creation_rejects_legacy_image_before_allocating_state() {
        let root = private_test_root();
        let mut cfg = cfg_with_data_dir(root.path().join("data"));
        cfg.vm.firecracker_control = super::config::FirecrackerControlMode::Vsock;
        let image = super::config::ImageName::new("legacy").unwrap();
        let name = super::config::InstanceName::new("must-not-exist").unwrap();
        write_legacy_firecracker_image(&cfg, &image);
        let config_path = root.path().join("config.toml");
        let opts = start_opts(Vec::new(), &config_path);

        let error = super::allocate_and_start(
            &super::backend::FirecrackerBackend::new(),
            &mut cfg,
            Some(&name),
            &image,
            None,
            &opts,
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("does not contain"), "{error}");
        assert!(!cfg.instances_dir().join(name.as_str()).exists());
    }

    #[cfg(target_os = "linux")]
    fn vsock_instance_with_disk(
        cfg: &mut super::config::CoopConfig,
        name: &super::config::InstanceName,
    ) -> super::config::Instance {
        let image = super::config::default_image_name();
        cfg.vm.firecracker_control = super::config::FirecrackerControlMode::Vsock;
        let inst = cfg.allocate_instance(Some(name), &image, None).unwrap();
        std::fs::write(inst.rootfs_path(), b"original instance disk").unwrap();
        inst
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn vsock_restore_rejects_legacy_image_before_disk_or_state_mutation() {
        let root = private_test_root();
        let mut cfg = cfg_with_data_dir(root.path().join("data"));
        let name = super::config::InstanceName::new("restore-proof").unwrap();
        let inst = vsock_instance_with_disk(&mut cfg, &name);
        let target = super::config::ImageName::new("legacy").unwrap();
        write_legacy_firecracker_image(&cfg, &target);
        let state_before = std::fs::read(inst.dir.join("instance.json")).unwrap();
        let disk_before = std::fs::read(inst.rootfs_path()).unwrap();
        let opts = super::RestoreOpts {
            name: Some(&name),
            mode: super::RestoreMode::DiskOnly { image: &target },
        };

        let error = super::cmd_restore(&super::backend::FirecrackerBackend::new(), &mut cfg, &opts)
            .unwrap_err()
            .to_string();

        assert!(error.contains("does not contain"), "{error}");
        assert_eq!(std::fs::read(inst.rootfs_path()).unwrap(), disk_before);
        assert_eq!(
            std::fs::read(inst.dir.join("instance.json")).unwrap(),
            state_before
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn vsock_reprovision_rejects_legacy_image_before_disk_or_state_mutation() {
        let root = private_test_root();
        let mut cfg = cfg_with_data_dir(root.path().join("data"));
        let name = super::config::InstanceName::new("reprovision-proof").unwrap();
        let inst = vsock_instance_with_disk(&mut cfg, &name);
        let target = super::config::ImageName::new("legacy").unwrap();
        write_legacy_firecracker_image(&cfg, &target);
        let state_before = std::fs::read(inst.dir.join("instance.json")).unwrap();
        let disk_before = std::fs::read(inst.rootfs_path()).unwrap();
        let config_path = root.path().join("config.toml");
        let opts = super::RestoreOpts {
            name: Some(&name),
            mode: super::RestoreMode::Reprovision(super::ReprovisionOpts {
                image: Some(&target),
                yes: true,
                no_agents: true,
                no_prompt: true,
                config_path: &config_path,
            }),
        };

        let error = super::cmd_restore(&super::backend::FirecrackerBackend::new(), &mut cfg, &opts)
            .unwrap_err()
            .to_string();

        assert!(error.contains("does not contain"), "{error}");
        assert_eq!(std::fs::read(inst.rootfs_path()).unwrap(), disk_before);
        assert_eq!(
            std::fs::read(inst.dir.join("instance.json")).unwrap(),
            state_before
        );
    }

    #[test]
    fn post_start_stops_before_session_preparation_when_interrupted() {
        const CHILD: &str = "COOP_POST_START_INTERRUPTED_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    concat!(
                        "commands::lifecycle::tests::",
                        "post_start_stops_before_session_preparation_when_interrupted",
                    ),
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "child failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }
        assert_interrupted_post_start();
    }

    fn assert_interrupted_post_start() {
        let tmp = crate::test_support::private_tempdir().unwrap();
        let inst = instance_named("test", tmp.path());
        std::fs::create_dir(inst.model_state_path()).unwrap();
        let mut cfg = cfg_with_data_dir(tmp.path().to_path_buf());
        cfg.post_start = Some("true".to_string());
        let target = super::backend::SshTarget::tcp(
            super::backend::Hostname::new("127.0.0.1").unwrap(),
            std::num::NonZeroU16::new(22).unwrap(),
            super::backend::SshUser::new("ubuntu").unwrap(),
            tmp.path().join("id_test"),
            cfg.ssh.host_tools.clone(),
        );
        let error =
            super::run_configured_post_start(&cfg, &inst, &target, cfg.post_start.as_deref())
                .unwrap_err();
        assert!(format!("{error:#}").contains("model.json"), "{error:#}");
        let _signals = super::signal::install_handlers();
        // SAFETY: the isolated child has installed a SIGTERM handler. Raising
        // on this thread runs the handler before returning to the assertion.
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        assert!(super::signal::shutdown_requested());
        let error =
            super::run_configured_post_start(&cfg, &inst, &target, cfg.post_start.as_deref())
                .unwrap_err();
        assert_eq!(error.to_string(), "Interrupted by signal — cleaning up");
        cfg.post_start = None;
        super::run_configured_post_start(&cfg, &inst, &target, cfg.post_start.as_deref()).unwrap();
    }

    fn run_git(repo: &std::path::Path, args: &[&str]) {
        // Clear inherited env and restore only what `git` needs. This
        // protects against parent contexts that export GIT_DIR /
        // GIT_WORK_TREE / GIT_INDEX_FILE (e.g. a pre-commit hook
        // running `cargo test`), which would otherwise hijack the
        // tempdir-scoped operations below.
        let path = std::env::var_os("PATH").unwrap_or_default();
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env_clear()
            .env("PATH", path)
            .env("HOME", repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .expect("git command runs");
        assert!(status.success(), "git {args:?} failed");
    }

    fn start_opts(
        mounts: Vec<super::config::Mount>,
        config_path: &std::path::Path,
    ) -> super::StartOpts<'_> {
        super::StartOpts {
            name: None,
            workspace_dir: None,
            git_repo: None,
            pat_entry: None,
            no_agents: false,
            no_prompt: true,
            disk: None,
            mounts,
            exclude_git: false,
            forward_ports: Vec::new(),
            config_path,
            post_start_override: None,
            persisted_guest_env: std::collections::BTreeMap::new(),
        }
    }

    fn up_opts_for_tests(dir: Option<&str>) -> super::UpOpts<'_> {
        super::UpOpts {
            dir,
            name: None,
            new_instance: false,
            transport: super::ProjectTransport::Copy,
            extra_mount: Vec::new(),
            git_repo: None,
            pat_entry: None,
            vcpus: None,
            mem: None,
            disk: None,
            image: None,
            profile_target: None,
            runtime: super::UpRuntimeOpts {
                no_agents: false,
                no_github: false,
                exclude_git: false,
                no_prompt: true,
                forward_ports: Vec::new(),
                post_start: None,
                guest_env: Vec::new(),
            },
        }
    }

    fn write_workspace_state(inst: &super::config::Instance, host_path: &std::path::Path) {
        let state = super::workspace::WorkspaceState {
            guest_path: super::workspace::default_workspace_path(),
            source: super::workspace::WorkspaceSource::Workspace {
                host_path: host_path.to_path_buf(),
            },
        };
        state.save(inst).expect("save workspace state");
    }

    #[test]
    fn prepend_binary_prefixes_command() {
        let cmd = super::prepend_binary("/usr/bin/claude", vec!["--model".into(), "opus".into()]);
        assert_eq!(cmd, vec!["/usr/bin/claude", "--model", "opus"]);
    }

    #[test]
    fn prepend_binary_with_no_args() {
        let cmd = super::prepend_binary("/usr/bin/codex", Vec::new());
        assert_eq!(cmd, vec!["/usr/bin/codex"]);
    }

    #[test]
    fn codex_launch_args_bypasses_sandbox_by_default() {
        let args = super::codex_launch_args(false, vec!["--model".into(), "gpt-5".into()]);
        assert_eq!(
            args,
            vec![
                "--dangerously-bypass-approvals-and-sandbox",
                "--model",
                "gpt-5"
            ]
        );
    }

    #[test]
    fn no_agents_warns_only_when_the_guest_keyring_was_never_set_up() {
        use super::config::CodexAuthMode;
        use super::no_agents_skips_codex_keyring as warns;

        assert!(
            warns(true, CodexAuthMode::ChatGpt, || false),
            "--no-agents on a guest that never got the keyring store must warn",
        );
        assert!(
            !warns(false, CodexAuthMode::ChatGpt, || false),
            "a normal start bootstraps the keyring store, so there is nothing to warn about",
        );
        assert!(
            !warns(true, CodexAuthMode::ApiKey, || false),
            "api_key auth does not use the guest keyring at all",
        );
        assert!(
            !warns(true, CodexAuthMode::ChatGpt, || true),
            "an earlier boot already wrote the key; it survives on the guest disk",
        );

        // The instance-state read is the expensive term, so it must not happen
        // for the VMs that are not in this mode at all.
        for (no_agents, auth) in [
            (false, CodexAuthMode::ChatGpt),
            (true, CodexAuthMode::ApiKey),
        ] {
            let read = std::cell::Cell::new(false);
            assert!(!warns(no_agents, auth, || {
                read.set(true);
                false
            }));
            assert!(
                !read.get(),
                "the cheap terms must short-circuit before the state read",
            );
        }
    }

    #[test]
    fn codex_launch_args_leaves_auth_subcommands_bare() {
        // `coop codex -- login --device-auth` is the ChatGPT account sign-in
        // path. Nothing is sandboxed there, so the bypass flag is dropped and
        // `--ask` is not required to get a working invocation.
        for subcommand in ["login", "logout"] {
            let args =
                super::codex_launch_args(false, vec![subcommand.into(), "--device-auth".into()]);
            assert_eq!(args, vec![subcommand, "--device-auth"]);
        }
    }

    #[test]
    fn codex_launch_args_still_bypasses_when_login_is_not_first() {
        // Only the leading token selects a subcommand — a `login` appearing
        // as a value must not disarm the bypass flag.
        let args = super::codex_launch_args(false, vec!["--model".into(), "login".into()]);
        assert_eq!(
            args,
            vec![
                "--dangerously-bypass-approvals-and-sandbox",
                "--model",
                "login"
            ]
        );
    }

    #[test]
    fn codex_launch_args_with_ask_keeps_sandbox() {
        let args = super::codex_launch_args(true, vec!["--model".into(), "gpt-5".into()]);
        assert_eq!(args, vec!["--model", "gpt-5"]);
    }

    #[test]
    fn codex_launch_args_bypass_flag_leads_empty_args() {
        let args = super::codex_launch_args(false, Vec::new());
        assert_eq!(args, vec!["--dangerously-bypass-approvals-and-sandbox"]);
    }

    #[test]
    fn grok_launch_args_always_approves_and_trusts_by_default() {
        let args = super::grok_launch_args(false, vec!["--model".into(), "grok-4.6".into()]);
        assert_eq!(
            args,
            vec![
                "--always-approve",
                "--trust",
                "--cwd",
                "/workspace",
                "--model",
                "grok-4.6"
            ]
        );
    }

    #[test]
    fn grok_launch_args_ask_overrides_guest_permission_mode() {
        let args = super::grok_launch_args(true, vec!["--model".into(), "grok-4.6".into()]);
        assert_eq!(
            args,
            vec![
                "--permission-mode",
                "default",
                "--trust",
                "--cwd",
                "/workspace",
                "--model",
                "grok-4.6"
            ]
        );
    }

    #[test]
    fn grok_launch_args_login_and_logout_keep_trust() {
        for subcommand in ["login", "logout"] {
            let args =
                super::grok_launch_args(false, vec![subcommand.into(), "--device-auth".into()]);
            assert_eq!(args, vec!["--trust", subcommand, "--device-auth"]);
        }
    }

    #[test]
    fn grok_launch_args_respects_user_cwd() {
        let args = super::grok_launch_args(false, vec!["--cwd".into(), "/tmp".into()]);
        assert_eq!(args, vec!["--always-approve", "--trust", "--cwd", "/tmp"]);
    }

    #[test]
    fn profile_image_target_sorts_and_deduplicates_profiles() {
        let profiles = vec![
            "python".to_string(),
            "node".to_string(),
            "python".to_string(),
        ];
        let target = super::ProfileImageTarget::new(&profiles).expect("image target");
        assert_eq!(target.image.as_str(), "node-python");
        assert_eq!(target.profiles, vec!["node", "python"]);
    }

    /// `prepare_session_from_target` must overlay the on-disk
    /// `GuestEnvState` for the running instance on top of values
    /// resolved from `cfg.guest_env` and forwarded host env vars.
    /// This is the regression test for issue #131: `coop start --env`
    /// values must survive across a fresh config reload by later
    /// `coop shell`/`exec` invocations.
    #[test]
    fn prepare_session_overlays_persisted_guest_env() {
        use std::num::NonZeroU16;

        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let inst = super::config::Instance {
            name: super::config::InstanceName::new("test").expect("valid name"),
            index: super::config::InstanceIndex::new(0).expect("0 is in range"),
            dir: tmp.path().to_path_buf(),
            image: super::config::ImageName::new(super::config::DEFAULT_IMAGE)
                .expect("DEFAULT_IMAGE is valid"),
            firecracker_control: super::config::FirecrackerControlMode::LegacyTcp,
        };
        inst.save().unwrap();
        let mut state = super::guest_env_state::GuestEnvState::default();
        state.entries.insert(
            super::guest_env_state::EnvVarName::new("FROM_CLI").expect("valid env var"),
            "saved-value".to_string(),
        );
        state.entries.insert(
            super::guest_env_state::EnvVarName::new("PATH").expect("valid env var"),
            "./project-bin".to_string(),
        );
        state.save(&inst).expect("save snapshot");

        let mut cfg = super::config::CoopConfig::default();
        // Sanity: an entry in cfg without a CLI override should still
        // appear (so the overlay is additive, not replacing).
        cfg.guest_env.insert(
            super::guest_env_state::EnvVarName::new("FROM_CFG").expect("valid env var"),
            "cfg-value".to_string(),
        );

        let target = super::backend::SshTarget::tcp(
            super::backend::Hostname::new("127.0.0.1").expect("valid host"),
            NonZeroU16::new(22).expect("non-zero"),
            super::backend::SshUser::new("ubuntu").expect("valid user"),
            tmp.path().join("id_test"),
            cfg.ssh.host_tools.clone(),
        );

        let session = super::prepare_session_from_target(&cfg, &inst, target).expect("session");

        let ssh = session
            .command(&[], "/usr/bin/printenv PATH")
            .expect("SSH command");
        assert!(!ssh.get_envs().any(|(name, _)| name == "PATH"));
        assert!(
            ssh.get_envs()
                .any(|(_, value)| value == Some(std::ffi::OsStr::new("./project-bin")))
        );
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(ssh.get_args().last().unwrap())
            .env_clear()
            .envs(ssh.get_envs().map(|(name, value)| (name, value.unwrap())))
            .output()
            .unwrap();
        assert!(output.status.success());
        let restored_path = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            restored_path.trim().split(':').next_back(),
            Some("./project-bin")
        );
        let envs = session.env.guest_values();
        assert_eq!(
            envs.get("FROM_CLI").map(String::as_str),
            Some("saved-value"),
            "persisted CLI --env entry must reach SshSession",
        );
        assert_eq!(
            envs.get("FROM_CFG").map(String::as_str),
            Some("cfg-value"),
            "config.toml [guest_env] entries must still flow through",
        );
    }

    /// In proxy mode a raw `ANTHROPIC_API_KEY` persisted via `coop start
    /// --env` must be dropped from the overlay, not re-injected into the guest
    /// (issue #411). The VM defaults to remote model mode, so a configured
    /// `[proxy.anthropic]` upstream makes proxy mode active.
    #[test]
    fn prepare_session_suppresses_persisted_proxy_key() {
        use std::num::NonZeroU16;

        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let inst = super::config::Instance {
            name: super::config::InstanceName::new("test").expect("valid name"),
            index: super::config::InstanceIndex::new(0).expect("0 is in range"),
            dir: tmp.path().to_path_buf(),
            image: super::config::ImageName::new(super::config::DEFAULT_IMAGE)
                .expect("DEFAULT_IMAGE is valid"),
            firecracker_control: super::config::FirecrackerControlMode::LegacyTcp,
        };
        inst.save().unwrap();
        let mut state = super::guest_env_state::GuestEnvState::default();
        state.entries.insert(
            super::guest_env_state::EnvVarName::new("ANTHROPIC_API_KEY").expect("valid env var"),
            "sk-ant-realkey".to_string(),
        );
        state.entries.insert(
            super::guest_env_state::EnvVarName::new("FROM_CLI").expect("valid env var"),
            "saved-value".to_string(),
        );
        state.save(&inst).expect("save snapshot");

        let mut cfg = super::config::CoopConfig::default();
        cfg.proxy.anthropic = Some(super::config::ProxyUpstream {
            credential: super::config::Secret::new("cmd:true".to_string()),
            auth: super::config::ProxyAuthScheme::ApiKey,
        });

        let target = super::backend::SshTarget::tcp(
            super::backend::Hostname::new("127.0.0.1").expect("valid host"),
            NonZeroU16::new(22).expect("non-zero"),
            super::backend::SshUser::new("ubuntu").expect("valid user"),
            tmp.path().join("id_test"),
            cfg.ssh.host_tools.clone(),
        );

        let session = super::prepare_session_from_target(&cfg, &inst, target).expect("session");

        let envs = session.env.guest_values();
        assert!(
            !envs.contains_key("ANTHROPIC_API_KEY"),
            "proxy mode re-injected the raw key from the persisted --env overlay",
        );
        assert_eq!(
            envs.get("FROM_CLI").map(String::as_str),
            Some("saved-value"),
            "non-suppressed --env entries must still flow through",
        );
    }

    #[test]
    fn prepare_session_suppresses_persisted_openai_key_for_chatgpt_auth() {
        use std::num::NonZeroU16;

        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let inst = super::config::Instance {
            name: super::config::InstanceName::new("test").expect("valid name"),
            index: super::config::InstanceIndex::new(0).expect("0 is in range"),
            dir: tmp.path().to_path_buf(),
            image: super::config::ImageName::new(super::config::DEFAULT_IMAGE)
                .expect("DEFAULT_IMAGE is valid"),
            firecracker_control: super::config::FirecrackerControlMode::LegacyTcp,
        };
        inst.save().unwrap();
        let mut state = super::guest_env_state::GuestEnvState::default();
        state.entries.insert(
            super::guest_env_state::EnvVarName::new("OPENAI_API_KEY").expect("valid env var"),
            "sk-openai-realkey".to_string(),
        );
        state.entries.insert(
            super::guest_env_state::EnvVarName::new("FROM_CLI").expect("valid env var"),
            "saved-value".to_string(),
        );
        state.save(&inst).expect("save snapshot");

        let mut cfg = super::config::CoopConfig::default();
        cfg.codex.auth = super::config::CodexAuthMode::ChatGpt;

        let target = super::backend::SshTarget::tcp(
            super::backend::Hostname::new("127.0.0.1").expect("valid host"),
            NonZeroU16::new(22).expect("non-zero"),
            super::backend::SshUser::new("ubuntu").expect("valid user"),
            tmp.path().join("id_test"),
            cfg.ssh.host_tools.clone(),
        );

        let session = super::prepare_session_from_target(&cfg, &inst, target).expect("session");

        let envs = session.env.guest_values();
        assert!(
            !envs.contains_key("OPENAI_API_KEY"),
            "ChatGPT account auth re-injected the raw key from the persisted --env overlay",
        );
        assert_eq!(
            envs.get("FROM_CLI").map(String::as_str),
            Some("saved-value"),
            "non-suppressed --env entries must still flow through",
        );
    }

    #[test]
    fn chatgpt_auth_keeps_existing_codex_token_source_distinction() {
        use std::num::NonZeroU16;

        let tmp = crate::test_support::private_tempdir().unwrap();
        let inst = super::config::Instance {
            name: super::config::InstanceName::new("test").unwrap(),
            index: super::config::InstanceIndex::new(0).unwrap(),
            dir: tmp.path().to_path_buf(),
            image: super::config::ImageName::new(super::config::DEFAULT_IMAGE).unwrap(),
            firecracker_control: super::config::FirecrackerControlMode::LegacyTcp,
        };
        inst.save().unwrap();
        let token_name = super::guest_env_state::EnvVarName::new("CODEX_ACCESS_TOKEN").unwrap();
        let mut cfg = super::config::CoopConfig::default();
        cfg.codex.auth = super::config::CodexAuthMode::ChatGpt;
        cfg.guest_env
            .insert(token_name.clone(), "configured-token".into());
        let mut state = super::guest_env_state::GuestEnvState::default();
        state.entries.insert(token_name, "persisted-token".into());
        state.save(&inst).unwrap();

        let target = super::backend::SshTarget::tcp(
            super::backend::Hostname::new("127.0.0.1").unwrap(),
            NonZeroU16::new(22).unwrap(),
            super::backend::SshUser::new("ubuntu").unwrap(),
            tmp.path().join("id_test"),
            cfg.ssh.host_tools.clone(),
        );
        let with_snapshot =
            super::prepare_session_from_target(&cfg, &inst, target.clone()).unwrap();
        assert_eq!(
            with_snapshot
                .env
                .guest_values()
                .get("CODEX_ACCESS_TOKEN")
                .map(String::as_str),
            Some("persisted-token"),
        );

        std::fs::remove_file(inst.guest_env_state_path()).unwrap();
        let without_snapshot = super::prepare_session_from_target(&cfg, &inst, target).unwrap();
        assert!(!without_snapshot.env.contains("CODEX_ACCESS_TOKEN"));
    }

    #[test]
    fn prepare_session_survives_chatgpt_auth_with_openai_proxy() {
        use std::num::NonZeroU16;

        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let inst = super::config::Instance {
            name: super::config::InstanceName::new("test").expect("valid name"),
            index: super::config::InstanceIndex::new(0).expect("0 is in range"),
            dir: tmp.path().to_path_buf(),
            image: super::config::ImageName::new(super::config::DEFAULT_IMAGE)
                .expect("DEFAULT_IMAGE is valid"),
            firecracker_control: super::config::FirecrackerControlMode::LegacyTcp,
        };
        inst.save().unwrap();

        let mut cfg = super::config::CoopConfig::default();
        cfg.codex.auth = super::config::CodexAuthMode::ChatGpt;
        cfg.proxy.openai = Some(super::config::ProxyUpstream {
            credential: super::config::Secret::new("cmd:true".to_string()),
            auth: super::config::ProxyAuthScheme::Bearer,
        });

        let target = super::backend::SshTarget::tcp(
            super::backend::Hostname::new("127.0.0.1").expect("valid host"),
            NonZeroU16::new(22).expect("non-zero"),
            super::backend::SshUser::new("ubuntu").expect("valid user"),
            tmp.path().join("id_test"),
            cfg.ssh.host_tools.clone(),
        );

        // The conflict makes Codex unusable, not the VM: a shell/exec/claude
        // session on the same instance must still come up. `coop codex` and
        // the agent bootstrap are what fail hard, via
        // `backend::ensure_codex_remote_auth_consistent`.
        let session = super::prepare_session_from_target(&cfg, &inst, target)
            .expect("session must still be usable for non-Codex commands");

        assert!(
            !session.env.guest_values().contains_key("OPENAI_API_KEY"),
            "proxy mode must keep the raw key on the host",
        );
    }

    #[test]
    fn prepare_session_suppresses_persisted_codex_token_for_effective_proxy() {
        use std::num::NonZeroU16;

        for per_vm in [false, true] {
            for auth in [
                super::config::ProxyAuthScheme::Bearer,
                super::config::ProxyAuthScheme::CodexAccessToken,
            ] {
                let tmp = crate::test_support::private_tempdir().unwrap();
                let inst = super::config::Instance {
                    name: super::config::InstanceName::new("test").unwrap(),
                    index: super::config::InstanceIndex::new(0).unwrap(),
                    dir: tmp.path().to_path_buf(),
                    image: super::config::ImageName::new(super::config::DEFAULT_IMAGE).unwrap(),
                    firecracker_control: super::config::FirecrackerControlMode::LegacyTcp,
                };
                inst.save().unwrap();
                let mut state = super::guest_env_state::GuestEnvState::default();
                for (name, value) in [
                    ("CODEX_ACCESS_TOKEN", "at-private"),
                    ("FROM_CLI", "saved-value"),
                ] {
                    state.entries.insert(
                        super::guest_env_state::EnvVarName::new(name).unwrap(),
                        value.to_string(),
                    );
                }
                state.save(&inst).unwrap();
                let mut cfg = super::config::CoopConfig::default();
                let upstream = super::config::ProxyUpstream {
                    credential: super::config::Secret::new("cmd:false".to_string()),
                    auth,
                };
                if per_vm {
                    super::proxy_state::ProxyState {
                        openai: Some(upstream),
                        ..Default::default()
                    }
                    .save(&inst)
                    .unwrap();
                } else {
                    cfg.proxy.openai = Some(upstream);
                }
                let target = super::backend::SshTarget::tcp(
                    super::backend::Hostname::new("127.0.0.1").unwrap(),
                    NonZeroU16::new(22).unwrap(),
                    super::backend::SshUser::new("ubuntu").unwrap(),
                    tmp.path().join("id_test"),
                    cfg.ssh.host_tools.clone(),
                );
                let session =
                    super::prepare_session_from_target(&cfg, &inst, target.clone()).unwrap();
                assert!(!session.env.contains("CODEX_ACCESS_TOKEN"));
                assert_eq!(
                    session
                        .env
                        .guest_values()
                        .get("FROM_CLI")
                        .map(String::as_str),
                    Some("saved-value")
                );
                let model = super::model_state::ModelState {
                    mode: super::model_state::ModelMode::Local,
                    ..Default::default()
                };
                model.save(&inst).unwrap();
                let local = super::prepare_session_from_target(&cfg, &inst, target).unwrap();
                assert_eq!(
                    local
                        .env
                        .guest_values()
                        .get("CODEX_ACCESS_TOKEN")
                        .map(String::as_str),
                    Some("at-private")
                );
            }
        }
    }

    #[test]
    fn prepare_session_suppresses_persisted_credentials_in_isolated_mode() {
        use std::num::NonZeroU16;

        let tmp = crate::test_support::private_tempdir().unwrap();
        let inst = super::config::Instance {
            name: super::config::InstanceName::new("test").unwrap(),
            index: super::config::InstanceIndex::new(0).unwrap(),
            dir: tmp.path().to_path_buf(),
            image: super::config::ImageName::new(super::config::DEFAULT_IMAGE).unwrap(),
            firecracker_control: super::config::FirecrackerControlMode::VsockIsolated,
        };
        inst.save().unwrap();
        let mut state = super::guest_env_state::GuestEnvState::default();
        for (name, value) in [
            ("ANTHROPIC_API_KEY", "anthropic-private"),
            ("OPENAI_API_KEY", "openai-private"),
            ("CODEX_ACCESS_TOKEN", "codex-private"),
            ("ANTHROPIC_AUTH_TOKEN", "anthropic-auth-private"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "claude-oauth-private"),
            ("XAI_API_KEY", "xai-private"),
            ("GITHUB_TOKEN", "github-private"),
            ("GH_TOKEN", "gh-private"),
            ("COOP_LOCAL_API_KEY", "saved-local-private"),
            ("SAFE_VALUE", "visible"),
        ] {
            state.entries.insert(
                super::guest_env_state::EnvVarName::new(name).unwrap(),
                value.to_string(),
            );
        }
        state.save(&inst).unwrap();

        let mut cfg: super::config::CoopConfig = toml::from_str(
            r#"
            [grok]
            api_key = "cmd:exit 42"

            [github]
            mode = "pat"
            [github.pat."owner/repo"]
            token = "cmd:exit 42"
            "#,
        )
        .unwrap();
        crate::github_assignment::Assignment {
            repo: crate::github_repo::RepoSlug::new("owner/repo").unwrap(),
        }
        .save(&cfg, &inst)
        .unwrap();
        for (name, value) in [
            ("GITHUB_TOKEN", "configured-github-private"),
            ("GH_TOKEN", "configured-gh-private"),
            ("COOP_LOCAL_API_KEY", "configured-local-private"),
        ] {
            cfg.guest_env.insert(
                super::guest_env_state::EnvVarName::new(name).unwrap(),
                value.to_string(),
            );
        }
        cfg.codex.local_model = Some(
            super::config::LocalModel::new(
                url::Url::parse("http://127.0.0.1:11434").unwrap(),
                "test-model".to_string(),
                Some(super::config::Secret::new("model-secret".to_string())),
            )
            .unwrap(),
        );
        crate::model_state::ModelState {
            mode: crate::model_state::ModelMode::Local,
            ..Default::default()
        }
        .save(&inst)
        .unwrap();
        let target = super::backend::SshTarget::tcp(
            super::backend::Hostname::new("127.0.0.1").unwrap(),
            NonZeroU16::new(22).unwrap(),
            super::backend::SshUser::new("ubuntu").unwrap(),
            tmp.path().join("id_test"),
            cfg.ssh.host_tools.clone(),
        );
        let session = super::prepare_session_from_target(&cfg, &inst, target).unwrap();

        for name in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "CODEX_ACCESS_TOKEN",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "XAI_API_KEY",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "COOP_LOCAL_API_KEY",
        ] {
            assert!(!session.env.contains(name), "{name} must stay on the host");
        }
        assert_eq!(
            session
                .env
                .guest_values()
                .get("SAFE_VALUE")
                .map(String::as_str),
            Some("visible")
        );
    }

    #[test]
    fn prepare_session_suppresses_openai_key_for_chatgpt_auth_without_proxy() {
        use std::num::NonZeroU16;

        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let inst = super::config::Instance {
            name: super::config::InstanceName::new("test").expect("valid name"),
            index: super::config::InstanceIndex::new(0).expect("0 is in range"),
            dir: tmp.path().to_path_buf(),
            image: super::config::ImageName::new(super::config::DEFAULT_IMAGE)
                .expect("DEFAULT_IMAGE is valid"),
            firecracker_control: super::config::FirecrackerControlMode::LegacyTcp,
        };
        inst.save().unwrap();

        // No `[proxy.openai]`, so ChatGPT account auth is the *only* reason
        // the key can be absent — unlike
        // `prepare_session_survives_chatgpt_auth_with_openai_proxy`, where
        // proxy-mode suppression would satisfy the assertion on its own.
        let mut cfg = super::config::CoopConfig::default();
        cfg.codex.auth = super::config::CodexAuthMode::ChatGpt;
        cfg.codex.api_key = Some(super::config::Secret::new("sk-openai-realkey".to_string()));
        cfg.github = None;
        cfg.guest_env.insert(
            super::guest_env_state::EnvVarName::new("COOP_TEST_PASSTHROUGH").expect("valid name"),
            "kept".to_string(),
        );
        assert!(cfg.proxy.openai.is_none(), "fixture must have no proxy");

        let target = super::backend::SshTarget::tcp(
            super::backend::Hostname::new("127.0.0.1").expect("valid host"),
            NonZeroU16::new(22).expect("non-zero"),
            super::backend::SshUser::new("ubuntu").expect("valid user"),
            tmp.path().join("id_test"),
            cfg.ssh.host_tools.clone(),
        );

        let session = super::prepare_session_from_target(&cfg, &inst, target)
            .expect("ChatGPT account auth must not break session preparation");

        let envs = session.env.guest_values();
        assert!(
            !envs.contains_key("OPENAI_API_KEY"),
            "ChatGPT account auth must not forward an OpenAI API key",
        );
        // Positive control: proves the fixture can produce env at all, so the
        // assertion above is about suppression and not an inert pipeline.
        assert_eq!(
            envs.get("COOP_TEST_PASSTHROUGH").map(String::as_str),
            Some("kept"),
            "non-suppressed entries must still flow through",
        );
    }

    /// A `WorkspaceState` for `source` at `guest_path`.
    fn ws_state_at(
        source: super::workspace::WorkspaceSource,
        guest_path: &str,
    ) -> super::workspace::WorkspaceState {
        super::workspace::WorkspaceState {
            guest_path: crate::paths::GuestPath::absolute(guest_path)
                .expect("test guest path is absolute"),
            source,
        }
    }

    /// A `WorkspaceState` for `source`, rooted at the default `/workspace`.
    fn ws_state(source: super::workspace::WorkspaceSource) -> super::workspace::WorkspaceState {
        ws_state_at(source, "/workspace")
    }

    #[test]
    fn reprovision_workspace_inputs_maps_workspace_source_to_a_sync_dir() {
        let state = ws_state(super::workspace::WorkspaceSource::Workspace {
            host_path: std::path::PathBuf::from("/home/dev/proj"),
        });
        let got = super::reprovision_workspace_inputs(Some(&state)).expect("no mount to validate");
        assert_eq!(got.workspace_dir.as_deref(), Some("/home/dev/proj"));
        assert!(got.git_repo.is_none());
        // Extra `--extra-mount` data dirs are not recorded in
        // WorkspaceState, so a reprovision cannot replay them; see the doc
        // comment on the function.
        assert!(got.mounts.is_empty());
    }

    #[test]
    fn reprovision_workspace_inputs_maps_git_repo_source_to_a_clone_url() {
        let state = ws_state(super::workspace::WorkspaceSource::GitRepo {
            url: super::github_repo::GitRepoUrl::new("https://github.com/trailofbits/coop.git"),
        });
        let got = super::reprovision_workspace_inputs(Some(&state)).expect("no mount to validate");
        assert!(got.workspace_dir.is_none());
        assert_eq!(
            got.git_repo.as_deref(),
            Some("https://github.com/trailofbits/coop.git")
        );
        assert!(got.mounts.is_empty());
    }

    #[test]
    fn reprovision_workspace_inputs_maps_mount_source_to_a_mount_at_its_guest_path() {
        // A non-default guest path, so the assertion below distinguishes a
        // real passthrough from a hardcoded `/workspace`. `coop up
        // --extra-mount /host/data:/data` is a supported shape, and remounting it
        // at `/workspace` on a reprovision would be a silent relocation.
        // A real directory: `Mount::from_parts` canonicalizes and rejects a
        // host path that is not one.
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let host = tmp.path().canonicalize().expect("canonical tempdir");
        let state = ws_state_at(
            super::workspace::WorkspaceSource::Mount {
                host_path: host.clone(),
            },
            "/data",
        );
        let got = super::reprovision_workspace_inputs(Some(&state)).expect("mount host dir exists");
        // A mount must not be re-synced as a workspace: on Lima the host
        // directory is already served live, and on Firecracker the mount
        // sync path is the one that records mount state.
        assert!(got.workspace_dir.is_none());
        assert!(got.git_repo.is_none());
        assert_eq!(got.mounts.len(), 1);
        assert_eq!(got.mounts[0].host_path, host);
        assert_eq!(got.mounts[0].guest_path.as_ref(), "/data");
    }

    #[test]
    fn reprovision_workspace_inputs_rejects_a_mount_host_path_that_is_not_a_directory() {
        // `reprovision_workspace_inputs` returns `Result` precisely to carry this
        // error: the path comes from `workspace.json`, and on Firecracker it
        // reaches `rsync`, which parses its own source argument. Routing it
        // through `Mount::from_parts` is what rejects it, and doing so before
        // the disk swap is what keeps the instance recoverable.
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let not_a_dir = tmp.path().join("regular-file");
        std::fs::write(&not_a_dir, b"x").expect("write file");

        let state = ws_state(super::workspace::WorkspaceSource::Mount {
            host_path: not_a_dir,
        });
        assert!(super::reprovision_workspace_inputs(Some(&state)).is_err());
    }

    #[test]
    fn reprovision_workspace_inputs_rejects_a_mount_host_path_that_does_not_exist() {
        let state = ws_state(super::workspace::WorkspaceSource::Mount {
            host_path: std::path::PathBuf::from("/nonexistent/coop/reprovision/mount"),
        });
        assert!(super::reprovision_workspace_inputs(Some(&state)).is_err());
    }

    #[test]
    fn check_reprovision_workspace_source_accepts_a_live_host_directory() {
        let name = super::config::InstanceName::new("myvm").expect("valid instance name");
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let state = ws_state(super::workspace::WorkspaceSource::Workspace {
            host_path: tmp.path().to_path_buf(),
        });
        assert!(
            super::check_reprovision_workspace_source(
                &name,
                super::config::FirecrackerNetworkMode::Open,
                Some(&state),
            )
            .is_ok()
        );
    }

    #[test]
    fn check_reprovision_workspace_source_accepts_sources_without_a_host_path() {
        let name = super::config::InstanceName::new("myvm").expect("valid instance name");
        // A git-repo instance is re-cloned rather than re-synced, so there is
        // no host directory to require.
        let state = ws_state(super::workspace::WorkspaceSource::GitRepo {
            url: super::github_repo::GitRepoUrl::new("https://github.com/trailofbits/coop.git"),
        });
        assert!(
            super::check_reprovision_workspace_source(
                &name,
                super::config::FirecrackerNetworkMode::Open,
                Some(&state),
            )
            .is_ok()
        );
        let isolated = super::check_reprovision_workspace_source(
            &name,
            super::config::FirecrackerNetworkMode::Isolated,
            Some(&state),
        )
        .expect_err("isolated reprovision must not replay an in-guest clone");
        assert!(isolated.to_string().contains("git-repo workspace"));
        // Nor does an instance with no recorded association at all.
        assert!(
            super::check_reprovision_workspace_source(
                &name,
                super::config::FirecrackerNetworkMode::Open,
                None,
            )
            .is_ok()
        );
    }

    #[test]
    fn check_reprovision_workspace_source_rejects_a_workspace_dir_that_moved() {
        let name = super::config::InstanceName::new("myvm").expect("valid instance name");
        let state = ws_state(super::workspace::WorkspaceSource::Workspace {
            host_path: std::path::PathBuf::from("/nonexistent/coop/reprovision/workspace"),
        });
        let err = super::check_reprovision_workspace_source(
            &name,
            super::config::FirecrackerNetworkMode::Open,
            Some(&state),
        )
        .expect_err("a missing host directory must be rejected before the wipe");
        assert!(err.to_string().contains("not a directory"), "{err}");
        // Both recoveries must be ones that actually work: put the directory
        // back at the recorded path, or destroy and re-create. Re-associating
        // a moved directory with a bare `coop up` does not — it matches on the
        // canonical path and would create a second instance.
        assert!(err.to_string().contains("Put it back"), "{err}");
        assert!(err.to_string().contains("coop destroy myvm"), "{err}");
    }

    /// A non-UTF-8 workspace path must be rejected *before* `restore_disk`.
    /// `FirstBootSource::Workspace` holds `&str`, so it would otherwise
    /// reach `provision_first_boot` as `display()`'s U+FFFD substitution,
    /// naming a directory that does not exist — and fail there identically on
    /// every re-run, so the "re-run to finish" advice would never finish.
    #[cfg(target_os = "linux")]
    #[test]
    fn check_reprovision_workspace_source_rejects_a_non_utf8_workspace_dir() {
        use std::os::unix::ffi::OsStrExt as _;

        let name = super::config::InstanceName::new("myvm").expect("valid instance name");
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        // 0xFF is not valid UTF-8 in any position.
        let host_path = tmp.path().join(std::ffi::OsStr::from_bytes(b"proj-\xff"));
        std::fs::create_dir(&host_path).expect("create non-UTF-8 dir");
        assert!(
            host_path.is_dir(),
            "the is-dir guard must not be what trips"
        );
        assert!(host_path.to_str().is_none(), "path must not be valid UTF-8");

        let state = ws_state(super::workspace::WorkspaceSource::Workspace { host_path });
        let err = super::check_reprovision_workspace_source(
            &name,
            super::config::FirecrackerNetworkMode::Open,
            Some(&state),
        )
        .expect_err("a non-UTF-8 host directory must be rejected before the wipe");
        assert!(err.to_string().contains("not valid UTF-8"), "{err}");
        // The only recovery that works. Moving the directory does not: nothing
        // re-points an existing instance's `workspace.json`, so the advice has
        // to name destroy + a fresh `up` rather than a relocation.
        assert!(
            err.to_string().contains("coop destroy myvm"),
            "the message must offer a recovery that works: {err}"
        );
    }

    #[test]
    fn reprovision_partial_message_names_the_instance_and_the_recovery_command() {
        let name = super::config::InstanceName::new("myvm").expect("valid instance name");
        let image = super::config::ImageName::new("rust").expect("valid image name");
        let disk = super::config::GiB::new(20).expect("20 is non-zero");
        let msg = super::reprovision_partial_message(&name, &image, disk.as_bytes(), disk);
        // Attached to every failure after the disk is gone, so it has to say
        // both that the instance survived and how to finish the job.
        assert!(msg.contains("myvm"), "{msg}");
        // The image has to be named explicitly: `set_image` is one of the
        // steps that can fail after the swap, and it is what records the new
        // image. A re-run that defaulted to `instance.json` would then target
        // the previous image and wipe the disk to the wrong template.
        assert!(
            msg.contains("coop restore myvm --image rust --reprovision"),
            "{msg}"
        );
        // Nothing persists an instance's disk size, so a re-run measures the
        // replacement image and skips the re-grow. The size this
        // process read before the swap is the only record of it, so the
        // message has to carry both the number and the command that reapplies
        // it — otherwise a prior `coop resize` is silently dropped.
        assert!(msg.contains("20 GiB"), "{msg}");
        assert!(msg.contains("coop resize myvm --size 20"), "{msg}");
        let nonaligned = super::reprovision_partial_message(
            &name,
            &image,
            super::config::GIB_BYTES + 4096,
            super::config::GiB::new(2).unwrap(),
        );
        assert!(nonaligned.contains("1073745920 bytes"), "{nonaligned}");
        assert!(
            nonaligned.contains("coop resize myvm --size 2"),
            "{nonaligned}"
        );
    }

    #[test]
    fn reprovision_error_keeps_recovery_advice_unless_marker_is_absent() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg = cfg_with_data_dir(tmp.path().to_path_buf());
        let inst = cfg
            .allocate_instance(None, &super::config::default_image_name(), None)
            .expect("instance");

        let err =
            super::reprovision_error_with_recovery(&inst, anyhow::anyhow!("boot failed"), || {
                "retry restore --reprovision".to_string()
            });
        let message = format!("{err:#}");
        assert!(message.contains("boot failed"), "{message}");
        assert!(!message.contains("retry restore"), "{message}");

        std::fs::write(inst.dir.join("restore-intent.json"), b"invalid json")
            .expect("corrupt marker");
        let err =
            super::reprovision_error_with_recovery(&inst, anyhow::anyhow!("boot failed"), || {
                "retry restore --reprovision".to_string()
            });
        let message = format!("{err:#}");
        assert!(message.contains("boot failed"), "{message}");
        assert!(message.contains("Failed to parse"), "{message}");
        assert!(message.contains("retry restore --reprovision"), "{message}");

        let template = serde_json::from_value(serde_json::json!({
            "version": super::setup::TEMPLATE_VERSION,
            "created": "2026-01-01T00:00:00Z",
            "install_script_hash": crate::sha256_hash::Sha256Hash::of("fixture"),
            "profiles": [],
            "extra_packages": [],
            "post_install_hash": null,
        }))
        .expect("template");
        crate::restore_intent::RestoreIntent {
            image: super::config::default_image_name(),
            template,
            phase: crate::restore_intent::RestorePhase::ProvisioningPending,
        }
        .save(&inst)
        .expect("pending marker");
        let err =
            super::reprovision_error_with_recovery(&inst, anyhow::anyhow!("boot failed"), || {
                "retry restore --reprovision".to_string()
            });
        let message = format!("{err:#}");
        assert!(message.contains("boot failed"), "{message}");
        assert!(message.contains("retry restore --reprovision"), "{message}");
        assert!(
            !message.contains("Failed to inspect restore intent"),
            "{message}"
        );
    }

    #[test]
    fn reprovision_workspace_inputs_yields_nothing_without_recorded_state() {
        let got = super::reprovision_workspace_inputs(None).expect("no state to validate");
        assert!(got.workspace_dir.is_none());
        assert!(got.git_repo.is_none());
        assert!(got.mounts.is_empty());
    }

    #[test]
    fn reprovision_confirmation_names_the_instance_image_and_workspace_source() {
        let name = super::config::InstanceName::new("myvm").expect("valid instance name");
        let image = super::config::ImageName::new("rust").expect("valid image name");

        let state = ws_state(super::workspace::WorkspaceSource::Workspace {
            host_path: std::path::PathBuf::from("/home/dev/proj"),
        });
        let msg = super::reprovision_confirmation(&name, &image, Some(&state));
        assert!(msg.contains("myvm"), "{msg}");
        assert!(msg.contains("rust"), "{msg}");
        assert!(msg.contains("re-synced from /home/dev/proj"), "{msg}");
        // The prompt must state the data loss, not just the restore.
        assert!(msg.contains("destroyed"), "{msg}");
        // Cross-arm negatives, as on the mount case: a copied workspace is
        // neither cloned nor served live from the host, and saying so would
        // misdescribe what the wipe costs.
        assert!(!msg.contains("re-cloned"), "{msg}");
        assert!(!msg.contains("re-mounted"), "{msg}");
    }

    #[test]
    fn reprovision_confirmation_describes_a_git_repo_workspace_as_a_re_clone() {
        let name = super::config::InstanceName::new("myvm").expect("valid instance name");
        let image = super::config::ImageName::new("default").expect("valid image name");
        let state = ws_state(super::workspace::WorkspaceSource::GitRepo {
            url: super::github_repo::GitRepoUrl::new("https://github.com/trailofbits/coop.git"),
        });
        let msg = super::reprovision_confirmation(&name, &image, Some(&state));
        assert!(
            msg.contains("re-cloned from https://github.com/trailofbits/coop.git"),
            "{msg}"
        );
        // A clone is not a host-directory sync and not a live mount.
        assert!(!msg.contains("re-synced from"), "{msg}");
        assert!(!msg.contains("re-mounted"), "{msg}");
    }

    #[test]
    fn reprovision_confirmation_says_a_mounted_host_dir_is_not_destroyed() {
        let name = super::config::InstanceName::new("myvm").expect("valid instance name");
        let image = super::config::ImageName::new("default").expect("valid image name");
        let state = ws_state(super::workspace::WorkspaceSource::Mount {
            host_path: std::path::PathBuf::from("/home/dev/proj"),
        });
        let msg = super::reprovision_confirmation(&name, &image, Some(&state));
        // A mount comes back from the host rather than being restored from
        // the wiped disk, so the prompt must name it as a mount and must not
        // describe it as a workspace sync or a clone.
        assert!(msg.contains("/home/dev/proj is re-mounted"), "{msg}");
        assert!(!msg.contains("re-synced from"), "{msg}");
        assert!(!msg.contains("re-cloned"), "{msg}");
    }

    #[test]
    fn reprovision_confirmation_warns_when_no_workspace_is_recorded() {
        let name = super::config::InstanceName::new("myvm").expect("valid instance name");
        let image = super::config::ImageName::new("default").expect("valid image name");
        let msg = super::reprovision_confirmation(&name, &image, None);
        // Nothing will repopulate the guest, so say so rather than implying
        // the workspace comes back.
        assert!(msg.contains("no recorded workspace"), "{msg}");
        assert!(msg.contains("destroyed"), "{msg}");
    }

    #[test]
    fn resolve_start_repo_uses_first_mount_origin() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q"]);
        run_git(
            tmp.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/trailofbits/coop.git",
            ],
        );
        let mount = super::config::Mount {
            host_path: tmp.path().to_path_buf(),
            guest_path: super::workspace::default_workspace_path(),
        };
        let cfg_path = tmp.path().join("config.toml");
        let opts = start_opts(vec![mount], &cfg_path);
        let slug = super::resolve_start_repo(&opts).expect("ok");
        assert_eq!(
            slug.as_ref().map(super::github_repo::RepoSlug::as_str),
            Some("trailofbits/coop")
        );
    }

    #[test]
    fn resolve_start_repo_returns_none_for_non_github_mount() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q"]);
        run_git(
            tmp.path(),
            &["remote", "add", "origin", "https://gitlab.com/x/y.git"],
        );
        let mount = super::config::Mount {
            host_path: tmp.path().to_path_buf(),
            guest_path: super::workspace::default_workspace_path(),
        };
        let cfg_path = tmp.path().join("config.toml");
        let opts = start_opts(vec![mount], &cfg_path);
        let slug = super::resolve_start_repo(&opts).expect("ok");
        assert!(slug.is_none(), "got {slug:?}");
    }

    #[test]
    fn resolve_start_repo_returns_none_for_no_mounts() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg_path = tmp.path().join("config.toml");
        let opts = start_opts(Vec::new(), &cfg_path);
        let slug = super::resolve_start_repo(&opts).expect("ok");
        assert!(slug.is_none());
    }

    #[test]
    fn restart_ignored_flags_allows_workspace_affinity_key() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg_path = tmp.path().join("config.toml");
        let mut opts = start_opts(Vec::new(), &cfg_path);
        opts.workspace_dir = Some("/some/workspace");
        assert!(!super::restart_has_ignored_creation_flags(&opts));
    }

    #[test]
    fn restart_ignored_flags_rejects_workspace_with_explicit_name() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg_path = tmp.path().join("config.toml");
        let name = super::config::InstanceName::new("explicit").expect("valid name");
        let mut opts = start_opts(Vec::new(), &cfg_path);
        opts.name = Some(&name);
        opts.workspace_dir = Some("/some/workspace");
        assert!(super::restart_has_ignored_creation_flags(&opts));
    }

    #[test]
    fn no_stopped_instance_message_points_creation_to_up() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg_path = tmp.path().join("config.toml");
        let opts = start_opts(Vec::new(), &cfg_path);
        let msg = super::no_stopped_instance_message(&opts, None);
        assert!(msg.contains("coop up [DIR]"));
    }

    #[test]
    fn find_git_repo_instance_returns_none_when_unmatched() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg = cfg_with_data_dir(tmp.path().to_path_buf());
        let found = super::find_git_repo_instance(&cfg, "https://example.com/org/absent.git")
            .expect("lookup");
        assert!(found.is_none());
    }

    #[test]
    fn find_git_repo_instance_errors_on_multiple_matches() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg = cfg_with_data_dir(tmp.path().to_path_buf());
        let img = super::config::default_image_name();
        let repo_url = "https://github.com/trailofbits/coop.git";
        for _ in 0..2 {
            let inst = cfg.allocate_instance(None, &img, None).expect("inst");
            let state = super::workspace::WorkspaceState {
                guest_path: super::workspace::default_workspace_path(),
                source: super::workspace::WorkspaceSource::GitRepo {
                    url: super::github_repo::GitRepoUrl::new(repo_url),
                },
            };
            state.save(&inst).expect("save workspace state");
        }
        let err = super::find_git_repo_instance(&cfg, repo_url).expect_err("expected ambiguity");
        assert!(format!("{err}").contains("Multiple instances"));
    }

    #[test]
    fn ensure_up_git_repo_name_matches_rejects_mismatch() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg = cfg_with_data_dir(tmp.path().to_path_buf());
        let img = super::config::default_image_name();
        let inst = cfg.allocate_instance(None, &img, None).expect("inst");
        let repo_url = "https://github.com/trailofbits/coop.git";

        let mut opts = up_opts_for_tests(None);
        let requested = super::config::InstanceName::new("other-name").expect("name");
        opts.name = Some(&requested);

        let err = super::ensure_up_git_repo_name_matches(&inst, repo_url, &opts)
            .expect_err("expected name mismatch");
        assert!(format!("{err}").contains("already associated"));
    }

    #[test]
    fn up_copy_rejects_extra_mount_at_workspace() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let data = tmp.path().join("data");
        std::fs::create_dir(&data).expect("data");
        let mounts = vec![super::config::Mount::parse(data.to_str().unwrap()).expect("mount")];

        let err = crate::workspace::ValidatedMounts::copied_project(mounts)
            .expect_err("expected /workspace collision");
        assert!(format!("{err}").contains("/workspace"));
    }

    #[test]
    fn effective_image_prefers_profile_then_explicit_then_default() {
        let mut opts = up_opts_for_tests(None);
        assert_eq!(opts.effective_image(), super::config::default_image_name());

        let explicit = super::config::ImageName::new("custom").expect("image");
        opts.image = Some(explicit.clone());
        assert_eq!(opts.effective_image(), explicit);

        let target = super::ProfileImageTarget::new(&["node".to_string(), "python".to_string()])
            .expect("profile target");
        let profile_image = target.image.clone();
        opts.profile_target = Some(target);
        assert_eq!(opts.effective_image(), profile_image);
    }

    #[test]
    fn up_existing_rejects_creation_only_inputs() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg = cfg_with_data_dir(tmp.path().to_path_buf());
        let img = super::config::default_image_name();
        let project = tmp.path().join("project");
        std::fs::create_dir(&project).expect("project");
        let inst = cfg
            .allocate_instance(None, &img, Some(&project))
            .expect("inst");
        let mut opts = up_opts_for_tests(project.to_str());
        opts.disk = super::config::GiB::new(20);

        let err = super::ensure_up_existing_inputs_are_compatible(
            &inst,
            super::ProjectTransport::Copy,
            &opts,
        )
        .expect_err("expected incompatible");
        assert!(format!("{err}").contains("--disk"));
    }

    #[test]
    fn up_existing_rejects_mismatched_profile_target() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg = cfg_with_data_dir(tmp.path().to_path_buf());
        let img = super::config::default_image_name();
        let project = tmp.path().join("project");
        std::fs::create_dir(&project).expect("project");
        let inst = cfg
            .allocate_instance(None, &img, Some(&project))
            .expect("inst");
        let mut opts = up_opts_for_tests(project.to_str());
        opts.profile_target = Some(
            super::ProfileImageTarget::new(&["python".to_string(), "node".to_string()])
                .expect("profile target"),
        );

        let err = super::ensure_up_existing_inputs_are_compatible(
            &inst,
            super::ProjectTransport::Copy,
            &opts,
        )
        .expect_err("expected profile mismatch rejection");
        let msg = format!("{err:#}");
        assert!(msg.contains("coop up --profile node,python"));
        assert!(msg.contains("profiles only apply when creating a new instance"));
    }

    #[test]
    fn up_existing_rejects_mismatched_explicit_name() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg = cfg_with_data_dir(tmp.path().to_path_buf());
        let img = super::config::default_image_name();
        let project = tmp.path().join("project");
        std::fs::create_dir(&project).expect("project");
        let inst = cfg
            .allocate_instance(None, &img, Some(&project))
            .expect("inst");
        let other = super::config::InstanceName::new("other").expect("valid name");
        let mut opts = up_opts_for_tests(project.to_str());
        opts.name = Some(&other);

        let err = super::ensure_up_project_name_matches(&inst, &project, &opts)
            .expect_err("expected mismatched explicit name");
        assert!(format!("{err}").contains("already associated"));
    }

    #[test]
    fn up_existing_git_repo_rejects_creation_only_inputs() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg = cfg_with_data_dir(tmp.path().to_path_buf());
        let img = super::config::default_image_name();
        let repo_url = "https://github.com/trailofbits/coop.git";
        let inst = cfg.allocate_instance(None, &img, None).expect("inst");
        let state = super::workspace::WorkspaceState {
            guest_path: super::workspace::default_workspace_path(),
            source: super::workspace::WorkspaceSource::GitRepo {
                url: super::github_repo::GitRepoUrl::new(repo_url),
            },
        };
        state.save(&inst).expect("save workspace state");

        let mut opts = up_opts_for_tests(None);
        opts.git_repo = Some(repo_url);
        opts.disk = super::config::GiB::new(20);

        let found = super::find_git_repo_instance(&cfg, repo_url)
            .expect("lookup")
            .expect("match");
        assert_eq!(found.name.as_str(), inst.name.as_str());

        let err = super::ensure_up_existing_inputs_are_compatible_for_git_repo(&inst, &opts)
            .expect_err("expected incompatible");
        assert!(format!("{err}").contains("--disk"));
    }

    #[test]
    fn up_running_rejects_restart_only_inputs() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg = cfg_with_data_dir(tmp.path().to_path_buf());
        let img = super::config::default_image_name();
        let project = tmp.path().join("project");
        std::fs::create_dir(&project).expect("project");
        let inst = cfg
            .allocate_instance(None, &img, Some(&project))
            .expect("inst");
        let mut opts = up_opts_for_tests(project.to_str());
        opts.runtime.no_github = true;

        let err = super::reject_running_up_restart_inputs(&inst, &opts)
            .expect_err("expected restart-only rejection");
        assert!(format!("{err}").contains("--no-github"));
    }

    #[test]
    fn find_workspace_instance_returns_none_when_no_match() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg = cfg_with_data_dir(tmp.path().to_path_buf());
        let ws = tmp.path().join("project");
        std::fs::create_dir(&ws).expect("create_dir");
        let result = super::find_workspace_instance(&cfg, &ws).expect("ok");
        assert!(result.is_none());
    }

    #[test]
    fn find_workspace_instance_finds_single_match() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg = cfg_with_data_dir(tmp.path().to_path_buf());
        let img = super::config::default_image_name();
        let ws = tmp.path().join("project");
        std::fs::create_dir(&ws).expect("create_dir");
        let canonical = ws.canonicalize().expect("canonicalize");
        let inst = cfg
            .allocate_instance(None, &img, Some(&canonical))
            .expect("allocate");
        write_workspace_state(&inst, &canonical);

        let found = super::find_workspace_instance(&cfg, &ws)
            .expect("ok")
            .expect("expected one match");
        assert_eq!(found.name.as_str(), inst.name.as_str());
    }

    #[test]
    fn find_workspace_instance_bails_on_multiple_matches() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg = cfg_with_data_dir(tmp.path().to_path_buf());
        let img = super::config::default_image_name();
        let ws = tmp.path().join("project");
        std::fs::create_dir(&ws).expect("create_dir");
        let canonical = ws.canonicalize().expect("canonicalize");

        let inst_a = cfg
            .allocate_instance(
                Some(&super::config::InstanceName::new("alpha").unwrap()),
                &img,
                Some(&canonical),
            )
            .expect("allocate alpha");
        let inst_b = cfg
            .allocate_instance(
                Some(&super::config::InstanceName::new("beta").unwrap()),
                &img,
                Some(&canonical),
            )
            .expect("allocate beta");
        write_workspace_state(&inst_a, &canonical);
        write_workspace_state(&inst_b, &canonical);

        let err = super::find_workspace_instance(&cfg, &ws).expect_err("expected bail");
        let msg = format!("{err}");
        assert!(msg.contains("alpha"), "{msg}");
        assert!(msg.contains("beta"), "{msg}");
    }

    #[test]
    fn find_workspace_instance_ignores_unrelated_workspaces() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg = cfg_with_data_dir(tmp.path().to_path_buf());
        let img = super::config::default_image_name();
        let ws_a = tmp.path().join("a");
        let ws_b = tmp.path().join("b");
        std::fs::create_dir(&ws_a).expect("create_dir a");
        std::fs::create_dir(&ws_b).expect("create_dir b");
        let a = ws_a.canonicalize().expect("canon a");

        let inst_a = cfg
            .allocate_instance(None, &img, Some(&a))
            .expect("allocate");
        write_workspace_state(&inst_a, &a);

        let found = super::find_workspace_instance(&cfg, &ws_b).expect("ok");
        assert!(found.is_none());
    }

    #[test]
    fn nonaligned_disk_rounds_up_for_relative_resize_and_reprovision() {
        let base = super::config::GIB_BYTES + 4096;
        let target = super::config::DiskSize::Relative(super::config::GiB::new(1).unwrap())
            .resolve_from_bytes(base)
            .unwrap();
        assert_eq!(target.as_u32(), 3);
        let absolute = super::config::DiskSize::Absolute(super::config::GiB::new(1).unwrap())
            .resolve_from_bytes(base)
            .unwrap();
        assert_eq!(absolute.as_u32(), 1);
        let preserved = super::config::GiB::from_bytes_ceil(base).unwrap();
        assert_eq!(
            super::reprovision_regrow_target(base, super::config::GIB_BYTES, preserved)
                .unwrap()
                .as_u32(),
            2
        );
        assert!(
            super::reprovision_regrow_target(base, 2 * super::config::GIB_BYTES, preserved)
                .is_none()
        );
        assert!(super::reprovision_regrow_target(base, base, preserved).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn firecracker_rejects_absolute_target_below_nonaligned_image() {
        let root = crate::test_support::private_tempdir().unwrap();
        let inst = instance_named("size-boundary", root.path());
        std::fs::create_dir_all(&inst.dir).unwrap();
        let rootfs = inst.rootfs_path();
        std::fs::File::create(&rootfs)
            .unwrap()
            .set_len(super::config::GIB_BYTES + 4096)
            .unwrap();
        let stopped = super::backend::FirecrackerBackend::new()
            .as_stopped(inst)
            .unwrap();
        let error =
            crate::setup::resize_rootfs(&stopped, super::config::GiB::new(1).unwrap()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Shrinking is not supported (current image: 1 GiB + 4096 bytes (1073745920 bytes); requested: 1 GiB (1073741824 bytes))"
        );
        assert_eq!(
            std::fs::metadata(rootfs).unwrap().len(),
            super::config::GIB_BYTES + 4096
        );
    }

    #[test]
    fn project_dir_to_str_returns_the_path_string() {
        let s = super::project_dir_to_str(std::path::Path::new("/home/alice/project"))
            .expect("utf8 path");
        assert_eq!(s, "/home/alice/project");
    }

    fn instance_named(name: &str, dir: &std::path::Path) -> super::config::Instance {
        super::config::Instance {
            name: super::config::InstanceName::new(name).expect("valid name"),
            index: super::config::InstanceIndex::new(0).expect("0 in range"),
            dir: dir.to_path_buf(),
            image: super::config::ImageName::new(super::config::DEFAULT_IMAGE)
                .expect("DEFAULT_IMAGE is valid"),
            firecracker_control: super::config::FirecrackerControlMode::LegacyTcp,
        }
    }

    #[test]
    fn creation_options_rejected_message_names_instance_and_recovery() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let inst = instance_named("demo", tmp.path());
        let msg = super::creation_options_rejected_message(&inst);
        assert!(msg.contains("demo"), "{msg}");
        assert!(msg.contains("coop destroy demo"), "{msg}");
        assert!(msg.contains("already exists"), "{msg}");
    }

    /// `ensure_up_existing_inputs_are_compatible` must accept an `--image`
    /// that matches the existing instance's image (the guard only rejects a
    /// *different* image). Pins the `!=` comparison at the image check.
    #[test]
    fn up_existing_accepts_matching_image() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg = cfg_with_data_dir(tmp.path().to_path_buf());
        let img = super::config::default_image_name();
        let project = tmp.path().join("project");
        std::fs::create_dir(&project).expect("project");
        let inst = cfg
            .allocate_instance(None, &img, Some(&project))
            .expect("inst");

        let mut opts = up_opts_for_tests(project.to_str());
        opts.image = Some(inst.image.clone());

        // No workspace state is written, so the transport check short-circuits
        // to Ok after the (passing) image/creation checks.
        super::ensure_up_existing_inputs_are_compatible(
            &inst,
            super::ProjectTransport::Copy,
            &opts,
        )
        .expect("matching image is compatible");
    }

    /// Each creation-only flag, set *alone*, must independently trigger the
    /// rejection. This pins every `||` in the creation-flag chain (a `&&` flip
    /// on any one term would let that flag slip through) plus the `!` on the
    /// `extra_mount` emptiness test.
    #[test]
    fn up_existing_rejects_each_creation_flag_alone() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg = cfg_with_data_dir(tmp.path().to_path_buf());
        let img = super::config::default_image_name();
        let project = tmp.path().join("project");
        std::fs::create_dir(&project).expect("project");
        let inst = cfg
            .allocate_instance(None, &img, Some(&project))
            .expect("inst");
        let mount_dir = tmp.path().join("mnt");
        std::fs::create_dir(&mount_dir).expect("mnt");

        let reject = |opts: &super::UpOpts<'_>| {
            super::ensure_up_existing_inputs_are_compatible(
                &inst,
                super::ProjectTransport::Copy,
                opts,
            )
        };

        let mut opts = up_opts_for_tests(project.to_str());
        opts.mem =
            Some(super::config::VmMemory::new(super::config::MiB::new(2048).unwrap()).unwrap());
        reject(&opts).expect_err("--mem must be rejected");

        let mut opts = up_opts_for_tests(project.to_str());
        opts.vcpus = Some(4);
        reject(&opts).expect_err("--vcpus must be rejected");

        let mut opts = up_opts_for_tests(project.to_str());
        opts.runtime.exclude_git = true;
        reject(&opts).expect_err("--exclude-git must be rejected");

        let mut opts = up_opts_for_tests(project.to_str());
        opts.extra_mount =
            vec![super::config::Mount::parse(mount_dir.to_str().unwrap()).expect("mount")];
        reject(&opts).expect_err("--extra-mount must be rejected");
    }

    /// When the stored transport matches the requested one, the check passes.
    /// Pins the `existing != transport` comparison (an `==` flip would reject
    /// a matching transport).
    #[test]
    fn up_existing_accepts_matching_transport() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg = cfg_with_data_dir(tmp.path().to_path_buf());
        let img = super::config::default_image_name();
        let project = tmp.path().join("project");
        std::fs::create_dir(&project).expect("project");
        let canonical = project.canonicalize().expect("canonicalize");
        let inst = cfg
            .allocate_instance(None, &img, Some(&canonical))
            .expect("inst");
        write_workspace_state(&inst, &canonical);

        let opts = up_opts_for_tests(project.to_str());
        super::ensure_up_existing_inputs_are_compatible(
            &inst,
            super::ProjectTransport::Copy,
            &opts,
        )
        .expect("matching copy transport is compatible");
    }

    #[test]
    fn up_existing_git_repo_accepts_matching_image_and_profile() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg = cfg_with_data_dir(tmp.path().to_path_buf());

        // Matching --image is compatible.
        let inst = cfg
            .allocate_instance(None, &super::config::default_image_name(), None)
            .expect("inst");
        let mut opts = up_opts_for_tests(None);
        opts.image = Some(inst.image.clone());
        super::ensure_up_existing_inputs_are_compatible_for_git_repo(&inst, &opts)
            .expect("matching image is compatible");

        // A profile target whose derived image matches is compatible too.
        let target = super::ProfileImageTarget::new(&["node".to_string()]).expect("target");
        let profile_inst = cfg
            .allocate_instance(
                Some(&super::config::InstanceName::new("withprofile").unwrap()),
                &target.image,
                None,
            )
            .expect("inst");
        let mut opts = up_opts_for_tests(None);
        opts.profile_target = Some(target);
        super::ensure_up_existing_inputs_are_compatible_for_git_repo(&profile_inst, &opts)
            .expect("matching profile image is compatible");
    }

    #[test]
    fn up_existing_git_repo_rejects_each_creation_flag_alone() {
        let tmp = crate::test_support::private_tempdir().expect("tempdir");
        let cfg = cfg_with_data_dir(tmp.path().to_path_buf());
        let inst = cfg
            .allocate_instance(None, &super::config::default_image_name(), None)
            .expect("inst");
        let mount_dir = tmp.path().join("mnt");
        std::fs::create_dir(&mount_dir).expect("mnt");

        let mut opts = up_opts_for_tests(None);
        opts.mem =
            Some(super::config::VmMemory::new(super::config::MiB::new(2048).unwrap()).unwrap());
        super::ensure_up_existing_inputs_are_compatible_for_git_repo(&inst, &opts)
            .expect_err("--mem must be rejected");

        let mut opts = up_opts_for_tests(None);
        opts.extra_mount =
            vec![super::config::Mount::parse(mount_dir.to_str().unwrap()).expect("mount")];
        super::ensure_up_existing_inputs_are_compatible_for_git_repo(&inst, &opts)
            .expect_err("--extra-mount must be rejected");
    }

    #[test]
    fn up_has_restart_only_inputs_detects_each_flag() {
        // None set → false (pins the whole-body `true` mutant).
        let none = up_opts_for_tests(None);
        assert!(!super::up_has_restart_only_inputs(&none));

        let mut no_agents = up_opts_for_tests(None);
        no_agents.runtime.no_agents = true;
        assert!(super::up_has_restart_only_inputs(&no_agents));

        let mut no_github = up_opts_for_tests(None);
        no_github.runtime.no_github = true;
        assert!(super::up_has_restart_only_inputs(&no_github));

        let mut ports = up_opts_for_tests(None);
        ports.runtime.forward_ports = vec![super::config::PortForward::parse("3000").unwrap()];
        assert!(super::up_has_restart_only_inputs(&ports));

        let mut post = up_opts_for_tests(None);
        post.runtime.post_start = Some("echo hi".to_string());
        assert!(super::up_has_restart_only_inputs(&post));

        let mut env = up_opts_for_tests(None);
        env.runtime.guest_env = vec![(
            super::guest_env_state::EnvVarName::new("K").unwrap(),
            "v".to_string(),
        )];
        assert!(super::up_has_restart_only_inputs(&env));
    }
}
