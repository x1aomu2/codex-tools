import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import { isTauri } from "@tauri-apps/api/core"
import { InformationCircleIcon, Wrench01Icon } from "@hugeicons/core-free-icons"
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
  CardFooter,
  CardHeader,
  CardTitle,
} from "@/components/ui/card"
import { Empty, EmptyHeader, EmptyTitle } from "@/components/ui/empty"
import {
  Item,
  ItemActions,
  ItemContent,
  ItemDescription,
  ItemGroup,
  ItemTitle,
} from "@/components/ui/item"
import {
  Pagination,
  PaginationContent,
  PaginationItem,
  PaginationNext,
  PaginationPrevious,
} from "@/components/ui/pagination"
import { Skeleton } from "@/components/ui/skeleton"
import { Spinner } from "@/components/ui/spinner"
import { toast } from "@/components/ui/toast"
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group"
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip"
import { errorMessage, formatDate, formatInteger } from "@/lib/format"
import { useAsync } from "@/hooks/use-async"
import { call } from "@/lib/ipc"
import type {
  SessionRepairPreview,
  Session,
  SessionAction,
  SessionDeletePreview,
  SessionSyncStatus,
} from "@/types"

const pageSize = 6

const providerName = (value: string) =>
  value === "custom"
    ? "第三方 API"
    : value === "openai"
      ? "OpenAI"
      : value || "未指定"
function completionTitle(action: SessionAction) {
  return action === "delete"
    ? "会话已永久删除"
    : action === "archive"
      ? "会话已归档"
      : "已取消归档"
}
type PendingSession = {
  id: string
  title: string
  message: string
}
function affectedLabels(threads: { title: string; id: string }[]) {
  const names = new Set<string>()
  const duplicates = new Set<string>()
  for (const thread of threads) {
    const name = thread.title.trim()
    if (names.has(name)) duplicates.add(name)
    names.add(name)
  }
  return (item: { title: string; id: string }) => {
    const name = item.title.trim()
    return !name || duplicates.has(name)
      ? (name || "未命名会话") + " · " + item.id
      : name
  }
}
export function SessionsPage({
  refreshRevision,
  query,
  onViewChange,
  onRefresh,
}: {
  refreshRevision: number
  onRefresh: () => void
  query: string
  onViewChange?: () => void
}) {
  const [pagination, setPagination] = useState({ query, page: 1 })
  if (pagination.query !== query) setPagination({ query, page: 1 })
  const page = pagination.page
  const setPage = (page: number) => setPagination({ query, page })
  const changePage = (next: number) => {
    onViewChange?.()
    setPage(next)
  }
  const [status, setStatus] = useState<"active" | "archived">("active")
  const [repairTarget, setRepairTarget] = useState<{
    preview: SessionRepairPreview
    revision: string
    notifications: number
  }>()
  const [preparingRepair, setPreparingRepair] = useState(false)
  const [busy, setBusy] = useState(false)
  const [syncRevision, setSyncRevision] = useState(0)
  const [statusRevision, setStatusRevision] = useState(0)
  const [syncSnapshot, setSyncSnapshot] = useState<{
    key: object
    status?: SessionSyncStatus
    error?: string
  }>()
  const [listenerError, setListenerError] = useState<string>()
  const [operation, setOperation] = useState<{
    threadId: string
    action: SessionAction
  }>()
  const [unconfirmed, setUnconfirmed] = useState<PendingSession[]>([])
  const statusGeneration = useRef(0)
  const [checking, setChecking] = useState<string>()
  const [deleteTarget, setDeleteTarget] = useState<Session>()
  const [deletePreview, setDeletePreview] = useState<SessionDeletePreview>()
  const [deleteError, setDeleteError] = useState<string>()
  const [preparingDelete, setPreparingDelete] = useState(false)
  const operationLock = useRef(false)
  const cancelDeleteRef = useRef<HTMLButtonElement>(null)
  const refreshTimer = useRef<ReturnType<typeof setTimeout> | undefined>(
    undefined
  )
  const notificationCount = useRef(0)
  const pendingRefreshKind = useRef<"catalog" | "status">("status")
  const loadedSyncRevision = useRef(syncRevision)
  const loadedRefreshRevision = useRef(refreshRevision)

  const queueRefresh = useCallback((kind: "catalog" | "status" = "catalog") => {
    if (kind === "catalog") pendingRefreshKind.current = "catalog"
    if (refreshTimer.current !== undefined) return
    refreshTimer.current = setTimeout(() => {
      refreshTimer.current = undefined
      const pending = pendingRefreshKind.current
      pendingRefreshKind.current = "status"
      if (pending === "catalog") setSyncRevision((value) => value + 1)
      else setStatusRevision((value) => value + 1)
    }, 120)
  }, [])

  useEffect(() => {
    let disposed = false
    let unlisten: (() => void) | undefined
    if (isTauri()) {
      void import("@tauri-apps/api/event")
        .then(({ listen }) =>
          listen<{ kind?: string }>("sessions-changed", (event) => {
            if (disposed) return
            if (
              event?.payload?.kind === "runtime" ||
              event?.payload?.kind === "connection"
            ) {
              queueRefresh("status")
            } else {
              notificationCount.current += 1
              setRepairTarget(undefined)
              queueRefresh("catalog")
            }
          })
        )
        .then((stop) => {
          if (disposed) stop()
          else unlisten = stop
        })
        .catch((reason) => {
          if (!disposed) setListenerError(errorMessage(reason))
        })
    }
    return () => {
      disposed = true
      unlisten?.()
      clearTimeout(refreshTimer.current)
      refreshTimer.current = undefined
      pendingRefreshKind.current = "status"
    }
  }, [queueRefresh])

  const fetchList = useCallback(() => {
    const forceRefresh =
      refreshRevision !== loadedRefreshRevision.current ||
      syncRevision !== loadedSyncRevision.current
    loadedRefreshRevision.current = refreshRevision
    loadedSyncRevision.current = syncRevision
    return call("sessions_list", {
      query,
      page,
      pageSize,
      refresh: forceRefresh,
      status,
    }).then((result) => ({ ...result, query, status }))
  }, [page, query, refreshRevision, status, syncRevision])
  const {
    data,
    error,
    pending: listPending,
  } = useAsync(fetchList, {
    onSuccess: (nextResult) => {
      if (nextResult.page !== page) setPage(nextResult.page)
    },
  })

  const listError = listPending ? undefined : error
  const matchingList =
    data?.query === query && data.status === status ? data : undefined
  const result = matchingList?.page === page ? matchingList : undefined
  const checkedList = listPending || listError ? undefined : result
  const syncKey = useMemo(
    () => ({
      threadIds:
        checkedList &&
        [...new Set(checkedList.items.map((session) => session.id))].sort(),
      statusRevision,
    }),
    [checkedList, statusRevision]
  )
  const syncStatus =
    syncSnapshot?.key === syncKey ? syncSnapshot.status : undefined
  const syncError =
    listenerError ??
    (syncSnapshot?.key === syncKey ? syncSnapshot.error : undefined)
  useEffect(() => {
    if (!syncKey.threadIds) return
    let cancelled = false
    const generation = statusGeneration.current
    void call("sessions_sync_status", {
      threadIds: syncKey.threadIds,
    })
      .then((next) => {
        if (cancelled || generation !== statusGeneration.current) return
        setSyncSnapshot({ key: syncKey, status: next })
        const pending = next.pendingThreadIds
        if (next.connected && pending) {
          setUnconfirmed((previous) =>
            previous.length
              ? previous.filter(
                  (item) =>
                    !syncKey.threadIds?.includes(item.id) ||
                    pending.includes(item.id)
                )
              : previous
          )
        }
      })
      .catch((reason) => {
        if (!cancelled && generation === statusGeneration.current)
          setSyncSnapshot({ key: syncKey, error: errorMessage(reason) })
      })
    return () => {
      cancelled = true
    }
  }, [syncKey])

  const sessionLabel = affectedLabels(result?.items ?? [])
  const awaiting = [...unconfirmed]
  for (const id of syncStatus?.pendingThreadIds ?? []) {
    const row = result?.items.find((item) => item.id === id)
    if (!awaiting.some((item) => item.id === id))
      awaiting.push({
        id,
        title: row ? sessionLabel(row) : id,
        message: "",
      })
  }
  const recheck = async (item: PendingSession) => {
    if (operationLock.current) return
    operationLock.current = true
    setChecking(item.id)
    try {
      const status = await call("sessions_sync_status", {
        threadIds: [item.id],
      })
      if (
        !status.connected ||
        !status.pendingThreadIds ||
        status.pendingThreadIds.includes(item.id)
      ) {
        const message = !status.connected
          ? status.message
          : "结果仍待确认，未重复提交。"
        setUnconfirmed((prev) => [
          ...prev.filter((p) => p.id !== item.id),
          { ...item, message },
        ])
        return
      }
      statusGeneration.current++
      setUnconfirmed((prev) => prev.filter((p) => p.id !== item.id))
      setSyncSnapshot(undefined)
      toast.add({
        title: "上次操作已确认",
        type: "success",
      })
      queueRefresh()
    } catch (reason) {
      setUnconfirmed((prev) => [
        ...prev.filter((p) => p.id !== item.id),
        { ...item, message: "核对失败。" + errorMessage(reason) },
      ])
    } finally {
      setChecking(undefined)
      operationLock.current = false
    }
  }
  const disabledReason = (session: Session) => {
    if (awaiting.some((item) => item.id === session.id))
      return "结果待确认，请先重新核对。"
    if (operation || checking || preparingDelete || busy || preparingRepair)
      return "正在处理会话操作，请稍候。"
    if (listError) return "会话列表读取失败，请刷新后重试。"
    if (syncError) return syncError
    if (!syncStatus) return "正在检查 Codex 连接和会话运行状态。"
    if (!syncStatus.connected)
      return syncStatus.message || "会话同步未连接，请检查 Codex 运行状态。"
    const thread = syncStatus.threads.find(
      (entry) => entry.threadId === session.id
    )
    if (thread?.blockedReason) return thread.blockedReason
    if (thread?.state === "running") return "会话正在运行，请等待完成后再操作。"
    if (thread?.state !== "idle")
      return "暂时无法确认会话运行状态，请刷新后再试。"
    return undefined
  }

  const mutateSession = async (session: Session, action: SessionAction) => {
    if (
      operationLock.current ||
      disabledReason(session) ||
      (action === "delete" &&
        (!deletePreview ||
          deletePreview.threadId !== session.id ||
          deleteError ||
          deletePreview.blockedReason))
    )
      return
    operationLock.current = true
    setOperation({ threadId: session.id, action })
    setDeleteError(undefined)
    const observedNotifications = notificationCount.current
    let failed = false
    try {
      const response = await call("sessions_mutate", {
        threadId: session.id,
        action,
        ...(action === "delete"
          ? {
              confirmedThreadIds: deletePreview?.affectedThreads.map(
                (thread) => thread.id
              ),
            }
          : {}),
      })
      if (response.pending) {
        statusGeneration.current++
        setUnconfirmed((prev) => [
          ...prev.filter((p) => p.id !== session.id),
          {
            id: session.id,
            title: sessionLabel(session),
            message: response.message,
          },
        ])
      } else toast.add({ title: completionTitle(action), type: "success" })
      if (action === "delete") setDeleteTarget(undefined)
      if (
        response.pending ||
        notificationCount.current === observedNotifications
      )
        queueRefresh()
    } catch (reason) {
      failed = true
      const message = errorMessage(reason)
      if (action === "delete") {
        setDeleteError(message)
        setDeletePreview(undefined)
      } else
        toast.add({
          title: action === "archive" ? "归档失败" : "取消归档失败",
          description: message,
          type: "error",
        })
    } finally {
      operationLock.current = false
      setOperation(undefined)
      if (failed) queueRefresh("status")
    }
  }

  const prepareDelete = async (session: Session) => {
    if (operationLock.current) return
    operationLock.current = true
    setDeleteTarget(session)
    setDeletePreview(undefined)
    setDeleteError(undefined)
    setPreparingDelete(true)
    try {
      const preview = await call("sessions_prepare_delete", {
        threadId: session.id,
      })
      if (
        preview.threadId !== session.id ||
        (!preview.blockedReason &&
          (!preview.affectedThreads.some(
            (thread) => thread.id === session.id
          ) ||
            preview.affectedThreads.some((thread) => !thread.id.trim()) ||
            new Set(preview.affectedThreads.map((thread) => thread.id)).size !==
              preview.affectedThreads.length))
      ) {
        throw new Error("删除范围已变化，请关闭后重新确认。")
      }
      setDeletePreview(preview)
    } catch (reason) {
      setDeleteError(errorMessage(reason))
    } finally {
      operationLock.current = false
      setPreparingDelete(false)
    }
  }

  const fetchScan = useCallback(() => call("sessions_scan"), [])
  const scanRevision = `${refreshRevision}:${syncRevision}`
  const {
    data: scan,
    error: scanError,
    pending: scanPending,
  } = useAsync(fetchScan, undefined, scanRevision)
  const preview =
    repairTarget?.revision === scanRevision && !scanPending && !scanError
      ? repairTarget.preview
      : undefined
  const prepareRepair = async () => {
    if (!scan || scanPending || scanError || operationLock.current) return
    operationLock.current = true
    setPreparingRepair(true)
    const notifications = notificationCount.current
    try {
      const next = await call("sessions_prepare_repair", {
        targetProvider: scan.currentProvider,
      })
      if (notifications !== notificationCount.current) return
      if (!next.count || next.targetProvider !== scan.currentProvider) {
        if (!next.count && next.targetProvider === scan.currentProvider)
          toast.add({ title: "会话归属无需修复", type: "success" })
        onRefresh()
        return
      }
      setRepairTarget({ preview: next, revision: scanRevision, notifications })
    } catch (reason) {
      toast.add({
        title: "无法核对修复范围",
        description: errorMessage(reason),
        type: "error",
      })
    } finally {
      operationLock.current = false
      setPreparingRepair(false)
    }
  }

  const repair = async () => {
    if (
      !preview ||
      operationLock.current ||
      repairTarget?.notifications !== notificationCount.current
    )
      return
    operationLock.current = true
    setBusy(true)
    try {
      const response = await call("sessions_repair", {
        targetProvider: preview.targetProvider,
        scopeKey: preview.scopeKey,
      })
      const incomplete =
        !response.repairComplete ||
        response.filesFailed > 0 ||
        !response.verificationPassed
      const warning = incomplete || response.warnings.length > 0
      toast.add({
        title: incomplete
          ? "会话修复未完整确认"
          : warning
            ? "会话归属已修复，有警告"
            : "会话归属已修复",
        description:
          [
            response.filesFailed > 0
              ? `${response.filesFailed} 个会话文件修复失败`
              : undefined,
            response.warnings[0],
          ]
            .filter(Boolean)
            .join("。") || undefined,
        type: warning ? "warning" : "success",
      })
    } catch (reason) {
      toast.add({
        title: "修复失败",
        description: errorMessage(reason),
        type: "error",
      })
    } finally {
      operationLock.current = false
      setBusy(false)
      setRepairTarget(undefined)
      onRefresh()
    }
  }

  if (!scan && scanError)
    return (
      <div className="px-3 pt-1">
        <Alert variant="destructive">
          <HugeiconsIcon icon={InformationCircleIcon} />
          <AlertTitle>无法扫描会话</AlertTitle>
          <AlertDescription>{scanError}</AlertDescription>
        </Alert>
      </div>
    )

  if (!scan)
    return (
      <div
        className="grid min-h-full grid-rows-[minmax(72px,auto)_minmax(256px,1fr)] gap-3 px-3 pt-1 pb-3"
        role="status"
        aria-busy="true"
      >
        <span className="sr-only">正在读取会话</span>
        <Skeleton className="rounded-2xl" />
        <Skeleton className="rounded-2xl" />
      </div>
    )
  const pageCount = Math.max(
    1,
    Math.ceil((matchingList?.total ?? 0) / pageSize)
  )
  const currentPage = result?.page ?? page
  const repairCount = scan.repairCount
  const deleteChildren =
    deletePreview?.affectedThreads.filter(
      (thread) => thread.id !== deletePreview.threadId
    ) ?? []
  const rootThread =
    deletePreview?.affectedThreads.find(
      (thread) => thread.id === deletePreview.threadId
    ) ?? deleteTarget
  const affectedLabel = affectedLabels(deletePreview?.affectedThreads ?? [])
  const deleteTitle = rootThread ? affectedLabel(rootThread) : "未命名会话"
  const repairDisabled =
    scanPending ||
    !!scanError ||
    busy ||
    preparingRepair ||
    preparingDelete ||
    !!operation ||
    !!checking ||
    awaiting.length > 0

  return (
    <div className="flex min-h-full flex-col gap-3 px-3 pt-1 pb-2">
      {scanError && (
        <Alert variant="destructive">
          <HugeiconsIcon icon={InformationCircleIcon} />
          <AlertTitle>会话扫描失败</AlertTitle>
          <AlertDescription>{scanError}</AlertDescription>
        </Alert>
      )}
      {awaiting.map((item) => (
        <Alert key={item.id}>
          <AlertTitle className="[overflow-wrap:anywhere]">
            {item.title} · 操作结果待确认
          </AlertTitle>
          <AlertDescription>
            {item.message}
            <Button
              variant="outline"
              size="sm"
              disabled={Boolean(
                operation ||
                checking ||
                busy ||
                preparingRepair ||
                preparingDelete
              )}
              onClick={() => void recheck(item)}
            >
              {checking === item.id ? "正在核对…" : "重新核对"}
            </Button>
          </AlertDescription>
        </Alert>
      ))}
      {scan.previousRepairNotice && (
        <details className="text-sm text-muted-foreground">
          <summary className="cursor-pointer">上次修复有警告</summary>
          <p className="break-words">{scan.previousRepairNotice}</p>
        </details>
      )}
      {scan.warnings.length > 0 && (
        <Alert>
          <HugeiconsIcon icon={InformationCircleIcon} />
          <AlertTitle>部分会话数据未能完整扫描</AlertTitle>
          <AlertDescription>
            {scan.warnings.map((warning, index) => (
              <div key={index}>{warning}</div>
            ))}
          </AlertDescription>
        </Alert>
      )}
      <Card
        size="sm"
        className="min-h-64 shrink-0 gap-3 data-[size=sm]:[--card-spacing:--spacing(3)]"
      >
        <CardHeader className="border-b pb-2!">
          <div className="flex items-center gap-2">
            <CardTitle>会话</CardTitle>
            <ToggleGroup
              aria-label="会话状态"
              size="sm"
              variant="outline"
              spacing={0}
              value={[status]}
              onValueChange={(value) => {
                if (!value[0]) return
                setStatus(value[0] as "active" | "archived")
                changePage(1)
              }}
            >
              <ToggleGroupItem value="active">活跃</ToggleGroupItem>
              <ToggleGroupItem value="archived">已归档</ToggleGroupItem>
            </ToggleGroup>
            {result && (
              <span className="text-xs text-muted-foreground tabular-nums">
                {formatInteger(result.total)} 条
              </span>
            )}
          </div>
          <CardAction className="flex items-center gap-3 self-center">
            {!syncError && syncStatus?.connected && (
              <span
                role="status"
                className="text-xs text-muted-foreground"
                title="会话同步"
              >
                {syncStatus.message}
              </span>
            )}
            {repairCount > 0 && (
              <Button
                size="xs"
                variant="outline"
                disabled={!!repairDisabled}
                onClick={() => void prepareRepair()}
              >
                {preparingRepair ? (
                  <Spinner data-icon="inline-start" />
                ) : (
                  <HugeiconsIcon icon={Wrench01Icon} data-icon="inline-start" />
                )}
                修复 {repairCount} 条
              </Button>
            )}
          </CardAction>
          {result && !listError && (syncError || !syncStatus?.connected) && (
            <div
              role="status"
              className="col-span-full text-xs break-words text-muted-foreground"
            >
              {syncError ?? syncStatus?.message ?? "正在检查会话同步…"}
            </div>
          )}
        </CardHeader>
        <CardContent>
          {listError && (
            <Alert variant="destructive">
              <HugeiconsIcon icon={InformationCircleIcon} />
              <AlertTitle>
                {result ? "会话列表刷新失败" : "无法读取会话列表"}
              </AlertTitle>
              <AlertDescription>{listError}</AlertDescription>
            </Alert>
          )}
          {!result ? (
            listError ? null : (
              <Skeleton
                className="h-40 rounded-lg"
                role="status"
                aria-label="正在读取会话"
              />
            )
          ) : result.items.length ? (
            <ItemGroup className="gap-0! divide-y">
              {result.items.map((session) => (
                <Item
                  key={session.identity}
                  size="xs"
                  variant="row"
                  className="flex-nowrap border-border py-1.5"
                >
                  <ItemContent className="min-w-0">
                    <ItemTitle className="w-full min-w-0">
                      <span
                        className="min-w-0 truncate"
                        title={session.title || "未命名会话"}
                      >
                        {session.title || "未命名会话"}
                      </span>
                      <span
                        className="max-w-28 shrink-0 truncate text-xs font-normal text-muted-foreground"
                        title={providerName(session.provider)}
                      >
                        {providerName(session.provider)}
                      </span>
                    </ItemTitle>
                    <ItemDescription
                      title={session.cwd}
                      className="truncate leading-4"
                    >
                      {session.cwd}
                    </ItemDescription>
                  </ItemContent>
                  <ItemActions className="shrink-0 gap-3">
                    <div className="text-right text-xs text-muted-foreground">
                      <div>{formatDate(session.updatedAt, true)}</div>
                      {syncStatus?.threads.some(
                        (thread) =>
                          thread.threadId === session.id &&
                          thread.state === "running"
                      ) && (
                        <span className="font-medium text-foreground">
                          运行中
                        </span>
                      )}
                    </div>
                    <div className="flex w-[105px] shrink-0 justify-end gap-1.5">
                      <SessionActionButton
                        label={session.archived ? "取消归档" : "归档"}
                        title={session.title}
                        reason={disabledReason(session)}
                        loading={
                          operation?.threadId === session.id &&
                          operation.action !== "delete"
                        }
                        onClick={() =>
                          void mutateSession(
                            session,
                            session.archived ? "unarchive" : "archive"
                          )
                        }
                      />
                      {!session.archived && (
                        <SessionActionButton
                          label="删除"
                          title={session.title}
                          destructive
                          reason={disabledReason(session)}
                          loading={
                            operation?.threadId === session.id &&
                            operation.action === "delete"
                          }
                          onClick={() => void prepareDelete(session)}
                        />
                      )}
                    </div>
                  </ItemActions>
                </Item>
              ))}
            </ItemGroup>
          ) : (
            <Empty>
              <EmptyHeader>
                <EmptyTitle>
                  {query
                    ? "没有匹配的会话"
                    : status === "archived"
                      ? "暂无已归档会话"
                      : "暂无活跃会话"}
                </EmptyTitle>
              </EmptyHeader>
            </Empty>
          )}
        </CardContent>
        {pageCount > 1 && (
          <CardFooter className="py-1.5">
            <Pagination>
              <PaginationContent>
                <PaginationItem>
                  <PaginationPrevious
                    size="xs"
                    text="上一页"
                    disabled={currentPage === 1}
                    onClick={() => changePage(currentPage - 1)}
                  />
                </PaginationItem>
                <PaginationItem>
                  <span className="px-2 text-xs text-muted-foreground">
                    {currentPage} / {pageCount}
                  </span>
                </PaginationItem>
                <PaginationItem>
                  <PaginationNext
                    size="xs"
                    text="下一页"
                    disabled={currentPage === pageCount}
                    onClick={() => changePage(currentPage + 1)}
                  />
                </PaginationItem>
              </PaginationContent>
            </Pagination>
          </CardFooter>
        )}
      </Card>
      <details className="px-3 text-xs text-muted-foreground">
        <summary className="w-fit cursor-pointer">扫描统计</summary>
        <p className="mt-1 tabular-nums">
          会话记录文件 {formatInteger(scan.rolloutFiles)} · 已识别归属{" "}
          {formatInteger(scan.sessionMetaCount)}
        </p>
        {repairCount === 0 && (
          <Button
            size="xs"
            className="mt-2"
            variant="outline"
            disabled={!!repairDisabled}
            onClick={() => void prepareRepair()}
          >
            {preparingRepair && <Spinner data-icon="inline-start" />}
            核对全部会话归属
          </Button>
        )}
      </details>

      <AlertDialog
        open={Boolean(deleteTarget)}
        onOpenChange={(open) => {
          if (!open && !operation) setDeleteTarget(undefined)
        }}
      >
        <AlertDialogContent initialFocus={cancelDeleteRef}>
          <AlertDialogHeader>
            <AlertDialogTitle>永久删除会话？</AlertDialogTitle>
            <AlertDialogDescription className="max-h-[25vh] overflow-y-auto [overflow-wrap:anywhere]">
              删除“{deleteTitle}”
              {deleteChildren.length > 0
                ? `及以下 ${deleteChildren.length} 条派生会话`
                : ""}
              后无法恢复。历史 Token 用量会保留。
            </AlertDialogDescription>
          </AlertDialogHeader>
          {preparingDelete ? (
            <div className="flex items-center gap-2 text-sm text-muted-foreground">
              <Spinner />
              正在核对删除范围和运行状态…
            </div>
          ) : (
            deleteChildren.length > 0 && (
              <ul
                className="max-h-40 space-y-1 overflow-y-auto rounded-xl bg-muted p-3 text-sm"
                aria-label="将删除的派生会话"
              >
                {deleteChildren.map((thread) => (
                  <li key={thread.id} className="[overflow-wrap:anywhere]">
                    {affectedLabel(thread)}
                  </li>
                ))}
              </ul>
            )
          )}
          {(deleteError || deletePreview?.blockedReason) && (
            <Alert variant="destructive">
              <AlertDescription>
                {deleteError ?? deletePreview?.blockedReason}
              </AlertDescription>
            </Alert>
          )}
          <AlertDialogFooter>
            <AlertDialogCancel
              ref={cancelDeleteRef}
              disabled={Boolean(operation)}
            >
              取消
            </AlertDialogCancel>
            {(deleteError || deletePreview?.blockedReason) && (
              <Button
                variant="outline"
                disabled={preparingDelete || Boolean(operation)}
                onClick={() => deleteTarget && void prepareDelete(deleteTarget)}
              >
                重新核对
              </Button>
            )}
            <AlertDialogAction
              variant="destructive"
              disabled={
                preparingDelete ||
                Boolean(operation) ||
                !deletePreview ||
                Boolean(deletePreview.blockedReason) ||
                Boolean(deleteTarget && disabledReason(deleteTarget))
              }
              onClick={() =>
                deleteTarget && void mutateSession(deleteTarget, "delete")
              }
            >
              {operation?.action === "delete" && (
                <Spinner data-icon="inline-start" />
              )}
              永久删除
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>

      <AlertDialog
        open={Boolean(preview)}
        onOpenChange={(open) => !open && !busy && setRepairTarget(undefined)}
      >
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>修复会话归属？</AlertDialogTitle>
            <AlertDialogDescription>
              将把本机 {preview?.count} 条会话归到“
              {providerName(preview?.targetProvider ?? "")}”。
              {preview &&
                preview.modelResetCount > 0 &&
                `其中 ${preview.modelResetCount} 条会话将清除单独指定的模型。`}
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel disabled={busy}>取消</AlertDialogCancel>
            <AlertDialogAction
              disabled={busy || !preview}
              onClick={() => void repair()}
            >
              {busy && <Spinner data-icon="inline-start" />}确认修复
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </div>
  )
}

function SessionActionButton({
  label,
  title,
  reason,
  loading,
  destructive,
  onClick,
}: {
  label: string
  title: string
  reason?: string
  loading?: boolean
  destructive?: boolean
  onClick: () => void
}) {
  const button = (
    <Button
      size="xs"
      variant={destructive ? "destructive" : "ghost"}
      disabled={Boolean(reason)}
      aria-label={`${label}：${title || "未命名会话"}`}
      onClick={onClick}
    >
      {loading && <Spinner data-icon="inline-start" />}
      {label}
    </Button>
  )
  return reason ? (
    <Tooltip>
      <TooltipTrigger
        render={
          <span
            className="inline-flex rounded-lg focus-visible:ring-2 focus-visible:ring-ring"
            tabIndex={0}
            aria-label={`${label}不可用：${reason}`}
          />
        }
      >
        {button}
      </TooltipTrigger>
      <TooltipContent>{reason}</TooltipContent>
    </Tooltip>
  ) : (
    button
  )
}
