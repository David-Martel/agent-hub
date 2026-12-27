import { describe, expect, it } from "vitest";
import {
  api, apiJson, AUTH_TOKEN, CLAUDE_TOKEN, HUB_A, HUB_A_TOKEN, HUB_B, HUB_B_TOKEN,
  OPERATOR_TOKEN, postJson, putJson,
} from "./helpers";

// agent-hub#82 review M9: presence is now keyed by (hub-or-host, agent), not
// agent alone, so an arbitrary synthetic agent name (e.g.
// "claude-presence-test") must come from a token that's allowed to VOUCH for
// it — a hub-role token — rather than the default CLAUDE_TOKEN, which is
// bound to agent "claude" specifically.

describe("PUT /presence/:agent", () => {
  it("sets presence and returns the Presence shape", async () => {
    const { status, body } = await putJson<Record<string, unknown>>(
      "/presence/claude-presence-test",
      {
        status: "online",
        session_id: "session-1",
        capabilities: ["mcp", "http"],
        ttl_seconds: 300,
        metadata: { host: "asuspro13" },
      },
      HUB_A_TOKEN,
    );
    expect(status).toBe(200);
    expect(body).toMatchObject({
      agent: "claude-presence-test",
      status: "online",
      protocol_version: "1.0",
      session_id: "session-1",
      capabilities: ["mcp", "http"],
      ttl_seconds: 300,
    });
  });

  it("an agent-role token sets presence for its OWN agent name with no hub vouching needed", async () => {
    const { status, body } = await putJson<Record<string, unknown>>(
      "/presence/claude",
      { status: "online" },
      CLAUDE_TOKEN,
    );
    expect(status).toBe(200);
    expect(body).toMatchObject({ agent: "claude", status: "online" });
  });

  it("REJECTS an agent-role token setting presence for a DIFFERENT agent (403)", async () => {
    const { status } = await putJson("/presence/someone-else", { status: "online" }, CLAUDE_TOKEN);
    expect(status).toBe(403);
  });

  it("rejects an empty agent", async () => {
    const { status } = await putJson("/presence/%20", { status: "online" }, HUB_A_TOKEN);
    expect(status).toBe(400);
  });

  it("accepts agent-hub#79's network_context field", async () => {
    const { body } = await putJson<{ network_context?: string }>(
      "/presence/roaming-agent",
      { status: "online", network_context: "offsite" },
      HUB_A_TOKEN,
    );
    expect(body.network_context).toBe("offsite");
  });

  it("rejects presence metadata matching an obvious PHI pattern (review M7)", async () => {
    const { status, body } = await putJson<{ error: string }>(
      "/presence/phi-metadata-agent",
      { status: "online", metadata: { note: "patient name is on file" } },
      HUB_A_TOKEN,
    );
    expect(status).toBe(400);
    expect(body.error).toMatch(/PHI/);
  });
});

describe("GET /presence", () => {
  it("lists live presence records", async () => {
    await putJson("/presence/list-test-agent", { status: "online", ttl_seconds: 300 }, HUB_A_TOKEN);
    const { body } = await apiJson<Array<{ agent: string }>>("/presence");
    expect(body.some((p) => p.agent === "list-test-agent")).toBe(true);
  });

  it("two different hubs' same-named agent do not collide (review M9)", async () => {
    const agent = `dup-agent-${crypto.randomUUID()}`;
    await putJson(`/presence/${agent}`, { status: "online" }, HUB_A_TOKEN);
    await putJson(`/presence/${agent}`, { status: "busy" }, HUB_B_TOKEN);

    const { body } = await apiJson<Array<{ agent: string; status: string; origin_hub?: string }>>("/presence");
    const rows = body.filter((p) => p.agent === agent);
    expect(rows).toHaveLength(2);
    expect(rows.some((r) => r.origin_hub === HUB_A && r.status === "online")).toBe(true);
    expect(rows.some((r) => r.origin_hub === HUB_B && r.status === "busy")).toBe(true);
  });
});

describe("GET /presence/history", () => {
  it("records every set_presence call, newest first", async () => {
    await putJson("/presence/history-test-agent", { status: "online" }, HUB_A_TOKEN);
    await putJson("/presence/history-test-agent", { status: "busy" }, HUB_A_TOKEN);
    const { body } = await apiJson<Array<{ agent: string; status: string }>>(
      "/presence/history?agent=history-test-agent",
    );
    expect(body.length).toBeGreaterThanOrEqual(2);
    expect(body[0]?.status).toBe("busy");
  });
});

describe("GET /presence/history/export", () => {
  const path = "/presence/history/export";
  type Page = {
    through_seq: number;
    total_count: number;
    next_after_seq: number;
    has_more: boolean;
    events: Array<{ seq: number }>;
  };

  // Protects historical metadata in src/index.ts. The operator control rules
  // out a missing route, and test bindings exercise all roles plus dev fallback.
  it("requires operator credentials before parsing the query and forbids caching", async () => {
    for (const token of [null, AUTH_TOKEN, CLAUDE_TOKEN, HUB_A_TOKEN, OPERATOR_TOKEN]) {
      const res = await api(path, {}, token);
      expect(res.status).toBe(token === null ? 401 : token === OPERATOR_TOKEN ? 200 : 403);
      expect(res.headers.get("cache-control")).toBe("no-store");
      if (!res.ok) expect(await res.json()).not.toHaveProperty("events");
    }
    expect((await api(path + "?limit=bad", {}, HUB_A_TOKEN)).status).toBe(403);
  });

  // Protects the seq boundary in src/do-buslog.ts. Synthetic synced and direct
  // writes detect a time cutoff, lossy projections and late-arrival page drift.
  it("exports the retained log in order with a fixed upper bound and full provenance", async () => {
    const read = async (query = "") => {
      const { status, body } = await apiJson<Page>(path + query, {}, OPERATOR_TOKEN);
      expect(status).toBe(200);
      return body;
    };
    const start = await read();
    const event = {
      agent: "archive-sample", status: "busy", session_id: "sample", origin_id: 413,
      timestamp_utc: "2021-01-01T00:00:00.123456Z", protocol_version: "1.0",
      metadata: { nested: [true, 42, null] }, capabilities: ["sample"], ttl_seconds: 89,
    };
    const pushed = await postJson("/sync/push-presence", { events: [event] }, HUB_A_TOKEN);
    expect(pushed.body).toMatchObject({ accepted: 1, rejected: [] });
    const direct = await putJson<Record<string, unknown>>(
      "/presence/archive-direct", { network_context: "offsite" }, HUB_B_TOKEN,
    );
    expect(direct.status).toBe(200);
    const first = await read(`?after_seq=${start.through_seq}&limit=1`);
    expect(first.total_count).toBe(start.total_count + 2);
    expect(first.has_more).toBe(true);
    expect(first.events).toEqual([{
      // validateTimestampUtc in src/validation.ts canonicalizes on ingestion.
      ...event, timestamp_utc: "2021-01-01T00:00:00.123000Z", seq: first.next_after_seq, origin_hub: HUB_A,
      network_context: null, ingested_at_utc: expect.stringMatching(/^\d{4}-/),
    }]);
    expect(first.next_after_seq).toBeGreaterThan(start.through_seq);
    expect(first.through_seq).toBeGreaterThan(first.next_after_seq);
    expect((await putJson("/presence/archive-late", {}, HUB_A_TOKEN)).status).toBe(200);
    const second = await read(`?after_seq=${first.next_after_seq}&through_seq=${first.through_seq}&limit=1`);
    expect(second).toEqual({
      through_seq: first.through_seq, total_count: first.total_count, has_more: false,
      next_after_seq: first.through_seq,
      events: [{ ...direct.body, seq: first.through_seq, origin_id: null, ingested_at_utc: expect.any(String) }],
    });
    const end = await read(`?after_seq=${first.through_seq}&through_seq=${first.through_seq}`);
    expect(end).toMatchObject({ events: [], has_more: false, next_after_seq: first.through_seq });
    const latest = await read(`?after_seq=${first.through_seq}`);
    expect(latest.through_seq).toBeGreaterThan(first.through_seq);
    expect(latest.events).toMatchObject([{ agent: "archive-late" }]);
  });

  // Protects the payload bound in src/do-buslog.ts. With near-limit synthetic
  // metadata, a short page must resume at the first row that did not fit.
  it("resumes after a byte-limited page without dropping the overflow event", async () => {
    const start = await apiJson<Page>(path, {}, OPERATOR_TOKEN);
    expect(start.status).toBe(200);
    const events = Array.from({ length: 65 }, (_, i) => ({
      agent: "large-sample", origin_id: 1000 + i, metadata: { value: "x".repeat(65_500) },
    }));
    const pushed = await postJson("/sync/push-presence", { events }, HUB_A_TOKEN);
    expect(pushed.body).toMatchObject({ accepted: events.length, rejected: [] });
    const first = await apiJson<Page>(path + `?after_seq=${start.body.through_seq}&limit=200`, {}, OPERATOR_TOKEN);
    expect(first.status).toBe(200);
    expect(first.body.events).toHaveLength(64);
    expect(first.body.has_more).toBe(true);
    const next = await apiJson<Page>(
      path + `?after_seq=${first.body.next_after_seq}&through_seq=${first.body.through_seq}`, {}, OPERATOR_TOKEN,
    );
    expect(next.body.events).toMatchObject([{ origin_id: 1064 }]);
    expect(next.body.has_more).toBe(false);
  });

  // Protects restart safety in src/index.ts. A synthetic operator must get a
  // hard failure for ambiguous, out-of-range or impossible snapshot bounds.
  it("rejects invalid cursors and limits instead of silently truncating the export", async () => {
    for (const query of [
      "after_seq=-1", "after_seq=1.5", "after_seq=1&after_seq=2", "through_seq=",
      "through_seq=9007199254740992", "through_seq=9007199254740991", "after_seq=1&through_seq=0",
      "limit=0", "limit=201", "limit=5oops", "through=1", "agent=sample",
    ]) {
      const res = await api(path + "?" + query, {}, OPERATOR_TOKEN);
      expect(res.status, query).toBe(400);
    }
  });
});
