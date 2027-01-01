// @vitest-environment jsdom

import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

import type { Session, SessionSyncStatus } from "@/types"
import { SessionsPage } from "./sessions-page"
import { toast } from "@/components/ui/toast"

const { callMock, listenMock, stopMock } = vi.hoisted(() => ({
  callMock: vi.fn(),
  listenMock: vi.fn(),
  stopMock: vi.fn(),
}))
vi.mock("@/lib/ipc", () => ({ call: callMock }))
vi.mock("@tauri-apps/api/core", () => ({ isTauri: () => true }))
vi.mock("@tauri-apps/api/event", () => ({ listen: listenMock }))

let sessions: Session[]
let sync: SessionSyncStatus
let notify: (event?: { payload?: { kind: string } }) => void
const onRefresh = vi.fn()

function mount() {
  return render(
    <SessionsPage refreshRevision={0} query="" onRefresh={onRefresh} />
  )
}

function commands(command: string) {
  return callMock.mock.calls.filter(([name]) => name === command)
}

beforeEach(() => {
  vi.clearAllMocks()
  sessions = ["空闲会话", "运行会话"].map((title, index) => ({
    identity: `state.sqlite#${index}`,
    id: `thread-${index}`,
    title,
    provider: "openai",
    cwd: "D:/projects/a-very-long-path-to-the-workspace",
    archived: false,
    updatedAt: 1_780_000_000_000,
    sourceDb: "state.sqlite",
    originalProvider: "openai",
    hasUserEvent: true,
  }))
  sync = {
    connected: true,
    message: "已连接",
    threads: [
      { threadId: "thread-0", state: "idle" },
      { threadId: "thread-1", state: "running" },
    ],
  }
  listenMock.mockImplementation(async (_event, handler) => {
    notify = handler
    return stopMock
  })
  callMock.mockImplementation(async (command, args) => {
    if (command === "sessions_list") {
      const items = sessions.filter(
        (session) => session.archived === (args.status === "archived")
      )
      return {
        items: structuredClone(items),
        total: items.length,
        page: 1,
        pageSize: 6,
      }
    }
    if (command === "sessions_scan")
      return {
        currentProvider: "openai",
        repairCount: 0,
        targets: [],
        rolloutFiles: 2,
        sessionMetaCount: 2,
        databases: [],
        warnings: [],
      }
    if (command === "sessions_sync_status") return sync
    if (command === "sessions_prepare_delete")
      return {
        threadId: args.threadId,
        affectedThreads: [
          { id: args.threadId, title: "空闲会话" },
          { id: "child-1", title: "派生会话" },
        ],
      }
    if (command === "sessions_mutate") {
      const target = sessions.find((session) => session.id === args.threadId)
      if (args.action === "delete")
        sessions = sessions.filter((session) => session !== target)
      else if (target) target.archived = args.action === "archive"
      return { message: "操作已同步。" }
    }
    throw new Error(`Unexpected command ${command}`)
  })
})

afterEach(cleanup)

it("后续状态读取已确认时自动解除待确认状态，旧读取不能覆盖本次提交", async () => {
  const original = callMock.getMockImplementation()!
  callMock.mockImplementation(async (command, args) => {
    if (command === "sessions_mutate")
      return { pending: true, message: "同步中断" }
    if (command === "sessions_sync_status")
      return { ...sync, pendingThreadIds: [] }
    return original(command, args)
  })
  mount()
  await screen.findByText(sync.message)
  fireEvent.click(screen.getByRole("button", { name: "归档：空闲会话" }))
  await screen.findByText(/操作结果待确认/)
  await waitFor(() => expect(screen.queryByText(/操作结果待确认/)).toBeNull())
  expect(commands("sessions_mutate")).toHaveLength(1)
  expect(commands("sessions_sync_status").length).toBeGreaterThan(1)
})
it("未核对的归档只读重查，不重复提交，成功不重复提示正文", async () => {
  const initial = callMock.getMockImplementation()!
  const spy = vi.spyOn(toast, "add").mockReturnValue("")
  try {
    sync.pendingThreadIds = []
    callMock.mockImplementation(async (k, a) => {
      if (k === "sessions_mutate") {
        sync = { ...sync, pendingThreadIds: ["thread-0"] }
        return { pending: true, message: "同步中断" }
      }
      return initial(k, a)
    })
    mount()
    await screen.findByText(sync.message)
    fireEvent.click(screen.getByRole("button", { name: "归档：空闲会话" }))
    await screen.findByText(/操作结果待确认/)
    expect(spy).not.toHaveBeenCalled()
    fireEvent.click(screen.getByRole("button", { name: "重新核对" }))
    await screen.findByText(/未重复提交/)
    sync = { ...sync, pendingThreadIds: [] }
    fireEvent.click(screen.getByRole("button", { name: "重新核对" }))
    await waitFor(() =>
      expect(spy).toHaveBeenCalledWith({
        title: "上次操作已确认",
        type: "success",
      })
    )
    expect(commands("sessions_mutate")).toHaveLength(1)
    expect(commands("sessions_sync_status")).toContainEqual([
      "sessions_sync_status",
      { threadIds: ["thread-0"] },
    ])
  } finally {
    spy.mockRestore()
  }
})
it("同名和未命名派生会话显示各自 ID，不能只凭标题确认", async () => {
  const initial = callMock.getMockImplementation()!
  callMock.mockImplementation((k, a) =>
    k === "sessions_prepare_delete"
      ? Promise.resolve({
          threadId: "thread-0",
          affectedThreads: [
            { id: "thread-0", title: "空闲会话" },
            { id: "child", title: "空闲会话" },
            { id: "unnamed", title: " " },
          ],
        })
      : initial(k, a)
  )
  mount()
  await screen.findByText(sync.message)
  fireEvent.click(screen.getByRole("button", { name: "删除：空闲会话" }))
  const dialog = within(await screen.findByRole("alertdialog"))
  await dialog.findByText("空闲会话 · child")
  expect(dialog.getByText(/空闲会话 · thread-0/)).toBeDefined()
  expect(dialog.getByText(/未命名会话 · unnamed/)).toBeDefined()
})
it("上次修复与扫描警告分开，修复未确认不把预览数量当成结果", async () => {
  const initial = callMock.getMockImplementation()!
  const spy = vi.spyOn(toast, "add").mockReturnValue("")
  try {
    callMock.mockImplementation(async (k, a) => {
      if (k === "sessions_scan")
        return {
          ...(await initial(k, a)),
          repairCount: 17,
          previousRepairNotice: "上次修复有文件被占用",
        }
      if (k === "sessions_prepare_repair")
        return {
          targetProvider: "openai",
          count: 17,
          scopeKey: "test",
          modelResetCount: 0,
        }
      if (k === "sessions_repair")
        return {
          repairComplete: false,
          verificationPassed: false,
          filesFailed: 2,
          warnings: [],
        }
      return initial(k, a)
    })
    mount()
    await screen.findByText("上次修复有警告")
    expect(screen.queryByText("部分会话数据未能完整扫描")).toBeNull()
    fireEvent.click(screen.getByRole("button", { name: "修复 17 条" }))
    fireEvent.click(await screen.findByRole("button", { name: "确认修复" }))
    await waitFor(() =>
      expect(spy).toHaveBeenCalledWith({
        type: "warning",
        title: "会话修复未完整确认",
        description: "2 个会话文件修复失败",
      })
    )
  } finally {
    spy.mockRestore()
  }
})
describe("会话操作", () => {
  it("跨搜索不复用失败提示或尚未复核的旧空闲状态", async () => {
    const initial = callMock.getMockImplementation()!
    let resolveStatus!: (value: SessionSyncStatus) => void
    const pending = new Promise<SessionSyncStatus>((resolve) => {
      resolveStatus = resolve
    })
    callMock.mockImplementation((command, args) => {
      if (command === "sessions_list" && args.query === "失败")
        return Promise.reject(Error("旧查询失败"))
      if (command === "sessions_sync_status" && commands(command).length > 1)
        return pending
      return initial(command, args)
    })
    const view = mount()
    await screen.findByText(sync.message)
    const search = (query: string) =>
      view.rerender(
        <SessionsPage refreshRevision={0} query={query} onRefresh={onRefresh} />
      )
    search("失败")
    await screen.findByText("旧查询失败")
    search("")
    expect(screen.queryByText("旧查询失败")).toBeNull()
    await screen.findByText("空闲会话")
    expect(screen.queryByText(sync.message)).toBeNull()
    for (const action of ["归档", "删除"]) {
      const button = screen.getByRole("button", {
        name: action + "：空闲会话",
      }) as HTMLButtonElement
      expect(button.disabled).toBe(true)
      fireEvent.click(button)
    }
    expect(commands("sessions_mutate")).toHaveLength(0)
    expect(commands("sessions_prepare_delete")).toHaveLength(0)
    await act(async () =>
      resolveStatus({
        ...sync,
        threads: [{ threadId: "thread-0", state: "running" }],
      })
    )
    expect(
      (
        screen.getByRole("button", {
          name: "归档：空闲会话",
        }) as HTMLButtonElement
      ).disabled
    ).toBe(true)
  })

  it("翻页失败仍能退回上一页且不会误用旧结果", async () => {
    const initial = callMock.getMockImplementation()!
    callMock.mockImplementation(async (k, a) => {
      if (k !== "sessions_list") return initial(k, a)
      if (a.page === 2) throw new Error("第二页读取失败")
      return { ...(await initial(k, a)), total: 7 }
    })
    mount()
    await screen.findByText(sync.message)
    fireEvent.click(screen.getByText("下一页"))
    await screen.findByText("第二页读取失败")
    expect(screen.queryByText("空闲会话")).toBeNull()
    fireEvent.click(screen.getByText("上一页"))
    await screen.findByText(sync.message)
    expect(screen.getByText("空闲会话")).toBeDefined()
    expect(screen.queryByText("第二页读取失败")).toBeNull()
  })

  it("同页刷新失败停止显示检查中，保留行但禁止修改，重新核对后才可操作", async () => {
    const initial = callMock.getMockImplementation()!
    let fail = false
    callMock.mockImplementation(async (k, a) => {
      if (fail && k === "sessions_list") throw new Error("列表刷新失败")
      return initial(k, a)
    })
    const view = mount()
    await screen.findByText(sync.message)
    const refresh = (revision: number) =>
      view.rerender(
        <SessionsPage
          refreshRevision={revision}
          query=""
          onRefresh={onRefresh}
        />
      )
    fail = true
    refresh(1)
    await screen.findByText("列表刷新失败")
    expect(screen.queryByText(sync.message)).toBeNull()
    expect(screen.queryByText("正在检查会话同步…")).toBeNull()
    const action = () =>
      screen.getByRole("button", {
        name: "归档：空闲会话",
      }) as HTMLButtonElement
    expect(action().disabled).toBe(true)
    fireEvent.click(action())
    expect(commands("sessions_mutate")).toHaveLength(0)
    fail = false
    refresh(2)
    await screen.findByText(sync.message)
    expect(action().disabled).toBe(false)
  })

  it.each([0, 1])(
    "快速扫描未发现差异时可完整核对，确认前不写入（%i 条）",
    async (count) => {
      const initial = callMock.getMockImplementation()!
      callMock.mockImplementation(async (k, a) => {
        if (k === "sessions_scan" && count)
          return {
            ...(await initial(k, a)),
            rolloutFiles: 0,
            sessionMetaCount: 0,
          }
        if (k === "sessions_prepare_repair")
          return {
            count,
            targetProvider: "openai",
            modelResetCount: 0,
            scopeKey: "full",
          }
        return initial(k, a)
      })
      mount()
      await screen.findByText(sync.message)
      fireEvent.click(screen.getByText("扫描统计"))
      await act(async () => {
        fireEvent.click(
          screen.getByRole("button", { name: "核对全部会话归属" })
        )
      })
      if (count) expect(await screen.findByRole("alertdialog")).toBeDefined()
      else {
        expect(screen.queryByRole("alertdialog")).toBeNull()
        expect(onRefresh).toHaveBeenCalledOnce()
      }
      expect(commands("sessions_prepare_repair")).toHaveLength(1)
      expect(commands("sessions_repair")).toHaveLength(0)
    }
  )

  it("扫描失败只保留页内错误，不再另发通知", async () => {
    const spy = vi.spyOn(toast, "add")
    const initial = callMock.getMockImplementation()!
    callMock.mockImplementation((k, a) =>
      k === "sessions_scan"
        ? Promise.reject(Error("模拟读取失败"))
        : initial(k, a)
    )
    try {
      mount()
      await screen.findByText("模拟读取失败")
      expect(spy).not.toHaveBeenCalled()
    } finally {
      spy.mockRestore()
    }
  })

  it("会话修复确认绑定同一次预检，刷新后必须重新确认且只提交一次", async () => {
    const initial = callMock.getMockImplementation()!
    let target = "openai"
    let count = 4
    const key = () => target + "-" + count
    callMock.mockImplementation(async (k, a) => {
      if (k === "sessions_scan")
        return {
          currentProvider: target,
          repairCount: count,
          targets: [
            {
              id: "others",
              count,
              current: false,
              sources: ["sqlite", "rollout"],
            },
          ],
          warnings: [],
          rolloutFiles: count,
          sessionMetaCount: count,
          databases: [],
        }
      if (k === "sessions_prepare_repair")
        return {
          targetProvider: target,
          count,
          modelResetCount: count === 4 ? 2 : 0,
          scopeKey: key(),
        }
      if (k === "sessions_repair")
        return { repairComplete: true, rowsUpdated: count, warnings: [] }
      return initial(k, a)
    })
    const view = mount()
    fireEvent.click(await screen.findByRole("button", { name: "修复 4 条" }))
    const dialog = await screen.findByRole("alertdialog")
    await within(dialog).findByText(
      /4 条.*OpenAI.*2 条会话将清除单独指定的模型/
    )
    count = 12
    target = "custom"
    view.rerender(
      <SessionsPage refreshRevision={1} query="" onRefresh={onRefresh} />
    )
    await waitFor(() => expect(screen.queryByRole("alertdialog")).toBeNull())
    expect(commands("sessions_repair")).toHaveLength(0)
    fireEvent.click(await screen.findByRole("button", { name: "修复 12 条" }))
    await screen.findByText(/12 条.*第三方 API/)
    expect(screen.queryByText(/单独指定的模型/)).toBeNull()
    const submit = screen.getByRole("button", { name: "确认修复" })
    fireEvent.click(submit)
    fireEvent.click(submit)
    await waitFor(() =>
      expect(commands("sessions_repair")).toEqual([
        ["sessions_repair", { targetProvider: target, scopeKey: key() }],
      ])
    )
  })

  it("会话目录通知使仍在返回途中的预检失效", async () => {
    const initial = callMock.getMockImplementation()!
    let resolve!: () => void
    const pending = new Promise<void>((done) => {
      resolve = done
    })
    callMock.mockImplementation(async (command, args) => {
      if (command === "sessions_scan")
        return { ...(await initial(command, args)), repairCount: 1 }
      if (command === "sessions_prepare_repair") {
        await pending
        return {
          targetProvider: "openai",
          count: 1,
          modelResetCount: 0,
          scopeKey: "old",
        }
      }
      return initial(command, args)
    })
    mount()
    await screen.findByText(sync.message)
    const button = screen.getByRole("button", { name: "修复 1 条" })
    fireEvent.click(button)
    fireEvent.click(button)
    expect(commands("sessions_prepare_repair")).toHaveLength(1)
    act(() => notify())
    await act(async () => resolve())
    expect(screen.queryByRole("alertdialog")).toBeNull()
    await waitFor(() => expect(commands("sessions_scan")).toHaveLength(2))
    expect(screen.queryByRole("alertdialog")).toBeNull()
    expect(commands("sessions_repair")).toHaveLength(0)
  })

  it("切换筛选读取失败后保留入口，隐藏上一组会话并允许切回", async () => {
    mount()
    await screen.findByText(sync.message)
    callMock.mockRejectedValueOnce(new Error("归档列表读取失败"))
    fireEvent.click(screen.getByRole("button", { name: "已归档" }))
    await screen.findByText("归档列表读取失败")
    expect(screen.queryByText("空闲会话")).toBeNull()
    expect(screen.queryByText("暂无已归档会话")).toBeNull()
    fireEvent.click(screen.getByRole("button", { name: "活跃" }))
    await waitFor(() =>
      expect(screen.queryByText("归档列表读取失败")).toBeNull()
    )
    expect(screen.getByText("空闲会话")).toBeDefined()
    expect(commands("sessions_scan")).toHaveLength(1)
  })

  it("空闲会话可操作，运行中的会话显示可聚焦的禁用原因，渲染不重复查询", async () => {
    const view = mount()
    await waitFor(() =>
      expect(
        (
          screen.getByRole("button", {
            name: "归档：空闲会话",
          }) as HTMLButtonElement
        ).disabled
      ).toBe(false)
    )
    expect(
      (
        screen.getByRole("button", {
          name: "归档：运行会话",
        }) as HTMLButtonElement
      ).disabled
    ).toBe(true)
    expect(
      screen.getByLabelText("归档不可用：会话正在运行，请等待完成后再操作。")
        .tabIndex
    ).toBe(0)
    view.rerender(
      <SessionsPage refreshRevision={0} query="" onRefresh={onRefresh} />
    )
    expect(commands("sessions_sync_status")).toHaveLength(1)
    expect(commands("sessions_list")[0]?.[1]).toMatchObject({ pageSize: 6 })
  })

  it("连接失败时所有操作禁用并展示重新启动指引", async () => {
    sync = {
      connected: false,
      message: "会话同步未连接。请完全退出 Codex，再点击顶部的“启动 Codex”。",
      threads: [],
    }
    mount()
    expect(await screen.findByText(sync.message)).toBeDefined()
    expect(
      (
        screen.getByRole("button", {
          name: "删除：空闲会话",
        }) as HTMLButtonElement
      ).disabled
    ).toBe(true)
    expect(commands("sessions_mutate")).toHaveLength(0)
  })

  it("归档立即执行，归档页只显示取消归档按钮", async () => {
    mount()
    await waitFor(() =>
      expect(
        (
          screen.getByRole("button", {
            name: "归档：空闲会话",
          }) as HTMLButtonElement
        ).disabled
      ).toBe(false)
    )
    fireEvent.click(screen.getByRole("button", { name: "归档：空闲会话" }))
    await waitFor(() =>
      expect(
        screen.queryByRole("button", { name: "归档：空闲会话" })
      ).toBeNull()
    )
    expect(commands("sessions_mutate")[0]?.[1]).toEqual({
      threadId: "thread-0",
      action: "archive",
    })
    fireEvent.click(screen.getByRole("button", { name: "已归档" }))
    await screen.findByRole("button", {
      name: "取消归档：空闲会话",
    })
    expect(screen.queryByRole("button", { name: "删除：空闲会话" })).toBeNull()
    await waitFor(() =>
      expect(
        (
          screen.getByRole("button", {
            name: "取消归档：空闲会话",
          }) as HTMLButtonElement
        ).disabled
      ).toBe(false)
    )
    fireEvent.click(screen.getByRole("button", { name: "取消归档：空闲会话" }))
    await waitFor(() => expect(commands("sessions_mutate")).toHaveLength(2))
    expect(commands("sessions_mutate")[1]?.[1]).toEqual({
      threadId: "thread-0",
      action: "unarchive",
    })
    expect(onRefresh).not.toHaveBeenCalled()
  })

  it("删除展示派生会话，默认聚焦取消，二次确认携带完整范围且重复点击只提交一次", async () => {
    let finish: (result: { message: string }) => void = () => {}
    const implementation = callMock.getMockImplementation()!
    callMock.mockImplementation((command, args) =>
      command === "sessions_mutate"
        ? new Promise((resolve) => {
            finish = resolve
          })
        : implementation(command, args)
    )
    mount()
    await waitFor(() =>
      expect(
        (
          screen.getByRole("button", {
            name: "删除：空闲会话",
          }) as HTMLButtonElement
        ).disabled
      ).toBe(false)
    )
    fireEvent.click(screen.getByRole("button", { name: "删除：空闲会话" }))
    const dialog = within(
      await screen.findByRole("alertdialog", { name: "永久删除会话？" })
    )
    expect(await dialog.findByText("派生会话")).toBeDefined()
    expect(
      dialog.getByText(/删除“空闲会话”及以下 1 条派生会话后无法恢复/)
    ).toBeDefined()
    expect(dialog.getAllByRole("listitem")).toHaveLength(1)
    await waitFor(() =>
      expect(document.activeElement).toBe(
        dialog.getByRole("button", { name: "取消" })
      )
    )
    expect(commands("sessions_mutate")).toHaveLength(0)
    const confirm = dialog.getByRole("button", { name: "永久删除" })
    fireEvent.click(confirm)
    fireEvent.click(confirm)
    expect(commands("sessions_mutate")).toHaveLength(1)
    expect(commands("sessions_mutate")[0]?.[1]).toEqual({
      threadId: "thread-0",
      action: "delete",
      confirmedThreadIds: ["thread-0", "child-1"],
    })
    await act(async () => finish({ message: "已删除" }))
    await waitFor(() => expect(screen.queryByRole("alertdialog")).toBeNull())
  })

  it.each(["other", "missing", "single"])(
    "删除确认校验根对象且不重复显示单条会话 %s",
    async (mode) => {
      const implementation = callMock.getMockImplementation()!
      callMock.mockImplementation((command, args) =>
        command === "sessions_prepare_delete"
          ? Promise.resolve({
              threadId: mode === "other" ? "wrong" : args.threadId,
              affectedThreads: [
                {
                  id: mode === "missing" ? "wrong" : args.threadId,
                  title: "空闲会话",
                },
              ],
            })
          : implementation(command, args)
      )
      mount()
      const open = () =>
        screen.getByRole("button", {
          name: "删除：空闲会话",
        }) as HTMLButtonElement
      await waitFor(() => expect(open().disabled).toBe(false))
      fireEvent.click(open())
      const dialog = within(await screen.findByRole("alertdialog"))
      const confirm = dialog.getByRole("button", {
        name: "永久删除",
      }) as HTMLButtonElement
      if (mode === "single") {
        await waitFor(() => expect(confirm.disabled).toBe(false))
        expect(dialog.getByText(/删除“空闲会话”后无法恢复/)).toBeDefined()
        expect(dialog.queryByRole("list")).toBeNull()
        expect(dialog.queryByText(/派生会话/)).toBeNull()
      } else {
        expect(
          await dialog.findByText("删除范围已变化，请关闭后重新确认。")
        ).toBeDefined()
        expect(confirm.disabled).toBe(true)
        fireEvent.click(confirm)
      }
      expect(commands("sessions_mutate")).toHaveLength(0)
    }
  )

  it("删除失败保留确认弹窗与原因，不自动重试", async () => {
    const implementation = callMock.getMockImplementation()!
    callMock.mockImplementation((command, args) =>
      command === "sessions_mutate"
        ? Promise.reject(new Error("删除范围已变化，请重新确认。"))
        : implementation(command, args)
    )
    mount()
    await waitFor(() =>
      expect(
        (
          screen.getByRole("button", {
            name: "删除：空闲会话",
          }) as HTMLButtonElement
        ).disabled
      ).toBe(false)
    )
    fireEvent.click(screen.getByRole("button", { name: "删除：空闲会话" }))
    const dialog = within(await screen.findByRole("alertdialog"))
    await dialog.findByText("派生会话")
    fireEvent.click(dialog.getByRole("button", { name: "永久删除" }))
    expect(
      await dialog.findByText("删除范围已变化，请重新确认。")
    ).toBeDefined()
    expect(screen.getByRole("alertdialog")).toBeDefined()
    expect(commands("sessions_mutate")).toHaveLength(1)
    expect(
      (dialog.getByRole("button", { name: "永久删除" }) as HTMLButtonElement)
        .disabled
    ).toBe(true)
    fireEvent.click(dialog.getByRole("button", { name: "重新核对" }))
    await dialog.findByText("派生会话")
    expect(commands("sessions_prepare_delete")).toHaveLength(2)
    expect(commands("sessions_mutate")).toHaveLength(1)
  })

  it("原生通知合并刷新，监听正确清理", async () => {
    const view = mount()
    await screen.findByText(sync.message)
    act(() => {
      notify()
      notify()
      notify()
    })
    await waitFor(() => expect(commands("sessions_list")).toHaveLength(2))
    await waitFor(() =>
      expect(commands("sessions_sync_status")).toHaveLength(2)
    )
    expect(commands("sessions_list")[1]?.[1].refresh).toBe(true)
    expect(commands("sessions_scan")).toHaveLength(2)
    view.unmount()
    expect(stopMock).toHaveBeenCalledTimes(1)
  })

  it("运行和连接事件只查询状态，不重复读取列表或扫描目录", async () => {
    mount()
    await screen.findByText(sync.message)
    sync.threads[0] = { threadId: "thread-0", state: "running" }
    act(() => {
      notify({ payload: { kind: "runtime" } })
      notify({ payload: { kind: "connection" } })
    })
    await waitFor(() =>
      expect(commands("sessions_sync_status")).toHaveLength(2)
    )
    await waitFor(() =>
      expect(
        (
          screen.getByRole("button", {
            name: "归档：空闲会话",
          }) as HTMLButtonElement
        ).disabled
      ).toBe(true)
    )
    expect(commands("sessions_list")).toHaveLength(1)
    expect(commands("sessions_scan")).toHaveLength(1)
  })

  it("混合通知优先合并为目录刷新", async () => {
    const initial = callMock.getMockImplementation()!
    let releaseList!: () => void
    const pending = new Promise<void>((resolve) => {
      releaseList = resolve
    })
    callMock.mockImplementation(async (command, args) => {
      if (command === "sessions_list" && args.refresh) await pending
      return initial(command, args)
    })
    mount()
    await screen.findByText(sync.message)
    act(() => {
      notify({ payload: { kind: "runtime" } })
      notify({ payload: { kind: "catalog" } })
      notify({ payload: { kind: "connection" } })
    })
    await waitFor(() => expect(commands("sessions_list")).toHaveLength(2))
    expect(commands("sessions_list")[1]?.[1].refresh).toBe(true)
    // Status depends on the refreshed IDs, not on when the list request starts.
    expect(commands("sessions_sync_status")).toHaveLength(1)
    sessions = sessions.slice(1)
    await act(async () => releaseList())
    await waitFor(() =>
      expect(commands("sessions_sync_status")).toHaveLength(2)
    )
    expect(commands("sessions_sync_status")[1]?.[1].threadIds).toEqual([
      "thread-1",
    ])
    expect(commands("sessions_list")).toHaveLength(2)
    expect(commands("sessions_scan")).toHaveLength(2)
  })

  it("操作失败后仅核对状态，使结果不确定的会话不可重复操作", async () => {
    const implementation = callMock.getMockImplementation()!
    callMock.mockImplementation((command, args) => {
      if (command === "sessions_mutate") {
        sync.threads[0] = {
          threadId: "thread-0",
          state: "unknown",
          blockedReason: "操作结果不确定，正在核对。",
        }
        return Promise.reject(new Error("操作超时，正在核对结果。"))
      }
      return implementation(command, args)
    })
    mount()
    await waitFor(() =>
      expect(
        (
          screen.getByRole("button", {
            name: "归档：空闲会话",
          }) as HTMLButtonElement
        ).disabled
      ).toBe(false)
    )
    fireEvent.click(screen.getByRole("button", { name: "归档：空闲会话" }))
    await waitFor(() =>
      expect(commands("sessions_sync_status")).toHaveLength(2)
    )
    expect(
      await screen.findByLabelText("归档不可用：操作结果不确定，正在核对。")
    ).toBeDefined()
    expect(commands("sessions_mutate")).toHaveLength(1)
    expect(commands("sessions_list")).toHaveLength(1)
    expect(commands("sessions_scan")).toHaveLength(1)
  })

  it("成功的原生通知与本地刷新合并为一次，不重复扫描", async () => {
    const implementation = callMock.getMockImplementation()!
    callMock.mockImplementation(async (command, args) => {
      const response = await implementation(command, args)
      if (command === "sessions_mutate") notify()
      return response
    })
    mount()
    await waitFor(() =>
      expect(
        (
          screen.getByRole("button", {
            name: "归档：空闲会话",
          }) as HTMLButtonElement
        ).disabled
      ).toBe(false)
    )
    fireEvent.click(screen.getByRole("button", { name: "归档：空闲会话" }))
    await waitFor(() =>
      expect(
        screen.queryByRole("button", { name: "归档：空闲会话" })
      ).toBeNull()
    )
    expect(commands("sessions_list")).toHaveLength(2)
    expect(commands("sessions_scan")).toHaveLength(2)
    expect(onRefresh).not.toHaveBeenCalled()
  })

  it("运行状态读取失败时保持按钮禁用", async () => {
    const implementation = callMock.getMockImplementation()!
    callMock.mockImplementation((command, args) =>
      command === "sessions_sync_status"
        ? Promise.reject(new Error("Codex 连接已断开。"))
        : implementation(command, args)
    )
    mount()
    await screen.findByText("Codex 连接已断开。")
    expect(
      (
        screen.getByRole("button", {
          name: "归档：空闲会话",
        }) as HTMLButtonElement
      ).disabled
    ).toBe(true)
    expect(commands("sessions_mutate")).toHaveLength(0)
  })

  it("挂载取消后才完成注册的监听也会释放", async () => {
    let finish: (stop: () => void) => void = () => {}
    listenMock.mockImplementation(
      () =>
        new Promise((resolve) => {
          finish = resolve
        })
    )
    const view = mount()
    await screen.findByText(sync.message)
    view.unmount()
    await act(async () => finish(stopMock))
    expect(stopMock).toHaveBeenCalledTimes(1)
  })

  it("取消时的退出动画被主题切换中止后仍卸载弹窗", async () => {
    const visited = new WeakSet<HTMLElement>()
    const original = HTMLElement.prototype.getAnimations
    HTMLElement.prototype.getAnimations = function () {
      if (this.hasAttribute("data-ending-style") && !visited.has(this)) {
        visited.add(this)
        return [
          {
            finished: Promise.reject(new Error("theme changed")),
            pending: false,
            playState: "idle",
          } as unknown as Animation,
        ]
      }
      return []
    }
    try {
      mount()
      await waitFor(() =>
        expect(
          (
            screen.getByRole("button", {
              name: "删除：空闲会话",
            }) as HTMLButtonElement
          ).disabled
        ).toBe(false)
      )
      fireEvent.click(screen.getByRole("button", { name: "删除：空闲会话" }))
      const dialog = within(await screen.findByRole("alertdialog"))
      await dialog.findByText("派生会话")
      fireEvent.click(dialog.getByRole("button", { name: "取消" }))
      await waitFor(() =>
        expect(
          document.querySelector('[data-slot="alert-dialog-overlay"]')
        ).toBeNull()
      )
      expect(
        document.querySelector('[data-slot="alert-dialog-content"]')
      ).toBeNull()
    } finally {
      HTMLElement.prototype.getAnimations = original
    }
  })
})
