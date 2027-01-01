import { call } from "@/lib/ipc"
import { identities } from "@/lib/connection-identity"
import type { ActionFeedback } from "@/hooks/use-async-action"
import type {
  CredentialMaintenanceResult,
  ConnectionConfirmation,
  OfficialAccountView,
  ProviderOverview,
  Provider,
  ProviderSaveInput,
  RepairResult,
} from "@/types"

export type ConnectionKind = "account" | "provider"

export const connectionModes = [
  { value: "browser", label: "OpenAI 授权" },
  { value: "cookie", label: "导入 Cookie" },
  { value: "api", label: "添加 API 服务" },
] as const

export type AddConnectionMode = (typeof connectionModes)[number]["value"]

export const emptyProvider = (): Provider => ({
  id: "",
  name: "",
  baseUrl: "https://api.openai.com/v1",
  headers: {},
  timeoutSecs: 30,
  enabled: true,
  active: false,
  apiType: "responses",
  apiKey: "",
  hasApiKey: false,
  createdAt: 0,
  updatedAt: 0,
})

/** 将编辑器状态转换为保存 DTO；null 明确表示“全部有效模型”。 */
export function providerSaveInputOf(provider: Provider): ProviderSaveInput {
  return {
    id: provider.id,
    name: provider.name,
    baseUrl: provider.baseUrl,
    headers: { ...provider.headers },
    timeoutSecs: provider.timeoutSecs,
    enabled: provider.enabled,
    apiType: provider.apiType,
    selectedModels: provider.selectedModels ?? null,
    customModels: provider.customModels ?? [],
    contextWindowOverride: provider.contextWindowOverride ?? null,
    apiKey: provider.apiKey,
  }
}

/** 输入框只接受正整数 token；留空表示恢复当前服务的自动匹配。 */
export function isValidContextWindowOverride(value: string) {
  const trimmed = value.trim()
  return (
    !trimmed ||
    (/^[1-9]\d*$/.test(trimmed) && Number.isSafeInteger(Number(trimmed)))
  )
}

export function contextWindowOverrideInputOf(value: string): number | null {
  const trimmed = value.trim()
  return trimmed ? Number(trimmed) : null
}

/** 常驻编辑器每次打开或切换服务时用于重置未保存输入的会话标识。 */
export function contextWindowOverrideEditorSessionOf(
  provider: Provider,
  open: boolean
) {
  return [
    open ? "open" : "closed",
    provider.id,
    provider.updatedAt,
    provider.contextWindowOverride ?? "automatic",
  ].join("\u0000")
}

/** 合并 /models 同步模型与自定义模型（保序去重）。 */
export function mergeModels(
  available: string[] | undefined,
  custom: string[] | undefined
): string[] {
  const availableList = available ?? []
  const availableSet = new Set(availableList)
  const models = [...availableList]
  for (const model of custom ?? []) {
    if (!availableSet.has(model)) models.push(model)
  }
  return models
}

/** 有效模型 = /models 同步模型 ∪ 自定义模型（保序去重）。 */
export function effectiveModelsOf(provider: Provider): string[] {
  return mergeModels(provider.availableModels, provider.customModels)
}

/** 有效模型数 = /models 同步模型 ∪ 自定义模型（去重）。 */
export function effectiveModelCount(provider: Provider) {
  const available = provider.availableModels ?? []
  const availableSet = new Set(available)
  let count = available.length
  for (const model of provider.customModels ?? []) {
    if (!availableSet.has(model)) count += 1
  }
  return count
}

/** 将后端序列化的 null 统一转为 undefined，保持"未设置=全选"语义。 */
function selectedModelsOf(provider: Provider): string[] | undefined {
  return provider.selectedModels ?? undefined
}

/** 全选 = 未设置 selectedModels（默认写入全部），或所有有效模型均被选中。 */
export function allModelsSelected(provider: Provider): boolean {
  const selected = selectedModelsOf(provider)
  if (selected === undefined) return true
  const selectedSet = new Set(selected)
  return effectiveModelsOf(provider).every((model) => selectedSet.has(model))
}

export function accountIsExpired(account: OfficialAccountView) {
  return (
    account.expiresAt != null &&
    account.expiresAt <= Math.floor(Date.now() / 1000)
  )
}

/** 仅使用后端提供的脱敏维护状态；不得从前端推断或展示任何凭据内容。 */
export function credentialRefreshText(account: OfficialAccountView) {
  switch (account.credentialRefresh.status) {
    case "healthy":
      return account.credentialRefresh.lastRefreshAt
        ? "自动刷新正常"
        : "未到刷新时间"
    case "managed_by_codex":
      return "由 Codex 维护"
    case "waiting_retry":
      return "等待重试"
    case "reauthentication_required":
      return "需要重新登录"
    case "not_refreshable":
      return "不可自动刷新"
    default:
      return "未到刷新时间"
  }
}

/** 登录状态只能来自在线验证，不能由本地过期时间或维护成功推断。 */
export function loginVerificationText(account: OfficialAccountView) {
  switch (account.credentialRefresh.verification) {
    case "valid":
      return "在线验证有效"
    case "invalid":
      return "登录无效，需要重新登录"
    case "workspace_or_permission":
      return "工作区或权限限制"
    case "check_failed":
      return "在线检查失败"
    default:
      return "尚未在线验证"
  }
}

export const DEACTIVATED_WORKSPACE_CODE = "deactivated_workspace"

export function accountWorkspaceIsDeactivated(account: OfficialAccountView) {
  return account.quota.errorCode === DEACTIVATED_WORKSPACE_CODE
}

export function quotaStatusText(
  account: OfficialAccountView,
  remainingPercent?: number
) {
  if (remainingPercent !== undefined) {
    return `剩余 ${remainingPercent.toFixed(1)}%`
  }
  if (account.quota.status !== "success" && account.quota.error) {
    return account.quota.error
  }
  switch (account.quota.status) {
    case "never":
      return "尚未刷新"
    case "unauthorized":
      return "登录已失效，请刷新登录"
    case "rate_limited":
      return "请求频繁，请稍后重试"
    case "unsupported":
      return "当前账号暂不支持额度查询"
    case "error":
      return account.quota.error || "额度刷新失败"
    default:
      return "暂无额度数据"
  }
}

export function accountPlanText(account: OfficialAccountView) {
  const planType = account.quota.planType?.trim()
  if (!planType || /^(openai|unknown)$/i.test(planType)) return ""
  switch (planType.toLowerCase()) {
    case "plus":
      return "Plus"
    case "pro":
      return "Pro"
    case "pro_5x":
    case "pro-5x":
      return "Pro 5x"
    case "pro_20x":
    case "pro-20x":
      return "Pro 20x"
    default:
      return planType
        .split(/[_-]+/)
        .filter(Boolean)
        .map((part) => part[0]?.toUpperCase() + part.slice(1).toLowerCase())
        .join(" ")
  }
}

export type FallbackCandidate = {
  id: string
  kind: ConnectionKind
}

export function repairWarning(result: RepairResult) {
  const details = []
  if (result.filesFailed > 0)
    details.push(`${result.filesFailed} 个会话文件修复失败`)
  if (result.verificationPassed === false && result.repairComplete)
    details.push("会话归属尚未核实")
  details.push(...result.warnings.slice(0, 2))
  if (!result.repairComplete) return ["切换已回滚", ...details].join("，")
  return details.length ? [...new Set(details)].join("；") : undefined
}

export async function activateConfirmed(
  data: ProviderOverview,
  kind: ConnectionKind,
  id: string
) {
  const all = identities(data)
  const target = all.find((t) => t.kind === kind && t.id === id)
  if (!target) throw new Error("连接已变化，请重新确认。")
  const confirmation = {
    targets: [target],
    active: all.find((item) => item.active),
  }
  return kind === "account"
    ? call("connections_activate_account", { id, confirmation })
    : call("connections_activate", { id, confirmation })
}

export function activationFeedback(result: RepairResult): ActionFeedback {
  const warning = repairWarning(result)
  if (!result.repairComplete)
    return {
      title: "切换失败，已恢复原连接",
      type: "error",
      description: result.warnings[0],
    }
  return warning
    ? {
        title: "连接已切换，会话修复有警告",
        description: warning,
        type: "warning",
      }
    : { title: "连接已切换", type: "success" }
}

export function loginFeedback(
  result: CredentialMaintenanceResult
): ActionFeedback {
  const { account, outcome } = result
  const { status, verification } = account.credentialRefresh
  if (
    outcome === "reauthentication_required" ||
    status === "reauthentication_required" ||
    verification === "invalid"
  )
    return { title: "需要重新登录", type: "error" }
  if (status === "waiting_retry" || outcome === "waiting_retry")
    return { title: "等待重试", type: "warning" }
  if (status === "not_refreshable" || outcome === "not_refreshable")
    return {
      title: "无法自动刷新登录",
      type: "warning",
      description: "缺少可刷新凭据",
    }
  const title = {
    refreshed: "登录凭据已刷新",
    synced_from_codex: "已同步 Codex 最新凭据",
    managed_by_codex: "由 Codex 维护",
    unchanged: "未到自动刷新时间，已完成登录检查",
  }[outcome]
  if (
    verification === "check_failed" ||
    verification === "workspace_or_permission"
  )
    return {
      title,
      type: "warning",
      description: loginVerificationText(account),
    }
  return {
    title,
    type:
      outcome === "refreshed" || outcome === "synced_from_codex"
        ? "success"
        : "info",
  }
}

export function modelSummary(
  provider: Provider,
  sync?: { empty: boolean; error?: string }
) {
  const available = effectiveModelsOf(provider)
  const selected = new Set(provider.selectedModels ?? available)
  const count = available.length
    ? `已选 ${available.filter((m) => selected.has(m)).length} / ${available.length}`
    : ""
  if (sync?.error)
    return ["同步失败", sync.error === "同步失败" ? "" : sync.error, count]
      .filter(Boolean)
      .join(" · ")
  if (sync?.empty) {
    if (!count) return "暂无可用模型"
    return (
      (provider.availableModels?.length
        ? "服务返回为空，保留上次列表"
        : "仅自定义模型") +
      " · " +
      count
    )
  }
  return count || (provider.id ? "暂无模型" : "尚未同步模型")
}

export function buildFallbackCandidates(
  accounts: OfficialAccountView[],
  providers: Provider[],
  excludedAccountIds: ReadonlySet<string> = new Set(),
  excludedProviderId?: string
): FallbackCandidate[] {
  const healthyAccounts: OfficialAccountView[] = []
  const otherAccounts: OfficialAccountView[] = []
  for (const account of accounts) {
    if (
      excludedAccountIds.has(account.id) ||
      accountWorkspaceIsDeactivated(account)
    ) {
      continue
    }
    const group =
      account.quota.status !== "unauthorized" && !accountIsExpired(account)
        ? healthyAccounts
        : otherAccounts
    group.push(account)
  }
  const enabledProviders = providers.filter(
    (provider) =>
      provider.id !== excludedProviderId &&
      provider.enabled &&
      provider.hasApiKey
  )

  return [
    ...healthyAccounts.map((account): FallbackCandidate => ({
      kind: "account",
      id: account.id,
    })),
    ...enabledProviders.map((provider): FallbackCandidate => ({
      kind: "provider",
      id: provider.id,
    })),
    ...otherAccounts.map((account): FallbackCandidate => ({
      kind: "account",
      id: account.id,
    })),
  ]
}

export async function switchActiveConnection(
  candidates: FallbackCandidate[],
  check?: (target: FallbackCandidate) => ConnectionConfirmation
): Promise<{
  switchedId?: string
  switchedKind?: ConnectionKind
  repair?: RepairResult
  error?: unknown
}> {
  let lastError: unknown
  for (const candidate of candidates) {
    try {
      const args = {
        id: candidate.id,
        ...(check ? { confirmation: check(candidate) } : {}),
      }
      const repair = await (candidate.kind === "account"
        ? call("connections_activate_account", args)
        : call("connections_activate", args))
      if (repair?.repairComplete === false) {
        throw new Error(
          repairWarning(repair) ?? "会话归属修复未完成，连接已回滚，请稍后重试"
        )
      }
      return { switchedId: candidate.id, switchedKind: candidate.kind, repair }
    } catch (reason) {
      lastError = reason
      const failure = reason instanceof Error ? reason.cause : reason
      if (
        check &&
        failure &&
        typeof failure === "object" &&
        "code" in failure &&
        failure.code === "stale_operation"
      )
        break
    }
  }
  return { error: lastError }
}

/** 在有效模型中切换某个模型的选中状态，返回新的 selectedModels。 */
export function toggleModelSelected(
  provider: Provider,
  model: string,
  checked: boolean
): string[] | undefined {
  const eff = effectiveModelsOf(provider)
  const current = selectedModelsOf(provider) ?? eff
  const next = checked
    ? [...new Set([...current, model])]
    : current.filter((value) => value !== model)
  return next.length === eff.length ? undefined : next
}

/** 添加自定义模型并保持“默认写入”语义（合并 customModels + selectedModels）。 */
export function addCustomModelTo(provider: Provider, model: string): Provider {
  const prevEffective = effectiveModelsOf(provider)
  const nextCustom = [...(provider.customModels ?? []), model]
  let nextSelected = selectedModelsOf(provider)
  // 新增的自定义模型默认写入 Codex（与“默认全选”一致）。
  if (nextSelected !== undefined) {
    const candidate = [...nextSelected, model]
    nextSelected =
      candidate.length === prevEffective.length + 1 ? undefined : candidate
  }
  return {
    ...provider,
    customModels: nextCustom,
    selectedModels: nextSelected,
  }
}

/** 移除自定义模型，并从 selectedModels 中同步剔除，必要时回退全选。 */
export function removeCustomModelFrom(
  provider: Provider,
  model: string
): Provider {
  const prevEffective = effectiveModelsOf(provider)
  const nextCustom = (provider.customModels ?? []).filter(
    (value) => value !== model
  )
  let nextSelected = selectedModelsOf(provider)
  if (nextSelected !== undefined) {
    const filtered = nextSelected.filter((value) => value !== model)
    nextSelected =
      filtered.length === prevEffective.length - 1 ? undefined : filtered
  }
  return {
    ...provider,
    customModels: nextCustom,
    selectedModels: nextSelected,
  }
}
