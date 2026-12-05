import { act, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ConnectionSettings, UPDATE_MULLION_COPY } from "./ConnectionSettings";
import { changesFrom } from "./connectionChanges";
import type { AgentStatus, Configured, ConnectionChanges, EffectiveConnection, HostOperationView } from "./types";

// Rust's text for a server change; the window shows whatever Rust sends.
const CONFIRM = "This computer is added to its current server, and that doesn't carry over to another one. After changing the server URL, add this computer to the new server again.";
const EFFECTIVE: EffectiveConnection = { primaryUrl: "https://mullion.example.com", name: "Studio Mac", projectsRoots: ["~/projects"], projectsRootsSource: "env" };
const AGENT: AgentStatus = { state: "connected", primary: "https://mullion.example.com", label: "connected", can_configure: true };

const { mockApi } = vi.hoisted(() => ({
  mockApi: {
    isDesktop: false,
    agentStatus: vi.fn(async (): Promise<AgentStatus> => ({ state: "not_detected", label: "x" })),
    connectionSettings: vi.fn(async (): Promise<Configured> => ({ result: "update_mullion" })),
    saveConnectionSettings: vi.fn<(changes: ConnectionChanges) => Promise<Configured>>(async () => ({ result: "update_mullion" })),
    hostOperation: vi.fn(async (): Promise<HostOperationView> => ({ running: null })),
  },
}));
vi.mock("./api", () => ({ api: mockApi }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

afterEach(() => { vi.clearAllMocks(); });

const run = vi.fn(async (operation: () => Promise<void>) => { await operation(); });

async function open() {
  const user = userEvent.setup();
  render(<ConnectionSettings busy={false} run={run} />);
  await user.click(await screen.findByText("Advanced connection settings"));
  return user;
}

describe("ConnectionSettings", () => {
  it("is not shown for a server or before Mullion reports an agent", async () => {
    mockApi.agentStatus.mockResolvedValueOnce({ state: "primary", running: true, label: "server", can_configure: false });
    const { container } = render(<ConnectionSettings busy={false} run={run} />);
    await act(async () => {});
    expect(container).toBeEmptyDOMElement();
  });

  it("is collapsed, loads on expand, and says when Mullion is too old", async () => {
    mockApi.agentStatus.mockResolvedValueOnce(AGENT);
    await open();
    expect(mockApi.connectionSettings).toHaveBeenCalledTimes(1);
    expect(await screen.findByText(UPDATE_MULLION_COPY)).toBeInTheDocument();
  });

  it("sends only what changed and shows the saved values", async () => {
    mockApi.agentStatus.mockResolvedValueOnce(AGENT);
    mockApi.connectionSettings.mockResolvedValueOnce({ result: "ok", changed: [], restarted: false, effective: EFFECTIVE });
    mockApi.saveConnectionSettings.mockResolvedValueOnce({ result: "ok", changed: ["MULLION_AGENT_NAME"], restarted: true, effective: { ...EFFECTIVE, name: "Desk" } });
    const user = await open();
    const name = await screen.findByLabelText("Name on the server");
    expect(name).toHaveValue("Studio Mac");
    await user.clear(name);
    await user.type(name, "Desk");
    await user.click(screen.getByRole("button", { name: "Save and restart Mullion" }));
    expect(mockApi.saveConnectionSettings).toHaveBeenCalledWith({ name: "Desk" });
    expect(await screen.findByText("Saved. Mullion restarted with the new settings.")).toBeInTheDocument();
  });

  it("asks again before changing the server of a computer added to one", async () => {
    mockApi.agentStatus.mockResolvedValueOnce(AGENT);
    mockApi.connectionSettings.mockResolvedValueOnce({ result: "ok", changed: [], restarted: false, effective: EFFECTIVE });
    mockApi.saveConnectionSettings
      .mockResolvedValueOnce({ result: "needs_confirmation", confirmation: 7, message: CONFIRM })
      .mockResolvedValueOnce({ result: "ok", changed: ["MULLION_PRIMARY_URL"], restarted: true, effective: { ...EFFECTIVE, primaryUrl: "https://other.example.com" } });
    const user = await open();
    const url = await screen.findByLabelText("Server URL");
    await user.clear(url);
    await user.type(url, "https://other.example.com");
    await user.click(screen.getByRole("button", { name: "Save and restart Mullion" }));
    expect(mockApi.saveConnectionSettings).toHaveBeenLastCalledWith({ primaryUrl: "https://other.example.com" });
    expect(await screen.findByText(CONFIRM)).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Change server anyway" }));
    // The confirmation Rust issued goes back; the window never says "force".
    expect(mockApi.saveConnectionSettings).toHaveBeenLastCalledWith({ primaryUrl: "https://other.example.com", confirmation: 7 });
    expect(JSON.stringify(mockApi.saveConnectionSettings.mock.calls)).not.toContain("force");
    expect(await screen.findByText("Saved. Mullion restarted with the new settings.")).toBeInTheDocument();
  });

  it("can't save while another Mullion operation or an update runs", async () => {
    mockApi.agentStatus.mockResolvedValueOnce(AGENT);
    mockApi.hostOperation.mockResolvedValueOnce({ running: "wrapper_refresh" });
    mockApi.connectionSettings.mockResolvedValueOnce({ result: "ok", changed: [], restarted: false, effective: EFFECTIVE });
    await open();
    expect(await screen.findByRole("button", { name: "Save and restart Mullion" })).toBeDisabled();
  });

  it("can't save while Mullion updates itself", async () => {
    mockApi.agentStatus.mockResolvedValueOnce({ ...AGENT, update_phase: "installing" });
    mockApi.connectionSettings.mockResolvedValueOnce({ result: "ok", changed: [], restarted: false, effective: EFFECTIVE });
    await open();
    expect(await screen.findByRole("button", { name: "Save and restart Mullion" })).toBeDisabled();
  });

  it("never writes roots the server set back into the agent's settings", () => {
    const override = { ...EFFECTIVE, projectsRootsSource: "override" };
    expect(changesFrom({ primaryUrl: EFFECTIVE.primaryUrl!, name: "Studio Mac", projectsRoots: "~/elsewhere" }, override)).toEqual({});
    expect(changesFrom({ primaryUrl: EFFECTIVE.primaryUrl!, name: "", projectsRoots: " ~/a , ~/b ," }, EFFECTIVE)).toEqual({ name: "", projectsRoots: "~/a,~/b" });
    expect(changesFrom({ primaryUrl: EFFECTIVE.primaryUrl!, name: "Studio Mac", projectsRoots: "~/projects" }, EFFECTIVE)).toEqual({});
  });
});
