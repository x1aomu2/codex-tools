import { formatDate } from "@/lib/format"
import type {
  AccountQuota,
  QuotaEstimate,
  QuotaWindow,
  QuotaEstimateResult,
} from "@/types"
import type { ActionFeedback } from "@/hooks/use-async-action"

function windowLabel(seconds: number) {
  return seconds === 18_000
    ? "5H"
    : seconds === 604_800
      ? "7D"
      : seconds % 3600 === 0
        ? `${seconds / 3600}H`
        : `${seconds}s`
}

export function estimateFeedback({
  windows,
}: QuotaEstimateResult): ActionFeedback {
  if (!windows.length) return { title: "没有可估算的额度窗口", type: "info" }
  const failed = windows.filter((w) => !w.success)
  if (!failed.length) return { title: "额度估算已更新", type: "success" }
  const all = failed.length === windows.length
  const groups = new Map<string, Set<string>>()
  for (const w of failed) {
    const reason = w.reason?.trim()
    if (!reason) continue
    const labels = groups.get(reason) ?? new Set()
    labels.add(windowLabel(w.windowSeconds))
    groups.set(reason, labels)
  }
  return {
    title: all
      ? "全部额度估算失败"
      : Array.from(
          new Set(failed.map((w) => windowLabel(w.windowSeconds)))
        ).join("、") + " 估算失败",
    description:
      Array.from(groups, ([reason, labels]) =>
        failed.length === 1 && !all
          ? reason
          : [...labels].join("、") + "：" + reason
      ).join("；") || undefined,
    type: all ? "error" : "warning",
  }
}

export type DisplayQuotaWindow = QuotaWindow & {
  windowSeconds: number
  label: "5H" | "7D" | string
}

export function quotaResetLabel(quota: DisplayQuotaWindow) {
  return quota.resetAt
    ? `${formatDate(quota.resetAt, true)} 重置`
    : "重置时间未知"
}

/** 先按明确时长识别；老响应缺时长时才使用 primary/secondary 的兼容位置。 */
export function displayQuotaWindows(
  quota?: AccountQuota
): DisplayQuotaWindow[] {
  if (quota?.status !== "success" || quota.data?.kind !== "windowed") return []
  const candidates: Array<[QuotaWindow | undefined, number]> = [
    [quota.data.primary, 18_000],
    [quota.data.secondary, 604_800],
  ]
  const windows: DisplayQuotaWindow[] = []
  for (const [window, fallbackSeconds] of candidates) {
    if (!window) continue
    const windowSeconds = window.windowSeconds ?? fallbackSeconds
    if (windowSeconds <= 0) continue
    if (
      windows.some(
        (candidate) =>
          candidate.windowSeconds === windowSeconds &&
          candidate.resetAt === window.resetAt
      )
    ) {
      continue
    }
    windows.push({
      ...window,
      windowSeconds,
      label: windowLabel(windowSeconds),
    })
  }
  return windows
}

export function quotaWindowEstimate(
  estimates: QuotaEstimate[],
  window: DisplayQuotaWindow
) {
  if (!window.resetAt) return undefined
  return estimates.find(
    (estimate) =>
      estimate.windowSeconds === window.windowSeconds &&
      estimate.resetAt === window.resetAt
  )
}
