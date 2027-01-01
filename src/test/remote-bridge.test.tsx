import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { RemoteBridgePanel } from "../components/remote/RemoteBridgePanel";

const { invokeMock } = vi.hoisted(() => ({ invokeMock: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));

function makeStatus(feishuConnected = true) {
  return {
    mode: "unified-hub",
    feishu: {
      enabled: true,
      state: feishuConnected ? "connected" : "disconnected",
      connected: feishuConnected,
      detail: feishuConnected ? "长连接在线" : "未连接",
      lastInboundAt: null,
    },
    pendingReplies: 2,
    inputRequiredCount: 1,
    activePeers30m: 1,
  };
}

beforeEach(() => {
  invokeMock.mockReset();
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === "remote_hub_get_status") return makeStatus();
    return null;
  });
});

afterEach(() => cleanup());

describe("远程入口面板（仅飞书直连统一入口，无开关）", () => {
  test("只展示飞书通道，不展示微信卡片或微信命令", async () => {
    const { container } = render(<RemoteBridgePanel />);
    await screen.findByTestId("rb-feishu-pill");
    expect(container.querySelectorAll("input").length).toBe(0);
    expect(container.querySelectorAll('[role="switch"]').length).toBe(0);
    expect(screen.queryByTestId("rb-wechat-card")).toBeNull();
    expect(screen.queryByText(/微信通道/)).toBeNull();
    expect(screen.getByTestId("rb-feishu-pill").textContent).toContain("直连统一入口");
    expect(screen.getByTestId("rb-pending-count").textContent).toBe("2");
    expect(screen.getByTestId("rb-input-required-count").textContent).toBe("1");
    expect(screen.getByText(/免卡片回调配置/)).toBeTruthy();
  });

  test("飞书未连接时徽标显示未连接状态，点刷新按钮重新拉取", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "remote_hub_get_status") return makeStatus(false);
      return null;
    });
    render(<RemoteBridgePanel />);
    await screen.findByTestId("rb-feishu-pill");
    expect(screen.getByTestId("rb-feishu-pill").textContent).not.toContain("已连接");
    fireEvent.click(screen.getByTestId("rb-refresh-btn"));
    await waitFor(() => {
      expect(invokeMock.mock.calls.filter(([c]) => c === "remote_hub_get_status").length).toBeGreaterThanOrEqual(2);
    });
  });

  test("飞书未配置时才显示首次配置表单，保存调用 feishu_save_config 并刷新状态", async () => {
    const unconfigured = {
      ...makeStatus(false),
      feishu: { ...makeStatus(false).feishu, enabled: false, state: "disabled" },
      setup: { feishuHasAppId: false, feishuAllowedUsersCount: 0, feishuBindExpiresAt: null },
    };
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "remote_hub_get_status") return unconfigured;
      return { connected: true };
    });
    render(<RemoteBridgePanel />);
    await screen.findByTestId("feishu-setup-card");
    fireEvent.change(screen.getByTestId("feishu-app-id-input"), { target: { value: "cli_test123" } });
    fireEvent.change(screen.getByTestId("feishu-app-secret-input"), { target: { value: "sec_test_456" } });
    fireEvent.click(screen.getByTestId("feishu-save-btn"));
    await waitFor(() => {
      const call = invokeMock.mock.calls.find(([c]) => c === "feishu_save_config");
      expect(call).toBeTruthy();
      const input = (call?.[1] as { input?: Record<string, unknown> })?.input;
      expect(input).toMatchObject({ appId: "cli_test123", appSecret: "sec_test_456", enabled: true, allowAllUsersInDm: false });
    });
    expect(invokeMock.mock.calls.some(([c]) => String(c).startsWith("wechat_"))).toBe(false);
  });

  test("默认新建落点项目下拉框展示项目列表，切换时调用设置命令且不产生 input 输入框", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "remote_hub_get_status") {
        return { ...makeStatus(), setup: { defaultProjectId: "p-jquan", feishuAllowedUsersCount: 1 } };
      }
      if (cmd === "load_projects") {
        return [
          { id: "p-jquan", name: "JQuanStrategy", path: "/Users/me/JQuanStrategy" },
          { id: "p-work", name: "工作", path: "/Users/me/Desktop/工作" },
        ];
      }
      return null;
    });
    const { container } = render(<RemoteBridgePanel />);
    const sel = (await screen.findByTestId("rb-default-project-select")) as HTMLSelectElement;
    await waitFor(() => {
      expect(sel.value).toBe("p-jquan");
      expect(screen.getByText(/工作（/)).toBeTruthy();
    });
    fireEvent.change(sel, { target: { value: "p-work" } });
    await waitFor(() => {
      expect(invokeMock.mock.calls.some(([c, a]) => c === "remote_hub_set_default_project" && (a as { projectId?: string })?.projectId === "p-work")).toBe(true);
    });
    expect(container.querySelectorAll("input").length).toBe(0);
  });
});
