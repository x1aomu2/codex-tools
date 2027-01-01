import { useMemo, useState } from "react"
import { Item, ItemGroup } from "@/components/ui/item"
import {
  Progress,
  ProgressLabel,
  ProgressValue,
} from "@/components/ui/progress"
import { Separator } from "@/components/ui/separator"
import {
  Sheet,
  SheetBody,
  SheetContent,
  SheetHeader,
  SheetTitle,
} from "@/components/ui/sheet"
import { regularOutputTokens } from "@/lib/chart"
import { cacheHitRate, formatInteger, formatPercent } from "@/lib/format"
import type {
  OutputSpeed,
  SubscriptionUsageRow,
  UsageGroupBy,
  UsageRow,
} from "@/types"
import { formatMultiplier, speedLabel, usagePrice } from "./pricing"

function rateLabel({ tokens, durationMs }: OutputSpeed) {
  const rate = (tokens * 1000) / durationMs
  return `${rate < 0.1 ? "<0.1" : rate.toFixed(1)} token/s`
}

function outputTier(tier: string) {
  return tier === "standard"
    ? "普通"
    : tier === "unknown"
      ? "档位未知"
      : speedLabel(tier)
}

export function OutputSpeeds({
  rows = [],
  compact = false,
}: {
  rows?: OutputSpeed[]
  compact?: boolean
}) {
  const measured = rows.filter(
    (r) =>
      Number.isFinite(r.durationMs) &&
      r.durationMs > 0 &&
      Number.isFinite(r.tokens) &&
      r.tokens > 0 &&
      r.samples > 0
  )
  if (compact) {
    if (!measured.length) return null
    return (
      <div
        aria-label="正文输出速度"
        className="flex min-w-0 flex-wrap gap-x-3 gap-y-0.5 text-xs tabular-nums"
      >
        {measured.map((entry) => (
          <span
            key={entry.tier}
            className="wrap-anywhere text-muted-foreground"
          >
            {outputTier(entry.tier)}{" "}
            <span className="font-medium whitespace-nowrap text-foreground">
              {rateLabel(entry)}
            </span>
            {entry.tier !== "unknown" &&
              entry.confirmed < entry.samples &&
              (entry.confirmed === 0 ? " · 按设置" : " · 部分按设置")}
          </span>
        ))}
      </div>
    )
  }
  return (
    <section
      className="flex shrink-0 flex-col gap-1.5"
      aria-label="正文输出速度"
    >
      <div className="flex items-baseline justify-between text-xs text-muted-foreground">
        <span>正文输出速度</span>
        {!measured.length && <span>暂无有效计时</span>}
      </div>
      {measured.map((entry) => (
        <div
          key={entry.tier}
          className="flex items-baseline justify-between gap-2 tabular-nums"
        >
          <div className="flex min-w-0 flex-wrap items-baseline gap-x-2">
            <span className="wrap-anywhere">{outputTier(entry.tier)}</span>
            <span className="text-xs text-muted-foreground">
              {formatInteger(entry.samples)} 条
              {entry.tier !== "unknown" &&
                entry.confirmed < entry.samples &&
                (entry.confirmed === 0
                  ? " · 按设置"
                  : ` · ${formatInteger(entry.samples - entry.confirmed)} 条按设置`)}
            </span>
          </div>
          <span className="shrink-0 font-medium">{rateLabel(entry)}</span>
        </div>
      ))}
    </section>
  )
}

function tierSource(row: SubscriptionUsageRow) {
  const requested = row.requestedTier && speedLabel(row.requestedTier)
  if (!row.actualTier) return requested ? "按设置估算" : null
  const actual = speedLabel(row.actualTier)
  return requested && requested !== actual
    ? `设置 ${requested}，实际 ${actual}`
    : "档位已确认"
}

function SpeedBreakdown({
  rows,
  groupBy,
}: {
  rows: SubscriptionUsageRow[]
  groupBy: UsageGroupBy
}) {
  return (
    <section className="flex shrink-0 flex-col gap-2" aria-label="官方账号用量">
      <div className="flex items-center justify-between text-xs text-muted-foreground">
        <span>官方账号用量</span>
        <span>API 参考价</span>
      </div>
      <ItemGroup className="gap-0! divide-y">
        {rows.map((row) => (
          <Item
            key={row.key}
            size="xs"
            variant="row"
            className="flex-col flex-nowrap items-stretch gap-1"
          >
            <div className="flex flex-wrap items-center justify-between gap-1 font-medium">
              <span className="wrap-anywhere">{speedLabel(row.speed)}</span>
              <span className="tabular-nums">{usagePrice(row)}</span>
            </div>
            <div className="flex flex-wrap justify-between gap-x-2 text-xs tabular-nums">
              <span>
                {formatInteger(row.tokens.totalTokens)} Token ·{" "}
                {formatInteger(row.requests)} 次
              </span>
              {row.status === "free" ? (
                <span>套餐免费</span>
              ) : row.includedMultiplierTenths != null ? (
                <span>
                  套餐 {formatMultiplier(row.includedMultiplierTenths)}
                </span>
              ) : null}
            </div>
            <div className="text-xs wrap-anywhere text-muted-foreground">
              {[
                groupBy === "model" ? row.sourceName : row.model,
                row.planType,
                tierSource(row),
              ]
                .filter(Boolean)
                .join(" · ")}
            </div>
          </Item>
        ))}
      </ItemGroup>
    </section>
  )
}

export function UsageDetail({
  row,
  groupBy,
  subscriptions,
  onOpenChange,
}: {
  row?: UsageRow
  groupBy: UsageGroupBy
  subscriptions?: SubscriptionUsageRow[]
  onOpenChange: (open: boolean) => void
}) {
  const [lastRow, setLastRow] = useState<UsageRow>()
  if (row && row !== lastRow) setLastRow(row)
  const display = row ?? lastRow
  const speeds = useMemo(() => {
    if (!display || !subscriptions || display.sourceKind === "provider")
      return []
    // 按模型汇总可包含多个来源，按账号汇总只匹配官方账号的规范 ID。
    return subscriptions.filter((entry) =>
      groupBy === "model"
        ? entry.model === display.model
        : display.sourceKind === "official" &&
          entry.accountId === display.accountId
    )
  }, [display, groupBy, subscriptions])

  if (!display) return null
  const hitRate = cacheHitRate(display.tokens)
  const details = [
    ["输入（含缓存）", display.tokens.inputTokens],
    ["缓存输入", display.tokens.cachedInputTokens],
    ["缓存写入", display.tokens.cacheWriteInputTokens],
    [
      "普通输出",
      regularOutputTokens(
        display.tokens.outputTokens,
        display.tokens.reasoningOutputTokens
      ),
    ],
    ["推理输出", display.tokens.reasoningOutputTokens],
  ] as const
  return (
    <Sheet open={Boolean(row)} onOpenChange={onOpenChange}>
      <SheetContent
        className={
          speeds.length || display.outputSpeeds?.length
            ? "data-[side=right]:w-88"
            : undefined
        }
      >
        <SheetHeader>
          <SheetTitle className="wrap-anywhere">
            {groupBy === "model" ? display.model : display.sourceName}
          </SheetTitle>
        </SheetHeader>
        <SheetBody className="gap-2">
          <div className="flex flex-wrap items-center justify-between gap-1 font-medium tabular-nums">
            <span>{formatInteger(display.tokens.totalTokens)} Token</span>
            <span>{usagePrice(display)}</span>
          </div>
          <Separator />
          <OutputSpeeds rows={display.outputSpeeds} />
          {speeds.length > 0 && (
            <>
              <Separator />
              <SpeedBreakdown rows={speeds} groupBy={groupBy} />
            </>
          )}
          <Progress value={hitRate ?? 0}>
            <ProgressLabel>缓存命中率</ProgressLabel>
            <ProgressValue>{() => formatPercent(hitRate)}</ProgressValue>
          </Progress>
          <dl className="mt-1 divide-y text-sm">
            {details.map(([label, value]) => (
              <div
                key={label}
                className="flex items-baseline justify-between gap-3 py-1.5"
              >
                <dt className="text-muted-foreground">{label}</dt>
                <dd className="font-medium tabular-nums">
                  {formatInteger(value)}
                </dd>
              </div>
            ))}
          </dl>
        </SheetBody>
      </SheetContent>
    </Sheet>
  )
}
