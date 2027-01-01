import { Fragment, useCallback, useEffect, useMemo, useState } from "react"
import { ArrowRight01Icon } from "@hugeicons/core-free-icons"
import { HugeiconsIcon } from "@hugeicons/react"

import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import {
  Card,
  CardContent,
  CardDescription,
  CardFooter,
  CardHeader,
  CardTitle,
} from "@/components/ui/card"
import { Empty, EmptyHeader, EmptyTitle } from "@/components/ui/empty"
import { Spinner } from "@/components/ui/spinner"
import { Skeleton } from "@/components/ui/skeleton"
import { toast } from "@/components/ui/toast"
import { errorMessage, formatDate, formatUsd } from "@/lib/format"
import { useAsyncAction } from "@/hooks/use-async-action"
import { call } from "@/lib/ipc"
import type {
  DeviceAuthorization,
  OfficialAccountView,
  Provider,
  ProviderOverview,
} from "@/types"

import { AddConnectionDialog } from "./add-connection-dialog"
import {
  refreshAccountLogin,
  refreshAccountQuota,
  estimateAccountQuota,
  useModelSync,
  testProviderConnection,
} from "./connection-actions"
import {
  accountPlanText,
  connectionModes,
  emptyProvider,
  type AddConnectionMode,
  activationFeedback,
  activateConfirmed,
  loginFeedback,
  accountWorkspaceIsDeactivated,
  credentialRefreshText,
  loginVerificationText,
  modelSummary,
  quotaStatusText,
} from "./connection-utils"
import { AccountRemarkDialog } from "./account-remark-dialog"
import {
  cloneProviderForEditing,
  ProviderEditorDialog,
} from "./provider-editor-dialog"
import {
  displayQuotaWindows,
  estimateFeedback,
  quotaWindowEstimate,
} from "./quota-estimate"
import { QuotaWindow } from "./quota-window"
import { ResetCreditsDialog } from "./reset-credits-dialog"
import { resetCreditCountText } from "./reset-credits"

export function ProvidersPage({
  connections,
  selectedId,
  onAccountsSaved,
  onRefresh,
}: {
  refreshRevision: number
  onRefresh: () => void
  connections?: ProviderOverview
  selectedId?: string
  onAccountsSaved: (accounts: OfficialAccountView[]) => void
}) {
  const [editorOpen, setEditorOpen] = useState(false)
  const [loginOpen, setLoginOpen] = useState(false)
  const [loginMode, setLoginMode] = useState<AddConnectionMode>("browser")
  const [loginError, setLoginError] = useState<string>()
  const [editor, setEditor] = useState<Provider>(emptyProvider())
  const [remarkAccount, setRemarkAccount] = useState<OfficialAccountView>()
  const [resetCreditAccountId, setResetCreditAccountId] = useState<string>()
  const resetCreditAccount = connections?.officialAccounts.find(
    (item) => item.id === resetCreditAccountId
  )
  const [authorization, setAuthorization] = useState<DeviceAuthorization>()
  const { busy, begin, end, run } = useAsyncAction<string>()
  const modelSync = useModelSync()

  const selected = useMemo(() => {
    const account = connections?.officialAccounts.find(
      (item) => item.id === selectedId
    )
    if (account) return { kind: "account" as const, value: account }
    const provider = connections?.providers.find(
      (item) => item.id === selectedId
    )
    if (provider) return { kind: "provider" as const, value: provider }
  }, [connections, selectedId])

  const startLogin = async () => {
    if (!begin("login")) return
    setLoginError(undefined)
    try {
      setAuthorization(await call("connections_login_start"))
    } catch (reason) {
      setLoginError(errorMessage(reason))
    } finally {
      end("login")
    }
  }

  const finishLoginPoll = useCallback(
    (result: Awaited<ReturnType<typeof call<"connections_login_poll">>>) => {
      setLoginError(undefined)
      if (result.status === "complete") {
        toast.add({
          title: result.account.active ? "登录已更新" : "账号已保存",
          type: "success",
        })
        setAuthorization(undefined)
        setLoginOpen(false)
        onAccountsSaved([result.account])
        onRefresh()
        return true
      }
      if (result.status === "expired" || result.status === "failed") {
        setAuthorization(undefined)
        setLoginError(
          result.status === "failed"
            ? result.message
            : "授权码已过期，请重新获取授权码。"
        )
        return true
      }
      return false
    },
    [onAccountsSaved, onRefresh]
  )

  const checkLogin = async () => {
    if (!authorization) return
    if (!begin("poll")) return
    try {
      const result = await call("connections_login_poll", {
        operationId: authorization.operationId,
      })
      finishLoginPoll(result)
    } catch (reason) {
      setLoginError(`暂时无法核对授权，将自动重试。\n${errorMessage(reason)}`)
    } finally {
      end("poll")
    }
  }

  useEffect(() => {
    if (!authorization || !loginOpen || loginMode !== "browser") return
    let cancelled = false
    let timer: number | undefined

    const schedule = () => {
      timer = window.setTimeout(
        () => {
          if (!begin("poll")) {
            schedule()
            return
          }
          if (authorization.expiresAt <= Math.floor(Date.now() / 1000)) {
            end("poll")
            finishLoginPoll({ status: "expired" })
            return
          }
          void call("connections_login_poll", {
            operationId: authorization.operationId,
          })
            .then((result) => {
              if (cancelled || finishLoginPoll(result)) return
              schedule()
            })
            .catch((reason) => {
              if (cancelled) return
              setLoginError(
                `暂时无法核对授权，将自动重试。\n${errorMessage(reason)}`
              )
              schedule()
            })
            .finally(() => end("poll"))
        },
        Math.max(1, authorization.intervalSecs) * 1000
      )
    }

    schedule()
    return () => {
      cancelled = true
      if (timer !== undefined) window.clearTimeout(timer)
    }
  }, [authorization, begin, end, finishLoginPoll, loginMode, loginOpen])

  const openAddConnection = (mode: AddConnectionMode) => {
    if (busy) return
    setAuthorization(undefined)
    setLoginMode(mode)
    setLoginError(undefined)
    setLoginOpen(true)
  }

  const importCookie = async (
    name: string | undefined,
    accountId: string | undefined,
    content: string,
    nameOffset: number
  ) => {
    if (!begin("import")) return
    setLoginError(undefined)
    try {
      const imported = await call("connections_import_cookie", {
        name,
        ...(name && nameOffset ? { nameOffset } : {}),
        accountId,
        content,
      })
      if (imported.partial) {
        if (imported.accounts.length) onAccountsSaved(imported.accounts)
        if (imported.savedCount > 0) onRefresh()
        setLoginError(imported.partial.message)
        return imported.partial.retryFrom
      }
      toast.add({
        title: `已保存 ${imported.savedCount} 条登录数据`,
        type: "success",
      })
      setAuthorization(undefined)
      setLoginOpen(false)
      onAccountsSaved(imported.accounts)
      onRefresh()
    } catch (reason) {
      setLoginError(errorMessage(reason))
    } finally {
      end("import")
    }
  }

  // Keep the retry draft mounted when the first saved account replaces the empty state.
  const connectionEditors = (
    <Fragment key="connection-editors">
      <ProviderEditorDialog
        open={editorOpen}
        onOpenChange={(open) => {
          setEditorOpen(open)
          if (!open) setEditor(emptyProvider())
        }}
        provider={editor}
        modelSync={modelSync.status(editor)}
        onProviderChange={setEditor}
        onSaved={(saved) => {
          modelSync.saved(saved)
          setEditor(emptyProvider())
          setEditorOpen(false)
          onRefresh()
        }}
      />
      <AccountRemarkDialog
        key={`remark-${remarkAccount?.id ?? "closed"}`}
        account={remarkAccount}
        open={Boolean(remarkAccount)}
        onOpenChange={(open) => {
          if (!open) setRemarkAccount(undefined)
        }}
        onSaved={onRefresh}
      />
      {loginOpen && (
        <AddConnectionDialog
          open={loginOpen}
          mode={loginMode}
          onModeChange={(mode) => {
            if (mode !== "browser") setAuthorization(undefined)
            setLoginMode(mode)
            setLoginError(undefined)
          }}
          onOpenChange={(open) => {
            if (!open && busy) return
            setLoginOpen(open)
            if (!open) {
              setAuthorization(undefined)
              setLoginError(undefined)
            }
          }}
          authorization={authorization}
          starting={busy === "login"}
          polling={busy === "poll"}
          importing={busy === "import"}
          error={loginError}
          onStart={() => void startLogin()}
          onOpenPage={() => call("connections_open_login_page")}
          onCheck={() => void checkLogin()}
          onProviderSaved={(saved) => {
            modelSync.saved(saved)
            setLoginOpen(false)
            onRefresh()
          }}
          onImport={importCookie}
        />
      )}
      <ResetCreditsDialog
        key={`reset-credits-${resetCreditAccountId ?? "closed"}`}
        account={resetCreditAccount}
        open={Boolean(resetCreditAccountId && resetCreditAccount)}
        onOpenChange={(nextOpen) => {
          if (!nextOpen) setResetCreditAccountId(undefined)
        }}
        onChanged={onRefresh}
      />
    </Fragment>
  )

  if (!connections || (selectedId && !selected)) {
    return <ProvidersLoading />
  }

  if (!selected) {
    return (
      <div className="flex min-h-full flex-col justify-center px-3">
        <Empty>
          <EmptyHeader>
            <EmptyTitle>还没有连接</EmptyTitle>
          </EmptyHeader>
          <AddConnectionToolbar
            disabled={Boolean(busy)}
            onOpen={openAddConnection}
          />
        </Empty>
        {connectionEditors}
      </div>
    )
  }

  const isAccount = selected.kind === "account"
  const item = selected.value
  const account = isAccount ? (item as OfficialAccountView) : undefined
  const provider = !isAccount ? (item as Provider) : undefined
  const displayName = account?.remark || item.name
  const estimating = busy === "estimate"
  const actionBusy = Boolean(busy)
  const canEstimate = Boolean(account)

  const estimateQuota = async () => {
    if (!account || !begin("estimate")) return
    try {
      toast.add(estimateFeedback(await estimateAccountQuota(account.id)))
    } catch (reason) {
      toast.add({
        title: "额度估算失败",
        description: errorMessage(reason),
        type: "error",
      })
    } finally {
      end("estimate")
      onRefresh()
    }
  }

  return (
    <div className="flex min-h-full flex-col gap-3 px-3 pt-1 pb-3">
      <Card
        key={item.id}
        size="sm"
        className="shrink-0 data-[size=sm]:[--card-spacing:--spacing(3)]"
      >
        {isAccount ? (
          <AccountCardHeader
            account={account!}
            displayName={displayName}
            onOpenResetCredits={() => setResetCreditAccountId(account!.id)}
          />
        ) : (
          <CardHeader className="border-b">
            <div className="flex min-w-0 items-center gap-2">
              <CardTitle className="min-w-0 truncate" title={displayName}>
                {displayName}
              </CardTitle>
              {item.active ? (
                <Badge>当前连接</Badge>
              ) : (
                <span className="text-xs text-muted-foreground">
                  非当前连接
                </span>
              )}
            </div>
            <CardDescription className="truncate" title={provider?.baseUrl}>
              {provider?.baseUrl}
            </CardDescription>
          </CardHeader>
        )}
        {isAccount ? (
          <AccountDetailContent account={account!} />
        ) : (
          <CardContent className="grid grid-cols-2 gap-x-6 gap-y-2">
            <Detail
              label="接入方式"
              value={
                provider?.apiType === "chat"
                  ? "Chat Completions"
                  : "Responses API"
              }
            />
            <Detail
              label="凭据状态"
              value={
                provider?.hasApiKey ? "API Key 已保存" : "等待填写 API Key"
              }
            />
            <Detail label="最近更新" value={formatDate(item.updatedAt, true)} />
            <Detail
              label="写入 Codex 的模型"
              value={modelSummary(provider!, modelSync.status(provider!))}
            />
          </CardContent>
        )}
        <CardFooter className="shrink-0 flex-wrap gap-2 py-2">
          {isAccount ? (
            <>
              {!account!.active && (
                <Button
                  size="sm"
                  disabled={
                    actionBusy || accountWorkspaceIsDeactivated(account!)
                  }
                  onClick={() =>
                    void run(
                      "activate",
                      () => activateConfirmed(connections, "account", item.id),
                      {
                        failure: "切换连接失败",
                        feedback: activationFeedback,
                        onSettled: onRefresh,
                      }
                    )
                  }
                >
                  切换使用
                </Button>
              )}
              <Button
                size="sm"
                disabled={actionBusy}
                aria-busy={busy === "quota"}
                onClick={() =>
                  void run("quota", () => refreshAccountQuota(item.id), {
                    feedback: "额度已刷新",
                    failure: "刷新额度失败",
                    onSettled: onRefresh,
                  })
                }
              >
                {busy === "quota" ? <Spinner data-icon="inline-start" /> : null}
                刷新额度
              </Button>
              <Button
                size="sm"
                variant="outline"
                disabled={actionBusy || !canEstimate}
                aria-busy={estimating}
                onClick={() => void estimateQuota()}
              >
                {estimating ? <Spinner data-icon="inline-start" /> : null}
                {estimating ? "刷新并估算中" : "额度估算"}
              </Button>
              <Button
                size="sm"
                variant="ghost"
                disabled={actionBusy}
                aria-busy={busy === "login-refresh"}
                onClick={() =>
                  void run(
                    "login-refresh",
                    () => refreshAccountLogin(item.id),
                    {
                      feedback: loginFeedback,
                      failure: "刷新登录失败",
                      onSettled: onRefresh,
                    }
                  )
                }
              >
                {busy === "login-refresh" ? (
                  <Spinner data-icon="inline-start" />
                ) : null}
                立即刷新登录
              </Button>
              <Button
                size="sm"
                className="ml-auto"
                variant="ghost"
                disabled={actionBusy}
                onClick={() => setRemarkAccount(account)}
              >
                编辑备注
              </Button>
            </>
          ) : (
            <>
              <Button
                size="sm"
                disabled={actionBusy}
                aria-busy={busy === "test"}
                onClick={() =>
                  void run("test", () => testProviderConnection(item.id), {
                    feedback: "模型列表接口可访问",
                    failure: "连接测试失败",
                    onSuccess: onRefresh,
                  })
                }
              >
                {busy === "test" && <Spinner data-icon="inline-start" />}
                测试连接
              </Button>
              <Button
                size="sm"
                variant="outline"
                disabled={actionBusy}
                aria-busy={busy === "models"}
                onClick={() =>
                  void run("models", () => modelSync.sync(provider!), {
                    failure: "同步模型失败",
                    onSettled: onRefresh,
                  })
                }
              >
                {busy === "models" && <Spinner data-icon="inline-start" />}
                {modelSync.status(provider!)?.error
                  ? "重试同步模型"
                  : "同步模型"}
              </Button>
              <Button
                size="sm"
                className="ml-auto"
                variant="ghost"
                disabled={actionBusy}
                onClick={() => {
                  if (!provider) return
                  setEditor(cloneProviderForEditing(provider))
                  setEditorOpen(true)
                }}
              >
                编辑 API 服务
              </Button>
            </>
          )}
        </CardFooter>
      </Card>
      <AddConnectionToolbar disabled={actionBusy} onOpen={openAddConnection} />
      {connectionEditors}
    </div>
  )
}

function ProvidersLoading() {
  return (
    <div
      className="flex h-full min-h-0 flex-col gap-2 px-3 pt-1 pb-3"
      aria-label="正在读取账号与服务"
      aria-busy="true"
    >
      <Card size="sm" className="shrink-0">
        <CardHeader className="border-b">
          <Skeleton className="h-5 w-36" />
          <Skeleton className="h-3.5 w-56" />
          <div className="flex flex-wrap gap-1.5">
            <Skeleton className="h-5 w-24" />
            <Skeleton className="h-5 w-28" />
          </div>
        </CardHeader>
        <CardContent className="flex flex-col gap-2">
          <div className="flex items-center gap-1.5">
            <Skeleton className="h-3.5 w-8" />
          </div>
          <div className="grid grid-cols-2 gap-2">
            {Array.from({ length: 2 }, (_, index) => (
              <div key={index} className="flex min-w-0 flex-col gap-1.5">
                <div className="flex items-center gap-1.5">
                  <Skeleton className="h-5 w-12" />
                  <Skeleton className="h-3.5 w-16" />
                </div>
                <Skeleton className="h-1 w-full" />
                <Skeleton className="h-3.5 w-32 max-w-full" />
              </div>
            ))}
          </div>
          <Skeleton className="h-3.5 w-52 max-w-full" />
          <div className="grid min-w-0 grid-cols-3 gap-2">
            {Array.from({ length: 3 }, (_, index) => (
              <div key={index} className="flex min-w-0 items-center gap-1">
                <Skeleton className="h-3.5 w-14" />
                <Skeleton className="h-3.5 w-20 max-w-full" />
              </div>
            ))}
          </div>
        </CardContent>
        <CardFooter className="gap-2 py-2">
          <Skeleton className="h-8 w-24" />
          <Skeleton className="h-8 w-24" />
          <Skeleton className="h-8 w-28" />
        </CardFooter>
      </Card>
    </div>
  )
}

function AccountCardHeader({
  account,
  displayName,
  onOpenResetCredits,
}: {
  account: OfficialAccountView
  displayName: string
  onOpenResetCredits: () => void
}) {
  const loginStatus = loginVerificationText(account)
  const maintenanceStatus = credentialRefreshText(account)
  const planText = accountPlanText(account)
  const showEmail = account.email && account.email.trim() !== displayName.trim()
  const needsLogin =
    account.credentialRefresh.verification === "invalid" &&
    account.credentialRefresh.status === "reauthentication_required"

  return (
    <CardHeader className="grid-cols-[minmax(0,1fr)_auto] gap-3 border-b has-data-[slot=card-description]:grid-rows-1">
      <div className="flex min-w-0 flex-col gap-1.5">
        <div className="flex min-w-0 items-center gap-2 [&>[data-slot=badge]]:shrink-0">
          <CardTitle className="min-w-0 truncate" title={displayName}>
            {displayName}
          </CardTitle>
          {planText && (
            <span
              className="max-w-32 shrink-0 truncate text-xs text-muted-foreground"
              title={planText}
            >
              {planText}
            </span>
          )}
          {account.active ? (
            <Badge>当前连接</Badge>
          ) : (
            <span className="shrink-0 text-xs text-muted-foreground">
              非当前连接
            </span>
          )}
        </div>
        <CardDescription className="flex min-w-0 items-center gap-2 text-xs">
          {showEmail && (
            <>
              <span className="min-w-0 truncate" title={account.email}>
                {account.email}
              </span>
              <span aria-hidden="true">·</span>
            </>
          )}
          <span className="shrink-0">
            {account.source === "proxy_import"
              ? "Cookie 登录数据"
              : "OpenAI 官方授权"}
          </span>
        </CardDescription>
        <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1 text-xs text-muted-foreground">
          <span
            className={
              ["invalid", "workspace_or_permission", "check_failed"].includes(
                account.credentialRefresh.verification ?? ""
              )
                ? "font-medium text-destructive"
                : undefined
            }
          >
            {loginStatus}
          </span>
          {!needsLogin && (
            <span
              className={
                ["reauthentication_required", "not_refreshable"].includes(
                  account.credentialRefresh.status
                )
                  ? "font-medium text-destructive"
                  : undefined
              }
            >
              {maintenanceStatus}
            </span>
          )}
        </div>
      </div>
      <Button
        type="button"
        variant="outline"
        size="sm"
        className="self-center"
        onClick={onOpenResetCredits}
        aria-label={`${resetCreditCountText(account)}，打开重置卡列表`}
        aria-haspopup="dialog"
      >
        {resetCreditCountText(account)}
        <HugeiconsIcon icon={ArrowRight01Icon} data-icon="inline-end" />
      </Button>
    </CardHeader>
  )
}

function AccountDetailContent({ account }: { account: OfficialAccountView }) {
  const quotaWindows = displayQuotaWindows(account.quota)
  const quotaStatus = quotaStatusText(account)
  const sameLoginError =
    account.quota.status === "unauthorized" &&
    !accountWorkspaceIsDeactivated(account) &&
    (account.credentialRefresh.verification === "invalid" ||
      account.credentialRefresh.status === "reauthentication_required")
  const estimates = quotaWindows.map((quota) =>
    quotaWindowEstimate(account.quota.estimates ?? [], quota)
  )

  return (
    <CardContent className="flex flex-col gap-3">
      {!sameLoginError && (
        <section aria-label="额度" className="py-1">
          {quotaWindows.length ? (
            <div className="flex flex-col gap-1.5">
              <div
                className={
                  quotaWindows.length > 1
                    ? "grid grid-cols-2 gap-6"
                    : "grid gap-2"
                }
              >
                {quotaWindows.map((quota, index) => {
                  const estimate = estimates[index]
                  return (
                    <QuotaWindow
                      key={`${quota.windowSeconds}-${quota.resetAt ?? "missing"}`}
                      quota={quota}
                      estimate={
                        estimate
                          ? `整周期估算 ${formatUsd(estimate.estimatedTotalMicrousd)}`
                          : "尚未估算"
                      }
                    />
                  )
                })}
              </div>
              {estimates.some(Boolean) && (
                <p className="text-xs leading-relaxed text-muted-foreground">
                  本机估算，非官方账单。
                </p>
              )}
            </div>
          ) : (
            <div className="flex flex-col gap-1 text-sm">
              {!quotaStatus.includes("额度") && (
                <span className="text-xs text-muted-foreground">额度</span>
              )}
              <span
                className={
                  ["unauthorized", "error"].includes(account.quota.status)
                    ? "break-words text-destructive"
                    : "break-words"
                }
              >
                {quotaStatus}
              </span>
            </div>
          )}
        </section>
      )}

      <details className="border-t pt-2 text-xs text-muted-foreground">
        <summary className="w-fit cursor-pointer">维护记录</summary>
        <div className="mt-2 flex flex-wrap gap-x-5 gap-y-1 tabular-nums">
          <MaintenanceRecord
            label="上次刷新"
            value={formatDate(account.credentialRefresh.lastRefreshAt, true)}
          />
          <MaintenanceRecord
            label="上次检查"
            value={formatDate(account.credentialRefresh.lastCheckAt, true)}
          />
          <MaintenanceRecord
            label="资料更新"
            value={formatDate(account.updatedAt, true)}
          />
        </div>
      </details>
    </CardContent>
  )
}

function MaintenanceRecord({ label, value }: { label: string; value: string }) {
  return (
    <span>
      {label} {value}
    </span>
  )
}

function Detail({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex flex-col gap-0.5">
      <span className="text-xs text-muted-foreground">{label}</span>
      <span className="truncate font-medium" title={value}>
        {value}
      </span>
    </div>
  )
}

function AddConnectionToolbar({
  disabled,
  onOpen,
}: {
  disabled: boolean
  onOpen: (mode: AddConnectionMode) => void
}) {
  return (
    <div
      role="group"
      aria-label="添加连接"
      className="flex flex-wrap items-center gap-1"
    >
      {connectionModes.map(({ value: mode, label }) => (
        <Button
          key={mode}
          type="button"
          size="sm"
          variant="ghost"
          className="text-muted-foreground hover:text-foreground"
          disabled={disabled}
          onClick={() => onOpen(mode)}
        >
          {label}
        </Button>
      ))}
    </div>
  )
}
