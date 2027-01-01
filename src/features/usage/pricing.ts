import { formatUsd } from "@/lib/format"
import type {
  PricingRule,
  Provider,
  SubscriptionUsageRow,
  UsageOverview,
  UsageRow,
} from "@/types"

const GLOBAL_SOURCE_VALUE = "__all_third_party_apis__"
const PROVIDER_SOURCE_PREFIX = "__provider__:"

function hasPriceGap(row: UsageRow) {
  return (
    row.costStatus === "partial" ||
    row.costStatus === "unpriced" ||
    row.costStatus === "unattributed"
  )
}

export function usagePriceCoverage({ totals, rows }: UsageOverview) {
  if (
    totals.unpricedTokens > 0 ||
    totals.partialTokens > 0 ||
    totals.unattributedTokens > 0 ||
    rows.some(hasPriceGap)
  ) {
    return rows.some((row) => row.estimatedCostMicrousd != null)
      ? "partial"
      : "missing"
  }
  return "complete"
}

export function usageCostSummary(overview: UsageOverview) {
  const coverage = usagePriceCoverage(overview)
  return {
    label:
      coverage === "partial"
        ? overview.subscriptionRows?.length
          ? "部分 API 参考费用"
          : "部分估算费用"
        : overview.subscriptionRows?.length
          ? "API 参考费用"
          : "估算费用",
    value:
      coverage === "missing"
        ? "未定价"
        : formatUsd(overview.totals.estimatedCostMicrousd),
  }
}

export function usagePrice(row: UsageRow | SubscriptionUsageRow) {
  if (row.estimatedCostMicrousd == null) return "未定价"
  const partial = "partialCost" in row ? row.partialCost : hasPriceGap(row)
  const price = formatUsd(row.estimatedCostMicrousd)
  return partial ? `部分计价 ${price}` : price
}

export function formatMultiplier(tenths: number | null) {
  return tenths == null ? "未知" : `${tenths / 10}×`
}

export function speedLabel(speed: string) {
  switch (speed) {
    case "default":
    case "standard":
      return "标准"
    case "priority":
    case "fast":
      return "Fast"
    case "ultrafast":
      return "Ultrafast"
    case "flex":
      return "Flex"
    case "auto":
      return "Auto"
    case "unknown":
      return "速度未知"
    default:
      return speed
  }
}

export type PricingSource =
  { kind: "global" } | { kind: "provider"; providerId: string }

export type PricingSourceOption = {
  label: string
  value: string
}

export function pricingSourceFromValue(
  value: string
): PricingSource | undefined {
  if (value === GLOBAL_SOURCE_VALUE) return { kind: "global" }
  const providerId = value.startsWith(PROVIDER_SOURCE_PREFIX)
    ? value.slice(PROVIDER_SOURCE_PREFIX.length).trim()
    : value.trim()
  return providerId ? { kind: "provider", providerId } : undefined
}

export function pricingSourceValue(source: PricingSource) {
  return source.kind === "global"
    ? GLOBAL_SOURCE_VALUE
    : `${PROVIDER_SOURCE_PREFIX}${source.providerId}`
}

export function pricingSourceValueForRule(rule: PricingRule) {
  if (rule.scopeKind === "global_model") {
    return pricingSourceValue({ kind: "global" })
  }
  if (
    (rule.scopeKind === "provider_model" ||
      rule.scopeKind === "provider_default") &&
    rule.providerId
  ) {
    return pricingSourceValue({
      kind: "provider",
      providerId: rule.providerId,
    })
  }
  return ""
}

function pricingProviderLabel(provider: Provider, providers: Provider[]) {
  const duplicate = providers.some(
    (other) => other.id !== provider.id && other.name === provider.name
  )
  const label = duplicate ? `${provider.name} · ${provider.id}` : provider.name
  return provider.enabled ? label : `${label}（已停用）`
}

export function pricingSourceOptions(
  providers: Provider[]
): PricingSourceOption[] {
  return [
    {
      value: pricingSourceValue({ kind: "global" }),
      label: "所有第三方 API（通用规则）",
    },
    ...providers.map((provider) => ({
      value: pricingSourceValue({
        kind: "provider",
        providerId: provider.id,
      }),
      label: pricingProviderLabel(provider, providers),
    })),
  ]
}

export function pricingScopeForSource(source?: PricingSource) {
  if (!source) return undefined
  if (source.kind === "global") {
    return {
      scopeKind: "global_model" as const,
      providerId: undefined,
      accountId: undefined,
    }
  }
  return {
    scopeKind: "provider_model" as const,
    providerId: source.providerId,
    accountId: undefined,
  }
}

export function findEquivalentPricingRule(
  rules: PricingRule[],
  candidate: Pick<
    PricingRule,
    "scopeKind" | "providerId" | "accountId" | "modelPattern" | "matchKind"
  >
) {
  return rules.find(
    (rule) =>
      rule.scopeKind === candidate.scopeKind &&
      (rule.providerId ?? undefined) === candidate.providerId &&
      (rule.accountId ?? undefined) === candidate.accountId &&
      rule.modelPattern === candidate.modelPattern &&
      rule.matchKind === candidate.matchKind
  )
}

export function pricingSourceLabel(rule: PricingRule, providers: Provider[]) {
  if (rule.scopeKind === "global_model") return "所有第三方 API"
  if (rule.scopeKind === "provider_model") {
    const provider = providers.find(
      (candidate) => candidate.id === rule.providerId
    )
    if (!provider) return rule.providerId || "未知第三方 API"
    return pricingProviderLabel(provider, providers)
  }
  if (rule.scopeKind === "account_model") return rule.accountId || "账号"
  return rule.providerId || "第三方 API 默认规则"
}

export function pricingSummary(rule: PricingRule, includeCachePolicy = false) {
  if (rule.billingMode === "subscription") {
    return "旧版订阅规则（将按不计价迁移）"
  }
  if (rule.billingMode === "unpriced") return "不计价"
  const price = (value?: string) => (value ? `$${value}` : "未设置")
  const amounts = `输入 ${price(rule.inputUsdPerMillion)} · 缓存读取 ${price(rule.cachedReadUsdPerMillion)} · 缓存写入 ${price(rule.cacheWriteUsdPerMillion)} · 输出 ${price(rule.outputUsdPerMillion)} / 1M Token`
  const fee = rule.requestFeeUsd
    ? "每次请求 " + price(rule.requestFeeUsd)
    : undefined
  const policy = rule.cacheWriteIncludedInInput
    ? "扣除缓存写入"
    : "不扣除缓存写入"
  return [amounts, fee, includeCachePolicy && policy]
    .filter(Boolean)
    .join(" · ")
}
