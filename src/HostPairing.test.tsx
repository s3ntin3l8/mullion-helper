import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { BLOCKED_COPY, DONE_COPY, EXPIRED_COPY, HostPairing, UNSIGNED_COPY } from "./HostPairing";
import type { AgentStatus, HostPairingView } from "./types";

const CODE = "c0de".repeat(16);
const LINK = `mullion://pair?url=${encodeURIComponent("https://m.example.com")}&code=${CODE}`;

const { mockApi } = vi.hoisted(() => ({
  mockApi: {
    isDesktop: false,
    hostPairing: vi.fn(async (): Promise<HostPairingView> => ({ state: "idle" })),
    agentStatus: vi.fn(async (): Promise<AgentStatus> => ({ state: "not_detected", label: "Mullion on this computer: not detected" })),
    submitHostPairingLink: vi.fn<(link: string) => Promise<HostPairingView>>(async () => ({ state: "idle" })),
    submitHostPairingParts: vi.fn<(serverUrl: string, code: string) => Promise<HostPairingView>>(async () => ({ state: "idle" })),
    cancelHostPairing: vi.fn(async (): Promise<HostPairingView> => ({ state: "idle" })),
    confirmHostPairing: vi.fn<(generation: number, replaceExisting: boolean) => Promise<HostPairingView>>(async () => ({ state: "idle" })),
    openMullionDashboard: vi.fn(async (): Promise<void> => undefined),
  },
}));
vi.mock("./api", () => ({ api: mockApi }));
const { listeners } = vi.hoisted(() => ({ listeners: new Map<string, (event: { payload: unknown }) => void>() }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, handler: (event: { payload: unknown }) => void) => { listeners.set(name, handler); return () => {}; }),
}));

afterEach(() => { mockApi.isDesktop = false; listeners.clear(); vi.clearAllMocks(); });

const pending = (extra: Partial<Extract<HostPairingView, { state: "pending" }>> = {}): HostPairingView => ({
  state: "pending", generation: 1, server_origin: "https://m.example.com", expires_at: "2026-12-05T17:40:00Z", insecure_transport: false, existing_pairing: { state: "unknown" }, ...extra,
});

// Runs the operation directly, like App's perform minus the UI guard.
const run = vi.fn(async (operation: () => Promise<void>) => { await operation(); });

function renderWith(view: HostPairingView) {
  mockApi.hostPairing.mockResolvedValueOnce(view);
  return render(<HostPairing busy={false} run={run} />);
}

describe("HostPairing", () => {
  it("names the exact server and confirms through the UI operation guard", async () => {
    const user = userEvent.setup();
    const { container } = renderWith(pending());
    const heading = await screen.findByRole("heading");
    expect(heading).toHaveTextContent("Add this computer to the Mullion server at https://m.example.com?");
    expect(heading.querySelector("strong")).toHaveTextContent("https://m.example.com");
    expect(screen.getByText("Only continue if you just generated this code in Mullion.")).toBeVisible();
    expect(screen.queryByText(/plain http/)).not.toBeInTheDocument();
    // "Add this computer to Mullion", never "pair": the SSH bridge owns that word.
    expect(container.textContent).not.toMatch(/\bpair\b/i);

    await user.click(screen.getByRole("button", { name: "Confirm" }));
    expect(run).toHaveBeenCalledTimes(1);
    expect(mockApi.confirmHostPairing).toHaveBeenCalledWith(1, false);
    expect(await screen.findByText("Paste a pairing link")).toBeInTheDocument();
  });

  it("confirms the request on screen, not one that replaced it unseen", async () => {
    mockApi.isDesktop = true;
    const user = userEvent.setup();
    renderWith(pending());
    expect(await screen.findByRole("heading")).toHaveTextContent("https://m.example.com");
    await waitFor(() => expect(listeners.has("host-pairing")).toBe(true));
    // A second link lands: the screen updates, and Confirm now names it.
    act(() => listeners.get("host-pairing")!({ payload: pending({ generation: 2, server_origin: "https://other.example" }) }));
    expect(await screen.findByRole("heading")).toHaveTextContent("https://other.example");
    await user.click(screen.getByRole("button", { name: "Confirm" }));
    expect(mockApi.confirmHostPairing).toHaveBeenCalledWith(2, false);
    expect(mockApi.confirmHostPairing).not.toHaveBeenCalledWith(1, false);
  });

  it("warns about plain http to another machine", async () => {
    renderWith(pending({ server_origin: "http://10.0.0.5:3000", insecure_transport: true }));
    expect(await screen.findByText(/plain http:\/\//)).toBeVisible();
  });

  it("cancels back to idle", async () => {
    const user = userEvent.setup();
    renderWith(pending());
    await user.click(await screen.findByRole("button", { name: "Cancel" }));
    expect(mockApi.cancelHostPairing).toHaveBeenCalledTimes(1);
    expect(await screen.findByText("Paste a pairing link")).toBeInTheDocument();
    expect(screen.queryByRole("heading")).not.toBeInTheDocument();
  });

  it("explains the blocked state and still offers Confirm", async () => {
    renderWith(pending({ blocked: "This version can't do it yet." }));
    expect(await screen.findByText(BLOCKED_COPY, { exact: false })).toBeVisible();
    expect(screen.getByText("This version can't do it yet.")).toBeVisible();
    expect(screen.getByRole("button", { name: "Confirm" })).toBeEnabled();
  });

  it("explains an expired link", async () => {
    const user = userEvent.setup();
    renderWith({ state: "expired", server_origin: "https://m.example.com" });
    expect(await screen.findByText(EXPIRED_COPY)).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Dismiss" }));
    expect(mockApi.cancelHostPairing).toHaveBeenCalledTimes(1);
  });

  it("shows the agent status line", async () => {
    mockApi.agentStatus.mockResolvedValueOnce({ state: "running", sessions: 2, label: "Mullion on this computer: running (2 sessions)" });
    render(<HostPairing busy={false} run={run} />);
    expect(await screen.findByText("Mullion on this computer: running (2 sessions)")).toBeVisible();
  });

  it("submits a pasted link, clears the field and never renders the code", async () => {
    const user = userEvent.setup();
    mockApi.submitHostPairingLink.mockResolvedValueOnce(pending());
    const { container } = render(<HostPairing busy={false} run={run} />);
    await user.click(await screen.findByText("Paste a pairing link"));
    const field = screen.getByLabelText("Link");
    await user.click(field);
    await user.paste(LINK);
    await user.click(screen.getByRole("button", { name: "Continue" }));
    expect(mockApi.submitHostPairingLink).toHaveBeenCalledWith(LINK);
    expect(await screen.findByRole("heading")).toHaveTextContent("https://m.example.com");
    expect(container.innerHTML).not.toContain(CODE);
  });

  it("keeps the fields after a refusal, then clears them once accepted", async () => {
    const user = userEvent.setup();
    mockApi.submitHostPairingParts.mockRejectedValueOnce("Check the server URL and the code, then try again.");
    mockApi.submitHostPairingParts.mockResolvedValueOnce(pending());
    const { container } = render(<HostPairing busy={false} run={run} />);
    await user.click(await screen.findByText("Paste a pairing link"));
    await user.type(screen.getByLabelText("Server URL"), "https://m.example.com");
    await user.click(screen.getByLabelText("Code"));
    await user.paste(CODE);
    expect(screen.getByLabelText("Code")).toHaveAttribute("type", "password");
    await user.click(screen.getByRole("button", { name: "Continue" }));
    expect(mockApi.submitHostPairingParts).toHaveBeenCalledWith("https://m.example.com", CODE);
    expect(await screen.findByRole("alert")).toHaveTextContent("Check the server URL and the code");
    expect(screen.getByLabelText("Server URL")).toHaveValue("https://m.example.com");
    expect(screen.getByLabelText("Code")).toHaveValue(CODE);
    expect(container.textContent).not.toContain(CODE);

    await user.click(screen.getByRole("button", { name: "Continue" }));
    expect(await screen.findByRole("heading")).toHaveTextContent("https://m.example.com");
    expect(container.innerHTML).not.toContain(CODE);
  });

  it("shows that it worked, with a dismiss back to the paste form", async () => {
    const user = userEvent.setup();
    const { container } = renderWith({ state: "done", server_origin: "https://m.example.com" });
    const heading = await screen.findByRole("heading");
    expect(heading).toHaveTextContent(`${DONE_COPY} https://m.example.com.`);
    expect(heading.querySelector("strong")).toHaveTextContent("https://m.example.com");
    expect(container.textContent).not.toMatch(/\bpair\b/i);
    await user.click(screen.getByRole("button", { name: "Dismiss" }));
    expect(mockApi.cancelHostPairing).toHaveBeenCalledTimes(1);
    expect(await screen.findByText("Paste a pairing link")).toBeInTheDocument();
  });

  it("shows a warning that came with success", async () => {
    renderWith({ state: "done", server_origin: "https://m.example.com", warning: "Restart Mullion." });
    expect(await screen.findByText("Restart Mullion.")).toBeVisible();
  });

  it("goes to done after a successful confirm", async () => {
    const user = userEvent.setup();
    mockApi.confirmHostPairing.mockResolvedValueOnce({ state: "done", server_origin: "https://m.example.com" });
    renderWith(pending());
    await user.click(await screen.findByRole("button", { name: "Confirm" }));
    expect(await screen.findByText(DONE_COPY, { exact: false })).toBeVisible();
  });

  it("asks a second time before replacing an existing connection", async () => {
    const user = userEvent.setup();
    renderWith(pending({ existing_pairing: { state: "paired", primary_origin: "https://old.example" } }));
    expect(await screen.findByText(/already added to/)).toHaveTextContent("https://old.example");
    await user.click(screen.getByRole("button", { name: "Confirm" }));
    // The first click only asks.
    expect(mockApi.confirmHostPairing).not.toHaveBeenCalled();
    expect(screen.getByText(/Replace the existing connection\?/)).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Back" }));
    expect(screen.queryByRole("button", { name: "Replace" })).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Confirm" }));
    await user.click(screen.getByRole("button", { name: "Replace" }));
    expect(mockApi.confirmHostPairing).toHaveBeenCalledExactlyOnceWith(1, true);
  });

  it("does not carry a replace confirmation over to a newer request", async () => {
    mockApi.isDesktop = true;
    const user = userEvent.setup();
    renderWith(pending({ existing_pairing: { state: "paired" } }));
    await user.click(await screen.findByRole("button", { name: "Confirm" }));
    expect(screen.getByRole("button", { name: "Replace" })).toBeVisible();
    await waitFor(() => expect(listeners.has("host-pairing")).toBe(true));
    act(() => listeners.get("host-pairing")!({ payload: pending({ generation: 2, existing_pairing: { state: "paired" } }) }));
    expect(await screen.findByRole("button", { name: "Confirm" })).toBeVisible();
    expect(screen.queryByRole("button", { name: "Replace" })).not.toBeInTheDocument();
  });

  it("says when confirming installs Mullion first", async () => {
    renderWith(pending({ installs_into: "/Users/me/opt/mullion" }));
    expect(await screen.findByText("/Users/me/opt/mullion")).toBeVisible();
    expect(screen.getByText(UNSIGNED_COPY, { exact: false })).toBeVisible();
  });

  it("offers Open dashboard only when Mullion reported one", async () => {
    const user = userEvent.setup();
    mockApi.agentStatus.mockResolvedValueOnce({ state: "connected", primary: "https://m.example.com", sessions: 2, label: "Mullion on this computer: connected to https://m.example.com (2 sessions) · v1.2.3", has_dashboard: true, can_update: true });
    render(<HostPairing busy={false} run={run} />);
    expect(await screen.findByText(/connected to https:\/\/m.example.com/)).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Open dashboard" }));
    expect(mockApi.openMullionDashboard).toHaveBeenCalledTimes(1);
    expect(run).toHaveBeenCalled();
  });

  it("has no Open dashboard without one", async () => {
    render(<HostPairing busy={false} run={run} />);
    await screen.findByText("Mullion on this computer: not detected");
    expect(screen.queryByRole("button", { name: "Open dashboard" })).not.toBeInTheDocument();
  });
});
