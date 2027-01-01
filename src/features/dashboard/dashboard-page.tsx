import { useCallback } from "react"
import { InformationCircleIcon } from "@hugeicons/core-free-icons"
import { HugeiconsIcon } from "@hugeicons/react"

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card"
import { Metric, UsageTrend } from "@/features/usage/usage-trend"
import { usageCostSummary } from "@/features/usage/pricing"
import { QuotaWindow } from "@/features/providers/quota-window"
import { Skeleton } from "@/components/ui/skeleton"
import {
  formatInteger,
  formatTokens,
  todayRange,
  tokenInput,
} from "@/lib/format"
import { useAsync } from "@/hooks/use-async"
import { call } from "@/lib/ipc"
import type { Dashboard } from "@/types"
import { displayQuotaWindows } from "@/features/providers/quota-estimate"

export function DashboardPage({
  dashboard,
  refreshRevision,
}: {
  dashboard?: Dashboard
  refreshRevision: number
}) {
  const fetchUsage = useCallback(
    () =>
      call("usage_get_overview", {
        query: { range: todayRange(7), groupBy: "model" },
      }),
    []
  )
  const { data: usage, error } = useAsync(
    fetchUsage,
    undefined,
    refreshRevision
  )

  const quotaWindows = displayQuotaWindows(dashboard?.activeQuota).sort(
    (left, right) => left.windowSeconds - right.windowSeconds
  )

  if (!dashboard || (!usage && !error)) {
    return (
      <div
        className="grid min-h-full grid-rows-[80px_minmax(240px,1fr)] gap-3 px-3 pt-1 pb-3"
        role="status"
        aria-busy="true"
      >
        <span className="sr-only">正在读取概览</span>
        <Skeleton className="rounded-2xl" />
        <Skeleton className="rounded-2xl" />
      </div>
    )
  }

  if (!usage) {
    return (
      <div className="min-h-full px-3 pt-1 pb-3">
        <Alert variant="destructive">
          <HugeiconsIcon icon={InformationCircleIcon} />
          <AlertTitle>无法读取概览用量</AlertTitle>
          <AlertDescription>{error}</AlertDescription>
        </Alert>
      </div>
    )
  }

  return (
    <div className="flex min-h-full flex-col gap-3 px-3 pt-1 pb-3">
      {error && (
        <Alert variant="destructive">
          <HugeiconsIcon icon={InformationCircleIcon} />
          <AlertTitle>数据刷新失败</AlertTitle>
          <AlertDescription>{error}</AlertDescription>
        </Alert>
      )}

      {dashboard.activeKind === "official" && (
        <section aria-label="当前连接可用额度" className="shrink-0 px-3 py-2">
          <div
            className={
              quotaWindows.length > 1
                ? "grid min-w-0 grid-cols-2 gap-6"
                : "grid min-w-0 gap-3"
            }
          >
            {quotaWindows.length ? (
              quotaWindows.map((quota) => (
                <QuotaWindow
                  key={`${quota.windowSeconds}-${quota.resetAt ?? "missing"}`}
                  quota={quota}
                />
              ))
            ) : (
              <p className="text-xs text-muted-foreground">
                {dashboard.activeQuota?.error || "额度暂不可用"}
              </p>
            )}
          </div>
        </section>
      )}
      <Card size="sm" className="shrink-0">
        <CardHeader>
          <CardTitle>最近 7 天</CardTitle>
        </CardHeader>
        <CardContent className="flex flex-col gap-3">
          <div className="grid grid-cols-[minmax(0,2fr)_minmax(0,1fr)_minmax(0,1fr)] gap-y-2">
            <Metric
              label="总 Token"
              value={formatTokens(usage.totals.tokens.totalTokens)}
              detail={`输入 ${formatTokens(tokenInput(usage.totals.tokens))} · 输出 ${formatTokens(usage.totals.tokens.outputTokens)}`}
            />
            <Metric label="请求" value={formatInteger(usage.totals.requests)} />
            <Metric {...usageCostSummary(usage)} />
          </div>
          <UsageTrend
            data={usage.trendPoints}
            className="aspect-auto h-[clamp(9rem,34dvh,16rem)] w-full tabular-nums"
          />
        </CardContent>
      </Card>
    </div>
  )
}
