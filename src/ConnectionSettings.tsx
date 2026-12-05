import { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { api } from "./api";
import { subscribeWithSnapshot } from "./subscriptions";
import { useHostOperation } from "./hostOperation";
import { changesFrom, formFrom, type ConnectionForm } from "./connectionChanges";
import type { AgentStatus, EffectiveConnection } from "./types";

// "Advanced connection settings" for a computer added to a Mullion server.
// Everything goes through `mullion-host agent configure`, the one writer of
// the agent's settings: the tray never edits its .env. None of these values
// is a secret.

interface Props {
  busy: boolean;
  /** App's `perform`: wraps the call in begin/end_ui_operation and shows errors. */
  run: (operation: () => Promise<void>) => Promise<void>;
}

export const UPDATE_MULLION_COPY = "Update Mullion to use this.";

export function ConnectionSettings({ busy, run }: Props) {
  const [agent, setAgent] = useState<AgentStatus | null>(null);
  const [effective, setEffective] = useState<EffectiveConnection | null>(null);
  const [form, setForm] = useState<ConnectionForm>({ primaryUrl: "", name: "", projectsRoots: "" });
  const [unsupported, setUnsupported] = useState(false);
  // Rust's confirmation for a server change, and what it means.
  const [confirmServer, setConfirmServer] = useState<{ confirmation: number; message: string } | null>(null);
  const operation = useHostOperation();
  const [message, setMessage] = useState<string | null>(null);
  const [warning, setWarning] = useState<string | null>(null);
  useEffect(() => subscribeWithSnapshot<AgentStatus>(
    (receive) => api.isDesktop ? listen<AgentStatus>("agent-status", (event) => receive(event.payload)) : Promise.resolve(() => {}),
    api.agentStatus,
    setAgent,
    () => {},
  ), []);

  if (!agent?.can_configure) return null;

  async function load() {
    await run(async () => {
      const result = await api.connectionSettings();
      if (result.result === "update_mullion") { setUnsupported(true); return; }
      if (result.result === "ok" && result.effective) {
        setEffective(result.effective);
        setForm(formFrom(result.effective));
      }
    });
  }

  async function save(confirmation?: number) {
    if (!effective) return;
    const changes = changesFrom(form, effective);
    setMessage(null); setWarning(null);
    if (Object.keys(changes).length === 0) { setMessage("Nothing changed."); return; }
    await run(async () => {
      const result = await api.saveConnectionSettings(confirmation === undefined ? changes : { ...changes, confirmation });
      if (result.result === "needs_confirmation") { setConfirmServer({ confirmation: result.confirmation, message: result.message }); return; }
      setConfirmServer(null);
      if (result.result === "update_mullion") { setUnsupported(true); return; }
      if (result.effective) { setEffective(result.effective); setForm(formFrom(result.effective)); }
      setMessage(result.changed.length === 0 ? "Nothing changed." : result.restarted ? "Saved. Mullion restarted with the new settings." : "Saved.");
      if (result.warning) setWarning(result.warning);
    });
  }

  const override = effective?.projectsRootsSource === "override";
  // Rust refuses a save while another Mullion operation or an update runs.
  const blocked = busy || operation !== null || !!agent.update_phase;
  return <section className="panel connection-settings">
    <details className="repair" onToggle={(event) => { if (event.currentTarget.open && !effective && !unsupported) void load(); }}>
      <summary>Advanced connection settings</summary>
      {unsupported
        ? <p className="hint">{UPDATE_MULLION_COPY}</p>
        : effective && <div className="payload-form">
          <label>Server URL<input value={form.primaryUrl} onChange={(event) => { setConfirmServer(null); setForm({ ...form, primaryUrl: event.target.value }); }} placeholder="https://mullion.example.com" /></label>
          <label>Name on the server<input value={form.name} onChange={(event) => setForm({ ...form, name: event.target.value })} placeholder="This computer's hostname" /></label>
          <label>Project folders<input value={form.projectsRoots} readOnly={override} onChange={(event) => setForm({ ...form, projectsRoots: event.target.value })} placeholder="~/projects" /></label>
          <p className="hint">{override ? "Set from the server's Settings → Hosts; change them there." : "Comma-separated absolute paths (or starting with ~/)."}</p>
          {confirmServer
            ? <div className="host-pairing-actions confirm-replace"><p>{confirmServer.message}</p><button type="button" className="button-danger" disabled={blocked} onClick={() => void save(confirmServer.confirmation)}>Change server anyway</button><button type="button" className="link" disabled={busy} onClick={() => setConfirmServer(null)}>Cancel</button></div>
            : <button type="button" disabled={blocked} onClick={() => void save()}>Save and restart Mullion</button>}
          {message && <p className="notice" role="status">{message}</p>}
          {warning && <p className="agent-warning">{warning}</p>}
        </div>}
    </details>
  </section>;
}
