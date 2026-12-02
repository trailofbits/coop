//! Firecracker root filesystem growth intent and boot gate.

#[cfg(not(target_os = "macos"))]
use std::ffi::OsStr;
#[cfg(not(target_os = "macos"))]
use std::io;
#[cfg(not(target_os = "macos"))]
use std::time::Duration;

use anyhow::Result;
#[cfg(not(target_os = "macos"))]
use anyhow::{Context, bail, ensure};

use crate::config::Instance;

#[cfg(not(target_os = "macos"))]
const MARKER: &str = "disk-growth-pending";

#[cfg(not(target_os = "macos"))]
const GROW_DEADLINE: Duration = Duration::from_secs(300);

/// Distinguishes a pending growth gate from other first-boot failures so a
/// newly allocated instance is never discarded after uncertain completion.
#[cfg(not(target_os = "macos"))]
#[derive(Debug, thiserror::Error)]
#[error("guest disk growth did not complete conclusively")]
pub(crate) struct GrowthGateError;

/// No guest or host-supplied value is interpolated into this program. The only
/// argument is the expected byte count from the private recovery record.
#[cfg(not(target_os = "macos"))]
const GROW_SCRIPT: &str = r#"
set -efu
expected_bytes=$1
test -b /dev/vda || { echo '/dev/vda is not a block device' >&2; exit 1; }
test -x /usr/sbin/resize2fs || { echo 'resize2fs is missing; install e2fsprogs in this guest before retrying' >&2; exit 1; }
mount_info=$(/usr/bin/findmnt -n -o FSTYPE,MAJ:MIN,OPTIONS --mountpoint /)
set -- $mount_info
test "$#" -eq 3 && test "$1" = ext4 || { echo 'root is not mounted as ext4' >&2; exit 1; }
root_dev=$2
root_options=$3
drive_dev=$(/usr/bin/lsblk -dnr -o MAJ:MIN /dev/vda)
test "$root_dev" = "$drive_dev" || { echo 'root is not mounted from /dev/vda' >&2; exit 1; }
case ,$root_options, in *,rw,*) ;; *) echo 'root filesystem is read-only' >&2; exit 1;; esac
drive_bytes=$(/usr/bin/sudo -n /usr/sbin/blockdev --getsize64 /dev/vda)
test "$drive_bytes" = "$expected_bytes" || { echo "guest drive size $drive_bytes does not match expected size $expected_bytes" >&2; exit 1; }
before=$(/usr/bin/df -B1 --output=size / | /usr/bin/tail -n 1)
/usr/bin/sudo -n /usr/sbin/resize2fs /dev/vda
/usr/bin/sync
after=$(/usr/bin/df -B1 --output=size / | /usr/bin/tail -n 1)
printf 'COOP_GROW_BEFORE=%s\n' "$before"
printf 'COOP_GROW_AFTER=%s\n' "$after"
test "$after" -ge "$before" || { echo 'root capacity decreased after resize2fs' >&2; exit 1; }
"#;

#[cfg(not(target_os = "macos"))]
fn directory(inst: &Instance) -> Result<crate::fs_util::PrivateDir> {
    crate::fs_util::PrivateDir::open_existing(&inst.dir)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn pending_size(inst: &Instance) -> Result<Option<u64>> {
    let dir = directory(inst)?;
    let content = match dir.read_to_string(OsStr::new(MARKER)) {
        Ok(value) => value,
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|io| io.kind() == io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error).context("Cannot read disk growth intent"),
    };
    let size = content
        .trim()
        .parse::<u64>()
        .context("Invalid disk growth intent")?;
    ensure!(
        size > 0 && size.is_multiple_of(crate::config::GIB_BYTES),
        "Invalid disk growth intent size"
    );
    Ok(Some(size))
}

#[cfg_attr(
    target_os = "macos",
    expect(
        clippy::unnecessary_wraps,
        reason = "shared API matches the fallible Linux marker read"
    )
)]
pub(crate) fn is_pending(inst: &Instance) -> Result<bool> {
    #[cfg(target_os = "macos")]
    {
        let _ = inst;
        Ok(false)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(pending_size(inst)?.is_some())
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn mark_pending(inst: &Instance, size: u64) -> Result<()> {
    ensure!(size > 0, "Cannot record zero-sized disk growth");
    directory(inst)?
        .write_atomic_durable(OsStr::new(MARKER), format!("{size}\n").as_bytes())
        .context("Failed to persist disk growth intent")
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn clear(inst: &Instance) -> Result<()> {
    directory(inst)?.remove_durable(OsStr::new(MARKER))
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn complete_if_pending(cfg: &crate::config::CoopConfig, inst: &Instance) -> Result<()> {
    let Some(expected_bytes) = pending_size(inst)? else {
        return Ok(());
    };
    complete_pending(cfg, inst, expected_bytes).context(GrowthGateError)
}

#[cfg(not(target_os = "macos"))]
fn complete_pending(
    cfg: &crate::config::CoopConfig,
    inst: &Instance,
    expected_bytes: u64,
) -> Result<()> {
    let disk_bytes = std::fs::metadata(inst.rootfs_path())
        .context("Cannot stat pending rootfs image")?
        .len();
    ensure!(
        disk_bytes == expected_bytes,
        "Pending disk growth expects {expected_bytes} bytes but image has {disk_bytes} bytes. The extension may have been interrupted. Stop instance '{}' if it is running, then retry `coop resize {} --size {}GiB` and start it; inspect the image before retrying if its length exceeds the expected size",
        inst.name,
        inst.name,
        expected_bytes / crate::config::GIB_BYTES,
    );

    let result = (|| {
        let target = crate::backend::firecracker_ssh_target(cfg, inst)?;
        target
            .wait_until_ready(Duration::from_secs(30))
            .context("Guest SSH did not become ready for disk growth")?;
        let command = crate::remote_command::RemoteCommand::new()
            .literal("/usr/bin/env -i PATH=/usr/sbin:/usr/bin:/sbin:/bin /bin/sh -eu -c ")
            .arg(GROW_SCRIPT)
            .literal(" -- ")
            .arg(expected_bytes.to_string());
        let output = target.exec_bounded(command, GROW_DEADLINE)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() {
            bail!(
                "guest grow exited with {}: {}",
                output.status,
                grow_failure_reason(&stderr)
            );
        }
        let before = capacity(&stdout, "COOP_GROW_BEFORE=")?;
        let after = capacity(&stdout, "COOP_GROW_AFTER=")?;
        ensure!(
            after >= before,
            "Guest root capacity decreased during growth"
        );
        ensure!(
            after > before
                || stdout.contains("Nothing to do!")
                || stderr.contains("Nothing to do!"),
            "resize2fs succeeded without increasing root capacity or reporting a no-op"
        );
        Ok(())
    })();
    result.with_context(|| format!(
        "Disk growth is still pending for '{}'. The VM may be running. Inspect `coop status {}` and `coop logs {}`; if running, use `coop shell {}` to inspect the guest. For offline diagnosis and repair see docs/backends.md. Stop the VM before retrying growth or checking its image",
        inst.name, inst.name, inst.name, inst.name,
    ))?;
    clear(inst).context("Guest growth succeeded but disk growth intent could not be cleared")?;
    tracing::info!("Guest ext4 growth completed for '{}'", inst.name);
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn grow_failure_reason(stderr: &str) -> &'static str {
    // Guest output is untrusted. Only fixed diagnostics emitted by our script
    // may enter a host error; arbitrary resize2fs output stays in the guest.
    for line in stderr.lines().map(str::trim) {
        match line {
            "resize2fs is missing; install e2fsprogs in this guest before retrying" => {
                return "resize2fs is missing; install e2fsprogs in this guest before retrying";
            }
            "/dev/vda is not a block device" => return "/dev/vda is not a block device",
            "root is not mounted as ext4" => return "root is not mounted as ext4",
            "root is not mounted from /dev/vda" => return "root is not mounted from /dev/vda",
            "root filesystem is read-only" => return "root filesystem is read-only",
            _ if line.starts_with("guest drive size ")
                && line.contains(" does not match expected size ") =>
            {
                return "guest drive size does not match the pending image size";
            }
            _ => {}
        }
    }
    "inspect the guest in a recovery shell; resize2fs or a prerequisite failed"
}

#[cfg(not(target_os = "macos"))]
fn capacity(output: &str, prefix: &str) -> Result<u64> {
    let value = output
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .context("Guest growth did not report root capacity")?;
    value.trim().parse().context("Invalid guest root capacity")
}

#[cfg(all(test, not(target_os = "macos")))]
#[expect(clippy::unwrap_used, reason = "test fixture and assertions")]
mod tests {
    use super::{capacity, clear, grow_failure_reason, is_pending, mark_pending, pending_size};
    use crate::config::{FirecrackerControlMode, ImageName, Instance, InstanceIndex, InstanceName};

    #[test]
    fn growth_intent_survives_replacement_and_clears_only_explicitly() {
        let root = crate::test_support::private_tempdir().unwrap();
        let inst = Instance {
            name: InstanceName::new("grow-intent").unwrap(),
            index: InstanceIndex::new(0).unwrap(),
            dir: root.path().to_path_buf(),
            image: ImageName::new("base").unwrap(),
            firecracker_control: FirecrackerControlMode::LegacyTcp,
        };
        assert!(!is_pending(&inst).unwrap());
        mark_pending(&inst, 8 * crate::config::GIB_BYTES).unwrap();
        assert_eq!(
            pending_size(&inst).unwrap(),
            Some(8 * crate::config::GIB_BYTES)
        );
        mark_pending(&inst, 9 * crate::config::GIB_BYTES).unwrap();
        assert_eq!(
            pending_size(&inst).unwrap(),
            Some(9 * crate::config::GIB_BYTES)
        );
        clear(&inst).unwrap();
        clear(&inst).unwrap();
        assert!(!is_pending(&inst).unwrap());
    }

    #[test]
    fn malformed_intent_blocks_completion() {
        let root = crate::test_support::private_tempdir().unwrap();
        let inst = Instance {
            name: InstanceName::new("grow-intent").unwrap(),
            index: InstanceIndex::new(0).unwrap(),
            dir: root.path().to_path_buf(),
            image: ImageName::new("base").unwrap(),
            firecracker_control: FirecrackerControlMode::LegacyTcp,
        };
        std::fs::write(inst.dir.join("disk-growth-pending"), "unknown").unwrap();
        assert!(is_pending(&inst).is_err());
        std::fs::write(inst.dir.join("disk-growth-pending"), "0").unwrap();
        assert!(is_pending(&inst).is_err());
        std::fs::write(inst.dir.join("disk-growth-pending"), "1").unwrap();
        assert!(is_pending(&inst).is_err());
        std::fs::remove_file(inst.dir.join("disk-growth-pending")).unwrap();
        std::os::unix::fs::symlink("elsewhere", inst.dir.join("disk-growth-pending")).unwrap();
        assert!(is_pending(&inst).is_err());
    }

    #[test]
    fn capacity_requires_a_numeric_guest_report() {
        assert_eq!(
            capacity("noise\nCOOP_GROW_AFTER=12345\n", "COOP_GROW_AFTER=").unwrap(),
            12345
        );
        assert!(capacity("COOP_GROW_AFTER=unknown\n", "COOP_GROW_AFTER=").is_err());
        assert!(capacity("noise\n", "COOP_GROW_AFTER=").is_err());
    }

    #[test]
    fn grow_error_uses_only_fixed_diagnostics() {
        for reason in [
            "resize2fs is missing; install e2fsprogs in this guest before retrying",
            "/dev/vda is not a block device",
            "root is not mounted as ext4",
            "root is not mounted from /dev/vda",
            "root filesystem is read-only",
        ] {
            assert_eq!(grow_failure_reason(&format!("{reason}\n")), reason);
        }
        assert_eq!(
            grow_failure_reason("\x1b]0;host-title\x07SECRET\n"),
            "inspect the guest in a recovery shell; resize2fs or a prerequisite failed"
        );
        assert_eq!(
            grow_failure_reason("guest drive size 123 does not match expected size 456"),
            "guest drive size does not match the pending image size"
        );
        assert_eq!(
            grow_failure_reason("guest drive size 123\x1b[0m"),
            "inspect the guest in a recovery shell; resize2fs or a prerequisite failed"
        );
    }
}
