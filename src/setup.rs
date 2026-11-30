use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io;
#[cfg(target_os = "linux")]
use std::io::Write as _;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::cmd::Cmd;
#[cfg(target_os = "linux")]
use crate::config::Instance;
use crate::config::{CoopConfig, ImageName};
use crate::guest::{
    DOCKER_PACKAGES, GH_PACKAGES, GuestUser, ProfileDef, SCRIPT_CLAUDE_CODE, SCRIPT_CODEX,
    SCRIPT_CODEX_ACCOUNT, SCRIPT_DOCKER_REPO, SCRIPT_GH_REPO, SCRIPT_GROK, resolve_profiles,
};
#[cfg(target_os = "linux")]
use crate::instance_name::GuestHostname;
use crate::setup_tool::SetupTool;
use crate::sha256_hash::Sha256Hash;

// A generous cap keeps routine package/image builds compatible while ensuring
// an unattended stuck setup child eventually releases its process group.
pub(crate) const SETUP_TOOL_DEADLINE: Duration = Duration::from_secs(6 * 60 * 60);

// Path-style URL: the bucket name contains dots, so virtual-hosted HTTPS
// (`https://spec.ccfc.min.s3.amazonaws.com`) fails TLS wildcard-cert matching.
const S3_BUCKET: &str = "https://s3.amazonaws.com/spec.ccfc.min";
const GH_RELEASES: &str = "https://github.com/firecracker-microvm/firecracker/releases";
const FIRECRACKER_ARCHIVE_MAX_BYTES: u64 = 128 * 1024 * 1024;

#[cfg(target_os = "linux")]
const BUILDER_BOOTSTRAP_UNIT: &str = "[Unit]\nDescription=Prepare coop image builder SSH\nWants=systemd-networkd.service\nAfter=systemd-networkd.service\n\n[Service]\nType=oneshot\nExecStart=/bin/bash /root/coop-builder-bootstrap.sh\n\n[Install]\nWantedBy=multi-user.target\n";

#[cfg(target_os = "linux")]
const BUILDER_BOOTSTRAP_SCRIPT: &str = r"#!/bin/bash
set -euo pipefail
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export DEBIAN_FRONTEND=noninteractive
export DPKG_OPTIONS='--force-confnew'
sed -i 's|http://|https://|g' /etc/apt/sources.list.d/ubuntu.sources 2>/dev/null || true
sed -i 's|http://|https://|g' /etc/apt/sources.list 2>/dev/null || true
for attempt in 1 2 3; do
    if apt-get update -qq -o Acquire::Retries=3; then break; fi
    if [[ $attempt == 3 ]]; then exit 1; fi
    sleep 5
done
apt-get install -y -qq -o Acquire::Retries=3 -o Dpkg::Options::=--force-confnew --no-install-recommends openssh-server
mkdir -p /run/sshd /etc/ssh/sshd_config.d
cat > /etc/ssh/sshd_config.d/99-coop-builder.conf <<'EOF'
PermitRootLogin prohibit-password
PubkeyAuthentication yes
EOF
systemctl enable --now ssh.service
touch /run/coop-builder-ready
";

/// Monotonic version bumped when the base install script changes
/// in a way that requires rebuilding templates.
pub const TEMPLATE_VERSION: u32 = 3;

// ── Public types ──────────────────────────────────────────────

pub struct SetupOptions {
    pub skip_confirm: bool,
    pub rebuild: bool,
    pub agents: Option<crate::agents::AgentSet>,
    pub profiles: Vec<ProfileDef>,
    pub extra_packages: Vec<String>,
    pub post_install: Option<PathBuf>,
    pub image: ImageName,
    pub guest_user: GuestUser,
    pub builder_timeout: Option<Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExplicitSetupInputSupport {
    Supported,
    #[cfg(any(target_os = "macos", test))]
    UnsupportedByLima,
}

#[cfg(target_os = "macos")]
pub(crate) const PLATFORM_EXPLICIT_SETUP_INPUT_SUPPORT: ExplicitSetupInputSupport =
    ExplicitSetupInputSupport::UnsupportedByLima;

#[cfg(not(target_os = "macos"))]
pub(crate) const PLATFORM_EXPLICIT_SETUP_INPUT_SUPPORT: ExplicitSetupInputSupport =
    ExplicitSetupInputSupport::Supported;

pub(crate) fn validate_explicit_setup_inputs<T>(
    support: ExplicitSetupInputSupport,
    extra_packages: &[String],
    post_install: Option<&T>,
) -> Result<()> {
    if support == ExplicitSetupInputSupport::Supported {
        return Ok(());
    }

    let mut unsupported = Vec::new();
    if !extra_packages.is_empty() {
        unsupported.push("--extra-packages");
    }
    if post_install.is_some() {
        unsupported.push("--post-install");
    }
    if unsupported.is_empty() {
        return Ok(());
    }

    let options = unsupported.join(" and ");
    bail!(
        "setup {kind} {options} {verb} not supported by the Lima backend; \
         {pronoun} available only on Linux/Firecracker",
        kind = if unsupported.len() == 1 {
            "option"
        } else {
            "options"
        },
        verb = if unsupported.len() == 1 { "is" } else { "are" },
        pronoun = if unsupported.len() == 1 {
            "it is"
        } else {
            "they are"
        },
    )
}

/// Persisted template configuration (profiles, packages, hashes).
///
/// `guest_user` is set at setup time and immutable for the image's
/// lifetime — `coop start`/`shell`/`exec` read it from here rather
/// than accepting a flag. Existing `template-config.json` files
/// without the field deserialize via `GuestUser::default()` to the
/// historical `ubuntu` user.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateConfig {
    pub version: u32,
    #[serde(default)]
    pub(crate) agents: crate::agents::AgentSet,
    pub created: String,
    pub install_script_hash: Sha256Hash,
    pub profiles: Vec<String>,
    pub extra_packages: Vec<String>,
    pub post_install_hash: Option<Sha256Hash>,
    #[serde(default)]
    pub marketplaces: Vec<String>,
    #[serde(default)]
    pub plugins: Vec<String>,
    #[serde(default)]
    pub codex_marketplaces: Vec<String>,
    #[serde(default)]
    pub codex_plugins: Vec<String>,
    #[serde(default)]
    pub grok_marketplaces: Vec<String>,
    #[serde(default)]
    pub grok_plugins: Vec<String>,
    #[serde(default)]
    pub guest_user: GuestUser,
    /// Guest facilities that host-side lifecycle features may depend on.
    /// Missing on older images, which must conservatively mean unsupported.
    #[serde(default)]
    pub capabilities: BTreeSet<ImageCapability>,
    /// Whether the disk came from setup or was saved from a project VM.
    /// Older records have unknown provenance and must not be rebuilt implicitly.
    #[serde(default)]
    pub origin: ImageOrigin,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageOrigin {
    #[default]
    Unknown,
    Built,
    Committed,
}

const FIRECRACKER_VSOCK_SOCKET_UNIT: &str = "[Unit]\n\
Description=coop SSH over Firecracker vsock\n\n\
[Socket]\n\
ListenStream=vsock::22\n\n\
[Install]\n\
WantedBy=sockets.target\n";

const FIRECRACKER_VSOCK_SERVICE_UNIT: &str = "[Unit]\n\
Description=Forward coop Firecracker vsock connections to SSH\n\
Requires=ssh.service\n\
After=ssh.service\n\n\
[Service]\n\
Type=notify\n\
ExecStart=/usr/lib/systemd/systemd-socket-proxyd 127.0.0.1:22\n\
PrivateTmp=yes\n\
PrivateNetwork=no\n";

/// A durable promise made by an image's guest filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageCapability {
    /// The canonical enabled `AF_VSOCK` SSH listener and its direct packaged
    /// dependencies are present. Runtime health is still proved by SSH
    /// readiness when the VM boots.
    FirecrackerVsockSsh,
    /// The published image has an executable guest resize2fs at the fixed
    /// path used by Firecracker's online root growth gate.
    FirecrackerOnlineExt4Growth,
    /// Per-instance IP and hostname are applied inside the guest before
    /// systemd-networkd starts; the host need not mount the copied disk.
    FirecrackerGuestNetwork,
}

impl TemplateConfig {
    pub fn load_for(cfg: &CoopConfig, image: &ImageName) -> Result<Self> {
        let path = cfg.template_config_path_for(image);
        let directory = crate::fs_util::PrivateDir::open_existing(&cfg.image_dir(image))?;
        let content = directory
            .read_to_string(std::ffi::OsStr::new("template-config.json"))
            .with_context(|| format!("Failed to read {}", path.display()))?;
        serde_json::from_str(&content)
            .with_context(|| format!("Failed to parse {}", path.display()))
    }

    pub fn save_for(&self, cfg: &CoopConfig, image: &ImageName) -> Result<()> {
        let path = cfg.template_config_path_for(image);
        let json =
            serde_json::to_string_pretty(self).context("Failed to serialize template config")?;
        crate::fs_util::atomic_write_json(&path, &json)
            .with_context(|| format!("Failed to write {}", path.display()))?;
        tracing::debug!("Wrote template config to {}", path.display());
        Ok(())
    }
}

/// Resolve a setup selector while the image publication lock is held.
/// A readable legacy record defaults to all agents; a damaged record for an
/// existing disk cannot safely tell us which agents to preserve.
pub(crate) fn resolve_image_agents(
    cfg: &CoopConfig,
    image: &ImageName,
    disk_exists: bool,
    requested: Option<&crate::agents::AgentSet>,
    rebuild: bool,
) -> Result<crate::agents::AgentSet> {
    if !disk_exists {
        return Ok(requested.cloned().unwrap_or_default());
    }
    match TemplateConfig::load_for(cfg, image) {
        Ok(existing) => {
            if let Some(requested) = requested {
                if disk_exists && !rebuild && requested != &existing.agents {
                    bail!(
                        "Image '{image}' contains {}; changing its agent set requires \
                         `coop setup --image {image} --agent {} --rebuild` or a new image name",
                        existing.agents.names(),
                        requested.names().replace(',', " --agent "),
                    );
                }
                Ok(requested.clone())
            } else {
                Ok(existing.agents)
            }
        }
        Err(error) if disk_exists && !rebuild => {
            bail!(
                "Image '{image}' exists but its metadata cannot be read ({error:#}); \
                 use `coop setup --image {image} --rebuild` to replace it"
            )
        }
        Err(_) => Ok(requested.cloned().unwrap_or_default()),
    }
}

/// Early, read-only selection check. The image lock path repeats this check
/// immediately before any build or publication side effect.
pub(crate) fn preflight_setup_agent_selection(
    cfg: &CoopConfig,
    opts: &SetupOptions,
) -> Result<crate::agents::AgentSet> {
    #[cfg(target_os = "macos")]
    let disk_exists = cfg.lima_base_path(&opts.image).exists();
    #[cfg(not(target_os = "macos"))]
    let disk_exists = cfg.template_path_for(&opts.image).exists();
    resolve_image_agents(
        cfg,
        &opts.image,
        disk_exists,
        opts.agents.as_ref(),
        opts.rebuild,
    )
}

// ── Public entry points ───────────────────────────────────────

/// Run the full setup: check prerequisites, install Firecracker,
/// fetch kernel, and build template rootfs.
#[cfg(target_os = "linux")]
pub fn run(cfg: &CoopConfig, opts: &SetupOptions) -> Result<()> {
    preflight_setup_agent_selection(cfg, opts)?;
    execute_setup_phases(
        || preflight_bootstrap(cfg),
        || {
            crate::fs_util::private_dir(&cfg.data_dir)
                .context("Failed to create data directory")?;
            let lock = crate::fs_util::lock_sibling_bounded(
                &cfg.data_dir.join("setup"),
                Duration::from_secs(30),
            )?;
            check_host_requirements()?;
            install_system_packages(cfg, opts.skip_confirm)?;
            Ok(lock)
        },
        |_| preflight_image_tools(cfg),
        |_| {
            for prefix in [
                ".coop-firecracker-download-",
                ".coop-firecracker-extract-",
                ".coop-firecracker-stage-",
                ".coop-rootfs-download-",
            ] {
                cleanup_stale_staging(&cfg.data_dir, prefix)?;
            }
            crate::private_storage::prepare(cfg)
                .context("Failed to prepare private coop storage")?;
            ensure_kvm_access(opts.skip_confirm)?;
            install_firecracker(cfg, opts.skip_confirm)?;
            fetch_kernel(cfg, opts.skip_confirm)?;
            build_or_check_template(cfg, opts)
        },
    )?;

    eprintln!(
        "\nSetup complete. VM artifacts are in {}/; the managed Firecracker/jailer pair is in {}/.",
        cfg.data_dir.display(),
        crate::firecracker_install::release_dir().display()
    );
    eprintln!("Run `coop up` in a project directory to launch a VM.");
    Ok(())
}

#[cfg(target_os = "linux")]
fn execute_setup_phases<Bootstrap>(
    bootstrap_preflight: impl FnOnce() -> Result<()>,
    bootstrap_effect: impl FnOnce() -> Result<Bootstrap>,
    image_preflight: impl FnOnce(&Bootstrap) -> Result<()>,
    image_effect: impl FnOnce(&Bootstrap) -> Result<()>,
) -> Result<()> {
    bootstrap_preflight()?;
    crate::signal::check_shutdown()?;
    let bootstrap = bootstrap_effect()?;
    crate::signal::check_shutdown()?;
    image_preflight(&bootstrap)?;
    crate::signal::check_shutdown()?;
    image_effect(&bootstrap)
}

#[cfg(target_os = "linux")]
const BOOTSTRAP_TOOLS: &[SetupTool] = &[SetupTool::Sudo, SetupTool::Curl, SetupTool::Timeout];

#[cfg(target_os = "linux")]
const PACKAGE_PREREQUISITES: &[SetupTool] = &[
    SetupTool::Setfacl,
    SetupTool::Unsquashfs,
    SetupTool::MkfsExt4,
];

#[cfg(target_os = "linux")]
const IMAGE_TOOLS: &[SetupTool] = &[
    SetupTool::Sudo,
    SetupTool::Timeout,
    SetupTool::Curl,
    SetupTool::Tar,
    SetupTool::Gzip,
    SetupTool::Chmod,
    SetupTool::Rm,
    SetupTool::Unsquashfs,
    SetupTool::SshKeygen,
    SetupTool::Mkdir,
    SetupTool::Install,
    SetupTool::Mv,
    SetupTool::Tee,
    SetupTool::Chroot,
    SetupTool::Rmdir,
    SetupTool::MkfsExt4,
    SetupTool::E2fsck,
    SetupTool::Resize2fs,
];

#[cfg(target_os = "linux")]
pub(crate) fn preflight_bootstrap(cfg: &CoopConfig) -> Result<()> {
    crate::firecracker_install::require_managed_path(&cfg.firecracker_bin)?;
    for tool in BOOTSTRAP_TOOLS {
        tool.resolve()?;
    }
    // Check package prerequisites without granting PATH lookup authority.
    let missing = PACKAGE_PREREQUISITES
        .iter()
        .map(|tool| tool.resolve_if_present().map_err(anyhow::Error::from))
        .collect::<Result<Vec<_>>>()?
        .iter()
        .any(Option::is_none);
    let missing_transport = [
        crate::openssh::OpenSshTool::Ssh,
        crate::openssh::OpenSshTool::Scp,
        crate::openssh::OpenSshTool::Rsync,
    ]
    .into_iter()
    .map(|tool| crate::openssh::prerequisite_available(tool, &cfg.ssh.host_tools))
    .collect::<Result<Vec<_>>>()?
    .iter()
    .any(|available| !available);
    if missing || missing_transport {
        SetupTool::AptGet
            .resolve()
            .context("Install the missing packages manually if apt-get is unavailable")?;
        crate::setup_tool::validate_apt_configuration()?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn preflight_image_tools(cfg: &CoopConfig) -> Result<()> {
    for tool in IMAGE_TOOLS {
        tool.resolve()?;
    }
    for tool in [
        crate::openssh::OpenSshTool::Ssh,
        crate::openssh::OpenSshTool::Scp,
        crate::openssh::OpenSshTool::Rsync,
    ] {
        crate::openssh::resolve(tool, &cfg.ssh.host_tools)?;
    }
    if !has_kvm_access(Path::new("/dev/kvm")) && SetupTool::Setfacl.resolve_if_present()?.is_none()
    {
        SetupTool::Usermod.resolve()?;
        SetupTool::Id.resolve()?;
    }
    Ok(())
}

/// Create an instance rootfs from the template.
///
/// Copies the template to the instance path, optionally resizing
/// if `disk_gib` is larger than the template.
#[cfg(target_os = "linux")]
pub fn create_instance(
    cfg: &CoopConfig,
    inst: &Instance,
    disk_gib: Option<crate::config::GiB>,
) -> Result<()> {
    let template = cfg.template_path_for(&inst.image);
    let rootfs = inst.rootfs_path();

    if !template.exists() {
        bail!(
            "No image '{}' found at {}.\n\
             Run `coop setup --image {}` first.",
            inst.image,
            template.display(),
            inst.image,
        );
    }

    let template_bytes = std::fs::metadata(&template)
        .with_context(|| format!("Failed to stat {}", template.display()))?
        .len();
    if disk_gib.is_some_and(|size| size.as_bytes() > template_bytes)
        && !TemplateConfig::load_for(cfg, &inst.image)?
            .capabilities
            .contains(&ImageCapability::FirecrackerOnlineExt4Growth)
    {
        bail!(
            "Image '{}' has not been verified to contain guest resize2fs; rebuild a base image, or boot a new instance at the image's own size, install e2fsprogs, and commit a new image before requesting a larger disk",
            inst.image
        );
    }

    // Remove existing instance rootfs if present (may be root-owned)
    crate::privileged_disk::remove(&rootfs)?;

    tracing::info!("Creating instance '{}' from template", inst.name);
    reflink_copy(&template, &rootfs).context("Failed to copy template to instance")?;
    crate::disk_growth::clear(inst)?;

    // The image file, including committed images, is authoritative. Config
    // describes the setup default and may differ from this image's length.
    if let Some(requested) = disk_gib {
        if requested.as_bytes() < template_bytes {
            tracing::warn!(
                "Requested disk size ({}) < template image ({}), using image size",
                crate::config::format_disk_bytes(requested.as_bytes()),
                crate::config::format_disk_bytes(template_bytes),
            );
        } else if requested.as_bytes() > template_bytes {
            tracing::info!("Resizing instance to {requested} GiB");
            crate::disk_growth::mark_pending(inst, requested.as_bytes())?;
            crate::privileged_disk::truncate_gib(&rootfs, requested.as_u32())?;
        }
    }

    if !TemplateConfig::load_for(cfg, &inst.image)?
        .capabilities
        .contains(&ImageCapability::FirecrackerGuestNetwork)
    {
        patch_guest_network(inst)?;
    }

    Ok(())
}

/// Resize a stopped Firecracker instance's rootfs.
#[cfg(target_os = "linux")]
pub fn resize_rootfs(
    stopped: &crate::backend::StoppedInstance,
    new_size: crate::config::GiB,
) -> Result<()> {
    let inst = stopped.instance();
    let rootfs = inst.rootfs_path();
    if !rootfs.exists() {
        bail!("Instance rootfs not found at {}", rootfs.display(),);
    }

    let current_bytes = std::fs::metadata(&rootfs)
        .with_context(|| format!("Failed to stat {}", rootfs.display()))?
        .len();
    let requested_bytes = new_size.as_bytes();

    if requested_bytes < current_bytes {
        bail!(
            "Shrinking is not supported (current image: {}; requested: {})",
            crate::config::format_disk_bytes(current_bytes),
            crate::config::format_disk_bytes(requested_bytes),
        );
    }
    if requested_bytes > current_bytes {
        tracing::info!(
            "Resizing instance '{}' from {} to {new_size} GiB",
            inst.name,
            crate::config::format_disk_bytes(current_bytes)
        );
        crate::disk_growth::mark_pending(inst, requested_bytes)?;
        crate::privileged_disk::truncate_gib(&rootfs, new_size.as_u32())?;
    } else {
        crate::disk_growth::mark_pending(inst, requested_bytes)?;
    }
    tracing::info!("Disk image size is {new_size} GiB; ext4 growth is pending guest boot");
    Ok(())
}

/// Reflink-friendly copy of a rootfs image (`CoW` where the filesystem
/// supports it, full copy otherwise). Runs as root because instance and
/// template rootfs files are root-owned on Firecracker.
#[cfg(target_os = "linux")]
fn reflink_copy(src: &Path, dst: &Path) -> Result<()> {
    crate::private_storage::private_file(src)?;
    crate::fs_util::private_dir(dst.parent().context("Disk has no parent")?)?;
    crate::privileged_disk::copy_disk(src, dst)
        .with_context(|| format!("Failed to copy {} -> {}", src.display(), dst.display()))?;
    crate::private_storage::private_file(dst)
}

/// Save a stopped instance's rootfs as image `image`'s template.
///
/// The inverse of [`create_instance`]: reflink-copies the instance
/// `rootfs.ext4` to the image's `rootfs-template.ext4`. The caller has
/// already gated on the instance being stopped (filesystem consistency)
/// and decided whether overwriting an existing image is allowed.
#[cfg(target_os = "linux")]
pub fn commit_instance_rootfs(
    cfg: &CoopConfig,
    inst: &Instance,
    image: &ImageName,
    metadata: &TemplateConfig,
) -> Result<()> {
    let rootfs = inst.rootfs_path();
    if !rootfs.exists() {
        bail!("Instance rootfs not found at {}", rootfs.display());
    }

    let image_dir = cfg.image_dir(image);
    crate::fs_util::private_dir(&image_dir)
        .with_context(|| format!("Failed to create image dir {}", image_dir.display()))?;

    let template = cfg.template_path_for(image);
    let staging = template.with_extension("ext4.new");
    tracing::info!("Committing instance '{}' to image '{image}'", inst.name);
    // Patch a private staging disk before publishing it. The existing image
    // and its metadata remain a matched pair if copying, patching, or unmounting
    // fails; swap is the only operation that replaces the live disk.
    if let Err(error) = crate::privileged_disk::remove(&staging) {
        tracing::debug!("Failed to remove stale commit staging disk (non-fatal): {error}");
    }
    let result = (|| {
        reflink_copy(&rootfs, &staging)?;
        let can_grow = patch_image_vsock_listener(&staging, &cfg.data_dir.join("rootfs-mount"))?;
        let mut metadata = metadata.clone();
        if can_grow {
            metadata
                .capabilities
                .insert(ImageCapability::FirecrackerOnlineExt4Growth);
        }
        begin_image_publication(cfg, image)?;
        crate::privileged_disk::swap(&staging).context("Failed to publish committed image disk")?;
        if std::env::var_os("COOP_TEST_INJECT_COMMIT_METADATA_FAILURE").is_some() {
            bail!("Injected commit metadata failure");
        }
        metadata.save_for(cfg, image)?;
        finish_image_publication(cfg, image)
    })();
    if result.is_err()
        && let Err(error) = crate::privileged_disk::remove(&staging)
    {
        tracing::debug!("Failed to remove commit staging disk (non-fatal): {error}");
    }
    result
}

const IMAGE_PUBLICATION_MARKER: &str = ".publication-incomplete";

fn image_publication_marker(cfg: &CoopConfig, image: &ImageName) -> PathBuf {
    cfg.image_dir(image).join(IMAGE_PUBLICATION_MARKER)
}

pub(crate) fn begin_image_publication(cfg: &CoopConfig, image: &ImageName) -> Result<()> {
    crate::fs_util::atomic_write_with_mode(
        &image_publication_marker(cfg, image),
        "image publication in progress\n",
        0o600,
    )
}

pub(crate) fn finish_image_publication(cfg: &CoopConfig, image: &ImageName) -> Result<()> {
    let marker = image_publication_marker(cfg, image);
    match fs::remove_file(&marker) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("Failed to remove {}", marker.display())),
    }
}

pub(crate) fn validate_image_publication(cfg: &CoopConfig, image: &ImageName) -> Result<()> {
    if image_publication_marker(cfg, image).exists() {
        bail!(
            "Image '{image}' has an incomplete publication and cannot be used. If commit was \
             interrupted, retry `coop commit --image {image} --force` from its source instance. \
             If setup was interrupted, rerun `coop setup --image {image} --rebuild`. Rebuilding \
             a committed checkpoint discards its contents"
        );
    }
    Ok(())
}

/// Serialize an image's metadata and backend artifacts as one contract.
pub(crate) fn lock_image_publication(
    cfg: &CoopConfig,
    image: &ImageName,
) -> Result<crate::fs_util::FileLock> {
    crate::fs_util::private_dir(&cfg.images_dir())?;
    crate::fs_util::lock_sibling(&cfg.image_dir(image))
}

/// Best-effort removal of a directory created for a new image whose commit
/// failed before publication. Only known bounded scratch names are removed;
/// a published disk, metadata, or incomplete marker keeps the directory.
pub(crate) fn cleanup_unpublished_image_dir(cfg: &CoopConfig, image: &ImageName) {
    let image_dir = cfg.image_dir(image);
    #[cfg(target_os = "linux")]
    if let Err(error) = crate::privileged_disk::cleanup_copy_scratch(&image_dir) {
        tracing::debug!("Failed to remove image copy scratch files: {error}");
    }
    if let Err(error) = fs::remove_dir(&image_dir)
        && error.kind() != io::ErrorKind::NotFound
        && error.kind() != io::ErrorKind::DirectoryNotEmpty
    {
        tracing::debug!(
            "Failed to remove unpublished image directory {}: {error}",
            image_dir.display()
        );
    }
}

/// Re-establish coop's host-control listener in an untrusted guest snapshot.
///
/// A stopped instance can have guest-authored changes, so its source image's
/// capability metadata cannot be inherited as proof. Patch the copied disk
/// with canonical units before the caller publishes fresh metadata.
#[cfg(target_os = "linux")]
fn patch_image_vsock_listener(rootfs: &Path, mount_dir: &Path) -> Result<bool> {
    let rootfs_str = rootfs.display().to_string();
    let mount_str = mount_dir.display().to_string();
    let guard = MountGuard::simple(&rootfs_str, &mount_str)?;
    SetupTool::sudo_command(SETUP_TOOL_DEADLINE)?
        .arg(crate::privileged_disk::running_executable_path())
        .arg("__patch-guest-vsock-listener")
        .arg(&mount_str)
        .run_bounded(SETUP_TOOL_DEADLINE)
        .context("Failed to restore Firecracker vsock listener in image")?;
    let can_grow =
        verify_guest_regular_file(mount_dir, &["usr", "sbin"], "resize2fs", true).is_ok();
    guard
        .finish()
        .context("Failed to unmount patched Firecracker image")?;
    Ok(can_grow)
}

/// Replace a stopped instance's rootfs with image `image`'s template.
///
/// Mirrors [`create_instance`]'s copy + network-patch, but sources the
/// rootfs from an arbitrary image rather than the instance's origin
/// image. The network config and guest identity are re-patched for this
/// instance, overwriting whatever the template baked in at commit time.
#[cfg(target_os = "linux")]
pub fn restore_instance_rootfs(cfg: &CoopConfig, inst: &Instance, image: &ImageName) -> Result<()> {
    let template = cfg.template_path_for(image);
    if !template.exists() {
        bail!("No image '{image}' found at {}.", template.display(),);
    }

    let rootfs = inst.rootfs_path();
    crate::privileged_disk::remove(&rootfs)?;

    tracing::info!("Restoring instance '{}' from image '{image}'", inst.name);
    reflink_copy(&template, &rootfs)?;
    if !TemplateConfig::load_for(cfg, image)?
        .capabilities
        .contains(&ImageCapability::FirecrackerGuestNetwork)
    {
        patch_guest_network(inst)?;
    }
    Ok(())
}

// ── Mount guard (RAII) ─────────────────────────────────────────

/// How a [`MountGuard`] was set up, selecting the matching teardown on drop.
#[cfg(target_os = "linux")]
enum MountKind {
    /// Single loop mount of the rootfs.
    Simple,
    /// Full chroot: rootfs plus proc/sys/dev/devpts/tmp.
    Chroot,
}

/// RAII guard that unmounts a filesystem on drop, preventing leaked
/// mounts if an operation between mount and unmount fails.
#[cfg(target_os = "linux")]
struct MountGuard {
    mount_path: String,
    disk_path: PathBuf,
    kind: MountKind,
    mounted: bool,
    _mount_lock: crate::fs_util::FileLock,
}

#[cfg(target_os = "linux")]
impl MountGuard {
    /// Simple loop mount: mount `rootfs` at `mount_path`.
    fn simple(rootfs: &str, mount_path: &str) -> Result<Self> {
        let mount_lock = crate::fs_util::lock_sibling(Path::new(mount_path))?;
        crate::privileged_disk::mount(Path::new(rootfs)).context("Failed to mount rootfs")?;
        Ok(Self {
            mount_path: mount_path.to_string(),
            disk_path: PathBuf::from(rootfs),
            kind: MountKind::Simple,
            mounted: true,
            _mount_lock: mount_lock,
        })
    }

    /// Full chroot mount: rootfs + proc/sys/dev/devpts/tmp.
    fn chroot(rootfs: &str, mount_path: &str) -> Result<Self> {
        let mount_lock = crate::fs_util::lock_sibling(Path::new(mount_path))?;
        mount_chroot(rootfs, mount_path)?;
        Ok(Self {
            mount_path: mount_path.to_string(),
            disk_path: PathBuf::from(rootfs),
            kind: MountKind::Chroot,
            mounted: true,
            _mount_lock: mount_lock,
        })
    }

    /// Tear down the mount while errors can still abort publication.
    fn finish(mut self) -> Result<()> {
        match self.kind {
            MountKind::Chroot => self.unmount_with(unmount_chroot),
            MountKind::Simple => self.unmount_with(unmount_simple),
        }
    }

    fn unmount_with(&mut self, unmount: impl FnOnce(&Path, &str) -> Result<()>) -> Result<()> {
        let result = unmount(&self.disk_path, &self.mount_path);
        if result.is_ok() {
            self.mounted = false;
        }
        result
    }
}

#[cfg(target_os = "linux")]
impl Drop for MountGuard {
    fn drop(&mut self) {
        if !self.mounted {
            return;
        }
        let result = match self.kind {
            MountKind::Chroot => unmount_chroot(&self.disk_path, &self.mount_path),
            MountKind::Simple => unmount_simple(&self.disk_path, &self.mount_path),
        };
        if let Err(error) = result {
            tracing::warn!(
                "Failed to clean up mount {} (non-fatal during error recovery): {error}",
                self.mount_path
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn unmount_simple(disk: &Path, mount_path: &str) -> Result<()> {
    crate::privileged_disk::unmount(disk)
        .with_context(|| format!("Failed to unmount {mount_path}"))?;
    if let Err(error) = SetupTool::Rmdir
        .elevated()?
        .arg(mount_path)
        .run_bounded(SETUP_TOOL_DEADLINE)
    {
        tracing::warn!("Failed to remove mount directory {mount_path} (non-fatal): {error}");
    }
    Ok(())
}

/// Mount the instance rootfs and rewrite its network identity: the
/// systemd-networkd config with the instance's unique guest IP, plus
/// `/etc/hostname` and the matching `/etc/hosts` alias.
#[cfg(target_os = "linux")]
fn patch_guest_network(inst: &Instance) -> Result<()> {
    let rootfs_str = inst.rootfs_path().display().to_string();
    let mount_dir = inst.dir.join("rootfs-mount");
    let mount_str = mount_dir.display().to_string();

    let hostname = GuestHostname::from(&inst.name);
    tracing::info!(
        "Patching guest network: IP={}, hostname={hostname}",
        inst.guest_ip()
    );

    let guard = MountGuard::simple(&rootfs_str, &mount_str)?;

    SetupTool::sudo_command(SETUP_TOOL_DEADLINE)?
        .arg(crate::privileged_disk::running_executable_path())
        .arg("__patch-guest-network")
        .arg(&mount_str)
        .arg(hostname.as_str())
        .arg(inst.guest_ip().to_string())
        .run_bounded(SETUP_TOOL_DEADLINE)
        .context("Failed to patch guest network and identity")?;

    guard.finish()
}

/// Debian/Ubuntu convention: the machine's own name lives on a `127.0.1.1`
/// line, separate from `127.0.0.1 localhost`.
const GUEST_HOSTS_ALIAS_IP: &str = "127.0.1.1";

/// Cap on the guest `/etc/hosts` read. The file is guest-authored — `coop
/// commit` snapshots a mutated rootfs into an image template — so the guest
/// must not get to choose how much the host allocates. A real hosts file is a
/// few hundred bytes.
const MAX_GUEST_HOSTS_BYTES: usize = 64 * 1024;

/// Write `/etc/hostname` and the matching `/etc/hosts` alias inside a mounted
/// guest rootfs.
///
/// `sudo` resolves the machine's own hostname on every invocation, so a
/// hostname with no hosts entry makes it print `unable to resolve host` ahead
/// of each `sudo` command in the guest. The template ships `coop-vm`
/// (`scripts/guest/guest-config.sh`) while each instance gets its own name, so
/// the two files have to move together.
#[cfg(target_os = "linux")]
pub(crate) fn patch_guest_network_files(
    mount: &Path,
    hostname: &GuestHostname,
    ip: std::net::Ipv4Addr,
) -> Result<()> {
    let network_config = format!(
        "[Match]\nName=eth0\n\n[Network]\nAddress={ip}/24\nGateway=172.16.0.1\nDNS=8.8.8.8\nDNS=8.8.4.4\n"
    );
    replace_guest_file(
        mount,
        &["etc", "systemd", "network"],
        "10-eth0.network",
        network_config.as_bytes(),
    )
    .context("Failed to write guest network config")?;
    replace_guest_file(
        mount,
        &["etc"],
        "hostname",
        format!("{hostname}\n").as_bytes(),
    )
    .context("Failed to write guest hostname")?;
    patch_guest_hosts(mount, hostname.as_str()).context("Failed to patch guest hosts file")
}

/// Seed only the services needed to reach the temporary builder. This helper
/// runs before untrusted provisioners; the finished disk is never host-mounted.
#[cfg(target_os = "linux")]
pub(crate) fn prepare_builder_rootfs_files(mount: &Path, ip: std::net::Ipv4Addr) -> Result<()> {
    use std::os::fd::AsRawFd as _;

    ensure_guest_directory(mount, &["etc", "systemd", "network"])?;
    ensure_guest_directory(
        mount,
        &["etc", "systemd", "system", "multi-user.target.wants"],
    )?;
    ensure_guest_directory(mount, &["root"])?;
    patch_guest_network_files(mount, "coop-builder", ip)?;
    replace_guest_file(
        mount,
        &["etc"],
        "resolv.conf",
        b"nameserver 8.8.8.8\nnameserver 8.8.4.4\n",
    )?;
    replace_guest_file(
        mount,
        &["etc", "systemd", "system"],
        "coop-builder-bootstrap.service",
        BUILDER_BOOTSTRAP_UNIT.as_bytes(),
    )?;
    replace_guest_file(
        mount,
        &["etc", "systemd", "system"],
        "coop-vsock-ssh.socket",
        FIRECRACKER_VSOCK_SOCKET_UNIT.as_bytes(),
    )?;
    replace_guest_file(
        mount,
        &["etc", "systemd", "system"],
        "coop-vsock-ssh.service",
        FIRECRACKER_VSOCK_SERVICE_UNIT.as_bytes(),
    )?;
    replace_guest_file(
        mount,
        &["root"],
        "coop-builder-bootstrap.sh",
        BUILDER_BOOTSTRAP_SCRIPT.as_bytes(),
    )?;

    let system = ensure_guest_directory(mount, &["etc", "systemd", "system"])?;
    let system_path = PathBuf::from(format!("/proc/self/fd/{}", system.as_raw_fd()));
    replace_guest_symlink(&system_path, "fcnet.service", "/dev/null")?;
    let wants = ensure_guest_directory(
        mount,
        &["etc", "systemd", "system", "multi-user.target.wants"],
    )?;
    let wants_path = PathBuf::from(format!("/proc/self/fd/{}", wants.as_raw_fd()));
    replace_guest_symlink(
        &wants_path,
        "systemd-networkd.service",
        "/usr/lib/systemd/system/systemd-networkd.service",
    )?;
    replace_guest_symlink(
        &wants_path,
        "coop-builder-bootstrap.service",
        "../coop-builder-bootstrap.service",
    )?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn ensure_guest_directory(mount: &Path, components: &[&str]) -> Result<fs::File> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};

    let open = |path: &Path| {
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
    };
    let mut dir = open(mount).context("Cannot open builder rootfs")?;
    for component in components {
        let parent = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        let path = parent.join(component);
        match fs::DirBuilder::new().mode(0o755).create(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).context("Cannot create builder rootfs directory"),
        }
        dir = open(&path).context("Builder rootfs directory is not a real directory")?;
    }
    Ok(dir)
}

#[cfg(target_os = "linux")]
fn replace_guest_symlink(parent: &Path, name: &str, target: &str) -> Result<()> {
    use std::os::unix::fs::symlink;

    let staging = parent.join(format!(".{name}.{}.new", std::process::id()));
    if let Err(error) = fs::remove_file(&staging)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error).context("Cannot remove stale guest symlink staging entry");
    }
    symlink(target, &staging).context("Cannot stage guest symlink")?;
    let result = fs::rename(&staging, parent.join(name)).context("Cannot replace guest symlink");
    if result.is_err() {
        let _ = fs::remove_file(&staging);
    }
    result
}

/// Install the canonical Firecracker vsock SSH units and enable the socket.
///
/// Every guest path is traversed through pinned, no-follow directory
/// descriptors. The final unit files and enablement link are replaced rather
/// than followed, because all existing entries are guest-authored.
#[cfg(target_os = "linux")]
pub(crate) fn patch_guest_vsock_listener_files(mount: &Path) -> Result<()> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, symlink};

    replace_guest_file(
        mount,
        &["etc", "systemd", "system"],
        "coop-vsock-ssh.socket",
        FIRECRACKER_VSOCK_SOCKET_UNIT.as_bytes(),
    )
    .context("Failed to write guest vsock socket unit")?;
    replace_guest_file(
        mount,
        &["etc", "systemd", "system"],
        "coop-vsock-ssh.service",
        FIRECRACKER_VSOCK_SERVICE_UNIT.as_bytes(),
    )
    .context("Failed to write guest vsock service unit")?;

    let open_directory = |path: &Path| {
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
    };
    let mut directory = open_directory(mount).context("Failed to open mounted rootfs")?;
    let mut guest_path = PathBuf::from("/");
    for component in ["etc", "systemd", "system"] {
        guest_path.push(component);
        directory = open_directory(&PathBuf::from(format!(
            "/proc/self/fd/{}/{}",
            directory.as_raw_fd(),
            component
        )))
        .with_context(|| format!("Guest {} must be a directory", guest_path.display()))?;
    }
    let system_dir = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
    let wants_path = system_dir.join("sockets.target.wants");
    match fs::DirBuilder::new().mode(0o755).create(&wants_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).context("Failed to create guest sockets.target.wants"),
    }
    let wants = open_directory(&wants_path)
        .context("Guest sockets.target.wants must be a real directory")?;
    let wants_dir = PathBuf::from(format!("/proc/self/fd/{}", wants.as_raw_fd()));
    let staging_name = format!(".coop-vsock-ssh.socket.{}.new", std::process::id());
    let staging = wants_dir.join(&staging_name);
    if let Err(error) = fs::remove_file(&staging)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error).context("Failed to remove stale vsock enablement staging link");
    }
    symlink("../coop-vsock-ssh.socket", &staging)
        .context("Failed to stage guest vsock socket enablement")?;
    let enabled = wants_dir.join("coop-vsock-ssh.socket");
    let result = fs::rename(&staging, &enabled)
        .context("Failed to enable guest vsock socket with an atomic rename");
    if result.is_err() {
        let _ = fs::remove_file(&staging);
    }
    result?;

    verify_guest_regular_file(
        mount,
        &["usr", "lib", "systemd"],
        "systemd-socket-proxyd",
        true,
    )
    .context("Guest systemd-socket-proxyd is unavailable")?;
    verify_guest_regular_file(mount, &["usr", "sbin"], "sshd", true)
        .context("Guest sshd is unavailable")?;
    verify_guest_regular_file(
        mount,
        &["usr", "lib", "systemd", "system"],
        "ssh.service",
        false,
    )
    .context("Guest vendor ssh.service is unavailable")?;
    reject_masked_guest_unit(mount, "ssh.service")
}

#[cfg(target_os = "linux")]
fn reject_masked_guest_unit(mount: &Path, unit: &str) -> Result<()> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let open_directory = |path: &Path| {
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
    };
    let mut directory = open_directory(mount).context("Failed to open mounted rootfs")?;
    for component in ["etc", "systemd", "system"] {
        directory = open_directory(&PathBuf::from(format!(
            "/proc/self/fd/{}/{}",
            directory.as_raw_fd(),
            component
        )))
        .context("Guest /etc/systemd/system must be a real directory")?;
    }
    let path = PathBuf::from(format!("/proc/self/fd/{}/{}", directory.as_raw_fd(), unit));
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let target = fs::read_link(&path)?;
            if guest_unit_target_is_dev_null(&target) {
                bail!("Guest {unit} is masked");
            }
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("Failed to inspect guest {unit}")),
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn guest_unit_target_is_dev_null(target: &Path) -> bool {
    use std::path::Component;

    let mut resolved = if target.is_absolute() {
        Vec::new()
    } else {
        vec!["etc", "systemd", "system"]
    };
    for component in target.components() {
        match component {
            Component::RootDir => resolved.clear(),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(component) => {
                let Some(component) = component.to_str() else {
                    return false;
                };
                resolved.push(component);
            }
            Component::Prefix(_) => return false,
        }
    }
    resolved == ["dev", "null"]
}

/// Verify a packaged guest file through pinned, no-follow descriptors.
///
/// Commit input is guest-authored, so validation must not execute guest
/// binaries or let a symlink escape the mounted image.
#[cfg(target_os = "linux")]
fn verify_guest_regular_file(
    mount: &Path,
    parents: &[&str],
    name: &str,
    executable: bool,
) -> Result<()> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    let open_directory = |path: &Path| {
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
    };
    let mut directory = open_directory(mount).context("Failed to open mounted rootfs")?;
    for component in parents {
        directory = open_directory(&PathBuf::from(format!(
            "/proc/self/fd/{}/{}",
            directory.as_raw_fd(),
            component
        )))
        .with_context(|| format!("Guest /{} must be a real directory", parents.join("/")))?;
    }
    let entry = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(PathBuf::from(format!(
            "/proc/self/fd/{}/{}",
            directory.as_raw_fd(),
            name
        )))?;
    let metadata = entry.metadata()?;
    if !metadata.is_file() {
        bail!(
            "Guest /{}/{} is not a regular file",
            parents.join("/"),
            name
        );
    }
    if executable && metadata.permissions().mode() & 0o111 == 0 {
        bail!("Guest /{}/{} is not executable", parents.join("/"), name);
    }
    Ok(())
}

/// Replace a guest file without following any guest-authored path component.
/// Each directory is opened relative to the previous pinned descriptor; the
/// final rename replaces a symlink rather than traversing it.
#[cfg(target_os = "linux")]
fn replace_guest_file(mount: &Path, parents: &[&str], name: &str, content: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let directory = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(mount)
        .context("Failed to open mounted rootfs")?;
    replace_guest_file_in(directory, parents, name, content)
}

#[cfg(target_os = "linux")]
pub(crate) fn replace_guest_file_in(
    mut directory: fs::File,
    parents: &[&str],
    name: &str,
    content: &[u8],
) -> Result<()> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let open_directory = |path: &Path| {
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
    };
    for component in parents {
        directory = open_directory(&PathBuf::from(format!(
            "/proc/self/fd/{}/{}",
            directory.as_raw_fd(),
            component
        )))
        .with_context(|| format!("Guest /{} must be a real directory", parents.join("/")))?;
    }
    let parent = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
    let mut replacement = tempfile::NamedTempFile::new_in(&parent)?;
    replacement.write_all(content)?;
    replacement
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    replacement
        .persist(parent.join(name))
        .map_err(|error| error.error)?;
    Ok(())
}

/// Privileged hosts-file update. Keep directory descriptors alive throughout:
/// `/proc/self/fd` anchors each operation to the opened directory, even if a
/// directory entry is replaced. Never follow guest-authored symlinks.
#[cfg(target_os = "linux")]
pub(crate) fn patch_guest_hosts(mount: &Path, hostname: &str) -> Result<()> {
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    let open_directory = |path: &Path| {
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
    };
    let root = open_directory(mount).context("Failed to open mounted rootfs")?;
    let etc = open_directory(&PathBuf::from(format!(
        "/proc/self/fd/{}/etc",
        root.as_raw_fd()
    )))
    .context("Guest /etc must be a real directory")?;
    let etc_path = PathBuf::from(format!("/proc/self/fd/{}", etc.as_raw_fd()));
    let hosts_path = etc_path.join("hosts");

    let read = (|| -> Result<String> {
        // O_PATH obtains a descriptor without opening a FIFO or device for IO.
        let entry = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
            .open(&hosts_path)?;
        if !entry.metadata()?.is_file() {
            bail!("Guest hosts entry is not a regular file");
        }
        // Reopen the checked descriptor, never the guest directory entry.
        let file = fs::File::open(format!("/proc/self/fd/{}", entry.as_raw_fd()))?;
        let mut contents = String::new();
        file.take((MAX_GUEST_HOSTS_BYTES + 1) as u64)
            .read_to_string(&mut contents)?;
        Ok(contents)
    })();
    let hosts = hosts_with_hostname(&bound_guest_hosts(read), hostname);
    let mut replacement = tempfile::NamedTempFile::new_in(&etc_path)?;
    replacement.write_all(hosts.as_bytes())?;
    replacement
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    // Drop a failed replacement while the directory descriptor is still open.
    replacement
        .persist(&hosts_path)
        .map_err(|error| error.error)?;
    Ok(())
}

/// Decide what a bounded read of the guest hosts file yields: the contents, or
/// empty for "no usable file" — which [`hosts_with_hostname`] turns into a
/// default.
fn bound_guest_hosts(read: Result<String>) -> String {
    match read {
        Ok(contents) if contents.len() > MAX_GUEST_HOSTS_BYTES => {
            tracing::warn!("Guest hosts file exceeds {MAX_GUEST_HOSTS_BYTES} bytes — replacing it");
            String::new()
        }
        Ok(contents) => contents,
        Err(e) => {
            // IO errors contain no guest file contents.
            tracing::warn!("Guest hosts file is unreadable ({e}) — writing a fresh one");
            String::new()
        }
    }
}

/// Return `contents` with the guest's own-hostname entry set to `hostname`.
///
/// The matched line is replaced whole rather than edited: its aliases name the
/// previous hostname, and carrying them forward keeps a stale name resolvable.
/// Blank input yields a minimal default file. Idempotent.
fn hosts_with_hostname(contents: &str, hostname: &str) -> String {
    let entry = format!("{GUEST_HOSTS_ALIAS_IP} {hostname}\n");
    if contents.trim().is_empty() {
        return format!("127.0.0.1 localhost\n{entry}");
    }

    let mut found = false;
    let mut output = String::new();
    for line in contents.lines() {
        if line.split_whitespace().next() == Some(GUEST_HOSTS_ALIAS_IP) {
            if found {
                continue;
            }
            output.push_str(&entry);
            found = true;
        } else {
            output.push_str(line);
            output.push('\n');
        }
    }
    if !found {
        output.push_str(&entry);
    }
    output
}

// ── Template management ───────────────────────────────────────

#[cfg(target_os = "linux")]
fn build_or_check_template(cfg: &CoopConfig, opts: &SetupOptions) -> Result<()> {
    let image = &opts.image;
    let template = cfg.template_path_for(image);
    let _image_lock = lock_image_publication(cfg, image)?;
    if !opts.rebuild {
        validate_image_publication(cfg, image)?;
    }
    let builder_mode = std::env::var("COOP_TEST_BUILDER_VM").as_deref() == Ok("1");
    let agents = resolve_image_agents(
        cfg,
        image,
        template.exists(),
        opts.agents.as_ref(),
        opts.rebuild,
    )?;
    let (profiles, extra_packages) = resolve_template_config(cfg, opts)?;
    report_skipped_claude_profile_plugins(image, &profiles, &agents);

    // Compose the install recipe and compute its hashes.
    let recipe_script =
        compose_recipe_for_agents(&profiles, &extra_packages, &opts.guest_user, &agents);
    let script_hash = if builder_mode {
        Sha256Hash::of(format!("{recipe_script}{SCRIPT_BUILDER_NETWORK}"))
    } else {
        Sha256Hash::of(&recipe_script)
    };
    let post_install_content = load_post_install(opts.post_install.as_ref())?;
    let recipe = BuildRecipe {
        profiles: &profiles,
        extra_packages: &extra_packages,
        script_hash,
        post_install_hash: post_install_content.as_ref().map(Sha256Hash::of),
        script: &recipe_script,
        post_install_content: post_install_content.as_deref(),
    };

    // Check existing template before replacing any saved guest changes.
    if template.exists() && !opts.rebuild {
        let rebuild = match TemplateConfig::load_for(cfg, image) {
            Ok(existing) => existing_image_needs_rebuild(
                &existing,
                image,
                builder_mode,
                recipe.script_hash,
                recipe.post_install_hash,
            )?,
            Err(_) => true,
        };
        if !rebuild {
            step("Template rootfs: up to date");
            return Ok(());
        }
        step("Template rootfs is stale — rebuilding");
    }

    // Build new template to a staging path, then swap into place.
    // The old template is never touched until the new one is ready,
    // so a crash mid-build leaves the old image intact.
    let staging = template.with_extension("ext4.new");

    // SIGKILL can bypass MountGuard while a chroot child is still running.
    // Reap the fixed shared mount tree before replacing any staging disk.
    crate::fs_util::private_dir(&cfg.image_dir(image))
        .context("Failed to create image directory")?;
    crate::privileged_disk::recover_stale_template_mount(&staging)
        .context("Failed to recover interrupted template mount")?;

    // Clean up leftover staging artifact from a previous failed build
    if let Err(e) = crate::privileged_disk::remove(&staging) {
        tracing::debug!("Failed to remove stale staging image (non-fatal): {e}");
    }

    // Build the persisted config once: `build_template` embeds it as the
    // in-guest version marker, and we save the same value after the image
    // swap. Constructing it once also pins a single `created` timestamp.
    let template_config = TemplateConfig {
        version: TEMPLATE_VERSION,
        agents: agents.clone(),
        created: utc_timestamp(),
        install_script_hash: recipe.script_hash,
        profiles: profile_names(recipe.profiles),
        extra_packages: recipe.extra_packages.to_vec(),
        post_install_hash: recipe.post_install_hash,
        marketplaces: Vec::new(),
        plugins: Vec::new(),
        codex_marketplaces: Vec::new(),
        codex_plugins: Vec::new(),
        grok_marketplaces: Vec::new(),
        grok_plugins: Vec::new(),
        guest_user: opts.guest_user.clone(),
        origin: ImageOrigin::Built,
        capabilities: if builder_mode {
            BTreeSet::from([
                ImageCapability::FirecrackerVsockSsh,
                ImageCapability::FirecrackerOnlineExt4Growth,
                ImageCapability::FirecrackerGuestNetwork,
            ])
        } else {
            BTreeSet::from([
                ImageCapability::FirecrackerVsockSsh,
                ImageCapability::FirecrackerOnlineExt4Growth,
            ])
        },
    };

    let result = build_template(cfg, opts, image, &recipe, &template_config, &staging);

    if let Err(e) = result {
        // Clean up failed staging image
        if let Err(rm_err) = crate::privileged_disk::remove(&staging) {
            tracing::debug!("Failed to remove staging image (non-fatal): {rm_err}");
        }
        return Err(e);
    }

    publish_template(cfg, image, &template_config, || {
        crate::privileged_disk::swap(&staging).context("Failed to swap staging template into place")
    })
}

#[cfg(target_os = "linux")]
fn existing_image_needs_rebuild(
    existing: &TemplateConfig,
    image: &ImageName,
    builder_mode: bool,
    current_hash: Sha256Hash,
    current_post_hash: Option<Sha256Hash>,
) -> Result<bool> {
    if !existing
        .capabilities
        .contains(&ImageCapability::FirecrackerVsockSsh)
    {
        bail!(
            "Image '{image}' lacks the Firecracker vsock SSH listener. A base image can be \
             rebuilt with `coop setup --image {image} --rebuild`; rebuilding a committed \
             checkpoint discards its contents"
        );
    }
    if !template_config_needs_rebuild(existing, current_hash, current_post_hash) {
        return Ok(false);
    }
    match existing.origin {
        ImageOrigin::Built => {}
        ImageOrigin::Committed => bail!(
            "Image '{image}' is a committed checkpoint. Its setup inputs changed; \
             rebuilding it would discard guest changes. Pass `--rebuild` to replace it explicitly"
        ),
        ImageOrigin::Unknown => bail!(
            "Image '{image}' predates image-origin tracking and may contain a committed \
             checkpoint. Its setup inputs changed; pass `--rebuild` to replace it explicitly"
        ),
    }
    if existing
        .capabilities
        .contains(&ImageCapability::FirecrackerGuestNetwork)
        != builder_mode
    {
        bail!(
            "Image '{image}' was built with a different Linux provisioning mode. \
             Switching between the host chroot and experimental Firecracker builder \
             requires `coop setup --image {image} --rebuild`; rebuilding a committed \
             checkpoint discards its contents"
        );
    }
    Ok(true)
}

#[cfg(target_os = "linux")]
fn publish_template(
    cfg: &CoopConfig,
    image: &ImageName,
    metadata: &TemplateConfig,
    swap: impl FnOnce() -> Result<()>,
) -> Result<()> {
    // Keep consumers from using a replaced disk until its metadata is published.
    begin_image_publication(cfg, image)?;
    swap()?;

    // Write template config only after image swap succeeds.
    metadata.save_for(cfg, image)?;
    finish_image_publication(cfg, image)?;

    Ok(())
}

fn profile_names(profiles: &[ProfileDef]) -> Vec<String> {
    profiles.iter().map(|p| p.name.clone()).collect()
}

fn template_config_needs_rebuild(
    existing: &TemplateConfig,
    current_hash: Sha256Hash,
    current_post_hash: Option<Sha256Hash>,
) -> bool {
    existing.install_script_hash != current_hash
        || existing.post_install_hash != current_post_hash
        || !existing
            .capabilities
            .contains(&ImageCapability::FirecrackerVsockSsh)
}

/// The recipe inputs for a template build: the composed install script,
/// its hash, the resolved profiles and extra packages (for display), and
/// the optional post-install script and its hash.
struct BuildRecipe<'a> {
    profiles: &'a [ProfileDef],
    extra_packages: &'a [String],
    script: &'a str,
    script_hash: Sha256Hash,
    post_install_content: Option<&'a str>,
    post_install_hash: Option<Sha256Hash>,
}

#[cfg(target_os = "linux")]
fn build_template(
    cfg: &CoopConfig,
    opts: &SetupOptions,
    image: &ImageName,
    recipe: &BuildRecipe,
    template_config: &TemplateConfig,
    output_path: &Path,
) -> Result<()> {
    step("Building template rootfs");

    let rootfs_url = discover_ci_rootfs()?;
    let rootfs_name = rootfs_url.rsplit('/').next().unwrap_or("rootfs");

    eprintln!("  Found rootfs: {rootfs_name}");
    eprintln!("  URL: {rootfs_url}");
    if !recipe.profiles.is_empty() {
        eprintln!("  Profiles: {}", profile_names(recipe.profiles).join(", "));
    }
    if !recipe.extra_packages.is_empty() {
        eprintln!("  Extra packages: {}", recipe.extra_packages.join(", "));
    }
    if recipe.post_install_content.is_some() {
        eprintln!("  Post-install script: yes");
    }
    eprintln!();
    eprintln!("  This will:");
    eprintln!("    1. Download the CI squashfs image");
    eprintln!("    2. Unpack it and generate SSH keys for access");
    eprintln!(
        "    3. Create a {} GiB ext4 template image",
        cfg.vm.template_size_gib
    );
    eprintln!("    4. Install Docker, selected coding agents, and profile packages");
    eprintln!("  Image: {image}");
    eprintln!("  Output: {}", cfg.template_path_for(image).display());
    eprintln!();
    eprintln!("  NOTE: Steps 2-4 require root (sudo) for filesystem operations.");

    if !confirm("Proceed with template build", opts.skip_confirm)? {
        bail!("Template build cancelled");
    }

    download_and_unpack_rootfs(cfg, &rootfs_url)?;
    crate::signal::check_shutdown()?;

    inject_ssh_keys(cfg)?;
    create_ext4_image(cfg, output_path)?;
    crate::signal::check_shutdown()?;

    // Compose and execute install script. The in-guest version marker is
    // the same `TemplateConfig` we persist on the host after the swap.
    let marker_json = serde_json::to_string_pretty(template_config)
        .context("Failed to serialize version marker")?;
    let full_script = compose_full_script(recipe.script, &marker_json, recipe.post_install_content);
    if template_config
        .capabilities
        .contains(&ImageCapability::FirecrackerGuestNetwork)
    {
        install_guest_packages_in_builder(
            cfg,
            image,
            output_path,
            &full_script,
            &opts.guest_user,
            &template_config.agents,
            opts.builder_timeout,
        )?;
    } else {
        install_guest_packages(
            cfg,
            output_path,
            &full_script,
            &opts.guest_user,
            &template_config.agents,
            opts.builder_timeout,
        )?;
        // A root post-install script can replace or disable the control listener.
        // Re-establish the canonical files only after all guest-authored setup has
        // completed, then verify that unmounting succeeds before publication.
        patch_image_vsock_listener(output_path, &cfg.data_dir.join("rootfs-mount"))?;
    }

    // Clean up intermediate files
    eprintln!("  Cleaning up...");
    let unpack_dir = cfg.data_dir.join("squashfs-root");
    if let Err(e) = SetupTool::Rm
        .elevated()?
        .arg("-rf")
        .arg("--")
        .arg(&unpack_dir)
        .run_bounded(SETUP_TOOL_DEADLINE)
    {
        tracing::debug!("Failed to clean up squashfs-root (non-fatal): {e}");
    }

    eprintln!(
        "  Template ready at {}",
        cfg.template_path_for(image).display()
    );
    Ok(())
}

/// Resolve effective profiles and extra packages.
///
/// If CLI flags provide profiles or packages, use those.
/// Otherwise, reuse the previous template config (resolving the persisted
/// profile names against the current builtin/custom set).
pub(crate) fn resolve_template_config(
    cfg: &CoopConfig,
    opts: &SetupOptions,
) -> Result<(Vec<ProfileDef>, Vec<String>)> {
    if !opts.profiles.is_empty() || !opts.extra_packages.is_empty() {
        return Ok((opts.profiles.clone(), opts.extra_packages.clone()));
    }

    if let Ok(existing) = TemplateConfig::load_for(cfg, &opts.image) {
        let profiles = resolve_profiles(&existing.profiles, &cfg.profiles)?;
        return Ok((profiles, existing.extra_packages));
    }

    Ok((Vec::new(), Vec::new()))
}

#[expect(
    clippy::print_stderr,
    reason = "setup reports skipped profile plugins to the user"
)]
pub(crate) fn report_skipped_claude_profile_plugins(
    image: &ImageName,
    profiles: &[ProfileDef],
    agents: &crate::agents::AgentSet,
) {
    if agents.contains(crate::agents::AgentId::Claude) {
        return;
    }
    for plugin in profiles.iter().flat_map(|profile| &profile.plugins) {
        eprintln!("Skipping Claude plugin {plugin}: Claude is not in image '{image}'");
    }
}

fn load_post_install(path: Option<&PathBuf>) -> Result<Option<String>> {
    match path {
        Some(p) => {
            let content = fs::read_to_string(p)
                .with_context(|| format!("Failed to read post-install script: {}", p.display()))?;
            Ok(Some(content))
        }
        None => Ok(None),
    }
}

// ── Script composition ────────────────────────────────────────

/// Compose the install "recipe" — base + profiles + extras.
///
/// This portion is hashed for staleness detection.
/// Does NOT include version marker, post-install script, or cleanup.
#[cfg(test)]
fn compose_recipe(
    profiles: &[ProfileDef],
    extra_packages: &[String],
    guest_user: &GuestUser,
) -> String {
    compose_recipe_for_agents(
        profiles,
        extra_packages,
        guest_user,
        &crate::agents::AgentSet::default(),
    )
}

fn compose_recipe_for_agents(
    profiles: &[ProfileDef],
    extra_packages: &[String],
    guest_user: &GuestUser,
    agents: &crate::agents::AgentSet,
) -> String {
    // Collect and deduplicate profile + extra apt packages
    let mut extra_apt: Vec<&str> = profiles
        .iter()
        .flat_map(|def| &def.apt_packages)
        .map(String::as_str)
        .chain(extra_packages.iter().map(String::as_str))
        .collect();
    extra_apt.sort_unstable();
    extra_apt.dedup();

    let pre_installs: Vec<&str> = profiles
        .iter()
        .filter_map(|d| d.pre_install.as_deref())
        .collect();
    let post_installs: Vec<&str> = profiles
        .iter()
        .filter_map(|d| d.post_install.as_deref())
        .collect();

    let mut s = String::with_capacity(8192);

    // Preamble (chroot workarounds + initial apt-get update)
    s.push_str(SCRIPT_PREAMBLE);

    // Export GUEST_USER so the chroot scripts (`guest-config.sh`,
    // `claude-code.sh`) and any user-supplied post-install can pick it
    // up. `GuestUser::new` validated the name against POSIX-portable
    // chars, so single-quoting is sufficient against shell injection.
    s.push_str("\nexport GUEST_USER='");
    s.push_str(guest_user.as_str());
    s.push_str("'\n");
    append_agent_exports(&mut s, agents);

    // Install base packages first (provides curl/gpg for repo setup)
    s.push_str("echo '  [guest] Installing core tools...'\n");
    s.push_str(
        "apt-get install -y -qq \"${APT_OPTS[@]}\" \
         --no-install-recommends \\\n    ",
    );
    s.push_str(&crate::guest::base_packages_for_agents(agents).join(" "));
    s.push_str(" e2fsprogs");
    s.push_str(" < /dev/null\n\n");

    // Profile pre-install (repo additions like NodeSource)
    for pre in &pre_installs {
        s.push('\n');
        s.push_str(pre);
        if !pre.ends_with('\n') {
            s.push('\n');
        }
    }

    // Add third-party repos (curl/gpg now available from base)
    s.push('\n');
    s.push_str(SCRIPT_GH_REPO);
    s.push('\n');
    s.push_str(SCRIPT_DOCKER_REPO);

    // Single update covering all third-party repos
    s.push_str(
        "\necho '  [guest] Updating package lists \
         (third-party repos)...'\n",
    );
    s.push_str("apt-get update -qq\n\n");

    // Single install for all third-party + profile packages
    let third_party: Vec<&str> = GH_PACKAGES
        .iter()
        .chain(DOCKER_PACKAGES)
        .chain(&extra_apt)
        .copied()
        .collect();

    if !third_party.is_empty() {
        s.push_str("echo '  [guest] Installing third-party packages...'\n");
        s.push_str(
            "apt-get install -y -qq \"${APT_OPTS[@]}\" \
             --no-install-recommends \\\n    ",
        );
        s.push_str(&third_party.join(" "));
        s.push_str(" < /dev/null\n");
    }

    // Profile post-install scripts (rustup, etc.)
    for post in &post_installs {
        s.push('\n');
        s.push_str(post);
        if !post.ends_with('\n') {
            s.push('\n');
        }
    }

    // Test hook: inject a provision failure to exercise error detection.
    // Only activates when COOP_TEST_INJECT_PROVISION_FAILURE is set.
    if std::env::var("COOP_TEST_INJECT_PROVISION_FAILURE").is_ok() {
        s.push_str("\necho '  [guest] INJECTED FAILURE FOR TESTING'\n");
        s.push_str("exit 1\n");
    }

    // Guest config sets the user and shortcuts before selected installers run.
    s.push_str(SCRIPT_GUEST_CONFIG);
    // Direct binary download (runs as root in chroot, installs for guest user).
    if agents.contains(crate::agents::AgentId::Claude) {
        s.push_str(SCRIPT_CLAUDE_CODE);
    }
    // Codex's native installer keeps the full package under the guest user's home.
    if agents.contains(crate::agents::AgentId::Codex) {
        s.push_str(SCRIPT_CODEX);
        s.push_str(SCRIPT_CODEX_ACCOUNT);
    }
    // Grok Build installs under ~/.grok/bin for the guest user.
    if agents.contains(crate::agents::AgentId::Grok) {
        s.push_str(SCRIPT_GROK);
    }

    s
}

fn append_agent_exports(script: &mut String, agents: &crate::agents::AgentSet) {
    use crate::agents::AgentId;
    for (name, agent) in [
        ("CLAUDE", AgentId::Claude),
        ("CODEX", AgentId::Codex),
        ("GROK", AgentId::Grok),
    ] {
        script.push_str("export COOP_HAS_");
        script.push_str(name);
        script.push('=');
        script.push(if agents.contains(agent) { '1' } else { '0' });
        script.push('\n');
    }
}

/// Compose the full chroot script from recipe + marker + post-install + cleanup.
fn compose_full_script(
    recipe: &str,
    version_marker_json: &str,
    post_install: Option<&str>,
) -> String {
    let mut s = String::with_capacity(recipe.len() + 1024);
    s.push_str(recipe);

    if let Some(pi) = post_install {
        s.push_str("\necho '  [guest] Running post-install script...'\n");
        s.push_str("(\n");
        s.push_str(pi);
        s.push_str("\n)\n");
    }

    s.push_str("\necho '  [guest] Writing version marker...'\n");
    s.push_str("cat > /etc/coop-template <<'MARKEREOF'\n");
    s.push_str(version_marker_json);
    s.push_str("\nMARKEREOF\n");

    s.push_str(SCRIPT_CLEANUP);

    s
}

// ── Script segments (embedded from scripts/guest/ at compile time) ─────

const SCRIPT_PREAMBLE: &str = include_str!("../scripts/guest/preamble.sh");
const SCRIPT_GUEST_CONFIG: &str = include_str!("../scripts/guest/guest-config.sh");
const SCRIPT_CLEANUP: &str = include_str!("../scripts/guest/cleanup.sh");
#[cfg(target_os = "linux")]
const SCRIPT_BUILDER_NETWORK: &str = include_str!("../scripts/guest/builder-network.sh");

// ── Infrastructure (prerequisites, FC, kernel) ────────────────

fn check_host_requirements() -> Result<()> {
    step("Checking host requirements");

    if !Path::new("/dev/kvm").exists() {
        bail!(
            "/dev/kvm not found. Firecracker requires KVM.\n\
             Make sure you're on a Linux host with KVM enabled \
             (check `lsmod | grep kvm`)."
        );
    }
    eprintln!("  /dev/kvm: present");

    let arch = Architecture::current()?;
    eprintln!("  Architecture: {arch}");

    SetupTool::Curl.resolve()?;

    Ok(())
}

fn ensure_kvm_access(skip_confirm: bool) -> Result<()> {
    let kvm = Path::new("/dev/kvm");
    if has_kvm_access(kvm) {
        step("KVM access: OK");
        return Ok(());
    }

    step("Granting KVM access");
    eprintln!("  /dev/kvm exists but you don't have read/write access.");
    fix_kvm_access(skip_confirm)?;
    eprintln!("  /dev/kvm: OK");
    Ok(())
}

fn has_kvm_access(kvm: &Path) -> bool {
    fs::metadata(kvm)
        .map(|m| {
            use std::os::unix::fs::MetadataExt;
            let mode = m.mode();
            let uid = unsafe { libc::getuid() };
            let gid = unsafe { libc::getgid() };
            if uid == m.uid() {
                mode & 0o600 == 0o600
            } else if gid == m.gid() {
                mode & 0o060 == 0o060
            } else {
                mode & 0o006 == 0o006
            }
        })
        .unwrap_or(false)
}

fn fix_kvm_access(skip_confirm: bool) -> Result<()> {
    // Prefer setfacl (immediate, no re-login needed)
    if SetupTool::Setfacl.resolve_if_present()?.is_some() {
        let uid = unsafe { libc::getuid() }; // SAFETY: getuid has no preconditions.
        let cmd = format!("sudo setfacl -m u:{uid}:rw /dev/kvm");
        if !confirm(&cmd, skip_confirm)? {
            bail!("Cannot proceed without /dev/kvm access");
        }
        SetupTool::Setfacl
            .elevated()?
            .args(["-m", &format!("u:{uid}:rw"), "/dev/kvm"])
            .run_bounded(SETUP_TOOL_DEADLINE)?;
        return Ok(());
    }

    // Fall back to adding user to kvm group
    let user = SetupTool::Id
        .command()?
        .arg("-run")
        .capture_bounded(SETUP_TOOL_DEADLINE, 4096)?;
    let user = user.trim();
    let cmd = format!("sudo usermod -aG kvm {user}");
    eprintln!("  setfacl not available, will add you to the kvm group instead.");
    eprintln!("  NOTE: group changes require re-login to take effect.");
    if !confirm(&cmd, skip_confirm)? {
        bail!("Cannot proceed without /dev/kvm access");
    }
    SetupTool::Usermod
        .elevated()?
        .args(["-aG", "kvm", "--", user])
        .run_bounded(SETUP_TOOL_DEADLINE)?;

    if !has_kvm_access(Path::new("/dev/kvm")) {
        bail!(
            "Added {user} to kvm group, but it won't take effect until you re-login.\n\
             Run `newgrp kvm` or log out and back in, then retry."
        );
    }

    Ok(())
}

fn install_system_packages(cfg: &CoopConfig, skip_confirm: bool) -> Result<()> {
    let mut missing = Vec::new();
    let mut missing_tools = Vec::new();

    for (tool, package) in [
        ("setfacl", "acl"),
        ("unsquashfs", "squashfs-tools"),
        ("mkfs.ext4", "e2fsprogs"),
    ] {
        let role = match tool {
            "setfacl" => SetupTool::Setfacl,
            "unsquashfs" => SetupTool::Unsquashfs,
            "mkfs.ext4" => SetupTool::MkfsExt4,
            _ => unreachable!("fixed package prerequisite"),
        };
        if role.resolve_if_present()?.is_none() {
            missing.push(package);
            missing_tools.push(tool);
        }
    }

    for (tool, identity, package) in [
        ("ssh", crate::openssh::OpenSshTool::Ssh, "openssh-client"),
        ("scp", crate::openssh::OpenSshTool::Scp, "openssh-client"),
        ("rsync", crate::openssh::OpenSshTool::Rsync, "rsync"),
    ] {
        match crate::openssh::prerequisite_available(identity, &cfg.ssh.host_tools) {
            Ok(true) => {}
            Ok(false) => {
                if !missing.contains(&package) {
                    missing.push(package);
                }
                missing_tools.push(tool);
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Failed to validate required host transport client '{tool}'")
                });
            }
        }
    }

    if missing.is_empty() {
        step("System packages: all present");
        return Ok(());
    }

    step("Missing system packages");
    if SetupTool::AptGet.resolve_if_present()?.is_none() {
        bail!(
            "Missing host tools: {}.\n\
             Automatic host package installation requires a trusted system apt-get.\n\
             Install the packages providing these tools with your host's package manager, \
             then rerun `coop setup`.",
            missing_tools.join(", "),
        );
    }

    let pkg_list = missing.join(" ");
    eprintln!("  Need to install: {pkg_list}");

    let cmd = format!("sudo apt-get install -y {pkg_list}");
    if !confirm(&cmd, skip_confirm)? {
        bail!("Cannot proceed without required packages: {pkg_list}");
    }

    SetupTool::apt_install_command()?
        .args(["install", "-y"])
        .args(&missing)
        .run_bounded(SETUP_TOOL_DEADLINE)
        .context("Package installation failed")?;

    Ok(())
}

fn install_firecracker(cfg: &CoopConfig, skip_confirm: bool) -> Result<()> {
    let fc_path = crate::firecracker_install::firecracker_path();
    if managed_release_exists()? {
        crate::firecracker_install::verify_pair()
            .context("Managed Firecracker installation is incomplete or untrusted")?;
        step(&format!(
            "Firecracker/jailer pair: already at {}",
            fc_path.display()
        ));
        return Ok(());
    }

    step("Installing Firecracker");

    let arch = Architecture::current()?;

    let latest = FirecrackerRelease::parse(crate::firecracker_install::RELEASE)?;
    eprintln!("  Managed version: {latest}");

    let tarball_name = format!("firecracker-{latest}-{arch}.tgz");
    let url = format!("{GH_RELEASES}/download/{latest}/{tarball_name}");

    eprintln!("  Download URL: {url}");
    eprintln!("  Install to:   {}", fc_path.display());

    if !confirm(
        &format!("Download and install Firecracker {latest}"),
        skip_confirm,
    )? {
        bail!("Firecracker installation cancelled");
    }

    let tarball = tempfile::Builder::new()
        .prefix(".coop-firecracker-download-")
        .tempfile_in(&cfg.data_dir)
        .context("Failed to stage Firecracker download")?;

    curl_output(
        &SetupTool::Curl
            .command()?
            .args(["-fSL", "--max-filesize"])
            .arg(FIRECRACKER_ARCHIVE_MAX_BYTES.to_string())
            .arg("-o")
            .arg(tarball.path())
            .arg(&url),
        Duration::from_secs(3600),
        64 * 1024,
    )
    .context("Failed to download Firecracker tarball")?;

    let expected = crate::firecracker_install::expected_archive_hash()?;
    let extracted =
        extract_firecracker_archive(tarball.path(), &cfg.data_dir, &latest, arch, expected)?;
    publish_managed_firecracker_pair(extracted.path(), &latest, arch)?;
    crate::firecracker_install::verify_pair()
        .context("Published Firecracker/jailer pair failed verification")?;

    // Do not execute a network artifact merely to print a version string.
    eprintln!("  Installed Firecracker {latest}");

    Ok(())
}

fn managed_release_exists() -> Result<bool> {
    path_exists_without_following_links(&crate::firecracker_install::release_dir())
}

fn path_exists_without_following_links(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("Cannot inspect {}", path.display())),
    }
}

fn extract_firecracker_archive(
    tarball: &Path,
    data_dir: &Path,
    latest: &FirecrackerRelease,
    arch: Architecture,
    expected: Sha256Hash,
) -> Result<tempfile::TempDir> {
    verify_firecracker_archive(tarball, expected, FIRECRACKER_ARCHIVE_MAX_BYTES)?;
    let strip_prefix = format!("release-{latest}-{arch}/firecracker-{latest}-{arch}");
    let gzip = SetupTool::Gzip.resolve()?;
    let extracted_dir = tempfile::Builder::new()
        .prefix(".coop-firecracker-extract-")
        .tempdir_in(data_dir)
        .context("Failed to stage Firecracker extraction")?;
    SetupTool::Tar
        .command()?
        .args(["-xf"])
        .arg(tarball)
        .arg("--use-compress-program")
        .arg(gzip.launch_path())
        .arg("-C")
        .arg(extracted_dir.path())
        .arg("--strip-components=1")
        .arg(&strip_prefix)
        .run_bounded(SETUP_TOOL_DEADLINE)
        .context("Failed to extract Firecracker binary")?;

    let extracted = extracted_dir
        .path()
        .join(format!("firecracker-{latest}-{arch}"));
    ensure_extracted_regular_file(&extracted)?;
    let jailer_prefix = format!("release-{latest}-{arch}/jailer-{latest}-{arch}");
    SetupTool::Tar
        .command()?
        .args(["-xf"])
        .arg(tarball)
        .arg("--use-compress-program")
        .arg(gzip.launch_path())
        .arg("-C")
        .arg(extracted_dir.path())
        .arg("--strip-components=1")
        .arg(&jailer_prefix)
        .run_bounded(SETUP_TOOL_DEADLINE)
        .context("Failed to extract matching Firecracker jailer")?;
    let jailer_extracted = extracted_dir.path().join(format!("jailer-{latest}-{arch}"));
    ensure_extracted_regular_file(&jailer_extracted)?;
    for component in [&extracted, &jailer_extracted] {
        SetupTool::Chmod
            .command()?
            .arg("+x")
            .arg(component)
            .run_bounded(SETUP_TOOL_DEADLINE)
            .context("Failed to make Firecracker release component executable")?;
    }
    Ok(extracted_dir)
}

fn verify_firecracker_archive(tarball: &Path, expected: Sha256Hash, max_bytes: u64) -> Result<()> {
    use sha2::Digest as _;

    let mut file = fs::File::open(tarball).context("Failed to open Firecracker archive")?;
    let mut hasher = sha2::Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    let mut size = 0_u64;
    loop {
        let count =
            io::Read::read(&mut file, &mut buffer).context("Failed to read Firecracker archive")?;
        if count == 0 {
            break;
        }
        size += count as u64;
        if size > max_bytes {
            bail!("Firecracker release archive exceeds the download size limit");
        }
        hasher.update(&buffer[..count]);
    }
    let actual: Sha256Hash = hex::encode(hasher.finalize()).parse()?;
    if actual != expected {
        bail!("Firecracker release archive checksum does not match the pinned digest");
    }
    Ok(())
}

fn publish_managed_firecracker_pair(
    extracted: &Path,
    release: &FirecrackerRelease,
    arch: Architecture,
) -> Result<()> {
    use crate::host_tool::{TrustedToolPolicy, validate_trusted_path};

    let policy = TrustedToolPolicy::new("/", [], 0);
    validate_trusted_path(Path::new("/var/lib"), &policy)
        .map_err(anyhow::Error::msg)
        .context("Firecracker installation requires a trusted /var/lib")?;
    if path_exists_without_following_links(Path::new("/var/lib/coop"))? {
        validate_trusted_path(Path::new("/var/lib/coop"), &policy)
            .map_err(anyhow::Error::msg)
            .context("Existing /var/lib/coop is not trusted")?;
    }
    let root = crate::firecracker_install::install_root();
    if path_exists_without_following_links(root)? {
        validate_trusted_path(root, &policy)
            .map_err(anyhow::Error::msg)
            .context("Firecracker installation root is not trusted")?;
    } else {
        SetupTool::Mkdir
            .elevated()?
            .args(["-p", "-m", "0755"])
            .arg(root)
            .run_bounded(SETUP_TOOL_DEADLINE)
            .context("Failed to create root-owned Firecracker installation root")?;
        validate_trusted_path(root, &policy)
            .map_err(anyhow::Error::msg)
            .context("Created Firecracker installation root is not trusted")?;
    }
    let _installation_lock =
        crate::fs_util::lock_existing_dir_bounded(root, Duration::from_secs(30))?;
    cleanup_stale_managed_firecracker_staging(root, &policy)?;
    if managed_release_exists()? {
        return crate::firecracker_install::verify_pair()
            .context("Concurrent managed Firecracker installation is not trusted");
    }

    let parent = extracted
        .parent()
        .context("Firecracker extraction has no parent directory")?;
    let random_name = tempfile::Builder::new()
        .prefix(".coop-firecracker-stage-")
        .tempfile_in(parent)
        .context("Failed to choose Firecracker installation staging name")?;
    let stage_name = random_name
        .path()
        .file_name()
        .context("Firecracker installation staging name is missing")?;
    let stage = root.join(stage_name);
    SetupTool::Mkdir
        .elevated()?
        .args(["-m", "0700"])
        .arg(&stage)
        .run_bounded(SETUP_TOOL_DEADLINE)
        .context("Failed to create root-owned Firecracker staging directory")?;

    let result = (|| {
        for (name, source) in [
            ("firecracker", format!("firecracker-{release}-{arch}")),
            ("jailer", format!("jailer-{release}-{arch}")),
        ] {
            let source = open_extracted_regular_file(&extracted.join(source))?;
            SetupTool::Install
                .elevated()?
                .args(["-m", "0755"])
                .arg("/dev/stdin")
                .arg(stage.join(name))
                .run_bounded_with_file(source, SETUP_TOOL_DEADLINE)
                .with_context(|| format!("Failed to stage managed {name}"))?;
        }
        SetupTool::Chmod
            .elevated()?
            .arg("0755")
            .arg(&stage)
            .run_bounded(SETUP_TOOL_DEADLINE)
            .context("Failed to make Firecracker staging directory readable")?;
        crate::firecracker_install::verify_pair_at(&stage)
            .context("Staged Firecracker/jailer pair is not trusted")?;
        let destination = crate::firecracker_install::release_dir();
        let publish = SetupTool::Mv
            .elevated()?
            .args(["-T", "--"])
            .arg(&stage)
            .arg(&destination)
            .run_bounded(SETUP_TOOL_DEADLINE);
        if let Err(error) = publish {
            // A previous coop process may have exited while its privileged
            // writer was still publishing. Its rename can win this race after
            // our parent-only lock was acquired. Accept only the verified pair.
            crate::firecracker_install::verify_pair().with_context(|| {
                format!("Failed to publish the managed Firecracker/jailer pair: {error:#}")
            })?;
        }
        Ok::<(), anyhow::Error>(())
    })();
    if stage.exists() {
        let cleanup = SetupTool::Rm
            .elevated()?
            .args(["-rf", "--"])
            .arg(&stage)
            .run_bounded(SETUP_TOOL_DEADLINE);
        if let Err(error) = cleanup {
            return Err(error).context("Failed to remove incomplete Firecracker staging directory");
        }
    }
    result
}

fn cleanup_stale_managed_firecracker_staging(
    root: &Path,
    policy: &crate::host_tool::TrustedToolPolicy,
) -> Result<()> {
    let safe_age = SETUP_TOOL_DEADLINE + Duration::from_secs(60);
    for entry in fs::read_dir(root).context("Cannot inspect managed Firecracker staging")? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(suffix) = name.strip_prefix(".coop-firecracker-stage-") else {
            continue;
        };
        if suffix.len() != 6 || !suffix.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            continue;
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_dir()
            || !metadata
                .modified()?
                .elapsed()
                .is_ok_and(|age| age >= safe_age)
        {
            continue;
        }
        crate::host_tool::validate_trusted_path(&path, policy)
            .map_err(anyhow::Error::msg)
            .context("Stale Firecracker staging directory is not trusted")?;
        SetupTool::Rm
            .elevated()?
            .args(["-rf", "--"])
            .arg(&path)
            .run_bounded(SETUP_TOOL_DEADLINE)
            .context("Failed to remove stale Firecracker staging directory")?;
    }
    Ok(())
}

fn ensure_extracted_regular_file(path: &Path) -> Result<()> {
    if !fs::symlink_metadata(path)?.file_type().is_file() {
        bail!("Extracted Firecracker component is not a regular file");
    }
    Ok(())
}

fn open_extracted_regular_file(path: &Path) -> Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| {
            format!(
                "Cannot open extracted Firecracker component {}",
                path.display()
            )
        })?;
    if !file.metadata()?.is_file() {
        bail!("Extracted Firecracker component is not a regular file");
    }
    Ok(file)
}

fn fetch_kernel(cfg: &CoopConfig, skip_confirm: bool) -> Result<()> {
    let _kernel_lock =
        crate::fs_util::lock_sibling_bounded(&cfg.vm.kernel_path, Duration::from_secs(30))?;
    let kernel_prefix = kernel_staging_prefix(&cfg.vm.kernel_path);
    if let Some(parent) = cfg.vm.kernel_path.parent() {
        cleanup_stale_staging(parent, &kernel_prefix)?;
    }
    if cfg.vm.kernel_path.exists() {
        step(&format!(
            "Kernel: already at {}",
            cfg.vm.kernel_path.display()
        ));
        return Ok(());
    }

    step("Fetching guest kernel");

    let arch = Architecture::current()?;
    let start = FcVersion::parse(crate::firecracker_install::RELEASE)?;

    eprintln!(
        "  Looking for kernels in CI bucket (managed release: {})...",
        start.ci_dirname()
    );

    let (ci_version, keys) = find_latest_ci_assets(
        start,
        arch,
        "vmlinux-",
        |k| k.contains("vmlinux-") && !k.ends_with(".config"),
        s3_list_keys,
    )?;

    let kernel_key = keys.into_iter().max().context("No kernel keys found")?;
    let kernel_url = format!("{S3_BUCKET}/{kernel_key}");
    let kernel_name = kernel_key.rsplit('/').next().unwrap_or("vmlinux");

    eprintln!(
        "  Found kernel: {kernel_name} (from {})",
        ci_version.ci_dirname()
    );
    eprintln!("  URL: {kernel_url}");
    eprintln!("  Output: {}", cfg.vm.kernel_path.display());

    if !confirm(&format!("Download kernel {kernel_name}"), skip_confirm)? {
        bail!("Kernel download cancelled");
    }

    let parent = cfg
        .vm
        .kernel_path
        .parent()
        .context("Kernel path has no parent")?;
    fs::create_dir_all(parent)?;
    let staged = tempfile::Builder::new()
        .prefix(&kernel_prefix)
        .tempfile_in(parent)
        .context("Failed to stage kernel download")?;

    curl_output(
        &SetupTool::Curl
            .command()?
            .args(["-fSL", "-o"])
            .arg(staged.path())
            .arg(&kernel_url),
        Duration::from_secs(3600),
        64 * 1024,
    )
    .context("Failed to download kernel")?;
    staged
        .persist(&cfg.vm.kernel_path)
        .map_err(|error| error.error)
        .context("Failed to publish downloaded kernel")?;

    eprintln!("  Kernel downloaded");
    Ok(())
}

// ── Rootfs build helpers ──────────────────────────────────────

fn discover_ci_rootfs() -> Result<String> {
    let arch = Architecture::current()?;
    let start = FcVersion::parse(crate::firecracker_install::RELEASE)?;

    eprintln!(
        "  Looking for rootfs in CI bucket (managed release: {})...",
        start.ci_dirname()
    );

    let (ci_version, keys) = find_latest_ci_assets(
        start,
        arch,
        "ubuntu-",
        |k| k.ends_with(".squashfs"),
        s3_list_keys,
    )
    .context(
        "Could not find a Firecracker CI rootfs in S3. CI assets lag a \
         Firecracker release by days to weeks; retry later once the matching \
         firecracker-ci/vX.Y/ directory is published.",
    )?;

    let rootfs_key = keys.into_iter().max().context("No rootfs keys found")?;
    eprintln!("  Found rootfs in {}", ci_version.ci_dirname());
    Ok(format!("{S3_BUCKET}/{rootfs_key}"))
}

/// Maximum number of older minor versions to try when the latest
/// Firecracker release has no CI assets in S3.
///
/// CI assets typically lag a release by days to weeks (the GitHub release
/// is cut before the Buildkite pipeline publishes the matching
/// `firecracker-ci/vX.Y/` directory). Walking back too far risks pulling
/// a rootfs/kernel built for a Firecracker that has diverged in API.
const FC_CI_FALLBACK_MINORS: u16 = 4;

/// List S3 keys under a given prefix in the Firecracker CI bucket.
///
/// Returns the raw `<Key>` strings parsed out of the S3 `ListObjectsV2`
/// XML response. An empty response (the prefix has no objects) returns
/// an empty Vec rather than an error.
fn s3_list_keys(prefix: &str) -> Result<Vec<String>> {
    let list_url = format!("{S3_BUCKET}/?prefix={prefix}&list-type=2");
    let output = curl_output(
        &SetupTool::Curl.command()?.args(["-sf", &list_url]),
        Duration::from_secs(60),
        1024 * 1024,
    )
    .with_context(|| format!("Failed to list S3 artifacts under {prefix}"))?;
    let body = String::from_utf8_lossy(&output.stdout);
    Ok(body
        .split("<Key>")
        .skip(1)
        .filter_map(|s| s.split("</Key>").next())
        .map(str::to_owned)
        .collect())
}

/// Walk back minor versions from `start` until a CI bucket with matching
/// assets is found, returning the version used and the matching keys.
///
/// CI assets for the latest Firecracker release can lag the GitHub
/// release by days. Rather than failing setup when that happens, fall
/// back to the next older minor (still within the same major). The
/// first version whose listing contains at least one key matching
/// `filter` is returned. A WARN is logged whenever a fallback is used
/// so the user knows the CI bucket is behind.
///
/// `list_keys` is injected so unit tests can exercise the walk without
/// touching the network.
fn find_latest_ci_assets(
    start: FcVersion,
    arch: Architecture,
    prefix_suffix: &str,
    filter: impl Fn(&str) -> bool,
    list_keys: impl Fn(&str) -> Result<Vec<String>>,
) -> Result<(FcVersion, Vec<String>)> {
    let mut tried = Vec::with_capacity(usize::from(FC_CI_FALLBACK_MINORS));
    for back in 0..FC_CI_FALLBACK_MINORS {
        let Some(minor) = start.minor.checked_sub(back) else {
            break;
        };
        let candidate = FcVersion {
            major: start.major,
            minor,
        };
        let ci_dir = candidate.ci_dirname();
        let prefix = format!("firecracker-ci/{ci_dir}/{arch}/{prefix_suffix}");
        let matches: Vec<String> = list_keys(&prefix)?
            .into_iter()
            .filter(|k| valid_ci_key(k, &prefix) && filter(k))
            .collect();
        if !matches.is_empty() {
            if back > 0 {
                tracing::warn!(
                    latest = %start.ci_dirname(),
                    using = %ci_dir,
                    "Firecracker CI bucket has no '{prefix_suffix}' assets for the latest release; \
                     falling back to {ci_dir}"
                );
                eprintln!(
                    "  Warning: CI bucket has no '{prefix_suffix}' assets for {} \
                     — using {ci_dir} instead",
                    start.ci_dirname()
                );
            }
            return Ok((candidate, matches));
        }
        tried.push(ci_dir);
    }
    bail!(
        "No Firecracker CI assets matching '{prefix_suffix}' found for {arch} \
         in any of: {}",
        tried.join(", ")
    );
}

/// S3 keys become URL paths. CI assets use one flat object name below the
/// version/architecture prefix.
fn valid_ci_key(key: &str, prefix: &str) -> bool {
    let Some(suffix) = key.strip_prefix(prefix) else {
        return false;
    };
    !suffix.is_empty()
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// Keep the unmodified CI artifact across image builds. The setup lock covers
/// both publication and validation. Extraction attempts to remove the previous
/// working tree first, but cleanup failures are non-fatal and can leave stale files.
#[derive(Serialize, Deserialize)]
struct RootfsCacheManifest {
    source_url: String,
    sha256: String,
}

fn rootfs_cache_paths(data_dir: &Path) -> (PathBuf, PathBuf) {
    (
        data_dir.join("rootfs-cache.squashfs"),
        data_dir.join("rootfs-cache.json"),
    )
}

fn cached_rootfs(
    data_dir: &Path,
    rootfs_url: &str,
    download: impl FnOnce(&Path) -> Result<()>,
) -> Result<PathBuf> {
    let (cache, manifest_path) = rootfs_cache_paths(data_dir);
    if rootfs_cache_valid(&cache, &manifest_path, rootfs_url) {
        eprintln!("  Reusing verified rootfs download");
        return Ok(cache);
    }

    let staged = tempfile::Builder::new()
        .prefix(".coop-rootfs-download-")
        .tempfile_in(data_dir)
        .context("Failed to stage rootfs download")?;

    eprintln!("  Downloading rootfs...");
    download(staged.path())?;
    let digest = rootfs_file_hash(staged.path()).context("Failed to hash rootfs download")?;
    if fs::metadata(staged.path())?.len() == 0 {
        bail!("Downloaded rootfs is empty");
    }
    staged
        .persist(&cache)
        .map_err(|error| error.error)
        .context("Failed to publish rootfs download")?;

    let manifest = tempfile::Builder::new()
        .prefix(".coop-rootfs-download-")
        .tempfile_in(data_dir)
        .context("Failed to stage rootfs cache manifest")?;
    let metadata = RootfsCacheManifest {
        source_url: rootfs_url.to_owned(),
        sha256: digest,
    };
    fs::write(manifest.path(), serde_json::to_vec(&metadata)?)
        .context("Failed to write rootfs cache manifest")?;
    manifest
        .persist(&manifest_path)
        .map_err(|error| error.error)
        .context("Failed to publish rootfs cache manifest")?;
    Ok(cache)
}

fn rootfs_cache_valid(cache: &Path, manifest_path: &Path, rootfs_url: &str) -> bool {
    let Ok(cache_meta) = fs::symlink_metadata(cache) else {
        return false;
    };
    let Ok(manifest_meta) = fs::symlink_metadata(manifest_path) else {
        return false;
    };
    if !cache_meta.file_type().is_file()
        || cache_meta.len() == 0
        || !manifest_meta.file_type().is_file()
        || manifest_meta.len() > 4096
    {
        return false;
    }
    let Ok(bytes) = fs::read(manifest_path) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_slice::<RootfsCacheManifest>(&bytes) else {
        return false;
    };
    if manifest.source_url != rootfs_url {
        return false;
    }
    let Ok(actual) = rootfs_file_hash(cache) else {
        return false;
    };
    actual == manifest.sha256
}

/// An unpack failure can mean the downloaded bytes are invalid. Do not make
/// every later setup retry the same artifact indefinitely.
fn unpack_cached_rootfs(
    data_dir: &Path,
    rootfs_url: &str,
    download: impl FnOnce(&Path) -> Result<()>,
    unpack: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let cache = cached_rootfs(data_dir, rootfs_url, download)?;
    let result = unpack(&cache);
    if result.is_err() {
        let (_, manifest_path) = rootfs_cache_paths(data_dir);
        for path in [&manifest_path, &cache] {
            if let Err(error) = fs::remove_file(path)
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!("Failed to discard invalid rootfs cache entry: {error}");
            }
        }
    }
    result
}

fn rootfs_file_hash(path: &Path) -> Result<String> {
    use sha2::Digest as _;

    let mut file = fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let count = io::Read::read(&mut file, &mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn download_and_unpack_rootfs(cfg: &CoopConfig, rootfs_url: &str) -> Result<()> {
    let unpack_dir = cfg.data_dir.join("squashfs-root");
    unpack_cached_rootfs(
        &cfg.data_dir,
        rootfs_url,
        |path| {
            curl_output(
                &SetupTool::Curl
                    .command()?
                    .args(["-fSL", "-o"])
                    .arg(path)
                    .arg(rootfs_url),
                Duration::from_secs(3600),
                64 * 1024,
            )
            .context("Failed to download rootfs")?;
            Ok(())
        },
        |squashfs| {
            eprintln!("  Unpacking squashfs...");
            if let Err(e) = SetupTool::Rm
                .elevated()?
                .arg("-rf")
                .arg("--")
                .arg(&unpack_dir)
                .run_bounded(SETUP_TOOL_DEADLINE)
            {
                tracing::debug!("Failed to remove old unpack dir (non-fatal): {e}");
            }
            SetupTool::Unsquashfs
                .elevated()?
                .arg("-d")
                .arg(&unpack_dir)
                .arg(squashfs)
                .run_bounded(SETUP_TOOL_DEADLINE)
                .context("Failed to unpack squashfs image")?;
            Ok(())
        },
    )
}

fn inject_ssh_keys(cfg: &CoopConfig) -> Result<()> {
    let ssh_key_path = cfg.ssh_key_path();
    if !ssh_key_path.exists() {
        eprintln!("  Generating SSH key pair for VM access...");
        SetupTool::SshKeygen
            .command()?
            .args(["-t", "ed25519", "-f"])
            .arg(&ssh_key_path)
            .args(["-N", "", "-q"])
            .run_bounded(SETUP_TOOL_DEADLINE)
            .context("Failed to generate SSH key")?;
    }

    let public_key_path = ssh_key_path.with_extension("pub");
    let pubkey = crate::fs_util::PrivateDir::open_existing(&cfg.data_dir)?
        .read_to_string(
            public_key_path
                .file_name()
                .context("SSH public key has no name")?,
        )
        .context("Failed to read generated SSH public key")?;

    let unpack_dir = cfg.data_dir.join("squashfs-root");
    let auth_keys_dir = unpack_dir.join("root/.ssh");
    SetupTool::Mkdir
        .elevated()?
        .arg("-p")
        .arg(&auth_keys_dir)
        .run_bounded(SETUP_TOOL_DEADLINE)?;

    let auth_keys_path = auth_keys_dir.join("authorized_keys");
    SetupTool::Tee
        .elevated()?
        .arg(&auth_keys_path)
        .stdin_write_bounded(pubkey.as_bytes(), SETUP_TOOL_DEADLINE)
        .context("Failed to write authorized_keys")?;

    Ok(())
}

/// Create the ext4 template image from the unpacked squashfs.
#[cfg(target_os = "linux")]
fn create_ext4_image(cfg: &CoopConfig, output_path: &Path) -> Result<()> {
    eprintln!(
        "  Creating ext4 template image ({} GiB)...",
        cfg.vm.template_size_gib
    );
    if let Some(parent) = output_path.parent() {
        crate::fs_util::private_dir(parent)?;
    }

    crate::fs_util::atomic_write_with_mode(output_path, "", 0o600)?;
    crate::privileged_disk::truncate_gib(output_path, cfg.vm.template_size_gib.as_u32())?;
    crate::privileged_disk::format(output_path).context("Failed to create ext4 template image")?;
    crate::privileged_disk::fsck_read(output_path).context("Template verification failed")?;

    Ok(())
}

/// Experimental builder path for issue #474. The old image is still staged;
/// only this disposable instance's disk is ever booted or modified by guests.
#[cfg(target_os = "linux")]
fn ensure_firecracker_builder_name(cfg: &CoopConfig) -> Result<InstanceName> {
    if let Some(name) = cfg.firecracker_builder_name()? {
        return Ok(name);
    }
    crate::fs_util::private_dir(&cfg.data_dir)?;
    for _ in 0..32 {
        let mut bytes = [0_u8; 16];
        getrandom::fill(&mut bytes).context("Cannot generate builder identity")?;
        let name = InstanceName::new(&format!("setup-{}", hex::encode(bytes)))?;
        if fs::symlink_metadata(cfg.instances_dir().join(name.as_str())).is_ok() {
            continue;
        }
        let record = cfg.data_dir.join("firecracker-builder-name");
        crate::fs_util::atomic_write_with_mode(&record, &format!("{name}\n"), 0o600)?;
        fs::File::open(&record)?.sync_all()?;
        fs::File::open(&cfg.data_dir)?.sync_all()?;
        return Ok(name);
    }
    bail!("Could not reserve an unused Firecracker builder identity")
}

#[cfg(target_os = "linux")]
fn recover_firecracker_builder(cfg: &CoopConfig, name: &InstanceName) -> Result<()> {
    let dir = cfg.instances_dir().join(name.as_str());
    match fs::symlink_metadata(&dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("Cannot inspect interrupted builder directory"),
        Ok(_) => {}
    }
    let previous =
        Instance::load(&dir).context("Cannot recover interrupted Firecracker builder metadata")?;
    if previous.name != *name || previous.dir != dir {
        bail!("Saved Firecracker builder identity does not match its instance directory");
    }
    cleanup_builder_vm(cfg, &previous).context("Cannot recover interrupted Firecracker builder")
}

/// Hold the builder lifecycle lock until `destroy --all` or uninstall has
/// finished deleting shared state, so an in-flight builder cannot reappear.
#[cfg(target_os = "linux")]
pub(crate) fn recover_firecracker_builder_for_purge(
    cfg: &CoopConfig,
) -> Result<crate::fs_util::FileLock> {
    let lock = crate::fs_util::lock_sibling(&cfg.data_dir.join("firecracker-builder"))?;
    if let Some(name) = cfg.firecracker_builder_name()? {
        recover_firecracker_builder(cfg, &name)?;
    }
    Ok(lock)
}

#[cfg(target_os = "linux")]
#[expect(
    clippy::too_many_lines,
    reason = "ordered builder lifecycle and cleanup"
)]
fn install_guest_packages_in_builder(
    cfg: &CoopConfig,
    image: &ImageName,
    staging: &Path,
    script: &str,
    guest_user: &GuestUser,
    agents: &crate::agents::AgentSet,
    builder_timeout: Option<Duration>,
) -> Result<()> {
    use crate::backend::{Hostname, SshUser};
    use crate::config::{AllocationName, FirecrackerControlMode};
    use crate::remote_command::RemoteCommand;
    use std::io::{Seek as _, SeekFrom};
    use std::num::{NonZeroU16, NonZeroU32};
    use std::time::Instant;

    // One builder identity per installation lets a retry find an interrupted
    // VMM, disk, and TAP before allocating another network identity.
    let _builder_lock = crate::fs_util::lock_sibling(&cfg.data_dir.join("firecracker-builder"))?;
    let builder_name = ensure_firecracker_builder_name(cfg)?;
    recover_firecracker_builder(cfg, &builder_name)?;
    let (mut builder, _provisioning) =
        cfg.allocate_for_provisioning(AllocationName::Builder(&builder_name), image)?;
    builder.firecracker_control = FirecrackerControlMode::LegacyTcp;
    let deadline = builder_timeout.unwrap_or(SETUP_TOOL_DEADLINE);
    let started = Instant::now();
    let result = (|| -> Result<()> {
        builder.save()?;
        eprintln!("  Starting temporary Firecracker builder VM...");
        reflink_copy(staging, &builder.rootfs_path())?;
        prepare_builder_image(&builder)?;
        let network_deadline = started
            .checked_add(deadline)
            .context("Builder deadline exceeds monotonic clock range")?;
        crate::network::setup_builder_tap(&cfg.network, &builder, network_deadline)?;

        let vm = crate::vm::FirecrackerVm::new_builder(cfg, &builder);
        vm.configure()?;
        let _running = vm.start()?;
        // The bootstrap carries only a readiness probe and listener setup;
        // the potentially private recipe is sent after switching to vsock.
        let bootstrap_target = crate::backend::SshTarget::tcp(
            Hostname::from(builder.guest_ip()),
            NonZeroU16::new(22).context("Fixed builder SSH port is zero")?,
            SshUser::new("root")?,
            std::path::absolute(cfg.ssh_key_path())?,
            cfg.ssh.host_tools.clone(),
        );
        let boot_limit = builder_remaining(started, deadline)?.min(Duration::from_secs(10 * 60));
        wait_builder_bootstrap(&bootstrap_target, &builder, boot_limit)?;
        let status = builder_ssh_status(
            &bootstrap_target,
            RemoteCommand::new().literal("systemctl enable --now coop-vsock-ssh.socket"),
            builder_remaining(started, deadline)?.min(Duration::from_secs(30)),
        )?;
        if !status.success() {
            bail!("Builder vsock socket activation exited with {status}");
        }
        let target = crate::backend::SshTarget::firecracker_vsock(
            builder.vsock_path(),
            NonZeroU32::new(22).context("Fixed builder SSH port is zero")?,
            SshUser::new("root")?,
            std::path::absolute(cfg.ssh_key_path())?,
            cfg.ssh.host_tools.clone(),
        )?;
        let status = builder_ssh_status(
            &target,
            RemoteCommand::new().literal("true"),
            builder_remaining(started, deadline)?.min(Duration::from_secs(15)),
        )?;
        if !status.success() {
            bail!("Builder vsock SSH probe exited with {status}");
        }

        let mut input = tempfile::tempfile_in(&cfg.data_dir)
            .context("Cannot create private builder recipe input")?;
        input.write_all(script.as_bytes())?;
        input.write_all(b"\n")?;
        input.write_all(SCRIPT_BUILDER_NETWORK.as_bytes())?;
        input.seek(SeekFrom::Start(0))?;
        let mut upload = target.ssh_command()?;
        upload
            .arg("--")
            .arg(target.addr())
            .arg("umask 077; cat > /root/.coop-builder-recipe.sh");
        let status = crate::process_output::run_status_bounded_with_file(
            &mut upload,
            builder_remaining(started, deadline)?,
            input,
        )
        .context("Cannot send recipe to builder")?;
        if !status.success() {
            bail!("Sending recipe to builder exited with {status}");
        }
        // The recipe runs in its own systemd unit. Stopping ssh.service in a
        // post-install script kills its SSH session, but cannot kill this unit;
        // the unit restores the listeners before the host probes its result.
        let mut runner = tempfile::tempfile_in(&cfg.data_dir)
            .context("Cannot create private builder runner input")?;
        let hold_in_unit = std::env::var("COOP_TEST_BUILDER_HOLD_IN_UNIT").as_deref() == Ok("1");
        runner.write_all(builder_provision_runner(hold_in_unit).as_bytes())?;
        runner.seek(SeekFrom::Start(0))?;
        let mut upload = target.ssh_command()?;
        upload
            .arg("--")
            .arg(target.addr())
            .arg("umask 077; cat > /root/.coop-builder-run.sh");
        let status = crate::process_output::run_status_bounded_with_file(
            &mut upload,
            builder_remaining(started, deadline)?,
            runner,
        )
        .context("Cannot send builder runner")?;
        if !status.success() {
            bail!("Sending builder runner exited with {status}");
        }
        let launch = RemoteCommand::new()
            .literal("systemd-run --unit=coop-builder-provision --property=Type=exec --property=RemainAfterExit=yes --property=StandardOutput=null --property=StandardError=null -- /bin/bash /root/.coop-builder-run.sh ")
            .arg(builder.guest_ip().to_string());
        eprintln!("  Provisioning packages inside builder VM...");
        let status = builder_ssh_status(
            &target,
            launch,
            builder_remaining(started, deadline)?.min(Duration::from_secs(30)),
        )?;
        if !status.success() {
            bail!("Starting builder provisioning unit exited with {status}");
        }
        if hold_in_unit {
            let hold_started = Instant::now();
            loop {
                crate::signal::check_shutdown()?;
                let hold_remaining = Duration::from_secs(10).saturating_sub(hold_started.elapsed());
                if hold_remaining.is_zero() {
                    bail!("Builder test provisioning unit did not reach its hold marker");
                }
                let status = builder_ssh_probe(
                    &target,
                    RemoteCommand::new().literal("test -f /run/coop-builder-unit-hold-started && systemctl is-active --quiet coop-builder-provision.service"),
                    builder_remaining(started, deadline)?.min(hold_remaining).min(Duration::from_secs(2)),
                );
                if status.is_ok_and(|status| status.success()) {
                    let output_policy = builder_ssh_probe(
                        &target,
                        RemoteCommand::new().literal("test \"$(systemctl show -P StandardOutput coop-builder-provision.service)\" = null && test \"$(systemctl show -P StandardError coop-builder-provision.service)\" = null"),
                        builder_remaining(started, deadline)?.min(Duration::from_secs(2)),
                    )?;
                    if !output_policy.success() {
                        bail!("Builder provisioning unit output policy changed");
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            eprintln!("  Builder test hold inside provisioning unit");
        }
        let provision_timeout = if hold_in_unit {
            builder_remaining(started, deadline)?.min(Duration::from_secs(10))
        } else {
            builder_remaining(started, deadline)?
        };
        wait_builder_provision(&target, &builder, provision_timeout)?;

        crate::guest::verify_required_binaries_for_agents(
            guest_user,
            agents,
            "builder VM",
            |path| {
                let status = builder_ssh_status(
                    &target,
                    RemoteCommand::new().literal("test -x ").arg(path),
                    builder_remaining(started, deadline)?.min(Duration::from_secs(30)),
                )?;
                match status.code() {
                    Some(0) => Ok(true),
                    Some(1) => Ok(false),
                    _ => bail!("Builder binary probe failed with {status}"),
                }
            },
            String::new,
        )?;
        let status = builder_ssh_status(
            &target,
            RemoteCommand::new().literal(
                "systemctl stop coop-builder-provision.service && \
             systemctl disable coop-builder-bootstrap.service && \
             rm -f /etc/systemd/system/coop-builder-bootstrap.service \
             /root/coop-builder-bootstrap.sh \
             /root/.coop-builder-recipe.sh \
             /root/.coop-builder-run.sh \
             /etc/ssh/sshd_config.d/99-coop-builder.conf && \
             systemctl daemon-reload && \
             systemctl is-enabled --quiet coop-vsock-ssh.socket && sync",
            ),
            builder_remaining(started, deadline)?.min(Duration::from_secs(30)),
        )?;
        if !status.success() {
            bail!("Builder cleanup command exited with {status}");
        }
        // The builder-only reboot=k argument makes reboot exit Firecracker.
        let _ = builder_ssh_status(
            &target,
            RemoteCommand::new().literal("sync && systemctl reboot"),
            builder_remaining(started, deadline)?.min(Duration::from_secs(30)),
        );
        if !crate::firecracker_service::wait_for_exit(
            &builder,
            builder_remaining(started, deadline)?.min(Duration::from_secs(45)),
        )? {
            bail!("Builder did not exit after guest reboot");
        }
        reflink_copy(&builder.rootfs_path(), staging)?;
        Ok(())
    })();
    let cleanup = cleanup_builder_vm(cfg, &builder);
    match (result, cleanup) {
        (Ok(()), Ok(())) => crate::signal::check_shutdown(),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(cleanup)) => Err(cleanup).context("Builder cleanup failed"),
        (Err(error), Err(cleanup)) => {
            Err(error).context(format!("Builder cleanup also failed: {cleanup:#}"))
        }
    }
}

#[cfg(target_os = "linux")]
fn builder_remaining(started: std::time::Instant, budget: Duration) -> Result<Duration> {
    let remaining = budget.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        bail!("Builder deadline expired");
    }
    Ok(remaining)
}

#[cfg(target_os = "linux")]
fn builder_provision_runner(hold_in_unit: bool) -> String {
    let mut script = String::from("#!/bin/bash\nset -u\nexport COOP_GUEST_IP=\"$1\"\n");
    if hold_in_unit {
        script.push_str("touch /run/coop-builder-unit-hold-started || exit 1\nsleep 300\n");
    }
    script.push_str(
        "result=0\n\
         if /bin/bash /root/.coop-builder-recipe.sh </dev/null; then\n\
           if ! test -f /etc/coop-template || ! test -x /usr/local/libexec/coop-instance-network.sh \
             || ! systemctl is-enabled --quiet coop-instance-network.service; then\n\
             result=1\n\
           fi\n\
         else\n\
           result=$?\n\
           printf '%s\\n' \"$result\" > /run/coop-builder-recipe-failed || exit 1\n\
         fi\n\
         rm -f /etc/systemd/system/coop-vsock-ssh.socket /etc/systemd/system/coop-vsock-ssh.service || result=1\n\
         cat > /etc/systemd/system/coop-vsock-ssh.socket <<'COOP_SOCKET_UNIT' || result=1\n",
    );
    script.push_str(FIRECRACKER_VSOCK_SOCKET_UNIT);
    script.push_str("\nCOOP_SOCKET_UNIT\ncat > /etc/systemd/system/coop-vsock-ssh.service <<'COOP_SERVICE_UNIT' || result=1\n");
    script.push_str(FIRECRACKER_VSOCK_SERVICE_UNIT);
    script.push_str(
        "\nCOOP_SERVICE_UNIT\n\
         chmod 0644 /etc/systemd/system/coop-vsock-ssh.socket /etc/systemd/system/coop-vsock-ssh.service || result=1\n\
         systemctl daemon-reload || result=1\n\
         systemctl enable --now ssh.service coop-vsock-ssh.socket || result=1\n\
         if [[ $result -eq 0 ]]; then\n\
           touch /run/coop-builder-provision-ready || exit 1\n\
         else\n\
           touch /run/coop-builder-provision-failed || exit 1\n\
           exit \"$result\"\n\
         fi\n",
    );
    script
}

#[cfg(target_os = "linux")]
fn wait_builder_provision(
    target: &crate::backend::SshTarget,
    builder: &Instance,
    timeout: Duration,
) -> Result<()> {
    use crate::remote_command::RemoteCommand;
    use std::time::Instant;

    let started = Instant::now();
    let mut last_progress_interval = 0;
    loop {
        crate::signal::check_shutdown()?;
        let progress_interval = started.elapsed().as_secs() / 30;
        if progress_interval > last_progress_interval {
            eprintln!(
                "  Builder provisioning still running ({}s elapsed)",
                started.elapsed().as_secs()
            );
            last_progress_interval = progress_interval;
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            bail!("Builder provisioning did not complete within {timeout:?}");
        }
        // RemainAfterExit keeps a successful transient unit loaded, so the
        // ready file alone cannot make a still-running recipe publishable.
        let probe = builder_ssh_probe(
            target,
            RemoteCommand::new().literal("test -f /run/coop-builder-provision-ready && test \"$(systemctl show -P ActiveState coop-builder-provision.service)\" = active && test \"$(systemctl show -P SubState coop-builder-provision.service)\" = exited && test \"$(systemctl show -P Result coop-builder-provision.service)\" = success"),
            remaining.min(Duration::from_secs(5)),
        );
        if probe.is_ok_and(|status| status.success()) {
            return Ok(());
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if !remaining.is_zero()
            && builder_ssh_probe(
                target,
                RemoteCommand::new().literal("test -f /run/coop-builder-provision-failed"),
                remaining.min(Duration::from_secs(5)),
            )
            .is_ok_and(|status| status.success())
        {
            if let Some(code) = builder_recipe_exit_code(target) {
                bail!("Builder recipe exited with status {code}");
            }
            bail!("Builder provisioning or listener repair failed in the guest");
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if !remaining.is_zero()
            && builder_ssh_probe(
                target,
                RemoteCommand::new()
                    .literal("systemctl is-failed --quiet coop-builder-provision.service"),
                remaining.min(Duration::from_secs(5)),
            )
            .is_ok_and(|status| status.success())
        {
            bail!("Builder provisioning unit failed in the guest");
        }
        match crate::firecracker_service::probe(builder)? {
            crate::firecracker_service::ServiceProbe::Active(_) => {}
            crate::firecracker_service::ServiceProbe::None => {
                bail!("Builder exited before provisioning completed")
            }
            crate::firecracker_service::ServiceProbe::Uncertain(reason) => bail!("{reason}"),
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[cfg(target_os = "linux")]
fn builder_ssh_probe(
    target: &crate::backend::SshTarget,
    remote: crate::remote_command::RemoteCommand,
    timeout: Duration,
) -> Result<std::process::ExitStatus> {
    let mut command = target.ssh_command()?;
    command
        .arg("--")
        .arg(target.addr())
        .arg(remote.into_string());
    let output = crate::process_output::run_bounded_tail(
        &mut command,
        crate::process_output::CapturePolicy {
            stdout_max: 0,
            stderr_max: 0,
            completion: crate::process_output::CompletionPolicy::Deadline(timeout),
        },
    )?;
    Ok(output.status)
}

#[cfg(target_os = "linux")]
fn builder_recipe_exit_code(target: &crate::backend::SshTarget) -> Option<u8> {
    use crate::remote_command::RemoteCommand;

    let mut command = target.ssh_command().ok()?;
    command.arg("--").arg(target.addr()).arg(
        RemoteCommand::new()
            .literal("cat /run/coop-builder-recipe-failed")
            .into_string(),
    );
    let output = crate::process_output::run_bounded_tail(
        &mut command,
        crate::process_output::CapturePolicy {
            stdout_max: 8,
            stderr_max: 0,
            completion: crate::process_output::CompletionPolicy::Deadline(Duration::from_secs(5)),
        },
    )
    .ok()?;
    output.status.success().then_some(())?;
    String::from_utf8(output.stdout).ok()?.trim().parse().ok()
}

#[cfg(target_os = "linux")]
fn builder_ssh_status(
    target: &crate::backend::SshTarget,
    remote: crate::remote_command::RemoteCommand,
    timeout: Duration,
) -> Result<std::process::ExitStatus> {
    let mut command = target.ssh_command()?;
    command
        .arg("--")
        .arg(target.addr())
        .arg(remote.into_string());
    crate::process_output::run_status_bounded(&mut command, timeout, None)
        .context("Builder SSH command failed")
}

#[cfg(target_os = "linux")]
fn wait_builder_bootstrap(
    target: &crate::backend::SshTarget,
    builder: &Instance,
    timeout: Duration,
) -> Result<()> {
    use crate::remote_command::RemoteCommand;
    use std::time::Instant;

    let started = Instant::now();
    loop {
        crate::signal::check_shutdown()?;
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            dump_builder_bootstrap_diagnostics(target, builder);
            bail!("Builder bootstrap did not complete within {timeout:?}");
        }
        let probe = builder_ssh_status(
            target,
            RemoteCommand::new().literal("test -f /run/coop-builder-ready"),
            remaining.min(Duration::from_secs(5)),
        );
        if let Ok(status) = probe {
            if status.success() {
                return Ok(());
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if !remaining.is_zero()
                && builder_ssh_status(
                    target,
                    RemoteCommand::new()
                        .literal("systemctl is-failed --quiet coop-builder-bootstrap.service"),
                    remaining.min(Duration::from_secs(5)),
                )
                .is_ok_and(|status| status.success())
            {
                dump_builder_bootstrap_diagnostics(target, builder);
                bail!("Builder bootstrap service failed before its ready marker was written");
            }
        }
        match crate::firecracker_service::probe(builder)? {
            crate::firecracker_service::ServiceProbe::Active(_) => {}
            crate::firecracker_service::ServiceProbe::None => {
                dump_builder_bootstrap_diagnostics(target, builder);
                bail!("Builder exited before bootstrap completed")
            }
            crate::firecracker_service::ServiceProbe::Uncertain(reason) => bail!("{reason}"),
        }
        if started.elapsed() >= timeout {
            dump_builder_bootstrap_diagnostics(target, builder);
            bail!("Builder bootstrap did not complete within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Only called before the provisioning recipe runs, so these bounded guest
/// bootstrap logs cannot contain user script output or forwarded credentials.
#[cfg(target_os = "linux")]
fn dump_builder_bootstrap_diagnostics(target: &crate::backend::SshTarget, builder: &Instance) {
    use crate::remote_command::RemoteCommand;

    if let Ok(mut command) = target.ssh_command() {
        command.arg("--").arg(target.addr()).arg(
            RemoteCommand::new()
                .literal("journalctl --no-pager -o cat -n 30 -u coop-builder-bootstrap.service; \
                          systemctl show -p ActiveState,SubState,Result coop-builder-bootstrap.service")
                .into_string(),
        );
        let policy = crate::process_output::CapturePolicy {
            stdout_max: 8192,
            stderr_max: 1024,
            completion: crate::process_output::CompletionPolicy::Deadline(Duration::from_secs(10)),
        };
        if let Ok(output) = crate::process_output::run_bounded_tail(&mut command, policy)
            && !output.stdout.is_empty()
        {
            eprintln!(
                "  Builder bootstrap guest status (bounded): {:?}",
                String::from_utf8_lossy(&output.stdout)
            );
        }
    }
    let unit = match crate::firecracker_service::probe(builder) {
        Ok(crate::firecracker_service::ServiceProbe::Active(service)) => {
            Some(service.unit().to_owned())
        }
        _ => fs::read_link(builder.log_path())
            .ok()
            .and_then(|target| crate::firecracker_jail::checked_log_target(builder, &target).ok())
            .and_then(|path| {
                path.parent()
                    .and_then(Path::parent)
                    .and_then(Path::file_name)
                    .and_then(|name| name.to_str())
                    .and_then(|id| id.rsplit_once('-').map(|(_, generation)| generation))
                    .and_then(|generation| {
                        crate::firecracker_service::unit_for_generation(builder, generation).ok()
                    })
            }),
    };
    if let Some(unit) = unit
        && let Ok(journalctl) = SetupTool::Journalctl.resolve()
        && let Ok(command) = SetupTool::Sudo.command()
        && let Ok(output) = crate::process_output::run_bounded_tail(
            &mut command
                .arg("--")
                .arg(journalctl.launch_path())
                .args([
                    "--no-pager",
                    "--quiet",
                    "--output=cat",
                    "--unit",
                    &unit,
                    "--lines=30",
                ])
                .build(),
            crate::process_output::CapturePolicy {
                stdout_max: 8192,
                stderr_max: 1024,
                completion: crate::process_output::CompletionPolicy::Deadline(Duration::from_secs(
                    10,
                )),
            },
        )
        && output.status.success()
        && !output.stdout.is_empty()
    {
        eprintln!(
            "  Builder bootstrap VMM console (bounded): {:?}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[cfg(target_os = "linux")]
fn prepare_builder_image(builder: &Instance) -> Result<()> {
    let disk = builder.rootfs_path();
    let mount = builder.dir.join("rootfs-mount");
    let guard = MountGuard::simple(&disk.display().to_string(), &mount.display().to_string())?;
    SetupTool::sudo_command(SETUP_TOOL_DEADLINE)?
        .arg(crate::privileged_disk::running_executable_path())
        .arg("__prepare-builder-rootfs")
        .arg(&mount)
        .arg(builder.guest_ip().to_string())
        .run_bounded(SETUP_TOOL_DEADLINE)
        .context("Cannot prepare builder guest boot files")?;
    guard.finish()
}

#[cfg(target_os = "linux")]
fn cleanup_builder_vm(cfg: &CoopConfig, builder: &Instance) -> Result<()> {
    let _cleanup = crate::signal::CleanupGuard::enter();
    match crate::firecracker_service::probe(builder)? {
        crate::firecracker_service::ServiceProbe::Active(service) => {
            crate::firecracker_service::stop(&service)?;
        }
        crate::firecracker_service::ServiceProbe::None => {}
        crate::firecracker_service::ServiceProbe::Uncertain(reason) => bail!("{reason}"),
    }
    // Keep the registration and disk if any teardown step fails, so a later
    // recovery attempt still has the network identity and paths to inspect.
    let mut errors = Vec::new();
    if let Err(error) = crate::vm::cleanup_runtime_paths(builder) {
        errors.push(format!("runtime paths: {error:#}"));
    }
    if let Err(error) = crate::firecracker_jail::cleanup_stopped(builder) {
        errors.push(format!("jail: {error:#}"));
    }
    if let Err(error) = crate::network::teardown_builder_tap(&cfg.network, builder) {
        errors.push(format!("network: {error:#}"));
    }
    if let Err(error) = crate::privileged_disk::ensure_disk_unmounted(&builder.rootfs_path()) {
        errors.push(format!("disk mount: {error:#}"));
    }
    if !errors.is_empty() {
        bail!("Builder teardown incomplete: {}", errors.join("; "));
    }
    crate::firecracker_jail::release_identity(builder)?;
    SetupTool::Rm
        .elevated()?
        .args(["-rf", "--"])
        .arg(&builder.dir)
        .run_bounded(SETUP_TOOL_DEADLINE)?;
    Ok(())
}

/// Mount the template rootfs and run the install script in a chroot.
#[cfg(target_os = "linux")]
fn install_guest_packages(
    cfg: &CoopConfig,
    image_path: &Path,
    script: &str,
    guest_user: &GuestUser,
    agents: &crate::agents::AgentSet,
    builder_timeout: Option<Duration>,
) -> Result<()> {
    eprintln!("  Installing guest packages (Docker and selected coding agents)...");
    eprintln!("  This requires sudo and may take several minutes.");

    let template_str = image_path.display().to_string();
    let mount_dir = cfg.data_dir.join("rootfs-mount");
    let mount_str = mount_dir.display().to_string();

    let guard = MountGuard::chroot(&template_str, &mount_str)?;

    let host_deadline = chroot_host_deadline(builder_timeout);
    let mut command = SetupTool::Chroot
        .elevated_with_deadline(host_deadline)?
        .arg(&mount_str);
    if let Some(timeout) = builder_timeout {
        let timeout_arg = crate::format_duration(timeout);
        command = command.args(["/usr/bin/timeout", timeout_arg.as_str()]);
    }
    command
        .args(["/bin/bash", "-c"])
        .redacted_arg(script)
        .run_bounded(host_deadline)
        .context("Guest package installation failed")?;

    verify_chroot_binaries(&mount_str, guest_user, agents)?;

    guard.finish()
}

fn chroot_host_deadline(builder_timeout: Option<Duration>) -> Duration {
    builder_timeout.map_or(SETUP_TOOL_DEADLINE, |timeout| {
        timeout.saturating_add(Duration::from_secs(60))
    })
}

/// Verify critical binaries exist in the chroot after provisioning.
///
/// The fixed resize2fs path is checked without following guest symlinks.
/// Other agent binaries are tested inside the newly built chroot so their
/// absolute symlink targets resolve against the guest root.
fn verify_chroot_binaries(
    mount_str: &str,
    guest_user: &GuestUser,
    agents: &crate::agents::AgentSet,
) -> Result<()> {
    #[cfg(target_os = "linux")]
    verify_guest_regular_file(Path::new(mount_str), &["usr", "sbin"], "resize2fs", true)
        .context("New Firecracker image lacks guest resize2fs")?;
    crate::guest::verify_required_binaries_for_agents(
        guest_user,
        agents,
        "install script",
        |path| {
            let path = path.to_string();
            let status = chroot_test_executable(mount_str, &path)?;
            if status.success() {
                return Ok(true);
            }
            if status.code() != Some(1)
                || !chroot_test_executable(mount_str, "/usr/bin/test")?.success()
            {
                bail!("Could not verify guest binary {path}: chroot probe failed with {status}");
            }
            Ok(false)
        },
        String::new,
    )
}

fn chroot_test_executable(mount_str: &str, path: &str) -> Result<std::process::ExitStatus> {
    const PROBE_DEADLINE: Duration = Duration::from_secs(30);
    let (mut command, mode) = SetupTool::Chroot
        .elevated_with_deadline(PROBE_DEADLINE)?
        .args([mount_str, "/usr/bin/test", "-x", path])
        .bounded_command()?;
    command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    crate::process_output::run_status_bounded_with_mode(&mut command, PROBE_DEADLINE, None, mode)
        .with_context(|| format!("Failed to run guest binary probe for {path}"))
}

#[cfg(target_os = "linux")]
fn mount_chroot(rootfs: &str, mount_str: &str) -> Result<()> {
    let disk = Path::new(rootfs);
    crate::privileged_disk::mount(disk)?;
    let result = (|| {
        for child in ["proc", "sys", "dev", "devpts", "tmp"] {
            crate::privileged_disk::mount_sub(disk, child)?;
        }
        if let Err(e) = crate::privileged_disk::write_resolv_conf(disk) {
            tracing::debug!("Failed to copy resolv.conf into chroot (non-fatal): {e}");
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = unmount_chroot(disk, mount_str);
    }
    result
}

#[cfg(target_os = "linux")]
fn unmount_chroot(disk: &Path, mount_str: &str) -> Result<()> {
    let mut first_error = None;
    for child in ["tmp", "devpts", "dev", "sys", "proc"] {
        if let Err(e) = crate::privileged_disk::unmount_sub(disk, child) {
            first_error.get_or_insert_with(|| {
                anyhow::anyhow!("Failed to unmount {mount_str}/{child}: {e}")
            });
        }
    }
    if let Err(e) = crate::privileged_disk::unmount(disk) {
        first_error.get_or_insert_with(|| anyhow::anyhow!("Failed to unmount {mount_str}: {e}"));
    }
    if first_error.is_some() {
        // A child can briefly retain cwd or an open descriptor after its
        // parent exits. Retry only the mounts still present, while the guard
        // continues to hold the shared mount lock.
        crate::privileged_disk::recover_template_mount_under_lock(disk)
            .context("Failed to finish chroot mount cleanup")?;
    }
    if let Err(error) = SetupTool::Rmdir
        .elevated()?
        .arg(mount_str)
        .run_bounded(SETUP_TOOL_DEADLINE)
    {
        tracing::warn!("Failed to remove mount directory {mount_str} (non-fatal): {error}");
    }
    Ok(())
}

// ── General helpers ───────────────────────────────────────────

fn kernel_staging_prefix(path: &Path) -> String {
    use sha2::Digest as _;
    use std::os::unix::ffi::OsStrExt as _;

    let digest = sha2::Sha256::digest(path.as_os_str().as_bytes());
    format!(".coop-kernel-download-{}-", hex::encode(&digest[..8]))
}

/// Retry removes names matching tempfile's setup-stage naming pattern.
/// The setup or target lock must be held while this scans and removes them.
fn cleanup_stale_staging(parent: &Path, prefix: &str) -> Result<()> {
    use std::os::unix::ffi::OsStrExt as _;

    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("Failed to inspect setup staging directory"),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(suffix) = name.as_bytes().strip_prefix(prefix.as_bytes()) else {
            continue;
        };
        if suffix.len() != 6 || !suffix.iter().all(u8::is_ascii_alphanumeric) {
            continue;
        }
        let path = entry.path();
        if fs::symlink_metadata(&path)?.file_type().is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

fn curl_output(
    command: &Cmd,
    deadline: Duration,
    stdout_max: usize,
) -> Result<crate::process_output::BoundedOutput> {
    let output = crate::process_output::run_bounded(
        &mut command.build(),
        crate::process_output::CapturePolicy {
            stdout_max,
            stderr_max: 64 * 1024,
            completion: crate::process_output::CompletionPolicy::Deadline(deadline),
        },
    )?;
    if output.status.code() == Some(28) {
        bail!("curl transfer timed out");
    }
    if !output.status.success() {
        bail!(
            "curl exited with {}: {}",
            output.status,
            curl_exit_hint(output.status.code())
        );
    }
    Ok(output)
}

fn curl_exit_hint(code: Option<i32>) -> &'static str {
    match code {
        Some(5) => "could not resolve the configured proxy",
        Some(6) => "could not resolve the download host",
        Some(7) => "could not connect to the download host or proxy",
        Some(22) => "the server returned an HTTP error",
        Some(35) => "the TLS connection failed",
        Some(63) => "the download exceeded its size limit",
        Some(60 | 77) => "the certificate trust configuration failed",
        _ => "check the host network and certificate configuration",
    }
}

pub fn utc_timestamp() -> String {
    let Ok(seconds) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
        return "unknown".into();
    };
    let Ok(seconds) = seconds.as_secs().try_into() else {
        return "unknown".into();
    };
    let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: seconds and tm are valid pointers. gmtime_r writes the tm before
    // returning non-null and does not share a static buffer across threads.
    let converted = unsafe { libc::gmtime_r(&raw const seconds, tm.as_mut_ptr()) };
    if converted.is_null() {
        return "unknown".into();
    }
    let tm = unsafe { tm.assume_init() }; // SAFETY: gmtime_r succeeded.
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Stable release tag safe to use in a URL segment and host filename.
struct FirecrackerRelease(String);

impl FirecrackerRelease {
    fn parse(value: &str) -> Result<Self> {
        let numeric = value
            .strip_prefix('v')
            .context("Firecracker release tag must start with 'v'")?;
        let version = semver::Version::parse(numeric)
            .context("Firecracker release tag is not a semantic version")?;
        if !version.pre.is_empty() || !version.build.is_empty() {
            bail!("Firecracker latest release must be a stable version");
        }
        Ok(Self(format!("v{version}")))
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for FirecrackerRelease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parsed Firecracker release version (e.g. `v1.15`).
///
/// Carries the major and minor components so the CI bucket directory
/// name is derived from a parsed value rather than re-slicing a string
/// each time it's needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FcVersion {
    pub major: u16,
    pub minor: u16,
}

impl FcVersion {
    /// Parse a Firecracker release tag like `v1.15.0`.
    ///
    /// Accepts the GitHub release tag format: a leading `v` followed by
    /// at least `MAJOR.MINOR` numeric components. Any trailing `.PATCH`
    /// (or further) segments are tolerated but discarded — the CI bucket
    /// is keyed by `vMAJOR.MINOR` only.
    pub fn parse(release: &str) -> Result<Self> {
        let rest = release
            .strip_prefix('v')
            .with_context(|| format!("Firecracker version must start with 'v': '{release}'"))?;
        let mut parts = rest.split('.');
        let major_str = parts
            .next()
            .filter(|s| !s.is_empty())
            .with_context(|| format!("Firecracker version is missing MAJOR: '{release}'"))?;
        let minor_str = parts
            .next()
            .filter(|s| !s.is_empty())
            .with_context(|| format!("Firecracker version is missing MINOR: '{release}'"))?;
        let major = major_str.parse::<u16>().with_context(|| {
            format!("Firecracker MAJOR is not a u16 in '{release}' (got '{major_str}')")
        })?;
        let minor = minor_str.parse::<u16>().with_context(|| {
            format!("Firecracker MINOR is not a u16 in '{release}' (got '{minor_str}')")
        })?;
        Ok(Self { major, minor })
    }

    /// CI bucket directory name, e.g. `v1.15`.
    pub fn ci_dirname(self) -> String {
        format!("v{}.{}", self.major, self.minor)
    }
}

/// Host architectures supported by the Firecracker setup path.
///
/// A closed enum lets `match` arms stay exhaustive and prevents string typos
/// from silently producing broken URLs or download paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Architecture {
    X86_64,
    Aarch64,
}

impl Architecture {
    /// Detect the architecture this binary was built for.
    ///
    /// Reads `std::env::consts::ARCH`, which is fixed at compile time and
    /// matches the kernel's `uname -m` output for the targets coop supports.
    pub fn current() -> Result<Self> {
        Self::from_consts_str(std::env::consts::ARCH)
    }

    fn from_consts_str(s: &str) -> Result<Self> {
        match s {
            "x86_64" => Ok(Self::X86_64),
            "aarch64" => Ok(Self::Aarch64),
            other => bail!("Unsupported architecture: {other}"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }
}

impl fmt::Display for Architecture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn step(msg: &str) {
    eprintln!("\n=> {msg}");
}

fn confirm(action: &str, skip: bool) -> Result<bool> {
    confirm_with(action, skip, crate::prompt::confirm)
}

fn confirm_with(
    action: &str,
    skip: bool,
    prompt: impl FnOnce(&str) -> Result<bool>,
) -> Result<bool> {
    if skip {
        return Ok(true);
    }
    prompt(&format!("  {action}?"))
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::panic, reason = "tests")]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;
    #[cfg(target_os = "linux")]
    use crate::config::InstanceName;

    #[cfg(target_os = "linux")]
    #[test]
    fn mount_guard_unmount_preserves_error_and_mounted_state_on_ebusy() {
        let root = tempfile::tempdir().unwrap();
        let mount_path = root.path().join("rootfs-mount");
        let mut guard = MountGuard {
            mount_path: mount_path.display().to_string(),
            disk_path: root.path().join("rootfs.ext4"),
            kind: MountKind::Simple,
            mounted: true,
            _mount_lock: crate::fs_util::lock_sibling(&mount_path).unwrap(),
        };
        let result =
            guard.unmount_with(|_, _| Err(io::Error::from_raw_os_error(libc::EBUSY).into()));
        let still_mounted = guard.mounted;
        // Disarm the synthetic guard before assertions so a regression cannot
        // invoke real privileged cleanup while the test is unwinding.
        guard.unmount_with(|_, _| Ok(())).unwrap();
        let error = result.unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().raw_os_error(),
            Some(libc::EBUSY)
        );
        assert!(still_mounted);
        assert!(!guard.mounted);
    }

    #[test]
    fn setup_confirmation_uses_prompt_unless_explicitly_skipped() {
        let mut prompts = 0;
        let declined = confirm_with("Proceed", false, |message| {
            prompts += 1;
            assert_eq!(message, "  Proceed?");
            Ok(false)
        })
        .unwrap();
        assert!(!declined);
        assert_eq!(prompts, 1);

        let skipped = confirm_with("Proceed", true, |_| -> Result<bool> {
            unreachable!("--yes must not consult stdin")
        })
        .unwrap();
        assert!(skipped);
    }

    fn setup_options(extra_packages: &[&str], post_install: Option<PathBuf>) -> SetupOptions {
        SetupOptions {
            skip_confirm: true,
            rebuild: false,
            agents: None,
            profiles: Vec::new(),
            extra_packages: extra_packages
                .iter()
                .map(|package| (*package).to_string())
                .collect(),
            post_install,
            image: ImageName::new("default").unwrap(),
            guest_user: GuestUser::default(),
            builder_timeout: None,
        }
    }

    #[test]
    fn lima_rejects_extra_packages_setup_input() {
        let opts = setup_options(&["ripgrep"], None);
        let error = validate_explicit_setup_inputs(
            ExplicitSetupInputSupport::UnsupportedByLima,
            &opts.extra_packages,
            opts.post_install.as_ref(),
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("--extra-packages"), "{error}");
        assert!(error.contains("Lima backend"), "{error}");
        assert!(!error.contains("--post-install"), "{error}");
    }

    #[test]
    fn lima_rejects_post_install_setup_input() {
        let opts = setup_options(&[], Some(PathBuf::from("setup.sh")));
        let error = validate_explicit_setup_inputs(
            ExplicitSetupInputSupport::UnsupportedByLima,
            &opts.extra_packages,
            opts.post_install.as_ref(),
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("--post-install"), "{error}");
        assert!(error.contains("Lima backend"), "{error}");
        assert!(!error.contains("--extra-packages"), "{error}");
    }

    #[test]
    fn lima_reports_all_unsupported_setup_inputs() {
        let opts = setup_options(&["ripgrep"], Some(PathBuf::from("setup.sh")));
        let error = validate_explicit_setup_inputs(
            ExplicitSetupInputSupport::UnsupportedByLima,
            &opts.extra_packages,
            opts.post_install.as_ref(),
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
    fn lima_accepts_setup_without_explicit_provisioning_inputs() {
        let opts = setup_options(&[], None);
        validate_explicit_setup_inputs(
            ExplicitSetupInputSupport::UnsupportedByLima,
            &opts.extra_packages,
            opts.post_install.as_ref(),
        )
        .unwrap();
    }

    #[test]
    fn firecracker_accepts_and_consumes_explicit_setup_inputs() {
        let root = crate::test_support::private_tempdir().unwrap();
        let post_install = root.path().join("setup.sh");
        fs::write(&post_install, "touch /firecracker-input-witness\n").unwrap();
        let opts = setup_options(&["ripgrep", "fd-find"], Some(post_install));

        validate_explicit_setup_inputs(
            ExplicitSetupInputSupport::Supported,
            &opts.extra_packages,
            opts.post_install.as_ref(),
        )
        .unwrap();
        let (_, extra_packages) = resolve_template_config(&CoopConfig::default(), &opts).unwrap();
        let post_install = load_post_install(opts.post_install.as_ref()).unwrap();

        assert_eq!(extra_packages, ["ripgrep", "fd-find"]);
        assert_eq!(
            post_install.as_deref(),
            Some("touch /firecracker-input-witness\n")
        );
    }

    #[test]
    fn system_packages_reject_bad_transport_overrides_before_install() {
        const CHILD: &str = "COOP_TEST_SYSTEM_PACKAGES";
        const ROOT: &str = "COOP_TEST_SYSTEM_PACKAGES_ROOT";
        if let Ok(scenario) = std::env::var(CHILD) {
            let root = PathBuf::from(std::env::var(ROOT).unwrap());
            let mut cfg = CoopConfig::default();
            cfg.ssh.host_tools = crate::config::SshHostToolsConfig::with_exact_paths(
                Some(&root.join("ssh")),
                Some(&root.join("scp")),
                Some(&root.join("rsync")),
            )
            .unwrap();
            let result = install_system_packages(&cfg, true);
            match scenario.as_str() {
                "missing" => {
                    let error = format!("{:#}", result.unwrap_err());
                    assert!(
                        error.contains("Failed to validate required host transport client 'ssh'")
                    );
                    assert!(error.contains("built-in fallback was not attempted"));
                    assert!(!error.contains("apt-get"));
                }
                "rejected" => {
                    let error = format!("{:#}", result.unwrap_err());
                    assert!(
                        error.contains("Failed to validate required host transport client 'ssh'")
                    );
                    assert!(error.contains("writable"), "{error}");
                    assert!(!error.contains("apt-get"));
                }
                other => panic!("unexpected scenario {other}"),
            }
            return;
        }

        // A failed exact transport override must stop before apt-get, even
        // when PATH contains lookalike tools.
        for scenario in ["missing", "rejected"] {
            let bin = crate::host_tool::trusted_test_tempdir();
            for tool in ["scp", "rsync"] {
                std::os::unix::fs::symlink("/bin/sh", bin.path().join(tool)).unwrap();
            }
            if scenario == "rejected" {
                fs::write(bin.path().join("ssh"), "#!/bin/sh\nexit 0\n").unwrap();
                fs::set_permissions(bin.path().join("ssh"), fs::Permissions::from_mode(0o777))
                    .unwrap();
            }
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "setup::tests::system_packages_reject_bad_transport_overrides_before_install",
                    "--nocapture",
                ])
                .env("PATH", bin.path())
                .env(CHILD, scenario)
                .env(ROOT, bin.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{scenario}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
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
    fn compose_recipe_no_profiles_succeeds() {
        let script = compose_recipe(&[], &[], &GuestUser::default());
        assert!(script.contains("apt-get"));
        assert!(
            script.contains("Installing Codex CLI"),
            "base recipe should install Codex CLI",
        );
        assert!(
            script.contains("Installing codex-account shortcut"),
            "base recipe should install Codex account-auth wrapper",
        );
        assert!(
            script.contains("exec codex-account --dangerously-bypass-approvals-and-sandbox"),
            "codex-yolo should route through the account wrapper so keyring \
             mode works from an in-guest shell",
        );
        assert!(
            script.contains("Installing Grok Build CLI"),
            "base recipe should install Grok Build CLI",
        );
        assert!(
            script.contains("https://x.ai/cli/install.sh"),
            "base recipe should use the official Grok installer",
        );
        no_consecutive_concat(&script);
    }

    #[test]
    fn codex_only_recipe_excludes_other_installers() {
        let agents = crate::agents::AgentSet::new(vec![crate::agents::AgentId::Codex]).unwrap();
        let script = compose_recipe_for_agents(&[], &[], &GuestUser::default(), &agents);
        assert!(script.contains(SCRIPT_CODEX));
        assert!(script.contains(SCRIPT_CODEX_ACCOUNT));
        assert!(!script.contains(SCRIPT_CLAUDE_CODE));
        assert!(!script.contains(SCRIPT_GROK));
        assert!(script.contains("COOP_HAS_CLAUDE=0"));
        assert!(script.contains("COOP_HAS_CODEX=1"));
        assert!(script.contains("COOP_HAS_GROK=0"));
    }

    #[test]
    fn setup_preserves_existing_agent_set_and_rejects_implicit_changes() {
        use crate::agents::{AgentId, AgentSet};

        let root = crate::test_support::private_tempdir().unwrap();
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.path()),
            ..CoopConfig::default()
        };
        let image = ImageName::new("codex-only").unwrap();
        crate::fs_util::private_dir(&cfg.image_dir(&image)).unwrap();
        std::fs::write(cfg.template_path_for(&image), b"disk").unwrap();
        let mut metadata: TemplateConfig = serde_json::from_value(serde_json::json!({
            "version": TEMPLATE_VERSION,
            "created": "2026-01-01T00:00:00Z",
            "install_script_hash": Sha256Hash::of("fixture"),
            "profiles": [],
            "extra_packages": [],
            "post_install_hash": null,
        }))
        .unwrap();
        metadata.agents = AgentSet::new(vec![AgentId::Codex]).unwrap();
        metadata.save_for(&cfg, &image).unwrap();
        assert_eq!(
            resolve_image_agents(&cfg, &image, true, None, false).unwrap(),
            metadata.agents
        );

        let claude = AgentSet::new(vec![AgentId::Claude]).unwrap();
        let error = resolve_image_agents(&cfg, &image, true, Some(&claude), false).unwrap_err();
        assert!(error.to_string().contains("--rebuild"));
        assert_eq!(
            resolve_image_agents(&cfg, &image, true, Some(&claude), true).unwrap(),
            claude
        );
        assert_eq!(
            resolve_image_agents(&cfg, &image, false, None, false).unwrap(),
            AgentSet::default(),
            "metadata without a disk is not an existing image"
        );
        std::fs::remove_file(cfg.template_config_path_for(&image)).unwrap();
        assert!(resolve_image_agents(&cfg, &image, true, None, false).is_err());
    }

    #[test]
    fn compose_recipe_exports_guest_user() {
        let user = GuestUser::new("vscode").unwrap();
        let script = compose_recipe(&[], &[], &user);
        assert!(
            script.contains("export GUEST_USER='vscode'"),
            "recipe must export GUEST_USER for the chroot scripts:\n{script}"
        );
    }

    #[test]
    fn compose_recipe_chowns_guest_home_recursively() {
        // Image skel files arrive as root; the guest must own their home.
        let script = compose_recipe(&[], &[], &GuestUser::default());
        assert!(
            script.lines().any(|line| {
                line.trim() == r#"chown -R "${GUEST_USER}:${GUEST_USER}" "${GUEST_HOME}""#
            }),
            "guest home must be chowned recursively so squashfs skel files \
             are writable by the guest user:\n{script}"
        );
    }

    #[test]
    fn template_config_loads_legacy_json_and_drops_removed_fields() {
        // Legacy images may omit fields added later and retain fields that no
        // longer have meaning. They must remain readable without carrying the
        // removed data into newly serialized state.
        let json = r#"{
            "version": 1,
            "created": "2026-01-01T00:00:00Z",
            "install_script_hash": "0000000000000000000000000000000000000000000000000000000000000000",
            "profiles": ["node"],
            "extra_packages": [],
            "post_install_hash": null,
            "oci_features": [{
                "id": "ghcr.io/devcontainers/features/node",
                "reference": "1",
                "digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
                "install_script_hash": "2222222222222222222222222222222222222222222222222222222222222222"
            }]
        }"#;
        let tc: TemplateConfig = serde_json::from_str(json).unwrap();
        assert_eq!(tc.guest_user, GuestUser::default());
        assert_eq!(tc.profiles, ["node"]);
        // Codex bake lists were added later; legacy JSON omits them and
        // must default to empty rather than failing to deserialize.
        assert!(tc.codex_marketplaces.is_empty());
        assert!(tc.codex_plugins.is_empty());
        assert!(tc.grok_marketplaces.is_empty());
        assert!(tc.grok_plugins.is_empty());
        assert!(tc.capabilities.is_empty());
        assert_eq!(tc.origin, ImageOrigin::Unknown);
        assert!(
            template_config_needs_rebuild(&tc, tc.install_script_hash, tc.post_install_hash),
            "matching legacy hashes must not bypass the missing capability"
        );

        let mut upgraded = tc.clone();
        upgraded
            .capabilities
            .insert(ImageCapability::FirecrackerVsockSsh);
        assert!(!template_config_needs_rebuild(
            &upgraded,
            upgraded.install_script_hash,
            upgraded.post_install_hash
        ));

        let serialized = serde_json::to_value(&tc).unwrap();
        assert_eq!(serialized["version"], 1);
        assert!(serialized.get("oci_features").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn old_image_cannot_expand_before_guest_tool_is_verified() {
        let root = crate::test_support::private_tempdir().unwrap();
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.path()),
            ..CoopConfig::default()
        };
        let image = ImageName::new("old-image").unwrap();
        crate::fs_util::private_dir(&cfg.image_dir(&image)).unwrap();
        let template = cfg.template_path_for(&image);
        let file = std::fs::File::create(&template).unwrap();
        file.set_len(crate::config::GIB_BYTES).unwrap();
        let metadata = TemplateConfig {
            version: TEMPLATE_VERSION,
            agents: crate::agents::AgentSet::default(),
            created: "2026-01-01T00:00:00Z".into(),
            install_script_hash: Sha256Hash::of("old image"),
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
            capabilities: BTreeSet::new(),
        };
        metadata.save_for(&cfg, &image).unwrap();
        let inst = Instance {
            name: InstanceName::new("old-instance").unwrap(),
            index: crate::config::InstanceIndex::new(0).unwrap(),
            dir: cfg.data_dir.join("instances/old-instance"),
            image,
            firecracker_control: crate::config::FirecrackerControlMode::LegacyTcp,
        };
        crate::fs_util::private_dir(&inst.dir).unwrap();
        let error =
            create_instance(&cfg, &inst, Some(crate::config::GiB::new(2).unwrap())).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("not been verified to contain guest resize2fs")
        );
        assert!(!inst.rootfs_path().exists());
        assert_eq!(
            std::fs::metadata(&template).unwrap().len(),
            crate::config::GIB_BYTES
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn firecracker_builder_identity_is_stable_hidden_and_reserves_its_index() {
        let root = crate::test_support::private_tempdir().unwrap();
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.path()),
            ..CoopConfig::default()
        };
        let name = ensure_firecracker_builder_name(&cfg).unwrap();
        assert_eq!(ensure_firecracker_builder_name(&cfg).unwrap(), name);
        let image = ImageName::new("default").unwrap();
        assert!(
            cfg.allocate_for_provisioning(crate::config::AllocationName::Explicit(&name), &image)
                .is_err(),
            "ordinary allocation must not claim the saved builder name"
        );
        let (builder, lock) = cfg
            .allocate_for_provisioning(crate::config::AllocationName::Builder(&name), &image)
            .unwrap();
        assert!(cfg.list_instances().unwrap().is_empty());
        assert!(cfg.resolve_instance(Some(&name)).is_err());
        let ordinary = InstanceName::new("ordinary").unwrap();
        let (instance, _lock) = cfg
            .allocate_for_provisioning(crate::config::AllocationName::Explicit(&ordinary), &image)
            .unwrap();
        assert_ne!(builder.index, instance.index);
        assert_eq!(cfg.list_instances().unwrap().len(), 1);
        drop(lock);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn plain_setup_refuses_interrupted_publication_even_when_metadata_hashes_match() {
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
        let hash = Sha256Hash::of("matching recipe");
        let metadata = TemplateConfig {
            version: TEMPLATE_VERSION,
            agents: crate::agents::AgentSet::default(),
            created: "2026-01-01T00:00:00Z".to_string(),
            install_script_hash: hash,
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
            capabilities: BTreeSet::from([ImageCapability::FirecrackerVsockSsh]),
            origin: ImageOrigin::Built,
        };
        metadata.save_for(&cfg, &image).unwrap();
        assert!(!template_config_needs_rebuild(&metadata, hash, None));

        let disk = cfg.template_path_for(&image);
        let staging = disk.with_extension("ext4.new");
        std::fs::write(&disk, b"old disk").unwrap();
        std::fs::write(&staging, b"new disk").unwrap();
        let error = publish_template(&cfg, &image, &metadata, || {
            std::fs::rename(&staging, &disk)?;
            bail!("injected interruption after swap")
        })
        .unwrap_err();
        assert!(error.to_string().contains("injected interruption"));
        assert_eq!(std::fs::read(&disk).unwrap(), b"new disk");

        let mut opts = setup_options(&[], None);
        opts.image = image.clone();
        let error = build_or_check_template(&cfg, &opts)
            .unwrap_err()
            .to_string();
        assert!(error.contains("incomplete publication"), "{error}");
        assert!(error.contains("--rebuild"), "{error}");
        assert_eq!(std::fs::read(&disk).unwrap(), b"new disk");
        assert!(image_publication_marker(&cfg, &image).exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn plain_setup_preserves_legacy_checkpoint_with_matching_or_stale_recipe() {
        let root = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.path()),
            ..CoopConfig::default()
        };
        let mut opts = setup_options(&[], None);
        opts.image = ImageName::new("checkpoint").unwrap();
        crate::fs_util::private_dir(&cfg.image_dir(&opts.image)).unwrap();
        let disk = cfg.template_path_for(&opts.image);
        std::fs::write(&disk, b"committed checkpoint").unwrap();
        let mut metadata: TemplateConfig = serde_json::from_str(
            r#"{"version":2,"created":"2026-01-01T00:00:00Z","install_script_hash":"0000000000000000000000000000000000000000000000000000000000000000","profiles":[],"extra_packages":[],"post_install_hash":null}"#,
        )
        .unwrap();
        let (profiles, packages) = resolve_template_config(&cfg, &opts).unwrap();
        metadata.install_script_hash =
            Sha256Hash::of(compose_recipe(&profiles, &packages, &opts.guest_user));
        metadata.save_for(&cfg, &opts.image).unwrap();

        let error = build_or_check_template(&cfg, &opts)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("lacks the Firecracker vsock SSH listener"),
            "{error}"
        );
        assert!(error.contains("--rebuild"), "{error}");
        assert!(error.contains("discards its contents"), "{error}");
        assert_eq!(std::fs::read(&disk).unwrap(), b"committed checkpoint");
        assert!(!image_publication_marker(&cfg, &opts.image).exists());

        metadata.install_script_hash = Sha256Hash::of("stale recipe");
        assert_ne!(
            metadata.install_script_hash,
            Sha256Hash::of(compose_recipe(&profiles, &packages, &opts.guest_user))
        );
        metadata.save_for(&cfg, &opts.image).unwrap();
        let error = build_or_check_template(&cfg, &opts)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("lacks the Firecracker vsock SSH listener"),
            "{error}"
        );
        assert_eq!(std::fs::read(&disk).unwrap(), b"committed checkpoint");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn plain_setup_preserves_builder_checkpoint_when_capability_was_cleared_on_commit() {
        let root = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let cfg = CoopConfig {
            data_dir: crate::config::ConfigPath::new(root.path()),
            ..CoopConfig::default()
        };
        let mut opts = setup_options(&[], None);
        opts.image = ImageName::new("builder-checkpoint").unwrap();
        crate::fs_util::private_dir(&cfg.image_dir(&opts.image)).unwrap();
        let disk = cfg.template_path_for(&opts.image);
        std::fs::write(&disk, b"committed builder disk").unwrap();
        let (profiles, packages) = resolve_template_config(&cfg, &opts).unwrap();
        let recipe = compose_recipe(&profiles, &packages, &opts.guest_user);
        let mut metadata: TemplateConfig = serde_json::from_str(
            r#"{"version":2,"created":"2026-01-01T00:00:00Z","install_script_hash":"0000000000000000000000000000000000000000000000000000000000000000","profiles":[],"extra_packages":[],"post_install_hash":null}"#,
        )
        .unwrap();
        metadata.install_script_hash = Sha256Hash::of(format!("{recipe}{SCRIPT_BUILDER_NETWORK}"));
        assert_ne!(metadata.install_script_hash, Sha256Hash::of(&recipe));
        metadata.origin = ImageOrigin::Committed;
        metadata.capabilities = BTreeSet::from([ImageCapability::FirecrackerVsockSsh]);
        assert!(
            !existing_image_needs_rebuild(
                &metadata,
                &opts.image,
                true,
                metadata.install_script_hash,
                None,
            )
            .unwrap(),
            "an unchanged committed builder image must remain usable"
        );
        let mut built_image = metadata.clone();
        built_image.origin = ImageOrigin::Built;
        let error = existing_image_needs_rebuild(
            &built_image,
            &opts.image,
            true,
            Sha256Hash::of(&recipe),
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("different Linux provisioning mode"),
            "{error}"
        );
        metadata.save_for(&cfg, &opts.image).unwrap();

        let error = build_or_check_template(&cfg, &opts)
            .unwrap_err()
            .to_string();
        assert!(error.contains("committed checkpoint"), "{error}");
        assert!(error.contains("--rebuild"), "{error}");
        assert_eq!(std::fs::read(&disk).unwrap(), b"committed builder disk");

        // A checkpoint saved before origin tracking has the same capability
        // shape after commit. Missing provenance must fail closed on staleness.
        let mut legacy = serde_json::to_value(&metadata).unwrap();
        legacy.as_object_mut().unwrap().remove("origin");
        std::fs::write(
            cfg.template_config_path_for(&opts.image),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        let error = build_or_check_template(&cfg, &opts)
            .unwrap_err()
            .to_string();
        assert!(error.contains("predates image-origin tracking"), "{error}");
        assert_eq!(std::fs::read(&disk).unwrap(), b"committed builder disk");
    }

    #[test]
    fn canonical_vsock_units_match_the_template_install_script() {
        let script = include_str!("../scripts/guest/guest-config.sh");
        assert!(script.contains(FIRECRACKER_VSOCK_SOCKET_UNIT.trim()));
        assert!(script.contains(FIRECRACKER_VSOCK_SERVICE_UNIT.trim()));
    }

    #[test]
    fn compose_recipe_post_install_without_trailing_newline() {
        let profiles = vec![profile("test", &["curl"], None, Some("echo done"))];
        let script = compose_recipe(&profiles, &[], &GuestUser::default());

        // The post_install "echo done" must be on its own line
        assert!(
            script.contains("echo done\n"),
            "post_install should end with newline",
        );
        no_consecutive_concat(&script);
    }

    #[test]
    fn compose_recipe_pre_install_without_trailing_newline() {
        let profiles = vec![profile(
            "test",
            &[],
            Some("curl -fsSL https://example.com | bash"),
            None,
        )];
        let script = compose_recipe(&profiles, &[], &GuestUser::default());

        assert!(
            script.contains("| bash\n"),
            "pre_install should end with newline",
        );
        no_consecutive_concat(&script);
    }

    #[test]
    fn compose_recipe_scripts_with_trailing_newline_no_double() {
        let profiles = vec![profile("test", &[], Some("pre-cmd\n"), Some("post-cmd\n"))];
        let script = compose_recipe(&profiles, &[], &GuestUser::default());

        // Should not produce triple+ newlines from double-adding
        assert!(
            !script.contains("\n\n\n\n"),
            "should not have excessive blank lines",
        );
        no_consecutive_concat(&script);
    }

    #[test]
    fn compose_recipe_multiple_profiles_separated() {
        let profiles = vec![
            profile("a", &[], None, Some("echo a-done")),
            profile("b", &[], None, Some("echo b-done")),
        ];
        let script = compose_recipe(&profiles, &[], &GuestUser::default());

        // Each post_install must be on its own line
        assert!(script.contains("echo a-done\n"));
        assert!(script.contains("echo b-done\n"));
        // They must not be on the same line
        for line in script.lines() {
            assert!(
                !(line.contains("a-done") && line.contains("b-done")),
                "two post_install scripts concatenated on one line",
            );
        }
    }

    #[test]
    fn compose_full_script_separates_post_install() {
        let recipe = "recipe-end";
        let script = compose_full_script(recipe, "{}", Some("user-post"));

        assert!(script.contains("(\nuser-post\n)\n"));
        no_consecutive_concat(&script);
    }

    #[test]
    fn post_install_exit_does_not_skip_finalization() {
        let script = compose_full_script("printf recipe\n", "{}", Some("exit 0"));
        let post_start = script
            .find("echo '  [guest] Running post-install script...'")
            .unwrap();
        let marker = script
            .find("echo '  [guest] Writing version marker")
            .unwrap();
        let shell = format!(
            "set -e\n{}printf finalization-ran",
            &script[post_start..marker]
        );
        let status = std::process::Command::new("bash")
            .args(["-c", &shell])
            .output()
            .unwrap();
        assert!(status.status.success());
        assert!(status.stdout.ends_with(b"finalization-ran"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn builder_provision_runner_is_valid_shell() {
        let status = std::process::Command::new("bash")
            .args(["-n", "-c", &builder_provision_runner(false)])
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn compose_full_script_no_post_install() {
        let recipe = "recipe-content\n";
        let script = compose_full_script(recipe, "{}", None);

        assert!(script.contains("recipe-content\n"));
        assert!(script.contains("MARKEREOF"));
        assert!(!script.contains("post-install"));
    }

    #[test]
    fn architecture_from_consts_str_known() {
        assert!(matches!(
            Architecture::from_consts_str("x86_64"),
            Ok(Architecture::X86_64)
        ));
        assert!(matches!(
            Architecture::from_consts_str("aarch64"),
            Ok(Architecture::Aarch64)
        ));
    }

    #[test]
    fn architecture_from_consts_str_rejects_unknown() {
        assert!(Architecture::from_consts_str("riscv64").is_err());
        assert!(Architecture::from_consts_str("").is_err());
        assert!(Architecture::from_consts_str("arm64").is_err());
    }

    #[test]
    fn architecture_display_matches_as_str() {
        assert_eq!(Architecture::X86_64.to_string(), "x86_64");
        assert_eq!(Architecture::Aarch64.to_string(), "aarch64");
    }

    #[test]
    fn architecture_current_returns_supported_variant() {
        // cargo runs tests on the host arch, which must be one of the
        // two supported variants.
        assert!(matches!(
            Architecture::current(),
            Ok(Architecture::X86_64 | Architecture::Aarch64)
        ));
    }

    #[test]
    fn fc_version_parses_release_tag() {
        let v = FcVersion::parse("v1.15.0").unwrap();
        assert_eq!(
            v,
            FcVersion {
                major: 1,
                minor: 15
            }
        );
    }

    #[test]
    fn fc_version_parses_double_digit_minor() {
        let v = FcVersion::parse("v2.103.7").unwrap();
        assert_eq!(
            v,
            FcVersion {
                major: 2,
                minor: 103,
            }
        );
    }

    #[test]
    fn fc_version_ci_dirname_keeps_v_prefix() {
        assert_eq!(
            FcVersion {
                major: 1,
                minor: 15
            }
            .ci_dirname(),
            "v1.15"
        );
    }

    #[test]
    fn fc_version_rejects_missing_v_prefix() {
        let err = FcVersion::parse("1.15.0").unwrap_err().to_string();
        assert!(err.contains("must start with 'v'"), "{err}");
    }

    #[test]
    fn fc_version_rejects_missing_minor() {
        let err = FcVersion::parse("v1").unwrap_err().to_string();
        assert!(err.contains("missing MINOR"), "{err}");
    }

    #[test]
    fn fc_version_rejects_non_numeric_major() {
        let err = FcVersion::parse("vfoo.bar").unwrap_err().to_string();
        assert!(err.contains("MAJOR is not a u16"), "{err}");
    }

    #[test]
    fn fc_version_rejects_empty_segments() {
        let err = FcVersion::parse("v.15").unwrap_err().to_string();
        assert!(err.contains("missing MAJOR"), "{err}");
    }

    fn keys_with(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn release_tag_cannot_become_a_host_path_or_url_escape() {
        assert_eq!(
            FirecrackerRelease::parse("v1.16.0").unwrap().as_str(),
            "v1.16.0"
        );
        for value in [
            "v1.16",
            "v1.16.0/../../other",
            "v1.16.0?query",
            "v1.16.0-rc.1",
        ] {
            assert!(FirecrackerRelease::parse(value).is_err(), "{value}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn preflight_role_sets_cover_bootstrap_install_and_image_consumers() {
        assert_eq!(
            BOOTSTRAP_TOOLS,
            [SetupTool::Sudo, SetupTool::Curl, SetupTool::Timeout]
        );
        assert_eq!(
            PACKAGE_PREREQUISITES,
            [
                SetupTool::Setfacl,
                SetupTool::Unsquashfs,
                SetupTool::MkfsExt4
            ]
        );
        assert_eq!(
            IMAGE_TOOLS,
            [
                SetupTool::Sudo,
                SetupTool::Timeout,
                SetupTool::Curl,
                SetupTool::Tar,
                SetupTool::Gzip,
                SetupTool::Chmod,
                SetupTool::Rm,
                SetupTool::Unsquashfs,
                SetupTool::SshKeygen,
                SetupTool::Mkdir,
                SetupTool::Install,
                SetupTool::Mv,
                SetupTool::Tee,
                SetupTool::Chroot,
                SetupTool::Rmdir,
                SetupTool::MkfsExt4,
                SetupTool::E2fsck,
                SetupTool::Resize2fs,
            ]
        );
        assert!(!BOOTSTRAP_TOOLS.contains(&SetupTool::Unsquashfs));
        assert!(IMAGE_TOOLS.contains(&SetupTool::Unsquashfs));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn setup_rejects_custom_vmm_before_host_tool_preflight() {
        let cfg = CoopConfig {
            firecracker_bin: crate::config::ConfigPath::new("/tmp/custom-vmm"),
            ..CoopConfig::default()
        };
        let error = preflight_bootstrap(&cfg).unwrap_err().to_string();
        assert!(error.contains("Custom firecracker_bin"));
        assert!(error.contains("Remove that override"));
    }

    #[test]
    fn explicit_builder_timeout_extends_the_host_deadline() {
        assert_eq!(chroot_host_deadline(None), SETUP_TOOL_DEADLINE);
        assert_eq!(
            chroot_host_deadline(Some(Duration::from_secs(8 * 60 * 60))),
            Duration::from_secs(8 * 60 * 60 + 60)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn setup_phases_preflight_before_each_effect() {
        use std::cell::RefCell;

        let events = RefCell::new(Vec::new());
        execute_setup_phases(
            || {
                events.borrow_mut().push("bootstrap preflight");
                Ok(())
            },
            || {
                events.borrow_mut().push("bootstrap effect");
                Ok(())
            },
            |()| {
                events.borrow_mut().push("image preflight");
                Ok(())
            },
            |()| {
                events.borrow_mut().push("image effect");
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            events.into_inner(),
            [
                "bootstrap preflight",
                "bootstrap effect",
                "image preflight",
                "image effect"
            ]
        );

        let events = RefCell::new(Vec::new());
        let failed = execute_setup_phases(
            || {
                events.borrow_mut().push("bootstrap preflight");
                Ok(())
            },
            || {
                events.borrow_mut().push("bootstrap effect");
                Ok(())
            },
            |()| {
                events.borrow_mut().push("missing image tool");
                bail!("absent")
            },
            |()| {
                events.borrow_mut().push("image effect");
                Ok(())
            },
        );
        assert!(failed.unwrap_err().to_string().contains("absent"));
        assert_eq!(
            events.into_inner(),
            [
                "bootstrap preflight",
                "bootstrap effect",
                "missing image tool"
            ]
        );

        let events = RefCell::new(Vec::new());
        let failed = execute_setup_phases(
            || {
                events.borrow_mut().push("missing bootstrap tool");
                bail!("absent")
            },
            || {
                events.borrow_mut().push("bootstrap effect");
                Ok(())
            },
            |()| {
                events.borrow_mut().push("image preflight");
                Ok(())
            },
            |()| {
                events.borrow_mut().push("image effect");
                Ok(())
            },
        );
        assert!(failed.is_err());
        assert_eq!(events.into_inner(), ["missing bootstrap tool"]);
    }

    #[test]
    fn extracted_release_rejects_symlink_components() {
        use std::os::unix::fs::symlink;

        let fixture = crate::host_tool::trusted_test_tempdir();
        let binary = fixture.path().join("firecracker");
        fs::write(&binary, "fixture").unwrap();
        let link = fixture.path().join("firecracker-link");
        symlink(&binary, &link).unwrap();
        assert!(ensure_extracted_regular_file(&binary).is_ok());
        assert!(ensure_extracted_regular_file(&link).is_err());
        assert!(open_extracted_regular_file(&binary).is_ok());
        assert!(open_extracted_regular_file(&link).is_err());
    }

    #[test]
    fn archive_verification_rejects_oversized_input_before_digest_match() {
        let fixture = crate::test_support::private_tempdir().unwrap();
        let tarball = fixture.path().join("release.tgz");
        fs::write(&tarball, b"123456789").unwrap();
        let expected = Sha256Hash::of(b"123456789");
        assert!(verify_firecracker_archive(&tarball, expected, 9).is_ok());
        assert!(
            verify_firecracker_archive(&tarball, expected, 8)
                .unwrap_err()
                .to_string()
                .contains("exceeds the download size limit")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn failed_archive_extraction_does_not_publish_and_retry_succeeds() {
        use std::os::unix::fs::PermissionsExt as _;

        let fixture = crate::host_tool::trusted_test_tempdir();
        let data_dir = fixture.path().join("data");
        fs::create_dir(&data_dir).unwrap();
        let tarball = fixture.path().join("release.tgz");
        let latest = FirecrackerRelease::parse("v1.2.3").unwrap();
        let arch = Architecture::current().unwrap();
        fs::write(&tarball, "truncated archive").unwrap();
        let truncated_hash = Sha256Hash::of(fs::read(&tarball).unwrap());
        assert!(
            extract_firecracker_archive(&tarball, &data_dir, &latest, arch, truncated_hash)
                .is_err()
        );
        assert!(!data_dir.join("firecracker").exists());

        let release = format!("release-{latest}-{arch}");
        let source = fixture.path().join(&release);
        fs::create_dir(&source).unwrap();
        let binary_name = format!("firecracker-{latest}-{arch}");
        fs::write(source.join(&binary_name), "binary witness").unwrap();
        let archive = |tarball: &Path| {
            let output = Command::new("/usr/bin/tar")
                .arg("-czf")
                .arg(tarball)
                .arg("-C")
                .arg(fixture.path())
                .arg(&release)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        archive(&tarball);
        let vmm_only_hash = Sha256Hash::of(fs::read(&tarball).unwrap());
        assert!(
            extract_firecracker_archive(&tarball, &data_dir, &latest, arch, vmm_only_hash).is_err()
        );
        assert!(!data_dir.join("firecracker").exists());

        fs::write(
            source.join(format!("jailer-{latest}-{arch}")),
            "jailer witness",
        )
        .unwrap();
        archive(&tarball);
        let archive_hash = Sha256Hash::of(fs::read(&tarball).unwrap());
        assert!(
            extract_firecracker_archive(&tarball, &data_dir, &latest, arch, vmm_only_hash).is_err()
        );
        assert!(!data_dir.join("firecracker").exists());
        let extracted =
            extract_firecracker_archive(&tarball, &data_dir, &latest, arch, archive_hash).unwrap();
        let staged_vmm = extracted.path().join(&binary_name);
        assert_eq!(fs::read(&staged_vmm).unwrap(), b"binary witness");
        assert_eq!(
            fs::read(extracted.path().join(format!("jailer-{latest}-{arch}"))).unwrap(),
            b"jailer witness"
        );
        assert_ne!(
            fs::metadata(&staged_vmm).unwrap().permissions().mode() & 0o111,
            0
        );
        assert!(!data_dir.join("firecracker").exists());
    }

    #[test]
    fn retry_removes_only_complete_setup_staging_names() {
        use std::os::unix::fs::symlink;

        let fixture = crate::host_tool::trusted_test_tempdir();
        let prefix = ".coop-firecracker-download-";
        let stale = fixture.path().join(format!("{prefix}Ab12Cd"));
        let unknown = fixture.path().join(format!("{prefix}Ab12Cd.keep"));
        let unrelated = fixture.path().join("rootfs.squashfs");
        fs::write(&stale, "old partial download").unwrap();
        fs::write(&unknown, "keep").unwrap();
        fs::write(&unrelated, "keep").unwrap();
        let stale_dir = fixture.path().join(format!("{prefix}Xy98Zz"));
        fs::create_dir(&stale_dir).unwrap();
        fs::write(stale_dir.join("part"), "old").unwrap();
        let stale_link = fixture.path().join(format!("{prefix}Lm34No"));
        symlink(&unrelated, &stale_link).unwrap();
        cleanup_stale_staging(fixture.path(), prefix).unwrap();
        assert!(!stale.exists());
        assert!(!stale_dir.exists());
        assert!(!stale_link.exists());
        assert_eq!(fs::read_to_string(&unknown).unwrap(), "keep");
        assert_eq!(fs::read_to_string(&unrelated).unwrap(), "keep");

        let first = kernel_staging_prefix(Path::new("/var/lib/coop/vmlinux"));
        let second = kernel_staging_prefix(Path::new("/var/lib/coop/other"));
        assert_ne!(first, second);
    }

    #[test]
    fn rootfs_cache_reuses_only_verified_artifact_for_same_url() {
        let fixture = tempfile::tempdir().unwrap();
        let downloads = std::cell::Cell::new(0);
        let fetch = |path: &Path| -> Result<()> {
            downloads.set(downloads.get() + 1);
            fs::write(path, b"squashfs fixture")?;
            Ok(())
        };

        let first = cached_rootfs(fixture.path(), "https://example.test/a", fetch).unwrap();
        let reused = cached_rootfs(fixture.path(), "https://example.test/a", fetch).unwrap();
        assert_eq!(first, reused);
        assert_eq!(downloads.get(), 1);

        // Keep the byte length unchanged so the checksum, not just metadata,
        // must detect the corruption.
        fs::write(&first, b"tampered fixture").unwrap();
        cached_rootfs(fixture.path(), "https://example.test/a", fetch).unwrap();
        assert_eq!(downloads.get(), 2);
        assert_eq!(fs::read(&first).unwrap(), b"squashfs fixture");

        let (_, manifest_path) = rootfs_cache_paths(fixture.path());
        fs::remove_file(&manifest_path).unwrap();
        cached_rootfs(fixture.path(), "https://example.test/a", fetch).unwrap();
        assert_eq!(downloads.get(), 3);

        let other = cached_rootfs(fixture.path(), "https://example.test/b", fetch).unwrap();
        assert_eq!(first, other);
        assert_eq!(downloads.get(), 4);
        let manifest: RootfsCacheManifest =
            serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        assert_eq!(manifest.source_url, "https://example.test/b");

        let failed =
            unpack_cached_rootfs(fixture.path(), "https://example.test/c", fetch, |_path| {
                anyhow::bail!("invalid squashfs")
            });
        assert!(failed.unwrap_err().to_string().contains("invalid squashfs"));
        assert!(!first.exists());
        assert!(!manifest_path.exists());
        assert_eq!(downloads.get(), 5);
        cached_rootfs(fixture.path(), "https://example.test/c", fetch).unwrap();
        assert_eq!(downloads.get(), 6);

        for _ in 0..2 {
            unpack_cached_rootfs(fixture.path(), "https://example.test/c", fetch, |path| {
                assert_eq!(fs::read(path).unwrap(), b"squashfs fixture");
                Ok(())
            })
            .unwrap();
        }
        assert!(first.exists());
        assert_eq!(downloads.get(), 6);
    }

    #[test]
    fn curl_runner_distinguishes_launch_exit_and_deadline_failures() {
        let launch = curl_output(
            &Cmd::new("/missing/coop-test-curl"),
            Duration::from_secs(1),
            32,
        )
        .unwrap_err();
        assert!(matches!(
            launch.downcast_ref::<crate::process_output::CaptureError>(),
            Some(crate::process_output::CaptureError::Spawn(_))
        ));

        let exit =
            curl_output(&Cmd::new("/usr/bin/false"), Duration::from_secs(1), 32).unwrap_err();
        assert!(exit.to_string().contains("curl exited"));
        assert!(
            exit.downcast_ref::<crate::process_output::CaptureError>()
                .is_none()
        );

        let deadline = curl_output(
            &Cmd::new("/bin/sleep").arg("2"),
            Duration::from_millis(20),
            32,
        )
        .unwrap_err();
        assert!(matches!(
            deadline.downcast_ref::<crate::process_output::CaptureError>(),
            Some(crate::process_output::CaptureError::Timeout(_))
        ));
        assert_eq!(
            curl_exit_hint(Some(60)),
            "the certificate trust configuration failed"
        );
        assert_eq!(
            curl_exit_hint(Some(5)),
            "could not resolve the configured proxy"
        );
    }

    #[test]
    fn ci_key_must_be_one_safe_object_under_the_queried_prefix() {
        let prefix = "firecracker-ci/v1.16/x86_64/ubuntu-";
        assert!(valid_ci_key(
            "firecracker-ci/v1.16/x86_64/ubuntu-24.04.squashfs",
            prefix
        ));
        for key in [
            "firecracker-ci/v1.15/x86_64/ubuntu-24.04.squashfs",
            "firecracker-ci/v1.16/x86_64/ubuntu-../../escape.squashfs",
            "firecracker-ci/v1.16/x86_64/ubuntu-24.04.squashfs?x=1",
            "firecracker-ci/v1.16/x86_64/ubuntu-24.04.squashfs#fragment",
        ] {
            assert!(!valid_ci_key(key, prefix), "{key}");
        }
    }

    #[test]
    fn ci_asset_selection_discards_network_keys_outside_the_expected_object_name() {
        let start = FcVersion {
            major: 1,
            minor: 16,
        };
        let (_, matches) = find_latest_ci_assets(
            start,
            Architecture::X86_64,
            "ubuntu-",
            |key| key.ends_with(".squashfs"),
            |_| {
                Ok(keys_with(&[
                    "firecracker-ci/v1.16/x86_64/ubuntu-24.04.squashfs",
                    "firecracker-ci/v1.16/x86_64/ubuntu-../../escape.squashfs",
                    "firecracker-ci/v1.15/x86_64/ubuntu-24.04.squashfs",
                ]))
            },
        )
        .unwrap();
        assert_eq!(
            matches,
            ["firecracker-ci/v1.16/x86_64/ubuntu-24.04.squashfs"]
        );
    }

    #[test]
    fn find_latest_ci_assets_returns_first_when_present() {
        let start = FcVersion {
            major: 1,
            minor: 16,
        };
        let list = |prefix: &str| -> Result<Vec<String>> {
            assert!(
                prefix.starts_with("firecracker-ci/v1.16/"),
                "expected to query v1.16 first, got {prefix}"
            );
            Ok(keys_with(&[
                "firecracker-ci/v1.16/x86_64/ubuntu-24.04.squashfs",
            ]))
        };
        let (version, matches) = find_latest_ci_assets(
            start,
            Architecture::X86_64,
            "ubuntu-",
            |k| k.ends_with(".squashfs"),
            list,
        )
        .unwrap();
        assert_eq!(version, start);
        assert_eq!(matches.len(), 1);
    }

    #[test]
    fn find_latest_ci_assets_falls_back_one_minor() {
        let start = FcVersion {
            major: 1,
            minor: 16,
        };
        let list = |prefix: &str| -> Result<Vec<String>> {
            if prefix.starts_with("firecracker-ci/v1.16/") {
                Ok(Vec::new())
            } else if prefix.starts_with("firecracker-ci/v1.15/") {
                Ok(keys_with(&[
                    "firecracker-ci/v1.15/x86_64/ubuntu-24.04.squashfs",
                ]))
            } else {
                panic!("unexpected prefix: {prefix}")
            }
        };
        let (version, matches) = find_latest_ci_assets(
            start,
            Architecture::X86_64,
            "ubuntu-",
            |k| k.ends_with(".squashfs"),
            list,
        )
        .unwrap();
        assert_eq!(
            version,
            FcVersion {
                major: 1,
                minor: 15
            }
        );
        assert_eq!(matches.len(), 1);
    }

    #[test]
    fn find_latest_ci_assets_filter_drops_non_matching_keys() {
        // Bucket has objects but none match the filter — keep walking.
        let start = FcVersion {
            major: 1,
            minor: 16,
        };
        let list = |prefix: &str| -> Result<Vec<String>> {
            if prefix.starts_with("firecracker-ci/v1.16/") {
                // Has files but none are .squashfs (e.g. only manifests/configs).
                Ok(keys_with(&[
                    "firecracker-ci/v1.16/x86_64/ubuntu-24.04.manifest",
                ]))
            } else if prefix.starts_with("firecracker-ci/v1.15/") {
                Ok(keys_with(&[
                    "firecracker-ci/v1.15/x86_64/ubuntu-24.04.squashfs",
                ]))
            } else {
                panic!("unexpected prefix: {prefix}")
            }
        };
        let (version, _) = find_latest_ci_assets(
            start,
            Architecture::X86_64,
            "ubuntu-",
            |k| k.ends_with(".squashfs"),
            list,
        )
        .unwrap();
        assert_eq!(version.minor, 15);
    }

    #[test]
    fn find_latest_ci_assets_bails_when_all_empty() {
        let start = FcVersion {
            major: 1,
            minor: 16,
        };
        let list = |_: &str| -> Result<Vec<String>> { Ok(Vec::new()) };
        let err = find_latest_ci_assets(
            start,
            Architecture::X86_64,
            "ubuntu-",
            |k| k.ends_with(".squashfs"),
            list,
        )
        .unwrap_err()
        .to_string();
        // Should mention each version it attempted, up to FC_CI_FALLBACK_MINORS.
        for minor in (16 - i32::from(FC_CI_FALLBACK_MINORS) + 1)..=16 {
            assert!(err.contains(&format!("v1.{minor}")), "{err}");
        }
    }

    #[test]
    fn find_latest_ci_assets_stops_at_minor_zero() {
        use std::cell::RefCell;

        // Don't underflow when start.minor < FC_CI_FALLBACK_MINORS.
        let start = FcVersion { major: 1, minor: 2 };
        let seen: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let err = find_latest_ci_assets(
            start,
            Architecture::X86_64,
            "ubuntu-",
            |k| k.ends_with(".squashfs"),
            |prefix: &str| -> Result<Vec<String>> {
                seen.borrow_mut().push(prefix.to_string());
                Ok(Vec::new())
            },
        )
        .unwrap_err()
        .to_string();
        let seen = seen.into_inner();
        // We should have tried exactly minors 2, 1, 0 — three calls, not four.
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert!(seen[0].contains("v1.2/"), "{}", seen[0]);
        assert!(seen[1].contains("v1.1/"), "{}", seen[1]);
        assert!(seen[2].contains("v1.0/"), "{}", seen[2]);
        assert!(err.contains("v1.0"), "{err}");
    }

    #[test]
    fn find_latest_ci_assets_propagates_lookup_error() {
        let start = FcVersion {
            major: 1,
            minor: 16,
        };
        let list = |_: &str| -> Result<Vec<String>> { anyhow::bail!("network is on fire") };
        let err = find_latest_ci_assets(
            start,
            Architecture::X86_64,
            "ubuntu-",
            |k| k.ends_with(".squashfs"),
            list,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("network is on fire"), "{err}");
    }

    #[test]
    fn hosts_with_hostname_replaces_legacy_guest_alias() {
        let existing = "127.0.0.1 localhost\n127.0.1.1 claude-vm\n::1 localhost\n";
        assert_eq!(
            hosts_with_hostname(existing, "coop-auditor-1"),
            "127.0.0.1 localhost\n127.0.1.1 coop-auditor-1\n::1 localhost\n"
        );
    }

    #[test]
    fn hosts_with_hostname_adds_missing_guest_alias() {
        assert_eq!(
            hosts_with_hostname("127.0.0.1 localhost\n", "coop-auditor-1"),
            "127.0.0.1 localhost\n127.0.1.1 coop-auditor-1\n"
        );
    }

    #[test]
    fn hosts_with_hostname_replaces_the_whole_matched_line() {
        assert_eq!(
            hosts_with_hostname("127.0.1.1 coop-vm coop-vm.local # old\n", "coop-a"),
            "127.0.1.1 coop-a\n"
        );
    }

    #[test]
    fn hosts_with_hostname_collapses_duplicate_aliases() {
        let existing = "127.0.1.1 coop-vm\n127.0.0.1 localhost\n127.0.1.1 coop-vm\n";
        assert_eq!(
            hosts_with_hostname(existing, "coop-a"),
            "127.0.1.1 coop-a\n127.0.0.1 localhost\n"
        );
    }

    #[test]
    fn hosts_with_hostname_normalizes_a_missing_trailing_newline() {
        assert_eq!(
            hosts_with_hostname("127.0.0.1 localhost", "coop-a"),
            "127.0.0.1 localhost\n127.0.1.1 coop-a\n"
        );
    }

    /// Blank input is what [`bound_guest_hosts`] degrades to, so the result has
    /// to be a usable hosts file — not one holding only the guest alias.
    #[test]
    fn hosts_with_hostname_synthesizes_a_default_from_blank_input() {
        let expected = "127.0.0.1 localhost\n127.0.1.1 coop-a\n";
        assert_eq!(hosts_with_hostname("", "coop-a"), expected);
        assert_eq!(hosts_with_hostname(" \n\n", "coop-a"), expected);
    }

    #[test]
    fn hosts_with_hostname_preserves_comments_and_blank_lines() {
        let existing = "# managed by post-install\n\n10.0.0.5 registry.internal\n127.0.1.1 old\n";
        assert_eq!(
            hosts_with_hostname(existing, "coop-a"),
            "# managed by post-install\n\n10.0.0.5 registry.internal\n127.0.1.1 coop-a\n"
        );
    }

    #[test]
    fn hosts_with_hostname_is_idempotent() {
        let once = hosts_with_hostname("127.0.0.1 localhost\n127.0.1.1 coop-vm\n", "coop-a");
        assert_eq!(hosts_with_hostname(&once, "coop-a"), once);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn builder_preparation_replaces_resolv_symlink_and_uses_reserved_ip() {
        use std::os::unix::fs::symlink;

        let root = crate::test_support::private_tempdir().unwrap();
        let guest = root.path().join("guest");
        fs::create_dir_all(guest.join("etc/systemd")).unwrap();
        fs::create_dir_all(guest.join("root")).unwrap();
        fs::write(guest.join("etc/hosts"), "127.0.0.1 localhost\n").unwrap();
        let outside = root.path().join("outside");
        fs::write(&outside, "sentinel").unwrap();
        symlink(&outside, guest.join("etc/resolv.conf")).unwrap();

        prepare_builder_rootfs_files(&guest, "172.16.0.17".parse().unwrap()).unwrap();

        assert_eq!(fs::read_to_string(&outside).unwrap(), "sentinel");
        assert_eq!(
            fs::read_to_string(guest.join("etc/resolv.conf")).unwrap(),
            "nameserver 8.8.8.8\nnameserver 8.8.4.4\n"
        );
        assert!(
            fs::read_to_string(guest.join("etc/systemd/network/10-eth0.network"))
                .unwrap()
                .contains("Address=172.16.0.17/24")
        );
        assert_eq!(
            fs::read_link(guest.join("etc/systemd/system/fcnet.service")).unwrap(),
            PathBuf::from("/dev/null")
        );
        assert_eq!(
            fs::read_link(
                guest.join(
                    "etc/systemd/system/multi-user.target.wants/coop-builder-bootstrap.service"
                )
            )
            .unwrap(),
            PathBuf::from("../coop-builder-bootstrap.service")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn patch_guest_hosts_replaces_regular_file_without_modifying_hardlinks() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = crate::test_support::private_tempdir().unwrap();
        let etc = root.path().join("etc");
        fs::create_dir(&etc).unwrap();
        let original = "127.0.0.1 localhost\n127.0.1.1 old\n10.0.0.5 registry\n";
        fs::write(etc.join("hosts"), original).unwrap();
        fs::set_permissions(etc.join("hosts"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::hard_link(etc.join("hosts"), root.path().join("original")).unwrap();

        patch_guest_hosts(root.path(), "coop-a").unwrap();
        assert_eq!(
            fs::read_to_string(etc.join("hosts")).unwrap(),
            "127.0.0.1 localhost\n127.0.1.1 coop-a\n10.0.0.5 registry\n"
        );
        assert_eq!(
            fs::metadata(etc.join("hosts"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        assert_eq!(
            fs::read_to_string(root.path().join("original")).unwrap(),
            original
        );
        assert_eq!(
            fs::metadata(root.path().join("original"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(fs::read_dir(&etc).unwrap().count(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn patch_guest_network_files_replaces_symlinks_without_writing_outside_rootfs() {
        use std::os::unix::fs::symlink;

        let root = crate::test_support::private_tempdir().unwrap();
        let outside = crate::test_support::private_tempdir().unwrap();
        let etc = root.path().join("etc");
        fs::create_dir_all(etc.join("systemd/network")).unwrap();
        fs::write(etc.join("hosts"), "127.0.0.1 localhost\n").unwrap();
        let sentinel = outside.path().join("sentinel");
        fs::write(&sentinel, "untouched").unwrap();
        symlink(&sentinel, etc.join("hostname")).unwrap();
        symlink(&sentinel, etc.join("systemd/network/10-eth0.network")).unwrap();

        patch_guest_network_files(
            root.path(),
            &crate::instance_name::GuestHostname::parse("coop-a").unwrap(),
            "172.16.0.2".parse().unwrap(),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "untouched");
        assert_eq!(
            fs::read_to_string(etc.join("hostname")).unwrap(),
            "coop-a\n"
        );
        assert!(
            fs::read_to_string(etc.join("systemd/network/10-eth0.network"))
                .unwrap()
                .contains("Address=172.16.0.2/24")
        );
        assert!(
            fs::read_to_string(etc.join("hosts"))
                .unwrap()
                .contains("127.0.1.1 coop-a")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn patch_guest_vsock_listener_reestablishes_units_and_enablement() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let system = root.path().join("etc/systemd/system");
        fs::create_dir_all(system.join("sockets.target.wants")).unwrap();
        let systemd = root.path().join("usr/lib/systemd");
        fs::create_dir_all(systemd.join("system")).unwrap();
        fs::create_dir_all(root.path().join("usr/sbin")).unwrap();
        fs::write(systemd.join("systemd-socket-proxyd"), "fixture").unwrap();
        fs::set_permissions(
            systemd.join("systemd-socket-proxyd"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fs::write(root.path().join("usr/sbin/sshd"), "fixture").unwrap();
        fs::set_permissions(
            root.path().join("usr/sbin/sshd"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fs::write(systemd.join("system/ssh.service"), "fixture").unwrap();
        let sentinel = outside.path().join("sentinel");
        fs::write(&sentinel, "untouched").unwrap();
        symlink(&sentinel, system.join("coop-vsock-ssh.socket")).unwrap();
        symlink(&sentinel, system.join("coop-vsock-ssh.service")).unwrap();

        patch_guest_vsock_listener_files(root.path()).unwrap();

        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "untouched");
        assert_eq!(
            fs::read_to_string(system.join("coop-vsock-ssh.socket")).unwrap(),
            FIRECRACKER_VSOCK_SOCKET_UNIT
        );
        assert_eq!(
            fs::read_to_string(system.join("coop-vsock-ssh.service")).unwrap(),
            FIRECRACKER_VSOCK_SERVICE_UNIT
        );
        assert_eq!(
            fs::read_link(
                system
                    .join("sockets.target.wants")
                    .join("coop-vsock-ssh.socket")
            )
            .unwrap(),
            PathBuf::from("../coop-vsock-ssh.socket")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn patch_guest_vsock_listener_rejects_missing_proxy_dependency() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("etc/systemd/system")).unwrap();
        fs::create_dir_all(root.path().join("usr/lib/systemd/system")).unwrap();
        fs::create_dir_all(root.path().join("usr/sbin")).unwrap();
        fs::write(
            root.path().join("usr/lib/systemd/system/ssh.service"),
            "fixture",
        )
        .unwrap();
        fs::write(root.path().join("usr/sbin/sshd"), "fixture").unwrap();
        fs::set_permissions(
            root.path().join("usr/sbin/sshd"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();

        let error = patch_guest_vsock_listener_files(root.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("systemd-socket-proxyd"), "{error}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn vsock_listener_dependency_check_rejects_masked_ssh_service() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let system = root.path().join("etc/systemd/system");
        fs::create_dir_all(&system).unwrap();
        symlink("/dev/null", system.join("ssh.service")).unwrap();

        let error = reject_masked_guest_unit(root.path(), "ssh.service")
            .unwrap_err()
            .to_string();
        assert!(error.contains("masked"), "{error}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn vsock_listener_dependency_check_rejects_relative_mask() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let system = root.path().join("etc/systemd/system");
        fs::create_dir_all(&system).unwrap();
        symlink("../../../dev/null", system.join("ssh.service")).unwrap();

        let error = reject_masked_guest_unit(root.path(), "ssh.service")
            .unwrap_err()
            .to_string();
        assert!(error.contains("masked"), "{error}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn patch_guest_vsock_listener_rejects_symlinked_enablement_directory() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let system = root.path().join("etc/systemd/system");
        fs::create_dir_all(&system).unwrap();
        symlink(outside.path(), system.join("sockets.target.wants")).unwrap();

        let error = patch_guest_vsock_listener_files(root.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("real directory"), "{error}");
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn patch_guest_network_files_rejects_symlinked_parent() {
        use std::os::unix::fs::symlink;

        let root = crate::test_support::private_tempdir().unwrap();
        let outside = crate::test_support::private_tempdir().unwrap();
        fs::create_dir_all(root.path().join("etc/systemd")).unwrap();
        fs::create_dir(outside.path().join("network")).unwrap();
        let sentinel = outside.path().join("network/10-eth0.network");
        fs::write(&sentinel, "untouched").unwrap();
        symlink(
            outside.path().join("network"),
            root.path().join("etc/systemd/network"),
        )
        .unwrap();

        assert!(
            patch_guest_network_files(
                root.path(),
                &crate::instance_name::GuestHostname::parse("coop-a").unwrap(),
                "172.16.0.2".parse().unwrap()
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "untouched");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn patch_guest_hosts_replaces_unusable_entries_with_defaults() {
        use std::os::unix::fs::symlink;

        for kind in ["missing", "symlink", "fifo", "oversized", "non-utf8"] {
            let root = crate::test_support::private_tempdir().unwrap();
            let etc = root.path().join("etc");
            fs::create_dir(&etc).unwrap();
            let hosts = etc.join("hosts");
            let other = root.path().join("other");
            fs::write(&other, "10.0.0.1 other\n").unwrap();
            match kind {
                "symlink" => symlink(&other, &hosts).unwrap(),
                "fifo" => assert!(
                    Command::new("mkfifo")
                        .arg(&hosts)
                        .status()
                        .unwrap()
                        .success()
                ),
                "oversized" => fs::write(&hosts, vec![b'a'; MAX_GUEST_HOSTS_BYTES + 1]).unwrap(),
                "non-utf8" => fs::write(&hosts, [0xff]).unwrap(),
                _ => {}
            }
            patch_guest_hosts(root.path(), "coop-a").unwrap();
            assert!(fs::symlink_metadata(&hosts).unwrap().is_file(), "{kind}");
            assert_eq!(
                fs::read_to_string(&hosts).unwrap(),
                "127.0.0.1 localhost\n127.0.1.1 coop-a\n",
                "{kind}"
            );
            assert_eq!(
                fs::read_to_string(&other).unwrap(),
                "10.0.0.1 other\n",
                "{kind}"
            );
            assert_eq!(fs::read_dir(&etc).unwrap().count(), 1, "{kind}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn patch_guest_hosts_rejects_symlinked_etc_and_directory_hosts() {
        use std::os::unix::fs::symlink;

        let root = crate::test_support::private_tempdir().unwrap();
        let other = crate::test_support::private_tempdir().unwrap();
        symlink(other.path(), root.path().join("etc")).unwrap();
        assert!(patch_guest_hosts(root.path(), "coop-a").is_err());
        assert_eq!(fs::read_dir(other.path()).unwrap().count(), 0);

        fs::remove_file(root.path().join("etc")).unwrap();
        fs::create_dir_all(root.path().join("etc/hosts")).unwrap();
        assert!(patch_guest_hosts(root.path(), "coop-a").is_err());
        assert_eq!(fs::read_dir(root.path().join("etc")).unwrap().count(), 1);
    }

    #[test]
    fn bound_guest_hosts_passes_through_a_file_at_the_cap() {
        let at_cap = "a".repeat(MAX_GUEST_HOSTS_BYTES);
        assert_eq!(bound_guest_hosts(Ok(at_cap.clone())), at_cap);
    }

    /// The read takes one byte past the cap, so an oversized file arrives as
    /// `MAX + 1` bytes and must be discarded rather than written back truncated.
    #[test]
    fn bound_guest_hosts_discards_a_file_over_the_cap() {
        let over_cap = "a".repeat(MAX_GUEST_HOSTS_BYTES + 1);
        assert_eq!(bound_guest_hosts(Ok(over_cap)), "");
    }

    #[test]
    fn bound_guest_hosts_degrades_on_a_read_error() {
        assert_eq!(bound_guest_hosts(Err(anyhow::anyhow!("no such file"))), "");
    }
}
