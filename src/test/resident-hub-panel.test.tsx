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
let hubStateOverride: Record<string, unknown> = {};

beforeEach(() => {
  recordsStore = [];
  hubStateOverride = {};
  invokeMock.mockReset();
  invokeMock.mockImplementation(async (cmd: string) => {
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
        ...hubStateOverride,
      };
    }
    return null;
  });
});

afterEach(() => cleanup());

describe("统一入口驻留总控主会话：只做路由决策，实际工作由任务会话/协同执行", () => {
  test("驻留模式普通消息走原派发链路（协同分拣 → submit），不再直连 unified_hub_session_turn", async () => {
    const onSteer = vi.fn(async () => false);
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
          onCollabSteerSubmit={onSteer}
          residentHubEnabled
        />
      );
    }
    render(<Harness />);
    await waitFor(() => expect(screen.getByText("DeepSeek · 连续记忆 · 已判断 5 轮")).toBeTruthy());

    const ta = screen.getByLabelText("统一会话需求输入") as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "把代码合入主分支" } });
    fireEvent.click(screen.getByTestId("us-send-btn"));

    await waitFor(() => expect(onSteer).toHaveBeenCalledWith("把代码合入主分支"));
    await waitFor(() => expect(submitSpy).toHaveBeenCalledWith("把代码合入主分支"));
    expect(ta.value).toBe("");
    expect(invokeMock.mock.calls.some(([c]) => c === "unified_hub_session_turn")).toBe(false);
  });

  test("驻留模式协同分拣命中时转给协同总控，不调用 submit / 不直连主会话执行", async () => {
    const onSteer = vi.fn(async () => true);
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
          onCollabSteerSubmit={onSteer}
          residentHubEnabled
        />
      );
    }
    render(<Harness />);
    const ta = screen.getByLabelText("统一会话需求输入") as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "给协同说 先别做视频" } });
    fireEvent.click(screen.getByTestId("us-send-btn"));
    await waitFor(() => expect(onSteer).toHaveBeenCalledWith("给协同说 先别做视频"));
    expect(submitSpy).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([c]) => c === "unified_hub_session_turn")).toBe(false);
  });

  test("驻留总控判断中：显示「正在理解需求并匹配会话」且按钮进入主会话判断中", async () => {
    render(
      <UnifiedSessionPanel
        dispatcher={makeDispatcher("routing")}
        tasks={[]}
        projects={projects}
        onOpenTarget={vi.fn()}
        residentHubEnabled
      />,
    );
    await screen.findByText("驻留总控主会话正在理解需求并匹配会话…");
    expect(screen.getByTestId("us-send-btn").textContent).toContain("主会话判断中…");
    expect((screen.getByTestId("us-send-btn") as HTMLButtonElement).disabled).toBe(true);
  });

  test("远程消息正在由驻留总控排队判断时显示排队提示", async () => {
    hubStateOverride = { runningOrQueued: 2 };
    render(
      <UnifiedSessionPanel
        dispatcher={makeDispatcher("idle")}
        tasks={[]}
        projects={projects}
        onOpenTarget={vi.fn()}
        residentHubEnabled
      />,
    );
    await screen.findByText(/驻留总控主会话正在判断路由（含排队共 2 条）/);
  });

  test("历史 unified_hub 卡片仍按 Markdown 渲染，点卡片按 cwd 映射项目打开会话回放", async () => {
    recordsStore = [mkHubRecord({ id: "us_hub_done" })];
    const onOpenTarget = vi.fn();
    render(
      <UnifiedSessionPanel
        dispatcher={makeDispatcher()}
        tasks={[]}
        projects={projects}
        onOpenTarget={onOpenTarget}
        residentHubEnabled
      />,
    );

    await screen.findByText("主会话已回复");
    expect(document.querySelector(".us-reply-markdown strong")?.textContent).toBe("main");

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

  test("后端 enabled=false 时回落旧统一会话标题与旧路由（onCollabSteerSubmit 不受影响）", async () => {
    hubStateOverride = { enabled: false };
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
        />
      );
    }
    render(<DisabledHarness />);
    await waitFor(() => expect(screen.getByText("统一会话")).toBeTruthy());
    expect(screen.queryByText(/DeepSeek · 连续记忆/)).toBeNull();
    const ta = screen.getByLabelText("统一会话需求输入") as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "给协同说 先停一下" } });
    fireEvent.click(screen.getByTestId("us-send-btn"));
    await waitFor(() => expect(onSteer).toHaveBeenCalledWith("给协同说 先停一下"));
  });

  test("默认不传 residentHubEnabled 时保持旧行为", async () => {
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
});
