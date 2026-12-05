#!/usr/bin/env bash
# Qualification of the ms01 ci-agenthub carrier BEFORE registration. Run as ci-agenthub:
#   sudo -u ci-agenthub env HOME=/srv/workspaces/ci-agenthub bash qualify.sh <agent-hub-commit>
# It starts the runner image UNREGISTERED with the unit's isolation flags (keep-id, the account's own
# Podman socket, cores, memory, idle priority), as the `runner` user a job runs as, and runs the bodies of agent-hub's three `docker`-label
# jobs from .github/workflows/ci.yml at that commit: docker-x64, test-integration and test-history.
# It never talks to GitHub Actions, so no real job can land on a half-qualified runner.
set -euo pipefail
commit=${1:?usage: qualify.sh <agent-hub-commit>}
[[ "$commit" =~ ^[0-9a-f]{40}$ ]] || { echo "commit must be a full lowercase SHA" >&2; exit 64; }
[ "$(id -un)" = ci-agenthub ] || { echo "run as ci-agenthub" >&2; exit 77; }
XDG_RUNTIME_DIR=/run/user/$(id -u)
export XDG_RUNTIME_DIR
CORES=${CORES:-4-7}
MEMORY=${MEMORY:-12G}
image_id=8a03877ccdf4d2554c99837e290b3254d185f954f82d0dcc9b258aa4fa78c5a7
observed_image=$(timeout --kill-after=5s 30s podman image inspect --format '{{.Id}}' localhost/vigil-utils-runner:latest)
[ "${observed_image#sha256:}" = "$image_id" ] || { echo "qualification image differs from the pinned runner image" >&2; exit 65; }

umask 077
scratch_root="$HOME/ci-scratch"
mkdir -p -- "$scratch_root"
# The job bodies intentionally share the account's BuildKit cache and check for
# fixture leaks. Serialize qualification without borrowing a prior checkout.
exec 9>"$scratch_root/qualification.lock"
flock -n 9 || { echo "another qualification is active" >&2; exit 75; }
qual=$(mktemp -d "$scratch_root/qualification.XXXXXXXX")
work="$qual/work"
checkout="$work/agent-hub"
cidfile="$qual/container.id"
worker_pid=

# shellcheck disable=SC2329  # The EXIT trap invokes this function.
cleanup() {
  local status=$? container_id
  trap - EXIT HUP INT TERM
  if [ -n "$worker_pid" ]; then
    kill -TERM "$worker_pid" 2>/dev/null || true
    wait "$worker_pid" 2>/dev/null || true
  fi
  # Podman normally removes the CID file with the container. If it remains,
  # remove only the recorded full ID before releasing its bind mount.
  if [ -e "$cidfile" ]; then
    if ! container_id=$(cat -- "$cidfile") ||
       ! [[ "$container_id" =~ ^[0-9a-f]{64}$ ]] ||
       ! timeout --kill-after=5s 45s podman rm --force --ignore "$container_id" >/dev/null; then
      printf 'could not remove the owned qualification container, retaining scratch at %s\n' "$qual" >&2
      exit "$((status == 0 ? 1 : status))"
    fi
  fi
  if ! rm -rf -- "$qual"; then
    printf 'could not remove qualification scratch at %s\n' "$qual" >&2
    exit "$((status == 0 ? 1 : status))"
  fi
  exit "$status"
}
trap 'cleanup' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

# An inherited repository context must never redirect Git into the caller's checkout.
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES
git init --quiet "$checkout"
timeout --kill-after=5s 120s git -C "$checkout" fetch --quiet --depth=1 --no-tags \
  https://github.com/David-Martel/agent-hub "$commit"
git -C "$checkout" checkout --quiet --detach FETCH_HEAD
if [ "$(git -C "$checkout" rev-parse --verify HEAD)" != "$commit" ]; then
  echo "qualification checkout does not match the requested commit" >&2
  exit 65
fi

name="minisforum-ms01-agenthub-qualification-${qual##*.}"
# shellcheck disable=SC2016 # the single-quoted job body expands inside the container, not here
timeout --kill-after=10s 45m nice -n 19 chrt --idle 0 podman run \
  --rm --pull=never --name "$name" --cidfile "$cidfile" \
  --health-interval disable \
  --userns=keep-id:uid=1000,gid=1000 --user 1000:1000 \
  -e DOCKER_HOST=unix:///var/run/docker.sock -e CARGO_INCREMENTAL=0 -e RUNNER_ARCH=X64 \
  -e RUNNER_NAME=minisforum-ms01-agenthub-qualification \
  -v "$XDG_RUNTIME_DIR/podman/podman.sock":/var/run/docker.sock \
  -v "$work":/home/runner/actions-runner/_work \
  --tmpfs /tmp:rw,nosuid,nodev,size=8g,mode=1777 \
  --memory "$MEMORY" --memory-swap "$MEMORY" --pids-limit 8192 \
  --workdir /home/runner/actions-runner/_work/agent-hub \
  --entrypoint taskset "$image_id" -c "$CORES" bash -c '
set -euo pipefail
export RUNNER_TEMP=/home/runner/actions-runner/_work/_temp
mkdir "$RUNNER_TEMP"
export GITHUB_ENV=$RUNNER_TEMP/github-env GITHUB_PATH=$RUNNER_TEMP/github-path GITHUB_STEP_SUMMARY=$RUNNER_TEMP/summary
: >"$GITHUB_ENV"; : >"$GITHUB_PATH"; : >"$GITHUB_STEP_SUMMARY"
step() { printf "\n=== %s %s\n" "$(date -u +%FT%TZ)" "$*"; }
step "identity: $(id -un) uid=$(id -u) hostname=$(cat /etc/hostname) head=$(git rev-parse HEAD)"
docker version --format "docker client={{.Client.Version}} server={{.Server.Version}}"

step "docker-x64: docker build -f docker/Dockerfile.linux"
s=$SECONDS
docker build -f docker/Dockerfile.linux -t agent-bus-linux-validate .
echo "docker-x64 PASS in $((SECONDS - s)) s"

step "setup-rust.sh"
s=$SECONDS
bash scripts/ci/setup-rust.sh
# Apply what an Actions step would carry into the next step.
while IFS= read -r p; do [ -n "$p" ] && PATH="$p:$PATH"; done <"$GITHUB_PATH"
set -a; . "$GITHUB_ENV"; set +a
echo "setup-rust PASS in $((SECONDS - s)) s"

step "test-integration: isolated-services integration --network-container"
s=$SECONDS
python3 -B scripts/ci/isolated-services.py integration \
  --network-container "$(cat /etc/hostname)" --minimum-backend-tests 85
echo "test-integration PASS in $((SECONDS - s)) s"

step "test-history: isolated-services history --network-container"
s=$SECONDS
python3 -B scripts/ci/isolated-services.py history --network-container "$(cat /etc/hostname)"
echo "test-history PASS in $((SECONDS - s)) s"

step "leftover fixture containers (must be none)"
left=$(docker ps -a --filter label=agent-bus.test-run --format "{{.ID}}" | wc -l)
echo "fixture containers left: $left"
[ "$left" -eq 0 ]
step "QUALIFICATION PASS"
' &
worker_pid=$!
status=0
wait "$worker_pid" || status=$?
worker_pid=
exit "$status"
