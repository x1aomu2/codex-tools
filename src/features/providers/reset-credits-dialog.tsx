import { useEffect, useRef, useState } from "react"
import { InformationCircleIcon } from "@hugeicons/core-free-icons"
import { HugeiconsIcon } from "@hugeicons/react"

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
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogBody,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Empty, EmptyHeader, EmptyTitle } from "@/components/ui/empty"
import {
  Item,
  ItemActions,
  ItemContent,
  ItemDescription,
  ItemGroup,
  ItemTitle,
} from "@/components/ui/item"
import { Spinner } from "@/components/ui/spinner"
import { errorMessage, formatDate } from "@/lib/format"
import { call } from "@/lib/ipc"
import type {
  OfficialAccountView,
  ResetCredit,
  ResetCreditConsumeOutcome,
  ResetCreditDetails,
} from "@/types"

import { resetCreditFailure } from "./reset-credits"
import { accountLabel, accountTitle } from "@/lib/connection-identity"

type CachedDetails = { revision: number | null; details: ResetCreditDetails }
const detailCache = new Map<string, CachedDetails>()
const detailInflight = new Map<
  string,
  { revision: number | null; request: Promise<ResetCreditDetails> }
>()
const operationKeys = new Map<string, string>()
const unknownOperations = new Set<string>()
const redeemedOperations = new Set<string>()
const operationId = (accountId: string, creditId: string) =>
  JSON.stringify([accountId, creditId])

function loadDetails(accountId: string, revision: number | null) {
  const cached = detailCache.get(accountId)
  if (cached?.revision === revision) return Promise.resolve(cached.details)
  const pending = detailInflight.get(accountId)
  if (pending?.revision === revision) return pending.request
  const request = call("connections_get_reset_credits", { accountId })
    .then((details) => {
      if (details.accountId !== accountId)
        throw new Error("重置卡所属账号已变化。")
      if (detailInflight.get(accountId)?.request === request) {
        for (const credit of details.credits) {
          if (credit.status === "redeemed")
            unknownOperations.delete(operationId(accountId, credit.id))
        }
        detailCache.set(accountId, { revision, details })
      }
      return details
    })
    .finally(() => {
      if (detailInflight.get(accountId)?.request === request)
        detailInflight.delete(accountId)
    })
  detailInflight.set(accountId, { revision, request })
  return request
}
function creditTitle(credit: ResetCredit) {
  const kind = credit.resetType?.trim()
  return (
    credit.title?.trim() ||
    (kind === "rate_limit" ? "额度重置卡" : kind) ||
    "重置卡"
  )
}
const creditIsUsable = (credit: ResetCredit) =>
  credit.status === "available" &&
  (credit.expiresAt == null || credit.expiresAt * 1000 > Date.now())
function statusText(credit: ResetCredit) {
  if (credit.expiresAt != null && credit.expiresAt * 1000 <= Date.now())
    return "已过期"
  return (
    (
      {
        available: "可使用",
        redeemed: "已使用",
        redeeming: "使用中",
        expired: "已过期",
      } as Record<string, string>
    )[credit.status ?? ""] ?? "状态未知"
  )
}
function outcomeText(outcome: ResetCreditConsumeOutcome) {
  return {
    reset: "额度已重置。",
    already_redeemed: "该卡已使用。",
    nothing_to_reset: "当前没有可重置的额度。",
    no_credit: "服务端未接受这张重置卡。",
    failed: "服务端未完成重置。",
    unknown: "使用结果待确认，请勿重复提交。",
  }[outcome]
}
function expiry(credit: ResetCredit) {
  return credit.expiresAt == null
    ? "到期时间未知"
    : "到期：" + formatDate(credit.expiresAt, true)
}
function distinctDescription(credit: ResetCredit) {
  const description = credit.description?.trim()
  const normalize = (s: string) => s.replace(/[。.!！\s]/g, "")
  if (
    !description ||
    [creditTitle(credit), statusText(credit), expiry(credit)].some(
      (s) => normalize(s) === normalize(description)
    )
  )
    return
  return description
}
export function ResetCreditsDialog({
  account,
  open,
  onOpenChange,
  onChanged,
}: {
  account?: OfficialAccountView
  open: boolean
  onOpenChange: (open: boolean) => void
  onChanged: () => void
}) {
  const [details, setDetails] = useState<ResetCreditDetails>()
  const [loading, setLoading] = useState(false)
  const [retry, reload] = useState(0)
  const [loadError, setLoadError] = useState<string>()
  const [resultMessage, setResultMessage] = useState<string>()
  const [confirmation, setConfirmation] = useState<{
    credit: ResetCredit
    accountId: string
    revision: number | null
  }>()
  const confirming =
    confirmation?.accountId === account?.id &&
    confirmation?.revision === (account?.quota.fetchedAt ?? null)
      ? confirmation?.credit
      : undefined
  const [using, setUsing] = useState(false)
  const usingRef = useRef(false)
  const useButton = useRef<HTMLButtonElement | null>(null)
  const onChangedRef = useRef(onChanged)
  const accountId = account?.id
  const revision = account?.quota.fetchedAt ?? null
  useEffect(() => {
    onChangedRef.current = onChanged
  }, [onChanged])
  useEffect(() => {
    if (!open || !accountId) return
    let cancelled = false
    const cached = detailCache.get(accountId)
    void Promise.resolve().then(() => {
      if (cancelled) return
      setDetails(cached?.details)
      setConfirmation(undefined)
      setLoadError(undefined)
      setLoading(cached?.revision !== revision)
    })
    void loadDetails(accountId, revision)
      .then(
        (next) => {
          if (cancelled) return
          setDetails(next)
          onChangedRef.current()
        },
        (reason) => !cancelled && setLoadError(errorMessage(reason))
      )
      .finally(() => !cancelled && setLoading(false))
    return () => {
      cancelled = true
    }
  }, [accountId, open, revision, retry])
  const restoreFocus = () =>
    requestAnimationFrame(() => useButton.current?.focus())
  const closeConfirmation = () => {
    if (!usingRef.current) {
      setConfirmation(undefined)
      restoreFocus()
    }
  }
  const consume = async () => {
    if (
      !account ||
      !confirming ||
      usingRef.current ||
      loading ||
      loadError ||
      details?.accountId !== account.id ||
      !details.credits.includes(confirming)
    )
      return
    if (!creditIsUsable(confirming)) {
      setResultMessage("重置卡已过期，未提交使用请求。")
      closeConfirmation()
      return
    }
    const key = operationId(account.id, confirming.id)
    if (unknownOperations.has(key) || redeemedOperations.has(key)) return
    const idempotencyKey = operationKeys.get(key) ?? crypto.randomUUID()
    operationKeys.set(key, idempotencyKey)
    usingRef.current = true
    setUsing(true)
    setResultMessage(undefined)
    try {
      const result = await call("connections_consume_reset_credit", {
        accountId: account.id,
        creditId: confirming.id,
        idempotencyKey,
      })
      detailInflight.delete(account.id)
      const wrongAccount = result.details.accountId !== account.id
      const detailsFailed =
        wrongAccount ||
        (result.details.summary.detailsStatus === "unknown" &&
          !!result.refreshError &&
          !result.details.credits.length)
      if (detailsFailed) {
        detailCache.delete(account.id)
        setLoadError(
          wrongAccount ? "重置卡所属账号已变化。" : result.refreshError
        )
      } else {
        detailCache.set(account.id, {
          revision: result.quota?.fetchedAt ?? revision,
          details: result.details,
        })
        setDetails(result.details)
      }
      const redeemed =
        !wrongAccount &&
        result.details.credits.some(
          (item) => item.id === confirming.id && item.status === "redeemed"
        )
      if (
        redeemed ||
        result.outcome === "reset" ||
        result.outcome === "already_redeemed"
      ) {
        redeemedOperations.add(key)
      }
      setConfirmation(undefined)
      if (result.outcome === "unknown") {
        unknownOperations.add(key)
      } else {
        operationKeys.delete(key)
      }
      setResultMessage(
        [
          outcomeText(result.outcome),
          detailsFailed ? undefined : result.refreshError,
        ]
          .filter(Boolean)
          .join(" ")
      )
      onChanged()
      restoreFocus()
    } catch (reason) {
      const failure = resetCreditFailure(reason)
      if (failure.unknown) unknownOperations.add(key)
      else {
        detailCache.delete(account.id)
        reload((n) => n + 1)
      }
      setConfirmation(undefined)
      setResultMessage(failure.message)
      restoreFocus()
    } finally {
      usingRef.current = false
      setUsing(false)
    }
  }
  const visibleDetails =
    details?.accountId === account?.id ? details : undefined
  const credits = [...(visibleDetails?.credits ?? [])].sort(
    (a, b) =>
      (a.expiresAt ?? Number.MAX_SAFE_INTEGER) -
      (b.expiresAt ?? Number.MAX_SAFE_INTEGER)
  )
  const title = account ? accountTitle(account) : "OpenAI 账号"
  return (
    <>
      <Dialog
        open={open}
        onOpenChange={(next) => {
          if (next || (!confirming && !using)) onOpenChange(next)
        }}
      >
        <DialogContent
          aria-busy={loading || using}
          showCloseButton={!confirming && !using}
        >
          <DialogHeader>
            <DialogTitle className="[overflow-wrap:anywhere]">
              {title} · 重置卡
            </DialogTitle>
          </DialogHeader>
          <DialogBody>
            {loading ? (
              <div className="flex items-center gap-2 py-6 text-sm text-muted-foreground">
                <Spinner /> 正在读取重置卡…
              </div>
            ) : (
              <div className="flex flex-col gap-3">
                {!loadError || visibleDetails ? (
                  <p className="text-sm text-muted-foreground">
                    {visibleDetails?.summary.availableCount == null
                      ? "可用数量未知"
                      : `可用 ${visibleDetails.summary.availableCount} 张`}
                    {visibleDetails?.summary.detailsStatus === "partial" &&
                      " · 仅显示部分卡片"}
                  </p>
                ) : null}
                {resultMessage && (
                  <p role="status" className="text-sm">
                    {resultMessage}
                  </p>
                )}
                {loadError && (
                  <Alert variant="destructive">
                    <HugeiconsIcon icon={InformationCircleIcon} />
                    <AlertTitle>
                      {visibleDetails
                        ? "读取失败，显示上次结果"
                        : "无法读取重置卡"}
                    </AlertTitle>
                    <AlertDescription>
                      {loadError}
                      <Button
                        size="sm"
                        variant="outline"
                        onClick={() => reload((n) => n + 1)}
                      >
                        重试
                      </Button>
                    </AlertDescription>
                  </Alert>
                )}
                <div className="max-h-[min(50vh,26rem)] overflow-y-auto overscroll-contain pr-1">
                  <ItemGroup className="gap-0! divide-y">
                    {credits.map((credit) => {
                      const key = account
                        ? operationId(account.id, credit.id)
                        : credit.id
                      const state = redeemedOperations.has(key)
                        ? "已使用"
                        : unknownOperations.has(key)
                          ? "待确认"
                          : statusText(credit)
                      const showState = ![state, state + "卡"].includes(
                        creditTitle(credit)
                      )
                      return (
                        <Item
                          key={credit.id}
                          size="xs"
                          variant="row"
                          className="items-center"
                        >
                          <ItemContent className="min-w-0">
                            <ItemTitle>
                              <span className="min-w-0 break-words">
                                {creditTitle(credit)}
                              </span>
                              {showState && (
                                <Badge variant="outline">{state}</Badge>
                              )}
                            </ItemTitle>
                            <ItemDescription>{expiry(credit)}</ItemDescription>
                            {distinctDescription(credit) && (
                              <ItemDescription>
                                {credit.description}
                              </ItemDescription>
                            )}
                          </ItemContent>
                          <ItemActions>
                            <Button
                              type="button"
                              size="sm"
                              disabled={
                                Boolean(loadError) ||
                                !creditIsUsable(credit) ||
                                unknownOperations.has(key) ||
                                redeemedOperations.has(key) ||
                                using
                              }
                              onClick={(event) => {
                                useButton.current = event.currentTarget
                                if (accountId)
                                  setConfirmation({
                                    accountId,
                                    credit,
                                    revision,
                                  })
                              }}
                            >
                              使用
                            </Button>
                          </ItemActions>
                        </Item>
                      )
                    })}
                    {!credits.length && !loadError && (
                      <Empty>
                        <EmptyHeader>
                          <EmptyTitle>暂无重置卡详情</EmptyTitle>
                        </EmptyHeader>
                      </Empty>
                    )}
                  </ItemGroup>
                </div>
              </div>
            )}
          </DialogBody>
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              disabled={Boolean(confirming) || using}
              onClick={() => onOpenChange(false)}
            >
              关闭
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
      <AlertDialog
        open={Boolean(confirming)}
        onOpenChange={(next) => !next && closeConfirmation()}
      >
        <AlertDialogContent aria-busy={using}>
          <AlertDialogHeader>
            <AlertDialogTitle>确认使用重置卡？</AlertDialogTitle>
            <AlertDialogDescription>
              <span className="block [overflow-wrap:anywhere]">
                账号：{account ? accountLabel(account) : title}
              </span>
              <span className="block">
                卡片：{confirming ? creditTitle(confirming) : ""}
              </span>
              <span className="block">{confirming && expiry(confirming)}</span>
              <span className="mt-2 block">此操作不可撤销。</span>
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel disabled={using} onClick={closeConfirmation}>
              取消
            </AlertDialogCancel>
            <AlertDialogAction disabled={using} onClick={() => void consume()}>
              {using && <Spinner data-icon="inline-start" />}确认使用
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </>
  )
}
