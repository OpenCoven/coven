import type {
  CovenAdoptionResult,
  CovenExecutionBinding,
  CovenRequestAdoption,
  CovenSessionRecord,
  LaunchAdoptedCovenSessionInput,
} from "./client.js";

export const PSYCHE_ADOPTION_RESOLUTION_V1 = "psyche.adoption_resolution.v1" as const;
const contract = PSYCHE_ADOPTION_RESOLUTION_V1;
type Contract = typeof contract;
export type CovenResolutionPin = Readonly<{
  contract: Contract;
  authorityId: string;
  retention: "indefinite";
}>;
type Target = { operation: "launch"; sessionId: null } | { operation: "input"; sessionId: string };
type Proof = { contract: Contract; expectedAuthorityId: string };
export type CovenResolutionRequest = Proof &
  Target & {
    executionBinding: CovenExecutionBinding;
    requestAdoption: CovenRequestAdoption;
  };
type Selector = {
  principalRef: string;
  projectDigest: string;
  graphId: string;
  parentSessionId: string | null;
};
export type CovenResolutionQuery = Proof & {
  selector: Selector;
  limit: number;
  cursor: string | null;
};
const statuses = [
  "created",
  "running",
  "idle",
  "completed",
  "failed",
  "killed",
  "orphaned",
] as const;
type Adoption = {
  operation: Target["operation"];
  sessionId: string;
  adoptedAt: string;
  sessionStatus: (typeof statuses)[number];
  delivery: "not_asserted";
};
type Fence = { id: string; committedAt: string; scope: "request" | "request-and-attempt" };
type Evidence =
  | { disposition: "adopted"; adoption: Adoption; fence: null }
  | { disposition: "proven-not-adopted"; adoption: null; fence: Fence }
  | { disposition: "unknown"; adoption: null; fence: null };
type Authority = { contract: Contract; authorityId: string };
export type CovenResolutionData = Authority & Evidence;
export type CovenResolutionItem = Evidence & {
  executionBinding: CovenExecutionBinding;
  requestAdoption: CovenRequestAdoption | null;
};
export type CovenResolutionPage = Authority & {
  items: CovenResolutionItem[];
  nextCursor: string | null;
};

export interface ResolutionMethods {
  negotiateAdoptionResolution(
    persistPin: (authorityId: string) => Promise<void>,
    signal?: AbortSignal,
  ): Promise<CovenResolutionPin>;
  launchResolvedSession(
    input: LaunchAdoptedCovenSessionInput,
    pin: CovenResolutionPin,
    signal?: AbortSignal,
  ): Promise<CovenSessionRecord>;
  sendResolvedInput(
    sessionId: string,
    data: string,
    binding: CovenExecutionBinding,
    adoption: CovenRequestAdoption,
    pin: CovenResolutionPin,
    signal?: AbortSignal,
  ): Promise<CovenAdoptionResult>;
  lookupAdoption(
    request: CovenResolutionRequest,
    signal?: AbortSignal,
  ): Promise<CovenResolutionData>;
  returnOrFence(
    request: CovenResolutionRequest,
    signal?: AbortSignal,
  ): Promise<CovenResolutionData>;
  queryAdoptions(request: CovenResolutionQuery, signal?: AbortSignal): Promise<CovenResolutionPage>;
}

function check(ok: unknown): asserts ok {
  if (!ok) throw new Error("Invalid Coven adoption resolution message");
}

type Fields = Record<string, unknown>;
function fields(value: unknown, keys?: string[]): Fields {
  check(value && typeof value === "object" && !Array.isArray(value));
  if (keys) {
    check(Reflect.ownKeys(value).length === keys.length);
    for (const key of keys) {
      const property = Object.getOwnPropertyDescriptor(value, key);
      check(property?.enumerable && "value" in property);
    }
  }
  return value as Fields;
}

// JSON.parse checks the grammar but silently discards repeated keys. Walk the
// valid input's string tokens before trusting any member, including escaped keys.
export function parseResolutionJSON(raw: string): unknown {
  let value: unknown;
  try {
    value = JSON.parse(raw);
  } catch {
    throw new Error("Invalid Coven adoption resolution JSON");
  }
  const scopes: Set<string>[] = [];
  for (const match of raw.matchAll(/"((?:[^"\\]|\\.)*)"(\s*:)?|[{}]/g)) {
    if (match[0] === "{") scopes.push(new Set());
    else if (match[0] === "}") scopes.pop();
    else if (match[2]) {
      const name = JSON.parse('"' + match[1] + '"') as string;
      const keys = scopes[scopes.length - 1];
      check(!keys.has(name));
      keys.add(name);
    }
  }
  return value;
}

// The peer controls the message and details. Carry only a recognized refusal
// code paired with its specified status, even if the peer echoes request data.
const denials = new Map([
  ["adoption_resolution_invalid", 400],
  ["adoption_resolution_unsupported", 400],
  ["forbidden", 403],
  ["adoption_resolution_conflict", 409],
  ["request_adoption_fenced", 409],
  ["adoption_resolution_unknown", 409],
  ["adoption_resolution_authority_lost", 409],
  ["adoption_resolution_busy", 503],
  ["adoption_resolution_store_error", 500],
]);

export function redactedResolutionError(status: number, body: string): string {
  try {
    const response = fields(parseResolutionJSON(body));
    const code = fields(response.error).code;
    if (response.ok === false && typeof code === "string" && denials.get(code) === status) {
      return JSON.stringify({ ok: false, error: { code } });
    }
  } catch {
    // Unparseable or ambiguous reply. Retain only the transport status.
  }
  return "";
}

function uuid(value: unknown): string {
  check(typeof value === "string" && /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/.test(value));
  return value;
}

function expected(pin: CovenResolutionPin): string {
  fields(pin, ["contract", "authorityId", "retention"]);
  check(pin.contract === contract && pin.retention === "indefinite");
  return uuid(pin.authorityId);
}

function negotiate(value: unknown): CovenResolutionPin {
  const health = fields(value);
  check(health.apiVersion === "coven.daemon.v1");
  check(health.ok === true);
  const capabilities = fields(health.capabilities);
  for (const [key, required] of [
    ["executionBindingContracts", "psyche.execution_binding.v1"],
    ["requestAdoptionContracts", "psyche.request_adoption.v1"],
    ["adoptionResolutionContracts", contract],
  ]) {
    const list = capabilities[key];
    check(
      Array.isArray(list) &&
        list.every((item) => typeof item === "string") &&
        list.includes(required),
    );
  }
  const authorityId = uuid(capabilities.adoptionResolutionAuthorityId);
  check(capabilities.adoptionResolutionRetention === "indefinite");
  return Object.freeze({ contract, authorityId, retention: "indefinite" });
}

const evidenceKeys = ["disposition", "adoption", "fence"];
function envelope(value: unknown, id: string, keys: string[]): Fields {
  const response = fields(value, ["ok", "data"]);
  check(response.ok === true);
  const data = fields(response.data, ["contract", "authorityId", ...keys]);
  check(data.contract === contract && data.authorityId === id);
  return data;
}

function cursor(value: unknown): string | null {
  check(value === null || (typeof value === "string" && value.length > 0));
  return value;
}

type Validators = {
  binding(value: unknown): CovenExecutionBinding;
  adoption(value: unknown): CovenRequestAdoption;
  session(value: unknown): CovenSessionRecord;
  launch(input: LaunchAdoptedCovenSessionInput): LaunchAdoptedCovenSessionInput;
  input(value: unknown): CovenAdoptionResult;
  opaque(value: string): boolean;
  digest(value: string): boolean;
  expiry(value: string): boolean;
};
type Exchange = (
  route: string,
  body: unknown,
  signal?: AbortSignal,
) => Promise<{ status: number; body: unknown }>;

export function resolutionMethods(exchange: Exchange, validate: Validators): ResolutionMethods {
  function time(value: unknown): string {
    check(typeof value === "string" && /^.{19}(?:\.(?:\d{3}){1,3})?Z$/.test(value));
    check(validate.expiry(value.slice(0, 19) + "Z"));
    return value;
  }

  function evidence(data: Fields, target: Target): Evidence {
    const { disposition, adoption, fence } = data;
    switch (disposition) {
      case "unknown":
        check(adoption === null && fence === null);
        return { disposition, adoption, fence };
      case "adopted": {
        check(fence === null);
        const a = fields(adoption, [
          "operation",
          "sessionId",
          "adoptedAt",
          "sessionStatus",
          "delivery",
        ]);
        const sessionId = uuid(a.sessionId);
        check(a.operation === target.operation && a.delivery === "not_asserted");
        check(target.operation === "launch" || target.sessionId === sessionId);
        const sessionStatus = statuses.find((status) => status === a.sessionStatus);
        check(sessionStatus);
        return {
          disposition,
          fence,
          adoption: {
            operation: target.operation,
            delivery: "not_asserted",
            sessionId,
            sessionStatus,
            adoptedAt: time(a.adoptedAt),
          },
        };
      }
      case "proven-not-adopted": {
        check(adoption === null);
        const f = fields(fence, ["id", "committedAt", "scope"]);
        const scope = target.operation === "launch" ? "request-and-attempt" : "request";
        check(f.scope === scope);
        return {
          disposition,
          adoption,
          fence: { id: uuid(f.id), committedAt: time(f.committedAt), scope },
        };
      }
      default:
        throw new Error("Invalid Coven adoption disposition");
    }
  }

  async function resolve(
    route: string,
    request: CovenResolutionRequest,
    signal?: AbortSignal,
  ): Promise<CovenResolutionData> {
    fields(request, [
      "contract",
      "expectedAuthorityId",
      "operation",
      "sessionId",
      "executionBinding",
      "requestAdoption",
    ]);
    check(request.contract === contract);
    const authorityId = uuid(request.expectedAuthorityId);
    const executionBinding = validate.binding(request.executionBinding);
    const requestAdoption = validate.adoption(request.requestAdoption);
    const { operation, sessionId } = request;
    if (operation === "launch")
      check(sessionId === null && requestAdoption.requestDigest === executionBinding.requestDigest);
    else check(operation === "input" && uuid(sessionId));
    const result = await exchange(
      route,
      {
        contract,
        expectedAuthorityId: authorityId,
        operation,
        sessionId,
        executionBinding,
        requestAdoption,
      },
      signal,
    );
    check(result.status === 200);
    const data = envelope(result.body, authorityId, evidenceKeys);
    const target: Target =
      operation === "launch" ? { operation, sessionId: null } : { operation, sessionId };
    return { contract, authorityId, ...evidence(data, target) };
  }

  return {
    async negotiateAdoptionResolution(persistPin, signal) {
      const result = await exchange("health", undefined, signal);
      check(result.status === 200);
      const pin = negotiate(result.body);
      signal?.throwIfAborted();
      await persistPin(pin.authorityId);
      signal?.throwIfAborted();
      return pin;
    },
    async launchResolvedSession(input, pin, signal) {
      const expectedAuthorityId = expected(pin);
      const launch = validate.launch(input);
      check(launch.requestAdoption.requestDigest === launch.executionBinding.requestDigest);
      const result = await exchange("adopted-sessions", { ...launch, expectedAuthorityId }, signal);
      check(result.status === 201 || result.status === 200);
      const session = validate.session(result.body);
      uuid(session.id);
      check(statuses.some((status) => status === session.status));
      check(JSON.stringify(session.executionBinding) === JSON.stringify(launch.executionBinding));
      return session;
    },
    async sendResolvedInput(sessionId, data, binding, adoption, pin, signal) {
      const expectedAuthorityId = expected(pin);
      check(typeof data === "string");
      const result = await exchange(
        "sessions/" + uuid(sessionId) + "/adopted-input",
        {
          expectedAuthorityId,
          data,
          executionBinding: validate.binding(binding),
          requestAdoption: validate.adoption(adoption),
        },
        signal,
      );
      check(result.status === 202 || result.status === 200);
      const receipt = validate.input(result.body);
      check(receipt.replayed === (result.status === 200));
      return receipt;
    },
    lookupAdoption: (request, signal) => resolve("lookup", request, signal),
    returnOrFence: (request, signal) => resolve("return-or-fence", request, signal),
    async queryAdoptions(request, signal) {
      fields(request, ["contract", "expectedAuthorityId", "selector", "limit", "cursor"]);
      const { selector, limit } = request;
      fields(selector, ["principalRef", "projectDigest", "graphId", "parentSessionId"]);
      const { principalRef, projectDigest, graphId, parentSessionId } = selector;
      check(request.contract === contract && Number.isInteger(limit) && limit >= 1 && limit <= 100);
      check(typeof principalRef === "string" && validate.opaque(principalRef));
      check(typeof graphId === "string" && validate.opaque(graphId));
      check(typeof projectDigest === "string" && validate.digest(projectDigest));
      if (parentSessionId !== null) uuid(parentSessionId);
      const authorityId = uuid(request.expectedAuthorityId);
      const result = await exchange(
        "query",
        {
          contract,
          expectedAuthorityId: authorityId,
          limit,
          cursor: cursor(request.cursor),
          selector: { principalRef, projectDigest, graphId, parentSessionId },
        },
        signal,
      );
      check(result.status === 200);
      const data = envelope(result.body, authorityId, ["items", "nextCursor"]);
      check(Array.isArray(data.items) && data.items.length <= limit);
      const items = data.items.map((value) => {
        const item = fields(value, ["executionBinding", "requestAdoption", ...evidenceKeys]);
        const binding = validate.binding(item.executionBinding);
        check(
          binding.principalRef === principalRef &&
            binding.projectDigest === projectDigest &&
            binding.graphId === graphId,
        );
        check(parentSessionId === null || parentSessionId === binding.parent?.sessionId);
        const proof = evidence(item, { operation: "launch", sessionId: null });
        const adoption =
          item.requestAdoption === null ? null : validate.adoption(item.requestAdoption);
        check((proof.disposition === "unknown") === (adoption === null));
        check(!adoption || adoption.requestDigest === binding.requestDigest);
        return { executionBinding: binding, requestAdoption: adoption, ...proof };
      });
      return { contract, authorityId, items, nextCursor: cursor(data.nextCursor) };
    },
  };
}
