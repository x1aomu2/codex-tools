import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import {
  Add01Icon,
  Delete02Icon,
  Edit02Icon,
  InformationCircleIcon,
  Refresh01Icon,
} from "@hugeicons/core-free-icons"
import { HugeiconsIcon } from "@hugeicons/react"

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog"
import { Button } from "@/components/ui/button"
import {
  Card,
  CardAction,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card"
import { Metric, UsageTrend } from "./usage-trend"
import { Empty, EmptyHeader, EmptyTitle } from "@/components/ui/empty"
import {
  Item,
  ItemActions,
  ItemContent,
  ItemDescription,
  ItemGroup,
  ItemTitle,
} from "@/components/ui/item"
import { Skeleton } from "@/components/ui/skeleton"
import { Spinner } from "@/components/ui/spinner"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { toast } from "@/components/ui/toast"
import {
  cacheHitRate,
  errorMessage,
  formatDate,
  formatInteger,
  formatPercent,
  formatRange,
  formatTokens,
  isSingleDay,
} from "@/lib/format"
import { useAsync } from "@/hooks/use-async"
import { useToday } from "@/hooks/use-today"
import { call } from "@/lib/ipc"
import { createRequestGate } from "@/lib/request-gate"
import type {
  OfficialPricingCatalog,
  Provider,
  PricingRule,
  UsageGroupBy,
  UsageQuery,
  UsageRow,
} from "@/types"

import { periodRange, type UsagePeriod } from "./period"
import { PricingEditor } from "./pricing-editor-dialog"
import {
  pricingSourceLabel,
  pricingSummary,
  usagePrice,
  usageCostSummary,
} from "./pricing"
import { OutputSpeeds, UsageDetail } from "./usage-detail-sheet"

type PricingSync = {
  request: Promise<OfficialPricingCatalog>
  subscribers: Set<() => boolean>
}
let officialPricingSync: PricingSync | undefined

function refreshOfficialPricingOnce(cancelled: () => boolean) {
  if (!officialPricingSync) {
    const request = call("usage_refresh_official_pricing").finally(() => {
      if (officialPricingSync?.request === request)
        officialPricingSync = undefined
    })
    officialPricingSync = { request, subscribers: new Set() }
  }
  officialPricingSync.subscribers.add(cancelled)
  return officialPricingSync
}

function officialPricingCatalogChanged(
  previous: OfficialPricingCatalog | undefined,
  next: OfficialPricingCatalog
) {
  return (
    next.usageRepriced ||
    !previous ||
    previous.contentSha256 !== next.contentSha256
  )
}

export function UsagePage({
  refreshRevision,
  period,
  groupBy,
  onRefresh,
  providers,
}: {
  refreshRevision: number
  onRefresh: () => void
  period: UsagePeriod
  groupBy: UsageGroupBy
  providers: Provider[]
}) {
  const [tab, setTab] = useState("details")
  const [selection, setSelection] = useState<{
    row: UsageRow
    query: UsageQuery
    refreshRevision: number
  }>()
  const [ruleOpen, setRuleOpen] = useState(false)
  const [editingRule, setEditingRule] = useState<PricingRule>()
  const [deleteTarget, setDeleteTarget] = useState<PricingRule>()
  const [busy, setBusy] = useState(false)
  const [pricingMutation, setPricingMutation] = useState<string>()
  const pricingMutationActive = useRef(false)
  const [officialCatalog, setOfficialCatalog] =
    useState<OfficialPricingCatalog>()
  const [officialPricingError, setOfficialPricingError] = useState<string>()
  const [staleOverview, setStaleOverview] = useState<{
    query: UsageQuery
    title: string
    message: string
  }>()
  const [scanFailure, setScanFailure] = useState<{
    query: UsageQuery
    message: string
  }>()
  const [syncing, setSyncing] = useState(true)
  const [overviewRequestGate] = useState(createRequestGate)
  const mounted = useRef(true)
  const currentScan = useRef<
    ReturnType<typeof overviewRequestGate.begin> | undefined
  >(undefined)

  useEffect(() => {
    mounted.current = true
    return () => {
      mounted.current = false
      overviewRequestGate.invalidate()
    }
  }, [overviewRequestGate])

  const today = useToday()
  const range = useMemo(() => periodRange(period, today), [period, today])
  const query = useMemo(() => ({ range, groupBy }), [range, groupBy])
  const hourly = isSingleDay(range)
  const activeQuery = useRef(query)
  useEffect(() => {
    activeQuery.current = query
    overviewRequestGate.invalidate()
  }, [overviewRequestGate, query])

  const fetchOverview = useCallback(
    () => call("usage_get_overview", { query }),
    [query]
  )
  const {
    data: overview,
    error: overviewError,
    mutate: setOverview,
    clear: clearOverview,
  } = useAsync(
    fetchOverview,
    {
      requestGate: overviewRequestGate,
      onSuccess: () => setStaleOverview(undefined),
    },
    refreshRevision
  )
  const subscriptions = overview?.subscriptionRows
  const hasSubscriptions = Boolean(subscriptions?.length)

  useEffect(() => {
    clearOverview()
  }, [clearOverview, query])

  const selected =
    selection?.query === query && selection.refreshRevision === refreshRevision
      ? selection.row
      : undefined

  // A refresh started before a successful delete may still contain the retired ID.
  const retiredRules = useRef(new Set<string>())
  const fetchRules = useCallback(async () => {
    const rows = await call("usage_list_pricing_rules", {})
    return rows.filter((row) => !retiredRules.current.has(row.id))
  }, [])
  const {
    data: rules,
    error: rulesError,
    mutate: setRules,
    pending: rulesPending,
  } = useAsync(fetchRules, undefined, refreshRevision)
  const rulesUnavailable = rulesPending || Boolean(rulesError) || !rules

  // A pricing refresh and a rule mutation can finish together. Keep one
  // reader per active query and repeat it once for any intervening changes.
  const reloadJob = useRef<
    | {
        query: UsageQuery
        again: boolean
        promise: Promise<void>
      }
    | undefined
  >(undefined)
  const reloadOverview = useCallback(
    (requestedQuery: UsageQuery) => {
      if (!mounted.current || activeQuery.current !== requestedQuery)
        return Promise.resolve()
      const pending = reloadJob.current
      if (pending?.query === requestedQuery) {
        pending.again = true
        return pending.promise
      }
      const job = {
        query: requestedQuery,
        again: false,
        promise: Promise.resolve().then(read),
      }
      reloadJob.current = job
      return job.promise

      async function read() {
        try {
          while (mounted.current && activeQuery.current === requestedQuery) {
            const request = overviewRequestGate.begin("background")
            if (!overviewRequestGate.isCurrent(request)) {
              await overviewRequestGate.waitForChange()
              continue
            }
            job.again = false
            try {
              const next = await call("usage_get_overview", {
                query: requestedQuery,
              })
              if (
                !job.again &&
                mounted.current &&
                overviewRequestGate.isCurrent(request) &&
                activeQuery.current === requestedQuery
              ) {
                setSelection(undefined)
                setOverview(next)
                setStaleOverview(undefined)
                return
              }
            } catch (reason) {
              if (!job.again && overviewRequestGate.isCurrent(request))
                throw reason
            } finally {
              overviewRequestGate.finish(request)
            }
          }
        } finally {
          if (reloadJob.current === job) reloadJob.current = undefined
        }
      }
    },
    [overviewRequestGate, setOverview]
  )

  const syncOfficialPricing = useCallback(
    async (
      previous?: OfficialPricingCatalog,
      backgroundCancelled?: () => boolean
    ) => {
      const cancelled = () => backgroundCancelled?.() ?? !mounted.current
      let sync: PricingSync | undefined
      function reportError(message: string) {
        if (!cancelled()) setOfficialPricingError(message)
        // A remounted page may have taken over the same pending request.
        else if (
          !backgroundCancelled &&
          !Array.from(sync?.subscribers ?? []).some((gone) => !gone())
        )
          toast.add({
            title: "官方价格同步失败",
            description: message,
            type: "error",
          })
      }
      try {
        sync = refreshOfficialPricingOnce(cancelled)
        const catalog = await sync.request
        if (cancelled()) {
          if (catalog.apiRefreshError) reportError(catalog.apiRefreshError)
          return
        }
        setOfficialCatalog(
          catalog.apiRefreshError && previous?.fetchedAtMs ? previous : catalog
        )
        setOfficialPricingError(catalog.apiRefreshError ?? undefined)
        if (officialPricingCatalogChanged(previous, catalog)) {
          const requested = activeQuery.current
          try {
            await reloadOverview(requested)
          } catch (reason) {
            if (!cancelled() && requested === activeQuery.current)
              setStaleOverview({
                query: requested,
                title: "费用概览刷新失败，费用可能未更新",
                message: errorMessage(reason),
              })
          }
        }
      } catch (reason) {
        reportError(errorMessage(reason))
      } finally {
        if (!cancelled()) setSyncing(false)
      }
    },
    [reloadOverview]
  )
  useEffect(() => {
    let cancelled = false
    void (async () => {
      let cached: OfficialPricingCatalog | undefined
      try {
        cached = await call("usage_get_official_pricing")
      } catch {
        /* Recover with the network refresh. */
      }
      if (cancelled) return
      if (cached) setOfficialCatalog(cached)
      await syncOfficialPricing(cached, () => cancelled)
    })()
    return () => {
      cancelled = true
    }
  }, [syncOfficialPricing])
  const refreshUsage = async () => {
    if (currentScan.current) return
    setSelection(undefined)
    const requestedQuery = query
    const request = overviewRequestGate.begin("scan")
    currentScan.current = request
    setBusy(true)
    try {
      const next = await call("usage_refresh", { query: requestedQuery })
      if (!mounted.current || activeQuery.current !== requestedQuery) {
        if (next.warnings.length)
          toast.add({
            title: "部分用量日志未能完整读取",
            description: next.warnings[0]?.message,
            type: "warning",
          })
        return
      }
      if (!overviewRequestGate.isCurrent(request)) return
      setScanFailure(undefined)
      setOverview(next)
      setStaleOverview(undefined)
      if (!next.warnings.length)
        toast.add({ title: "用量已刷新", type: "success" })
    } catch (reason) {
      const message = errorMessage(reason)
      if (!mounted.current || activeQuery.current !== requestedQuery) {
        toast.add({
          title: "用量扫描失败",
          description: message,
          type: "error",
        })
      } else if (overviewRequestGate.isCurrent(request)) {
        setScanFailure({ query: requestedQuery, message })
      }
    } finally {
      overviewRequestGate.finish(request)
      if (mounted.current && currentScan.current === request) {
        currentScan.current = undefined
        setBusy(false)
      }
    }
  }

  const deleteRule = async (id: string) => {
    if (pricingMutationActive.current || rulesPending) return
    if (
      !deleteTarget ||
      rulesError ||
      !rules?.some(
        (r) =>
          r.id === id &&
          r.version === deleteTarget.version &&
          r.updatedAtMs === deleteTarget.updatedAtMs
      )
    ) {
      setDeleteTarget(undefined)
      toast.add({ title: "价格规则已变化，请重新确认", type: "warning" })
      return
    }
    pricingMutationActive.current = true
    setPricingMutation(id)
    try {
      await call("usage_delete_pricing_rule", { id })
      retiredRules.current.add(id)
      setDeleteTarget(undefined)
      setRules((current) => (current ?? []).filter((rule) => rule.id !== id))
      try {
        await call("usage_reprice", { range: query.range })
      } catch (reason) {
        toast.add({
          title: "规则已删除，重新计价失败",
          description: errorMessage(reason),
          type: "warning",
        })
        return
      }
      const current = activeQuery.current
      if (
        current.range.startAtMs < query.range.endAtMs &&
        query.range.startAtMs < current.range.endAtMs
      ) {
        try {
          await reloadOverview(current)
        } catch (reason) {
          if (mounted.current && current === activeQuery.current)
            setStaleOverview({
              query: current,
              title: "规则已删除并重新计价，费用概览刷新失败",
              message: errorMessage(reason),
            })
          return
        }
      }
      if (mounted.current)
        toast.add({ title: "价格规则已删除并重算", type: "success" })
    } catch (reason) {
      toast.add({
        title: "价格规则删除失败",
        description: errorMessage(reason),
        type: "error",
      })
    } finally {
      pricingMutationActive.current = false
      if (mounted.current) setPricingMutation(undefined)
    }
  }

  const openNewRule = () => {
    setEditingRule(undefined)
    setRuleOpen(true)
  }

  const openEditRule = (rule: PricingRule) => {
    setEditingRule(rule)
    setRuleOpen(true)
  }

  const cacheRows = useMemo(
    () =>
      overview?.rows.filter(
        (row) =>
          row.tokens.cachedInputTokens > 0 ||
          row.tokens.cacheWriteInputTokens > 0
      ) ?? [],
    [overview]
  )
  const modelOptions = useMemo(
    () =>
      [...new Set(overview?.models ?? [])]
        .filter(Boolean)
        .sort((left, right) => left.localeCompare(right)),
    [overview]
  )

  if (!overview && overviewError)
    return (
      <div className="min-h-full px-3 pt-1 pb-3">
        <Alert variant="destructive">
          <HugeiconsIcon icon={InformationCircleIcon} />
          <AlertTitle>无法读取用量</AlertTitle>
          <AlertDescription>{overviewError}</AlertDescription>
        </Alert>
      </div>
    )

  if (!overview)
    return (
      <div
        className="grid min-h-full grid-rows-[164px_minmax(208px,1fr)] gap-3 px-3 pt-1 pb-3"
        role="status"
        aria-busy="true"
      >
        <span className="sr-only">正在读取用量</span>
        <Skeleton className="rounded-2xl" />
        <Skeleton className="rounded-2xl" />
      </div>
    )

  return (
    <div className="flex min-h-full flex-col gap-3 px-3 pt-1 pb-3">
      {scanFailure?.query === query && (
        <Alert variant="destructive">
          <HugeiconsIcon icon={InformationCircleIcon} />
          <AlertTitle>用量刷新失败，仍显示上次数据</AlertTitle>
          <AlertDescription>{scanFailure.message}</AlertDescription>
        </Alert>
      )}
      {(staleOverview?.query === query || overviewError) && (
        <Alert variant="destructive">
          <HugeiconsIcon icon={InformationCircleIcon} />
          <AlertTitle>
            {staleOverview?.query === query
              ? staleOverview.title
              : "用量刷新失败，仍显示上次数据"}
          </AlertTitle>
          <AlertDescription>
            {staleOverview?.query === query
              ? staleOverview.message
              : overviewError}
          </AlertDescription>
        </Alert>
      )}
      {overview.warnings.length > 0 && (
        <Alert>
          <HugeiconsIcon icon={InformationCircleIcon} />
          <AlertTitle>部分用量日志未能完整读取</AlertTitle>
          <AlertDescription>
            {overview.warnings.map((warning, index) => (
              <div key={index}>{warning.message}</div>
            ))}
          </AlertDescription>
        </Alert>
      )}
      {rulesError && (
        <Alert variant="destructive">
          <HugeiconsIcon icon={InformationCircleIcon} />
          <AlertTitle>无法读取价格规则</AlertTitle>
          <AlertDescription>{rulesError}</AlertDescription>
        </Alert>
      )}
      <Card size="sm" className="shrink-0">
        <CardHeader className="flex flex-wrap items-center gap-x-3">
          <CardTitle>用量趋势</CardTitle>
          <CardDescription className="text-xs tabular-nums">
            {formatRange(overview.range)} ·{" "}
            {overview.lastRefreshedAtMs
              ? `扫描于 ${formatDate(overview.lastRefreshedAtMs, true)}`
              : "尚未扫描"}
          </CardDescription>
          <CardAction className="ml-auto">
            <Button
              size="sm"
              variant="outline"
              disabled={busy}
              onClick={() => void refreshUsage()}
            >
              {busy ? (
                <Spinner data-icon="inline-start" />
              ) : (
                <HugeiconsIcon icon={Refresh01Icon} data-icon="inline-start" />
              )}
              扫描
            </Button>
          </CardAction>
        </CardHeader>
        <CardContent className="flex flex-col gap-3">
          <UsageTrend
            data={overview.trendPoints}
            hourly={hourly}
            className="aspect-auto h-32 w-full tabular-nums"
          />
          <div className="grid grid-cols-4 divide-x divide-border">
            <Metric
              label="总 Token"
              value={formatTokens(overview.totals.tokens.totalTokens)}
            />
            <Metric
              label="请求"
              value={formatInteger(overview.totals.requests)}
            />
            <Metric
              label="缓存命中"
              value={formatPercent(cacheHitRate(overview.totals.tokens))}
            />
            <Metric {...usageCostSummary(overview)} />
          </div>
        </CardContent>
      </Card>

      <Tabs
        value={tab}
        onValueChange={setTab}
        className="flex flex-1 flex-col gap-1 px-3"
      >
        <div className="flex items-center justify-between gap-2 border-b">
          <TabsList variant="line">
            <TabsTrigger value="details">明细</TabsTrigger>
            <TabsTrigger value="cache">缓存</TabsTrigger>
            <TabsTrigger value="pricing">价格规则</TabsTrigger>
          </TabsList>
          {tab === "pricing" && (
            <Button
              size="sm"
              disabled={Boolean(pricingMutation || rulesUnavailable)}
              onClick={openNewRule}
            >
              <HugeiconsIcon icon={Add01Icon} data-icon="inline-start" />
              添加规则
            </Button>
          )}
        </div>
        <TabsContent value="details" className="mt-0">
          {overview.rows.length ? (
            <ItemGroup className="gap-0! divide-y">
              {overview.rows.map((row) => (
                <Item
                  key={row.key}
                  size="xs"
                  variant="row"
                  className="flex-nowrap"
                  render={<button type="button" />}
                  onClick={() => setSelection({ row, query, refreshRevision })}
                >
                  <ItemContent>
                    <ItemTitle>
                      <span className="truncate">
                        {groupBy === "model" ? row.model : row.sourceName}
                      </span>
                    </ItemTitle>
                    <div className="flex flex-wrap items-baseline gap-x-3 gap-y-0.5">
                      <ItemDescription>
                        {formatInteger(row.requests)} 次请求
                      </ItemDescription>
                      <OutputSpeeds rows={row.outputSpeeds} compact />
                    </div>
                  </ItemContent>
                  <ItemActions className="text-right">
                    <div>
                      <div className="font-medium tabular-nums">
                        {usagePrice(row)}
                      </div>
                      <div className="text-xs text-muted-foreground tabular-nums">
                        {formatTokens(row.tokens.totalTokens)} Token
                      </div>
                    </div>
                  </ItemActions>
                </Item>
              ))}
            </ItemGroup>
          ) : (
            <Empty>
              <EmptyHeader>
                <EmptyTitle>暂无用量</EmptyTitle>
              </EmptyHeader>
            </Empty>
          )}
        </TabsContent>
        <TabsContent value="pricing" className="mt-0">
          <div className="flex items-center justify-between gap-3 border-b py-3">
            <div className="flex min-w-0 flex-col gap-1">
              <div className="flex flex-wrap items-baseline gap-x-2 text-sm font-medium">
                {hasSubscriptions
                  ? "OpenAI 官方 API 参考价格"
                  : "OpenAI 官方参考价格"}
                {(officialCatalog || !officialPricingError) && (
                  <span className="text-xs font-normal text-muted-foreground">
                    {!officialCatalog
                      ? "读取中"
                      : officialCatalog.status === "waiting"
                        ? "待同步"
                        : `${officialCatalog.modelCount} 个模型`}
                    {officialCatalog?.fetchedAtMs
                      ? ` · 上次同步 ${formatDate(officialCatalog.fetchedAtMs, true)}`
                      : null}
                  </span>
                )}
              </div>
              {officialPricingError && (
                <p
                  role="alert"
                  className="text-xs wrap-anywhere text-destructive"
                >
                  同步失败：{officialPricingError}
                </p>
              )}
              {overview.subscriptionPricingWarning && hasSubscriptions && (
                <p className="text-xs text-muted-foreground">
                  {overview.subscriptionPricingWarning}
                </p>
              )}
            </div>
            <Button
              size="sm"
              variant="outline"
              disabled={syncing}
              onClick={() => {
                setSyncing(true)
                void syncOfficialPricing(officialCatalog)
              }}
            >
              {syncing && <Spinner data-icon="inline-start" />}
              {officialPricingError ? "重试" : "同步"}
            </Button>
          </div>
          {!rules ? (
            rulesError ? null : (
              <Skeleton className="h-24 rounded-xl" />
            )
          ) : rules.length ? (
            <ItemGroup className="gap-0! divide-y">
              {rules.map((rule) => {
                const source = pricingSourceLabel(rule, providers)
                const label = `${rule.modelPattern}，${source}`
                return (
                  <Item
                    key={rule.id}
                    size="xs"
                    variant="row"
                    className="flex-nowrap"
                  >
                    <ItemContent>
                      <ItemTitle className="line-clamp-none wrap-anywhere">
                        {rule.modelPattern}
                      </ItemTitle>
                      <ItemDescription className="line-clamp-none wrap-anywhere">
                        {source} · {pricingSummary(rule)}
                      </ItemDescription>
                    </ItemContent>
                    <ItemActions>
                      <Button
                        size="icon-sm"
                        variant="ghost"
                        aria-label={`编辑规则：${label}`}
                        disabled={Boolean(pricingMutation || rulesUnavailable)}
                        onClick={() => openEditRule(rule)}
                      >
                        <HugeiconsIcon icon={Edit02Icon} />
                      </Button>
                      <Button
                        size="icon-sm"
                        variant="ghost"
                        aria-label={`删除规则：${label}`}
                        disabled={Boolean(pricingMutation || rulesUnavailable)}
                        onClick={() => setDeleteTarget(rule)}
                      >
                        {pricingMutation === rule.id ? (
                          <Spinner />
                        ) : (
                          <HugeiconsIcon icon={Delete02Icon} />
                        )}
                      </Button>
                    </ItemActions>
                  </Item>
                )
              })}
            </ItemGroup>
          ) : (
            <Empty>
              <EmptyHeader>
                <EmptyTitle>暂无自定义价格规则</EmptyTitle>
              </EmptyHeader>
            </Empty>
          )}
        </TabsContent>
        <TabsContent value="cache" className="mt-0">
          {cacheRows.length ? (
            <>
              <div className="pt-2 pr-3 text-right text-xs text-muted-foreground">
                命中率
              </div>
              <ItemGroup className="gap-0! divide-y">
                {cacheRows.map((row) => (
                  <Item
                    key={row.key}
                    size="xs"
                    variant="row"
                    className="flex-nowrap"
                    render={<button type="button" />}
                    onClick={() =>
                      setSelection({ row, query, refreshRevision })
                    }
                  >
                    <ItemContent>
                      <ItemTitle>
                        {groupBy === "model" ? row.model : row.sourceName}
                      </ItemTitle>
                      <ItemDescription>
                        读取 {formatTokens(row.tokens.cachedInputTokens)} · 写入{" "}
                        {formatTokens(row.tokens.cacheWriteInputTokens)}
                      </ItemDescription>
                    </ItemContent>
                    <ItemActions className="text-right">
                      <div className="font-medium tabular-nums">
                        <span className="sr-only">命中率 </span>
                        {formatPercent(cacheHitRate(row.tokens))}
                      </div>
                    </ItemActions>
                  </Item>
                ))}
              </ItemGroup>
            </>
          ) : (
            <Empty>
              <EmptyHeader>
                <EmptyTitle>暂无缓存数据</EmptyTitle>
              </EmptyHeader>
            </Empty>
          )}
        </TabsContent>
      </Tabs>

      <UsageDetail
        row={selected}
        subscriptions={subscriptions}
        groupBy={groupBy}
        onOpenChange={(open) => !open && setSelection(undefined)}
      />
      <AlertDialog
        open={Boolean(deleteTarget)}
        onOpenChange={(open) => {
          if (!open && !pricingMutation) setDeleteTarget(undefined)
        }}
      >
        <AlertDialogContent aria-busy={Boolean(pricingMutation)}>
          <AlertDialogHeader>
            <AlertDialogTitle className="break-all">
              删除{deleteTarget && pricingSourceLabel(deleteTarget, providers)}
              的价格规则“{deleteTarget?.modelPattern}”？
            </AlertDialogTitle>
            <AlertDialogDescription>
              将重算 {formatRange(query.range)} 的历史费用估算。此操作无法撤销。
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel disabled={Boolean(pricingMutation)}>
              取消
            </AlertDialogCancel>
            <AlertDialogAction
              variant="destructive"
              disabled={Boolean(pricingMutation || rulesUnavailable)}
              onClick={() => deleteTarget && void deleteRule(deleteTarget.id)}
            >
              {pricingMutation && <Spinner data-icon="inline-start" />}
              删除并重算
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
      <PricingEditor
        key={`${ruleOpen ? "open" : "closed"}-${editingRule?.id ?? "new"}`}
        open={ruleOpen}
        range={query.range}
        modelOptions={modelOptions}
        providers={providers}
        rules={rules ?? []}
        rulesUnavailable={rulesUnavailable}
        editingRule={editingRule}
        onOpenChange={(open) => {
          setRuleOpen(open)
          if (!open) setEditingRule(undefined)
        }}
        onSaved={() => {
          setRuleOpen(false)
          setEditingRule(undefined)
          onRefresh()
        }}
      />
    </div>
  )
}
