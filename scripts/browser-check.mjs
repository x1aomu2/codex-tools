import assert from "node:assert/strict"
import { readFile } from "node:fs/promises"
import { button, check, shown, withBrowser } from "./browser-fixture.mjs"
import { navigate, pages, ready, smoke } from "./browser-pages.mjs"

const cases = JSON.parse(
  await readFile(new URL("./fixtures/ipc.json", import.meta.url), "utf8")
)
const hidden = (loc) => loc.waitFor({ state: "hidden" })
const exact = (p, value) => p.getByText(value, { exact: true })
const count = (p, key) =>
  p.evaluate((cmd) => window.calls.filter((call) => call === cmd).length, key)

async function confirmations(p) {
  await pages(p, "dark")
  await navigate(p, "会话")
  const remove = button(p, /删除：重构账号/).first()
  await remove.click()
  const alert = p.getByRole("alertdialog")
  await shown(alert)
  await shown(alert.getByText(/删除“重构账号切换流程”后无法恢复/))
  await button(p, "永久删除").click({ trial: true })
  assert.equal(await alert.getByRole("list").count(), 0)
  assert.equal(await alert.getByText(/派生会话/).count(), 0)
  await p.waitForFunction(() => document.activeElement?.textContent === "取消")
  await check(p, "delete")
  await p.keyboard.press("Tab")
  assert(await alert.evaluate((el) => el.contains(document.activeElement)))
  await p.keyboard.press("Escape")
  await hidden(alert)
  assert.equal(await count(p, "sessions_mutate"), 0)
  await button(p, "修复 6 条").click()
  await shown(alert.getByText(/6 条会话.*OpenAI/))
  await check(p, "repair")
  await button(p, "取消").click()
  await hidden(alert)
  assert.equal(await count(p, "sessions_repair"), 0)
  await navigate(p, "连接")
  await button(p, "添加 API 服务").click()
  const dialog = p.getByRole("dialog")
  await shown(dialog)
  await p.waitForFunction(() =>
    document.querySelector('[role="dialog"]')?.contains(document.activeElement)
  )
  await check(p, "api")
  await p.keyboard.press("Escape")
  await hidden(dialog)
  await button(p, "OpenAI 授权").click()
  await shown(button(p, "获取授权码"))
  await check(p, "login")
  await p.keyboard.press("Escape")
  await hidden(dialog)
  assert.equal(await count(p, "connections_login_start"), 0)
}

function partialSetup() {
  window.submissions = []
  window.intercept = async (cmd, args, fn) => {
    if (cmd !== "connections_import_cookie") return fn(cmd, args)
    const rows = JSON.parse(args.content)
    window.submissions.push({
      count: rows.length,
      id: rows[0].account_id ?? rows[0].accountId,
      offset: args.nameOffset ?? 0,
    })
    if (window.submissions.length === 1) {
      await new Promise((resolve) => {
        window.releaseImport = resolve
      })
      const saved = await fn(cmd, {
        ...args,
        content: JSON.stringify([rows[0]]),
      })
      const partial = { message: "第 2 项需要重试", retryFrom: 1 }
      window.partialKeys = Object.keys(partial).sort()
      return { ...saved, partial }
    }
    return fn(cmd, args)
  }
}
async function partial(p) {
  await navigate(p, "连接")
  await shown(exact(p, "还没有连接"))
  await check(p, "empty")
  await button(p, "导入 Cookie").click()
  const text = p.locator("textarea")
  await shown(text)
  const submit = button(p, "导入 Cookie 数据")
  assert(await submit.isDisabled())
  await p.getByLabel("显示名称（可选）").fill("批量测试")
  await text.fill(cases.imports.find((row) => row.id === "batch").input.content)
  await submit.click()
  await p.waitForFunction(() => !!window.releaseImport)
  const busy = button(p, /正在验证并导入/)
  assert(await busy.isDisabled())
  await busy.evaluate((b) => b.click())
  await p.evaluate(() => window.releaseImport())
  const error = exact(p, "第 2 项需要重试")
  await shown(error)
  assert.equal(await error.count(), 1)
  assert.deepEqual(
    await p.evaluate(() => window.partialKeys),
    cases.partialKeys
  )
  const remaining = JSON.parse(await text.inputValue())
  assert.equal(remaining.length, 1)
  assert.equal(remaining[0].accountId, "demo-b")
  await check(p, "partial")
  await submit.click()
  await hidden(text)
  await hidden(error)
  assert.deepEqual(await p.evaluate(() => window.submissions), [
    { count: 2, id: "demo-a", offset: 0 },
    { count: 1, id: "demo-b", offset: 1 },
  ])
  await shown(button(p, /切换或管理连接：批量测试 #2/))
  await check(p, "imported")
}

function raceSetup() {
  let dashboards = 0,
    diagnoses = 0
  window.intercept = async (cmd, args, fn) => {
    if (cmd === "dashboard_get" && ++dashboards === 1) {
      await new Promise((resolve) => {
        window.releaseOld = resolve
      })
      throw new Error("过期请求")
    }
    if (cmd === "settings_model_unlock_status") {
      if (++diagnoses === 1) throw new Error("诊断连接中断")
      await new Promise((resolve) => {
        window.retry = resolve
      })
    }
    const value = await fn(cmd, args)
    if (cmd === "sessions_list")
      value.items[0].title = "长会话" + "x".repeat(190)
    return value
  }
}
async function recovery(p) {
  await p.waitForFunction(() => !!window.releaseOld)
  await navigate(p, "会话")
  await shown(button(p, /删除：长会话/))
  await check(p, "long")
  await navigate(p, "概览")
  await ready(p)
  assert.equal(await count(p, "dashboard_get"), 2)
  await p.evaluate(async () => {
    window.releaseOld()
    await new Promise((resolve) =>
      requestAnimationFrame(() => requestAnimationFrame(resolve))
    )
  })
  assert.equal(await p.getByText(/过期请求/).count(), 0)
  await navigate(p, "设置")
  await shown(exact(p, "配置有效"))
  await button(p, /选择设置章节/).click()
  await button(p, "模型解锁").click()
  const error = exact(p, "诊断连接中断")
  await shown(error)
  assert.equal(await error.count(), 1)
  await check(p, "error")
  await button(p, "重试").click()
  await p.waitForFunction(() => !!window.retry)
  await shown(p.locator('[role="status"][aria-busy="true"]'))
  assert.equal(await button(p, "重试").count(), 0)
  await hidden(error)
  await p.evaluate(() => window.retry())
  await hidden(p.locator('[role="status"][aria-busy="true"]'))
  assert.equal(await count(p, "settings_model_unlock_status"), 2)
  await shown(exact(p, "无需解锁"))
  await check(p, "recovered")
  await navigate(p, "概览")
  await ready(p)
  assert.equal(await p.getByText(/过期请求/).count(), 0)
  // Retrying settings increments the shared refresh revision exactly once.
  await p.waitForFunction(
    () => window.calls.filter((c) => c === "dashboard_get").length === 3
  )
  assert.equal(await count(p, "dashboard_get"), 3)
}
function reviewSetup() {
  let pending
  window.intercept = async (cmd, args, fn) => {
    if (cmd === "connections_open_login_page") throw Error("无法自动打开")
    if (cmd === "sessions_mutate") {
      pending = args.threadId
      return { pending: true, message: "同步中断，请核对操作结果。" }
    }
    if (cmd === "sessions_sync_status" && pending) {
      if (args.threadIds.length === 1 && args.threadIds[0] === pending)
        pending = undefined
      return {
        ...(await fn(cmd, args)),
        pendingThreadIds: pending ? [pending] : [],
      }
    }
    if (cmd === "usage_list_pricing_rules")
      return [
        {
          id: "rule-review",
          version: 1,
          active: true,
          scopeKind: "global_model",
          providerId: null,
          accountId: null,
          modelPattern: "deepseek-v4-pro",
          matchKind: "exact",
          billingMode: "token",
          inputUsdPerMillion: "1.50",
          cachedReadUsdPerMillion: "0.2",
          cacheWriteUsdPerMillion: "0.5",
          outputUsdPerMillion: "6",
          cacheWriteIncludedInInput: true,
          createdAtMs: 1,
          effectiveFromMs: 1735689600000,
          updatedAtMs: 1,
        },
      ]
    return fn(cmd, args)
  }
}

async function reviewUI(p, theme) {
  await ready(p, theme)
  const dialog = p.getByRole("dialog")
  const alert = p.getByRole("alertdialog")
  const capture = (stage) => check(p, theme + "-" + stage)
  async function close(parent) {
    await p.keyboard.press("Escape")
    await hidden(parent)
  }
  await navigate(p, "连接")
  await button(p, /打开重置卡列表/).click()
  await shown(dialog.getByText(/仅显示部分卡片/))
  await shown(dialog.getByText("额度重置卡", { exact: true }))
  assert.equal(await exact(p, "已过期").count(), 0)
  await capture("credits")
  await close(dialog)
  await button(p, "OpenAI 授权").click()
  await button(p, "获取授权码").click()
  await button(p, "前往 OpenAI 输入授权码").click()
  await shown(dialog.getByText(/无法打开网页/))
  await capture("device")
  await close(dialog)
  await button(p, /切换或管理连接：主力账号/).click()
  await button(p, "删除账号：主力账号").click()
  await shown(alert.getByText(/先切换至.*个人账号/))
  await shown(alert.getByRole("list", { name: "将删除的连接" }))
  await capture("connection-delete")
  await close(alert)
  await button(dialog, "关闭").click()
  await hidden(dialog)
  assert.equal(await count(p, "connections_delete_accounts"), 0)
  await navigate(p, "用量")
  await p.getByRole("tab", { name: "缓存", exact: true }).click()
  await shown(exact(p, "命中率").filter({ visible: true }).first())
  await capture("cache")
  await p.getByRole("tab", { name: "价格规则" }).click()
  await button(p, "添加规则").click()
  await p.locator("#price-source").click()
  await p.getByRole("option", { name: /所有第三方 API/ }).click()
  await p.locator("#price-model").fill("deepseek-v4-pro")
  await p.keyboard.press("Tab")
  await shown(button(p, "更新并重算"))
  await exact(p, "新价格").scrollIntoViewIfNeeded()
  await capture("price-update")
  await close(dialog)
  assert.equal(await count(p, "usage_save_pricing_rule"), 0)
  await navigate(p, "设置")
  await button(p, "恢复 OpenAI 官方").click()
  await shown(button(p, "确认恢复"))
  await capture("official")
  await close(dialog)
  await button(p, /选择设置章节/).click()
  await button(p, "诊断信息").click()
  await exact(p, "查看脱敏范围").click()
  await shown(p.getByText(/分享前请核对文件路径/))
  await capture("diagnostics")
  await navigate(p, "会话")
  await button(p, /归档：重构账号/)
    .first()
    .click()
  await shown(button(p, "重新核对"))
  await capture("pending")
  await button(p, "重新核对").click()
  await hidden(button(p, "重新核对"))
  assert.equal(await count(p, "sessions_mutate"), 1)
}

const mode = process.argv[2] ?? "all"
if (mode === "all" || mode === "smoke") await smoke()
if (mode === "all" || mode === "ui")
  await withBrowser(async (open) => {
    await open({ theme: "dark" }, confirmations)
    await open({ empty: true, setup: partialSetup }, partial)
    await open({ width: 980, height: 700, setup: raceSetup }, recovery)
    await open({ setup: reviewSetup }, (p) => reviewUI(p, "light"))
    await open(
      { theme: "dark", width: 980, height: 700, setup: reviewSetup },
      (p) => reviewUI(p, "dark")
    )
    console.log(
      "Keyboard, confirmations, partial import, stale replies and retry passed"
    )
  })
assert(["all", "smoke", "ui"].includes(mode))
