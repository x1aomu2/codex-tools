import { spawn } from "node:child_process"
import { mkdtemp, mkdir, rm, readdir, realpath } from "node:fs/promises"
import { tmpdir } from "node:os"
import { dirname, join, resolve } from "node:path"
import { fileURLToPath } from "node:url"
import assert from "node:assert/strict"

export const root = resolve(dirname(fileURLToPath(import.meta.url)), "..")
export const backend = join(root, "src-tauri")
export const cargoArgs = [
  "--locked",
  "--manifest-path",
  join(backend, "Cargo.toml"),
]
export const vitest = join(root, "node_modules", "vitest", "vitest.mjs")

// Keep toolchain settings (notably CARGO_HOME and the compiler cache). All
// application data and temporary writes belong to one disposable process.
export async function isolated(run) {
  const directory = await mkdtemp(join(await realpath(tmpdir()), "ct-"))
  try {
    const env = { ...process.env }
    for (const key of Object.keys(env)) {
      if (
        /^(?:CODEX(?:_|$)|OPENAI_|CHATGPT_|RUST_TEST_THREADS$|VITEST_MAX_WORKERS$|GIT_(?:DIR|WORK_TREE|INDEX_FILE)$)/i.test(
          key
        )
      )
        delete env[key]
    }
    const temp = join(directory, "tmp")
    const home = join(directory, "home")
    const data = join(directory, "data")
    await Promise.all([temp, home, data].map((dir) => mkdir(dir)))
    Object.assign(env, {
      TMPDIR: temp,
      TMP: temp,
      TEMP: temp,
      CODEX_HOME: home,
      CODEX_TOOLS_DATA_DIR: data,
      CODEXTOOLS_TEST_ROOT: directory,
    })
    const errors = []
    let result
    try {
      result = await run(env)
    } catch (error) {
      errors.push(error)
    }
    for (const dir of [home, data, temp]) {
      try {
        const entries = await readdir(dir, { recursive: true })
        if (dir !== temp)
          assert.deepEqual(
            entries,
            [],
            dir === home ? "Unexpected account write" : "Unexpected data write"
          )
        else {
          const residue = entries.filter((path) =>
            /(?:^|[\\/])(?:codex-tools-session-repair-|\.codex-tools-.*stage|\.tmp)|\.tmp$|\.pending(?:[.-]|$)/i.test(
              path
            )
          )
          assert.deepEqual(
            residue,
            [],
            "Unclean temporary files before runner cleanup"
          )
        }
      } catch (error) {
        errors.push(error)
      }
    }
    if (errors.length === 1) throw errors[0]
    if (errors.length)
      throw new AggregateError(errors, "Test or isolation checks failed")
    return result
  } finally {
    await rm(directory, {
      recursive: true,
      force: true,
      maxRetries: 5,
      retryDelay: 100,
    })
  }
}

export function command(
  program,
  args,
  { cwd = root, env = process.env, capture = false } = {}
) {
  return new Promise((ok, fail) => {
    const child = spawn(program, args, {
      cwd,
      env,
      stdio: capture ? ["ignore", "pipe", "pipe"] : "inherit",
      windowsHide: true,
    })
    let out = "",
      err = ""
    if (capture) {
      child.stdout.setEncoding("utf8").on("data", (data) => {
        out += data
      })
      child.stderr.setEncoding("utf8").on("data", (data) => {
        err += data
      })
    }
    child.on("error", fail)
    child.on("close", (code, signal) => {
      if (code === 0) ok(out)
      else
        fail(
          new Error(
            `${program} failed (${signal ?? code})\n${out.slice(-3800)}${err.slice(-1600)}`
          )
        )
    })
  })
}

export async function testBinary() {
  const output = await isolated((env) =>
    command(
      "cargo",
      [
        "test",
        ...cargoArgs,
        "--lib",
        "--no-run",
        "--message-format=json-render-diagnostics",
      ],
      { env, capture: true }
    )
  )
  const executables = output
    .trim()
    .split(/\r?\n/)
    .map((line) => JSON.parse(line))
    .filter(
      (message) =>
        message.target?.name === "codex_tools_lib" &&
        message.profile?.test &&
        message.executable
    )
  assert.equal(
    executables.length,
    1,
    "Expected exactly one Rust library test executable"
  )
  return executables[0].executable
}
