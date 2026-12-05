import { fireEvent, render, screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import { AntigravityCliSetup } from "./AntigravityCliSetup";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

it("shows the CLI failure, links to installation, and rechecks without starting sign-in", async () => {
  vi.mocked(invoke).mockRejectedValueOnce("本机未找到 Antigravity CLI（agy）。").mockResolvedValueOnce("1.5.20");
  const open = vi.fn();
  render(<AntigravityCliSetup onOpenUrl={open} />);
  expect(await screen.findByText("本机未找到 Antigravity CLI（agy）。")).toBeVisible();
  fireEvent.click(screen.getByRole("button", { name: "官方 CLI 安装指南" }));
  expect(open).toHaveBeenCalledWith(expect.stringContaining("https://antigravity.google/docs/getting-started/"));
  fireEvent.click(screen.getByRole("button", { name: "重新检查 agy" }));
  expect(await screen.findByText("已检测到 agy 1.5.20，支持 ACP 登录。")).toBeVisible();
  expect(vi.mocked(invoke).mock.calls).toEqual([["check_antigravity_cli"], ["check_antigravity_cli"]]);
});

it("offers the two local commands when the running desktop runtime predates the check", async () => {
  vi.mocked(invoke).mockRejectedValueOnce("Command check_antigravity_cli not found");
  render(<AntigravityCliSetup onOpenUrl={vi.fn()} />);
  expect(await screen.findByText(/在终端运行 agy --version 和 agy acp --help/)).toBeVisible();
});
