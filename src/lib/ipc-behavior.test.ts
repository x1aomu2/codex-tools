import { beforeEach, afterEach, expect, it, vi } from "vitest"
import fixtureText from "../../scripts/fixtures/ipc.json?raw"
import type {
  ProviderOverview,
  ProxyImportResult,
  RepairScan,
  SessionRepairPreview,
} from "@/types"
import type { Command } from "./ipc"

const cases = JSON.parse(fixtureText) as {
  imports: Array<{
    id: string
    input: Record<string, unknown>
    error?: boolean
    storedCount?: number
    names?: string[]
    ids?: string[]
    formats?: string[]
  }>
  importKeys: string[]
  partialKeys: string[]
  previewKeys: string[]
  settingKeys: string[]
  deleteCases: Array<{ ids: string[] | null; valid: boolean }>
}
let mock: typeof import("./ipc-mock").mockCall
beforeEach(async () => {
  vi.resetModules()
  mock = (await import("./ipc-mock")).mockCall
  vi.useFakeTimers()
})
afterEach(() => {
  vi.useRealTimers()
})
function invoke<T = unknown>(command: Command, input?: unknown) {
  const response = mock(command, input)
  vi.runAllTimers()
  return response as Promise<T>
}
it.each(cases.imports)("shared import contract $id", async (row) => {
  const list = () => invoke<ProviderOverview>("connections_list")
  const before = await list()
  const request = invoke<ProxyImportResult>(
    "connections_import_cookie",
    row.input
  )
  if (row.error) {
    await expect(request).rejects.toThrow()
    expect(await list()).toEqual(before)
    return
  }
  const result = await request
  expect(Object.keys(result).sort()).toEqual(cases.importKeys)
  expect(result.partial).toBeNull()
  expect(result.savedCount).toBe(row.names?.length)
  expect(result.accounts.map((a) => a.name)).toEqual(row.names)
  expect(result.accounts.map((a) => a.accountId)).toEqual(row.ids)
  expect(result.detectedFormats).toEqual(row.formats)
  const stored = new Map(
    result.accounts.map((account) => [account.id, account])
  )
  expect(stored.size).toBe(row.storedCount ?? result.savedCount)
  const after = await list()
  expect(after.officialAccounts).toEqual([
    ...before.officialAccounts,
    ...stored.values(),
  ])
  expect(result.accounts.every((a) => !a.active)).toBe(true)
  expect(JSON.stringify([after, result])).not.toContain("at-fixture-")
})
it.each(cases.deleteCases)("shared deletion scope %j", async (row) => {
  const args = { threadId: "session-0" }
  const preview = () => invoke("sessions_prepare_delete", args)
  const before = await preview()
  const mutate = invoke("sessions_mutate", {
    ...args,
    action: "delete",
    confirmedThreadIds: row.ids,
  })
  if (row.valid) {
    await mutate
    await expect(preview()).rejects.toThrow()
  } else {
    await expect(mutate).rejects.toThrow()
    expect(await preview()).toEqual(before)
  }
})
it("binds confirmation to the current provider, scope and remaining sessions", async () => {
  const scan = () => invoke<RepairScan>("sessions_scan")
  const preview = (targetProvider: string) =>
    invoke<SessionRepairPreview>("sessions_prepare_repair", { targetProvider })
  const commit = ({ targetProvider, scopeKey }: SessionRepairPreview) =>
    invoke("sessions_repair", { targetProvider, scopeKey })
  const before = await preview("openai")
  expect(Object.keys(before).sort()).toEqual(cases.previewKeys)
  expect(before.count).toBe((await scan()).repairCount)
  expect(before.count).toBeGreaterThan(0)
  await expect(preview("custom")).rejects.toThrow()
  await invoke("sessions_mutate", {
    threadId: "session-0",
    action: "delete",
    confirmedThreadIds: ["session-0"],
  })
  await expect(commit(before)).rejects.toThrow()
  const current = await preview("openai")
  await invoke("connections_activate", { id: "provider-team" })
  await expect(commit(current)).rejects.toThrow()
  const first = await preview("custom")
  await invoke("connections_activate", { id: "provider-lab" })
  await expect(commit(first)).rejects.toThrow()
  const next = await preview("custom")
  expect(next.count).toBe(first.count)
  expect(next.targetProvider).toBe("custom")
  await expect(commit(next)).resolves.toMatchObject({
    targetProvider: "custom",
    rowsUpdated: next.count,
  })
  await expect(commit(next)).rejects.toThrow()
  expect((await scan()).repairCount).toBe(0)
})
it("refuses stale or active connection targets before mutating the list", async () => {
  const list = () => invoke<ProviderOverview>("connections_list")
  const original = await list()
  await expect(invoke("connections_activate", { id: "gone" })).rejects.toThrow()
  await expect(
    invoke("connections_activate_account", { id: "gone" })
  ).rejects.toThrow()
  await expect(
    invoke("connections_delete_account", { id: "account-work" })
  ).rejects.toThrow()
  await expect(
    invoke("connections_delete_accounts", { ids: ["account-personal", "gone"] })
  ).rejects.toThrow()
  expect(await list()).toEqual(original)
  await expect(
    invoke("connections_activate", { id: "provider-team" })
  ).resolves.toMatchObject({ targetProvider: "custom" })
  const active = await list()
  await expect(
    invoke("connections_delete_provider", { id: "provider-team" })
  ).rejects.toThrow()
  expect(await list()).toEqual(active)
  const preview = await invoke<SessionRepairPreview>(
    "sessions_prepare_repair",
    { targetProvider: "custom" }
  )
  const provider = active.providers.find((p) => p.active)!
  await invoke("connections_save_provider", {
    provider: { ...provider, baseUrl: provider.baseUrl + "/new" },
  })
  await expect(invoke("sessions_repair", preview)).rejects.toThrow()
})
it("preserves the configured path when invalid input is rejected", async () => {
  const read = () => invoke<{ detected: string }>("settings_get_codex_app")
  const save = (path: string | null) =>
    invoke("settings_save_codex_app_path", { path })
  const initial = await read()
  expect(Object.keys(initial).sort()).toEqual(cases.settingKeys)
  expect(initial).toMatchObject({ configured: null, configuredValid: false })
  await save(initial.detected)
  await expect(save("junk")).rejects.toThrow()
  expect(await read()).toMatchObject({
    configured: initial.detected,
    configuredValid: true,
  })
  await save(null)
  expect(await read()).toEqual(initial)
})
