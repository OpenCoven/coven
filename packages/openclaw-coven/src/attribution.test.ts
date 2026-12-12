import fs from "node:fs/promises";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import {
  REPLY_ATTRIBUTION_CONTRACT,
  presentReply,
  refusedReplyPresentation,
  unsupportedDaemonReplyPresentation,
} from "./attribution.js";
import { createReplyAttributionClient } from "./client.js";

function verified(label: string, extra: Record<string, unknown> = {}) {
  return {
    contract: REPLY_ATTRIBUTION_CONTRACT,
    state: "verified",
    label,
    reasons: [],
    author: { familiarId: "nova", harness: "claude", bindingDigest: "d" },
    continuation: { eligible: true },
    ...extra,
  };
}

describe("presentReply", () => {
  it("names the daemon-recorded speaker for a verified direct quotation", () => {
    expect(presentReply(verified("direct_quotation"))).toEqual({
      verified: true,
      label: "direct_quotation",
      speaker: "nova",
      representedRole: null,
      canContinue: true,
      reasons: [],
      actionVerified: null,
    });
  });

  it("shows a represented role beside the actual speaker, never instead of it", () => {
    const shown = presentReply(verified("represented_role", { representedRole: "The Captain" }));
    expect(shown.label).toBe("represented_role");
    expect(shown.speaker).toBe("nova");
    expect(shown.representedRole).toBe("The Captain");
  });

  it.each([
    ["attributed_summary", "not_a_reply"],
    ["isolated_session_output", "isolated_session"],
  ])("keeps the %s label and does not offer continuation", (label, reason) => {
    const shown = presentReply(
      verified(label, { continuation: { eligible: false, reason } }),
    );
    expect(shown.verified).toBe(true);
    expect(shown.label).toBe(label);
    expect(shown.canContinue).toBe(false);
    expect(shown.reasons).toEqual([reason]);
  });

  it("shows no speaker for a mismatch and keeps the daemon's reasons", () => {
    const shown = presentReply(
      verified("direct_quotation", { state: "unverified", reasons: ["content_mismatch"] }),
    );
    expect(shown).toMatchObject({
      verified: false,
      label: "unverified",
      speaker: null,
      canContinue: false,
      reasons: ["content_mismatch"],
    });
  });

  it("labels legacy text as unverified historical text and unavailable history as unverified", () => {
    const legacy = presentReply({
      contract: REPLY_ATTRIBUTION_CONTRACT,
      state: "legacy",
      label: "unverified_historical_text",
      reasons: ["no_attribution_record"],
    });
    expect(legacy).toMatchObject({
      verified: false,
      label: "unverified_historical_text",
      speaker: null,
    });
    const unavailable = presentReply(
      verified("direct_quotation", { state: "unavailable", reasons: ["history_unavailable"] }),
    );
    expect(unavailable).toMatchObject({
      verified: false,
      label: "unverified",
      reasons: ["history_unavailable"],
    });
  });

  it.each([
    ["another contract", verified("direct_quotation", { contract: "coven.reply_attribution.v2" })],
    ["an unknown label", verified("hologram")],
    ["no author", { ...verified("direct_quotation"), author: undefined }],
    ["an empty author", verified("direct_quotation", { author: {} })],
    [
      "an author with no harness",
      verified("direct_quotation", { author: { familiarId: "nova", harness: "" } }),
    ],
    ["an unknown state", verified("direct_quotation", { state: "probably" })],
    ["a truthy non-boolean state", verified("direct_quotation", { state: true })],
    ["an empty object", {}],
    ["a string", "verified"],
    ["null", null],
  ])("fails closed for %s", (_name, answer) => {
    const shown = presentReply(answer);
    expect(shown.verified).toBe(false);
    expect(shown.speaker).toBeNull();
    expect(shown.canContinue).toBe(false);
    expect(shown.reasons.length).toBeGreaterThan(0);
  });

  it("shows an action as verified only with a verified receipt and a verified reply", () => {
    const backed = verified("direct_quotation", { action: { state: "verified", reasons: [] } });
    expect(presentReply(backed).actionVerified).toBe(true);

    const messageOnly = presentReply(
      verified("direct_quotation", {
        action: { state: "unverified", reasons: ["receipt_required"] },
      }),
    );
    expect(messageOnly.verified).toBe(true);
    expect(messageOnly.actionVerified).toBe(false);

    expect(presentReply({ ...backed, state: "unverified" }).actionVerified).toBe(false);
  });

  it("presents an older daemon and a refusal as unverified", () => {
    expect(unsupportedDaemonReplyPresentation()).toMatchObject({
      verified: false,
      label: "unverified",
      canContinue: false,
      reasons: ["daemon_unsupported"],
    });
    expect(refusedReplyPresentation()).toMatchObject({
      verified: false,
      label: "unverified",
      canContinue: false,
      reasons: ["not_found"],
    });
  });
});

describe("createReplyAttributionClient", () => {
  let tmpDir: string;

  beforeEach(async () => {
    tmpDir = await fs.mkdtemp(path.join(os.tmpdir(), "openclaw-coven-attribution-"));
    await fs.chmod(tmpDir, 0o700);
  });

  afterEach(async () => {
    await fs.rm(tmpDir, { recursive: true, force: true });
  });

  function health(replyAttributionContracts?: unknown) {
    return {
      ok: true,
      apiVersion: "coven.daemon.v1",
      covenVersion: "0.0.0",
      capabilities: {
        sessions: true,
        events: true,
        eventCursor: "sequence",
        structuredErrors: true,
        ...(replyAttributionContracts === undefined ? {} : { replyAttributionContracts }),
      },
    };
  }

  async function withDaemon(
    healthBody: unknown,
    resolve: { status: number; body: unknown } | null,
    fn: (socketPath: string, requests: Array<{ url: string; body: string }>) => Promise<void>,
  ): Promise<void> {
    const socketPath = path.join(tmpDir, "coven.sock");
    const requests: Array<{ url: string; body: string }> = [];
    const server = http.createServer((req, res) => {
      let body = "";
      req.on("data", (chunk) => {
        body += String(chunk);
      });
      req.on("end", () => {
        requests.push({ url: `${req.method} ${req.url}`, body });
        res.setHeader("Content-Type", "application/json");
        if (req.url === "/api/v1/health") {
          res.end(JSON.stringify(healthBody));
        } else if (resolve && req.url === "/api/v1/attribution/resolve") {
          res.statusCode = resolve.status;
          res.end(JSON.stringify(resolve.body));
        } else {
          res.statusCode = 404;
          res.end(JSON.stringify({ error: { code: "not_found", message: "no route" } }));
        }
      });
    });
    await new Promise<void>((done, reject) => {
      server.once("error", reject);
      server.listen(socketPath, () => done());
    });
    await fs.chmod(socketPath, 0o600);
    try {
      await fn(socketPath, requests);
    } finally {
      await new Promise<void>((done, reject) => {
        server.close((error) => (error ? reject(error) : done()));
      });
    }
  }

  const request = { reference: { profile: REPLY_ATTRIBUTION_CONTRACT } };

  it.each([
    ["no attribution capability", undefined],
    ["a different contract version", ["coven.reply_attribution.v9"]],
    ["a non-array capability", REPLY_ATTRIBUTION_CONTRACT],
  ])("never asks a daemon with %s and presents the reply as unverified", async (_name, contracts) => {
    await withDaemon(health(contracts), null, async (socketPath, requests) => {
      const shown = await createReplyAttributionClient(socketPath).resolve(request);
      expect(shown).toMatchObject({ verified: false, reasons: ["daemon_unsupported"] });
      expect(requests.map((entry) => entry.url)).toEqual(["GET /api/v1/health"]);
    });
  });

  it("asks a capable daemon and presents its answer", async () => {
    await withDaemon(
      health([REPLY_ATTRIBUTION_CONTRACT]),
      { status: 200, body: verified("direct_quotation") },
      async (socketPath, requests) => {
        const shown = await createReplyAttributionClient(socketPath).resolve(request);
        expect(shown).toMatchObject({ verified: true, speaker: "nova", canContinue: true });
        expect(requests.map((entry) => entry.url)).toEqual([
          "GET /api/v1/health",
          "POST /api/v1/attribution/resolve",
        ]);
        expect(JSON.parse(requests[1]!.body)).toEqual(request);
      },
    );
  });

  it("presents a refused or unknown reference as unverified", async () => {
    await withDaemon(
      health([REPLY_ATTRIBUTION_CONTRACT]),
      {
        status: 404,
        body: { error: { code: "attribution_not_found", message: "No attributable reply." } },
      },
      async (socketPath) => {
        const shown = await createReplyAttributionClient(socketPath).resolve(request);
        expect(shown).toMatchObject({ verified: false, reasons: ["not_found"] });
      },
    );
  });

  it("keeps any other daemon failure an error", async () => {
    await withDaemon(
      health([REPLY_ATTRIBUTION_CONTRACT]),
      { status: 500, body: { error: { code: "internal", message: "boom" } } },
      async (socketPath) => {
        await expect(createReplyAttributionClient(socketPath).resolve(request)).rejects.toThrow(
          "Coven API returned HTTP 500",
        );
      },
    );
  });
});
