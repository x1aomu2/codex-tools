// @vitest-environment jsdom

import { useState } from "react"
import { cleanup, fireEvent, render, screen } from "@testing-library/react"
import { afterEach, expect, it, vi } from "vitest"

import { mockCall } from "@/lib/ipc-mock"
import { SettingsPage } from "./settings-page"

const callMock = vi.hoisted(() => vi.fn())
vi.mock("@/lib/ipc", () => ({ call: callMock }))

afterEach(() => {
  cleanup()
  callMock.mockReset()
})

it("模型诊断首次失败后可原地重试，重试中不重复提交", async () => {
  callMock
    .mockRejectedValueOnce(new Error("Codex 调试端口连接中断。"))
    .mockRejectedValueOnce(new Error("无法检测 Codex 进程。"))
    .mockImplementation(mockCall)

  function UnlockPage() {
    const [revision, setRevision] = useState(0)
    return (
      <SettingsPage
        section="unlock"
        refreshRevision={revision}
        onRefresh={() => setRevision((value) => value + 1)}
      />
    )
  }

  render(<UnlockPage />)
  for (const message of ["Codex 调试端口连接中断。", "无法检测 Codex 进程。"]) {
    await screen.findByText(message)
    expect(screen.queryByText("解锁脚本未加载")).toBeNull()
    fireEvent.click(screen.getByRole("button", { name: "重试" }))
    expect(screen.queryByRole("alert")).toBeNull()
    expect(screen.queryByRole("button")).toBeNull()
    expect(screen.getByRole("status").getAttribute("aria-busy")).toBe("true")
  }
  await screen.findByRole("button", { name: "解锁模型" })
  expect(screen.queryByRole("button", { name: "刷新状态" })).toBeNull()
  expect(screen.queryByRole("alert")).toBeNull()
  expect(callMock.mock.calls).toEqual([
    ["settings_model_unlock_status"],
    ["settings_model_unlock_status"],
    ["settings_model_unlock_status"],
  ])
})

it("离开失败的诊断再切回时不展示上一次的错误和重试按钮", async () => {
  callMock
    .mockRejectedValueOnce(new Error("上次诊断失败"))
    .mockImplementation(() => new Promise<never>(() => {}))
  const onRefresh = vi.fn()
  const page = (section: "unlock" | "diagnostics") => (
    <SettingsPage section={section} refreshRevision={0} onRefresh={onRefresh} />
  )
  const view = render(page("unlock"))
  await screen.findByText("上次诊断失败")
  view.rerender(page("diagnostics"))
  view.rerender(page("unlock"))
  expect(screen.queryByText("上次诊断失败")).toBeNull()
  expect(screen.queryByRole("button", { name: "重试" })).toBeNull()
  expect(screen.getByRole("status").getAttribute("aria-busy")).toBe("true")
  expect(
    callMock.mock.calls.filter(([k]) => k === "settings_model_unlock_status")
  ).toHaveLength(2)
})

it.each(["config", "app", "diagnostics"] as const)(
  "不改变 %s 首次加载失败时的操作",
  async (section) => {
    callMock.mockRejectedValueOnce(new Error("读取失败"))
    render(
      <SettingsPage section={section} refreshRevision={0} onRefresh={vi.fn()} />
    )
    await screen.findByText("读取失败")
    expect(screen.queryByRole("button", { name: "重试" })).toBeNull()
    expect(callMock).toHaveBeenCalledTimes(1)
  }
)
