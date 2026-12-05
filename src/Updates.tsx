import { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { api } from "./api";
import { ReleaseNotes } from "./ReleaseNotesView";
import { subscribeWithSnapshot } from "./subscriptions";
import type { AgentStatus } from "./types";

// Two separate update pipelines, shown together: this tray app's own
// (the Tauri updater) and the local Mullion agent's (`mullion-host update`).
// The tray's is labelled "Mullion tray" so the two stay distinguishable.

interface Props {
  helper: { version: string; notes: string | null } | null;
  busy: boolean;
  /** App's `perform`: wraps the call in begin/end_ui_operation and shows errors. */
  run: (operation: () => Promise<void>) => Promise<void>;
}

export function Updates({ helper, busy, run }: Props) {
  const [agent, setAgent] = useState<AgentStatus | null>(null);
  useEffect(() => subscribeWithSnapshot<AgentStatus>(
    (receive) => api.isDesktop ? listen<AgentStatus>("agent-status", (event) => receive(event.payload)) : Promise.resolve(() => {}),
    api.agentStatus,
    setAgent,
    () => {},
  ), []);

  const updating = agent?.update_phase;
  const mullionTarget = agent?.can_update ? agent.update_target : undefined;
  if (!helper && !updating && !mullionTarget) return null;

  return <section className="updates" aria-label="Updates">
    <span className="eyebrow">Updates</span>
    {helper && <div className="update"><div><strong>Mullion tray {helper.version} is available</strong><span>The app will restart after installing.</span><ReleaseNotes notes={helper.notes} /></div><button disabled={busy} onClick={() => void run(api.installUpdate)}>Install update</button></div>}
    {updating
      ? <div className="update" role="status"><div><strong>Updating Mullion…</strong><span>{updating}</span></div></div>
      : mullionTarget && <div className="update"><div><strong>Mullion {mullionTarget} is available</strong><span>{agent?.version ? `This computer runs Mullion ${agent.version}.` : "Mullion updates itself and restarts."}</span></div><button disabled={busy} onClick={() => void run(async () => { await api.updateMullion(); })}>Update Mullion</button></div>}
  </section>;
}
