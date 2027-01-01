import { execFileSync } from "node:child_process"
import { writeFile, access, mkdir } from "node:fs/promises"
import { join } from "node:path"
import { expect, it } from "vitest"
import { isolated } from "./test-env.mjs"
import { checkFiles } from "./check-files.mjs"

// Windows spawns several Git processes per scenario. Bound this integration test
// separately so default concurrent unit-test load cannot exhaust its 5s budget.
it("rejects untracked, intent-only and partially staged source without touching the checkout", async () => {
  // Nested git must not inherit the caller's index or repository.
  await isolated(async (env) => {
    for (const key of Object.keys(env))
      if (key.startsWith("GIT_")) delete env[key]

    const cwd = env.TEMP
    const git = (...args) =>
      execFileSync("git", args, { cwd, env, stdio: "pipe" })
    git("init", "-q")
    git("config", "core.autocrlf", "false")
    await mkdir(join(cwd, "src"))
    const file = join(cwd, "src", "unit.test.ts")
    await writeFile(file, "export const n=1\n")
    expect(() => checkFiles(cwd, true, env)).toThrow("unit.test.ts")
    git("add", "-N", "src")
    expect(() => checkFiles(cwd, false, env)).toThrow("unit.test.ts")
    git("add", "src")
    checkFiles(cwd, true, env)
    await writeFile(join(cwd, "README.md"), "test\n")
    expect(() => checkFiles(cwd, true, env)).toThrow("README.md")
    git("add", "README.md")
    await writeFile(file, "export const n=2\n")
    expect(() => checkFiles(cwd, true, env)).toThrow("unit.test.ts")
  })
}, 20_000)

it("isolates concurrent workers and fails before sweeping residue", async () => {
  const roots = new Set()
  await Promise.all(
    [1, 2].map(() =>
      isolated(async (env) => {
        expect(env.CODEX_SQLITE_HOME).toBeUndefined()
        expect(env.OPENAI_API_KEY).toBeUndefined()
        expect(env.CODEX_HOME).toBe(join(env.CODEXTOOLS_TEST_ROOT, "home"))
        expect(env.CODEX_TOOLS_DATA_DIR).toBe(
          join(env.CODEXTOOLS_TEST_ROOT, "data")
        )
        expect(env.TEMP).toBe(env.TMPDIR)
        roots.add(env.CODEXTOOLS_TEST_ROOT)
      })
    )
  )
  expect(roots.size).toBe(2)
  for (const path of roots)
    await expect(access(path)).rejects.toMatchObject({ code: "ENOENT" })
  await expect(
    isolated((env) => writeFile(join(env.TEMP, "failed.tmp"), "synthetic"))
  ).rejects.toThrow(/Unclean temporary files/)
  const failed = isolated(async (env) => {
    await writeFile(join(env.CODEX_HOME, "unexpected"), "synthetic")
    throw new Error("test failed")
  })
  await expect(failed).rejects.toMatchObject({
    errors: [
      expect.objectContaining({ message: "test failed" }),
      expect.objectContaining({
        message: expect.stringContaining("Unexpected account write"),
      }),
    ],
  })
})
