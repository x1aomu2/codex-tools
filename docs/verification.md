# 验证 Codex Tools

使用 Bun 1.4.2、Node.js 24 和仓库指定的 Rust 工具链。安装依赖后执行一次 `bun run browser:install`。Playwright 仅用于开发验证。

| 命令                          | 范围                                                                       |
| ----------------------------- | -------------------------------------------------------------------------- |
| `bun run verify`              | 版本、格式、静态检查、Vitest 和 Cargo 默认并发回归                         |
| `bun run check`               | 在上述检查后构建生产前端，并执行烟雾与交互测试                             |
| `bun run test:stress`         | Rust 默认 5 轮，每轮最多 12 个隔离进程，随后前端重点用例 3 轮              |
| `bun run test:stress --quick` | 两个 Rust 进程和一轮前端重点用例                                           |
| `bun run test:smoke`          | 验证已有 dist 的入口、页面分包、加载失败和重新加载                         |
| `bun run test:ui`             | 验证已有 dist 的主题、窗口、键盘、确认、重复提交、部分成功、过期响应和重试 |
| `bun run test:perf`           | 验证已有 dist 的资源体积、就绪耗时、JS 堆和后端合成大文件修复              |
| `bun run check:files`         | 查找漏跟踪、仅标记为待添加的源码和测试，以及差异中的空白问题               |
| `bun run check:staged`        | 提交整批改动前检查暂存区是否包含相关源码、配置、脚本和文档的最新内容       |

修改源码后先重新构建 dist。浏览器通过本地资源拦截读取产物，在 Tauri 调用边界接入内存中的模拟后端。默认窗口为 720 × 520，另测较大视口和长文本。Chromium 不能替代 WebView2、WKWebView、安装包启动、真实账号或服务验收。

每个测试进程独立分配临时目录、账号目录及数据目录。默认测试不继承真实服务配置，保留 Rust、Bun 工具链缓存。结束前先检查异常写入和临时文件残留，再回收本次目录。压力参数可用 `--rounds 5 --workers 12 --ui-rounds 3` 指定，不改变进程内并发。使用真实设备的手动测试继续按原说明单独执行。

首版预算为生产 JS 和 CSS 合计 gzip 512 KiB，三个新上下文的就绪耗时中位数 5 秒，就绪时最大 JS 堆 64 MiB，8 个 4 MiB 合成会话的调试版修复 30 秒。就绪计时包含模拟 IPC 延迟，修复计时不含样本准备。预算用于发现明显退化，调整时应记录同一机器的对照数据。

普通 PR 和主分支推送保留双平台构建，Windows 增加产物验证及短压力测试。每周及手动触发执行完整压力与性能检查。发布工作流在 Windows 上传前检查产物。提交检查应在本地运行，远端无法看到从未提交的本地文件。

用户级 UI Guard 独立于仓库。安装该规则的 Windows 用户可在 PowerShell 中手动运行其回归，CI 无需访问用户配置。

```powershell
$base = if ($env:CODEX_HOME) { $env:CODEX_HOME } else { Join-Path $HOME '.codex' }
powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $base 'hooks/ui-style-guard.tests.ps1')
```
