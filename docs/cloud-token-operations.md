# Cloud token operations and routing

Original planning cutoff: 2026-10-08. Runtime state must be checked separately.

## Goals

- Generate and deploy `AGENT_BUS_TOKENS` for `https://agentbus.dtmventures.com`
  **without** putting secrets in shell environment variables or git.
- Keep on-site hub token and cloud tokens in **separate trust domains**.
- Survive multi-homed laptops (lab LAN, UMich, home) via name-based routes,
  SSH forward, Headscale/DERP, and cloud backup.
- Fail closed under stress: bad JSON shape, short tokens, on-site reuse,
  locked Bitwarden, missing backups.

## Toolkit

| Path | Role |
|---|---|
| `config/cloud-tokens.manifest.example.json` | Identity roster (no secrets) |
| `~/.config/agent-bus/cloud-tokens.manifest.json` | Local copy of roster (operator-edited) |
| `~/.config/agent-bus/cloud-tokens.json` | Full token map (ACL owner-only) |
| `~/.config/agent-bus/cloud-token` | Single client bearer for `token_file` |
| `~/.config/agent-bus/token-backups/` | Previous maps before rotate |
| `agent-bus cloud-tokens` | Canonical implementation for every action |
| `scripts/Manage-AgentBusCloudTokens.ps1` | Thin PowerShell forwarding wrapper |
| `scripts/manage_agentbus_cloud_tokens.py` | Thin Python forwarding wrapper |

Build the CLI with `cargo build -p agent-bus`; authenticated smoke requires
the default `server-mode` feature. From an installed binary, run
`agent-bus cloud-tokens --help`. The example roster includes ASUS, p1gen7,
Carbon and Work; update the local manifest's selected agent and host together.

### Production-map authority and source-only publication

Recovery equality proves that Bitwarden can recover the candidate local map.
It does **not** prove that the map contains every credential currently deployed
to the Worker. An identity roster or newly created recovery item cannot supply
that authority. When the authoritative deployed map is unknown, replacement,
mint/rotation for deployment, client activation and recovery-note replacement
remain **HOLD**. Preserve the opaque existing `AGENT_BUS_TOKENS` secret.

Source-only Worker publication can proceed independently when its separately
reviewed deployment preserves existing opaque secrets (strict keep-vars).
It must not invoke this toolkit's mint, recovery update, secret upload or
activation sequence as part of publication.

Before editing an existing recovery item, every recovered token and its exact
metadata must remain in the candidate map. Missing, malformed or empty existing
notes refuse the edit. A newly created recovery item is local recovery only;
it is never evidence of production completeness. Empty operational maps are
refused; revocation is a separate deliberate operation.

Upload has an enforced manifest gate, not merely an operator warning.
`deployed_map_authority` defaults to absent/UNKNOWN. Missing or invalid evidence
refuses both apply and upload preview before Bitwarden or Wrangler is invoked.
No force option can bypass this gate. Mint and recovery-upsert never stamp it.

The private local manifest may carry evidence supplied by the independently
verified owner of a currently authoritative stored baseline:

| Field | Required binding |
|---|---|
| `source_kind` | `independently-verified-stored-baseline` |
| `authority_reference` | Nonempty independent custody/provenance receipt reference |
| `baseline_path` | Existing valid, nonempty baseline, distinct from mutable toolkit map/client files |
| `baseline_sha256` | Full SHA256 of canonical baseline-map JSON |
| `candidate_sha256` | Full SHA256 of canonical candidate-map JSON |

Canonical JSON sorts token keys and all metadata object keys recursively,
preserving array order. Every exact baseline entry must remain in the candidate.
The validator checks these bindings; it cannot authenticate the receipt's
external origin or establish the baseline's current production authority.
Those facts must be independently established before supplying evidence.
Never use a minted map, copied candidate or newly created Bitwarden item to
invent that authority. Keep actual maps and proof metadata outside Git.
No authoritative production path or real proof is supplied by this toolkit.

### Operator sequence (p1gen7, only after deployed-map authority is established)

```powershell
cd C:\codedev\agent-bus

# 1) Materialize manifest (edit identities if needed)
pwsh -NoLogo -NoProfile -File .\scripts\Manage-AgentBusCloudTokens.ps1 -Action init-manifest

# 2) Start from the authoritative complete map; add identities preserving every entry
pwsh -NoLogo -NoProfile -File .\scripts\Manage-AgentBusCloudTokens.ps1 -Action mint

# 3) Write this host's client token_file
pwsh -NoLogo -NoProfile -File .\scripts\Manage-AgentBusCloudTokens.ps1 -Action write-client

# 4) Unlock Bitwarden through this host's supported tooling first
# Preserve the existing recovery baseline; verify candidate-map equality
pwsh -NoLogo -NoProfile -File .\scripts\Manage-AgentBusCloudTokens.ps1 -Action bw-upsert

# 5) Upload only with independent deployed-map authority AND recovery equality
pwsh -NoLogo -NoProfile -File .\scripts\Manage-AgentBusCloudTokens.ps1 -Action wrangler-put

# 6) Smoke public + authed
pwsh -NoLogo -NoProfile -File .\scripts\Manage-AgentBusCloudTokens.ps1 -Action smoke
```

Dry-run any step with `-DryRun`. Upload preview refuses unknown authority
before external tools. With valid independently supplied evidence it reads
Bitwarden for recovery equality but performs no secret upload.

`rotate` adds one credential for the selected client and writes a private
`cloud-token.pending` file. The current client file and all previous and
unrelated map entries remain in place. Complete `bw-upsert` and `wrangler-put`,
then call `activate`: it verifies exact recovery, authenticates the staged
credential against the cloud, and only then publishes the client file. Failed
verification retains the current client. Revocation is a separate operation.

### Anti-lockout

1. **Bitwarden is source of recovery** for the full map item name in the
   manifest (`agentbus.dtmventures.com AGENT_BUS_TOKENS`).
2. **Private local backups** under `token-backups/`, with GUID filenames,
   preserve the previous complete map before mint/rotate.
3. **On-site reuse refused** by fingerprint compare against
   `~/.config/agent-bus/config.json` `auth_token`.
4. **No User/Machine env token hydration** by this toolkit.
5. **Hard recovery gate:** upload requires an unlocked Bitwarden vault and
   exact JSON recovery equality of the local map. Independent deployed-map
   authority is still required. Missing/mismatched recovery
   stops before Wrangler starts. `-Force` cannot bypass this gate.
6. **Private creation:** Unix mode `0600` and a protected Windows user-only
   DACL are applied at exclusive file creation, before secret bytes are written.
   Failed publication removes only the private staging file it created.
7. **Bounded external tools:** Bitwarden and Wrangler have a 120-second
   original-process/pipe deadline and a shared two-second failure settlement.
   A timeout reports mutation outcome unknown; never blindly retry an upload.
8. **Smoke is required:** missing client files, rejected authentication,
   redirects, network failures and every unsuccessful HTTP status fail visibly.
9. Optional later: GitHub Actions secret `AGENT_BUS_CLOUD_TOKENS` mirrored
   from Bitwarden only via a human-approved `bws`/OIDC job; recovery still
   Bitwarden-first if GH is locked out.

## Cloudflare deploy notes

Worker name: `agentbus-cloud` (`cloud/agentbus/wrangler.toml`).

- Secrets via `wrangler secret put AGENT_BUS_TOKENS` (object JSON, ≥32-char keys).
- Do not enable `AGENT_BUS_DEV_ALLOW_SHARED_TOKEN` in production.
- Custom domain `agentbus.dtmventures.com`; `workers_dev=false` once live.
- Public `GET /health` is open; everything else needs bearer.

## Headscale / UMich routing (from headscale-ops)

UMich networks often block high-port/STUN **UDP**, leaving **DERP-over-443**
(TCP) as the reliable path. Design implications:

| Path | When | agent-bus candidate |
|---|---|---|
| Lab LAN name | `198.51.100.0/24` | `http://agent-bus-hub.vigil.lan:8400` |
| Fabric p2p | `203.0.113.0/24` | `http://asuspro13-p2p-<peer>:8400` |
| Campus / VPN | umich.edu suffix | `http://127.0.0.1:18480` SSH forward to hub |
| Tailnet / Headscale | `*.vpn.dtmventures.com` / MagicDNS | Prefer TCP/443 DERP; optional hub URL once path proven |
| World off-site | no on-site path | `https://agentbus.dtmventures.com` cloud role |

**Inbound world→UMich is not free:** do not assume exit-node “punch out”
semantics for unsolicited inbound to lab services. Prefer:

1. Client-initiated SSH reverse/forward from a UMich-reachable jump, or
2. Cloudflare edge (already public HTTPS) as the off-site coordination plane,
3. Headscale DERP for mesh **between enrolled nodes** when both sides can
   reach DERP on 443.

IronRDP/headscale-ops connection reliability notes (asuspro13 ↔ eng hosts)
emphasize control-plane health on **IPv4 TCP 443** and treating UDP as best
effort.

## Validation matrix

| Check | Pass criteria |
|---|---|
| mint | map file exists; roles hub/operator/agent present; ACL owner-only |
| fingerprint | no cloud token FP equals on-site hub token FP |
| public health | HTTP 200, `ok=true` |
| authed presence | HTTP 200 with client token after wrangler-put |
| unauth messages | HTTP 401 |
| LAN name health | `backend.url` uses `agent-bus-hub.vigil.lan` when on lab-lan |
| bus isolation | tests never target live 6380/5300/8400 |

## Related

- [Repository entrypoint](../README.md)
- [Example identity manifest](../config/cloud-tokens.manifest.example.json)
- agent-hub#79, #82, #110
- `docs/fleet-dns-and-cloud-status.md`
- `docs/QUALITY_GATES.md`
- `cloud/agentbus/README.md`, `SYNC-CONTRACT.md`

## Targeted retired-token revocation

`cloud-tokens revoke` is separate from additive mint/upload. Both wrappers accept `revoke`; dry-run previews only local selection and hash-bound evidence, with no writes, providers, HTTP or on-site configuration reads. The example leaves `revocation` null to refuse implicit removal.

Supply a `revocation` object with `retired` entries (`identity_id`, full `token_sha256`, `cutover_receipt_path`, `cutover_receipt_sha256`) and `exclusive_lease_path`/`exclusive_lease_sha256`. Each cutover receipt binds identity ID, retired and replacement token digests, canonical baseline digest, cloud URL, owner-observed replacement authentication/disconnection, and evidence reference. The replacement must match the identity and survive every selection. Current configured client and final operator/hub removal are refused. Unknown entries and metadata survive exactly; never put raw credentials in argv or public receipts.

Existing canonical `deployed_map_authority` evidence must bind the complete independently established baseline and exact baseline-minus-selection candidate. Live proof is separate: authenticated operator `/admin/tokens/manifest` returns `utf8-secret-binding-v1` digest/count of exact deployed UTF8 bytes. Fresh baseline equality immediately precedes upload, after replacement reauthentication. Post-upload checks verify exact candidate bytes/count, replacement authentication and401 for retired credentials. UNKNOWN complete-map authority cannot authorize replacement/revocation; source-only Worker publication preserving the opaque secret remains possible.

Supply an actually owned hash-bound exclusive lease: status `GRANTED`, owner, resource `cloudflare-worker:<worker_name>:AGENT_BUS_TOKENS`, RFC3339 expiry and evidence reference. Toolkit neither creates that authority nor implements provider compare-and-swap. Exclude competing mutations. Provider deadline stays120s plus2s settlement; live readback20s plus2s settlement, body capped64KiB. Raw owner-only rollback is retained before recovery editing. Failed fresh readback can leave recovery holding candidate while deployment/local files stay baseline; inspect retained rollback. Ambiguous upload/verification is a visible failure without blind retry or automatic rollback.

Preview an independently prepared private manifest:

```sh
uv run python scripts/manage_agentbus_cloud_tokens.py revoke --manifest /private/revocation-manifest.json --dry-run
```

Preview proves local selection only. Actual complete baseline, scoped cutover, exclusive lease and deployed manifest route must be independently established before a real operation. No production authority is inferred from example schema or fake unit controls.

Live revocation requires a build with server-mode; minimal builds reject it before recovery or file changes.

## Credential inventory and rotation record (2026-11-05)

Values are never recorded here. A fingerprint is the first 12 hex digits of the
SHA-256 of the trimmed token; compare fingerprints, never print a token.

### Where each credential lives

| Credential | Authority and recovery | Consumers |
|---|---|---|
| Hub `auth_token` (one shared bearer for the on-site hub) | Bitwarden secure note `agent-bus fleet token`, field `token` | `config.json` `auth_token` or a `token_file` on every client host, `AGENT_BUS_AUTH_TOKEN` in MCP server environments, the hub's own config |
| Cloud tier map `AGENT_BUS_TOKENS` | Cloudflare Worker secret on `agentbus-cloud`. Bitwarden secure note `agentbus-cloud-root-owned-complete-map-recovery` holds the exact deployed JSON, and its hidden field `previous-map-<stamp>` keeps the map from before the last rotation | the Worker only |
| Cloud client bearer | `~/.config/agent-bus/cloud-token` on a roaming host, named by `token_file` on the `role: cloud` candidate | the `agent-bus` CLI and MCP server on that host |
| Cloudflare deploy token | Bitwarden login `agentbus-cloud-github-actions`; GitHub environment `cloudflare-agentbus`, secret `CLOUDFLARE_API_TOKEN` | `deploy-agentbus-cloud.yml`, which keeps the Worker secrets |
| Cloudflare API token for secret writes | Bitwarden Secrets Manager key `CLOUDFLARE_API_TOKEN`, with `CLOUDFLARE_ACCOUNT_ID` | the operator running a rotation |

No GitHub Actions workflow reads an agent-bus bearer, so no GitHub secret holds
one. `gh secret list` for the repository showed only `FLEET_ARTIFACT_KEY` on
2026-11-05, and no workflow references it.

### Why reads returned 401

A client tries its `role: cloud` candidate when the hub probe times out, and
sends its `cloud-token` there. dtm-p1gen7 held a token from the local map
`cloud-tokens.json` written on 2026-10-08. The deployed map had been replaced
since, and none of that map's five tokens was in it, so every cloud call
returned 401 while `/health` stayed open. The local map is a working copy and
can be stale. The Bitwarden recovery note is the authority, and this proves it
before any write: the operator-role `GET /admin/tokens/manifest` returns the
SHA-256 and entry count of the exact deployed UTF-8 secret, and both must equal
the values for the Bitwarden note.

### Additive rotation of the cloud tier

This is a manual equivalent of the toolkit's `mint`, `bw-upsert` and
`wrangler-put` sequence above, run with the Cloudflare API because the toolkit's
upload step demands a `deployed_map_authority` evidence file that this run
satisfied by a different, live proof. Treat it as an interim runbook. The
toolkit gates that matter are still met by hand: the deployed map is proven
equal to the recovery note, the note is updated and read back before the Worker
is touched, and an ambiguous upload is never rolled back blindly. The Worker
secret has no compare-and-swap, so the lease in step 1 is the only protection
against a concurrent whole-map write, exactly as in the revocation section.

The recovery note is named by the manifest's item name. This section uses the
existing item `agentbus-cloud-root-owned-complete-map-recovery`; if the manifest
names `agentbus.dtmventures.com AGENT_BUS_TOKENS`, check which item holds the
deployed map before relying on either, using the digest in step 2.

Run the steps under a process-scoped Bitwarden session
(`~/.machine/Invoke-WithBwSession.ps1 <command>`), which unlocks through the
machine backend and drops the session on exit. Tokens travel only in process
memory, over stdin, or inside the Bitwarden and Cloudflare request bodies. None
goes in argv or an environment variable, and the only file that holds one is
the client's own token file.

1. **Take the lease.** Record an exclusive lease on
   `cloudflare-worker:agentbus-cloud:AGENT_BUS_TOKENS` (owner, expiry, evidence
   reference) and keep it until step 8. No other rotation, revocation or deploy
   that writes the secret may run while it is held. A Worker deploy keeps the
   secrets, so only an explicit secret write competes.
2. **Prove the baseline.** Read the recovery note and fetch the manifest with its
   operator entry. Stop unless the manifest digest and entry count equal the
   note's.
3. **Mint** a 64-hex-digit token per new identity. Use `agent: claude` and the
   host's own name for a laptop. An agent-role token is bound to its `agent` and
   `host`, and a request body that names another agent is refused with 403.
4. **Build** the new map as the recovered map plus the new entries. Do not drop,
   edit or reorder an existing entry, because revocation is a separate
   operation. Write the previous map to `~/.config/agent-bus/token-backups/`
   (owner-only).
5. **Write the vault first.** Put the new map in the Bitwarden recovery note and
   keep the old one in the hidden `previous-map-<stamp>` field, then read the
   item back and compare. Edit the item by piping JSON through `bw encode` into
   `bw edit item <id>`, so the secret never appears in a command line.
6. **Recheck, then upload.** Fetch the manifest again immediately before the
   write. If the digest is no longer the baseline from step 2, someone else wrote
   the secret: stop, and merge their change into the candidate before going on.
   Then `PUT /accounts/<id>/workers/scripts/agentbus-cloud/secrets` with
   `{"name":"AGENT_BUS_TOKENS","text":<map>,"type":"secret_text"}`. The Worker
   normally applies the new secret within seconds.
7. **Classify the result before touching the vault.**
   - A definitive rejection is an HTTP 4xx from Cloudflare with an error body.
     The request was refused, so the Worker still holds the baseline. Confirm
     that with the manifest, then restore the previous map in the note.
   - Anything else (a timeout, a lost connection, a 5xx) is an unknown outcome.
     The request may still be in flight or may complete later, so a manifest
     that shows the baseline proves nothing: it can be read just before the
     write lands, and it can lag after one. Do not retry, do not restore, and
     keep holding the lease. Leave the note on the candidate, which holds every
     baseline token as well, so no client loses access whichever map is
     deployed. Keep both maps and read `/admin/tokens/manifest` again:
     - the digest equals the candidate: the write landed and the note is
       already right;
     - the digest equals neither map: someone else wrote the secret, so stop and
       reconcile by hand;
     - the digest equals the baseline: the outcome is still unknown. Neither
       the manifest nor unchanged script metadata (`modified_on`, the version
       and deployment listings) can show that a write has stopped, because a
       request still executing at Cloudflare changes nothing visible until it
       lands. Treat it as a rejection only on terminal evidence for this
       request, such as its own failed entry in the account audit log. Without
       that, keep both maps and the lease and escalate to the owner. Do not
       start another rotation meanwhile, since the delayed write could
       overwrite it.
8. **Verify, then release the lease.** The manifest digest must equal the new
   note, the entry count must have grown by the number minted, and every old and
   new token must return 200 on `/presence`. Each new token must also pass a
   send and a read as its own agent. The manifest can lag the first reads by a
   few seconds, so read it again before treating a mismatch as a failure. This
   check proves the run's own map only. It cannot show that an unrelated write
   did not overlap, which is why the lease and the step 6 recheck exist.
9. **Install each client's token** by writing `~/.config/agent-bus/cloud-token`
   (one line, with the old file backed up first). For a remote host, pipe the
   token through ssh stdin into a script that writes the file, and never pass it
   as an argument.

Rollback is only for a run that has not reached step 9. Once any client has
the new token, putting the previous map back removes that credential and the
client gets 401, so do not restore it; roll forward instead by fixing the
problem under the candidate map. If a rollback is unavoidable, first put a
surviving credential back on every migrated client from its backed-up token file
and authenticate each one against the cloud, and only then remove the new
entries. A permitted rollback needs the same care as the upload: hold the lease,
fetch the manifest and confirm it still equals this run's candidate (if not, a
later change would be lost, so stop), and `PUT` the `previous-map-<stamp>`
field. Classify the result as in step 7. Make the recovery note equal to the
deployed map only on a definitive result: a rejected rollback leaves the
candidate deployed, and an unknown one leaves both maps in place.
The 2026-11-05 run added two agent entries (`claude` on dtm-p1gen7 and on
dtm-p1gen9) to the six-entry deployed map and revoked nothing. It was
run by one operator, the manifest digest matched the recovery note at the start of
the run (it was not rechecked just before the upload), and no lease record was
written. Steps 1 and 6 close those gaps for the next run.

### The hub `auth_token` cannot overlap yet

`require_bearer_auth` in `crates/agent-bus-http/src/http.rs` compares against a
single token. A hub rotation is therefore a flag day: every client, every MCP
environment and the hub config change together, and a client left behind gets
401 from the hub. Do not rotate it by hand. The safe path is to teach the hub to
accept a second, previous token for an overlap window (configured beside
`auth_token` and logged whenever it is used), roll the clients, then drop the
previous token.

Until then the current hub token is recoverable from the Bitwarden note named
above. A rotation on 2026-10-09 left a plaintext copy under
`~/.machine/secrets/agent-bus-rotation/`. Its fingerprint equals the Bitwarden
copy and the running hub's, so it holds nothing the vault does not, and the
owner can remove it once the vault copy is confirmed.
