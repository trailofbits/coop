# Running Multiple Instances

coop runs multiple VM instances simultaneously. Each instance gets its own name, disk, network identity, and lifecycle.

## Named vs. auto-named instances

Every instance has a name. By default, `coop up` derives it from the project directory. You can provide one explicitly with `--name`.

```
# Project-derived instance
coop up ./my-project

# Explicit instance name
coop up ./my-project --name my-project
```

Named instances pay off when you have several running at once. The name appears in `coop list` / `coop status` output and targets commands at a specific instance.

### Several instances for one project

`coop up` normally reuses the instance already recorded for a project directory (or `--git-repo` URL). Add `--new-instance` to create another one alongside it — useful for running two agents against the same source tree. It requires `--name`, since the project-derived name is already taken.

```
coop up ./my-project                                  # first instance
coop up ./my-project --new-instance --name worker-2   # sibling instance
```

Each sibling is an independent instance with its own disk and workspace copy; the project directory is not shared state between them unless you use `--mount`.

Once a directory has more than one instance, `coop up ./my-project` can no longer pick one for you: it reports the ambiguity and lists the names. Address the instances by name from then on — `coop start worker-2`, `coop shell worker-2` — or destroy the extra one.

### Name validation rules

Instance names must satisfy all of the following:

- 1 to 58 ASCII bytes long
- Starts and ends with a letter or digit
- Contains only `a-z`, `A-Z`, `0-9`, and single internal `-` separators

The `coop-` Lima VM and guest hostname prefixes preserve the separator rule.
Both derived names are at most 63 bytes long.
Workspace and repository basenames are normalized to the public-name form.
Automatic names use at most 55 bytes before a collision suffix, and may be
shortened further when the host's VM socket path leaves less room. A suffix
such as `-2` uses part of the full 58-byte budget.
An explicit name that fits the grammar but exceeds the current host's socket
path budget is rejected before the instance is saved. Shorten `LIMA_HOME` on
macOS or the coop data directory on Linux to make more room.

Names that violate these rules are rejected when provided or loaded. Saved
instances with older names containing underscores, adjacent or terminal
hyphens, or more than 58 bytes are not migrated automatically. Use the previous
coop version to recover or destroy those instances before upgrading.

## Addressing instances

With one running VM and several stopped VMs, bare `coop shell` connects to
the running VM. With two running VMs, give the name, for example
`coop shell my-project`. Bare `coop start` similarly selects the only stopped
VM. Commands such as `coop destroy` and `coop editor --web` select from all
registered instances. Browser editing then requires the selected VM to be
running. See [instance name resolution](commands.md#instance-name-resolution).

## Checking status

### Just the names

`coop list` groups instances by state and shows the selected network mode. It checks local backend state without probing over SSH.

```
$ coop list
Running
NAME             NETWORK
my-project       n/a

Stopped
NAME             NETWORK
another-project  n/a
```

### All instances

`coop status` shows running instances first, followed by stopped instances.
Each group is sorted alphabetically by name. If a VM's status check fails,
[`coop status`](commands.md#status) still shows the other VMs, reports
the failure on stderr, and exits nonzero.

```
$ coop status
lima · 1 running · 1 stopped

Running
NAME        IMAGE    LOAD (1M)  MEM  DISK
my-project  default       0.42  50%   25%

Stopped
NAME             IMAGE
another-project  default
```

On Firecracker, both tables include the selected network mode. A dash in a
running instance's resource columns indicates that usage is unavailable.

### Single instance

Pass a name to get detailed information for one instance:

```
$ coop status my-project
```

The output format depends on the backend. It includes the full resource breakdown: load average, memory used/total in MiB, disk used/total in MiB.

## Per-instance image selection

Each instance can use a different golden image. Build images with `coop setup --image <name>`, then select one when creating the project instance:

```
coop setup --image python --profile python
coop setup --image node --profile node

coop up ./py-work --image python
coop up ./js-work --image node
```

Omitting `--image` selects the image named `default`.

## Per-instance disk sizing

### At creation time

`--disk` sets the instance disk size in GiB:

```
coop up ./big-project --disk 100
```

The instance disk grows from the template size when the requested size is larger.

### After creation

`coop resize` changes the disk size, memory, or vCPU count of an instance:

```
# Absolute disk size
coop resize --size 150
coop resize my-project --size 150

# Relative disk size (grow by 20 GiB)
coop resize my-project --size +20

# Memory and/or vCPUs (combine with disk if you like)
coop resize my-project --mem 8192 --vcpus 4

# Apply and boot in one step
coop resize my-project --mem 4096 --start
```

Coop stops a running instance for the resize and restarts it afterward. A
stopped instance stays stopped unless `--start` is provided. On Firecracker,
disk growth uses a temporary guest boot even when the instance began stopped.
Memory and vCPU changes persist in the instance's backend config (authoritative
over the global `[vm]` defaults, which only apply to new instances) and take
effect on the next boot if the instance remains stopped.

## Independent lifecycle

Each instance is fully independent. Start, stop, and destroy instances without affecting others:

```
coop up ./frontend --name frontend
coop up ./backend --name backend
coop stop frontend        # backend keeps running
coop destroy frontend     # backend unaffected
```

To destroy all instances and shared resources (images, kernel, SSH keys) at once:

```
coop destroy --all
```

## Instance directory structure

All instance data lives under `~/.coop/instances/<name>/`. Each instance directory contains:

| File | Purpose |
|------|---------|
| `instance.json` | Instance metadata (name, index, image, persisted Firecracker control mode) |
| `rootfs.ext4` | Instance root filesystem (Firecracker) |
| `firecracker.pid` | PID of the running Firecracker process |
| `firecracker.socket` | Legacy Firecracker API socket (only for VMs started by older versions) |
| `firecracker.log` | Active jail marker; a bounded recent journal copy after stop (legacy VMs retain their file log) |
| `firecracker.runtime.json` | Versioned jailed-launch selection, atomically published on the first stopped start with this version of coop |
| `vm_config.json` | Firecracker VM configuration |
| `workspace.json` | Workspace sync state (host path, guest path, source) |
| `vsock.sock` | Bind mount of the pinned Firecracker base vsock socket inode in the current jail generation |

Older stopped Firecracker VMs can retain root-owned API and base vsock socket
entries after their PID file is removed. Coop checks systemd service state and
both sockets with a privileged, nonblocking connection probe. For jailed VMs,
the instance's socket mount pins the active jail generation's socket inode.
Coop removes stale socket entries on the next start or stopped-VM
cleanup only when neither socket is listening. A live listener, a non-socket
entry, or an uncertain probe blocks the operation. In that case, inspect the
path from the error with `sudo lsof -nP <socket-path>` and verify and stop any
process holding it before retrying.

On Lima, the directory structure differs because Lima manages its own VM state. `instance.json` and `workspace.json` are always present regardless of backend.

Older `instance.json` files without a Firecracker control field load as
`legacy_tcp` and are not rewritten merely by being read. The configured mode
applies only when a new instance is allocated; changing the global setting
does not migrate existing instances. An ordinary metadata update may materialize
the explicit legacy tag while preserving the instance's behavior.

## Concurrent access and file locking

When allocating a new instance, coop acquires an exclusive file lock (`flock`) on the instances directory. This prevents two concurrent `coop up` invocations from claiming the same index or name. The lock is held only during index allocation and released automatically when the operation completes.

## Index allocation

Each instance is assigned a numeric index (0 through 252) that derives its network identity: guest IP address, TAP device name, MAC address, and vsock CID. Allocation starts from the highest existing index plus one. When the ceiling is reached, it wraps around to fill gaps at the low end. The 253-instance limit comes from the available IP range in the `172.16.0.0/24` subnet (addresses 2 through 254, excluding network, host, and broadcast).
