import { readFile, readdir } from "node:fs/promises"
import { join } from "node:path"
import { build } from "vite"
import { chromium } from "playwright"
import assert from "node:assert/strict"
import { root } from "./test-env.mjs"

const origin = "http://127.0.0.1:1420"
const dist = join(root, "dist")
const files = new Map()
const index = await readFile(join(dist, "index.html"), "utf8")
assert(index.includes('src="/startup.js"'), "Missing startup recovery")
const entry = index.match(/<script type="module"[^>]*src="([^"]+)"/)?.[1]
assert(entry?.startsWith("/assets/"), "Run bun run build first")
for (const filename of await readdir(dist, {
  recursive: true,
  withFileTypes: true,
})) {
  if (!filename.isFile()) continue
  const path = join(filename.parentPath, filename.name)
  const key = path.slice(dist.length).replaceAll("\\", "/")
  assert(!key.includes("ipc-mock"), "Development mock packaged into dist")
  files.set(key, path)
}

// Compile the existing development backend in memory and inject it ONLY at
// Tauri's invoke boundary. The app entry and all its chunks come from dist.
const result = await build({
  configFile: false,
  logLevel: "error",
  publicDir: false,
  resolve: { alias: { "@": join(root, "src") } },
  build: {
    target: "es2022",
    write: false,
    lib: {
      entry: join(root, "src/lib/ipc-mock.ts"),
      name: "Fixture",
      formats: ["iife"],
    },
  },
})
const shim = result[0].output[0].code
const types = {
  js: "text/javascript",
  css: "text/css",
  html: "text/html",
  woff2: "font/woff2",
  ico: "image/x-icon",
  svg: "image/svg+xml",
}

export const button = (p, name) =>
  p.getByRole("button", { name, exact: typeof name === "string" })
export const shown = (loc) => loc.waitFor({ state: "visible" })
export const check = async (p, stage) => {
  await p.evaluate(() => document.fonts.ready)
  const problems = await p.evaluate(() => {
    const found = new Set()
    if (document.documentElement.scrollWidth > innerWidth + 1)
      found.add("document overflows")
    // Examine resolved CSS values, including variables and generated content.
    for (const el of document.querySelectorAll("body,body *")) {
      if (!el.getClientRects().length) continue
      const name = el.tagName
      for (const pseudo of [null, "::before", "::after"]) {
        const css = getComputedStyle(el, pseudo)
        if (pseudo && css.content === "none") continue
        const paint = [
          css.backgroundImage,
          css.maskImage,
          css.borderImageSource,
          css.listStyleImage,
          css.content,
        ]
        if (
          paint.some((value) =>
            /(?:linear|conic|radial)-gradient\s*\(/i.test(value)
          )
        )
          found.add(name + " gradient")
      }
      if (
        el.matches("button, [role=button]") &&
        !el.innerText?.trim() &&
        !el.getAttribute("aria-label") &&
        !el.getAttribute("aria-labelledby") &&
        !el.title
      )
        found.add(name + " unnamed button")
      if (
        el.matches("main,header,nav,[role=dialog],[role=alertdialog]") &&
        (el.scrollWidth > el.clientWidth + 2 ||
          el.getBoundingClientRect().right > innerWidth + 2)
      )
        found.add(name + " clipped")
    }
    for (const el of document.querySelectorAll("svg *"))
      if (/^(?:linear|radial)gradient$/i.test(el.localName))
        found.add("SVG gradient")
    if (window.canvasPaint) found.add("Canvas gradient")
    return [...found]
  })
  assert.deepEqual(problems, [], stage + " " + problems.join(","))
  if (process.env.CT_SCREENSHOTS)
    await p.screenshot({
      path: join(process.env.CT_SCREENSHOTS, stage + ".png"),
      animations: "disabled",
    })
}

export async function withBrowser(run) {
  const browser = await chromium.launch({ headless: true })
  try {
    await run(
      async (
        {
          theme = "light",
          width = 720,
          height = 520,
          empty = false,
          failEntry = false,
          setup,
        } = {},
        test
      ) => {
        const page = await browser.newPage({
          viewport: { width, height },
          colorScheme: theme,
          reducedMotion: "reduce",
          serviceWorkers: "block",
        })
        page.setDefaultTimeout(10000)
        const errors = []
        page.on("pageerror", (e) => errors.push(e.message))
        page.on("console", (message) => {
          if (
            message.type() === "error" &&
            !message.text().includes("net::ERR_FAILED")
          )
            errors.push(message.text().slice(0, 140))
        })
        await page.route("**/*", async (route) => {
          const url = new URL(route.request().url())
          const key = url.pathname === "/" ? "/index.html" : url.pathname
          if (url.origin !== origin || !files.has(key)) {
            errors.push("Unexpected request " + key)
            return route.abort()
          }
          if (failEntry && key === entry) {
            failEntry = false
            return route.abort()
          }
          return route.fulfill({
            path: files.get(key),
            contentType: types[key.split(".").at(-1)],
          })
        })
        // One script keeps initialization order deterministic across reloads.
        await page.addInitScript({
          content:
            shim +
            "\n;(" +
            install.toString() +
            ")();\n" +
            (setup ? "(" + setup.toString() + ")();" : ""),
        })
        try {
          await page.goto(
            origin + "/?mock" + (empty ? "&empty-connections" : "")
          )
          await test(page)
          assert.deepEqual(errors, [], "Browser errors: " + errors.join(", "))
        } catch (error) {
          console.error(
            "Visible controls:",
            await page
              .getByRole("button")
              .evaluateAll((nodes) =>
                nodes
                  .map((n) => n.getAttribute("aria-label") || n.innerText)
                  .slice(0, 30)
              )
          )
          throw error
        } finally {
          await page.context().close()
        }
      }
    )
  } finally {
    await browser.close()
  }
}

function install() {
  window.calls = []
  for (const key of Object.getOwnPropertyNames(
    CanvasRenderingContext2D.prototype
  ).filter((k) => /^create.*Gradient$/.test(k))) {
    const original = CanvasRenderingContext2D.prototype[key]
    CanvasRenderingContext2D.prototype[key] = function (...args) {
      window.canvasPaint = true
      return original.apply(this, args)
    }
  }
  window.__TAURI_INTERNALS__ = {
    invoke: async (cmd, args) => {
      window.calls.push(cmd)
      const fn = Fixture.mockCall
      return window.intercept ? window.intercept(cmd, args, fn) : fn(cmd, args)
    },
  }
}
