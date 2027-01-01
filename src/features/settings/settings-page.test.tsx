// @vitest-environment jsdom

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react"
import { afterEach, describe, expect, it, vi } from "vitest"

import { SettingsPage } from "@/features/settings/settings-page"
import { mockCall } from "@/lib/ipc-mock"
import { launchFeedback, unlockLabel } from "./unlock-feedback"
import type { ConfigPatchPreview, SettingsOverview } from "@/types"

const callMock = vi.hoisted(() => vi.fn())

vi.mock("@/lib/ipc", () => ({ call: callMock }))
afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
  callMock.mockReset()
})

it.each([
  ["Windows NT 10.0", "选择或输入 Codex.exe 的路径"],
  ["Macintosh", "/Applications/Codex.app 或包内可执行文件"],
])("按平台显示启动程序示例 %s", async (platform, placeholder) => {
  vi.spyOn(window.navigator, "userAgent", "get").mockReturnValue(platform)
  callMock.mockResolvedValueOnce({ configured: null, detected: null })
  render(<SettingsPage section="app" refreshRevision={0} onRefresh={vi.fn()} />)
  expect(await screen.findByPlaceholderText(placeholder)).toBeDefined()
  expect(screen.getByText("未检测到")).toBeDefined()
})

it("已配置程序失效时即使输入框有值也需要提示", async () => {
  callMock.mockResolvedValueOnce({ configured: "missing.exe", detected: null })
  render(<SettingsPage section="app" refreshRevision={0} onRefresh={vi.fn()} />)
  await screen.findByDisplayValue("missing.exe")
  expect(screen.getByText(/手动路径已失效/)).toBeDefined()
})

it("编辑手动路径时不会把原路径当作自动检测结果", async () => {
  callMock.mockResolvedValueOnce({ configured: "A.exe", detected: "A.exe" })
  render(<SettingsPage section="app" refreshRevision={0} onRefresh={vi.fn()} />)
  fireEvent.change(await screen.findByDisplayValue("A.exe"), {
    target: { value: "B.exe" },
  })
  expect(screen.queryByText(/自动检测到 A/)).toBeNull()
  expect(screen.getByText(/未保存/)).toBeDefined()
})

it.each([
  { configured: "A.exe", detected: "A.exe", draft: "  A.exe  " },
  { configured: null, detected: "auto.exe", draft: "  " },
])(
  "保存路径后清除首尾空格和未保存标记 $detected",
  async ({ configured, detected, draft }) => {
    callMock
      .mockResolvedValueOnce({ configured, detected })
      .mockResolvedValueOnce(undefined)
    render(
      <SettingsPage section="app" refreshRevision={0} onRefresh={vi.fn()} />
    )
    const input = (await screen.findByDisplayValue(
      detected
    )) as HTMLInputElement
    fireEvent.change(input, { target: { value: draft } })
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "保存路径" }))
    })
    expect(callMock).toHaveBeenLastCalledWith("settings_save_codex_app_path", {
      path: configured,
    })
    expect(input.value).toBe(detected)
    expect(screen.queryByText("未保存")).toBeNull()
  }
)

it.each([true, false])(
  "恢复自动检测后按保存结果处理未提交的草稿，成功=%s",
  async (succeeded) => {
    callMock.mockResolvedValueOnce({ configured: null, detected: "A.exe" })
    if (succeeded) callMock.mockResolvedValueOnce(undefined)
    else callMock.mockRejectedValueOnce(new Error("写入失败"))
    render(
      <SettingsPage section="app" refreshRevision={0} onRefresh={vi.fn()} />
    )
    const input = (await screen.findByDisplayValue("A.exe")) as HTMLInputElement
    fireEvent.change(input, { target: { value: "B.exe" } })
    await act(async () =>
      fireEvent.click(screen.getByRole("button", { name: "恢复自动检测" }))
    )
    expect(callMock).toHaveBeenLastCalledWith("settings_save_codex_app_path", {
      path: null,
    })
    expect(input.value).toBe(succeeded ? "A.exe" : "B.exe")
    expect(screen.getByText(succeeded ? "自动检测" : "未保存")).toBeDefined()
  }
)

it.each([true, false])(
  "恢复官方配置固定最近更新的目标，确认时已变化=%s",
  async (changed) => {
    let reads = 0
    callMock.mockImplementation(async (k, args) => {
      if (k === "connections_list") {
        reads++
        const account = (id: string, updatedAt: number) => ({
          id,
          updatedAt,
          name: id,
          email: id + "@example.test",
          remark: "",
          accountId: id,
          active: false,
        })
        return {
          officialAccounts: [
            account("old", changed && reads === 2 ? 3 : 1),
            account("latest", 2),
          ],
          providers: [],
        }
      }
      if (k === "connections_activate_account")
        return {
          repairComplete: true,
          verificationPassed: true,
          filesFailed: 0,
          warnings: [],
        }
      return mockCall(k, args)
    })
    render(
      <SettingsPage refreshRevision={0} section="config" onRefresh={vi.fn()} />
    )
    fireEvent.click(
      await screen.findByRole("button", { name: "恢复 OpenAI 官方" })
    )
    await screen.findByText(/latest@example.test/)
    expect(
      callMock.mock.calls.filter(([k]) => k === "connections_activate_account")
    ).toHaveLength(0)
    await act(async () =>
      fireEvent.click(screen.getByRole("button", { name: "确认恢复" }))
    )
    const writes = callMock.mock.calls.filter(
      ([k]) => k === "connections_activate_account"
    )
    expect(writes).toHaveLength(changed ? 0 : 1)
    if (!changed) expect(writes[0]![1].id).toBe("latest")
  }
)
it("支持报告保留未知值和真实零，默认折叠脱敏范围", async () => {
  const info = (await mockCall(
    "settings_get_diagnostics",
    undefined
  )) as import("@/types").SupportDiagnostics
  callMock.mockResolvedValueOnce({
    ...info,
    network: {},
    storage: {
      ...info.storage,
      indexedSessionCount: null,
      usageDatabase: { quickCheck: "ok", eventCount: null },
    },
  })
  render(
    <SettingsPage
      section="diagnostics"
      refreshRevision={0}
      onRefresh={vi.fn()}
    />
  )
  await screen.findByText("事件数未知")
  expect(screen.getByText("会话读取失败 · 未检测到代理配置")).toBeDefined()
  expect(screen.getByText("查看脱敏范围").closest("details")?.open).toBe(false)
})
it("复用、待生效与调试失败分开，不将脚本注入当成解锁完成", () => {
  const result = {
    launch: "reused" as const,
    state: "waiting" as const,
    port: 1,
    injected: true,
    modelCount: 3,
    message: "请打开 Codex 的模型选择器。",
  }
  expect(launchFeedback(result)).toMatchObject({
    title: "已连接运行中的 Codex",
    type: "info",
  })
  expect(unlockLabel(result)).toBe("等待模型列表")
  expect(unlockLabel({ ...result, state: "active" })).toBe("已解锁 3 个模型")
  expect(
    launchFeedback({ ...result, launch: "launched", state: "debug_failed" })
  ).toMatchObject({ title: "Codex 已启动，调试连接失败", type: "warning" })
})
describe("SettingsPage", () => {
  it("discards a configuration preview after leaving its section", async () => {
    let resolvePreview!: (preview: ConfigPatchPreview) => void
    const pendingPreview = new Promise<ConfigPatchPreview>((resolve) => {
      resolvePreview = resolve
    })
    const overview: SettingsOverview = {
      inspection: {
        path: "/tmp/config.toml",
        valid: true,
        managedProviderPresent: true,
        warnings: [],
      },
      diagnostics: {},
      canPreviewCustom: true,
    }
    callMock.mockImplementation((command: string) => {
      if (command === "settings_get_overview") return Promise.resolve(overview)
      if (command === "settings_preview_activation") return pendingPreview
      if (command === "settings_get_codex_app") {
        return Promise.resolve({ detected: null, configured: null })
      }
      throw new Error(`Unexpected command: ${command}`)
    })
    const { rerender } = render(
      <SettingsPage refreshRevision={0} section="config" onRefresh={vi.fn()} />
    )
    const previewButton = await screen.findByRole("button", {
      name: "预览自定义配置",
    })
    fireEvent.click(previewButton)

    rerender(
      <SettingsPage refreshRevision={0} section="app" onRefresh={vi.fn()} />
    )
    await act(async () => {
      resolvePreview({
        operationId: "stale-operation",
        targetPath: "/tmp/config.toml",
        baseHash: "hash",
        rendered: "model = stale",
        changes: ["stale change"],
        apiKeyMasked: "***",
      })
      await pendingPreview
    })

    expect(screen.queryByRole("dialog", { name: "配置变更预览" })).toBeNull()
  })
})
