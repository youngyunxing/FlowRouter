import { describe, expect, it } from "vitest";
import {
  normalizeProjectNameInput,
  projectNameKey,
  validateProjectName,
} from "../projectName";

const projects = [
  { id: "client", name: "Client App" },
  { id: "api", name: "API" },
];

describe("project name rules", () => {
  it("trims outer whitespace while preserving the display name", () => {
    expect(normalizeProjectNameInput("  Client   App  ")).toBe("Client   App");
  });

  it("rejects blank names and the cross-project mention separator", () => {
    expect(validateProjectName("   ", projects, "client")).toEqual({
      ok: false,
      error: "required",
    });
    expect(validateProjectName("client/api", projects, "client")).toEqual({
      ok: false,
      error: "reserved_separator",
    });
  });

  it("rejects names that collide after stable case and width normalization", () => {
    expect(projectNameKey("ＡＰＩ")).toBe("api");
    expect(validateProjectName("ＡＰＩ", projects, "client")).toEqual({
      ok: false,
      error: "duplicate",
    });
  });

  it("allows a unique name and returns the trimmed value", () => {
    expect(validateProjectName("  Client Web  ", projects, "client")).toEqual({
      ok: true,
      name: "Client Web",
    });
  });

});
