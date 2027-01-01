// @vitest-environment jsdom

import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

import type { PricingRule, Provider, UsageRange } from "@/types"
import { PricingEditor } from "./pricing-editor-dialog"

const callMock = vi.hoisted(() => vi.fn())
vi.mock("@/lib/ipc", () => ({ call: callMock }))

const range: UsageRange = {
  startAtMs: 1_800_000_000_000,
  endAtMs: 1_800_604_800_000,
}
const provider: Provider = {
  id: "provider-test",
  name: "测试服务",
  baseUrl: "https://example.com/v1",
  headers: {},
  timeoutSecs: 30,
  enabled: true,
  active: false,
  apiType: "responses",
  createdAt: 0,
  updatedAt: 0,
}
const rule: PricingRule = {
  id: "rule-test",
  version: 2,
  active: true,
  scopeKind: "provider_model",
  providerId: provider.id,
  modelPattern: "test-model",
  matchKind: "exact",
  billingMode: "token",
  inputUsdPerMillion: "2.50",
  outputUsdPerMillion: "10.00",
  cacheWriteIncludedInInput: true,
  effectiveFromMs: 0,
  createdAtMs: 123,
  updatedAtMs: 456,
}

function mount(editingRule?: PricingRule, rules: PricingRule[] = [rule]) {
  render(
    <PricingEditor
      open
      range={range}
      modelOptions={[rule.modelPattern]}
      providers={[provider]}
      rules={rules}
      editingRule={editingRule}
      onOpenChange={vi.fn()}
      onSaved={vi.fn()}
    />
  )
}

beforeEach(() => {
  callMock.mockReset()
  callMock.mockResolvedValue({})
})
afterEach(cleanup)

describe("价格规则的费用范围", () => {
  it("点击空白模型框可以浏览并选择历史模型", async () => {
    mount()
    const input = screen.getByRole("combobox", {
      name: "模型",
    }) as HTMLInputElement
    fireEvent.mouseDown(input, { button: 0 })
    fireEvent.focus(input)
    fireEvent.mouseUp(input)
    fireEvent.click(input)
    fireEvent.click(
      await screen.findByRole("option", { name: rule.modelPattern })
    )
    expect(input.value).toBe(rule.modelPattern)
  })
  it("使用同一个模型输入框选择历史模型或输入新 ID", async () => {
    mount()
    const input = screen.getByRole("combobox", {
      name: "模型",
    }) as HTMLInputElement
    fireEvent.focus(input)
    fireEvent.keyDown(input, { key: "ArrowDown" })
    const model = await screen.findByRole("option", { name: rule.modelPattern })
    fireEvent.click(model)
    expect(input.value).toBe(rule.modelPattern)
    fireEvent.change(input, { target: { value: "custom-model" } })
    expect(input.value).toBe("custom-model")
  })

  it("在价格字段分组标明币种和计量单位，并展示生效与重算范围", () => {
    mount(rule)
    expect(
      screen.getByRole("group", { name: "价格（美元／百万 Token）" })
    ).toBeDefined()
    expect(screen.getByText("生效时间")).toBeDefined()
    expect(screen.getByText("重算范围")).toBeDefined()
    expect(screen.getByRole("button", { name: "保存并重算" })).toBeDefined()
  })

  it("保留已有的按次固定费并展示在比较中的新旧两侧", async () => {
    const priced = { ...rule, requestFeeUsd: "0.05" }
    mount(undefined, [priced])
    fireEvent.click(screen.getByRole("combobox", { name: "来源" }))
    const source = await screen.findByRole("option", { name: provider.name })
    fireEvent.pointerDown(source, { pointerType: "mouse" })
    fireEvent.click(source)
    fireEvent.change(screen.getByLabelText("模型", { exact: true }), {
      target: { value: rule.modelPattern },
    })
    fireEvent.click(screen.getByRole("button", { name: "按 Token 计价" }))
    expect(screen.getAllByText(/每次请求 \$0\.05/)).toHaveLength(2)
    fireEvent.click(screen.getByRole("button", { name: "更新并重算" }))
    await waitFor(() =>
      expect(callMock).toHaveBeenCalledWith("usage_save_pricing_rule", {
        input: expect.objectContaining({ requestFeeUsd: "0.05" }),
      })
    )
  })
  it("编辑已有规则时不随当前筛选范围改写生效时间和创建时间", async () => {
    mount(rule)
    fireEvent.click(screen.getByRole("button", { name: /保存/ }))
    await waitFor(() =>
      expect(callMock).toHaveBeenCalledWith("usage_reprice", { range })
    )
    const saved = callMock.mock.calls.find(
      ([name]) => name === "usage_save_pricing_rule"
    )![1].input
    expect(saved.effectiveFromMs).toBe(rule.effectiveFromMs)
    expect(saved.createdAtMs).toBe(rule.createdAtMs)
    expect(saved.id).toBe(rule.id)
  })

  it("只改模型时保留未填写的价格和显式零价", async () => {
    mount({ ...rule, outputUsdPerMillion: "0" })
    expect((screen.getByLabelText("缓存读取") as HTMLInputElement).value).toBe(
      ""
    )
    expect((screen.getByLabelText("缓存写入") as HTMLInputElement).value).toBe(
      ""
    )
    fireEvent.change(screen.getByLabelText("模型", { exact: true }), {
      target: { value: "another" },
    })
    fireEvent.click(screen.getByRole("button", { name: "保存并重算" }))
    await waitFor(() =>
      expect(callMock).toHaveBeenCalledWith("usage_save_pricing_rule", {
        input: expect.objectContaining({
          modelPattern: "another",
          cachedReadUsdPerMillion: undefined,
          cacheWriteUsdPerMillion: undefined,
          outputUsdPerMillion: "0",
        }),
      })
    )
  })

  it.each([true, false])(
    "添加规则时复用已有生效时间，已有等价规则：%s",
    async (equivalent) => {
      mount(undefined, equivalent ? [rule] : [])
      fireEvent.click(screen.getByRole("combobox", { name: "来源" }))
      const source = await screen.findByRole("option", { name: provider.name })
      fireEvent.pointerDown(source, { pointerType: "mouse" })
      fireEvent.click(source)
      fireEvent.change(screen.getByLabelText("模型", { exact: true }), {
        target: { value: rule.modelPattern },
      })
      if (equivalent) {
        expect(
          screen.getByRole("dialog", { name: "更新价格规则" })
        ).toBeDefined()
        expect(screen.getByText("原价格")).toBeDefined()
        expect(screen.getByText("新价格")).toBeDefined()
        expect(screen.queryByRole("button", { name: "保存并重算" })).toBeNull()
      }
      fireEvent.click(
        screen.getByRole("button", {
          name: equivalent ? "更新并重算" : "保存并重算",
        })
      )
      await waitFor(() =>
        expect(callMock).toHaveBeenCalledWith("usage_reprice", { range })
      )
      const saved = callMock.mock.calls.find(
        ([name]) => name === "usage_save_pricing_rule"
      )![1].input
      expect(saved.effectiveFromMs).toBe(
        equivalent ? rule.effectiveFromMs : range.startAtMs
      )
      expect(saved.id).toBe(equivalent ? rule.id : "")
    }
  )
})
