import { toast } from "@/components/ui/toast"
import { errorMessage } from "@/lib/format"
import { call } from "@/lib/ipc"
import type { ProviderOverview } from "@/types"
import { identities, type ConnectionTarget } from "@/lib/connection-identity"
import {
  buildFallbackCandidates,
  repairWarning,
  switchActiveConnection,
  type ConnectionKind,
} from "./connection-utils"

export type DeletePlan = {
  kind: ConnectionKind
  targets: ConnectionTarget[]
  fallbacks: ConnectionTarget[]
  active?: ConnectionTarget
}

export function deletionPlan(
  data: ProviderOverview,
  kind: ConnectionKind,
  ids: ReadonlySet<string>
): DeletePlan | undefined {
  const all = identities(data)
  const targets = all.filter((item) => item.kind === kind && ids.has(item.id))
  if (!targets.length || targets.length !== ids.size) return
  const active = all.find((item) => item.active)
  const byKey = new Map(all.map((item) => [item.kind + ":" + item.id, item]))
  const fallbacks = targets.some((item) => item.active)
    ? buildFallbackCandidates(
        data.officialAccounts,
        data.providers,
        kind === "account" ? ids : undefined,
        kind === "provider" ? targets[0]?.id : undefined
      ).map((item) => byKey.get(item.kind + ":" + item.id)!)
    : []
  return { kind, targets, fallbacks, active }
}

export function sameDeletion(plan: DeletePlan, current?: DeletePlan) {
  return JSON.stringify(plan) === JSON.stringify(current)
}

export async function deleteConfirmed(
  plan: DeletePlan,
  selectedId: string | undefined,
  select: (id: string) => void,
  clearModelSync: (id: string) => void
) {
  const ids = plan.targets.map((target) => target.id)
  let switched: ConnectionTarget | undefined
  let warning: string | undefined
  let stage: "check" | "switch" | "delete" = "check"
  try {
    const data = await call("connections_list")
    const current = deletionPlan(data, plan.kind, new Set(ids))
    if (!sameDeletion(plan, current))
      throw new Error("删除对象或备用连接已变化，请重新确认。")
    if (plan.targets.some((t) => t.active)) {
      stage = "switch"
      const result = await switchActiveConnection(
        plan.fallbacks,
        (candidate) => ({
          targets: [
            plan.fallbacks.find(
              (t) => t.id === candidate.id && t.kind === candidate.kind
            )!,
          ],
          active: plan.active,
        })
      )
      switched = plan.fallbacks.find(
        (item) =>
          item.id === result.switchedId && item.kind === result.switchedKind
      )
      if (!switched) throw result.error ?? new Error("至少保留一个可用连接。")
      if (switched.kind === "provider") clearModelSync(switched.id)
      if (result.repair) warning = repairWarning(result.repair)
    }
    stage = "delete"
    const confirmation = {
      targets: plan.targets,
      active: switched ?? plan.active,
    }
    if (plan.kind === "account")
      await call("connections_delete_accounts", { ids, confirmation })
    else
      await call("connections_delete_provider", { id: ids[0]!, confirmation })
    if (!selectedId || ids.includes(selectedId)) {
      const remaining = identities(data).filter(
        (t) => t.kind !== plan.kind || !ids.includes(t.id)
      )
      select(
        switched?.id ??
          remaining.find((t) => t.active)?.id ??
          remaining[0]?.id ??
          ""
      )
    }
    const removed =
      ids.length === 1
        ? `已删除“${plan.targets[0]!.remark || plan.targets[0]!.name}”`
        : `已删除 ${ids.length} 个账号`
    toast.add({
      title: warning ? removed + "，会话修复有警告" : removed,
      description:
        [switched && `已切换至“${switched.label}”`, warning]
          .filter(Boolean)
          .join("。") || undefined,
      type: warning ? "warning" : "success",
    })
    return true
  } catch (reason) {
    toast.add({
      title:
        stage === "check"
          ? "无法核对删除范围，未执行删除"
          : stage === "switch"
            ? "无法切换连接，未执行删除"
            : switched
              ? `已切换至“${switched.label}”，删除失败`
              : plan.kind === "account"
                ? "删除账号失败"
                : "删除连接失败",
      description: [errorMessage(reason), warning].filter(Boolean).join("。"),
      type: "error",
    })
    return false
  }
}
