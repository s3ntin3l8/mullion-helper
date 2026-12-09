/* global MULLION_WORKER_VERSION */
// Private laptop-side worker for the SSH-agent bridge. It is bundled as a
// Node SEA and supervised exclusively by the Tauri tray process. Four verbs:
//   - `pair --payload-stdin` — redeems a Settings-generated payload against
//     POST /api/bridges'
//     pairing code over /ws/agent-bridge, and persists the resulting
//     session credential.
//   - `run` — long-running. Re-authenticates with the persisted credential,
//     wraps the connection in the inbound-only mux (mux.mjs),
//     and for every channel the primary opens, dials this laptop's own real
//     SSH_AUTH_SOCK and pipes the two together.
//   - `inspect` / `version` — machine-readable metadata for the supervisor.

import { computeRenewAt, isRenewalDue, RENEW_CHECK_INTERVAL_MS } from "./renewal-schedule.mjs";
import net from "node:net";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { Agent as UndiciAgent } from "undici";
import { decodePairingPayload } from "./pairing.mjs";
import { attachInboundMux } from "./mux.mjs";
import { pipeFilteredNetSocketToChannel } from "./filtered-relay.mjs";
import { extractFlags, CliUsageError } from "./core.mjs";

// Issue #1049 (Task 4) — `--insecure` lets `pair` and `run` talk to a
// primary whose TLS cert is self-signed/internal-CA (Caddy/nginx dev
// setups, Cloudflare origin-pinned, any reverse proxy that hasn't been
// pointed at a public CA yet). The flag is the WHOLE POINT of this agent
// for that user, so the dispatcher is unconditional at module scope and
// only ever referenced when the flag is actually set — today's behavior
// (strict verification) is unchanged for everyone else.
//
// Reused across every connection, not recreated per call: an undici Agent
// is a real connection pool, and the global `fetch` + `WebSocket` in
// Node ≥22 both accept it as the same `dispatcher` option (Node's global
// WebSocket IS undici's). A `node:https.Agent` with the `agent` option
// would only solve half of this — `fetch` ignores it — so we don't carry
// two dispatcher types where one covers both.
const INSECURE_DISPATCHER = new UndiciAgent({ connect: { rejectUnauthorized: false } });

// The `io` object every worker verb touches:
// stdout/stderr for output, env for reading SSH_AUTH_SOCK/MULLION_HELPER_
// STATE_DIR/etc., onInterrupt for the SIGINT/SIGTERM handling `run`'s
// reconnect loop wires up. Optional fields remain test-injection seams.
export function buildWorkerIo() {
  return {
    stdin: process.stdin,
    stdout: process.stdout,
    stderr: process.stderr,
    env: process.env,
    onInterrupt: (cb) => {
      process.once("SIGINT", cb);
      process.once("SIGTERM", cb);
    },
  };
}

// Mirrors upstream Mullion's src/services/ssh-agent-fanout.ts reconnect ladder —
// same reasoning: fast retries for a blip, backing off for a genuinely
// unreachable primary, never giving up outright (a laptop that's asleep
// for hours must resume forwarding on its own once it wakes, with no
// manual restart).
const RECONNECT_DELAYS_MS = [1000, 2000, 5000, 10000, 30000];
const CONNECT_TIMEOUT_MS = 10_000;
// The primary's own HANDSHAKE_TIMEOUT_MS (routes/agent-bridge.ts) is
// 10_000ms for the FIRST frame after the socket opens — this must be at
// least that long, or a slow-but-honest handshake would be aborted by this
// side before the server even times it out itself.
const HANDSHAKE_TIMEOUT_MS = 10_000;

// Round 3 (session renewal) — POST /api/bridges/renew (routes/agent-
// bridge.ts), called on its own schedule, independent of the WS connect/
// reconnect loop below (see runRun's own comment on why the two are kept
// separate). Fraction and retry ladder mirror
// src/plugins/agent-enrollment.ts's scheduleRenewal()/renew(): ~50% of TTL
// before the deadline, retried on failure rather than given up on — a
// bridge session has no bootstrap credential to fall back to the way an
// agent host's MULLION_AGENT_TOKEN does (bridge-registry.ts's own comment
// on rotateBridgeSession), so a transient renewal failure must keep trying
// rather than surface as a fatal error.
const RENEW_TIMEOUT_MS = 10_000;
const RENEW_RETRY_DELAYS_MS = [5000, 15000, 60000, 300000];

// Issue #1057 — a 429 response carries Retry-After (RFC 9110 §10.2.3 /
// RFC 7231 §7.1.3), either as `<delta-seconds>` (a non-negative integer of
// seconds) or as an HTTP-date when the server expects to be ready at a
// specific wall-clock instant. The fixed 5/15/60/300s ladder above is the
// right shape for "transient network blip, retry at increasing intervals"
// — but a 429 means "the server knows exactly when you can come back",
// and re-running the ladder on top of that produces either a flood of
// premature retries (still under the limit window) or a multi-minute
// pause when the server was happy after a few seconds. Honor the header
// when it's parseable; fall back to the ladder otherwise.
//
// Returned value is in MILLISECONDS, matching RENEW_RETRY_DELAYS_MS's unit
// so the catch block can pick either source with no arithmetic. Returns
// `null` for anything unparseable (no header, junk, past date) — a `null`
// rather than the ladder value here so the catch block owns the fallback
// decision in one place and a future change to the ladder (or a future
// header we want to honor) only touches one site.

// Defense-in-depth (PR #1075 review) — RFC 9110 §10.2.3 imposes no upper
// bound on `<delta-seconds>`, so a server emitting a pathological value
// (bug, fuzz input, integer-overflow upstream) would otherwise lock the
// helper out of that bridge session for an essentially-permanent interval
// (`"999999999"` ≈ 31.7 years, `"4294967295"` ≈ 136 years). Cap at 1h —
// the same shape as RENEW_RETRY_DELAYS_MS's 5/15/60/300s ladder but one
// rung above its worst case, so a well-behaved server (any sane rate
// limit) still gets its full value honored, and an unbounded pathological
// one returns null and falls back to the ladder like any other unparseable
// header.
const MAX_RETRY_AFTER_SECONDS = 3600;

function parseRetryAfter(header) {
  if (header === null || header === undefined) return null;
  const trimmed = String(header).trim();
  if (trimmed === "") return null;
  // `<delta-seconds>` form: a non-negative integer (RFC 9110 §10.2.3).
  if (/^\d+$/.test(trimmed)) {
    const seconds = Number(trimmed);
    // /^\d+$/ guarantees a non-negative integer string, so `seconds` is
    // always finite and >= 0 — no separate NaN/Infinity or negativity
    // guard needed. The only rejection here is the cap above: anything
    // past MAX_RETRY_AFTER_SECONDS is treated as untrustworthy (see
    // that constant's own comment for the rationale).
    if (seconds > MAX_RETRY_AFTER_SECONDS) return null;
    return seconds * 1000;
  }
  // HTTP-date form. Date.parse tolerates all three RFC-allowed formats
  // (IMF-fixdate, RFC 850, asctime) — RFC 9110 §10.2.3 says servers
  // SHOULD use IMF-fixdate and receivers MUST understand all three, so a
  // tolerant client accepting the lot isn't a deviation, it's what the
  // spec asks of a receiver. A past date (server thinks it should be
  // unblocked already) is treated as "retry immediately", which the
  // ladder default of 5s is already too pessimistic for — return null and
  // let the caller fall back to the ladder, which is bounded in the
  // "small" direction by RENEW_RETRY_DELAYS_MS[0] (5s, so a 429 won't
  // busy-loop).
  const ms = Date.parse(trimmed);
  if (Number.isNaN(ms)) return null;
  return Math.max(0, ms - Date.now());
}

// Issue #1057 — typed carrier for a non-401 renewal HTTP failure so the
// catch block can distinguish "429 with Retry-After" (use the header)
// from "500 / connection reset / timeout" (use the ladder). A plain
// Error can't carry the headers, and rebuilding the request in the catch
// would re-pay the timeout cost.
class RenewalHttpError extends Error {
  constructor(status, retryAfterHeader) {
    super(`renewal request failed: HTTP ${status}`);
    this.name = "RenewalHttpError";
    this.status = status;
    this.retryAfterHeader = retryAfterHeader;
  }
}

// 1Password's Win32-OpenSSH-compatible named pipe name.
// Empirically confirmed to accept the mux's concurrent-channel shape (8 and
// 16 simultaneous connections, each a correct independent round trip) —
// issue #874.
export const WINDOWS_DEFAULT_SSH_AUTH_SOCK = "\\\\.\\pipe\\openssh-ssh-agent";

/** Thrown for a handshake the SERVER explicitly rejected (bad pairing code,
 * invalid/expired session) — as opposed to a network-level failure (DNS,
 * refused, timeout). The distinction matters to `run`'s reconnect loop:
 * retrying an explicit rejection with the same credential will never
 * succeed, so it must fail loudly instead of retrying forever into the
 * backoff ladder. */
export class HandshakeRejectedError extends Error {}

// Issue #1049 (Task 4) — `toWsUrl` returns the WSS URL plus whether the
// caller asked to skip TLS verification, so every place that opens a
// socket can pass the same `insecure` bit through to the connection
// without re-deriving it from `baseUrl`.
function toWsUrl(baseUrl, urlPath, opts = {}) {
  const url = new URL(urlPath, baseUrl);
  url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
  return { url: url.toString(), insecure: opts.insecure === true };
}

// Round 3 (session renewal) — baseUrl is already validated http(s) by
// loadCredential/isValidHttpBaseUrl below, so this is a plain path join,
// symmetric with toWsUrl above but without the protocol rewrite. Same
// return shape as toWsUrl for the same `insecure` reason.
function toHttpUrl(baseUrl, urlPath, opts = {}) {
  return { url: new URL(urlPath, baseUrl).toString(), insecure: opts.insecure === true };
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

// PR "instrument and auto-recover the reconnect loop" — before this, every
// WebSocket-level failure (DNS, TCP refused/timeout, TLS verification, a
// non-101 upgrade response) collapsed into the same fixed string,
// "connection error", discarding the one piece of information (the actual
// cause) that would have let a 4-hour outage be diagnosed in one log read
// instead of by hand correlating system logs after the fact. Node's
// WebSocket (undici-backed) attaches the real cause to the "error" event as
// `event.error`, a Node system error carrying `.code` — sometimes one level
// down via `.cause` (undici wraps some of its own connector errors). A
// handshake that reaches the server and gets rejected with a non-101 status
// (misrouted proxy, wrong path, a load balancer serving an HTML error page)
// produces an error with NO such code at all — undici surfaces it as a
// plain "unexpected server response" failure — which is exactly the other
// branch below, and on its own is a materially different signal ("we
// reached something, but it isn't this server") from every code'd case
// ("we never reached anything").
//
// Deliberately does NOT echo the underlying error's free-form `.message`:
// this flows into a persisted log file (Supervisor::handle_stderr) and the
// "Copy details" button, so an unrecognized failure names only its `.code`
// (or nothing, for the no-code case) rather than arbitrary text a
// misbehaving or compromised server-adjacent component could shape.
const WS_ERROR_CODE_PHRASES = {
  ENOTFOUND: "could not resolve the server's hostname",
  EAI_AGAIN: "temporary DNS resolution failure",
  ECONNREFUSED: "connection refused by the server",
  EHOSTUNREACH: "no route to the server",
  ENETUNREACH: "network unreachable",
  ETIMEDOUT: "connection attempt timed out",
  ECONNRESET: "connection reset while connecting",
  EPROTO: "TLS/protocol error while connecting",
  DEPTH_ZERO_SELF_SIGNED_CERT:
    "server certificate is self-signed — see Settings → Allow self-signed TLS certificates",
  SELF_SIGNED_CERT_IN_CHAIN:
    "server certificate chain includes a self-signed certificate — see Settings → Allow self-signed TLS certificates",
  UNABLE_TO_VERIFY_LEAF_SIGNATURE:
    "server certificate not trusted — see Settings → Allow self-signed TLS certificates",
  ERR_TLS_CERT_ALTNAME_INVALID: "server certificate does not match the hostname",
  CERT_HAS_EXPIRED: "server certificate has expired",
};

// Bounded, not `while (error)`: a malicious or merely buggy `.cause` chain
// could otherwise be made circular or unbounded, turning a log line into a
// hang or a stack overflow. 5 is generous — undici's own connector errors
// nest at most two or three deep in practice (e.g. a Happy-Eyeballs
// AggregateError wrapping a per-attempt ConnectTimeoutError wrapping the
// raw system error) — so this only ever gives up on a shape nothing real
// produces.
const MAX_WS_ERROR_CAUSE_DEPTH = 5;

function firstErrorCode(error) {
  let current = error;
  for (let depth = 0; current != null && depth < MAX_WS_ERROR_CAUSE_DEPTH; depth++) {
    if (typeof current.code === "string") return current.code;
    current = current.cause;
  }
  return undefined;
}

export function describeWsError(event) {
  const code = firstErrorCode(event?.error);
  if (typeof code !== "string") {
    return "server did not complete the WebSocket upgrade";
  }
  const phrase = WS_ERROR_CODE_PHRASES[code];
  return phrase ? `${phrase} (${code})` : `connection error (${code})`;
}

/** Opens `ws`, sends `message` as the first (JSON, text) frame per
 * routes/agent-bridge.ts's ClientHandshake protocol, and resolves with the
 * server's `{type:"ready", ...}` reply — leaving `ws` open and undrained of
 * any LATER frame (the mux protocol's binary frames), since this only ever
 * consumes the one handshake reply. Rejects with HandshakeRejectedError for
 * a `{type:"error"}` reply, or a plain Error for anything network-level
 * (connect timeout, socket error, closed before replying). */
function handshake(ws, message) {
  return new Promise((resolve, reject) => {
    let settled = false;
    let replyTimer = null;

    // {once:true} already keeps each of these from firing twice, but does
    // NOT remove a listener that never fired at all — e.g. "error"/"close"
    // stay registered on `ws` for the rest of its lifetime after a normal
    // successful resolve (Hermes review, PR #866). Harmless (they no-op on
    // `settled`), but `ws` is reused afterward for the long-lived mux
    // connection in `run`'s reconnect loop, so cleaning up every listener
    // once settled — not just the one that actually fired — avoids
    // accumulating one extra closure pinned to it per reconnect attempt.
    function cleanup() {
      clearTimeout(connectTimer);
      if (replyTimer !== null) clearTimeout(replyTimer);
      ws.removeEventListener("open", onOpen);
      ws.removeEventListener("message", onMessage);
      ws.removeEventListener("error", onError);
      ws.removeEventListener("close", onClose);
    }

    const connectTimer = setTimeout(() => {
      if (settled) return;
      settled = true;
      cleanup();
      ws.close();
      reject(new Error(`timed out connecting within ${CONNECT_TIMEOUT_MS}ms`));
    }, CONNECT_TIMEOUT_MS);

    function onOpen() {
      clearTimeout(connectTimer);
      ws.send(JSON.stringify(message));
      replyTimer = setTimeout(() => {
        if (settled) return;
        settled = true;
        cleanup();
        ws.close();
        reject(new Error(`no handshake reply within ${HANDSHAKE_TIMEOUT_MS}ms`));
      }, HANDSHAKE_TIMEOUT_MS);
    }

    function onMessage(event) {
      if (settled) return;
      let parsed;
      try {
        parsed = JSON.parse(typeof event.data === "string" ? event.data : "");
      } catch {
        settled = true;
        cleanup();
        reject(new Error("malformed handshake reply"));
        return;
      }
      if (parsed?.type === "error") {
        settled = true;
        cleanup();
        reject(new HandshakeRejectedError(parsed.message || "handshake rejected"));
        return;
      }
      if (parsed?.type !== "ready") {
        settled = true;
        cleanup();
        // Deliberately NOT echoing `parsed` itself, unlike an early version
        // of this rejection: this branch fires on ANY reply shape the
        // server sends that isn't a recognized "error" or "ready", which
        // includes a misbehaving or compromised server, and this text now
        // flows unconditionally into a persisted, easily-copied log file
        // (Supervisor::handle_stderr) and the "Copy details" pairing-UI
        // button — reporting only the reply's own `type` field matches the
        // discipline runPair's own reply-shape check already applies
        // (`unexpected handshake reply shape from ${baseUrl} — refusing to
        // persist it`, below), which never echoes the reply body either.
        const replyType = typeof parsed?.type === "string" ? parsed.type : "unknown";
        reject(new Error(`unexpected handshake reply type: ${replyType}`));
        return;
      }
      settled = true;
      cleanup();
      resolve(parsed);
    }

    function onError(event) {
      if (settled) return;
      settled = true;
      cleanup();
      reject(new Error(`connection error: ${describeWsError(event)}`));
    }

    function onClose() {
      if (settled) return;
      settled = true;
      cleanup();
      reject(new Error("connection closed before completing handshake"));
    }

    ws.addEventListener("open", onOpen, { once: true });
    ws.addEventListener("message", onMessage);
    ws.addEventListener("error", onError, { once: true });
    ws.addEventListener("close", onClose, { once: true });
  });
}

// Issue #820 (PR6) — CodeQL flagged both directions of this credential's
// flow (js/http-to-file-access: the server's handshake reply reaching
// fs.writeFileSync in saveCredential; js/file-access-to-http: the
// credential file's own contents reaching `new WebSocket(...)`/the auth
// handshake in runRun). Both are real code-shape matches for those
// queries' generic "arbitrary network payload written to disk" /
// "arbitrary file content exfiltrated over the network" heuristics, even
// though the actual risk here is bounded (the "server" is whatever
// baseUrl the operator's own pairing payload named, and the "file" is a
// credential this same tool wrote for itself) — validating the exact
// shape every one of these fields is generated in (bridge-registry.ts:
// crypto.randomUUID() for bridgeId, crypto.randomBytes(32).toString("hex")
// for sessionId/sessionSecret) before it crosses either boundary is both
// a genuine hardening (a misbehaving primary or a hand-edited credential
// file is rejected outright, not blindly trusted) and the sanitizing gate
// these queries are designed to recognize.
//
// Round 3 (session renewal) adds two more instances of these SAME two
// flows, not new ones: renewSession's own fetch() call sends
// credential.bridgeId/sessionId (loaded from disk, or persisted from an
// earlier successful handshake) in an outbound request — the js/file-
// access-to-http shape, identical reasoning to runRun's handshake below —
// and saveCredential's own writeFileSync is now also reached from
// renewSession's rotated session_id/expires_at and runRun's synced
// ready.expires_at, both validated with the SAME isValidSessionToken/
// isValidExpiresAt gates before ever reaching this function — the js/
// http-to-file-access shape, identical reasoning to runPair's call below.
const BRIDGE_ID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const SESSION_TOKEN_RE = /^[0-9a-f]{64}$/i;

function isValidBridgeId(value) {
  return typeof value === "string" && BRIDGE_ID_RE.test(value);
}

function isValidSessionToken(value) {
  return typeof value === "string" && SESSION_TOKEN_RE.test(value);
}

function isValidHttpBaseUrl(value) {
  if (typeof value !== "string") return false;
  try {
    const url = new URL(value);
    return url.protocol === "http:" || url.protocol === "https:";
  } catch {
    return false;
  }
}

// Round 3 (session renewal) — `expiresAt` is a new credential-file field;
// `undefined` is explicitly valid here (not just "falls through to
// false"), so a credential file written before this round still loads
// instead of being treated as corrupt. runRun's own renewal scheduler
// reads a missing value as "renew immediately" (see scheduleRenewal).
function isValidExpiresAt(value) {
  if (value === undefined) return true;
  return typeof value === "string" && Number.isFinite(Date.parse(value));
}

// `io.platform`/`io.homedir` are test seams for both storage conventions.
export function stateDir(io) {
  const override = io.env.MULLION_HELPER_STATE_DIR;
  if (override) {
    // Issue #1060 — `override` is accepted verbatim, INCLUDING a relative
    // path. A relative value resolves against `process.cwd()` at every
    // filesystem call below (mkdirSync/writeFileSync/readFileSync), so a
    // supervisor that changes its own cwd between calls (a long-running
    // `run` started from one directory but later re-execed from another,
    // or a wrapper that does `process.chdir` after launch) would end up
    // writing the credential file to a different directory each time —
    // loadCredential next start would read from the LATEST cwd's
    // resolution, possibly missing a file the human expected to find in
    // the path they set. The default fallback chain below always emits
    // an absolute path, so this only bites a deliberate override.
    // Documented in the Mullion SSH-agent guide linked from this repo's README
    // rather than normalized here, since the operator who set a relative
    // path may have done so on purpose (a tmpdir for a sandboxed test).
    return override;
  }
  const platform = io.platform ?? process.platform;
  const home = io.homedir ?? os.homedir();
  if (platform === "win32") {
    const base = io.env.LOCALAPPDATA || path.join(home, "AppData", "Local");
    return path.join(base, "Mullion");
  }
  const base = io.env.XDG_STATE_HOME || path.join(home, ".local", "state");
  return path.join(base, "mullion");
}

export function credentialPath(io) {
  return path.join(stateDir(io), "ssh-agent-bridge.json");
}

/** `null` for a missing or malformed credential file, never a throw. */
export function loadCredential(io) {
  let raw;
  try {
    raw = fs.readFileSync(credentialPath(io), "utf8");
  } catch {
    return null;
  }
  let parsed;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return null;
  }
  const { baseUrl, bridgeId, sessionId, expiresAt } = parsed ?? {};
  if (
    !isValidHttpBaseUrl(baseUrl) ||
    !isValidBridgeId(bridgeId) ||
    !isValidSessionToken(sessionId) ||
    !isValidExpiresAt(expiresAt)
  ) {
    return null;
  }
  return parsed;
}

/** 0700 dir / 0600 file — this credential is a live signing-oracle
 * bearer token for as long as the session is valid, same posture as
 * ssh-agent-socket.ts's own chmodSync(socketPath, 0o600). chmodSync after
 * writeFileSync, not just writeFileSync's own `mode` option, because that
 * option only applies when the file is CREATED — an overwrite of a
 * pre-existing file (re-pairing) would otherwise keep whatever looser
 * mode it already had. */
// Round 3 (session renewal) — write-to-temp-then-rename, not a direct
// writeFileSync, now that this runs on every rotation (~every 12h) rather
// than once at `pair` time: a process killed mid-write (power loss, OOM
// kill) between those two calls used to risk a truncated/corrupt credential
// file at pair-time odds low enough to accept; at a recurring 12h cadence
// for the life of a long-running `run`, the same risk compounds enough to
// be worth the two extra syscalls. `fs.renameSync` within the SAME
// directory is atomic on every platform this ships for (POSIX rename(2);
// Windows MoveFileExW with MOVEFILE_REPLACE_EXISTING for a same-volume
// rename) — a reader (this same process's own next
// loadCredential, or a human `cat`-ing the file) always sees either the
// old, fully-written credential or the new one, never a partial write.
function saveCredential(io, credential) {
  const dir = stateDir(io);
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  const file = credentialPath(io);
  const tmpFile = `${file}.${process.pid}.tmp`;
  try {
    // CodeQL js/http-to-file-access — see the "Accepted risk" comment near
    // loadCredential above; every caller (runPair, runRun, renewSession)
    // validates the server-derived fields it passes here first.
    fs.writeFileSync(tmpFile, `${JSON.stringify(credential, null, 2)}\n`, { mode: 0o600 });
    fs.chmodSync(tmpFile, 0o600);
    fs.renameSync(tmpFile, file);
  } catch (err) {
    // Best-effort cleanup so a write/rename failure (disk full, permission
    // denied) doesn't leave a stray, harmless-but-confusing
    // ssh-agent-bridge.json.<pid>.tmp behind for a human to later wonder
    // about — loadCredential never reads it (fixed filename), so leaving
    // it isn't a correctness issue, just clutter worth cleaning up when we
    // can.
    fs.rmSync(tmpFile, { force: true });
    throw err;
  }
}

/**
 * Validates a successful `/api/bridges/renew` reply and persists the rotated
 * credential to disk. Returns the new credential; throws (persisting
 * nothing) on a malformed reply. Split out of renewSession so the
 * persist-even-when-stopped behaviour (issue #76) is unit-testable.
 */
export function applyRenewalReply(io, current, json) {
  if (!isValidSessionToken(json?.session_id) || !isValidExpiresAt(json?.expires_at)) {
    throw new Error("unexpected renewal reply shape — refusing to persist it");
  }
  const next = { ...current, sessionId: json.session_id, expiresAt: json.expires_at };
  saveCredential(io, next);
  return next;
}

function describeInvocation(io) {
  const program = `"${io.execPath ?? process.execPath}"`;
  return `${(io.platform ?? process.platform) === "win32" ? "& " : ""}${program}`;
}

function describeRunCommand(io) {
  return `${describeInvocation(io)} run`;
}

// Human-readable fallback for worker stderr; the desktop UI owns pairing.
export function describePairCommand(io) {
  return `${describeInvocation(io)} pair --payload-stdin`;
}

async function runPair(args, io) {
  const { flags, rest } = extractFlags(args, {
    name: "string",
    insecure: "boolean",
    json: "boolean",
    "payload-stdin": "boolean",
  });
  let [payload] = rest;
  if (flags["payload-stdin"] === true) {
    if (payload) {
      throw new CliUsageError("pairing payload must be supplied either on stdin or as an argument, not both");
    }
    payload = io.readStdin ? await io.readStdin() : await readAll(io.stdin);
    payload = payload.trim();
  }
  if (!payload) {
    throw new CliUsageError("usage: mullion-bridge-worker pair --payload-stdin [--name <name>] [--insecure] [--json]");
  }
  const decoded = decodePairingPayload(payload);
  if (!decoded) {
    throw new CliUsageError(
      "invalid pairing payload — paste it exactly as shown in Settings -> Hosts -> SSH agent bridges",
    );
  }

  // Issue #1049 (Task 4) — pass --insecure down to the WebSocket so the
  // handshake can complete against a self-signed primary. The dispatcher
  // is only attached when `insecure` is true; today's strict verification
  // is unchanged for the common case.
  const { url: wsUrl, insecure } = toWsUrl(decoded.baseUrl, "/ws/agent-bridge", {
    insecure: flags.insecure,
  });
  const ws = new WebSocket(wsUrl, insecure ? { dispatcher: INSECURE_DISPATCHER } : undefined);
  let ready;
  try {
    ready = await handshake(ws, {
      type: "pair",
      code: decoded.code,
      name: flags.name || os.hostname(),
      platform: process.platform,
    });
  } finally {
    ws.close();
  }
  if (
    !isValidBridgeId(ready.bridge_id) ||
    !isValidSessionToken(ready.session_id) ||
    !isValidExpiresAt(ready.expires_at) ||
    ready.expires_at === undefined
  ) {
    throw new Error(
      `unexpected handshake reply shape from ${decoded.baseUrl} — refusing to persist it`,
    );
  }

  saveCredential(io, {
    baseUrl: decoded.baseUrl,
    bridgeId: ready.bridge_id,
    sessionId: ready.session_id,
    // Round 3 (session renewal) — drives runRun's own proactive-renewal
    // timer. session_secret is deliberately no longer part of this reply
    // (routes/agent-bridge.ts) or persisted here — it was never used to
    // reconnect or renew (both authenticate on session_id alone) and had
    // become a standing trap for a later PR to wire up "meaningfully."
    expiresAt: ready.expires_at,
  });

  if (flags.json === true) {
    io.stdout.write(`${JSON.stringify({ ok: true, base_url: decoded.baseUrl, bridge_id: ready.bridge_id, expires_at: ready.expires_at })}\n`);
  } else {
    io.stdout.write(`paired with ${decoded.baseUrl} — bridge_id ${ready.bridge_id}\nrun ${describeRunCommand(io)} to start forwarding your SSH agent.\n`);
  }
  return 0;
}

async function readAll(stream) {
  if (!stream) throw new CliUsageError("--payload-stdin requires stdin");
  let value = "";
  for await (const chunk of stream) {
    value += chunk;
    if (value.length > 8192) throw new CliUsageError("pairing payload exceeds 8 KiB");
  }
  return value;
}

async function runInspect(args, io) {
  const { flags, rest } = extractFlags(args, { json: "boolean" });
  if (rest.length) throw new CliUsageError("inspect accepts no positional arguments");
  const credential = loadCredential(io);
  const result = credential
    ? { paired: true, base_url: credential.baseUrl, bridge_id: credential.bridgeId, expires_at: credential.expiresAt ?? null }
    : { paired: false, base_url: null, bridge_id: null, expires_at: null };
  io.stdout.write(flags.json === true ? `${JSON.stringify(result)}\n` : `${result.paired ? `paired with ${result.base_url}` : "not paired"}\n`);
  return 0;
}

async function runVersion(args, io) {
  const { flags, rest } = extractFlags(args, { json: "boolean" });
  if (rest.length) throw new CliUsageError("version accepts no positional arguments");
  const version = typeof MULLION_WORKER_VERSION === "string" ? MULLION_WORKER_VERSION : "development";
  io.stdout.write(flags.json === true ? `${JSON.stringify({ version, protocol_version: 1 })}\n` : `${version}\n`);
  return 0;
}

/**
 * Accepted risk (CodeQL js/file-access-to-http, PR #866 — same posture as
 * routes/agent-bridge.ts's own "Accepted risk" comment, PR #860): this
 * function reads the credential file (loadCredential) and its contents
 * flow into an outbound network request (handshake's `ws.send`) below —
 * exactly the shape that query flags, and exactly the intended behavior
 * of "reconnect using the session token I saved earlier," the same
 * pattern every token-based CLI (kubectl, aws, gh) uses. loadCredential
 * already validates baseUrl/bridgeId/sessionId against the precise shape
 * bridge-registry.ts issues them in before returning non-null (see its
 * own comment) — CodeQL's static analysis doesn't recognize that
 * validation as a sanitizer for this query, but it's real hardening
 * against a corrupted or hand-edited credential file; eliminating the
 * flow entirely would mean removing the reconnect-with-saved-credential
 * feature outright, not narrowing it.
 */
// Issue #873 Phase 3 (Windows headless support) — `sshAuthSock` below is
// handed straight to `net.connect({ path })` a few lines down with no
// platform branch at all, on purpose. Node's own `net` module treats a
// Windows named pipe path (`\\.\pipe\openssh-ssh-agent`, 1Password's own
// Win32-OpenSSH-compatible pipe name) as a first-class IPC endpoint for
// `net.connect`'s `path` option, exactly the same shape as a unix domain
// socket path on macOS/Linux — confirmed against Node's own `net.md` docs,
// which document `path` as accepting "an IPC endpoint (Unix domain socket
// or Windows named pipe)" without qualification. One implementation covers
// all three platforms; the Rust supervisor owns autostart. Concurrency behavior of
// 1Password's own pipe under many simultaneous opens (the mux's channel-
// per-request shape) is confirmed working — issue #874, 8 and 16
// simultaneous connections each round-tripped correctly.
async function runRun(args, io) {
  const { flags } = extractFlags(args, {
    "ssh-auth-sock": "string",
    "json-events": "boolean",
    insecure: "boolean",
  });
  // Round 4 (issue #820, tray-repo prerequisites) — a tray needs something
  // more reliable than regex-matching the stderr prose below, which has
  // already been reworded three times across PR1/PR2/PR3. NDJSON on
  // stdout, a stream `run` has never written anything to before now (only
  // `pair` does) — the existing stderr prose is UNCHANGED, so any
  // supervisor/log-watcher already parsing it keeps working exactly as
  // today. See src/worker/README.md for the documented event shapes.
  const jsonEvents = flags["json-events"] === true;
  function emitEvent(type, data = {}) {
    if (!jsonEvents) return;
    io.stdout.write(`${JSON.stringify({ type, ...data })}\n`);
  }
  const platform = io.platform ?? process.platform;
  // Windows has a stable system pipe; macOS sockets are resolved by the supervisor.
  const sshAuthSock =
    flags["ssh-auth-sock"] ||
    io.env.SSH_AUTH_SOCK ||
    (platform === "win32" ? WINDOWS_DEFAULT_SSH_AUTH_SOCK : undefined);
  if (!sshAuthSock) {
    io.stderr.write(
      "no SSH_AUTH_SOCK in this process's environment — pass --ssh-auth-sock <path>, or run this " +
        "under a shell that has SSH_AUTH_SOCK set. Note: a launchd/systemd/autostart job does " +
        "NOT inherit your login shell's SSH_AUTH_SOCK — hardcode the real path there instead (see " +
        "https://github.com/s3ntin3l8/mullion-session-manager/blob/main/docs/ssh-agent.md).\n",
    );
    return 1;
  }
  let credential = loadCredential(io);
  if (!credential) {
    io.stderr.write(
      `not paired yet — run '${describePairCommand(io)}' first ` +
        "(generate <payload> from Settings -> Hosts -> SSH agent bridges on the primary).\n",
    );
    return 1;
  }

  let stopped = false;
  let renewTimer = null; // pending retry after a failed renewal
  let renewCheckTimer = null; // wall-clock poll, see renewal-schedule.mjs
  let renewAt = Infinity;
  // Tracks whichever WebSocket the connect loop below currently has open
  // (or is mid-handshake on) — renewSession's rejection branch uses this to
  // force a prompt shutdown (see there for why a rejected renewal can't
  // just wait for the connection to drop on its own).
  let activeWs = null;
  // Set only by a REJECTED renewal (routes/agent-bridge.ts's 401) — as
  // opposed to a network-level renewal failure, which just retries (see
  // renewSession below). Distinguishes "the credential is genuinely dead,
  // exit 1" from "still connected fine, keep going" at the very end of this
  // function, the same HandshakeRejectedError-vs-plain-Error split the
  // connect loop below already makes for the WS handshake.
  let renewalRejected = false;
  // Live sign-wait trackers, so shutdown can drop their timers (each also
  // closes itself when its channel closes).
  const signWaitTrackers = new Set();
  function closeSignWaitTrackers() {
    for (const tracker of signWaitTrackers) tracker.close();
    signWaitTrackers.clear();
  }
  io.onInterrupt?.(() => {
    stopped = true;
    closeSignWaitTrackers();
    if (renewTimer) clearTimeout(renewTimer);
    if (renewCheckTimer) clearInterval(renewCheckTimer);
    // Same reasoning as the renewal-rejection branch below: `stopped` alone
    // doesn't unblock a loop iteration currently parked on
    // `await new Promise((resolve) => mux.onClose(resolve))` — nothing else
    // was going to close this connection on its own. Pre-existing gap
    // (SIGINT/SIGTERM while connected previously just hung), fixed here
    // since `activeWs` now exists for the identical purpose.
    activeWs?.close();
  });

  // Round 3 (session renewal) — deliberately its own timer loop, independent
  // of the WS connect/reconnect loop below: renewing never tears down or
  // waits on the live connection, so a session in the middle of forwarding
  // real traffic is never disrupted by its own credential's upkeep. Mirrors
  // src/plugins/agent-enrollment.ts's scheduleRenewal()/renew() shape.
  //
  // That independence has one sharp edge (self-review, round 3): if the
  // live WS drops for a completely unrelated reason (network blip, laptop
  // sleep) while a renewal is ALSO in flight, the reconnect loop below can
  // send an "auth" carrying the OLD session id at the exact moment this
  // renewal rotates it server-side — the server correctly rejects that
  // stale id, but the credential itself was never actually invalid, just
  // momentarily out of date. `renewalPromise` lets the reconnect loop's
  // rejection handler wait for any in-flight renewal to settle (so a
  // rotation that's about to succeed isn't raced) before deciding whether
  // a HandshakeRejectedError reflects a genuinely dead credential.
  let renewAttempt = 0;
  let renewalPromise = null;

  function scheduleRenewal() {
    if (renewTimer) clearTimeout(renewTimer);
    renewTimer = null;
    if (stopped) return;
    // computeRenewAt treats a missing expiresAt as "due now" (defensive only
    // — by the time this is first called, right after a successful "auth",
    // there should always be a value), picked up immediately below.
    renewAt = computeRenewAt(credential.expiresAt);
    if (!renewCheckTimer) {
      renewCheckTimer = setInterval(checkRenewal, RENEW_CHECK_INTERVAL_MS);
      renewCheckTimer.unref?.();
    }
    checkRenewal();
  }

  // Polled on a wall-clock interval (and after every successful handshake)
  // rather than armed as one long setTimeout: see renewal-schedule.mjs for
  // why a single monotonic timer misses its deadline across a laptop sleep.
  // Skips while a renewal is in flight or a failure retry is already pending
  // so the poll never doubles up on either.
  function checkRenewal() {
    if (stopped || renewalPromise || renewTimer) return;
    if (isRenewalDue(renewAt)) startRenewal();
  }

  // renewSession() never throws (its own try/catch handles every failure
  // internally, see below) — this wrapper's only job is publishing the
  // in-flight promise to `renewalPromise` for the reconnect loop to await,
  // and clearing it once settled.
  function startRenewal() {
    const p = renewSession();
    renewalPromise = p;
    void p.finally(() => {
      if (renewalPromise === p) renewalPromise = null;
    });
  }

  async function renewSession() {
    if (stopped) return;
    const current = credential;
    try {
      // CodeQL js/file-access-to-http — see the "Accepted risk" comment
      // near loadCredential above; same shape, same reasoning as runRun's
      // own handshake call below. Issue #1049 (Task 4): --insecure
      // reaches the renewal fetch the same way it reaches the WS, so a
      // self-signed primary that paired once can keep renewing too.
      const { url: renewUrl, insecure: renewInsecure } = toHttpUrl(
        current.baseUrl,
        "/api/bridges/renew",
        { insecure: flags.insecure },
      );
      const res = await fetch(renewUrl, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ bridge_id: current.bridgeId, session_id: current.sessionId }),
        signal: AbortSignal.timeout(RENEW_TIMEOUT_MS),
        ...(renewInsecure ? { dispatcher: INSECURE_DISPATCHER } : {}),
      });
      if (stopped && !res.ok) return;
      if (res.status === 401) {
        renewalRejected = true;
        stopped = true;
        io.stderr.write(
          `session renewal rejected — session no longer valid, re-pair with ` +
            `'${describePairCommand(io)}'\n`,
        );
        emitEvent("renewal_rejected");
        // The renewal endpoint rejecting the credential doesn't itself
        // touch the live WS — force it closed rather than silently leaving
        // `run` connected-but-doomed until the connection happens to drop
        // on its own for an unrelated reason (see `activeWs`'s own comment
        // above for why this can't just wait).
        activeWs?.close();
        return;
      }
      if (!res.ok) throw new RenewalHttpError(res.status, res.headers.get("retry-after"));
      const json = await res.json();
      // Issue #76 — the server rotated the session id the moment it sent
      // this 200, so the reply is persisted even when `stopped` was set
      // while the request was in flight: dropping it would leave disk
      // holding an id the server has already retired. Only the follow-up
      // (log, event, re-arm) is skipped once stopped.
      credential = applyRenewalReply(io, current, json);
      if (stopped) return;
      renewAttempt = 0;
      io.stderr.write(`session renewed — valid until ${json.expires_at}\n`);
      emitEvent("session_renewed", { expires_at: json.expires_at });
      scheduleRenewal();
    } catch (err) {
      if (stopped) return;
      // Issue #1057 — 429 carries a server-supplied Retry-After that's
      // strictly more informative than the ladder for rate-limit
      // responses. parseRetryAfter returns `null` for any header we can't
      // (or shouldn't) trust — missing, malformed, or "0 seconds" — and
      // the ladder picks up the slack exactly as it does for non-429
      // failures. Network-level errors (DNS, refused, timeout) reach this
      // catch as plain Errors with no `status`, so they fall through
      // unchanged.
      let delay = RENEW_RETRY_DELAYS_MS[Math.min(renewAttempt, RENEW_RETRY_DELAYS_MS.length - 1)];
      if (err instanceof RenewalHttpError && err.status === 429) {
        const headerDelay = parseRetryAfter(err.retryAfterHeader);
        if (headerDelay !== null) delay = headerDelay;
      }
      renewAttempt++;
      io.stderr.write(`session renewal attempt failed (${err.message}) — retrying in ${delay}ms\n`);
      emitEvent("renewal_retry", { delay_ms: delay, message: err.message });
      renewTimer = setTimeout(() => {
        renewTimer = null;
        startRenewal();
      }, delay);
    }
  }

  // Armed once, after the FIRST successful handshake below — not up front.
  // Arming it here, before any connection exists, would race a legacy
  // credential's missing expiresAt (which schedules an immediate renewal)
  // against the very first "auth" handshake: if the renewal wins that race,
  // it rotates the session id the in-flight handshake is still presenting,
  // and that handshake fails with HandshakeRejectedError over a credential
  // that was never actually invalid — just momentarily stale. Once armed
  // from an authoritative post-handshake expires_at, renewSession's own
  // re-arm-on-success (above) keeps it running on its own schedule,
  // independent of whatever the connect loop below does afterward.
  let renewalArmed = false;

  let attempt = 0;
  while (!stopped) {
    // Captured up front so the rejection handler below can tell whether a
    // HandshakeRejectedError reflects THIS id genuinely being dead, or
    // whether a concurrent renewal already moved credential.sessionId on
    // from under it (see renewalPromise's own comment above).
    const presentedSessionId = credential.sessionId;
    // Hoisted out of the try block (toWsUrl below assigns it) so the catch
    // block can still name the target that was actually attempted, even
    // though the attempt failed -- otherwise "connect failed" carries no
    // more information than "something, somewhere, didn't work".
    let wsUrl;
    // Set by either branch below to { type, data } -- "disconnected" or
    // "connect_failed" -- and emitted once `delay` is known, after the
    // try/catch, so the event can carry it. Left null for every other
    // outcome (a successful connect, a stale-rejection retry with no event
    // at all, or dead_credential/HandshakeRejectedError, which emit their
    // own event and return before delay is ever computed).
    let reconnectEvent = null;
    try {
      // Issue #1049 (Task 4) — same --insecure handling as runPair: when
      // set, attach INSECURE_DISPATCHER so a self-signed primary's WS
      // handshake can complete.
      const { url, insecure } = toWsUrl(credential.baseUrl, "/ws/agent-bridge", {
        insecure: flags.insecure,
      });
      wsUrl = url;
      const ws = new WebSocket(wsUrl, insecure ? { dispatcher: INSECURE_DISPATCHER } : undefined);
      activeWs = ws;
      const ready = await handshake(ws, {
        type: "auth",
        bridge_id: credential.bridgeId,
        session_id: presentedSessionId,
      });
      // Issue #1060 — `ready` is the "auth" handshake's reply (NOT the
      // "pair" handshake's). "auth" is a non-rotating verify (routes/
      // agent-bridge.ts's own comment on round 3), so its reply carries
      // `bridge_id` + `expires_at` but intentionally omits `session_id` —
      // the session id this client just presented is, by construction, the
      // one still in force (no rotation happened, that's the point), and
      // carrying it back would invite a client to overwrite its on-disk
      // credential with its own already-known value. Compare `runPair`
      // above, which DOES validate `ready.session_id` (a freshly-issued
      // session id from the "pair" handshake is the only credential the
      // client could persist). This asymmetry is intentional, not a bug —
      // a future maintainer expecting `ready.session_id` here too would
      // add validation for a field the server never sends on this path.
      attempt = 0;
      io.stderr.write(`connected to ${credential.baseUrl} — bridge_id ${ready.bridge_id}\n`);
      emitEvent("connected", { bridge_id: ready.bridge_id, base_url: credential.baseUrl });

      // ready.expires_at is always present on a successful "auth" (routes/
      // agent-bridge.ts) — sync it in case it drifted from what's on disk
      // (e.g. this file was copied from a machine paired earlier), and use
      // it as the one-time seed for the renewal timer below.
      // Gated like runPair and loadCredential: an unparseable expires_at must
      // not be persisted, or the next loadCredential returns null and forces
      // a re-pair.
      const expiresAtChanged =
        Boolean(ready.expires_at) &&
        isValidExpiresAt(ready.expires_at) &&
        ready.expires_at !== credential.expiresAt;
      if (expiresAtChanged) {
        credential = { ...credential, expiresAt: ready.expires_at };
        saveCredential(io, credential);
      }
      if (!renewalArmed) {
        renewalArmed = true;
        scheduleRenewal();
      } else if (expiresAtChanged) {
        // The primary slid the expiry forward on this reconnect — re-derive
        // the renewal deadline from the new, authoritative value.
        scheduleRenewal();
      } else {
        // Reconnecting after a sleep: a renewal that came due while the
        // machine was asleep shouldn't wait for the next poll.
        checkRenewal();
      }

      const mux = attachInboundMux(ws, {
        onChannel(channel) {
          const socket = net.connect({ path: sshAuthSock });
          // A dial failure (agent app not running, wrong path) must close
          // the CHANNEL, not just the socket — otherwise the ssh client on
          // whatever host opened this channel blocks until its own
          // SSH_AUTH_SOCK-connect timeout instead of failing fast.
          socket.on("error", () => channel.close());
          // Round 4 (issue #820) — filtered, not the raw pipeNetSocketToChannel:
          // this is the authoritative sign-only enforcement point
          // (filter.mjs's own header comment) between the primary
          // and the real local agent. Requests are classified; only
          // REQUEST_IDENTITIES/SIGN_REQUEST ever reach `socket`. Replies are
          // relayed unmodified, same as before.
          pipeFilteredNetSocketToChannel(socket, channel, {
            // Event names only; no request or key data is ever included.
            signWait: {
              onOverdue: () => emitEvent("sign_approval_overdue"),
              onResolved: () => emitEvent("sign_approval_resolved"),
            },
            onTracker(tracker) {
              signWaitTrackers.add(tracker);
              channel.onClose(() => signWaitTrackers.delete(tracker));
            },
          });
        },
      });
      await new Promise((resolve) => mux.onClose(resolve));
      if (stopped) break;
      io.stderr.write("disconnected — reconnecting...\n");
      reconnectEvent = { type: "disconnected", data: {} };
    } catch (err) {
      if (err instanceof HandshakeRejectedError) {
        // A renewal that was in flight when this rejection arrived might be
        // ABOUT to (or might just have) rotated the very id this attempt
        // presented — wait for it to settle (it never throws) before
        // trusting this rejection at all.
        if (renewalPromise) await renewalPromise;
        if (credential.sessionId !== presentedSessionId) {
          // Stale rejection: a concurrent renewal already moved past the id
          // this attempt presented. The credential is fine — retry below
          // with whatever credential.sessionId is now, rather than treating
          // an artifact of the race as proof the session is dead.
          io.stderr.write(
            "auth rejected using a session id superseded by a concurrent renewal — retrying\n",
          );
        } else {
          io.stderr.write(
            `${err.message} — session no longer valid, re-pair with '${describePairCommand(io)}'\n`,
          );
          emitEvent("dead_credential", { message: err.message });
          clearTimeout(renewTimer);
          clearInterval(renewCheckTimer);
          return 1;
        }
      } else {
        io.stderr.write(`connect failed (${wsUrl ?? "unknown target"}): ${err.message}\n`);
        reconnectEvent = { type: "connect_failed", data: { message: err.message, url: wsUrl ?? null } };
      }
    }
    if (stopped) break;
    const delay = RECONNECT_DELAYS_MS[Math.min(attempt, RECONNECT_DELAYS_MS.length - 1)];
    // Emitted here, not at the "disconnected"/"connect_failed" call sites
    // above, specifically so it can carry `delay_ms` -- the supervisor's
    // Reconnecting status otherwise has no way to render a retry countdown
    // while THIS process is still alive and retrying internally (its own
    // retry_in_ms is only ever set on the separate child-process-exit path,
    // supervisor.rs's run_loop, which doesn't fire for as long as this
    // worker keeps running and reconnecting on its own).
    if (reconnectEvent) emitEvent(reconnectEvent.type, { ...reconnectEvent.data, delay_ms: delay });
    attempt++;
    await sleep(delay);
  }
  clearTimeout(renewTimer);
  clearInterval(renewCheckTimer);
  closeSignWaitTrackers();
  return renewalRejected ? 1 : 0;
}

const VERBS = { pair: runPair, run: runRun, inspect: runInspect, version: runVersion };

export async function runWorker(verb, args, io) {
  const target = VERBS[verb];
  if (!target) {
    io.stderr.write(`unknown worker command: ${verb ?? "(none)"}\n`);
    return 2;
  }
  try {
    return await target(args, io);
  } catch (err) {
    if (err instanceof CliUsageError) {
      io.stderr.write(`${err.message}\n`);
      return 2;
    }
    io.stderr.write(`${err instanceof Error ? err.message : String(err)}\n`);
    return 1;
  }
}
