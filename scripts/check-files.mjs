import { execFileSync } from "node:child_process"
import { relative } from "node:path"
import { fileURLToPath } from "node:url"

const paths = [
  "src",
  "src-tauri/src",
  "src-tauri/benches",
  "src-tauri/tests",
  "src-tauri/capabilities",
  "src-tauri/*.rs",
  "src-tauri/*.toml",
  "src-tauri/*.json",
  "src-tauri/Cargo.lock",
  "scripts",
  "public",
  "tests",
  "docs",
  ".github/workflows",
  "index.html",
  "README.md",
  ".gitattributes",
  ".gitignore",
  ".prettierrc",
  ".prettierignore",
  "*.config.*",
  "tsconfig*.json",
  "package.json",
  "bun.lock",
]
export function checkFiles(cwd, staged, env = process.env) {
  const git = (...args) =>
    execFileSync("git", args, {
      cwd,
      env,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "inherit"],
    })
  const list = (...args) =>
    git(...args)
      .split("\0")
      .filter(Boolean)
  const untracked = list(
    "ls-files",
    "--others",
    "--exclude-standard",
    "-z",
    "--",
    ...paths
  )
  // Git treats intent-to-add as tracked, but its empty index entry is not committable.
  const unstaged = staged
    ? list("diff", "--name-only", "-z", "--", ...paths)
    : list(
        "diff",
        "--name-only",
        "-z",
        "--diff-filter=A",
        "--ita-invisible-in-index",
        "--",
        ...paths
      )
  const missing = [...new Set([...untracked, ...unstaged])]
  if (missing.length)
    throw new Error(
      "Files missing from the proposed commit:\n" + missing.join("\n")
    )
  git("diff", "--check", ...(staged ? ["--cached"] : ["HEAD"]), "--", ...paths)
  if (staged && !list("diff", "--cached", "--name-only", "-z").length)
    throw new Error("No staged files")
  console.log(
    staged
      ? "Staged files match the source tree"
      : "No omitted source, test or workflow files"
  )
}
if (
  process.argv[1] &&
  relative(process.argv[1], fileURLToPath(import.meta.url)) === ""
)
  checkFiles(process.cwd(), process.argv.includes("--staged"))
