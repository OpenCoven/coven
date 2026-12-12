/**
 * Presentation rules for contract `coven.reply_attribution.v1`.
 *
 * The daemon is the only authority that can verify a familiar's reply. A
 * client holds a reference, asks the daemon to resolve it and renders the
 * answer. This module turns that answer into what a client may show. It
 * decides nothing about access or authorship and fails closed: anything it
 * does not recognise is presented as unverified.
 */

export const REPLY_ATTRIBUTION_CONTRACT = "coven.reply_attribution.v1" as const;

/** How a client must present a cited statement. */
export type ReplyPresentationLabel =
  /** The exact reply, in the conversation it was given in. */
  | "direct_quotation"
  /** A summary of a session. Never show it as the reply itself. */
  | "attributed_summary"
  /** The speaker was playing a role. Show the actual speaker with it. */
  | "represented_role"
  /** Output of a session in no durable conversation. Never show it as part of one. */
  | "isolated_session_output"
  /** Text recorded before attribution existed. Readable, never verified. */
  | "unverified_historical_text"
  /** A mismatch, missing evidence, a refusal, an older daemon or an unknown answer. */
  | "unverified";

export type ReplyPresentation = {
  /** `true` only when the daemon answered `verified`. */
  verified: boolean;
  label: ReplyPresentationLabel;
  /** The author the daemon recorded. Never taken from the reference. */
  speaker: string | null;
  /** The role the client named, echoed by the daemon. Shown beside `speaker`. */
  representedRole: string | null;
  /** Whether the daemon would accept a continuation of this exchange. */
  canContinue: boolean;
  /** Why the statement is not verified or cannot be continued. */
  reasons: string[];
  /** `true` only for an action claim matched to an execution receipt; `null` without a claim. */
  actionVerified: boolean | null;
};

const VERIFIED_LABELS: ReadonlySet<string> = new Set([
  "direct_quotation",
  "attributed_summary",
  "represented_role",
  "isolated_session_output",
]);

function unverified(
  label: ReplyPresentationLabel,
  reasons: string[],
  actionVerified: boolean | null = null,
): ReplyPresentation {
  return {
    verified: false,
    label,
    speaker: null,
    representedRole: null,
    canContinue: false,
    reasons,
    actionVerified,
  };
}

/** The daemon does not advertise the contract. Nothing was asked. */
export function unsupportedDaemonReplyPresentation(): ReplyPresentation {
  return unverified("unverified", ["daemon_unsupported"]);
}

/**
 * The daemon answered `attribution_not_found`: the reference matches nothing,
 * or this caller may not see it. The two are indistinguishable by design.
 */
export function refusedReplyPresentation(): ReplyPresentation {
  return unverified("unverified", ["not_found"]);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function stringList(value: unknown): string[] {
  return Array.isArray(value)
    ? value.filter((item): item is string => typeof item === "string")
    : [];
}

/** Turn a resolve or mint answer into what a client may show. */
export function presentReply(resolution: unknown): ReplyPresentation {
  if (!isRecord(resolution) || resolution.contract !== REPLY_ATTRIBUTION_CONTRACT) {
    return unverified("unverified", ["unknown_contract"]);
  }
  const state = resolution.state;
  const reasons = stringList(resolution.reasons);
  const actionVerified = Object.hasOwn(resolution, "action")
    ? state === "verified" && isRecord(resolution.action) && resolution.action.state === "verified"
    : null;
  if (state !== "verified") {
    return unverified(
      state === "legacy" ? "unverified_historical_text" : "unverified",
      reasons.length > 0 ? reasons : ["not_verified"],
      actionVerified,
    );
  }
  const label = resolution.label;
  if (typeof label !== "string" || !VERIFIED_LABELS.has(label)) {
    return unverified("unverified", ["unknown_label"]);
  }
  const author = resolution.author;
  // The daemon always names the harness it launched. Without it there is no
  // recorded author to show, whatever else the answer says.
  if (!isRecord(author) || typeof author.harness !== "string" || author.harness === "") {
    return unverified("unverified", ["missing_author"]);
  }
  const speaker =
    typeof author.familiarId === "string" && author.familiarId !== ""
      ? author.familiarId
      : author.harness;
  const continuation = isRecord(resolution.continuation) ? resolution.continuation : {};
  const canContinue = continuation.eligible === true;
  if (!canContinue && typeof continuation.reason === "string") {
    reasons.push(continuation.reason);
  }
  return {
    verified: true,
    label: label as ReplyPresentationLabel,
    speaker,
    representedRole:
      typeof resolution.representedRole === "string" ? resolution.representedRole : null,
    canContinue,
    reasons,
    actionVerified,
  };
}
