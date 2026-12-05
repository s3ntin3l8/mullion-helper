import { invoke } from "@tauri-apps/api/core";
import { getVersion, getName } from "@tauri-apps/api/app";
import type { AgentSocketList, AgentStatus, BridgeStatus, Configured, ConnectionChanges, HostOperationView, HostPairingView, MullionUpdateStarted, Settings, UpdateResult, WrapperRefreshView } from "./types";

const inTauri = "__TAURI_INTERNALS__" in window;
const demoAgentStatus: AgentStatus = { state: "not_detected", label: "Mullion on this computer: not detected" };
const demoStatus: BridgeStatus = { state: "unpaired", base_url: null, bridge_id: null, detail: null, retry_in_ms: null, updated_at: new Date().toISOString(), agent_identities: null, consecutive_connect_failures: 0 };

export const api = {
  isDesktop: inTauri,
  status: () => inTauri ? invoke<BridgeStatus>("bridge_status") : Promise.resolve(demoStatus),
  settings: () => inTauri ? invoke<Settings>("get_settings") : Promise.resolve({ ssh_auth_sock: "", insecure: false, launch_at_login: false }),
  listAgentSockets: () => inTauri ? invoke<AgentSocketList>("list_agent_sockets") : Promise.resolve({ candidates: [], chosen: null }),
  pair: (payload: string) => invoke<BridgeStatus>("pair_bridge", { payload }),
  unpair: () => invoke<BridgeStatus>("unpair_bridge"),
  start: () => invoke<BridgeStatus>("start_bridge"),
  pause: () => invoke<BridgeStatus>("pause_bridge"),
  saveSettings: (settings: Settings) => invoke<Settings>("save_settings", { settings }),
  checkForUpdates: () => invoke<UpdateResult>("check_for_updates"),
  updateStatus: () => inTauri ? invoke<UpdateResult>("get_update_status") : Promise.resolve({ available: false, version: null, notes: null }),
  beginUiOperation: () => inTauri ? invoke<number>("begin_ui_operation") : Promise.resolve(0),
  endUiOperation: (operation: number, success: boolean) => inTauri ? invoke<void>("end_ui_operation", { operation, success }) : Promise.resolve(),
  installUpdate: () => invoke<void>("install_update"),
  hostPairing: () => inTauri ? invoke<HostPairingView>("get_host_pairing") : Promise.resolve<HostPairingView>({ state: "idle" }),
  submitHostPairingLink: (link: string) => invoke<HostPairingView>("submit_host_pairing_link", { link }),
  submitHostPairingParts: (serverUrl: string, code: string) => invoke<HostPairingView>("submit_host_pairing_parts", { serverUrl, code }),
  cancelHostPairing: () => invoke<HostPairingView>("cancel_host_pairing"),
  // `generation` names the request the user saw; Rust refuses a newer one.
  // `replaceExisting` is the explicit second confirmation for a computer
  // that is already added to a server; Rust refuses a replace without it.
  confirmHostPairing: (generation: number, replaceExisting: boolean) => invoke<HostPairingView>("confirm_host_pairing", { generation, replaceExisting }),
  // Rust opens the URL `mullion-host status` reported; the window never passes one.
  openMullionDashboard: () => invoke<void>("open_mullion_dashboard"),
  updateMullion: () => invoke<MullionUpdateStarted>("update_mullion"),
  // Rust opens a fixed System Settings URL (macOS); the window never passes one.
  openFullDiskAccess: () => invoke<void>("open_full_disk_access"),
  wrapperRefreshStatus: () => inTauri ? invoke<WrapperRefreshView>("wrapper_refresh_status") : Promise.resolve<WrapperRefreshView>({ state: "idle" }),
  refreshServerWrapper: () => invoke<WrapperRefreshView>("refresh_server_wrapper"),
  connectionSettings: () => invoke<Configured>("get_connection_settings"),
  saveConnectionSettings: (changes: ConnectionChanges) => invoke<Configured>("save_connection_settings", { changes }),
  hostOperation: () => inTauri ? invoke<HostOperationView>("host_operation") : Promise.resolve<HostOperationView>({ running: null }),
  agentStatus: () => inTauri ? invoke<AgentStatus>("agent_status") : Promise.resolve(demoAgentStatus),
  diagnosticsPath: () => inTauri ? invoke<string>("diagnostics_path") : Promise.resolve(null),
  version: () => inTauri ? getVersion() : Promise.resolve(null),
  // getName() returns package_info().name -- the same productName-derived
  // value the Rust side reads for the log filename (see diagnostics_path).
  // Falls back to the literal outside Tauri rather than null: this feeds
  // a label, not a lookup path, so there's nothing to silently skip.
  appName: () => inTauri ? getName() : Promise.resolve("Mullion"),
};
