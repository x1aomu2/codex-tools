import { createContext, useCallback, useContext, useRef, useState } from "react"
import { errorMessage } from "@/lib/format"
import type { Provider } from "@/types"
import { call } from "@/lib/ipc"
import type {
  AccountQuota,
  ProviderTestResult,
  QuotaEstimateResult,
} from "@/types"

const quotaFailureMessage: Record<
  Exclude<AccountQuota["status"], "success">,
  string
> = {
  never: "尚未获取额度数据",
  unsupported: "当前账号暂不支持额度查询",
  unauthorized: "登录已失效，请先刷新登录",
  rate_limited: "请求频繁，请稍后重试",
  error: "额度刷新失败",
}

export async function refreshAccountQuota(accountId: string) {
  const result = await call("connections_refresh_quota", { accountId })
  if (result.status !== "success") {
    throw new Error(result.error || quotaFailureMessage[result.status])
  }
  return result
}

export function estimateAccountQuota(
  accountId: string
): Promise<QuotaEstimateResult> {
  return call("connections_estimate_quota", { accountId })
}

export function refreshAccountLogin(id: string) {
  return call("connections_refresh_login", { id })
}

export function syncProviderModels(id: string) {
  return call("connections_list_models", { id })
}

type ModelSync = {
  url: string
  revision: number
  models?: string[]
  error?: string
  empty: boolean
}
export function useModelSyncState() {
  const [results, setResults] = useState<Record<string, ModelSync>>({})
  const requests = useRef(new Map<string, Promise<ModelSync>>())
  function record(provider: Provider, empty: boolean, error?: string) {
    const next = {
      url: provider.baseUrl,
      revision: provider.updatedAt,
      models: provider.availableModels,
      empty,
      error,
    }
    setResults((prev) => ({ ...prev, [provider.id]: next }))
    return next
  }
  function status(provider: Provider) {
    const state = results[provider.id]
    return state?.url === provider.baseUrl &&
      state.revision === provider.updatedAt &&
      state.models?.length === provider.availableModels?.length &&
      (state.models?.every(
        (name, i) => name === provider.availableModels?.[i]
      ) ??
        true)
      ? state
      : undefined
  }
  function sync(provider: Provider) {
    const key = JSON.stringify([
      provider.id,
      provider.baseUrl,
      provider.updatedAt,
    ])
    const pending = requests.current.get(key)
    if (pending) return pending
    const request = syncProviderModels(provider.id)
      .then(
        (models) => record(provider, !models.length),
        (reason) => record(provider, false, errorMessage(reason))
      )
      .finally(() => requests.current.delete(key))
    requests.current.set(key, request)
    return request
  }
  function saved(provider: Provider) {
    record(
      provider,
      provider.modelSync === "empty",
      provider.modelSync === "failed" ? "同步失败" : undefined
    )
  }
  const clear = useCallback((id: string) => {
    setResults((previous) => {
      if (!previous[id]) return previous
      const next = { ...previous }
      delete next[id]
      return next
    })
  }, [])
  return { sync, status, saved, clear }
}

export const ModelSyncContext = createContext<ReturnType<
  typeof useModelSyncState
> | null>(null)
export function useModelSync() {
  const shared = useContext(ModelSyncContext)
  const local = useModelSyncState()
  return shared ?? local
}

export async function testProviderConnection(id: string) {
  const result: ProviderTestResult = await call("connections_test_provider", {
    id,
  })
  if (!result.ok) {
    throw new Error(
      result.message ||
        (result.status > 0 ? `服务返回 HTTP ${result.status}` : "连接测试失败")
    )
  }
  return result
}
