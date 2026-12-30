import { describe, expect, it, vi } from "vitest";
import type { Terminal } from "@xterm/xterm";

vi.mock("../platform", async (importOriginal) => {
  const mod = await importOriginal<typeof import("../platform")>();
  return { ...mod, IS_MAC_WEBKIT: true };
});

import { attachClaudeAltScreenWheelScroll, attachMacWebKitTerminalGuard } from "../components/terminalShared";

function makeFakeTerm() {
  const textarea = document.createElement("textarea");
  document.body.appendChild(textarea);
  let selected = false;
  let wheelHandler: ((ev: WheelEvent) => boolean) | null = null;
  const listeners = new Set<() => void>();
  const clearSelection = vi.fn(() => {
    selected = false;
    for (const fn of listeners) fn();
  });
  const term = {
    textarea,
    buffer: { active: { type: "alternate" } },
    modes: { mouseTrackingMode: "none" },
    rows: 40,
    hasSelection: () => selected,
    clearSelection,
    onSelectionChange: (cb: () => void) => {
      listeners.add(cb);
      return { dispose: () => listeners.delete(cb) };
    },
    attachCustomWheelEventHandler: (fn: (ev: WheelEvent) => boolean) => {
      wheelHandler = fn;
    },
    __setSelected: (v: boolean) => {
      selected = v;
    },
    __getWheelHandler: () => wheelHandler,
  };
  return term as unknown as Terminal & {
    __setSelected: (v: boolean) => void;
    __getWheelHandler: () => (ev: WheelEvent) => boolean;
  };
}

describe("选区后终端滚动", () => {
  it("鼠标在终端外松手或窗口 blur 都能解除选区暂停，滚轮时也会立即恢复输出", () => {
    const term = makeFakeTerm();
    const container = document.createElement("div");
    document.body.appendChild(container);
    const setSelectionPaused = vi.fn();
    const dispose = attachMacWebKitTerminalGuard({
      term,
      container,
      writer: { setSelectionPaused },
    });

    container.dispatchEvent(new PointerEvent("pointerdown", { button: 0, bubbles: true }));
    expect(setSelectionPaused).toHaveBeenLastCalledWith(true);

    // 鼠标在窗口内其他组件上松手（捕获阶段 window 监听依然能收到）
    document.body.dispatchEvent(new PointerEvent("pointerup", { button: 0, bubbles: true }));
    expect(setSelectionPaused).toHaveBeenLastCalledWith(false);

    container.dispatchEvent(new PointerEvent("pointerdown", { button: 0, bubbles: true }));
    expect(setSelectionPaused).toHaveBeenLastCalledWith(true);
    container.dispatchEvent(new WheelEvent("wheel", { deltaY: 40, bubbles: true }));
    expect(setSelectionPaused).toHaveBeenLastCalledWith(false);

    container.dispatchEvent(new PointerEvent("pointerdown", { button: 0, bubbles: true }));
    window.dispatchEvent(new Event("blur"));
    expect(setSelectionPaused).toHaveBeenLastCalledWith(false);
    dispose();
  });

  it("全屏滚轮发送 Ctrl+上下 逐行滚动并清掉旧屏幕坐标选区", () => {
    const term = makeFakeTerm();
    term.__setSelected(true);
    const sent: string[] = [];
    const dispose = attachClaudeAltScreenWheelScroll(term, (d) => sent.push(d), () => true);
    const handler = term.__getWheelHandler();
    const ev = new WheelEvent("wheel", { deltaY: 40, bubbles: true, cancelable: true });
    const result = handler(ev);
    expect(result).toBe(false);
    expect(sent.join("")).toBe("\x1b[1;5B\x1b[1;5B");
    expect(term.clearSelection).toHaveBeenCalled();
    expect(term.hasSelection()).toBe(false);
    dispose();
  });
});
