import { join } from "node:path"
import { readFile, readdir } from "node:fs/promises"
import { gzipSync } from "node:zlib"
import assert from "node:assert/strict"
import { ready } from "./browser-pages.mjs"
import { withBrowser } from "./browser-fixture.mjs"
import { backend, root, command, isolated, testBinary } from "./test-env.mjs"

function budget(name, actual, limit, unit) {
  console.log(`${name}: ${actual} ${unit} (limit ${limit})`)
  assert(
    Number.isFinite(actual) && actual > 0 && actual <= limit,
    `${name} outside the performance budget`
  )
}

const assets = join(root, "dist")
let bytes = 0
for (const file of await readdir(assets, { recursive: true })) {
  if (/\.(?:css|[cm]?js)$/.test(file))
    bytes += gzipSync(await readFile(join(assets, file))).length
}
budget("All JS and CSS gzip", Math.ceil(bytes / 1024), 512, "KiB")
const timings = [],
  heap = []
await withBrowser(async (open) => {
  for (let sample = 0; sample < 3; sample++) {
    await open({}, async (page) => {
      timings.push(await ready(page))
      const cdp = await page.context().newCDPSession(page)
      const info = await cdp.send("Runtime.getHeapUsage")
      heap.push(Math.ceil(info.usedSize / 1024 / 1024))
    })
  }
})
budget("Median ready time", timings.sort((a, b) => a - b)[1], 5000, "ms")
budget("Largest ready JS heap", Math.max(...heap), 64, "MiB")

const exe = await testBinary()
await isolated(async (env) => {
  const workload = "provider_sync::tests::measure_synthetic_provider_repair"
  const run = (mode) =>
    command(exe, ["--exact", workload, "--ignored", "--nocapture"], {
      cwd: backend,
      capture: true,
      env: {
        ...env,
        CODEX_TOOLS_PROVIDER_REPAIR_SCENARIO: "bounded",
        CODEX_TOOLS_PROVIDER_REPAIR_MODE: mode,
        CODEX_TOOLS_PROVIDER_REPAIR_HOME: join(env.TEMP, "synthetic"),
      },
    })
  assert.match(await run("setup"), /prepared scenario=bounded files=8 /)
  const output = await run("run")
  assert.match(output, /1 passed; 0 failed/)
  budget(
    "32 MiB synthetic repair",
    Number(output.match(/wall_elapsed_ms=(\d+)/)?.[1]),
    30000,
    "ms"
  )
})
