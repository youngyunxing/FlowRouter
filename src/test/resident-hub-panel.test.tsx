import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useState } from "react";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import type { Project, UnifiedSessionRecord } from "../types";
import { UnifiedSessionPanel } from "../components/unified/UnifiedSessionPanel";
import type { useDispatcher } from "../hooks/useDispatcher";

const { invokeMock } = vi.hoisted(() => ({ invokeMock: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

const projects: Project[] = [
  { id: "p1", name: "当前项目", path: "/tmp/proj-current", lastOpenedAt: 2 },
];

function makeDispatcher(phase: "idle" | "routing" = "idle") {
  return {
    draft: "",
    setDraft: vi.fn(),
    snapshot: {
      phase,
      queue: [],
      queueNote: null,
      pendingPrompts: [],
      decision: null,
      lastMessage: null,
      lastTone: null,
    },
    submit: vi.fn(async () => {}),
    confirm: vi.fn(async () => {}),
    feedback: vi.fn(async () => {}),
    cancelQueued: vi.fn(),
    dismissConfirm: vi.fn(),
    jumpToTaskOnly: vi.fn(),
    submitTargetedFollowUp: vi.fn(async () => ({ ok: true })),
  } as unknown as ReturnType<typeof useDispatcher>;
}

let recordsStore: UnifiedSessionRecord[] = [];
let hubStateOverride: Record<string, unknown> = {};

beforeEach(() => {
  recordsStore = [];
  hubStateOverride = {};
  invokeMock.mockReset();
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === "unified_session_list_records") return recordsStore;
    if (cmd === "unified_hub_session_get_state") {
      return {
        modelLabel: "DeepSeek V4.1 Flash",
        turnCount: 5,
        runningOrQueued: 0,
        ...hubStateOverride,
      };
    }
    return null;
  });
});

afterEach(() => cleanup());

describe("统一入口驻留总控主会话面板", () => {
  test("普通消息走统一派发 submit（由后端驻留总控判断路由），不再直连 unified_hub_session_turn", async () => {
    const base = makeDispatcher("idle");
    const submitSpy = base.submit as ReturnType<typeof vi.fn>;
    function Harness() {
      const [draft, setDraft] = useState("");
      const dispatcher = { ...base, draft, setDraft } as unknown as ReturnType<typeof useDispatcher>;
      return (
        <UnifiedSessionPanel
          dispatcher={dispatcher}
          tasks={[]}
          projects={projects}
          onOpenTarget={vi.fn()}
        />
      );
    }
    render(<Harness />);
    await waitFor(() => expect(screen.getByText("DeepSeek · 连续记忆 · 已判断 5 轮")).toBeTruthy());
    expect(screen.getByText("驻留主会话")).toBeTruthy();

    const ta = screen.getByLabelText("统一会话需求输入") as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "把代码合入主分支" } });
    fireEvent.click(screen.getByTestId("us-send-btn"));

    await waitFor(() => expect(submitSpy).toHaveBeenCalledTimes(1));
    expect(invokeMock.mock.calls.some(([c]) => c === "unified_hub_session_turn")).toBe(false);
  });

  test("驻留总控判断中：显示「正在理解需求并匹配会话」，输入框不被锁死仍可继续发送", async () => {
    const base = makeDispatcher("routing");
    const submitSpy = base.submit as ReturnType<typeof vi.fn>;
    function Harness() {
      const [draft, setDraft] = useState("");
      const dispatcher = { ...base, draft, setDraft } as unknown as ReturnType<typeof useDispatcher>;
      return (
        <UnifiedSessionPanel dispatcher={dispatcher} tasks={[]} projects={projects} onOpenTarget={vi.fn()} />
      );
    }
    render(<Harness />);
    await screen.findByText("驻留总控主会话正在理解需求并匹配会话…");
    const ta = screen.getByLabelText("统一会话需求输入") as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "另一件无关的事" } });
    const btn = screen.getByTestId("us-send-btn") as HTMLButtonElement;
    expect(btn.disabled).toBe(false);
    expect(btn.textContent).toContain("发送");
    fireEvent.click(btn);
    await waitFor(() => expect(submitSpy).toHaveBeenCalledTimes(1));
  });

  test("多条待判断需求在时间线显示判断/排队状态", async () => {
    const base = makeDispatcher("routing");
    (base.snapshot as unknown as Record<string, unknown>).pendingPrompts = [
      { id: "pr-1", requestId: "req-a", prompt: "第一条需求", status: "routing", createdAt: 100 },
      { id: "pr-2", requestId: "req-b", prompt: "第二条无关需求", status: "queued", createdAt: 200 },
    ];
    render(
      <UnifiedSessionPanel dispatcher={base} tasks={[]} projects={projects} onOpenTarget={vi.fn()} />,
    );
    await screen.findByText("第一条需求");
    expect(screen.getByText("第二条无关需求")).toBeTruthy();
    expect(screen.getByText("驻留总控判断中…")).toBeTruthy();
    expect(screen.getByText("等待判断")).toBeTruthy();
    expect(screen.getByText(/另有 1 条需求排队等待判断/)).toBeTruthy();
  });

  test("远程消息正在由驻留总控排队判断时显示排队提示", async () => {
    hubStateOverride = { runningOrQueued: 2 };
    render(
      <UnifiedSessionPanel
        dispatcher={makeDispatcher("idle")}
        tasks={[]}
        projects={projects}
        onOpenTarget={vi.fn()}
      />,
    );
    await screen.findByText(/驻留总控主会话正在判断路由（含排队共 2 条）/);
  });

  test("普通任务会话卡片展示与点击跳转保持不变", async () => {
    recordsStore = [
      {
        id: "us_task_1",
        requestId: "req-1",
        taskId: "t-1",
        projectId: "p1",
        taskTitle: "合入主分支",
        userText: "把代码合入主分支",
        replyText: "已合入并清理 worktree",
        status: "completed",
        source: "unified",
        createdAt: 1_700_000_000_000,
        updatedAt: 1_700_000_001_000,
      } as UnifiedSessionRecord,
    ];
    const onOpenTarget = vi.fn();
    render(
      <UnifiedSessionPanel
        dispatcher={makeDispatcher("idle")}
        tasks={[]}
        projects={projects}
        onOpenTarget={onOpenTarget}
      />,
    );
    await screen.findByText("已完成");
    fireEvent.click(screen.getByTestId("us-card-r-us_task_1"));
    expect(onOpenTarget).toHaveBeenCalledWith(
      expect.objectContaining({ taskId: "t-1", projectId: "p1", userText: "把代码合入主分支" }),
    );
  });
});
