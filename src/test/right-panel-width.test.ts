import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import type React from "react";
import { clampRightPanelWidth, useProjectPanels } from "../hooks/useProjectPanels";

function setViewportWidth(width: number) {
  Object.defineProperty(window, "innerWidth", { configurable: true, writable: true, value: width });
}

beforeEach(() => {
  localStorage.clear();
  setViewportWidth(1600);
});

afterEach(() => {
  cleanup();
  localStorage.clear();
});

describe("右侧面板宽度：按窗口比例默认 + 记住上次拖拽比例", () => {
  it("默认按窗口宽度 40% 等比计算（不同屏幕宽度不固定 400px）", () => {
    const r1 = renderHook(() => useProjectPanels());
    expect(r1.result.current.rightPanelWidth).toBe(640);
    r1.unmount();

    setViewportWidth(1000);
    const r2 = renderHook(() => useProjectPanels());
    expect(r2.result.current.rightPanelWidth).toBe(400);
  });

  it("拖拽后写入比例并在重新打开/窗口缩放时保持同一比例", () => {
    const r1 = renderHook(() => useProjectPanels());
    const startEv = { preventDefault: () => {}, clientX: 1000 } as unknown as React.MouseEvent;
    act(() => r1.result.current.handleRightResizeStart(startEv));
    // 向左拖 100px：面板变宽 100px（640 -> 740）
    act(() => {
      document.dispatchEvent(new MouseEvent("mousemove", { clientX: 900 }));
    });
    expect(r1.result.current.rightPanelWidth).toBe(740);
    act(() => {
      document.dispatchEvent(new MouseEvent("mouseup"));
    });
    expect(Number(localStorage.getItem("nezha:right-panel-ratio"))).toBeCloseTo(740 / 1600, 5);
    r1.unmount();

    // 同宽度重开：恢复上次拖拽宽度
    const r2 = renderHook(() => useProjectPanels());
    expect(r2.result.current.rightPanelWidth).toBe(740);

    // 窗口变窄：按同一比例缩放
    act(() => {
      setViewportWidth(1200);
      window.dispatchEvent(new Event("resize"));
    });
    expect(r2.result.current.rightPanelWidth).toBe(Math.round(1200 * (740 / 1600)));
  });

  it("宽度钳制在合理区间内", () => {
    expect(clampRightPanelWidth(100, 1600)).toBe(280);
    expect(clampRightPanelWidth(2000, 1600)).toBe(760);
    expect(clampRightPanelWidth(2000, 900)).toBe(Math.round(900 * 0.55));
  });
});
