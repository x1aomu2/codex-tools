import { availableParallelism } from "node:os"
import { access } from "node:fs/promises"
import { join } from "node:path"
import assert from "node:assert/strict"
import { parseArgs } from "node:util"
import {
  backend,
  cargoArgs,
  root,
  command,
  isolated,
  testBinary,
  vitest,
} from "./test-env.mjs"

const filters = [
  "storage::tests::windows_publication_",
  "provider_sync::tests::migration_postcondition_failures_roll_back_all_mutations",
  "provider_sync::tests::inherited_migration_pipes_do_not_hold_readers_after_cli_exit",
  "provider_sync::tests::manual_repair",
  "provider_sync::tests::windows_cleanup",
  "provider_sync::tests::rollback_preserves_appends",
  "provider_sync::tests::provider_database_commit_failure",
  "provider_sync::tests::migration_cli_start_failure",
  "provider_sync::tests::migration_non_migrated",
  "provider_sync::tests::database_row_count",
  "commands::sessions::tests::repair_guard_rechecks",
  "provider_sync::tests::migration_command_deduplicates_logical_thread_requests",
  "provider_sync::tests::repair_reads_complete_large_metadata_before_deciding_scope",
  "commands::sessions::tests::ipc_delete",
  "commands::official_accounts::tests::reset_preflight",
  "auth_center::tests::classifies_device_poll_states",
  "commands::official_accounts::tests::ipc_import",
  "commands::official_accounts::tests::ipc_delete",
  "local_usage::tests::combined_quota_refresh_keeps_the_refresh_lock_until_estimation_reads",
  "local_usage::tests::pricing_rule_rejects_stale",
  "model_unlock::tests::model_state_never_claims_success",
].filter((name) => process.platform === "win32" || !name.includes("::windows_"))
const uiFiles = [
  "src/App.test.tsx",
  "src/features/providers/providers-page.test.tsx",
  "src/features/providers/connection-utils.test.ts",
  "src/features/providers/connection-item.test.tsx",
  "src/features/sessions/sessions-page.test.tsx",
  "src/features/settings/model-unlock-retry.test.tsx",
  "src/features/settings/settings-page.test.tsx",
  "src/features/usage/pricing-editor-dialog.test.tsx",
  "src/features/usage/usage-page.test.tsx",
  "src/lib/startup.test.ts",
  "src/lib/ipc-behavior.test.ts",
]

function frontend(args) {
  return isolated((env) =>
    command(process.execPath, [vitest, "run", ...args], { env })
  )
}

function positive(value, max) {
  const n = Number(value)
  assert(
    Number.isInteger(n) && n >= 1 && n <= max,
    `Expected an integer between 1 and ${max}`
  )
  return n
}

async function stress(args) {
  const { values } = parseArgs({
    args,
    options: {
      quick: { type: "boolean" },
      workers: { type: "string" },
      rounds: { type: "string" },
      "ui-rounds": { type: "string" },
    },
  })
  const workers = positive(
    values.workers ?? (values.quick ? 2 : Math.min(12, availableParallelism())),
    32
  )
  const rounds = positive(values.rounds ?? (values.quick ? 1 : 5), 100)
  const uiRounds = positive(values["ui-rounds"] ?? (values.quick ? 1 : 3), 100)
  await Promise.all(uiFiles.map((file) => access(join(root, file))))
  const exe = await testBinary()
  const run = (args) =>
    isolated((env) => command(exe, args, { cwd: backend, env, capture: true }))
  const listing = (await run(["--list", ...filters]))
    .split(/\r?\n/)
    .filter((line) => line.endsWith(": test"))
  for (const prefix of filters)
    assert(
      listing.some((line) => line.startsWith(prefix)),
      `Empty stress selection: ${prefix}`
    )
  for (let round = 1; round <= rounds; round++) {
    const workersDone = await Promise.allSettled(
      Array.from({ length: workers }, async () => {
        const out = await run(filters)
        assert(
          out.includes(
            `test result: ok. ${listing.length} passed; 0 failed; 0 ignored;`
          ),
          out.slice(-500)
        )
      })
    )
    const errors = workersDone
      .filter((job) => job.status === "rejected")
      .map((job) => job.reason)
    if (errors.length)
      throw new AggregateError(
        errors,
        `Round ${round} failed in ${errors.length} workers`
      )
    console.log(
      `Rust round ${round}/${rounds}: ${workers} processes x ${listing.length} passed, no residue`
    )
  }
  for (let round = 1; round <= uiRounds; round++) {
    console.log(`UI round ${round}/${uiRounds}`)
    await frontend(uiFiles)
  }
}
const [suite, ...raw] = process.argv.slice(2)
const args = raw[0] === "--" ? raw.slice(1) : raw
switch (suite) {
  case "frontend":
    await frontend(args)
    break
  case "backend":
    await isolated((env) =>
      command("cargo", ["test", ...cargoArgs, ...args], { env })
    )
    break
  case "stress":
    await stress(args)
    break
  default:
    throw new Error("Choose frontend, backend or stress")
}
