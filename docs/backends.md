# Platform Backends

coop selects its VM backend at compile time. macOS builds use Lima. Linux builds use Firecracker. The binary determines the backend; there is no runtime override.

Both backends expose the same CLI commands and produce the same guest environment: Ubuntu with Docker, GitHub CLI, Claude Code, and Codex pre-installed. The backends differ in how they create and manage the VM underneath.

## macOS / Lima

The Lima backend runs VMs through [Lima](https://lima-vm.io/), which wraps Apple's Virtualization.framework. Lima manages disk images, networking, and SSH port forwarding, so coop delegates most operations to `limactl`.

### Prerequisites

Install Lima 2.1.3 or newer before running `coop setup` or `coop commit`:

```
brew install lima
```

If you installed Lima with Homebrew, run `brew upgrade lima` to update it.
For other installations, update Lima through the original installation method.

Coop checks `limactl --version` before writing image artifacts. It resolves
`limactl` through the shared host-tool validator and uses a fixed helper `PATH`
of `/opt/homebrew/bin:/usr/local/bin:/opt/local/bin:/usr/bin:/bin:/usr/sbin:/sbin`.
The macOS Nix package embeds its exact Lima and helper store paths at build
time and trusts the immutable Nix runtime closure.

### Setup process

`coop setup` builds a golden disk image that all instances clone from:

1. Generates a builder ID once per coop data directory, confirms the Lima name is unused, and saves it in `data_dir/lima-builder-id` before creating the VM. A saved ID in an older config is adopted instead.
2. Generates an ed25519 SSH key pair, stored in the coop data directory.
3. Creates a temporary builder VM named `cb-<id>` from an Ubuntu 26.04 LTS cloud image. Project VMs use the `coop-` prefix, so a project named `builder` keeps the name `coop-builder`. The Lima YAML template includes a cloud-init provision script and Lima's netplan setting for the first-boot NIC rename.
4. The provision script installs Docker, GitHub CLI, the coding agents selected for the image, and any profile packages, creates the guest user with SSH access, and enables services.
5. After provisioning completes, cleans cloud-init state so it re-runs on cloned instances.
6. Stops the builder VM and extracts its disk as the golden image.
7. Generates a fast-start Lima template that references the golden image directly. No cloud-init provisioning runs on instance start.

Only one Lima image build runs at a time for a given Lima home. On first registration, coop checks both Lima's inventory and control directory for the generated name; it does not delete a VM under a newly registered name. Coop attempts to delete its builder after extraction or failure. A retry first deletes any VM with the saved builder name, then creates a new one; coop treats that recorded name as its own. If the recorded ID is lost (for example, after removing or changing `data_dir`), an interrupted builder under the old name needs manual cleanup. Older coop versions used `coop-builder`, which may also be a project VM, so this version leaves it alone. Inspect Lima's inventory and remove it manually only if it is a leftover builder.

Running `coop setup` with a cached Ubuntu 24.04 golden image detects the changed source-image recipe and rebuilds it. New instances then clone the Ubuntu 26.04 image. Existing instance disks keep their current OS; stop/start does not upgrade them. Recreate an instance to use the new image, after saving any data you need from its disk.

### How instances work

Each instance is a Lima VM created with `limactl start` using the fast-start template. Lima names are prefixed with `coop-` (e.g., `coop-my-instance`). The instance gets its own disk, a copy-on-write layer over the golden image. Lima handles SSH port allocation automatically; coop reads the assigned port from `limactl list --json`.

The Lima template configures:
- `vmType: "vz"` (Virtualization.framework, not QEMU)
- Rosetta enabled for x86_64 binary translation on Apple Silicon
- `mountType: "virtiofs"` with no host mounts (empty `mounts: []`). When `coop up --mount` is used, Lima adds virtiofs mount entries for the specified host directories, providing live mounts where changes are visible immediately on both sides. Host and guest paths are serialized as YAML scalars so special characters remain part of the path.
- Lima's built-in containerd disabled (Docker is installed in the guest instead)

### Resize (disk, memory, vCPUs)

Resizing a stopped instance's disk truncates the Lima disk to the new size and updates the instance `lima.yaml` `disk:` field to match, so the next start sees the grown size. Cloud-init's `growpart` module expands the partition and filesystem on next boot. Shrinking is not supported.

Memory and vCPU changes rewrite the `cpus`/`memory` fields in the instance's `lima.yaml`, which Lima re-reads on `limactl start`. The edit is written atomically, then coop starts the instance to validate and apply the new spec — if `limactl` rejects it (e.g. a spec larger than the host), the previous `lima.yaml` is restored. Without `--start` the instance is stopped again after the validating boot. The `lima.yaml` is authoritative: the global `[vm]` `cpus`/`memory` settings only seed *new* instances.

### Resource ownership

Lima runs as the current user. No `sudo` is required for any Lima operation: setup, start, stop, or destroy.

### SSH resets or times out while Lima says Running

If a coop command fails with `kex_exchange_identification: read: Connection reset by peer`, or `coop start` times out waiting for SSH, inspect the Lima messages too. A repeated `tcpproxy: error dialing "<guest-ip>:22": ... no route to host` and/or an unavailable vsock guest agent can occur while `limactl list` still says `Running`. That state describes the VZ process, not a completed guest boot or a working SSH server. The address in the message is diagnostic; do not assume it stays the same.

Try the less invasive recovery steps first:

```sh
coop stop <instance>
coop start <instance>
```

Check the host's VPN and network state. If several VZ guests or host networking are affected, reboot macOS and retry. Do not start recovery by running `coop destroy`: it deletes the instance disk. If the same SSH and guest-agent errors persist, they may be symptoms of a guest boot or filesystem failure rather than a host network problem. `coop logs <instance>` and Lima's logs under the instance directory may show where boot stopped.

To inspect the VZ console, stop the instance, enable Lima video output, then start it directly:

```sh
coop stop <instance>
limactl edit --tty=false --video coop-<instance>
limactl start coop-<instance>
```

The display may show an initramfs prompt asking for a manual `fsck`. Follow the device named by the boot message only after confirming it is the root filesystem and is not mounted. If console repair is unavailable, use the offline procedure below. After diagnosis, stop the VM before touching its disk; `limactl edit --tty=false --video=false coop-<instance>` restores the usual headless display while it is stopped.

#### Offline filesystem repair on macOS

**Never run host-side `fsck` or `e2fsck` on an instance disk while its VM is running.** Filesystem repair changes guest data and can lose damaged files. Keep a separate backup so you can recover the pre-repair disk.

**Host-side repair crosses coop's VM isolation boundary.** The guest disk is untrusted. Attaching it causes macOS to parse guest-controlled partition metadata, and the commands below run `debugfs` and `e2fsck` as root on guest-controlled filesystem metadata. A maliciously crafted or corrupted disk could exploit a vulnerability in those host parsers and compromise the host. The safer option is to perform the diagnosis and repair inside a disposable VM that has access only to the stopped instance disk; configuring such a helper VM is outside the scope of this guide. Proceed with the host-side steps only if you accept this risk.

1. Run `coop stop <instance>` and check `limactl list` until `coop-<instance>` is `Stopped`. If a broken VZ process does not stop gracefully, `limactl stop -f coop-<instance>` is a last resort: it kills the VM without a clean guest shutdown and may add filesystem damage. Confirm `Stopped` again before continuing.
2. Locate the instance directory at `${LIMA_HOME:-$HOME/.lima}/coop-<instance>`. Identify the instance's disk there; Lima versions use `disk` or `diffdisk`, and `disk` may be a symlink to `diffdisk`. Resolve the path to the actual file, assign that absolute path to `disk_image`, and print it for confirmation. Verify that it is inside the selected instance directory and is not the golden image or another instance's disk. Copy it to a **separate backup location** with enough free space, for example:

   ```sh
   disk_image="/absolute/path/to/coop-INSTANCE/diffdisk"
   backup_image="/separate/backup/location/diffdisk.pre-fsck-YYYYMMDDTHHMMSS"
   printf 'Instance disk: %s\n' "$disk_image"
   if [ -e "$backup_image" ]; then
       printf 'Backup already exists: %s\n' "$backup_image" >&2
   else
       cp -p "$disk_image" "$backup_image"
   fi
   ```

   Replace both example paths, choose a new backup path, then verify that the copy completed.
3. Install `e2fsprogs` (`brew install e2fsprogs`). Attach the stopped raw instance disk read-only with `hdiutil attach -nomount -readonly -imagekey diskimage-class=CRawDiskImage "$disk_image"`. Note the whole-disk device reported by `hdiutil`, then run `diskutil list /dev/diskN` (replace `diskN` with that device). Identify the Linux ext4 **root partition** from the partition map; do not assume a partition number. If more than one ext4 partition exists, inspect each candidate with `sudo "$(brew --prefix e2fsprogs)/sbin/debugfs" -R 'stat /etc' /dev/rdiskNsY` and use the one containing the guest root directory. Do not select an EFI, swap, or data partition. If you cannot identify the root partition confidently, detach `/dev/diskN` and stop.
4. Run a read-only diagnostic on the confirmed root partition: `sudo "$(brew --prefix e2fsprogs)/sbin/e2fsck" -fn /dev/rdiskNsY`. Replace `rdiskNsY` with the partition you identified, and record the findings and exact exit status. Status `0` means no filesystem errors were found; detach `/dev/diskN` and do not run the repair pass. Exact status `4` means errors remain uncorrected and you may continue to step 5. Any other or combined status indicates a different failure; detach `/dev/diskN` and investigate instead of attempting repair.
5. Detach the disk with `hdiutil detach /dev/diskN`, then attach the same image for writing with `hdiutil attach -nomount -imagekey diskimage-class=CRawDiskImage "$disk_image"`. **Read the new device name and partition map again**; macOS may assign a different `diskN`. Confirm the root partition again, then run `sudo "$(brew --prefix e2fsprogs)/sbin/e2fsck" -fy /dev/rdiskNsY` on that partition only. Exit status `1` means errors were corrected; `0` means no errors were found. For any other exit status or unresolved error, detach `/dev/diskN` before stopping to investigate.
6. Run `sudo "$(brew --prefix e2fsprogs)/sbin/e2fsck" -fn /dev/rdiskNsY` again, record its result, and detach with `hdiutil detach /dev/diskN` regardless of the result. Run `coop start <instance>` and verify SSH works only if the final check was clean and returned exit status `0`.

Keep the backup until the guest boots and its files are checked. If `hdiutil` cannot attach the disk, stop. If a later step fails, detach any attached disk before stopping; never boot or retry the instance while its disk remains attached to the host.

## Linux / Firecracker

The Firecracker backend runs [Firecracker microVMs](https://firecracker-microvm.github.io/) with KVM hardware virtualization. Each instance is a lightweight VM with its own rootfs and Firecracker process. An `open` instance also has a TAP-backed virtio NIC; an [isolated instance](firecracker-network-modes.md) has neither.

### Prerequisites

- **KVM access**: `/dev/kvm` must exist and be readable/writable by the current user. Setup checks this and offers to fix permissions via `setfacl` or by adding the user to the `kvm` group.
- **x86_64 or arm64 architecture**: The Firecracker backend supports both. x86_64 is the primary test target; arm64 builds are produced but less exercised.
- **curl and host utilities**: Firecracker setup uses root-owned executables from `/usr/bin`, `/usr/sbin`, `/bin`, `/sbin`, `/usr/local/bin`, `/usr/local/sbin`, and the NixOS system profile or sudo wrapper directories under `/run`. It checks the complete Coop-selected bootstrap family before setup changes storage, and checks the image-build family after any package installation but before downloading artifacts. A missing or rejected tool stops setup with its role and a repair hint. Setup does not search the invoking `PATH`. Starting a VM requires a running systemd system manager version 252 or newer plus trusted `systemd-run`, `systemctl`, `setfacl`, `mount`, and `umount` executables; there is no direct-launch fallback. Coop checks the manager version before creating or changing an instance. Older releases lack a qualified contract for coop's JSON unit listing and transient service behavior; upgrade the host before starting a Firecracker VM. The KVM integration matrix runs on Ubuntu 24.04 and 26.04; other hosts remain unverified.
- **System packages**: Setup checks trusted `setfacl`, `unsquashfs`, and `mkfs.ext4` paths, plus resolved `ssh`, `scp`, and `rsync` clients. It also requires trusted `install` and `mv` tools to publish the managed binary pair. If tools are absent, it offers to install their Debian/Ubuntu packages (`acl`, `squashfs-tools`, `e2fsprogs`, `openssh-client`, and `rsync`) using a trusted system `apt-get`. It checks ownership and writability of `/etc/apt` and files reached through apt configuration includes before automatic installation. Non-FHS OpenSSH/rsync installations can be selected with `[ssh.host_tools]`; see [configuration](configuration.md#ssh-section). If trusted `apt-get` is unavailable, install the packages with your host's package manager, then rerun `coop setup`. The guest remains Ubuntu regardless of the host distribution.
- **Network control-plane tools**: `sudo`, `ip`, `bridge`, `iptables`, and
  `sysctl` use validated absolute system paths. Non-FHS hosts can provide exact
  per-tool paths under `[network.host_tools]`; see
  [configuration](configuration.md#exact-network-host-tool-paths).

### Setup process

`coop setup` prepares three artifacts:

1. **Firecracker and jailer**: Setup downloads the pinned production v1.18.0 release, checks the architecture-specific archive digest, extracts both binaries, and publishes them together under `/var/lib/coop/firecracker/v1.18.0/`. That directory and its ancestors must be root-owned and not writable by unprivileged users. Setup and launch verify both installed files against pinned digests. The system service runs the matching jailer in the foreground. The jailer drops the VMM to a distinct unprivileged UID/GID and confines it to a fresh chroot and mount namespace.
2. **Guest kernel**: Setup verifies the size and SHA-256 of every kernel download before installation and rechecks an existing `~/.coop/vmlinux`. If verification fails, move that file aside and rerun `coop setup`. An existing file at a different `vm.kernel_path` is a trusted custom kernel. VM launch does not repeat the setup check.
3. **Template rootfs**: Built by verifying the Firecracker CI Ubuntu squashfs against its pinned size and SHA-256 before privileged extraction, creating an ext4 image at the configured template size, and running an install script inside a chroot. The script installs Docker, GitHub CLI, the selected coding agents, and profile packages. It configures the guest user with SSH keys and sets up systemd-networkd plus a socket-activated AF_VSOCK listener that forwards to loopback SSH. Newly created instances persist `[vm].firecracker_control`; `vsock` is opt-in, while existing and untagged instances retain `legacy_tcp`. Image metadata records whether the listener is present, so selecting or restoring an older image in vsock mode fails before disk or instance state is changed and tells the user to rebuild it. Because committed disks contain guest-authored state, Firecracker commit repairs and verifies a staging disk before publishing fresh capability metadata. Both setup and commit mark publication incomplete before replacing the live disk; the marker prevents consumers from using mismatched disk and metadata. Plain `coop setup --image X` refuses an image with this marker. Retry an interrupted commit from its source instance with `coop commit --image X --force`, or explicitly rebuild an interrupted base image with `coop setup --image X --rebuild`. A Firecracker image with metadata lacking the vsock listener capability needs explicit `--rebuild` even if its recipe hashes differ. Rebuilding a committed checkpoint discards its contents.

All three steps are idempotent. Setup reuses a verified managed binary pair and does not overwrite an incomplete or modified root-owned release directory. If that directory fails verification, stop VMs using it, have an administrator remove that release directory, and rerun `coop setup`. An interrupted publication leaves a staging directory that a later setup removes after its timeout window; it does not replace a published pair. When coop pins a newer release, setup installs a separate versioned directory. Existing running VMs keep their executable, and stopped instance disks and image metadata are unchanged. Rolling back coop reuses the older installed pair if it still verifies. A custom or legacy `firecracker_bin` override must be removed before setup or launch. Older user-data-directory copies are no longer launched.

### Firecracker guest artifact pins

Setup uses `vmlinux-6.1.155` and `ubuntu-24.04.squashfs` from
`https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/v1.15/<arch>/`.
The CI directory is pinned separately from the VMM. If an object disappears
or changes, setup cannot fetch a verified replacement. Retry transient errors
and report persistent failures so maintainers can review the pins.

Every Monday at 06:23 UTC, [Update Firecracker pins](../.github/workflows/update-firecracker.yml)
checks both architectures and opens or refreshes one draft PR when pins change.
Maintainers can also dispatch it on `main`. Run `python3 scripts/update-firecracker.py`
with Python 3.11+ and authenticated `gh` to preview a proposal without editing files.

- A stable release must have been published at least seven full days ago.
  Both archives must have been uploaded and last updated by the same cutoff.
  The updater checks each archive against GitHub's SHA-256 and hashes the
  Firecracker and jailer files in memory without running them.
- The kernel and squashfs must each be at least seven days old on both
  architectures. The updater chooses the newest eligible release directory
  with a common pair of filenames and checks S3 modification times again on
  download. If CI lags the VMM, the two versions can advance separately.
- The updater refuses downgrades and stops if a selected file at a currently
  pinned location has different bytes. Investigate such changes independently.
  The age rule applies to update proposals. Setup uses the compiled pins.

Before merging, verify the proposed hashes against trusted upstream evidence
or independently retained copies. Check the [kernel workarounds](platform-notes.md)
and the guest configuration script against the proposed kernel and rootfs.
Run `cargo test --lib guest_artifact_live_downloads -- --ignored` to check the
four guest downloads. On a clean Linux host, run setup with two fresh image
names sharing one data directory to exercise cold and warm caches. Test boot
and upgrade from the previous release. A pin change alone does not trigger a
template rebuild.

### How instances work

Creating an instance (`coop up`) follows this sequence:

1. Copies the template rootfs to the instance directory using `cp --reflink=auto` for copy-on-write on supported filesystems.
2. Mounts the copy and patches the guest network config with the instance's unique IP address, plus `/etc/hostname` and the matching `/etc/hosts` alias so the guest can resolve its own name.
3. If a larger disk was requested, records durable pending growth and extends the rootfs image. After boot and authenticated SSH readiness, the guest runs `resize2fs` before provisioning.
4. Writes a Firecracker JSON config specifying the kernel, rootfs drive, vCPU/memory allocation, vsock device, and either the open-mode network interface or an empty interface list.
5. In `open` mode, creates and attaches a TAP device to the bridge (see TAP networking below). Isolated mode skips all per-instance host networking setup.
6. Verifies the installed root-owned Firecracker/jailer pair, reserves a
   distinct UID/GID in a root-owned registry, and stages a fresh jail under
   `/var/lib/coop/j/`. Coop copies the kernel and a jail-relative JSON config
   into the jail, pins the checked instance disk before granting the VMM UID
   access, and assigns the open-mode TAP to that UID. The system service binds
   the pinned disk inode into the
   jail and runs the matching jailer in the foreground. The jailer drops
   privileges and executes Firecracker with `--no-api` and its production
   seccomp filters. No new Firecracker process receives `CAP_NET_ADMIN`.
   Systemd owns the service identity and process group; coop verifies the main
   PID, cgroup, UID/GID, effective and bounding capabilities, seccomp mode, and jail root
   before treating a new launch as running.
   Firecracker logs and guest serial output go to journald through a rate-limited
   systemd stream. Users with access to the host's system journal can read guest
   serial output, which may contain secrets; the previous live log stayed in
   the owner's private instance directory. `coop logs` reads the active unit's
   journal; stopped cleanup saves at most 16 MiB of recent output in the
   instance directory, available through `coop logs NAME` after a failed boot.
   A stopped guest cannot block jail removal by changing its writable log placeholder;
   cleanup reads the system journal and revokes disk access even if that
   placeholder has been replaced.
7. Records the systemd main PID for compatibility and waits for SSH to become reachable.
8. If `--mount` was specified, rsyncs the host directory into the guest. This
   is a one-time copy, not a live mount. Use `coop push` to update the guest;
   use `coop pull --dir <new-directory>` to retrieve guest changes for review.
A running legacy root VMM, whether directly launched or already supervised,
remains manageable until it stops. Its next start atomically publishes
`firecracker.runtime.json` version 1 before using the jailer. An interrupted
publication leaves either the absent legacy marker or the complete jailed
marker, and retry always uses the jailer. Stopped instances retain the same
disk inode, image lineage, settings, and sidecars; the disk is bound into a
new jail rather than copied. A failed start or guest boot timeout retains that
disk. Unknown runtime versions stop startup before launch. In-place downgrade
is unsupported: older coop releases may ignore this marker and launch
Firecracker directly as root. Stop VMs and back up their complete instance
directories before any manual export to an older release.
If systemd cannot confirm a service's process state, coop
leaves the jail, PID, sockets, TAP, and disk for inspection instead of treating
the VM as stopped. Confirmed-dead jail generations are removed on stop, restart,
or destroy. The service unit name appears in `coop status` while a managed VMM
is running.

The code uses a typestate pattern (`Configured` then `Running`) to enforce valid lifecycle transitions at compile time.

Stopping a VM requests a guest reboot over SSH and waits up to ten seconds for
Firecracker to exit. If a managed VMM remains active, coop asks systemd to stop
its service and waits for the service cgroup to empty. A legacy direct-launch
VMM instead falls back to `SIGTERM`, then `SIGKILL`.

### TAP networking (`open` mode)

Each open Firecracker instance gets a dedicated TAP device (`tap0`, `tap1`, ...) derived from its instance index. [Isolated mode](firecracker-network-modes.md) boots without a NIC or TAP and retains control through vsock-backed SSH.

The network is configured as follows:

- A Linux bridge (`br0`) is created if it does not already exist, with the configured host IP (default `172.16.0.1/24`).
- IP forwarding is enabled via `sysctl`.
- iptables NAT masquerade and forwarding rules route guest traffic through the host's default network interface. The interface is auto-detected from the default route, or set explicitly via `network.host_iface` in the config.
- A `FORWARD -i br0 -o br0 -j DROP` rule is inserted at the head of the chain. If an existing rule has lost that precedence, startup fails until the host firewall configuration places it first.
- Each instance's TAP device is created, attached to the bridge, marked as an isolated bridge port, and brought up.
- Guest IPs are assigned statically: `172.16.0.{index + 2}`. Instance 0 gets `172.16.0.2`.

**Open instances cannot reach each other by IP.** Two controls enforce that and both are required: the isolated bridge-port flag blocks the direct L2 path, and the `FORWARD` rule blocks the L3 path a guest could otherwise take by routing through the host's bridge address. Each open guest still reaches the host and the internet. The flag is read back after being set, so a host that cannot apply it fails the VM start rather than booting an unisolated guest; this needs Linux ≥ 4.18 and iproute2 ≥ 4.19.

Isolation is applied per start. Because the kernel drops a frame only when both ports are isolated, a VM still running from before the upgrade leaves the *whole bridge* unisolated until it is stopped and started — not just itself.

[`docs/trust-model.md`](trust-model.md) carries the full invariant and its known residuals (ARP/IP impersonation, IPv6, firewall reloads).

On teardown, any TAP left by a prior open boot is removed, including when the instance is now selected as isolated. If no TAP devices remain on the bridge, the bridge and all associated iptables rules are also removed.

### Network configuration

The `network` section in `config.toml` controls Firecracker networking:

| Field | Default | Description |
|---|---|---|
| `host_ip` | `172.16.0.1` | IP address assigned to the bridge on the host side |
| `subnet_mask` | `/24` | CIDR subnet mask for the bridge network |
| `host_iface` | `auto` | Host interface for NAT. `auto` detects the default route interface. Set explicitly if auto-detection fails. |

These settings are ignored on macOS. Lima handles its own networking. coop's generated Lima templates declare no `networks:` stanza, so each macOS guest gets its own user-mode NAT: instances are isolated from each other by construction there, with no shared bridge and nothing to enforce.

### Resize (disk, memory, vCPUs)

Resizing a Firecracker instance's disk records a durable growth intent, then extends the pinned rootfs image if needed. Coop boots the guest to verify that `/` is writable ext4 on `/dev/vda`, checks the guest block-device size, and runs `resize2fs` with a five-minute deadline after SSH authentication. The resize returns success only after guest growth and a `sync`; it stops the guest afterward if the instance began stopped and `--start` was omitted. A running instance is restarted with its recorded agent boot choice and saved forwards, without reinstalling guest files or running post-start hooks; older instances without a boot record skip agent bootstrap. A failure or unknown completion leaves the intent for retry. A same-size resize records the intent again. Shrinking is not supported. This path no longer runs an automatic offline `e2fsck`; successful online growth does not establish that the filesystem has no latent errors. See [offline diagnosis and repair](#offline-filesystem-diagnosis-and-repair-on-linux).

New Firecracker images record a verified guest resize capability after setup.
Committed images gain it only if the stopped staged copy has a real executable
`/usr/sbin/resize2fs`. Coop rejects creating a larger disk or reprovisioning
to a smaller replacement image without that capability before it swaps the
disk. The boot gate still checks the actual tool; image metadata does not prove
the filesystem is clean or that a later guest modification kept the tool.

#### Offline filesystem diagnosis and repair on Linux

A failed boot or online grow does not establish filesystem corruption. Inspect
`coop logs NAME` and the grow error first. A missing `resize2fs`, read-only root,
or unexpected root device needs its own fix. Do not run a filesystem checker on
an image attached to a running VM. The Firecracker rootfs is ext4 directly in
`rootfs.ext4`, without a partition table or loop device.

Host `e2fsck` parses guest-controlled ext4 metadata, sometimes as root. A
crafted image could exploit a parser vulnerability and compromise the host;
this procedure does not remove that exposure. An operator who wants the parser
inside a separate isolation boundary can attach a **copy** of the stopped
disk as an unmounted secondary drive in a clean, disposable Linux VM and run
`e2fsck` there. Coop does not currently attach secondary disks through its CLI,
so this is an operator-configured Firecracker or QEMU workflow, not a supported
one-command Coop repair.

For host-side diagnosis and repair, use a Linux host with `e2fsprogs` installed:

1. Stop the instance and confirm `coop status NAME` says stopped. Choose a
   backup location outside the instance directory with enough free space.
2. Acquire the same operation lock that Coop uses, then confirm the instance
   is still stopped. In a shell, replace `NAME` and `BACKUP` below. Keep this
   shell and its file descriptor open through the remaining steps.

   ```sh
   name=NAME
   disk="$HOME/.coop/instances/$name/rootfs.ext4"
   backup=BACKUP
   exec 9>"$HOME/.coop/instances/.$name.operation.lock"
   flock -x 9
   coop status "$name"
   test -f "$disk" && test ! -e "$backup"
   sudo cp --reflink=auto --sparse=always -p -- "$disk" "$backup"
   ```

   Verify the selected path is the intended instance disk and that the backup
   completed before proceeding. If the status is running or uncertain, stop.
3. Diagnose a private working copy, without modifying the original:

   ```sh
   working="$disk.repair"
   test ! -e "$working"
   sudo cp --reflink=auto --sparse=always -p -- "$disk" "$working"
   sudo e2fsck -fn "$working"
   echo "e2fsck status: $?"
   ```

   Exit status 0 found no errors. A nonzero status needs investigation; `-n`
   is diagnostic only. If repair is appropriate, run `sudo e2fsck -fp
   "$working"`, record its exit status, and stop on bit 4 (uncorrected errors)
   or bit 8 and above (operational failure). Bits 1 and 2 mean corrections and
   a requested reboot. Do not use `-y` for unattended repair.
   `-f` forces a full check even when the superblock says the filesystem is
   clean; a latent inode inconsistency can otherwise be skipped.
4. Run `sudo e2fsck -fn "$working"` again and require exit status 0 before
   promoting. With the lock still held and the VM still stopped, run
   `sudo mv -f -- "$working" "$disk"`. This rename is atomic because the
   working copy is in the instance directory. Release the lock with `exec
   9>&-`, then run `coop start NAME`. Keep the backup until the guest boots and
   its files are checked. If any step fails, retain both copies for inspection.

Memory and vCPU changes edit the `machine-config` block of the instance's per-instance JSON (`vm_config.json`), written atomically so a crash mid-write leaves the prior values intact. This JSON is authoritative: on every restart `configure()` regenerates the infra fields (kernel path, boot args, drive, network) from the global config so they roll forward, but preserves the on-disk `mem_size_mib`/`vcpu_count` rather than resetting them to the global `[vm]` defaults. Those defaults therefore only seed *new* instances. For a stopped machine-only resize without `--start`, Firecracker records the values without booting; they take effect on the next start. A running instance is restarted to apply them.

### Resource ownership

The current Firecracker backend uses `sudo` for several operations:

- Starting the root jailer in a systemd service; it drops the VMM to a distinct
  unprivileged identity before Firecracker exec
- Stopping the service and its process group after guest shutdown
- Creating and manipulating TAP devices and bridge interfaces
- Managing iptables rules
- Rootfs operations during setup (chroot, mount, filesystem tools)
- Staging and removing root-owned jail directories; destroying instance data

For setup and rootfs operations that prompt for a sudo password, run coop as a
foreground terminal job. In a background terminal job or without a controlling
terminal, coop requests noninteractive sudo. An operation that needs a password
fails promptly without trying to read from the terminal. Best-effort storage
repair may then warn and skip the unavailable entry.

The managed binary pair remains in `/var/lib/coop/firecracker/v1.18.0/` after
`coop destroy --all` or `coop uninstall`, because it may be shared by other
users or installations. An administrator can remove it after all users have
stopped VMs that depend on it. Uninstall removes legacy copies from the user's
data directory; it does not remove an arbitrary `firecracker_bin` override.

## Cross-compilation

coop supports cross-compiling from macOS to Linux for the Firecracker backend.
The project includes Cargo linker configuration for both release targets:
`x86_64-unknown-linux-musl` uses `x86_64-linux-musl-gcc`, and
`aarch64-unknown-linux-musl` uses `aarch64-linux-musl-gcc`. The matching cross
compiler must be installed and available on `PATH`; see
[`RELEASING.md`](../RELEASING.md) for the target-scoped compiler and linker
variables used by the release preflight.

The integration test runner (`tests/run-integration.sh --remote`) automates this workflow: it cross-compiles a release build, copies the binary to the remote Linux host via scp, and runs the test suite there.

## Feature parity

Both backends support the same core CLI commands and guest capabilities, with
the intentional setup and mount differences listed below:

| Capability | Lima (macOS) | Firecracker (Linux) |
|---|---|---|
| `coop setup` | Builds golden image via builder VM | Installs binary + kernel, builds rootfs via chroot |
| Explicit `setup --extra-packages` / `--post-install` | Refused | Consumed by provisioning and image staleness checks |
| `coop up` | Creates or reconnects/restarts a project VM; `--profile` builds/starts a derived image | Copies rootfs, configures the selected open-TAP or isolated-no-NIC mode, starts Firecracker; `--profile` builds/starts a derived image |
| `coop start` | Restarts a stopped Lima VM | Restarts a stopped Firecracker VM |
| `coop stop` | `limactl stop` | Guest reboot over persisted SSH transport, then stop the systemd service and its cgroup; legacy direct processes retain the SIGTERM/SIGKILL fallback |
| `coop destroy` | `limactl delete --force` | Kill process, remove any prior TAP, delete instance dir |
| `coop status` | Queries `limactl list --json` | Queries systemd service and main PID (or legacy PID), then the guest via SSH |
| `coop logs` | Reads Lima's `serial.log` while running | Reads the active Firecracker unit's journal or a stopped VM's saved snapshot; legacy VMs use their log file |
| `coop shell` | SSH to localhost on Lima-assigned port | SSH over the instance's persisted control mode: guest IP for `legacy_tcp`, Firecracker vsock ProxyCommand for `vsock` |
| `coop resize` | Disk: truncates Lima disk and updates `lima.yaml` `disk:`. Mem/vCPU: edits `lima.yaml`, validated via start | Disk: extends rootfs image and grows ext4 during a guest boot. Mem/vCPU: edits per-instance JSON. Preserves running state unless `--start` is given |
| Resource monitoring | SSH query to guest | SSH query to guest |
| Docker in guest | Works (full kernel) | Works (with iptables-legacy workaround) |
| `--mount` host mounts | Live virtiofs (changes visible immediately) | One-time rsync sync (use `push`/`pull` to re-sync) |
| Needs sudo | No | Yes (VM start, stop, networking, rootfs ops) |
