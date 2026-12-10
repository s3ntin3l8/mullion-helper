import { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { api } from "./api";
import { subscribeWithSnapshot } from "./subscriptions";
import { useHostOperation } from "./hostOperation";
import type { AgentStatus, FullDiskAccess as Line, WrapperRefreshView } from "./types";

// macOS: the Mullion server runs as "Mullion Server" (an app wrapper Mullion
// builds), so Full Disk Access is granted to it, not to node. The grant is
// tied to the wrapper's binary and is lost whenever Mullion rebuilds it for a
// new node. The tray shows the state `mullion-host status` reports, opens the
// Privacy pane and asks Mullion to refresh the wrapper; only the user can
// grant the permission.

interface Props {
  busy: boolean;
  /** App's `perform`: wraps the call in begin/end_ui_operation and shows errors. */
  run: (operation: () => Promise<void>) => Promise<void>;
}

export const BUNDLE_NAME = "Mullion Server.app";

function hint(line: Line, refresh: WrapperRefreshView) {
  if (!line.can_refresh) return "Mullion Server couldn't be set up, so the server runs node directly. Re-run the Mullion installer to set it up.";
  if (line.needs_attention) return "Refresh the server wrapper, then grant Full Disk Access again: remove the old “Mullion Server” entry and add the app anew.";
  // A rebuild lost the grant: restarting again can't help, and the refresh outcome says what to do.
  if (line.granted === false && !(refresh.state === "done" && refresh.rebuilt)) return "Already added it? Choose “Refresh server wrapper” to restart the server so it picks the grant up.";
  return null;
}

function RefreshOutcome({ refresh, path }: { refresh: WrapperRefreshView; path: string }) {
  switch (refresh.state) {
    case "running":
      return <p role="status">Refreshing Mullion Server… This can take a minute; the server restarts afterwards.</p>;
    case "done":
      return <div role="status">
        <p>{refresh.rebuilt
          ? <>Mullion Server was rebuilt, so its Full Disk Access is gone. Grant Full Disk Access again: remove the old “Mullion Server” entry, then add <code>{refresh.path ?? path}</code>.</>
          : refresh.restarted ? "Mullion Server is up to date; the server was restarted." : "Mullion Server is up to date."}</p>
        {refresh.warning && <p className="agent-warning">{refresh.warning}</p>}
      </div>;
    case "failed":
      return <p className="agent-warning" role="alert">{refresh.error}</p>;
    default:
      return null;
  }
}

export function FullDiskAccess({ busy, run }: Props) {
  const [agent, setAgent] = useState<AgentStatus | null>(null);
  const [refresh, setRefresh] = useState<WrapperRefreshView>({ state: "idle" });
  const operation = useHostOperation();
  useEffect(() => subscribeWithSnapshot<AgentStatus>(
    (receive) => api.isDesktop ? listen<AgentStatus>("agent-status", (event) => receive(event.payload)) : Promise.resolve(() => {}),
    api.agentStatus,
    setAgent,
    () => {},
  ), []);
  // A refresh started from the tray menu runs before this window may exist.
  useEffect(() => subscribeWithSnapshot<WrapperRefreshView>(
    (receive) => api.isDesktop ? listen<WrapperRefreshView>("wrapper-refresh", (event) => receive(event.payload)) : Promise.resolve(() => {}),
    api.wrapperRefreshStatus,
    setRefresh,
    () => {},
  ), []);

  const line = agent?.full_disk_access;
  if (!line) return null;
  const path = line.path ?? BUNDLE_NAME;
  const running = refresh.state === "running";
  // Rust refuses a refresh while another Mullion operation or an update runs.
  const blocked = operation !== null || !!agent?.update_phase;
  const extra = hint(line, refresh);
  return <section className="panel full-disk-access" aria-label="Full Disk Access">
    <span className="eyebrow">macOS privacy</span>
    <h2>{line.label}</h2>
    {/* In fallback the server runs node directly: the bundle isn't what to grant. */}
    {line.granted === true && <p>Full Disk Access is on for Mullion Server.</p>}
    {line.can_refresh && line.granted !== true && <p>Mullion's server runs as “Mullion Server”. To let its sessions reach all your files, open System Settings → Privacy &amp; Security → Full Disk Access, add <code>{path}</code> and turn it on.</p>}
    {extra && <p className="hint">{extra}</p>}
    <div className="host-pairing-actions">
      <button type="button" className="secondary" onClick={() => void run(api.openFullDiskAccess)}>Open Full Disk Access settings</button>
      {line.can_refresh && <button type="button" disabled={busy || running || blocked} onClick={() => void run(async () => { setRefresh(await api.refreshServerWrapper()); })}>{running ? "Refreshing…" : "Refresh server wrapper"}</button>}
    </div>
    <RefreshOutcome refresh={refresh} path={path} />
  </section>;
}
