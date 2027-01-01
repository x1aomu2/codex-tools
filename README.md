<p align="center">
  <img src="assets/app-icon-master.png" alt="" width="80" />
</p>

<h1 align="center">Codex Tools</h1>

<p align="center">在 Windows 和 macOS 上切换 Codex 账号与 API 服务，查看额度和输出速度，管理本机会话。</p>

<p align="center">
  <a href="https://github.com/x1aomu2/codex-tools/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/x1aomu2/codex-tools/actions/workflows/ci.yml/badge.svg?branch=main&amp;event=push" /></a>
  <a href="https://github.com/x1aomu2/codex-tools/releases/latest"><img alt="GitHub Release" src="https://img.shields.io/github/v/release/x1aomu2/codex-tools?display_name=tag" /></a>
  <a href="LICENSE"><img alt="GPL-3.0" src="https://img.shields.io/github/license/x1aomu2/codex-tools?color=blue" /></a>
</p>

<p align="center">
  <a href="https://github.com/x1aomu2/codex-tools/releases/latest"><strong>下载最新版</strong></a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#用量与输出速度">查看 token/s</a> ·
  <a href="#会话管理">会话管理</a> ·
  <a href="https://github.com/x1aomu2/codex-tools/issues">反馈问题</a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/screenshot-dark.png" />
    <img src="assets/screenshot.png" alt="Codex Tools 概览，显示当前账号的可用额度、重置时间和用量趋势" width="720" />
  </picture>
</p>

<p align="center"><sub>截图来自 v0.7.20，账号、会话、用量、费用和速度均为模拟数据。</sub></p>

## 下载与安装

在 [最新发布页](https://github.com/x1aomu2/codex-tools/releases/latest) 的 **Assets** 中找到对应后缀的安装包。

| 平台                | 安装包           | 系统要求                |
| ------------------- | ---------------- | ----------------------- |
| Windows x64         | `_x64-setup.exe` | Windows 10/11、WebView2 |
| macOS Apple Silicon | `_aarch64.dmg`   | macOS 11 或更高版本     |

> [!IMPORTANT]
> Windows 安装包未签名，macOS 应用未经公证，系统可能阻止打开。安装前请确认下载来源，并用同一发布页的 `SHA256SUMS.txt` 核对文件。也可以[从源码构建](#本地开发)。

## 快速开始

1. 打开 Codex Tools，进入「设置 → 启动程序」。如果没有自动识别 ChatGPT 或 Codex，手动选择 Windows 可执行文件或 macOS 的 `.app`。
2. 在「连接」里选择「OpenAI 授权」并按设备码登录，或选择「导入 Cookie」。使用第三方服务时，选择「添加 API 服务」并填写服务地址和 API Key。
3. 在「概览」或「连接」页点击顶部的连接名称，选择要用的账号或服务，点击「设为当前」。
4. 点击「启动 Codex」。使用 OpenAI 账号时，可以在「概览」查看剩余额度和重置时间。

切换连接前请先退出 Codex，并避免同时用其他工具编辑 `config.toml` 或 `auth.json`。检测到外部修改时，应用会停止本次切换。

## 连接与模型

| 服务支持的接口   | 连接方式                                                                                                  |
| ---------------- | --------------------------------------------------------------------------------------------------------- |
| Responses API    | Codex 直接向所选服务发送请求。                                                                            |
| Chat Completions | Codex Tools 在 `127.0.0.1:27777` 将 Responses 请求转换后转发给所选服务。使用期间请保持 Codex Tools 运行。 |

保存或切换服务时，应用会尝试从 `/models` 同步模型，并从 `models.dev` 补充模型信息。你也可以手动同步或添加自定义模型 ID。

需要在 Codex 中显示第三方模型时，可在设置中启用模型解锁。该功能以调试模式启动 Codex，通过 CDP 注入脚本，不修改 Codex 安装文件。

## 用量与输出速度

打开「用量」，点击「扫描」，在「明细」里按账号或模型比较普通、Fast 和 Ultrafast 等档位的正文输出速度。点击某一行，可以查看每个档位的样本数，以及该账号或模型的缓存命中率和 Token 构成。

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/usage-dark.png" />
    <img src="assets/usage.png" alt="最近 7 天的缓存、输入与输出 Token 趋势，明细按普通、Fast 和 Ultrafast 分列 token/s" width="720" />
  </picture>
</p>

- **速度怎么算？** 每个档位用有效回复的正文 Token 总数除以对应的输出总秒数。统计不含推理和工具等待时间，反映所选时段的平均速度。
- **“按设置”是什么意思？** 优先使用日志中的实际档位。只有请求设置时，详情会标明“按设置”。两者都没有时归入“档位未知”。
- **为什么看不到速度？** 缺少有效计时的回复不参加计算。没有可用样本时，详情显示“暂无有效计时”。
- **费用怎么算？** 应用读取本机会话日志，按官方参考价或自定义价格规则估算美元费用。实际扣费以服务商账单为准。

<details>
<summary>查看单个模型的速度样本和 Token 明细</summary>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/detail-dark.png" />
    <img src="assets/detail.png" alt="模型详情，展示各档位的平均速度、有效回复数、按设置归类的样本数和 Token 构成" width="720" />
  </picture>
</p>

</details>

## 会话管理

在「会话」中按标题或项目路径搜索，切换「活跃」和「已归档」查看记录。

| 要做的事               | 操作前的准备                                                                              |
| ---------------------- | ----------------------------------------------------------------------------------------- |
| 归档、取消归档或删除   | 从 Codex Tools 启动 Codex，等待连接成功。相关会话正在运行或无法确认状态时，操作会被拦截。 |
| 切换服务后修复会话归属 | 确认目标连接，完全退出 Codex，再点击「修复 N 条」。应用会批量更新已识别会话的服务商信息。 |

> [!WARNING]
> 永久删除会同时删除确认框中列出的派生会话，无法恢复。已记录的历史 Token 用量会保留。如果只是想收起会话，请用「归档」。

<details>
<summary>查看会话列表和批量修复入口</summary>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/sessions-dark.png" />
    <img src="assets/sessions.png" alt="会话列表，显示活跃与已归档标签、服务商、归档和删除按钮，以及待修复的会话数" width="720" />
  </picture>
</p>

</details>

## 配置与数据

**账号凭据和 API Key 以明文保存在本机。** 请勿分享 `app.json`、`auth.json`、用量数据库 `usage.sqlite3` 或会话日志。登录和刷新官方凭据需要连接 OpenAI，测试或使用第三方服务时，请求会发送给所选服务商。

`app.json` 和 `usage.sqlite3` 默认保存在下列目录。

| 平台    | Codex Tools 数据位置                                            |
| ------- | --------------------------------------------------------------- |
| Windows | 安装目录或可执行文件同级的 `data`                               |
| macOS   | `~/Library/Application Support/io.github.irasutoya.codex-tools` |

`CODEX_TOOLS_DATA_DIR` 可覆盖应用数据目录，`CODEX_HOME` 指定 Codex 配置目录（默认 `~/.codex`），`CODEX_BIN` 指定 Codex CLI 路径。

<details>
<summary>切换连接时会改动哪些 Codex 配置？</summary>

- 启用第三方服务时，应用在 `config.toml` 中配置 `model_providers.custom` 并切换到该服务。直连时，`auth.json` 写入服务 API Key。使用 Chat Completions 转换时，写入本机代理凭据。
- 切回 OpenAI 账号时，应用移除受管的 `custom` 配置，写入所选账号凭据，保留 MCP、Skills、Hooks 和沙箱等其他配置。

</details>

## 本地开发

项目使用 Tauri 2、Rust 和 React。开发需要 Bun 1.4.2、Node.js 24、Rust 1.85+ 和当前平台的 [Tauri 2 构建依赖](https://v2.tauri.app/start/prerequisites/)。Windows 打包还需要 WebView2 和 NSIS，macOS 需要 Xcode Command Line Tools。

```shell
git clone https://github.com/x1aomu2/codex-tools.git
cd codex-tools
bun install --frozen-lockfile
bun run dev
```

| 命令                     | 用途                                     |
| ------------------------ | ---------------------------------------- |
| `bun run check`          | 静态检查、前后端回归、构建和浏览器验证   |
| `bun run dist:win`       | 在 Windows 上生成 x64 安装包             |
| `bun run dist:mac:arm64` | 在 macOS 上生成 Apple Silicon 应用和 DMG |

首次执行完整检查前，运行 `bun run browser:install` 安装无头 Chromium。分级验证、压力测试、性能预算和提交检查见[验证说明](docs/verification.md)。

## 反馈与许可证

欢迎通过 [Issues](https://github.com/x1aomu2/codex-tools/issues) 反馈问题。提交前请移除 API Key、OAuth Token、`auth.json`、`credentials.json` 和会话正文等敏感信息。

本项目采用 [GPL-3.0](LICENSE) 许可证。
