# Fleet DNS and Cloudflare hub design

This page keeps the durable routing design and the Cloudflare next steps. It
no longer carries a dated status table or the one-off hosts-file receipt from
2026-10-08: the host that table described (`asuspro13`) left the fleet on
2026-11-04, and the addresses it listed were real. Real networks, addresses
and host names belong in each machine's `~/.config/agent-bus/config.json`, not
in this public repository (see
[network-location-routing.md](network-location-routing.md#keeping-real-addresses-out-of-the-source)).
Examples below use documentation values (RFC 5737, `.example` names).

## Design

The durable design is **not** "pick one static LAN IP forever." Multi-homed
laptops leave the lab LAN regularly, so any static address is valid for one
site only. Clients carry an ordered candidate list and choose by detected site.

Canonical pieces in-tree:

| Artifact | Role |
|---|---|
| [agent-hub#79](https://github.com/David-Martel/agent-hub/issues/79) | Roaming-safe ordered hubs, offline outbox, off-site Cloudflare hub/sync |
| `docs/network-location-routing.md` | CIDR + DNS-suffix site detection; `sites`/`hub` on candidates; SSH forward on `:18480` |
| `docs/multi-host-backend-plan-2026-06-26.md` | Headscale/tailnet names over numeric private IPs; single claims authority |
| `docs/per-candidate-hub-auth-20261004.md` | Candidate auth tiers; cloud is not the on-site token space |
| `cloud/agentbus/README.md` | Worker at **`https://agentbus.dtmventures.com`**; DO SQLite; hub/agent/operator tokens |
| PR #110 (`feat/cloud-sync`) | Hub-side sync task steps 0-1 (draft; smoke red) |
| PR #113 | Wrangler/sharp build hygiene for cloud package |

### Route table (by site)

| Client site | Preferred path | Authority |
|---|---|---|
| lab LAN (e.g. `198.51.100.0/24`) | `http://hub.lab.example:8400` (name first, address only as a fallback in local config) | on-site hub |
| lab fabric (point-to-point link) | `http://hub-p2p.example:8400` | on-site hub |
| campus or home (DNS suffix) | `http://localhost:18480` via SSH forward | on-site hub |
| elsewhere | `https://agentbus.dtmventures.com`, **cloud role only** until sync | cloud store |

Claims stay on the **on-site** hub until federation is proven. Cloud is a
separate credential and store (`AGENT_BUS_TOKENS`, never the on-site hub
token).

## Name resolution

- Prefer DHCP/DNS or Headscale MagicDNS names so laptops do not depend on
  hosts-file edits. A hosts-file pin drifts when the hub is re-addressed, which
  is exactly how an earlier pin pointed at a stale address.
- Keep a tailnet name as an optional candidate once it is verified on the
  client's path. Its address stays in local config.
- Record the decision (re-address the hub, map names, or split the name) once
  per fleet rather than per host.

## Cloudflare next steps (priority)

1. Review federation reliability and authorization separately; #110 remains draft until crash-safe ingestion, legacy claims and concurrent presence are validated. Deploy a reviewed, green main revision only.
2. Preserve the complete existing write-only token map and verified recovery copy before additive token minting or rotation. Validate private permissions before storing
   0600; install `~/.config/agent-bus/cloud-token` for client cloud candidate.
3. Enable hub-to-cloud sync on the on-site hub only after token, route, replay, restart, cursor, no-echo and off-site filtering gates pass.
4. Keep cloud candidate `role: cloud`, never authoritative for claims.
5. Re-test off-LAN: health + authenticated send/read with cloud token; expect
   store isolation until sync catches up.

## Coordination

- Thread: `fleet-dns-hub-20261008`
- Related: #79, #80 (outbox), #110, #113
- Quality doctrine: `docs/QUALITY_GATES.md`
