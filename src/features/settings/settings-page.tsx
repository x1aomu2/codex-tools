import { useLayoutEffect, useMemo, useRef, useState } from "react"
import { open } from "@tauri-apps/plugin-dialog"
import {
  Copy01Icon,
  FolderOpenIcon,
  InformationCircleIcon,
  Refresh01Icon,
} from "@hugeicons/core-free-icons"
import { HugeiconsIcon } from "@hugeicons/react"

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import {
  Card,
  CardAction,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card"
import {
  Dialog,
  DialogBody,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import {
  Field,
  FieldDescription,
  FieldGroup,
  FieldLabel,
} from "@/components/ui/field"
import {
  InputGroup,
  InputGroupAddon,
  InputGroupButton,
  InputGroupInput,
} from "@/components/ui/input-group"
import { Skeleton } from "@/components/ui/skeleton"
import { Spinner } from "@/components/ui/spinner"
import { toast } from "@/components/ui/toast"
import { activationFeedback } from "@/features/providers/connection-utils"
import { identities } from "@/lib/connection-identity"
import { launchFeedback, unlockLabel } from "./unlock-feedback"
import { errorMessage } from "@/lib/format"
import { writeClipboardText } from "@/lib/clipboard"
import { useAsyncAction } from "@/hooks/use-async-action"
import { call } from "@/lib/ipc"
import { createRequestGate } from "@/lib/request-gate"
import type { RequestGate } from "@/lib/request-gate"
import type {
  CodexAppSetting,
  ConfigPatchPreview,
  ModelUnlockStatus,
  SettingsOverview,
  SettingsSection,
  SupportDiagnostics,
} from "@/types"

async function officialTarget() {
  const data = await call("connections_list")
  const { officialAccounts } = data
  const candidate =
    officialAccounts.find((item) => item.active) ??
    officialAccounts.reduce<(typeof officialAccounts)[number] | undefined>(
      (last, next) => (!last || next.updatedAt >= last.updatedAt ? next : last),
      undefined
    )
  if (!candidate) throw new Error("请先在“连接”中登录 OpenAI。")
  const all = identities(data)
  const target = all.find(
    (item) => item.kind === "account" && item.id === candidate.id
  )!
  return {
    id: target.id,
    label: target.label,
    confirmation: {
      targets: [target],
      active: all.find((item) => item.active),
    },
  }
}
export function SettingsPage({
  refreshRevision,
  section,
  onRefresh,
  onLoadingChange,
}: {
  refreshRevision: number
  onRefresh: () => void
  section: SettingsSection
  onLoadingChange?: (loading: boolean) => void
}) {
  const [overview, setOverview] = useState<SettingsOverview>()
  const [app, setApp] = useState<CodexAppSetting>()
  const [unlock, setUnlock] = useState<ModelUnlockStatus>()
  const unlockRead = useRef<
    { revision: number; request: Promise<ModelUnlockStatus> } | undefined
  >(undefined)
  const [diagnostics, setDiagnostics] = useState<SupportDiagnostics>()
  const [preview, setPreview] = useState<{
    value: ConfigPatchPreview
    request: ReturnType<RequestGate["begin"]>
  }>()
  const [previewRequests] = useState(createRequestGate)
  const { busy, begin, end, run } = useAsyncAction()
  const requestKey = useMemo(
    () => ({ section, refreshRevision }),
    [section, refreshRevision]
  )
  const [official, setOfficial] = useState<{
    key: typeof requestKey
    target: Awaited<ReturnType<typeof officialTarget>>
  }>()
  const activeOfficial =
    official?.key === requestKey ? official.target : undefined
  const [loadError, setLoadError] = useState<{
    key: typeof requestKey
    message: string
  }>()

  // Lock the header refresh before the retry frame becomes interactive.
  useLayoutEffect(() => {
    previewRequests.invalidate()
    let cancelled = false
    onLoadingChange?.(true)
    function readUnlock() {
      if (unlockRead.current?.revision === refreshRevision)
        return unlockRead.current.request
      const request = call("settings_model_unlock_status").finally(() => {
        if (unlockRead.current?.request === request)
          unlockRead.current = undefined
      })
      unlockRead.current = { revision: refreshRevision, request }
      return request
    }
    const request =
      section === "diagnostics"
        ? call("settings_get_diagnostics").then((next) => {
            if (!cancelled) {
              setDiagnostics(next)
              setLoadError(undefined)
            }
          })
        : section === "app"
          ? call("settings_get_codex_app").then((next) => {
              if (!cancelled) {
                setApp(next)
                setLoadError(undefined)
              }
            })
          : section === "unlock"
            ? readUnlock().then((next) => {
                if (!cancelled) {
                  setUnlock(next)
                  setLoadError(undefined)
                }
              })
            : call("settings_get_overview").then((next) => {
                if (!cancelled) {
                  setOverview(next)
                  setLoadError(undefined)
                }
              })
    void request
      .catch((reason) => {
        if (!cancelled)
          setLoadError({
            key: requestKey,
            message: errorMessage(reason),
          })
      })
      .finally(() => {
        if (!cancelled) onLoadingChange?.(false)
      })
    return () => {
      cancelled = true
      onLoadingChange?.(false)
    }
  }, [onLoadingChange, previewRequests, refreshRevision, section, requestKey])

  const onPreview = async () => {
    if (!begin("preview")) return
    const request = previewRequests.begin()
    let retained = false
    try {
      const next = await call("settings_preview_activation")
      if (previewRequests.isCurrent(request)) {
        setPreview({ value: next, request })
        retained = true
      }
    } catch (reason) {
      if (!previewRequests.isCurrent(request)) return
      toast.add({
        title: "无法生成预览",
        description: errorMessage(reason),
        type: "error",
      })
    } finally {
      if (!retained) previewRequests.finish(request)
      end("preview")
    }
  }

  const loading =
    (section === "config" && !overview) ||
    (section === "diagnostics" && !diagnostics) ||
    (section === "app" && !app) ||
    (section === "unlock" && !unlock)

  const sectionError = loadError?.key === requestKey ? loadError.message : null
  const activePreview =
    section === "config" &&
    preview &&
    previewRequests.isCurrent(preview.request)
      ? preview.value
      : undefined
  const closePreview = () => {
    if (preview) previewRequests.finish(preview.request)
    setPreview(undefined)
  }

  if (loading && sectionError)
    return (
      <div className="min-h-full px-3 pt-1 pb-3">
        <Alert variant="destructive">
          <HugeiconsIcon icon={InformationCircleIcon} />
          <AlertTitle>无法读取设置</AlertTitle>
          <AlertDescription>{sectionError}</AlertDescription>
        </Alert>
        {section === "unlock" && (
          <Button
            className="mt-2"
            variant="outline"
            size="sm"
            onClick={onRefresh}
          >
            <HugeiconsIcon icon={Refresh01Icon} data-icon="inline-start" />
            重试
          </Button>
        )}
      </div>
    )

  if (loading)
    return (
      <div className="min-h-full px-3 pt-1 pb-3" role="status" aria-busy="true">
        <span className="sr-only">正在读取设置</span>
        <Skeleton className="min-h-full rounded-2xl" />
      </div>
    )

  return (
    <div className="flex min-h-full flex-col gap-3 px-3 pt-1 pb-3">
      {sectionError && (
        <Alert variant="destructive">
          <HugeiconsIcon icon={InformationCircleIcon} />
          <AlertTitle>设置刷新失败</AlertTitle>
          <AlertDescription>{sectionError}</AlertDescription>
        </Alert>
      )}
      {section === "config" && (
        <ConfigSection
          overview={overview!}
          busy={busy}
          onPreview={onPreview}
          onOfficial={() =>
            void run(
              "preview-official",
              async () =>
                setOfficial({
                  key: requestKey,
                  target: await officialTarget(),
                }),
              { failure: "无法确认官方账号" }
            )
          }
        />
      )}
      {section === "diagnostics" && (
        <DiagnosticsSection diagnostics={diagnostics!} />
      )}
      {section === "app" && (
        <AppSection
          key={`${app!.configured ?? "auto"}:${app!.detected ?? "missing"}`}
          app={app!}
          busy={busy}
          onSave={(path) =>
            run("app", () => call("settings_save_codex_app_path", { path }), {
              feedback: "桌面应用路径已保存",
              failure: "保存程序路径失败",
              onSuccess: onRefresh,
            })
          }
        />
      )}
      {section === "unlock" && (
        <UnlockSection
          status={unlock!}
          busy={busy}
          onUnlock={() =>
            void run("unlock", () => call("settings_unlock_models"), {
              failure: "解锁模型失败",
              onSuccess: onRefresh,
            })
          }
          onDebug={() =>
            void run("debug", () => call("settings_launch_codex_debug"), {
              failure: "启动调试实例失败",
              feedback: launchFeedback,
              onSettled: onRefresh,
            })
          }
        />
      )}

      <Dialog
        open={Boolean(activeOfficial)}
        onOpenChange={(open) => {
          if (!open && !busy) setOfficial(undefined)
        }}
      >
        <DialogContent showCloseButton={!busy}>
          <DialogHeader>
            <DialogTitle>恢复 OpenAI 官方配置？</DialogTitle>
            <DialogDescription className="[overflow-wrap:anywhere]">
              将使用 {activeOfficial?.label}
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button
              variant="outline"
              disabled={Boolean(busy)}
              onClick={() => setOfficial(undefined)}
            >
              取消
            </Button>
            <Button
              disabled={Boolean(busy)}
              onClick={() =>
                activeOfficial &&
                void run(
                  "official",
                  async () => {
                    const next = await officialTarget()
                    if (JSON.stringify(next) !== JSON.stringify(activeOfficial))
                      throw new Error("账号已变化，请重新确认。")
                    return call("connections_activate_account", {
                      id: next.id,
                      confirmation: next.confirmation,
                    })
                  },
                  {
                    failure: "恢复官方配置失败",
                    feedback: activationFeedback,
                    onSettled: () => {
                      setOfficial(undefined)
                      onRefresh()
                    },
                  }
                )
              }
            >
              确认恢复
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
      <Dialog
        open={Boolean(activePreview)}
        onOpenChange={(open) => {
          if (!open && busy === "apply") return
          closePreview()
        }}
      >
        <DialogContent
          showCloseButton={busy !== "apply"}
          aria-busy={busy === "apply"}
        >
          <DialogHeader>
            <DialogTitle>配置变更预览</DialogTitle>
            <DialogDescription>{activePreview?.targetPath}</DialogDescription>
          </DialogHeader>
          <DialogBody>
            <ul className="list-disc space-y-1 pl-5">
              {activePreview?.changes.map((change) => (
                <li key={change}>{change}</li>
              ))}
            </ul>
            <pre className="max-h-56 overflow-auto overscroll-contain rounded-lg bg-muted p-3 text-xs whitespace-pre-wrap">
              {activePreview?.rendered}
            </pre>
          </DialogBody>
          <DialogFooter>
            <Button
              variant="outline"
              disabled={busy === "apply"}
              onClick={closePreview}
            >
              取消
            </Button>
            <Button
              disabled={Boolean(busy)}
              onClick={() =>
                activePreview &&
                void run(
                  "apply",
                  () =>
                    call("settings_apply_activation", {
                      operationId: activePreview.operationId,
                    }),
                  {
                    feedback: "配置已应用",
                    failure: "应用配置失败",
                    onSuccess: () => {
                      onRefresh()
                      closePreview()
                    },
                  }
                )
              }
            >
              {busy === "apply" && <Spinner data-icon="inline-start" />}应用配置
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  )
}

function ConfigSection({
  overview,
  busy,
  onPreview,
  onOfficial,
}: {
  overview: SettingsOverview
  busy?: string
  onPreview: () => Promise<void>
  onOfficial: () => void
}) {
  const inspection = overview.inspection
  return (
    <Card size="sm">
      <CardHeader className="gap-1">
        <div className="flex items-center gap-2">
          <CardTitle>Codex 配置</CardTitle>
          <Badge variant={inspection.valid ? "secondary" : "destructive"}>
            {inspection.valid ? "配置有效" : "需要处理"}
          </Badge>
        </div>
        <CardDescription className="break-all">
          {inspection.path}
        </CardDescription>
      </CardHeader>
      <CardContent className="grid gap-3">
        <div className="grid grid-cols-2 gap-4">
          <Detail
            label="当前服务"
            value={
              inspection.valid ? inspection.activeProvider || "未指定" : "未知"
            }
          />
          <Detail
            label="托管配置"
            value={
              !inspection.valid
                ? "未知"
                : inspection.managedProviderPresent
                  ? "已写入"
                  : "未写入"
            }
          />
        </div>
        {inspection.warnings.length > 0 && (
          <Alert variant="destructive">
            <HugeiconsIcon icon={InformationCircleIcon} />
            <AlertTitle>配置警告</AlertTitle>
            <AlertDescription>
              {inspection.warnings.join("；")}
            </AlertDescription>
          </Alert>
        )}
        <div className="flex gap-2">
          <Button
            disabled={!overview.canPreviewCustom || Boolean(busy)}
            onClick={() => void onPreview()}
          >
            {busy === "preview" && <Spinner data-icon="inline-start" />}
            预览自定义配置
          </Button>
          <Button
            variant="outline"
            disabled={Boolean(busy)}
            onClick={onOfficial}
          >
            恢复 OpenAI 官方
          </Button>
        </div>
      </CardContent>
    </Card>
  )
}

function DiagnosticsSection({
  diagnostics,
}: {
  diagnostics: SupportDiagnostics
}) {
  const content = JSON.stringify(diagnostics, null, 2)
  const report = [
    "## Codex Tools 支持报告",
    "",
    "> 已隐藏敏感字段。分享前请核对文件路径和警告内容。",
    "",
    "```json",
    content,
    "```",
  ].join("\n")
  const copyReport = async () => {
    try {
      await writeClipboardText(report)
      toast.add({ title: "支持报告已复制", type: "success" })
    } catch (reason) {
      toast.add({
        title: "复制失败",
        description: errorMessage(reason),
        type: "error",
      })
    }
  }
  const proxyConfigured =
    diagnostics.network.environmentProxyConfigured ||
    diagnostics.network.systemProxyConfigured
  return (
    <Card size="sm">
      <CardHeader className="border-b">
        <CardTitle>支持报告</CardTitle>
        <CardDescription>
          {formatDiagnosticTime(diagnostics.generatedAt)}
        </CardDescription>
        <CardAction>
          <Button size="sm" variant="outline" onClick={() => void copyReport()}>
            <HugeiconsIcon icon={Copy01Icon} data-icon="inline-start" />
            复制支持报告
          </Button>
        </CardAction>
      </CardHeader>
      <CardContent className="grid gap-3">
        <details className="text-sm text-muted-foreground">
          <summary className="w-fit cursor-pointer">查看脱敏范围</summary>
          <p className="mt-1">
            隐藏密钥、Cookie、Token、账号标识、邮箱、自定义请求头值和代理地址。分享前请核对文件路径和警告内容。
          </p>
        </details>

        <div className="grid grid-cols-2 gap-4">
          <Detail
            label="应用与系统"
            value={`${diagnostics.app.version} · ${diagnostics.system.os}/${diagnostics.system.architecture}`}
          />
          <Detail
            label="配置"
            value={diagnostics.configuration.valid ? "有效" : "需要处理"}
          />
          <Detail
            label="用量数据库"
            value={
              diagnostics.storage.usageDatabase.quickCheck === "ok"
                ? diagnostics.storage.usageDatabase.eventCount == null
                  ? "事件数未知"
                  : `正常 · ${diagnostics.storage.usageDatabase.eventCount} 条事件`
                : diagnostics.storage.usageDatabase.quickCheck
            }
          />
          <Detail
            label="会话与网络"
            value={`${diagnostics.storage.indexedSessionCount == null ? "会话读取失败" : diagnostics.storage.indexedSessionCount + " 个会话"} · ${proxyConfigured ? "已配置代理" : "未检测到代理配置"}`}
          />
        </div>

        {diagnostics.warnings.length > 0 && (
          <Alert variant="destructive">
            <HugeiconsIcon icon={InformationCircleIcon} />
            <AlertTitle>检测到 {diagnostics.warnings.length} 项问题</AlertTitle>
            <AlertDescription>
              {diagnostics.warnings.join("；")}
            </AlertDescription>
          </Alert>
        )}

        <details className="border-t pt-3">
          <summary className="cursor-pointer text-sm font-medium">
            查看完整报告
          </summary>
          <pre className="mt-2 max-h-64 overflow-auto overscroll-contain rounded-lg bg-muted p-3 text-xs whitespace-pre-wrap">
            {content}
          </pre>
        </details>
      </CardContent>
    </Card>
  )
}

function formatDiagnosticTime(value: string) {
  const date = new Date(value)
  return Number.isNaN(date.getTime()) ? value : date.toLocaleString()
}

function AppSection({
  app,
  busy,
  onSave,
}: {
  app: CodexAppSetting
  busy?: string
  onSave: (path: string | null) => Promise<boolean>
}) {
  const savedPath = app.configured ?? app.detected ?? ""
  const [path, setPath] = useState(savedPath)
  const save = async (next: string | null) => {
    const normalized = next?.trim() || null
    const saved = await onSave(normalized)
    if (saved && normalized === (app.configured ?? null))
      setPath(normalized ?? savedPath)
  }
  const dirty = path !== savedPath
  const invalid =
    app.configured && !(app.configuredValid ?? app.configured === app.detected)
  const isWindows = /Windows/i.test(navigator.userAgent)
  const choose = async () => {
    try {
      const result = await open({
        // macOS 可选择 .app 应用包或 Contents/MacOS 内的可执行文件；
        // Windows 选择实际的 .exe。
        directory: false,
        multiple: false,
        filters: isWindows
          ? [
              {
                name: "ChatGPT / Codex 可执行文件",
                extensions: ["exe"],
              },
            ]
          : undefined,
        title: "选择 ChatGPT 或 Codex 启动程序",
      })
      if (typeof result === "string") {
        setPath(result)
        void save(result)
      }
    } catch (reason) {
      toast.add({
        title: "无法打开应用选择器",
        description: `${errorMessage(reason)}；也可以直接在输入框中填写路径。`,
        type: "error",
      })
    }
  }
  return (
    <Card size="sm">
      <CardContent>
        <FieldGroup>
          <Field>
            <div className="flex items-center justify-between gap-2">
              <FieldLabel htmlFor="codex-path">
                ChatGPT / Codex 程序路径
              </FieldLabel>
              <span
                className={
                  invalid && !dirty
                    ? "text-xs text-destructive"
                    : "text-xs text-muted-foreground"
                }
              >
                {dirty
                  ? "未保存"
                  : invalid
                    ? "手动路径已失效"
                    : app.configured
                      ? "手动指定"
                      : app.detected
                        ? "自动检测"
                        : "未检测到"}
              </span>
            </div>
            <InputGroup>
              <InputGroupInput
                id="codex-path"
                value={path}
                disabled={Boolean(busy)}
                placeholder={
                  isWindows
                    ? "选择或输入 Codex.exe 的路径"
                    : "/Applications/Codex.app 或包内可执行文件"
                }
                onChange={(event) => setPath(event.target.value)}
              />
              <InputGroupAddon align="inline-end">
                <InputGroupButton
                  size="sm"
                  disabled={Boolean(busy)}
                  aria-label="手动选择 ChatGPT 或 Codex 执行程序"
                  onClick={() => void choose()}
                >
                  <HugeiconsIcon
                    icon={FolderOpenIcon}
                    data-icon="inline-start"
                  />
                  选择程序
                </InputGroupButton>
              </InputGroupAddon>
            </InputGroup>
            {!dirty && invalid && app.detected && (
              <FieldDescription className="break-all">
                当前使用 {app.detected}
              </FieldDescription>
            )}
          </Field>
          <div className="flex gap-2">
            <Button
              disabled={Boolean(busy)}
              onClick={() => void save(path || null)}
            >
              {busy === "app" && <Spinner data-icon="inline-start" />}保存路径
            </Button>
            <Button
              variant="outline"
              disabled={Boolean(busy)}
              onClick={() => void save(null)}
            >
              恢复自动检测
            </Button>
          </div>
        </FieldGroup>
      </CardContent>
    </Card>
  )
}

function UnlockSection({
  status,
  busy,
  onUnlock,
  onDebug,
}: {
  status: ModelUnlockStatus
  busy?: string
  onUnlock: () => void
  onDebug: () => void
}) {
  return (
    <Card size="sm">
      <CardHeader className="flex items-center justify-between">
        <CardTitle>Codex 桌面端</CardTitle>
        <span className="text-sm text-muted-foreground">
          {unlockLabel(status)}
        </span>
      </CardHeader>
      <CardContent className="grid gap-4">
        <dl className="divide-y border-y">
          <StateItem
            label="应用路径"
            value={status.appFound ? "已找到" : "未找到"}
          />
          <StateItem
            label="运行状态"
            value={status.appRunning ? "运行中" : "未运行"}
          />
          <StateItem
            label="调试端口"
            value={status.debugPort ? String(status.debugPort) : "未连接"}
          />
          {status.state !== "active" &&
            status.state !== "official" &&
            status.state !== "empty" && (
              <StateItem
                label="目录中的模型"
                value={`${status.modelCount} 个`}
              />
            )}
        </dl>
        {status.warning && (
          <Alert>
            <HugeiconsIcon icon={InformationCircleIcon} />
            <AlertDescription>{status.warning}</AlertDescription>
          </Alert>
        )}
        <div className="flex flex-wrap gap-2">
          <Button
            disabled={
              Boolean(busy) ||
              !status.appFound ||
              status.state === "official" ||
              status.state === "empty"
            }
            onClick={onUnlock}
          >
            {busy === "unlock" && <Spinner data-icon="inline-start" />}
            解锁模型
          </Button>
          <Button variant="outline" disabled={Boolean(busy)} onClick={onDebug}>
            {busy === "debug" && <Spinner data-icon="inline-start" />}
            启动调试实例
          </Button>
        </div>
      </CardContent>
    </Card>
  )
}

function StateItem({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex items-baseline justify-between gap-3 py-2">
      <dt className="text-muted-foreground">{label}</dt>
      <dd className="font-medium tabular-nums">{value}</dd>
    </div>
  )
}
function Detail({ label, value }: { label: string; value: string }) {
  return (
    <div>
      <div className="text-xs text-muted-foreground">{label}</div>
      <div className="mt-1 font-medium break-all">{value}</div>
    </div>
  )
}
