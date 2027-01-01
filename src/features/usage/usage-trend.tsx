import { useMemo } from "react"
import { CartesianGrid, Line, LineChart, XAxis, YAxis } from "recharts"

import {
  ChartContainer,
  ChartLegend,
  ChartLegendContent,
  ChartTooltip,
  ChartTooltipContent,
} from "@/components/ui/chart"
import {
  tokenTickFormatter,
  trendPointsToSeries,
  usageChartConfig,
} from "@/lib/chart"
import type { UsageTrendPoint } from "@/types"

export function UsageTrend({
  data,
  hourly = false,
  className,
}: {
  data: UsageTrendPoint[]
  hourly?: boolean
  className: string
}) {
  const points = useMemo(
    () => trendPointsToSeries(data, hourly),
    [data, hourly]
  )
  return (
    <ChartContainer
      config={usageChartConfig}
      className={className}
      initialDimension={{ width: 600, height: 128 }}
    >
      <LineChart
        data={points}
        margin={{ left: 0, right: 22, top: 8, bottom: 0 }}
      >
        <CartesianGrid vertical={false} strokeDasharray="4 4" />
        <XAxis
          tick={{ fill: "var(--muted-foreground)" }}
          dataKey="date"
          tickLine={false}
          axisLine={false}
          tickMargin={6}
          interval="preserveStartEnd"
          minTickGap={32}
          tickFormatter={
            hourly ? (label: string) => label.slice(-5) : undefined
          }
        />
        <YAxis
          tick={{ fill: "var(--muted-foreground)" }}
          width={56}
          tickCount={3}
          interval="preserveStartEnd"
          tickLine={false}
          axisLine={false}
          tickMargin={8}
          tickFormatter={tokenTickFormatter}
        />
        <ChartTooltip
          cursor={false}
          content={<ChartTooltipContent indicator="line" />}
        />
        <ChartLegend content={<ChartLegendContent />} />
        <Line
          isAnimationActive={false}
          dataKey="input"
          type="linear"
          stroke="var(--color-input)"
          strokeWidth={2}
          dot={points.length === 1}
        />
        <Line
          isAnimationActive={false}
          dataKey="output"
          type="linear"
          stroke="var(--color-output)"
          strokeWidth={2}
          dot={points.length === 1}
        />
        <Line
          isAnimationActive={false}
          dataKey="cache"
          type="linear"
          stroke="var(--color-cache)"
          strokeWidth={1.75}
          strokeDasharray="5 4"
          dot={points.length === 1}
        />
      </LineChart>
    </ChartContainer>
  )
}

export function Metric({
  label,
  value,
  detail,
}: {
  label: string
  value: string
  detail?: string
}) {
  return (
    <div className="flex min-w-0 flex-col gap-1 px-3 first:pl-0 last:pr-0">
      <span className="text-xs text-muted-foreground">{label}</span>
      <span className="text-base font-medium tabular-nums">{value}</span>
      {detail && (
        <span className="text-xs text-muted-foreground tabular-nums">
          {detail}
        </span>
      )}
    </div>
  )
}
