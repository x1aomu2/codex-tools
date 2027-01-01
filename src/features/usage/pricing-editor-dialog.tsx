import { useMemo, useRef, useState } from "react"
import { Autocomplete } from "@base-ui/react/autocomplete"

import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogBody,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import {
  Field,
  FieldGroup,
  FieldLabel,
  FieldLegend,
  FieldSet,
} from "@/components/ui/field"
import { Input } from "@/components/ui/input"
import {
  floatingSurfaceStyles,
  floatingMotionStyles,
} from "@/components/ui/overlay-styles"
import {
  Select,
  SelectContent,
  SelectGroup,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select"
import { Spinner } from "@/components/ui/spinner"
import { Switch } from "@/components/ui/switch"
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group"
import { toast } from "@/components/ui/toast"
import { errorMessage, formatRange } from "@/lib/format"
import { call } from "@/lib/ipc"
import { cn } from "@/lib/utils"
import type { BillingMode, PricingRule, Provider, UsageRange } from "@/types"

import {
  findEquivalentPricingRule,
  pricingSummary,
  pricingScopeForSource,
  pricingSourceFromValue,
  pricingSourceOptions,
  pricingSourceValueForRule,
} from "./pricing"

export function PricingEditor({
  open,
  range,
  modelOptions,
  providers,
  rules,
  editingRule,
  rulesUnavailable = false,
  onOpenChange,
  onSaved,
}: {
  open: boolean
  range: UsageRange
  modelOptions: string[]
  providers: Provider[]
  rules: PricingRule[]
  editingRule?: PricingRule
  rulesUnavailable?: boolean
  onOpenChange: (open: boolean) => void
  onSaved: () => void
}) {
  const [pattern, setPattern] = useState(editingRule?.modelPattern ?? "")
  const [billingMode, setBillingMode] = useState<
    Extract<BillingMode, "token" | "unpriced">
  >(editingRule?.billingMode === "token" ? "token" : "unpriced")
  const [input, setInput] = useState(
    editingRule ? (editingRule.inputUsdPerMillion ?? "") : "2.50"
  )
  const [cachedRead, setCachedRead] = useState(
    editingRule ? (editingRule.cachedReadUsdPerMillion ?? "") : "0.25"
  )
  const [cacheWrite, setCacheWrite] = useState(
    editingRule ? (editingRule.cacheWriteUsdPerMillion ?? "") : "3.00"
  )
  const [output, setOutput] = useState(
    editingRule ? (editingRule.outputUsdPerMillion ?? "") : "10.00"
  )
  const [cacheWriteIncluded, setCacheWriteIncluded] = useState(
    editingRule?.cacheWriteIncludedInInput ?? true
  )
  const [sourceValue, setSourceValue] = useState(
    editingRule ? pricingSourceValueForRule(editingRule) : ""
  )
  const [busy, setBusy] = useState(false)
  const saving = useRef(false)

  const normalizedPattern = pattern.trim()
  const scope = pricingScopeForSource(pricingSourceFromValue(sourceValue))
  const existing = scope
    ? findEquivalentPricingRule(rules, {
        ...scope,
        modelPattern: normalizedPattern,
        matchKind: "exact",
      })
    : undefined
  const effectiveFromMs =
    editingRule?.effectiveFromMs ?? existing?.effectiveFromMs ?? range.startAtMs
  const sourceOptions = useMemo(
    () => pricingSourceOptions(providers),
    [providers]
  )

  const conflict = Boolean(
    editingRule && existing && existing.id !== editingRule.id
  )
  const replacing = !editingRule && existing
  const stale =
    editingRule &&
    !rules.some(
      (r) =>
        r.id === editingRule.id &&
        r.version === editingRule.version &&
        r.updatedAtMs === editingRule.updatedAtMs
    )
  const draft = scope
    ? ({
        id: editingRule?.id ?? existing?.id ?? "",
        version: editingRule?.version ?? existing?.version ?? 1,
        active: true,
        ...scope,
        modelPattern: normalizedPattern,
        matchKind: "exact",
        billingMode,
        inputUsdPerMillion:
          billingMode === "token" ? input.trim() || undefined : undefined,
        cachedReadUsdPerMillion:
          billingMode === "token" ? cachedRead.trim() || undefined : undefined,
        cacheWriteUsdPerMillion:
          billingMode === "token" ? cacheWrite.trim() || undefined : undefined,
        outputUsdPerMillion:
          billingMode === "token" ? output.trim() || undefined : undefined,
        requestFeeUsd: editingRule?.requestFeeUsd ?? existing?.requestFeeUsd,
        cacheWriteIncludedInInput: cacheWriteIncluded,
        effectiveFromMs,
        createdAtMs: editingRule?.createdAtMs ?? existing?.createdAtMs ?? 0,
        updatedAtMs: 0,
      } satisfies PricingRule)
    : undefined
  const save = async (now: number) => {
    if (
      rulesUnavailable ||
      !draft ||
      !normalizedPattern ||
      saving.current ||
      conflict ||
      stale
    )
      return
    saving.current = true
    setBusy(true)
    const rule = {
      ...draft,
      createdAtMs: editingRule?.createdAtMs ?? existing?.createdAtMs ?? now,
      updatedAtMs: now,
    }
    try {
      await call("usage_save_pricing_rule", { input: rule })
      try {
        await call("usage_reprice", { range })
        toast.add({
          title: replacing ? "价格规则已更新并重算" : "价格规则已保存并重算",
          type: "success",
        })
      } catch (reason) {
        toast.add({
          title: "价格规则已保存，但重新计价失败",
          description: errorMessage(reason),
          type: "warning",
        })
      }
      onSaved()
    } catch (reason) {
      toast.add({
        title: "保存价格规则失败",
        description: errorMessage(reason),
        type: "error",
      })
    } finally {
      saving.current = false
      setBusy(false)
    }
  }

  return (
    <Dialog
      open={open}
      onOpenChange={(nextOpen) => {
        if (!nextOpen && busy) return
        onOpenChange(nextOpen)
      }}
    >
      <DialogContent showCloseButton={!busy} aria-busy={busy}>
        <DialogHeader>
          <DialogTitle>
            {editingRule
              ? "编辑价格规则"
              : replacing
                ? "更新价格规则"
                : "添加价格规则"}
          </DialogTitle>
        </DialogHeader>
        <DialogBody>
          <FieldGroup>
            <Field>
              <FieldLabel htmlFor="price-source">来源</FieldLabel>
              <Select
                items={sourceOptions}
                value={sourceValue}
                onValueChange={(value) => setSourceValue(value ?? "")}
              >
                <SelectTrigger id="price-source" className="w-full">
                  <SelectValue placeholder="选择适用的第三方 API" />
                </SelectTrigger>
                <SelectContent>
                  <SelectGroup>
                    {sourceOptions.map((option) => (
                      <SelectItem key={option.value} value={option.value}>
                        {option.label}
                      </SelectItem>
                    ))}
                  </SelectGroup>
                </SelectContent>
              </Select>
            </Field>
            <Field>
              <FieldLabel htmlFor="price-model">模型</FieldLabel>
              <Autocomplete.Root
                items={modelOptions}
                openOnInputClick={modelOptions.length > 0}
                value={pattern}
                onValueChange={setPattern}
              >
                <Autocomplete.Input
                  id="price-model"
                  render={<Input />}
                  placeholder={
                    modelOptions.length ? "选择或输入模型 ID" : "输入模型 ID"
                  }
                />
                {modelOptions.length > 0 && (
                  <Autocomplete.Portal>
                    <Autocomplete.Positioner sideOffset={4} className="z-50">
                      <Autocomplete.Popup
                        className={cn(
                          floatingSurfaceStyles,
                          floatingMotionStyles,
                          "max-h-[min(14rem,var(--available-height))] w-(--anchor-width) overflow-y-auto rounded-lg p-1 data-empty:hidden"
                        )}
                      >
                        <Autocomplete.List>
                          {(model: string) => (
                            <Autocomplete.Item
                              key={model}
                              value={model}
                              className="cursor-pointer rounded-md px-2 py-1.5 text-sm wrap-anywhere data-highlighted:bg-muted"
                            >
                              {model}
                            </Autocomplete.Item>
                          )}
                        </Autocomplete.List>
                      </Autocomplete.Popup>
                    </Autocomplete.Positioner>
                  </Autocomplete.Portal>
                )}
              </Autocomplete.Root>
            </Field>
            <Field>
              <FieldLabel id="price-billing-label">计费方式</FieldLabel>
              <ToggleGroup
                aria-labelledby="price-billing-label"
                variant="outline"
                spacing={0}
                className="w-full"
                value={[billingMode]}
                onValueChange={(value) => {
                  if (value[0] === "token" || value[0] === "unpriced") {
                    setBillingMode(value[0])
                  }
                }}
              >
                <ToggleGroupItem className="flex-1" value="token">
                  按 Token 计价
                </ToggleGroupItem>
                <ToggleGroupItem className="flex-1" value="unpriced">
                  不计价
                </ToggleGroupItem>
              </ToggleGroup>
            </Field>
            {billingMode === "token" && (
              <FieldSet className="gap-3" disabled={busy}>
                <FieldLegend variant="label">
                  价格（美元／百万 Token）
                </FieldLegend>
                <FieldGroup className="grid grid-cols-2 gap-3">
                  <Field>
                    <FieldLabel htmlFor="price-input">普通输入</FieldLabel>
                    <Input
                      id="price-input"
                      inputMode="decimal"
                      value={input}
                      onChange={(e) => setInput(e.target.value)}
                    />
                  </Field>
                  <Field>
                    <FieldLabel htmlFor="price-cached-read">
                      缓存读取
                    </FieldLabel>
                    <Input
                      id="price-cached-read"
                      inputMode="decimal"
                      value={cachedRead}
                      onChange={(e) => setCachedRead(e.target.value)}
                    />
                  </Field>
                  <Field>
                    <FieldLabel htmlFor="price-cache-write">
                      缓存写入
                    </FieldLabel>
                    <Input
                      id="price-cache-write"
                      inputMode="decimal"
                      value={cacheWrite}
                      onChange={(e) => setCacheWrite(e.target.value)}
                    />
                  </Field>
                  <Field>
                    <FieldLabel htmlFor="price-output">输出</FieldLabel>
                    <Input
                      id="price-output"
                      inputMode="decimal"
                      value={output}
                      onChange={(e) => setOutput(e.target.value)}
                    />
                  </Field>
                </FieldGroup>
              </FieldSet>
            )}
            {billingMode === "token" && (
              <Field orientation="horizontal" className="pr-3">
                <FieldLabel htmlFor="price-cache-write-included">
                  从普通输入中扣除缓存写入
                </FieldLabel>
                <Switch
                  id="price-cache-write-included"
                  disabled={busy}
                  checked={cacheWriteIncluded}
                  onCheckedChange={setCacheWriteIncluded}
                />
              </Field>
            )}
            {editingRule?.requestFeeUsd && billingMode === "token" && (
              <div className="text-sm">
                每次请求 ${editingRule.requestFeeUsd}
              </div>
            )}
            {replacing && draft && (
              <dl
                className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1 text-xs [overflow-wrap:anywhere]"
                aria-live="polite"
              >
                <dt>原价格</dt>
                <dd>{pricingSummary(replacing, true)}</dd>
                <dt>新价格</dt>
                <dd>{pricingSummary(draft, true)}</dd>
              </dl>
            )}
            {(conflict || stale) && (
              <p role="alert" className="text-sm text-destructive">
                {stale
                  ? "原规则已变化，请重新打开。"
                  : "该来源和模型已有规则，请直接编辑已有规则。"}
              </p>
            )}
            <div className="grid grid-cols-2 gap-3 text-xs">
              <Field>
                <FieldLabel>生效时间</FieldLabel>
                <time dateTime={new Date(effectiveFromMs).toISOString()}>
                  {new Date(effectiveFromMs).toLocaleString("zh-CN", {
                    hour12: false,
                  })}
                </time>
              </Field>
              <Field>
                <FieldLabel>重算范围</FieldLabel>
                <span>{formatRange(range)}</span>
              </Field>
            </div>
          </FieldGroup>
        </DialogBody>
        <DialogFooter>
          <Button
            variant="outline"
            disabled={busy}
            onClick={() => onOpenChange(false)}
          >
            取消
          </Button>
          <Button
            disabled={
              rulesUnavailable ||
              busy ||
              !normalizedPattern ||
              !scope ||
              conflict ||
              Boolean(stale)
            }
            onClick={() => void save(Date.now())}
          >
            {busy && <Spinner data-icon="inline-start" />}
            {replacing ? "更新并重算" : "保存并重算"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
