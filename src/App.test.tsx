// @vitest-environment jsdom

import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react"
import { afterEach, beforeEach, expect, it, vi } from "vitest"

import App from "./App"
import { mockCall } from "@/lib/ipc-mock"
import type { ModelUnlockStatus, Session, UsageOverview } from "@/types"
// Load the real lazy routes during collection, outside the interaction timers.
import "@/features/dashboard/dashboard-page"
import "@/features/sessions/sessions-page"
import "@/features/settings/settings-page"

const callMock = vi.hoisted(() => vi.fn())
vi.mock("@/lib/ipc", () => ({ call: callMock }))

beforeEach(() => {
  HTMLElement.prototype.scrollTo ??= () => {}
  callMock.mockReset().mockImplementation(mockCall)
})
afterEach(cleanup)

const requests = (command: string) =>
  callMock.mock.calls.filter(([name]) => name === command)

it("归档页提交和清空搜索都保留筛选、重置页码且不重复扫描", async () => {
  const { items } = (await mockCall("sessions_list", { pageSize: 1 })) as {
    items: Session[]
  }
  callMock.mockImplementation((command, args) => {
    if (command !== "sessions_list") return mockCall(command, args)
    const archived = args.status === "archived"
    const matches = !args.query
    return Promise.resolve({
      items: matches
        ? [
            {
              ...items[0],
              archived,
              title: archived ? "存档 " + args.page : "活跃会话",
            },
          ]
        : [],
      total: matches ? 7 : 0,
      page: args.page,
      pageSize: args.pageSize,
    })
  })
  render(<App />)
  fireEvent.click(screen.getByRole("button", { name: "会话" }))
  await screen.findByText("活跃会话", {}, { timeout: 3500 })
  fireEvent.click(screen.getByRole("button", { name: "已归档" }))
  await screen.findByText("存档 1")
  const search = screen.getByRole("searchbox", {
    name: "搜索会话",
  }) as HTMLInputElement
  fireEvent.change(search, { target: { value: "草稿" } })
  fireEvent.click(screen.getByRole("button", { name: "转到下一页" }))
  expect(search.value).toBe("")
  expect(requests("sessions_list").at(-1)?.[1]).toMatchObject({
    query: "",
    page: 2,
  })
  await screen.findByText("存档 2")
  fireEvent.change(search, { target: { value: "  无结果  " } })
  fireEvent.click(screen.getByRole("button", { name: "搜索" }))
  await screen.findByText("没有匹配的会话")
  expect(requests("sessions_list").at(-1)?.[1]).toMatchObject({
    status: "archived",
    page: 1,
    query: "无结果",
  })
  fireEvent.change(search, { target: { value: "" } })
  await screen.findByText("存档 1")
  expect(requests("sessions_list").at(-1)?.[1]).toMatchObject({
    status: "archived",
    page: 1,
    query: "",
  })
  expect(requests("sessions_list")).toHaveLength(5)
  expect(requests("sessions_scan")).toHaveLength(1)
})

it("会话搜索草稿在切换归档和离开页面后恢复已提交条件", async () => {
  render(<App />)
  const nav = () =>
    fireEvent.click(screen.getByRole("button", { name: "会话" }))
  nav()
  const search = () => screen.getByRole("searchbox") as HTMLInputElement
  fireEvent.change(search(), { target: { value: "重构" } })
  fireEvent.click(screen.getByRole("button", { name: "搜索" }))
  await screen.findByRole("button", { name: "已归档" }, { timeout: 3500 })
  fireEvent.change(search(), { target: { value: "同步" } })
  fireEvent.click(screen.getByRole("button", { name: "已归档" }))
  expect(search().value).toBe("重构")
  expect(requests("sessions_list").at(-1)?.[1]).toMatchObject({
    query: "重构",
    status: "archived",
  })
  fireEvent.change(search(), { target: { value: "未提交" } })
  fireEvent.click(screen.getByRole("button", { name: "刷新当前页面" }))
  expect(search().value).toBe("重构")
  fireEvent.change(search(), { target: { value: "草稿" } })
  fireEvent.click(screen.getByRole("button", { name: "设置" }))
  nav()
  expect(search().value).toBe("重构")
})

it.each(["重试", "刷新状态"])(
  "模型状态失败只展示一次，从%s重试期间不重复发起",
  async (entry) => {
    let finish!: () => void
    const wait = new Promise<void>((resolve) => {
      finish = resolve
    })
    callMock.mockImplementation(async (command, args) => {
      if (command === "settings_model_unlock_status") {
        if (requests(command).length === 1) throw Error("诊断超时")
        await wait
        return {
          appFound: true,
          appRunning: false,
          injected: false,
          modelCount: 1,
          models: [],
        }
      }
      return mockCall(command, args)
    })
    render(<App />)
    fireEvent.click(screen.getByRole("button", { name: "设置" }))
    fireEvent.click(
      screen.getByRole("button", { name: "选择设置章节：当前配置" })
    )
    fireEvent.click(
      await screen.findByRole("button", { name: "模型解锁" }, { timeout: 3500 })
    )
    const retry = await screen.findByRole("button", { name: "重试" })
    const messages = screen.getAllByText("诊断超时")
    const refresh = screen.getByRole("button", {
      name: "刷新状态",
    }) as HTMLButtonElement
    fireEvent.click(entry === "重试" ? retry : refresh)
    expect(screen.queryByRole("button", { name: "重试" })).toBeNull()
    fireEvent.click(refresh)
    fireEvent.click(refresh)
    expect(requests("settings_model_unlock_status")).toHaveLength(2)
    expect(refresh.disabled).toBe(true)
    expect(messages).toHaveLength(1)
    await act(async () => finish())
    await screen.findByText("1 个")
    expect(refresh.disabled).toBe(false)
  }
)

it("模型解锁只保留一个刷新入口，未运行和零模型按实际值显示", async () => {
  const status = {
    appFound: false,
    appRunning: false,
    injected: false,
    modelCount: 0,
    models: [],
  } satisfies ModelUnlockStatus
  callMock.mockImplementation((command, args) =>
    command === "settings_model_unlock_status"
      ? Promise.resolve(status)
      : mockCall(command, args)
  )
  render(<App />)
  fireEvent.click(screen.getByRole("button", { name: "设置" }))
  fireEvent.click(
    screen.getByRole("button", { name: "选择设置章节：当前配置" })
  )
  fireEvent.click(await screen.findByRole("button", { name: "模型解锁" }))
  await screen.findByText("0 个")
  for (const label of ["未找到", "未运行", "未连接", "解锁脚本未加载"]) {
    expect(screen.getByText(label)).toBeDefined()
  }
  expect(
    (screen.getByRole("button", { name: "解锁模型" }) as HTMLButtonElement)
      .disabled
  ).toBe(true)
  const refresh = screen.getByRole("button", { name: "刷新状态" })
  fireEvent.click(refresh)
  await waitFor(() =>
    expect(requests("settings_model_unlock_status")).toHaveLength(2)
  )
})

it("概览未定价不显示零费用，部分读取失败标明对象，重试后清除异常", async () => {
  const usage = (await mockCall(
    "usage_get_overview",
    undefined
  )) as UsageOverview
  let fail = true
  callMock.mockImplementation((command, args) => {
    if (command === "connections_list" && fail)
      return Promise.reject(new Error("读取中断"))
    if (command === "usage_get_overview")
      return Promise.resolve({
        ...usage,
        totals: {
          ...usage.totals,
          unpricedTokens: 1,
          estimatedCostMicrousd: 0,
        },
        rows: usage.rows.map((row) => ({
          ...row,
          costStatus: "unpriced",
          estimatedCostMicrousd: null,
        })),
      })
    return mockCall(command, args)
  })
  render(<App />)
  await screen.findByText("未定价")
  expect(screen.queryByText("正常")).toBeNull()
  fail = false
  fireEvent.click(
    screen.getByRole("button", { name: /连接列表读取失败.*重试/ })
  )
  await waitFor(() => expect(screen.queryByText(/连接列表读取失败/)).toBeNull())
  expect(requests("connections_list")).toHaveLength(2)
  expect(screen.queryByText("正常")).toBeNull()
})
