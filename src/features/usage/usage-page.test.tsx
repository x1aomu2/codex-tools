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
import { afterEach, beforeEach, expect, it, vi } from "vitest"

import { mockCall } from "@/lib/ipc-mock"
import { toast } from "@/components/ui/toast"
import { formatUsd } from "@/lib/format"
import type { PricingRule, SubscriptionUsageRow, UsageOverview } from "@/types"
import { UsagePage } from "./usage-page"
import { usageCostSummary, usagePriceCoverage } from "./pricing"

const callMock = vi.hoisted(() => vi.fn())
vi.mock("@/lib/ipc", () => ({ call: callMock }))

const rule: PricingRule = {
  id: "delete-test",
  version: 1,
  active: true,
  scopeKind: "global_model",
  modelPattern: "test-model",
  matchKind: "exact",
  billingMode: "unpriced",
  cacheWriteIncludedInInput: true,
  effectiveFromMs: 0,
  createdAtMs: 0,
  updatedAtMs: 0,
}

const cachedCatalog = {
  status: "cached",
  sourceUrl: "",
  modelCount: 0,
  models: [],
  rates: [],
  contentSha256: "same",
  usageRepriced: false,
}

// A delayed background sync can otherwise be shared with another test's page.
const mockUsage: typeof mockCall = (command, args) => {
  if (
    command === "usage_get_official_pricing" ||
    command === "usage_refresh_official_pricing"
  )
    return Promise.resolve(cachedCatalog)
  return mockCall(command, args)
}

beforeEach(() => {
  callMock.mockReset()
  callMock.mockImplementation((command, args) =>
    command === "usage_list_pricing_rules"
      ? Promise.resolve([rule])
      : mockUsage(command, args)
  )
})
afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
})
it.each(["delete", "reprice", "overview"])(
  "价格删除的 %s 阶段失败只反馈真实完成阶段",
  async (stage) => {
    const original = callMock.getMockImplementation()!
    const spy = vi.spyOn(toast, "add").mockReturnValue("")
    let retired = false
    callMock.mockImplementation(async (k, a) => {
      if (k === "usage_delete_pricing_rule") {
        if (stage === "delete") throw Error("冲突")
        retired = true
        return
      }
      if (k === "usage_reprice" && stage === "reprice") throw Error("重算中断")
      if (k === "usage_get_overview" && retired) throw Error("读取中断")
      return original(k, a)
    })
    render(
      <UsagePage
        refreshRevision={0}
        period={7}
        groupBy="model"
        providers={[]}
        onRefresh={vi.fn()}
      />
    )
    fireEvent.click(await screen.findByRole("tab", { name: "价格规则" }))
    fireEvent.click(
      await screen.findByRole("button", { name: /删除规则：test-model/ })
    )
    fireEvent.click(screen.getByRole("button", { name: "删除并重算" }))
    if (stage === "overview") {
      await screen.findByText("规则已删除并重新计价，费用概览刷新失败")
      expect(spy).not.toHaveBeenCalled()
    } else
      await waitFor(() =>
        expect(spy).toHaveBeenCalledWith(
          expect.objectContaining({
            title:
              stage === "delete"
                ? "价格规则删除失败"
                : "规则已删除，重新计价失败",
          })
        )
      )
    expect(
      callMock.mock.calls.filter(([k]) => k === "usage_reprice")
    ).toHaveLength(stage === "delete" ? 0 : 1)
    expect(
      callMock.mock.calls.filter(([k]) => k === "usage_delete_pricing_rule")
    ).toHaveLength(1)
  }
)
it("扫描警告与同步失败仅页内出现，保留上次时间，读取失败标示旧数据", async () => {
  const original = callMock.getMockImplementation()!
  let scans = 0
  const spy = vi.spyOn(toast, "add").mockReturnValue("")
  callMock.mockImplementation(async (k, a) => {
    if (k === "usage_get_official_pricing")
      return { ...cachedCatalog, fetchedAtMs: 1780000000000 }
    if (k === "usage_refresh_official_pricing")
      return { ...cachedCatalog, apiRefreshError: "暂时离线" }
    if (k === "usage_refresh") {
      if (scans++) throw Error("扫描出错")
      return {
        ...(await original("usage_get_overview", a)),
        warnings: [{ message: "模拟警告" }],
      }
    }
    return original(k, a)
  })
  render(
    <UsagePage
      refreshRevision={0}
      period={7}
      groupBy="model"
      providers={[]}
      onRefresh={vi.fn()}
    />
  )
  fireEvent.click(await screen.findByRole("button", { name: "扫描" }))
  expect(await screen.findAllByText("模拟警告")).toHaveLength(1)
  fireEvent.click(screen.getByRole("button", { name: "扫描" }))
  await screen.findByText("用量刷新失败，仍显示上次数据")
  fireEvent.click(screen.getByRole("tab", { name: "价格规则" }))
  await screen.findByText(/上次同步/)
  expect(screen.getAllByText(/暂时离线/)).toHaveLength(1)
  expect(spy).not.toHaveBeenCalled()
})
it.each([
  ["rejected", false],
  ["partial", false],
  ["rejected", true],
  ["partial", true],
] as const)(
  "手动同步后离开用量页，%s 失败仅反馈一次，返回用量页 %s",
  async (stage, returnToUsage) => {
    const original = callMock.getMockImplementation()!
    const spy = vi.spyOn(toast, "add").mockReturnValue("")
    let finish!: () => void
    const wait = new Promise<void>((resolve) => {
      finish = resolve
    })
    let syncs = 0
    callMock.mockImplementation(async (cmd, args) => {
      if (cmd === "usage_refresh_official_pricing" && ++syncs === 2) {
        await wait
        if (stage === "rejected") throw Error("价格离线")
        return { ...cachedCatalog, apiRefreshError: "价格离线" }
      }
      return original(cmd, args)
    })
    const usage = (
      <UsagePage
        refreshRevision={0}
        period={7}
        groupBy="model"
        providers={[]}
        onRefresh={vi.fn()}
      />
    )
    const page = render(usage)
    fireEvent.click(await screen.findByRole("tab", { name: "价格规则" }))
    const sync = await screen.findByRole("button", { name: "同步" })
    await waitFor(() =>
      expect((sync as HTMLButtonElement).disabled).toBe(false)
    )
    fireEvent.click(sync)
    page.unmount()
    try {
      if (returnToUsage) {
        render(usage)
        fireEvent.click(await screen.findByRole("tab", { name: "价格规则" }))
        const pending = await screen.findByText("同步")
        expect((pending.closest("button") as HTMLButtonElement).disabled).toBe(
          true
        )
      }
    } finally {
      await act(async () => finish())
    }
    expect(syncs).toBe(2)
    if (returnToUsage) {
      expect(await screen.findAllByText(/价格离线/)).toHaveLength(1)
      expect(spy).not.toHaveBeenCalled()
      return
    }
    expect(spy).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({
        title: "官方价格同步失败",
        description: "价格离线",
      })
    )
  }
)
it("删除成功后离开用量页也会收到重算失败的提示", async () => {
  const original = callMock.getMockImplementation()!
  const spy = vi.spyOn(toast, "add").mockReturnValue("")
  let fail!: () => void
  callMock.mockImplementation((cmd, args) => {
    if (cmd === "usage_delete_pricing_rule") return Promise.resolve()
    if (cmd === "usage_reprice")
      return new Promise((_, reject) => {
        fail = () => reject(new Error("重算中断"))
      })
    return original(cmd, args)
  })
  const page = render(
    <UsagePage
      refreshRevision={0}
      period={7}
      groupBy="model"
      providers={[]}
      onRefresh={vi.fn()}
    />
  )
  fireEvent.click(await screen.findByRole("tab", { name: "价格规则" }))
  fireEvent.click(
    await screen.findByRole("button", { name: /删除规则：test-model/ })
  )
  fireEvent.click(screen.getByRole("button", { name: "删除并重算" }))
  await screen.findByText("暂无自定义价格规则")
  page.unmount()
  await act(async () => fail())
  expect(spy).toHaveBeenCalledExactlyOnceWith(
    expect.objectContaining({
      title: "规则已删除，重新计价失败",
      description: "重算中断",
      type: "warning",
    })
  )
})
it("重算后读取概览成功不会抹掉刚刚失败的用量扫描", async () => {
  const original = callMock.getMockImplementation()!
  let pricing!: () => void, scan!: () => void
  const waiting = new Promise<void>((resolve) => {
    pricing = resolve
  })
  const scanning = new Promise<void>((resolve) => {
    scan = resolve
  })
  let reads = 0
  callMock.mockImplementation(async (cmd, args) => {
    if (cmd === "usage_refresh_official_pricing") {
      await waiting
      return { ...cachedCatalog, usageRepriced: true }
    }
    if (cmd === "usage_refresh") {
      await scanning
      throw Error("本次扫描中断")
    }
    if (cmd === "usage_get_overview") reads++
    return original(cmd, args)
  })
  render(
    <UsagePage
      refreshRevision={0}
      period={7}
      groupBy="model"
      providers={[]}
      onRefresh={vi.fn()}
    />
  )
  fireEvent.click(await screen.findByRole("button", { name: "扫描" }))
  await act(async () => pricing())
  await act(async () => scan())
  await waitFor(() => expect(reads).toBe(2))
  expect(screen.getByText("本次扫描中断")).toBeDefined()
})
it("删除提交后迟到的旧列表不可恢复已删除的规则", async () => {
  const original = callMock.getMockImplementation()!
  let finish!: () => void, flush!: () => void
  const deleting = new Promise<void>((resolve) => {
    finish = resolve
  })
  const reading = new Promise<void>((resolve) => {
    flush = resolve
  })
  let reads = 0
  callMock.mockImplementation(async (cmd, args) => {
    if (cmd === "usage_list_pricing_rules" && ++reads > 1) await reading
    if (cmd === "usage_delete_pricing_rule") return deleting
    if (cmd === "usage_reprice") return
    return original(cmd, args)
  })
  const props = {
    period: 7 as const,
    groupBy: "model" as const,
    providers: [],
    onRefresh: vi.fn(),
  }
  const page = render(<UsagePage refreshRevision={0} {...props} />)
  fireEvent.click(await screen.findByRole("tab", { name: "价格规则" }))
  fireEvent.click(
    await screen.findByRole("button", { name: /删除规则：test-model/ })
  )
  fireEvent.click(screen.getByRole("button", { name: "删除并重算" }))
  page.rerender(<UsagePage refreshRevision={1} {...props} />)
  await waitFor(() => expect(reads).toBe(2))
  await act(async () => finish())
  await screen.findByText("暂无自定义价格规则")
  await act(async () => flush())
  await waitFor(() => {
    expect(
      screen.queryByRole("button", { name: /删除规则：test-model/ })
    ).toBeNull()
    expect(
      (screen.getByRole("button", { name: "添加规则" }) as HTMLButtonElement)
        .disabled
    ).toBe(false)
  })
})
it("自定义时间在切换汇总方式和扫描时保持不变", async () => {
  const period = {
    startAtMs: new Date(2026, 0, 2, 9, 15).getTime(),
    endAtMs: new Date(2026, 0, 2, 10, 31).getTime(),
  }
  const props = {
    refreshRevision: 0,
    providers: [],
    onRefresh: vi.fn(),
    period,
  }
  const page = render(<UsagePage {...props} groupBy="model" />)
  expect(await screen.findByText(/09:15 – 10:30/)).toBeDefined()
  expect(callMock).toHaveBeenCalledWith("usage_get_overview", {
    query: { range: period, groupBy: "model" },
  })
  page.rerender(<UsagePage {...props} groupBy="account" />)
  const query = { range: period, groupBy: "account" }
  fireEvent.click(await screen.findByRole("button", { name: "扫描" }))
  expect(callMock).toHaveBeenCalledWith("usage_get_overview", { query })
  expect(callMock).toHaveBeenCalledWith("usage_refresh", { query })
  await screen.findByText("用量趋势")
})

const fast: SubscriptionUsageRow = {
  key: "fast",
  accountId: "work",
  localAccountId: "account-work",
  sourceName: "工作账号",
  model: "gpt-6.3-astra",
  requestedTier: "priority",
  actualTier: null,
  speed: "fast",
  planType: "plus",
  requests: 1,
  tokens: {
    inputTokens: 10_000,
    cachedInputTokens: 8_000,
    cacheWriteInputTokens: 0,
    outputTokens: 1_000,
    reasoningOutputTokens: 200,
    totalTokens: 11_000,
  },
  includedMultiplierTenths: 20,
  estimatedCostMicrousd: 150_000,
  partialCost: false,
  ruleVersion: "2026-12-12",
  status: "estimated",
}

it("没有确认的官方订阅行时保留原有费用视图，不从常规用量推断订阅", async () => {
  render(
    <UsagePage
      refreshRevision={0}
      period={7}
      groupBy="model"
      providers={[]}
      onRefresh={vi.fn()}
    />
  )
  expect(await screen.findByText("估算费用")).toBeDefined()
  expect(screen.queryByRole("tab", { name: "订阅速度" })).toBeNull()
})

async function renderUsage(
  subscriptions: SubscriptionUsageRow[],
  groupBy: "model" | "account" = "model",
  sourceKind: "official" | "provider" | "unattributed" = "official",
  outputSpeeds?: UsageOverview["rows"][number]["outputSpeeds"]
) {
  const sample = (await mockCall(
    "usage_get_overview",
    undefined
  )) as UsageOverview
  const row = {
    ...sample.rows[0]!,
    outputSpeeds,
    accountId: fast.accountId,
    sourceKind,
    model: groupBy === "model" ? fast.model : "多个模型",
    tokens: { ...fast.tokens, totalTokens: 22_000 },
    requests: 2,
    estimatedCostMicrousd: 275_000,
  }
  callMock.mockImplementation((command, args) =>
    command === "usage_get_overview"
      ? Promise.resolve({
          ...sample,
          rows: [row],
          subscriptionRows: subscriptions,
        })
      : mockUsage(command, args)
  )
  render(
    <UsagePage
      refreshRevision={0}
      period={7}
      groupBy={groupBy}
      providers={[]}
      onRefresh={vi.fn()}
    />
  )
  return screen.findByRole("button", {
    name: groupBy === "model" ? /gpt-6.3-astra/ : /工作账号/,
  })
}

it("明细和详情按普通、Fast、Ultrafast 展示各自的正文输出速度", async () => {
  const row = await renderUsage([fast], "model", "official", [
    {
      tier: "standard",
      tokens: 62,
      durationMs: 2000,
      samples: 1,
      confirmed: 1,
    },
    { tier: "fast", tokens: 280, durationMs: 4000, samples: 2, confirmed: 0 },
    {
      tier: "ultrafast",
      tokens: 103,
      durationMs: 800,
      samples: 2,
      confirmed: 1,
    },
    { tier: "unknown", tokens: 10, durationMs: 1000, samples: 1, confirmed: 0 },
  ])
  const rates = within(row).getByLabelText("正文输出速度")
  expect(rates.textContent).toContain("普通 31.0 token/s")
  expect(rates.textContent).toContain("Fast 70.0 token/s")
  expect(rates.textContent).toContain("Ultrafast 128.8 token/s")
  expect(rates.textContent).toContain("Fast 70.0 token/s · 按设置")
  expect(rates.textContent).toContain("Ultrafast 128.8 token/s · 部分按设置")
  expect(rates.textContent).not.toContain("普通 31.0 token/s · 按设置")
  expect(rates.textContent).toContain("档位未知 10.0 token/s")
  const reads = callMock.mock.calls.length
  fireEvent.click(row)
  const detail = within(await screen.findByRole("dialog"))
  const speed = within(detail.getByRole("region", { name: "正文输出速度" }))
  expect(speed.getByText("70.0 token/s")).toBeDefined()
  expect(speed.getByText("2 条 · 按设置")).toBeDefined()
  expect(speed.getByText("2 条 · 1 条按设置")).toBeDefined()
  expect(detail.getByText("套餐 2×")).toBeDefined()
  expect(callMock.mock.calls).toHaveLength(reads)
})

it("按账号聚合也显示第三方的实际计时，不套用官方套餐", async () => {
  const row = await renderUsage([], "account", "provider", [
    { tier: "flex", tokens: 75, durationMs: 2000, samples: 1, confirmed: 1 },
  ])
  expect(row.textContent).toContain("Flex 37.5 token/s")
  fireEvent.click(row)
  const detail = within(await screen.findByRole("dialog"))
  expect(detail.getByText("37.5 token/s")).toBeDefined()
  expect(detail.queryByText("官方账号用量")).toBeNull()
})

it("无有效计时时不把缺失速度展示为零或无穷大", async () => {
  const row = await renderUsage([], "model", "official", [
    { tier: "fast", tokens: 25, durationMs: 0, samples: 1, confirmed: 0 },
  ])
  expect(row.textContent).not.toContain("token/s")
  fireEvent.click(row)
  const detail = within(await screen.findByRole("dialog"))
  expect(detail.getByText("暂无有效计时")).toBeDefined()
  expect(detail.queryByText(/token\/s/)).toBeNull()
})

it("明细按模型合并，只在详情按档位列出官方参考价，不重复请求或显示积分", async () => {
  const standard: SubscriptionUsageRow = {
    ...fast,
    key: "standard",
    actualTier: "default",
    speed: "standard",
    includedMultiplierTenths: 10,
    estimatedCostMicrousd: 125_000,
  }
  const row = await renderUsage([
    fast,
    standard,
    { ...fast, key: "other", model: "other", speed: "flex" },
  ])
  expect(screen.getAllByRole("tab").map((tab) => tab.textContent)).toEqual([
    "明细",
    "缓存",
    "价格规则",
  ])
  expect(within(row).getByText("2 次请求")).toBeDefined()
  expect(within(row).getByText(formatUsd(275_000))).toBeDefined()
  expect(within(row).getByText(/Token/)).toBeDefined()
  expect(screen.queryByText(/积分|Fast|订阅速度|官方参考价/)).toBeNull()
  const reads = callMock.mock.calls.length
  fireEvent.click(row)
  const sheet = within(await screen.findByRole("dialog"))
  const speeds = within(sheet.getByRole("region", { name: "官方账号用量" }))
  expect(sheet.getByText("22,000 Token")).toBeDefined()
  expect(sheet.getByText(formatUsd(275_000))).toBeDefined()
  expect(speeds.getByText("Fast")).toBeDefined()
  expect(speeds.getByText("标准")).toBeDefined()
  expect(speeds.getByText("套餐 2×")).toBeDefined()
  expect(speeds.getByText(/按设置估算/)).toBeDefined()
  expect(speeds.getByText(/设置 Fast，实际 标准/)).toBeDefined()
  expect(speeds.getByText(formatUsd(150_000))).toBeDefined()
  expect(speeds.getByText(formatUsd(125_000))).toBeDefined()
  expect(sheet.queryByText(/积分|Flex/)).toBeNull()
  expect(callMock.mock.calls).toHaveLength(reads)
})

it("按账号只匹配官方账号 ID，保留同一账号下的不同模型和未定价状态", async () => {
  const row = await renderUsage(
    [
      { ...fast, partialCost: true },
      {
        ...fast,
        key: "unknown",
        model: "other-model",
        requestedTier: null,
        speed: "unknown",
        status: "unpriced",
        estimatedCostMicrousd: null,
        includedMultiplierTenths: null,
      },
      {
        ...fast,
        key: "elsewhere",
        accountId: "personal",
        model: "foreign-model",
      },
    ],
    "account"
  )
  fireEvent.click(row)
  const sheet = within(await screen.findByRole("dialog"))
  expect(sheet.getByText(/gpt-6.3-astra/)).toBeDefined()
  expect(sheet.getByText(/other-model/)).toBeDefined()
  expect(sheet.getByText("速度未知")).toBeDefined()
  expect(sheet.getByText("未定价")).toBeDefined()
  expect(sheet.getByText("部分计价 " + formatUsd(150_000))).toBeDefined()
  expect(sheet.queryByText(/foreign-model/)).toBeNull()
})

it("混合来源只拆分官方用量，套餐免费与 API 零价均不丢失", async () => {
  const row = await renderUsage(
    [{ ...fast, status: "free", estimatedCostMicrousd: 0 }],
    "model",
    "unattributed"
  )
  fireEvent.click(row)
  const sheet = within(await screen.findByRole("dialog"))
  expect(sheet.getByText("套餐免费")).toBeDefined()
  expect(sheet.getByText(formatUsd(0))).toBeDefined()
  expect(sheet.getByText(formatUsd(275_000))).toBeDefined()
})

it.each(["model", "account"] as const)(
  "第三方 %s 分组不关联同名官方订阅",
  async (groupBy) => {
    const row = await renderUsage([fast], groupBy, "provider")
    fireEvent.click(row)
    const sheet = within(await screen.findByRole("dialog"))
    expect(sheet.queryByRole("region", { name: "官方账号用量" })).toBeNull()
    expect(sheet.getByText(formatUsd(275_000))).toBeDefined()
  }
)

it.each([
  ["unpriced", null],
  ["unpriced", 125_000],
  ["unattributed", null],
  ["unattributed", 125_000],
  ["unattributed", 0],
  ["partial", 0],
] as const)("明细与概览区分未定价与部分计价 %s %s", async (status, amount) => {
  const sample = (await mockCall(
    "usage_get_overview",
    undefined
  )) as UsageOverview
  const overview: UsageOverview = {
    ...sample,
    subscriptionRows: [],
    totals: {
      ...sample.totals,
      estimatedCostMicrousd: amount ?? 0,
      unpricedTokens: status === "unpriced" ? 100 : 0,
      partialTokens: status === "partial" ? 100 : 0,
      unattributedTokens: status === "unattributed" ? 100 : 0,
    },
    rows: [
      {
        ...sample.rows[0]!,
        costStatus: status,
        estimatedCostMicrousd: amount,
      },
    ],
  }
  callMock.mockImplementation((command, args) =>
    command === "usage_get_overview"
      ? Promise.resolve(overview)
      : mockUsage(command, args)
  )
  render(
    <UsagePage
      refreshRevision={0}
      period={7}
      groupBy="model"
      providers={[]}
      onRefresh={vi.fn()}
    />
  )
  const row = await screen.findByRole("button", { name: /gpt-5.6/ })
  if (amount == null) {
    expect(screen.getAllByText("未定价")).toHaveLength(2)
    expect(screen.queryByText(formatUsd(0))).toBeNull()
  } else {
    expect(screen.getByText("部分估算费用")).toBeDefined()
    expect(usageCostSummary({ ...overview, subscriptionRows: [fast] })).toEqual(
      { label: "部分 API 参考费用", value: formatUsd(amount) }
    )
    expect(within(row).getByText("部分计价 " + formatUsd(amount))).toBeDefined()
  }
})

it("空记录、真实零价和订阅不会触发缺价，零价与未归属混合仍有已计价部分", async () => {
  const sample = (await mockCall(
    "usage_get_overview",
    undefined
  )) as UsageOverview
  const zero = { ...sample.rows[0]!, estimatedCostMicrousd: 0 }
  const totals = { ...sample.totals, estimatedCostMicrousd: 0 }
  const coverage = (rows: UsageOverview["rows"]) =>
    usagePriceCoverage({ ...sample, totals, rows })
  expect(coverage([])).toBe("complete")
  expect(coverage([zero])).toBe("complete")
  expect(
    coverage([
      { ...zero, costStatus: "subscription", estimatedCostMicrousd: null },
    ])
  ).toBe("complete")
  expect(
    coverage([
      zero,
      { ...zero, costStatus: "unattributed", estimatedCostMicrousd: null },
    ])
  ).toBe("partial")
})

it("读取缓存期间退出用量页，不再启动价格同步", async () => {
  const cached = mockCall("usage_get_official_pricing", undefined)
  callMock.mockImplementation((command, args) =>
    command === "usage_get_official_pricing" ? cached : mockUsage(command, args)
  )
  const page = render(
    <UsagePage
      refreshRevision={0}
      period={7}
      groupBy="model"
      providers={[]}
      onRefresh={vi.fn()}
    />
  )
  expect(callMock).toHaveBeenCalledWith("usage_get_official_pricing")
  page.unmount()
  await cached
  expect(callMock).not.toHaveBeenCalledWith("usage_refresh_official_pricing")
})

it("API 价目失败时仍展示订阅价同步结果，手动重试不会重复刷新", async () => {
  const sample = (await mockCall(
    "usage_get_overview",
    undefined
  )) as UsageOverview
  const catalog = { contentSha256: "same", modelCount: 1 }
  let reads = 0
  let syncs = 0
  callMock.mockImplementation((command, args) => {
    if (command === "usage_get_overview") {
      reads++
      return Promise.resolve({
        ...sample,
        subscriptionRows: reads === 1 ? [] : [fast],
      })
    }
    if (command === "usage_get_official_pricing")
      return Promise.resolve(catalog)
    if (command === "usage_refresh_official_pricing")
      return Promise.resolve({
        ...catalog,
        apiRefreshError: ++syncs === 1 ? "API 暂不可用" : null,
        usageRepriced: syncs === 1,
      })
    return mockCall(command, args)
  })
  render(
    <UsagePage
      refreshRevision={0}
      period={7}
      groupBy="model"
      providers={[]}
      onRefresh={vi.fn()}
    />
  )
  expect(await screen.findByText("API 参考费用")).toBeDefined()
  fireEvent.click(screen.getByRole("tab", { name: "价格规则" }))
  expect(await screen.findByText(/API 暂不可用/)).toBeDefined()
  fireEvent.click(screen.getByRole("button", { name: "重试" }))
  await waitFor(() => expect(screen.queryByText(/API 暂不可用/)).toBeNull())
  expect(syncs).toBe(2)
  expect(reads).toBe(2)
})

it("价目哈希相同时，自动和手动同步仅在重算费用后刷新概览", async () => {
  const repriced = [true, true, false]
  let finishAutomatic!: () => void
  const automatic = new Promise<void>((resolve) => {
    finishAutomatic = resolve
  })
  let requests = 0
  let amount = 0
  const sample = (await mockCall(
    "usage_get_overview",
    undefined
  )) as UsageOverview
  callMock.mockImplementation((command, args) => {
    if (command === "usage_get_overview") {
      amount += 1_000_000
      return Promise.resolve({
        ...sample,
        totals: { ...sample.totals, estimatedCostMicrousd: amount },
      })
    }
    if (command === "usage_get_official_pricing")
      return Promise.resolve(cachedCatalog)
    if (command === "usage_refresh_official_pricing") {
      const index = requests++
      return (index === 0 ? automatic : Promise.resolve()).then(() => ({
        ...cachedCatalog,
        usageRepriced: repriced[index],
      }))
    }
    return mockCall(command, args)
  })
  render(
    <UsagePage
      refreshRevision={0}
      period={7}
      groupBy="model"
      providers={[]}
      onRefresh={vi.fn()}
    />
  )
  const reads = () =>
    callMock.mock.calls.filter(([command]) => command === "usage_get_overview")
      .length
  fireEvent.click(await screen.findByRole("tab", { name: "价格规则" }))
  const sync = () =>
    screen.getByRole("button", { name: /同步$/ }) as HTMLButtonElement
  expect(sync().disabled).toBe(true)
  fireEvent.click(sync())
  expect(requests).toBe(1)
  await act(async () => {
    finishAutomatic()
  })
  expect(reads()).toBe(2)
  expect(await screen.findByText(formatUsd(2_000_000))).toBeDefined()
  await act(async () => {
    fireEvent.click(sync())
  })
  expect(reads()).toBe(3)
  expect(await screen.findByText(formatUsd(3_000_000))).toBeDefined()
  await waitFor(() => expect(sync().disabled).toBe(false))
  await act(async () => {
    fireEvent.click(sync())
  })
  expect(requests).toBe(3)
  expect(reads()).toBe(3)
})

it("同名价格规则的最终确认能区分服务，取消不删除", async () => {
  const providers = ["服务甲", "服务乙"].map((name, index) => ({
    id: String(index),
    name,
    apiType: "responses" as const,
    baseUrl: "https://example.test",
    headers: {},
    timeoutSecs: 30,
    enabled: true,
    active: false,
    createdAt: 0,
    updatedAt: 0,
  }))
  const rules = providers.map(({ id }) => ({
    ...rule,
    id,
    scopeKind: "provider_model",
    providerId: id,
  }))
  callMock.mockImplementation((command, args) =>
    command === "usage_list_pricing_rules"
      ? Promise.resolve(rules)
      : mockUsage(command, args)
  )
  render(
    <UsagePage
      refreshRevision={0}
      period={7}
      groupBy="model"
      providers={providers}
      onRefresh={vi.fn()}
    />
  )
  fireEvent.click(await screen.findByRole("tab", { name: "价格规则" }))
  for (const { name } of providers) {
    fireEvent.click(
      await screen.findByRole("button", {
        name: "删除规则：test-model，" + name,
      })
    )
    const dialog = screen.getByRole("alertdialog")
    expect(dialog.textContent).toContain(name)
    fireEvent.click(within(dialog).getByRole("button", { name: "取消" }))
  }
  expect(
    callMock.mock.calls.some(([k]) => k === "usage_delete_pricing_rule")
  ).toBe(false)
})

it("自动同步与删除重算重叠时合并概览请求，丢弃过期费用", async () => {
  const sample = (await mockCall(
    "usage_get_overview",
    undefined
  )) as UsageOverview
  let reads = 0
  let release!: (value: UsageOverview) => void
  const pending = new Promise<UsageOverview>((resolve) => {
    release = resolve
  })
  const later = {
    ...sample,
    totals: { ...sample.totals, estimatedCostMicrousd: 78345678 },
  }
  callMock.mockImplementation(async (k, a) => {
    if (k === "usage_list_pricing_rules") return [rule]
    if (k === "usage_delete_pricing_rule" || k === "usage_reprice") return
    if (k === "usage_refresh_official_pricing")
      return { ...cachedCatalog, usageRepriced: true }
    if (k === "usage_get_overview") {
      ++reads
      if (reads === 1) return sample
      if (reads === 2) return pending
      if (reads === 3) return later
      return new Promise<never>(() => {})
    }
    return mockUsage(k, a)
  })
  render(
    <UsagePage
      refreshRevision={0}
      period={7}
      groupBy="model"
      providers={[]}
      onRefresh={vi.fn()}
    />
  )
  fireEvent.click(await screen.findByRole("tab", { name: "价格规则" }))
  await waitFor(() => expect(reads).toBe(2))
  fireEvent.click(
    await screen.findByRole("button", { name: /删除规则：test-model/ })
  )
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name: "删除并重算" }))
  })
  expect(
    callMock.mock.calls.filter(([k]) => k === "usage_reprice")
  ).toHaveLength(1)
  expect(reads).toBe(2)
  await act(async () => release(sample))
  expect(
    await screen.findByText(formatUsd(later.totals.estimatedCostMicrousd))
  ).toBeDefined()
  expect(reads).toBe(3)
})

it("重算时切换汇总方式，完成后刷新当前分组，原范围只重算一次", async () => {
  const sample = (await mockCall(
    "usage_get_overview",
    undefined
  )) as UsageOverview
  const updated = {
    ...sample,
    totals: { ...sample.totals, estimatedCostMicrousd: 34567891 },
  }
  let release!: () => void
  const pending = new Promise<void>((resolve) => {
    release = resolve
  })
  let repriced = false
  const groups: string[] = []
  callMock.mockImplementation(async (k, a) => {
    if (k === "usage_list_pricing_rules") return [rule]
    if (k === "usage_delete_pricing_rule") return
    if (k === "usage_reprice") {
      await pending
      repriced = true
      return
    }
    if (k === "usage_get_overview") {
      groups.push(a.query.groupBy)
      return repriced ? updated : sample
    }
    return mockUsage(k, a)
  })
  const props = {
    providers: [],
    period: 7 as const,
    refreshRevision: 0,
    onRefresh: vi.fn(),
  }
  const view = render(<UsagePage {...props} groupBy="model" />)
  fireEvent.click(await screen.findByRole("tab", { name: "价格规则" }))
  fireEvent.click(
    await screen.findByRole("button", { name: /删除规则：test-model/ })
  )
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name: "删除并重算" }))
  })
  const range = callMock.mock.calls.find(
    ([k]) => k === "usage_get_overview"
  )![1].query.range
  expect(callMock.mock.calls.filter(([k]) => k === "usage_reprice")).toEqual([
    ["usage_reprice", { range }],
  ])
  view.rerender(<UsagePage {...props} groupBy="account" />)
  await screen.findByText(formatUsd(sample.totals.estimatedCostMicrousd))
  expect(groups).toEqual(["model", "account"])
  await act(async () => release())
  await screen.findByText(formatUsd(updated.totals.estimatedCostMicrousd))
  expect(groups).toEqual(["model", "account", "account"])
  expect(
    callMock.mock.calls.filter(([k]) => k === "usage_reprice")
  ).toHaveLength(1)
})

it("删除规则先确认历史重算范围，取消不写入，确认只提交一次", async () => {
  render(
    <UsagePage
      refreshRevision={0}
      period={7}
      groupBy="model"
      providers={[]}
      onRefresh={vi.fn()}
    />
  )
  fireEvent.click(await screen.findByRole("tab", { name: "价格规则" }))
  expect(await screen.findAllByText(/不计价/)).toHaveLength(1)
  fireEvent.click(
    screen.getByRole("button", { name: /删除规则：test-model，所有第三方 API/ })
  )
  let dialog = within(screen.getByRole("alertdialog"))
  expect(dialog.getByText(/重算.*历史费用估算/)).toBeDefined()
  expect(
    callMock.mock.calls.filter(([name]) => name === "usage_delete_pricing_rule")
  ).toHaveLength(0)
  fireEvent.click(dialog.getByRole("button", { name: "取消" }))
  expect(screen.queryByRole("alertdialog")).toBeNull()
  fireEvent.click(
    screen.getByRole("button", { name: /删除规则：test-model，所有第三方 API/ })
  )
  dialog = within(screen.getByRole("alertdialog"))
  const confirm = dialog.getByRole("button", { name: "删除并重算" })
  fireEvent.click(confirm)
  fireEvent.click(confirm)
  const query = callMock.mock.calls.find(
    ([name]) => name === "usage_get_overview"
  )![1].query
  await waitFor(() =>
    expect(callMock).toHaveBeenCalledWith("usage_reprice", {
      range: query.range,
    })
  )
  expect(
    callMock.mock.calls.filter(([name]) => name === "usage_delete_pricing_rule")
  ).toEqual([["usage_delete_pricing_rule", { id: rule.id }]])
})
