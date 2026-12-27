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
  { id: "p2", name: "驻留cwd项目", path: "/tmp/proj-hub-cwd", lastOpenedAt: 1 },
];

function makeDispatcher(phase: "idle" | "routing" = "idle") {
  return {
    draft: "",
    setDraft: vi.fn(),
    snapshot: {
      phase,
      queue: [],
      queueNote: null,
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

function mkHubRecord(overrides: Partial<UnifiedSessionRecord>): UnifiedSessionRecord {
  return {
    id: "us_hub_r1",
    requestId: "req-1",
    taskId: undefined,
    projectId: "p1",
    taskTitle: "驻留主会话",
    userText: "把代码合入主分支",
    replyText: "已经合入 **main** 并清理 worktree",
    sessionId: "sess-hub-1",
    sessionPath: "/tmp/sess-hub-1.jsonl",
    status: "completed",
    source: "unified_hub",
    createdAt: 1_700_000_000_000,
    updatedAt: 1_700_000_001_000,
    ...overrides,
  } as UnifiedSessionRecord;
}

let recordsStore: UnifiedSessionRecord[] = [];
let hubTurnImpl: ((args: { input: Record<string, unknown> }) => Promise<unknown>) | null = null;

beforeEach(() => {
  recordsStore = [];
  hubTurnImpl = null;
  invokeMock.mockReset();
  invokeMock.mockImplementation(async (cmd: string, args?: { input?: Record<string, unknown> }) => {
    if (cmd === "unified_session_list_records") return recordsStore;
    if (cmd === "unified_hub_session_get_state") {
      return {
        enabled: true,
        sessionId: "sess-hub-1",
        sessionPath: "/tmp/sess-hub-1.jsonl",
        cwd: "/tmp/proj-hub-cwd",
        modelId: "ccs-claude-ollama--deepseek-v4.1-flash",
        modelLabel: "DeepSeek V4.1 Flash",
        turnCount: 5,
        runningOrQueued: 0,
        lastReplyAt: 1_700_000_001_000,
      };
    }
    if (cmd === "unified_hub_session_turn") {
      if (hubTurnImpl) return hubTurnImpl({ input: args?.input ?? {} });
      return { ok: true, replyText: "ok", sessionId: "sess-hub-1", sessionPath: "/tmp/sess-hub-1.jsonl", durationMs: 10 };
    }
    return null;
  });
});

afterEach(() => cleanup());

describe("统一入口固定 DeepSeek 驻留主会话面板", () => {
  test("开启驻留模式后普通消息直连 unified_hub_session_turn：立即清草稿、不走路由/协同分拣、routing 中也能连发", async () => {
    const onSteer = vi.fn(async () => true);
    function Harness() {
      const [draft, setDraft] = useState("");
      const dispatcher = {
        ...makeDispatcher("routing"),
        draft,
        setDraft,
      } as unknown as ReturnType<typeof useDispatcher>;
      return (
        <UnifiedSessionPanel
          dispatcher={dispatcher}
          tasks={[]}
          projects={projects}
          onOpenTarget={vi.fn()}
          onCollabSteerSubmit={onSteer}
          residentHubEnabled
          residentHubProjectId="p1"
        />
      );
    }

    render(<Harness />);
    await waitFor(() => expect(screen.getByText("DeepSeek · 连续记忆 · 已对话 5 轮")).toBeTruthy());

    const ta = screen.getByLabelText("统一会话需求输入") as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "第一件事：合并主分支" } });
    fireEvent.click(screen.getByTestId("us-send-btn"));
    // 未等后端跑完（第一条 invoke 还没 resolve 时也可继续发）：草稿已立即清空
    expect(ta.value).toBe("");

    fireEvent.change(ta, { target: { value: "第二件事：清理不用的 worktree" } });
    fireEvent.click(screen.getByTestId("us-send-btn"));

    await waitFor(() =>
      expect(invokeMock.mock.calls.filter(([c]) => c === "unified_hub_session_turn")).toHaveLength(2),
    );
    const hubCalls = invokeMock.mock.calls.filter(([c]) => c === "unified_hub_session_turn");
    expect((hubCalls[0][1] as { input: Record<string, unknown> }).input).toMatchObject({
      prompt: "第一件事：合并主分支",
      projectId: "p1",
      projectName: "当前项目",
      cwdHint: "/tmp/proj-current",
    });
    expect(onSteer).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([c]) => c === "dispatcher_decide")).toBe(false);
  });

  test("驻留卡片展示 DeepSeek 状态徽标、Markdown 回复，点卡片回放主会话并把 projectId 定位到 cwd 对应项目", async () => {
    recordsStore = [
      mkHubRecord({ id: "us_hub_done", status: "completed", replyText: "已完成 **合并**，全部干净" }),
      mkHubRecord({ id: "us_hub_run", requestId: "req-2", status: "running", replyText: undefined, createdAt: 1_700_000_010_000 }),
      mkHubRecord({ id: "us_hub_q", requestId: "req-3", status: "queued", replyText: undefined, createdAt: 1_700_000_020_000 }),
    ];
    const onOpenTarget = vi.fn();
    render(
      <UnifiedSessionPanel
        dispatcher={makeDispatcher()}
        tasks={[]}
        projects={projects}
        onOpenTarget={onOpenTarget}
        residentHubEnabled
        residentHubProjectId="p1"
      />,
    );

    await screen.findByText("主会话已回复");
    expect(screen.getByText("主会话处理中…")).toBeTruthy();
    expect(screen.getByText("排队中")).toBeTruthy();
    expect(screen.getByTestId("us-hub-busy-note").textContent).toContain("共 2 条");
    // Markdown 粗体被真实渲染
    expect(document.querySelector(".us-reply-markdown strong")?.textContent).toBe("合并");

    fireEvent.click(screen.getByTestId("us-card-r-us_hub_done"));
    expect(onOpenTarget).toHaveBeenCalledWith(
      expect.objectContaining({
        sessionId: "sess-hub-1",
        sessionPath: "/tmp/sess-hub-1.jsonl",
        projectId: "p2",
        taskId: null,
      }),
    );
  });

  test("驻留卡片点「回复继续处理」后发送带 replyToRecordId，不会退出到旧路由", async () => {
    recordsStore = [mkHubRecord({ id: "us_hub_reply_src", status: "completed" })];
    function ReplyHarness() {
      const [draft, setDraft] = useState("");
      const dispatcher = { ...makeDispatcher(), draft, setDraft } as unknown as ReturnType<typeof useDispatcher>;
      return (
        <UnifiedSessionPanel
          dispatcher={dispatcher}
          tasks={[]}
          projects={projects}
          onOpenTarget={vi.fn()}
          residentHubEnabled
          residentHubProjectId="p1"
        />
      );
    }
    render(<ReplyHarness />);
    const btn = await screen.findByTestId("us-reply-btn-r-us_hub_reply_src");
    fireEvent.click(btn);
    expect(screen.getByTestId("us-reply-target-bar").textContent).toContain("追问这条主会话");

    const ta = screen.getByLabelText("统一会话需求输入") as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "再检查一下部署状态" } });
    fireEvent.click(screen.getByTestId("us-send-btn"));

    await waitFor(() =>
      expect(invokeMock.mock.calls.some(([c]) => c === "unified_hub_session_turn")).toBe(true),
    );
    const call = invokeMock.mock.calls.find(([c]) => c === "unified_hub_session_turn");
    expect((call?.[1] as { input: Record<string, unknown> }).input).toMatchObject({
      prompt: "再检查一下部署状态",
      replyToRecordId: "us_hub_reply_src",
    });
  });

  test("默认不传 residentHubEnabled 时保持旧行为（onCollabSteerSubmit 分拣不受影响）", async () => {
    const onSteer = vi.fn(async () => true);
    function LegacyHarness() {
      const [draft, setDraft] = useState("");
      const dispatcher = { ...makeDispatcher(), draft, setDraft } as unknown as ReturnType<typeof useDispatcher>;
      return (
        <UnifiedSessionPanel
          dispatcher={dispatcher}
          tasks={[]}
          projects={projects}
          onOpenTarget={vi.fn()}
          onCollabSteerSubmit={onSteer}
        />
      );
    }
    render(<LegacyHarness />);
    const ta = screen.getByLabelText("统一会话需求输入") as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "给协同说 先别做视频" } });
    fireEvent.click(screen.getByTestId("us-send-btn"));
    await waitFor(() => expect(onSteer).toHaveBeenCalledWith("给协同说 先别做视频"));
    expect(invokeMock.mock.calls.some(([c]) => c === "unified_hub_session_turn")).toBe(false);
  });

  test("后端状态 enabled=false 时即使 App 传 residentHubEnabled 也回落旧路由（enabled 开关桌面远程一致）", async () => {
    const baseMock = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === "unified_hub_session_get_state") {
        return {
          enabled: false,
          sessionId: "sess-hub-1",
          cwd: "/tmp/proj-hub-cwd",
          modelId: "ds",
          modelLabel: "DeepSeek",
          turnCount: 5,
          runningOrQueued: 0,
          lastReplyAt: 0,
        };
      }
      return baseMock(cmd, args as { input?: Record<string, unknown> });
    });
    const onSteer = vi.fn(async () => true);
    function DisabledHarness() {
      const [draft, setDraft] = useState("");
      const dispatcher = { ...makeDispatcher(), draft, setDraft } as unknown as ReturnType<typeof useDispatcher>;
      return (
        <UnifiedSessionPanel
          dispatcher={dispatcher}
          tasks={[]}
          projects={projects}
          onOpenTarget={vi.fn()}
          onCollabSteerSubmit={onSteer}
          residentHubEnabled
          residentHubProjectId="p1"
        />
      );
    }
    render(<DisabledHarness />);
    await waitFor(() => expect(screen.getByText("统一会话")).toBeTruthy());
    const ta = screen.getByLabelText("统一会话需求输入") as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "给协同说 先停一下" } });
    fireEvent.click(screen.getByTestId("us-send-btn"));
    await waitFor(() => expect(onSteer).toHaveBeenCalledWith("给协同说 先停一下"));
    expect(invokeMock.mock.calls.some(([c]) => c === "unified_hub_session_turn")).toBe(false);
  });
});
