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

describe("altScreenWheelScrollSequence（Claude fullscreen 滚轮翻页）", () => {
  it("累积到阈值后向上发 PageUp、向下发 PageDown 并清零", () => {
    const st = { acc: 0 };
    expect(altScreenWheelScrollSequence(st, -20, 0, 40)).toBeNull();
    expect(altScreenWheelScrollSequence(st, -30, 0, 40)).toBe("\x1b[5~");
    expect(st.acc).toBe(0);
    expect(altScreenWheelScrollSequence(st, 60, 0, 40)).toBe("\x1b[6~");
  });

  it("反向滚动会重置累积量，避免来回抖动手感异常", () => {
    const st = { acc: 0 };
    expect(altScreenWheelScrollSequence(st, -40, 0, 40)).toBeNull();
    expect(altScreenWheelScrollSequence(st, 50, 0, 40)).toBe("\x1b[6~");
  });

  it("支持行/页模式的 deltaMode 缩放", () => {
    const st = { acc: 0 };
    expect(altScreenWheelScrollSequence(st, -4, 1, 40)).toBe("\x1b[5~");
    const st2 = { acc: 0 };
    expect(altScreenWheelScrollSequence(st2, 1, 2, 40)).toBe("\x1b[6~");
  });
});
