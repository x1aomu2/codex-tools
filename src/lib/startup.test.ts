// @vitest-environment jsdom

import { runInNewContext } from "node:vm"
import { createElement } from "react"
import { act, cleanup, render, screen } from "@testing-library/react"
import { StartupFallback } from "@/components/error-boundary"
import App from "@/App"
import { afterEach, expect, it, vi } from "vitest"
import startup from "../../public/startup.js?raw"

vi.mock("@/features/dashboard/dashboard-page", () => ({
  DashboardPage() {
    throw new Promise(() => {})
  },
}))
vi.mock("@/lib/ipc", () => ({
  call: async (command: string) =>
    command === "connections_list"
      ? { providers: [], officialAccounts: [] }
      : {},
}))

afterEach(() => {
  cleanup()
  vi.useRealTimers()
  document.body.replaceChildren()
})

it("主模块接管后等待应用分包时同样能恢复，卸载会取消计时", () => {
  vi.useFakeTimers()
  const { unmount } = render(createElement(StartupFallback))
  expect(screen.queryByRole("button")).toBeNull()
  act(() => vi.advanceTimersByTime(10_000))
  expect(screen.getByRole("button", { name: "重新加载" })).toBeDefined()
  unmount()
  const retry = render(createElement(StartupFallback))
  retry.unmount()
  expect(vi.getTimerCount()).toBe(0)
})

it("首屏概览分包持续挂起时保留导航并允许重载", async () => {
  vi.useFakeTimers()
  HTMLElement.prototype.scrollTo ??= () => {}
  await act(async () => {
    render(createElement(App))
  })
  expect(screen.getByText("正在加载页面")).toBeDefined()
  expect(screen.queryByRole("button", { name: "重新加载" })).toBeNull()
  act(() => vi.advanceTimersByTime(10_000))
  expect(screen.getByRole("button", { name: "重新加载" })).toBeDefined()
  expect(screen.getByRole("button", { name: "设置" })).toBeDefined()
})

function start() {
  vi.useFakeTimers()
  const root = document.createElement("div")
  root.id = "root"
  root.dataset.startupPending = "true"
  document.body.append(root)
  const reload = vi.fn()
  const host = Object.assign(new EventTarget(), { location: { reload } })
  runInNewContext(startup, { window: host, document, setTimeout, clearTimeout })
  return { root, host, reload }
}

it("入口持续挂起时才出现重载入口，由用户决定是否重试", () => {
  const { root, reload } = start()
  expect(root.querySelector("button")).toBeNull()
  vi.advanceTimersByTime(10_000)
  expect(root.querySelector("button")?.textContent).toBe("重新加载")
  expect(reload).not.toHaveBeenCalled()
  root.querySelector("button")!.click()
  expect(reload).toHaveBeenCalledTimes(1)
})

it("明确失败立即可恢复，超时不会覆盖失败状态", () => {
  const { root, host } = start()
  host.dispatchEvent(new Event("error"))
  expect(root.querySelector("button")).not.toBeNull()
  vi.advanceTimersByTime(20_000)
  expect(root.textContent).toContain("未能启动")
  expect(root.querySelectorAll("button")).toHaveLength(1)
})

it("主模块已经接管界面后不再替换内容", () => {
  const { root, host } = start()
  delete root.dataset.startupPending
  root.textContent = "就绪"
  vi.advanceTimersByTime(20_000)
  host.dispatchEvent(new Event("error"))
  expect(root.textContent).toBe("就绪")
})
