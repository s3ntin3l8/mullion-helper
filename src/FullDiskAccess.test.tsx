import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { FullDiskAccess } from "./FullDiskAccess";
import type { AgentStatus, HostOperationView, WrapperRefreshView } from "./types";

const PATH = "/Users/me/opt/mullion/Mullion Server.app";

const { mockApi } = vi.hoisted(() => ({
  mockApi: {
    isDesktop: false,
    agentStatus: vi.fn(async (): Promise<AgentStatus> => ({ state: "not_detected", label: "x" })),
    wrapperRefreshStatus: vi.fn(async (): Promise<WrapperRefreshView> => ({ state: "idle" })),
    refreshServerWrapper: vi.fn(async (): Promise<WrapperRefreshView> => ({ state: "idle" })),
    openFullDiskAccess: vi.fn(async (): Promise<void> => undefined),
    hostOperation: vi.fn(async (): Promise<HostOperationView> => ({ running: null })),
  },
}));
vi.mock("./api", () => ({ api: mockApi }));
const { listeners } = vi.hoisted(() => ({ listeners: new Map<string, (event: { payload: unknown }) => void>() }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, handler: (event: { payload: unknown }) => void) => { listeners.set(name, handler); return () => {}; }),
}));

afterEach(() => { mockApi.isDesktop = false; listeners.clear(); vi.clearAllMocks(); });

const run = vi.fn(async (operation: () => Promise<void>) => { await operation(); });

function agent(fda?: AgentStatus["full_disk_access"]): AgentStatus {
  return { state: "primary", running: true, label: "Mullion on this computer: Mullion server, running", full_disk_access: fda };
}

describe("FullDiskAccess", () => {
  it("shows nothing without a wrapper (not macOS, opted out, or an older Mullion)", async () => {
    mockApi.agentStatus.mockResolvedValueOnce(agent());
    const { container } = render(<FullDiskAccess busy={false} run={run} />);
    await act(async () => {});
    expect(container).toBeEmptyDOMElement();
  });

  it("names the bundle to add and opens the Privacy pane through Rust", async () => {
    const user = userEvent.setup();
    mockApi.agentStatus.mockResolvedValueOnce(agent({ label: "Full Disk Access: Mullion Server", path: PATH, needs_attention: false, can_refresh: true }));
    render(<FullDiskAccess busy={false} run={run} />);
    expect(await screen.findByRole("heading")).toHaveTextContent("Full Disk Access: Mullion Server");
    expect(screen.getByText(PATH)).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Open Full Disk Access settings" }));
    expect(mockApi.openFullDiskAccess).toHaveBeenCalledWith();
    expect(run).toHaveBeenCalledTimes(1);
  });

  it("refreshes a stale wrapper and says to grant access again when it was rebuilt", async () => {
    const user = userEvent.setup();
    mockApi.agentStatus.mockResolvedValueOnce(agent({ label: "Full Disk Access: Mullion Server — re-grant needed (node changed)", path: PATH, needs_attention: true, can_refresh: true }));
    mockApi.refreshServerWrapper.mockResolvedValueOnce({ state: "done", path: PATH, rebuilt: true, restarted: true, warning: null });
    render(<FullDiskAccess busy={false} run={run} />);
    expect(await screen.findByRole("heading")).toHaveTextContent("re-grant needed (node changed)");
    expect(screen.getByText(/grant Full Disk Access again/)).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Refresh server wrapper" }));
    expect(mockApi.refreshServerWrapper).toHaveBeenCalledTimes(1);
    expect(await screen.findByText(/Mullion Server was rebuilt/)).toHaveTextContent(`Grant Full Disk Access again: remove the old “Mullion Server” entry, then add ${PATH}.`);
  });

  it("follows a refresh started from the tray menu, including its failure", async () => {
    mockApi.isDesktop = true;
    mockApi.agentStatus.mockResolvedValueOnce(agent({ label: "Full Disk Access: Mullion Server", path: PATH, needs_attention: false, can_refresh: true }));
    mockApi.wrapperRefreshStatus.mockResolvedValueOnce({ state: "running" });
    render(<FullDiskAccess busy={false} run={run} />);
    expect(await screen.findByText(/Refreshing Mullion Server…/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Refreshing…" })).toBeDisabled();
    act(() => listeners.get("wrapper-refresh")?.({ payload: { state: "done", path: PATH, rebuilt: false, restarted: true, warning: null } }));
    expect(await screen.findByText("Mullion Server is up to date; the server was restarted.")).toBeInTheDocument();
    act(() => listeners.get("wrapper-refresh")?.({ payload: { state: "failed", error: "Mullion Server.app couldn't be built or signed." } }));
    expect(await screen.findByRole("alert")).toHaveTextContent("couldn't be built or signed");
  });

  it("disables refresh while another Mullion operation runs, following the shared state", async () => {
    mockApi.isDesktop = true;
    mockApi.agentStatus.mockResolvedValueOnce(agent({ label: "Full Disk Access: Mullion Server", path: PATH, needs_attention: false, can_refresh: true }));
    mockApi.hostOperation.mockResolvedValueOnce({ running: "add_to_server" });
    render(<FullDiskAccess busy={false} run={run} />);
    const button = await screen.findByRole("button", { name: "Refresh server wrapper" });
    await waitFor(() => expect(button).toBeDisabled());
    act(() => listeners.get("host-operation")?.({ payload: { running: null } }));
    await waitFor(() => expect(button).toBeEnabled());
    act(() => listeners.get("host-operation")?.({ payload: { running: "mullion_update" } }));
    await waitFor(() => expect(button).toBeDisabled());
  });

  it("disables refresh while Mullion updates itself", async () => {
    mockApi.agentStatus.mockResolvedValueOnce({ ...agent({ label: "Full Disk Access: Mullion Server", path: PATH, needs_attention: false, can_refresh: true }), update_phase: "downloading" });
    render(<FullDiskAccess busy={false} run={run} />);
    expect(await screen.findByRole("button", { name: "Refresh server wrapper" })).toBeDisabled();
  });

  it("confirms a grant without the set-up paragraph", async () => {
    mockApi.agentStatus.mockResolvedValueOnce(agent({ label: "Full Disk Access: Mullion Server — granted", path: PATH, needs_attention: false, can_refresh: true, granted: true }));
    render(<FullDiskAccess busy={false} run={run} />);
    expect(await screen.findByText("Full Disk Access is on for Mullion Server.")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Open Full Disk Access settings" })).toBeInTheDocument();
    expect(screen.queryByText(/and turn it on/)).not.toBeInTheDocument();
    expect(screen.queryByText(/Already added it/)).not.toBeInTheDocument();
  });

  it("keeps the set-up paragraph and adds the restart hint when not granted", async () => {
    mockApi.agentStatus.mockResolvedValueOnce(agent({ label: "Full Disk Access: Mullion Server — not granted yet", path: PATH, needs_attention: false, can_refresh: true, granted: false }));
    render(<FullDiskAccess busy={false} run={run} />);
    expect(await screen.findByText("Already added it? Choose “Refresh server wrapper” to restart the server so it picks the grant up.")).toBeInTheDocument();
    expect(screen.getByText(/and turn it on/)).toBeInTheDocument();
    expect(screen.queryByText(/Full Disk Access is on/)).not.toBeInTheDocument();
  });

  it.each([
    [true, false],
    [false, true],
  ])("after a refresh with rebuilt=%s, offers the restart hint: %s", async (rebuilt, hinted) => {
    mockApi.agentStatus.mockResolvedValueOnce(agent({ label: "Full Disk Access: Mullion Server — not granted yet", path: PATH, needs_attention: false, can_refresh: true, granted: false }));
    mockApi.wrapperRefreshStatus.mockResolvedValueOnce({ state: "done", path: PATH, rebuilt, restarted: true, warning: null });
    render(<FullDiskAccess busy={false} run={run} />);
    expect(await screen.findByRole("status")).toBeInTheDocument();
    expect(await screen.findByText(/and turn it on/)).toBeInTheDocument();
    expect(screen.queryByText(/Already added it/) !== null).toBe(hinted);
  });

  it("shows the old panel when the server doesn't say", async () => {
    mockApi.agentStatus.mockResolvedValueOnce(agent({ label: "Full Disk Access: Mullion Server", path: PATH, needs_attention: false, can_refresh: true }));
    render(<FullDiskAccess busy={false} run={run} />);
    expect(await screen.findByText(/and turn it on/)).toBeInTheDocument();
    expect(screen.queryByText(/Full Disk Access is on/)).not.toBeInTheDocument();
    expect(screen.queryByText(/Already added it/)).not.toBeInTheDocument();
  });

  it("offers no refresh when the server doesn't run the wrapper", async () => {
    mockApi.agentStatus.mockResolvedValueOnce(agent({ label: "Full Disk Access: Mullion Server — not in use (re-run the installer)", path: PATH, needs_attention: true, can_refresh: false }));
    render(<FullDiskAccess busy={false} run={run} />);
    expect(await screen.findByText(/Re-run the Mullion installer/)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Refresh server wrapper" })).not.toBeInTheDocument();
    // The server doesn't run the bundle, so granting it would do nothing.
    expect(screen.queryByText(PATH)).not.toBeInTheDocument();
    expect(screen.queryByText(/and turn it on/)).not.toBeInTheDocument();
  });
});
