# Testing

coop has five test layers: integration tests (the primary gate), unit tests,
formal verification (kani), and two manual quality checks — mutation testing
and fuzzing. Integration, unit tests, and Kani run in CI; mutation testing and
fuzzing run manually when a change warrants them.

## Refactoring and tests

For a behavior-preserving refactor, establish a passing test baseline, then
change the production code. Investigate failures before changing expectations,
including compiler errors from private interface changes. Update tests to
express the preserved behavior and verify they still detect a relevant regression.

The `Firecracker integration` workflow runs the full suite across ten
disposable GitHub-hosted x64 runners: five on Ubuntu 24.04 and five on
Ubuntu 26.04. It runs daily at 03:17 UTC on the default branch and on manual
dispatch. Each runner executes
`./tests/run-integration.sh --full --shard NAME`: `lifecycle` keeps the primary
VM sequence together, `workspace` covers independent workspace phases,
`config` covers configuration, alternate guest-user, proxy, and setup recovery,
`features` covers commit/restore plus independent profile, guest-file, and
configuration-source phases, and `selective` covers an image with only Codex
selected. The `config`
shard also passes `--require-proxy`. Matrix failures do not cancel other shards.
It does not run automatically for pull requests or pushes.
It enables
`COOP_TEST_DESTRUCTIVE=1` to cover `destroy --all`, and uploads the integration
output per OS and shard as a seven-day artifact. Each suite step has a 60-minute
timeout (65 minutes for the job including prerequisites and artifact upload).
Guest package installation has varied by more than 30 minutes between CI
runners, and otherwise progressing config, workspace, and features shards have
reached both the former 30-minute and 45-minute suite caps. The Linux
setup-recovery fixture requires Python 3, util-linux, and procps; the workflow
installs them explicitly.
Shards must run on separate hosts: they share image names and destructive
cleanup affects host-wide state. Unsharded local and release runs retain the
complete sequential suite. These jobs cover Linux/Firecracker; macOS/Lima
integration remains a separate platform gate.
The runner logs `TIMING build:*` durations, and the suite logs `TIMING test:*`
durations, so shard logs show which work is on the critical path.
The KVM matrix sets `COOP_TEST_SKIP_BRIDGE=1` because regular CI runs that
host-only gate. Unsharded full runs still include it.
The `selective` shard exercises the Linux builder's recovery paths. Its
post-install witness runs inside Firecracker,
disables SSH and vsock before the detached provisioning unit repairs them, and
the resulting Codex-only image boots as two project VMs with distinct allocated
IPs, an alternate guest user, and a Python profile. A successful `exit 0` in
post-install is also checked by booting the rebuilt image. The shard checks
failed provisioning, timeout inside the detached unit, handled interruption, and
retry after a hard interruption, including builder VM and TAP teardown. All
Linux shards use the builder for image setup. Full agent/profile combinations and the
macOS/Lima backend are separate validation gates.

## Cross-platform compile and lint checks

The workspace uses compile-time backend selection. `cargo clippy --all-targets`
checks library, binary, test, and example targets for the current Rust target;
it does not compile another operating system's `#[cfg]` branches.

When a change adds or modifies a platform `#[cfg]`, `PlatformBackend` alias,
platform-only enum variant, constant, trait implementation, or call path, run
check and clippy for every affected OS. Prefer a native host. A configured
cross target is useful compile evidence when native hardware is unavailable:

```bash
# Native host target
cargo check --workspace
cargo clippy --workspace --all-targets --all-features -- -D warnings

# Example: exercise normal Linux compilation from another host
rustup target add x86_64-unknown-linux-musl
cargo check --workspace --target x86_64-unknown-linux-musl
cargo clippy --workspace --all-targets --all-features \
  --target x86_64-unknown-linux-musl -- -D warnings
```

Use the target triple that matches the affected platform and available build
prerequisites. A cross-target compile is not native runtime or VM-backend
evidence; report that distinction and every target not checked.

Inspect normal library compilation separately from tests. `cfg(test)` can make
a platform-only item appear used in unit tests while the ordinary library build
still rejects it as dead code under `-D warnings`. Gate declarations with the
same platform conditions as their production consumers instead of suppressing
that warning, unless the item intentionally forms a supported public surface.

## Linux unit tests from macOS

For changes to Linux-only `#[cfg]` branches, Firecracker host-side logic, Linux
test targets, or platform-specific code, macOS developers should use this
optional pre-push check. It is not a CI gate or a prerequisite for ordinary
macOS-only changes. Native Linux developers should run `cargo test --workspace`
instead. The Docker runner builds the current tracked working-tree
sources inside Linux and runs the full workspace by default:

```bash
./tests/run-linux-unit.sh
./tests/run-linux-unit.sh -p coop --test firecracker_socket
./tests/run-linux-unit.sh -- --nocapture  # full workspace with test output
python3 tests/test-linux-unit-runner.py  # host-only runner regressions; no Docker needed
```

Prerequisites are Python 3, Git, a Docker-compatible CLI and daemon (for example,
Docker Desktop or Colima), and macOS arm64 or x86_64. Apple Silicon selects
native `linux/arm64`; Intel selects native `linux/amd64`. An explicit
`--platform linux/amd64` or `--platform linux/arm64` is an
explicit override; the runner warns when it differs from the host architecture
because emulation may change process behavior. It detects Apple Silicon even
when Python itself runs through Rosetta. The Rust image uses the version
in `rust-toolchain.toml`. `tests/linux-unit.Dockerfile` pins the matching
`rust:<version>-bookworm` multi-architecture image digest. When the toolchain
changes, update its tag and digest together; the runner rejects a tag mismatch.
Update the Dockerfile's `RUSTUP_TOOLCHAIN` override at the same time. It selects
the already-installed image toolchain without downloading unused components on
each run. The runner checks `rustc --version` inside the container before
staging sources.
The Dockerfile package list includes the packages installed by
`.github/workflows/ci.yml`; `tests/test-linux-unit-runner.py` checks that
relationship, so update both when CI prerequisites change.

The runner archives only files tracked in the Git index, reading their current
working-tree contents and modes. Staged additions are included; untracked files,
tracked deletions, `.git`, `target`, ignored paths, and credential-like paths are
not copied. If an existing tracked path is ignored or looks private, the runner
fails loudly instead of silently testing an incomplete source tree. It extracts
the archive onto the container filesystem and runs Cargo as a non-root user with
container-local passwordless sudo. It does not mount the source tree, Docker
socket, KVM, or host credentials.
Docker's normal container `/proc`, loopback, Unix sockets, and filesystem
semantics apply. Only PATH, HOME, and Docker connection/configuration variables
reach the Docker CLI;
none of the caller's other environment is forwarded to it or the container.
Cargo registry, Git, and target caches are Docker volumes named by Rust version
and Linux architecture. A lock serializes workspace clean, build, and test on
the shared target volume; workspace artifacts are rebuilt from each staged
source tree while dependency artifacts remain cached. To reclaim the caches,
list and remove the matching volumes:

```bash
docker volume ls --filter name=coop-linux-unit-
docker volume rm $(docker volume ls -q --filter name=coop-linux-unit-)
```

This is an early-warning layer for Linux-only code and test targets, and for
container-available `/proc`, process, signal, Unix-socket, filesystem-mode,
symlink, and permission behavior. It also exercises Firecracker host-side logic
that does not need a real VM, KVM, TAP device, system service, or host network
mutation. It does **not** establish Firecracker boot or KVM behavior; real TAP,
bridge, iptables, forwarding, or host-routing behavior; systemd integration or
the host's sudoers policy; macOS/Lima correctness; x86-64 Linux runtime
correctness when run natively as arm64; or full lifecycle, guest-visible,
installation, update, or release behavior. Tests requiring broader container
privileges are unsupported here.

In this Docker image, the `firecracker_socket` fixture runs its exact socket
helper as the test user. Docker's default capabilities do not allow root to
execute another user's `/proc/<pid>/exe`. The fixture still exercises the real
`coop stop` path, asserts the helper runs on every attempt, and keeps other
`sudo` calls real. Ordinary native Linux workspace tests, including Linux CI,
use real `sudo` for this probe as before. The Docker result does not establish
privileged access to a root-owned Firecracker socket; the real
Linux/Firecracker integration gate remains necessary for that behavior.

A green Docker run does **not** replace either platform integration gate.
Lifecycle and guest-visible changes still require both real backends:

```bash
./tests/run-integration.sh                       # macOS/Lima
./tests/run-integration.sh --remote user@host    # Linux/Firecracker
```

## Integration tests

The `coop editor --web` phase checks login, default/custom projects, startup
failure diagnostics and session cleanup, including mounted workspaces.
For a focused run, use a disposable VM: this fixture stops and restarts it.

```sh
python3 tests/integration-web-editor.py --binary target/debug/coop --name test-vm --config TEST_CONFIG
```

Generated completion is checked without a VM by
`cargo test --test shell_completion --test zsh_completion`.
CI runs the generated Bash and zsh
scripts, including zsh's first Tab after `$fpath` autoloading. All five shells
have generation and dynamic-protocol checks; fish, elvish, and PowerShell
interpreters are not required or installed for these checks.

VM integration uses two scripts:

- `tests/integration.sh` — the test suite. Runs locally, requires `--binary`.
- `tests/run-integration.sh` — the runner. Builds, deploys (if remote), and
  invokes the test suite.

Run on **both platforms** before every commit:

```bash
# Local (macOS/Lima) — builds and runs automatically
./tests/run-integration.sh

# Remote (Linux/Firecracker) — detects remote arch, cross-compiles, copies, runs
./tests/run-integration.sh --remote user@remote-host

# With options (forwarded to integration.sh)
./tests/run-integration.sh --remote user@remote-host --full
./tests/run-integration.sh --profile python,node --name my-test
```

Release preflight runs `--full --require-proxy` on each selected host. Use the
same flags to require the proxy build, host curl, the macOS Seatbelt profile,
and completion of the credential-proxy phase:

```bash
./tests/run-integration.sh --full --require-proxy
./tests/run-integration.sh --remote user@remote-host --full --require-proxy
```

Developer runs without `--require-proxy` may skip missing proxy prerequisites.
The runner consumes `--require-proxy`; it requires `--full` or `TEST_FULL=1`.

You can also run the suite directly if you already have a binary:

```bash
./tests/integration.sh --binary /path/to/coop --full
```

The test exercises the full VM lifecycle (setup → start → status → shell →
guest environment → docker → stop → destroy). CI additionally runs the fast,
host-only `tests/integration-install.sh` and `tests/run-policy-integration.sh`
suites.
The full VM suite rebuilds the image and requires the Grok CLI to report a
version. The shorter suite may reuse an older image and reports that check as
skipped when Grok is absent.

The stop phase writes, overwrites, and deletes guest files immediately before
stopping, then verifies those changes after restart without syncing them in
the test. The `vm::tests::stop_bounds_guest_shutdown_and_reaps_ssh` unit test
uses real child processes and fake SSH/sudo boundaries to cover graceful exit,
SSH refusal, a hung client, a missing client, and liveness-probe failure. It
checks forced-signal fallback, bounded waits, and SSH client reaping. The
existing stop failure test checks PID retention after failed forced signals.

`cargo test --test firecracker_socket` exercises the Linux socket helper and
`coop stop` with a full Unix listener accept queue. It checks proxy-token
retention, then closes the listener and requires cleanup to succeed. An exact
`/bin/false` network-tool path reports TAP and bridge objects absent without
relying on ambient `PATH`; dedicated network tests cover TAP mutation and
cleanup. This test does not replace either VM integration gate.

The `--full` suite includes a dedicated `--no-github` phase. It captures the
boot session through `post_start` for fresh `up`, `start`, and a stopped-project
`up`, checks that model credentials still arrive, and witnesses normal GitHub
forwarding on an intervening invocation without the flag.

The full post-start tests run a script from the copied workspace that reads an
additional mount. The clone phase also checks that a post-start hook can read
both the cloned repository and its additional mount. These assertions detect
hooks running before workspace provisioning. A mount-only instance also checks
that its startup hook reads the mounted file during startup.

When adding new features, consider whether they should be covered here. New
commands or guest-visible changes are good candidates for a new test phase.

Run `python3 tests/test-integration-probes.py` for host-only regression tests
of Codex installer failure propagation, update/config assertions, address
discovery, ping result handling, and bounded HTTP retries. These use a
temporary loopback HTTP server and require Python 3, Bash, and curl;
Linux CI runs them. The full VM suite additionally checks these probes against
real guests. A host FORWARD policy other than ACCEPT still causes an explicit
skip of the routed guest-isolation probe, since it would mask the coop rule.

Run `tests/run-policy-integration.sh` for the host-only updater and uninstall
suites plus an optimized release smoke test (also used by CI and release
preflight). The test-source updater binary uses Cargo's release profile so the
full update flow exercises optimized code. The Homebrew-owned test source,
official release policy, and forced dev policy variants use the development
profile. Policy provenance is independent of the optimization profile.
Each binary is copied to a distinct immutable artifact path before the next
build; consumers use disposable copies. The uninstall suite reuses the optimized
release-smoke binary and checks its path guard in a temporary `target/debug`
tree. That same binary checks version reporting, CLI startup, and rejection of
runtime update-source overrides without external network I/O.

The suites still run independently: `tests/integration-update.sh` builds its
optimized test-source and three development-profile variants;
`tests/integration-uninstall.sh` builds only the optimized release-smoke variant.
To reuse an explicit build, run
`tests/build-policy-binaries.sh NEW_ARTIFACT_DIR test-source homebrew official dev release-smoke`,
then pass that directory to `tests/integration-update.sh NEW_ARTIFACT_DIR` and
`tests/integration-uninstall.sh NEW_ARTIFACT_DIR/coop-release-smoke`. The artifact directory
must be new; Cargo's configured target directory and target triple are supported.
Both suites clear inherited `RUST_LOG` filters so warning assertions are stable.

The updater's distinct `COOP_FORCE_BUILD_KIND=test` binary receives its
loopback fixture through `COOP_UPDATE_TEST_API_BASE_URL`; only that build kind
can construct the fixture source. Normal release builds reject the retired
`COOP_UPDATE_API_BASE_URL` control before network I/O. The fixture also covers
checksum and attestation failures without changing an installed coop binary.

Run `python3 tests/test-codex-account.py` for the account wrapper's argument,
login/logout, API-key passthrough, and `codex-yolo` regressions (also in Linux
CI). To additionally test implicit daemon reuse with a real Linux Codex binary:

```bash
COOP_TEST_CODEX="$(command -v codex)" python3 tests/test-codex-account.py
```

This requires `dbus-run-session`, `gnome-keyring-daemon`, `secret-tool`, and
`strace`. It uses temporary homes and disposable keyring passwords, starts a
real app-server on a separate unusable keyring session, and observes terminal
socket connections. It checks that sign-in is reached without reusing that
server and that removing the wrapper override restores reuse. No account login
or real tokens are needed. Run it when upgrading Codex: daemon selection is
version-dependent. This opt-in test does not replace either VM backend gate.

The full Codex update tests install native release `0.153.0` before running
`codex update` as the guest user, and require the installed version to change.
They compare the actual `config.toml` contents across host updates, self-updates,
and migration from a profile-provided system command. The native installer owns
package validation; coop additionally verifies that the CLI and Code Mode host
are executable, exposed through stable system links, and resolve to the same
native release.

## Host-only bridge isolation test

`./tests/run-integration.sh --full` runs the bridge isolation gate before the
VM suite on the selected local or remote host. A failure stops the full run;
macOS explicitly skips this Linux-only gate. `TEST_FULL=1` also enables it.
Remote bridge-gate runs copy the tracked working-tree source and require the
build and namespace prerequisites below on the remote host. The KVM matrix sets
`COOP_TEST_SKIP_BRIDGE=1` so its four shards do not repeat the gate already
run by regular Linux CI.

Run `./tests/integration-network.sh` directly on Linux to test bridge-port
isolation without KVM or VM images. It builds a library test as the current
user, then uses passwordless sudo to run it in disposable network, mount, UTS, and PID
namespaces. Prerequisites are Rust/Cargo, Python 3, sudo, iproute2, iptables,
iputils-ping, util-linux, hostname, and coreutils. Missing prerequisites fail
the gate; macOS reports an explicit skip. Linux CI runs this gate.

Two veth-backed endpoints first communicate through a bridge with no firewall
rules. The test calls the production isolation helper on each bridge port:
one isolated port still permits communication, while two block peer traffic
in both directions and preserve gateway access. Removing isolation restores
communication. Ping execution errors fail the test rather than counting as
isolation. The runner bounds execution and destroys the namespace resources
on success, failure, or timeout.

This exercises the bridge mechanism shared by veths and TAPs. The existing
Firecracker `--full` phase checks actual VM TAP flags and both direct and routed
traffic; it also detects removal of the helper call from `setup_tap`. This
host-only gate does not replace Firecracker or Lima VM integration.

## Host-only proxy reverse-forward test

Run `./tests/integration-proxy-forward.sh` on Linux to exercise the production
reverse-tunnel startup against real OpenSSH. It authenticates with throwaway
keys, witnesses traffic through an accepted forward, then occupies the guest
loopback port and requires startup to return an error without publishing a PID
or leaving the SSH master alive. Separate host and guest network namespaces
allow the destination and reverse listener to use the same port.

The runner requires Python 3, passwordless sudo, iproute2,
util-linux, coreutils, hostname, and OpenSSH client/server tools. It builds
the test binary with Cargo unless `COOP_TEST_PREBUILT_BINARY` names one, then
confines the fixture to disposable mount, network, UTS, and
PID namespaces. No user SSH configuration or keys are used. Namespace teardown
removes all children and temporary files on success, failure, or timeout.
Linux CI and release preflight run this gate explicitly; ordinary unit tests
mark it ignored, and macOS preflight reports it as unrun. This host test does
not replace the Firecracker and Lima VM integration gates.

The same fixture exercises guest environment forwarding through real OpenSSH:
literal values, empty values, transport-name collisions, PTYs, stdin, exit
status, missing forwarding, and redacted assignment failures. Its sshd accepts
`COOP_SSH_ENV_*` plus a dedicated unrelated canary used to prove that hostile
`SendEnv`, `SetEnv`, and forwarding policy remains inactive. Original guest
names therefore cannot satisfy the test by bypassing alias restoration. The ordinary unit suite separately checks host
environment isolation on all four SSH launch paths and saved CLI guest environment values through a later session.

The forwarding code in `backend.rs` and `ssh.rs` is outside cargo-mutants'
normal scope. When changing it, deliberately restore direct guest-map
`Command::envs` use and separately remove guest restoration: the launch-path
and round-trip regressions must fail, respectively. Removing export diagnostic
redaction must fail the assignment-error regression. Restore the code and
rerun the tests after each check.

The filesystem-backed non-UTF-8 workspace test runs on Linux; macOS APFS
rejects the fixture filename.

## Host subprocess boundary tests

Changes that route project or guest configuration into host launchers need both
an intended guest result and evidence that the host launch context is unaffected.
A successful guest `printenv` or an assertion on the forwarding map alone does
not establish isolation. Trace the input from local/fetched project parsing
through config merging and saved-state replay to all applicable launch variants
(interactive, non-interactive, stdin, and output capture).

Use disposable fixtures with no real credentials or user configuration. For
executable lookup, put a marker-writing replacement tool in a project-controlled
directory and verify it never runs on the host. Pair that negative check with a
positive witness that the intended launcher ran and the guest received the
value. Inspect the child environment for loader and tool-control names too;
using an absolute executable does not cover those controls. A fake launcher can
observe host isolation, while a real transport fixture must verify guest
restoration. Keep platform-specific controls tied to the platform that consumes
them and report missing platform coverage.

Deliberately reintroduce the unsafe source-to-sink connection and require the
host-isolation assertion to fail; separately break guest delivery and require
the positive witness to fail. Do this even when the launch code is excluded
from cargo-mutants. Run such checks only in an authorized test environment;
read-only CI review must report them as unrun when contributor execution is
forbidden. The concrete forwarding checks above implement this pattern for SSH.

The `lima-lookup` CI job installs Lima on macOS and runs the full `coop`
library unit suite (`cargo test -p coop --lib`) alongside
`cargo test --test lima_lookup --test lima_mount_guard`. The lookup CLI test
supplies a hostile `PATH`, requires a successful production `limactl --version`
probe, and stops setup at SSH key generation before creating a VM. The required
`check` job depends on this positive execution witness. The Darwin Nix install
check exercises the packaged Lima route; the Linux unit regression separately
executes a packaged Lima fixture and a helper from its embedded search path.
Neither check replaces VM integration.

The trusted-host-tool unit fixtures use a private synthetic filesystem root so
they do not depend on tools installed on the development host. They cover fixed
candidate mapping, missing/relative/writable rejection, trusted symlink hops,
ambient-`PATH` exclusion, explicit cwd/environment, absolute elevated argv, and
complete `setup_tap` resolution before the first probe. Tests for configured
paths cover exact-no-fallback behavior, non-FHS symlink targets, unknown config
keys, path syntax, cleanup-category independence, and kernel-ordered handling
of parent components inside symlink targets. The ignored Linux
network namespace test additionally resolves the production `sudo` and
`bridge` policy before exercising bridge-port isolation. Ordinary unit tests do
not require the production network tools. CI installs them before
`cargo test --workspace` for the later isolated network gate.

For file-transfer changes, extend the fixture through the later host operation
that consumes the transferred data. Use the relevant real tool to exercise
implicit file discovery, with a disposable destination and no real credentials
or user configuration. Pair an assertion on unintended host effects with a
positive witness that the intended transfer or rejection and consumer check
occurred. Separately break the boundary guard and the intended outcome to prove
both assertions work. Apply the execution restrictions above.

## Private storage checks

Unit tests cover private creation under permissive and restrictive umasks, atomic replacement,
legacy state repair, concurrent instance removal, unsafe links and parents,
Firecracker config creation/replacement, and Linux POSIX ACL removal.
Trusted-path fixtures create their directories with explicit private modes. On
Linux, check them under a group-writable umask with
`(umask 0002; cargo test --workspace)`.
The umask fixtures run in child processes to avoid changing other tests' umask. Two Linux unit probes require passwordless sudo:

```bash
cargo test --lib rejects_files_and_directories_owned_by_another_user -- --ignored
cargo test --lib unmount_rejects_name_swapped_to_outside_mount -- --ignored
```

The VM integration suite checks host directory, JSON state, template disk, and
instance disk modes after creation and after commit/restore on both backends.
On Firecracker it also extends a stopped instance's image without growing ext4,
retries `coop resize` at that same absolute size, checks that guest growth
completed and the instance returned to stopped state, then boots and checks
ext4 capacity. A missing guest tool leaves pending growth and a recovery shell.

On Linux hosts with passwordless sudo, e2fsprogs, and loop-mount privileges,
run `bash tests/privileged-disk.sh` after `cargo build --bin coop`. It exercises
the privileged disk helper with real formatting, loop mounts, cleanup, symlink
rejection, sparse copy, and reuse of staging data left by an interrupted copy.
It holds the loop mount busy to check that unmount fails and the mounted disk
cannot be removed, then verifies the unmounted path is accepted.
It also waits for a short-lived holder during interrupted-mount recovery and
removes fixed child mounts left by an interrupted legacy chroot build before rebuilding.
It also corrupts an ext4 inode reference count, checks that read-only verification
rejects it, then retries `coop resize` at the already extended image size and
checks that the inconsistent inode remains unrepaired with growth pending.
The probe repairs a separate copy with `e2fsck -fp`, rechecks it, and promotes
that copy; it does not boot a guest. It also checks a no-op pending retry and
rejects a shrink hidden by whole-GiB rounding. The probe's copy repair accepts
exit bits 1 and 2, provided no failure bits are set. The privileged helper's
separate `fsck-fix` operation accepts exit code 1 (errors corrected), as defined by
[e2fsprogs 1.47.0](https://github.com/tytso/e2fsprogs/blob/v1.47.0/e2fsck/e2fsck.8.in).
The privileged helper still treats reboot-required results, error combinations,
and signals as failures. The copy-repair probe has its own explicit bitmask
policy for a stopped image.
Linux CI also runs `tests/integration-sudo-prompt.py` with a disposable user
whose sudo policy requires a password. It checks cancellation during the sudo
prompt, terminal echo restoration, and that a headless `coop list` denies
authentication promptly without changing the root-owned disk. A subsequent
interactive `coop list` repairs the disk after password entry without echoing
the password. It also cancels coop after a root command starts and checks the
actual root process exits and terminal echo is restored. The test removes the
user and fixture afterward.

The Linux PTY unit test also makes a child exit with echo disabled, then checks
that coop restores it. Disabling the restoration guard makes this test fail.

The ignored unmount probe swaps a checked mountpoint name to an outside-mounted
symlink between validation and `umount2`; it also checks a normal unmount.
This host probe does not replace either VM integration gate.

The `MountGuard` EBUSY unit test checks error propagation and retained mounted
state in the unmount helper; it does not exercise network patching or VM startup.

Guest-file unit tests cover multiple mappings, guest-home expansion, destination
validation, source snapshots, private writable modes, macOS staging ACL inheritance,
symlink materialization,
cycles, missing sources, special files, concurrent source-path replacement, staging
directory overlap, and mount/destination overlaps. The full
VM suite checks initial copies, restart refresh, reprovisioned directory and file
mappings, retained guest-only content,
writable neighboring configuration directories, bootstrap ordering, and restart
rejection of persisted live host mounts.

`bash tests/guest-files-copy.sh` checks the guest copy script on Linux without a
VM. CI runs it to verify that directory and single-file mappings overwrite changed
bytes even when size and modification time match, while retaining guest-only files.
Pass a copy-script path as the first argument to check a deliberate regression.

Creation-hook tests cover shell strings, invalid commands, private recipe
storage, completion progress, legacy instances, restore invalidation and
unchanged-disk failure rollback, startup-hook
precedence, and shell quoting. Recipe reads and writes reject unsafe links and
ancestors. An isolated SSH fixture checks that creation hooks receive guest
environment values without changing host executable lookup or loader settings.
A stale restart must reject a running VM without changing saved creation progress.
Removed project-stage and argv recipes fail closed.
Full VM tests cover global-hook failure,
debugging access, agent gating, retries without repeating completed hooks,
workspace availability, environment forwarding, failed-hook descendant cleanup,
cancellation, and retries during paused or failed restart file copying.
Hook counters live in the guest home so boot-time cleanup
of `/tmp` does not invalidate restart assertions.

## Mutation testing

Mutation testing finds unit tests that pass even when the code is broken — real
behavioral gaps. We use [`cargo-mutants`](https://mutants.rs/). It's a manual
quality check, not a CI gate.

**Install once** — via `./scripts/install-dev-tools.sh --all`, or directly:

```bash
cargo install cargo-mutants --locked
```

**When to run.** After significant edits to a logic-dense module, or before
refactoring one (capture surviving mutants first to know what behavior isn't
pinned down). Don't run it routinely — runs take minutes per module.

**Where it pays off in this crate.** Only on code with branches, arithmetic,
parsing, or state composition:

- `src/config.rs` — parsing, validation, defaults, env composition
- `src/workspace.rs` — rsync arg construction, mount-state record/remove
- `src/guest_env_state.rs` — env merging and persistence
- `src/github_repo.rs`, `src/github_pat.rs`, `src/secret_store.rs` — slug
  parsing and secret routing
- `src/fs_util.rs` — path manipulation helpers
- `src/process_output.rs` — bounded concurrent stdout/stderr capture and pure
  capture decisions remain in mutation scope. Hermetic process fixtures cover
  exact bounds, asymmetric pipe closure, ordinary descendants, and a detached
  pipe holder. The process and terminal adapters are excluded from mutation
  scope and covered by process, PTY, and real-sudo integration tests.
- `src/update_policy.rs` — updater source, tag, and release-asset identity
  policy (the shell-out orchestration remains in excluded `src/update.rs`)
- `src/commands/` — pure input-compatibility guards, summary/message builders,
  byte-to-GiB arithmetic kernels, and predicates

**Don't bother with:** `backend.rs`, `completions.rs`, `lima.rs`, `setup.rs`,
`update.rs`, `shell.rs`, `port_forward.rs`, `cmd.rs`, `ssh.rs`, `vm.rs`,
the terminal-adapter functions in `prompt.rs`, `main.rs`, and — inside
`src/commands/` — the
`cmd_*` dispatch entrypoints and handlers that take a `&PlatformBackend`, write
stdout, or open a TTY prompt. These mostly shell out, run SSH, or talk to
external services, so unit tests cannot observe their effects. The integration
suite covers those paths. This inventory is enforced by
`.cargo/mutants.toml`, not merely advisory.

### Scoping (`.cargo/mutants.toml`)

The mutation surface is curated in `.cargo/mutants.toml` so the `missed` list
means "real unit-test gap," not "code a `--lib` test structurally cannot reach."
cargo-mutants reads this file automatically on every run (`--list` included).
It scopes out:

- Whole IO/backend modules through `exclude_globs`, including `main.rs`.
- `cfg(kani)` proofs through `exclude_re = ["proofs::"]`; normal builds never
  compile them, and `cargo kani` exercises them separately.
- Shell-out, filesystem, network, stdout, backend, and terminal functions in
  otherwise logic-bearing modules through `\b`-anchored `exclude_re` entries.
- The `prompt.rs` `confirm`, `read_line`, `read_line_any`, and `read_secret`
  ambient-stdio adapters through targeted file-and-function patterns, while
  their pure decision helpers remain in scope.
- The `src/commands/` dispatch entrypoints and backend-driving or TTY handlers,
  while leaving their extracted pure helpers in scope.

What is deliberately *kept* (a survivor here is a genuine coverage
regression) includes `parse_curl_status_body`, `parse_user_login`,
`parse_gh_token`, `pick_backend`, `doc_contains_literal_token`, the SSH-config
marker-block helpers, `CmdToken::from_words`, `atomic_write_with_mode`, and the
editor strategy helpers. The thin IO wrappers around them are excluded because
a `--lib` test cannot reach the real host filesystem, network, or launcher.

The same split applies in `src/commands/`. Kept helpers include
`ensure_up_existing_inputs_are_compatible[_for_git_repo]`,
`up_has_restart_only_inputs`, `restart_has_ignored_creation_flags`,
`find_workspace_instance`, `find_git_repo_instance`,
`no_stopped_instance_message`, `creation_options_rejected_message`, profile
summary builders, `reprovision_regrow_target`, `format_dir_size`,
and `project_dir_to_str`. Their backend-driving
wrappers remain excluded. `GiB::from_bytes_ceil` is the shared byte-to-GiB
conversion kernel in `config.rs`.

The `coop model` feature follows the same split. `tools_needing_prompt`,
`switch_report_lines`, `ModelState` resolution/default logic, and
`ModelMode::as_str` stay in scope and are unit-tested. The stdout, backend, and
TTY operations in `commands/model.rs` and lifecycle bootstrap remain excluded.

**Keep `.cargo/mutants.toml` in sync in the same PR that adds or removes the
code.** This is not a follow-up chore. Issue #373 showed that missing exclusions
for new IO/backend/TTY functions can silently turn the documented zero-missed
baseline into a list of non-actionable survivors. Add anchored exclusions for
IO, leave pure logic in scope, and cover it with discriminating assertions.
Verify with `cargo mutants -f <touched files> -- --lib`; an `--in-diff` sweep
only mutates changed lines and can miss pre-existing same-class survivors in a
touched file. The [`mutation-check`](../.agents/skills/mutation-check/SKILL.md)
skill walks this workflow.

### Running it

Always scope with `-f`; all logic lives in the library crate, and every unit
test runs in the lib target, so pass `-- --lib`. (`-- --bins` runs zero tests
and reports every mutant as missed.)

```bash
# One file
cargo mutants -f src/config.rs -- --lib

# Several logic modules at once
cargo mutants -f src/config.rs -f src/workspace.rs -f src/guest_env_state.rs -- --lib

# PR-scoped: mutate only lines changed vs main
cargo mutants --in-diff <(git diff origin/main -- 'src/*.rs') -- --lib

# Estimate cost without running
cargo mutants --list -f src/config.rs
```

A baseline run on `config.rs` (197 mutants) takes ~8 minutes on a workstation.

### Reading the output

Results land in `mutants.out/` (gitignored): `caught.txt` (killed — good),
`missed.txt` (not caught — the interesting ones), `unviable.txt` (broke the
build; ignore), `timeout.txt` (hung; rare). A kill rate around 70–80% on viable
mutants is healthy. Aim to drop the *number* of survivors, not chase 100% —
many remaining mutants are equivalent.

### Handling survivors

For each line in `missed.txt`:

1. **Real test gap.** The mutation alters observable behavior and nothing fails.
   Add a test that distinguishes the mutant from the original (assert on the
   actual value, not "it didn't panic"). Re-run to confirm.
2. **Equivalent mutant.** The mutation doesn't change behavior any caller can
   observe (`fmt::Display` returning `Ok(Default::default())`, getters returning
   a default that matches the real value, constant accessors). Skip with an
   attribute and a one-line reason:
   ```rust
   #[mutants::skip] // equivalent: Display output isn't asserted by callers
   fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { ... }
   ```
3. **Dead code.** If genuinely unused, delete it (per "replace, don't
   deprecate"). Surviving mutants on dead code are a useful smell.

### Baselines

Historical mutation results are snapshots of the code at the time. Re-run a
touched-file sweep before relying on one:

- **2026-06-17 (after #329 scoping, #321–#330 fixes).** The then-current logic
  module sweep reported zero missed mutants. For the surviving modules
  (`config.rs`, `workspace.rs`, `guest_env_state.rs`, `github_repo.rs`,
  `github_pat.rs`, `secret_store.rs`, and `fs_util.rs`), a new survivor remains
  a coverage regression unless it belongs to an IO function that should be
  scoped out.
- **2026-06-24 (issue #344).** The then-current commands and parser sweep
  reported zero missed mutants. Removed modules no longer apply; surviving
  pure command helpers retain the zero-missed expectation.
- **2026-06-26 (issue #373).** After scoping the local-model IO/backend/TTY
  functions and adding the missing model-state tests, the model sweep reported
  zero missed mutants (32 caught, 3 unviable), and a full `src/lib.rs` sweep
  reported zero missed mutants (11 caught).

## Fuzzing

Fuzzing is reserved for parsers of **untrusted or user-editable input** — it
finds panics/hangs/OOM, not correctness (there's no oracle), so a standing
harness only earns its keep where input crosses a trust boundary. A manual
check, not a CI gate. We use [`cargo-fuzz`](https://github.com/rust-fuzz/cargo-fuzz)
(libFuzzer), which needs a nightly toolchain.

Targets live in `fuzz/fuzz_targets/`. `coop` exposes a library target, so a
target depends on the crate directly and imports the parser under test with
`use coop::…` — no `#[path]` includes. `fuzz/Cargo.toml` is its own workspace,
so the main `cargo build`/`test`/`fmt`/`clippy`/`deny` never touch it.

**Install once** (or `./scripts/install-dev-tools.sh --all`): `cargo install
cargo-fuzz --locked`

```bash
cargo +nightly fuzz build                                       # compile all targets
cargo +nightly fuzz run parse_repo_slug                         # fuzz until a crash
cargo +nightly fuzz run parse_repo_slug -- -max_total_time=60   # bounded run
```

A crash is written to `fuzz/artifacts/<target>/`; reproduce with `cargo +nightly
fuzz run <target> <artifact-path>`.

**Current targets:**

- `parse_repo_slug` — `coop::github_repo::parse_repo_slug_from_url`, fed `git
  remote get-url` output and `--git-repo` CLI args. Property: never panics.
- `config_load` — `toml::from_str` into `coop::config::CoopConfig` then
  `validate`, fed `config.toml` text. Exercises the custom `Deserialize`/
  `visit_map` impls (`SubnetMask`, `HostInterface`, `PortForward`). Property:
  valid and invalid inputs both complete without panicking.

## Formal verification (kani)

[Kani](https://model-checking.github.io/kani/) is a bounded model checker that
checks assertions over every input admitted by a proof harness, rather than
sampling like proptest. We use it for small arithmetic and byte-policy kernels.
The `kani` CI job runs every workspace proof on PRs and pushes to `main`. It
needs its own toolchain.

Proofs live in a `#[cfg(kani)]` module so the normal build never compiles them.
They live beside their kernels in `src/config.rs`, `src/instance_name.rs`, `src/proxy.rs`,
`src/privileged_disk.rs`, `src/setup_tool.rs`, `src/vsock_proxy.rs`,
`src/commands/lifecycle.rs`, and `coop-proxy/src/proxy.rs`.

**Install once** (or `./scripts/install-dev-tools.sh --all`): `cargo install
kani-verifier --version =0.67.0 --locked && cargo kani setup`. Keep the version
in `.github/workflows/ci.yml` synchronized with `scripts/install-dev-tools.sh`.

```bash
cargo kani --workspace --output-format terse          # run every proof harness
cargo kani --workspace --harness disk_relative_add_never_wraps
```

**Current proofs:**

- `portable_name_is_exact_and_preserved` — parsing accepts exactly the portable
  public-name grammar through 58 bytes and returns the original bytes unchanged.
- `prefixing_valid_name_preserves_grammar` — explicitly concatenating the shared
  `coop-` prefix with any accepted name fits both derived-name limits and
  produces a name with single internal separators.
- `normalization_step_and_finish_preserve_grammar` — one normalization step
  preserves a provisional name with at most one trailing separator; finishing
  removes that separator. The bounded step invariant applies to arbitrarily
  long input and any name budget through 58 bytes.
- `normalization_preserves_every_valid_bounded_name` — a valid public name is
  unchanged when used as a derived basename if it fits the name budget.
- `every_bounded_collision_suffix_is_portable` — suffixes `-2` through `-99`
  remain valid under any budget with room for the suffix, preserve the retained
  base prefix, and spell the requested number exactly.

- `disk_relative_add_never_wraps` — the arithmetic kernel of `DiskSize::resolve`'s
  relative branch (`current.checked_add(delta)`): for any two non-zero `u32`
  sizes it yields `Some(current + delta)` exactly when the sum fits, and `None`
  otherwise — never wraps, never panics.
- `mib_as_gib_f64_is_finite_and_positive` — `MiB::as_gib_f64` is finite and
  strictly positive across the whole non-zero range.
- `instance_index_octet_stays_in_range` — the guest IP/MAC last octet
  (`index + 2`) stays in `2..=254` for every valid `InstanceIndex` (`0..=252`).
- `gib_ceil_conversion_never_wraps` — rounding any `u64` byte length up to GiB
  preserves the quotient or rejects it when it exceeds `u32`.
- `gib_as_bytes_is_exact` — every valid GiB quantity has an exact `u64` byte
  representation with no remainder or overflow.
- `privileged_disk_size_never_wraps` — the privileged disk helper's GiB-to-byte
  multiplication preserves the size or rejects overflow.
- `proxy_ports_are_exact_and_unique` — valid provider/instance pairs get their
  exact base-plus-index port, and different pairs never collide.
- `firecracker_acknowledgement_acceptance_requires_decimal_framing` — for any
  response through the longest valid length (14 bytes), acceptance implies an
  `OK ` prefix, at least one ASCII decimal digit, and a final newline. The
  parser's `NonZeroU32` result and checked arithmetic constrain the port;
  unit tests check exact boundary values and that the following SSH bytes
  remain untouched. The parser rejects longer responses at its length guard.
- `operation_policy_is_exact_allowlist` — for arbitrary bounded host/path bytes,
  a request is allowed exactly for POST and the four allowed host/path pairs.
  The production length guard denies inputs longer than the longest allowed
  host or path. URI parsing and query handling remain covered by proxy unit tests.
- `capability_token_comparison_matches_byte_equality` — every pair of 64-byte
  tokens compares equal exactly when every byte matches; 63-byte and 65-byte
  presented tokens reject. This is a functional proof; it does not prove
  execution timing.
- `relative_disk_target_preserves_exact_bytes` — a relative resize uses the
  ceiling of the exact old byte length, then adds the requested GiB; a target
  is returned exactly when the non-zero old length and sum are representable.
- `reprovision_regrow_preserves_exact_old_length` — when the replacement is
  shorter than the old disk, the regrow target holds every old byte; otherwise
  no regrow is requested. The proof binds the old GiB size to the old byte
  length using the same ceil conversion as the caller.
- `apt_quoted_advance_is_in_bounds` — a quoted escape advances one or two bytes
  without passing the end of a nonempty input, including a trailing backslash.
- `apt_block_comment_end_is_first_and_in_bounds` — on arbitrary inputs up to
  eight bytes beginning with `/*`, the helper returns the first closing `*/`
  after the opener, or `None` only when there is no such pair.
- `apt_first_newline_is_exact` — on arbitrary inputs up to eight bytes, newline
  detection returns the first newline, or `None` only when there is none.
- `apt_directive_separator_handles_comments` — a block comment separates a
  directive when it contains a newline or is followed by whitespace; a line
  comment separates one only when it ends with a newline.

The parser, normalization, and suffix proofs operate on production byte code.
The prefixing proof checks byte concatenation, but does not model the `String`
formatting in the derived-name constructors. Unit tests check their exact
output from a validated `InstanceName`.

The APT proofs cover byte-index decisions shared by the configuration scanner
and directive parser. They do not establish equivalence with APT's full grammar
or the trustworthiness of files reached by `#include`; the setup-tool fixture
tests cover parser composition and path validation.

A note on the disk proof: the harness verifies the `checked_add` kernel directly
rather than calling `DiskSize::resolve`, because `resolve` wraps the overflow
case with `anyhow`'s heap-allocating error construction, which CBMC cannot model
tractably. `resolve` adds only that infallible `.context()` on top of the
kernel; its end-to-end behavior is pinned by the deterministic unit tests
`disk_size_resolve_relative` / `disk_size_resolve_relative_overflows`. This is
the general rule for kani here: prove the arithmetic kernel, not code paths that
route through `anyhow`/allocation. The `InstanceIndex` range is also pinned the
cheaper way by the exhaustive `0..=252` unit test
`instance_network_derivations_over_full_range`, which the kani harness
demonstrates rather than replaces.
