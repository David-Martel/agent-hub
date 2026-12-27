# Container-based Git hook checks

The normal git-guard and Lefthook chain runs Rust formatting, strict workspace
Clippy, isolated workspace tests and the security audit in disposable Linux
containers. It does not reuse a previous receipt as a pass, run native Cargo as
a fallback, or change global hooks. This satisfies deployment-host isolation.

Before committing, provision a reviewed local Linux Docker image and an explicit
machine-local JSON configuration. Set `AGENT_BUS_HOOK_QA_CONFIG` to its absolute
path. Missing configuration, Docker, tools or dependencies fails visibly.
Podman and remote Docker endpoints are not admitted by this initial adapter.

Configuration fields:

| Field | Required value |
| --- | --- |
| `image` | Exact existing local image ID, `sha256:` plus 64 hexadecimal digits |
| `endpoint` | Explicit local Unix socket or Windows named pipe for the Linux engine |
| `tools_dir` | Reviewed directory with `bin/rustfmt`, `bin/cargo-fmt`, `bin/cargo-clippy`, `bin/clippy-driver`, `bin/cargo-audit` as needed by the gates |
| `tool_files_sha256` | Exact relative-file-to-SHA256 inventory of that entire tool directory |
| `cargo_home` | Owned dependency cache without credentials or host Cargo configuration |
| `target_dir` | Owned compilation output directory |
| `evidence_root` | Owned directory for receipts, source snapshots and the active-run lease |
| `jobs` | One through four Cargo jobs |
| `timeout_seconds` | Thirty through 3,600 seconds per container |

Use distinct, non-overlapping absolute directories. Source is mounted read-only;
only the owned cache/output and private run directory are writable. The image
compiler/Cargo must match `rust-toolchain.toml`. Formatter and Clippy binaries
must belong to the same compiler cohort, with compatible driver libraries.
Check the actual tools inside the pinned image before using it. For example, an
audit binary requiring newer GLIBC cannot run in an older QA image; a verified
official portable release is one option. Do not silently install components or
substitute another compiler during a hook.

Pre-commit snapshots the exact index tree. Pre-push receives all Git ref records
through one `use_stdin` coordinator and tests each distinct nondeleted outgoing
commit. It refuses missing input and unsupported objects rather than assuming
`HEAD`. The executing adapter must match the snapshotted source. Git archive
omissions, substitutions, symlinks and unsafe paths fail admission.

Formatting/lint/tests have no container network. Security auditing runs in a
separate container with a fresh advisory checkout and private Cargo home; it
cannot modify compilation caches. Every run clears inherited bus configuration,
credentials and proxy settings. The adapter verifies the actual container
resources, mounts and privileges before execution and retains inspection,
command, source-hash, advisory-commit and lifecycle receipts.

Concurrent use of the same configured evidence/cache lane refuses via an
exclusive lease. On failure, inspect the first error and cleanup receipts.
Only the exact captured container may be stopped and removed, after process
settlement. A cleanup failure retains the lease for reconciliation; never remove
it merely because it is old or start another writer against the same cache.

The maintained `scripts/ci/check-lefthook-gates.sh` fixture checks command
execution, exact multi-ref stdin transfer and failure propagation. Its marker
and controller tests establish hook behavior, not a successful Rust test run;
actual gate receipts remain necessary. Normal review, exact-head CI and merge
protection still apply after local hooks pass.

The host precreates the finite command logs and actor receipt. The container
opens those existing files in place; it never replaces them or repairs their
permissions. This preserves host ownership across Docker Desktop's filesystem
boundary. Completion requires unchanged file identities and host readback of
every handoff file, as well as the actor's actual gate results.

Rustdoc executes merged documentation-test binaries in TMPDIR. The owned 256 MiB
UID-1000 temporary filesystem therefore explicitly permits execution while
retaining nosuid, nodev and mode 0700. Docker's implicit noexec default otherwise
makes rustdoc return failure after printing successful standalone test results.
Source remains read-only, and compilation caches never gain network access.

## Provisioning on Linux (asuspro13 verified 2026-10-19, minisforum-ms01 verified 2026-11-05)

Each lane lives in its own directory named for the toolchain channel in `rust-toolchain.toml`,
`~/.local/state/agent-bus-hook-qa-<channel>` (`$Q`): four distinct directories (`cargo_home`,
`target`, `tools`, `evidence`) plus `config.json`. The config names `$Q` itself, never the
pointer of step 5: re-pointing would otherwise swap the tools under a config whose
`tool_files_sha256` describes the old lane. The Docker
engine is the rootful local daemon at `unix:///var/run/docker.sock`.

1. Image. Build `FROM rust:<channel>-bookworm` with the channel from `rust-toolchain.toml`,
   then `rustup component add rustfmt clippy`. Record the image ID with
   `docker image inspect <tag> --format '{{.Id}}'` (the `sha256:` value goes in the config).
   The image supplies `/usr/bin/python3`, `git` and `bash`, which the gates need.
2. Tools. From a container of that image copy `rustfmt`, `cargo-fmt`, `cargo-clippy` and
   `clippy-driver` out of `/usr/local/rustup/toolchains/<channel>-x86_64-unknown-linux-gnu/bin`
   into `$Q/tools/bin`, and `cargo install cargo-audit --locked --root /tmp/audit` inside the same
   image for `cargo-audit`. Building audit in the QA image keeps it on the image's GLIBC.
3. Dependency cache. The gates run `--offline`, so fill `$Q/cargo_home` once with network:
   `docker run --rm --user $(id -u):$(id -g) -e CARGO_HOME=/cargo_home -v $Q/cargo_home:/cargo_home
   -v "$PWD":/src:ro -w /src --entrypoint cargo <image> fetch --locked`. Re-run it after a
   `Cargo.lock` change. Never create `config.toml` or credentials there.
4. Config. Compute `tool_files_sha256` with `inventory()` from `scripts/ci/run-hook-qa.py`
   (relative path to SHA-256 for every file under `tools`), write the JSON and run
   `validate_config()` on it before the first commit.
5. Activate. Point the stable path at the lane with a relative link:
   `ln -sfn agent-bus-hook-qa-<channel> ~/.local/state/agent-bus-hook-qa` (`-n` replaces the
   link instead of descending into it). `AGENT_BUS_HOOK_QA_CONFIG` is then
   `~/.local/state/agent-bus-hook-qa/config.json` on every host and never names a version.
   Every shell must see it, non-interactive ones included. On fleet hosts, sentinel-spark's
   `ops/fleet/roles/user_tools/files/env.bash` exports it through `playbooks/shell-env.yml`.
   That env.bash uses a lone versioned lane when the pointer is missing, and exports nothing
   when there are two. An account outside that playbook exports the same path from its own
   login environment.

After any `rust-toolchain.toml` change, repeat steps 1 to 4 in a new
`agent-bus-hook-qa-<channel>` before committing: the image is offline and immutable,
so the hook refuses a commit whose index pins a compiler the image does not contain.
Until the change merges, select the new lane with `AGENT_BUS_HOOK_QA_CONFIG` for each
commit and push on that branch, so other branches on the host keep the previous
compiler. Once it merges, re-point the link (step 5). To roll back, point it at the old
lane again. Remove an old lane only when no branch on the host still pins its compiler.

A passing pre-commit gate takes about one minute and writes `evidence/hook-qa-*/receipt.json`
with `"state": "PASS"`; the pre-push gate (tests plus audit) adds a similar time.

## Hosts with a provisioned lane

Commit and push agent-hub changes from a Linux host that has a lane. The Windows
hosts and the laptops have none, and Rust must not be compiled on a laptop. The
exception is dtm-p1gen7, which the owner keeps as a build host (2026-12-27). Prefer it
while minisforum-ms01 is loaded.

| Host | Config | Notes |
| --- | --- | --- |
| minisforum-ms01 | `~/.local/state/agent-bus-hook-qa-1.99.1/config.json`, active through the `agent-bus-hook-qa` link | Provisioned 2026-11-05 with the steps above; link added 2026-12-15. The image was built locally from `FROM rust:1.99.1-bookworm`, so its ID differs from asuspro13's. `tools/` was copied from asuspro13 and its `tool_files_sha256` inventory is identical. |
| dtm-super-nuc (WSL `ci-linux`) | `/home/hookqa/.local/state/agent-bus-hook-qa-1.99.1/config.json` | Provisioned 2026-11-12 with the steps above, as the non-root user `hookqa` in the `docker` group, because the gate refuses a root actor and the distro's default user is root. The image was built locally from `FROM rust:1.99.1-bookworm`. `tools/` was copied from minisforum-ms01 and its `tool_files_sha256` inventory is identical. Pushes go over the Windows host's Git `ssh.exe` through WSL interop (`core.sshCommand`), so the GitHub key stays on Windows. Link and export added 2026-12-15. No playbook manages `hookqa`, so `~/.config/bash/env.bash` there carries only the hook QA block of sentinel-spark's fleet env.bash, sourced at the top of `~/.bashrc`. Run commands as `wsl -d ci-linux -u hookqa -- bash -lc '...'`: a plain `bash -c` reads no rc file. The offline dependency cache (step 3) was refilled the same day after a `Cargo.lock` change. |
| dtm-p1gen7 (WSL `Ubuntu-22.04`, user `david`) | `~/.local/state/agent-bus-hook-qa-1.99.1/config.json`, active through the `agent-bus-hook-qa` link | Provisioned 2026-12-27 with the steps above. The image was built locally from `FROM rust:1.99.1-bookworm`. `cargo-audit` was copied from minisforum-ms01, and the `tool_files_sha256` inventory is identical. The system Python is 3.10 and the hook needs 3.11, so put `~/.local/state/agent-bus-hook-qa-bin` first on `PATH` and export `AGENT_BUS_HOOK_QA_CONFIG` before a commit. No playbook does that here. The clone is `~/codedev/agent-hub`. |
| asuspro13 | (none) | The first lane. The host left the fleet on 2026-11-04, so the lane is gone. |

Keep the lanes in step: when `rust-toolchain.toml` moves, repeat steps 1 to 4 on every
host that still commits. Compare `tool_files_sha256` between hosts to confirm
they run the same reviewed tools. A config with `jobs: 4` shares the host with
other builds, so avoid starting a commit while a release build is running.
