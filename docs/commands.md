# Command Reference

coop creates isolated VM environments for running Claude Code, Codex, and Grok Build. It runs Firecracker microVMs on Linux and Lima VMs on macOS, selecting the backend automatically based on platform.

Configured [`guest_files`](configuration.md#guest-files) are copied before agent
bootstrap when you create or restart a VM, including `restore --reprovision` and
`--no-agents`. Reconnecting to an already-running VM does not refresh them.

[Creation hooks](configuration.md#creation-hooks) run after the workspace is
ready. A failed hook retains the VM and blocks agent launch. Use `shell` or
`exec` to debug, then retry `up` on the running VM or `start` after stopping it.
Completed creation hooks are skipped on ordinary restarts. `restore` resets
progress; `restore --reprovision` also copies the workspace before rerunning the
saved recipe.

## Global Flags

| Flag | Description |
|------|-------------|
| `--config <path>` | Place before the subcommand. Path to config file (default: `~/.coop/config.toml`) |
| `-v`, `--verbose` | Increase log verbosity. Once for debug, twice for trace. |
| `--version` | Print version and exit. |

## Instance Name Resolution

Commands that operate on a running VM, including `shell`, `exec`, and the
agent launchers, select it automatically when exactly one VM is running.
`start` selects the only stopped VM. Commands such as `stop`, `destroy`,
and `resize` select from all registered instances. Pass a name when the
selection is ambiguous. Bare `list` and [`status`](#status) check all discovered instances.

## Commands

### `up`

Ensure an environment exists and is running for a project directory.

```
coop up [DIR] [FLAGS]
```

`DIR` defaults to the current directory. coop canonicalizes it and uses it as
the project identity for instance naming, GitHub PAT
lookup, and `coop up DIR` instance matching. If a matching instance is already
running, `up` reports success without creating another VM. If a matching
instance is stopped, `up` restarts it. If no matching instance exists, `up`
creates one. Pass `--new-instance` with `--name` to skip the lookup and create
a second, separately named instance for the same directory or `--git-repo`
URL. That leaves the project with two matching instances, so later `coop up`
runs report the ambiguity instead of choosing one — address the instances by
name (`coop start <name>`, `coop shell <name>`) from then on.

`up` uses the selected directory without a confirmation prompt. Check your
current directory before running bare `coop up`; use a project directory rather
than your home directory or `/`.

By default, `up` copies/syncs the project into `/workspace`. Pass `--mount`
to use the mount transport for the project at `/workspace` instead. On
macOS/Lima this is a live virtiofs mount; on Linux/Firecracker it is a
one-time sync. `--copy` is accepted as an explicit spelling of the default.
On Lima, a writable project or extra mount is refused if it contains the
effective config file, coop data and secret state, or Lima control state.
The check also applies to saved mounts on later starts. Narrow the mount or
relocate the protected host state before retrying; inspect state and rotate
credentials if a previous live mount already exposed it.
Use `--git-repo <url>` instead of `DIR` to clone a remote repository into
`/workspace` inside the guest. URLs containing credential userinfo, query strings,
fragments, or control characters are rejected before VM creation (the usual
`ssh://git@...` form remains accepted); use a VM
PAT binding or an explicit `auto`/`env` mode for credentials.

| Flag | Description |
|------|-------------|
| `DIR` | Project directory (default: current directory) |
| `--name <name>` | Instance name to use when creating the project environment |
| `--new-instance` | Create a separate instance even when the project already has one (requires `--name`) |
| `--copy` | Copy/sync `DIR` into `/workspace` (default) |
| `--mount` | Mount `DIR` at `/workspace` instead of using `--copy` |
| `--extra-mount <spec>` | Additional host directory to mount into the guest (`HOST_PATH[:GUEST_PATH]`, repeatable; specify a guest path other than `/workspace` when using `--copy`) |
| `--git-repo <url>` | Clone a git repository into `/workspace` instead of copying a local project directory |
| `--vcpus <N>` | Number of vCPUs when creating a new instance |
| `--mem <MiB>` | Memory in MiB when creating a new instance |
| `--disk <GiB>` | Instance disk size when creating a new instance |
| `--no-agents` | Skip injecting Claude Code, Codex, and Grok Build credentials/config into the VM |
| `--no-github` | Use `github = "off"` for this invocation and suppress the PAT setup prompt. See [scope and limitations](configuration.md#github-auth). |
| `--pat-entry owner/name` | On a newly created VM, bind this existing PAT entry before first boot and any `--git-repo` clone. Requires `github.mode = "pat"`; useful for headless private clones. |
| `--image <name>` | Named image to use when creating a new instance (default: `default`) |
| `--profile <list>` | Build or reuse a profile-derived image when creating a new instance, named from the sorted profiles (for example `node-python`) |
| `--exclude-git` | Skip `.git/` when copying/syncing local directories; does not strip `.git` from a `--git-repo` clone |
| `--no-prompt` | Suppress the interactive VM PAT binding prompt; an existing binding remains active. |
| `--forward-port <spec>` | Forward a guest port to the host (`GUEST[:HOST]`, repeatable) |
| `--post-start <cmd>` | Shell command to run inside the guest after boot and workspace/mount provisioning |
| `--env KEY=VALUE` | Literal env var to set in the guest (repeatable) |

```
coop up .
coop up ~/code/my-project --mount
coop up . --profile python,node
coop up . --copy --forward-port 3000
coop up . --extra-mount ~/data:/data
coop up --git-repo https://github.com/trailofbits/coop.git
```

Creation options such as `--vcpus`, `--mem`, `--disk`, `--image`,
`--profile`, `--extra-mount`, `--git-repo`, and `--exclude-git` apply only
when `up` creates a new instance. `coop up --profile <list>`
derives an image name from the sorted profile list, runs the same stale-image
check as `coop setup`, and builds or rebuilds that image if needed.
**A rebuild replaces any checkpoint with the same name.** Keep
[checkpoint names distinct from profile names](images-and-profiles.md#build-on-demand-from-up).
Use `coop setup --image <name> --profile ...` followed by
`coop up --image <name>` to choose a separate name.

To grow the disk or change memory or vCPUs on a stopped instance,
use [`coop resize`](#resize). A different project transport or set of extra
mounts requires a new instance. Runtime startup options such as
`--forward-port`, `--post-start`, and `--env` can be used when `up` creates or
restarts an instance; if the matching instance is already running, stop it
first so those options can take effect.

For an empty guest workspace without copying a project, create a dedicated
empty host directory and use it as the `up` project directory:

```
mkdir -p ~/coop-scratch-1
coop up ~/coop-scratch-1 --name scratch-1
coop codex scratch-1
```

`up` records the directory as the instance's project identity and copies its
contents into `/workspace`; it does not create a VM with no project association.
Use a new empty directory and name for each separate scratch VM. Reusing the
same directory makes `up` reconnect to or restart its existing VM. Avoid
pointing `up` at your home directory or `/` merely to create a scratch VM.

Devcontainer files are ordinary workspace data; coop does not discover,
translate, or execute them. Use coop profiles, `--env`, `--forward-port`,
mounts, and `--post-start` explicitly. On first boot, `--post-start` runs after
agent bootstrap, workspace/mount provisioning, and creation hooks, so commands
can use copied, cloned, and mounted project files.

Upgrading does not rewrite existing images or VMs. Delete affected images with
`coop images --delete <image>`, then recreate them with `coop setup --image
<image>` and only the profiles, packages, and guest-user options you intend to
retain. This removes previously installed OCI Features and unwanted profile or
guest-user choices. Destroy and recreate existing instances to remove saved
guest environment and port-forward state, devcontainer-derived CPU, memory,
disk settings, and old mounts. This is especially important on macOS, where a
mount already recorded in a Lima VM remains a live writable host share when
that VM restarts. Reprovisioning replaces the guest disk but does not remove
the Lima VM's persisted mount configuration.

### `init`

Generate a starter config file at `~/.coop/config.toml`.

```
coop init
```

No additional flags.

### `setup`

Run this once after installing coop. It checks prerequisites, installs the backend runtime, fetches a kernel, and builds a template root filesystem.

```
coop setup [FLAGS]
```

| Flag | Description |
|------|-------------|
| `-y`, `--yes` | Explicitly approve setup confirmation prompts. Required when a prompted Linux/Firecracker setup action runs non-interactively. |
| `--vcpus <N>` | Number of vCPUs (overrides config) |
| `--mem <MiB>` | Memory in MiB (overrides config) |
| `--rebuild` | Force rebuild of template rootfs |
| `--agent <agent>` | Install `claude`, `codex`, or `grok` in the image (repeatable). New images default to all three; an existing image keeps its recorded set when omitted. Changing the set requires `--rebuild`. |
| `--profile <list>` | Comma-separated install profiles: `python`, `node`, `c`, `fuzz`, `rust`, `go` |
| `--extra-packages <list>` | Comma-separated extra apt packages to install (Linux/Firecracker only; Lima refuses this option) |
| `--post-install <path>` | Path to a post-install script to run in the chroot (Linux/Firecracker only; Lima refuses this option) |
| `--template-size <GiB>` | Template rootfs size in GiB (default: 8) |
| `--image <name>` | Named image to build (default: `default`) |
| `--guest-user <name>` | Guest username to bake into the image (default: `ubuntu`). |
| `--builder-timeout <duration>` | Duration to wait for setup image build commands before timing out. Accepts seconds by default, or `s`, `m`, and `h` suffixes. |

Setup confirmations default to no. Empty input, end-of-file, and non-terminal
stdin decline the action; pass `--yes` for an intentional non-interactive run.

```
coop setup -y --profile python,node --template-size 12
coop setup --image ml-dev --profile python --extra-packages libopenblas-dev
```

The second example is Linux/Firecracker only.

### `start`

Restart a stopped VM.

```
coop start [NAME] [FLAGS]
```

`start` normally restarts existing stopped instances. Use `coop up [DIR]` to
create or reconnect to a project environment. Without `NAME`, `start` restarts
the only stopped instance if exactly one exists; with multiple stopped
instances, pass the instance name.
On Linux, the first start after upgrading a stopped legacy Firecracker instance
records the jailed launch version without replacing its disk. An unsupported
runtime version blocks startup and retains the disk for inspection.

| Flag | Description |
|------|-------------|
| `NAME` | Stopped instance name (optional only when exactly one stopped instance exists) |
| `--workspace <dir>` | Restart the stopped instance associated with this project path |
| `--no-agents` | Skip injecting Claude Code, Codex, and Grok Build credentials/config into the VM |
| `--no-github` | Use `github = "off"` for this invocation and suppress the PAT setup prompt. See [scope and limitations](configuration.md#github-auth). |
| `--forward-port <spec>` | Forward a guest port to the host (`GUEST[:HOST]`, repeatable). Lives for the lifetime of the VM; torn down on `coop stop`. |
| `--no-prompt` | Suppress the interactive VM PAT binding prompt; an existing binding remains active. |
| `--post-start <cmd>` | Shell command to run inside the guest after boot. Overrides the `post_start` field in `config.toml`. Failure is logged but does not fail the start. |
| `--env KEY=VALUE` | Literal env var to set in the guest (repeatable). Overrides `guest_env` config entries and any forwarded values with the same name. |

```
coop start
coop start my-project
coop start my-project --no-agents
coop start my-project --no-github
coop start --env RUST_LOG=info --env MY_FLAG=1
coop start --forward-port 3000 --forward-port 8080:18080
```

`--no-claude` is accepted as a deprecated alias for `--no-agents` and will be removed in a future release. Using it prints a deprecation warning.

### `shell`

Open an interactive shell in the VM, or run a single command non-interactively.

```
coop shell [NAME] [FLAGS] [-- COMMAND...]
```

| Flag | Description |
|------|-------------|
| `NAME` | Instance name (required if multiple instances exist) |
| `-- COMMAND...` | Command to run non-interactively (no PTY allocated) |

Without a trailing command, `shell` drops you into an interactive shell at
`/workspace`. With a trailing command, it executes the command, forwards coop's
stdin to it, and returns its exit code. This makes normal pipelines work, for
example `printf 'input' | coop shell my-project -- cat`. Other non-interactive
coop subprocesses receive closed stdin unless their command contract explicitly
documents a stream.

```
coop shell
coop shell my-project
coop shell my-project -- cat /etc/os-release
```

### `claude`

Launch Claude Code inside the VM. The guest's `~/.claude/settings.json` (written during VM startup) sets `defaultMode: bypassPermissions` and `skipDangerousModePermissionPrompt: true`, so Claude Code runs without permission prompts — the VM itself is the isolation boundary. Use `--ask` to override the guest default for that session (coop passes `--permission-mode default`).

On a terminal, coop reports `working` while the session runs and `done`, `error`, or `idle` when it exits using the [Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status). Internal approval prompts are not reported.

```
coop claude [NAME] [FLAGS] [ARGS...]
```

| Flag | Description |
|------|-------------|
| `NAME` | Instance name (required if multiple instances exist) |
| `--ask` | Prompt for permissions instead of skipping them |
| `ARGS...` | Extra arguments passed through to `claude` |

When passing `ARGS...`, specify `NAME` before `--`.

```
coop claude
coop claude my-project --ask
coop claude my-project -- --model sonnet
coop claude my-project -- agents
```

To open Claude Code's Agent View, run `coop claude` and press Left Arrow. With
a running instance name, `coop claude NAME -- agents` opens it directly. See
[Managing background agents](claude-integration.md#managing-background-agents)
for reconnecting and terminal recovery.

### `codex`

Launch Codex inside the VM. By default coop passes `--dangerously-bypass-approvals-and-sandbox`, so Codex runs without its sandbox or approval prompts — parity with `coop claude`. The VM is the isolation boundary, and Codex's own Linux sandbox does not work in the guest (no functioning bubblewrap), so leaving it enabled makes every shell command Codex runs fail. Use `--ask` to keep Codex's sandbox and approval prompts for that session. With `[codex] auth = "chatgpt"`, `coop codex` launches through the guest keyring wrapper. The `login` and `logout` subcommands are always launched without the bypass flag: they never start an agent session, so there is nothing to sandbox.

Terminal status reports follow the same session lifecycle as `coop claude`.

```
coop codex [NAME] [FLAGS] [ARGS...]
```

| Flag | Description |
|------|-------------|
| `NAME` | Instance name (required if multiple instances exist) |
| `--ask` | Keep Codex's sandbox and approval prompts instead of bypassing them |
| `ARGS...` | Extra arguments passed through to `codex` |

```
coop codex
coop codex my-project --ask
coop codex my-project -- --model gpt-5
coop codex my-project -- login --device-auth
```

### `grok`

Launch Grok Build inside the VM. By default coop passes `--always-approve`,
`--trust`, and `--cwd /workspace`. The VM is the isolation boundary, so Grok
Build's own permission prompts add no protection. `--trust` records
`/workspace` as a trusted folder so project `.grok/` hooks and Model Context
Protocol servers load without a first-run question. Use `--ask` to restore
permission prompts for that session (coop passes `--permission-mode default`,
which overrides the guest `ui.permission_mode = "always-approve"`). The
`login` and `logout` subcommands are launched without `--always-approve`.
In open mode, host `~/.grok/auth.json` is copied into the guest on boot when
`config_dir` is enabled and set to owner-only (`0600`). Isolated mode makes no
new auth-file copy and does not remove a copy retained from an earlier open
boot. If there is no host file, sign in with `coop grok -- login --device-auth`.

Terminal status reports follow the same session lifecycle as `coop claude`.

```
coop grok [NAME] [FLAGS] [ARGS...]
```

| Flag | Description |
|------|-------------|
| `NAME` | Instance name (required if multiple instances exist) |
| `--ask` | Prompt for permissions instead of skipping them |
| `ARGS...` | Extra arguments passed through to `grok` |

```
coop grok
coop grok my-project --ask
coop grok my-project -- --model grok-4.6
coop grok my-project -- login --device-auth
```

### `exec`

Run a command in the VM and print its output. No PTY is allocated and stdin is not forwarded; use `shell` for interactive work.

The command and its arguments must follow `--` so they are not mistaken for the instance name.

```
coop exec [NAME] -- COMMAND...
```

| Flag | Description |
|------|-------------|
| `NAME` | Instance name (required if multiple instances exist) |
| `COMMAND...` | Command and arguments to run after `--` (required) |

```
coop exec -- uname -a
coop exec my-project -- docker ps
```

### `stop`

Gracefully stop a running VM. The instance disk is preserved. Use `start` to relaunch or `destroy` to remove it.

On Linux, coop requests a guest reboot over SSH. Firecracker exits when the
guest finishes shutting down. coop allows 10 seconds for this request and exit,
then stops the systemd service and its cgroup. A legacy direct-launch VM retains
the SIGTERM/SIGKILL fallback. A guest that cannot shut down within the grace
period can lose recent writes during forced termination. If process death
cannot be confirmed, coop retains the service evidence, PID file, socket, and
TAP so you can inspect and retry.

```
coop stop [NAME]
```

| Flag | Description |
|------|-------------|
| `NAME` | Instance name (required if multiple instances exist) |

```
coop stop
coop stop my-project
```

### `destroy`

Stop the VM and remove its resources: disk, config, SSH entries, and any stopped
Firecracker jail generations and per-instance VMM identity. Templates and the
kernel are preserved unless you pass `--all`.

```
coop destroy [NAME]
coop destroy --all
```

| Flag | Description |
|------|-------------|
| `NAME` | Instance name (required if multiple instances exist) |
| `--all` | Remove all instances, templates, kernel, legacy data-directory Firecracker copies, and SSH keys; retain the shared root-owned managed pair |

```
coop destroy my-project
coop destroy --all
```

### `list`

Print running instances first, followed by stopped instances, with names sorted alphabetically within each section. Each row shows the name and selected network mode (`open`/`isolated` for Firecracker, `n/a` for Lima). The command checks local backend state without probing over SSH. Use `status` for resource usage or per-instance detail.

```
coop list
```

| Flag | Description |
|------|-------------|
| `--json` | Emit a JSON array (`[{ "name", "state", "network" }, …]`) sorted by name. The `network` value is `open`/`isolated` for Firecracker and `null` for Lima. |

### `status`

Print instance status. Without a name, shows the backend and groups instances into running and stopped tables, alphabetized by name within each group. Both tables show the image and, on Firecracker, the selected network mode. The running table also shows 1-minute load average and memory and disk usage. With a name, prints detailed status for that instance.

```
coop status [NAME]
```

| Flag | Description |
|------|-------------|
| `NAME` | Instance name (shows all if omitted) |
| `--json` | Emit machine-readable JSON instead of the text output |

```
coop status
coop status my-project
```

If a discovered VM's status cannot be read, `coop status` still reports the other VMs,
names each failed VM on stderr, and exits nonzero. The totals and JSON array
include only successful results. If every VM fails, stdout is empty in text
mode and `[]` in JSON mode. Check the exit status before treating the report
as a complete inventory. A failed shared inventory query still stops the
command. An unavailable usage measurement alone does not omit a running VM.
Discovery still skips corrupt `instance.json` files with a warning.

With `--json`, a bare `coop status` emits a JSON array and `coop status NAME`
emits a single object. Each carries the common fields — `name`, `state`
(`running`/`stopped`), `image`, `agents`, `restore_pending`,
`disk_growth_pending`, `model_apply_pending`, `backend`
(`firecracker`/`lima`), `network`
(`open`/`isolated` for Firecracker or `null` for Lima), and `usage` (raw MiB /
load, or `null` when stopped or the query fails). The rich
single-instance text report (guest IP, PID, SSH port, …) is text-only. JSON goes
to stdout; tracing stays on stderr, so `coop status --json | jq` stays clean.

`agents` is the set recorded when this VM's disk was copied or restored.
`restore_pending` identifies an interrupted disk replacement or reprovision;
retry `coop restore VM --image IMAGE --reprovision` to complete it before
starting or connecting to the VM. If a reprovisioned VM is running with disk
growth pending, `coop shell VM` opens a recovery shell without forwarding host
credentials or guest environment variables.
`disk_growth_pending` means Firecracker guest ext4 growth was requested and has
not completed; a successful start clears it. It is always false on Lima.
`model_apply_pending` means a live model change did not finish; restart the VM
normally to reapply it before launching an agent. `coop shell` and `coop exec`
remain available for diagnosis when only a model change is pending.

```
$ coop status my-project --json
{
  "name": "my-project",
  "state": "running",
  "image": "default",
  "agents": ["claude", "codex", "grok"],
  "restore_pending": null,
  "disk_growth_pending": false,
  "model_apply_pending": false,
  "backend": "firecracker",
  "network": "isolated",
  "usage": { "load_1m": 0.12, "mem_used_mib": 512, "mem_total_mib": 2048,
             "disk_used_mib": 8192, "disk_total_mib": 20480 }
}
```

### `agent update`

Update the coding agents (Claude Code, Codex, and Grok Build) installed inside
a running VM to their latest versions, without rebuilding the golden image. The
agents are installed "latest at build time" during `coop setup`, so they can go
stale in long-running VMs and in new VMs created from an old image. To refresh
the image itself instead, rebuild it with `coop setup --rebuild`.

```
coop agent update [NAME] [--agent <agent>]...
```

| Argument / Flag | Description |
|-----------------|-------------|
| `NAME` | Instance name (required if multiple instances exist) |
| `--agent <agent>` | Agent to update: `claude`, `codex`, or `grok` (repeatable) |

With no `--agent` selector, every agent included in the VM image is updated.
Repeat `--agent` to update more than one agent. An explicit agent absent from
the image is rejected. The VM must be running. The command starts the requested
updates immediately without a confirmation prompt.

`coop agent update --agent codex` re-runs OpenAI's native installer as the guest
user, including when migrating an older direct-binary installation. The full
package stays in the user's home directory, with `/usr/local/bin/codex` linked
to `~/.local/bin/codex` and `/usr/local/bin/codex-code-mode-host` linked to the
same native release. The guest user can also run `codex update` directly
without sudo.
Claude Code and Grok Build support automatic updates, depending on their
settings and whether they run. `coop agent update --agent claude` /
`--agent grok` run `claude update` / `grok update` now, synchronously.

```
coop agent update                                      # every agent in the image, resolved instance
coop agent update my-project                           # every agent in the image, instance "my-project"
coop agent update --agent codex                        # Codex only
coop agent update --agent claude --agent grok          # Claude Code and Grok Build
```

### `agent status`

Report each selected agent's installed version and, for Codex, the latest
release on GitHub. This command changes nothing. For Claude Code and Grok
Build, it does not check the latest version or whether automatic updates ran.

```
coop agent status [NAME] [--agent <agent>]...
```

| Argument / Flag | Description |
|-----------------|-------------|
| `NAME` | Instance name (required if multiple instances exist) |
| `--agent <agent>` | Agent to report: `claude`, `codex`, or `grok` (repeatable) |

With no `--agent` selector, every agent included in the VM image is reported.
An explicit agent absent from the image is rejected. The VM must be running.

```
$ coop agent status my-project
Claude Code  1.2.3            latest version not checked
Codex        0.4.1 → 0.5.0    update available — run: coop agent update --agent codex
Grok Build   1.0.24           latest version not checked
```

### `model`

Show or switch a VM's model backend between cloud (Anthropic / OpenAI) and a
host-side local model server. The selection is per-instance and persists across
restarts. Switching rewrites the guest agent config; it never rebuilds or
restarts the VM.

```
coop model [NAME] [local|remote]
```

| Argument | Description |
|----------|-------------|
| `NAME` | Instance name (required if multiple instances exist) |
| `local` | Route this VM's agents at a host-side local model server |
| `remote` | Restore cloud defaults (Anthropic / OpenAI) |

With no subcommand, `model` prints the current mode and the endpoint each
installed Claude or Codex tool resolves to:

```
$ coop model my-project
Instance: my-project
Mode:     local
Claude   local — qwen2.5-coder:32b @ http://172.16.0.1:11434
Codex    cloud (no local endpoint configured)
```

`coop model NAME local` switches the VM to local mode. Each tool routes locally
only if it resolves an endpoint — from `[claude.local_model]` /
`[codex.local_model]` in `config.toml`, or from one saved earlier. For any tool
that has neither, and only in an interactive terminal, coop prompts for a host
URL, model name, and optional auth token, then saves that endpoint for the
instance. (A non-interactive run declines the prompt.) If no tool ends up with
an endpoint, the command fails. Claude and Codex are independent: you can put
one on a local model and leave the other on cloud. A Grok-only image has no
local-model integration, so `model local` reports how to use a Claude or Codex
image instead.

Interactive input is bounded: model names accept up to 1 KiB, URLs up to 8
KiB, and tokens up to 64 KiB. Token input is not echoed. The endpoint workflow
requires a terminal because its confirmation, URL, and model prompts are
interactive.

`coop model NAME remote` switches back to cloud defaults for installed tools. Saved
endpoints are kept, so a later `local` does not re-prompt.

Switching never requires a VM restart — coop rewrites the guest config live over
SSH when the VM is running, or saves it to apply on the next start. An
already-running `claude`/`codex` reads its config at launch, so relaunch the
agent (for example `coop claude NAME`) to pick up the change.
If a live apply fails or the VM stops mid-apply, `coop model` and `coop status`
report a pending change. Restart normally to reapply it before launching an
agent. `coop shell` and `coop exec` remain available for diagnosis.

```
coop model
coop model my-project
coop model my-project local
coop model my-project remote
```

See the [`local_model`](configuration.md#local-model-routing) configuration
reference and the local-model sections of
[docs/claude-integration.md](claude-integration.md) and
[docs/codex-integration.md](codex-integration.md) for the resolution and
materialization details.

### `network`

Show or change a Firecracker VM's persistent network-device policy.

```text
coop network [NAME] [open|isolated] [--restart] [--no-agents]
```

With no mode, the command prints the selected mode and current run state.
The instance name may be omitted only for this query form when it resolves
unambiguously; mode changes require an explicit instance name.
Changing a stopped VM persists the target for its next start. A running VM
refuses the change unless `--restart` is present; that flag stops the VM,
persists the target, and starts it again. `--no-agents` requires `--restart` and
permits a control-only isolated boot without credential proxies. Switching to
`open` warns that every guest process receives general network access.

`isolated` requires persisted vsock control and a compatible image. It creates
no Firecracker NIC or TAP and never falls back to TCP/open networking. Lima
reports changes as unsupported. See
[Firecracker network modes](firecracker-network-modes.md) for guarantees,
supported agent paths, maintenance, persistence, and limitations.

### `logs`

Show the VM serial console output. On Linux, a stopped Firecracker VM can
show its saved recent log with `coop logs NAME`; use this after a failed boot
without restarting the VM. `--follow` requires a running VM.

```
coop logs [NAME] [FLAGS]
```

| Flag | Description |
|------|-------------|
| `NAME` | Instance name (required if multiple instances exist) |
| `-f`, `--follow` | Follow log output (like `tail -f`) |

```
coop logs
coop logs my-project -f
```

### `push`

Copy a local directory into the running VM at the recorded guest path (usually
`/workspace`). Defaults to the host path recorded when the instance was created
with `coop up`.

```
coop push [NAME] [FLAGS]
```

| Flag | Description |
|------|-------------|
| `NAME` | Instance name (required if multiple instances exist) |
| `--dir <dir>` | Local directory to push (defaults to the workspace host path) |
| `--force` | Overwrite guest changes without confirmation |
| `--exclude-git` | Skip the `.git/` directory in this transfer |

Without `--force`, push refuses to transfer if the guest Git status check fails
or reports changes.

```
coop push
coop push my-project --dir ./src --force
```

### `pull`

Copy the VM's recorded guest path to a local directory. Defaults to the host path
recorded when the instance was created with `coop up`. Pulled files are
controlled by the untrusted guest and may be malicious. Review them before
executing them or interpreting them with Git, editors, build tools, shells, or
other host applications.

```
coop pull [NAME] [FLAGS]
```

| Flag | Description |
|------|-------------|
| `NAME` | Instance name (required if multiple instances exist) |
| `--dir <dir>` | Local directory to pull into (defaults to the workspace host path) |
| `--force` | Allow a nonempty destination and overwrite matching files; does not make pulled content trusted |

```
coop pull --dir ./local-copy
coop pull my-project --dir ./other-review-copy
```

Without `--force`, pull accepts only a missing or empty destination. coop does
not run host Git to decide whether an existing destination is clean. The
best-effort `.git` filters are not a guarantee that the result contains no Git
administration aliases, and pull does not sanitize repositories created by an
older vulnerable release.

### `editor`

Open VS Code or Zed connected to the guest VM over SSH, or use `--web` to run
a browser editor inside the VM.

```
coop editor [NAME] [--project PATH] [--editor code|zed] [--clean]
coop editor [NAME] --web [--project PATH] [--port PORT]
```

| Flag | Description |
|------|-------------|
| `NAME` | Instance name (required if multiple instances exist) |
| `--project <path>` | Absolute guest path to open in either mode (default: `/workspace`) |
| `--editor <code\|zed>` | Host editor to launch. Omitted: try VS Code first, then Zed. |
| `--clean` | Remove the SSH config entry for this instance and exit |
| `--web` | Run code-server inside the VM; conflicts with `--editor` and `--clean` |
| `--port <port>` | Host loopback port for browser editing; requires `--web` (default: select a free port) |

```
coop editor
coop editor my-project --project /workspace/subdir
coop editor my-project --editor code
coop editor my-project --editor zed
coop editor my-project --clean
coop editor my-project --web
coop editor my-project --web --project /workspace/subdir --port 8080
```

#### Browser mode

Choose a running VM; code-server installs inside it on first use. Open the URL
printed in your terminal, then enter the displayed password to sign in.

Use this mode to reduce host exposure when editing an untrusted guest: the editor,
extensions, and terminals run inside the VM, while your host renders the editor
in a browser. The browser still processes guest-controlled content. See
[editor security](editor.md#editor-integration) for the comparison with host editors.

`--project` selects an existing guest directory, defaulting to `/workspace`.

During first use, coop reports installation and download progress. Failures
identify download, archive verification, systemd launch, or code-server startup
when the guest supplies a status. SSH transport failures report the last
observed stage. The guest `~/.local/share/coop-web-editor/editor.log` is relevant
only after code-server launch has been acknowledged.

Keep the terminal running while you edit. A second invocation joins the same
session and can open a different `--project` in that session. Ctrl+C in either
terminal stops the editor and its terminals while keeping the VM running.
Settings and extensions persist in the guest. Browser mode does not install a
host SSH config entry.

### `ssh-config`

Install a `coop-<name>` alias into `~/.ssh/config` so plain `ssh`, `scp`, and
`rsync` reach the guest without remembering its host, port, user, or key. This
is the same SSH config block `coop editor` writes in host-editor mode, without launching an
editor.

```
coop ssh-config [NAME] [--clean]
```

| Flag | Description |
|------|-------------|
| `NAME` | Instance name (required if multiple instances exist) |
| `--clean` | Remove the SSH config entry for this instance and exit |

```
coop ssh-config
coop ssh-config my-project
ssh coop-my-project
scp ./file coop-my-project:/workspace/
rsync -az ./dir/ coop-my-project:/workspace/dir/
coop ssh-config my-project --clean
```

The alias is created only when you run `coop ssh-config` (or `coop editor`
without `--web`).
`coop stop` keeps the block. On the next start, coop refreshes the alias
using the current connection details, including Lima’s forwarded SSH port.
`coop destroy` removes the block.

The block sets `StrictHostKeyChecking no` and `UserKnownHostsFile /dev/null`,
so `ssh coop-*` connections skip host-key verification. It also sets
`IdentityAgent none` and `ForwardAgent no`. Coop's internal SSH, SCP, and rsync
transports enforce these settings on the command line. For generated `coop-*`
aliases, OpenSSH uses the first value from matching configuration entries, so
an earlier global or `Host *` setting can override them; check the effective
values with `ssh -G coop-<name>`. Host-key verification is disabled because
these VMs regenerate their host keys, which would otherwise cause mismatch
warnings.

Use `ssh-config` for ad-hoc copies of arbitrary paths. To sync the tracked
workspace directory in bulk, use [`push`](#push) / [`pull`](#pull) instead.

### `images`

List or delete golden images. Without flags, prints every image with its installed agents, profiles, creation date, and size.

```
coop images [FLAGS]
```

| Flag | Description |
|------|-------------|
| `--delete <name>` | Delete a named image |
| `--json` | Emit a JSON array instead of the text table |

```
coop images
coop images --delete old-image
```

With `--json`, each element is `{ "name", "agents", "profiles", "created", "size_bytes" }`.
If image metadata is unreadable, `agents` is `null` rather than a guessed set.
Absence is modelled honestly: `profiles` is `[]` (not `"none"`), `created` is
`null` (not `"unknown"`), and `size_bytes` is the raw byte count (the text path's
`"8.0 GiB"` is presentation only).

### `resize`

Change an instance's disk size, memory, or vCPU count. If it is running, Coop
stops it for the change and restarts it. At least one of `--size`, `--mem`, or `--vcpus` is required;
they can be combined in a single command.

```
coop resize [NAME] [--size <SIZE>] [--mem <MIB>] [--vcpus <N>] [--start]
```

| Flag | Description |
|------|-------------|
| `NAME` | Instance name (required if multiple instances exist) |
| `--size <size>` | New disk size in GiB. Absolute: `150`, `150G`, or `150GiB`. Relative: `+20`, `+20G`, or `+20GiB`. |
| `--mem <mib>` | New memory in MiB (minimum 128). |
| `--vcpus <n>` | New vCPU count (> 0). |
| `--start` | Leave the instance running after applying the change, even if it started stopped. |

Absolute disk values set the disk to that exact size; a `+` prefix adds to the
current size rounded up to whole GiB. For example, `+1` on a 1 GiB + 4 KiB
image targets 3 GiB. An absolute `1GiB` target for that image is rejected as
a shrink, and the error includes both binary-unit context and exact bytes.
See the [size-unit convention](configuration.md#size-units) for all accepted
suffixes and the JSON unit contract. Memory and vCPU changes are written to
the instance's backend config (the Firecracker per-instance JSON or the Lima
`lima.yaml`). That config is authoritative: the value survives restarts and is
reported by `coop status`.
The global `[vm]` settings in `config.toml` only seed these values for *new*
instances.

On Firecracker, disk resize records pending ext4 growth, extends the disk
image, and boots the guest to grow the filesystem before reporting success.
If the instance was stopped and `--start` was omitted, Coop stops it again after
growth. If it was running, Coop restores its saved forwards and preserves
whether its last boot included agent bootstrap. Resize does not reinstall
configured guest files or run post-start hooks. Older running instances without
a recorded boot choice restart without agent bootstrap.
Retry an interrupted grow with the same absolute `--size` after stopping a VM
left running by a failed grow. `coop status` reports pending growth, including
in JSON. New
images include `e2fsprogs`. Coop refuses a larger new instance or a reprovision
that must regrow a replacement disk when the image lacks a verified resize
capability; rebuild the base image or boot a separate instance at the image's
own size, install `e2fsprogs`, and commit it as a new image. For an existing
instance without `resize2fs`, install the package in its running recovery
shell before retrying. A grow failure is not by
itself evidence of filesystem corruption. See the [Firecracker repair guide](backends.md#offline-filesystem-diagnosis-and-repair-on-linux)
for offline diagnosis after inspecting `coop logs`.

By default the instance returns to its original running or stopped state.
Pass `--start` to leave it running. Memory and vCPU changes to a stopped
instance without `--start` take effect on the next boot. For a change to an
initially stopped instance, if the backend's start fails while the VM is
confirmed stopped, Coop restores the previous memory and vCPU configuration.
A start can also report an error after the VM begins running; in that case
Coop keeps the new configuration so it matches the running VM. A failed
restart of an initially running instance can leave its new settings recorded
even if the VM stops. Inspect the instance before retrying.

For a disk-only resize, a failed grow leaves the disk change and pending
intent in place. The VM may already be running; inspect its status before retrying.

Combining `--size` with `--mem`/`--vcpus` applies the disk change first, then the
machine-resource change; the two are separate artifacts and are not applied
transactionally, so if the second step fails the disk image has already changed
and ext4 growth may still be pending.

```
coop resize my-project --size 150G
coop resize --size +20
coop resize my-project --mem 8192 --vcpus 4
coop resize my-project --mem 4096 --start
```

### `commit`

Save a stopped instance's filesystem as a reusable image, like `docker container commit`. The committed image is an ordinary coop image: `coop images` lists it and `coop up --image <name>` launches new instances from it. The instance must be stopped first so the filesystem is consistent.
On Firecracker, pending disk growth blocks commit until a successful start
completes it.

Choose a checkpoint name you will not use for `setup` or profile builds.
The `--force` check applies to `commit`. It does not prevent a later
`coop up --profile` from rebuilding a stale image with the same name.

```
coop commit [NAME] --image <name> [FLAGS]
```

| Flag | Description |
|------|-------------|
| `NAME` | Instance name (required if multiple instances exist) |
| `--image <name>` | Name of the image to create (required) |
| `--force` | Overwrite an existing image with the same name |

```
coop stop my-project
coop commit my-project --image my-project-baseline
coop up . --image my-project-baseline --name fork
```

### `restore`

Roll a stopped instance back to an image's filesystem in place. The instance keeps its name, index, IP, and workspace association — only the disk is replaced and its recorded image is updated. Run `coop start` afterwards to bring it back up.

This pairs with `commit` for a known-good checkpoint before a risky run:

```
coop stop my-project
coop commit my-project --image safe-point   # checkpoint
coop start my-project
# ... a bypass-permissions agent run trashes the environment ...
coop stop my-project
coop restore my-project --image safe-point   # back to the checkpoint, same VM
coop start my-project
```

```
coop restore [NAME] [--image <name>] [--reprovision] [-y] [--no-agents] [--no-prompt]
```

| Flag | Description |
|------|-------------|
| `NAME` | Instance name (required if multiple instances exist) |
| `--image <name>` | Image to restore from. Required on its own; with `--reprovision` it defaults to the image the instance already records |
| `--reprovision` | Provision the new disk as a first boot and leave the instance running (see below) |
| `-y`, `--yes` | Skip the `--reprovision` confirmation prompt (required when stdin is not a TTY). Requires `--reprovision` |
| `--no-agents` | Skip injecting Claude Code, Codex, and Grok Build credentials/config into the VM. Requires `--reprovision` |
| `--no-prompt` | Suppress the interactive VM PAT binding prompt. Requires `--reprovision`. |

Unlike `destroy` + `up --image`, `restore` keeps the same instance identity (name, index, IP) instead of allocating a new one. The disk is reset to the image's size, so restoring an image built before a `coop resize` returns the instance to the smaller size.

#### `--reprovision`

The `coop start` in the checkpoint recipe above deliberately does *not* re-sync `/workspace` or reinstall plugins: a checkpoint image already carries both, and overwriting them would defeat the rollback. Restoring a **base** image is the other case — nothing on that disk to preserve — so a plain `coop start` there leaves an empty `/workspace` and no plugins.

`--reprovision` is that case. Unlike a plain `restore`, which requires a stopped instance, it also accepts a running one and stops it itself. The disk is replaced as usual, and the guest is then provisioned as a **first boot**: the recorded workspace is re-synced, re-cloned or re-mounted, agents are re-bootstrapped, and plugins, marketplaces and MCP servers are reinstalled. The instance is left **running** rather than stopped, so no follow-up `coop start` is needed.

It is also the way to start an instance over without re-typing every flag it was created with — the inverse of "destroy it and remember what I passed":

```
coop restore my-project --reprovision                  # confirm, then reset to the recorded image
coop restore my-project --reprovision -y               # no prompt (required in scripts)
coop restore my-project --reprovision --image rust-24  # reset onto a different image
```

Kept across the wipe, because coop persists them host-side:

| Setting | Where it lives |
|---------|----------------|
| Name, index, guest IP | `instance.json` |
| Image | `instance.json` (updated when `--image` is given) |
| Disk size | exact byte length read before the swap; if the replacement is smaller, it is re-grown to the previous size rounded up to GiB |
| vCPUs and memory | backend VM config, which the swap does not touch |
| Workspace association (copy, git clone, or mount) | `workspace.json` |
| Port forwards | `forwards.json` |
| Guest env | `guest_env.json` |
| Creation recipe and deferred startup | `creation.json`; disk replacement resets progress |
| Model mode and proxy settings | `model.json` / `proxy.json` |
| Credentials saved in the host secret store | unchanged; guest forwarding depends on the configured auth mode |

A failed disk replacement preserves completed creation-hook progress when the original
disk is proven unchanged.

**Not replayed**, because coop does not persist them:

- Extra `--extra-mount` directories. Only the *primary* workspace source is recorded in `workspace.json`, so coop replays none of them. What that costs depends on the backend: on Firecracker, where a mount is a one-time sync into the rootfs, the data goes with the disk and the guest path comes back empty; on Lima the mount is declared in the backend's own `lima.yaml`, which the disk swap does not touch, so it may be served again after the reboot — coop does not guarantee it either way. There is no way to re-add a mount to an existing instance — `--extra-mount` is creation-only, and `coop push` writes to the recorded workspace path — so recovering one means `coop destroy` and a fresh `coop up`.
- `--exclude-git`. A workspace originally pushed without `.git/` is re-synced with it.
- An invocation-level `--post-start` command when no creation hook was selected.
  When a creation hook was selected, its saved startup command runs after the
  reset hook completes. Ordinary boots use the current `post_start` selection.

Before replacing the disk, coop checks that the image exists, the state files
parse, the recorded workspace directory is still there, and host ports for
forwards are available. A failure during disk replacement, bootstrap, or
workspace setup leaves the instance in place with a partly provisioned guest.
Re-running the command replaces the disk again and restarts provisioning; save
any guest-only work before retrying. Once the workspace is ready, a failed
creation hook leaves `shell` and `exec` available for repair. Retry the saved
hook with `coop up` on the running VM only when it uniquely matches the saved
project and transport: use the recorded directory with `--mount` if it was
mounted, or the recorded URL with `--git-repo` if it was cloned. If multiple VMs
share that project, `up` rejects the match even with `--name`; use
`coop stop <name>` followed by `coop start <name>` to retry the named VM.

Compared with the neighbouring commands:

| Command | Disk | Instance identity | Workspace / plugins | Left |
|---------|------|-------------------|---------------------|------|
| `destroy` + `up` | fresh | **new** name, index, IP | re-synced; every flag re-typed | running |
| `restore` + `start` | replaced | kept | left as the image had them | running |
| `restore --reprovision` | replaced | kept | re-synced, plugins reinstalled | running |

### `profiles`

List or inspect available profiles. With no subcommand, lists every profile (builtin and custom).

```
coop profiles [SUBCOMMAND]
```

| Subcommand | Description |
|------------|-------------|
| `list` | List builtin and custom profiles with a one-line summary each (default) |
| `show <name>` | Print the full definition of a profile: apt packages, pre/post-install scripts, marketplaces, plugins |

```
coop profiles
coop profiles list
coop profiles list --json
coop profiles show rust
```

`list` groups builtin and custom profiles separately. `show` resolves the name against custom profiles first, then builtins, and prints `(custom)` or `(builtin)` next to the name.

`coop profiles list --json` emits `{ "builtin": [...], "custom": [...] }`, each entry `{ "name", "summary" }`.

### `update`

Replace the running coop binary with a release from `github.com/trailofbits/coop`. Downloads the tarball matching the current host triple, verifies its SHA-256 against the release's `SHA256SUMS`, and (when `gh` is installed) verifies the GitHub build-provenance attestation before swapping the binary atomically.
Official builds fetch metadata for the compiled `trailofbits/coop` repository
from GitHub and validate the selected tag plus the exact repository, tag, and
filename identity of the archive, checksum file, and optional attestation bundle
before downloading any asset. The update source is not runtime-configurable.
Attestation verification requires `.github/workflows/release.yml` at the selected
release tag and rejects attestations generated on self-hosted runners. The same
policy applies to the release bundle and GitHub API fallback.

No authentication is required. When [`gh`](https://cli.github.com/) is authenticated against `github.com` or `GITHUB_TOKEN` is set, `coop update` uses it, which helps avoid GitHub API rate limits.

```
coop update [FLAGS]
```

| Flag | Description |
|------|-------------|
| `--check` | Report whether a newer release exists. Do not download or install. |
| `--force` | Reinstall even if the current binary is already at the target version. |
| `--version <VERSION>` | Install a specific release tag (e.g. `v0.3.2` or `0.3.2`). |
| `-y`, `--yes` | Skip the interactive confirmation prompt. |

If coop is installed in a protected directory (e.g. `/usr/local/bin`), run with `sudo`. Dev builds (built from an untagged or dirty tree) refuse to self-update; use `install.sh` to replace them.

Homebrew builds refuse `coop update`, including `--check`. Use
`brew upgrade trailofbits/coop/coop` instead.

```
coop update --check
coop update
coop update --yes
coop update --version v0.3.2
coop update --force
```

See also the [`updates` section](configuration.md#updates-section) of the configuration reference for the background-notification settings.

### `uninstall`

Remove the coop binary and, optionally, its data directories (`~/.coop` and the update-check state). Refuses to remove the binary when it lives under `target/debug/` or `target/release/` so `cargo run -- uninstall` does not delete your build artifact.

On Linux, removing data also reaps each instance's stopped Firecracker jail and
VMM identity. Uninstall leaves the shared root-owned Firecracker/jailer pair
under `/var/lib/coop/firecracker/v1.18.0/`. An administrator can remove that
release directory once no user has a VM depending on it.

```
coop uninstall [FLAGS]
```

| Flag | Description |
|------|-------------|
| `-y`, `--yes` | Skip interactive confirmation prompts. Removes data unless `--keep-data` is set. |
| `--keep-data` | Remove only the binary; preserve `~/.coop` and the update-check state. Conflicts with `--purge`. |
| `--purge` | Also remove `~/.coop` and the update-check state without prompting. Conflicts with `--keep-data`. Pairs with `--yes` for CI. |

An unreadable or malformed config, or a missing custom `--config` path, blocks data removal. Repair the config or use `--keep-data` to uninstall the binary.

Without `--yes`, the command prints a summary (binary path, data directory, instance and image counts) and asks for confirmation. A second prompt asks whether to also remove the data directory unless `--keep-data` or `--purge` is set. Non-interactive runs require `--yes`.

Homebrew binaries are refused before any data or SSH configuration is changed,
including with `--yes`, `--purge`, or `--keep-data`. Use `brew uninstall coop`.
This preserves VM data and configuration; stop VMs before removing the package.
If you intend to delete the VMs, run `coop destroy --all` with your usual
configuration before uninstalling.

Nix-store binaries are refused before any data or SSH configuration is changed,
including with `--yes` or `--purge`. Use `nix profile remove coop` for a profile
installation, or remove the package from your NixOS/Home Manager configuration
and rebuild. Package removal preserves data; follow the explicit
[Nix data-cleanup procedure](getting-started.md#removing-a-nix-installation)
before removing the package if you want to delete that data too.

For a standalone binary in a protected directory (e.g. `/usr/local/bin`), run with
`sudo`. A config file outside the data directory is left in place and a note is
printed.

```
coop uninstall                       # interactive: prompts for binary and data
coop uninstall --yes                 # CI: remove binary and data, no prompts
coop uninstall --yes --keep-data     # CI: remove binary only
coop uninstall --yes --purge         # CI: remove binary and data, explicit
```

### `completions`

Print a dynamic shell completion script, including live instance, image, and profile names. Regenerate saved scripts after upgrading coop. See [docs/shell-completion.md](shell-completion.md) for full setup recipes per shell.

```
coop completions <SHELL>
```

| Argument | Description |
|----------|-------------|
| `SHELL` | Target shell: `bash`, `zsh`, `fish`, `powershell`, or `elvish` |

```
coop completions bash | sudo tee /etc/bash_completion.d/coop > /dev/null
coop completions bash > ~/.local/share/bash-completion/completions/coop
coop completions zsh > ~/.zfunc/_coop
coop completions fish > ~/.config/fish/completions/coop.fish
```

### `github`

Manage GitHub authentication. Specifically, the scoped fine-grained PAT (FGPAT) workflow that pairs `github = "pat"` mode with per-repo `[github.pat."owner/repo"]` entries in `config.toml`. See the [GitHub auth section](configuration.md#github-auth) of the configuration reference for the full data model.

```
coop github <subcommand>
```

| Subcommand | Effect |
|------------|--------|
| `assign-pat --vm NAME --repo owner/name` | Persist selection of an existing stored entry for this VM; `--repo` is the entry key, not its full permission scope. Works while stopped. |
| `unassign-pat --vm NAME` | Remove only the VM association; leave the shared credential intact. |
| `setup-pat [--repo owner/name]` | Run the wizard end-to-end: open the prefilled GitHub PAT-creation form, validate the pasted token against `api.github.com`, store it in a chosen secret manager (Keychain / Secret Service / 1Password / file), and write a `[github.pat."owner/repo"]` entry. The repo is auto-detected from `git remote get-url origin` when `--repo` is omitted. |
| `rotate-pat --repo owner/name` | Re-run the wizard for an existing entry (FGPATs expire — max 1 year). |
| `status [--vm NAME] [--probe] [--json]` | List configured entries and their storage backend. By default the cmd-invocation is *not* resolved (so Keychain / 1Password prompts don't fire). Pass `--probe` to also resolve each entry and report whether the secret store still serves it. Pass `--json` for machine-readable output. |
| `forget-pat --repo owner/name` | Delete the stored secret from its backend and drop the `[github.pat."owner/repo"]` entry. Does **not** revoke the PAT on GitHub. |

If the suggested read/write permissions suit your needs, only select the repositories under **Repository access** before generating the token. Otherwise, restrict the permissions further. See the [prefilled fields and permissions](configuration.md#fine-grained-pat-github--pat).

Pasted tokens are read without terminal echo and are limited to 64 KiB.
Confirmation and storage-choice replies are limited to 64 bytes. Redirected
token input remains supported and receives the same bound.

```
coop github setup-pat --repo trailofbits/coop
coop github status
coop github status --probe
coop github status --json
coop github rotate-pat --repo trailofbits/coop
coop github forget-pat --repo trailofbits/coop
```

`coop github status --json` emits `{ "mode", "entries", "skip" }`. `mode` is
`off`/`auto`/`env`/`pat`; each entry is `{ "repo", "storage", "probe" }` with
`storage` a stable token (`macos_keychain`/`linux_secret_service`/`one_password`/
`file`, or `null` when unparseable) and `probe` (`ok`/`unexpected_format`/
`resolve_failed`, or `null` unless `--probe`). The token value is never emitted.

With `--vm NAME`, status includes `name`, `assigned_entry`, `effective_entry`,
`suggested_entry`, `suggestion_source`, `recorded_target`, `source`, and
`guidance`. `source` is `assignment`, `missing_assignment`, `corrupt`,
`selection_error`, `unbound`, `disabled`, `auto`, `env`, or `off`. A
`selection_error` retains the underlying failure, such as a managed token
override conflict, in `guidance`. `effective_entry` is the
entry coop would forward now; the suggestion never authorizes a token.
This replaces the older `repository` and `no_matching_entry` source values;
scripts should migrate to `effective_entry` and treat `unbound` as no PAT.
The configured entry list remains present. `--probe` tests retrieval, not
GitHub permissions. See [VM PAT assignments](configuration.md#assign-an-existing-pat-to-a-vm).

### `proxy`

Manage the host-side credential-injecting proxy. When a `[proxy.<provider>]`
upstream is configured, coop runs a `coop-proxy` process on the host for the
lifetime of each remote-mode VM: the guest is pointed at the proxy and holds
only a per-instance capability token, while the real credential stays on the host
and is injected onto outbound requests the guest never sees. Applies only in
remote model mode (`coop model <vm> remote`); local mode takes precedence. See
the [credential proxy guide](credential-proxy.md) and the
[`proxy` configuration reference](configuration.md#proxy-section) for the data
model.

Pasted proxy credentials are read without terminal echo and are limited to 64
KiB. Redirected credential-plus-storage-choice input remains supported; menu
replies are limited to 64 bytes.

| Subcommand | Effect |
|------------|--------|
| `setup [--anthropic] [--openai] [--vm <name>] [--api-key] [--codex-access-token]` | Store a provider credential in a secret backend and wire it into `[proxy.<provider>]` (the default) or a per-VM override. Anthropic is the default; `--api-key` stores an API key instead of a Claude setup token. `--openai` stores a Platform API key, or add `--codex-access-token` to validate and store a Codex workspace PAT (`at-...`) using workspace entitlements. `--codex-access-token` requires `--openai` and conflicts with `--api-key`. `--vm <name>` selects a per-VM override. |
| `status [--vm <name>]` | Show what each VM's agents resolve to (per-VM override → default → off), with credentials redacted. Pass `--vm <name>` for the effective resolution of a single VM instead of all. |

```
coop proxy setup
coop proxy setup --openai
coop proxy setup --openai --codex-access-token
coop proxy setup --vm my-project
coop proxy setup --api-key
coop proxy status
coop proxy status --vm my-project
```

### `validate`

Check the configuration file and prerequisites. Prints warnings and confirms the config loads correctly. With `--probe`, also exercises each `[github.pat]` entry against `api.github.com` to confirm the token is still live.

```
coop validate
coop validate --probe
```

| Flag | Description |
|------|-------------|
| `--probe` | For each `[github.pat]` entry, resolve the token and call `GET /user` on `api.github.com` to confirm it authenticates. Network-dependent; may trigger Keychain / 1Password prompts on macOS. |
