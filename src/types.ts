export type BridgeState = "unpaired" | "starting" | "connected" | "reconnecting" | "paused" | "needs_pairing" | "agent_unavailable" | "error";
export interface BridgeStatus { state: BridgeState; base_url: string | null; bridge_id: string | null; detail: string | null; retry_in_ms: number | null; updated_at: string; agent_identities: number | null; consecutive_connect_failures: number; }
export interface Settings { ssh_auth_sock: string; insecure: boolean; launch_at_login: boolean; }
export interface AgentCandidate { path: string; label: string; reachable: boolean; identities: number | null; }
export interface AgentSocketList { candidates: AgentCandidate[]; chosen: string | null; }
export interface UpdateResult { available: boolean; version: string | null; notes: string | null; }
export interface Notice { kind: "info" | "error"; summary: string; details?: string; }
// Never carries the one-time code: the Rust side keeps it in memory only.
export type ExistingPairing = { state: "unknown" } | { state: "none" } | { state: "paired"; primary_origin?: string };
export type HostPairingView =
  | { state: "idle" }
  | { state: "pending"; generation: number; server_origin: string; expires_at: string; insecure_transport: boolean; existing_pairing: ExistingPairing; blocked?: string; installs_into?: string; error?: string }
  | { state: "redeeming"; server_origin: string; expires_at: string }
  | { state: "expired"; server_origin: string }
  | { state: "done"; server_origin: string; warning?: string };
export interface ToolingStep { step: string; status: "start" | "ok" | "skip" | "log" | "fail"; detail?: string; }
// Mullion on this computer, from `mullion-host status` (or `/ready`). The
// dashboard URL stays in Rust; `has_dashboard` says whether it can be opened.
// macOS: Full Disk Access for "Mullion Server" (the server's app wrapper).
// Absent off macOS, when the wrapper is opted out, or on an older Mullion.
export interface FullDiskAccess { label: string; path?: string; needs_attention: boolean; can_refresh: boolean; granted?: boolean; }
export interface AgentStatusCommon { label: string; version?: string; has_dashboard?: boolean; update_target?: string; update_phase?: string; can_update?: boolean; full_disk_access?: FullDiskAccess; can_configure?: boolean; }
export type AgentStatus = AgentStatusCommon & (
  | { state: "running"; sessions: number }
  | { state: "not_ready" }
  | { state: "not_detected" }
  | { state: "not_installed" }
  | { state: "stopped"; added_to_server: boolean }
  | { state: "not_paired"; sessions?: number }
  | { state: "connected"; primary?: string; sessions?: number }
  | { state: "disconnected"; primary?: string; sessions?: number; channel?: string }
  | { state: "primary"; running: boolean; sessions?: number }
  | { state: "update_mullion" }
);
export interface MullionUpdateStarted { version: string | null; phase: string | null; }
// `mullion-host wrapper refresh`, as the tray last ran it.
export type WrapperRefreshView =
  | { state: "idle" }
  | { state: "running" }
  | { state: "done"; path: string | null; rebuilt: boolean; restarted: boolean; warning: string | null }
  | { state: "failed"; error: string };
// `mullion-host agent configure --json`'s `effective`.
export interface EffectiveConnection { primaryUrl: string | null; name: string | null; projectsRoots: string[]; projectsRootsSource: string; }
export type Configured =
  | { result: "ok"; changed: string[]; restarted: boolean; effective: EffectiveConnection | null; warning?: string }
  // A new server URL for a computer added to a server: show `message`, and
  // only if the user confirms, save again with Rust's `confirmation`.
  | { result: "needs_confirmation"; confirmation: number; message: string }
  | { result: "update_mullion" };
// Only what the user changed; an empty string clears a value. There is no
// `force`: Rust passes it only for a `confirmation` it issued.
export interface ConnectionChanges { primaryUrl?: string; name?: string; projectsRoots?: string; confirmation?: number; }
// The one Mullion operation in flight (refresh, settings save, adding this
// computer, starting an update); the others wait for it.
export type HostOperation = "wrapper_refresh" | "connection_settings" | "add_to_server" | "mullion_update";
export interface HostOperationView { running: HostOperation | null; }
