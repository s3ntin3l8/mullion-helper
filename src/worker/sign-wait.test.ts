import { mkdtempSync, rmSync } from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import { SSH_AGENTC_REQUEST_IDENTITIES, SSH_AGENTC_SIGN_REQUEST, SSH_AGENTC_ADD_IDENTITY } from "./filter.mjs";
import { pipeFilteredNetSocketToChannel } from "./filtered-relay.mjs";
import { createSignWaitTracker, SIGN_WAIT_DELAY_MS } from "./sign-wait.mjs";

function frame(type: number, body = Buffer.alloc(0)) {
  const result = Buffer.alloc(5 + body.length); result.writeUInt32BE(1 + body.length); result[4] = type; body.copy(result, 5); return result;
}
const reply = (n: number) => frame(14, Buffer.alloc(n, 7));
const sign = () => frame(SSH_AGENTC_SIGN_REQUEST, Buffer.from("secret-key-blob"));

describe("sign-wait tracker (fake timers)", () => {
  afterEach(() => vi.useRealTimers());
  function setup() {
    vi.useFakeTimers();
    const events: string[] = [];
    const tracker = createSignWaitTracker({ onOverdue: () => events.push("overdue"), onResolved: () => events.push("resolved") });
    return { events, tracker };
  }
  it("emits overdue once after 3s, then resolved on the reply", () => {
    const { events, tracker } = setup();
    tracker.requestsForwarded([sign()]);
    vi.advanceTimersByTime(SIGN_WAIT_DELAY_MS - 1); expect(events).toEqual([]);
    vi.advanceTimersByTime(1); vi.advanceTimersByTime(20_000); expect(events).toEqual(["overdue"]);
    tracker.replyChunk(reply(10)); expect(events).toEqual(["overdue", "resolved"]);
  });
  it("emits nothing for a quick answer, an unanswered identities request, or no sign request", () => {
    const { events, tracker } = setup();
    tracker.requestsForwarded([sign()]); vi.advanceTimersByTime(100); tracker.replyChunk(reply(5));
    tracker.requestsForwarded([frame(SSH_AGENTC_REQUEST_IDENTITIES)]); vi.advanceTimersByTime(60_000);
    expect(events).toEqual([]);
  });
  it("matches a reply split over several chunks, byte by byte", () => {
    const { events, tracker } = setup();
    tracker.requestsForwarded([sign()]); vi.advanceTimersByTime(3000);
    const r = reply(40);
    for (let i = 0; i < r.length - 1; i++) tracker.replyChunk(r.subarray(i, i + 1));
    expect(events).toEqual(["overdue"]);
    tracker.replyChunk(r.subarray(r.length - 1)); expect(events).toEqual(["overdue", "resolved"]);
  });
  it("matches several pipelined requests to replies in order", () => {
    const { events, tracker } = setup();
    tracker.requestsForwarded([frame(SSH_AGENTC_REQUEST_IDENTITIES), sign(), sign()]);
    tracker.replyChunk(reply(3)); // identities answered; both signs still pending
    vi.advanceTimersByTime(3000); expect(events).toEqual(["overdue", "overdue"]);
    tracker.replyChunk(Buffer.concat([reply(4), reply(5)])); // two replies in one chunk
    expect(events).toEqual(["overdue", "overdue", "resolved", "resolved"]);
  });
  it("close clears timers and resolves what was overdue", () => {
    const { events, tracker } = setup();
    tracker.requestsForwarded([sign(), sign()]); tracker.close(); vi.advanceTimersByTime(10_000);
    expect(events).toEqual([]);
    const second = createSignWaitTracker({ onOverdue: () => events.push("overdue"), onResolved: () => events.push("resolved") });
    second.requestsForwarded([sign()]); vi.advanceTimersByTime(3000); second.close();
    expect(events).toEqual(["overdue", "resolved"]); expect(vi.getTimerCount()).toBe(0);
    second.requestsForwarded([sign()]); expect(vi.getTimerCount()).toBe(0); // closed trackers stay closed
  });
  it("stops tracking instead of growing without bound", () => {
    const { events, tracker } = setup();
    tracker.requestsForwarded(Array.from({ length: 100 }, () => sign())); vi.advanceTimersByTime(10_000);
    expect(events).toEqual([]); expect(vi.getTimerCount()).toBe(0);
  });
});

class FakeChannel {
  closed = false; sendWindow = 1 << 20; sent: Buffer[] = [];
  #data: ((c: Buffer) => void)[] = []; #close: (() => void)[] = [];
  send(c: Buffer) { this.sent.push(c); }
  close() { if (this.closed) return; this.closed = true; this.#close.forEach((l) => l()); }
  eof() {} acknowledgeConsumed() {}
  onData(l: (c: Buffer) => void) { this.#data.push(l); } onEof() {} onDrain() {} onClose(l: () => void) { this.#close.push(l); }
  push(c: Buffer) { this.#data.forEach((l) => l(c)); }
}

describe("sign-wait through the filtered relay with a fake agent socket", () => {
  const dirs: string[] = []; const servers: net.Server[] = []; const clients: net.Socket[] = [];
  afterEach(() => { clients.splice(0).forEach((c) => c.destroy()); servers.splice(0).forEach((s) => s.close()); dirs.splice(0).forEach((d) => rmSync(d, { recursive: true, force: true })); });
  const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));
  async function setup() {
    const dir = mkdtempSync(join(tmpdir(), "sign-wait-")); dirs.push(dir); const path = join(dir, "agent.sock");
    const received: Buffer[] = []; let agentSocket!: net.Socket;
    const server = net.createServer((s) => { agentSocket = s; s.on("data", (d: Buffer) => received.push(d)); }); servers.push(server);
    await new Promise<void>((r) => server.listen(path, r));
    const socket = net.connect({ path }); clients.push(socket); await new Promise((r) => socket.once("connect", r));
    await wait(20);
    const channel = new FakeChannel(); const events: string[] = [];
    pipeFilteredNetSocketToChannel(socket as never, channel as never, { signWait: { delayMs: 60, onOverdue: () => events.push("overdue"), onResolved: () => events.push("resolved") } });
    return { channel, events, received, agent: () => agentSocket };
  }
  it("reports an unanswered sign request once and relays the reply unchanged", async () => {
    const { channel, events, agent } = await setup();
    channel.push(sign()); await wait(200); expect(events).toEqual(["overdue"]);
    const r = reply(33); agent().write(r); await wait(50);
    expect(events).toEqual(["overdue", "resolved"]); expect(Buffer.concat(channel.sent)).toEqual(r);
  });
  it("emits nothing for rejected requests (never reach the agent)", async () => {
    const { channel, events, received } = await setup();
    channel.push(frame(SSH_AGENTC_ADD_IDENTITY)); await wait(200);
    expect(events).toEqual([]); expect(received).toEqual([]);
  });
  it("closing the channel resolves an overdue request and clears the timers", async () => {
    const { channel, events } = await setup();
    channel.push(sign()); await wait(200); channel.close(); expect(events).toEqual(["overdue", "resolved"]);
    channel.push(sign()); await wait(200); expect(events).toEqual(["overdue", "resolved"]);
  });
});
