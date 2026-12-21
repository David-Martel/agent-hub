# Fleet build runners

## Native Windows owner task

The existing `AgentHub Windows Runner` logon task on dtm-p1gen7 uses
[`Start-NativeWindowsRunner.ps1`](../scripts/ci/Start-NativeWindowsRunner.ps1) to
require the configured Windows owner and an existing AgentHub registration before
launching its listener. If the Linux Docker API is absent and Desktop is stopped,
it rechecks for another Desktop/backend owner and launches the installed
`Docker Desktop.exe` hidden through a finite native helper without a shell.
The application receives only an explicitly allowlisted Windows NUL handle for
its standard streams; it cannot inherit the helper's captured diagnostic pipes.
No undrained replacement pipe is left attached to the surviving application.
The helper's deadline covers process creation itself; an already launched
application is preserved if the helper times out. It waits within the shared startup deadline for an
actual `docker info` response of `linux` through the explicit local Desktop Linux
named pipe; ambient remote Docker settings cannot satisfy readiness. Failures
refuse the runner start and leave an inspectable, registration-qualified receipt.
Running engines, containers and other runner processes are preserved. The task
keeps its existing interactive principal, logon trigger, unlimited runtime,
IgnoreNew policy and bounded restart-on-failure settings; no second scheduler is
installed. Readiness evidence is `startup-readiness.json` in the runner directory.
An unreadable listener image is accepted as foreign only when its exact parent
PID matches a running registered runner service with a qualified sibling binary
path. Unqualified images still block startup.

Run the Windows-only focused controls with:

```powershell
Invoke-Pester scripts/ci/Start-NativeWindowsRunner.Tests.ps1 -Output Detailed
```

The immutable [pipe-isolation test review](../scripts/ci/NATIVE_WINDOWS_RUNNER_PIPE_TEST_REVIEW.json)
links the preserved [original startup review](../scripts/ci/NATIVE_WINDOWS_RUNNER_TEST_REVIEW.json).

The real surviving-child control requires the installed Windows Framework64
`v4.0.30319/csc.exe` compiler. It writes more than a pipe buffer to both standard
streams, verifies helper completion while the child remains alive, and cleans up
only the fixture with the recorded PID, exact image/command line and start time.

Before replacing the existing task action, export its exact XML and retain the
previous wrapper hash. Set its action to PowerShell 7 with `-NoLogo -NoProfile
-File <installed-wrapper> -ExpectedIdentity <configured-owner>`; preserve the
remaining task XML and existing registration. Roll back through the original XML
and retained wrapper. Do not restart a busy runner to test installation. A demand
start, actual Linux API readback and GitHub runner availability qualify the
current session. The next real logon/reboot remains a separate acceptance gate;
this interactive Docker Desktop arrangement does not provide a runner before
user logon.

Linux and native Windows CI use dedicated fleet roles. Each fleet workflow
selects an operating system, architecture and capability as well as
`self-hosted`. The Windows build and unit job produces MSVC artifacts and
validates the native ACL contract. The separate smoke job exercises those
artifacts against owned Linux-container fixtures.

| Target | Runner labels | Intended host | Work |
| --- | --- | --- | --- |
| Linux x86-64 | `self-hosted`, `Linux`, `X64`, `agent-hub-local` | vigil1 today (role label only, no host label; dtm-super-nuc runners are being added) | format, lint, unit, audit, benchmark compilation, the Linux x64 CI and release builds |
| Linux x86-64 Docker | `self-hosted`, `Linux`, `X64`, `docker` | ASUSPRO13 and minisforum-ms01 | Linux-container build and the owned-fixture integration and history jobs. ASUS uses its Docker engine. ms01's `minisforum-ms01-agenthub-docker-1` (extra label `minisforum-ms01`) uses the dedicated `ci-agenthub` account's own rootless Podman socket; see [the ms01 carrier](../config/fleet/minisforum-ms01-agenthub/README.md) |
| Linux ARM64 | `self-hosted`, `Linux`, `ARM64`, `fleet-build` | none since 2026-11-04 (the Sparks left the fleet); legs opt-in on `AGENT_HUB_ARM64_CAPACITY` | native and Docker builds |
| Windows x86-64 CI build | `self-hosted`, `Windows`, `X64`, `agent-hub-windows-build` | a qualified local Windows worker | Native MSVC build, strict Clippy, ACL and unit tests, and exactly one reusable Windows artifact per run |
| Windows x86-64 functional smoke | `self-hosted`, `Windows`, `X64`, `agent-hub-native-smoke` | the dedicated native smoke worker | CLI and HTTP tests with same-run binaries and disposable fixtures |
| Windows x86-64 native (manual) | `self-hosted`, `Windows`, `X64`, `agent-hub-windows-build` | a qualified local Windows worker (`dtm-p1gen7`) | `workflow_dispatch` only: MSVC-ABI build, Codex config validator and native smoke |

The tagged [release publisher](../.github/workflows/release.yml) uses a standard
GitHub-hosted Ubuntu 24.04 VM for its job-scoped `contents: write` token. The job
waits for Windows and Linux artifact jobs, downloads that run's artifacts from
GitHub, and publishes them. The
[release workflow contract test](../scripts/ci/test_archive_release_build.py)
checks the publisher's runner, dependencies, permission and artifact handoff.

To turn the ARM64 legs back on once a `fleet-build` ARM64 runner is online:
add `Release Build (linux-arm64-1)`, `Release Build (linux-arm64-2)` and
`Docker Build (linux-arm64)` back to `REVIEWED_JOB_INVENTORY_JSON` in
[`dependabot-automerge.yml`](../.github/workflows/dependabot-automerge.yml), then
set the repository variable `AGENT_HUB_ARM64_CAPACITY=available`. Release
admission ([`release_windows_artifact.py`](../scripts/ci/release_windows_artifact.py),
`ARM64_OPT_IN_JOBS`) accepts exactly two reviewed inventories: the 13 base jobs, or
those plus all three ARM64 jobs; a partial ARM64 set is refused.

Never put a Windows path such as `T:\RustCache` in workflow-level environment
variables. Windows-only paths belong in a Windows job. Linux jobs use a private
target directory under `runner.temp`.

Qualify `agent-hub-windows-build` under the worker account. Check the x64 MSVC
environment, Git for Windows Bash, Windows PowerShell 5.1, PowerShell 7.4 or
later, the Python test runtime, and the repository Rust pin. The tracked
[Cargo configuration](../.cargo/config.toml) selects `lld-link`. Put a verified
LLVM binary directory on the actual runner service's `PATH`, where the
[Windows runner listener](https://github.com/actions/runner/blob/v2.338.2/src/Runner.Listener/Program.cs)
loads its protected runner-root `.env`. Check both MSVC and LLVM from the role
after an idle restart. A successful interactive lookup does not establish the
service environment.

Provision sccache 0.21.0 for that account and put its cache and target output
under a private `AGENT_HUB_CI_CACHE_ROOT`. [Native setup](../scripts/ci/setup-rust.ps1)
requires two real compiler requests, a Rust cache hit and matching artifact
hashes. Before admitting a LocalService worker, also run a bounded Cargo
compile, link and execute control with the tracked linker configuration under
that identity. Record the runner ID, cache and executable proofs, and role
environment readback. [Carbon Two qualification](https://github.com/David-Martel/agent-hub/pull/260)
records the first linked executable test. Compare subsequent Clippy, native
test, release build and artifact times alongside the sccache counters.

Run the [native build helper tests](../scripts/test-rust-build-common.ps1) during
qualification. The Clippy declaration check reads the [CI workflow](../.github/workflows/ci.yml)
and verifies the exact repository build label, locked workspace resolution and
strict warning flags. It rejects substitutions for the legacy hosted runner and
the separate native smoke worker before any workspace build starts.

The Windows build also runs the [presence hook contract](../scripts/test-agent-bus-presence-hook.ps1)
with a fake CLI. Even a new step changes the workflow's SHA-256. After reviewing the
job inventory and skip predicates, update the exact source hashes in the
[admission workflow](../.github/workflows/dependabot-automerge.yml) and its
[independent fixtures](../scripts/ci/test_dependabot_admission.py). Run those
fixtures and the [Windows release controls](../scripts/ci/test_release_windows_artifact.py)
to verify that the reviewed workflow passes and an unreviewed edit fails.

## sccache policy

Native Linux runners must have `sccache` installed and reachable from `PATH`.
`scripts/ci/setup-rust.sh` verifies the pinned client and serving daemon before
setting `RUSTC_WRAPPER`. Both native Linux and Windows refuse an unhealthy cache.
Native Linux runs two actual compiler requests and requires a Rust cache hit,
identical artifacts, unchanged error counters and the expected daemon version
and cache directory. The receipt is `native-cache-proof.json` in the target
directory. Setup never stops, resets or replaces a serving daemon. Native Linux
uses port 4232 and a separate `native-0.21` cache, retaining the former caches.
The same bootstrap adds `$HOME/.local/bin` and `$HOME/.cargo/bin` to `PATH` and
bootstraps rustup without a default toolchain when a runner cache volume contains
no usable Cargo shim. It then installs the compiler pinned by
[`rust-toolchain.toml`](../rust-toolchain.toml) (currently Rust 1.99.1, plus
rustfmt and clippy), which is the one every job
actually uses; the Windows `setup-rust.ps1` does the same. Changing the pin
invalidates each runner's compiled cache once, since sccache keys include the
compiler.

The GNU cross lane uses `scripts/ci/setup-windows-cross.ps1` instead of the
permissive native Linux bootstrap. It requires the qualified immutable runner
image, its source revision and Dockerfile digest to match the running container.
It uses the pinned upstream Linux sccache 0.21.0 archive, the dedicated port 4228,
and `windows-cache-policy.json`. Two real explicit GNU-target compiler requests
must produce a Rust cache hit, identical artifact hashes and no new error
counters. A missing or unhealthy cache fails the job; setup never stops, resets
or replaces a serving daemon and never falls back to an uncached cross build.
Each immutable image has its own persistent child under the private
`~/.cache/agent-hub/windows-gnu0.21` directory. Image upgrades preserve older
children; an existing daemon serving another child causes setup to fail.
The source/image, compiler, linker and cache receipt is embedded in release
provenance, together with the actual PE DLL import lists. Native Windows DLL
acceptance remains a separate deployment gate.

Before adding `windows-cross` to a runner, qualify the rebuilt image and record
its immutable image ID, full source revision and Dockerfile SHA-256. Supply those
as `AGENT_HUB_WINDOWS_CROSS_IMAGE_ID`,
`AGENT_HUB_WINDOWS_CROSS_IMAGE_SOURCE_REVISION` and
`AGENT_HUB_WINDOWS_CROSS_IMAGE_DOCKERFILE_SHA256`. Build the image with matching
`org.opencontainers.image.revision` and `com.dtm.source.dockerfile-sha256` labels.
Qualification includes real positive and negative strict-Clippy/cache controls,
the GNU DLL import/runtime checks, configured shipping MCP launch and actual
fixture network identity. A tag name or the presence of Wine alone does not
qualify an image. Do not add the label before the receipt is accepted.

The safe L0 is a persistent, runner-local cache at
`~/.cache/sccache/agent-hub/native-0.21`. ARM64 jobs add a shared Redis endpoint as L1 through `SCCACHE_MULTILEVEL_CHAIN=disk,redis`
only when the runner exports `AGENT_HUB_SCCACHE_REDIS_ENDPOINT` (`redis://host:port`); the
repository holds no default. The setup script probes the endpoint and falls back to disk-only
caching if it is unset or unreachable. Do **not** share `CARGO_TARGET_DIR` between
machines or architectures. Rust target directories contain architecture- and
toolchain-specific build state and are not a network cache protocol.

Redis keys use `agent-hub:<runner-arch>:v2:` and expire after 14 days. Bump the
version component when compiler trust, cache format, or runner provenance
changes; retire the previous prefix after active builds finish. Do not flush
the entire Redis instance because other fleet repositories may have their own
prefixes.

The `windows-cross` image provides `gcc-mingw-w64-x86-64` (posix threads), Wine,
PowerShell 7, and the `x86_64-pc-windows-gnu` Rust target for the pinned
toolchain. The jobs set `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUNNER=wine` and give
each step its own `timeout-minutes`, because one paused-time tokio test hung once
under Wine in a measurement run (see the vigil-utils evidence for the windows-cross
lane). Strict Windows Clippy disables the compiler wrapper, as before.

What the lane proves and does not prove. It gives cross-target compile, lint and
unit-test evidence plus an `.exe` smoke under Wine. It is not native Windows
acceptance: Wine's `sc.exe`, the Service Control Manager, registry semantics,
ACLs and the Windows TLS trust store are not real Windows. Provenance therefore
records `validation=wine` and `native_windows_validated=false`. The
`Windows Native Validation (manual)` job on dtm-p1gen7 runs the MSVC-ABI build, the
Codex config validator and the native smoke when a person dispatches the workflow.

Release artifacts change ABI. Tagged releases previously shipped MSVC-ABI
executables from a native Windows runner. They now ship `x86_64-pc-windows-gnu`
executables cross-built on the lane, listed in `BUILD-windows-x64.txt` beside the
checksums. The owner chose the GNU target; an MSVC cross build with cargo-xwin
remains available for a job that needs it.

The required `CLI And HTTP Smoke` job runs on the same lane and downloads the
artifacts from the successful `Windows Build And Unit Tests` job. Its owned
Redis/PostgreSQL fixtures require a local Linux Docker engine on the runner. The
smoke gate continues to fail on unavailable fixtures or a runtime revision
mismatch.

Wine HTTP smoke uses `isolated-services.py smoke --wine` with an exclusive fresh
prefix per invocation. Its Unix launcher PID is separate from the Windows guest
PID. Readiness requires the guest process inventory from that exact prefix,
the per-run service nonce, matching disposable backend endpoints, and an
authenticated admin readback. The prefix owner, mode, device and inode are fixed
before initialization and checked before and after guest queries and settlement.
An exited launcher cannot satisfy cleanup: the guest must disappear, its listener
must close, and the prefix-scoped `wineserver -w` must finish within the deadline.
Failures retain the owned prefix and harness directory. There is no global
`wineserver -k`, process-name kill, or deletion of another prefix.
All Wine initialization, queries, waits and guest launches use an explicit
private HOME under the owned harness directory. Host USERPROFILE, APPDATA,
LOCALAPPDATA, credential variables and loader/Wine path overrides are excluded.
Finite initialization/query/wait clients have a deadline and one shared two-second
settlement budget. Only their original direct child may be killed on timeout;
an exited client with a descendant retaining its pipes fails within the budget
and leaves that descendant untouched. The long-lived HTTP guest is supervised
separately by the outer harness and its guest/prefix settlement contract.

The unit-test and executable-version steps use `scripts/ci/wine_job.py` with
the same owned provider. Each group has a fresh prefix, private HOME and closed
store configuration; it consumes the compiler, cache and tool-home bindings
from setup's proof. Both Cargo test selections remain unchanged. The original
15-minute unit and 5-minute version limits include prefix initialization and
settlement. A successful launcher exit cannot pass a group until its exact
prefix has settled; failures retain custody evidence. Release provenance reads
the version receipt written by the settled group.

Cross setup exports the qualified full `AGENT_BUS_CI_RUNNER_CONTAINER_ID` for
the containerized smoke job. The harness
uses the selected local Docker daemon to inspect that exact running container,
then compares its kernel boot ID and network namespace identity to the harness.
Only after both match does it create fixtures with `--network container:<ID>`.
An arbitrary running ID or a Unix Docker proxy to another VM cannot qualify.
A separately qualified native Linux host may explicitly select
`--fixture-network native-host` without a container ID; its fixtures use the
existing ephemeral loopback port contract. Neither mode falls back to fleet
backend endpoints.

The lifecycle controls use synthetic providers and prove refusal/settlement
logic only. Actual Wine tasklist support, prefix lifetime, path round trips,
guest configuration readback, runtime DLLs and the downloaded Windows artifacts
still require an immutable runner image and a real source-bound smoke run. Until
that qualification is recorded, real Wine runtime validation is **NOT_TESTED**.


Every CI release artifact includes the immutable workflow commit, runner, target
directory, toolchain, exact cache executable/version, cache statistics, and
SHA-256 hashes. CI exports that commit as `AGENT_BUS_BUILD_REVISION`; the build
scripts rerun when it changes, and the downloaded-artifact HTTP smoke rejects
a `/health` revision mismatch. This prevents a warm Cargo cache from publishing
stale runtime identity. Tagged GitHub Release builds export the same immutable
revision and verify it in both the CLI and HTTP binaries before publication.

## Public-repository trust boundary

Fleet runners and their Redis cache are trusted infrastructure. The current
[`ci.yml`](../.github/workflows/ci.yml) runs on `pull_request`, pushes to `main`,
and explicit manual dispatch. PR events provide their own check contexts;
feature-branch pushes do not trigger a second matrix. Superseded PR runs may be
cancelled, while a running main validation is allowed to finish.

Job-level same-repository guards limit fleet validation to trusted event paths.
The [fork guard tests](../scripts/ci/test_workflow_fork_guard.py) check those
guards against actual workflow source and unsafe controls. Only a single known
GitHub-hosted label (`ubuntu-latest`, `windows-2025`, `macos-15` and the like)
counts as hosted; custom labels, runner groups, expressions and reusable-workflow
jobs count as self-hosted, so an unrecognised shape fails closed. The tests also
refuse any `workflow_run` job on such a runner. Such a job runs with this
repository's write token, and the fleet runners' job-started admission hook
refuses `workflow_run`, so it would never run there anyway. That is why
[`dependabot-automerge.yml`](../.github/workflows/dependabot-automerge.yml)
runs on `ubuntu-latest`; it needs only python3, jq and gh. The native Windows
build job has read-only repository access and removes checkout credentials after
fetch. Worker accounts need isolation from developer, live-bus, cloud-token and
signing credentials. Verify runner access and GitHub approval settings before
admitting code. Review untrusted submissions through a separately qualified
isolated path with its own authorization controls.

Ordinary CI pins live storage URLs to closed ports and clears fleet routing and
authentication settings. Its backend integration job creates disposable
services and the tests refuse the live bus ports. This protects the ordinary
test configuration from accidentally reaching the live bus; it does not make
arbitrary PR code safe or prove that a runner's filesystem, Docker socket,
network, or shared cache is isolated. Never provide developer credentials or
live bus access to an ordinary validation job. The current workflow and
runner provisioning must be reviewed together before changing this boundary.

A network cache beyond this link-local Redis service may be enabled by
configuring a supported authenticated sccache backend in the runner service
environment. Backend credentials must remain on the runner or in an approved
secret store; they must not be committed or echoed by Actions. Roll out another
remote backend only after proving:

1. both Spark nodes use the same supported sccache version and backend;
2. cache traffic uses the dedicated QSFP addresses and not the control network;
3. credentials and backend storage are least-privilege;
4. concurrent ARM64 builds produce identical binaries with and without cache;
5. backend loss causes a clean local-compile fallback.

The two Spark disk-cache directories remain host-local; Redis is the network
cache protocol. Comments in a host config are not proof of an NFS mount or
distributed cache. Use `findmnt -T ~/.cache/sccache`, test the Redis endpoint,
and inspect `sccache --show-stats` as acceptance checks.

## Coordinated stable toolchain admission

The reviewed versions and source consistency checks live in
[`toolchain-policy.json`](../scripts/ci/toolchain-policy.json) and
[`toolchain_policy.py`](../scripts/ci/toolchain_policy.py). CI selects exact
Rust, sccache, Node and lefthook versions. Incremental Rust compilation is off
for native CI so compiler requests can use sccache. A daily read-only
[`Toolchain Freshness`](../.github/workflows/toolchain-freshness.yml) workflow
checks official stable-release metadata; new releases or unavailable evidence
fail visibly and require a reviewed pin/image update. It never upgrades hosts.

Node 26.12.0 bundles an older npm. Cloud CI therefore runs
[`setup-npm.sh`](../scripts/ci/setup-npm.sh) before installation. It validates
the npm 12.2.0 registry archive's exact SHA-512 integrity, publishes npm/npx
wrappers only in the private job directory and uses an empty private user
configuration. No host or image npm installation is modified by this bootstrap.
The source-controlled tools overlay
[`Dockerfile.runner-tools`](../docker/Dockerfile.runner-tools) installs the
same Node/npm versions plus Rust, rustup, sccache, PowerShell and the runner.

Build the tools overlay only after its exact Git revision and Dockerfile SHA-256
are reviewed. Export those committed bytes to an owned build context; pass the
full commit as `SOURCE_REVISION` and the file digest as `DOCKERFILE_SHA256`.
Provenance arguments come after the install layers so changing those labels
does not reinstall identical tools. Building an image does not register a
runner or alter any existing runner's registration or volumes.

Use a private latest Buildx executable and an independently admitted BuildKit
builder; the current policy pins Buildx 0.38.0 and BuildKit 0.34.0. Check actual
resource enforcement with a tiny no-network build before a tools build. With
support proven, `--resource memory=4g`, `--resource memory-swap=4g`,
`--resource cpu-period=100000`, `--resource cpu-quota=200000` and
`--resource cpuset-cpus=8,9` express the admitted per-step bounds. They do not
bound other jobs or an entire shared daemon. An owned containerized builder
also needs total daemon limits and an exact OCI import of the qualified base;
it cannot assume access to the host engine's local image store. Do not update
a shared Docker daemon or bypass a missing resource capability to build.
The overlay's `QUALIFIED_BASE` argument defaults to the admitted immutable
identity. A private builder may override it with a named read-only OCI context
only after verifying the manifest, configuration and layer digests against the
exported admitted image. Record manifest and configuration identities separately;
different image stores do not necessarily report the same identity as `.Id`.
See [Docker's resource contract](https://docs.docker.com/reference/cli/docker/buildx/build/#set-cpu-and-memory-limits-for-build-containers---resource).

After compilation, record the immutable image ID, source/file labels and exact
tool versions/hashes. Qualification uses an unregistered disposable container
with source mounted read-only and closed stores: native cache hit controls,
strict lint positive/negative controls, actual Windows GNU compile/Wine unit
tests, configured MCP and CLI/HTTP fixture smoke. Keep native Windows acceptance
separate. Replace only an idle coordinated runner after its old image, volume
and registration custody is recorded; compiler volumes can hide image updates.
Preserve older images/tool volumes for rollback, and restore their exact prior
IDs/configuration only after rechecking that the affected runner is idle.

Latest-version metadata is a source requirement, separate from deployment:
the Rust 1.99.1 pin requires rebuilt, independently qualified immutable cross
images. The policy retains `runner_image_admission` as PENDING until that proof
is recorded. Cross setup still refuses a mismatched compiler or image; it does
not download a different compiler into an admitted image. Native runner image
updates must also supply the reviewed PowerShell version so MCP fixtures run.

GitHub reported both `vigil1-agent-hub-1` and `vigil1-agent-hub-2` online on
2026-10-14. CI run 38596199748 actually executed cloud tests, unit tests,
benchmark compilation and the Linux x64 release build there. Their labels
omit `docker` and `windows-cross`. The dedicated account uses rootless Podman,
with the source units in vigil-utils `ci-runners/vigil1`; installing a rootful
Docker daemon can affect fleet forwarding and requires separate admission.
Preserve the runner account, per-instance volumes and supervisor constraints
when replacing an idle runner image. Windows cross validation stays on the
qualified ASUS lane until a vigil1 fixture/network/image receipt is accepted.

## Runner registration

Repository runners should use default OS and architecture labels plus an
operator label such as `fleet-build`. Run one listener per registered runner;
do not reuse a runner directory already assigned to another repository.

After registration, confirm the repository reports the runner online and that
the labels match the host:

```bash
uname -m
command -v cargo sccache
sccache --show-stats
```

ARM64 jobs intentionally target the default `ARM64` label. A Spark registered
without that label will not receive work and should be repaired at the runner,
not worked around with an ambiguous workflow target.

Only runners assigned Docker jobs need Docker access. The repository's
containerized ASUS runner mounts the host Docker CLI and socket and carries the
explicit `docker` label for x86-64 validation. Spark runners provide native
ARM64 Docker coverage. The Windows runner does not service Linux Docker jobs.
Use `scripts/restart-asus-agenthub-runner.sh` for replacement; it refuses to
interrupt a busy runner, removes an idle stale registration, initializes volume
ownership, and verifies that the listener process retains the socket group.

Trusted branch CI compiles every Criterion target but does not run full
performance sampling on each push. Run benchmarks intentionally on an idle
ASUS runner (or a dedicated manual workflow) so sampling does not serialize
unrelated format, lint, integration, and smoke jobs.
