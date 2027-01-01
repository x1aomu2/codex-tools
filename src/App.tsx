import {
  lazy,
  memo,
  Suspense,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react"
import {
  ArrowDown01Icon,
  ChartHistogramIcon,
  Clock01Icon,
  ComputerIcon,
  FilterIcon,
  Home01Icon,
  InformationCircleIcon,
  Link01Icon,
  Moon01Icon,
  Refresh01Icon,
  Settings01Icon,
  Sun01Icon,
} from "@hugeicons/core-free-icons"
import { HugeiconsIcon, type IconSvgElement } from "@hugeicons/react"
import { useTheme } from "next-themes"
import { isTauri } from "@tauri-apps/api/core"
import { listen } from "@tauri-apps/api/event"

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import { Button } from "@/components/ui/button"
import { DelayedReload, ErrorBoundary } from "@/components/error-boundary"
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu"
import { Field, FieldGroup, FieldLabel } from "@/components/ui/field"
import {
  InputGroup,
  InputGroupAddon,
  InputGroupButton,
  InputGroupInput,
} from "@/components/ui/input-group"
import {
  Sheet,
  SheetBody,
  SheetContent,
  SheetHeader,
  SheetTitle,
} from "@/components/ui/sheet"
import { Spinner } from "@/components/ui/spinner"
import { Toaster, toast } from "@/components/ui/toast"
import {
  ModelSyncContext,
  useModelSyncState,
} from "@/features/providers/connection-actions"
import { launchFeedback } from "@/features/settings/unlock-feedback"
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group"
import {
  Tooltip,
  TooltipContent,
  TooltipProvider,
  TooltipTrigger,
} from "@/components/ui/tooltip"
import { periodLabel, type UsagePeriod } from "@/features/usage/period"
import { UsagePeriodField } from "@/features/usage/usage-period-field"
import { errorMessage } from "@/lib/format"
import { call } from "@/lib/ipc"
import { createRequestGate } from "@/lib/request-gate"
import type {
  Dashboard,
  OfficialAccountView,
  Page,
  ProviderOverview,
  SettingsSection,
  UsageGroupBy,
} from "@/types"

const DashboardPage = memo(
  lazy(() =>
    import("@/features/dashboard/dashboard-page").then((module) => ({
      default: module.DashboardPage,
    }))
  )
)
const ProvidersPage = memo(
  lazy(() =>
    import("@/features/providers/providers-page").then((module) => ({
      default: module.ProvidersPage,
    }))
  )
)
const UsagePage = memo(
  lazy(() =>
    import("@/features/usage/usage-page").then((module) => ({
      default: module.UsagePage,
    }))
  )
)
const SessionsPage = memo(
  lazy(() =>
    import("@/features/sessions/sessions-page").then((module) => ({
      default: module.SessionsPage,
    }))
  )
)
const SettingsPage = memo(
  lazy(() =>
    import("@/features/settings/settings-page").then((module) => ({
      default: module.SettingsPage,
    }))
  )
)
const ConnectionManagerSheet = memo(
  lazy(() =>
    import("@/features/providers/connection-manager-sheet").then((module) => ({
      default: module.ConnectionManagerSheet,
    }))
  )
)

const navigation: Array<{
  id: Page
  label: string
  icon: IconSvgElement
}> = [
  { id: "dashboard", label: "概览", icon: Home01Icon },
  { id: "providers", label: "连接", icon: Link01Icon },
  { id: "usage", label: "用量", icon: ChartHistogramIcon },
  { id: "sessions", label: "会话", icon: Clock01Icon },
  { id: "settings", label: "设置", icon: Settings01Icon },
]

const contextMetadata: Record<
  Exclude<Page, "sessions">,
  { icon: IconSvgElement; action: string }
> = {
  dashboard: { icon: Link01Icon, action: "切换或管理连接" },
  providers: { icon: Link01Icon, action: "切换或管理连接" },
  usage: { icon: FilterIcon, action: "调整用量筛选" },
  settings: { icon: Settings01Icon, action: "选择设置章节" },
}

const settingsSectionLabels: Record<SettingsSection, string> = {
  config: "当前配置",
  diagnostics: "诊断信息",
  app: "启动程序",
  unlock: "模型解锁",
}

const themeOptions = [
  { id: "system", label: "跟随系统", icon: ComputerIcon },
  { id: "light", label: "浅色", icon: Sun01Icon },
  { id: "dark", label: "深色", icon: Moon01Icon },
] as const

type ThemeOptionId = (typeof themeOptions)[number]["id"]

function isThemeOptionId(value: unknown): value is ThemeOptionId {
  return value === "system" || value === "light" || value === "dark"
}

function usesConnectionManager(page: Page): page is "dashboard" | "providers" {
  return page === "dashboard" || page === "providers"
}

function usesSharedConnectionState(page: Page) {
  return usesConnectionManager(page) || page === "usage"
}

export default function App() {
  const mainRef = useRef<HTMLElement>(null)
  const modelSync = useModelSyncState()
  const [page, setPage] = useState<Page>("dashboard")
  const pageRef = useRef<Page>("dashboard")
  const [contextOpen, setContextOpen] = useState(false)
  const [contextMounted, setContextMounted] = useState(false)
  const [refreshRevision, setRefreshRevision] = useState(0)
  const [dashboard, setDashboard] = useState<Dashboard>()
  const [{ connections, selectedConnection }, setConnectionState] = useState<{
    connections?: ProviderOverview
    selectedConnection?: string
  }>({})
  const [usagePeriod, setUsagePeriod] = useState<UsagePeriod>(7)
  const [usageGroupBy, setUsageGroupBy] = useState<UsageGroupBy>("model")
  const [sessionQuery, setSessionQuery] = useState("")
  const [sessionQueryDraft, setSessionQueryDraft] = useState("")
  const [settingsSection, setSettingsSection] =
    useState<SettingsSection>("config")
  const [launching, setLaunching] = useState(false)
  const [stateLoading, setStateLoading] = useState(true)
  const [settingsLoading, setSettingsLoading] = useState(false)
  const [stateError, setStateError] = useState<{
    title: string
    message: string
  }>()
  const [sharedReadGate] = useState(createRequestGate)
  const loadedStateRevision = useRef<number | undefined>(undefined)
  const sharedStateActive = usesSharedConnectionState(page)

  useEffect(() => {
    if (!sharedStateActive) return
    if (loadedStateRevision.current === refreshRevision) return
    const request = sharedReadGate.begin()
    void Promise.allSettled([call("dashboard_get"), call("connections_list")])
      .then(([dashboardResult, connectionsResult]) => {
        if (!sharedReadGate.isCurrent(request)) return
        if (dashboardResult.status === "fulfilled") {
          setDashboard(dashboardResult.value)
        }
        if (connectionsResult.status === "fulfilled") {
          const nextConnections = connectionsResult.value
          const allConnections = [
            ...nextConnections.officialAccounts,
            ...nextConnections.providers,
          ]
          const defaultSelection =
            nextConnections.officialAccounts.find((account) => account.active)
              ?.id ??
            nextConnections.providers.find((provider) => provider.active)?.id ??
            allConnections[0]?.id
          setConnectionState(({ selectedConnection }) => ({
            connections: nextConnections,
            selectedConnection: allConnections.some(
              (item) => item.id === selectedConnection
            )
              ? selectedConnection
              : defaultSelection,
          }))
        }
        if (
          dashboardResult.status === "rejected" ||
          connectionsResult.status === "rejected"
        ) {
          const failure = {
            title:
              dashboardResult.status === "fulfilled"
                ? "连接列表读取失败"
                : connectionsResult.status === "fulfilled"
                  ? "概览读取失败"
                  : "概览和连接列表读取失败",
            message: [dashboardResult, connectionsResult]
              .filter(
                (result): result is PromiseRejectedResult =>
                  result.status === "rejected"
              )
              .map((result) => errorMessage(result.reason))
              .join("；"),
          }
          setStateError(failure)
        } else {
          setStateError(undefined)
          loadedStateRevision.current = refreshRevision
        }
      })
      .finally(() => {
        if (sharedReadGate.isCurrent(request)) setStateLoading(false)
        sharedReadGate.finish(request)
      })
    return () => sharedReadGate.finish(request)
  }, [refreshRevision, sharedReadGate, sharedStateActive])

  const refresh = useCallback(() => {
    sharedReadGate.invalidate()
    if (usesSharedConnectionState(pageRef.current)) {
      setStateLoading(true)
    }
    setRefreshRevision((value) => value + 1)
  }, [sharedReadGate])

  const selectSavedAccounts = useCallback((saved: OfficialAccountView[]) => {
    const first = saved[0]
    if (!first) return
    setConnectionState(({ connections }) => {
      const byId = new Map(
        connections?.officialAccounts.map((account) => [account.id, account])
      )
      const selected = saved.find((account) => !byId.has(account.id)) ?? first
      for (const account of saved) byId.set(account.id, account)
      return {
        connections: {
          providers: connections?.providers ?? [],
          officialAccounts: [...byId.values()],
        },
        selectedConnection: selected.id,
      }
    })
  }, [])

  const selectConnection = useCallback((id: string) => {
    setConnectionState((current) => ({ ...current, selectedConnection: id }))
  }, [])

  const clearModelSync = modelSync.clear
  useEffect(() => {
    if (!isTauri()) return
    let active = true
    const subscription = listen<{ providerId: string; updated: boolean }>(
      "provider-models-refreshed",
      ({ payload }) => {
        if (!active) return
        clearModelSync(payload.providerId)
        if (!payload.updated) return
        loadedStateRevision.current = undefined
        if (usesSharedConnectionState(pageRef.current)) refresh()
      }
    ).catch(() => undefined)
    return () => {
      active = false
      void subscription.then((unsubscribe) => unsubscribe?.())
    }
  }, [refresh, clearModelSync])

  const launch = useCallback(async () => {
    setLaunching(true)
    try {
      const result = await call("dashboard_launch")
      toast.add(launchFeedback(result))
      refresh()
    } catch (reason) {
      toast.add({
        title: "无法启动 Codex",
        description: errorMessage(reason),
        type: "error",
      })
    } finally {
      setLaunching(false)
    }
  }, [refresh])

  const contextLabel = useMemo(() => {
    if (page === "usage")
      return `${periodLabel(usagePeriod)} · ${usageGroupBy === "model" ? "按模型" : "按账号"}`
    if (page === "sessions") return "会话"
    if (page === "settings") {
      return settingsSectionLabels[settingsSection]
    }
    if (page === "providers") {
      const selectedAccount = connections?.officialAccounts.find(
        (account) => account.id === selectedConnection
      )
      const selectedProvider = connections?.providers.find(
        (provider) => provider.id === selectedConnection
      )
      return (
        selectedAccount?.remark ||
        selectedAccount?.name ||
        selectedProvider?.name ||
        "选择连接"
      )
    }
    const activeAccount = connections?.officialAccounts.find(
      (account) => account.active
    )
    return (
      activeAccount?.remark ||
      dashboard?.activeAccount ||
      dashboard?.activeProvider ||
      "选择连接"
    )
  }, [
    connections,
    dashboard,
    page,
    selectedConnection,
    settingsSection,
    usagePeriod,
    usageGroupBy,
  ])

  const context = page === "sessions" ? null : contextMetadata[page]
  const showReadError =
    sharedStateActive &&
    stateError &&
    (page === "dashboard" ? !dashboard : !connections)
  const refreshing =
    (sharedStateActive && stateLoading) ||
    (page === "settings" && settingsLoading)
  const refreshLabel =
    page === "settings" && settingsSection === "unlock"
      ? "刷新状态"
      : "刷新当前页面"

  const sharedProps = useMemo(
    () => ({ refreshRevision, onRefresh: refresh }),
    [refreshRevision, refresh]
  )

  useEffect(() => {
    mainRef.current?.scrollTo({ top: 0 })
  }, [page, sessionQuery, settingsSection])

  return (
    <TooltipProvider>
      <ModelSyncContext.Provider value={modelSync}>
        <div className="grid size-full grid-cols-[52px_minmax(0,1fr)] overflow-hidden bg-background">
          <nav
            aria-label="主导航"
            className="flex min-h-0 flex-col items-center gap-2 border-r border-sidebar-border bg-sidebar px-2 py-2"
          >
            {navigation.map((item) => (
              <NavButton
                key={item.id}
                active={page === item.id}
                icon={item.icon}
                label={item.label}
                onClick={() => {
                  pageRef.current = item.id
                  const nextUsesSharedState = usesSharedConnectionState(item.id)
                  if (!nextUsesSharedState) {
                    setStateLoading(false)
                  } else if (!sharedStateActive) {
                    setStateLoading(
                      loadedStateRevision.current !== refreshRevision
                    )
                  }
                  if (page === "sessions") setSessionQueryDraft(sessionQuery)
                  setPage(item.id)
                  setContextOpen(false)
                }}
              />
            ))}
          </nav>

          <div className="flex min-w-0 flex-col overflow-hidden">
            <header className="flex h-13 shrink-0 items-center gap-2 px-3">
              {context ? (
                <Tooltip>
                  <TooltipTrigger
                    render={
                      <Button
                        variant="outline"
                        size="sm"
                        className="max-w-64 min-w-0"
                        aria-label={`${context.action}：${contextLabel}`}
                        aria-expanded={contextOpen}
                        onClick={() => {
                          setContextMounted(true)
                          setContextOpen(true)
                        }}
                      />
                    }
                  >
                    <HugeiconsIcon
                      icon={context.icon}
                      data-icon="inline-start"
                    />
                    <span className="min-w-0 truncate">{contextLabel}</span>
                    <HugeiconsIcon
                      icon={ArrowDown01Icon}
                      data-icon="inline-end"
                      className="shrink-0"
                    />
                  </TooltipTrigger>
                  <TooltipContent side="bottom">
                    {context.action}
                  </TooltipContent>
                </Tooltip>
              ) : (
                <form
                  role="search"
                  className="w-72 min-w-0"
                  onSubmit={(event) => {
                    event.preventDefault()
                    const nextQuery = sessionQueryDraft.trim()
                    setSessionQueryDraft(nextQuery)
                    setSessionQuery(nextQuery)
                  }}
                >
                  <InputGroup className="h-8">
                    <InputGroupInput
                      type="search"
                      aria-label="搜索会话"
                      value={sessionQueryDraft}
                      placeholder="标题或项目路径"
                      onChange={(event) => {
                        const value = event.target.value
                        setSessionQueryDraft(value)
                        if (!value) setSessionQuery("")
                      }}
                    />
                    <InputGroupAddon align="inline-end">
                      <InputGroupButton type="submit">搜索</InputGroupButton>
                    </InputGroupAddon>
                  </InputGroup>
                </form>
              )}
              <div className="ml-auto flex items-center gap-2">
                <ThemeMenu />
                {sharedStateActive && stateError && !showReadError ? (
                  <Tooltip>
                    <TooltipTrigger
                      render={
                        <Button
                          size="xs"
                          variant="destructive"
                          onClick={refresh}
                          disabled={stateLoading}
                        />
                      }
                    >
                      {stateError.title} · 重试
                    </TooltipTrigger>
                    <TooltipContent>{stateError.message}</TooltipContent>
                  </Tooltip>
                ) : (
                  <Tooltip>
                    <TooltipTrigger
                      render={
                        <Button
                          variant="ghost"
                          size="icon-sm"
                          aria-label={refreshLabel}
                          disabled={refreshing}
                          onClick={() => {
                            if (page === "sessions")
                              setSessionQueryDraft(sessionQuery)
                            refresh()
                          }}
                        />
                      }
                    >
                      {refreshing ? (
                        <Spinner />
                      ) : (
                        <HugeiconsIcon icon={Refresh01Icon} />
                      )}
                    </TooltipTrigger>
                    <TooltipContent side="bottom">
                      {refreshLabel}
                    </TooltipContent>
                  </Tooltip>
                )}
                <Button
                  size="sm"
                  disabled={launching}
                  onClick={() => void launch()}
                >
                  {launching && <Spinner data-icon="inline-start" />}
                  启动 Codex
                </Button>
              </div>
            </header>

            <main
              ref={mainRef}
              className="min-h-0 flex-1 overflow-y-auto overscroll-contain"
            >
              {showReadError && stateError && (
                <div className="px-3 pt-1">
                  <Alert variant="destructive">
                    <HugeiconsIcon icon={InformationCircleIcon} />
                    <AlertTitle>{stateError.title}</AlertTitle>
                    <AlertDescription className="break-words">
                      {stateError.message}
                    </AlertDescription>
                  </Alert>
                </div>
              )}
              <Suspense fallback={<PageLoading />}>
                <ErrorBoundary
                  key={page}
                  label={`页面「${contextLabel}」渲染出错`}
                >
                  {page === "dashboard" && (!stateError || dashboard) && (
                    <DashboardPage
                      dashboard={dashboard}
                      refreshRevision={refreshRevision}
                    />
                  )}
                  {page === "providers" && (!stateError || connections) && (
                    <ProvidersPage
                      {...sharedProps}
                      connections={connections}
                      selectedId={selectedConnection}
                      onAccountsSaved={selectSavedAccounts}
                    />
                  )}
                  {page === "usage" &&
                    (connections ? (
                      <UsagePage
                        {...sharedProps}
                        period={usagePeriod}
                        groupBy={usageGroupBy}
                        providers={connections.providers}
                      />
                    ) : stateError ? null : (
                      <PageLoading />
                    ))}
                  {page === "sessions" && (
                    <SessionsPage
                      {...sharedProps}
                      query={sessionQuery}
                      onViewChange={() => setSessionQueryDraft(sessionQuery)}
                    />
                  )}
                  {page === "settings" && (
                    <SettingsPage
                      {...sharedProps}
                      section={settingsSection}
                      onLoadingChange={setSettingsLoading}
                    />
                  )}
                </ErrorBoundary>
              </Suspense>
            </main>
          </div>
        </div>

        {contextMounted && (
          <Suspense fallback={null}>
            <ErrorBoundary label="上下文面板渲染出错">
              <MemoizedContextSheet
                open={contextOpen}
                onOpenChange={setContextOpen}
                page={page}
                connections={connections}
                selectedConnection={selectedConnection}
                onSelectedConnectionChange={selectConnection}
                usagePeriod={usagePeriod}
                onUsagePeriodChange={setUsagePeriod}
                usageGroupBy={usageGroupBy}
                onUsageGroupByChange={setUsageGroupBy}
                settingsSection={settingsSection}
                onSettingsSectionChange={setSettingsSection}
                onChanged={refresh}
              />
            </ErrorBoundary>
          </Suspense>
        )}
        <Toaster timeout={4500} limit={3} />
      </ModelSyncContext.Provider>
    </TooltipProvider>
  )
}

function PageLoading() {
  return (
    <div
      className="flex h-full min-h-64 items-center justify-center gap-2 text-sm text-muted-foreground"
      role="status"
    >
      <Spinner />
      <span>正在加载页面</span>
      <DelayedReload />
    </div>
  )
}

function NavButton({
  active,
  icon,
  label,
  onClick,
}: {
  active: boolean
  icon: IconSvgElement
  label: string
  onClick: () => void
}) {
  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <Button
            variant={active ? "default" : "ghost"}
            size="icon-sm"
            aria-current={active ? "page" : undefined}
            aria-label={label}
            className="shrink-0"
            onClick={onClick}
          />
        }
      >
        <HugeiconsIcon icon={icon} />
      </TooltipTrigger>
      <TooltipContent side="right">{label}</TooltipContent>
    </Tooltip>
  )
}

function ThemeMenu() {
  const { theme, setTheme } = useTheme()
  const mounted = typeof window !== "undefined"

  const selectedTheme: ThemeOptionId =
    mounted && isThemeOptionId(theme) ? theme : "system"
  const currentTheme =
    themeOptions.find((option) => option.id === selectedTheme) ??
    themeOptions[0]
  const currentLabel = mounted ? currentTheme.label : "跟随系统"
  const currentIcon = mounted ? currentTheme.icon : ComputerIcon

  return (
    <DropdownMenu>
      <Tooltip>
        <TooltipTrigger
          render={
            <DropdownMenuTrigger
              render={
                <Button
                  variant="ghost"
                  size="icon-sm"
                  aria-label={`界面主题：${currentLabel}`}
                />
              }
            />
          }
        >
          <HugeiconsIcon icon={currentIcon} />
        </TooltipTrigger>
        <TooltipContent side="bottom">界面主题：{currentLabel}</TooltipContent>
      </Tooltip>
      <DropdownMenuContent align="end" className="w-40">
        <DropdownMenuRadioGroup
          aria-label="界面主题"
          value={selectedTheme}
          onValueChange={(value) => {
            if (isThemeOptionId(value)) setTheme(value)
          }}
        >
          {themeOptions.map((option) => (
            <DropdownMenuRadioItem
              key={option.id}
              value={option.id}
              closeOnClick
            >
              <HugeiconsIcon icon={option.icon} />
              <span>{option.label}</span>
            </DropdownMenuRadioItem>
          ))}
        </DropdownMenuRadioGroup>
      </DropdownMenuContent>
    </DropdownMenu>
  )
}

function ContextSheet({
  open,
  onOpenChange,
  page,
  connections,
  selectedConnection,
  onSelectedConnectionChange,
  usagePeriod,
  onUsagePeriodChange,
  usageGroupBy,
  onUsageGroupByChange,
  settingsSection,
  onSettingsSectionChange,
  onChanged,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  page: Page
  connections?: ProviderOverview
  selectedConnection?: string
  onSelectedConnectionChange: (id: string) => void
  usagePeriod: UsagePeriod
  onUsagePeriodChange: (period: UsagePeriod) => void
  usageGroupBy: UsageGroupBy
  onUsageGroupByChange: (groupBy: UsageGroupBy) => void
  settingsSection: SettingsSection
  onSettingsSectionChange: (section: SettingsSection) => void
  onChanged: () => void
}) {
  if (page === "sessions") return null

  if (usesConnectionManager(page)) {
    return (
      <ConnectionManagerSheet
        open={open}
        onOpenChange={onOpenChange}
        page={page}
        connections={connections}
        selectedId={selectedConnection}
        onSelectedIdChange={onSelectedConnectionChange}
        onChanged={onChanged}
      />
    )
  }

  return (
    <Sheet open={open} onOpenChange={onOpenChange}>
      <SheetContent
        side="left"
        className={page === "usage" ? "data-[side=left]:w-84" : undefined}
      >
        <SheetHeader>
          <SheetTitle id="context-sheet-title">
            {page === "usage" ? "用量筛选" : "设置章节"}
          </SheetTitle>
        </SheetHeader>

        <SheetBody className="gap-3">
          {page === "usage" && (
            <FieldGroup>
              <UsagePeriodField
                period={usagePeriod}
                onChange={onUsagePeriodChange}
                onApply={() => onOpenChange(false)}
              />
              <Field>
                <FieldLabel id="usage-group-label">汇总方式</FieldLabel>
                <ToggleGroup
                  aria-labelledby="usage-group-label"
                  variant="outline"
                  spacing={0}
                  value={[usageGroupBy]}
                  onValueChange={(value) => {
                    if (value[0]) onUsageGroupByChange(value[0] as UsageGroupBy)
                  }}
                >
                  <ToggleGroupItem value="model">按模型</ToggleGroupItem>
                  <ToggleGroupItem value="account">按账号</ToggleGroupItem>
                </ToggleGroup>
              </Field>
            </FieldGroup>
          )}

          {page === "settings" && (
            <ToggleGroup
              aria-labelledby="context-sheet-title"
              orientation="vertical"
              className="w-full"
              value={[settingsSection]}
              onValueChange={(value) => {
                if (!value[0]) return
                onSettingsSectionChange(value[0] as SettingsSection)
                onOpenChange(false)
              }}
            >
              {(
                Object.entries(settingsSectionLabels) as Array<
                  [SettingsSection, string]
                >
              ).map(([value, label]) => (
                <ToggleGroupItem
                  className="justify-start px-3"
                  key={value}
                  value={value}
                >
                  {label}
                </ToggleGroupItem>
              ))}
            </ToggleGroup>
          )}
        </SheetBody>
      </SheetContent>
    </Sheet>
  )
}

const MemoizedContextSheet = memo(ContextSheet)
