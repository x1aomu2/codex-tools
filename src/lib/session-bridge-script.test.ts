/// <reference types="node" />

import { createContext, runInContext } from "node:vm"
import { afterEach, describe, expect, it, vi } from "vitest"

import bridgeSource from "../../src-tauri/src/session_bridge.js?raw"

type RpcCall = { method: string; params: Record<string, unknown> }
type NativeThread = {
  id: string
  name: string
  status: { type: string }
  parentThreadId?: string
  archived?: boolean
}
type MutationOutcome = { dispatched: boolean; error?: string; value?: unknown }
type Bridge = {
  version: number
  dispose?: () => void
  request(method: string, params: Record<string, unknown>): Promise<unknown>
  list(): Promise<Array<{ id: string; archived: boolean }>>
  affectedScope(id: string): Promise<{
    threads: Array<{ id: string; archived: boolean }>
    blockedReason: string | null
  }>
  prepareMutation(
    method: string,
    id: string,
    affected: string[],
    deadlineMs?: number
  ): Promise<{ token: string } | MutationOutcome>
  commitMutation(token: string): Promise<MutationOutcome>
}
type Listener = (event: { data: unknown }) => void

const cleanups: Array<() => void> = []
afterEach(() => {
  for (const cleanup of cleanups.splice(0)) cleanup()
})

function thread(id: string, state = "idle", parent?: string): NativeThread {
  return { id, name: id, status: { type: state }, parentThreadId: parent }
}

function deferred<T>() {
  let resolve!: (value: T) => void
  const promise = new Promise<T>((done) => {
    resolve = done
  })
  return { promise, resolve }
}

function harness(
  threads = [thread("root")],
  handle?: (call: RpcCall) => unknown | Promise<unknown>,
  now = Date.now,
  monotonic = now
) {
  const calls: RpcCall[] = []
  const events: Array<Record<string, unknown>> = []
  const listeners = new Set<Listener>()
  const timers = new Set<ReturnType<typeof setTimeout>>()
  let sequence = 0
  const emit = (data: unknown) => {
    for (const listener of [...listeners]) listener({ data })
  }
  const defaultResponse = ({ method, params }: RpcCall) => {
    if (method === "thread/list") {
      const spawnedOnly =
        (params.sourceKinds as string[]).length === 1 &&
        (params.sourceKinds as string[])[0] === "subAgentThreadSpawn"
      return {
        data: threads.filter(
          (item) =>
            !!item.archived === params.archived &&
            (!spawnedOnly || !!item.parentThreadId)
        ),
        nextCursor: null,
      }
    }
    if (method === "thread/loaded/list") {
      return { data: threads.map((item) => item.id) }
    }
    if (method === "thread/read") {
      return { thread: threads.find((item) => item.id === params.threadId) }
    }
    return {}
  }
  const window = {
    addEventListener: (_type: string, listener: Listener) =>
      listeners.add(listener),
    removeEventListener: (_type: string, listener: Listener) =>
      listeners.delete(listener),
    __codexToolsSessionEvent: (payload: string) => {
      events.push(JSON.parse(payload) as Record<string, unknown>)
    },
    electronBridge: {
      sendMessageFromView: (message: {
        hostId: string
        request: { id: string; method: string; params: Record<string, unknown> }
      }) => {
        expect(message.hostId).toBe("local")
        const { id, ...call } = message.request
        calls.push(call)
        Promise.resolve()
          .then(() => handle?.(call) ?? defaultResponse(call))
          .then(
            (result) => emit({ type: "mcp-response", message: { id, result } }),
            (error: Error) =>
              emit({
                type: "mcp-response",
                message: { id, error: { message: error.message } },
              })
          )
      },
    },
  }
  const context = createContext({
    window,
    Date: { now },
    performance: { now: monotonic },
    crypto: { randomUUID: () => `request-${++sequence}` },
    setTimeout: (callback: () => void, delay: number) => {
      const timer = setTimeout(callback, delay)
      timers.add(timer)
      return timer
    },
    clearTimeout: (timer: ReturnType<typeof setTimeout>) => {
      clearTimeout(timer)
      timers.delete(timer)
    },
  })
  const install = () => runInContext(bridgeSource, context) as boolean
  expect(install()).toBe(true)
  cleanups.push(() => {
    for (const timer of timers) clearTimeout(timer)
    listeners.clear()
  })
  const current = () =>
    (window as typeof window & { __codexToolsSessionsV1: Bridge })
      .__codexToolsSessionsV1
  return {
    api: current(),
    context,
    current,
    async mutate(...args: Parameters<Bridge["prepareMutation"]>) {
      const result = await current().prepareMutation(...args)
      return "token" in result ? current().commitMutation(result.token) : result
    },
    calls,
    events,
    listeners,
    install,
    notify: (
      method: string,
      params: Record<string, unknown>,
      hostId = "local"
    ) => emit({ type: "mcp-notification", hostId, method, params }),
  }
}

const writes = (calls: RpcCall[]) =>
  calls.filter((call) =>
    ["thread/archive", "thread/unarchive", "thread/delete"].includes(
      call.method
    )
  )

const protectedActions = ["thread/delete", "thread/archive"]
const withActions = <T>(cases: T[]) =>
  protectedActions.flatMap((action) =>
    cases.map((item) => [action, item] as const)
  )

describe("desktop session bridge script", () => {
  it("reuses the parent chain across loaded leaves missing from the catalog", async () => {
    const size = 128
    const chain = Array.from({ length: size }, (_, index) =>
      thread(`parent-${index}`, "idle", index ? `parent-${index - 1}` : "root")
    )
    const leaves = Array.from({ length: size }, (_, index) =>
      thread(
        `leaf-${index}`,
        index === size - 1 ? "active" : "idle",
        chain.at(-1)!.id
      )
    )
    const bridge = harness(
      [thread("root"), ...leaves],
      ({ method, params }) => {
        if (method === "thread/list")
          return { data: params.archived ? [] : chain }
      }
    )
    // Count work in this bridge's VM, independent of host speed and CI load.
    const vmMap = runInContext("Map", bridge.context) as MapConstructor
    const lookups = vi.spyOn(vmMap.prototype, "get")
    const preview = await bridge.api.affectedScope("root")
    const count = lookups.mock.calls.length
    lookups.mockRestore()
    expect(count).toBeLessThan(size * 20)
    expect(preview.threads.map(({ id }) => id)).toEqual([
      "root",
      ...chain.map(({ id }) => id),
      ...leaves.map(({ id }) => id),
    ])
    expect(preview.blockedReason).toContain("正在运行")
    expect(
      bridge.calls
        .filter(({ method }) => method === "thread/read")
        .map(({ params }) => params.threadId)
    ).toEqual([...leaves.map(({ id }) => id), "root"])
  })

  it.each(["thread/archive", "thread/delete", "thread/unarchive"])(
    "keeps %s guarded when a separate in-flight status read finishes",
    async (method) => {
      for (const state of ["active", "unknown", "missing", "wrong-id"]) {
        const response = deferred<unknown>()
        const threads = [thread("root"), thread("child", "idle", "root")]
        const checksRoot = method === "thread/unarchive"
        const id = checksRoot ? "root" : "child"
        let first = true
        const bridge = harness(threads, (call) => {
          if (first && call.method === "thread/read") {
            first = false
            return response.promise
          }
        })
        const params = { threadId: id, includeTurns: false }
        const pending = bridge.api.request("thread/read", params)
        const prepared = await bridge.api.prepareMutation(
          method,
          "root",
          checksRoot ? ["root"] : ["root", "child"]
        )
        if (!("token" in prepared)) throw Error(prepared.error)
        const result =
          state === "missing"
            ? {}
            : {
                thread:
                  state === "wrong-id" ? thread("other") : thread(id, state),
              }
        response.resolve(result)
        expect(await pending).toEqual(result)
        await bridge.api.request("thread/read", params)
        expect(
          (await bridge.api.commitMutation(prepared.token)).dispatched
        ).toBe(false)
        expect(writes(bridge.calls)).toHaveLength(0)
      }
    }
  )

  it.each(["error", "reversed-id"])(
    "keeps the protected thread guarded on a %s reply",
    async (state) => {
      let preparedRead = false
      const bridge = harness([thread("root")], (call) => {
        if (preparedRead && call.method === "thread/read") {
          if (state === "error") throw Error("read failed")
          return { thread: thread("root", "active") }
        }
      })
      const prepared = await bridge.api.prepareMutation(
        "thread/delete",
        "root",
        ["root"]
      )
      if (!("token" in prepared)) throw Error(prepared.error)
      preparedRead = true
      const read = bridge.api.request("thread/read", {
        threadId: state === "error" ? "root" : "other",
      })
      if (state === "error") await expect(read).rejects.toThrow("read failed")
      else await read
      expect((await bridge.api.commitMutation(prepared.token)).dispatched).toBe(
        false
      )
      expect(writes(bridge.calls)).toHaveLength(0)
    }
  )

  it.each(withActions(["child", "unrelated"]))(
    "scopes a separate read timeout during %s to the affected IDs (%s)",
    async (action, id) => {
      vi.useFakeTimers()
      try {
        const late = deferred<unknown>()
        const child = thread("child", "idle", "root")
        const bridge = harness([thread("root"), child], (call) => {
          if (call.method === "thread/read" && call.params.threadId === id)
            return late.promise
        })
        const read = bridge.api.request("thread/read", { threadId: id })
        const timedOut = expect(read).rejects.toThrow("超时")
        await vi.advanceTimersByTimeAsync(24000)
        const prepared = await bridge.api.prepareMutation(action, "root", [
          "root",
          "child",
        ])
        if (!("token" in prepared)) throw Error(prepared.error)
        await vi.advanceTimersByTimeAsync(1000)
        await timedOut
        late.resolve({ thread: child })
        const result = await bridge.api.commitMutation(prepared.token)
        expect(result.dispatched).toBe(id === "unrelated")
        expect(writes(bridge.calls)).toHaveLength(id === "unrelated" ? 1 : 0)
        expect(bridge.listeners.size).toBe(1)
      } finally {
        vi.useRealTimers()
      }
    }
  )

  it.each(withActions(["outside", "sibling", undefined]))(
    "invalidates %s if a read moves a child to %s",
    async (action, parent) => {
      const child = thread("child", "idle", "root")
      const bridge = harness([
        thread("root", "idle", "external"),
        child,
        thread("sibling", "idle", "root"),
      ])
      const ids = ["root", "child", "sibling"]
      const prepared = await bridge.api.prepareMutation(action, "root", ids)
      if (!("token" in prepared)) throw Error(prepared.error)
      child.parentThreadId = parent
      await bridge.api.request("thread/read", { threadId: "child" })
      child.parentThreadId = "root"
      await bridge.api.list()
      const result = await bridge.api.commitMutation(prepared.token)
      expect(result.dispatched).toBe(false)
      expect(result.error).toContain("范围已变化")
      expect(writes(bridge.calls)).toEqual([])
      expect((await bridge.mutate(action, "root", ids)).dispatched).toBe(true)
    }
  )

  it.each(["read", "list", "preflight"])(
    "compares early reparenting from %s with the cached branch during preflight",
    async (source) => {
      const child = thread("child", "idle", "root")
      const root = thread("root")
      const readingRoot = deferred<void>()
      const response = deferred<unknown>()
      let checking = false
      const bridge = harness(
        [root, child, thread("sibling", "idle", "root")],
        ({ method, params }) => {
          if (!checking) return
          if (
            method === "thread/list" &&
            (params.sourceKinds as string[]).length === 1
          )
            return { data: [] }
          if (method === "thread/loaded/list")
            return {
              data: source === "preflight" ? ["root", "child"] : ["root"],
            }
          if (method === "thread/read" && params.threadId === "root") {
            readingRoot.resolve()
            return response.promise
          }
        }
      )
      await bridge.api.list()
      checking = true
      const operation = bridge.mutate("thread/delete", "root", [
        "root",
        "child",
        "sibling",
      ])
      await readingRoot.promise
      child.parentThreadId = "sibling"
      if (source === "read")
        await bridge.api.request("thread/read", { threadId: "child" })
      else if (source === "list") await bridge.api.list()
      response.resolve({ thread: root })
      expect((await operation).dispatched).toBe(false)
      expect(writes(bridge.calls)).toEqual([])
    }
  )

  it.each(["loaded", "catalog", "moved"])(
    "retains the latest %s observation across retries with missing lists",
    async (source) => {
      const child = thread("child", "idle", "root")
      const ids = ["root", "sibling", "child"]
      let phase = "seed"
      const bridge = harness(
        [thread("root"), thread("sibling", "idle", "root"), child],
        ({ method }) => {
          if (phase === "seed") return
          if (
            method === "thread/list" &&
            (phase === "missing" || source !== "catalog")
          )
            return { data: [] }
          if (method === "thread/loaded/list" && phase === "missing")
            return { data: ["root"] }
        }
      )
      await bridge.api.list()
      phase = "live"
      child.status = { type: "active" }
      if (source === "moved") child.parentThreadId = "sibling"
      const remove = () => bridge.mutate("thread/delete", "root", ids)
      expect((await remove()).dispatched).toBe(false)
      phase = "missing"
      expect((await remove()).dispatched).toBe(false)
      expect(writes(bridge.calls)).toEqual([])
      bridge.notify("thread/status/changed", {
        threadId: "child",
        status: { type: "idle" },
      })
      expect((await remove()).dispatched).toBe(true)
    }
  )

  it.each(["independent read", "first preview"])(
    "does not lose activity seen by a %s when both lists later omit the child",
    async (source) => {
      const child = thread("child", "idle", "root")
      let missing = false
      const bridge = harness([thread("root"), child], ({ method }) => {
        if (missing && method === "thread/list") return { data: [] }
        if (missing && method === "thread/loaded/list")
          return { data: ["root"] }
      })
      if (source === "independent read") {
        await bridge.api.list()
        const confirmation = await bridge.api.prepareMutation(
          "thread/delete",
          "root",
          ["root", "child"]
        )
        if (!("token" in confirmation)) throw Error(confirmation.error)
        child.status = { type: "active" }
        await bridge.api.request("thread/read", { threadId: "child" })
        expect(
          (await bridge.api.commitMutation(confirmation.token)).dispatched
        ).toBe(false)
      } else {
        child.status = { type: "active" }
        expect(
          (await bridge.api.affectedScope("root")).blockedReason
        ).toBeTruthy()
      }
      missing = true
      const retry = await bridge.api.affectedScope("root")
      expect(retry.blockedReason).toBeTruthy()
      const ids = retry.threads.map((item) => item.id)
      expect(
        (await bridge.mutate("thread/delete", "root", ids)).dispatched
      ).toBe(false)
      expect(writes(bridge.calls)).toEqual([])
    }
  )

  it.each(withActions(["active", "unknown"]))(
    "guards %s when both lists omit a newly discovered %s grandchild",
    async (action, state) => {
      for (const reversed of [false, true]) {
        const rows = [thread("root")]
        const bridge = harness(rows)
        await bridge.api.list()
        const branch = [
          thread("middle", "idle", "root"),
          thread("leaf", state, "middle"),
        ]
        rows.push(...(reversed ? branch.reverse() : branch))
        expect(
          (await bridge.api.affectedScope("root")).blockedReason
        ).toBeTruthy()
        rows.length = 1
        const preview = await bridge.api.affectedScope("root")
        const ids = preview.threads.map((item) => item.id)
        expect(ids).toEqual(["root", "middle", "leaf"])
        expect(preview.blockedReason).toBeTruthy()
        expect((await bridge.mutate(action, "root", ids)).dispatched).toBe(
          false
        )
        expect(writes(bridge.calls)).toEqual([])
        bridge.notify("thread/status/changed", {
          threadId: "leaf",
          status: { type: "idle" },
        })
        expect((await bridge.mutate(action, "root", ids)).dispatched).toBe(true)
      }
    }
  )

  describe.each(protectedActions)(
    "%s across repeated confirmations",
    (action) => {
      it.each([
        "notification",
        "notification with missing parent",
        "independent read",
        "unknown status",
      ])(
        "keeps a newer %s when a background catalog arrives late",
        async (source) => {
          const root = thread("root")
          const child = thread("child", "idle", "root")
          const started = deferred<void>()
          const old = deferred<unknown>()
          let seeded = false
          const bridge = harness([root, child], ({ method, params }) => {
            if (!seeded) return
            if (method === "thread/list") {
              if (
                !params.archived &&
                (params.sourceKinds as string[]).length > 1
              ) {
                started.resolve()
                return old.promise
              }
              return { data: [] }
            }
            if (method === "thread/loaded/list") return { data: ["root"] }
            if (method === "thread/read" && params.threadId === "child")
              return {
                thread: thread(
                  "child",
                  source === "unknown status" ? "unknown" : "active",
                  "root"
                ),
              }
          })
          await bridge.api.list()
          seeded = true
          const background = bridge.api.list()
          await started.promise
          const notified = source.startsWith("notification")
          if (notified) bridge.notify("turn/started", { threadId: "child" })
          else await bridge.api.request("thread/read", { threadId: "child" })

          // Neither list will return the child again. Preview and preflight
          // must retain the risk both before and after the stale page arrives.
          const ids = ["root", "child"]
          const preview = await bridge.api.affectedScope("root")
          const late =
            source === "notification with missing parent"
              ? thread("child")
              : child
          old.resolve({ data: [root, late] })
          await background
          expect(preview.blockedReason).toBeTruthy()
          for (let attempt = 0; attempt < 2; attempt++) {
            const scope = await bridge.api.affectedScope("root")
            expect(scope.threads.map((item) => item.id)).toEqual(ids)
            expect(scope.blockedReason).toBeTruthy()
            expect((await bridge.mutate(action, "root", ids)).dispatched).toBe(
              false
            )
          }
          expect(writes(bridge.calls)).toEqual([])
          expect(
            bridge.calls.filter((c) => c.params.threadId === "child")
          ).toHaveLength(notified ? 0 : 1)
          bridge.notify("thread/status/changed", {
            threadId: "child",
            status: { type: "idle" },
          })
          expect((await bridge.mutate(action, "root", ids)).dispatched).toBe(
            true
          )
          expect(writes(bridge.calls)).toEqual([
            { method: action, params: { threadId: "root" } },
          ])
          expect(bridge.listeners.size).toBe(1)
        }
      )

      it("keeps an independent read's entire branch without a pending confirmation", async () => {
        const rows = [thread("root")]
        const bridge = harness(rows)
        rows.push(
          thread("leaf", "active", "middle"),
          thread("middle", "idle", "root")
        )
        for (const threadId of ["leaf", "middle"])
          await bridge.api.request("thread/read", { threadId })
        rows.length = 1
        const scope = await bridge.api.affectedScope("root")
        const ids = scope.threads.map(({ id }) => id)
        expect(ids).toEqual(["root", "middle", "leaf"])
        expect(scope.blockedReason).toBeTruthy()
        expect((await bridge.mutate(action, "root", ids)).dispatched).toBe(
          false
        )
        expect(writes(bridge.calls)).toEqual([])
      })

      it.each(["read", "catalog", "duplicate page"])(
        "keeps the parent of an active child supplied by the %s",
        async (source) => {
          const reply = deferred<unknown>()
          const child = thread("child", "active", "root")
          const bridge = harness([thread("root")], ({ method, params }) => {
            if (method === "thread/read" && params.threadId === "child")
              return {
                thread: source === "read" ? child : thread("child", "active"),
              }
            if (
              method === "thread/list" &&
              !params.archived &&
              (params.sourceKinds as string[]).length > 1
            ) {
              if (source === "duplicate page" && !params.cursor)
                return { data: [child], nextCursor: "next" }
              return reply.promise
            }
          })
          const catalog = bridge.api.list()
          if (source !== "duplicate page")
            await bridge.api.request("thread/read", { threadId: "child" })
          reply.resolve({
            data: [
              thread("child", "idle", source === "catalog" ? "root" : "other"),
            ],
          })
          await catalog
          const preview = await bridge.api.affectedScope("root")
          const ids = preview.threads.map(({ id }) => id)
          expect(ids).toEqual(["root", "child"])
          expect(preview.blockedReason).toBeTruthy()
          expect((await bridge.mutate(action, "root", ids)).dispatched).toBe(
            false
          )
          expect(writes(bridge.calls)).toEqual([])
        }
      )

      it.each([undefined, "other"])(
        "rechecks loaded ancestry after an independent read with parent %s",
        async (parent) => {
          const child = thread("child", "idle", parent)
          const bridge = harness(
            [thread("root"), child, thread("other")],
            ({ method }) => {
              if (method === "thread/list") return { data: [] }
            }
          )
          await bridge.api.request("thread/read", { threadId: "child" })
          child.parentThreadId = "root"
          child.status = { type: "active" }
          const scope = await bridge.api.affectedScope("root")
          expect(scope.blockedReason).toBeTruthy()
          expect(
            (await bridge.mutate(action, "root", ["root", "child"])).dispatched
          ).toBe(false)
          expect(writes(bridge.calls)).toEqual([])
        }
      )

      it("retains a known parent if a running child's metadata omits it", async () => {
        const rows = [thread("root"), thread("child", "idle", "root")]
        const bridge = harness(rows)
        await bridge.api.list()
        rows[1] = thread("child", "active")
        const ids = ["root", "child"]
        expect((await bridge.mutate(action, "root", ids)).dispatched).toBe(
          false
        )
        rows.length = 1
        const preview = await bridge.api.affectedScope("root")
        expect(preview.threads.map(({ id }) => id)).toEqual(ids)
        expect(preview.blockedReason).toBeTruthy()
        expect((await bridge.mutate(action, "root", ids)).dispatched).toBe(
          false
        )
        expect(writes(bridge.calls)).toEqual([])
      })

      it("blocks only conflicting branches until an authoritative refresh", async () => {
        const child = thread("child", "idle", "other")
        const rows = [
          thread("root"),
          thread("other"),
          thread("unrelated"),
          child,
        ]
        const bridge = harness(rows)
        await bridge.api.list()
        child.parentThreadId = "root"
        child.status = { type: "active" }
        await bridge.api.request("thread/read", { threadId: "child" })
        rows.pop()
        for (const id of ["root", "other"]) {
          const scope = await bridge.api.affectedScope(id)
          expect(scope.blockedReason).toBeTruthy()
          expect(
            (
              await bridge.mutate(
                action,
                id,
                scope.threads.map((t) => t.id)
              )
            ).dispatched
          ).toBe(false)
        }
        expect(writes(bridge.calls)).toEqual([])
        expect(
          (await bridge.api.affectedScope("unrelated")).blockedReason
        ).toBeNull()
        rows.push(child)
        await bridge.api.list()
        expect(
          (await bridge.api.affectedScope("other")).blockedReason
        ).toBeNull()
        expect(
          (await bridge.api.affectedScope("root")).blockedReason
        ).toBeTruthy()
      })

      it.each([
        ["idle", "active"],
        ["idle", "idle"],
        ["idle", "notLoaded"],
        ["active", "idle"],
        ["unknown", "notLoaded"],
      ])(
        "reconciles a %s read with the later archived page (%s)",
        async (readState, state) => {
          const first = deferred<unknown>()
          const bridge = harness([thread("root")], ({ method, params }) => {
            if (method === "thread/read" && params.threadId === "child")
              return { thread: thread("child", readState, "other") }
            if (
              method === "thread/list" &&
              (params.sourceKinds as string[]).length > 1
            )
              return params.archived
                ? { data: [thread("child", state, "root")] }
                : first.promise
          })
          const catalog = bridge.api.list()
          await bridge.api.request("thread/read", { threadId: "child" })
          first.resolve({ data: [] })
          expect(await catalog).toMatchObject([
            {
              id: "child",
              parent: "root",
              archived: true,
              status: { type: readState === "idle" ? state : readState },
            },
          ])
          bridge.notify("turn/started", { threadId: "child" })
          const scope = await bridge.api.affectedScope("root")
          expect(scope.blockedReason).toBeTruthy()
          expect(
            (
              await bridge.mutate(
                action,
                "root",
                scope.threads.map((t) => t.id)
              )
            ).dispatched
          ).toBe(false)
          expect(writes(bridge.calls)).toEqual([])
        }
      )
    }
  )

  it("keeps a fresh preview title and the catalog's archive location", async () => {
    const root = { ...thread("root"), archived: true }
    const bridge = harness([root])
    await bridge.api.list()
    root.name = "renamed"
    expect((await bridge.api.affectedScope("root")).threads).toMatchObject([
      { id: "root", title: "renamed", archived: true },
    ])
  })

  it("does not resurrect a deleted child from a delayed page or read", async () => {
    const page = deferred<unknown>()
    const read = deferred<unknown>()
    const bridge = harness([thread("root")], ({ method, params }) => {
      if (method === "thread/read" && params.threadId === "child")
        return read.promise
      if (
        method === "thread/list" &&
        !params.archived &&
        (params.sourceKinds as string[]).length > 1
      )
        return page.promise
    })
    const catalog = bridge.api.list()
    const reading = bridge.api.request("thread/read", { threadId: "child" })
    bridge.notify("thread/deleted", { threadId: "child" })
    const child = thread("child", "active", "root")
    page.resolve({ data: [child] })
    read.resolve({ thread: child })
    await reading
    expect(await catalog).toEqual([])
    expect(
      (await bridge.api.affectedScope("root")).threads.map(({ id }) => id)
    ).toEqual(["root"])
  })

  it("does not cache a delayed idle reply over a running notification", async () => {
    const child = thread("child", "idle", "root")
    const reading = deferred<void>()
    const reply = deferred<unknown>()
    let missing = false
    const bridge = harness([thread("root"), child], ({ method, params }) => {
      if (
        method === "thread/list" &&
        (params.sourceKinds as string[]).length === 1
      )
        return { data: [] }
      if (method === "thread/loaded/list" && missing) return { data: ["root"] }
      if (method === "thread/read" && params.threadId === "child") {
        reading.resolve()
        return reply.promise
      }
    })
    await bridge.api.list()
    const remove = () =>
      bridge.mutate("thread/delete", "root", ["root", "child"])
    const first = remove()
    await reading.promise
    bridge.notify("turn/started", { threadId: "child" })
    reply.resolve({ thread: child })
    expect((await first).dispatched).toBe(false)
    missing = true
    expect((await remove()).dispatched).toBe(false)
    expect(writes(bridge.calls)).toEqual([])
  })

  it.each(["active", "unknown", "turn/started"])(
    "keeps a cached %s descendant guarded when both lists omit it",
    async (state) => {
      const child = thread(
        "child",
        state === "turn/started" ? "idle" : state,
        "root"
      )
      let omitted = false
      const bridge = harness([thread("root"), child], ({ method }) => {
        if (!omitted) return
        if (method === "thread/list") return { data: [] }
        if (method === "thread/loaded/list") return { data: ["root"] }
      })
      await bridge.api.list()
      omitted = true
      if (state === "turn/started") bridge.notify(state, { threadId: "child" })
      const ids = ["root", "child"]
      const scope = await bridge.api.affectedScope("root")
      expect(scope.threads.map((item) => item.id)).toEqual(ids)
      expect(scope.blockedReason).toBeTruthy()
      expect(
        (await bridge.mutate("thread/delete", "root", ids)).dispatched
      ).toBe(false)
      expect(writes(bridge.calls)).toEqual([])
      omitted = false
      child.status = { type: "idle" }
      expect(
        (await bridge.mutate("thread/delete", "root", ids)).dispatched
      ).toBe(true)
    }
  )

  it.each(
    withActions([
      {},
      { data: null },
      { data: {} },
      { data: "" },
      { data: [{}] },
      { data: [], nextCursor: 0 },
    ])
  )(
    "rejects %s on an incomplete descendant page %j in preview and preflight",
    async (action, page) => {
      const bridge = harness(undefined, ({ method, params }) => {
        if (method !== "thread/list" || !params.archived) return
        return params.cursor ? page : { data: [], nextCursor: "last" }
      })
      await expect(bridge.api.affectedScope("root")).rejects.toThrow()
      const result = await bridge.mutate(action, "root", ["root"])
      expect(result.dispatched).toBe(false)
      expect(writes(bridge.calls)).toEqual([])
      expect(bridge.listeners.size).toBe(1)
    }
  )

  it.each(["thread/delete", "thread/archive", "thread/unarchive"])(
    "preserves browsing while a malformed background page arrives before %s",
    async (method) => {
      let malformed = false
      const bridge = harness(undefined, (call) => {
        if (malformed && call.method === "thread/list") return { data: null }
      })
      const confirmation = await bridge.api.prepareMutation(method, "root", [
        "root",
      ])
      if (!("token" in confirmation)) throw Error(confirmation.error)
      malformed = true
      expect(await bridge.api.list()).toEqual([])
      const result = await bridge.api.commitMutation(confirmation.token)
      expect(result.dispatched).toBe(method === "thread/unarchive")
      expect(writes(bridge.calls)).toHaveLength(
        method === "thread/unarchive" ? 1 : 0
      )
    }
  )

  it("still checks just the selected root when unarchiving with unrelated invalid entries", async () => {
    const bridge = harness(undefined, ({ method }) => {
      if (method === "thread/loaded/list")
        return { data: ["root", null], nextCursor: 0 }
    })
    const result = await bridge.mutate("thread/unarchive", "root", ["root"])
    expect(result.dispatched).toBe(true)
    expect(writes(bridge.calls)).toHaveLength(1)
  })

  it("keeps idle, unloaded and unrelated status reads transparent", async () => {
    const root = thread("root")
    const other = thread("other", "active")
    const bridge = harness([root, other])
    const prepared = await bridge.api.prepareMutation("thread/delete", "root", [
      "root",
    ])
    if (!("token" in prepared)) throw Error(prepared.error)
    const before = bridge.calls.length
    for (const item of [root, other]) {
      await bridge.api.request("thread/read", { threadId: item.id })
    }
    root.status = { type: "notLoaded" }
    await bridge.api.request("thread/read", { threadId: root.id })
    expect(bridge.calls).toHaveLength(before + 3)
    expect((await bridge.api.commitMutation(prepared.token)).dispatched).toBe(
      true
    )
    expect(writes(bridge.calls)).toHaveLength(1)
  })

  it.each(["thread/archive", "thread/delete"])(
    "rejects %s if another catalog or preview sees a new child or activity",
    async (method) => {
      for (const discovery of ["new child", "running child", "running root"]) {
        const threads = [thread("root")]
        if (discovery === "running child")
          threads.push(thread("child", "idle", "root"))
        const bridge = harness(threads)
        const prepared = await bridge.api.prepareMutation(
          method,
          "root",
          threads.map((t) => t.id)
        )
        if (!("token" in prepared)) throw Error(prepared.error)
        if (discovery === "new child") {
          threads.push(thread("new", "active", "root"))
          await bridge.api.list()
        } else {
          threads.at(-1)!.status = { type: "active" }
          expect(
            (await bridge.api.affectedScope("root")).blockedReason
          ).toContain("正在运行")
        }
        expect(
          (await bridge.api.commitMutation(prepared.token)).dispatched
        ).toBe(false)
        expect(writes(bridge.calls)).toEqual([])
      }
    }
  )

  it.each(["thread/archive", "thread/delete"])(
    "stops %s if two pages disagree about a running child",
    async (method) => {
      const bridge = harness(undefined, (call) => {
        if (call.method === "thread/list")
          return {
            data: [
              thread(
                "child",
                call.params.archived ? "notLoaded" : "active",
                "root"
              ),
            ],
          }
      })
      const outcome = await bridge.mutate(method, "root", ["root", "child"])
      expect(outcome.dispatched).toBe(false)
      expect(writes(bridge.calls)).toHaveLength(0)
    }
  )

  it.each(["thread/archive", "thread/delete"])(
    "stops %s when a catalog cannot confirm an idle root or child before commit",
    async (method) => {
      for (const state of ["active", "systemError", "unknown", ""]) {
        for (const index of [0, 1]) {
          const threads = [thread("root"), thread("child", "idle", "root")]
          const bridge = harness(threads)
          const read = await bridge.api.prepareMutation(method, "root", [
            "root",
            "child",
          ])
          if (!("token" in read)) throw Error(read.error)
          threads[index]!.status = { type: state }
          await bridge.api.list()
          threads[index]!.status = { type: "idle" }
          await bridge.api.list()
          const result = await bridge.api.commitMutation(read.token)
          expect(result.dispatched).toBe(false)
          expect(writes(bridge.calls)).toHaveLength(0)
        }
      }
    }
  )

  it("requires a live one-shot confirmation and keeps watching until commit", async () => {
    const bridge = harness()
    const prepare = async () => {
      const result = await bridge
        .current()
        .prepareMutation("thread/delete", "root", ["root"])
      if (!("token" in result)) throw Error(result.error)
      return result.token
    }
    const stale = await prepare()
    bridge.install()
    expect((await bridge.current().commitMutation(stale)).dispatched).toBe(
      false
    )
    const changed = await prepare()
    bridge.notify("thread/status/changed", {
      threadId: "root",
      status: { type: "active" },
    })
    expect((await bridge.current().commitMutation(changed)).dispatched).toBe(
      false
    )
    const valid = await prepare()
    expect(writes(bridge.calls)).toHaveLength(0)
    expect((await bridge.current().commitMutation(valid)).dispatched).toBe(true)
    expect((await bridge.current().commitMutation(valid)).dispatched).toBe(
      false
    )
    expect(writes(bridge.calls)).toHaveLength(1)
    expect(bridge.listeners.size).toBe(1)
  })

  it("checks later loaded pages for active descendants omitted by the catalog", async () => {
    const bridge = harness(
      [thread("root"), thread("hidden", "active", "root")],
      ({ method, params }) => {
        if (method === "thread/list") return { data: [] }
        if (method === "thread/loaded/list")
          return params.cursor
            ? { data: ["hidden"] }
            : { data: ["root"], nextCursor: "two" }
      }
    )
    const outcome = await bridge.mutate("thread/archive", "root", [
      "root",
      "hidden",
    ])
    expect(outcome.error).toContain("正在运行")
    expect(writes(bridge.calls)).toHaveLength(0)
  })

  it.each(["thread/delete", "thread/archive"])(
    "keeps the guard's active child when a stale background page arrives before %s",
    async (method) => {
      const oldPage = deferred<unknown>()
      const loaded = deferred<unknown>()
      const checking = deferred<void>()
      const bridge = harness(
        [thread("root"), thread("child", "active", "root")],
        ({ method, params }) => {
          if (
            method === "thread/list" &&
            !params.archived &&
            (params.sourceKinds as string[]).length > 1
          )
            return oldPage.promise
          if (method === "thread/loaded/list") {
            checking.resolve()
            return loaded.promise
          }
        }
      )
      const background = bridge.api.list()
      const outcome = bridge.mutate(method, "root", ["root", "child"])
      await checking.promise
      oldPage.resolve({ data: [thread("child", "idle", "root")] })
      await background
      loaded.resolve({ data: ["root", "child"] })
      expect(await outcome).toMatchObject({ dispatched: false })
      expect(writes(bridge.calls)).toEqual([])
    }
  )

  it.each(["reconnect", "dispose"])(
    "invalidates a pending final read on %s",
    async (action) => {
      const entered = deferred<void>()
      const finish = deferred<unknown>()
      const bridge = harness(undefined, ({ method }) => {
        if (method === "thread/read") {
          entered.resolve()
          return finish.promise
        }
      })
      const outcome = bridge.mutate("thread/delete", "root", ["root"])
      await entered.promise
      if (action === "reconnect") bridge.install()
      else bridge.api.dispose!()
      finish.resolve({ thread: thread("root") })
      expect(await outcome).toMatchObject({ dispatched: false })
      expect(writes(bridge.calls)).toEqual([])
      expect(bridge.listeners.size).toBe(action === "reconnect" ? 1 : 0)
    }
  )

  it("previews only reachable descendants in native discovery order and blocks a deep archived runner", async () => {
    const bridge = harness([
      thread("root"),
      thread("early", "idle", "a"),
      thread("a", "idle", "root"),
      thread("nested", "idle", "a"),
      thread("sibling", "idle", "root"),
      thread("other", "active", "different"),
      thread("different"),
      thread("cycle", "active", "cycle"),
      thread("left", "idle", "right"),
      thread("right", "active", "left"),
      { ...thread("archived", "active", "early"), archived: true },
    ])
    const preview = await bridge.api.affectedScope("root")
    const ids = preview.threads.map(({ id }) => id)
    expect(ids).toEqual(["root", "a", "nested", "sibling", "early", "archived"])
    expect(preview.threads.at(-1)?.archived).toBe(true)
    expect(preview.blockedReason).toContain("正在运行")
    const outcome = await bridge.mutate("thread/delete", "root", ids)
    expect(outcome.dispatched).toBe(false)
    expect(outcome.error).toContain("正在运行")
    expect(writes(bridge.calls)).toEqual([])
  })

  it("visits a cycle through the selected root once and never expands an unarchive", async () => {
    const bridge = harness([
      thread("root", "idle", "b"),
      thread("b", "idle", "a"),
      thread("a", "idle", "root"),
      thread("other", "active", "other"),
    ])
    const preview = await bridge.api.affectedScope("root")
    expect(preview.threads.map(({ id }) => id)).toEqual(["root", "a", "b"])
    expect(preview.blockedReason).toBeNull()
    const before = bridge.calls.length
    const outcome = await bridge.mutate("thread/unarchive", "root", ["root"])
    expect(outcome.dispatched).toBe(true)
    expect(bridge.calls.slice(before).map(({ method }) => method)).toEqual([
      "thread/loaded/list",
      "thread/read",
      "thread/unarchive",
    ])
  })

  it("guards the exact scope of a large reverse-ordered chain without rereading listed ancestors", async () => {
    const ids = Array.from({ length: 5000 }, (_, index) => String(index))
    const chain = ids.map((id, index) =>
      thread(id, "idle", ids[index - 1] ?? "root")
    )
    const bridge = harness([thread("root"), ...chain.reverse()])
    const preview = await bridge.api.affectedScope("root")
    expect(preview.threads.map(({ id }) => id)).toEqual(["root", ...ids])
    expect(preview.blockedReason).toBeNull()
    expect(
      bridge.calls.filter(({ method }) => method === "thread/read")
    ).toEqual([
      {
        method: "thread/read",
        params: { threadId: "root", includeTurns: false },
      },
    ])
    const changed = await bridge.mutate("thread/delete", "root", [
      ...ids.slice(0, -1),
      "unrelated",
    ])
    expect(changed.dispatched).toBe(false)
    expect(changed.error).toContain("派生会话范围已变化")
    expect(writes(bridge.calls)).toEqual([])
  })

  it.each(["thread/archive", "thread/delete", "thread/unarchive"])(
    "does not dispatch %s when the final guard read exhausts the budget",
    async (method) => {
      let now = 1000
      const bridge = harness(
        undefined,
        (call) => {
          if (call.method === "thread/read") now += 29000
        },
        () => now
      )
      const result = await bridge.mutate(method, "root", ["root"], 30000)
      expect(result.dispatched).toBe(false)
      expect(writes(bridge.calls)).toEqual([])
      expect(bridge.listeners.size).toBe(1)
    }
  )

  it("does not extend a mutation deadline if the system clock moves back", async () => {
    let wall = 10000
    let elapsed = 0
    const bridge = harness(
      undefined,
      (call) => {
        if (call.method === "thread/read") {
          wall -= 5000
          elapsed += 29001
        }
      },
      () => wall,
      () => elapsed
    )
    const outcome = await bridge.mutate(
      "thread/delete",
      "root",
      ["root"],
      39000
    )
    expect(outcome.dispatched).toBe(false)
    expect(writes(bridge.calls)).toEqual([])
    expect(bridge.listeners.size).toBe(1)
  })

  it("rejects an expired queued mutation before sending even a read", async () => {
    const bridge = harness()
    const result = await bridge.mutate("thread/delete", "root", ["root"], 1)
    expect(result.dispatched).toBe(false)
    expect(bridge.calls).toEqual([])
  })

  it.each(["idle", "notLoaded"])(
    "allows a %s root using metadata reads without resuming or loading turns",
    async (state) => {
      const bridge = harness([thread("root", state)])
      const result = await bridge.mutate("thread/archive", "root", ["root"])
      expect(result).toEqual({ dispatched: true, value: {} })
      expect(writes(bridge.calls)).toEqual([
        { method: "thread/archive", params: { threadId: "root" } },
      ])
      expect(
        bridge.calls.filter((call) => call.method === "thread/read")
      ).toEqual([
        {
          method: "thread/read",
          params: { threadId: "root", includeTurns: false },
        },
      ])
      expect(bridge.listeners.size).toBe(1)
    }
  )

  it.each(["root", "child"])(
    "rejects an active loaded %s before a destructive RPC is dispatched",
    async (activeId) => {
      const bridge = harness([
        thread("root", activeId === "root" ? "active" : "idle"),
        {
          ...thread("child", activeId === "child" ? "active" : "idle", "root"),
          archived: true,
        },
      ])
      const result = await bridge.mutate("thread/delete", "root", [
        "root",
        "child",
      ])
      expect(result.dispatched).toBe(false)
      expect(result.error).toContain("正在运行")
      expect(writes(bridge.calls)).toEqual([])
      expect(bridge.listeners.size).toBe(1)
    }
  )

  it("rejects a root that starts running while a later child metadata read is pending", async () => {
    const entered = deferred<void>()
    const finish = deferred<unknown>()
    const bridge = harness(
      [thread("root"), thread("child", "idle", "root")],
      (call) => {
        if (call.method === "thread/read" && call.params.threadId === "child") {
          entered.resolve()
          return finish.promise
        }
        if (call.method === "thread/list") {
          return { data: [], nextCursor: null }
        }
      }
    )
    const operation = bridge.mutate("thread/delete", "root", ["root", "child"])
    await entered.promise
    bridge.notify("thread/status/changed", {
      threadId: "root",
      status: { type: "active" },
    })
    finish.resolve({ thread: thread("child", "idle", "root") })
    const result = await operation
    expect(result.dispatched).toBe(false)
    expect(result.error).toContain("已开始运行")
    expect(writes(bridge.calls)).toEqual([])
  })

  it("rejects a previously read ancestor deleted while a missing leaf is read", async () => {
    const entered = deferred<void>()
    const finish = deferred<unknown>()
    const bridge = harness(
      [thread("root"), thread("ancestor")],
      ({ method, params }) => {
        if (method === "thread/loaded/list")
          return { data: ["ancestor", "leaf"] }
        if (method === "thread/read" && params.threadId === "leaf") {
          entered.resolve()
          return finish.promise
        }
      }
    )
    const operation = bridge.mutate("thread/delete", "root", ["root"])
    await entered.promise
    bridge.notify("thread/deleted", { threadId: "ancestor" })
    finish.resolve({ thread: thread("leaf", "active", "ancestor") })
    const result = await operation
    expect(result.dispatched).toBe(false)
    expect(result.error).toContain("派生会话范围已变化")
    expect(writes(bridge.calls)).toEqual([])
  })

  it("rechecks shared ancestry if a missing metadata read yielded to a notification", async () => {
    const entered = deferred<void>()
    const finish = deferred<unknown>()
    const bridge = harness(
      [
        thread("root"),
        thread("branch", "idle", "branch"),
        thread("middle", "notLoaded", "root"),
      ],
      (call) => {
        if (call.method === "thread/list")
          return {
            data: call.params.archived
              ? []
              : [thread("branch", "idle", "branch")],
          }
        if (call.method === "thread/loaded/list")
          return { data: ["branch", "leaf"] }
        if (call.method === "thread/read" && call.params.threadId === "leaf") {
          entered.resolve()
          return finish.promise
        }
      }
    )
    const operation = bridge.mutate("thread/delete", "root", ["root"])
    await entered.promise
    bridge.notify("thread/started", {
      thread: thread("branch", "idle", "middle"),
    })
    finish.resolve({ thread: thread("leaf", "active", "branch") })
    const result = await operation
    expect(result.dispatched).toBe(false)
    expect(result.error).toContain("正在运行")
    expect(writes(bridge.calls)).toEqual([])
  })

  it("revisits a changed parent when a pending read loops back into an earlier path", async () => {
    const entered = deferred<void>()
    const finish = deferred<unknown>()
    const bridge = harness(
      [thread("root"), thread("middle", "notLoaded", "root")],
      (call) => {
        if (call.method === "thread/list")
          return {
            data: call.params.archived
              ? []
              : [thread("a", "idle", "missing"), thread("b", "idle", "a")],
          }
        if (call.method === "thread/loaded/list") return { data: ["a", "b"] }
        if (
          call.method === "thread/read" &&
          call.params.threadId === "missing"
        ) {
          entered.resolve()
          return finish.promise
        }
      }
    )
    const operation = bridge.mutate("thread/delete", "root", ["root"])
    await entered.promise
    bridge.notify("thread/started", { thread: thread("a", "active", "middle") })
    finish.resolve({ thread: thread("missing", "idle", "b") })
    const result = await operation
    expect(result.dispatched).toBe(false)
    expect(result.error).toContain("正在运行")
    expect(writes(bridge.calls)).toEqual([])
  })

  it("rejects reparenting through an unseen ancestor after a branch was checked", async () => {
    const entered = deferred<void>()
    const finish = deferred<unknown>()
    const bridge = harness(
      [thread("root"), thread("branch", "idle", "branch")],
      ({ method, params }) => {
        if (method === "thread/loaded/list")
          return { data: ["branch", "unrelated"] }
        if (method === "thread/read" && params.threadId === "unrelated") {
          entered.resolve()
          return finish.promise
        }
      }
    )
    const result = bridge.mutate("thread/delete", "root", ["root"])
    await entered.promise
    bridge.notify("thread/started", {
      thread: thread("branch", "active", "unseen"),
    })
    finish.resolve({ thread: thread("unrelated") })
    expect((await result).dispatched).toBe(false)
    expect(writes(bridge.calls)).toEqual([])
  })

  it("rejects a newly spawned descendant during preflight", async () => {
    const entered = deferred<void>()
    const finish = deferred<unknown>()
    const bridge = harness([thread("root")], (call) => {
      if (call.method === "thread/read") {
        entered.resolve()
        return finish.promise
      }
    })
    const operation = bridge.mutate("thread/delete", "root", ["root"])
    await entered.promise
    bridge.notify("thread/started", {
      thread: thread("new-child", "idle", "root"),
    })
    finish.resolve({ thread: thread("root") })
    const result = await operation
    expect(result.dispatched).toBe(false)
    expect(result.error).toContain("派生会话范围已变化")
    expect(writes(bridge.calls)).toEqual([])
  })

  it("rejects a changed descendant range before dispatching deletion", async () => {
    const bridge = harness([
      thread("root"),
      thread("new-child", "idle", "root"),
    ])
    const result = await bridge.mutate("thread/delete", "root", ["root"])
    expect(result.dispatched).toBe(false)
    expect(result.error).toContain("派生会话范围已变化")
    expect(writes(bridge.calls)).toEqual([])
    expect(
      bridge.calls.filter((call) => call.method === "thread/loaded/list")
    ).toHaveLength(1)
  })

  it("marks a native error after dispatch distinctly and never retries the write", async () => {
    const bridge = harness([thread("root")], (call) => {
      if (call.method === "thread/delete") throw Error("native deletion failed")
    })
    expect(await bridge.mutate("thread/delete", "root", ["root"])).toEqual({
      dispatched: true,
      error: "native deletion failed",
    })
    expect(writes(bridge.calls)).toHaveLength(1)
    expect(bridge.listeners.size).toBe(1)
  })

  it.each(["thread/archive", "thread/delete"])(
    "covers a hidden active descendant through a missing unloaded ancestor before %s",
    async (method) => {
      const bridge = harness(
        [
          thread("root"),
          thread("middle", "notLoaded", "root"),
          thread("hidden-child", "active", "middle"),
        ],
        (call) => {
          if (call.method === "thread/list")
            return { data: [], nextCursor: null }
          if (call.method === "thread/loaded/list")
            return { data: ["root", "hidden-child"] }
        }
      )
      const preview = await bridge.api.affectedScope("root")
      expect(preview.threads.map((item) => item.id)).toEqual([
        "root",
        "middle",
        "hidden-child",
      ])
      expect(preview.blockedReason).toContain("正在运行")
      const before = bridge.calls.length
      const result = await bridge.mutate(method, "root", [
        "root",
        "middle",
        "hidden-child",
      ])
      expect(result.dispatched).toBe(false)
      expect(result.error).toContain("正在运行")
      expect(writes(bridge.calls)).toEqual([])
      const reads = bridge.calls
        .slice(before)
        .filter((call) => call.method === "thread/read")
      expect(reads.map((call) => call.params.threadId).sort()).toEqual([
        "hidden-child",
        "root",
      ])
      expect(
        bridge.calls
          .slice(before)
          .filter((call) => call.method === "thread/loaded/list")
      ).toHaveLength(1)
      for (const read of bridge.calls.filter(
        (call) => call.method === "thread/read"
      )) {
        expect(read.params.includeTurns).toBe(false)
      }
    }
  )

  it("reads every active and archived page with explicit complete source kinds", async () => {
    const bridge = harness([], (call) => {
      if (call.method !== "thread/list") throw Error("unexpected non-list RPC")
      const { archived, cursor } = call.params
      return {
        data: [
          thread(
            `${archived ? "archived" : "active"}-${cursor ? "two" : "one"}`
          ),
        ],
        nextCursor: cursor ? null : "next-page",
      }
    })
    const result = await bridge.api.list()
    expect(result.map((item) => [item.id, item.archived])).toEqual([
      ["active-one", false],
      ["active-two", false],
      ["archived-one", true],
      ["archived-two", true],
    ])
    expect(
      bridge.calls.map((call) => [call.params.archived, call.params.cursor])
    ).toEqual([
      [false, null],
      [false, "next-page"],
      [true, null],
      [true, "next-page"],
    ])
    for (const call of bridge.calls) {
      expect(call.params.modelProviders).toEqual([])
      expect(call.params.sourceKinds).toEqual([
        "cli",
        "vscode",
        "exec",
        "appServer",
        "subAgent",
        "subAgentReview",
        "subAgentCompact",
        "subAgentThreadSpawn",
        "subAgentOther",
        "unknown",
      ])
    }
  })

  it("forwards only local lifecycle notifications and installs its listener once", () => {
    const bridge = harness()
    expect(bridge.install()).toBe(true)
    expect(bridge.install()).toBe(true)
    expect(bridge.listeners.size).toBe(1)
    bridge.notify("thread/deleted", { threadId: "remote-thread" }, "remote")
    bridge.notify("item/started", { threadId: "root" })
    expect(bridge.events).toEqual([])
    bridge.notify("thread/archived", { threadId: "root" })
    expect(bridge.events).toEqual([
      { method: "thread/archived", threadId: "root" },
    ])
    bridge.notify("thread/started", { thread: thread("child", "idle", "root") })
    expect(bridge.events[1]?.thread).toMatchObject({
      id: "child",
      parent: "root",
      archived: false,
    })
  })

  it("preserves native names in local rename notifications", () => {
    const bridge = harness()
    bridge.notify(
      "thread/name/updated",
      { threadId: "root", name: "旧名称" },
      "remote"
    )
    bridge.notify("thread/name/updated", { threadId: "root", name: "新名称" })
    expect(bridge.events).toEqual([
      { method: "thread/name/updated", threadId: "root", name: "新名称" },
    ])
  })

  it("preserves empty native previews and forwards turn boundaries for catalog reconciliation", () => {
    const bridge = harness()
    bridge.notify("thread/started", {
      thread: { ...thread("empty"), preview: "" },
    })
    bridge.notify("turn/started", { threadId: "empty", turn: { id: "turn" } })
    bridge.notify("turn/completed", { threadId: "empty", turn: { id: "turn" } })
    expect(bridge.events[0]?.thread).toMatchObject({ id: "empty", preview: "" })
    expect(bridge.events.slice(1)).toEqual([
      { method: "turn/started", threadId: "empty" },
      { method: "turn/completed", threadId: "empty" },
    ])
  })

  it("forwards cleared names for fallback handling", () => {
    const bridge = harness()
    bridge.notify("thread/name/updated", { threadId: "root", name: null })
    bridge.notify("thread/name/updated", { threadId: "root", name: "" })
    expect(bridge.events).toEqual([
      { method: "thread/name/updated", threadId: "root", name: null },
      { method: "thread/name/updated", threadId: "root", name: "" },
    ])
  })

  it("disposes an earlier version before replacing its notification listener", () => {
    const bridge = harness()
    bridge.api.version = 1
    expect(bridge.install()).toBe(true)
    expect(bridge.listeners.size).toBe(1)
    bridge.notify("thread/name/updated", {
      threadId: "root",
      name: "new title",
    })
    expect(bridge.events).toHaveLength(1)
    expect(bridge.events[0]?.name).toBe("new title")
  })

  it("requires a clean renderer for legacy scripts without a removable listener", () => {
    const bridge = harness()
    bridge.api.version = 0
    delete bridge.api.dispose
    expect(() => bridge.install()).toThrow("完全退出并重启 Codex")
    expect(bridge.listeners.size).toBe(1)
  })
})
