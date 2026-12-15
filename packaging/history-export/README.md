# agent-hub history export

```sh
# install preview; deploy only after the restore qualification below
packaging/history-export/install.sh --profile work --dry-run
# build: standard-library syntax check
python3 -B -c 'from pathlib import Path; p=Path("packaging/history-export/agent-hub-history-export.py"); compile(p.read_bytes(), str(p), "exec")'
# test: CI Unit Tests selectors, no live stores
python3 -B -m unittest scripts/ci/test_history_export.py scripts/ci/test_history_prune.py -v
# install.sh needs --profile work; it stages without enabling (see "Work-authoritative profile")
# run: only after reviewed deployment and independent restore qualification
systemctl --user start agent-hub-history-export-work.service
```

The existing daily job exports the complete hub history to encrypted, owner-only
Google Drive custody. It has no required Windows-host transport. The operator's
2026-11-03 directive to use Google Drive or DTM-WORK replaces the earlier
personal-Drive automation restriction and the old required Gen7/optional Gen9
drop routing. Existing drop backups remain preserved. Up: [packaging README](../README.md).

## Private Drive backup

The [helper](agent-hub-history-export.py) preserves the PostgreSQL repeatable-read
snapshot, Redis raw message/side-channel export, UUID reconciliation and gzip
bundle/checksum format described below. Redis reads are live, not atomic with the
PostgreSQL snapshot. It verifies an exact regular-file census, safe relative paths,
every digest, gzip/NDJSON parsing and line counts before packing. Full private
message bodies remain in the backup; logs and bus notices contain metadata only.
Parsed PostgreSQL message/presence counts must equal both the recorded manifest
snapshot counts and `snapshot.tsv`; the snapshot time and complete field set must
also agree. A self-consistent checksum list alone cannot hide truncated SQL output.

The [service](systemd/agent-hub-history-export-work.service) uses `--drive --config` and
keeps its flock, failure notification and daily/Persistent timer. Its `uv --offline
--with redis` dependency must already be cached; the pilot checks that prerequisite.
It uses the operator-qualified rclone config that its config file names, the fixed
`migration-drive:` remote and the private folder binding. It reads the transport qualification
and public `age-recipient.txt`, checks the expected owner and public-recipient hash,
and refuses inherited `RCLONE_*` redirects. It never copies credentials or an age
private key. Normal rclone credential refresh uses only the dedicated config; the
separate source migration worker/configuration is not rewritten by this helper.

A tar of the complete bundle is encrypted with `/usr/bin/age`. The object name is
`agent-hub.<history-name>.<cipher-sha256>.tar.age`; the separate `.receipt.json` binds
the snapshot, inner manifest/checksum-list, tar and ciphertext hashes and provider
object. Both objects use immutable copy-to, official owner/permission/parent/size
checks and complete streamed SHA256 readback. No sync, public sharing or remote
delete is used. A provider listing alone is not a successful backup.

Owned work stays under `~/.local/state/agent-hub-history-export/drive-spool/`.
`binding.json` closes an exact tar/cipher pair; retry reads that pair rather than
re-exporting or re-encrypting. Auth/upload/readback failures keep the spool. Unknown
partials, changed bytes or conflicting remote objects are held for review without
overwrite or deletion. A failed or incomplete earlier job is handled before a new
snapshot. The job refuses work below a100GiB free-space reserve and checks additional
archive/encryption capacity. Raw export, bundle, tar and ciphertext are retained
even after cloud proof pending independent restore; no new automated retention
policy is introduced. `verified.json` appears only after full cipher and completion
receipt readback. Small current state is `last-drive-result.json`; per-backup cloud
receipts also live in the existing local `receipts/` directory.

Deploy only the reviewed helper and service after isolated tests and
`systemd-analyze --user verify`. The installer enables the timer only with `--enable`,
so do not pass it before qualification. Keep the timer disabled for the first actual
read-only snapshot/encrypt/upload pilot. Independently download and decrypt that
exact object on an authorized key-custody machine; never place the private key on
the hub. Before extraction reject absolute/traversal/duplicate/link/device tar
members. Extract into a new inert directory, require the exact file census, run
`sha256sum -c SHA256SUMS`, and validate gzip/NDJSON/counts using
`validate_drive_bundle` from the reviewed helper. Bind the recovered tar, manifest
and checksum-list hashes in the qualification receipt. Only then enable the existing
timer and check its next trigger and last success. A verified archive is byte
recoverability evidence; loading it into the live bus is a separate operation.

The [DriveTests selectors](../../scripts/ci/test_history_export.py) use synthetic
bundles/providers/child streams with no real credentials or backends. They reject
shared/wrong-owner objects, mismatched/duplicate names, unsafe/extra files, changed
ciphertext, corrupt/truncated readback and missing receipt proof; they verify
failed-spool retention and exact retry without live export. The POSIX stream control
runs in Linux CI; unsupported platforms report a skip. Selector review bindings live
in the [existing review register](../../docs/test-review-register.json).

## Work-authoritative profile

The same helper exports the hub that was promoted on 2026-11-04 (host `dtm-work`,
identity `dtm-work`) when started with `--config`. `--drive` without `--config` is refused: the
built-in values describe the original deployment, which is retired, and its
no-config unit is no longer shipped. A config file is all-or-nothing: it names every
endpoint, tool path and spool root (no built-in path is inherited), and it must also name the hub identity, the cutover
watermark and the PostgreSQL system identifier, or it is
refused before anything runs. The destination folder, owner hash and public
recipient hash stay the operator-qualified constants; a config may repeat them but
cannot change them.

```json
{
  "schema": "agent-hub.history-export-config/v1",
  "state_root": "/mnt/r/AgentHub-offsite/state",
  "source": {
    "hub_identity": "dtm-work",
    "cutover_utc": "2026-11-04T07:29:00Z",
    "agent_bus": "/home/<user>/.local/bin/agent-bus",
    "max_only_in_redis": 100,
    "postgres": {"psql": "/home/<user>/.local/bin/psql", "host": "127.0.0.1", "port": 5432,
                 "user": "postgres", "database": "redis_backend",
                 "system_identifier": "<pg_control_system().system_identifier>"},
    "redis": {"host": "127.0.0.1", "port": 6380, "db": 0}
  },
  "drive": {
    "rclone": "/home/<user>/.local/bin/rclone",
    "rclone_config": "/home/<user>/.config/agent-hub-history-export/rclone.conf",
    "age": "/home/<user>/.local/bin/age",
    "recipient_file": "/home/<user>/.config/agent-hub-history-export/age-recipient.txt",
    "owner_account": "<the qualified owner account>",
    "reserve_bytes": 21474836480
  },
  "uncached": {"mode": "command", "command": ["/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe",
      "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass",
      "-File", "R:/AgentHub-offsite/bin/Get-UncachedHash.ps1", "-Path", "{win_path}"]},
  "freshness": {"max_snapshot_age_seconds": 172800}
}
```

**What a run refuses.** Each is a `HELD` result with a fixed reason, never a
`REMOTE_VERIFIED`. Hub: `hub_identity_mismatch`, `hub_not_authoritative`,
`hub_not_running`, `hub_state_changed_during_export` (health is read before and
after, and a wrong hub is refused before any spool entry exists). Freshness:
`snapshot_before_cutover`, `source_before_cutover` (newest PostgreSQL message),
`redis_before_cutover` (newest stream id), so a stale asuspro13 copy cannot pass.
Generation: `pg_generation_mismatch` (`pg_control_system()` read inside the same
`REPEATABLE READ` snapshot), `redis_generation_mismatch`,
`redis_restarted_during_export` (the Redis run id must not change during the read),
`redis_stream_window_mismatch` (the stream must be the length the hub itself
reports) and `stores_share_no_messages`. Redis has no stable dataset id:
`master_replid` is recorded in the manifest but changed on dtm-work with the same
run id and no restart (so it is not pinned there); an optional `redis.replid` pin
enforces it (`redis_generation_mismatch`) where an operator knows it is stable. The snapshot count window, the strict
PG/presence counts that bind `snapshot.tsv` to the manifest, and the Redis
side-channel export are unchanged; a failed window is now a recorded hold, not an
exit with nothing written.

**PostgreSQL versus Redis.** The stores are expected to differ: Redis keeps a
trimmed stream, so older rows exist only in PostgreSQL. The manifest, the receipt
and the bus notice report `pg_messages`, `redis_stream_entries`, `pg_minus_stream`,
`only_in_pg`, `only_in_redis` and `in_both`. Duplicate or missing ids, a split
that does not add up, or `only_in_redis` above `max_only_in_redis` (write-behind
lag) are held (`pg_message_ids_not_unique`, `redis_stream_ids_not_unique`,
`store_difference_unaccounted`, `redis_ahead_of_pg`).

**The package must hold what it claims.** `validate_drive_bundle` recomputes the
id accounting from the parts themselves: every PG row and Redis entry claimed by
the snapshot, the manifest, the binding and `reconciliation.json` must be present,
ids must be unique, and every Redis-only id must be in the Redis part
(`store_difference_mismatch`, `reconciliation_mismatch`,
`pg_message_ids_not_unique`, `redis_stream_ids_not_unique`), so the only copy of a
message cannot be left out. The local stream length is compared only with the hub's
reported stream length (within `STREAM_WINDOW_TOLERANCE` entries), never with a mix
of the two.

**A retained closed job is revalidated on every resume.** Hashes alone are not
enough: the current validator re-checks the bundle, the binding must equal the
manifest's, the tar must equal the bundle, and the job must have been bound to the
configured hub, cutover and PostgreSQL system id (`job_not_bound_to_configured_source`).
A job closed by an older revision, or by the asuspro13 profile, stays held; it is
never uploaded just because a config or an rclone remote appeared.

**A rejected capture does not block the next run.** A capture that fails these
checks is moved to `drive-spool/rejected-<utc>/` with a `REJECTED.json` marker,
keeps every raw file, is never uploaded, and is skipped by later runs, which take a
fresh snapshot. Closed jobs (a `binding.json`) still block a new snapshot until they
are uploaded or reviewed, as before.

**Remote not provisioned.** If the configured rclone config is missing, empty, a
symlink or has no `[migration-drive]` token, the job is closed (snapshot, parts,
manifest, tar, ciphertext, binding) and then held with the reason
`remote_not_provisioned`. No rclone call is made, no receipt is written, and the
status is never `REMOTE_VERIFIED`. Once the owner provisions the config, the next
run uploads that retained, already-closed job first.

**Off-site proof.** `REMOTE_VERIFIED` and `verified.json` appear only after, for
both the ciphertext and the completion receipt: the provider object's parent, size
and checksum match, a streamed readback of every byte matches the local SHA-256 and
length, and the owner/permission proof passes. `verified.json` also records the
snapshot age at verification (`freshness`; a snapshot older than
`max_snapshot_age_seconds` is reported `STALE`, not held, so one late upload cannot
block later captures) and `restore_qualification: PENDING_INDEPENDENT_DECRYPT`,
because the private age key is never on the hub and this host cannot decrypt.
Before encryption the plaintext bundle is validated (`validate_drive_bundle`,
which for a bound bundle also re-proves identity, freshness and the store
difference) and the tar is checked member by member against `SHA256SUMS`
(`verify_archive`). The independent decrypt, extraction and `validate_drive_bundle`
run on the key-custody machine remains the restore qualification, as above. A
bound bundle needs this helper revision to validate; bundles written by the
original helper validate unchanged.

**Uncached verification.** On a disk that can return wrong bytes, a hash taken
right after writing can be answered from cache. With `uncached.mode = "command"`
the plaintext tar and the ciphertext are re-hashed by
[`windows/Get-UncachedHash.ps1`](windows/Get-UncachedHash.ps1), which reads with
`FILE_FLAG_NO_BUFFERING` like `AgentHub-daily-backup`'s `Get-DiskHash`, and the
result must equal the cached hash and length (`uncached_hash_mismatch`; the
ciphertext is re-read on every retry). The script must be on a Windows-local path:
PowerShell's `RemoteSigned` policy refuses one on the WSL network share, so
`install.sh --windows-dir` copies it (`/mnt/r/AgentHub-offsite/bin`). Run it from
the systemd user unit or a live WSL session: a process started with `nohup` from a
session that has since ended inherits a dead `WSL_INTEROP` socket and cannot start
the reader, and the run then holds with `uncached_reader_failed_*` (observed on
dtm-work). `fadvise` and `none` modes exist for Linux disks and for the
retired original deployment.

**Platform choice.** On dtm-work the helper runs in WSL (Ubuntu-22.04, mirrored
networking). It is a POSIX program (flock, pipe selectors, mode bits) that CI
already tests on Linux, and a native Windows port would fork that code. WSL
reaches PostgreSQL 5432, Redis 6380 and the hub on loopback, PostgreSQL `trust` on
loopback gives `psql -w`, and `psql`, `age` and `rclone` install in user space
with no sudo. The spool is on `R:` (ReFS) through `/mnt/r`, and the Windows reader
above supplies the uncached read that Linux cannot do across 9p.

**Stage (never enables).**

```sh
packaging/history-export/install.sh --profile work [--rev <commit>] \
    [--windows-dir /mnt/r/AgentHub-offsite/bin] [--dry-run]
```

stages the reviewed files under `~/.local/share/agent-hub-history-export/<rev>/`,
points `current` there, installs the work service, timer and notify units, and runs
only `daemon-reload`. The timer stays disabled until the activation gate: provision
Drive access (below), run the service once, qualify the restore on the key-custody
machine, then `systemctl --user enable --now agent-hub-history-export-work.timer`.

**Original deployment.** Its timer was disabled on 2026-11-04 and the deployment is
retired. `install.sh` no longer installs its no-config units and requires
`--profile work`, and `--drive` refuses to run without `--config`.

**Provision Drive access (owner action; the helper never creates or copies it).**
How the rclone config reaches dtm-work is the owner's choice and is not assumed:
until a usable config exists at `rclone_config` every run stops at
`remote_not_provisioned`.
Either way the result is an rclone config at the configured `rclone_config`, mode
`0600`, with remote `migration-drive` whose `root_folder_id` equals the fixed
folder. The helper then proves the account and the owner-only folder through the
Drive API before any write. The `drive.file` scope is enough: it sees what the
OAuth client created, which includes the fixed folder. OAuth cannot be limited to
one folder, so the binding is `root_folder_id` plus the helper's checks.

- Fresh login on dtm-work, signed in as the folder owner, with the OAuth client
  the owner approves (`client_id` and `client_secret` are added by the owner):

  ```sh
  umask 077
  rclone config create migration-drive drive scope drive.file \
      root_folder_id 1mmL8o1upp4ty5zuaghn0YOfv40vsHzyt \
      --config "$HOME/.config/agent-hub-history-export/rclone.conf"
  chmod 600 "$HOME/.config/agent-hub-history-export/rclone.conf"
  rclone about migration-drive: --config "$HOME/.config/agent-hub-history-export/rclone.conf"
  ```

  rclone prints a local `127.0.0.1:53682` link; with mirrored networking the
  Windows browser reaches it. Sign in with the owner account only.

- An approved copy of a grant made elsewhere (for example the owner's staged
  `drive.file` grant on Carbon). Stream it; never put it in
  a file in a shared location, the bus or Git. A second host then holds the same
  refresh token, and revoking it revokes both:

  ```sh
  umask 077
  ssh <source-host> 'cat <path-to-rclone.conf>' \
      > "$HOME/.config/agent-hub-history-export/rclone.conf"
  chmod 600 "$HOME/.config/agent-hub-history-export/rclone.conf"
  grep -c '^root_folder_id = 1mmL8o1upp4ty5zuaghn0YOfv40vsHzyt$' "$HOME/.config/agent-hub-history-export/rclone.conf"   # prints 1
  ```

**Re-consent.** If the consent screen is in Testing mode, a grant dies after about
seven days; a revoked grant fails the same way. The run then stops with
`remote_auth_failed`, the closed job is kept, and the failure alerts through the
unit's `OnFailure` notice and the bus finding. It is never skipped quietly, and no
keepalive is added. To recover: delete the stale `[migration-drive]` section (or
the file), redo one of the steps above signed in as the owner, then start the
service once; it uploads the retained job first. Moving the consent screen to
Production avoids the seven-day expiry, and that is the owner's decision.

**Dead IPv6 route.** The exporter tries the IPv4 and IPv6 addresses of the Drive API in turn, 3 seconds each, so a host
whose IPv6 packets are dropped still finishes. Before that, a run on such a host sat in `activating` with an idle process
for hours; `ss -tnp` shows it in `SYN-SENT` to an IPv6 address.

## Legacy SFTP drop workflow

The following restricted-drop install, restore and pruning details describe retained
historical backups and the explicit legacy `--dest` CLI. They are not dependencies
of the current Drive service.

## Install

On the Windows drop host (once per host; elevated PowerShell, or over ssh as an
administrator with `-EncodedCommand`), run
[`windows/Install-AgentHubDrop.ps1`](windows/Install-AgentHubDrop.ps1). It is
idempotent. Afterwards remove the one-shot restart task it names:
`Unregister-ScheduledTask agenthubdrop-sshd-restart -Confirm:$false`.

On the hub, as the bus user:

```bash
# The drop key has one use and no passphrase, because a timer uses it.
ssh-keygen -t ed25519 -N '' -C "agent-hub-drop@$(hostname)" -f ~/.ssh/agent-hub-drop_ed25519
# install.sh now installs only the Work profile (see "Work-authoritative profile");
# the legacy no-config job and its timer are no longer shipped.
```

If the key is regenerated, put the new public key in the `$pub` line of the
installer and re-run the installer on every drop host.

## Build

Nothing to build. The job is one Python file run with
`uv run --no-project --with redis`. The tests need only the standard library.

## Test

```bash
python3 -B -m unittest scripts/ci/test_history_export.py scripts/ci/test_history_prune.py -v
```

[`scripts/ci/test_history_export.py`](../../scripts/ci/test_history_export.py)
and [`scripts/ci/test_history_prune.py`](../../scripts/ci/test_history_prune.py)
run in CI's Unit Tests step through `unittest discover -s scripts/ci`. They use a
fake `sftp` and need no network, PostgreSQL, Redis or drop host. The prune tests
run the real PowerShell script and skip, saying so, where no `pwsh` or
`powershell` exists.

## Run

```bash
systemctl --user start agent-hub-history-export-work.service    # one run now
journalctl --user -u agent-hub-history-export-work.service -n 20 -o cat
systemctl --user list-timers agent-hub-history-export-work.timer
```

Each run ends with one `agent-hub-history-export:` line that names the bundle,
its counts, the SHA256SUMS hash and a `<host>=<stage>` result per destination.
It also posts that line on the bus (thread `machine-hygiene`, tag
`repo:agent-hub`). A required destination that fails posts a FINDING and makes
the unit fail. That failure also triggers
`agent-hub-history-export-notify@.service`, which runs
[`agent-hub-history-export-notify.sh`](agent-hub-history-export-notify.sh) and
posts a SEVERITY high FINDING on `machine-hygiene`. A failed mirror is reported
and does not fail the run.

To prove the alert path works, start the notify unit with an instance name that
contains `positive-control`:

```bash
systemctl --user start agent-hub-history-export-notify@positive-control.service
agent-bus read --thread-id agent-hub-alert-selftest --since-minutes 5 --encoding toon
```

That posts a `POSITIVE-CONTROL` finding at SEVERITY info on its own thread,
`agent-hub-alert-selftest`, never on `machine-hygiene`, so other lanes do not
treat it as an incident. Any other instance name is a real alert.

## What a run produces

Bundles are named `history-<first 16 hex of sha256(SHA256SUMS)>`. The name comes
from the content and is never a date, and an existing name is never overwritten.

| Path in the bundle | Content |
|---|---|
| `messages-pg/part-NNN.ndjson.gz` | `agent_bus.messages`, `row_to_json`, ordered by (timestamp, id) |
| `presence-events-pg/part-NNN.ndjson.gz` | `agent_bus.presence_events` |
| `messages-redis-stream/part-NNN.ndjson.gz` | `XRANGE agent_bus:messages`, raw fields, LZ4 bodies as stored |
| `redis-state/` | claims, resource events, direct/group channels, threads, tasks, presence |
| `reconciliation.json` | PG vs Redis message sets by UUID (they differ, so both are kept) |
| `snapshot.tsv`, `MANIFEST.json`, `SHA256SUMS` | snapshot time and counts, per-file sha256/md5/size, the checksum list |

PostgreSQL is read in one `REPEATABLE READ` snapshot. As a positive control, the
snapshot's message count must lie between two live `agent-bus health` readings
taken before and after the export, or the run stops. Gzip parts are written with
`mtime=0`, so the same rows always give the same bytes.

The receipt stays on the hub at
`~/.local/state/agent-hub-history-export/receipts/<name>.json`. A copy goes beside
each verified bundle as `<name>.receipt.json`.

For a decoded, de-duplicated message stream, use `agent-bus export --all` (see the
root [CLAUDE.md](../../CLAUDE.md)). This job keeps the raw stores instead, plus
presence events and Redis state, which `export --all` leaves out.

## The drop

| Property | Setting |
|---|---|
| Account | local user `agenthubdrop`, member of Users only; random password, never stored or printed |
| Login | public key only, from `C:\ProgramData\ssh\agenthubdrop_authorized_keys` (owner Administrators), `restrict` option |
| Confinement | `Match User agenthubdrop`: `ForceCommand internal-sftp`, `ChrootDirectory C:\codedev\agent-hub-artifacts\incoming`, no TTY, no TCP or agent forwarding |
| Write rights | the folder ACE allows list, create file and create folder; file ACEs allow read only, and OWNER RIGHTS is read only |

As a result the drop can add new bundles but cannot overwrite, delete, rename or
re-ACL anything, including its own uploads. The installer validates the new
`sshd_config` with `sshd -t -f` before replacing the live one. It keeps a
backup at `sshd_config.pre-agenthubdrop` and restarts sshd from a one-shot
SYSTEM task, because restarting sshd inside the ssh session would kill that
session first.

Controls checked by hand on both hosts (2026-10-29):

- a shell login is refused (`This service allows sftp connections only`);
- `/..` and `C:/ProgramData` are out of reach from the chroot;
- overwrite and delete are denied;
- readback is byte-equal.

On dtm-p1gen7, rename is also denied and port forwarding is administratively
prohibited.

The key has no `from=` pin. dtm-p1gen7 currently sees the hub at its lab-LAN
address through a NAT fallback, so a fabric/tailnet pin would deny it. Add the
pin back once that path is settled.

## Runbook

**Verify a bundle by hand** on a drop host, as an administrator. The check passes
when `bad=0` and the SHA256SUMS hash starts with the bundle's suffix:

```powershell
$d = 'C:\codedev\agent-hub-artifacts\incoming\history-<suffix>'
(Get-FileHash -Algorithm SHA256 "$d\SHA256SUMS").Hash
$bad = 0
foreach ($l in Get-Content "$d\SHA256SUMS") {
    $want, $rel = $l -split '  ', 2
    if ((Get-FileHash -Algorithm SHA256 (Join-Path $d $rel)).Hash -ne $want.ToUpper()) { $bad++; $rel }
}
"bad=$bad"
```

**Legacy Drive rule superseded.** The old on-demand-only personal-Drive rule was
replaced by the operator's explicit backup-migration instruction. The private,
encrypted and readback-verified current workflow is documented above; older SFTP
copies are not deleted by that change.

**Restore**: copy a bundle back, run `sha256sum -c SHA256SUMS` in it, then read
the gzip NDJSON parts. MANIFEST.json's `body_encoding` field explains the Redis
LZ4 bodies.

## Retention

The drop account cannot delete anything, so bundles accumulate (about 60 MB a
day in October 2026). [`windows/Invoke-AgentHubPrune.ps1`](windows/Invoke-AgentHubPrune.ps1)
prunes them on each drop host. It runs daily at 03:30 as its own local account,
`agenthubprune`, never as `agenthubdrop`, and keeps:

- the newest 14 bundles by directory creation time;
- every bundle named in another receipt or MANIFEST.json under
  `C:\codedev\agent-hub-artifacts`, or listed in the pin file `incoming\KEEP`;
- every bundle that fails verification, logged as `anomaly-kept`.

Before each delete it checks the bundle name against sha256(SHA256SUMS), every
listed hash, and that no file is unlisted or missing. It then appends a
`remove` line with those hashes to `prune-log\prune.ndjson` and deletes the
bundle and its receipt. A delete that fails adds `remove-failed` with the
error and fails the run, which shows as a nonzero last result on the task.
`-WhatIf` logs `would-remove` instead and deletes nothing.

**Install** on each drop host, elevated, after
[`Install-AgentHubDrop.ps1`](windows/Install-AgentHubDrop.ps1):

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File Install-AgentHubPrune.ps1
```

The installer creates or updates the account, grants it only "Log on as a
batch job", and adds two ACEs on `incoming`: list, read and delete-child on
folders, and read on files. It gives the account Modify on `prune-log` and read
on `C:\ProgramData\agent-hub-prune`, which holds the copy of the script the
task runs. The account cannot change that copy. The drop installer re-adds the
same two ACEs when it rebuilds the `incoming` DACL, and a test keeps the two
installers in step. Each run sets a fresh random password, hands it to Task
Scheduler for the task's password logon, refreshes every other task of the
account, and keeps no copy. The installer then reads the task back and fails
unless the task runs as `agenthubprune` with a password logon.

Two findings from dtm-p1gen7 (2026-10-29) shaped this:

- **S4U is refused.** Registering the task with an S4U logon failed with
  E_ACCESSDENIED, even as SYSTEM. The cause was not found. Register-ScheduledTask
  reported that failure as a non-terminating error, so a check that did not read
  the task back saw success. Password logon works.
- **Remove-Item -Force is denied** under this account, while
  `[IO.Directory]::Delete` succeeds. The likely cause is that `-Force` resets
  attributes first, which needs WriteAttributes, and the account does not hold
  that right. The prune therefore deletes through .NET, and a static test keeps
  it that way, because pwsh on Linux cannot reproduce the ACL.

**Self-test with the real account**: stage a few synthetic bundles under
`incoming\_prune-selftest`, register a second, untriggered task against that
folder, run it, and check the log:

```powershell
.\Install-AgentHubPrune.ps1 -TaskName agent-hub-prune-selftest -NoTrigger -Keep 1 `
    -PruneArguments '-Root "C:\codedev\agent-hub-artifacts\incoming\_prune-selftest" -ArtifactsRoot "C:\codedev\agent-hub-artifacts\incoming\_prune-selftest" -LogPath "C:\codedev\agent-hub-artifacts\prune-log\selftest.ndjson"'
Start-ScheduledTask agent-hub-prune-selftest   # wait until it is no longer Running
(Get-ScheduledTaskInfo agent-hub-prune-selftest).LastTaskResult   # 0
Unregister-ScheduledTask agent-hub-prune-selftest -Confirm:$false
```

Remove the folder and `selftest.ndjson` afterwards. The self-test run also gives
the main task the new password.

**Limits.**

- **Creation-time order.** The order rests on directory creation time. An SFTP
  v3 client can set only access and modification times, so the drop account
  cannot back-date a bundle. Two bundles created in the same second tie, and the
  tie goes to the name.
- **Flooding.** Retention counts bundles. An uploader holding the drop key could
  push many valid bundles and move real ones out of the newest 14, on both hosts,
  since both take uploads under that key. The defences: the key never leaves
  asuspro13, `KEEP` pins any bundle that must stay, each run's `summary` line
  records the bundle count, and the hub's PostgreSQL history can rebuild a
  bundle.
