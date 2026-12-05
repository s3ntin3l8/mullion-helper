import { act, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CONFIRM_SERVER_COPY, ConnectionSettings, UPDATE_MULLION_COPY } from "./ConnectionSettings";
import { changesFrom } from "./connectionChanges";
import type { AgentStatus, Configured, ConnectionChanges, EffectiveConnection } from "./types";

const EFFECTIVE: EffectiveConnection = { primaryUrl: "https://mullion.example.com", name: "Studio Mac", projectsRoots: ["~/projects"], projectsRootsSource: "env" };
const AGENT: AgentStatus = { state: "connected", primary: "https://mullion.example.com", label: "connected", can_configure: true };

const { mockApi } = vi.hoisted(() => ({
  mockApi: {
    isDesktop: false,
    agentStatus: vi.fn(async (): Promise<AgentStatus> => ({ state: "not_detected", label: "x" })),
    connectionSettings: vi.fn(async (): Promise<Configured> => ({ result: "update_mullion" })),
    saveConnectionSettings: vi.fn<(changes: ConnectionChanges) => Promise<Configured>>(async () => ({ result: "update_mullion" })),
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
      .mockResolvedValueOnce({ result: "primary_change_refused" })
      .mockResolvedValueOnce({ result: "ok", changed: ["MULLION_PRIMARY_URL"], restarted: true, effective: { ...EFFECTIVE, primaryUrl: "https://other.example.com" } });
    const user = await open();
    const url = await screen.findByLabelText("Server URL");
    await user.clear(url);
    await user.type(url, "https://other.example.com");
    await user.click(screen.getByRole("button", { name: "Save and restart Mullion" }));
    expect(mockApi.saveConnectionSettings).toHaveBeenLastCalledWith({ primaryUrl: "https://other.example.com" });
    expect(await screen.findByText(CONFIRM_SERVER_COPY)).toBeInTheDocument();
    expect(CONFIRM_SERVER_COPY).not.toMatch(/\bpair/i);
    await user.click(screen.getByRole("button", { name: "Change server anyway" }));
    expect(mockApi.saveConnectionSettings).toHaveBeenLastCalledWith({ primaryUrl: "https://other.example.com", force: true });
    expect(await screen.findByText("Saved. Mullion restarted with the new settings.")).toBeInTheDocument();
  });

  it("never writes roots the server set back into the agent's settings", () => {
    const override = { ...EFFECTIVE, projectsRootsSource: "override" };
    expect(changesFrom({ primaryUrl: EFFECTIVE.primaryUrl!, name: "Studio Mac", projectsRoots: "~/elsewhere" }, override)).toEqual({});
    expect(changesFrom({ primaryUrl: EFFECTIVE.primaryUrl!, name: "", projectsRoots: " ~/a , ~/b ," }, EFFECTIVE)).toEqual({ name: "", projectsRoots: "~/a,~/b" });
    expect(changesFrom({ primaryUrl: EFFECTIVE.primaryUrl!, name: "Studio Mac", projectsRoots: "~/projects" }, EFFECTIVE)).toEqual({});
  });
});
