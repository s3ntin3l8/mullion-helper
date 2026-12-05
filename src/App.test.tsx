import { within, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { App } from "./App";
import type { AgentSocketList, AgentStatus, BridgeStatus, HostPairingView, Settings } from "./types";

const WORKER_CRASH = "Fatal process out of memory: Failed to reserve virtual memory for CodeRange\n----- Native stack trace -----\n1: node::Start(int, char**)\n2: start";

// jsdom never has __TAURI_INTERNALS__, so the real api.ts always takes its
// "not in Tauri" branch and never calls invoke — mocking @tauri-apps/api/core
// (as this file used to) can never reach anything past the unpaired demo
// status. Mocking the app's own api module instead makes every state,
// including paired/connected, reachable and stubbable per-test.
const { mockApi } = vi.hoisted(() => {
  const unpairedStatus: BridgeStatus = { state: "unpaired", base_url: null, bridge_id: null, detail: null, retry_in_ms: null, updated_at: new Date().toISOString(), agent_identities: null, consecutive_connect_failures: 0 };
  const defaultSettings: Settings = { ssh_auth_sock: "", insecure: false, launch_at_login: false };
  return {
    mockApi: {
      isDesktop: false,
      status: vi.fn(async (): Promise<BridgeStatus> => unpairedStatus),
      settings: vi.fn(async (): Promise<Settings> => defaultSettings),
      listAgentSockets: vi.fn(async (): Promise<AgentSocketList> => ({ candidates: [], chosen: null })),
      pair: vi.fn(async (): Promise<BridgeStatus> => { throw WORKER_CRASH; }),
      unpair: vi.fn(async (): Promise<BridgeStatus> => unpairedStatus),
      start: vi.fn(async (): Promise<BridgeStatus> => unpairedStatus),
      pause: vi.fn(async (): Promise<BridgeStatus> => unpairedStatus),
      saveSettings: vi.fn(async (settings: Settings): Promise<Settings> => settings),
      checkForUpdates: vi.fn(async () => ({ available: false, version: null as string | null, notes: null as string | null })),
      updateStatus: vi.fn(async () => ({ available: false, version: null as string | null, notes: null as string | null })),
      beginUiOperation: vi.fn(async () => 1),
      endUiOperation: vi.fn(async () => {}),
      installUpdate: vi.fn(async (): Promise<void> => undefined),
      diagnosticsPath: vi.fn(async (): Promise<string | null> => null),
      version: vi.fn(async (): Promise<string | null> => "0.1.10"),
      appName: vi.fn(async (): Promise<string> => "Mullion"),
      hostPairing: vi.fn(async (): Promise<HostPairingView> => ({ state: "idle" })),
      agentStatus: vi.fn(async (): Promise<AgentStatus> => ({ state: "not_detected", label: "Mullion on this computer: not detected" })),
      submitHostPairingLink: vi.fn(async (): Promise<HostPairingView> => ({ state: "idle" })),
      submitHostPairingParts: vi.fn(async (): Promise<HostPairingView> => ({ state: "idle" })),
      cancelHostPairing: vi.fn(async (): Promise<HostPairingView> => ({ state: "idle" })),
      confirmHostPairing: vi.fn<(generation: number, replaceExisting: boolean) => Promise<HostPairingView>>(async () => ({ state: "idle" })),
      openMullionDashboard: vi.fn(async (): Promise<void> => undefined),
      wrapperRefreshStatus: vi.fn(async () => ({ state: "idle" as const })),
      refreshServerWrapper: vi.fn(async () => ({ state: "idle" as const })),
      openFullDiskAccess: vi.fn(async (): Promise<void> => undefined),
      hostOperation: vi.fn(async () => ({ running: null })),
      connectionSettings: vi.fn(async () => ({ result: "update_mullion" as const })),
      saveConnectionSettings: vi.fn(async () => ({ result: "update_mullion" as const })),
      updateMullion: vi.fn(async () => ({ version: "1.3.0" as string | null, phase: "downloading" as string | null })),
    },
  };
});

vi.mock("./api", () => ({ api: mockApi }));

vi.mock("@tauri-apps/plugin-autostart", () => ({
  isEnabled: vi.fn(async () => false),
  enable: vi.fn(async () => {}),
  disable: vi.fn(async () => {}),
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

afterEach(() => {
  mockApi.isDesktop = false;
  vi.clearAllMocks();
  // Several components subscribe to the agent status, so tests set it with
  // mockResolvedValue; put the default back for the next test.
  mockApi.agentStatus.mockImplementation(async (): Promise<AgentStatus> => ({ state: "not_detected", label: "Mullion on this computer: not detected" }));
});

const connectedStatus: BridgeStatus = { state: "connected", base_url: "https://mullion.example", bridge_id: "bridge-123", detail: null, retry_in_ms: null, updated_at: new Date().toISOString(), agent_identities: null, consecutive_connect_failures: 0 };
const unpairedStatus: BridgeStatus = { state: "unpaired", base_url: null, bridge_id: null, detail: null, retry_in_ms: null, updated_at: new Date().toISOString(), agent_identities: null, consecutive_connect_failures: 0 };

describe("Mullion window", () => {
  it("shows the pairing workflow when no bridge is paired", async () => {
    const { container } = render(<App />);
    expect(await screen.findByText("Connect this computer")).toBeVisible();
    expect(screen.getByRole("button", { name: "Pair and start" })).toBeDisabled();
    expect(screen.getByText("Closing discards unsaved entries; the bridge keeps running.")).toBeVisible();
    expect(container.querySelector("header svg.brand-mark")).toBeInTheDocument();
    expect(container.querySelector("header img")).not.toBeInTheDocument();
  });

  it("shows a failed worker pairing as a summary line with the rest collapsed behind details", async () => {
    const user = userEvent.setup();
    render(<App />);
    await screen.findByText("Connect this computer");

    await user.type(screen.getByPlaceholderText("Paste pairing payload"), "some-payload");
    await user.click(screen.getByRole("button", { name: "Pair and start" }));

    const alert = await screen.findByRole("alert");
    const summary = alert.querySelector("p");
    expect(summary).toHaveTextContent("Fatal process out of memory: Failed to reserve virtual memory for CodeRange");
    expect(summary).not.toHaveTextContent("Native stack trace");

    const details = alert.querySelector("details");
    expect(details).not.toBeNull();
    expect(details).not.toHaveAttribute("open");
    expect(details).toHaveTextContent("----- Native stack trace -----");
    expect(details).toHaveTextContent("node::Start(int, char**)");

    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true });
    await user.click(screen.getByRole("button", { name: "Copy details" }));
    expect(writeText).toHaveBeenCalledWith("Mullion 0.1.10\n----- Native stack trace -----\n1: node::Start(int, char**)\n2: start");
    expect(await screen.findByRole("button", { name: "Copied" })).toBeInTheDocument();
  });

  it("shows the running version in the footer", async () => {
    render(<App />);
    await screen.findByText("Connect this computer");
    expect(await screen.findByText("· v0.1.10")).toBeVisible();
  });

  it("offers re-pair and unpair once a bridge is already paired, and unpair round-trips through the API", async () => {
    const user = userEvent.setup();
    mockApi.status.mockResolvedValueOnce(connectedStatus);
    mockApi.unpair.mockResolvedValueOnce(unpairedStatus);
    render(<App />);

    await screen.findByText("Bridge connected");
    // The first-time-setup panel must not also render once paired.
    expect(screen.queryByText("Connect this computer")).not.toBeInTheDocument();

    expect(screen.getByText("Re-pair this computer")).toBeVisible();
    expect(screen.queryByText("Remove this computer's pairing?")).not.toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Unpair this computer" }));
    expect(screen.getByText("Remove this computer's pairing?")).toBeVisible();

    await user.click(screen.getByRole("button", { name: "Unpair" }));

    expect(mockApi.unpair).toHaveBeenCalledTimes(1);
    await screen.findByText("Connect this computer");
    expect(screen.queryByText("Remove this computer's pairing?")).not.toBeInTheDocument();
  });

  it("collapses the unpair confirm row and refreshes the stale status when the unpair call itself fails", async () => {
    const user = userEvent.setup();
    // By the time unpair() can reject, the backend has already stopped
    // everything -- simulate it reporting that via the post-rejection
    // refresh, rather than leaving the pre-unpair "connected" status
    // showing as if nothing had changed.
    const errorStatus: BridgeStatus = { state: "error", base_url: null, bridge_id: null, detail: "could not record completion of the legacy migration", retry_in_ms: null, updated_at: new Date().toISOString(), agent_identities: null, consecutive_connect_failures: 0 };
    mockApi.status.mockResolvedValueOnce(connectedStatus).mockResolvedValueOnce(errorStatus);
    mockApi.unpair.mockRejectedValueOnce(new Error("worker unreachable"));
    render(<App />);

    await screen.findByText("Bridge connected");
    await user.click(screen.getByRole("button", { name: "Unpair this computer" }));
    await user.click(screen.getByRole("button", { name: "Unpair" }));

    await screen.findByRole("alert");
    expect(screen.queryByText("Remove this computer's pairing?")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Unpair this computer" })).toBeVisible();
    // The refresh triggered by the rejection must have actually landed --
    // the card should no longer be showing the stale pre-unpair status.
    expect(await screen.findByText("Bridge needs attention")).toBeVisible();
    expect(screen.queryByText("Bridge connected")).not.toBeInTheDocument();
  });

  it("lists detected SSH agent candidates in the dropdown, labelled with their identity counts", async () => {
    mockApi.listAgentSockets.mockResolvedValueOnce({
      candidates: [
        { path: "/1p", label: "1Password", reachable: true, identities: 3 },
        { path: "/launchd", label: "macOS login agent", reachable: true, identities: 0 },
      ],
      chosen: "/1p",
    });
    render(<App />);
    await screen.findByText("Connect this computer");

    expect(await screen.findByRole("option", { name: "Auto-detect (1Password — 3 identities)" })).toBeInTheDocument();
    expect(screen.getByRole("option", { name: "1Password — 3 identities" })).toBeInTheDocument();
    expect(screen.getByRole("option", { name: "macOS login agent — 0 identities" })).toBeInTheDocument();
    expect(screen.getByRole("option", { name: "Custom path…" })).toBeInTheDocument();
  });

  it("keeps a stored socket path that isn't in the detected list selected as Custom, with the text input visible", async () => {
    mockApi.settings.mockResolvedValueOnce({ ssh_auth_sock: "/opt/custom-agent.sock", insecure: false, launch_at_login: false });
    mockApi.listAgentSockets.mockResolvedValueOnce({ candidates: [{ path: "/1p", label: "1Password", reachable: true, identities: 3 }], chosen: "/1p" });
    render(<App />);
    await screen.findByText("Connect this computer");

    const select = await screen.findByRole("combobox") as HTMLSelectElement;
    await waitFor(() => expect(select.value).toBe("__custom__"));
    expect(screen.getByLabelText("Custom socket path")).toHaveValue("/opt/custom-agent.sock");
  });

  it("selecting Custom path… reveals the free-text socket input", async () => {
    const user = userEvent.setup();
    mockApi.listAgentSockets.mockResolvedValueOnce({ candidates: [{ path: "/1p", label: "1Password", reachable: true, identities: 3 }], chosen: "/1p" });
    render(<App />);
    await screen.findByText("Connect this computer");

    expect(screen.queryByLabelText("Custom socket path")).not.toBeInTheDocument();
    const select = await screen.findByRole("combobox");
    await user.selectOptions(select, "Custom path…");
    expect(await screen.findByLabelText("Custom socket path")).toBeInTheDocument();
  });

  it("re-detects the agent candidate list when Re-detect is clicked", async () => {
    const user = userEvent.setup();
    render(<App />);
    await screen.findByText("Connect this computer");
    const callsBeforeClick = mockApi.listAgentSockets.mock.calls.length;

    await user.click(screen.getByRole("button", { name: "Re-detect" }));

    await waitFor(() => expect(mockApi.listAgentSockets.mock.calls.length).toBeGreaterThan(callsBeforeClick));
  });

  it("warns when the agent is connected but reports zero identities", async () => {
    mockApi.status.mockResolvedValueOnce({ ...connectedStatus, agent_identities: 0 });
    render(<App />);
    await screen.findByText("Bridge connected");
    expect(await screen.findByText(/no identities loaded/)).toBeVisible();
  });

  it("does not show the zero-identity warning outside a connected state, even if a stale count says zero", async () => {
    // Regression for the Hermes-flagged stale-stamp bug: a prior
    // resolution's identity count could otherwise leak onto an unrelated
    // state (e.g. AgentUnavailable) and render a contradictory warning.
    mockApi.status.mockResolvedValueOnce({ ...unpairedStatus, state: "agent_unavailable", agent_identities: 0 });
    render(<App />);
    await screen.findByText("SSH agent unavailable");
    expect(screen.queryByText(/no identities loaded/)).not.toBeInTheDocument();
  });

  it("renders the retry countdown while reconnecting", async () => {
    mockApi.status.mockResolvedValueOnce({ ...connectedStatus, state: "reconnecting", retry_in_ms: 5000, consecutive_connect_failures: 1 });
    render(<App />);
    expect(await screen.findByText("Retrying in 5s")).toBeVisible();
  });

  it("escalates the reconnecting indicator once the failure streak passes the threshold", async () => {
    mockApi.status.mockResolvedValueOnce({ ...connectedStatus, state: "reconnecting", retry_in_ms: 30000, consecutive_connect_failures: 5 });
    const { container } = render(<App />);
    expect(await screen.findByText(/this has been failing for a while/)).toBeVisible();
    expect(container.querySelector(".orb.reconnecting.escalated")).toBeInTheDocument();
  });

  it("does not escalate a fresh reconnect attempt", async () => {
    mockApi.status.mockResolvedValueOnce({ ...connectedStatus, state: "reconnecting", retry_in_ms: 1000, consecutive_connect_failures: 1 });
    const { container } = render(<App />);
    await screen.findByText("Retrying in 1s");
    expect(screen.queryByText(/this has been failing for a while/)).not.toBeInTheDocument();
    expect(container.querySelector(".orb.reconnecting.escalated")).not.toBeInTheDocument();
  });

  it("shows cached update availability on reopening without initiating a check", async () => {
    mockApi.updateStatus.mockResolvedValueOnce({ available: true, version: "9.0.0", notes: null });
    render(<App />);
    expect(await screen.findByText("Mullion tray 9.0.0 is available")).toBeVisible();
    expect(mockApi.checkForUpdates).not.toHaveBeenCalled();
  });

  it("lists release notes in a collapsed What's new section of the update banner", async () => {
    mockApi.updateStatus.mockResolvedValueOnce({ available: true, version: "9.0.0", notes: "### Bug Fixes\n\n* fix a thing ([#1](https://x/1))" });
    render(<App />);
    await screen.findByText("Mullion tray 9.0.0 is available");
    expect(screen.getByText("What's new").closest("details")).not.toHaveAttribute("open");
    expect(screen.getByRole("heading", { name: "Bug Fixes" })).toBeInTheDocument();
    expect(screen.getByText("fix a thing")).toBeInTheDocument();
  });

  it("omits What's new when the update has no notes", async () => {
    mockApi.updateStatus.mockResolvedValueOnce({ available: true, version: "9.0.0", notes: "  " });
    render(<App />);
    await screen.findByText("Mullion tray 9.0.0 is available");
    expect(screen.queryByText("What's new")).not.toBeInTheDocument();
  });

  it("keeps pairing guarded through autostart and the settings refresh", async () => {
    const { enable } = await import("@tauri-apps/plugin-autostart");
    let complete!: () => void;
    vi.mocked(enable).mockImplementationOnce(() => new Promise<void>((resolve) => { complete = resolve; }));
    mockApi.isDesktop = true;
    mockApi.pair.mockResolvedValueOnce(connectedStatus);
    const user = userEvent.setup();
    render(<App />);
    await screen.findByText("Connect this computer");
    await user.type(screen.getByPlaceholderText("Paste pairing payload"), "payload");
    await user.click(screen.getByRole("button", { name: "Pair and start" }));
    await waitFor(() => expect(enable).toHaveBeenCalledOnce());
    expect(mockApi.beginUiOperation).toHaveBeenCalledOnce();
    expect(mockApi.endUiOperation).not.toHaveBeenCalled();
    expect(mockApi.settings).toHaveBeenCalledOnce();
    complete();
    await waitFor(() => expect(mockApi.endUiOperation).toHaveBeenCalledWith(1, true));
    expect(mockApi.settings).toHaveBeenCalledTimes(2);
  });

  it("releases the guard as failed and shows an error when pairing fails", async () => {
    const user = userEvent.setup();
    render(<App />);
    await screen.findByText("Connect this computer");
    await user.type(screen.getByPlaceholderText("Paste pairing payload"), "payload");
    await user.click(screen.getByRole("button", { name: "Pair and start" }));
    await screen.findByRole("alert");
    await waitFor(() => expect(mockApi.endUiOperation).toHaveBeenCalledWith(1, false));
    expect(screen.getByRole("button", { name: "Pair and start" })).toBeEnabled();
  });

  it("does not start a workflow if the window is already closing", async () => {
    mockApi.beginUiOperation.mockRejectedValueOnce("The window is closing.");
    const user = userEvent.setup();
    render(<App />);
    await screen.findByText("Connect this computer");
    await user.type(screen.getByPlaceholderText("Paste pairing payload"), "payload");
    await user.click(screen.getByRole("button", { name: "Pair and start" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("The window is closing.");
    expect(mockApi.pair).not.toHaveBeenCalled();
    expect(mockApi.endUiOperation).not.toHaveBeenCalled();
  });

  it("guards saving settings and manual update checks", async () => {
    const user = userEvent.setup();
    render(<App />);
    await screen.findByText("Connect this computer");
    await screen.findByRole("button", { name: "Save settings" });
    await user.click(screen.getByRole("button", { name: "Save settings" }));
    await waitFor(() => expect(mockApi.endUiOperation).toHaveBeenCalledWith(1, true));
    expect(mockApi.saveSettings).toHaveBeenCalledOnce();
    mockApi.endUiOperation.mockClear();
    await user.click(screen.getByRole("button", { name: "Check for updates" }));
    expect(await screen.findByText("The Mullion tray is up to date.")).toBeVisible();
    await waitFor(() => expect(mockApi.endUiOperation).toHaveBeenCalledWith(1, true));
  });

  it("keeps update installation errors visible and re-enables the controls", async () => {
    mockApi.updateStatus.mockResolvedValueOnce({ available: true, version: "9.0.0", notes: null });
    mockApi.installUpdate.mockRejectedValueOnce("Download failed");
    const user = userEvent.setup();
    render(<App />);
    await screen.findByText("Mullion tray 9.0.0 is available");
    await user.click(screen.getByRole("button", { name: "Install update" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("Download failed");
    await waitFor(() => expect(mockApi.endUiOperation).toHaveBeenCalledWith(1, false));
    expect(screen.getByRole("button", { name: "Install update" })).toBeEnabled();
  });

  it("puts a pending request to add this computer above the bridge card and confirms it under the UI guard", async () => {
    mockApi.hostPairing.mockResolvedValueOnce({ state: "pending", generation: 3, server_origin: "https://m.example.com", expires_at: "2026-12-05T17:40:00Z", insecure_transport: false, existing_pairing: { state: "unknown" } });
    const user = userEvent.setup();
    const { container } = render(<App />);
    const heading = await screen.findByText(/Add this computer to the Mullion server at/);
    const card = container.querySelector(".status-card");
    expect(heading.compareDocumentPosition(card!) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    await user.click(screen.getByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(mockApi.endUiOperation).toHaveBeenCalledWith(1, true));
    expect(mockApi.beginUiOperation).toHaveBeenCalled();
    expect(mockApi.confirmHostPairing).toHaveBeenCalledExactlyOnceWith(3, false);
  });

  it("shows Mullion's update next to the tray's in one Updates section", async () => {
    mockApi.updateStatus.mockResolvedValueOnce({ available: true, version: "9.0.0", notes: null });
    const agent: AgentStatus = { state: "connected", primary: "https://m.example.com", sessions: 1, label: "Mullion on this computer: connected", version: "1.2.3", has_dashboard: true, update_target: "1.3.0", can_update: true };
    // HostPairing, FullDiskAccess, ConnectionSettings and Updates each ask.
    mockApi.agentStatus.mockResolvedValue(agent);
    const user = userEvent.setup();
    render(<App />);
    const section = await screen.findByRole("region", { name: "Updates" });
    expect(await within(section).findByText("Mullion 1.3.0 is available")).toBeVisible();
    expect(within(section).getByText("Mullion tray 9.0.0 is available")).toBeVisible();
    expect(within(section).getByText("This computer runs Mullion 1.2.3.")).toBeVisible();
    await user.click(within(section).getByRole("button", { name: "Update Mullion" }));
    await waitFor(() => expect(mockApi.updateMullion).toHaveBeenCalledTimes(1));
    expect(mockApi.beginUiOperation).toHaveBeenCalled();
  });

  it("shows a running Mullion update's phase instead of the button", async () => {
    const agent: AgentStatus = { state: "connected", label: "Mullion on this computer: connected", update_target: "1.3.0", update_phase: "downloading", can_update: true };
    // HostPairing, FullDiskAccess, ConnectionSettings and Updates each ask.
    mockApi.agentStatus.mockResolvedValue(agent);
    render(<App />);
    const section = await screen.findByRole("region", { name: "Updates" });
    expect(await within(section).findByText("Updating Mullion…")).toBeVisible();
    expect(within(section).getByText("downloading")).toBeVisible();
    expect(within(section).queryByRole("button", { name: "Update Mullion" })).not.toBeInTheDocument();
  });

  it("shows Full Disk Access for Mullion Server and the collapsed connection settings for an agent", async () => {
    const agent: AgentStatus = { state: "connected", label: "Mullion on this computer: connected", can_configure: true, full_disk_access: { label: "Full Disk Access: Mullion Server — re-grant needed (node changed)", path: "/Users/me/opt/mullion/Mullion Server.app", needs_attention: true, can_refresh: true } };
    mockApi.agentStatus.mockResolvedValue(agent);
    render(<App />);
    const section = await screen.findByRole("region", { name: "Full Disk Access" });
    expect(within(section).getByRole("heading")).toHaveTextContent("re-grant needed (node changed)");
    const summary = screen.getByText("Advanced connection settings");
    expect(summary.closest("details")).not.toHaveAttribute("open");
    expect(mockApi.connectionSettings).not.toHaveBeenCalled();
  });

  it("has no Updates section when nothing needs updating", async () => {
    render(<App />);
    await screen.findByText("Mullion on this computer: not detected");
    expect(screen.queryByRole("region", { name: "Updates" })).not.toBeInTheDocument();
  });
});
