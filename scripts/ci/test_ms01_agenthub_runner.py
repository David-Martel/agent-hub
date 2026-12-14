"""Pin the isolation and placement invariants of the ms01 agent-hub Docker runner.

What it protects: the owner approved a Docker-capable agent-hub runner on
minisforum-ms01 (2026-10-29) only as an isolated design. The job's Docker socket must be
the dedicated `ci-agenthub` account's own Podman socket, never the shared `vigil-ci`
account's, which would hand agent-hub jobs control of other repositories' runner
containers. The runner must carry exactly the placement-table labels, without
`windows-cross` until that image is qualified. It must run at idle priority on cores
that do not overlap the vigil-spark runner's 8-11, and the same bound must cover the
sibling containers jobs start.

What it detects: a drifted label set, a socket path from another account, a lost keep-id
mapping, a priority or core change in one file but not the others, a registration
guard that accepts other labels, and a lost self-healing setting. On 2026-12-11 the
runner was killed while job service containers were joined to its network namespace.
Podman refused to remove or recreate it, the unit exhausted its start limit and stayed
failed for 57 hours. The unit must therefore remove dependent containers before each
start and never stop retrying.

What it needs: only the files under config/fleet/minisforum-ms01-agenthub/; no host,
network or Podman.

Breadcrumb: config/fleet/minisforum-ms01-agenthub/README.md and
docs/fleet-build-runners.md.
"""

import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CARRIER = ROOT / "config/fleet/minisforum-ms01-agenthub"
PLACEMENT_LABELS = ["self-hosted", "Linux", "X64", "docker", "minisforum-ms01"]
VIGIL_SPARK_EXTRA_CORES = set(range(8, 12))  # vigil-spark runner 48 on ms01
QUALIFICATION_ID = "a" * 64


def env_values(text):
    values = {}
    for line in text.splitlines():
        if line and not line.startswith("#") and "=" in line:
            key, value = line.split("=", 1)
            values[key] = value
    return values


def cores(spec):
    result = set()
    for part in spec.split(","):
        low, _, high = part.partition("-")
        result.update(range(int(low), int(high or low) + 1))
    return result


def violations(env_text, unit_text, setup_text, register_text):
    """Return every broken invariant; an empty list means the carrier files agree."""
    found = []
    env = env_values(env_text)
    if env.get("REPO") != "David-Martel/agent-hub":
        found.append("instance REPO is not David-Martel/agent-hub")
    labels = env.get("RUNNER_LABELS", "").split(",")
    if labels != PLACEMENT_LABELS:
        found.append(f"instance labels {labels} differ from the placement table")
    if "windows-cross" in labels:
        found.append("windows-cross needs the image-qualification receipt first")
    instance_cores = cores(env.get("CORES", "0-19"))
    if instance_cores & VIGIL_SPARK_EXTRA_CORES:
        found.append("instance cores overlap the vigil-spark runner's 8-11")

    if "-v %t/podman/podman.sock:/var/run/docker.sock" not in unit_text:
        found.append(
            "unit does not mount the account's own Podman socket as the Docker socket"
        )
    unit_directives = "\n".join(
        line for line in unit_text.splitlines() if not line.lstrip().startswith("#")
    )
    if re.search(
        r"/run/user/2001|vigil-ci|/var/run/docker\.sock:/var/run", unit_directives
    ):
        found.append("unit references another account's or the host's engine socket")
    if "--userns=keep-id:uid=1000,gid=1000" not in unit_text:
        found.append("unit lost the keep-id mapping the job needs to open the socket")
    for setting in ("Nice=19", "CPUSchedulingPolicy=idle", "IOSchedulingClass=idle"):
        if not re.search(rf"^{re.escape(setting)}$", unit_text, re.MULTILINE):
            found.append(f"unit lacks {setting}")
    pre_remove = [
        line
        for line in unit_directives.splitlines()
        if line.startswith("ExecStartPre=") and "/usr/bin/podman rm" in line
    ]
    if not pre_remove or not all(
        re.search(r"\s--depend(\s|$)", line) for line in pre_remove
    ):
        found.append(
            "unit does not remove dependent containers (--depend) before each start"
        )
    if not re.search(r"^StartLimitIntervalSec=0$", unit_text, re.MULTILINE):
        found.append(
            "unit can exhaust its start limit and stay failed (StartLimitIntervalSec)"
        )
    if not re.search(r"^Restart=always$", unit_text, re.MULTILINE):
        found.append("unit does not restart always")
    restart_sec = re.search(r"^RestartSec=(\d+)$", unit_text, re.MULTILINE)
    if not restart_sec or not 5 <= int(restart_sec.group(1)) <= 300:
        found.append("unit RestartSec is missing or outside 5-300 s (crash brake)")
    unit_cores = re.search(r"^Environment=CORES=(\S+)$", unit_text, re.MULTILINE)
    if not unit_cores or cores(unit_cores.group(1)) != instance_cores:
        found.append("unit default CORES differs from the instance")

    if not re.search(r"^ACCOUNT=ci-agenthub$", setup_text, re.MULTILINE):
        found.append("setup-host.sh does not create the dedicated ci-agenthub account")
    setup_cores = re.search(r"^CORES=(\S+)", setup_text, re.MULTILINE)
    if not setup_cores or cores(setup_cores.group(1)) != instance_cores:
        found.append("slice/podman.service cores differ from the instance")
    for setting in (
        "AllowedCPUs=$CORES",
        "Nice=19",
        "CPUSchedulingPolicy=idle",
        "CPUAffinity=$CORES",
    ):
        if setting not in setup_text:
            found.append(
                f"setup-host.sh does not bound sibling containers with {setting}"
            )

    if f'[ "$labels" = {",".join(PLACEMENT_LABELS)} ]' not in register_text:
        found.append("register.sh does not refuse labels outside the placement table")
    if '[ "$REPO" = David-Martel/agent-hub ]' not in register_text:
        found.append("register.sh does not refuse other repositories")
    if "--userns=keep-id:uid=1000,gid=1000" not in register_text:
        found.append("register.sh uses a different user namespace from the unit")
    return found


def carrier_files():
    return (
        (CARRIER / "agenthub-docker-1.env").read_text(),
        (CARRIER / "ci-agenthub-runner@.service").read_text(),
        (CARRIER / "setup-host.sh").read_text(),
        (CARRIER / "register.sh").read_text(),
    )


class Ms01AgentHubRunnerTests(unittest.TestCase):
    def test_committed_carrier_files_hold_every_invariant(self):
        self.assertEqual(violations(*carrier_files()), [])

    def test_each_invariant_can_fail(self):
        # Positive controls: one mutation per invariant must be reported, or the
        # check cannot fail.
        env, unit, setup, register = carrier_files()
        mutations = {
            "windows-cross": (
                env.replace("minisforum-ms01\n", "minisforum-ms01,windows-cross\n"),
                unit,
                setup,
                register,
            ),
            "8-11": (env.replace("CORES=4-7", "CORES=8-11"), unit, setup, register),
            "own Podman socket": (
                env,
                unit.replace(
                    "%t/podman/podman.sock", "/run/user/2001/podman/podman.sock"
                ),
                setup,
                register,
            ),
            "keep-id": (
                env,
                unit.replace("--userns=keep-id:uid=1000,gid=1000", "--userns=auto"),
                setup,
                register,
            ),
            "Nice=19": (env, unit.replace("Nice=19", "Nice=0"), setup, register),
            "dependent containers": (
                env,
                unit.replace("podman rm -f --depend", "podman rm -f"),
                setup,
                register,
            ),
            "StartLimitIntervalSec": (
                env,
                unit.replace("StartLimitIntervalSec=0", "StartLimitIntervalSec=600"),
                setup,
                register,
            ),
            "restart always": (
                env,
                unit.replace("Restart=always", "Restart=on-failure"),
                setup,
                register,
            ),
            "RestartSec": (
                env,
                unit.replace("RestartSec=30", "RestartSec=0"),
                setup,
                register,
            ),
            "ci-agenthub account": (
                env,
                unit,
                setup.replace("ACCOUNT=ci-agenthub", "ACCOUNT=vigil-ci"),
                register,
            ),
            "AllowedCPUs": (
                env,
                unit,
                setup.replace("AllowedCPUs=$CORES", ""),
                register,
            ),
            "refuse labels": (
                env,
                unit,
                setup,
                register.replace(
                    "docker,minisforum-ms01 ]", "docker,minisforum-ms01,windows-cross ]"
                ),
            ),
        }
        for expected, files in mutations.items():
            with self.subTest(expected):
                self.assertTrue(
                    any(expected in message for message in violations(*files)),
                    f"mutation for {expected!r} went unreported",
                )


@unittest.skipUnless(
    sys.platform.startswith("linux"), "qualification uses Linux carrier tools"
)
class Ms01QualificationScratchTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.home = Path(self.temporary.name)
        binary = self.home / "bin"
        binary.mkdir()
        self.scratch = self.home / "ci-scratch"
        historical = self.scratch / "qualification" / "agent-hub"
        historical.mkdir(parents=True)
        self.marker = historical / "historical-work"
        self.marker.write_text("keep\n")
        self.trace = self.home / "commands"
        self.env = {
            **os.environ,
            "HOME": str(self.home),
            "PATH": f"{binary}:{os.environ.get('PATH', '')}",
            "QUALIFICATION_TRACE": str(self.trace),
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
        }
        git = shutil.which("git")
        assert git is not None
        source = self.home / "source"
        subprocess.run([git, "init", "-q", source], check=True, env=self.env)
        subprocess.run(
            [
                git,
                "-C",
                source,
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.com",
                "commit",
                "--allow-empty",
                "-qm",
                "qualification fixture",
            ],
            check=True,
            env=self.env,
        )
        self.commit = subprocess.check_output(
            [git, "-C", source, "rev-parse", "HEAD"], text=True, env=self.env
        ).strip()
        self.env.update(
            {
                "GIT_CONFIG_COUNT": "2",
                "GIT_CONFIG_KEY_0": f"url.{source}.insteadOf",
                "GIT_CONFIG_VALUE_0": "https://github.com/David-Martel/agent-hub",
                "GIT_CONFIG_KEY_1": "protocol.file.allow",
                "GIT_CONFIG_VALUE_1": "always",
            }
        )
        subprocess.run([git, "init", "-q", historical], check=True, env=self.env)
        subprocess.run(
            [git, "-C", historical, "remote", "add", "origin", str(source)],
            check=True,
            env=self.env,
        )
        stubs = {
            "id": 'case "$1" in -un) echo ci-agenthub;; -u) echo 2002;; esac',
            "chrt": 'shift 2; exec "$@"',
            "podman": f"""case "$1" in
image) echo 8a03877ccdf4d2554c99837e290b3254d185f954f82d0dcc9b258aa4fa78c5a7;;
run)
    if [ "${{QUALIFICATION_FAIL_TO_START:-0}}" = 1 ]; then
        echo start-failure >> "$QUALIFICATION_TRACE"
        exit 125
    fi
    while [ "$#" -gt 1 ]; do
        case "$1" in
            --name) printf 'name %s\\n' "$2" >> "$QUALIFICATION_TRACE";;
            --cidfile)
                printf '%s\\n' {QUALIFICATION_ID} > "$2"
                printf '%s\\n' "$2" > "$QUALIFICATION_TRACE.cidfile"
                : > "$QUALIFICATION_TRACE.running";;
            -v) printf 'mount %s\\n' "$2" >> "$QUALIFICATION_TRACE";;
        esac
        shift
    done
    if [ "${{QUALIFICATION_WAIT:-0}}" = 1 ]; then
        echo worker-ready >> "$QUALIFICATION_TRACE"
        exec sleep 4
    fi
    exit "${{QUALIFICATION_RUN_STATUS:-0}}";;
rm)
    printf 'rm %s\\n' "$*" >> "$QUALIFICATION_TRACE"
    cidfile=$(cat "$QUALIFICATION_TRACE.cidfile")
    [ -f "$QUALIFICATION_TRACE.running" ] || exit 73
    [ -d "$(dirname "$cidfile")/work/agent-hub/.git" ] || exit 73
    if [ "${{QUALIFICATION_REMOVE_STATUS:-0}}" = 0 ]; then
        rm -- "$cidfile" "$QUALIFICATION_TRACE.running"
    else
        exit "$QUALIFICATION_REMOVE_STATUS"
    fi;;
*) exit 70;;
esac""",
        }
        for name, body in stubs.items():
            path = binary / name
            path.write_text(f"#!/bin/sh\nset -eu\n{body}\n")
            path.chmod(0o700)

    def qualify(self, commit=None, **overrides):
        return subprocess.run(
            ["bash", CARRIER / "qualify.sh", commit or self.commit],
            check=False,
            env={**self.env, **overrides},
            capture_output=True,
            text=True,
            timeout=10,
        )

    def test_qualification_isolates_checkouts_and_removes_only_owned_cid(self):
        """Protect old work and distinguish trials using real Git and a Podman stub.

        Detects: a fixed mount or name, broad deletion or leftover scratch.
        Needs: Bash, Git and a disposable local qualification environment.
        Breadcrumb: config/fleet/minisforum-ms01-agenthub/qualify.sh.
        """
        for _ in range(2):
            result = self.qualify()
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.marker.read_text(), "keep\n")
        trace = self.trace.read_text().splitlines()
        names = {line for line in trace if line.startswith("name ")}
        workspace_mounts = {
            line
            for line in trace
            if line.endswith(":/home/runner/actions-runner/_work")
        }
        self.assertEqual(len(names), 2)
        self.assertEqual(len(workspace_mounts), 2)
        self.assertFalse(self.trace.with_suffix(".running").exists())
        self.assertEqual(
            [line.split()[-1] for line in trace if line.startswith("rm ")],
            [QUALIFICATION_ID, QUALIFICATION_ID],
        )
        self.assertEqual(list(self.scratch.glob("qualification.*/*")), [])

    def test_qualification_preserves_run_failure_when_container_cleanup_fails(self):
        """Protect failure diagnosis and keep scratch mounted by an owned container.

        Detects: replacing the run failure or deleting scratch after failed cleanup.
        Needs: Bash, Git and a Podman stub refusing exact-ID cleanup.
        Breadcrumb: config/fleet/minisforum-ms01-agenthub/qualify.sh.
        """
        result = self.qualify(
            QUALIFICATION_RUN_STATUS="37", QUALIFICATION_REMOVE_STATUS="125"
        )
        self.assertEqual(result.returncode, 37, result.stderr)
        self.assertIn("retaining scratch", result.stderr)
        self.assertEqual(
            len(list(self.scratch.glob("qualification.*/container.id"))), 1
        )
        self.assertTrue(self.trace.with_suffix(".running").exists())
        self.assertEqual(self.marker.read_text(), "keep\n")

    def test_qualification_unavailable_sha_stops_before_starting_a_container(self):
        """Protect exact source qualification using a local repo missing the request.

        Detects: falling back to a different HEAD after the requested fetch fails.
        Needs: Bash, Git and a real commit different from the requested SHA.
        Breadcrumb: config/fleet/minisforum-ms01-agenthub/qualify.sh.
        """
        result = self.qualify("b" * 40)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.trace.exists())
        self.assertEqual(list(self.scratch.glob("qualification.*/*")), [])

    def test_qualification_failed_start_cleans_only_scratch_without_a_cid(self):
        """Protect another container when Podman exits before creating a CID.

        Detects: name-based cleanup or swallowing a failed container start.
        Needs: Bash, Git and a Podman stub failing before writing any CID.
        Breadcrumb: config/fleet/minisforum-ms01-agenthub/qualify.sh.
        """
        result = self.qualify(QUALIFICATION_FAIL_TO_START="1")
        self.assertEqual(result.returncode, 125, result.stderr)
        self.assertEqual(self.trace.read_text(), "start-failure\n")
        self.assertEqual(self.marker.read_text(), "keep\n")
        self.assertEqual(list(self.scratch.glob("qualification.*/*")), [])

    def test_qualification_term_reclaims_only_the_interrupted_trial(self):
        """Protect ownership and cancellation when the outer supervisor receives TERM.

        Detects: overlapping runs, lost cleanup or swallowing the TERM status.
        Needs: Bash, Git and a Podman stub blocked after creating its CID receipt.
        Breadcrumb: config/fleet/minisforum-ms01-agenthub/qualify.sh.
        """
        with subprocess.Popen(
            ["bash", CARRIER / "qualify.sh", self.commit],
            env={**self.env, "QUALIFICATION_WAIT": "1"},
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        ) as process:
            deadline = time.monotonic() + 3
            try:
                while time.monotonic() < deadline and process.poll() is None:
                    if self.trace.exists() and "worker-ready" in self.trace.read_text():
                        break
                    time.sleep(0.02)
                else:
                    self.fail("qualification did not reach the owned container")
                blocked = self.qualify()
                self.assertEqual(blocked.returncode, 75, blocked.stderr)
                self.assertIn("another qualification is active", blocked.stderr)
                process.terminate()
                _, stderr = process.communicate(timeout=6)
            finally:
                if process.poll() is None:
                    process.kill()
            self.assertEqual(process.returncode, 143, stderr)
        removed = [
            line.split()[-1]
            for line in self.trace.read_text().splitlines()
            if line.startswith("rm ")
        ]
        self.assertEqual(removed, [QUALIFICATION_ID])
        self.assertFalse(self.trace.with_suffix(".running").exists())
        self.assertEqual(self.marker.read_text(), "keep\n")
        self.assertEqual(list(self.scratch.glob("qualification.*/*")), [])


if __name__ == "__main__":
    unittest.main()
