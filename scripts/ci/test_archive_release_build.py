"""Tests for archive_release_build.py and the CI job and upload steps that use it.

Breadcrumb: scripts/ci/archive_release_build.py; ci.yml `build-release` upload and
`archive-release-build` job; release.yml platform uploads and `publish` job.
"""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import re
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import archive_release_build as arb

REPO_ROOT = Path(__file__).resolve().parents[2]
REVISION = "a" * 40
NAMES = ("agent-bus-linux-x64", "agent-bus-linux-arm64-1")


def make_artifact(source: Path, name: str, revision: str = REVISION) -> dict[str, str]:
    artifact = source / name
    artifact.mkdir(parents=True)
    hashes = {}
    for binary in arb.BINARIES:
        data = f"{name}/{binary}\n".encode()
        (artifact / binary).write_bytes(data)
        hashes[binary] = hashlib.sha256(data).hexdigest()
    (artifact / arb.HASH_FILE).write_text(
        "".join(f"{hashes[b]}  {b}\n" for b in arb.BINARIES), encoding="utf-8"
    )
    (artifact / arb.PROVENANCE_FILE).write_text(
        f"commit={revision}\nrunner=test\n", encoding="utf-8"
    )
    return hashes


def run(source: Path, dest: Path, *extra: str) -> tuple[int, str]:
    stderr = io.StringIO()
    with contextlib.redirect_stderr(stderr), contextlib.redirect_stdout(io.StringIO()):
        code = arb.main(
            [
                "--source",
                str(source),
                "--dest-root",
                str(dest),
                "--run-id",
                "41",
                "--attempt",
                "2",
                "--job",
                "build-release",
                "--revision",
                REVISION,
                *extra,
            ]
        )
    return code, stderr.getvalue()


class ArchiveTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(
            lambda: __import__("shutil").rmtree(self.tmp, ignore_errors=True)
        )
        self.source = self.tmp / "download"
        self.dest = self.tmp / "archive"
        self.final = self.dest / "41" / "2" / "build-release"

    def test_verified_artifacts_are_copied_with_a_read_back_manifest(self) -> None:
        """Protects: the dtm-p1gen7 archive holds byte-identical Release Build output.

        Detects: a copy that drops a file, a manifest whose hashes are not the archived
        bytes, or an archive path that is not <run>/<attempt>/<job>/<artifact>.
        Needs: a temporary directory only.
        Breadcrumb: archive_release_build.archive; ci.yml archive-release-build.
        """
        hashes = {name: make_artifact(self.source, name) for name in NAMES}
        code, err = run(self.source, self.dest, *[f"--require={n}" for n in NAMES])
        self.assertEqual((code, err), (0, ""))
        manifest = json.loads(
            (self.final / "manifest.json").read_text(encoding="utf-8")
        )
        self.assertEqual(manifest["revision"], REVISION)
        self.assertEqual((manifest["run_id"], manifest["run_attempt"]), (41, 2))
        self.assertEqual(sorted(manifest["artifacts"]), sorted(NAMES))
        for name in NAMES:
            files = manifest["artifacts"][name]["files"]
            self.assertEqual(
                sorted(files),
                sorted([*arb.BINARIES, arb.HASH_FILE, arb.PROVENANCE_FILE]),
            )
            for file, entry in files.items():
                self.assertEqual(
                    entry["sha256"], arb.sha256_file(self.final / name / file)
                )
            for binary in arb.BINARIES:
                self.assertEqual(files[binary]["sha256"], hashes[name][binary])
        self.assertEqual(
            sorted(p.name for p in self.final.parent.iterdir()), ["build-release"]
        )

    def test_hash_mismatch_fails_and_leaves_no_archive(self) -> None:
        """Protects: a corrupted or substituted binary never reaches the archive.

        Detects: the job passing when a binary differs from artifact-sha256.txt, or a
        partial staging directory left behind. Positive control: the same tree passes
        before the byte is changed.
        Needs: a temporary directory only.
        Breadcrumb: archive_release_build.verify_artifact.
        """
        make_artifact(self.source, NAMES[0])
        arb.verify_artifact(self.source / NAMES[0], REVISION)
        (self.source / NAMES[0] / "agent-bus-http").write_bytes(b"tampered\n")
        code, err = run(self.source, self.dest)
        self.assertEqual(code, 1)
        self.assertIn("agent-bus-http sha256", err)
        self.assertFalse(self.dest.exists() and any(self.dest.rglob("*")))

    def test_an_existing_archive_is_never_overwritten(self) -> None:
        """Protects: an archived run attempt is immutable.

        Detects: a re-run or a colliding run id replacing archived bytes.
        Needs: a temporary directory only.
        Breadcrumb: archive_release_build.archive final.exists check.
        """
        make_artifact(self.source, NAMES[0])
        self.final.mkdir(parents=True)
        (self.final / "keep").write_text("original\n", encoding="utf-8")
        code, err = run(self.source, self.dest)
        self.assertEqual(code, 1)
        self.assertIn("never overwritten", err)
        self.assertEqual(sorted(p.name for p in self.final.iterdir()), ["keep"])
        self.assertEqual(
            sorted(p.name for p in self.final.parent.iterdir()), ["build-release"]
        )

    def test_missing_required_artifact_and_wrong_provenance_fail(self) -> None:
        """Protects: a successful Release Build is archived completely, for this commit.

        Detects: an upload that silently failed (the upload step is continue-on-error),
        provenance from another commit, and a hash list that omits a binary.
        Needs: a temporary directory only.
        Breadcrumb: archive_release_build --require; verify_artifact provenance
        and list checks.
        """
        make_artifact(self.source, NAMES[0])
        code, err = run(self.source, self.dest, f"--require={NAMES[1]}")
        self.assertEqual(code, 1)
        self.assertIn("required artifacts are missing", err)

        other = self.tmp / "other"
        make_artifact(other, NAMES[0], revision="b" * 40)
        code, err = run(other, self.dest)
        self.assertEqual(code, 1)
        self.assertIn("provenance commit", err)

        short = self.tmp / "short"
        make_artifact(short, NAMES[0])
        listing = short / NAMES[0] / arb.HASH_FILE
        listing.write_text(
            listing.read_text(encoding="utf-8").splitlines()[0] + "\n", encoding="utf-8"
        )
        code, err = run(short, self.dest)
        self.assertEqual(code, 1)
        self.assertIn("expected", err)
        self.assertFalse(self.final.exists())

    def test_no_artifacts_and_nothing_required_is_a_no_op(self) -> None:
        """Protects: a run whose Release Build failed everywhere invents no archive.

        Detects: an empty archive directory created for a run with nothing to keep.
        Needs: a temporary directory only.
        Breadcrumb: archive_release_build.archive early return.
        """
        self.assertEqual(run(self.source, self.dest), (0, ""))
        self.assertFalse(self.dest.exists())

    def test_loose_files_in_the_source_fail_instead_of_archiving_nothing(self) -> None:
        """Protects: a download that extracted an artifact straight into the source
        directory (no name directory) being noticed, not mistaken for an empty run.

        Detects: archive() skipping files directly under the source and reporting
        that there is nothing to archive, which silently loses the surviving leg.
        Needs: a temporary directory only.
        Breadcrumb: archive_release_build.archive, before the empty-source return.
        """
        self.source.mkdir(parents=True, exist_ok=True)
        (self.source / "agent-bus").write_bytes(b"binary")
        code, message = run(self.source, self.dest)
        self.assertEqual(code, 1)
        self.assertIn("loose", message)
        self.assertFalse(self.dest.exists())


def step_block(source: str, name: str) -> str:
    match = re.search(
        rf"(?m)^      - uses: actions/upload-artifact@\S+\n(?:        .*\n)*?"
        rf"          name: {re.escape(name)}\n(?:          .*\n)*",
        source,
    )
    return match[0] if match else ""


def job_block(source: str, job: str) -> str:
    match = re.search(rf"(?ms)^  {re.escape(job)}:\n(.*?)(?=^  \S|\Z)", source)
    return match[1] if match else ""


def best_effort_one_day(block: str) -> bool:
    return (
        "        continue-on-error: true\n" in block
        and re.search(r"(?m)^          retention-days: 1$", block) is not None
    )


class WorkflowContractTests(unittest.TestCase):
    ci = (REPO_ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
    release = (REPO_ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")

    def test_transport_uploads_are_best_effort_and_kept_one_day(self) -> None:
        """Protects: a GitHub artifact quota cannot turn a build red, and GitHub keeps
        transport copies for one day only (owner direction 2026-10-29).

        Detects: continue-on-error or retention-days 1 dropped from the Release Build
        upload in ci.yml or from either release.yml upload. Positive control: the
        checker rejects the block once retention is raised to 2.
        Needs: the actual ci.yml and release.yml.
        Breadcrumb: ci.yml build-release upload; release.yml windows-x64 and
        linux uploads.
        """
        block = step_block(self.ci, "agent-bus-${{ matrix.name }}")
        self.assertTrue(block)
        self.assertTrue(best_effort_one_day(block), block)
        raised = block.replace("retention-days: 1\n", "retention-days: 2\n")
        self.assertFalse(best_effort_one_day(raised))

    def test_release_uploads_are_fatal_and_kept_one_day(self) -> None:
        """Protects: a release never publishes a partial set, because a failed
        platform upload fails its job and the publish job needs every platform.

        Detects: continue-on-error returning to either release.yml upload step, or
        retention-days leaving 1. The check failed against the best-effort steps
        before they were made fatal.
        Needs: the actual release.yml.
        Breadcrumb: release.yml windows-x64 and linux uploads; publish needs.
        """
        blocks = {
            "release windows-x64": step_block(self.release, "agent-bus-windows-x64"),
            "release linux": step_block(self.release, "agent-bus-${{ matrix.name }}"),
        }
        for label, block in blocks.items():
            with self.subTest(label):
                self.assertTrue(block, label)
                self.assertNotIn("continue-on-error", block)
                self.assertRegex(block, r"(?m)^          retention-days: 1$")

    def test_privileged_release_publisher_uses_standard_hosted_linux(self) -> None:
        """Protects: the release-write token stays off persistent fleet runners.

        Detects: routing the publisher to any self-hosted runner, skipping a
        platform dependency, or changing how current-run artifacts reach publication.
        Needs: the actual release.yml. No runner, secrets, or network access needed.
        Breadcrumb: .github/workflows/release.yml `publish` and platform jobs.
        """
        job = job_block(self.release, "publish")
        self.assertEqual(re.findall(r"(?m)^    runs-on: (.*)$", job), ["ubuntu-24.04"])
        self.assertIn("    needs: [windows-x64, linux]\n", job)
        self.assertIn("    permissions:\n      contents: write\n", job)
        download = (
            "      - uses: actions/download-artifact@v8\n"
            "        with:\n"
            "          pattern: agent-bus-*\n"
            "          path: dist\n"
            "          merge-multiple: true\n"
        )
        self.assertIn(download, job)
        self.assertIn("          files: dist/*\n", job)

    def test_native_smoke_job_never_runs_fork_code_on_the_workstation_runner(
        self,
    ) -> None:
        """Protects: the owner's workstation runner never executes fork pull requests.

        Detects: the fork guard being removed from smoke-functional, the job losing
        its needs dependency, or the guard being rewritten into a form that no
        longer compares the head repository with the base repository. Positive
        control: the same checks reject the job once the guard line is deleted.
        Needs: the actual ci.yml; no network, services or runner.
        Breadcrumb: ci.yml smoke-functional; owner decision 2026-11-02.
        """
        guard = (
            "    if: ${{ github.event.pull_request == null || "
            "github.event.pull_request.head.repo.full_name == github.repository }}\n"
        )

        def guarded(job: str) -> bool:
            return (
                guard in job
                and "    needs: [windows]\n" in job
                and "    runs-on: [self-hosted, Windows, X64, agent-hub-native-smoke]\n"
                in job
            )

        job = job_block(self.ci, "smoke-functional")
        self.assertTrue(job, "smoke-functional job must exist")
        self.assertTrue(guarded(job))
        self.assertEqual(job.count("\n    if:"), 1)
        self.assertFalse(guarded(job.replace(guard, "")))

    def test_windows_ci_uses_the_local_build_role_and_provisioned_cache(self) -> None:
        """Protects: native CI on the dedicated local build role with a qualified cache.

        Detects: hosted or generic placement, fork PR admission, excess token access,
        checkout credential retention, or bypassed native cache setup.
        Needs: the checked-in CI workflow. No Windows host or credentials needed.
        Breadcrumb: .github/workflows/ci.yml `windows` and scripts/ci/setup-rust.ps1.
        """
        route = "    runs-on: [self-hosted, Windows, X64, agent-hub-windows-build]\n"
        guard = (
            "    if: github.event_name != 'pull_request' || "
            "github.event.pull_request.head.repo.full_name == github.repository\n"
        )
        checkout = (
            "      - uses: actions/checkout@v7\n"
            "        with:\n"
            "          persist-credentials: false\n"
        )
        permissions = "    permissions:\n      contents: read\n"
        setup = "        run: ./scripts/ci/setup-rust.ps1\n"

        def qualified(job: str) -> bool:
            return (
                "    name: Windows Build And Unit Tests\n" in job
                and job.count("\n    runs-on:") == 1
                and job.count("\n    if:") == 1
                and route in job
                and guard in job
                and re.findall(r"(?m)^    permissions:\n(?:      [^\n]*\n)+", job)
                == [permissions]
                and checkout in job
                and setup in job
                and "install-hosted-windows-sccache.ps1" not in job
            )

        job = job_block(self.ci, "windows")
        self.assertTrue(
            qualified(job), "Windows CI must use the qualified local build role"
        )
        for original, replacement in (
            (route, "    runs-on: windows-latest\n"),
            (route, "    runs-on: [self-hosted, Windows, X64]\n"),
            (guard, ""),
            (permissions, permissions.replace("read", "write")),
            (permissions, permissions + "      actions: write\n"),
            (checkout, checkout.replace("false", "true")),
            (setup, "        run: ./scripts/ci/install-hosted-windows-sccache.ps1\n"),
            (
                setup,
                setup
                + "        run: ./scripts/ci/install-hosted-windows-sccache.ps1\n",
            ),
        ):
            with self.subTest(replacement=replacement):
                self.assertIn(original, job)
                self.assertFalse(qualified(job.replace(original, replacement, 1)))

    def test_archive_job_verifies_every_release_build_on_dtm_p1gen7(self) -> None:
        """Protects: every Release Build leg is hash-verified into the p1gen7 archive.

        Detects: the archive job moving off the dtm-p1gen7 runner, losing its
        dependency on build-release, running the helper without -I, or a matrix leg
        that the --require list does not name.
        Needs: the actual ci.yml.
        Breadcrumb: ci.yml archive-release-build; build-release matrix.
        """
        job = job_block(self.ci, "archive-release-build")
        self.assertIn(
            "    runs-on: [self-hosted, Windows, X64, agent-hub-native-smoke]\n", job
        )
        self.assertIn("    needs: [build-release]\n", job)
        # One download per leg, into its own directory, so a lone surviving artifact
        # keeps its name (a pattern download extracts a single match directly into
        # the target and drops the directory the archive keys on).
        self.assertNotIn("pattern:", job)
        for leg in ("linux-x64", "linux-arm64-1", "linux-arm64-2"):
            self.assertIn(
                "      - uses: actions/download-artifact@v8\n"
                "        continue-on-error: true\n"
                "        with:\n"
                f"          name: agent-bus-{leg}\n"
                f"          path: ci-artifacts/release-build/agent-bus-{leg}\n",
                job,
            )
        self.assertIn("python -I -B scripts/ci/archive_release_build.py", job)
        self.assertIn(r"C:\codedev\agent-hub-artifacts\ci", job)
        matrix = re.search(
            r"(?m)^        name: \[([^\]]+)\]$", job_block(self.ci, "build-release")
        )
        self.assertIsNotNone(matrix)
        legs = [leg.strip() for leg in matrix[1].split(",")]
        self.assertEqual(legs, ["linux-x64", "linux-arm64-1", "linux-arm64-2"])
        required = re.findall(r"'--require', '(agent-bus-linux-[a-z0-9-]+)'", job)
        self.assertEqual(required, [f"agent-bus-{leg}" for leg in legs])
        # The ARM64 legs are opt-in (2026-11-12): excluded unless
        # AGENT_HUB_ARM64_CAPACITY is `available`, and the archive requires them
        # only under the same condition.
        self.assertIn(
            "vars.AGENT_HUB_ARM64_CAPACITY == 'available'",
            job_block(self.ci, "build-release"),
        )
        self.assertIn("if ($env:ARM64_CAPACITY -ceq 'available') {", job)
        self.assertIn("ARM64_CAPACITY: ${{ vars.AGENT_HUB_ARM64_CAPACITY }}", job)

    def test_archive_job_and_its_upload_skip_pull_request_runs_together(self) -> None:
        """Protects: the archive job never waits on an artifact that PR runs do not
        upload (the quota fix skips the build-release upload on pull_request).

        Detects: the upload losing its pull_request skip, or the archive job losing
        the same condition, so PR runs fail on an empty download. Positive control:
        removing the condition from the archive job makes the check fail.
        Needs: the actual ci.yml.
        Breadcrumb: ci.yml build-release upload; archive-release-build if.
        """
        skip = "github.event_name != 'pull_request'"
        upload = step_block(self.ci, "agent-bus-${{ matrix.name }}")
        job = job_block(self.ci, "archive-release-build")
        self.assertIn(f"        if: {skip}\n", upload)
        self.assertRegex(job, rf"(?m)^    if: \$\{{\{{ {re.escape(skip)} && ")
        ungated = job.replace(f"{skip} && ", "")
        self.assertNotRegex(ungated, rf"(?m)^    if: \$\{{\{{ {re.escape(skip)} && ")

    def test_windows_native_manual_job_uses_active_windows_build_role(self) -> None:
        """Protects: manual workflow_dispatch Windows native validation routes to a live
        fleet runner role instead of the retired local-build label.

        Detects: a workflow_dispatch run stalling in queued state because no
        registered runner carries local-build (2026-12-15 run 49507863674), or retired
        local-build reappearing in ci.yml or .github/actionlint.yaml. Also catches a
        second build or Docker smoke on a build-only worker, or dropped validation.
        Mutations remove each dependency, restore duplicate work or retire the role.
        Needs: .github/workflows/ci.yml and .github/actionlint.yaml (no runner).
        Breadcrumb: .github/workflows/ci.yml windows-native and .github/actionlint.yaml.
        """
        route = "    runs-on: [self-hosted, Windows, X64, agent-hub-windows-build]\n"
        trigger = "    if: github.event_name == 'workflow_dispatch'\n"
        actionlint = (REPO_ROOT / ".github" / "actionlint.yaml").read_text(
            encoding="utf-8"
        )

        def valid(job: str, ci_text: str, lint_text: str) -> bool:
            build = job_block(ci_text, "windows")
            smoke = job_block(ci_text, "smoke-functional")

            def mandatory_step(block: str, command: str) -> bool:
                steps = [
                    step for step in block.split("\n      - ")[1:] if command in step
                ]
                return len(steps) == 1 and not re.search(
                    r"(?m)^        (if|continue-on-error):", steps[0]
                )

            return (
                "    name: Windows Native Validation (manual)\n" in job
                and job.count("\n    runs-on:") == 1
                and route in job
                and trigger in job
                and "\n  workflow_dispatch: {}\n" in ci_text
                and "    needs: [windows, smoke-functional]\n" in job
                and "$env:BUILD_RESULT -ne 'success' -or $env:SMOKE_RESULT -ne 'success'"
                in job
                and "cargo build" not in job
                and "isolated-services.py" not in job
                and "test-agent-client-config-validator.ps1" not in job
                and "needs.windows.result" in job
                and "needs.smoke-functional.result" in job
                and mandatory_step(
                    build, "cargo build --locked --release --workspace --bins"
                )
                and mandatory_step(
                    build, "./scripts/test-agent-client-config-validator.ps1"
                )
                and "    needs: [windows]\n" in smoke
                and "agent-hub-native-smoke]" in smoke
                and mandatory_step(smoke, "Native artifact hash mismatch")
                and mandatory_step(smoke, "isolated-services.py smoke")
                and "local-build" not in ci_text
                and "local-build" not in lint_text
            )

        job = job_block(self.ci, "windows-native")
        self.assertTrue(
            valid(job, self.ci, actionlint),
            "windows-native must reuse the validated Windows build and smoke jobs",
        )
        self.assertFalse(
            valid(
                job.replace(
                    route,
                    "    runs-on: [self-hosted, Windows, X64, local-build]\n",
                    1,
                ),
                self.ci,
                actionlint,
            )
        )
        for name in (
            "Validate configured shipping native MCP executable",
            "Native CLI and HTTP against owned disposable fixtures",
        ):
            changed = self.ci.replace(
                f"- name: {name}\n", f"- name: {name}\n        if: false\n"
            )
            self.assertFalse(valid(job, changed, actionlint), name)
        for partial in ("[windows]", "[smoke-functional]"):
            self.assertFalse(
                valid(
                    job.replace("[windows, smoke-functional]", partial),
                    self.ci,
                    actionlint,
                )
            )
        for duplicate in (
            "cargo build",
            "isolated-services.py smoke",
            "test-agent-client-config-validator.ps1",
        ):
            self.assertFalse(
                valid(job + f"      - run: {duplicate}\n", self.ci, actionlint)
            )
        for required in (
            "cargo build --locked --release --workspace --bins",
            "./scripts/test-agent-client-config-validator.ps1",
            "workflow_dispatch: {}",
            "-or $env:SMOKE_RESULT",
            "needs.windows.result",
            "needs.smoke-functional.result",
            "agent-hub-native-smoke]",
            "Native artifact hash mismatch",
            "isolated-services.py smoke",
        ):
            changed = self.ci.replace(required, "")
            self.assertFalse(
                valid(job_block(changed, "windows-native"), changed, actionlint),
                required,
            )
        self.assertFalse(valid(job, self.ci + "\n# local-build\n", actionlint))
        self.assertFalse(valid(job, self.ci, actionlint + "    - local-build\n"))


if __name__ == "__main__":
    unittest.main()
