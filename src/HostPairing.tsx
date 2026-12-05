import { useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { api } from "./api";
import { subscribeWithSnapshot } from "./subscriptions";
import type { AgentStatus, HostPairingView, ToolingStep } from "./types";

// Wording note: this flow is always "add this computer to Mullion". The SSH
// bridge below already uses "pairing payload" for something different.
export const BLOCKED_COPY = "Mullion isn't installed here, or this version can't pair from the Helper yet. Run the install command shown in Mullion (Settings → Hosts → Add host).";
export const EXPIRED_COPY = "This pairing link expired. Generate a new code in Mullion and open the link again.";

function expiryTime(iso: string): string {
  const date = new Date(iso);
  return Number.isNaN(date.getTime()) ? iso : date.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

function listenTo<T>(event: string) {
  return (receive: (value: T) => void) => api.isDesktop ? listen<T>(event, (message) => receive(message.payload)) : Promise.resolve(() => {});
}

interface Props {
  busy: boolean;
  /** App's `perform`: wraps the call in begin/end_ui_operation and shows errors. */
  run: (operation: () => Promise<void>) => Promise<void>;
}

export function HostPairing({ busy, run }: Props) {
  const [view, setView] = useState<HostPairingView | null>(null);
  const [agent, setAgent] = useState<AgentStatus | null>(null);
  const [step, setStep] = useState<ToolingStep | null>(null);
  const [link, setLink] = useState("");
  const [serverUrl, setServerUrl] = useState("");
  const [code, setCode] = useState("");
  const [formError, setFormError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const revision = useRef(0);

  useEffect(() => subscribeWithSnapshot<HostPairingView>(
    listenTo<HostPairingView>("host-pairing"),
    api.hostPairing,
    (value) => { revision.current++; setView(value); },
    () => {},
  ), []);
  useEffect(() => subscribeWithSnapshot<AgentStatus>(listenTo<AgentStatus>("agent-status"), api.agentStatus, setAgent, () => {}), []);
  useEffect(() => {
    if (!api.isDesktop) return;
    let stop: (() => void) | undefined;
    let cancelled = false;
    void listen<ToolingStep>("host-pairing-progress", (event) => setStep(event.payload)).then((unlisten) => {
      if (cancelled) unlisten(); else stop = unlisten;
    });
    return () => { cancelled = true; stop?.(); };
  }, []);

  // An event that arrives while a command is in flight is newer than the
  // command's own reply.
  async function apply(command: () => Promise<HostPairingView>) {
    const before = revision.current;
    const next = await command();
    if (before === revision.current) setView(next);
  }

  async function submit() {
    const [pastedLink, pastedUrl, pastedCode] = [link.trim(), serverUrl, code];
    setFormError(null); setSubmitting(true);
    try {
      await apply(() => pastedLink ? api.submitHostPairingLink(pastedLink) : api.submitHostPairingParts(pastedUrl, pastedCode));
      // Cleared once Rust holds the request, so the code doesn't linger in the
      // form. Kept on a refusal so a typo doesn't cost the copied code.
      setLink(""); setServerUrl(""); setCode("");
    } catch (error) {
      setFormError(String(error));
    } finally {
      setSubmitting(false);
    }
  }

  // Bound to the request on screen: if another link replaced it since this
  // render, Rust refuses ("The request changed. Review it again.").
  async function confirm(generation: number) {
    setStep(null);
    await run(() => apply(() => api.confirmHostPairing(generation)));
  }

  async function cancel() {
    await run(() => apply(api.cancelHostPairing));
  }

  const disabled = busy || submitting;
  const canSubmit = !!link.trim() || (!!serverUrl.trim() && !!code.trim());

  return <section className="panel host-pairing" aria-live="polite">
    <span className="eyebrow">Mullion</span>
    <p className="agent-status">{agent?.label ?? "Mullion on this computer: checking…"}</p>
    {view?.state === "pending" && <div className="host-pairing-request">
      <h2>Add this computer to the Mullion server at <strong>{view.server_origin}</strong>?</h2>
      <p>Only continue if you just generated this code in Mullion.</p>
      {view.insecure_transport && <p className="agent-warning">This server uses plain http://, so the request isn't encrypted on the way. Only continue on a network you trust.</p>}
      {view.blocked && <p className="agent-warning">{BLOCKED_COPY}<br /><small>{view.blocked}</small></p>}
      {view.error && <p className="agent-warning" role="alert">{view.error}</p>}
      <p className="hint">This request expires at {expiryTime(view.expires_at)}.</p>
      <div className="host-pairing-actions">
        <button disabled={disabled} onClick={() => void confirm(view.generation)}>Confirm</button>
        <button className="secondary" disabled={disabled} onClick={() => void cancel()}>Cancel</button>
      </div>
    </div>}
    {view?.state === "redeeming" && <div className="host-pairing-request">
      <h2>Adding this computer to the Mullion server at <strong>{view.server_origin}</strong>…</h2>
      {step && <p className="hint">{step.step}{step.detail ? ` — ${step.detail}` : ""}</p>}
    </div>}
    {view?.state === "expired" && <div className="host-pairing-request">
      <p>{EXPIRED_COPY}</p>
      <button className="secondary" disabled={disabled} onClick={() => void cancel()}>Dismiss</button>
    </div>}
    {(view === null || view.state === "idle") && <details className="host-pairing-paste">
      <summary>Paste a pairing link</summary>
      <p className="hint">In Mullion, open Settings → Hosts → Add host. If “Open in Helper” didn't bring you here, copy the link, or the server URL and code, into these fields.</p>
      <label>Link<input value={link} onChange={(event) => setLink(event.target.value)} placeholder="mullion://pair?…" autoComplete="off" spellCheck={false} /></label>
      <label>Server URL<input value={serverUrl} onChange={(event) => setServerUrl(event.target.value)} placeholder="https://mullion.example.com" autoComplete="off" spellCheck={false} /></label>
      <label>Code<input type="password" value={code} onChange={(event) => setCode(event.target.value)} autoComplete="off" spellCheck={false} /></label>
      {formError && <p className="agent-warning" role="alert">{formError}</p>}
      <button disabled={disabled || !canSubmit} onClick={() => void submit()}>Continue</button>
    </details>}
  </section>;
}
