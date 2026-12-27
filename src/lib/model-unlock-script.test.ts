/// <reference types="node" />

import { createContext, runInContext } from "node:vm"
import { describe, expect, it, vi } from "vitest"

import unlockModule from "../../src-tauri/src/model_unlock.rs?raw"

const script = unlockModule.match(
  /const UNLOCK_SCRIPT: &str = r#"([\s\S]*?)"#;/
)![1]!
const probe = unlockModule.match(
  /const UNLOCK_STATUS: &str = r#"([\s\S]*?)"#;/
)![1]!
const sixLevels = ["low", "medium", "high", "xhigh", "max", "ultra"]
const discoveryWindowMs = 6000
const pollIntervalMs = 100

type Model = {
  model: string
  supportedReasoningEfforts?: Array<{ reasoningEffort: string }>
  defaultReasoningEffort?: string
  [key: string]: unknown
}
type ModelData = {
  models: Model[]
  marker?: string
  defaultModel?: Model | null
  hasModelSupportingMaxReasoningEffort?: boolean
  hasModelSupportingUltraReasoningEffort?: boolean
}
type ObserverOptions = {
  queryKey: unknown[]
  select: (data: ModelData) => ModelData
}
type Observer = {
  options: ObserverOptions
  setOptions: (options: ObserverOptions) => void
  getOptimisticResult: (options: ObserverOptions) => { data: ModelData }
  getCurrentResult: () => { data: ModelData }
}
type CatalogEntry = {
  slug: string
  supported_reasoning_levels?: Array<{ effort: string }>
  default_reasoning_level?: string
  service_tiers?: Array<{ id: string; name: string; description: string }>
  additional_speed_tiers?: string[]
  default_service_tier?: string | null
}

function entry(levels: string[] = sixLevels): CatalogEntry {
  return {
    slug: "gpt-6-astra",
    supported_reasoning_levels: levels.map((effort) => ({ effort })),
    default_reasoning_level: levels.includes("low") ? "low" : undefined,
  }
}

function stale(): Model {
  return {
    model: "gpt-6-astra",
    supportedReasoningEfforts: sixLevels
      .slice(0, 4)
      .map((reasoningEffort) => ({ reasoningEffort })),
    defaultReasoningEffort: "high",
    preserved: "original",
  }
}

function efforts(model: Model | undefined) {
  expect(model).toBeDefined()
  return model?.supportedReasoningEfforts?.map((level) => level.reasoningEffort)
}

function harness(
  catalog = [entry()],
  {
    scoped = false,
    nativeFilter = false,
    late = false,
    hideClient = false,
    queryKey = [
      "models",
      "list",
      "local",
      "apikey",
      100,
      "custom",
      "model-catalogs/codex-tools.json",
    ],
  }: {
    scoped?: boolean
    nativeFilter?: boolean
    late?: boolean
    hideClient?: boolean
    queryKey?: unknown[]
  } = {}
) {
  class TestResponse {
    ok = true
    payload: ModelData
    url: string
    constructor(
      payload: ModelData,
      url = "https://provider.example/v1/models"
    ) {
      this.url = url
      this.payload = payload
    }
    async text() {
      return JSON.stringify(this.payload)
    }
    async json() {
      return this.payload
    }
  }
  const timers = new Map<number, () => void>()
  let nextTimer = 0
  let now = 0
  type CacheEvent = { type: string; query: unknown; observer?: Observer }
  const listeners = new Set<(event: CacheEvent) => void>()
  const query = {
    queryKey,
    observers: [] as Observer[],
    state: { data: { models: [stale()] } as ModelData },
  }
  const select = (data: ModelData): ModelData => {
    if (!nativeFilter) return data
    const models = data.models.map((model) => ({
      ...model,
      supportedReasoningEfforts: model.supportedReasoningEfforts?.filter(
        (level) => !["ultra", "persistent"].includes(level.reasoningEffort)
      ),
    }))
    return {
      ...data,
      models,
      defaultModel: models[0],
      hasModelSupportingMaxReasoningEffort: false,
      hasModelSupportingUltraReasoningEffort: false,
    }
  }
  const makeObserver = (marker: string) => {
    const options = {
      queryKey,
      select: vi.fn((data: ModelData) => ({ ...select(data), marker })),
    }
    let current: { data: ModelData } = {
      data: options.select(query.state.data),
    }
    const observer: Observer = {
      options,
      setOptions(options) {
        this.options = options
        current = { data: options.select(query.state.data) }
        for (const listener of listeners) {
          listener({ type: "observerOptionsUpdated", query })
        }
      },
      getOptimisticResult(options) {
        return { data: options.select(query.state.data) }
      },
      getCurrentResult: () => current,
    }
    return observer
  }
  const observers = ["first", "second"].map(makeObserver)
  if (!late) query.observers.push(...observers)
  const cache = {
    getAll: () => [query],
    subscribe: vi.fn((listener: (event: CacheEvent) => void) => {
      listeners.add(listener)
      return () => listeners.delete(listener)
    }),
  }
  const client = {
    getQueryCache: () => cache,
    setQueryData: vi.fn(
      (_key: string[], update: (data: ModelData) => ModelData) => {
        query.state.data = update(query.state.data)
      }
    ),
  }
  const window = {
    __CODEX_TOOLS_MODEL_CATALOG__: { models: catalog },
    setInterval: (callback: () => void) => {
      timers.set(++nextTimer, callback)
      return nextTimer
    },
    clearInterval: (id: number) => timers.delete(id),
  }
  const context = createContext({
    window,
    Date: { now: () => now },
    Response: TestResponse,
    URL,
    document: {
      getElementById: () =>
        hideClient
          ? null
          : {
              __reactContainerTest: {
                memoizedProps: scoped
                  ? { value: new Map([["scope", { queryClient: client }]]) }
                  : { client },
              },
            },
    },
  })
  const install = () => runInContext(script, context)
  const tick = (elapsedMs = pollIntervalMs) => {
    now += elapsedMs
    for (const callback of [...timers.values()]) callback()
  }
  const initial = install()
  return {
    initial,
    revealClient: () => {
      hideClient = false
    },
    TestResponse,
    window,
    observers,
    query,
    client,
    timers,
    install,
    probe: () => runInContext(probe, context),
    tick,
    listeners,
    cache,
    makeObserver,
    addObservers: () => {
      query.observers.push(...observers)
      for (const listener of listeners) {
        listener({ type: "observerAdded", query })
      }
    },
    runtime: () =>
      (
        window as typeof window & {
          __CODEX_TOOLS_MODEL_UNLOCK_RUNTIME__: {
            dispose: () => void
            status: () => {
              queryClients: number
              patchedObservers: number
              verifiedObservers: number
              state: string
            }
          }
        }
      ).__CODEX_TOOLS_MODEL_UNLOCK_RUNTIME__,
  }
}

describe("model unlock reasoning levels", () => {
  it("requires restart before touching a marker-only legacy installation", () => {
    const h = harness()
    h.runtime().dispose()
    Reflect.deleteProperty(h.window, "__CODEX_TOOLS_MODEL_UNLOCK_RUNTIME__")
    const timer = h.window.setInterval(vi.fn())
    const json = Object.assign(async () => ({ models: [stale()] }), {
      __CODEX_TOOLS_PATCHED__: true,
    })
    h.TestResponse.prototype.json = json
    expect(h.probe().state).toBe("restart_required")
    expect(h.install()).toMatchObject({
      status: "restart_required",
      diagnostics: { state: "restart_required" },
    })
    expect(h.runtime()).toBeUndefined()
    expect(h.TestResponse.prototype.json).toBe(json)
    expect([...h.timers.keys()]).toEqual([timer])
    expect(h.listeners.size).toBe(0)
  })

  it.each([4, 5])(
    "leaves runtime v%i and later hooks intact until restart",
    (version) => {
      const h = harness([entry()])
      const old = h.runtime()
      Reflect.set(old, "version", version)
      const dispose = vi.fn()
      old.dispose = dispose
      expect(h.install().status).toBe("restart_required")
      expect(h.probe().state).toBe("restart_required")
      expect(h.runtime()).toBe(old)
      expect(dispose).not.toHaveBeenCalled()
    }
  )

  it("preserves third-party accessors across reinjection", () => {
    const h = harness([entry()])
    const get = () => ({})
    const set = vi.fn()
    Object.defineProperty(h.window, "__STATSIG__", {
      get,
      set,
      configurable: true,
    })
    h.install()
    expect(
      Object.getOwnPropertyDescriptor(h.window, "__STATSIG__")
    ).toMatchObject({ get, set })
  })

  it("distinguishes installation from delayed discovery and verified results", () => {
    const h = harness([entry()], { hideClient: true })
    expect(h.initial).toMatchObject({
      status: "pending",
      diagnostics: {
        state: "waiting_for_client",
        queryClients: 0,
        patchedObservers: 0,
      },
    })
    expect(h.window).toHaveProperty("__CODEX_TOOLS_MODEL_UNLOCKED__", true)
    expect(h.probe()).toMatchObject({
      injected: true,
      state: "waiting_for_client",
    })
    h.revealClient()
    h.tick(discoveryWindowMs - 500)
    expect(h.timers.size).toBe(1)
    expect(h.runtime().status()).toMatchObject({
      state: "active",
      queryClients: 1,
      patchedObservers: 2,
      verifiedObservers: 2,
    })
    expect(h.probe()).toMatchObject({ injected: true, state: "active" })
    expect(h.install().status).toBe("ok")
    expect(harness([]).initial).toMatchObject({
      status: "no_models",
      diagnostics: { verifiedObservers: 0 },
    })
  })

  it("recovers a late client by unlocking again without polling on status reads", () => {
    const h = harness([entry()], { hideClient: true })
    h.tick(discoveryWindowMs)
    expect(h.timers.size).toBe(1)
    h.revealClient()
    h.tick()
    expect(h.timers.size).toBe(0)
    for (let i = 0; i < 2; i++) {
      expect(h.probe().state).toBe("waiting_for_client")
      expect(h.timers.size).toBe(0)
      expect(h.listeners.size).toBe(0)
    }
    expect(h.install().status).toBe("ok")
    expect(h.probe().state).toBe("active")
    expect(h.listeners.size).toBe(1)
    expect(h.timers.size).toBe(1)
    h.tick(discoveryWindowMs + pollIntervalMs)
    expect(h.timers.size).toBe(0)
    expect(h.probe().state).toBe("active")
  })

  it.each(["unrelated query", "missing selector"])(
    "continues discovery past a client with a %s until a model selector is attached",
    (kind) => {
      const h = harness([entry()], { hideClient: true })
      const queryKey = h.query.queryKey
      const firstQuery =
        kind === "unrelated query"
          ? { queryKey: ["settings"] }
          : { queryKey, observers: [{ options: { queryKey } }] }
      const cache = { getAll: () => [firstQuery], subscribe: vi.fn() }
      const client = { getQueryCache: () => cache, setQueryData: vi.fn() }
      let visible = false
      const root = vi.fn(() =>
        visible
          ? null
          : { _internalRoot: { current: { memoizedProps: { client } } } }
      )
      Object.defineProperty(h.window, "__codexRoot", { get: root })
      h.revealClient()
      h.tick()
      expect(h.runtime().status()).toMatchObject({
        state: "waiting_for_selector",
        queryClients: 1,
      })
      h.tick()
      visible = true
      h.tick(discoveryWindowMs - 4 * pollIntervalMs)
      expect(h.runtime().status()).toMatchObject({
        state: "active",
        queryClients: 2,
        verifiedObservers: 2,
      })
      const scans = root.mock.calls.length
      h.tick()
      h.tick()
      expect(root).toHaveBeenCalledTimes(scans)
      expect(cache.subscribe).toHaveBeenCalledTimes(1)
      expect(client.setQueryData).not.toHaveBeenCalled()
      expect(h.cache.subscribe).toHaveBeenCalledTimes(1)
      expect(h.timers.size).toBe(1)
      h.tick()
      expect(h.timers.size).toBe(0)
    }
  )

  it.each([5500, 6000, 6100, 7200])(
    "recovers a selector appearing at %i ms after an unrelated client",
    (appearsAt) => {
      const h = harness([entry()], { hideClient: true })
      const cache = {
        getAll: () => [{ queryKey: ["settings"] }],
        subscribe: vi.fn(),
      }
      const client = { getQueryCache: () => cache, setQueryData: vi.fn() }
      const root = vi.fn<() => object | null>(() => ({
        _internalRoot: { current: { memoizedProps: { client } } },
      }))
      Object.defineProperty(h.window, "__codexRoot", { get: root })
      h.revealClient()
      h.tick()
      expect(h.probe().state).toBe("waiting_for_selector")
      root.mockReturnValue(null)
      h.tick(appearsAt - pollIntervalMs)
      if (appearsAt > discoveryWindowMs) {
        const scans = root.mock.calls.length
        expect(h.timers.size).toBe(0)
        expect(h.probe().state).toBe("waiting_for_selector")
        expect(h.probe().state).toBe("waiting_for_selector")
        expect(root).toHaveBeenCalledTimes(scans)
        expect(h.listeners.size).toBe(0)
        expect(h.install().status).toBe("ok")
      }
      expect(h.probe().state).toBe("active")
      expect(h.timers.size).toBe(1)
      expect(h.listeners.size).toBe(1)
      expect(cache.subscribe).toHaveBeenCalledTimes(1)
      expect(h.cache.subscribe).toHaveBeenCalledTimes(1)
      h.tick(discoveryWindowMs + pollIntervalMs)
      expect(h.timers.size).toBe(0)
    }
  )

  it("does not count a missing selector or a stale result as effective", () => {
    const h = harness([entry()], { late: true })
    const observer = h.observers[0]!
    const select = observer.options.select
    Reflect.deleteProperty(observer.options, "select")
    h.query.observers.push(observer)
    h.tick()
    expect(h.runtime().status()).toMatchObject({
      state: "waiting_for_selector",
      patchedObservers: 0,
      verifiedObservers: 0,
    })
    observer.options.select = select
    const read = observer.getCurrentResult
    observer.getCurrentResult = () => ({ data: { models: [stale()] } })
    h.tick()
    expect(h.runtime().status()).toMatchObject({
      state: "waiting_for_result",
      patchedObservers: 1,
      verifiedObservers: 0,
    })
    expect(h.install().status).toBe("pending")
    observer.getCurrentResult = read
    expect(h.runtime().status().verifiedObservers).toBe(1)
  })

  it("accepts copied defaults but never verifies placeholder, pending or failed results", () => {
    const h = harness([entry()], { nativeFilter: true })
    for (const observer of h.observers) {
      const data = JSON.parse(JSON.stringify(observer.getCurrentResult().data))
      expect(data.defaultModel).toEqual(data.models[0])
      expect(data.defaultModel).not.toBe(data.models[0])
      observer.getCurrentResult = () => ({ status: "success", data })
    }
    expect(h.runtime().status().verifiedObservers).toBe(2)
    for (const flags of [
      { status: "error", isError: true },
      { status: "pending" },
      { isPlaceholderData: true },
      { isSuccess: false },
    ]) {
      for (const observer of h.observers) {
        const { data } = observer.getCurrentResult()
        observer.getCurrentResult = () => ({ ...flags, data })
      }
      expect(h.runtime().status().verifiedObservers).toBe(0)
    }
  })

  it("leaves later wrappers intact and makes their captured hooks inert on dispose", () => {
    const h = harness()
    const observer = h.observers[0]!
    const previousSet = observer.setOptions.bind(observer)
    const previousGet = observer.getOptimisticResult.bind(observer)
    const previousSelect = observer.options.select
    const nextSet = vi.fn(previousSet)
    const nextGet = vi.fn(previousGet)
    const nextSelect = vi.fn(previousSelect)
    observer.setOptions = nextSet
    observer.getOptimisticResult = nextGet
    observer.options.select = nextSelect
    const old = h.runtime()
    old.dispose()
    expect(observer.setOptions).toBe(nextSet)
    expect(observer.getOptimisticResult).toBe(nextGet)
    expect(observer.options.select).toBe(nextSelect)
    expect(efforts(nextSelect({ models: [stale()] }).models[0])).toEqual(
      sixLevels.slice(0, 4)
    )
    const fresh = h.makeObserver("next").options
    observer.setOptions(fresh)
    expect(observer.options.select).toBe(fresh.select)
    expect(efforts(observer.getOptimisticResult(fresh).data.models[0])).toEqual(
      sixLevels.slice(0, 4)
    )
    h.install()
    old.dispose()
    expect(h.timers.size).toBe(1)
    expect(h.runtime().status().verifiedObservers).toBe(2)
  })

  it("restores a detached observer without reattaching on its own update", () => {
    const h = harness([entry()], { late: true })
    const observer = h.observers[0]!
    const original = observer.setOptions
    const select = observer.options.select
    h.addObservers()
    expect(observer.setOptions).not.toBe(original)
    h.query.observers.shift()
    for (const listener of h.listeners) {
      listener({ type: "observerRemoved", query: h.query, observer })
    }
    expect(observer.setOptions).toBe(original)
    expect(observer.options.select).toBe(select)
    expect(h.runtime().status().patchedObservers).toBe(1)
  })

  it("restores inherited hooks and does not call a replacement setter at disposal", () => {
    const h = harness([entry()], { late: true })
    const inherited = Object.create(h.makeObserver("legacy")) as Observer
    const other = h.observers[0]!
    const original = other.options.select
    h.query.observers.push(inherited, other)
    h.tick()
    expect(h.runtime().status().verifiedObservers).toBe(2)
    const replacement = vi.fn()
    other.setOptions = replacement
    h.runtime().dispose()
    expect(Object.hasOwn(inherited, "setOptions")).toBe(false)
    expect(Object.hasOwn(inherited, "getOptimisticResult")).toBe(false)
    expect(other.setOptions).toBe(replacement)
    expect(replacement).not.toHaveBeenCalled()
    expect(other.options.select).toBe(original)
  })

  it("keeps native results and errors when a future selector shape is unsupported", () => {
    const h = harness([entry()], { late: true })
    const observer = h.observers[0]!
    const unexpected = { models: [null] } as unknown as ModelData
    observer.options.select = () => unexpected
    h.query.observers.push(observer)
    h.tick()
    expect(observer.getCurrentResult().data).toBe(unexpected)
    expect(h.runtime().status().verifiedObservers).toBe(0)
    expect(() =>
      observer.getOptimisticResult({
        queryKey: h.query.queryKey,
        select: () => {
          throw new Error("native error")
        },
      })
    ).toThrow("native error")
  })

  it("isolates an incompatible observer while patching and cleaning up the rest", () => {
    const h = harness([entry()], { late: true })
    const broken = h.observers[0]!
    broken.setOptions = () => {
      throw new Error("unsupported observer")
    }
    h.addObservers()
    expect(h.runtime().status().verifiedObservers).toBe(1)
    h.runtime().dispose()
    expect(h.listeners.size).toBe(0)
    expect(efforts(h.observers[1]!.getCurrentResult().data.models[0])).toEqual(
      sixLevels.slice(0, 4)
    )
  })

  it.each([
    "",
    "https://provider.example/v1/files?next=/v1/models",
    "https://provider.example/v1/models/other",
  ])("leaves unrelated JSON untouched at %s", async (url) => {
    const { TestResponse } = harness()
    const payload = {
      models: [stale()],
      data: [{ id: "invoice" }],
      result: { data: [] },
      hiddenModels: ["gpt-6-astra"],
    }
    const expected = structuredClone(payload)
    expect(await new TestResponse(payload, url).json()).toEqual(expected)
  })

  it("replaces a legacy global JSON hook when a window is already open", async () => {
    const h = harness()
    h.TestResponse.prototype.json = Object.assign(
      async () => ({ models: [stale()] }),
      { __CODEX_TOOLS_PATCHED__: 2 }
    )
    h.install()
    expect(
      await new h.TestResponse(
        { models: [] },
        "https://provider.example/v1/files"
      ).json()
    ).toEqual({ models: [] })
  })

  it("preserves error payloads returned by model endpoints", async () => {
    const { TestResponse } = harness()
    const payload = { models: [], data: [{ id: "error-details" }] }
    const response = new TestResponse(payload)
    response.ok = false
    expect(await response.json()).toEqual({
      models: [],
      data: [{ id: "error-details" }],
    })
  })

  it("adds new models with all declared levels", async () => {
    const { TestResponse } = harness()
    const data = await new TestResponse({ models: [] }).json()
    expect(efforts(data.models[0])).toEqual(sixLevels)
  })

  it("keeps special model names in catalog order and uses the first declaration", async () => {
    const names = ["constructor", "toString", "__proto__", "normal-check"]
    const h = harness([
      ...names.map((slug) => ({ ...entry(["low"]), slug })),
      { ...entry(["high"]), slug: "constructor" },
    ])
    const response = await new h.TestResponse({ models: [] }).json()
    const select = h.observers[0]!.options.select
    const selected = select({ models: [] })
    for (const data of [response, selected, select(selected)]) {
      expect(data.models.map((model) => model.model)).toEqual(names)
      expect(efforts(data.models[0])).toEqual(["low"])
    }
    expect(h.probe().state).toBe("active")
  })

  it.each(["constructor", "toString", "__proto__"])(
    "does not report active when %s is missing from the selector",
    (slug) => {
      const h = harness([{ ...entry(), slug }])
      for (const observer of h.observers) {
        observer.getCurrentResult = () => ({ data: { models: [] } })
      }
      expect(h.probe().state).toBe("waiting_for_result")
      expect(h.runtime().status().verifiedObservers).toBe(0)
    }
  )

  it("refreshes existing response models without dropping other attributes", async () => {
    const { TestResponse } = harness()
    const data = await new TestResponse({ models: [stale()] }).json()
    expect(efforts(data.models[0])).toEqual(sixLevels)
    expect(data.models[0]).toMatchObject({
      defaultReasoningEffort: "low",
      preserved: "original",
    })
  })

  it("refreshes multiple observers using each original select without mutating input", () => {
    const { observers, tick } = harness()
    tick()
    const input = { models: [stale()] }
    for (const [index, observer] of observers.entries()) {
      const selected = observer.options.select(input)
      expect(selected.marker).toBe(index === 0 ? "first" : "second")
      expect(efforts(selected.models[0])).toEqual(sixLevels)
      expect(selected.models[0]?.preserved).toBe("original")
    }
    expect(efforts(input.models[0])).toEqual(sixLevels.slice(0, 4))
  })

  it("refreshes cached models after reinjection without stacking wrappers or timers", async () => {
    const h = harness()
    h.tick()
    const responseWrapper = h.TestResponse.prototype.json
    const setOptionsWrapper = h.observers[0]!.setOptions
    const optimisticWrapper = h.observers[0]!.getOptimisticResult
    h.window.__CODEX_TOOLS_MODEL_CATALOG__.models = [entry(["low", "max"])]
    h.install()
    h.tick()
    expect(h.TestResponse.prototype.json).toBe(responseWrapper)
    expect(h.observers[0]!.setOptions).toBe(setOptionsWrapper)
    expect(h.observers[0]!.getOptimisticResult).toBe(optimisticWrapper)
    expect(h.timers.size).toBe(1)
    expect(efforts(h.observers[0]!.getCurrentResult().data.models[0])).toEqual([
      "low",
      "max",
    ])
    const selected = h.observers[0]!.options.select({ models: [stale()] })
    expect(efforts(selected.models[0])).toEqual(["low", "max"])
    const selectWrapper = h.observers[0]!.options.select
    h.install()
    expect(h.observers[0]!.options.select).toBe(selectWrapper)
  })

  it("preserves explicit empty capabilities and clears an obsolete default", async () => {
    const { TestResponse } = harness([entry([])])
    const data = await new TestResponse({ models: [stale()] }).json()
    expect(efforts(data.models[0])).toEqual([])
    expect(data.models[0]?.defaultReasoningEffort).toBeUndefined()
  })

  it("uses the existing four-level fallback when metadata is missing", async () => {
    const { TestResponse } = harness([{ slug: "gpt-6-astra" }])
    const data = await new TestResponse({ models: [] }).json()
    expect(efforts(data.models[0])).toEqual(sixLevels.slice(0, 4))
    expect(data.models[0]?.defaultReasoningEffort).toBe("low")
  })

  it("leaves models outside the provider catalog unchanged", async () => {
    const { TestResponse } = harness()
    const other = { ...stale(), model: "other" }
    const data = await new TestResponse({ models: [other] }).json()
    expect(data.models[0]).toBe(other)
    expect(efforts(other)).toEqual(sixLevels.slice(0, 4))
  })

  it("patches a replaced select even when the observer was patched before", () => {
    const h = harness()
    h.observers[0]!.options.select = vi.fn((data: ModelData) => ({
      ...data,
      marker: "replacement",
    }))
    h.tick()
    const selected = h.observers[0]!.options.select({ models: [stale()] })
    expect(selected.marker).toBe("replacement")
    expect(efforts(selected.models[0])).toEqual(sixLevels)
  })

  it("does not repeatedly refresh unchanged query data on timer ticks", () => {
    const h = harness()
    const calls = h.client.setQueryData.mock.calls.length
    h.tick()
    h.tick()
    expect(h.client.setQueryData).toHaveBeenCalledTimes(calls)
  })

  it("finds the modern Scope query client and updates the observer's actual result", () => {
    const h = harness([entry()], { scoped: true, nativeFilter: true })
    const result = h.observers[0]!.getCurrentResult().data
    expect(efforts(result.models[0])).toEqual(sixLevels)
    expect(result.defaultModel).toBe(result.models[0])
    expect(result.hasModelSupportingMaxReasoningEffort).toBe(true)
    expect(result.hasModelSupportingUltraReasoningEffort).toBe(true)
    expect(h.client.setQueryData).not.toHaveBeenCalled()
  })

  it("retains Ultra when Scope replaces options or requests an optimistic result", () => {
    const h = harness([entry()], { scoped: true, nativeFilter: true })
    const observer = h.observers[0]!
    const replacement = h.makeObserver("replacement").options
    expect(
      efforts(observer.getOptimisticResult(replacement).data.models[0])
    ).toEqual(sixLevels)
    observer.setOptions(replacement)
    expect(efforts(observer.getCurrentResult().data.models[0])).toEqual(
      sixLevels
    )
    expect(observer.getCurrentResult().data.marker).toBe("replacement")
  })

  it("patches observers created after initialization through the cache subscription", () => {
    const h = harness([entry()], {
      scoped: true,
      nativeFilter: true,
      late: true,
    })
    h.addObservers()
    expect(efforts(h.observers[0]!.getCurrentResult().data.models[0])).toEqual(
      sixLevels
    )
    h.install()
    expect(h.listeners.size).toBe(1)
  })

  it.each([
    ["models", "list", "remote-host", "apikey", 100],
    ["models", "list", "local", "chatgpt", 100],
    ["models", "list", "local", "team", "account"],
    ["models", "list", "local", "apikey", 100],
    ["models", "list", "local", "apikey", 100, "other/catalog.json"],
    ["unrelated", "models", "list", "local", "apikey"],
  ])("does not change unrelated model queries: %j", (...queryKey) => {
    const h = harness([entry()], { scoped: true, nativeFilter: true, queryKey })
    h.tick()
    const data = h.observers[0]!.getCurrentResult().data
    expect(efforts(data.models[0])).toEqual(sixLevels.slice(0, 4))
    expect(data.hasModelSupportingUltraReasoningEffort).toBe(false)
    expect(h.client.setQueryData).not.toHaveBeenCalled()
  })

  it("selects Persistent by default and restores the usual effort when withdrawn", () => {
    const levels = [...sixLevels, "persistent"]
    const h = harness(
      [{ ...entry(levels), default_reasoning_level: "persistent" }],
      { nativeFilter: true }
    )
    const selected = () => h.observers[0]!.getCurrentResult().data.defaultModel!
    expect(efforts(selected())).toEqual(levels)
    expect(selected().defaultReasoningEffort).toBe("persistent")
    expect(selected().serviceTiers).toEqual([])

    h.window.__CODEX_TOOLS_MODEL_CATALOG__.models = [entry()]
    h.install()
    expect(efforts(selected())).toEqual(sixLevels)
    expect(selected().defaultReasoningEffort).toBe("low")
  })

  it("never adds Ultra to a Max-only model even when the native gate is closed", () => {
    const h = harness([entry(["low", "max"])], {
      scoped: true,
      nativeFilter: true,
    })
    const data = h.observers[0]!.getCurrentResult().data
    expect(efforts(data.models[0])).toEqual(["low", "max"])
    expect(data.hasModelSupportingUltraReasoningEffort).toBe(false)
  })

  it("stops overriding a reused observer when it switches to a remote query", () => {
    const h = harness([entry()], { scoped: true, nativeFilter: true })
    const observer = h.observers[0]!
    const localOptions = h.makeObserver("local").options
    observer.setOptions({
      ...localOptions,
      queryKey: ["models", "list", "remote", "apikey", 100],
    })
    expect(efforts(observer.getCurrentResult().data.models[0])).toEqual(
      sixLevels.slice(0, 4)
    )
    expect(h.runtime().status().patchedObservers).toBe(1)
    observer.setOptions(localOptions)
    expect(efforts(observer.getCurrentResult().data.models[0])).toEqual(
      sixLevels
    )
  })

  it("restores observers and removes subscriptions when disposed", () => {
    const h = harness([entry()], { scoped: true, nativeFilter: true })
    h.runtime().dispose()
    expect(h.listeners.size).toBe(0)
    expect(h.timers.size).toBe(0)
    expect(efforts(h.observers[0]!.getCurrentResult().data.models[0])).toEqual(
      sixLevels.slice(0, 4)
    )
    h.install()
    expect(h.listeners.size).toBe(1)
    expect(efforts(h.observers[0]!.getCurrentResult().data.models[0])).toEqual(
      sixLevels
    )
  })
})

describe("model unlock fast mode", () => {
  const priorityTier = {
    id: "priority",
    name: "Fast",
    description: "Provider fast tier",
  }

  it("adds provider-declared speed tiers to the local model selector", () => {
    const h = harness(
      [
        {
          ...entry(),
          service_tiers: [
            { id: "priority", name: "Fast", description: "Provider fast tier" },
          ],
          additional_speed_tiers: ["fast"],
          default_service_tier: null,
        },
      ],
      { scoped: true }
    )
    const result = h.observers[0]!.getCurrentResult().data.models[0]
    expect(result).toMatchObject({
      serviceTiers: [
        { id: "priority", name: "Fast", description: "Provider fast tier" },
      ],
      additionalSpeedTiers: ["fast"],
      defaultServiceTier: null,
      preserved: "original",
    })
    expect(efforts(result)).toEqual(sixLevels)
  })

  it("adds missing models using camelCase without selecting the declared default", () => {
    const h = harness(
      [
        {
          ...entry(),
          service_tiers: [priorityTier],
          additional_speed_tiers: ["fast"],
          default_service_tier: "priority",
        },
      ],
      { scoped: true }
    )
    const input = { models: [] }
    const result = h.observers[0]!.options.select(input).models[0]
    expect(result).toMatchObject({
      serviceTiers: [priorityTier],
      additionalSpeedTiers: ["fast"],
      defaultServiceTier: null,
    })
    expect(result).not.toHaveProperty("service_tiers")
    expect(input.models).toEqual([])
  })

  it("clears withdrawn capabilities on reinjection without stacking wrappers", () => {
    const h = harness(
      [
        {
          ...entry(),
          service_tiers: [priorityTier],
          additional_speed_tiers: ["fast"],
        },
      ],
      { scoped: true }
    )
    const setOptions = h.observers[0]!.setOptions
    expect(
      h.observers[0]!.getCurrentResult().data.models[0]?.serviceTiers
    ).toEqual([priorityTier])
    h.window.__CODEX_TOOLS_MODEL_CATALOG__.models = [entry()]
    h.install()
    h.tick()
    expect(h.observers[0]!.getCurrentResult().data.models[0]).toMatchObject({
      serviceTiers: [],
      additionalSpeedTiers: [],
      defaultServiceTier: null,
    })
    expect(h.observers[0]!.setOptions).toBe(setOptions)
    expect(h.listeners.size).toBe(1)
    expect(h.timers.size).toBe(1)
  })

  it("does not infer fast mode from a GPT name or an existing native descriptor", () => {
    const h = harness([entry()], { scoped: true })
    const input = {
      models: [
        {
          ...stale(),
          serviceTiers: [priorityTier],
          additionalSpeedTiers: ["fast"],
          defaultServiceTier: "priority",
        },
      ],
    }
    const selected = h.observers[0]!.options.select(input)
    expect(selected.models[0]).toMatchObject({
      serviceTiers: [],
      additionalSpeedTiers: [],
      defaultServiceTier: null,
    })
    expect(input.models[0]?.serviceTiers).toEqual([priorityTier])
    expect(input.models[0]?.defaultServiceTier).toBe("priority")
  })

  it.each([
    ["models", "list", "local", "chatgpt", 100],
    ["models", "list", "remote", "apikey", 100],
    ["models", "list", "local", "apikey", 100, "other/catalog.json"],
  ])(
    "leaves speed tiers in unrelated model queries untouched: %j",
    (...queryKey) => {
      const h = harness(
        [
          {
            ...entry(),
            service_tiers: [priorityTier],
            additional_speed_tiers: ["fast"],
          },
        ],
        { scoped: true, queryKey }
      )
      const original = {
        ...stale(),
        serviceTiers: [],
        defaultServiceTier: "default",
      }
      const selected = h.observers[0]!.options.select({ models: [original] })
      expect(selected.models[0]).toBe(original)
      expect(selected.models[0]?.serviceTiers).toEqual([])
    }
  )

  it("never patches speed tiers through the model-list Response.json hook", async () => {
    const h = harness([
      {
        ...entry(),
        service_tiers: [priorityTier],
        additional_speed_tiers: ["fast"],
      },
    ])
    const original = {
      ...stale(),
      serviceTiers: [],
      additionalSpeedTiers: [],
      defaultServiceTier: "default",
    }
    const result = await new h.TestResponse({ models: [original] }).json()
    expect(result.models[0]).toMatchObject({
      serviceTiers: [],
      additionalSpeedTiers: [],
      defaultServiceTier: "default",
    })
    const added = await new h.TestResponse({ models: [] }).json()
    expect(added.models[0]).not.toHaveProperty("serviceTiers")
  })
})
