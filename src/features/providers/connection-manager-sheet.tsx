import { useMemo, useRef, useState } from "react"
import {
  Login03Icon,
  Refresh01Icon,
  TestTube01Icon,
} from "@hugeicons/core-free-icons"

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
import { ItemGroup } from "@/components/ui/item"
import {
  Sheet,
  SheetBody,
  SheetContent,
  SheetHeader,
  SheetTitle,
} from "@/components/ui/sheet"
import { Skeleton } from "@/components/ui/skeleton"
import { Spinner } from "@/components/ui/spinner"
import { hiddenOverlayStyles } from "@/components/ui/overlay-styles"
import { toast } from "@/components/ui/toast"
import { useAsyncAction, type ActionFeedback } from "@/hooks/use-async-action"
import {
  deletionPlan,
  deleteConfirmed,
  sameDeletion,
  type DeletePlan,
} from "./connection-deletion"
import { DeleteScope } from "./delete-scope"
import type { OfficialAccountView, Provider, ProviderOverview } from "@/types"

import { AccountManagerDialog } from "./account-manager-dialog"
import { accountTitle } from "@/lib/connection-identity"
import { AccountRemarkDialog } from "./account-remark-dialog"
import {
  accountPlanText,
  accountIsExpired,
  accountWorkspaceIsDeactivated,
  loginFeedback,
  activationFeedback,
  activateConfirmed,
  emptyProvider,
  modelSummary,
  quotaStatusText,
  type ConnectionKind,
} from "./connection-utils"
import {
  ConnectionItem,
  EmptyConnectionItem,
  type PendingAction,
} from "./connection-item"
import {
  refreshAccountLogin,
  refreshAccountQuota,
  useModelSync,
  testProviderConnection,
} from "./connection-actions"
import {
  cloneProviderForEditing,
  ProviderEditorDialog,
} from "./provider-editor-dialog"
import { displayQuotaWindows, quotaResetLabel } from "./quota-estimate"
import { resetCreditCountText } from "./reset-credits"

type ConnectionPage = "dashboard" | "providers"

const EMPTY_ACCOUNTS: OfficialAccountView[] = []
const EMPTY_PROVIDERS: Provider[] = []
const EMPTY_SELECTION: readonly string[] = []
export function AccountConnectionDetails({
  account,
}: {
  account: OfficialAccountView
}) {
  const email = account.email.trim()
  const quotaWindows = displayQuotaWindows(account.quota).sort(
    (left, right) => left.windowSeconds - right.windowSeconds
  )

  return (
    <div className="flex min-w-0 flex-col gap-1.5">
      <div className="min-w-0 text-xs [overflow-wrap:anywhere] text-muted-foreground">
        {[
          accountPlanText(account),
          email && email !== accountTitle(account) ? email : "",
          resetCreditCountText(account),
        ]
          .filter(Boolean)
          .join(" · ")}
      </div>

      {quotaWindows.length ? (
        <div
          className={
            quotaWindows.length > 1
              ? "grid min-w-0 grid-cols-2 gap-1.5"
              : "grid min-w-0 gap-1.5"
          }
        >
          {quotaWindows.map((quota) => (
            <div
              key={`${quota.windowSeconds}-${quota.resetAt ?? "missing"}`}
              className="min-w-0"
            >
              <div className="flex min-w-0 flex-wrap items-center gap-x-1.5 gap-y-0.5 text-xs">
                <span className="font-medium text-foreground">
                  {quota.label}
                </span>
                <span className="min-w-0 break-words whitespace-normal tabular-nums">
                  {quota.remainingPercent.toFixed(1)}% 可用
                </span>
              </div>
              <div className="mt-0.5 min-w-0 text-xs leading-relaxed break-words whitespace-normal text-muted-foreground">
                {quotaResetLabel(quota)}
              </div>
            </div>
          ))}
        </div>
      ) : account.quota.status === "unauthorized" &&
        !accountWorkspaceIsDeactivated(account) ? null : (
        <p className="min-w-0 text-xs leading-relaxed break-words whitespace-normal text-muted-foreground">
          {quotaStatusText(account)}
        </p>
      )}
    </div>
  )
}

export function ConnectionManagerSheet({
  open,
  onOpenChange,
  page,
  connections,
  selectedId,
  onSelectedIdChange,
  onChanged,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  page: ConnectionPage
  connections?: ProviderOverview
  selectedId?: string
  onSelectedIdChange: (id: string) => void
  onChanged: () => void
}) {
  const { busy: pending, begin, end, run } = useAsyncAction<PendingAction>()
  const modelSync = useModelSync()
  const [remarkAccount, setRemarkAccount] = useState<OfficialAccountView>()
  const [providerDraft, setProviderDraft] = useState<Provider>(emptyProvider())
  const [providerEditorOpen, setProviderEditorOpen] = useState(false)
  const latestSavedProviders = useRef(new Map<string, Provider>())
  const [deleteTarget, setDeleteTarget] = useState<DeletePlan>()
  const [accountManagerOpen, setAccountManagerOpen] = useState(false)

  const accounts = connections?.officialAccounts ?? EMPTY_ACCOUNTS
  const providers = connections?.providers ?? EMPTY_PROVIDERS
  const frozen = Boolean(pending)
  const childOverlayOpen = Boolean(
    remarkAccount || providerEditorOpen || deleteTarget || accountManagerOpen
  )

  const runAction = <T,>(
    action: PendingAction["action"],
    id: string,
    task: () => Promise<T>,
    feedback: string | ((value: T) => ActionFeedback)
  ) =>
    run({ action, id }, task, {
      feedback,
      failure: {
        activate: "切换连接失败",
        delete: "删除连接失败",
        quota: "刷新额度失败",
        login: "刷新登录失败",
        models: "同步模型失败",
        test: "连接测试失败",
        remark: "保存备注失败",
      }[action],
      onSettled: onChanged,
    })

  const activate = async (kind: ConnectionKind, id: string) => {
    const item =
      kind === "account"
        ? accounts.find((account) => account.id === id)
        : providers.find((provider) => provider.id === id)
    if (!connections || !item || item.active || pending) return
    const activated = await runAction(
      "activate",
      id,
      () => activateConfirmed(connections, kind, id),
      activationFeedback
    )
    if (activated) {
      if (kind === "provider") modelSync.clear(id)
      onSelectedIdChange(id)
    }
  }

  const editAccount = (account: OfficialAccountView) => {
    if (pending) return
    setRemarkAccount(account)
  }

  const editProvider = (provider: Provider) => {
    if (pending) return
    const cached = latestSavedProviders.current.get(provider.id)
    const latest =
      cached && cached.updatedAt >= provider.updatedAt ? cached : provider
    setProviderDraft(cloneProviderForEditing(latest))
    setProviderEditorOpen(true)
  }

  const planFor = (kind: ConnectionKind, id: string) =>
    deletionPlan({ officialAccounts: accounts, providers }, kind, new Set([id]))
  const requestDelete = (kind: ConnectionKind, id: string) => {
    if (pending) return
    const plan = planFor(kind, id)
    if (!plan) return
    if (plan.targets[0]?.active && !plan.fallbacks.length) {
      toast.add({
        title: "无法删除当前连接",
        description: "至少保留一个可用连接。",
        type: "error",
      })
      return
    }
    setDeleteTarget(plan)
  }
  const changed =
    deleteTarget &&
    !sameDeletion(
      deleteTarget,
      planFor(deleteTarget.kind, deleteTarget.targets[0]!.id)
    )
  const deleteConnection = async () => {
    if (!deleteTarget || changed) return
    const key: PendingAction = {
      action: "delete",
      id: deleteTarget.targets[0]!.id,
    }
    if (!begin(key)) return
    try {
      await deleteConfirmed(
        deleteTarget,
        selectedId,
        onSelectedIdChange,
        modelSync.clear
      )
      setDeleteTarget(undefined)
      onChanged()
    } finally {
      end(key)
    }
  }

  const requestSheetOpenChange = (nextOpen: boolean) => {
    if (!nextOpen && pending) return
    onOpenChange(nextOpen)
  }

  const openBatchManager = () => {
    if (pending || accounts.length === 0) return
    onOpenChange(false)
    setAccountManagerOpen(true)
  }

  const accountRows = useMemo(
    () =>
      accounts.map((account) => ({
        account,
        expired: accountIsExpired(account),
        deactivated: accountWorkspaceIsDeactivated(account),
      })),
    [accounts]
  )

  return (
    <>
      <Sheet open={open} onOpenChange={requestSheetOpenChange}>
        <SheetContent
          side="left"
          showCloseButton={!frozen}
          overlayClassName={childOverlayOpen ? hiddenOverlayStyles : undefined}
          className="data-[side=left]:w-96!"
          aria-busy={frozen}
        >
          <SheetHeader>
            <SheetTitle>账号与服务</SheetTitle>
          </SheetHeader>

          <SheetBody className="gap-4">
            {!connections && <ConnectionListSkeleton />}

            {connections && (
              <>
                <section
                  className="flex flex-col gap-1.5"
                  aria-labelledby="account-group-title"
                >
                  <div className="flex items-center justify-between gap-2 px-1">
                    <h3
                      id="account-group-title"
                      className="text-xs font-medium text-muted-foreground"
                    >
                      OpenAI 账号
                    </h3>
                    <Button
                      type="button"
                      size="xs"
                      variant="ghost"
                      disabled={frozen || accounts.length === 0}
                      onClick={openBatchManager}
                    >
                      批量管理
                    </Button>
                  </div>
                  <ItemGroup className="gap-0! divide-y">
                    {accountRows.length === 0 && (
                      <EmptyConnectionItem label="暂无账号" />
                    )}
                    {accountRows.map(({ account, expired, deactivated }) => (
                      <ConnectionItem
                        key={account.id}
                        kind="account"
                        id={account.id}
                        name={accountTitle(account)}
                        description={
                          <AccountConnectionDetails account={account} />
                        }
                        active={account.active}
                        canView={page === "providers"}
                        selected={
                          page === "providers" && selectedId === account.id
                        }
                        unavailable={
                          deactivated ||
                          expired ||
                          account.quota.status === "unauthorized"
                        }
                        unavailableLabel={
                          deactivated ? "工作区已停用" : "登录失效"
                        }
                        activateDisabled={deactivated}
                        frozen={frozen}
                        pending={pending}
                        onView={() => {
                          onSelectedIdChange(account.id)
                          onOpenChange(false)
                        }}
                        onActivate={() => void activate("account", account.id)}
                        onEdit={() => editAccount(account)}
                        onDelete={() => requestDelete("account", account.id)}
                        moreActions={[
                          {
                            label: "刷新额度",
                            icon: Refresh01Icon,
                            onSelect: () =>
                              void runAction(
                                "quota",
                                account.id,
                                () => refreshAccountQuota(account.id),
                                "额度已刷新"
                              ),
                          },
                          {
                            label: "立即刷新登录",
                            icon: Login03Icon,
                            onSelect: () =>
                              void runAction(
                                "login",
                                account.id,
                                () => refreshAccountLogin(account.id),
                                loginFeedback
                              ),
                          },
                        ]}
                      />
                    ))}
                  </ItemGroup>
                </section>

                <section
                  className="flex flex-col gap-1.5"
                  aria-labelledby="provider-group-title"
                >
                  <h3
                    id="provider-group-title"
                    className="px-1 text-xs font-medium text-muted-foreground"
                  >
                    API 服务
                  </h3>
                  <ItemGroup className="gap-0! divide-y">
                    {providers.length === 0 && (
                      <EmptyConnectionItem label="暂无服务" />
                    )}
                    {providers.map((provider) => {
                      return (
                        <ConnectionItem
                          key={provider.id}
                          kind="provider"
                          id={provider.id}
                          name={provider.name}
                          description={modelSummary(
                            provider,
                            modelSync.status(provider)
                          )}
                          active={provider.active}
                          canView={page === "providers"}
                          selected={
                            page === "providers" && selectedId === provider.id
                          }
                          unavailable={!provider.enabled || !provider.hasApiKey}
                          unavailableLabel={
                            provider.enabled ? "缺少密钥" : "已停用"
                          }
                          activateDisabled={
                            !provider.enabled || !provider.hasApiKey
                          }
                          frozen={frozen}
                          pending={pending}
                          onView={() => {
                            onSelectedIdChange(provider.id)
                            onOpenChange(false)
                          }}
                          onActivate={() =>
                            void activate("provider", provider.id)
                          }
                          onEdit={() => editProvider(provider)}
                          onDelete={() =>
                            requestDelete("provider", provider.id)
                          }
                          moreActions={[
                            {
                              label: "测试连接",
                              icon: TestTube01Icon,
                              onSelect: () =>
                                void runAction(
                                  "test",
                                  provider.id,
                                  () => testProviderConnection(provider.id),
                                  "模型列表接口可访问"
                                ),
                            },
                            {
                              label: modelSync.status(provider)?.error
                                ? "重试同步模型"
                                : "同步模型",
                              icon: Refresh01Icon,
                              onSelect: () =>
                                void run(
                                  { action: "models", id: provider.id },
                                  () => modelSync.sync(provider),
                                  {
                                    failure: "同步模型失败",
                                    onSettled: onChanged,
                                  }
                                ),
                            },
                          ]}
                        />
                      )
                    })}
                  </ItemGroup>
                </section>
              </>
            )}
          </SheetBody>
        </SheetContent>
      </Sheet>

      <AccountRemarkDialog
        key={remarkAccount?.id ?? "closed"}
        account={remarkAccount}
        open={Boolean(remarkAccount)}
        onOpenChange={(nextOpen) => {
          if (!nextOpen) setRemarkAccount(undefined)
        }}
        onSaved={onChanged}
      />

      <ProviderEditorDialog
        open={providerEditorOpen}
        onOpenChange={setProviderEditorOpen}
        provider={providerDraft}
        modelSync={modelSync.status(providerDraft)}
        onProviderChange={setProviderDraft}
        onSaved={(saved) => {
          modelSync.saved(saved)
          latestSavedProviders.current.set(saved.id, saved)
          setProviderDraft(saved)
          setProviderEditorOpen(false)
          onChanged()
        }}
      />

      <AlertDialog
        open={Boolean(deleteTarget)}
        onOpenChange={(nextOpen) => {
          if (!nextOpen && pending) return
          if (!nextOpen) setDeleteTarget(undefined)
        }}
      >
        <AlertDialogContent aria-busy={pending?.action === "delete"}>
          <AlertDialogHeader>
            <AlertDialogTitle>
              删除{deleteTarget?.kind === "account" ? "账号" : "服务"}？
            </AlertDialogTitle>
            <AlertDialogDescription>
              本机保存的连接与凭据将被删除，无法撤销。
            </AlertDialogDescription>
          </AlertDialogHeader>
          {deleteTarget && <DeleteScope plan={deleteTarget} />}
          {changed && <div role="alert">连接已变化，请取消后重新确认。</div>}
          <AlertDialogFooter>
            <AlertDialogCancel disabled={pending?.action === "delete"}>
              取消
            </AlertDialogCancel>
            <AlertDialogAction
              variant="destructive"
              disabled={pending?.action === "delete" || !!changed}
              onClick={() => void deleteConnection()}
            >
              {pending?.action === "delete" && (
                <Spinner data-icon="inline-start" />
              )}
              确认删除
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>

      <AccountManagerDialog
        open={accountManagerOpen}
        onOpenChange={setAccountManagerOpen}
        accounts={accounts}
        providers={providers}
        initialSelectedIds={EMPTY_SELECTION}
        selectedId={selectedId}
        onSelectedIdChange={onSelectedIdChange}
        onRefresh={onChanged}
      />
    </>
  )
}

function ConnectionListSkeleton() {
  return (
    <div className="flex flex-col gap-4" aria-label="正在读取连接">
      <div className="flex flex-col gap-2">
        <Skeleton className="h-3 w-20" />
        {[0, 1].map((item) => (
          <div key={item} className="flex items-start gap-2 px-1 py-1.5">
            <div className="flex min-w-0 flex-1 flex-col gap-1.5">
              <Skeleton className="h-3.5 w-32" />
              <Skeleton className="h-3 w-40" />
              <div className="grid grid-cols-2 gap-1.5">
                {[0, 1].map((quota) => (
                  <div key={quota} className="flex min-w-0 flex-col gap-1">
                    <Skeleton className="h-3 w-14" />
                    <Skeleton className="h-3 w-full" />
                  </div>
                ))}
              </div>
            </div>
          </div>
        ))}
      </div>
      <div className="flex flex-col gap-2">
        <Skeleton className="h-3 w-20" />
        {[0, 1].map((item) => (
          <div key={item} className="flex items-center gap-2 px-1 py-1.5">
            <div className="flex min-w-0 flex-1 flex-col gap-1.5">
              <Skeleton className="h-3.5 w-24" />
              <Skeleton className="h-3 w-full" />
            </div>
          </div>
        ))}
      </div>
    </div>
  )
}
