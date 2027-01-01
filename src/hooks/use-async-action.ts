import { useCallback, useRef, useState } from "react"

import { errorMessage } from "@/lib/format"
import { toast } from "@/components/ui/toast"

export type ActionFeedback = {
  title: string
  description?: string
  type: "error" | "warning" | "info" | "success"
}

type RunOptions<T> = {
  failure: string
  feedback?: string | ((result: T) => ActionFeedback)
  onSuccess?: () => void
  onSettled?: () => void
}

export function useAsyncAction<TKey = string>() {
  const [busy, setBusy] = useState<TKey>()
  const busyRef = useRef<TKey | undefined>(undefined)

  const begin = useCallback((key: TKey) => {
    if (busyRef.current !== undefined) return false
    busyRef.current = key
    setBusy(key)
    return true
  }, [])

  const end = useCallback((key: TKey) => {
    if (busyRef.current !== key) return
    busyRef.current = undefined
    setBusy(undefined)
  }, [])

  const run = useCallback(
    async <T>(
      key: TKey,
      action: () => Promise<T>,
      options: RunOptions<T>
    ): Promise<boolean> => {
      if (!begin(key)) return false
      try {
        const result = await action()
        const notice =
          typeof options.feedback === "function"
            ? options.feedback(result)
            : options.feedback
              ? { title: options.feedback, type: "success" as const }
              : undefined
        if (notice) toast.add(notice)
        if (notice?.type === "error") return false
        options.onSuccess?.()
        return true
      } catch (reason) {
        toast.add({
          title: options.failure,
          description: errorMessage(reason),
          type: "error",
        })
        return false
      } finally {
        end(key)
        options.onSettled?.()
      }
    },
    [begin, end]
  )

  return { busy, begin, end, run }
}
