import { Progress } from "@/components/ui/progress"
import { quotaResetLabel, type DisplayQuotaWindow } from "./quota-estimate"

export function QuotaWindow({
  quota,
  estimate,
}: {
  quota: DisplayQuotaWindow
  estimate?: string
}) {
  return (
    <div className="flex min-w-0 flex-col gap-1.5">
      <div className="flex min-w-0 flex-wrap items-baseline justify-between gap-1.5">
        <span className="text-sm font-medium">{quota.label}</span>
        <span className="font-medium tabular-nums">
          {quota.remainingPercent.toFixed(1)}% 可用
        </span>
      </div>
      <Progress
        value={quota.remainingPercent}
        className="gap-0 [&_[data-slot=progress-track]]:h-1"
        aria-label={`${quota.label} Token 可用额度`}
      />
      <div className="flex flex-wrap items-baseline gap-x-1 text-xs text-muted-foreground">
        <span>{quotaResetLabel(quota)}</span>
        {estimate && <span>· {estimate}</span>}
      </div>
    </div>
  )
}
