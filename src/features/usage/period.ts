import { todayRange } from "@/lib/format"
import type { UsageRange } from "@/types"

export type UsagePeriod = 1 | "yesterday" | 7 | 30 | UsageRange

export function periodLabel(period: UsagePeriod) {
  if (typeof period === "object") return "自定义"
  if (period === "yesterday") return "昨天"
  return period === 1 ? "今天" : `最近 ${period} 天`
}

export function periodRange(period: UsagePeriod, now = new Date()): UsageRange {
  if (typeof period === "object") return period
  if (period !== "yesterday") return todayRange(period, now)
  const yesterday = new Date(now)
  yesterday.setDate(yesterday.getDate() - 1)
  return todayRange(1, yesterday)
}

export function localMinute(ms: number) {
  const date = new Date(ms)
  return new Date(ms - date.getTimezoneOffset() * 60_000)
    .toISOString()
    .slice(0, 16)
}

export function customRange(start: string, end: string): UsageRange | string {
  const startAtMs = Date.parse(start)
  const lastMinute = Date.parse(end)
  if (
    !Number.isFinite(startAtMs) ||
    !Number.isFinite(lastMinute) ||
    localMinute(startAtMs) !== start ||
    localMinute(lastMinute) !== end
  ) {
    return "请选择有效的开始和结束时间。"
  }
  if (startAtMs < 0) return "开始时间不能早于 1970 年 1 月 1 日。"
  if (lastMinute < startAtMs) return "结束时间不能早于开始时间。"
  // The picker includes the entire last minute. The ledger excludes endAtMs.
  const endAtMs = lastMinute + 60_000
  if (endAtMs - startAtMs > 366 * 86_400_000) return "时间范围不能超过 366 天。"
  return { startAtMs, endAtMs }
}
