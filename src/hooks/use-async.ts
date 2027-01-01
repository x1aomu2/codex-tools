import { useCallback, useEffect, useEffectEvent, useState } from "react"

import { errorMessage } from "@/lib/format"
import type { RequestGate } from "@/lib/request-gate"

type UseAsyncOptions<T> = {
  clearOnLoad?: boolean
  onError?: (message: string) => void
  onSuccess?: (data: T) => void
  requestGate?: RequestGate
}

export function useAsync<T>(
  fetcher: () => Promise<T>,
  options?: UseAsyncOptions<T>,
  reloadKey?: unknown
) {
  const [data, setData] = useState<T>()
  const [error, setError] = useState<string>()
  // Compare the request identity during render, before the next effect runs.
  const [settled, setSettled] = useState<{
    fetcher: typeof fetcher
    reloadKey: unknown
  }>()
  const requestGate = options?.requestGate
  const clearOnLoad = options?.clearOnLoad
  const notifySuccess = useEffectEvent((next: T) => {
    options?.onSuccess?.(next)
  })
  const notifyError = useEffectEvent((message: string) => {
    options?.onError?.(message)
  })

  useEffect(() => {
    let cancelled = false
    const request = requestGate?.begin()
    if (clearOnLoad) {
      setData(undefined)
      setError(undefined)
    }
    void fetcher()
      .then((next) => {
        if (
          cancelled ||
          (request !== undefined && !requestGate?.isCurrent(request))
        )
          return
        setSettled({ fetcher, reloadKey })
        setData(next)
        setError(undefined)
        notifySuccess(next)
      })
      .catch((reason) => {
        if (
          cancelled ||
          (request !== undefined && !requestGate?.isCurrent(request))
        )
          return
        const message = errorMessage(reason)
        setSettled({ fetcher, reloadKey })
        setError(message)
        notifyError(message)
      })
      .finally(() => {
        if (request !== undefined) requestGate?.finish(request)
      })
    return () => {
      cancelled = true
      if (request !== undefined) requestGate?.finish(request)
    }
  }, [clearOnLoad, fetcher, reloadKey, requestGate])

  const mutate = useCallback((next: T | ((current: T | undefined) => T)) => {
    setData((current) => {
      const value =
        typeof next === "function"
          ? (next as (current: T | undefined) => T)(current)
          : next
      return value
    })
    setError(undefined)
  }, [])

  const clear = useCallback(() => {
    setData(undefined)
    setError(undefined)
  }, [])

  const pending =
    settled?.fetcher !== fetcher || !Object.is(settled.reloadKey, reloadKey)
  return { data, error, mutate, clear, pending }
}
