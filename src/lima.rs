#[cfg(target_os = "macos")]
use std::collections::HashSet;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read as _, Seek as _, SeekFrom, Write as _};
use std::num::NonZeroU8;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::agents::{AgentId, AgentSet};
use anyhow::{Context, Result, bail, ensure};
use semver::Version;

use crate::backend::{Hostname, LogMode, SshTarget, SshUser};
use crate::config::{CoopConfig, GiB, ImageName, Instance, InstanceName, LimaBuilderId, MiB};
use crate::fs_util::{FileLock, PrivateDir, PrivateEntryType};
use crate::guest::{
    DOCKER_PACKAGES, GH_PACKAGES, GuestUser, ProfileDef, SCRIPT_CLAUDE_CODE, SCRIPT_CODEX,
    SCRIPT_CODEX_ACCOUNT, SCRIPT_DOCKER_REPO, SCRIPT_GH_REPO, SCRIPT_GROK,
};
use crate::remote_command::RemoteCommand;
use crate::setup::{SetupOptions, TEMPLATE_VERSION, TemplateConfig, utc_timestamp};
use crate::sha256_hash::Sha256Hash;

use crate::instance_name::{DERIVED_NAME_PREFIX, LimaVmName, MAX_INSTANCE_NAME_LEN};

const MIN_TEMPLATE_LIMA_VERSION: Version = Version::new(2, 1, 3);
const UBUNTU_ARM64_IMAGE: &str = "https://cloud-images.ubuntu.com/releases/resolute/release/ubuntu-26.04-server-cloudimg-arm64.img";
const UBUNTU_AMD64_IMAGE: &str = "https://cloud-images.ubuntu.com/releases/resolute/release/ubuntu-26.04-server-cloudimg-amd64.img";

// Lima 2.3 checks the longest possible SSH multiplexing socket path against
// macOS's 104-byte sockaddr_un limit (including its terminating NUL).
const LIMA_UNIX_PATH_MAX: usize = 104;
const LIMA_LONGEST_SOCK: &str = "ssh.sock.1234567890123456";
// Keep the image builder outside the namespace reserved for project VMs.
const BUILDER_PREFIX: &str = "cb-";
const BUILDER_ID_FILE: &str = "lima-builder-id";

fn builder_name(id: &LimaBuilderId) -> String {
    format!("{BUILDER_PREFIX}{}", id.as_str())
}

struct BuilderContext {
    name: String,
    lock: FileLock,
    registration: BuilderRegistration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuilderRegistration {
    New,
    Existing,
}

impl BuilderContext {
    fn acquire(cfg: &CoopConfig) -> Result<Self> {
        let home = lima_home()?;
        Self::acquire_in(cfg, &home, limactl_list_output)
    }

    fn acquire_in(
        cfg: &CoopConfig,
        home: &Path,
        inventory: impl FnOnce() -> Result<String>,
    ) -> Result<Self> {
        let home_dir = PrivateDir::create(home)?;
        // Lima's home, rather than an image directory, is shared by all coop
        // installations that can see the same Lima instances.
        let lock = crate::fs_util::lock_sibling(&home.join("coop-builder-lifecycle"))?;
        let (id, registration) =
            ensure_builder_id(cfg, &home_dir, inventory, LimaBuilderId::generate)?;
        Ok(Self {
            name: builder_name(&id),
            lock,
            registration,
        })
    }

    fn command(&self) -> io::Result<Command> {
        let mut command = private_limactl()?;
        self.lock.inherit_in(&mut command);
        Ok(command)
    }

    fn start_command(&self) -> io::Result<Command> {
        use std::os::fd::AsFd as _;

        let mut command = headless_limactl_start()?;
        // Keep the lock across a coop crash until `limactl start` exits.
        // This noninteractive start reads its template from a file, so fd 0
        // is unused. Lima replaces it with /dev/null for the host agent,
        // which would otherwise inherit an extra fd and block every retry.
        command.stdin(self.lock.as_fd().try_clone_to_owned()?);
        Ok(command)
    }
}

fn missing_file(error: &anyhow::Error) -> bool {
    error
        .root_cause()
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
}

fn read_builder_id(cfg: &CoopConfig) -> Result<Option<LimaBuilderId>> {
    let dir = match PrivateDir::open_existing(&cfg.data_dir) {
        Ok(dir) => dir,
        Err(error) if missing_file(&error) => return Ok(cfg.lima.builder_id.clone()),
        Err(error) => return Err(error).context("Cannot inspect coop builder identity storage"),
    };
    read_builder_id_in(&dir).map(|id| id.or_else(|| cfg.lima.builder_id.clone()))
}

fn read_builder_id_in(dir: &PrivateDir) -> Result<Option<LimaBuilderId>> {
    let content = match dir.read_to_string(OsStr::new(BUILDER_ID_FILE)) {
        Ok(content) => content,
        Err(error) if missing_file(&error) => return Ok(None),
        Err(error) => return Err(error).context("Cannot read coop builder identity"),
    };
    let id = LimaBuilderId::new(content.strip_suffix('\n').unwrap_or(&content))
        .context("Invalid coop builder identity in data directory")?;
    Ok(Some(id))
}

fn save_builder_id(cfg: &CoopConfig, dir: &PrivateDir, id: &LimaBuilderId) -> Result<()> {
    dir.write_atomic_private(
        OsStr::new(BUILDER_ID_FILE),
        format!("{}\n", id.as_str()).as_bytes(),
        0o600,
    )
    .context("Cannot save coop builder identity")?;
    dir.open_regular(OsStr::new(BUILDER_ID_FILE))?.sync_all()?;
    File::open(&cfg.data_dir)?.sync_all()?;
    Ok(())
}

/// The Lima-home lock is held while checking a new name and saving it.
fn ensure_builder_id(
    cfg: &CoopConfig,
    home: &PrivateDir,
    inventory: impl FnOnce() -> Result<String>,
    mut generate: impl FnMut() -> Result<LimaBuilderId>,
) -> Result<(LimaBuilderId, BuilderRegistration)> {
    let data = PrivateDir::create(&cfg.data_dir)?;
    if let Some(id) = read_builder_id_in(&data)? {
        return Ok((id, BuilderRegistration::Existing));
    }
    if let Some(id) = &cfg.lima.builder_id {
        save_builder_id(cfg, &data, id)?;
        return Ok((id.clone(), BuilderRegistration::Existing));
    }

    let names = lima_inventory_names(&inventory()?)?;
    for _ in 0..16 {
        let id = generate()?;
        let name = builder_name(&id);
        if names.iter().any(|existing| existing == &name) {
            continue;
        }
        match home.entry_type(OsStr::new(&name)) {
            Ok(_) => continue,
            Err(error) if missing_file(&error) => {}
            Err(error) => return Err(error).context("Cannot inspect Lima builder name"),
        }
        save_builder_id(cfg, &data, &id)?;
        return Ok((id, BuilderRegistration::New));
    }
    bail!("Could not find an unused Lima builder name")
}

fn lima_inventory_names(output: &str) -> Result<Vec<String>> {
    output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let entry: serde_json::Value =
                serde_json::from_str(line).context("Invalid limactl inventory JSON")?;
            entry["name"]
                .as_str()
                .map(str::to_owned)
                .context("Lima inventory entry has no name")
        })
        .collect()
}

/// Hostname Lima injects into the guest that resolves to the host machine.
/// Used to rewrite local-model endpoints so the guest can reach a server
/// running on the host.
pub const HOST_GATEWAY: &str = "host.lima.internal";

// ── Public API ────────────────────────────────────────────────

/// Run first-time setup for Lima backend.
pub fn setup(cfg: &CoopConfig, opts: &SetupOptions) -> Result<()> {
    crate::setup::preflight_setup_agent_selection(cfg, opts)?;
    crate::fs_util::private_dir(&cfg.data_dir).context("Failed to create data directory")?;

    let image = &opts.image;
    let _image_lock = crate::setup::lock_image_publication(cfg, image)?;
    if !opts.rebuild {
        crate::setup::validate_image_publication(cfg, image)?;
    }

    let base_img = cfg.lima_base_path(image);
    let agents = crate::setup::resolve_image_agents(
        cfg,
        image,
        base_img.exists(),
        opts.agents.as_ref(),
        opts.rebuild,
    )?;
    let (profiles, _) = crate::setup::resolve_template_config(cfg, opts)?;
    crate::setup::report_skipped_claude_profile_plugins(image, &profiles, &agents);
    check_template_lima_version()?;
    let builder = BuilderContext::acquire(cfg)?;
    ensure_ssh_key(cfg, &builder.lock)?;
    if base_img.exists()
        && !opts.rebuild
        && !needs_rebuild_for_agents(cfg, image, &profiles, &opts.guest_user, &agents)
    {
        eprintln!(
            "\n=> Golden image '{image}': up to date ({})",
            base_img.display()
        );
    } else {
        if base_img.exists() && !opts.rebuild {
            eprintln!("\n=> Golden image '{image}' is stale — rebuilding");
        }
        build_golden_image(
            cfg,
            image,
            &profiles,
            &opts.guest_user,
            &agents,
            opts.builder_timeout,
            &builder,
        )?;
    }

    generate_start_template(cfg, image)?;
    crate::setup::finish_image_publication(cfg, image)?;

    eprintln!("\nSetup complete.");
    eprintln!("Run `coop up` in a project directory to launch a VM.");
    Ok(())
}

/// Create and start a Lima VM instance.
pub fn create_and_start(
    cfg: &CoopConfig,
    inst: &Instance,
    disk_gib: Option<crate::config::GiB>,
    mounts: &[crate::config::Mount],
) -> Result<()> {
    let name = lima_name(inst);
    check_lima_socket_path(&name)?;
    check_requested_mounts(cfg, mounts)?;
    seal_instance_storage(&lima_home()?.join(&name))?;
    crate::private_storage::prepare_directory(&cfg.image_dir(&inst.image))?;
    let image_dir = PrivateDir::open_existing(&cfg.image_dir(&inst.image))?;
    let template_path = cfg.lima_template_path(&inst.image);
    let base_img = cfg.lima_base_path(&inst.image);

    if !template_path.exists() || !base_img.exists() {
        bail!(
            "No image '{}' found.\n\
             Run `coop setup --image {}` first.",
            inst.image,
            inst.image,
        );
    }
    let mut template_file =
        image_dir.open_regular(template_path.file_name().context("Template has no name")?)?;

    let effective_template = instance_template(inst, mounts, &mut template_file, &template_path)?;

    let base_file =
        image_dir.open_regular(base_img.file_name().context("Base image has no name")?)?;
    // Lima clones the base image, so a smaller requested disk cannot start.
    let base_disk = base_image_size_gib(&base_file)?;
    let disk = choose_instance_disk_size(base_disk, disk_gib);
    if let Some(requested) = disk_gib.filter(|requested| *requested < base_disk) {
        tracing::warn!(
            "Requested disk size ({requested} GiB) < base image ({base_disk} GiB), using base image size"
        );
    }

    // Clean up leftover Lima instance from a previous failed start
    if let Some(state) = lima_state(&inst.name)? {
        if matches!(state, LimaState::Unknown(_)) {
            bail!("Lima instance '{name}' has state {state}; refusing to replace it");
        }
        tracing::warn!(
            "Lima instance '{name}' already exists (status: {state}) — \
             cleaning up before re-creating"
        );
        let deletion = private_limactl()?
            .args(["delete", "--force", &name])
            .status()
            .context("Failed to delete stale Lima instance")?;
        if !deletion.success() {
            bail!("Failed to delete stale Lima instance '{name}'");
        }
    }

    tracing::info!("Creating Lima instance '{name}'");

    let mem_gib = cfg.vm.mem_size_mib.get().as_gib_f64();
    check_writable_mounts(cfg, mounts)?;
    let mut child = headless_limactl_start()?
        .arg(&effective_template)
        .arg(format!("--name={name}"))
        .arg(format!("--cpus={}", cfg.vm.vcpu_count))
        .arg(format!("--memory={mem_gib}"))
        .arg(format!("--disk={disk}"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to spawn limactl start")?;

    let guest_user = crate::backend::persisted_instance_guest_user(cfg, inst)?;
    if let Err(e) = wait_for_lima_ssh(
        &inst.name,
        &mut child,
        cfg,
        Duration::from_secs(60),
        &guest_user,
    ) {
        let _ = child.kill();
        let lima_stderr = match child.wait_with_output() {
            Ok(out) => String::from_utf8_lossy(&out.stderr).to_string(),
            Err(_) => String::new(),
        };
        seal_instance_storage(&lima_home()?.join(&name))?;
        let detail = extract_lima_error(&lima_stderr);
        bail!(
            "Failed to start instance '{name}': {e}\n\
             {detail}\
             Check `limactl list` and logs with \
             `coop logs {}`.",
            inst.name,
        );
    }

    let permissions = seal_instance_storage(&lima_home()?.join(&name));
    reap_in_background(child);
    permissions?;
    tracing::info!("Lima instance '{name}' started");
    Ok(())
}

/// Generate a private per-instance Lima template when mounts are requested.
fn instance_template(
    inst: &Instance,
    mounts: &[crate::config::Mount],
    template_file: &mut File,
    template_path: &Path,
) -> Result<PathBuf> {
    if mounts.is_empty() {
        return Ok(template_path.to_path_buf());
    }
    let inst_template = inst.dir.join("lima-template.yaml");
    let mut base_yaml = String::new();
    template_file
        .read_to_string(&mut base_yaml)
        .with_context(|| format!("Failed to read {}", template_path.display()))?;
    let yaml = inject_mounts(&base_yaml, mounts)?;
    let instance_dir = PrivateDir::create(&inst.dir)?;
    instance_dir
        .write_atomic_private(OsStr::new("lima-template.yaml"), yaml.as_bytes(), 0o600)
        .with_context(|| format!("Failed to write {}", inst_template.display()))?;
    for mount in mounts {
        tracing::info!(
            "Mount: {} -> {}",
            mount.host_path.display(),
            mount.guest_path
        );
    }
    Ok(inst_template)
}

/// Start an existing stopped Lima instance (no template — resumes in place).
pub fn start_existing(cfg: &CoopConfig, inst: &Instance) -> Result<()> {
    let name = lima_name(inst);

    match lima_state(&inst.name)? {
        Some(LimaState::Stopped) => {}
        Some(state) => bail!("Lima instance '{name}' is {state}, not stopped"),
        None => bail!("Lima instance '{name}' is absent"),
    }

    tracing::info!("Restarting stopped Lima instance '{name}'");

    check_writable_mounts(cfg, &[])?;
    let mut child = headless_limactl_start()?
        .arg(&name)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to spawn limactl start")?;

    let guest_user = crate::backend::persisted_instance_guest_user(cfg, inst)?;
    if let Err(e) = wait_for_lima_ssh(
        &inst.name,
        &mut child,
        cfg,
        Duration::from_secs(60),
        &guest_user,
    ) {
        let _ = child.kill();
        let lima_stderr = match child.wait_with_output() {
            Ok(out) => String::from_utf8_lossy(&out.stderr).to_string(),
            Err(_) => String::new(),
        };
        seal_instance_storage(&lima_home()?.join(&name))?;
        let detail = extract_lima_error(&lima_stderr);
        bail!(
            "Failed to restart instance '{}': {e}\n\
             {detail}\
             Check logs with `coop logs {}`.",
            inst.name,
            inst.name,
        );
    }

    let permissions = seal_instance_storage(&lima_home()?.join(&name));
    reap_in_background(child);
    permissions?;
    tracing::info!("Lima instance '{name}' restarted");
    Ok(())
}

/// Stop a Lima instance that has already been verified as running.
///
/// The caller re-probes state while holding the instance operation lock;
/// this function only handles the shutdown command.
pub fn stop_running(inst: &Instance) -> Result<()> {
    let name = lima_name(inst);

    tracing::info!("Stopping Lima instance '{name}'");

    let status = private_limactl()?
        .args(["stop", &name])
        .status()
        .context("Failed to run limactl stop")?;

    if !status.success() {
        bail!("limactl stop failed for '{name}'");
    }

    tracing::info!("Lima instance '{name}' stopped");
    Ok(())
}

/// Delete a Lima instance.
pub fn destroy(inst: &Instance) -> Result<()> {
    let name = lima_name(inst);
    tracing::info!("Deleting Lima instance '{name}'");

    // If the instance doesn't exist in Lima, nothing to do
    let state = lima_state(&inst.name)?;
    if state.is_none() {
        tracing::debug!("Lima instance '{name}' not found — already deleted");
        return Ok(());
    }

    // Stop first if running
    if state == Some(LimaState::Running)
        && let Err(e) =
            private_limactl().and_then(|mut command| command.args(["stop", &name]).status())
    {
        tracing::debug!("Failed to stop Lima instance '{name}' before delete (non-fatal): {e}");
    }

    if let Some(LimaState::Unknown(status)) = &state {
        bail!("Lima instance '{name}' has unknown state '{status}' — refusing delete");
    }

    let status = private_limactl()?
        .args(["delete", "--force", &name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("Failed to run limactl delete")?;

    if !status.success() {
        bail!("limactl delete failed for '{name}'");
    }

    Ok(())
}

/// Resize the disk of a stopped Lima instance.
///
/// Truncates the disk to the new size and updates `lima.yaml` `disk:`
/// to match, so the next start sees the grown size. Cloud-init's
/// `growpart` expands the partition and filesystem on next boot.
pub fn resize_disk(_cfg: &CoopConfig, inst: &Instance, new_size: crate::config::GiB) -> Result<()> {
    let (_disk_dir, disk, disk_file) = open_instance_disk(inst, DiskAccess::Update)?;
    let current_bytes = disk_file.metadata()?.len();
    let requested_bytes = new_size.as_bytes();

    if requested_bytes < current_bytes {
        bail!(
            "Shrinking is not supported (current image: {}; requested: {})",
            crate::config::format_disk_bytes(current_bytes),
            crate::config::format_disk_bytes(requested_bytes),
        );
    }
    if requested_bytes == current_bytes {
        tracing::info!("Disk is already {new_size} GiB — nothing to do");
        return Ok(());
    }

    tracing::info!(
        "Resizing instance '{}' from {} to {new_size} GiB",
        inst.name,
        crate::config::format_disk_bytes(current_bytes),
    );

    // Lima re-reads `disk:` from lima.yaml on start. Growing the file
    // without updating that field makes the next start look like a
    // shrink, which Lima rejects.
    let yaml_path = lima_home()?.join(lima_name(inst)).join("lima.yaml");
    let yaml_dir =
        PrivateDir::open_existing(yaml_path.parent().context("Lima YAML has no parent")?)?;
    let original = read_managed_yaml(&yaml_dir, &yaml_path)?;
    let disk_value = format!("\"{}GiB\"", new_size.as_u32());
    let edited = set_yaml_scalar(&original, "disk", &disk_value)
        .with_context(|| format!("No top-level 'disk' key in {}", yaml_path.display()))?;
    yaml_dir.write_atomic_private(yaml_name(), edited.as_bytes(), 0o644)?;

    let restore_yaml = || {
        if let Err(restore) = yaml_dir.write_atomic_private(yaml_name(), original.as_bytes(), 0o644)
        {
            tracing::error!(
                "Failed to restore {} after a failed truncate: {restore}",
                yaml_path.display()
            );
        }
    };

    if let Err(error) = disk_file.set_len(requested_bytes) {
        restore_yaml();
        return Err(error).with_context(|| format!("Failed to resize {}", disk.display()));
    }

    tracing::info!(
        "Resize complete. The filesystem will expand on next start \
         (cloud-init growpart)."
    );
    Ok(())
}

/// Change a stopped Lima instance's cpus/memory by editing its
/// `lima.yaml`, then validating the new spec with a start.
///
/// Lima re-reads `lima.yaml` on `limactl start`, so the edit is what
/// applies the change. The edit is written atomically. A failed start restores
/// the old spec only if the VM is confirmed
/// stopped; a running or uncertain VM retains the new spec. With `start_after`
/// the instance is left running; otherwise it is stopped again after the
/// validating boot so `coop resize` leaves it in the state it found it.
pub fn set_machine_resources(
    cfg: &CoopConfig,
    inst: &Instance,
    mem: Option<MiB>,
    vcpus: Option<NonZeroU8>,
    start_after: bool,
) -> Result<()> {
    let yaml_path = lima_home()?.join(lima_name(inst)).join("lima.yaml");
    let yaml_dir =
        PrivateDir::open_existing(yaml_path.parent().context("Lima YAML has no parent")?)?;
    let original = read_managed_yaml(&yaml_dir, &yaml_path)?;

    let mut edited = original.clone();
    if let Some(vcpus) = vcpus {
        edited = set_yaml_scalar(&edited, "cpus", &vcpus.to_string())
            .with_context(|| format!("No top-level 'cpus' key in {}", yaml_path.display()))?;
    }
    if let Some(mem) = mem {
        let value = format!("\"{}GiB\"", mem.as_gib_f64());
        edited = set_yaml_scalar(&edited, "memory", &value)
            .with_context(|| format!("No top-level 'memory' key in {}", yaml_path.display()))?;
    }

    yaml_dir.write_atomic_private(yaml_name(), edited.as_bytes(), 0o644)?;

    // Lima applies cpus/memory only at start, so boot to validate + apply.
    if let Err(start_error) = start_existing(cfg, inst) {
        return Err(recover_lima_machine_start(
            inst.name.as_str(),
            &yaml_path,
            start_error,
            probe_state(inst),
            || yaml_dir.write_atomic_private(yaml_name(), original.as_bytes(), 0o644),
        ));
    }

    if !start_after && let Err(stop_error) = stop_running(inst) {
        let state = match probe_state(inst) {
            Ok(Some(state)) => state.to_string(),
            Ok(None) => "absent".to_string(),
            Err(probe) => format!("unknown ({probe:#})"),
        };
        return Err(stop_error.context(format!(
            "Resized machine resources remain configured, but the validation-boot stop \
             command failed; instance '{}' is {state}. Inspect it before retrying",
            inst.name,
        )));
    }
    Ok(())
}

/// A failed `limactl start` may leave a running VM. Do not replace the YAML
/// under that VM with a spec it did not boot with.
fn recover_lima_machine_start(
    name: &str,
    yaml_path: &Path,
    start_error: anyhow::Error,
    state: Result<Option<LimaState>>,
    rollback: impl FnOnce() -> Result<()>,
) -> anyhow::Error {
    match state {
        Ok(Some(LimaState::Stopped)) => match rollback() {
            Ok(()) => start_error.context(format!(
                "Instance '{name}' is stopped; restored its previous machine resources \
                 after the failed start",
            )),
            Err(restore) => start_error.context(format!(
                "Instance '{name}' is stopped, but restoring {} failed: {restore:#}. \
                 Inspect its machine config before retrying",
                yaml_path.display(),
            )),
        },
        Ok(Some(LimaState::Running)) => start_error.context(format!(
            "Instance '{name}' is running despite the start error. Its resized machine \
             resources remain configured; inspect it with `coop status {name}` and stop it \
             before retrying the resize",
        )),
        Ok(Some(state)) => start_error.context(format!(
            "Instance '{name}' is {state} after the failed start. Its resized machine \
             resources remain configured; inspect the instance before retrying",
        )),
        Ok(None) => start_error.context(format!(
            "Lima instance '{name}' is absent after the failed start. Its resized machine \
             resources remain configured; inspect the instance before retrying",
        )),
        Err(probe) => start_error.context(format!(
            "Could not determine whether instance '{name}' is running after the failed \
             start: {probe:#}. Its resized machine resources remain configured; inspect \
             the instance before retrying",
        )),
    }
}

/// Replace the value of a top-level scalar `key` in a YAML document,
/// returning the edited document, or `None` if the key is absent.
///
/// Only an unindented `key:` line is matched, so nested keys of the same
/// name are left untouched. coop always writes `cpus`/`memory` at the top
/// level when creating an instance, so a `None` here means the file is not
/// the expected shape and the caller should surface an error.
fn set_yaml_scalar(yaml: &str, key: &str, value: &str) -> Option<String> {
    let mut replaced = false;
    let mut out = String::with_capacity(yaml.len() + value.len());
    for line in yaml.lines() {
        if !replaced && is_top_level_key(line, key) {
            replaced = true;
            out.push_str(key);
            out.push_str(": ");
            out.push_str(value);
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    replaced.then_some(out)
}

/// True if `line` is an unindented `key:` entry — the top-level scalar we
/// rewrite — rather than a nested (indented) or differently-named key.
fn is_top_level_key(line: &str, key: &str) -> bool {
    match line.split_once(':') {
        Some((name, _)) => name == key,
        None => false,
    }
}

/// Save a stopped instance's disk as image `image`'s base image.
///
/// The inverse of instance creation: copies the Lima instance disk to
/// the image's `lima-base.img` and regenerates the fast-start template
/// so it points at the new base. The caller has gated on the instance
/// being stopped and decided whether overwriting is allowed.
pub fn commit_disk(
    cfg: &CoopConfig,
    inst: &Instance,
    image: &ImageName,
    metadata: &TemplateConfig,
) -> Result<()> {
    check_template_lima_version()?;
    let (_disk_dir, src, source) = open_instance_disk(inst, DiskAccess::Read)?;

    let image_dir = cfg.image_dir(image);
    let image_dir_handle = PrivateDir::create(&image_dir)
        .with_context(|| format!("Failed to create image dir {}", image_dir.display()))?;

    let base_img = cfg.lima_base_path(image);
    tracing::info!("Committing instance '{}' to image '{image}'", inst.name);
    crate::setup::begin_image_publication(cfg, image)?;
    image_dir_handle
        .copy_atomic_sparse(
            base_img.file_name().context("Base image has no name")?,
            &source,
            0o600,
        )
        .with_context(|| format!("Failed to copy {} -> {}", src.display(), base_img.display()))?;
    generate_start_template(cfg, image)?;
    metadata.save_for(cfg, image)?;
    crate::setup::finish_image_publication(cfg, image)
}

/// Replace a stopped instance's disk with image `image`'s base image.
pub fn restore_disk(cfg: &CoopConfig, inst: &Instance, image: &ImageName) -> Result<()> {
    let base_img = cfg.lima_base_path(image);
    let image_dir =
        PrivateDir::open_existing(base_img.parent().context("Base image has no parent")?)?;
    let source = image_dir
        .open_regular(base_img.file_name().context("Base image has no name")?)
        .with_context(|| format!("No image '{image}' found at {}.", base_img.display()))?;
    let (disk_dir, dst, _target) = open_instance_disk(inst, DiskAccess::Read)?;

    tracing::info!("Restoring instance '{}' from image '{image}'", inst.name);
    disk_dir
        .copy_atomic_sparse(
            dst.file_name().context("Lima disk has no name")?,
            &source,
            0o600,
        )
        .with_context(|| format!("Failed to copy {} -> {}", base_img.display(), dst.display()))?;
    Ok(())
}

fn yaml_name() -> &'static OsStr {
    OsStr::new("lima.yaml")
}

fn read_managed_yaml(dir: &PrivateDir, path: &Path) -> Result<String> {
    let mut file = dir
        .open_regular_with_mode(yaml_name(), 0o644)
        .with_context(|| format!("Failed to open {}", path.display()))?;
    let mut content = String::new();
    file.read_to_string(&mut content)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    Ok(content)
}

#[derive(Clone, Copy)]
enum DiskAccess {
    Read,
    Update,
}

fn open_instance_disk(inst: &Instance, access: DiskAccess) -> Result<(PrivateDir, PathBuf, File)> {
    let directory = lima_home()?.join(lima_name(inst));
    let dir = PrivateDir::open_existing(&directory)?;
    let name = disk_name_at(&dir, &directory)?;
    let path = directory.join(name);
    let opened = match access {
        DiskAccess::Read => dir.open_regular(name),
        DiskAccess::Update => dir.open_regular_for_update(name),
    };
    let file = opened.with_context(|| {
        format!(
            "Lima disk not found at {}. Is instance '{}' created?",
            path.display(),
            inst.name
        )
    })?;
    Ok((dir, path, file))
}

/// Path to the VM disk for a Lima instance.
///
/// Lima v2.1.0 renamed `diffdisk` to `disk`. We try `disk` first
/// (new layout) and fall back to `diffdisk` (pre-v2.1.0).
pub fn disk_path(inst: &Instance) -> Result<PathBuf> {
    let name = lima_name(inst);
    let dir = lima_home()?.join(name);
    seal_instance_storage(&dir)?;
    disk_path_at(&dir)
}

fn disk_path_at(dir: &Path) -> Result<PathBuf> {
    let directory = PrivateDir::open_existing(dir)?;
    Ok(dir.join(disk_name_at(&directory, dir)?))
}

fn disk_name_at(dir: &PrivateDir, path: &Path) -> Result<&'static OsStr> {
    match dir.entry_type(OsStr::new("disk")) {
        Ok(PrivateEntryType::Symlink) => {
            let target = dir.read_link(OsStr::new("disk"))?;
            if target != Path::new("diffdisk") && target != path.join("diffdisk") {
                bail!(
                    "Unexpected Lima disk alias: {}",
                    path.join("disk").display()
                );
            }
            Ok(OsStr::new("diffdisk"))
        }
        Ok(_) => Ok(OsStr::new("disk")),
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
        {
            Ok(OsStr::new("diffdisk"))
        }
        Err(error) => Err(error),
    }
}

/// The lifecycle state Lima reports for an instance.
///
/// `limactl list --json` emits a free-form `status` string; this enum
/// captures the values we act on (`Running`, `Stopped`, `Broken`) and
/// preserves anything else verbatim in `Unknown` so a new Lima state
/// can't be silently misread as "not running".
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LimaState {
    Running,
    Stopped,
    Broken,
    Unknown(String),
}

impl LimaState {
    fn from_status_str(s: &str) -> Self {
        match s {
            "Running" => Self::Running,
            "Stopped" => Self::Stopped,
            "Broken" => Self::Broken,
            other => Self::Unknown(other.to_string()),
        }
    }
}

impl std::fmt::Display for LimaState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Running => f.write_str("Running"),
            Self::Stopped => f.write_str("Stopped"),
            Self::Broken => f.write_str("Broken"),
            Self::Unknown(s) => f.write_str(s),
        }
    }
}

/// Check if a Lima instance is running.
pub fn is_running(inst: &Instance) -> bool {
    matches!(lima_state(&inst.name), Ok(Some(LimaState::Running)))
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn list_running(instances: &[Instance]) -> Vec<bool> {
    let mut inventory = None;
    instances
        .iter()
        .map(|inst| {
            let name = lima_name(inst);
            if lima_home()
                .and_then(|home| seal_instance_storage(&home.join(&name)))
                .is_err()
            {
                return false;
            }
            let states = inventory.get_or_insert_with(|| {
                let mut states = std::collections::HashMap::new();
                let Ok(output) = limactl_list_output() else {
                    return states;
                };
                for line in output.lines().filter(|line| !line.trim().is_empty()) {
                    // A per-instance probe stops at its first match or parse error.
                    let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
                        break;
                    };
                    if let Some(name) = entry["name"].as_str() {
                        states
                            .entry(name.to_owned())
                            .or_insert(entry["status"].as_str() == Some("Running"));
                    }
                }
                states
            });
            states.get(name.as_str()).copied().unwrap_or(false)
        })
        .collect()
}

/// Probe every registered instance from one Lima inventory. Selection must
/// fail if any state is uncertain, even when another instance is running.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn probe_running_states(instances: &[Instance]) -> Result<Vec<bool>> {
    if instances.is_empty() {
        return Ok(Vec::new());
    }
    let home = lima_home()?;
    for inst in instances {
        seal_instance_storage(&home.join(lima_name(inst)))?;
    }

    let names: std::collections::HashSet<_> = instances.iter().map(lima_name).collect();
    let output = limactl_list_output()?;
    let mut states = std::collections::HashMap::new();
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        let entry: serde_json::Value =
            serde_json::from_str(line).context("Failed to parse limactl JSON output")?;
        if let Some(name) = entry["name"].as_str().filter(|name| names.contains(*name)) {
            let status = entry["status"]
                .as_str()
                .context("Lima status is missing or invalid")?;
            states
                .entry(name.to_owned())
                .or_insert_with(|| LimaState::from_status_str(status));
        }
    }

    instances
        .iter()
        .map(|inst| {
            let name = lima_name(inst);
            match states.get(name.as_str()) {
                Some(LimaState::Running) => Ok(true),
                Some(LimaState::Stopped) => Ok(false),
                Some(state) => anyhow::bail!(
                    "Lima instance '{}' is {state}; running state is unknown",
                    inst.name
                ),
                None => anyhow::bail!(
                    "Lima instance '{}' is absent; running state is unknown",
                    inst.name
                ),
            }
        })
        .collect()
}

pub(crate) fn probe_state(inst: &Instance) -> Result<Option<LimaState>> {
    lima_state(&inst.name)
}

/// Query Lima once for the names of running and stopped coop instances.
///
/// Shell completion uses this instead of calling `is_running` for every
/// registered instance, which would spawn `limactl list` for each name.
#[cfg(target_os = "macos")]
pub(crate) fn completion_instance_names() -> Result<CompletionInstanceNames> {
    let output = limactl_list_output()?;
    parse_completion_instance_names(&output)
}

#[cfg(target_os = "macos")]
#[derive(Default)]
pub(crate) struct CompletionInstanceNames {
    pub running: HashSet<InstanceName>,
    pub stopped: HashSet<InstanceName>,
}

#[cfg(target_os = "macos")]
fn parse_completion_instance_names(output: &str) -> Result<CompletionInstanceNames> {
    let mut names = CompletionInstanceNames::default();
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        let entry: serde_json::Value = serde_json::from_str(line)
            .context("Failed to parse limactl JSON output for completion")?;
        if let Some(name) = entry["name"]
            .as_str()
            .and_then(|name| name.strip_prefix(DERIVED_NAME_PREFIX))
            .and_then(|name| InstanceName::new(name).ok())
        {
            match entry["status"].as_str() {
                Some("Running") => {
                    names.running.insert(name);
                }
                Some("Stopped") => {
                    names.stopped.insert(name);
                }
                _ => {}
            }
        }
    }
    Ok(names)
}

/// Probe and report named status from the same Lima inventory entry.
pub(crate) fn status_named(cfg: &CoopConfig, inst: &Instance) -> Result<Option<String>> {
    let Some(info) = limactl_list_entry_optional(&lima_name(inst))? else {
        bail!("Lima instance '{}' is absent", inst.name);
    };
    let Some(target) = running_ssh_target_from_info(cfg, inst, &info)? else {
        return Ok(None);
    };
    Ok(Some(status_from_info(cfg, inst, &info, &target)))
}

fn status_from_info(
    cfg: &CoopConfig,
    inst: &Instance,
    info: &serde_json::Value,
    target: &SshTarget,
) -> String {
    let state = LimaState::from_status_str(info["status"].as_str().unwrap_or("Unknown"));
    let arch = info["arch"].as_str().unwrap_or("unknown");
    let cpus = info["cpus"].as_u64().unwrap_or(0);
    let memory_bytes = info["memory"].as_u64().unwrap_or(0);
    let memory_mib = memory_bytes / (1024 * 1024);
    let disk_bytes = open_instance_disk(inst, DiskAccess::Read)
        .and_then(|(_, _, file)| file.metadata().map_err(Into::into))
        .map_or_else(|_| info["disk"].as_u64().unwrap_or(0), |m| m.len());
    let disk_size = crate::config::format_disk_bytes(disk_bytes);
    let ssh_port = info["sshLocalPort"].as_u64().unwrap_or(0);

    let mut out = format!(
        "Instance '{}' ({state})\n\
         \x20 Backend: lima\n\
         \x20 Arch: {arch}\n\
         \x20 vCPUs: {cpus}\n\
         \x20 Memory: {memory_mib} MiB\n\
         \x20 Disk: {disk_size}\n\
         \x20 SSH: localhost:{ssh_port} (key: {})",
        inst.name,
        cfg.ssh_key_path().display(),
    );

    if let Some(usage) = crate::backend::query_resource_usage(target) {
        use std::fmt::Write as _;
        let _ = write!(out, "\n  {usage}");
    }

    out
}

/// Stream Lima instance logs.
pub fn stream_logs(inst: &Instance, mode: LogMode) -> Result<()> {
    let name = lima_name(inst);

    // Lima logs are in ~/.lima/<name>/serial.log
    let lima_dir = lima_home()?.join(&name);
    seal_instance_storage(&lima_dir)?;
    let dir = PrivateDir::open_existing(&lima_dir)?;
    let serial_log = lima_dir.join("serial.log");
    let file = match dir.open_regular(OsStr::new("serial.log")) {
        Ok(file) => file,
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
        {
            dir.open_regular(OsStr::new("ha.stderr.log"))
                .with_context(|| {
                    format!(
                        "No log files found for Lima instance '{name}'. Expected: {}",
                        serial_log.display()
                    )
                })?
        }
        Err(error) => return Err(error),
    };

    match mode {
        LogMode::Follow => follow_open_log(file)?,
        LogMode::Snapshot => {
            let reader = BufReader::new(file);
            for line in reader.lines() {
                let line = line.context("Failed to read log line")?;
                writeln!(std::io::stdout(), "{line}").context("Failed to write log line")?;
            }
        }
    }
    Ok(())
}

/// Follow the verified log descriptor. Retain tail's last-ten-lines display
/// and keep reading this inode if Lima renames or rotates the log path.
fn follow_open_log(file: File) -> Result<()> {
    let mut reader = BufReader::new(file);
    let mut recent = VecDeque::with_capacity(10);
    let mut line = String::new();
    while reader.read_line(&mut line)? != 0 {
        if recent.len() == 10 {
            recent.pop_front();
        }
        recent.push_back(std::mem::take(&mut line));
    }
    for line in recent {
        print_log_line(&line)?;
    }
    loop {
        if reader.read_line(&mut line)? != 0 {
            print_log_line(&line)?;
            line.clear();
            continue;
        }
        if reader.get_ref().metadata()?.len() < reader.stream_position()? {
            reader.seek(SeekFrom::Start(0))?;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn print_log_line(line: &str) -> Result<()> {
    writeln!(std::io::stdout(), "{}", line.trim_end_matches(['\r', '\n']))?;
    Ok(())
}

/// Get SSH connection details for a Lima instance.
pub fn ssh_target(cfg: &CoopConfig, inst: &Instance) -> Result<SshTarget> {
    let info = limactl_info(&inst.name)?;

    ssh_target_from_info(cfg, inst, &info)
}

/// Verify a running VM and build its SSH target from the same Lima inventory
/// entry, avoiding a second `limactl list --json` invocation.
pub(crate) fn running_ssh_target(cfg: &CoopConfig, inst: &Instance) -> Result<Option<SshTarget>> {
    let Some(info) = limactl_list_entry_optional(&lima_name(inst))? else {
        bail!("Lima instance '{}' is absent", inst.name);
    };
    running_ssh_target_from_info(cfg, inst, &info)
}

/// Resolve an unnamed status report from one Lima inventory. The first entry
/// for each instance wins, matching the single-instance lookup.
pub(crate) fn visit_running_ssh_targets(
    cfg: &CoopConfig,
    instances: &[Instance],
    visit: &mut dyn FnMut(usize, Result<Option<SshTarget>>) -> Result<()>,
) -> Result<()> {
    if instances.is_empty() {
        return Ok(());
    }
    let home = lima_home()?;
    let sealed: Vec<_> = instances
        .iter()
        .map(|inst| seal_instance_storage(&home.join(lima_name(inst))))
        .collect();
    let names: std::collections::HashSet<_> = instances.iter().map(lima_name).collect();
    let output = limactl_list_output()?;
    let mut entries = std::collections::HashMap::new();
    let mut parse_error = None;
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        if entries.len() == names.len() {
            break;
        }
        let info: serde_json::Value = match serde_json::from_str(line) {
            Ok(info) => info,
            Err(error) => {
                parse_error = Some(error);
                continue;
            }
        };
        if let Some(name) = info["name"].as_str().filter(|name| names.contains(*name)) {
            entries.entry(name.to_owned()).or_insert(info);
        }
    }

    for (index, (inst, seal)) in instances.iter().zip(sealed).enumerate() {
        let target = seal.and_then(|()| {
            let Some(info) = entries.get(lima_name(inst).as_str()) else {
                if let Some(error) = &parse_error {
                    bail!("Failed to parse limactl JSON output: {error}");
                }
                bail!("Lima instance '{}' is absent", inst.name);
            };
            running_ssh_target_from_info(cfg, inst, info)
        });
        visit(index, target)?;
    }
    Ok(())
}

fn running_ssh_target_from_info(
    cfg: &CoopConfig,
    inst: &Instance,
    info: &serde_json::Value,
) -> Result<Option<SshTarget>> {
    let status = info["status"]
        .as_str()
        .context("Lima status is missing or invalid")?;
    match LimaState::from_status_str(status) {
        LimaState::Running => ssh_target_from_info(cfg, inst, info).map(Some),
        LimaState::Stopped => Ok(None),
        state => bail!(
            "Lima instance '{}' is {state}; running state is unknown",
            inst.name
        ),
    }
}

fn ssh_target_from_info(
    cfg: &CoopConfig,
    inst: &Instance,
    info: &serde_json::Value,
) -> Result<SshTarget> {
    let port = info["sshLocalPort"]
        .as_u64()
        .context("Lima instance has no sshLocalPort")?;
    let port = u16::try_from(port).context("SSH port out of range")?;
    let port = std::num::NonZeroU16::new(port).context("Lima SSH port is 0")?;

    let guest_user = crate::backend::persisted_instance_guest_user(cfg, inst)?;

    Ok(SshTarget::tcp(
        Hostname::new("127.0.0.1")?,
        port,
        SshUser::new(guest_user.as_str())?,
        std::path::absolute(cfg.ssh_key_path())?,
        cfg.ssh.host_tools.clone(),
    ))
}

// ── Image helpers ──────────────────────────────────────────────

fn check_template_lima_version() -> Result<()> {
    eprintln!("\n=> Checking Lima requirements");

    let output = private_limactl()
        .context("Could not resolve limactl; install Lima with `brew install lima`")?
        .arg("--version")
        .output()
        .context("Failed to run `limactl --version`; check your Lima installation")?;
    ensure!(
        output.status.success(),
        "`limactl --version` failed ({}); check your Lima installation",
        output.status
    );

    let version = require_template_lima_version(&output.stdout)?;
    eprintln!("  limactl: limactl version {version}");
    Ok(())
}

fn require_template_lima_version(stdout: &[u8]) -> Result<Version> {
    let version = std::str::from_utf8(stdout)
        .ok()
        .and_then(|text| text.trim().strip_prefix("limactl version "))
        .and_then(|version| Version::parse(version).ok())
        .context("Could not determine the Lima version from `limactl --version`; check your Lima installation")?;
    ensure!(
        version >= MIN_TEMPLATE_LIMA_VERSION,
        "Creating coop images requires Lima {MIN_TEMPLATE_LIMA_VERSION} or newer (found {version}). If you installed Lima with Homebrew, run `brew upgrade lima`; otherwise update your Lima installation."
    );
    Ok(version)
}

fn ensure_ssh_key(cfg: &CoopConfig, builder_lock: &FileLock) -> Result<()> {
    let key_path = cfg.ssh_key_path();
    if key_path.exists() {
        eprintln!("\n=> SSH key: already at {}", key_path.display());
        return Ok(());
    }

    eprintln!("\n=> Generating SSH key pair for VM access");
    let mut command = Command::new("ssh-keygen");
    builder_lock.inherit_in(&mut command);
    let status = command
        .args(["-t", "ed25519", "-f"])
        .arg(&key_path)
        .args(["-N", "", "-q"])
        .stdin(Stdio::null())
        .status()
        .context("Failed to generate SSH key")?;

    if !status.success() {
        bail!("ssh-keygen failed");
    }

    eprintln!("  Key: {}", key_path.display());
    Ok(())
}

#[cfg(test)]
fn image_recipe_hash(
    cfg: &CoopConfig,
    profiles: &[ProfileDef],
    guest_user: &GuestUser,
) -> Sha256Hash {
    image_recipe_hash_for_agents(cfg, profiles, guest_user, &AgentSet::default())
}

fn image_recipe_hash_for_agents(
    cfg: &CoopConfig,
    profiles: &[ProfileDef],
    guest_user: &GuestUser,
    agents: &AgentSet,
) -> Sha256Hash {
    let pubkey_path = cfg.ssh_key_path().with_extension("pub");
    let pubkey = read_public_key(&pubkey_path).unwrap_or_default();
    let script = compose_provision_script_for_agents(pubkey.trim(), profiles, guest_user, agents);
    Sha256Hash::of(format!(
        "{UBUNTU_ARM64_IMAGE}\n{UBUNTU_AMD64_IMAGE}\n{script}"
    ))
}

fn read_public_key(path: &Path) -> Result<String> {
    let dir = PrivateDir::open_existing(path.parent().context("Public key has no parent")?)?;
    let mut file =
        dir.open_regular_with_mode(path.file_name().context("Public key has no name")?, 0o644)?;
    let mut content = String::new();
    file.read_to_string(&mut content)?;
    Ok(content)
}

/// Returns `true` if the golden image needs rebuilding.
///
/// A rebuild is needed when the config file is missing (orphaned
/// image), the source image or provision script has changed, the persisted
/// guest user differs from the requested one, or the baked marketplace/plugin
/// lists have changed.
#[cfg(test)]
fn needs_rebuild(
    cfg: &CoopConfig,
    image: &ImageName,
    profiles: &[ProfileDef],
    guest_user: &GuestUser,
) -> bool {
    needs_rebuild_for_agents(cfg, image, profiles, guest_user, &AgentSet::default())
}

fn needs_rebuild_for_agents(
    cfg: &CoopConfig,
    image: &ImageName,
    profiles: &[ProfileDef],
    guest_user: &GuestUser,
    agents: &AgentSet,
) -> bool {
    let current_hash = image_recipe_hash_for_agents(cfg, profiles, guest_user, agents);
    let Ok(existing) = TemplateConfig::load_for(cfg, image) else {
        tracing::info!("Template config missing — treating golden image as stale");
        return true;
    };

    if existing.install_script_hash != current_hash || &existing.agents != agents {
        return true;
    }

    if &existing.guest_user != guest_user {
        tracing::info!(
            "Guest user changed ({} -> {guest_user}) — rebuilding",
            existing.guest_user
        );
        return true;
    }

    let (wanted_m, wanted_p) = if agents.contains(AgentId::Claude) {
        crate::guest::collect_baked_lists(cfg, profiles)
    } else {
        (Vec::new(), Vec::new())
    };
    let (wanted_cm, wanted_cp) = if agents.contains(AgentId::Codex) {
        crate::guest::collect_codex_baked_lists(cfg)
    } else {
        (Vec::new(), Vec::new())
    };
    let (wanted_gm, wanted_gp) = if agents.contains(AgentId::Grok) {
        crate::guest::collect_grok_baked_lists(cfg)
    } else {
        (Vec::new(), Vec::new())
    };
    existing.marketplaces != wanted_m
        || existing.plugins != wanted_p
        || existing.codex_marketplaces != wanted_cm
        || existing.codex_plugins != wanted_cp
        || existing.grok_marketplaces != wanted_gm
        || existing.grok_plugins != wanted_gp
}

fn build_golden_image(
    cfg: &CoopConfig,
    image: &ImageName,
    profiles: &[ProfileDef],
    guest_user: &GuestUser,
    agents: &AgentSet,
    builder_timeout: Option<Duration>,
    builder: &BuilderContext,
) -> Result<()> {
    eprintln!(
        "\n=> Building golden VM image \
         (this takes a few minutes on first run)"
    );

    let pubkey_path = cfg.ssh_key_path().with_extension("pub");
    let pubkey = read_public_key(&pubkey_path)
        .with_context(|| format!("Failed to read SSH public key at {}", pubkey_path.display()))?;

    remove_prior_builder_if_needed(builder)?;

    // Clean up leftover staging image from a previous failed build
    let base_img = cfg.lima_base_path(image);
    let staging = base_img.with_extension("img.new");
    let image_dir = PrivateDir::create(base_img.parent().context("Base image has no parent")?)?;
    let staging_name = staging.file_name().context("Staging image has no name")?;
    if staging.exists()
        && let Err(e) = image_dir.remove_child(staging_name)
    {
        tracing::debug!("Failed to remove stale staging image (non-fatal): {e}");
    }

    // Generate builder template with full provisioning
    let builder_template = cfg.data_dir.join("lima-builder.yaml");
    let data_dir = PrivateDir::open_existing(&cfg.data_dir)?;
    let builder_template_name = builder_template
        .file_name()
        .context("Builder template has no name")?;
    write_builder_template(
        &data_dir,
        &builder_template,
        cfg,
        pubkey.trim(),
        profiles,
        guest_user,
        agents,
    )?;

    report_builder_inputs(profiles);

    // Build to staging path — old image is never touched
    let result = run_builder_vm(
        cfg,
        profiles,
        &BuilderRunPaths {
            output: &staging,
            template: &builder_template,
        },
        guest_user,
        agents,
        builder_timeout,
        builder,
    );

    cleanup_builder(&data_dir, builder_template_name, builder);

    let baked = match result {
        Ok(lists) => lists,
        Err(e) => {
            // Clean up failed staging image
            if let Err(rm_err) = image_dir.remove_child(staging_name) {
                tracing::debug!("Failed to remove staging image (non-fatal): {rm_err}");
            }
            return Err(e);
        }
    };

    // Keep consumers from using a replaced disk until its metadata is published.
    publish_lima_disk(cfg, image, || {
        image_dir
            .rename_child(
                staging_name,
                base_img.file_name().context("Base image has no name")?,
            )
            .with_context(|| {
                format!(
                    "Failed to swap staging image {} -> {}",
                    staging.display(),
                    base_img.display()
                )
            })
    })?;

    #[expect(clippy::cast_precision_loss, reason = "file size fits in f64")]
    let size_gib = image_dir
        .open_regular(base_img.file_name().context("Base image has no name")?)
        .and_then(|file| file.metadata().map_err(Into::into))
        .map(|m| m.len() as f64 / crate::config::GIB_BYTES as f64)
        .unwrap_or(0.0);
    eprintln!("  Golden image: {} ({size_gib:.1} GiB)", base_img.display());

    // Write template config only after image swap succeeds
    let template_config = TemplateConfig {
        version: TEMPLATE_VERSION,
        agents: agents.clone(),
        created: utc_timestamp(),
        install_script_hash: image_recipe_hash_for_agents(cfg, profiles, guest_user, agents),
        profiles: profiles.iter().map(|p| p.name.clone()).collect(),
        extra_packages: Vec::new(),
        post_install_hash: None,
        marketplaces: baked.marketplaces,
        plugins: baked.plugins,
        codex_marketplaces: baked.codex_marketplaces,
        codex_plugins: baked.codex_plugins,
        grok_marketplaces: baked.grok_marketplaces,
        grok_plugins: baked.grok_plugins,
        guest_user: guest_user.clone(),
        capabilities: std::collections::BTreeSet::new(),
    };
    template_config.save_for(cfg, image)?;

    Ok(())
}

fn publish_lima_disk(
    cfg: &CoopConfig,
    image: &ImageName,
    swap: impl FnOnce() -> Result<()>,
) -> Result<()> {
    crate::setup::begin_image_publication(cfg, image)?;
    swap()
}

fn report_builder_inputs(profiles: &[ProfileDef]) {
    if !profiles.is_empty() {
        let names: Vec<&str> = profiles.iter().map(|p| p.name.as_str()).collect();
        eprintln!("  Profiles: {}", names.join(", "));
    }
}

fn cleanup_builder(data_dir: &PrivateDir, template_name: &OsStr, builder: &BuilderContext) {
    eprintln!("  Cleaning up builder VM...");
    match builder
        .command()
        .and_then(|mut command| command.args(["delete", "--force", &builder.name]).status())
    {
        Ok(status) if status.success() => {}
        Ok(status) => tracing::warn!("Failed to delete builder VM (non-fatal): exit {status}"),
        Err(error) => tracing::warn!("Failed to delete builder VM (non-fatal): {error}"),
    }
    if let Err(error) = data_dir.remove_child(template_name) {
        tracing::debug!("Failed to remove builder template (non-fatal): {error}");
    }
}

/// A prior interrupted build may leave this installation's builder VM. Lima
/// 2.1+ accepts deletion of an absent instance, so require successful removal
/// before reusing the same name.
fn remove_prior_builder(builder: &BuilderContext) -> Result<()> {
    let status = builder
        .command()?
        .args(["delete", "--force", &builder.name])
        .status()
        .context("Failed to run limactl delete for prior builder")?;
    if !status.success() {
        bail!(
            "Failed to delete prior Lima image builder '{}'; retry setup after fixing Lima state",
            builder.name
        );
    }
    Ok(())
}

fn remove_prior_builder_if_needed(builder: &BuilderContext) -> Result<()> {
    match builder.registration {
        BuilderRegistration::New => Ok(()),
        BuilderRegistration::Existing => remove_prior_builder(builder),
    }
}

fn write_builder_template(
    dir: &PrivateDir,
    path: &Path,
    cfg: &CoopConfig,
    pubkey: &str,
    profiles: &[ProfileDef],
    guest_user: &GuestUser,
    agents: &AgentSet,
) -> Result<()> {
    let script = compose_provision_script_for_agents(pubkey, profiles, guest_user, agents);
    let yaml = compose_template_yaml(cfg, &script)?;
    dir.write_atomic_private(
        path.file_name().context("Builder template has no name")?,
        yaml.as_bytes(),
        0o600,
    )
    .with_context(|| format!("Failed to write builder template at {}", path.display()))
}

struct BuilderRunPaths<'a> {
    output: &'a Path,
    template: &'a Path,
}

/// Start the builder VM, install marketplaces/plugins, clean
/// cloud-init, stop it, and extract the disk image to the output path.
fn run_builder_vm(
    cfg: &CoopConfig,
    profiles: &[ProfileDef],
    paths: &BuilderRunPaths<'_>,
    guest_user: &GuestUser,
    agents: &AgentSet,
    builder_timeout: Option<Duration>,
    builder: &BuilderContext,
) -> Result<BakedLists> {
    eprintln!("  Starting builder VM and installing packages...");
    check_writable_mounts_at(cfg, &[], &lima_home()?)?;
    let mut command = builder.start_command()?;
    if let Some(timeout) = builder_timeout {
        command
            .arg("--timeout")
            .arg(crate::format_duration(timeout));
    }
    let status = command
        .arg(paths.template)
        .arg(format!("--name={}", builder.name))
        .status()
        .context("Failed to run limactl start for builder")?;

    seal_instance_storage(&lima_home()?.join(&builder.name))?;
    if !status.success() {
        dump_builder_logs(builder);
        bail!("Failed to build golden image — limactl start failed.");
    }

    // limactl start returns exit 0 even when the provision script
    // fails — it only waits for SSH, not cloud-init completion.
    // Verify cloud-init finished successfully before proceeding.
    verify_cloud_init_status(builder_timeout, builder)?;

    // Verify critical binaries are installed before extracting the
    // image. Cloud-init can report "done" even if individual install
    // steps failed silently (e.g. network timeout during download).
    verify_builder_binaries(guest_user, agents, builder)?;

    // Install marketplaces and plugins into the builder VM so they're
    // baked into the golden image. Runs after binary verification
    // (confirms claude CLI is installed) and before cloud-init clean.
    let baked = install_builder_plugins(cfg, profiles, guest_user, agents, builder)?;

    // Clean cloud-init state so it re-runs on new instances
    eprintln!("  Preparing image for reuse...");
    let ci_status = builder
        .command()?
        .args([
            "shell",
            &builder.name,
            "--",
            "sudo",
            "cloud-init",
            "clean",
            "--logs",
        ])
        .status()
        .context("Failed to run cloud-init clean in builder")?;

    if !ci_status.success() {
        bail!(
            "cloud-init clean failed in builder VM — \
             golden image may not be reusable"
        );
    }

    // Stop the builder VM
    eprintln!("  Stopping builder VM...");
    let status = builder
        .command()?
        .args(["stop", &builder.name])
        .status()
        .context("Failed to stop builder VM")?;

    if !status.success() {
        bail!("Failed to stop builder VM");
    }

    // Extract the disk image.
    // Lima v2.1.0 renamed "diffdisk" to "disk"; try new name first.
    eprintln!("  Extracting disk image...");
    let lima_dir = lima_home()?.join(&builder.name);
    let lima_dir_handle = PrivateDir::open_existing(&lima_dir)?;
    let disk_name = disk_name_at(&lima_dir_handle, &lima_dir)?;
    let src_disk = lima_dir.join(disk_name);
    let source = lima_dir_handle.open_regular(disk_name).with_context(|| {
        format!(
            "Builder disk not found at {}. Lima may use a different disk layout.",
            src_disk.display()
        )
    })?;
    let output_dir = PrivateDir::create(
        paths
            .output
            .parent()
            .context("Output image has no parent")?,
    )?;
    output_dir
        .copy_atomic_sparse(
            paths
                .output
                .file_name()
                .context("Output image has no name")?,
            &source,
            0o600,
        )
        .with_context(|| {
            format!(
                "Failed to copy disk from {} to {}",
                src_disk.display(),
                paths.output.display(),
            )
        })?;
    Ok(baked)
}

/// Get an SSH target for the builder VM.
fn builder_ssh_target(
    cfg: &CoopConfig,
    guest_user: &GuestUser,
    builder: &BuilderContext,
) -> Result<SshTarget> {
    let info = limactl_list_entry(&builder.name)?;
    let port = info["sshLocalPort"]
        .as_u64()
        .context("Builder VM has no sshLocalPort")?;
    let port = u16::try_from(port).context("SSH port out of range")?;
    let port = std::num::NonZeroU16::new(port).context("Builder SSH port is 0")?;
    Ok(SshTarget::tcp(
        Hostname::new("127.0.0.1")?,
        port,
        SshUser::new(guest_user.as_str())?,
        std::path::absolute(cfg.ssh_key_path())?,
        cfg.ssh.host_tools.clone(),
    ))
}

/// Marketplace/plugin lists baked into a golden image, recorded in
/// `TemplateConfig` for staleness detection and the `FirstBoot` install delta.
struct BakedLists {
    marketplaces: Vec<String>,
    plugins: Vec<String>,
    codex_marketplaces: Vec<String>,
    codex_plugins: Vec<String>,
    grok_marketplaces: Vec<String>,
    grok_plugins: Vec<String>,
}

impl BakedLists {
    fn is_empty(&self) -> bool {
        self.marketplaces.is_empty()
            && self.plugins.is_empty()
            && self.codex_marketplaces.is_empty()
            && self.codex_plugins.is_empty()
            && self.grok_marketplaces.is_empty()
            && self.grok_plugins.is_empty()
    }
}

/// Install Claude, Codex, and Grok Build marketplaces and plugins in the
/// builder VM via SSH. Returns the lists that were installed (for
/// recording in `TemplateConfig`).
fn install_builder_plugins(
    cfg: &CoopConfig,
    profiles: &[ProfileDef],
    guest_user: &GuestUser,
    agents: &AgentSet,
    builder: &BuilderContext,
) -> Result<BakedLists> {
    let (marketplaces, plugins) = if agents.contains(AgentId::Claude) {
        crate::guest::collect_baked_lists(cfg, profiles)
    } else {
        (Vec::new(), Vec::new())
    };
    let (codex_marketplaces, codex_plugins) = if agents.contains(AgentId::Codex) {
        crate::guest::collect_codex_baked_lists(cfg)
    } else {
        (Vec::new(), Vec::new())
    };
    let (grok_marketplaces, grok_plugins) = if agents.contains(AgentId::Grok) {
        crate::guest::collect_grok_baked_lists(cfg)
    } else {
        (Vec::new(), Vec::new())
    };
    let baked = BakedLists {
        marketplaces,
        plugins,
        codex_marketplaces,
        codex_plugins,
        grok_marketplaces,
        grok_plugins,
    };

    if baked.is_empty() {
        return Ok(baked);
    }

    eprintln!("  Installing marketplaces and plugins...");
    let target = builder_ssh_target(cfg, guest_user, builder)?;

    // Minimal env forwarding: GITHUB_TOKEN for private repo access
    let mut env = crate::backend::EnvForward::default();
    if let Ok(token) = std::env::var("GITHUB_TOKEN") {
        env.set("GITHUB_TOKEN", token)?;
    }

    let session = crate::backend::SshSession { target, env };
    let claude_bin = guest_user.claude_bin();

    if !baked.marketplaces.is_empty() {
        crate::backend::install_marketplaces(&session, &claude_bin, &baked.marketplaces)?;
    }
    if !baked.plugins.is_empty() {
        crate::backend::install_plugins(&session, &claude_bin, &baked.plugins)?;
    }

    let codex_bin = crate::guest::codex_bin();
    if !baked.codex_marketplaces.is_empty() {
        crate::backend::install_codex_marketplaces(
            &session,
            &codex_bin,
            &baked.codex_marketplaces,
        )?;
    }
    if !baked.codex_plugins.is_empty() {
        crate::backend::install_codex_plugins(&session, &codex_bin, &baked.codex_plugins)?;
    }

    let grok_bin = guest_user.grok_bin();
    if !baked.grok_marketplaces.is_empty() {
        crate::backend::install_grok_marketplaces(&session, &grok_bin, &baked.grok_marketplaces)?;
    }
    if !baked.grok_plugins.is_empty() {
        crate::backend::install_grok_plugins(&session, &grok_bin, &baked.grok_plugins)?;
    }

    Ok(baked)
}

/// Dump diagnostic logs from the builder VM when `limactl start` fails.
///
/// Tries two sources: the Lima serial log on the host filesystem,
/// and (if SSH is still reachable) cloud-init-output.log inside the guest.
fn dump_builder_logs(builder: &BuilderContext) {
    eprintln!("\n  --- Builder VM diagnostic logs ---");

    // 1. Host-side: Lima serial log
    if let Ok(lima_home) = lima_home() {
        let serial = lima_home.join(&builder.name).join("serial.log");
        let content = PrivateDir::open_existing(&lima_home.join(&builder.name))
            .and_then(|dir| dir.read_to_string(OsStr::new("serial.log")));
        if let Ok(content) = content {
            let lines: Vec<&str> = content.lines().collect();
            let tail: Vec<&str> = lines
                .iter()
                .rev()
                .take(60)
                .copied()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            eprintln!(
                "\n  Last 60 lines of {}:\n{}",
                serial.display(),
                tail.join("\n")
            );
        }
    }

    // 2. Guest-side: try to grab cloud-init-output.log via SSH
    if let Ok(output) = builder.command().and_then(|mut command| {
        command
            .args([
                "shell",
                &builder.name,
                "--",
                "sudo",
                "tail",
                "-n",
                "40",
                "/var/log/cloud-init-output.log",
            ])
            .output()
    }) {
        let log = String::from_utf8_lossy(&output.stdout);
        if !log.trim().is_empty() {
            eprintln!(
                "\n  Last 40 lines of cloud-init-output.log:\n{}",
                log.trim()
            );
        }
    }

    eprintln!("  --- End diagnostic logs ---\n");
}

/// Verify cloud-init completed without errors in the builder VM.
///
/// `limactl start` returns exit 0 as soon as SSH is reachable, even
/// if the provision script failed. `cloud-init status --wait` blocks
/// until cloud-init finishes and returns exit 1 on error.
fn verify_cloud_init_status(
    builder_timeout: Option<Duration>,
    builder: &BuilderContext,
) -> Result<()> {
    eprintln!("  Verifying provision script completed...");
    let mut args = vec!["shell".to_string(), builder.name.clone(), "--".to_string()];
    if let Some(timeout) = builder_timeout {
        args.push("timeout".to_string());
        args.push(crate::format_duration(timeout));
    }
    args.extend([
        "cloud-init".to_string(),
        "status".to_string(),
        "--wait".to_string(),
    ]);

    let output = builder
        .command()?
        .args(args)
        .output()
        .context("Failed to check cloud-init status in builder VM")?;

    let stdout = String::from_utf8_lossy(&output.stdout);

    let status = output.status.code();
    let cloud_init_result = if status == Some(124) {
        match builder_timeout {
            Some(timeout) => Err(anyhow::anyhow!(
                "Builder provisioning timed out after {}",
                crate::format_duration(timeout),
            )),
            None => check_cloud_init_output(status, &stdout),
        }
    } else {
        check_cloud_init_output(status, &stdout)
    };

    if let Err(e) = cloud_init_result {
        // Grab diagnostics from both cloud-init logs
        let grab_log = |path: &str| -> String {
            builder
                .command()
                .ok()
                .and_then(|mut command| {
                    command
                        .args([
                            "shell",
                            &builder.name,
                            "--",
                            "sudo",
                            "tail",
                            "-n",
                            "30",
                            path,
                        ])
                        .output()
                        .ok()
                })
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                .unwrap_or_default()
        };

        let output_log = grab_log("/var/log/cloud-init-output.log");
        let main_log = grab_log("/var/log/cloud-init.log");

        let log_section = if output_log.trim().is_empty() {
            format!(
                "(/var/log/cloud-init-output.log is empty)\n\n\
                 Last 30 lines of /var/log/cloud-init.log:\n{}",
                main_log.trim()
            )
        } else {
            format!(
                "Last 30 lines of /var/log/cloud-init-output.log:\n{}",
                output_log.trim()
            )
        };

        bail!("{e}\n\n{log_section}");
    }

    Ok(())
}

/// Check cloud-init status output to determine if provisioning succeeded.
///
/// Cloud-init 24.x exit codes:
///   0 — status: done (clean)
///   1 — status: error (fatal failure)
///   2 — status: done with recoverable errors (deprecation warnings, etc.)
///
/// Exit code 2 ("degraded done") is acceptable — Lima's cloud-config
/// triggers deprecation warnings (e.g., `ssh-authorized-keys` vs
/// `ssh_authorized_keys`) that don't affect provisioning.
fn check_cloud_init_output(exit_code: Option<i32>, stdout: &str) -> Result<()> {
    // Always fail if stdout explicitly reports an error status
    if stdout.contains("status: error") {
        bail!(
            "Provision script failed in builder VM.\n\
             cloud-init status: {}",
            stdout.trim(),
        );
    }
    // Accept exit 0 (clean done) and exit 2 (degraded done)
    if let Some(0 | 2) = exit_code {
        return Ok(());
    }
    // Also accept if stdout explicitly says "status: done" regardless
    // of exit code (defensive against future cloud-init changes)
    if stdout.contains("status: done") {
        return Ok(());
    }
    bail!(
        "Provision script failed in builder VM.\n\
         cloud-init status: {}",
        stdout.trim(),
    );
}

/// Verify that critical binaries are installed in the builder VM.
///
/// Runs after cloud-init completes but before extracting the disk
/// image. Catches silent install failures (e.g. network timeouts)
/// that cloud-init doesn't flag as errors.
fn verify_builder_binaries(
    guest_user: &GuestUser,
    agents: &AgentSet,
    builder: &BuilderContext,
) -> Result<()> {
    crate::guest::verify_required_binaries_for_agents(
        guest_user,
        agents,
        "provision script",
        |path| {
            Ok(builder
                .command()?
                .args([
                    "shell",
                    &builder.name,
                    "--",
                    "bash",
                    "-c",
                    &format!("test -x {path}"),
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success()))
        },
        || builder_log_tail(builder),
    )
}

/// Tail of the builder's cloud-init log, formatted as a trailing section for
/// the missing-binaries error. Empty when the log is unavailable or blank.
fn builder_log_tail(builder: &BuilderContext) -> String {
    let log_tail = builder
        .command()
        .ok()
        .and_then(|mut command| {
            command
                .args([
                    "shell",
                    &builder.name,
                    "--",
                    "sudo",
                    "tail",
                    "-n",
                    "50",
                    "/var/log/cloud-init-output.log",
                ])
                .output()
                .ok()
        })
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();

    if log_tail.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\n\nLast 50 lines of cloud-init-output.log:\n{}",
            log_tail.trim()
        )
    }
}

fn generate_start_template(cfg: &CoopConfig, image: &ImageName) -> Result<()> {
    eprintln!("\n=> Generating fast-start template");

    let base_img = cfg.lima_base_path(image);
    let image_dir =
        PrivateDir::open_existing(base_img.parent().context("Golden image has no parent")?)?;
    let _base_file = image_dir
        .open_regular(base_img.file_name().context("Golden image has no name")?)
        .context("Golden image not found or invalid — run setup first")?;
    // The containing directory has been checked and the opened image cannot
    // be a symlink. Keep the durable path for Lima, which reopens it itself.
    let base_img = if base_img.is_absolute() {
        base_img
    } else {
        std::env::current_dir()?.join(base_img)
    };

    let arch = if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        "x86_64"
    };

    let image_path = base_img
        .to_str()
        .context("Golden image path is not valid UTF-8")?;
    let image_path = serde_json::to_string(image_path)?;
    let yaml = format!(
        r#"# Generated by coop — do not edit manually
vmType: "vz"
rosetta:
  enabled: true
  binfmt: true

images:
- location: {image_path}
  arch: "{arch}"

cpus: {vcpus}
memory: "{mem_gib}GiB"
disk: "{disk_gib}GiB"

mountType: "virtiofs"
mounts: []

containerd:
  system: false
  user: false

param:
  internal_netplanOptional: "true"

video:
  display: "none"
"#,
        image_path = image_path,
        arch = arch,
        vcpus = cfg.vm.vcpu_count,
        mem_gib = cfg.vm.mem_size_mib.get().as_gib_f64(),
        disk_gib = cfg.vm.template_size_gib,
    );

    let template_path = cfg.lima_template_path(image);
    let template_dir =
        PrivateDir::create(template_path.parent().context("Template has no parent")?)?;
    template_dir
        .write_atomic_private(
            template_path.file_name().context("Template has no name")?,
            yaml.as_bytes(),
            0o600,
        )
        .with_context(|| format!("Failed to write {}", template_path.display()))?;

    eprintln!("  Template: {}", template_path.display());
    Ok(())
}

/// Replace `mounts: []` in a Lima YAML template with writable virtiofs
/// mount entries. Returns the modified YAML string.
fn inject_mounts(yaml: &str, mounts: &[crate::config::Mount]) -> Result<String> {
    use std::fmt::Write;
    let mut mount_yaml = String::from("mounts:\n");
    for m in mounts {
        let host = m
            .host_path
            .to_str()
            .context("Mount host path is not valid UTF-8")?;
        let host = serde_json::to_string(host)?;
        let guest = serde_json::to_string(m.guest_path.as_ref())?;
        let _ = write!(
            mount_yaml,
            "- location: {host}\n  mountPoint: {guest}\n  writable: true\n",
        );
    }
    Ok(yaml.replace("mounts: []", mount_yaml.trim_end()))
}

fn compose_template_yaml(cfg: &CoopConfig, provision_script: &str) -> Result<String> {
    // Normalize Windows line endings for guest shell compatibility.
    let provision_script = provision_script.replace("\r\n", "\n");
    // Reject YAML's other line-break code points as defense in depth.
    if let Some(line_break) = provision_script
        .chars()
        .find(|character| matches!(character, '\r' | '\u{0085}' | '\u{2028}' | '\u{2029}'))
    {
        bail!(
            "Provision script contains unsupported YAML line-break character U+{:04X}",
            u32::from(line_break)
        );
    }

    let template = serde_json::json!({
        "vmType": "vz",
        "rosetta": { "enabled": true, "binfmt": true },
        "images": [
            {
                "location": UBUNTU_ARM64_IMAGE,
                "arch": "aarch64",
            },
            {
                "location": UBUNTU_AMD64_IMAGE,
                "arch": "x86_64",
            },
        ],
        "cpus": cfg.vm.vcpu_count.get(),
        "memory": format!("{}GiB", cfg.vm.mem_size_mib.get().as_gib_f64()),
        "disk": format!("{}GiB", cfg.vm.template_size_gib),
        "mountType": "virtiofs",
        "mounts": [],
        "containerd": { "system": false, "user": false },
        "param": { "internal_netplanOptional": "true" },
        "provision": [{ "mode": "system", "script": provision_script }],
    });
    let yaml = serde_saphyr::to_string(&template).context("Failed to serialize Lima template")?;
    Ok(format!(
        "# Generated by coop — do not edit manually\n{yaml}"
    ))
}

#[cfg(test)]
fn compose_provision_script(
    ssh_pubkey: &str,
    profiles: &[ProfileDef],
    guest_user: &GuestUser,
) -> String {
    compose_provision_script_for_agents(ssh_pubkey, profiles, guest_user, &AgentSet::default())
}

fn compose_provision_script_for_agents(
    ssh_pubkey: &str,
    profiles: &[ProfileDef],
    guest_user: &GuestUser,
    agents: &AgentSet,
) -> String {
    let mut s = String::with_capacity(8192);

    // Preamble
    s.push_str("#!/bin/bash\n");
    s.push_str("set -euo pipefail\n");
    s.push_str("export DEBIAN_FRONTEND=noninteractive\n");
    s.push_str("export DPKG_OPTIONS='--force-confnew'\n");
    s.push_str("APT_OPTS=(-o Dpkg::Options::=--force-confnew)\n\n");

    // Add all third-party repos first (curl/gpg available on cloud image)
    s.push_str(SCRIPT_GH_REPO);
    s.push('\n');
    s.push_str(SCRIPT_DOCKER_REPO);
    s.push('\n');

    // Collect packages/scripts from already-resolved profiles
    let profile_apt: Vec<&str> = profiles
        .iter()
        .flat_map(|d| d.apt_packages.iter().map(String::as_str))
        .collect();
    let pre_scripts: Vec<&str> = profiles
        .iter()
        .filter_map(|d| d.pre_install.as_deref())
        .collect();
    let post_scripts: Vec<&str> = profiles
        .iter()
        .filter_map(|d| d.post_install.as_deref())
        .collect();

    // Profile pre-scripts (may add repos, e.g. NodeSource)
    for pre in &pre_scripts {
        s.push('\n');
        s.push_str(pre);
        if !pre.ends_with('\n') {
            s.push('\n');
        }
    }

    // Single apt-get update covering all repos
    s.push_str("\necho '  [guest] Updating package lists...'\n");
    s.push_str("apt-get update -qq\n\n");

    // Combine all packages into a single install
    let all_packages: Vec<&str> = crate::guest::base_packages_for_agents(agents)
        .iter()
        .chain(GH_PACKAGES)
        .chain(DOCKER_PACKAGES)
        .copied()
        .chain(profile_apt.iter().copied())
        .collect();

    s.push_str("echo '  [guest] Installing all packages...'\n");
    s.push_str(
        "apt-get install -y -qq \"${APT_OPTS[@]}\" \
         --no-install-recommends \\\n    ",
    );
    s.push_str(&all_packages.join(" "));
    s.push_str(" < /dev/null\n");

    // Profile post-install scripts
    for post in &post_scripts {
        s.push('\n');
        s.push_str(post);
        if !post.ends_with('\n') {
            s.push('\n');
        }
    }

    // Guest configuration sets the user before selected installers run.
    s.push_str(&compose_lima_guest_config(ssh_pubkey, guest_user, agents));
    // Claude Code (direct binary download, runs as root, chowns to claude)
    if agents.contains(AgentId::Claude) {
        s.push_str(SCRIPT_CLAUDE_CODE);
        s.push('\n');
    }

    // Codex CLI (native per-user package with a system compatibility link)
    if agents.contains(AgentId::Codex) {
        s.push_str(SCRIPT_CODEX);
        s.push('\n');
        s.push_str(SCRIPT_CODEX_ACCOUNT);
        s.push('\n');
    }

    // Grok Build (official installer, runs as the guest user)
    if agents.contains(AgentId::Grok) {
        s.push_str(SCRIPT_GROK);
        s.push('\n');
    }

    // Test hook: inject a provision failure to exercise error detection.
    // Only activates when COOP_TEST_INJECT_PROVISION_FAILURE is set.
    if std::env::var("COOP_TEST_INJECT_PROVISION_FAILURE").is_ok() {
        s.push_str("\necho '  [guest] INJECTED FAILURE FOR TESTING'\n");
        s.push_str("exit 1\n");
    }

    // Cleanup
    s.push_str("\necho '  [guest] Cleaning up...'\n");
    s.push_str("apt-get clean\n");
    s.push_str("rm -rf /var/lib/apt/lists/* /tmp/* /var/tmp/*\n");
    s.push_str("\necho '  [guest] Provisioning complete'\n");

    s
}

#[expect(
    clippy::too_many_lines,
    reason = "generated guest provisioning shell is kept contiguous for audit"
)]
fn compose_lima_guest_config(
    ssh_pubkey: &str,
    guest_user: &GuestUser,
    agents: &AgentSet,
) -> String {
    // GuestUser::new validated the name against POSIX-portable chars, so
    // it's safe to interpolate into the shell script body and a single-
    // quoted export at the top of the recipe.
    let user = guest_user.as_str();
    let home = guest_user.home();
    let has_claude = u8::from(agents.contains(AgentId::Claude));
    let has_codex = u8::from(agents.contains(AgentId::Codex));
    let has_grok = u8::from(agents.contains(AgentId::Grok));
    format!(
        r#"
export GUEST_USER='{user}'
COOP_HAS_CLAUDE={has_claude}
COOP_HAS_CODEX={has_codex}
COOP_HAS_GROK={has_grok}

echo "  [guest] Ensuring {user} user exists (uid 1000)..."
if id "{user}" &>/dev/null; then
    usermod -aG sudo,docker "{user}"
else
    # Remove any other user occupying uid 1000 (e.g. Lima's host-mirror user
    # or the cloud-init `ubuntu` user) so our configured guest user takes
    # over uid 1000 cleanly.
    EXISTING=$(getent passwd 1000 | cut -d: -f1) || true
    if [[ -n "$EXISTING" ]]; then
        userdel "$EXISTING"
    fi
    useradd -m -s /bin/bash --uid 1000 -G sudo,docker "{user}"
fi
echo "{user} ALL=(ALL) NOPASSWD:ALL" > "/etc/sudoers.d/{user}"
chmod 440 "/etc/sudoers.d/{user}"

echo "  [guest] Setting up home and SSH for {user} user..."
# Image skel files arrive as root; this is the guest user's home.
mkdir -p "{home}"
chown -R "{user}:{user}" "{home}"
chmod 755 "{home}"
install -d -o "{user}" -g "{user}" "{home}/.local"
install -d -o "{user}" -g "{user}" "{home}/.local/bin"
install -d -o "{user}" -g "{user}" "{home}/.local/share"
mkdir -p "{home}/.ssh"
echo '{ssh_pubkey}' > "{home}/.ssh/authorized_keys"
chown -R "{user}:{user}" "{home}/.ssh"
chmod 700 "{home}/.ssh"
chmod 600 "{home}/.ssh/authorized_keys"

echo "  [guest] Adding selected agent paths to /etc/environment PATH..."
# pam_env reads /etc/environment for every SSH session — login, non-login,
# and non-interactive (`ssh host cmd`) alike — so this is the one layer that
# reaches `coop claude` / `coop grok` (a remote command), their Bash-tool
# subshells, and VS Code remote sessions. The .profile/.bashrc appends did
# not: .profile is login-only and the .bashrc line sat below Ubuntu's
# non-interactive guard. pam_env does no variable expansion, so the home
# path is baked in literally.
#
# /etc/environment is system-wide, so this prepends the guest user's writable
# bin dirs to PATH for every account, including root. That's safe here:
# sudo keeps Ubuntu's default secure_path (we set no override), so it ignores
# those dirs, and the guest is a single-user dev VM where that user already
# has passwordless root — there is no privilege boundary to cross.
if [ "$COOP_HAS_GROK" = 1 ] && ! grep -q '^PATH="{home}/.grok/bin:' /etc/environment 2>/dev/null; then
    if grep -q '^PATH="{home}/.local/bin:' /etc/environment 2>/dev/null; then
        sed -i 's|^PATH="{home}/.local/bin:|PATH="{home}/.grok/bin:{home}/.local/bin:|' /etc/environment
    elif grep -q '^PATH="' /etc/environment 2>/dev/null; then
        sed -i 's|^PATH="|PATH="{home}/.grok/bin:{home}/.local/bin:|' /etc/environment
    else
        echo 'PATH="{home}/.grok/bin:{home}/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/usr/games:/usr/local/games"' >> /etc/environment
    fi
fi
if [ "$COOP_HAS_GROK" = 0 ] && ! grep -q '^PATH="{home}/.local/bin:' /etc/environment 2>/dev/null; then
    if grep -q '^PATH="' /etc/environment 2>/dev/null; then
        sed -i 's|^PATH="|PATH="{home}/.local/bin:|' /etc/environment
    else
        echo 'PATH="{home}/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/usr/games:/usr/local/games"' >> /etc/environment
    fi
fi

if [ "$COOP_HAS_CLAUDE" = 1 ]; then
echo '  [guest] Symlinking claude into system PATH...'
ln -sf "{home}/.local/bin/claude" /usr/local/bin/claude

echo '  [guest] Installing claude-yolo shortcut...'
cat > /usr/local/bin/claude-yolo <<'YOLOEOF'
#!/bin/bash
exec claude --dangerously-skip-permissions "$@"
YOLOEOF
chmod 755 /usr/local/bin/claude-yolo
fi

if [ "$COOP_HAS_GROK" = 1 ]; then
echo '  [guest] Symlinking grok into system PATH...'
ln -sf "{home}/.grok/bin/grok" /usr/local/bin/grok

echo '  [guest] Installing grok-yolo shortcut...'
cat > /usr/local/bin/grok-yolo <<'YOLOEOF'
#!/bin/bash
exec grok --always-approve --trust --cwd /workspace "$@"
YOLOEOF
chmod 755 /usr/local/bin/grok-yolo
fi

if [ "$COOP_HAS_CODEX" = 1 ]; then
echo '  [guest] Installing codex-yolo shortcut...'
cat > /usr/local/bin/codex-yolo <<'YOLOEOF'
#!/bin/bash
exec codex-account --dangerously-bypass-approvals-and-sandbox "$@"
YOLOEOF
chmod 755 /usr/local/bin/codex-yolo
fi

echo '  [guest] Preparing workspace directory...'
mkdir -p /workspace
chown "{user}:{user}" /workspace

# No iptables-legacy or NO_IPTABLES_RAW needed — Lima uses a full kernel with
# nftables and iptable_raw support. These workarounds are Firecracker-only
# (see scripts/guest/guest-config.sh and docs/platform-notes.md).

echo '  [guest] Enabling services...'
systemctl enable docker ssh

echo '  [guest] Configuring SSH daemon...'
sed -i 's/#PermitRootLogin.*/PermitRootLogin prohibit-password/' /etc/ssh/sshd_config
sed -i 's/#PubkeyAuthentication.*/PubkeyAuthentication yes/' /etc/ssh/sshd_config

echo '  [guest] Configuring SSH env forwarding...'
echo 'AcceptEnv *' >> /etc/ssh/sshd_config
"#
    )
}

// ── Fast start helpers ────────────────────────────────────────

/// Poll for SSH readiness with fast auth probing.
///
/// Lima's hostagent polls SSH every 10 seconds. By probing SSH
/// auth ourselves with sub-second intervals, we detect readiness
/// much sooner — typically saving 5–8 seconds.
///
/// Returns without waiting for `limactl start` to finish. The
/// hostagent is already running as a daemon; the CLI process is
/// just waiting to print "READY".
fn wait_for_lima_ssh(
    name: &InstanceName,
    child: &mut std::process::Child,
    cfg: &CoopConfig,
    timeout: Duration,
    guest_user: &GuestUser,
) -> Result<()> {
    let start = Instant::now();

    // Phase 1: Wait for the hostagent to assign an SSH port.
    let port = loop {
        if start.elapsed() >= timeout {
            bail!("Timeout waiting for Lima to assign SSH port");
        }
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                bail!("limactl start failed");
            }
            return Ok(());
        }
        if let Some(p) = get_lima_ssh_port(name) {
            break p;
        }
        std::thread::sleep(Duration::from_millis(200));
    };

    tracing::debug!("Lima SSH port: {port}");

    // Phase 2: SSH auth probe until sshd accepts connections.
    // TCP connects to Lima's proxy port immediately, but the guest
    // sshd isn't ready for several seconds. Auth probing detects
    // true readiness so the caller's wait_until_ready is instant.
    let target = SshTarget::tcp(
        Hostname::new("127.0.0.1")?,
        std::num::NonZeroU16::new(port).context("Lima assigned SSH port 0")?,
        SshUser::new(guest_user.as_str())?,
        std::path::absolute(cfg.ssh_key_path())?,
        cfg.ssh.host_tools.clone(),
    );
    let mut delay = Duration::from_millis(500);

    loop {
        if start.elapsed() >= timeout {
            bail!("Timeout waiting for SSH auth on port {port}");
        }
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                bail!("limactl start failed");
            }
            return Ok(());
        }
        if target.exec_ok(RemoteCommand::new().literal("true"))? {
            tracing::info!("SSH ready on port {port}");
            return Ok(());
        }
        std::thread::sleep(delay);
        delay = (delay * 2).min(Duration::from_secs(1));
    }
}

/// Get the SSH local port for a Lima instance by reading `ssh.config`.
///
/// Lima's hostagent writes `~/.lima/<name>/ssh.config` once it has
/// assigned an SSH port. Reading the file is much cheaper than forking
/// `limactl list --json` on every poll tick, so phase-1 of
/// [`wait_for_lima_ssh`] uses it as the readiness signal.
///
/// Returns `None` if the file is missing or has no usable `Port` line —
/// both signal "not ready yet" and the caller will retry.
fn get_lima_ssh_port(name: &InstanceName) -> Option<u16> {
    let config_dir = lima_home().ok()?.join(LimaVmName::from(name));
    let content = PrivateDir::open_existing(&config_dir)
        .ok()?
        .read_to_string(OsStr::new("ssh.config"))
        .ok()?;
    parse_ssh_config_port(&content)
}

/// Extract the `Port` directive from a Lima-generated `ssh.config`.
///
/// SSH config directive names are case-insensitive; Lima emits a single
/// indented `Port <N>` line under one `Host` block.
fn parse_ssh_config_port(content: &str) -> Option<u16> {
    for line in content.lines() {
        let mut parts = line.trim().splitn(2, char::is_whitespace);
        let Some(key) = parts.next() else { continue };
        if !key.eq_ignore_ascii_case("Port") {
            continue;
        }
        let Some(value) = parts.next() else { continue };
        if let Ok(port) = value.trim().parse::<u16>()
            && port > 0
        {
            return Some(port);
        }
    }
    None
}

/// Wait for a child process in a background thread to prevent zombies.
fn reap_in_background(child: std::process::Child) {
    std::thread::spawn(move || {
        let mut child = child;
        match child.wait() {
            Ok(s) if !s.success() => {
                tracing::debug!("Background limactl exited with: {s}");
            }
            Err(e) => tracing::debug!("Failed to reap limactl: {e}"),
            _ => {}
        }
    });
}

// ── Lima helpers ──────────────────────────────────────────────

/// Read a raw disk image's file size and convert to GiB (rounded up).
fn base_image_size_gib(file: &File) -> Result<GiB> {
    GiB::from_bytes_ceil(file.metadata()?.len())
}

fn choose_instance_disk_size(base: GiB, requested: Option<GiB>) -> GiB {
    requested.map_or(base, |size| size.max(base))
}

/// Extract the most useful error line(s) from Lima's stderr output.
///
/// Lima emits many info-level lines before the fatal error.  Pull out
/// lines containing "fatal" or "error" (case-insensitive) and extract
/// the `msg="..."` payload so the user sees the root cause.
fn extract_lima_error(stderr: &str) -> String {
    let messages: Vec<String> = stderr
        .lines()
        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            lower.contains("fatal") || lower.contains("level=error")
        })
        .map(|line| extract_logfmt_msg(line).unwrap_or_else(|| line.to_string()))
        .collect();

    if messages.is_empty() {
        return String::new();
    }

    format!("Lima: {}\n", messages.join("\n       "))
}

/// Pull the `msg="..."` value out of a Lima logfmt line.
fn extract_logfmt_msg(line: &str) -> Option<String> {
    let start = line.find("msg=\"")? + 5;
    let rest = &line[start..];
    // Find the closing quote, handling escaped quotes
    let mut chars = rest.chars();
    let mut msg = String::new();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                msg.push(next);
            }
        } else if ch == '"' {
            break;
        } else {
            msg.push(ch);
        }
    }
    Some(msg)
}

fn lima_name(inst: &Instance) -> LimaVmName {
    LimaVmName::from(&inst.name)
}

fn is_coop_lima_name(name: &OsStr, builder_name: Option<&str>) -> bool {
    builder_name.is_some_and(|builder| name == builder)
        || name.to_string_lossy().starts_with(DERIVED_NAME_PREFIX)
}

/// Restrict files created by Lima, including disks and transient builder state.
#[cfg_attr(
    test,
    expect(clippy::unnecessary_wraps, reason = "production resolves a host tool")
)]
fn private_limactl() -> io::Result<Command> {
    use std::os::unix::process::CommandExt as _;
    // Unit fixtures supply PATH shims; CLI tests exercise production lookup.
    #[cfg(test)]
    let mut command = Command::new("limactl");
    #[cfg(not(test))]
    let mut command = if let Some(search_path) = option_env!("COOP_NIX_LIMA_PATH") {
        packaged_limactl(search_path)
    } else {
        use crate::host_tool::{TrustedToolPolicy, resolve_host_tool};
        const SEARCH_PATH: &str =
            "/opt/homebrew/bin:/usr/local/bin:/opt/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
        let candidates: Vec<_> = SEARCH_PATH
            .split(':')
            .map(|dir| PathBuf::from(dir).join("limactl"))
            .collect();
        // Package-manager symlinks can point into Cellar or libexec trees.
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let policy = TrustedToolPolicy::new_with_owners(
            "/",
            [
                "/opt/homebrew",
                "/usr/local",
                "/opt/local",
                "/usr/bin",
                "/bin",
                "/usr/sbin",
                "/sbin",
            ]
            .map(PathBuf::from),
            [0, uid],
        );
        // macOS reserves GID 80 for admin; Homebrew uses admin-writable directories.
        #[cfg(target_os = "macos")]
        let policy = policy.with_trusted_writable_gid(80);
        let tool = resolve_host_tool("limactl", &candidates, &policy).map_err(io::Error::other)?;
        let mut command = Command::new(tool.launch_path());
        command.env("PATH", SEARCH_PATH);
        command
    };
    command.stdin(Stdio::null());
    // SAFETY: umask is async-signal-safe and only affects the child process.
    unsafe {
        command.pre_exec(|| {
            libc::umask(0o077);
            Ok(())
        });
    }
    Ok(command)
}

/// Nix embeds an immutable runtime closure at build time. Its first directory
/// contains Lima; the remaining directories provide its packaged helpers.
/// This never reads the caller's PATH or a runtime package override. Nix owns
/// the store's integrity, including its build-user-writable store directory;
/// the generic system-path ownership policy is not applied to that closure.
fn packaged_limactl(search_path: &str) -> Command {
    let bin = search_path
        .split_once(':')
        .map_or(search_path, |(bin, _)| bin);
    let mut command = Command::new(Path::new(bin).join("limactl"));
    command.env(
        "PATH",
        format!("{search_path}:/usr/bin:/bin:/usr/sbin:/sbin"),
    );
    command
}

/// Start Lima without any interactive or graphical UI.
///
/// The explicit video override also repairs existing instances whose persisted
/// `lima.yaml` enables a display, while the generated template keeps new
/// instances headless from creation.
fn headless_limactl_start() -> io::Result<Command> {
    let mut command = private_limactl()?;
    command.args(["start", "--tty=false", "--set", ".video.display=\"none\""]);
    Ok(command)
}

#[cfg(target_os = "macos")]
pub(crate) fn prepare_private_storage(cfg: &CoopConfig) -> Result<()> {
    let home = lima_home()?;
    let home_dir = PrivateDir::create(&home)?;
    let builder_name = match read_builder_id(cfg) {
        Ok(id) => id.as_ref().map(builder_name),
        Err(error) => {
            // Recovery commands still need to reach project VMs when builder
            // metadata is damaged. Boot preflight rejects the same error.
            tracing::warn!("Cannot inspect Lima builder identity: {error:#}");
            None
        }
    };
    for name in home_dir.entries()? {
        if !is_coop_lima_name(&name, builder_name.as_deref()) {
            continue;
        }
        let path = home.join(&name);
        crate::private_storage::report_migration_result(
            &path,
            &home_dir
                .child(&name)
                .and_then(|dir| seal_instance_contents(&dir, &path)),
        );
    }
    Ok(())
}

fn seal_instance_storage(directory: &Path) -> Result<()> {
    let dir = match PrivateDir::open_existing(directory) {
        Ok(dir) => dir,
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
        {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    seal_instance_contents(&dir, directory)
}

fn seal_instance_contents(dir: &PrivateDir, directory: &Path) -> Result<()> {
    for name in [
        disk_name_at(dir, directory)?,
        OsStr::new("basedisk"),
        OsStr::new("ssh.key"),
    ] {
        match dir.open_regular(name) {
            Ok(_) => {}
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn lima_home() -> Result<PathBuf> {
    // LIMA_HOME env var, or ~/.lima
    if let Some(home) = std::env::var_os("LIMA_HOME").filter(|home| !home.is_empty()) {
        return Ok(PathBuf::from(home));
    }
    let home = dirs::home_dir().context("Could not determine home directory")?;
    Ok(home.join(".lima"))
}

fn effective_lima_home(home: &Path) -> Result<PathBuf> {
    // Lima's filepath.Abs cleans the path before it resolves existing symlinks.
    let absolute = std::path::absolute(home).context("Cannot resolve Lima home path")?;
    let mut clean = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::ParentDir => {
                clean.pop();
            }
            std::path::Component::CurDir => {}
            other => clean.push(other.as_os_str()),
        }
    }
    match fs::canonicalize(&clean) {
        Ok(real) => Ok(real),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(clean),
        Err(error) => Err(error).context("Cannot resolve Lima home path"),
    }
}

fn lima_socket_path(home: &Path, name: &LimaVmName) -> PathBuf {
    home.join(name).join(LIMA_LONGEST_SOCK)
}

fn check_lima_socket_path_at(home: &Path, name: &LimaVmName) -> Result<()> {
    if lima_socket_path(home, name).as_os_str().len() >= LIMA_UNIX_PATH_MAX {
        bail!("Instance name is too long for Lima's socket path; shorten LIMA_HOME");
    }
    Ok(())
}

fn check_lima_socket_path(name: &LimaVmName) -> Result<()> {
    let home = effective_lima_home(&lima_home()?)?;
    check_lima_socket_path_at(&home, name)
}

pub(crate) fn max_instance_name_len_at(home: &Path) -> Result<usize> {
    let fixed = home
        .join(DERIVED_NAME_PREFIX)
        .join(LIMA_LONGEST_SOCK)
        .as_os_str()
        .len();
    let limit = (LIMA_UNIX_PATH_MAX - 1)
        .saturating_sub(fixed)
        .min(MAX_INSTANCE_NAME_LEN);
    if limit == 0 {
        bail!("LIMA_HOME is too long for an instance socket path; shorten LIMA_HOME");
    }
    Ok(limit)
}

#[cfg(target_os = "macos")]
pub(crate) fn max_instance_name_len() -> Result<usize> {
    let home = effective_lima_home(&lima_home()?)?;
    max_instance_name_len_at(&home)
}

/// Lima opens mount source paths by name during start. Inspect both the new
/// mount set and saved Lima specifications before allowing any guest to run.
/// A saved specification can be reused by start, resize, restore, or
/// reprovision without passing through `instance_template` again.
pub(crate) fn check_writable_mounts(
    cfg: &CoopConfig,
    requested: &[crate::config::Mount],
) -> Result<()> {
    // Keep guest startup fail-closed when this installation's builder state
    // cannot be read. The mount scan itself uses the shared Lima namespace.
    read_builder_id(cfg)?;
    check_writable_mounts_at(cfg, requested, &lima_home()?)
}

fn check_writable_mounts_at(
    cfg: &CoopConfig,
    requested: &[crate::config::Mount],
    control: &Path,
) -> Result<()> {
    let protected = protected_mount_paths(cfg, control)?;
    let mut sources = requested
        .iter()
        .map(|mount| check_mount_source(&mount.host_path, &protected))
        .collect::<Result<Vec<_>>>()?;
    sources.extend(check_saved_mounts(control, &protected)?);
    reject_overlapping_sources(&sources)
}

/// Reject an unsafe requested mount before lifecycle work begins. The saved
/// Lima specification is checked at the CLI boundary and again before boot.
pub(crate) fn check_requested_mounts(
    cfg: &CoopConfig,
    requested: &[crate::config::Mount],
) -> Result<()> {
    let control = lima_home()?;
    let protected = protected_mount_paths(cfg, &control)?;
    let sources = requested
        .iter()
        .map(|mount| check_mount_source(&mount.host_path, &protected))
        .collect::<Result<Vec<_>>>()?;
    reject_overlapping_sources(&sources)
}

fn protected_mount_paths(cfg: &CoopConfig, control: &Path) -> Result<Vec<(&'static str, PathBuf)>> {
    let config = cfg
        .loaded_from
        .as_deref()
        .map_or_else(CoopConfig::default_path, Path::to_path_buf);
    let default_data = CoopConfig::default().data_dir;
    protected_path_views([
        ("coop data and secret state", cfg.data_dir.as_ref()),
        ("default coop data", default_data.as_ref()),
        ("effective config", config.as_path()),
        ("Lima control state", control),
    ])
}

fn protected_path_views<const N: usize>(
    paths: [(&'static str, &Path); N],
) -> Result<Vec<(&'static str, PathBuf)>> {
    let mut views = Vec::with_capacity(N * 2);
    for (kind, path) in paths {
        views.push((kind, std::path::absolute(path)?));
        views.push((kind, resolved_host_path(path)?));
    }
    Ok(views)
}

fn reject_overlapping_sources(sources: &[WritableHostMount]) -> Result<()> {
    for (index, source) in sources.iter().enumerate() {
        for other in sources.iter().skip(index + 1) {
            if source.requested == other.requested && source.resolved == other.resolved {
                continue;
            }
            for left in [&source.requested, &source.resolved] {
                for right in [&other.requested, &other.resolved] {
                    if left.starts_with(right) || right.starts_with(left) {
                        bail!(
                            "Writable Lima mounts overlap at a host source path that a guest can replace. Narrow the mounts before retrying"
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug)]
struct WritableHostMount {
    requested: PathBuf,
    resolved: PathBuf,
}

fn check_saved_mounts(
    control: &Path,
    protected: &[(&str, PathBuf)],
) -> Result<Vec<WritableHostMount>> {
    let mut sources = Vec::new();
    let global = control.join("_config");
    if global.exists() {
        let directory = PrivateDir::open_existing(&global)?;
        for name in ["base.yaml", "default.yaml", "override.yaml"] {
            let yaml = match directory.read_to_string(OsStr::new(name)) {
                Ok(yaml) => yaml,
                Err(error)
                    if error
                        .root_cause()
                        .downcast_ref::<io::Error>()
                        .is_some_and(|io| io.kind() == io::ErrorKind::NotFound) =>
                {
                    continue;
                }
                Err(error) => return Err(error).context("Cannot inspect global Lima mounts"),
            };
            sources.extend(mount_sources_from_yaml(&yaml, protected, false)?);
        }
    }
    // Inspect project and builder specifications across the shared Lima
    // home, including stopped VMs. A builder-shaped name is enough to
    // inspect its mounts. Cleanup requires the recorded builder ID.
    let entries = match std::fs::read_dir(control) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(sources),
        Err(error) => return Err(error).context("Cannot inspect Lima control directory"),
    };
    for entry in entries {
        let entry = entry.context("Cannot inspect Lima control directory entry")?;
        let name = entry.file_name();
        let is_builder = name
            .to_str()
            .and_then(|name| name.strip_prefix(BUILDER_PREFIX))
            .is_some_and(|id| LimaBuilderId::new(id).is_ok());
        if !is_coop_lima_name(&name, None) && !is_builder {
            continue;
        }
        if !entry.file_type()?.is_dir() {
            bail!("Unexpected coop Lima control entry; inspect Lima state before starting a VM");
        }
        let directory = PrivateDir::open_existing(&entry.path())?;
        let yaml = match directory.read_to_string(OsStr::new("lima.yaml")) {
            Ok(yaml) => yaml,
            Err(error)
                if error
                    .root_cause()
                    .downcast_ref::<io::Error>()
                    .is_some_and(|io| io.kind() == io::ErrorKind::NotFound) =>
            {
                bail!(
                    "Coop Lima instance has no saved mount specification; inspect or remove its control directory before retrying"
                );
            }
            Err(error) => return Err(error).context("Cannot inspect saved Lima mounts"),
        };
        sources.extend(mount_sources_from_yaml(&yaml, protected, true)?);
    }
    Ok(sources)
}

fn mount_sources_from_yaml(
    yaml: &str,
    protected: &[(&str, PathBuf)],
    required: bool,
) -> Result<Vec<WritableHostMount>> {
    let parsed: serde_json::Value =
        serde_saphyr::from_str(yaml).context("Cannot parse Lima mount specification")?;
    // Lima merges `base` imports and expands Go templates before opening
    // mount sources. The literal YAML path is not enough to validate either.
    if parsed.get("base").is_some_and(|base| {
        !base.is_null() && base.as_array().is_none_or(|entries| !entries.is_empty())
    }) {
        bail!(
            "Lima mount specification imports a base template; remove the import before starting a VM"
        );
    }
    let mounts = match parsed.get("mounts") {
        Some(serde_json::Value::Array(mounts)) => mounts,
        None | Some(serde_json::Value::Null) if !required => return Ok(Vec::new()),
        _ => bail!("Lima mount specification has no valid mount list"),
    };
    let mut sources = Vec::new();
    for mount in mounts {
        if mount.get("writable").and_then(serde_json::Value::as_bool) == Some(false) {
            continue;
        }
        let source = mount
            .get("location")
            .and_then(serde_json::Value::as_str)
            .context("Saved writable Lima mount has no source path")?;
        if source.contains("{{") || source.contains("}}") {
            bail!(
                "Saved writable Lima mount uses a path template; use an explicit host path before starting a VM"
            );
        }
        let expanded = crate::shell::expand_tilde(Path::new(source));
        sources.push(check_mount_source(&expanded, protected)?);
    }
    Ok(sources)
}

fn check_mount_source(source: &Path, protected: &[(&str, PathBuf)]) -> Result<WritableHostMount> {
    if !source.is_absolute() {
        bail!("Writable Lima mount source is not an absolute host path");
    }
    if source.components().any(|component| {
        matches!(
            component,
            std::path::Component::CurDir | std::path::Component::ParentDir
        )
    }) {
        bail!("Writable Lima mount source contains a dot path component");
    }
    let requested = std::path::absolute(source)?;
    let resolved = resolved_host_path(source)?;
    for (kind, path) in protected {
        if requested.starts_with(path)
            || path.starts_with(&requested)
            || resolved.starts_with(path)
            || path.starts_with(&resolved)
        {
            bail!(
                "Writable Lima mount exposes {kind}. Narrow the mount or relocate protected host state, then inspect or repair exposed state before retrying"
            );
        }
    }
    Ok(WritableHostMount {
        requested,
        resolved,
    })
}

/// Resolve existing symlinks and normalize a missing final component, such
/// as a config file that has not been created yet.
fn resolved_host_path(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .context("Cannot locate current host directory")?
            .join(path)
    };
    match absolute.symlink_metadata() {
        Ok(_) => return absolute.canonicalize().context("Cannot resolve host path"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Cannot inspect host path"),
    }
    let parent = absolute.parent().context("Host path has no parent")?;
    let name = absolute.file_name().context("Host path has no file name")?;
    Ok(resolved_host_path(parent)?.join(name))
}

/// Get the lifecycle state for a Lima instance. Absence is distinct from
/// malformed output and a failed `limactl` probe.
fn lima_state(name: &InstanceName) -> Result<Option<LimaState>> {
    let Some(info) = limactl_list_entry_optional(&LimaVmName::from(name))? else {
        return Ok(None);
    };
    let status = info["status"]
        .as_str()
        .context("Lima status is missing or invalid")?;
    Ok(Some(LimaState::from_status_str(status)))
}

/// Get full instance info from limactl for a coop instance.
fn limactl_info(name: &InstanceName) -> Result<serde_json::Value> {
    limactl_list_entry(&LimaVmName::from(name))
}

/// Find a `limactl list --json` entry by its Lima VM name (the
/// `coop-<instance>` form or the image builder name).
fn limactl_list_entry(lima_name: &str) -> Result<serde_json::Value> {
    limactl_list_entry_optional(lima_name)?
        .with_context(|| format!("Lima instance '{lima_name}' not found in limactl list"))
}

fn limactl_list_entry_optional(lima_name: &str) -> Result<Option<serde_json::Value>> {
    seal_instance_storage(&lima_home()?.join(lima_name))?;
    let stdout = limactl_list_output()?;
    // limactl list --json outputs one JSON object per line (NDJSON)
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let val: serde_json::Value = serde_json::from_str(line).with_context(|| {
            format!(
                "Failed to parse limactl JSON output: \
                     {line}"
            )
        })?;
        if val["name"].as_str() == Some(lima_name) {
            return Ok(Some(val));
        }
    }

    Ok(None)
}

fn limactl_list_output() -> Result<String> {
    let output = private_limactl()?
        .args(["list", "--json"])
        .output()
        .context("Failed to run limactl list")?;

    if !output.status.success() {
        bail!(
            "limactl list failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "test code — panics are assertions")]
mod tests {
    use super::*;
    use crate::backend::VmBackend as _;
    use std::fs;

    #[test]
    fn writable_mount_guard_rejects_protected_state_and_symlink_aliases() {
        let root = crate::test_support::private_tempdir().unwrap();
        let home = root.path().join("home");
        let project = home.join("project");
        let data = home.join(".coop");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("config.toml"), "").unwrap();
        std::os::unix::fs::symlink(&home, root.path().join("alias")).unwrap();
        let protected = [
            ("data", resolved_host_path(&data).unwrap()),
            (
                "config",
                resolved_host_path(&data.join("config.toml")).unwrap(),
            ),
        ];
        assert!(check_mount_source(&project, &protected).is_ok());
        for source in [&home, &data, &root.path().join("alias/.coop")] {
            let error = check_mount_source(source, &protected).unwrap_err();
            assert!(error.to_string().contains("Writable Lima mount exposes"));
        }
    }

    #[test]
    fn mount_guard_uses_custom_data_and_effective_config_paths() {
        let root = crate::test_support::private_tempdir().unwrap();
        let custom = root.path().join("custom-data");
        let config = root.path().join("other-config.toml");
        let control = root.path().join("lima");
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(&custom),
            loaded_from: Some(config.clone()),
            ..CoopConfig::default()
        };
        let protected = protected_mount_paths(&cfg, &control).unwrap();
        let default_data = CoopConfig::default().data_dir;
        for source in [
            custom.as_path(),
            config.as_path(),
            control.as_path(),
            default_data.as_ref(),
        ] {
            assert!(check_mount_source(source, &protected).is_err());
        }
        let safe = root.path().join("project");
        fs::create_dir_all(&safe).unwrap();
        assert!(check_mount_source(&safe, &protected).is_ok());
    }

    #[test]
    fn mount_guard_checks_reopened_symlink_path_and_resolved_target() {
        let root = crate::test_support::private_tempdir().unwrap();
        let project = root.path().join("project");
        let outside = root.path().join("outside");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let outside_config = outside.join("config.toml");
        fs::write(&outside_config, "").unwrap();
        let config = project.join("config.toml");
        std::os::unix::fs::symlink(&outside_config, &config).unwrap();
        let protected = protected_path_views([("config", config.as_path())]).unwrap();
        assert!(check_mount_source(&project, &protected).is_err());
        assert!(check_mount_source(&outside, &protected).is_err());
    }

    #[test]
    fn image_builder_name_is_outside_project_namespace() {
        let project_vm = LimaVmName::from(&InstanceName::new("builder").unwrap());
        assert_eq!(project_vm.as_str(), "coop-builder");
        let builder =
            builder_name(&LimaBuilderId::new("0123456789abcdef0123456789abcdef").unwrap());
        assert!(!builder.starts_with(DERIVED_NAME_PREFIX));
        assert!(is_coop_lima_name(OsStr::new(&builder), Some(&builder)));
        assert!(!is_coop_lima_name(OsStr::new(&builder), None));
        assert!(is_coop_lima_name(OsStr::new(&project_vm), None));
    }

    #[test]
    fn generated_name_respects_lima_socket_path_boundary() {
        // Fifteen bytes of LIMA_HOME leave 56 bytes for the public name.
        let home = Path::new("/aaaaaaaaaaaaaa");
        let max = max_instance_name_len_at(home).unwrap();
        assert_eq!(max, 56);
        let fits = LimaVmName::from(&InstanceName::new(&"a".repeat(max)).unwrap());
        assert_eq!(lima_socket_path(home, &fits).as_os_str().len(), 103);
        check_lima_socket_path_at(home, &fits).unwrap();

        let too_long = LimaVmName::from(&InstanceName::new(&"a".repeat(max + 1)).unwrap());
        assert_eq!(lima_socket_path(home, &too_long).as_os_str().len(), 104);
        assert!(check_lima_socket_path_at(home, &too_long).is_err());

        let generated =
            crate::instance_name::from_basename_with_limit(&"a".repeat(58), max.min(55)).unwrap();
        assert_eq!(
            lima_socket_path(home, &LimaVmName::from(&generated))
                .as_os_str()
                .len(),
            102
        );
        check_lima_socket_path_at(home, &LimaVmName::from(&generated)).unwrap();
    }

    #[test]
    fn lima_socket_budget_resolves_existing_home_symlink() {
        use std::os::unix::fs::symlink;

        let root = crate::test_support::private_tempdir().unwrap();
        let target = root.path().join("longer-real-home");
        fs::create_dir(&target).unwrap();
        let alias = root.path().join("l");
        symlink(&target, &alias).unwrap();
        assert_eq!(
            effective_lima_home(&alias).unwrap(),
            target.canonicalize().unwrap()
        );
    }

    #[test]
    fn lima_socket_budget_cleans_missing_home_path() {
        let root = crate::test_support::private_tempdir().unwrap();
        let unclean = root.path().join("absent").join("..").join("lima");
        assert_eq!(
            effective_lima_home(&unclean).unwrap(),
            root.path().join("lima")
        );
    }

    #[test]
    fn lima_socket_budget_cleans_parent_before_resolving_symlinks() {
        use std::os::unix::fs::symlink;

        let root = crate::test_support::private_tempdir().unwrap();
        let target = root.path().join("other").join("deep");
        fs::create_dir_all(&target).unwrap();
        let alias = root.path().join("alias");
        symlink(&target, &alias).unwrap();
        let home = root.path().join("lima");
        fs::create_dir(&home).unwrap();
        assert_eq!(
            effective_lima_home(&alias.join("..").join("lima")).unwrap(),
            home.canonicalize().unwrap()
        );
    }

    #[test]
    fn builder_id_is_persisted_once_before_reuse() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = crate::test_support::private_tempdir().unwrap();
        let path = root.path().join("config.toml");
        fs::write(&path, "# retained comment\nssh_port = 2222\n").unwrap();
        let mut cfg = CoopConfig::load(&path).unwrap();
        cfg.data_dir = crate::config::ConfigPath::new(root.path().join("data"));
        let home = PrivateDir::create(&root.path().join("lima")).unwrap();

        let (first, first_registration) =
            ensure_builder_id(&cfg, &home, || Ok(String::new()), LimaBuilderId::generate).unwrap();
        let (second, second_registration) = ensure_builder_id(
            &cfg,
            &home,
            || bail!("saved identity should not query Lima"),
            LimaBuilderId::generate,
        )
        .unwrap();
        assert_eq!(first, second);
        assert_eq!(first_registration, BuilderRegistration::New);
        assert_eq!(second_registration, BuilderRegistration::Existing);
        assert_eq!(builder_name(&first).len(), BUILDER_PREFIX.len() + 32);
        assert!(!builder_name(&first).starts_with(DERIVED_NAME_PREFIX));
        assert_eq!(read_builder_id(&cfg).unwrap(), Some(first.clone()));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# retained comment\nssh_port = 2222\n"
        );
        assert_eq!(
            fs::metadata(cfg.data_dir.join(BUILDER_ID_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn saved_config_ids_are_migrated_without_rewriting_config() {
        for (filename, content) in [
            (
                "config.toml",
                "[lima]\nbuilder_id = 'f5lxx1zz5pnorynqglhzmsp33'\n",
            ),
            (
                "config.json",
                "{\"lima\":{\"builder_id\":\"f5lxx1zz5pnorynqglhzmsp33\"}}\n",
            ),
        ] {
            let root = crate::test_support::private_tempdir().unwrap();
            let path = root.path().join(filename);
            fs::write(&path, content).unwrap();
            let mut cfg = CoopConfig::load(&path).unwrap();
            cfg.data_dir = crate::config::ConfigPath::new(root.path().join("data"));
            let home = PrivateDir::create(&root.path().join("lima")).unwrap();
            let (id, registration) = ensure_builder_id(
                &cfg,
                &home,
                || bail!("migration should not query Lima"),
                LimaBuilderId::generate,
            )
            .unwrap();
            assert_eq!(registration, BuilderRegistration::Existing);
            assert_eq!(id.as_str(), "f5lxx1zz5pnorynqglhzmsp33");
            assert_eq!(read_builder_id(&cfg).unwrap(), Some(id));
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
        }
    }

    #[test]
    fn data_directory_identity_takes_precedence_over_legacy_config() {
        let root = crate::test_support::private_tempdir().unwrap();
        let path = root.path().join("config.toml");
        fs::write(&path, "[lima]\nbuilder_id = 'f5lxx1zz5pnorynqglhzmsp33'\n").unwrap();
        let mut cfg = CoopConfig::load(&path).unwrap();
        cfg.data_dir = crate::config::ConfigPath::new(root.path().join("data"));
        let data = PrivateDir::create(&cfg.data_dir).unwrap();
        let saved = LimaBuilderId::new(&"a".repeat(32)).unwrap();
        save_builder_id(&cfg, &data, &saved).unwrap();
        let home = PrivateDir::create(&root.path().join("lima")).unwrap();
        let (id, registration) = ensure_builder_id(
            &cfg,
            &home,
            || bail!("saved builder should not query inventory"),
            LimaBuilderId::generate,
        )
        .unwrap();
        assert_eq!(registration, BuilderRegistration::Existing);
        assert_eq!(id, saved);
        assert_eq!(read_builder_id(&cfg).unwrap(), Some(saved));
    }

    #[test]
    fn builder_id_does_not_create_missing_config() {
        let root = crate::test_support::private_tempdir().unwrap();
        let path = root.path().join("config.toml");
        let mut cfg = CoopConfig::load(&path).unwrap();
        cfg.data_dir = crate::config::ConfigPath::new(root.path().join("data"));
        let home = PrivateDir::create(&root.path().join("lima")).unwrap();
        assert!(!path.exists());
        let (id, registration) =
            ensure_builder_id(&cfg, &home, || Ok(String::new()), LimaBuilderId::generate).unwrap();
        assert_eq!(registration, BuilderRegistration::New);
        assert_eq!(read_builder_id(&cfg).unwrap(), Some(id));
        assert!(!path.exists());
    }

    #[test]
    fn malformed_builder_id_file_is_rejected() {
        let root = crate::test_support::private_tempdir().unwrap();
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.path().join("data")),
            ..CoopConfig::default()
        };
        fs::create_dir(&cfg.data_dir).unwrap();
        let path = cfg.data_dir.join(BUILDER_ID_FILE);
        for invalid in [
            "short".to_owned(),
            "0".repeat(26),
            format!("{}A", "0".repeat(24)),
            format!("{}_", "0".repeat(24)),
            "0".repeat(33),
            format!("{}A", "0".repeat(31)),
            format!("{}_", "0".repeat(31)),
            format!("{}g", "0".repeat(31)),
        ] {
            fs::write(&path, format!("{invalid}\n")).unwrap();
            assert!(read_builder_id(&cfg).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn first_registration_skips_occupied_lima_names_before_persisting() {
        let root = crate::test_support::private_tempdir().unwrap();
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.path().join("data")),
            ..CoopConfig::default()
        };
        let home = PrivateDir::create(&root.path().join("lima")).unwrap();
        let inventory_id = LimaBuilderId::new(&"1".repeat(32)).unwrap();
        let directory_id = LimaBuilderId::new(&"2".repeat(32)).unwrap();
        let free_id = LimaBuilderId::new(&"3".repeat(32)).unwrap();
        home.create_child(OsStr::new(&builder_name(&directory_id)))
            .unwrap();
        let mut candidates = [inventory_id.clone(), directory_id, free_id.clone()].into_iter();
        let inventory = format!("{{\"name\":\"{}\"}}\n", builder_name(&inventory_id));

        let (id, registration) = ensure_builder_id(
            &cfg,
            &home,
            || Ok(inventory),
            || Ok(candidates.next().unwrap()),
        )
        .unwrap();
        assert_eq!(registration, BuilderRegistration::New);
        assert_eq!(id, free_id);
        assert_eq!(read_builder_id(&cfg).unwrap(), Some(free_id));
    }

    #[test]
    fn first_registration_fails_without_recording_when_names_remain_occupied() {
        let root = crate::test_support::private_tempdir().unwrap();
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.path().join("data")),
            ..CoopConfig::default()
        };
        let home = PrivateDir::create(&root.path().join("lima")).unwrap();
        let occupied = LimaBuilderId::new(&"1".repeat(32)).unwrap();
        let inventory = format!("{{\"name\":\"{}\"}}\n", builder_name(&occupied));
        assert!(
            ensure_builder_id(&cfg, &home, || Ok(inventory), || Ok(occupied.clone()),).is_err()
        );
        assert_eq!(read_builder_id(&cfg).unwrap(), None);
    }

    #[test]
    fn failed_lima_inventory_probe_does_not_record_a_builder_name() {
        let root = crate::test_support::private_tempdir().unwrap();
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.path().join("data")),
            ..CoopConfig::default()
        };
        let home = PrivateDir::create(&root.path().join("lima")).unwrap();
        let candidate = LimaBuilderId::new(&"1".repeat(32)).unwrap();
        for inventory in ["not JSON", "{\"status\":\"Running\"}"] {
            assert!(
                ensure_builder_id(
                    &cfg,
                    &home,
                    || Ok(inventory.to_owned()),
                    || Ok(candidate.clone()),
                )
                .is_err()
            );
            assert_eq!(read_builder_id(&cfg).unwrap(), None);
        }
        assert!(
            ensure_builder_id(
                &cfg,
                &home,
                || bail!("limactl list failed"),
                || Ok(candidate.clone()),
            )
            .is_err()
        );
        assert_eq!(read_builder_id(&cfg).unwrap(), None);
    }

    #[test]
    fn builder_lock_serializes_installs_and_retry_reuses_id() {
        use std::os::fd::AsRawFd as _;
        use std::sync::mpsc;
        use std::thread;

        let root = crate::test_support::private_tempdir().unwrap();
        let home = root.path().join("lima");
        let config_path = root.path().join("config.toml");
        fs::write(&config_path, "").unwrap();
        let mut first_cfg = CoopConfig::load(&config_path).unwrap();
        first_cfg.data_dir = crate::config::ConfigPath::new(root.path().join("data"));
        let first = BuilderContext::acquire_in(&first_cfg, &home, || Ok(String::new())).unwrap();
        let first_name = first.name.clone();
        assert_eq!(first.registration, BuilderRegistration::New);
        let probe = File::open(home.join(".coop-builder-lifecycle.lock")).unwrap();
        // SAFETY: probe owns the open descriptor throughout the flock calls.
        let blocked = unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(blocked, -1, "builder context must hold the shared lock");
        assert_eq!(io::Error::last_os_error().kind(), io::ErrorKind::WouldBlock);

        let mut second_cfg = CoopConfig::load(&config_path).unwrap();
        second_cfg.data_dir = first_cfg.data_dir.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let (acquired_tx, acquired_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            started_tx.send(()).unwrap();
            let second = BuilderContext::acquire_in(&second_cfg, &home, || {
                bail!("saved builder should not query inventory")
            })
            .unwrap();
            acquired_tx
                .send((second.name, second.registration))
                .unwrap();
        });
        started_rx.recv().unwrap();
        assert!(
            acquired_rx
                .recv_timeout(Duration::from_millis(100))
                .is_err()
        );
        drop(first);
        assert_eq!(
            acquired_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (first_name, BuilderRegistration::Existing)
        );
        handle.join().unwrap();
        // SAFETY: probe is still open and the builder context has been dropped.
        assert_eq!(
            unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
    }

    #[test]
    fn builder_start_holds_lock_but_host_agent_does_not() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = crate::test_support::private_tempdir().unwrap();
        let shim = root.path().join("limactl");
        fs::write(
            &shim,
            r#"#!/bin/sh
set -e
test "$1" = start
if test "$STAGE" = hostagent; then
    exec </dev/null
fi
echo ready
exec /bin/sleep 15
"#,
        )
        .unwrap();
        fs::set_permissions(shim, fs::Permissions::from_mode(0o700)).unwrap();
        for stage in ["launcher", "hostagent"] {
            let builder = BuilderContext {
                name: "test".into(),
                lock: crate::fs_util::lock_sibling(&root.path().join("builder")).unwrap(),
                registration: BuilderRegistration::New,
            };
            let mut child = builder
                .start_command()
                .unwrap()
                .env("PATH", root.path())
                .env("STAGE", stage)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            drop(builder);
            let mut ready = String::new();
            BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut ready)
                .unwrap();
            let probe = File::open(root.path().join(".builder.lock")).unwrap();
            let result = probe.try_lock();
            child.kill().unwrap();
            child.wait().unwrap();
            assert_eq!(ready, "ready\n");
            if stage == "launcher" {
                assert!(matches!(result, Err(std::fs::TryLockError::WouldBlock)));
            } else {
                assert!(result.is_ok(), "host agent blocked recovery: {result:?}");
            }
        }
    }

    #[test]
    fn prior_builder_cleanup_uses_saved_name_and_blocks_failed_delete() {
        use std::os::unix::fs::PermissionsExt as _;

        let Ok(root) = std::env::var("COOP_TEST_BUILDER_DELETE_ROOT") else {
            let root = crate::test_support::private_tempdir().unwrap();
            let bin = root.path().join("bin");
            fs::create_dir(&bin).unwrap();
            let shim = bin.join("limactl");
            fs::write(
                &shim,
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$COOP_TEST_BUILDER_DELETE_CALLS\"\n[ ! -e \"$COOP_TEST_BUILDER_DELETE_FAIL\" ]\n",
            )
            .unwrap();
            fs::set_permissions(&shim, fs::Permissions::from_mode(0o700)).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "lima::tests::prior_builder_cleanup_uses_saved_name_and_blocks_failed_delete",
                    "--nocapture",
                ])
                .env("COOP_TEST_BUILDER_DELETE_ROOT", root.path())
                .env("COOP_TEST_BUILDER_DELETE_CALLS", root.path().join("calls"))
                .env("COOP_TEST_BUILDER_DELETE_FAIL", root.path().join("fail"))
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        bin.display(),
                        std::env::var("PATH").unwrap_or_default()
                    ),
                )
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        };

        let root = Path::new(&root);
        let config_path = root.join("config.toml");
        fs::write(&config_path, "").unwrap();
        let mut cfg = CoopConfig::load(&config_path).unwrap();
        cfg.data_dir = crate::config::ConfigPath::new(root.join("data"));
        let home = root.join("lima");
        let first = BuilderContext::acquire_in(&cfg, &home, || Ok(String::new())).unwrap();
        assert_eq!(first.registration, BuilderRegistration::New);
        remove_prior_builder_if_needed(&first).unwrap();
        assert!(!root.join("calls").exists());
        drop(first);
        let builder = BuilderContext::acquire_in(&cfg, &home, || {
            bail!("saved builder should not query inventory")
        })
        .unwrap();
        remove_prior_builder_if_needed(&builder).unwrap();
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        assert_eq!(calls, format!("delete --force {}\n", builder.name));
        fs::write(root.join("fail"), "").unwrap();
        assert!(remove_prior_builder_if_needed(&builder).is_err());
    }

    #[test]
    fn saved_mount_guard_checks_builders_from_other_data_directories() {
        let root = crate::test_support::private_tempdir().unwrap();
        let control = root.path().join("lima");
        let data = root.path().join("data");
        let data_dir = PrivateDir::create(&data).unwrap();
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(&data),
            ..CoopConfig::default()
        };
        let id = LimaBuilderId::new("11111111111111111111111111111111").unwrap();
        save_builder_id(&cfg, &data_dir, &id).unwrap();

        // Unrelated cb-prefixed entries can have no saved Lima spec.
        crate::fs_util::private_dir(&control.join("cb-unrelated")).unwrap();
        check_writable_mounts_at(&cfg, &[], &control).unwrap();

        for name in [
            "cb-0123456789abcdef0123456789abcdef",
            "cb-f5lxx1zz5pnorynqglhzmsp33",
        ] {
            let builder = control.join(name);
            crate::fs_util::private_dir(&builder).unwrap();
            let spec = builder.join("lima.yaml");
            fs::write(
                &spec,
                format!(
                    "mounts:\n- location: '{}'\n  writable: true\n",
                    data.display()
                ),
            )
            .unwrap();
            assert!(
                check_writable_mounts_at(&cfg, &[], &control).is_err(),
                "{name}"
            );
            fs::write(spec, "mounts: []\n").unwrap();
            check_writable_mounts_at(&cfg, &[], &control).unwrap();
        }
    }

    #[test]
    fn saved_lima_mount_guard_checks_replayed_yaml() {
        let root = crate::test_support::private_tempdir().unwrap();
        let control = root.path().join("lima");
        let instance = control.join("coop-project");
        let data = root.path().join("data");
        let project = root.path().join("project");
        crate::fs_util::private_dir(&instance).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&project).unwrap();
        let protected = [("data", resolved_host_path(&data).unwrap())];
        assert!(check_saved_mounts(&control, &protected).is_err());
        fs::write(
            instance.join("lima.yaml"),
            format!(
                "mounts:\n- location: '{}'\n  writable: true\n",
                project.display()
            ),
        )
        .unwrap();
        let result = check_saved_mounts(&control, &protected);
        assert!(result.is_ok(), "{result:?}");
        fs::create_dir(project.join("inner")).unwrap();
        let alias = root.path().join("project-alias");
        std::os::unix::fs::symlink(&project, &alias).unwrap();
        fs::write(
            instance.join("lima.yaml"),
            format!(
                "mounts:\n- location: '{}'\n  writable: true\n- location: '{}'\n  writable: true\n",
                alias.display(),
                alias.join("inner").display()
            ),
        )
        .unwrap();
        let sources = check_saved_mounts(&control, &protected).unwrap();
        assert!(reject_overlapping_sources(&sources).is_err());
        fs::write(
            instance.join("lima.yaml"),
            format!(
                "mounts:\n- location: '{}'\n  writable: true\n",
                root.path().display()
            ),
        )
        .unwrap();
        assert!(check_saved_mounts(&control, &protected).is_err());
    }

    #[test]
    fn global_lima_override_mount_is_checked_before_selection() {
        let root = crate::test_support::private_tempdir().unwrap();
        let control = root.path().join("lima");
        let global = control.join("_config");
        let data = root.path().join("data");
        crate::fs_util::private_dir(&global).unwrap();
        fs::create_dir_all(&data).unwrap();
        let protected = [("data", resolved_host_path(&data).unwrap())];
        fs::write(global.join("default.yaml"), "mountType: virtiofs\n").unwrap();
        assert!(check_saved_mounts(&control, &protected).is_ok());
        fs::write(
            global.join("override.yaml"),
            format!(
                "mounts:\n- location: '{}'\n  writable: true\n",
                root.path().display()
            ),
        )
        .unwrap();
        assert!(check_saved_mounts(&control, &protected).is_err());
    }

    #[test]
    fn writable_lima_home_alias_cannot_hide_protected_state() {
        let home = dirs::home_dir().unwrap();
        let protected = [("data", resolved_host_path(&home.join(".coop")).unwrap())];
        let yaml = "mounts:\n- location: '~'\n  writable: true\n";
        assert!(mount_sources_from_yaml(yaml, &protected, false).is_err());
    }

    #[test]
    fn saved_mount_guard_rejects_sources_lima_can_expand_or_import() {
        let root = crate::test_support::private_tempdir().unwrap();
        let protected = [("data", root.path().join("data"))];
        for yaml in [
            "mounts:\n- location: '/Users/{{.User}}'\n  writable: true\n",
            "mounts:\n- location: '/Users/{{.User}}'\n  writable: false\n- location: '/tmp/project'\n  writable: true\n",
            "base: ./unsafe.yaml\nmounts: []\n",
            "base:\n- ./unsafe.yaml\n",
        ] {
            let result = mount_sources_from_yaml(yaml, &protected, false);
            // A read-only template cannot expose host secrets through a
            // writable mount; the writable source is still checked.
            if yaml.contains("writable: false") {
                assert!(result.is_ok(), "{result:?}");
            } else {
                assert!(result.is_err(), "{yaml}");
            }
        }
        assert!(mount_sources_from_yaml("base: []\nmounts: []\n", &protected, false).is_ok());
    }

    #[test]
    fn writable_mount_sources_cannot_replace_another_sources_ancestor() {
        let root = crate::test_support::private_tempdir().unwrap();
        let outer = root.path().join("outer");
        let inner = outer.join("inner");
        let separate = root.path().join("separate");
        fs::create_dir_all(&inner).unwrap();
        fs::create_dir_all(&separate).unwrap();
        let outer = check_mount_source(&outer, &[]).unwrap();
        let inner = check_mount_source(&inner, &[]).unwrap();
        let separate = check_mount_source(&separate, &[]).unwrap();
        assert!(reject_overlapping_sources(&[outer, separate]).is_ok());
        assert!(reject_overlapping_sources(std::slice::from_ref(&inner)).is_ok());
        let outer = check_mount_source(&root.path().join("outer"), &[]).unwrap();
        assert!(reject_overlapping_sources(&[outer, inner]).is_err());
        let outer = check_mount_source(&root.path().join("outer"), &[]).unwrap();
        let duplicate = check_mount_source(&root.path().join("outer"), &[]).unwrap();
        assert!(reject_overlapping_sources(&[outer, duplicate]).is_ok());
        std::os::unix::fs::symlink(root.path().join("outer"), root.path().join("outer/self"))
            .unwrap();
        let self_alias = check_mount_source(&root.path().join("outer/self"), &[]).unwrap();
        let outer = check_mount_source(&root.path().join("outer"), &[]).unwrap();
        assert!(reject_overlapping_sources(&[outer, self_alias]).is_err());
        std::os::unix::fs::symlink(root.path().join("separate"), root.path().join("outer/link"))
            .unwrap();
        let alias = check_mount_source(&root.path().join("outer/link"), &[]).unwrap();
        let outer = check_mount_source(&root.path().join("outer"), &[]).unwrap();
        assert!(reject_overlapping_sources(&[outer, alias]).is_err());
    }

    #[test]
    fn packaged_lima_executes_with_its_helper_path() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = crate::test_support::private_tempdir().unwrap();
        let bin = root.path().join("lima/bin");
        let helpers = root.path().join("helpers/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&helpers).unwrap();
        for (path, body) in [
            (bin.join("limactl"), "#!/bin/sh\nexec lima-test-helper\n"),
            (
                helpers.join("lima-test-helper"),
                "#!/bin/sh\nprintf 'packaged Lima executed\\n'\n",
            ),
        ] {
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let search_path = format!("{}:{}", bin.display(), helpers.display());
        let output = packaged_limactl(&search_path).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"packaged Lima executed\n");
        std::fs::remove_file(bin.join("limactl")).unwrap();
        assert!(packaged_limactl(&search_path).output().is_err());
    }

    #[test]
    fn failed_lima_reconfigure_rolls_back_only_when_stopped() {
        let yaml = Path::new("lima.yaml");
        let rolled_back = std::cell::Cell::new(false);
        for (state, expected) in [
            (Ok(Some(LimaState::Running)), "running"),
            (Ok(Some(LimaState::Broken)), "Broken"),
            (
                Ok(Some(LimaState::Unknown("Restarting".to_owned()))),
                "Restarting",
            ),
            (Ok(None), "absent"),
            (Err(anyhow::anyhow!("probe failed")), "Could not determine"),
        ] {
            let error = recover_lima_machine_start(
                "example",
                yaml,
                anyhow::anyhow!("start failed"),
                state,
                || {
                    rolled_back.set(true);
                    Ok(())
                },
            );
            assert!(!rolled_back.get());
            assert!(error.to_string().contains(expected), "{error:#}");
        }

        let error = recover_lima_machine_start(
            "example",
            yaml,
            anyhow::anyhow!("start failed"),
            Ok(Some(LimaState::Stopped)),
            || {
                rolled_back.set(true);
                Ok(())
            },
        );
        assert!(rolled_back.get());
        assert!(error.to_string().contains("restored"), "{error:#}");

        let error = recover_lima_machine_start(
            "example",
            yaml,
            anyhow::anyhow!("start failed"),
            Ok(Some(LimaState::Stopped)),
            || Err(anyhow::anyhow!("rollback failed")),
        );
        assert!(error.to_string().contains("rollback failed"), "{error:#}");
        assert!(format!("{error:#}").contains("start failed"));
    }

    #[test]
    fn image_recipe_hash_includes_both_source_images() {
        let root = tempfile::tempdir().unwrap();
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.path()),
            ..CoopConfig::default()
        };
        let user = GuestUser::default();
        let script = compose_provision_script("", &[], &user);
        let recipe = [UBUNTU_ARM64_IMAGE, UBUNTU_AMD64_IMAGE, script.as_str()].join("\n");

        assert_eq!(image_recipe_hash(&cfg, &[], &user), Sha256Hash::of(recipe));
    }

    #[test]
    fn plain_setup_refuses_interrupted_publication_with_matching_metadata() {
        let root = tempfile::tempdir().unwrap();
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.path()),
            ..CoopConfig::default()
        };
        let image = ImageName::new("interrupted").unwrap();
        let user = GuestUser::default();
        PrivateDir::create(&cfg.data_dir).unwrap();
        PrivateDir::create(&cfg.images_dir()).unwrap();
        PrivateDir::create(&cfg.image_dir(&image)).unwrap();
        let mut metadata = TemplateConfig {
            version: TEMPLATE_VERSION,
            agents: crate::agents::AgentSet::default(),
            created: "2026-01-01T00:00:00Z".to_string(),
            install_script_hash: Sha256Hash::of(compose_provision_script("", &[], &user)),
            profiles: Vec::new(),
            extra_packages: Vec::new(),
            post_install_hash: None,
            marketplaces: Vec::new(),
            plugins: Vec::new(),
            codex_marketplaces: Vec::new(),
            codex_plugins: Vec::new(),
            grok_marketplaces: Vec::new(),
            grok_plugins: Vec::new(),
            guest_user: user.clone(),
            capabilities: std::collections::BTreeSet::new(),
        };
        metadata.save_for(&cfg, &image).unwrap();
        assert!(needs_rebuild(&cfg, &image, &[], &user));
        metadata.install_script_hash = image_recipe_hash(&cfg, &[], &user);
        metadata.save_for(&cfg, &image).unwrap();
        assert!(!needs_rebuild(&cfg, &image, &[], &user));

        let disk = cfg.lima_base_path(&image);
        let staging = disk.with_extension("img.new");
        fs::write(&disk, b"old disk").unwrap();
        fs::write(&staging, b"new disk").unwrap();
        let error = publish_lima_disk(&cfg, &image, || {
            fs::rename(&staging, &disk)?;
            anyhow::bail!("injected interruption after rename")
        })
        .unwrap_err();
        assert!(error.to_string().contains("injected interruption"));
        assert_eq!(fs::read(&disk).unwrap(), b"new disk");

        let opts = SetupOptions {
            skip_confirm: true,
            rebuild: false,
            agents: None,
            profiles: Vec::new(),
            extra_packages: Vec::new(),
            post_install: None,
            image: image.clone(),
            guest_user: user,
            builder_timeout: None,
        };
        let error = setup(&cfg, &opts).unwrap_err().to_string();
        assert!(error.contains("incomplete publication"), "{error}");
        assert!(error.contains("--rebuild"), "{error}");
        assert_eq!(fs::read(&disk).unwrap(), b"new disk");
        assert!(
            cfg.image_dir(&image)
                .join(".publication-incomplete")
                .exists()
        );
    }

    #[test]
    fn lima_start_disables_interactive_and_graphical_ui() {
        let command = headless_limactl_start().unwrap();
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            ["start", "--tty=false", "--set", ".video.display=\"none\""]
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one isolated limactl fixture covers both batch probe contracts"
    )]
    fn list_running_reuses_inventory() {
        use std::os::unix::fs::PermissionsExt as _;
        let Ok(root) = std::env::var("COOP_TEST_LIST_INVENTORY") else {
            let root = tempfile::tempdir().unwrap();
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
            let shim = root.path().join("limactl");
            fs::write(&shim, "#!/bin/sh\n[ \"$*\" = 'list --json' ] || exit 99\nprintf 'query\\n' >> \"$LIMA_HOME/count\"\n/bin/cat \"$LIMA_HOME/inventory\"\n[ ! -f \"$LIMA_HOME/fail\" ]\n").unwrap();
            fs::set_permissions(&shim, fs::Permissions::from_mode(0o700)).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "lima::tests::list_running_reuses_inventory",
                    "--nocapture",
                ])
                .env("COOP_TEST_LIST_INVENTORY", root.path())
                .env("LIMA_HOME", root.path())
                .env("PATH", root.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        };
        let root = Path::new(&root);
        let instances: Vec<_> = ["alpha", "beta", "missing"]
            .into_iter()
            .map(|name| Instance {
                name: InstanceName::new(name).unwrap(),
                index: crate::config::InstanceIndex::new(0).unwrap(),
                dir: root.join(name),
                image: ImageName::new("default").unwrap(),
                firecracker_control: crate::config::FirecrackerControlMode::LegacyTcp,
            })
            .collect();
        let cases = [
            (
                "{\"name\":\"coop-alpha\",\"status\":\"Running\"}\n{\"name\":\"coop-beta\",\"status\":\"Stopped\"}\n",
                vec![true, false, false],
            ),
            (
                "{\"name\":\"coop-alpha\",\"status\":\"Running\"}\ninvalid\n{\"name\":\"coop-beta\",\"status\":\"Running\"}\n",
                vec![true, false, false],
            ),
            (
                "{\"name\":\"coop-alpha\",\"status\":\"Broken\"}\n{\"name\":\"coop-beta\",\"status\":\"Unknown\"}\n",
                vec![false, false, false],
            ),
            (
                "{\"name\":\"coop-alpha\"}\n{\"name\":\"coop-alpha\",\"status\":\"Running\"}\n",
                vec![false, false, false],
            ),
            ("", vec![false, false, false]),
        ];
        for (inventory, expected) in cases {
            fs::write(root.join("inventory"), inventory).unwrap();
            fs::write(root.join("count"), "").unwrap();
            assert_eq!(list_running(&instances), expected);
            assert_eq!(
                fs::read_to_string(root.join("count"))
                    .unwrap()
                    .lines()
                    .count(),
                1
            );
        }
        let cfg = CoopConfig::default();
        fs::write(root.join("inventory"), "{\"name\":\"coop-alpha\",\"status\":\"Stopped\"}\n{\"name\":\"coop-beta\",\"status\":\"Stopped\"}\n").unwrap();
        fs::write(root.join("count"), "").unwrap();
        let mut visited = Vec::new();
        crate::backend::LimaBackend
            .visit_running_for_status(&cfg, &instances[..2], &mut |index, running| {
                visited.push((index, running.unwrap().is_some()));
                Ok(())
            })
            .unwrap();
        assert_eq!(visited, [(0, false), (1, false)]);
        assert_eq!(
            fs::read_to_string(root.join("count"))
                .unwrap()
                .lines()
                .count(),
            1
        );

        for (first, reason) in [
            ("invalid", "Failed to parse limactl JSON output"),
            ("", "absent"),
            (r#"{"name":"coop-alpha","status":"Starting"}"#, "Starting"),
            (
                r#"{"name":"coop-alpha","status":"Running"}"#,
                "sshLocalPort",
            ),
        ] {
            fs::write(
                root.join("inventory"),
                format!("{first}\n{{\"name\":\"coop-beta\",\"status\":\"Stopped\"}}\n"),
            )
            .unwrap();
            fs::write(root.join("count"), "").unwrap();
            let mut results = Vec::new();
            crate::backend::LimaBackend
                .visit_running_for_status(&cfg, &instances[..2], &mut |index, running| {
                    assert_eq!(index, results.len());
                    results.push(running.map(|instance| instance.is_some()));
                    Ok(())
                })
                .unwrap();
            assert_eq!(results.len(), 2);
            let error = results[0].as_ref().unwrap_err().to_string();
            assert!(error.contains(reason), "{error}");
            assert!(matches!(results[1], Ok(false)));
            assert_eq!(fs::read_to_string(root.join("count")).unwrap(), "query\n");
        }
        fs::write(root.join("inventory"), "{\"name\":\"coop-alpha\",\"status\":\"Running\"}\n{\"name\":\"coop-beta\",\"status\":\"Stopped\"}\n").unwrap();
        fs::write(root.join("count"), "").unwrap();
        assert_eq!(
            probe_running_states(&instances[..2]).unwrap(),
            [true, false]
        );
        assert_eq!(
            fs::read_to_string(root.join("count"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert!(
            probe_running_states(&instances)
                .unwrap_err()
                .to_string()
                .contains("absent")
        );
        fs::write(root.join("inventory"), "{\"name\":\"coop-alpha\",\"status\":\"Running\"}\n{\"name\":\"coop-beta\",\"status\":\"Broken\"}\n").unwrap();
        assert!(
            probe_running_states(&instances[..2])
                .unwrap_err()
                .to_string()
                .contains("Broken")
        );
        fs::write(root.join("inventory"), "{\"name\":\"coop-alpha\",\"status\":\"Running\"}\n{\"name\":\"coop-beta\",\"status\":\"Starting\"}\n").unwrap();
        assert!(
            probe_running_states(&instances[..2])
                .unwrap_err()
                .to_string()
                .contains("Starting")
        );
        fs::write(
            root.join("inventory"),
            "{\"name\":\"coop-alpha\",\"status\":\"Running\"}\ninvalid\n",
        )
        .unwrap();
        assert!(
            probe_running_states(&instances[..2])
                .unwrap_err()
                .to_string()
                .contains("Failed to parse limactl JSON output")
        );
        fs::write(
            root.join("inventory"),
            "{\"name\":\"coop-alpha\",\"status\":\"Running\"}\n",
        )
        .unwrap();
        fs::write(root.join("fail"), "").unwrap();
        fs::write(root.join("count"), "").unwrap();
        assert_eq!(list_running(&instances), vec![false; 3]);
        assert!(probe_running_states(&instances[..2]).is_err());
        assert_eq!(
            fs::read_to_string(root.join("count"))
                .unwrap()
                .lines()
                .count(),
            2
        );
        let error = crate::backend::LimaBackend
            .visit_running_for_status(&cfg, &instances[..2], &mut |_, _| {
                anyhow::bail!("a failed inventory must not produce rows")
            })
            .unwrap_err();
        assert!(error.to_string().contains("limactl list failed"));
        fs::remove_file(root.join("fail")).unwrap();
        assert_eq!(list_running(&instances), vec![true, false, false]);
        fs::write(root.join("inventory"), "{\"name\":\"coop-alpha\",\"status\":\"Running\"}\n{\"name\":\"coop-beta\",\"status\":\"Running\"}\n").unwrap();
        // A rejected storage path affects only that instance, even with a shared inventory.
        std::os::unix::fs::symlink(root.join("outside"), root.join("coop-alpha")).unwrap();
        assert_eq!(list_running(&instances), vec![false, true, false]);
        assert!(probe_running_states(&instances[..2]).is_err());
        fs::create_dir(&instances[1].dir).unwrap();
        fs::write(
            instances[1].dir.join("instance.json"),
            r#"{"name":"beta","index":1}"#,
        )
        .unwrap();
        fs::write(
            root.join("inventory"),
            concat!(
                r#"{"name":"coop-alpha","status":"Stopped"}"#,
                "\n",
                r#"{"name":"coop-beta","status":"Running","sshLocalPort":2222}"#,
            ),
        )
        .unwrap();
        fs::write(root.join("count"), "").unwrap();
        let mut results = Vec::new();
        crate::backend::LimaBackend
            .visit_running_for_status(&cfg, &instances[..2], &mut |index, probe| {
                assert_eq!(index, results.len());
                results.push(
                    probe.map(|running| running.map(|vm| vm.target().connection_description())),
                );
                Ok(())
            })
            .unwrap();
        assert_eq!(results.len(), 2);
        assert!(results[0].is_err());
        assert_eq!(
            results[1].as_ref().unwrap().as_deref(),
            Some("127.0.0.1:2222")
        );
        assert_eq!(fs::read_to_string(root.join("count")).unwrap(), "query\n");
        fs::remove_file(root.join("coop-alpha")).unwrap();
        fs::write(root.join("count"), "").unwrap();
        assert!(list_running(&[]).is_empty());
        assert_eq!(fs::read_to_string(root.join("count")).unwrap(), "");
        fs::remove_file(root.join("limactl")).unwrap();
        assert_eq!(list_running(&instances), vec![false; 3]);
    }

    #[test]
    fn private_lima_child_creates_private_files_and_directories() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let shim = root.path().join("limactl");
        fs::write(&shim, "#!/bin/sh\n: > \"$COOP_PRIVATE_LIMA_TEST\"\n/bin/mkdir \"$COOP_PRIVATE_LIMA_TEST-dir\"\n").unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let path = root.path().join("disk");
        let status = private_limactl()
            .unwrap()
            .env("PATH", root.path())
            .env("COOP_PRIVATE_LIMA_TEST", &path)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(root.path().join("disk-dir"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    #[test]
    fn lima_storage_repairs_disk_modes_and_accepts_only_legacy_disk_alias() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let directory = root.path().join("coop-test");
        fs::create_dir(&directory).unwrap();
        for name in ["diffdisk", "basedisk", "ssh.key"] {
            fs::write(directory.join(name), "canary").unwrap();
            fs::set_permissions(directory.join(name), fs::Permissions::from_mode(0o644)).unwrap();
        }
        symlink("diffdisk", directory.join("disk")).unwrap();
        assert_eq!(
            disk_path_at(&directory).unwrap(),
            directory.join("diffdisk")
        );
        seal_instance_storage(&directory).unwrap();
        assert_eq!(
            fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for name in ["diffdisk", "basedisk", "ssh.key"] {
            assert_eq!(
                fs::metadata(directory.join(name))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            assert_eq!(fs::read_to_string(directory.join(name)).unwrap(), "canary");
        }
        fs::remove_file(directory.join("disk")).unwrap();
        let outside = root.path().join("outside");
        fs::write(&outside, "untouched").unwrap();
        symlink(&outside, directory.join("disk")).unwrap();
        assert!(seal_instance_storage(&directory).is_err());
        assert_eq!(fs::read_to_string(outside).unwrap(), "untouched");
    }

    #[test]
    fn backend_lima_state_gates_disk_and_metadata_mutations() {
        use std::os::unix::fs::PermissionsExt as _;

        let Ok(mode) = std::env::var("COOP_TEST_LIMA_STATE") else {
            for mode in [
                "nonzero",
                "malformed",
                "missing_status",
                "absent",
                "Broken",
                "Restarting",
                "Running",
                "Stopped",
            ] {
                let root = tempfile::tempdir().unwrap();
                std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))
                    .unwrap();
                let script = root.path().join("limactl");
                std::fs::write(&script, "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$COOP_TEST_LIMA_CALLS\"\ncase \"$1\" in\n list) case \"$COOP_TEST_LIMA_STATE\" in\n nonzero) exit 2;;\n malformed) echo 'bad json';;\n missing_status) echo '{\"name\":\"coop-test\"}';;\n absent) :;;\n *) printf '{\"name\":\"coop-test\",\"status\":\"%s\",\"sshLocalPort\":2222}\\n' \"$COOP_TEST_LIMA_STATE\";;\n esac;;\n stop) exit 0;;\n delete) rm -rf \"$LIMA_HOME/coop-test\";;\nesac\n").unwrap();
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
                let output = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "lima::tests::backend_lima_state_gates_disk_and_metadata_mutations",
                    ])
                    .env("COOP_TEST_LIMA_STATE", mode)
                    .env("COOP_TEST_LIMA_ROOT", root.path())
                    .env("COOP_TEST_LIMA_CALLS", root.path().join("calls"))
                    .env("LIMA_HOME", root.path().join("lima"))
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
                    "{mode}: stdout={} stderr={}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        };
        let root = PathBuf::from(std::env::var("COOP_TEST_LIMA_ROOT").unwrap());
        run_lima_state_case(&root, &mode);
    }

    fn run_lima_state_case(root: &Path, mode: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        let cfg = CoopConfig::default();
        let backend = crate::backend::LimaBackend::new();
        let inst = Instance {
            name: InstanceName::new("test").unwrap(),
            index: crate::config::InstanceIndex::new(0).unwrap(),
            dir: root.join("instance"),
            image: ImageName::new("default").unwrap(),
            firecracker_control: crate::config::FirecrackerControlMode::LegacyTcp,
        };
        crate::fs_util::private_dir(&inst.dir).unwrap();
        let metadata = inst.dir.join("instance.json");
        inst.save().unwrap();
        let metadata_before = std::fs::read(&metadata).unwrap();
        let lima_dir = root.join("lima/coop-test");
        std::fs::create_dir_all(&lima_dir).unwrap();
        std::fs::set_permissions(root.join("lima"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let disk = lima_dir.join("disk");
        std::fs::write(&disk, "disk sentinel").unwrap();
        std::fs::write(lima_dir.join("lima.yaml"), "disk: \"1GiB\"\n").unwrap();

        let stopped = backend.as_stopped(inst.clone());
        if mode == "Stopped" {
            let stopped = stopped.unwrap();
            backend
                .resize_disk(&cfg, &stopped, crate::config::GiB::new(1).unwrap())
                .unwrap();
            assert_eq!(std::fs::metadata(&disk).unwrap().len(), 1024 * 1024 * 1024);
            std::fs::OpenOptions::new()
                .write(true)
                .open(&disk)
                .unwrap()
                .set_len(crate::config::GIB_BYTES + 4096)
                .unwrap();
            let error = backend
                .resize_disk(&cfg, &stopped, crate::config::GiB::new(1).unwrap())
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "Shrinking is not supported (current image: 1 GiB + 4096 bytes (1073745920 bytes); requested: 1 GiB (1073741824 bytes))"
            );
            assert_eq!(
                std::fs::metadata(&disk).unwrap().len(),
                crate::config::GIB_BYTES + 4096
            );
        } else {
            assert!(stopped.is_err(), "{mode} minted StoppedInstance");
            assert_eq!(std::fs::read_to_string(&disk).unwrap(), "disk sentinel");
        }
        let calls_path = PathBuf::from(std::env::var("COOP_TEST_LIMA_CALLS").unwrap());
        let before = std::fs::read_to_string(&calls_path)
            .unwrap()
            .lines()
            .filter(|call| *call == "list --json")
            .count();
        let running = backend.as_running(&cfg, inst.clone());
        let after = std::fs::read_to_string(&calls_path)
            .unwrap()
            .lines()
            .filter(|call| *call == "list --json")
            .count();
        assert_eq!(
            after - before,
            1,
            "{mode}: running lookup queried Lima twice"
        );
        match mode {
            "Running" => assert_eq!(
                running.unwrap().unwrap().target().connection_description(),
                "127.0.0.1:2222"
            ),
            "Stopped" => assert!(running.unwrap().is_none()),
            "absent" => {
                let error = running.err().unwrap().to_string();
                assert!(error.contains("absent"), "{error}");
                let error = crate::commands::cmd_stop(&backend, &cfg, &inst)
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("absent"), "{error}");
            }
            _ => assert!(running.is_err(), "{mode} was treated as stopped"),
        }
        assert_named_status_uses_one_inventory(&backend, &cfg, &inst, &calls_path, mode);

        let destroyed = backend.destroy_instance(&cfg, &inst);
        if matches!(
            mode,
            "nonzero" | "malformed" | "missing_status" | "Restarting"
        ) {
            assert!(destroyed.is_err(), "{mode} removed metadata");
            assert_eq!(std::fs::read(&metadata).unwrap(), metadata_before);
            assert!(disk.exists());
        } else {
            assert!(destroyed.is_ok(), "{mode}: {destroyed:?}");
            assert!(!metadata.exists());
        }
    }

    fn assert_named_status_uses_one_inventory(
        backend: &crate::backend::LimaBackend,
        cfg: &CoopConfig,
        inst: &Instance,
        calls_path: &Path,
        mode: &str,
    ) {
        let before = std::fs::read_to_string(calls_path)
            .unwrap()
            .lines()
            .filter(|call| *call == "list --json")
            .count();
        let report = backend.status_named(cfg, inst);
        let after = std::fs::read_to_string(calls_path)
            .unwrap()
            .lines()
            .filter(|call| *call == "list --json")
            .count();
        assert_eq!(after - before, 1, "{mode}: named status queried Lima twice");
        match mode {
            "Running" => {
                let report = report.unwrap().unwrap();
                assert!(report.contains("SSH: localhost:2222"), "{report}");
            }
            "Stopped" => assert!(report.unwrap().is_none()),
            _ => assert!(report.is_err(), "{mode} was treated as stopped"),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn completion_instance_names_selects_exact_lima_states() {
        let output = concat!(
            "{\"name\":\"coop-alpha\",\"status\":\"Running\"}\n",
            "{\"name\":\"coop-beta\",\"status\":\"Stopped\"}\n",
            "{\"name\":\"coop-broken\",\"status\":\"Broken\"}\n",
            "{\"name\":\"coop-starting\",\"status\":\"Restarting\"}\n",
            "{\"name\":\"other-vm\",\"status\":\"Running\"}\n",
            "{\"name\":\"coop-builder\",\"status\":\"Running\"}\n",
            "{\"name\":\"coop-invalid name\",\"status\":\"Running\"}\n",
        );
        let names = parse_completion_instance_names(output).unwrap();
        assert_eq!(
            names.running,
            HashSet::from([
                InstanceName::new("alpha").unwrap(),
                InstanceName::new("builder").unwrap(),
            ])
        );
        assert_eq!(
            names.stopped,
            HashSet::from([InstanceName::new("beta").unwrap()])
        );

        let stopped_builder =
            parse_completion_instance_names("{\"name\":\"coop-builder\",\"status\":\"Stopped\"}\n")
                .unwrap();
        assert_eq!(
            stopped_builder.stopped,
            HashSet::from([InstanceName::new("builder").unwrap()])
        );
    }

    #[test]
    fn cloud_init_exit0_done_succeeds() {
        let result = check_cloud_init_output(Some(0), "status: done\n");
        assert!(result.is_ok());
    }

    #[test]
    fn set_yaml_scalar_replaces_top_level_cpus_and_memory() {
        let yaml = "cpus: 2\nmemory: \"4GiB\"\ndisk: \"20GiB\"\n";
        let edited = set_yaml_scalar(yaml, "cpus", "8").unwrap();
        let edited = set_yaml_scalar(&edited, "memory", "\"16GiB\"").unwrap();
        assert!(edited.contains("cpus: 8\n"), "cpus not updated: {edited}");
        assert!(
            edited.contains("memory: \"16GiB\"\n"),
            "memory not updated: {edited}"
        );
        assert!(
            edited.contains("disk: \"20GiB\"\n"),
            "unrelated key changed: {edited}"
        );
    }

    #[test]
    fn set_yaml_scalar_replaces_top_level_disk() {
        let yaml = "cpus: 2\ndisk: \"8GiB\"\nmemory: \"4GiB\"\n";
        let edited = set_yaml_scalar(yaml, "disk", "\"9GiB\"").unwrap();
        assert!(
            edited.contains("disk: \"9GiB\"\n"),
            "disk not updated: {edited}"
        );
        assert!(
            edited.contains("cpus: 2\n") && edited.contains("memory: \"4GiB\"\n"),
            "unrelated keys changed: {edited}"
        );
    }

    #[test]
    fn set_yaml_scalar_returns_none_for_missing_key() {
        assert!(set_yaml_scalar("cpus: 2\n", "memory", "\"4GiB\"").is_none());
    }

    #[test]
    fn set_yaml_scalar_ignores_nested_keys() {
        // A nested `cpus:` (indented) must not be mistaken for the
        // top-level one; the top-level key is what limactl reads.
        let yaml = "provision:\n  cpus: bogus\ncpus: 2\n";
        let edited = set_yaml_scalar(yaml, "cpus", "8").unwrap();
        assert!(
            edited.contains("  cpus: bogus\n"),
            "nested key edited: {edited}"
        );
        assert!(
            edited.contains("cpus: 8\n"),
            "top-level key not edited: {edited}"
        );
    }

    #[test]
    fn resize_disk_rejects_symlink_without_editing_yaml() {
        use std::os::unix::fs::PermissionsExt as _;
        let Ok(root) = std::env::var("COOP_TEST_LIMA_SYMLINK_DISK") else {
            let root = tempfile::tempdir().unwrap();
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "lima::tests::resize_disk_rejects_symlink_without_editing_yaml",
                    "--nocapture",
                ])
                .env("COOP_TEST_LIMA_SYMLINK_DISK", root.path())
                .env("LIMA_HOME", root.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        };
        let root_path = Path::new(&root);
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("sentinel");
        fs::write(&sentinel, b"outside").unwrap();
        let inst = Instance {
            name: InstanceName::new("test").unwrap(),
            index: crate::config::InstanceIndex::new(0).unwrap(),
            dir: root_path.to_path_buf(),
            image: ImageName::new("test.img").unwrap(),
            firecracker_control: crate::config::FirecrackerControlMode::LegacyTcp,
        };
        let inst_dir = root_path.join(lima_name(&inst));
        fs::create_dir_all(&inst_dir).unwrap();
        let yaml_path = inst_dir.join("lima.yaml");
        let original_yaml = "cpus: 2\ndisk: \"1GiB\"\nmemory: \"4GiB\"\n";
        fs::write(&yaml_path, original_yaml).unwrap();
        let disk_path = inst_dir.join("disk");
        std::os::unix::fs::symlink(&sentinel, &disk_path).unwrap();

        let error = resize_disk(&CoopConfig::default(), &inst, GiB::new(2).unwrap()).unwrap_err();
        assert!(
            error.to_string().contains("Unexpected Lima disk alias"),
            "{error:#}"
        );
        assert_eq!(fs::read_to_string(&yaml_path).unwrap(), original_yaml);
        assert_eq!(fs::read(&sentinel).unwrap(), b"outside");
    }

    #[test]
    fn is_top_level_key_matches_only_unindented_exact_key() {
        assert!(is_top_level_key("cpus: 2", "cpus"));
        assert!(is_top_level_key("cpus: null", "cpus"));
        assert!(!is_top_level_key("  cpus: 2", "cpus"));
        assert!(!is_top_level_key("cpuset: 2", "cpus"));
        assert!(!is_top_level_key("# cpus: 2", "cpus"));
        assert!(!is_top_level_key("no colon here", "cpus"));
    }

    #[test]
    fn cloud_init_exit2_degraded_done_succeeds() {
        // Exit 2 = "degraded done" (recoverable deprecation warnings)
        let result = check_cloud_init_output(Some(2), "status: done\n");
        assert!(result.is_ok());
    }

    #[test]
    fn cloud_init_exit1_error_fails() {
        let result = check_cloud_init_output(Some(1), "status: error\n");
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("Provision script failed"));
        assert!(msg.contains("status: error"));
    }

    #[test]
    fn cloud_init_exit0_with_status_error_fails() {
        // Exit 0 but stdout says "status: error" — trust the status text
        let result = check_cloud_init_output(Some(0), "status: error\n");
        assert!(result.is_err());
    }

    #[test]
    fn cloud_init_unknown_exit_code_with_done_succeeds() {
        // Unknown exit code but stdout says done without error
        let result = check_cloud_init_output(Some(42), "status: done\n");
        assert!(result.is_ok());
    }

    #[test]
    fn cloud_init_unknown_exit_code_without_done_fails() {
        let result = check_cloud_init_output(Some(42), "something unexpected\n");
        assert!(result.is_err());
    }

    #[test]
    fn cloud_init_no_exit_code_fails() {
        // Process killed by signal (no exit code)
        let result = check_cloud_init_output(None, "");
        assert!(result.is_err());
    }

    fn profile(name: &str, apt: &[&str], pre: Option<&str>, post: Option<&str>) -> ProfileDef {
        ProfileDef {
            name: name.into(),
            apt_packages: apt.iter().map(|s| (*s).into()).collect(),
            pre_install: pre.map(Into::into),
            post_install: post.map(Into::into),
            marketplaces: Vec::new(),
            plugins: Vec::new(),
        }
    }

    fn no_consecutive_concat(script: &str) {
        for (i, line) in script.lines().enumerate() {
            assert!(
                !line.contains("set -euo pipefail") || line.trim() == "set -euo pipefail",
                "line {}: 'set -euo pipefail' concatenated with other content: {line}",
                i + 1,
            );
        }
    }

    #[test]
    fn template_yaml_serializes_script_as_scalar() {
        let cfg = CoopConfig::default();
        let script =
            "#!/bin/bash\necho safe\nprovision:\n- mode: user\n  script: injected\nvmType: qemu\n";

        let generated = compose_template_yaml(&cfg, script).unwrap();
        let parsed: serde_json::Value = serde_saphyr::from_str(&generated).unwrap();
        assert_eq!(parsed.as_object().unwrap().len(), 11, "{generated}");
        assert_eq!(
            parsed["provision"].as_array().unwrap().len(),
            1,
            "{generated}"
        );
        assert_eq!(parsed["provision"][0]["mode"], "system");
        assert_eq!(
            generated
                .lines()
                .filter(|line| *line == "provision:")
                .count(),
            1
        );
        assert_eq!(parsed["vmType"], "vz");
        assert_eq!(parsed["rosetta"]["enabled"], true);
        assert!(parsed["cpus"].is_number(), "{generated}");
        assert!(parsed["memory"].is_string(), "{generated}");
        assert!(parsed["disk"].is_string(), "{generated}");
        assert_eq!(parsed["images"].as_array().unwrap().len(), 2);
        assert_eq!(
            parsed["images"][0]["location"],
            "https://cloud-images.ubuntu.com/releases/resolute/release/ubuntu-26.04-server-cloudimg-arm64.img"
        );
        assert_eq!(
            parsed["images"][1]["location"],
            "https://cloud-images.ubuntu.com/releases/resolute/release/ubuntu-26.04-server-cloudimg-amd64.img"
        );
        assert_eq!(parsed["param"]["internal_netplanOptional"], "true");
        assert_eq!(parsed["mounts"].as_array().unwrap().len(), 0);

        assert_eq!(parsed["provision"][0]["script"].as_str(), Some(script));
    }

    #[test]
    fn fast_start_template_keeps_ubuntu_netplan_optional() {
        let root = tempfile::tempdir().unwrap();
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.path()),
            ..CoopConfig::default()
        };
        let image = ImageName::new("default").unwrap();
        PrivateDir::create(&cfg.data_dir).unwrap();
        PrivateDir::create(&cfg.images_dir()).unwrap();
        PrivateDir::create(&cfg.image_dir(&image)).unwrap();
        fs::write(cfg.lima_base_path(&image), b"image").unwrap();

        generate_start_template(&cfg, &image).unwrap();
        let generated = fs::read_to_string(cfg.lima_template_path(&image)).unwrap();
        let parsed: serde_json::Value = serde_saphyr::from_str(&generated).unwrap();
        assert_eq!(parsed["param"]["internal_netplanOptional"], "true");
        assert_eq!(parsed["images"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn codex_only_provision_script_excludes_other_installers() {
        let agents = AgentSet::new(vec![AgentId::Codex]).unwrap();
        let script = compose_provision_script_for_agents(
            "ssh-ed25519 AAAA test@test",
            &[],
            &GuestUser::default(),
            &agents,
        );
        assert!(script.contains(SCRIPT_CODEX));
        assert!(script.contains(SCRIPT_CODEX_ACCOUNT));
        assert!(!script.contains(SCRIPT_CLAUDE_CODE));
        assert!(!script.contains(SCRIPT_GROK));
        assert!(script.contains("COOP_HAS_CLAUDE=0"));
        assert!(script.contains("COOP_HAS_CODEX=1"));
        assert!(script.contains("COOP_HAS_GROK=0"));
    }

    #[test]
    fn template_yaml_normalizes_crlf() {
        let cfg = CoopConfig::default();
        for script in [
            "echo one\r\necho two",
            "#!/bin/bash\r\necho one\n\r\necho two\r\n",
        ] {
            let generated = compose_template_yaml(&cfg, script).unwrap();
            let parsed: serde_json::Value = serde_saphyr::from_str(&generated).unwrap();
            assert_eq!(
                parsed["provision"][0]["script"],
                script.replace("\r\n", "\n")
            );
        }
    }

    #[test]
    fn template_yaml_normalizes_profile_post_install_crlf() {
        let cfg = CoopConfig::default();
        let profiles = [profile("custom", &[], None, Some("echo one\r\necho two"))];
        let script = compose_provision_script(
            "ssh-ed25519 AAAA test@test",
            &profiles,
            &GuestUser::default(),
        );
        assert!(script.contains("echo one\r\necho two"));

        let generated = compose_template_yaml(&cfg, &script).unwrap();
        let parsed: serde_json::Value = serde_saphyr::from_str(&generated).unwrap();
        let normalized = parsed["provision"][0]["script"].as_str().unwrap();
        assert!(normalized.contains("echo one\necho two\n"));
        assert!(!normalized.contains('\r'));
    }

    #[test]
    fn template_yaml_rejects_non_lf_yaml_line_breaks() {
        let cfg = CoopConfig::default();

        for line_break in ['\r', '\u{0085}', '\u{2028}', '\u{2029}'] {
            let script = format!("echo before{line_break}echo after");
            assert!(compose_template_yaml(&cfg, &script).is_err());
        }
    }

    #[test]
    fn provision_script_sets_path_via_etc_environment() {
        let script =
            compose_provision_script("ssh-ed25519 AAAA test@test", &[], &GuestUser::default());

        // PATH is set in /etc/environment (pam_env applies it to every SSH
        // session), with the guest home interpolated as a literal path.
        assert!(
            script.contains(
                "sed -i 's|^PATH=\"|PATH=\"/home/ubuntu/.grok/bin:/home/ubuntu/.local/bin:|' /etc/environment"
            ),
            "should prepend ~/.grok/bin and ~/.local/bin to /etc/environment PATH",
        );
        // The old PATH appends to .profile/.bashrc are gone (see issue #248).
        assert!(
            !script.contains(">> \"/home/ubuntu/.profile\"")
                && !script.contains(">> \"/home/ubuntu/.bashrc\""),
            "should no longer append PATH to .profile/.bashrc",
        );
    }

    #[test]
    fn provision_script_chowns_guest_home_recursively() {
        // Image skel files arrive as root; the guest must own their home.
        let script =
            compose_provision_script("ssh-ed25519 AAAA test@test", &[], &GuestUser::default());
        assert!(
            script
                .lines()
                .any(|line| line.trim() == r#"chown -R "ubuntu:ubuntu" "/home/ubuntu""#),
            "guest home must be chowned recursively so image skel files \
             are writable by the guest user:\n{script}"
        );
    }

    #[test]
    fn provision_script_post_install_without_trailing_newline() {
        let profiles = vec![profile("test", &["curl"], None, Some("echo done"))];
        let script = compose_provision_script(
            "ssh-ed25519 AAAA test@test",
            &profiles,
            &GuestUser::default(),
        );

        assert!(
            script.contains("echo done\n"),
            "post_install should end with newline",
        );
        no_consecutive_concat(&script);
    }

    #[test]
    fn provision_script_pre_install_without_trailing_newline() {
        let profiles = vec![profile(
            "test",
            &[],
            Some("curl -fsSL https://example.com | bash"),
            None,
        )];
        let script = compose_provision_script(
            "ssh-ed25519 AAAA test@test",
            &profiles,
            &GuestUser::default(),
        );

        assert!(
            script.contains("| bash\n"),
            "pre_install should end with newline",
        );
        no_consecutive_concat(&script);
    }

    #[test]
    fn provision_script_multiple_profiles_separated() {
        let profiles = vec![
            profile("a", &[], None, Some("echo a-done")),
            profile("b", &[], None, Some("echo b-done")),
        ];
        let script = compose_provision_script(
            "ssh-ed25519 AAAA test@test",
            &profiles,
            &GuestUser::default(),
        );

        assert!(script.contains("echo a-done\n"));
        assert!(script.contains("echo b-done\n"));
        for line in script.lines() {
            assert!(
                !(line.contains("a-done") && line.contains("b-done")),
                "two post_install scripts concatenated on one line",
            );
        }
    }

    #[test]
    fn provision_script_installs_codex() {
        let script =
            compose_provision_script("ssh-ed25519 AAAA test@test", &[], &GuestUser::default());

        assert!(
            script.contains("Installing Codex CLI"),
            "Lima provision script should install Codex CLI",
        );
        assert!(
            script.contains("Installing codex-account shortcut"),
            "Lima provision script should install Codex account-auth wrapper",
        );
        assert!(
            script.contains("exec codex-account --dangerously-bypass-approvals-and-sandbox"),
            "codex-yolo should route through the account wrapper so keyring \
             mode works from an in-guest shell",
        );
    }

    #[test]
    fn provision_script_installs_grok() {
        let script =
            compose_provision_script("ssh-ed25519 AAAA test@test", &[], &GuestUser::default());

        assert!(
            script.contains("Installing Grok Build CLI"),
            "Lima provision script should install Grok Build CLI",
        );
        assert!(
            script.contains("https://x.ai/cli/install.sh"),
            "Lima provision script should use the official Grok installer",
        );
    }

    // ── inject_mounts ───────────────────────────────────────────

    #[test]
    fn inject_mounts_single() {
        let yaml = "mountType: \"virtiofs\"\nmounts: []\n";
        let mounts = vec![crate::config::Mount {
            host_path: "/home/user/project".into(),
            guest_path: crate::workspace::default_workspace_path(),
        }];
        let result = super::inject_mounts(yaml, &mounts).unwrap();
        assert!(
            result.contains("location: \"/home/user/project\""),
            "missing host path: {result}"
        );
        assert!(
            result.contains("mountPoint: \"/workspace\""),
            "missing guest path: {result}"
        );
        assert!(
            result.contains("writable: true"),
            "missing writable flag: {result}"
        );
        assert!(
            !result.contains("mounts: []"),
            "empty mounts not replaced: {result}"
        );
    }

    #[test]
    fn inject_mounts_multiple() {
        let yaml = "mounts: []\n";
        let mounts = vec![
            crate::config::Mount {
                host_path: "/a".into(),
                guest_path: crate::workspace::default_workspace_path(),
            },
            crate::config::Mount {
                host_path: "/b".into(),
                guest_path: crate::paths::GuestPath::absolute("/data").unwrap(),
            },
        ];
        let result = super::inject_mounts(yaml, &mounts).unwrap();
        assert!(result.contains("location: \"/a\""), "missing /a: {result}");
        assert!(result.contains("location: \"/b\""), "missing /b: {result}");
        assert!(
            result.contains("mountPoint: \"/data\""),
            "missing /data: {result}"
        );
    }

    #[test]
    fn inject_mounts_preserves_surrounding_yaml() {
        let yaml = "vmType: \"vz\"\nmounts: []\ncontainerd:\n  system: false\n";
        let mounts = vec![crate::config::Mount {
            host_path: "/x".into(),
            guest_path: crate::paths::GuestPath::absolute("/y").unwrap(),
        }];
        let result = super::inject_mounts(yaml, &mounts).unwrap();
        assert!(result.contains("vmType: \"vz\""), "lost vmType: {result}");
        assert!(result.contains("containerd:"), "lost containerd: {result}");
    }

    #[test]
    fn inject_mounts_escapes_yaml_significant_paths() {
        for (host, guest) in [
            ("/tmp/a\"quote", "/work\"quote"),
            ("/tmp/a\\backslash", "/work\\backslash"),
            (
                "/tmp/a\nmounts:\n- location: /outside",
                "/work\n  writable: false",
            ),
            ("/tmp/a:#[]{}!,", "/work:#[]{}!,"),
        ] {
            let mounts = [crate::config::Mount {
                host_path: host.into(),
                guest_path: crate::paths::GuestPath::absolute(guest).unwrap(),
            }];
            let generated = super::inject_mounts("vmType: vz\nmounts: []\n", &mounts).unwrap();
            let parsed: serde_json::Value = serde_saphyr::from_str(&generated).unwrap();
            let entries = parsed["mounts"].as_array().unwrap();
            assert_eq!(entries.len(), 1, "{generated}");
            assert_eq!(entries[0]["location"].as_str(), Some(host), "{generated}");
            assert_eq!(
                entries[0]["mountPoint"].as_str(),
                Some(guest),
                "{generated}"
            );
            assert_eq!(entries[0]["writable"].as_bool(), Some(true), "{generated}");
        }
    }

    #[test]
    fn start_template_escapes_image_path() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let cfg = crate::config::CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.path().join("a\"b\nextra: true")),
            ..crate::config::CoopConfig::default()
        };
        let image = crate::config::ImageName::new("default").unwrap();
        let disk = cfg.lima_base_path(&image);
        std::fs::create_dir_all(disk.parent().unwrap()).unwrap();
        std::fs::write(&disk, "disk").unwrap();
        crate::fs_util::private_dir(&cfg.data_dir).unwrap();
        crate::fs_util::private_dir(&cfg.images_dir()).unwrap();

        super::generate_start_template(&cfg, &image).unwrap();
        let generated = std::fs::read_to_string(cfg.lima_template_path(&image)).unwrap();
        let parsed: serde_json::Value = serde_saphyr::from_str(&generated).unwrap();
        assert_eq!(parsed["images"][0]["location"].as_str(), disk.to_str());
        assert_eq!(parsed["mounts"].as_array().unwrap().len(), 0);
        assert_eq!(parsed["video"]["display"].as_str(), Some("none"));
    }

    #[test]
    fn start_template_rejects_symlinked_base_image() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.path().join("data")),
            ..CoopConfig::default()
        };
        let image = ImageName::new("default").unwrap();
        PrivateDir::create(&cfg.data_dir).unwrap();
        PrivateDir::create(&cfg.images_dir()).unwrap();
        PrivateDir::create(&cfg.image_dir(&image)).unwrap();
        let outside = root.path().join("outside.img");
        fs::write(&outside, b"outside").unwrap();
        symlink(&outside, cfg.lima_base_path(&image)).unwrap();

        assert!(generate_start_template(&cfg, &image).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"outside");
        assert!(!cfg.lima_template_path(&image).exists());
    }

    #[test]
    fn instance_template_reads_held_file_after_name_is_replaced() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let image_dir_path = root.path().join("image");
        let image_dir = PrivateDir::create(&image_dir_path).unwrap();
        let template_path = image_dir_path.join("lima-template.yaml");
        fs::write(&template_path, "mounts: []\n# original\n").unwrap();
        let mut held = image_dir
            .open_regular(OsStr::new("lima-template.yaml"))
            .unwrap();
        fs::rename(&template_path, image_dir_path.join("old.yaml")).unwrap();
        let outside = root.path().join("outside.yaml");
        fs::write(&outside, "mounts: []\n# outside\n").unwrap();
        symlink(&outside, &template_path).unwrap();
        let inst = Instance {
            name: InstanceName::new("test").unwrap(),
            index: crate::config::InstanceIndex::new(0).unwrap(),
            dir: root.path().join("instance"),
            image: ImageName::new("default").unwrap(),
            firecracker_control: crate::config::FirecrackerControlMode::LegacyTcp,
        };
        let mounts = [crate::config::Mount {
            host_path: root.path().into(),
            guest_path: crate::workspace::default_workspace_path(),
        }];
        let generated = instance_template(&inst, &mounts, &mut held, &template_path).unwrap();
        let content = fs::read_to_string(generated).unwrap();
        assert!(content.contains("# original"));
        assert!(!content.contains("# outside"));
    }

    #[test]
    fn lima_image_templates_require_at_least_version_2_1_3() {
        for version in ["1.0.2", "2.1.2", "2.1.3-rc.1"] {
            let output = format!("limactl version {version}\n");
            let error = require_template_lima_version(output.as_bytes()).unwrap_err();
            let message = error.to_string();
            assert!(
                message.contains("requires Lima 2.1.3 or newer"),
                "{message}"
            );
            assert!(message.contains(version), "{message}");
            assert!(message.contains("brew upgrade lima"), "{message}");
        }

        for version in ["2.1.3", "2.1.3+build", "2.3.0", "3.0.0"] {
            let output = format!("limactl version {version}\n");
            assert_eq!(
                require_template_lima_version(output.as_bytes()).unwrap(),
                Version::parse(version).unwrap()
            );
        }
    }

    #[test]
    fn lima_image_templates_reject_unknown_version_output() {
        for output in [b"".as_slice(), b"limactl version unknown\n", b"\xff"] {
            let error = require_template_lima_version(output).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("Could not determine the Lima version")
            );
        }
    }

    #[test]
    fn commit_disk_preserves_sparse_allocation() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let Ok(root) = std::env::var("COOP_TEST_LIMA_SPARSE_ROOT") else {
            let root = tempfile::tempdir().unwrap();
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
            let shim = root.path().join("limactl");
            fs::write(
                &shim,
                "#!/bin/sh\ntest \"$1\" = --version || exit 1\necho 'limactl version 2.1.2'\n",
            )
            .unwrap();
            fs::set_permissions(shim, fs::Permissions::from_mode(0o700)).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "lima::tests::commit_disk_preserves_sparse_allocation",
                ])
                .env("COOP_TEST_LIMA_SPARSE_ROOT", root.path())
                .env("LIMA_HOME", root.path().join("lima"))
                .env("PATH", root.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        };
        let root = Path::new(&root);
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.join("data")),
            ..CoopConfig::default()
        };
        let image = ImageName::new("default").unwrap();
        PrivateDir::create(&cfg.data_dir).unwrap();
        PrivateDir::create(&cfg.images_dir()).unwrap();
        let lima_home = PrivateDir::create(&root.join("lima")).unwrap();
        lima_home.create_child(OsStr::new("coop-test")).unwrap();
        let disk = root.join("lima/coop-test/disk");
        let source = File::create(&disk).unwrap();
        source.set_len(64 * 1024 * 1024).unwrap();
        let inst = Instance {
            name: InstanceName::new("test").unwrap(),
            index: crate::config::InstanceIndex::new(0).unwrap(),
            dir: root.join("instance"),
            image: image.clone(),
            firecracker_control: crate::config::FirecrackerControlMode::LegacyTcp,
        };
        let metadata = TemplateConfig {
            version: TEMPLATE_VERSION,
            agents: crate::agents::AgentSet::default(),
            created: utc_timestamp(),
            install_script_hash: Sha256Hash::of("fixture"),
            profiles: Vec::new(),
            extra_packages: Vec::new(),
            post_install_hash: None,
            marketplaces: Vec::new(),
            plugins: Vec::new(),
            codex_marketplaces: Vec::new(),
            codex_plugins: Vec::new(),
            grok_marketplaces: Vec::new(),
            grok_plugins: Vec::new(),
            guest_user: GuestUser::default(),
            capabilities: std::collections::BTreeSet::new(),
        };
        let error = commit_disk(&cfg, &inst, &image, &metadata).unwrap_err();
        assert!(error.to_string().contains("requires Lima 2.1.3 or newer"));
        assert!(!cfg.image_dir(&image).exists());

        fs::write(
            root.join("limactl"),
            "#!/bin/sh\ntest \"$1\" = --version || exit 1\necho 'limactl version 2.1.3'\n",
        )
        .unwrap();
        commit_disk(&cfg, &inst, &image, &metadata).unwrap();
        let copied = fs::metadata(cfg.lima_base_path(&image)).unwrap();
        assert_eq!(copied.len(), 64 * 1024 * 1024);
        assert!(
            copied.blocks() * 512 < copied.len() / 4,
            "copy densified sparse disk"
        );
    }

    #[test]
    fn extract_lima_error_picks_fatal() {
        let stderr = r#"time="..." level=info msg="Starting the instance"
time="..." level=info msg="Attempting to download the image"
time="..." level=fatal msg="disk too small: 1G < 20G"
"#;
        let result = super::extract_lima_error(stderr);
        assert!(result.contains("disk too small"), "got: {result}");
        assert!(
            !result.contains("level="),
            "should strip logfmt prefix: {result}"
        );
    }

    #[test]
    fn extract_lima_error_empty_on_info_only() {
        let stderr = "time=\"...\" level=info msg=\"all good\"\n";
        assert!(super::extract_lima_error(stderr).is_empty());
    }

    #[test]
    fn extract_logfmt_msg_handles_escaped_quotes() {
        let line = r#"time="..." level=fatal msg="path \"foo\" not found""#;
        let msg = super::extract_logfmt_msg(line).unwrap();
        assert_eq!(msg, r#"path "foo" not found"#);
    }

    #[test]
    fn base_image_size_gib_exact() {
        let dir = tempfile::TempDir::new().unwrap();
        let img = dir.path().join("base.img");
        // Write exactly 20 GiB of zeros (sparse file)
        let f = std::fs::File::create(&img).unwrap();
        f.set_len(20 * 1024 * 1024 * 1024).unwrap();
        let gib = super::base_image_size_gib(&f).unwrap();
        assert_eq!(gib.as_u32(), 20);
    }

    #[test]
    fn base_image_size_gib_rounds_up() {
        let dir = tempfile::TempDir::new().unwrap();
        let img = dir.path().join("base.img");
        // 20 GiB + 1 byte → should round up to 21
        let f = std::fs::File::create(&img).unwrap();
        f.set_len(20 * 1024 * 1024 * 1024 + 1).unwrap();
        let gib = super::base_image_size_gib(&f).unwrap();
        assert_eq!(gib.as_u32(), 21);
    }

    #[test]
    fn base_image_size_gib_zero_length() {
        let dir = tempfile::TempDir::new().unwrap();
        let img = dir.path().join("empty.img");
        let file = std::fs::File::create(&img).unwrap();
        assert!(super::base_image_size_gib(&file).is_err());
    }

    #[test]
    fn requested_instance_disk_never_underallocates_base_image() {
        let base = GiB::new(21).unwrap();
        assert_eq!(super::choose_instance_disk_size(base, None), base);
        assert_eq!(super::choose_instance_disk_size(base, GiB::new(20)), base);
        assert_eq!(
            super::choose_instance_disk_size(base, GiB::new(22)),
            GiB::new(22).unwrap()
        );
    }

    // ── parse_ssh_config_port ───────────────────────────────────

    #[test]
    fn parse_ssh_config_port_typical_lima_output() {
        let content = "\
# This SSH config file can be passed to 'ssh -F'.
# This file is created by Lima.

Host lima-coop-myinst
  IdentityFile \"/Users/me/.lima/_config/user\"
  User myuser
  Hostname 127.0.0.1
  Port 60022
  StrictHostKeyChecking no
";
        assert_eq!(super::parse_ssh_config_port(content), Some(60022));
    }

    #[test]
    fn parse_ssh_config_port_missing_returns_none() {
        let content = "\
Host lima-coop-myinst
  User myuser
  Hostname 127.0.0.1
";
        assert!(super::parse_ssh_config_port(content).is_none());
    }

    #[test]
    fn parse_ssh_config_port_empty_returns_none() {
        assert!(super::parse_ssh_config_port("").is_none());
    }

    #[test]
    fn parse_ssh_config_port_zero_rejected() {
        // A zero port would be a degenerate value; treat as "not ready".
        let content = "Host h\n  Port 0\n";
        assert!(super::parse_ssh_config_port(content).is_none());
    }

    #[test]
    fn parse_ssh_config_port_case_insensitive() {
        let content = "  port 60022\n";
        assert_eq!(super::parse_ssh_config_port(content), Some(60022));
    }

    #[test]
    fn parse_ssh_config_port_ignores_unrelated_directives() {
        // Other directives that share a prefix or contain "Port" as a
        // substring must not be misread as the Port directive.
        let content = "\
Host h
  LocalForward 8080 127.0.0.1:8080
  PortForwarding yes
  Port 60022
";
        assert_eq!(super::parse_ssh_config_port(content), Some(60022));
    }

    #[test]
    fn parse_ssh_config_port_out_of_range_rejected() {
        let content = "Host h\n  Port 99999\n";
        assert!(super::parse_ssh_config_port(content).is_none());
    }

    #[test]
    fn lima_state_parses_known_states() {
        assert_eq!(LimaState::from_status_str("Running"), LimaState::Running);
        assert_eq!(LimaState::from_status_str("Stopped"), LimaState::Stopped);
        assert_eq!(LimaState::from_status_str("Broken"), LimaState::Broken);
    }

    #[test]
    fn lima_state_preserves_unknown_status() {
        assert_eq!(
            LimaState::from_status_str("Restarting"),
            LimaState::Unknown("Restarting".to_string()),
        );
    }

    #[test]
    fn lima_state_display_roundtrips_status_text() {
        assert_eq!(LimaState::Running.to_string(), "Running");
        assert_eq!(LimaState::Stopped.to_string(), "Stopped");
        assert_eq!(LimaState::Broken.to_string(), "Broken");
        assert_eq!(
            LimaState::Unknown("Restarting".to_string()).to_string(),
            "Restarting"
        );
    }
}
