"""Fork code must never reach agent-hub's self-hosted runners or secrets.

Protects: the persistent self-hosted runners, and any repository secret, of this
PUBLIC repository.
Detects: a `pull_request` job on a runner that is not provably GitHub-hosted, or
one that reads `secrets.*`, without the job-level same-repository guard;
`pull_request_target` anywhere; `issue_comment` reaching such a job; and any
`workflow_run` job on such a runner. Only a single known GitHub-hosted label
counts as hosted (`is_self_hosted`); anything else fails closed. A
`workflow_run` job runs with the base repository's write token, and the
self-hosted runners' job-started admission hook refuses `workflow_run`
(sentinel-utils ci-runners/dtm-super-nuc/README.md, "Public-repository
admission"), so such a job would also never run there.
Needs: the checked-in workflow files only. Stdlib only, because this suite also
runs on hosted Windows without PyYAML.
Breadcrumb: .github/workflows/ci.yml (job `if:` guards); git-guard's
tests/37-workflow-fork-guard.t.sh holds the same contract for git-guard.

Why a guard even though the fork-PR approval policy is `all_external_contributors`:
approval is a human click on a diff, and after it GitHub runs the fork's code on
whatever runner the job names. The guard keeps fork pull requests on
GitHub-hosted runners only.
"""

from __future__ import annotations

import re
import unittest
from pathlib import Path

WORKFLOWS = Path(__file__).resolve().parents[2] / ".github" / "workflows"

GUARD = "github.event.pull_request.head.repo.full_name == github.repository"
# A conjunct of a job `if:` that keeps the job off fork pull requests: the
# same-repo guard as a disjunction, or an event test that excludes pull_request.
SAFE_CONJUNCTS = {
    f"github.event_name != 'pull_request' || {GUARD}",
    f"github.event.pull_request == null || {GUARD}",
    "github.event_name != 'pull_request'",
    "github.event_name == 'workflow_dispatch'",
    "github.event_name == 'push'",
    "github.event_name == 'schedule'",
}
UNGUARDED = "lacks the same-repo guard"


def _strip_expr(text: str) -> str:
    text = " ".join(text.split())
    if text.startswith("${{") and text.endswith("}}"):
        text = text[3:-2].strip()
    return text


def _split_top(expr: str, op: str) -> list[str]:
    """Split on a top-level operator and drop one layer of enclosing parentheses."""
    parts, depth, start, i = [], 0, 0, 0
    while i < len(expr):
        ch = expr[i]
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        elif expr.startswith(op, i) and depth == 0:
            parts.append(expr[start:i])
            start = i + len(op)
            i += len(op) - 1
        i += 1
    parts.append(expr[start:])
    return [_unwrap(part) for part in parts]


def _unwrap(part: str) -> str:
    """Drop parentheses only when one pair encloses the whole expression.

    `(a || b) && c()` starts with `(` and ends with `)` but is not enclosed.
    """
    part = part.strip()
    while part.startswith("(") and part.endswith(")"):
        depth = 0
        for k, ch in enumerate(part):
            depth += ch == "("
            depth -= ch == ")"
            if depth == 0 and k < len(part) - 1:
                return part
        part = part[1:-1].strip()
    return part


def is_guarded(if_expr: str) -> bool:
    """True only when the whole condition is false for every fork pull request.

    `||` binds looser than `&&`, so a top-level disjunction is guarded only when it
    IS one of the complete guard forms: any other branch could admit a fork on its
    own (codex review of #237). Otherwise one conjunct must be a guard.
    """
    expr = _unwrap(_strip_expr(if_expr))
    if len(_split_top(expr, "||")) > 1:
        return expr in SAFE_CONJUNCTS
    return any(c in SAFE_CONJUNCTS for c in _split_top(expr, "&&"))


def _indent(line: str) -> int:
    return len(line) - len(line.lstrip())


def _strip_comment(line: str) -> str:
    """Drop a YAML comment: `#` at line start or after whitespace, outside quotes.

    Without this, `runs-on: # note` read the comment as the value, `  a: # note`
    dropped the job, and a column-0 comment ended the `on:`/`jobs:` scan, each
    passing a self-hosted job unchecked (gemini review of #282).
    """
    quote = ""
    for i, ch in enumerate(line):
        if quote:
            if ch == quote:
                quote = ""
        elif ch in "'\"":
            quote = ch
        elif ch == "#" and (i == 0 or line[i - 1] in " \t"):
            return line[:i].rstrip()
    return line


def _block_value(lines: list[str], i: int, indent: int) -> tuple[str, int]:
    """A scalar that may continue on deeper lines (plain, or `>`/`|` folded)."""
    _, _, rest = lines[i].strip().partition(":")
    rest = rest.strip()
    vals = [] if rest in {">", "|", ">-", "|-", ""} else [rest]
    j = i + 1
    while j < len(lines) and (not lines[j].strip() or _indent(lines[j]) > indent):
        if lines[j].strip() and not lines[j].strip().startswith("#"):
            vals.append(lines[j].strip())
        j += 1
    # YAML also allows a block sequence at the key's own indent (`runs-on:` then
    # `- self-hosted` on the same column). Skipping it read runs-on as empty and
    # passed a self-hosted job (codex review of #237).
    if not rest:
        while j < len(lines) and (
            not lines[j].strip()
            or (_indent(lines[j]) == indent and lines[j].lstrip().startswith("- "))
        ):
            if lines[j].strip():
                vals.append(lines[j].strip())
            j += 1
    return " ".join(vals), j


def _trigger_names(rest: str) -> set[str]:
    names = (t.strip(" []'\"") for t in rest.split(","))
    return {t for t in names if t}


def parse_workflow(text: str) -> tuple[set[str], dict[str, dict[str, str]]]:
    """Triggers and, per job, its `runs-on`, `if` and full text.

    Fits this repository's style: two-space indentation, `on:` inline or as a
    mapping, and jobs under a top-level `jobs:`. Structure is read from
    comment-stripped lines; a job's `text` keeps the raw lines, so a ` #` inside
    a shell step cannot hide a `secrets.` reference from the check.
    """
    raw = text.splitlines()
    lines = [_strip_comment(line) for line in raw]
    triggers: set[str] = set()
    jobs: dict[str, dict[str, str]] = {}
    i = 0
    while i < len(lines):
        line = lines[i]
        if re.match(r"^(on|\"on\"|'on'):", line):
            triggers |= _trigger_names(line.split(":", 1)[1].strip())
            j = i + 1
            while j < len(lines) and (not lines[j].strip() or lines[j][0] == " "):
                m = re.match(r"^  ([A-Za-z_]+):", lines[j])
                m = m or re.match(r"^  - ([A-Za-z_]+)\s*$", lines[j])
                if m:
                    triggers.add(m.group(1))
                j += 1
            i = j
            continue
        if line.startswith("jobs:"):
            j = i + 1
            current = None
            while j < len(lines) and (not lines[j].strip() or lines[j][0] == " "):
                m = re.match(r"^  ([A-Za-z0-9_-]+):\s*$", lines[j])
                if m:
                    current = m.group(1)
                    jobs[current] = {"runs-on": "", "if": "", "text": ""}
                    j += 1
                    continue
                if current is not None:
                    jobs[current]["text"] += raw[j] + "\n"
                    k = re.match(r"^    (runs-on|if):", lines[j])
                    if k:
                        value, nxt = _block_value(lines, j, 4)
                        jobs[current][k.group(1)] = value
                        for extra in raw[j + 1 : nxt]:
                            jobs[current]["text"] += extra + "\n"
                        j = nxt
                        continue
                j += 1
            i = j
            continue
        i += 1
    return triggers, jobs


# GitHub-hosted image labels (case-insensitive, as GitHub matches them).
HOSTED_LABEL = re.compile(
    r"(?i)^(ubuntu-(latest|slim|\d+\.\d+(-arm)?)"
    r"|windows-(latest|\d{4}|11-arm)"
    r"|macos-(latest|\d+)(-(large|xlarge|intel))?)$"
)


def is_self_hosted(runs_on: str) -> bool:
    """False only for one known GitHub-hosted label; everything else fails closed.

    A runner needs no `self-hosted` label to be self-hosted: custom labels alone
    (`[Linux, X64, agent-hub-local]`), a runner group (`group: Default`), a case
    variant (`Self-Hosted`), an expression, or an empty value (a reusable-workflow
    `uses:` job, whose runner is chosen in the callee) can all land on one
    (gemini review of #282). So the checker names what is hosted, not what isn't.
    """
    labels = [t.strip(" []'\"-") for t in runs_on.split(",")]
    labels = [t for t in labels if t]
    return not (len(labels) == 1 and HOSTED_LABEL.match(labels[0]))


def violations(name: str, text: str) -> list[str]:
    triggers, jobs = parse_workflow(text)
    found = []
    if "pull_request_target" in triggers:
        found.append(f"{name}: pull_request_target runs fork code with base secrets")
    for job, spec in jobs.items():
        where = f"{name}:{job}"
        self_hosted = is_self_hosted(spec["runs-on"])
        if self_hosted and "issue_comment" in triggers:
            found.append(f"{where}: issue_comment starts a self-hosted job")
        body = spec["text"]
        if self_hosted and "workflow_run" in triggers:
            found.append(f"{where}: workflow_run starts a self-hosted job")
        exposed = self_hosted or "secrets." in body
        if "pull_request" in triggers and exposed and not is_guarded(spec["if"]):
            found.append(f"{where}: pull_request job {UNGUARDED}")
    return found


HEAD = "on:\n  pull_request:\n  push:\njobs:\n"
UNSAFE = {
    "unguarded self-hosted": HEAD + "  a:\n    runs-on: [self-hosted, Linux]\n",
    "expression runs-on": HEAD + "  a:\n    runs-on: ${{ fromJSON(matrix.r) }}\n",
    "secret on hosted": HEAD
    + "  a:\n    runs-on: ubuntu-latest\n    steps:\n"
    + "      - run: echo ${{ secrets.T }}\n",
    "or-weakened guard": HEAD
    + "  a:\n    runs-on: [self-hosted]\n"
    + "    if: ${{ always() || github.event_name != 'pull_request' }}\n",
    "pull_request_target": "on:\n  pull_request_target:\njobs:\n"
    + "  a:\n    runs-on: ubuntu-latest\n",
    "issue_comment": "on:\n  issue_comment:\njobs:\n"
    + "  a:\n    runs-on: [self-hosted]\n",
    "or after and": HEAD
    + "  a:\n    runs-on: [self-hosted]\n"
    + "    if: github.event_name == 'pull_request' || github.event_name == 'push'"
    + " && github.event_name != 'pull_request'\n",
    "sequence at key indent": HEAD
    + "  a:\n    runs-on:\n    - self-hosted\n    - Linux\n",
    "workflow_run checkout": "on:\n  workflow_run:\njobs:\n"
    + "  a:\n    runs-on: [self-hosted]\n    steps:\n"
    + "      - uses: actions/checkout@v7\n",
    # dependabot-automerge.yml's decide job before it moved to ubuntu-latest:
    # no checkout, but a write token on a runner whose admission hook refuses it.
    "workflow_run without checkout": "on:\n  workflow_run:\n"
    + "  workflow_dispatch:\njobs:\n  decide:\n    runs-on:\n"
    + "    - self-hosted\n    - Linux\n    - X64\n    steps:\n"
    + "      - run: gh pr merge 1\n",
    # gemini review of #282, P1 1: self-hosted without the `self-hosted` label.
    "custom labels only": HEAD + "  a:\n    runs-on: [Linux, X64, agent-hub-local]\n",
    "runner group block": HEAD + "  a:\n    runs-on:\n      group: Default\n",
    "runner group flow": HEAD + "  a:\n    runs-on: { group: Default }\n",
    "case variant": HEAD + "  a:\n    runs-on: [Self-Hosted, Linux]\n",
    # gemini review of #282, P1 2: comments that hid runs-on or a whole job.
    "inline comment on runs-on": HEAD
    + "  a:\n    runs-on: # note\n    - self-hosted\n",
    "inline comment before expression sequence": HEAD
    + "  a:\n    runs-on: # note\n    - ${{ matrix.r }}\n",
    "comment line before sequence": HEAD
    + "  a:\n    runs-on:\n    # pick one\n    - self-hosted\n",
    "inline comment on job header": HEAD + "  a: # note\n    runs-on: [self-hosted]\n",
    "column-0 comment in jobs": HEAD + "# lint\n  a:\n    runs-on: [self-hosted]\n",
    "column-0 comment in on": "on:\n# triggers\n  pull_request:\njobs:\n"
    + "  a:\n    runs-on: [self-hosted]\n",
    # gemini review of #282, P2: workflow_run reaching a runner that is not
    # provably hosted, through an expression or a reusable-workflow callee.
    "workflow_run expression runs-on": "on:\n  workflow_run:\njobs:\n"
    + "  a:\n    runs-on: ${{ matrix.r }}\n",
    "workflow_run reusable workflow": "on:\n  workflow_run:\njobs:\n"
    + "  a:\n    uses: ./.github/workflows/ci.yml\n",
    # Actions interpolates the expression before the shell sees the `#`, so the
    # secret reaches the script; comment stripping must not hide it.
    "secret after a shell hash": HEAD
    + "  a:\n    runs-on: ubuntu-latest\n    steps:\n"
    + "      - run: echo x #${{ secrets.T }}\n",
}
GUARDED = (
    HEAD
    + "  a:\n    runs-on: [self-hosted, Linux]\n"
    + f"    if: github.event_name != 'pull_request' || {GUARD}\n"
    + "  b:\n    runs-on: [self-hosted]\n"
    + "    if: ${{ github.event_name != 'pull_request' && !cancelled() }}\n"
    + "  c:\n    runs-on: ubuntu-latest\n"
    + "  d:\n    runs-on:\n    - self-hosted\n"
    + f"    if: (github.event_name != 'pull_request' || {GUARD}) && !cancelled()\n"
    # Hosted jobs with comments and a case variant stay hosted, and a ` #`
    # inside a quoted value is not a comment.
    + "  e: # hosted\n    runs-on: ubuntu-latest # pinned image\n"
    + "  f:\n    runs-on: [Windows-Latest]\n"
    + "  g:\n    runs-on:\n    # one label\n    - ubuntu-24.04\n"
    + "    steps:\n      - run: echo 'a # b'\n"
)
# A workflow_run job on a GitHub-hosted runner is the sanctioned shape.
GUARDED_WORKFLOW_RUN = (
    "on:\n  workflow_run:\njobs:\n  decide:\n    runs-on: ubuntu-latest\n"
    "    steps:\n      - run: gh pr merge 1\n"
)


class WorkflowForkGuardTest(unittest.TestCase):
    def test_fork_code_reaches_no_self_hosted_runner_or_secret(self) -> None:
        """Protects/Detects: see the module docstring. Lists each unguarded job."""
        files = sorted(WORKFLOWS.glob("*.yml")) + sorted(WORKFLOWS.glob("*.yaml"))
        self.assertTrue(files, f"no workflows under {WORKFLOWS}")
        problems = []
        for path in files:
            problems += violations(path.name, path.read_text(encoding="utf-8"))
        self.assertEqual(problems, [], "\n".join(problems))

    def test_checker_refuses_each_unsafe_shape_and_passes_a_guarded_one(self) -> None:
        """Protects: the checker itself. Detects: a check that cannot fail.

        Each unsafe fixture must be refused on its own (negative cases); the
        guarded fixture must pass (positive control).
        """
        for label, text in UNSAFE.items():
            with self.subTest(label):
                self.assertTrue(violations("fixture.yml", text), label)
        self.assertEqual(violations("fixture.yml", GUARDED), [])
        self.assertEqual(violations("fixture.yml", GUARDED_WORKFLOW_RUN), [])


if __name__ == "__main__":
    unittest.main()
