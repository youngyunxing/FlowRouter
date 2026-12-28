import { describe, expect, it } from "vitest";
import {
  AGENT_TERMINAL_SCROLLBACK_FLOOR,
  DEFAULT_TERMINAL_SCROLLBACK,
  TERMINAL_SCROLLBACK_MAX,
  effectiveTerminalScrollback,
} from "../types";
import { altScreenWheelScrollSequence } from "../components/terminalShared";

describe("effectiveTerminalScrollback", () => {
  it("agent 任务有下限：用户的 1000 行装不下长会话", () => {
    expect(effectiveTerminalScrollback("claude", DEFAULT_TERMINAL_SCROLLBACK)).toBe(
      AGENT_TERMINAL_SCROLLBACK_FLOOR,
    );
    expect(effectiveTerminalScrollback("claude", 500)).toBe(AGENT_TERMINAL_SCROLLBACK_FLOOR);
    // 用户设置的上限（5000）也不该把 agent 终端的下限压下来
    expect(effectiveTerminalScrollback("claude", TERMINAL_SCROLLBACK_MAX)).toBe(
      AGENT_TERMINAL_SCROLLBACK_FLOOR,
    );
  });

  it("用户调得比下限还大就听用户的", () => {
    expect(effectiveTerminalScrollback("claude", 50_000)).toBe(50_000);
  });

  it("纯终端任务照旧听用户的 —— 长驻 shell 的回滚大没有收益", () => {
    expect(effectiveTerminalScrollback("shell", DEFAULT_TERMINAL_SCROLLBACK)).toBe(
      DEFAULT_TERMINAL_SCROLLBACK,
    );
    expect(effectiveTerminalScrollback("shell", 500)).toBe(500);
  });
});

describe("altScreenWheelScrollSequence（Claude fullscreen 滚轮逐行滚动）", () => {
  it("按像素累积，每 20px 发一行 Ctrl+Up / Ctrl+Down 并保留余量", () => {
    const st = { acc: 0 };
    expect(altScreenWheelScrollSequence(st, -10, 0, 40)).toBeNull();
    expect(altScreenWheelScrollSequence(st, -15, 0, 40)).toBe("\x1b[1;5A");
    expect(st.acc).toBe(-5);
    expect(altScreenWheelScrollSequence(st, 65, 0, 40)).toBe("\x1b[1;5B\x1b[1;5B\x1b[1;5B");
  });

  it("反向滚动会重置累积量，避免来回抖动手感异常", () => {
    const st = { acc: 0 };
    expect(altScreenWheelScrollSequence(st, -18, 0, 40)).toBeNull();
    expect(altScreenWheelScrollSequence(st, 30, 0, 40)).toBe("\x1b[1;5B");
  });

  it("单次事件最多发 12 行，支持行/页模式 deltaMode 缩放", () => {
    const st = { acc: 0 };
    expect(altScreenWheelScrollSequence(st, -4, 1, 40)).toBe("\x1b[1;5A\x1b[1;5A\x1b[1;5A");
    const st2 = { acc: 0 };
    expect(altScreenWheelScrollSequence(st2, 1000, 0, 40)).toBe("\x1b[1;5B".repeat(12));
    expect(st2.acc).toBe(0);
    const st3 = { acc: 0 };
    expect(altScreenWheelScrollSequence(st3, 1, 2, 40)).toBe("\x1b[1;5B".repeat(12));
  });
});
