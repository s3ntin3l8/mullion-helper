import { afterEach, describe, expect, it, vi } from "vitest";

const invokeMock = vi.fn();
const getVersionMock = vi.fn();
const getNameMock = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({ invoke: (...args: unknown[]) => invokeMock(...args) }));
vi.mock("@tauri-apps/api/app", () => ({
  getVersion: (...args: unknown[]) => getVersionMock(...args),
  getName: (...args: unknown[]) => getNameMock(...args),
}));

afterEach(() => {
  invokeMock.mockReset();
  getVersionMock.mockReset();
  getNameMock.mockReset();
  delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  vi.resetModules();
});

describe("api.diagnosticsPath", () => {
  it("resolves to null outside a Tauri window, without invoking the backend", async () => {
    const { api } = await import("./api");
    await expect(api.diagnosticsPath()).resolves.toBeNull();
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("invokes diagnostics_path when running inside Tauri", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    invokeMock.mockResolvedValue("/home/user/.local/share/mullion-helper/logs");
    const { api } = await import("./api");
    await expect(api.diagnosticsPath()).resolves.toBe("/home/user/.local/share/mullion-helper/logs");
    expect(invokeMock).toHaveBeenCalledWith("diagnostics_path");
  });
});

describe("api.version", () => {
  it("resolves to null outside a Tauri window, without calling getVersion", async () => {
    const { api } = await import("./api");
    await expect(api.version()).resolves.toBeNull();
    expect(getVersionMock).not.toHaveBeenCalled();
  });

  it("calls getVersion when running inside Tauri", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    getVersionMock.mockResolvedValue("0.1.10");
    const { api } = await import("./api");
    await expect(api.version()).resolves.toBe("0.1.10");
    expect(getVersionMock).toHaveBeenCalledTimes(1);
  });
});

describe("api.listAgentSockets", () => {
  it("resolves to an empty, unresolved list outside a Tauri window, without invoking the backend", async () => {
    const { api } = await import("./api");
    await expect(api.listAgentSockets()).resolves.toEqual({ candidates: [], chosen: null });
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("invokes list_agent_sockets when running inside Tauri", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const result = { candidates: [{ path: "/1p", label: "1Password", reachable: true, identities: 3 }], chosen: "/1p" };
    invokeMock.mockResolvedValue(result);
    const { api } = await import("./api");
    await expect(api.listAgentSockets()).resolves.toEqual(result);
    expect(invokeMock).toHaveBeenCalledWith("list_agent_sockets");
  });
});

describe("api.appName", () => {
  it("resolves to the fallback name outside a Tauri window, without calling getName", async () => {
    const { api } = await import("./api");
    await expect(api.appName()).resolves.toBe("Mullion Helper");
    expect(getNameMock).not.toHaveBeenCalled();
  });

  it("calls getName when running inside Tauri", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    getNameMock.mockResolvedValue("Mullion Helper");
    const { api } = await import("./api");
    await expect(api.appName()).resolves.toBe("Mullion Helper");
    expect(getNameMock).toHaveBeenCalledTimes(1);
  });
});

describe("native lifecycle and cached updates", () => {
  it("loads cached availability and passes the operation token and outcome to Rust", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    invokeMock.mockResolvedValueOnce({ available: true, version: "9.0.0", notes: "### Bug Fixes" }).mockResolvedValueOnce(42);
    const { api } = await import("./api");
    await expect(api.updateStatus()).resolves.toEqual({ available: true, version: "9.0.0", notes: "### Bug Fixes" });
    await expect(api.beginUiOperation()).resolves.toBe(42);
    await api.endUiOperation(42, false);
    expect(invokeMock.mock.calls).toEqual([
      ["get_update_status"], ["begin_ui_operation"], ["end_ui_operation", { operation: 42, success: false }],
    ]);
  });

  it("keeps browser previews independent of native lifecycle commands", async () => {
    const { api } = await import("./api");
    await expect(api.updateStatus()).resolves.toEqual({ available: false, version: null, notes: null });
    const operation = await api.beginUiOperation();
    await api.endUiOperation(operation, true);
    expect(invokeMock).not.toHaveBeenCalled();
  });
});

describe("adding this computer to Mullion", () => {
  it("falls back to idle and not-detected outside Tauri without invoking the backend", async () => {
    const { api } = await import("./api");
    await expect(api.hostPairing()).resolves.toEqual({ state: "idle" });
    await expect(api.agentStatus()).resolves.toEqual({ state: "not_detected", label: "Mullion on this computer: not detected" });
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("invokes the host pairing commands with camelCase arguments", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    invokeMock.mockResolvedValue({ state: "idle" });
    const { api } = await import("./api");
    await api.hostPairing();
    await api.submitHostPairingLink("mullion://pair?x");
    await api.submitHostPairingParts("https://m.example.com", "c0de");
    await api.cancelHostPairing();
    await api.confirmHostPairing(7, false);
    await api.confirmHostPairing(8, true);
    await api.agentStatus();
    await api.openMullionDashboard();
    await api.updateMullion();
    expect(invokeMock.mock.calls).toEqual([
      ["get_host_pairing"],
      ["submit_host_pairing_link", { link: "mullion://pair?x" }],
      ["submit_host_pairing_parts", { serverUrl: "https://m.example.com", code: "c0de" }],
      ["cancel_host_pairing"],
      ["confirm_host_pairing", { generation: 7, replaceExisting: false }],
      ["confirm_host_pairing", { generation: 8, replaceExisting: true }],
      ["agent_status"],
      ["open_mullion_dashboard"],
      ["update_mullion"],
    ]);
  });
});
