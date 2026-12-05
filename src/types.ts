export type BridgeState = "unpaired" | "starting" | "connected" | "reconnecting" | "paused" | "needs_pairing" | "agent_unavailable" | "error";
export interface BridgeStatus { state: BridgeState; base_url: string | null; bridge_id: string | null; detail: string | null; retry_in_ms: number | null; updated_at: string; agent_identities: number | null; consecutive_connect_failures: number; }
export interface Settings { ssh_auth_sock: string; insecure: boolean; launch_at_login: boolean; }
export interface AgentCandidate { path: string; label: string; reachable: boolean; identities: number | null; }
export interface AgentSocketList { candidates: AgentCandidate[]; chosen: string | null; }
export interface UpdateResult { available: boolean; version: string | null; notes: string | null; }
export interface Notice { kind: "info" | "error"; summary: string; details?: string; }
// Never carries the one-time code: the Rust side keeps it in memory only.
export type HostPairingView =
  | { state: "idle" }
  | { state: "pending"; generation: number; server_origin: string; expires_at: string; insecure_transport: boolean; existing_pairing: "unknown"; blocked?: string; error?: string }
  | { state: "redeeming"; server_origin: string; expires_at: string }
  | { state: "expired"; server_origin: string };
export interface ToolingStep { step: string; status: "start" | "ok" | "skip" | "log" | "fail"; detail?: string; }
export type AgentStatus =
  | { state: "running"; sessions: number; label: string }
  | { state: "not_ready"; label: string }
  | { state: "not_detected"; label: string };
