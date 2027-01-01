import { useRef, useState } from "react"
import {
  Copy01Icon,
  ExternalLinkIcon,
  InformationCircleIcon,
} from "@hugeicons/core-free-icons"
import { HugeiconsIcon } from "@hugeicons/react"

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
import { Field, FieldGroup, FieldLabel } from "@/components/ui/field"
import { Input } from "@/components/ui/input"
import { Spinner } from "@/components/ui/spinner"
import {
  Select,
  SelectContent,
  SelectGroup,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select"
import { Textarea } from "@/components/ui/textarea"
import { toast } from "@/components/ui/toast"
import { writeClipboardText } from "@/lib/clipboard"
import { errorMessage } from "@/lib/format"
import type { DeviceAuthorization, Provider } from "@/types"

import {
  connectionModes,
  emptyProvider,
  type AddConnectionMode,
} from "./connection-utils"
import { ProviderEditorForm } from "./provider-editor-dialog"

const MAX_DISPLAY_NAME_LENGTH = 128
const MAX_ACCOUNT_ID_LENGTH = 512
const MAX_COOKIE_CREDENTIAL_LENGTH = 262_144

// Keep the source format and its account metadata when retrying a partial import.
function remainingCookieDraft(content: string, skip: number) {
  const input = content.trim()
  if (!input.startsWith("{") && !input.startsWith("[")) return ""
  function remaining(node: unknown): unknown {
    if (skip === 0) return node
    if (Array.isArray(node)) {
      const items = node.map(remaining).filter((item) => item !== undefined)
      return items.length ? items : undefined
    }
    if (
      node &&
      typeof node === "object" &&
      "accounts" in node &&
      Array.isArray(node.accounts)
    ) {
      const items = node.accounts.slice(skip)
      skip -= Math.min(skip, node.accounts.length)
      return items.length ? { ...node, accounts: items } : undefined
    }
    skip--
    return undefined
  }
  return JSON.stringify(remaining(JSON.parse(input))) ?? ""
}

export function AddConnectionDialog({
  open,
  mode,
  onModeChange,
  onOpenChange,
  authorization,
  starting,
  polling,
  importing,
  error,
  onStart,
  onOpenPage,
  onCheck,
  onImport,
  onProviderSaved,
}: {
  open: boolean
  mode: AddConnectionMode
  onModeChange: (mode: AddConnectionMode) => void
  onOpenChange: (open: boolean) => void
  authorization?: DeviceAuthorization
  starting: boolean
  polling: boolean
  importing: boolean
  error?: string
  onProviderSaved: (provider: Provider) => void
  onStart: () => void
  onOpenPage: () => Promise<void>
  onCheck: () => void
  onImport: (
    name: string | undefined,
    accountId: string | undefined,
    content: string,
    nameOffset: number
  ) => Promise<number | undefined>
}) {
  const [name, setName] = useState("")
  const [openFailed, setOpenFailed] = useState<string>()
  const [accountId, setAccountId] = useState("")
  const [hasContent, setHasContent] = useState(false)
  const contentRef = useRef<HTMLTextAreaElement>(null)
  const retryNameOffset = useRef(0)
  const [provider, setProvider] = useState<Provider>(emptyProvider)
  const [saving, setSaving] = useState(false)
  const busy = starting || polling || importing || saving

  const copyAuthorizationCode = async () => {
    if (!authorization) return
    try {
      await writeClipboardText(authorization.userCode)
    } catch (reason) {
      toast.add({
        title: "复制失败",
        description: errorMessage(reason),
        type: "error",
      })
    }
  }

  return (
    <Dialog
      open={open}
      onOpenChange={(nextOpen) => {
        if (busy) return
        onOpenChange(nextOpen)
      }}
    >
      <DialogContent showCloseButton={!busy} aria-busy={busy}>
        <DialogHeader className="flex-row items-center gap-3">
          <DialogTitle>添加连接</DialogTitle>
          <Select
            items={connectionModes}
            disabled={busy}
            value={mode}
            onValueChange={(value) => {
              if (value && !busy && value !== mode) onModeChange(value)
            }}
          >
            <SelectTrigger aria-label="连接方式" size="sm" className="min-w-36">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectGroup>
                {connectionModes.map(({ value, label }) => (
                  <SelectItem key={value} value={value}>
                    {label}
                  </SelectItem>
                ))}
              </SelectGroup>
            </SelectContent>
          </Select>
        </DialogHeader>

        {mode === "browser" && (authorization || error) && (
          <DialogBody className="gap-3">
            {error && (
              <Alert variant="destructive">
                <HugeiconsIcon icon={InformationCircleIcon} />
                <AlertTitle>
                  {authorization ? "授权检查暂时中断" : "无法完成登录"}
                </AlertTitle>
                <AlertDescription>{error}</AlertDescription>
              </Alert>
            )}
            {authorization && (
              <Alert>
                <AlertTitle className="flex flex-wrap items-center gap-2">
                  授权码：
                  <code className="font-mono font-semibold select-all">
                    {authorization.userCode}
                  </code>
                  {!error && (
                    <Badge variant="outline">
                      <Spinner data-icon="inline-start" />
                      等待授权
                    </Badge>
                  )}
                </AlertTitle>
                {openFailed === authorization.operationId && (
                  <AlertDescription className="min-w-0">
                    无法打开网页，请在浏览器访问
                    <span className="block [overflow-wrap:anywhere] select-all">
                      {authorization.verificationUri}
                    </span>
                  </AlertDescription>
                )}
              </Alert>
            )}

            {authorization && (
              <div className="flex flex-wrap gap-2">
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  onClick={() => void copyAuthorizationCode()}
                >
                  <HugeiconsIcon icon={Copy01Icon} data-icon="inline-start" />
                  复制授权码
                </Button>
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  onClick={() =>
                    void onOpenPage().then(
                      () => setOpenFailed(undefined),
                      () => setOpenFailed(authorization.operationId)
                    )
                  }
                >
                  <HugeiconsIcon
                    icon={ExternalLinkIcon}
                    data-icon="inline-start"
                  />
                  前往 OpenAI 输入授权码
                </Button>
                <Button
                  type="button"
                  size="sm"
                  disabled={busy}
                  onClick={onCheck}
                >
                  {polling && <Spinner data-icon="inline-start" />}
                  检查授权结果
                </Button>
              </div>
            )}
          </DialogBody>
        )}

        <DialogBody hidden={mode !== "cookie"} className="[&[hidden]]:hidden">
          {mode === "cookie" && error && (
            <Alert variant="destructive">
              <HugeiconsIcon icon={InformationCircleIcon} />
              <AlertTitle>导入未完成</AlertTitle>
              <AlertDescription>{error}</AlertDescription>
            </Alert>
          )}
          <FieldGroup className="grid grid-cols-[2fr_3fr] gap-3 max-[430px]:grid-cols-1">
            <Field data-disabled={busy}>
              <FieldLabel htmlFor="cookie-account-name">
                显示名称（可选）
              </FieldLabel>
              <Input
                id="cookie-account-name"
                disabled={busy}
                maxLength={MAX_DISPLAY_NAME_LENGTH}
                placeholder="例如：工作账号"
                value={name}
                onChange={(event) => {
                  retryNameOffset.current = 0
                  setName(event.target.value)
                }}
              />
            </Field>
            <Field data-disabled={busy}>
              <FieldLabel htmlFor="cookie-account-id">
                ChatGPT Account ID（可选）
              </FieldLabel>
              <Input
                id="cookie-account-id"
                autoComplete="off"
                disabled={busy}
                maxLength={MAX_ACCOUNT_ID_LENGTH}
                placeholder="个人账号通常留空"
                value={accountId}
                onChange={(event) => setAccountId(event.target.value)}
              />
            </Field>
            <Field data-disabled={busy} className="col-span-full">
              <FieldLabel htmlFor="cookie-account-content">
                Cookie 登录数据
              </FieldLabel>
              <Textarea
                ref={contentRef}
                id="cookie-account-content"
                autoCapitalize="none"
                className="field-sizing-fixed h-28 max-h-28 min-h-28 max-w-full resize-none overflow-y-auto font-mono text-xs break-all"
                autoComplete="off"
                autoCorrect="off"
                data-1p-ignore
                data-lpignore="true"
                disabled={busy}
                spellCheck={false}
                wrap="soft"
                maxLength={MAX_COOKIE_CREDENTIAL_LENGTH}
                placeholder={
                  "粘贴 Refresh Token、Access Token，或账号工具导出的 JSON"
                }
                onPaste={({ currentTarget, clipboardData }) => {
                  if (
                    retryNameOffset.current &&
                    currentTarget.selectionStart === 0 &&
                    currentTarget.selectionEnd === currentTarget.value.length &&
                    clipboardData.getData("text/plain")
                  ) {
                    retryNameOffset.current = 0
                  }
                }}
                onInput={({ currentTarget, nativeEvent }) => {
                  const value = currentTarget.value
                  const hasText = /\S/.test(value)
                  // The app's edit menu sends an input event after pasting.
                  const replacedDraft =
                    nativeEvent instanceof InputEvent &&
                    nativeEvent.inputType === "insertFromPaste" &&
                    nativeEvent.data?.replace(/\r\n?/g, "\n") === value
                  if (!hasText || replacedDraft) retryNameOffset.current = 0
                  setHasContent(hasText)
                }}
              />
            </Field>
          </FieldGroup>
        </DialogBody>
        <div
          hidden={mode !== "api"}
          className="flex min-h-0 flex-col gap-4 [&[hidden]]:hidden"
        >
          <ProviderEditorForm
            provider={provider}
            onProviderChange={setProvider}
            onSavingChange={setSaving}
            onCancel={() => onOpenChange(false)}
            onSaved={onProviderSaved}
          />
        </div>

        {mode !== "api" && (
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              disabled={busy}
              onClick={() => onOpenChange(false)}
            >
              取消
            </Button>
            {mode === "browser" && !authorization && (
              <Button type="button" disabled={busy} onClick={onStart}>
                {starting && <Spinner data-icon="inline-start" />}
                {starting ? "正在获取授权码…" : "获取授权码"}
              </Button>
            )}
            {mode === "cookie" && (
              <Button
                type="button"
                disabled={busy || !hasContent}
                onClick={async () => {
                  const field = contentRef.current
                  if (!field || !field.value.trim()) return
                  const content = field.value
                  const offset = retryNameOffset.current
                  const skipped = await onImport(
                    name.trim() || undefined,
                    accountId.trim() || undefined,
                    content,
                    offset
                  )
                  if (
                    skipped &&
                    contentRef.current === field &&
                    field.value === content
                  ) {
                    const remaining = remainingCookieDraft(content, skipped)
                    field.value = remaining
                    retryNameOffset.current = remaining ? offset + skipped : 0
                    setHasContent(Boolean(remaining))
                  }
                }}
              >
                {importing && <Spinner data-icon="inline-start" />}
                {importing ? "正在验证并导入…" : "导入 Cookie 数据"}
              </Button>
            )}
          </DialogFooter>
        )}
      </DialogContent>
    </Dialog>
  )
}
