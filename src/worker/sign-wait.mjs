// Notices when a forwarded SSH_AGENTC_SIGN_REQUEST has had no reply from the
// local agent for `delayMs` (an approval prompt, e.g. 1Password's, is
// probably waiting on this computer). Purely observational: it is fed the
// frames the sign-only filter already decided to forward, and the raw reply
// bytes coming back, and never alters or holds either.
//
// The agent answers requests in order, so the forwarded frames form a FIFO
// of "kinds" and each complete reply frame pops the head. Reply frames are
// walked by length prefix without buffering their bodies, so memory is
// bounded by `maxPending` queue entries plus a few parser integers.
//
// Nothing here ever reads a frame's body: only its type byte. No key names,
// fingerprints or request data reach the callbacks.
import { SSH_AGENTC_SIGN_REQUEST } from "./filter.mjs";

export const SIGN_WAIT_DELAY_MS = 3000;
// Far above any real pipeline depth. Past it the channel is flooding the
// agent; tracking stops (and is cleaned up) rather than growing.
const MAX_PENDING = 64;

export function createSignWaitTracker({
  onOverdue,
  onResolved,
  delayMs = SIGN_WAIT_DELAY_MS,
  maxPending = MAX_PENDING,
  setTimer = setTimeout,
  clearTimer = clearTimeout,
}) {
  /** @type {({timer: unknown, overdue: boolean} | null)[]} */
  const pending = []; // one entry per forwarded request; null for non-sign
  let disabled = false;
  // Reply-stream framing state.
  let lenBytes = 0; // bytes of the 4-byte length prefix seen so far
  let lenValue = 0;
  let bodyLeft = 0;

  function settle(entry) {
    if (!entry) return;
    clearTimer(entry.timer);
    if (entry.overdue) {
      entry.overdue = false;
      onResolved();
    }
  }

  /** `frames`: complete request frames the filter forwarded, in order. */
  function requestsForwarded(frames) {
    if (disabled) return;
    for (const frame of frames) {
      if (pending.length >= maxPending) return close();
      if (frame.length > 4 && frame[4] === SSH_AGENTC_SIGN_REQUEST) {
        const entry = { timer: null, overdue: false };
        entry.timer = setTimer(() => {
          entry.overdue = true;
          onOverdue();
        }, delayMs);
        entry.timer.unref?.();
        pending.push(entry);
      } else {
        pending.push(null);
      }
    }
  }

  /** Raw bytes read from the agent, passed through untouched elsewhere. */
  function replyChunk(chunk) {
    if (disabled) return;
    let i = 0;
    while (i < chunk.length) {
      if (lenBytes < 4) {
        lenValue = lenValue * 256 + chunk[i++];
        if (++lenBytes === 4) {
          bodyLeft = lenValue;
          if (bodyLeft === 0) frameDone();
        }
        continue;
      }
      const skip = Math.min(bodyLeft, chunk.length - i);
      i += skip;
      bodyLeft -= skip;
      if (bodyLeft === 0) frameDone();
    }
  }

  function frameDone() {
    lenBytes = 0;
    lenValue = 0;
    bodyLeft = 0;
    // An unsolicited frame (nothing pending) is ignored.
    if (pending.length > 0) settle(pending.shift());
  }

  /** Channel closed or worker stopping: drop timers, resolve what's overdue. */
  function close() {
    disabled = true;
    for (const entry of pending.splice(0)) settle(entry);
  }

  return { requestsForwarded, replyChunk, close };
}
