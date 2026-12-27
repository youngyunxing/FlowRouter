import { useState } from "react";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { beforeEach, describe, expect, test, vi } from "vitest";
import { CollabStatusBanner } from "../components/collab/CollabStatusBanner";
import { UnifiedSessionPanel } from "../components/unified/UnifiedSessionPanel";
import { makeInitialRunRecord } from "../utils/collabLogic";
import type { UnifiedSessionRecord } from "../types";

const recordFixture: UnifiedSessionRecord = {
  id: "us-focus-1",
  requestId: "req-focus-1",
  taskId: "t1",
  projectId: "p1",
  taskTitle: "测试会话",
  userText: "原始需求",
  replyText: "上一轮回复",
  sessionId: null,
  sessionPath: null,
  status: "completed",
  source: "unified",
  createdAt: 100,
  updatedAt: 200,
  finishedAt: 200,
  collabRunId: null,
  replyToRecordId: null,
};

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string) => {
    if (cmd === "unified_session_list_records") return [recordFixture];
    if (cmd === "unified_hub_session_get_state") {
      return { modelLabel: "DeepSeek", turnCount: 0, runningOrQueued: 0 };
    }
    return {};
  }),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
}));

function makeRun(runId = "run_focus_1") {
  return {
    ...makeInitialRunRecord(
      {
        runId,
        projectId: "p1",
        objective: "测试协同目标",
        originalPrompt: "测试协同目标",
        difficulty: 4,
        limits: { maxSubtasks: 4 },
        parallelWorkers: true,
        verifyCommand: null,
        allowVerify: false,
        permissionMode: "full_access",
      },
      100,
    ),
    stage: "done" as const,
    statusNote: "已完成",
  };
}

describe("输入框焦点稳定性（防统一入口打字被协同输入框抢焦点）", () => {
  beforeEach(() => {
    (HTMLElement.prototype as unknown as { scrollIntoView?: () => void }).scrollIntoView = () => {};
  });

  test("focusNonce>0 后，父组件因打字重渲染并传入新内联 onSteer / 新 run 对象也绝不抢焦点；显式 nonce 递增仍正常聚焦", () => {
    function Parent({ nonce, tick, runId }: { nonce: number; tick: number; runId: string }) {
      const [draft, setDraft] = useState("");
      return (
        <div data-tick={tick}>
          <textarea
            data-testid="unified-input"
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
          />
          {/* 与 App.tsx 完全一致：每次父渲染都新建一个内联箭头 onSteer，并给 run 对象 */}
          <CollabStatusBanner
            run={makeRun(runId)}
            visible
            sessionView
            tasks={[]}
            onClose={() => {}}
            onJumpTask={() => {}}
            onCancel={() => {}}
            onResume={() => {}}
            onFinishNow={() => {}}
            onSteer={(id, ins) => {
              void id;
              void ins;
              return Promise.resolve({ ok: true });
            }}
            focusNonce={nonce}
          />
        </div>
      );
    }

    const { rerender } = render(<Parent nonce={0} tick={0} runId="run_focus_1" />);
    const unified = screen.getByTestId("unified-input") as HTMLTextAreaElement;
    const collabInput = screen.getByTestId("collab-steer-input") as HTMLTextAreaElement;

    // 用户点过协同项（nonce=1，App 里 setCollabHubFocusNonce 后）→ 协同聚焦正常发生
    rerender(<Parent nonce={1} tick={0} runId="run_focus_1" />);
    expect(document.activeElement).toBe(collabInput);

    // 用户点回统一入口开始打字：每敲一个字触发父组件重渲染、onSteer 变成新函数引用
    act(() => {
      unified.focus();
    });
    expect(document.activeElement).toBe(unified);

    for (const ch of ["帮", "帮我", "帮我看", "帮我看看进"]) {
      fireEvent.change(unified, { target: { value: ch } });
      expect(document.activeElement).toBe(unified);
    }

    // 外部 tick 重渲染或后台协同对象刷新（新 run 对象引用 / 同 nonce 切 runId）也绝不抢焦点
    rerender(<Parent nonce={1} tick={1} runId="run_focus_1" />);
    expect(document.activeElement).toBe(unified);
    rerender(<Parent nonce={1} tick={2} runId="run_focus_2" />);
    expect(document.activeElement).toBe(unified);

    // 显式再次点击左侧协同项（nonce 递增到 2）仍然正常聚焦协同输入框
    rerender(<Parent nonce={2} tick={2} runId="run_focus_2" />);
    expect(document.activeElement).toBe(collabInput);

    // 全局显式 focus 事件仍然有效
    act(() => {
      unified.focus();
      window.dispatchEvent(new CustomEvent("nezha:focus-collab-hub", { detail: { runId: "run_focus_2" } }));
    });
    expect(document.activeElement).toBe(collabInput);
  });

  test("统一入口追问异步完成时若用户已点到别的输入框，绝不反向抢回焦点", async () => {
    let resolveFollowUp: ((v: { ok: boolean; recorded: boolean }) => void) | null = null;

    function PanelHost() {
      const [draft, setDraft] = useState("");
      const dispatcher = {
        draft,
        setDraft,
        snapshot: {
          phase: "idle",
          decision: null,
          lastSubmittedPrompt: "",
          lastMessage: "",
          lastTone: "info",
          queue: [],
          queueNote: null,
          pendingPrompts: [],
          banner: null,
          executionCount: 0,
        },
        submit: vi.fn(async () => {}),
        confirm: vi.fn(async () => {}),
        feedback: vi.fn(async () => {}),
        cancelQueued: vi.fn(),
        dismissConfirm: vi.fn(),
        clearBanner: vi.fn(),
        jumpToTaskOnly: vi.fn(),
        submitTargetedFollowUp: vi.fn(
          () =>
            new Promise<{ ok: boolean; recorded: boolean }>((res) => {
              resolveFollowUp = res;
            }),
        ),
        autoJump: true,
      };
      return (
        <div>
          <input data-testid="other-input" />
          <UnifiedSessionPanel
            dispatcher={dispatcher as never}
            tasks={[]}
            projects={[{ id: "p1", name: "P1", path: "/tmp/p1", lastOpenedAt: 1 }]}
            onOpenTarget={() => {}}
          />
        </div>
      );
    }

    render(<PanelHost />);
    const replyBtn = await screen.findByRole("button", { name: "回复继续处理" });
    fireEvent.click(replyBtn);

    const composer = screen.getByRole("textbox", { name: "统一会话需求输入" }) as HTMLTextAreaElement;
    fireEvent.change(composer, { target: { value: "继续改一下" } });
    fireEvent.click(screen.getByTestId("us-send-btn"));
    expect(resolveFollowUp).not.toBeNull();

    // 请求还在飞的时候用户点进了别的输入框
    const other = screen.getByTestId("other-input") as HTMLInputElement;
    act(() => {
      other.focus();
    });
    expect(document.activeElement).toBe(other);

    await act(async () => {
      resolveFollowUp!({ ok: true, recorded: true });
      await Promise.resolve();
    });
    expect(document.activeElement).toBe(other);
  });
});
