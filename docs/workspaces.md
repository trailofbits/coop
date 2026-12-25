# Workspace Sync

coop moves code between the host and guest VM. The normal way to get code in is `coop up`, with `push` and `pull` for ongoing sync.

## Getting Code into the VM

### Project environment (`coop up`)

```bash
coop up ./my-project
coop up ./my-project --mount
coop up --git-repo https://github.com/trailofbits/coop.git
```

`coop up` treats the directory as the project identity. Re-running the same
command finds the existing instance for that directory instead of allocating
another VM. The default transport is copy/sync into `/workspace`; `--mount`
uses mount transport for the project directory. On macOS/Lima this is live
filesystem sharing; on Linux/Firecracker it is a one-time sync. Use
`--extra-mount HOST:GUEST` for additional mounted data directories when
creating the project instance. Changing transport or extra mounts requires a new
instance. To grow an existing disk, stop the instance and run
`coop resize NAME --size +20` to add 20 GiB.

`coop up` in copy mode copies the project into `/workspace` inside the guest
using rsync over SSH, without deleting existing guest files. After a successful
transfer, coop persists the host-to-guest path mapping in `workspace.json` so
that later `push` and `pull` calls resolve paths automatically.

Workspace transfers require rsync on both the host and guest. Coop provisions
rsync in its guest images. If it has been removed from a guest, install it
again before copying, pushing, pulling, or syncing Firecracker mounts; coop
does not fall back to another transfer tool.

Workspace transfers do not preserve hard-link relationships. Source paths that
share an inode are copied as independent files.

`coop up --mount` mounts the project directory into the guest. Behavior differs
by backend:

- **Lima (macOS)**: Live virtiofs mount. Changes on host are visible in guest immediately and vice versa.
- **Firecracker (Linux)**: One-time rsync sync at boot. Not a live mount. Use
  `coop push` to update the guest, or `coop pull --dir <new-directory>` to
  retrieve guest changes for review.

Additional host data can be mounted at creation time with
`coop up --extra-mount HOST_PATH:GUEST_PATH`. In copy mode, extra mounts must
not target `/workspace`, because the copied project owns that path.

`coop up --git-repo <url>` clones the repository inside the guest at
`/workspace` and records the original URL in `workspace.json`. Because there
is no host workspace path for that source, later `push` and `pull` commands
need an explicit `--dir` if you want to sync files back to the host.

#### Mounting a git repository (live-mount caveat)

When a `--mount` source contains a `.git` entry and the backend is a live mount (Lima), git operations inside the guest can write absolute guest paths into the shared `.git/config`. Common triggers:

- `git worktree add` records `core.worktree = /workspace/...` in the worktree's config.
- `prek install` (and `git config core.hooksPath`) records `core.hooksPath = /workspace/.git/hooks`.

Because the mount is live, those entries appear on the host as well. After the VM exits, every host `git` invocation fails with `fatal: Invalid path '/workspace': No such file or directory`. The workaround is to remove the offending lines from `.git/config` (and `.git/worktrees/*/config`).

coop prints a warning at start time when a live-mount source is a git repo. To avoid the issue, do not run commands inside the guest that record absolute paths in `.git/config` — in particular, `git worktree add` and `prek install` (or any other tool that calls `git config core.hooksPath`).

Copy mode does not create a live filesystem share. Host-to-guest transfers
include `.git/`; guest-to-host pulls attempt to omit common `.git` paths but do
not promise to identify every filesystem alias. Treat the pulled directory as
untrusted even when the ordinary `.git` entry was not copied back.

### Manual via SSH

```bash
coop shell
# then use git clone, scp, or any other tool inside the guest
```

Manual transfers do not update the saved workspace mapping. If the VM has no
`workspace.json`, pass `--dir` to `push` or `pull` to select the host
directory. Both commands use `/workspace` on the guest in this case.

## State file: `workspace.json`

Creating a project VM with `coop up` writes a `workspace.json` in the instance directory:

| Field        | Description                                                    |
|-------------|----------------------------------------------------------------|
| `host_path`  | Absolute path on the host for local workspace and mount sources |
| `guest_path` | Path inside the guest VM (`/workspace` by default; the first mount's path for mount-only VMs) |
| `source`     | How the workspace was created: `workspace`, `mount`, or `git_repo` |

`push` and `pull` read this file to resolve default paths.

## Pushing: host to guest

```bash
coop push                                    # uses host_path from workspace.json
coop push --dir ./other-dir                  # push a specific directory
coop push --force                            # skip guest dirty check
coop push my-instance                        # target a specific instance
coop push my-instance --dir ./src --force    # combined
```

Before overwriting guest files, `push` checks for in-guest work the host doesn't yet know about. Two signals are inspected:

- `git status --porcelain --untracked-files=no` — modifications to tracked files. Untracked files are skipped because they're usually host-side build artifacts that were copied into the guest at start time, not work done by an in-guest agent.
- `git rev-list --count '@{u}..HEAD'` — commits on the current branch that are ahead of its upstream. Catches in-guest commits that a host push would otherwise silently overwrite.

If either signal finds anything, push prints it and exits. `--force` overrides both.

Push uses rsync with `--delete` to mirror the host directory, subject to the
exclusions below. Entries protected by the default exclusions are preserved;
entries ignored only through per-directory `.gitignore` rules may be deleted.
Lima mounts normally expose host changes directly in the guest.

## Pulling: guest to host

```bash
coop pull                                       # uses host_path; must be empty unless --force
coop pull --dir ./local-copy                    # pull into a specific directory
coop pull --force                               # allow a nonempty destination
coop pull my-instance                           # target a specific instance
coop pull my-instance --dir ./local-copy        # combined
```

Pull never invokes Git on the host. It cannot safely use `git status` to inspect
a directory that may contain files or repository metadata from an untrusted
guest. Pull therefore accepts a missing or empty destination by default and
refuses a nonempty destination unless `--force` is supplied. `--force`
authorizes overwriting matching destination files; it does not disable transfer
checks or make the received files trusted.

Everything returned by pull is controlled by the guest and may be malicious.
Review the result before executing it or interpreting it with Git, an editor, a
build tool, a shell, or another host application. Upgrading coop does not repair
repositories pulled by an affected older release; recreate their Git metadata
from a trusted source before using host Git on them.

Pull attempts to exclude common local configuration folders used by development
tools (such as Git and Visual Studio Code) and embedded repositories before
installing files on the host. This filtering is best effort. Treat pulled files
as untrusted. Pull applies these exclusions to every transfer.

A successful pull can install zero files. This happens when the guest workspace
is empty or every file is excluded. If the workspace root resembles Git
metadata, pull warns that it skipped all files and exits successfully.

Pull reports skipped embedded repository paths. It also compares a bounded
rsync dry run with the filtered transfer and groups omitted paths under the
first skipped directory. Pull shows up to ten entries per group and twenty
groups. When it shortens the report, it gives the total for the affected group
or for all groups. If the dry run times out or a file list exceeds its size
limit, the transfer can still proceed without the report. The guest may change
its files between the two passes. Pull escapes path bytes that could affect
terminal output.

## Default exclusions

Workspace transfers exclude these reproducible build and cache directories:

- `node_modules/`
- `target/`
- `__pycache__/`
- `.venv/`
- `.coop/`

These directory-only rules apply at every depth. Same-named regular files and
symlinks remain eligible for transfer, subject to the other filters.

Host-to-guest transfers (`coop up` and `coop push`) include `.git/` by default
so agents receive full history and branches. Pass `--exclude-local-config` to
skip Git metadata and the other VCS and tool-setting names that pull excludes.
These filters apply to rsync copies and Firecracker's one-time mount sync, not
Lima's live mounts or guest-side `--git-repo` clones.
Guest-to-host pulls attempt to exclude common VCS metadata and project-local
tool settings, including `.git`, `.hg`, `.svn`, and `.vscode` paths.
Do not rely on pull to sanitize guest content or make it safe for host Git.

### Migrating from the Git-only exclusion

`coop up` and `coop push` still accept `--exclude-git` and warn that it will
be removed in a future release. Replace it with `--exclude-local-config` in
scripts. Both spellings now skip other VCS metadata and project-local settings
such as `.claude/` and `.vscode/` along with Git metadata. The default transfer
includes Git history and allows tool settings subject to `.gitignore`.

If your VM needs specific tool settings without a copy of the host's Git
history, use `--exclude-local-config` and copy those settings separately.
After reviewing `.claude`, run these commands from the project directory to
copy it to a running instance named `my-project`. Rsync skips symbolic links,
including `.claude` itself if it is a link.

```bash
coop ssh-config my-project
rsync -r --no-links -- .claude coop-my-project:/workspace/
```

## .gitignore integration

Transfers pass `--filter=':- .gitignore'`. Rsync reads `.gitignore` files at each directory level and skips matching paths.

### `.git/` and .gitignore

A repo whose `.gitignore` lists `.git/` (rare, but legal — sometimes seen in dotfile repos or repos vendoring other repos) gets special handling on host-to-guest transfers so the include-by-default behaviour is not silently undone:

- **Host-to-guest transfers**: a protective `--filter=+ /.git/***` is prepended before the per-directory `.gitignore` merge, so `.git/` and its contents are transferred unless `--exclude-local-config` is passed.
- **Pulls**: rsync attempts to exclude common `.git` entries independently
  of `.gitignore`; this is not a security guarantee.

## Transfer integrity

Transfers run rsync over SSH and require a successful rsync exit status. Rsync's
transfer checks do not make guest-authored content trustworthy.
