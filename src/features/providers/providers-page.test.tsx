// @vitest-environment jsdom

import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
  within,
} from "@testing-library/react"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

import App from "@/App"
import { mockCall } from "@/lib/ipc-mock"
import type { DeviceAuthorization, ProviderOverview } from "@/types"
import { ProvidersPage } from "./providers-page"
import { useModelSyncState } from "./connection-actions"
import { AccountManagerDialog } from "./account-manager-dialog"
import { ResetCreditsDialog } from "./reset-credits-dialog"
import { toast } from "@/components/ui/toast"
// App starts the dashboard import before navigation, even in the login tests.
import "@/features/dashboard/dashboard-page"

const callMock = vi.hoisted(() => vi.fn())
vi.mock("@/lib/ipc", () => ({ call: callMock }))

const authorization = {
  operationId: "test-operation",
  userCode: "TEST-CODE",
  verificationUri: "https://example.test/device",
  expiresAt: Math.floor(Date.now() / 1000) + 900,
  intervalSecs: 10,
} satisfies DeviceAuthorization
let connections: ProviderOverview
const onRefresh = vi.fn()
const onAccountsSaved = vi.fn()

function mount(
  overview = connections,
  selectedId = overview.officialAccounts[0]?.id
) {
  return render(
    <ProvidersPage
      connections={overview}
      selectedId={selectedId}
      refreshRevision={0}
      onRefresh={onRefresh}
      onAccountsSaved={onAccountsSaved}
    />
  )
}

async function open(label: string) {
  fireEvent.click(screen.getByRole("button", { name: label }))
  return within(await screen.findByRole("dialog", { name: "添加连接" }))
}

function changeMode(dialog: ReturnType<typeof within>, name: string) {
  fireEvent.click(dialog.getByRole("combobox", { name: "连接方式" }))
  const option = screen.getByRole("option", { name })
  fireEvent.pointerDown(option, { pointerType: "mouse" })
  fireEvent.click(option)
}

beforeEach(async () => {
  vi.clearAllMocks()
  callMock.mockReset().mockImplementation(mockCall)
  connections = (await mockCall(
    "connections_list",
    undefined
  )) as ProviderOverview
})

afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
  vi.useRealTimers()
})

it("批量管理仅标记当前账号，同名邮箱只显示一次", async () => {
  const account = {
    ...connections.officialAccounts[0]!,
    name: "test@example.test",
    email: "test@example.test",
    active: false,
  }
  render(
    <AccountManagerDialog
      open
      onOpenChange={vi.fn()}
      accounts={[
        account,
        {
          ...account,
          id: "current",
          active: true,
          name: "当前",
          email: "other@example.test",
        },
      ]}
      providers={[]}
      initialSelectedIds={[]}
      onSelectedIdChange={vi.fn()}
      onRefresh={vi.fn()}
    />
  )
  expect(await screen.findByText("当前账号")).toBeDefined()
  expect(screen.getAllByText(account.email)).toHaveLength(1)
  expect(screen.queryByText("已保存")).toBeNull()
  expect(screen.getByText("other@example.test")).toBeDefined()
})

it("批量删除按预览核对同名对象和备用连接，范围变更后不允许写入", async () => {
  const base = connections.officialAccounts[0]!
  const accounts = [base, { ...base, id: "also-work", active: false }]
  const props = {
    open: true,
    onOpenChange: vi.fn(),
    accounts,
    providers: connections.providers,
    initialSelectedIds: accounts.map((a) => a.id),
    onRefresh: vi.fn(),
    onSelectedIdChange: vi.fn(),
  }
  const view = render(<AccountManagerDialog {...props} />)
  fireEvent.click(await screen.findByRole("button", { name: "删除所选" }))
  const confirm = within(await screen.findByRole("alertdialog"))
  expect(
    confirm.getByRole("list", { name: "将删除的连接" }).textContent
  ).toContain("also-work")
  expect(confirm.getByText(/先切换至/).textContent).toContain(
    connections.providers[0]!.name
  )
  view.rerender(<AccountManagerDialog {...props} accounts={[base]} />)
  await confirm.findByRole("alert")
  const submit = confirm.getByRole("button", {
    name: "确认删除",
  }) as HTMLButtonElement
  expect(submit.disabled).toBe(true)
  fireEvent.click(submit)
  expect(callMock).not.toHaveBeenCalled()
})
it("搜索时明确全量范围，空选择保留字段错误且禁止保存", async () => {
  mount()
  const dialog = await open("添加 API 服务")
  const custom = dialog.getByLabelText("自定义模型 ID")
  for (const model of ["alpha", "beta"]) {
    fireEvent.change(custom, { target: { value: model } })
    fireEvent.click(dialog.getByRole("button", { name: "添加" }))
  }
  fireEvent.change(dialog.getByLabelText("搜索模型"), {
    target: { value: "alpha" },
  })
  fireEvent.click(dialog.getByRole("button", { name: "取消全部模型选择" }))
  expect(dialog.getByText("全部模型已选 0 / 2")).toBeDefined()
  expect(dialog.getByText("至少选择一个模型")).toBeDefined()
  expect(
    (dialog.getByRole("button", { name: "保存" }) as HTMLButtonElement).disabled
  ).toBe(true)
  fireEvent.click(dialog.getByRole("button", { name: "全选全部模型" }))
  expect(dialog.getByText("全部模型已选 2 / 2")).toBeDefined()
  const input = dialog.getByLabelText(/上下文窗口/)
  fireEvent.change(dialog.getByLabelText("名称"), { target: { value: "test" } })
  fireEvent.change(input, { target: { value: "-1" } })
  const spy = vi.spyOn(toast, "add")
  fireEvent.click(dialog.getByRole("button", { name: "保存" }))
  expect(document.activeElement).toBe(input)
  expect(dialog.getByText(/请输入大于 0/)).toBeDefined()
  expect(spy).not.toHaveBeenCalled()
})
it("同一服务同步失败可重试，空结果与未知历史分开显示", async () => {
  const p = { ...connections.providers[0]!, availableModels: [] }
  callMock.mockRejectedValueOnce(Error("断开")).mockResolvedValueOnce([])
  mount({ ...connections, providers: [p] }, p.id)
  expect(screen.getByText("暂无模型")).toBeDefined()
  fireEvent.click(screen.getByRole("button", { name: "同步模型" }))
  fireEvent.click(await screen.findByRole("button", { name: "重试同步模型" }))
  await screen.findByText("暂无可用模型")
  expect(callMock).toHaveBeenCalledTimes(2)
})
it("同一来源并发同步只发一次请求，更新后的目录不继承旧失败", async () => {
  const p = { ...connections.providers[0]!, availableModels: ["old"] }
  const { result } = renderHook(useModelSyncState)
  callMock.mockRejectedValueOnce(Error("断开"))
  await act(async () => {
    await Promise.all([result.current.sync(p), result.current.sync({ ...p })])
  })
  expect(callMock).toHaveBeenCalledTimes(1)
  expect(result.current.status(p)?.error).toBe("断开")
  expect(
    result.current.status({ ...p, availableModels: ["new"] })
  ).toBeUndefined()
  act(() => result.current.clear(p.id))
  expect(result.current.status(p)).toBeUndefined()
})
it("明确失败的授权停止轮询并提供新授权入口", async () => {
  const message = "授权结果不完整，请重新获取授权码。"
  callMock
    .mockResolvedValueOnce(authorization)
    .mockResolvedValueOnce({ status: "failed", message })
  mount()
  const dialog = await open("OpenAI 授权")
  fireEvent.click(dialog.getByRole("button", { name: "获取授权码" }))
  fireEvent.click(await dialog.findByRole("button", { name: "检查授权结果" }))
  await dialog.findByText(message)
  expect(dialog.queryByText(/自动重试|等待授权/)).toBeNull()
  expect(dialog.getByRole("button", { name: "获取授权码" })).toBeDefined()
})
it("额度状态已有完整说明时保留区块名称，不重复标题", () => {
  const account = {
    ...connections.officialAccounts[0]!,
    quota: { status: "unsupported" as const },
  }
  mount({ ...connections, officialAccounts: [account] })
  const quota = within(screen.getByRole("region", { name: "额度" }))
  expect(quota.queryByText("额度")).toBeNull()
  expect(quota.getByText("当前账号暂不支持额度查询")).toBeDefined()
})
it("切换使用绑定当时的目标账号和当前连接", async () => {
  const target = connections.officialAccounts.find((a) => !a.active)!
  const current = connections.officialAccounts.find((a) => a.active)!
  mount(connections, target.id)
  callMock.mockRejectedValueOnce(Error("对象已变化"))
  fireEvent.click(screen.getByRole("button", { name: "切换使用" }))
  await waitFor(() => expect(onRefresh).toHaveBeenCalled())
  expect(callMock).toHaveBeenCalledWith("connections_activate_account", {
    id: target.id,
    confirmation: {
      active: expect.objectContaining({ id: current.id }),
      targets: [
        expect.objectContaining({ id: target.id, accountId: target.accountId }),
      ],
    },
  })
})
it("授权页面打不开保留备用入口，轮询重试和最终过期不会叠加等待中", async () => {
  callMock
    .mockResolvedValueOnce(authorization)
    .mockRejectedValueOnce(Error("页面打不开"))
    .mockRejectedValueOnce(Error("断网"))
    .mockResolvedValueOnce({ status: "expired" })
  mount()
  const dialog = await open("OpenAI 授权")
  fireEvent.click(dialog.getByRole("button", { name: "获取授权码" }))
  fireEvent.click(
    await dialog.findByRole("button", { name: "前往 OpenAI 输入授权码" })
  )
  await dialog.findByText(/example.test\/device/)
  fireEvent.click(dialog.getByRole("button", { name: "检查授权结果" }))
  await dialog.findByText(/自动重试/)
  expect(dialog.queryByText("等待授权")).toBeNull()
  fireEvent.click(dialog.getByRole("button", { name: "检查授权结果" }))
  await dialog.findByText(/已过期/)
  expect(dialog.queryByText(/自动重试/)).toBeNull()
  expect(dialog.getByRole("button", { name: "获取授权码" })).toBeDefined()
})
it("重置卡刷新失败保留上次结果，禁止使用旧卡并提供重试", async () => {
  const account = {
    ...connections.officialAccounts[0]!,
    id: "stale-credit",
    quota: { status: "success" as const, fetchedAt: 1 },
  }
  const data = {
    accountId: account.id,
    summary: { availableCount: 3, detailsStatus: "partial" },
    credits: [
      {
        id: "test-credit",
        title: "测试卡",
        description: "测试卡。",
        status: "available",
      },
    ],
  }
  const props = {
    account,
    open: true,
    onOpenChange: vi.fn(),
    onChanged: vi.fn(),
  }
  callMock
    .mockResolvedValueOnce(data)
    .mockRejectedValueOnce(Error("离线"))
    .mockResolvedValueOnce(data)
  const view = render(<ResetCreditsDialog {...props} />)
  expect(await screen.findByText("可用 3 张 · 仅显示部分卡片")).toBeDefined()
  expect(screen.queryByText("测试卡。")).toBeNull()
  expect(screen.getByText("到期时间未知")).toBeDefined()
  fireEvent.click(screen.getByRole("button", { name: "使用" }))
  await screen.findByText("确认使用重置卡？")
  view.rerender(
    <ResetCreditsDialog
      {...props}
      account={{ ...account, quota: { ...account.quota, fetchedAt: 2 } }}
    />
  )
  await screen.findByText("读取失败，显示上次结果")
  expect(screen.queryByRole("alertdialog")).toBeNull()
  expect(
    (screen.getByRole("button", { name: "使用" }) as HTMLButtonElement).disabled
  ).toBe(true)
  fireEvent.click(screen.getByRole("button", { name: "重试" }))
  await waitFor(() =>
    expect(
      (screen.getByRole("button", { name: "使用" }) as HTMLButtonElement)
        .disabled
    ).toBe(false)
  )
  expect(callMock).toHaveBeenCalledTimes(3)
})
it.each(["already_redeemed", "reset", "unknown"])(
  "重置结果 %s 不能掩盖刷新失败或允许重复消费",
  async (outcome) => {
    const account = {
      ...connections.officialAccounts[0]!,
      id: "use-" + outcome,
    }
    const details = {
      accountId: account.id,
      summary: { detailsStatus: "complete" },
      credits: [{ id: "single", status: "available", title: "一次性卡" }],
    }
    callMock
      .mockResolvedValueOnce(details)
      .mockResolvedValueOnce({ outcome, details, refreshError: "额度刷新失败" })
    const props = {
      account,
      open: true,
      onOpenChange: vi.fn(),
      onChanged: vi.fn(),
    }
    const view = render(<ResetCreditsDialog {...props} />)
    fireEvent.click(await screen.findByRole("button", { name: "使用" }))
    const confirm = await screen.findByRole("button", { name: "确认使用" })
    fireEvent.click(confirm)
    fireEvent.click(confirm)
    const notice = await screen.findByText(/额度刷新失败/)
    expect(notice.textContent).toContain(
      outcome === "already_redeemed"
        ? "该卡已使用"
        : outcome === "reset"
          ? "额度已重置"
          : "使用结果待确认"
    )
    expect(notice.textContent).not.toContain("已刷新")
    expect(callMock).toHaveBeenCalledTimes(2)
    expect(
      (screen.getByRole("button", { name: "使用" }) as HTMLButtonElement)
        .disabled
    ).toBe(true)
    if (outcome === "unknown") {
      view.unmount()
      render(<ResetCreditsDialog {...props} />)
      expect(
        (
          (await screen.findByRole("button", {
            name: "使用",
          })) as HTMLButtonElement
        ).disabled
      ).toBe(true)
    }
  }
)
it.each(["expired", "redeemed"])(
  "确认时的重置卡状态 %s 不能复用旧的可用状态",
  async (mode) => {
    const account = { ...connections.officialAccounts[0]!, id: "state-" + mode }
    const now = Date.now()
    const card = {
      id: "only",
      title: "一次性",
      status: "available",
      expiresAt: Math.ceil(now / 1000) + 120,
    }
    const details = {
      accountId: account.id,
      summary: { detailsStatus: "complete" },
      credits: [card],
    }
    callMock.mockResolvedValueOnce(details)
    if (mode === "redeemed")
      callMock.mockResolvedValueOnce({
        outcome: "unknown",
        details: { ...details, credits: [{ ...card, status: "redeemed" }] },
      })
    render(
      <ResetCreditsDialog
        account={account}
        open
        onOpenChange={vi.fn()}
        onChanged={vi.fn()}
      />
    )
    fireEvent.click(await screen.findByRole("button", { name: "使用" }))
    const confirm = await screen.findByRole("button", { name: "确认使用" })
    if (mode === "expired") vi.spyOn(Date, "now").mockReturnValue(now + 130000)
    fireEvent.click(confirm)
    await screen.findByText(
      mode === "expired" ? /已过期，未提交/ : /使用结果待确认/
    )
    expect(
      screen.getByText(mode === "expired" ? "已过期" : "已使用")
    ).toBeDefined()
    expect(screen.queryByRole("alertdialog")).toBeNull()
    expect(
      (screen.getByRole("button", { name: "使用" }) as HTMLButtonElement)
        .disabled
    ).toBe(true)
    expect(callMock).toHaveBeenCalledTimes(mode === "expired" ? 1 : 2)
  }
)
it("已使用后详情刷新失败时只重读卡片，不再消费", async () => {
  const account = { ...connections.officialAccounts[0]!, id: "retry-used" }
  const details = {
    accountId: account.id,
    summary: { detailsStatus: "complete" },
    credits: [{ id: "single", status: "available", title: "单次" }],
  }
  callMock
    .mockResolvedValueOnce(details)
    .mockResolvedValueOnce({
      outcome: "reset",
      details: {
        accountId: account.id,
        summary: { detailsStatus: "unknown" },
        credits: [],
      },
      refreshError: "卡片刷新失败",
    })
    .mockResolvedValueOnce(details)
  render(
    <ResetCreditsDialog
      account={account}
      open
      onOpenChange={vi.fn()}
      onChanged={vi.fn()}
    />
  )
  fireEvent.click(await screen.findByRole("button", { name: "使用" }))
  fireEvent.click(await screen.findByRole("button", { name: "确认使用" }))
  await screen.findByText("额度已重置。")
  await screen.findByText("读取失败，显示上次结果")
  fireEvent.click(screen.getByRole("button", { name: "重试" }))
  await waitFor(() =>
    expect(screen.queryByText("读取失败，显示上次结果")).toBeNull()
  )
  expect(
    ((await screen.findByRole("button", { name: "使用" })) as HTMLButtonElement)
      .disabled
  ).toBe(true)
  expect(callMock.mock.calls.map((c) => c[0])).toEqual([
    "connections_get_reset_credits",
    "connections_consume_reset_credit",
    "connections_get_reset_credits",
  ])
})
describe("连接添加入口", () => {
  it("首次导入部分成功后保留剩余草稿和账号信息，只重试未保存的项", async () => {
    HTMLElement.prototype.scrollTo ??= () => {}
    const saved = connections.officialAccounts[0]!
    const remaining = [{ refresh_token: "pending", account_id: "second" }]
    const message = "第 2 项需要重试"
    let attempts = 0
    callMock.mockImplementation(async (command, args) => {
      if (command === "connections_list")
        return {
          ...connections,
          providers: [],
          officialAccounts: attempts ? [saved] : [],
        }
      if (command === "connections_import_cookie") {
        attempts++
        return {
          accounts: [saved],
          savedCount: 1,
          detectedFormats: [],
          partial: attempts === 1 ? { message, retryFrom: 1 } : undefined,
        }
      }
      return mockCall(command, args)
    })
    render(<App />)
    fireEvent.click(screen.getByRole("button", { name: "连接" }))
    await screen.findByText("还没有连接", {}, { timeout: 3500 })
    const dialog = await open("导入 Cookie")
    fireEvent.change(dialog.getByLabelText("显示名称（可选）"), {
      target: { value: "团队" },
    })
    fireEvent.input(dialog.getByLabelText("Cookie 登录数据"), {
      target: {
        value: JSON.stringify([
          { refresh_token: "saved", account_id: "first" },
          ...remaining,
        ]),
      },
    })
    fireEvent.click(dialog.getByRole("button", { name: "导入 Cookie 数据" }))
    await screen.findByText(message)
    expect(screen.getByText("导入未完成")).toBeDefined()
    expect(
      (screen.getByLabelText("Cookie 登录数据") as HTMLTextAreaElement).value
    ).toBe(JSON.stringify(remaining))
    fireEvent.click(screen.getByRole("button", { name: "导入 Cookie 数据" }))
    await waitFor(() => expect(attempts).toBe(2))
    expect(callMock).toHaveBeenCalledWith("connections_import_cookie", {
      name: "团队",
      nameOffset: 1,
      accountId: undefined,
      content: JSON.stringify(remaining),
    })
    await waitFor(() =>
      expect(screen.queryByRole("dialog", { name: "添加连接" })).toBeNull()
    )
  })

  it.each([
    { flow: "OpenAI 授权", entry: "OpenAI 授权", includesExisting: false },
    { flow: "导入 Cookie", entry: "导入 Cookie", includesExisting: false },
    {
      flow: "混合导入新旧 Cookie 账号",
      entry: "导入 Cookie",
      includesExisting: true,
    },
  ])(
    "$flow 保存新账号后，列表延迟刷新仍选中该账号",
    async ({ entry, includesExisting }) => {
      HTMLElement.prototype.scrollTo ??= () => {}
      const dashboard = await mockCall("dashboard_get", undefined)
      const account = {
        ...connections.officialAccounts[0]!,
        id: "new-account",
        name: "新保存的账号",
        remark: "",
        active: false,
      }
      const saved = includesExisting
        ? [connections.officialAccounts[0]!, account]
        : [account]
      const finishReads: Array<(result: ProviderOverview) => void> = []
      const readConnections = vi
        .fn()
        .mockResolvedValueOnce(connections)
        .mockImplementation(
          () =>
            new Promise<ProviderOverview>((resolve) =>
              finishReads.push(resolve)
            )
        )
      callMock.mockImplementation((command, args) => {
        if (command === "dashboard_get") return Promise.resolve(dashboard)
        if (command === "connections_list") return readConnections()
        if (command === "connections_login_start") {
          return Promise.resolve(authorization)
        }
        if (command === "connections_login_poll") {
          return Promise.resolve({ status: "complete", account })
        }
        if (command === "connections_import_cookie") {
          return Promise.resolve({
            accounts: saved,
            savedCount: saved.length,
            detectedFormats: [],
          })
        }
        return mockCall(command, args)
      })

      render(<App />)
      fireEvent.click(screen.getByRole("button", { name: "连接" }))
      await screen.findByText(entry)
      fireEvent.click(screen.getByRole("button", { name: "刷新当前页面" }))
      expect(readConnections).toHaveBeenCalledTimes(2)
      const dialog = await open(entry)
      if (entry === "OpenAI 授权") {
        await act(async () => {
          fireEvent.click(dialog.getByRole("button", { name: "获取授权码" }))
        })
        fireEvent.click(dialog.getByRole("button", { name: "检查授权结果" }))
      } else {
        fireEvent.input(dialog.getByLabelText("Cookie 登录数据"), {
          target: {
            value: includesExisting
              ? JSON.stringify([
                  { access_token: "existing" },
                  { access_token: "new" },
                ])
              : "test-token",
          },
        })
        fireEvent.click(
          dialog.getByRole("button", { name: "导入 Cookie 数据" })
        )
      }

      await waitFor(() =>
        expect(screen.queryByRole("dialog", { name: "添加连接" })).toBeNull()
      )
      const details = within(screen.getByRole("main"))
      expect(details.getByTitle(account.name)).toBeDefined()
      expect(readConnections).toHaveBeenCalledTimes(3)
      await act(async () => finishReads[0]!(connections))
      expect(details.getByTitle(account.name)).toBeDefined()
      expect(details.queryByText("当前连接")).toBeNull()
      expect(details.getByText("非当前连接")).toBeDefined()
      expect(
        screen.getByRole("button", { name: `切换或管理连接：${account.name}` })
      ).toBeDefined()
      const refreshed = { ...account, name: "刷新后的新账号" }
      await act(async () => {
        finishReads[1]!({
          ...connections,
          officialAccounts: [...connections.officialAccounts, refreshed],
        })
      })
      expect(await details.findByTitle(refreshed.name)).toBeDefined()
      expect(
        screen.getByRole("button", {
          name: `切换或管理连接：${refreshed.name}`,
        })
      ).toBeDefined()
    }
  )

  it.each(["OpenAI 授权", "导入 Cookie", "添加 API 服务"])(
    "%s 直接打开对应方式，可在弹窗标题中切换",
    async (label) => {
      mount()
      const dialog = await open(label)
      const mode = dialog.getByRole("combobox", { name: "连接方式" })
      expect(mode.textContent).toContain(label)
      fireEvent.click(mode)
      expect(screen.getAllByRole("option")).toHaveLength(3)
      expect(
        screen
          .getByRole("option", { name: label })
          .getAttribute("aria-selected")
      ).toBe("true")
    }
  )

  it("空状态也使用三个快捷入口", async () => {
    mount({ providers: [], officialAccounts: [] })
    expect(screen.getByText("还没有连接")).toBeDefined()
    const dialog = await open("添加 API 服务")
    expect(dialog.getByLabelText("API Key")).toBeDefined()
  })

  it("切换连接方式保留草稿，关闭后清理所有新建输入", async () => {
    mount()
    let dialog = await open("导入 Cookie")
    fireEvent.change(dialog.getByLabelText("显示名称（可选）"), {
      target: { value: "Cookie 草稿" },
    })
    fireEvent.input(dialog.getByLabelText("Cookie 登录数据"), {
      target: { value: "test-token" },
    })
    changeMode(dialog, "添加 API 服务")
    fireEvent.change(dialog.getByLabelText("名称"), {
      target: { value: "API 草稿" },
    })
    fireEvent.change(dialog.getByLabelText("API Key"), {
      target: { value: "test-key" },
    })
    fireEvent.change(dialog.getByLabelText("上下文窗口（token，可选）"), {
      target: { value: "12345" },
    })
    changeMode(dialog, "导入 Cookie")
    expect(
      (dialog.getByLabelText("Cookie 登录数据") as HTMLTextAreaElement).value
    ).toBe("test-token")
    changeMode(dialog, "添加 API 服务")
    expect((dialog.getByLabelText("名称") as HTMLInputElement).value).toBe(
      "API 草稿"
    )
    expect(
      (dialog.getByLabelText("上下文窗口（token，可选）") as HTMLInputElement)
        .value
    ).toBe("12345")
    fireEvent.click(dialog.getByRole("button", { name: "取消" }))
    expect(screen.queryByRole("dialog", { name: "添加连接" })).toBeNull()
    dialog = await open("添加 API 服务")
    expect((dialog.getByLabelText("名称") as HTMLInputElement).value).toBe("")
    expect((dialog.getByLabelText("API Key") as HTMLInputElement).value).toBe(
      ""
    )
    changeMode(dialog, "导入 Cookie")
    expect(
      (dialog.getByLabelText("Cookie 登录数据") as HTMLTextAreaElement).value
    ).toBe("")
    expect(
      (dialog.getByLabelText("显示名称（可选）") as HTMLInputElement).value
    ).toBe("")
  })

  it("删除唯一自定义模型后再次添加不会沿用不可见的旧筛选", async () => {
    mount()
    const dialog = await open("添加 API 服务")
    const custom = dialog.getByLabelText("自定义模型 ID")
    fireEvent.change(custom, { target: { value: "custom-first" } })
    fireEvent.click(dialog.getByRole("button", { name: "添加" }))
    fireEvent.change(dialog.getByLabelText("搜索模型"), {
      target: { value: "first" },
    })
    fireEvent.click(
      dialog.getByRole("button", { name: "移除自定义模型 custom-first" })
    )
    expect(dialog.queryByLabelText("搜索模型")).toBeNull()
    fireEvent.change(custom, { target: { value: "custom-next" } })
    fireEvent.click(dialog.getByRole("button", { name: "添加" }))
    expect(dialog.getByText("custom-next")).toBeDefined()
    expect((dialog.getByLabelText("搜索模型") as HTMLInputElement).value).toBe(
      ""
    )
  })

  it("同一账号的邮箱和重新登录要求各显示一次", () => {
    const account = connections.officialAccounts[0]!
    const email = "fixture@example.test"
    mount({
      providers: [],
      officialAccounts: [
        {
          ...account,
          remark: "",
          name: email,
          email,
          credentialRefresh: {
            ...account.credentialRefresh,
            status: "reauthentication_required",
            verification: "invalid",
          },
        },
      ],
    })
    expect(screen.getAllByText(email)).toHaveLength(1)
    expect(screen.getAllByText(/需要重新登录/)).toHaveLength(1)
  })

  it("保存期间禁用切换和关闭，连续点击只保存一次", async () => {
    let finish!: (value: unknown) => void
    callMock.mockImplementation((command, args) =>
      command === "connections_save_provider"
        ? new Promise((resolve) => {
            finish = resolve
          })
        : mockCall(command, args)
    )
    mount()
    const dialog = await open("添加 API 服务")
    fireEvent.change(dialog.getByLabelText("名称"), {
      target: { value: "测试服务" },
    })
    const save = dialog.getByRole("button", { name: "保存" })
    fireEvent.click(save)
    fireEvent.click(save)
    expect(
      callMock.mock.calls.filter(
        ([command]) => command === "connections_save_provider"
      )
    ).toHaveLength(1)
    const mode = dialog.getByRole("combobox", { name: "连接方式" })
    expect(mode.matches(":disabled, [aria-disabled='true']")).toBe(true)
    fireEvent.click(mode)
    expect(screen.queryByRole("listbox")).toBeNull()
    expect(
      (dialog.getByRole("button", { name: "取消" }) as HTMLButtonElement)
        .disabled
    ).toBe(true)
    expect(dialog.queryByRole("button", { name: "关闭" })).toBeNull()
    fireEvent.keyDown(screen.getByRole("dialog", { name: "添加连接" }), {
      key: "Escape",
    })
    expect(screen.getByRole("dialog", { name: "添加连接" })).toBeDefined()
    await act(async () => {
      finish({ ...connections.providers[0], name: "测试服务" })
    })
    expect(screen.queryByRole("dialog", { name: "添加连接" })).toBeNull()
    expect(onRefresh).toHaveBeenCalledTimes(1)
    expect(onAccountsSaved).not.toHaveBeenCalled()
  })

  it("保存失败保留输入并恢复交互", async () => {
    callMock.mockRejectedValueOnce(new Error("保存失败测试"))
    mount()
    const dialog = await open("添加 API 服务")
    fireEvent.change(dialog.getByLabelText("名称"), {
      target: { value: "保留草稿" },
    })
    await act(async () => {
      fireEvent.click(dialog.getByRole("button", { name: "保存" }))
    })
    expect((dialog.getByLabelText("名称") as HTMLInputElement).value).toBe(
      "保留草稿"
    )
    expect(
      (dialog.getByRole("button", { name: "保存" }) as HTMLButtonElement)
        .disabled
    ).toBe(false)
    expect(onRefresh).not.toHaveBeenCalled()
  })

  it("Cookie 导入成功后关闭弹窗并刷新账号", async () => {
    mount()
    const dialog = await open("导入 Cookie")
    fireEvent.input(dialog.getByLabelText("Cookie 登录数据"), {
      target: { value: "test-token" },
    })
    await act(async () => {
      fireEvent.click(dialog.getByRole("button", { name: "导入 Cookie 数据" }))
    })
    expect(
      callMock.mock.calls.filter(
        ([command]) => command === "connections_import_cookie"
      )
    ).toHaveLength(1)
    await waitFor(() => expect(onRefresh).toHaveBeenCalledTimes(1))
    expect(screen.queryByRole("dialog", { name: "添加连接" })).toBeNull()
    expect(onAccountsSaved).toHaveBeenCalledTimes(1)
  })

  it("切离官方授权清理授权状态并停止轮询", async () => {
    callMock.mockImplementation((command, args) => {
      if (command === "connections_login_start")
        return Promise.resolve(authorization)
      if (command === "connections_login_poll")
        return Promise.resolve({ status: "pending" })
      return mockCall(command, args)
    })
    mount()
    const dialog = await open("OpenAI 授权")
    vi.useFakeTimers()
    await act(async () => {
      fireEvent.click(dialog.getByRole("button", { name: "获取授权码" }))
    })
    expect(dialog.getByText("TEST-CODE")).toBeDefined()
    changeMode(dialog, "添加 API 服务")
    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_000)
    })
    expect(dialog.queryByText("TEST-CODE")).toBeNull()
    expect(
      callMock.mock.calls.filter(
        ([command]) => command === "connections_login_poll"
      )
    ).toHaveLength(0)
    changeMode(dialog, "OpenAI 授权")
    expect(dialog.queryByText("TEST-CODE")).toBeNull()
    expect(dialog.getByRole("button", { name: "获取授权码" })).toBeDefined()
  })

  it("官方授权成功后关闭弹窗并选中保存的账号", async () => {
    const account = connections.officialAccounts[0]!
    callMock.mockImplementation((command, args) => {
      if (command === "connections_login_start")
        return Promise.resolve(authorization)
      if (command === "connections_login_poll")
        return Promise.resolve({ status: "complete", account })
      return mockCall(command, args)
    })
    mount()
    const dialog = await open("OpenAI 授权")
    await act(async () => {
      fireEvent.click(dialog.getByRole("button", { name: "获取授权码" }))
    })
    await act(async () => {
      fireEvent.click(dialog.getByRole("button", { name: "检查授权结果" }))
    })
    expect(screen.queryByRole("dialog", { name: "添加连接" })).toBeNull()
    expect(onAccountsSaved).toHaveBeenCalledWith([account])
    expect(onRefresh).toHaveBeenCalledTimes(1)
  })

  it("部分导入立即显示已保存账号，重试仅提交可编辑的剩余凭据", async () => {
    const saved = connections.officialAccounts[0]!
    const message = "前 2 项已保存，请核对剩余凭据后重试。"
    callMock.mockResolvedValueOnce({
      accounts: [saved],
      savedCount: 2,
      detectedFormats: [],
      partial: { message, retryFrom: 2 },
    })
    mount()
    const dialog = await open("导入 Cookie")
    const field = dialog.getByLabelText(
      "Cookie 登录数据"
    ) as HTMLTextAreaElement
    const wrapped = {
      label: "export",
      accounts: [{ refresh_token: "rotated" }, { refresh_token: "failed" }],
    }
    fireEvent.change(dialog.getByLabelText("显示名称（可选）"), {
      target: { value: "团队" },
    })
    fireEvent.input(field, {
      target: { value: JSON.stringify([[{ access_token: "saved" }], wrapped]) },
    })
    const submit = dialog.getByRole("button", { name: "导入 Cookie 数据" })
    await act(async () => {
      fireEvent.click(submit)
    })
    expect(dialog.getByText(message)).toBeDefined()
    expect(onAccountsSaved).toHaveBeenCalledWith([saved])
    expect(onRefresh).toHaveBeenCalledTimes(1)
    expect(JSON.parse(field.value)).toEqual([
      { label: "export", accounts: [{ refresh_token: "failed" }] },
    ])
    const corrected = field.value.replace("failed", "corrected")
    fireEvent.input(field, {
      target: { value: corrected },
      inputType: "insertFromPaste",
      data: "corrected",
    })
    callMock.mockResolvedValueOnce({ accounts: [saved], detectedFormats: [] })
    await act(async () => {
      fireEvent.click(submit)
    })
    expect(callMock).toHaveBeenLastCalledWith(
      "connections_import_cookie",
      expect.objectContaining({
        name: "团队",
        nameOffset: 2,
        content: corrected,
      })
    )
    expect(
      callMock.mock.calls
        .filter(([command]) => command === "connections_import_cookie")
        .map(([, args]) => args.content)
    ).toEqual([
      JSON.stringify([[{ access_token: "saved" }], wrapped]),
      corrected,
    ])
    expect(screen.queryByRole("dialog", { name: "添加连接" })).toBeNull()
  })

  it.each([
    {
      scenario: "用键盘全选粘贴单个新账号",
      source: "native paste",
      content: "rt-new-account",
    },
    {
      scenario: "用编辑菜单全选粘贴一批新账号",
      source: "menu paste",
      content:
        '[\r\n{"refresh_token":"rt-new-1"},\r\n{"refresh_token":"rt-new-2"}\r\n]',
    },
    {
      scenario: "部分导入清空草稿后输入新账号",
      source: "typing",
      content: "rt-new-account",
    },
  ])("$scenario时从头编号", async ({ source, content }) => {
    const saved = connections.officialAccounts[0]!
    const retryFrom = source === "typing" ? 2 : 1
    callMock.mockResolvedValueOnce({
      accounts: [saved],
      savedCount: 1,
      detectedFormats: [],
      partial: { message: "本批次导入未完成。", retryFrom },
    })
    mount()
    const dialog = await open("导入 Cookie")
    const field = dialog.getByLabelText(
      "Cookie 登录数据"
    ) as HTMLTextAreaElement
    fireEvent.change(dialog.getByLabelText("显示名称（可选）"), {
      target: { value: "团队" },
    })
    fireEvent.input(field, {
      target: {
        value: '[{"access_token":"at-saved"},{"refresh_token":"rt-previous"}]',
      },
    })
    const submit = dialog.getByRole("button", { name: "导入 Cookie 数据" })
    await act(async () => {
      fireEvent.click(submit)
    })
    expect(field.value).toBe(
      retryFrom === 2 ? "" : '[{"refresh_token":"rt-previous"}]'
    )

    field.select()
    if (source === "native paste") {
      fireEvent.paste(field, { clipboardData: { getData: () => content } })
    }
    fireEvent.input(field, {
      target: { value: content },
      inputType: source === "typing" ? "insertText" : "insertFromPaste",
      data: source === "native paste" ? null : content,
    })
    callMock.mockResolvedValueOnce({ accounts: [saved], detectedFormats: [] })
    await act(async () => {
      fireEvent.click(submit)
    })
    expect(callMock).toHaveBeenLastCalledWith("connections_import_cookie", {
      name: "团队",
      accountId: undefined,
      content: content.replace(/\r\n/g, "\n"),
    })
  })

  it("单项导入失败重试时保留手填的 Account ID", async () => {
    callMock.mockResolvedValueOnce({
      accounts: [],
      savedCount: 0,
      detectedFormats: [],
      partial: { message: "单项重试", retryFrom: 0 },
    })
    mount()
    const dialog = await open("导入 Cookie")
    const accountId = dialog.getByLabelText(
      "ChatGPT Account ID（可选）"
    ) as HTMLInputElement
    fireEvent.change(accountId, { target: { value: "fixture-id" } })
    fireEvent.input(dialog.getByLabelText("Cookie 登录数据"), {
      target: { value: "rt-fixture" },
    })
    const submit = dialog.getByRole("button", { name: "导入 Cookie 数据" })
    fireEvent.click(submit)
    await screen.findByText("单项重试")
    expect(accountId.value).toBe("fixture-id")
    callMock.mockResolvedValueOnce({
      accounts: [connections.officialAccounts[0]!],
      savedCount: 1,
      detectedFormats: [],
    })
    await act(async () => {
      fireEvent.click(submit)
    })
    expect(callMock).toHaveBeenLastCalledWith(
      "connections_import_cookie",
      expect.objectContaining({
        accountId: "fixture-id",
        content: "rt-fixture",
      })
    )
    expect(callMock.mock.calls.at(-1)?.[1].nameOffset).toBeUndefined()
  })

  it("Cookie 导入失败显示错误并保留原始草稿", async () => {
    callMock.mockRejectedValueOnce(new Error("Cookie 验证失败测试"))
    mount()
    const dialog = await open("导入 Cookie")
    fireEvent.input(dialog.getByLabelText("Cookie 登录数据"), {
      target: { value: "test-token" },
    })
    await act(async () => {
      fireEvent.click(dialog.getByRole("button", { name: "导入 Cookie 数据" }))
    })
    expect(dialog.getByText("Cookie 验证失败测试")).toBeDefined()
    expect(
      (dialog.getByLabelText("Cookie 登录数据") as HTMLTextAreaElement).value
    ).toBe("test-token")
    expect(onRefresh).not.toHaveBeenCalled()
  })

  it("现有 API 编辑入口保留共享表单", async () => {
    const provider = connections.providers[0]!
    mount(connections, provider.id)
    fireEvent.click(screen.getByRole("button", { name: "编辑 API 服务" }))
    const dialog = within(
      await screen.findByRole("dialog", { name: "编辑 API 服务" })
    )
    expect((dialog.getByLabelText("名称") as HTMLInputElement).value).toBe(
      provider.name
    )
    expect(dialog.getByLabelText("上下文窗口（token，可选）")).toBeDefined()
    expect(dialog.getByRole("button", { name: "保存" })).toBeDefined()
  })

  it("更换服务地址后要求新密钥，同源路径仍可保留旧密钥", async () => {
    const provider = {
      ...connections.providers[0]!,
      baseUrl: "https://one.test/v1",
      headers: { "x-tenant": "" },
      apiKey: "",
      hasApiKey: true,
    }
    mount({ ...connections, providers: [provider] }, provider.id)
    fireEvent.click(screen.getByRole("button", { name: "编辑 API 服务" }))
    const dialog = within(
      await screen.findByRole("dialog", { name: "编辑 API 服务" })
    )
    const url = dialog.getByLabelText("Base URL")
    const key = dialog.getByLabelText("API Key") as HTMLInputElement
    const save = dialog.getByRole("button", {
      name: "保存",
    }) as HTMLButtonElement
    fireEvent.change(url, { target: { value: "https://one.test:443/v2" } })
    expect(save.disabled).toBe(false)
    expect(dialog.queryByText("保存后会移除旧地址的自定义请求头。")).toBeNull()
    fireEvent.change(url, { target: { value: "https://two.test/v1" } })
    expect(save.disabled).toBe(true)
    expect(dialog.getByText("保存后会移除旧地址的自定义请求头。")).toBeDefined()
    expect(key.placeholder).toBe("填写新地址的 API Key")
    fireEvent.change(key, { target: { value: "fixture-key" } })
    expect(save.disabled).toBe(false)
  })
})
