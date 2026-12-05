import { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { api } from "./api";
import { subscribeWithSnapshot } from "./subscriptions";
import type { HostOperation, HostOperationView } from "./types";

/** The Mullion operation in flight, if any. Rust refuses a second one; this
 * only lets the window disable its buttons meanwhile. */
export function useHostOperation(): HostOperation | null {
  const [running, setRunning] = useState<HostOperation | null>(null);
  useEffect(() => subscribeWithSnapshot<HostOperationView>(
    (receive) => api.isDesktop ? listen<HostOperationView>("host-operation", (event) => receive(event.payload)) : Promise.resolve(() => {}),
    api.hostOperation,
    (view) => setRunning(view.running),
    () => {},
  ), []);
  return running;
}
