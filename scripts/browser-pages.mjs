import assert from "node:assert/strict"
import { button, check, shown, withBrowser } from "./browser-fixture.mjs"

export async function ready(page, theme = "light") {
  await shown(button(page, /切换或管理连接：主力账号/))
  assert.equal(await page.title(), "Codex Tools")
  assert.equal(await page.locator("#root[data-startup-pending]").count(), 0)
  assert.equal(await page.locator("html." + theme).count(), 1)
  const calls = await page.evaluate(() => window.calls)
  for (const cmd of ["dashboard_get", "connections_list"])
    assert(calls.includes(cmd), "Production must use IPC even with ?mock")
  return page.evaluate(() => Math.round(performance.now()))
}

export async function navigate(page, name) {
  const control = button(page, name)
  await control.click()
  assert.equal(await control.getAttribute("aria-current"), "page")
}

export async function pages(p, theme) {
  const startup = await ready(p, theme)
  await check(p, theme + "-home")
  await navigate(p, "连接")
  await shown(button(p, "添加 API 服务"))
  await check(p, theme + "-connections")
  await navigate(p, "用量")
  await shown(button(p, /deepseek-v4-pro/))
  await check(p, theme + "-usage")
  await navigate(p, "会话")
  await shown(button(p, /修复 \d+ 条/))
  await shown(button(p, /删除：重构账号/).first())
  await check(p, theme + "-sessions")
  await navigate(p, "设置")
  await shown(button(p, /选择设置章节/))
  await shown(p.getByText("配置有效", { exact: true }))
  await check(p, theme + "-settings")
  console.log(`dist: ${theme} ready in ${startup} ms, 5 pages passed`)
}
export async function smoke() {
  await withBrowser(async (open) => {
    await open({}, (p) => pages(p, "light"))
    await open({ failEntry: true }, async (p) => {
      await shown(p.getByRole("alert"))
      await button(p, "重新加载").click()
      await ready(p)
      console.log("Startup failure and reload passed")
    })
  })
}
