//! 通过 Chrome DevTools Protocol (CDP) 解锁 Codex 桌面应用的模型列表。
//!
//! 原理参考 codex++：Codex 桌面应用基于 Electron，用
//! `--remote-debugging-port` 启动后会在本机 `127.0.0.1` 暴露 CDP 端点。
//! 本模块连接该端点，在渲染进程注入脚本，把模型选择器的白名单补齐为
//! **当前激活服务商**的模型列表。
//!
//! 解锁目录不再内置任何模型：模型数据来自当前服务商 `/models` 接口返回的
//! 可用模型（保存服务时静默获取），只包含当前服务商实际存在的模型，
//! 不含内置 GPT 模型。
//!
//! 桌面应用的模型选择器有两个数据源：
//! 1. `config.toml` 的 `model_catalog_json` —— 让内嵌 CLI 的
//!    `list-models-for-host` 返回自定义模型（见 [`write_model_catalog`]）；
//! 2. Statsig 动态配置 `107580212` 的 `available_models` —— 决定选择器显示
//!    哪些模型。注入脚本会在 Statsig SDK 初始化前挂上 setter 钩子，保证
//!    补丁先于应用的配置读取生效。
//!
//! 脚本只在 Codex 渲染进程的内存中生效，不修改 Codex 安装文件；重启后
//! 注入丢失（此时选择器仍可通过 `model_catalog_json` 列出模型，但会受
//! 订阅白名单限制），需要重新注入。

use crate::{
    desktop_cdp::{debug_probe_ports, evaluate, find_codex_debug_page_on, pick_debug_port},
    models::{
        ActiveKind, AppError, CodexModelInfo, ModelUnlockResult, ModelUnlockStatus,
        ProviderProfile, ReasoningLevelInfo,
    },
    platform,
    state::ActivationLock,
    storage::Store,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::Path,
    time::{Duration, Instant},
};
use tokio::sync::MutexGuard;

/// 写入 Codex 配置目录的模型目录文件名（相对 `config.toml` 所在目录）。
pub(crate) const MODEL_CATALOG_DIR: &str = "model-catalogs";
pub(crate) const MODEL_CATALOG_FILE: &str = "codex-tools.json";
const WAIT_LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);

/// 未匹配到任何元数据时使用的上下文窗口：取最保守、最兼容的 128K，
/// 避免高估模型上下文导致溢出。
const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;
const DEFAULT_REASONING_LEVELS: &[&str] = &["low", "medium", "high", "xhigh"];
// 纯 API Key 环境可能没有 models_cache.json，且部分 Responses 中转只返回模型 ID。
const ASTRA_63_REASONING_LEVELS: &[&str] = &[
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];
const MAX_MODEL_CACHE_BYTES: u64 = 16 * 1024 * 1024;
/// Codex CLI 的 `model_catalog_json` 要求 `base_instructions` 为字符串。
/// 保持通用、不绑定具体模型（不写“based on GPT-5”），以适配软件更新。
const CODEX_BASE_INSTRUCTIONS: &str =
    "You are Codex, a coding agent. You and the user share one workspace.";

/// 构建注入到 Codex 的模型目录：**只包含当前激活服务商**实际存在的模型。
///
/// 数据来源（均来自该服务商本身，不内置任何模型）：
/// 1. 服务 `/models` 接口返回的可用模型（保存服务时静默获取，`available_models`）；
/// 2. 服务 `/models` 接口返回的模型上下文窗口（`model_context_windows`）；
///
/// 未启用第三方服务（官方 OpenAI 或无激活服务）时返回空目录：官方账号的
/// 模型选择器由订阅等级控制，不注入默认 GPT 模型。
pub(crate) fn model_catalog(store: &Store) -> Result<Vec<CodexModelInfo>, AppError> {
    let active = store.read(|state| state.active.clone())?;
    let Some(provider_id) = active
        .provider_id
        .filter(|_| matches!(active.kind, ActiveKind::Provider))
    else {
        return Ok(Vec::new());
    };
    let provider = store.provider(&provider_id)?;
    let home = crate::codex::home(&store.codex_home_setting()?);
    Ok(build_model_catalog_with_windows_for_provider(
        &provider, &home,
    ))
}

/// 所有会写模型目录或注入页面的入口都通过这个上下文统一采用
/// model transaction → activation 的锁序，并在拿到两把锁后重新读取 active。
struct ModelCatalogWriteContext<'a> {
    _model_transaction: MutexGuard<'a, ()>,
    _activation: MutexGuard<'a, ()>,
    active_kind: ActiveKind,
    catalog: Vec<CodexModelInfo>,
}

async fn model_catalog_write_context<'a>(
    store: &Store,
    activation: &'a ActivationLock,
) -> Result<ModelCatalogWriteContext<'a>, AppError> {
    let model_transaction = activation.2.lock().await;
    let activation_guard = activation.0.lock().await;
    let active_kind = store.read(|state| state.active.kind)?;
    let catalog = model_catalog(store)?;
    Ok(ModelCatalogWriteContext {
        _model_transaction: model_transaction,
        _activation: activation_guard,
        active_kind,
        catalog,
    })
}

/// 用单个服务的模型记录构建目录（只含该服务实际存在的模型）。
pub(crate) fn build_model_catalog_with_windows_for_provider(
    provider: &ProviderProfile,
    codex_home: &Path,
) -> Vec<CodexModelInfo> {
    let cached_levels = read_cached_reasoning_levels(codex_home).unwrap_or_default();
    build_provider_catalog(provider, &cached_levels)
}

/// 只读取模型能力提示，不将官方缓存中的模型加入服务商目录，也不持久化回服务商元数据。
fn read_cached_reasoning_levels(codex_home: &Path) -> Option<BTreeMap<String, Vec<String>>> {
    let file = fs::File::open(codex_home.join("models_cache.json")).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_MODEL_CACHE_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_MODEL_CACHE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_MODEL_CACHE_BYTES {
        return None;
    }
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let mut cached_levels = BTreeMap::new();
    for model in value.get("models")?.as_array()? {
        let Some(slug) = model.get("slug").and_then(Value::as_str) else {
            continue;
        };
        if let Some(levels) = crate::provider_http::parse_model_reasoning_levels(model) {
            cached_levels.entry(slug.to_owned()).or_insert(levels);
        }
    }
    Some(cached_levels)
}

fn build_provider_catalog(
    provider: &ProviderProfile,
    cached_levels: &BTreeMap<String, Vec<String>>,
) -> Vec<CodexModelInfo> {
    let mut by_slug = BTreeMap::new();
    // 有效模型 = /models 同步的 available_models ∪ 用户手动添加的 custom_models。
    // 展示名/上下文窗口/简介用 models.dev(catalog.json) 精确匹配补充；自定义模型
    // 无元数据时回退默认窗口并以 slug 作为展示名。
    let available: std::collections::HashSet<&String> = provider.available_models.iter().collect();
    let custom: std::collections::HashSet<&String> = provider.custom_models.iter().collect();
    let models: Vec<&String> = match provider.selected_models.as_deref() {
        Some([]) => Vec::new(),
        Some(selected) => selected
            .iter()
            .filter(|model| available.contains(model) || custom.contains(model))
            .collect(),
        None => provider
            .available_models
            .iter()
            .chain(provider.custom_models.iter())
            .collect(),
    };
    for slug in models {
        let slug = slug.trim();
        if slug.is_empty() {
            continue;
        }
        let meta = provider.models_dev_meta.get(slug);
        let context_window = provider.context_window_override.unwrap_or_else(|| {
            provider
                .model_context_windows
                .get(slug)
                .copied()
                .or_else(|| meta.and_then(|meta| meta.context_window))
                .unwrap_or(DEFAULT_CONTEXT_WINDOW)
        });
        let display_name = meta
            .and_then(|meta| meta.name.clone())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| slug.to_string());
        let reasoning_levels = meta
            .and_then(|meta| meta.supported_reasoning_levels.as_ref())
            .or_else(|| cached_levels.get(slug))
            .cloned()
            .unwrap_or_else(|| {
                let levels =
                    if matches!(provider.api_type, crate::models::ProviderApiType::Responses)
                        && matches!(slug, "gpt-6.3-astra" | "openai/gpt-6.3-astra")
                    {
                        ASTRA_63_REASONING_LEVELS
                    } else {
                        DEFAULT_REASONING_LEVELS
                    };
                levels.iter().map(|level| (*level).into()).collect()
            });
        let default_reasoning_level = reasoning_levels
            .iter()
            .find(|level| level.as_str() == "persistent")
            .or_else(|| {
                meta.and_then(|meta| meta.default_reasoning_level.as_ref())
                    .filter(|effort| reasoning_levels.contains(effort))
            })
            .or_else(|| {
                reasoning_levels
                    .iter()
                    .find(|effort| effort.as_str() == "low")
            })
            .or_else(|| reasoning_levels.first())
            .cloned();
        let mut entry = catalog_entry(
            slug,
            &display_name,
            context_window,
            meta.and_then(|meta| meta.description.clone()),
            reasoning_levels,
            default_reasoning_level,
        );
        // Chat 转换代理不支持速度档位；Responses 只采用服务商的声明，
        // 不从官方缓存、模型名称或 models.dev 推断，也不采用上游默认速度。
        if matches!(provider.api_type, crate::models::ProviderApiType::Responses) {
            entry.service_tiers = meta
                .and_then(|meta| meta.service_tiers.clone())
                .unwrap_or_default();
            if !entry.service_tiers.is_empty() {
                entry.additional_speed_tiers = vec!["fast".into()];
            }
        }
        by_slug.insert(slug.to_string(), entry);
    }
    by_slug.into_values().collect()
}

fn catalog_entry(
    slug: &str,
    display_name: &str,
    context_window: u64,
    description: Option<String>,
    reasoning_levels: Vec<String>,
    default_reasoning_level: Option<String>,
) -> CodexModelInfo {
    CodexModelInfo {
        slug: slug.to_string(),
        display_name: display_name.to_string(),
        description: description.filter(|value| !value.trim().is_empty()),
        context_window: Some(context_window),
        max_context_window: Some(context_window),
        default_reasoning_level,
        supported_reasoning_levels: Some(
            reasoning_levels
                .into_iter()
                .map(|effort| ReasoningLevelInfo {
                    description: Some(format!("{effort} effort")),
                    effort,
                })
                .collect(),
        ),
        base_instructions: Some(CODEX_BASE_INSTRUCTIONS.into()),
        visibility: Some("list".into()),
        supported_in_api: Some(true),
        priority: Some(1),
        shell_type: Some("shell_command".into()),
        ..CodexModelInfo::default()
    }
}

/// 把目录写入 `<codex_home>/model-catalogs/codex-tools.json`，供
/// `config.toml` 的 `model_catalog_json` 指向；返回相对 config.toml 的路径。
/// 原子写入：先写临时文件再替换，避免中途崩溃留下半截 JSON。
pub(crate) fn write_model_catalog(
    codex_home: &Path,
    catalog: &[CodexModelInfo],
) -> Result<String, AppError> {
    let dir = codex_home.join(MODEL_CATALOG_DIR);
    fs::create_dir_all(&dir)?;
    let path = dir.join(MODEL_CATALOG_FILE);
    let mut json = serde_json::to_vec_pretty(&json!({ "models": catalog }))
        .map_err(|error| AppError::Internal(error.to_string()))?;
    json.push(b'\n');
    crate::storage::atomic_publish(&path, &json)?.warn_if_unsynced(&path);
    Ok(format!("{MODEL_CATALOG_DIR}/{MODEL_CATALOG_FILE}"))
}

fn empty_catalog_message(active_kind: ActiveKind, running: bool) -> &'static str {
    match active_kind {
        ActiveKind::Official => "官方账号的可用模型由订阅决定，无需解锁。",
        ActiveKind::None => "请在“连接”中添加 API 服务并设为当前连接。",
        ActiveKind::Provider if running => {
            "当前服务没有可用模型。请先保存工作并完全退出 Codex，再到“连接”中为当前服务点击“同步模型”。"
        }
        ActiveKind::Provider => "当前服务没有可用模型，请在“连接”中为当前服务点击“同步模型”。",
    }
}

fn model_state(
    kind: ActiveKind,
    empty: bool,
    injected: bool,
    state: Option<&str>,
    matches_catalog: bool,
) -> &'static str {
    if matches!(kind, ActiveKind::Official) {
        return "official";
    }
    if empty || state == Some("no_models") {
        return "empty";
    }
    if !injected {
        return "idle";
    }
    match state {
        Some("active") if matches_catalog => "active",
        Some("waiting_for_client" | "waiting_for_selector" | "waiting_for_result") => "waiting",
        _ => "unconfirmed",
    }
}
/// 查询解锁状态：Codex 是否安装/运行、是否有可注入的调试端口、
/// 解锁脚本是否已生效，以及当前目录包含哪些模型。
pub(crate) async fn status(store: &Store) -> Result<ModelUnlockStatus, AppError> {
    let active_kind = store.read(|state| state.active.kind)?;
    let models = model_catalog(store)?;
    let page = find_codex_debug_page_on(&debug_probe_ports(store)).await;
    let debug_port = page.as_ref().map(|(port, _)| *port);
    let diagnostics = match page {
        Some((_, ws_url)) => evaluate(&ws_url, UNLOCK_STATUS).await?,
        None => Value::Null,
    };
    let injected = diagnostics["injected"].as_bool().unwrap_or(false);
    let configured = store.codex_app_setting()?;
    let app_found = platform::codex_app_found(configured.as_deref());
    let app_running = platform::codex_app_running(configured.as_deref())?;
    let catalog_warning = (!matches!(active_kind, ActiveKind::Provider) || models.is_empty())
        .then(|| empty_catalog_message(active_kind, app_running).to_owned());
    let warning = if !app_found {
        Some("未找到 Codex。请在“设置”中的“启动程序”选择应用，或先安装 Codex。".into())
    } else if matches!(active_kind, ActiveKind::Official) {
        None
    } else if catalog_warning.is_some() {
        catalog_warning
    } else if app_running && debug_port.is_none() {
        Some(
            "Codex 未开启调试端口。请先保存工作并完全退出 Codex，再点击顶部的“启动 Codex”。".into(),
        )
    } else if debug_port.is_none() {
        Some("Codex 未运行，请点击顶部的“启动 Codex”。".into())
    } else if injected {
        let state = diagnostics["state"].as_str();
        if state == Some("active") && diagnostics["models"] != json!(models) {
            Some("当前模型目录已变更，请重新解锁。".into())
        } else {
            unlock_warning(state).map(str::to_owned)
        }
    } else {
        None
    };
    Ok(ModelUnlockStatus {
        state: model_state(
            active_kind,
            models.is_empty(),
            injected,
            diagnostics["state"].as_str(),
            diagnostics["models"] == json!(models),
        ),
        app_found,
        app_running,
        debug_port,
        injected,
        model_count: models.len(),
        models: models.into_iter().map(|model| model.slug).collect(),
        warning,
    })
}

/// 向已开启调试端口的 Codex 实例注入模型目录与解锁脚本。
pub(crate) async fn unlock(
    store: &Store,
    activation: &ActivationLock,
) -> Result<ModelUnlockResult, AppError> {
    unlock_on(store, activation, &debug_probe_ports(store)).await
}

async fn unlock_on(
    store: &Store,
    activation: &ActivationLock,
    ports: &[u16],
) -> Result<ModelUnlockResult, AppError> {
    let context = model_catalog_write_context(store, activation).await?;
    let (port, ws_url) = find_codex_debug_page_on(ports).await.ok_or_else(|| {
        AppError::InvalidConfig("未找到带调试端口的 Codex 实例，请点击“启动调试实例”。".into())
    })?;
    let active_kind = context.active_kind;
    let catalog = context.catalog;
    if catalog.is_empty() {
        return Ok(ModelUnlockResult {
            launch: "manual",
            state: model_state(active_kind, true, false, None, false),
            port,
            injected: false,
            model_count: 0,
            message: empty_catalog_message(active_kind, true).into(),
        });
    }
    // 刷新 model_catalog_json 指向的目录文件，保证已运行实例也能读到自定义模型。
    let home = crate::codex::home(&store.codex_home_setting()?);
    write_model_catalog(&home, &catalog)?;
    inject(port, &ws_url, &catalog).await
}

/// 启动 Codex 桌面应用（调试模式）并默认解锁模型；
/// 已在调试端口运行的实例直接重新注入；
/// 已运行但没有调试端口的实例不会被关闭或重启，而是提示用户手动退出；
/// 官方账号/无激活服务时只启动 Codex、不注入（由订阅等级或手动配置决定）。
/// 启动前确保 `model_catalog_json` 指向的目录文件已写入（让 CLI 的
/// `list-models-for-host` 返回自定义模型），并尽快注入（让 Statsig 补丁先于
/// 应用读取白名单配置）。
pub(crate) async fn launch_with_debug(
    store: &Store,
    activation: &ActivationLock,
    proxy: &crate::chat_proxy::ChatProxyRegistry,
    manager: &crate::codex::ConfigManager,
) -> Result<ModelUnlockResult, AppError> {
    let context = model_catalog_write_context(store, activation).await?;
    #[cfg(target_os = "macos")]
    crate::activation::recover_interrupted_writes(store).await?;
    proxy.restore_active(store, manager).await?;
    let active_kind = context.active_kind;
    ensure_active_official_account_usable(store, active_kind)?;
    let catalog = context.catalog;
    let configured = store.codex_app_setting()?;
    // 已有调试端口的运行实例：直接重新注入，不触碰运行中的进程。
    if let Some((port, ws_url)) = find_codex_debug_page_on(&debug_probe_ports(store)).await {
        let home = crate::codex::home(&store.codex_home_setting()?);
        write_model_catalog(&home, &catalog)?;
        if catalog.is_empty() {
            return Ok(ModelUnlockResult {
                launch: "reused",
                state: model_state(active_kind, true, false, None, false),
                port,
                injected: false,
                model_count: 0,
                message: empty_catalog_message(active_kind, true).into(),
            });
        }
        return launch_injection(port, &ws_url, &catalog, "reused").await;
    }
    // 单实例桌面应用通常会忽略第二次启动传入的调试参数；不关闭或重启
    // 用户现有的实例，直接要求用户手动退出后再启动。
    if platform::codex_app_running(configured.as_deref())? {
        return Err(AppError::InvalidConfig(
            "Codex 未开启调试端口。请先保存工作并完全退出 Codex，再点击顶部的“启动 Codex”。".into(),
        ));
    }
    let home = crate::codex::home(&store.codex_home_setting()?);
    write_model_catalog(&home, &catalog)?;
    // 每次启动使用随机端口并持久化，避免固定端口可被本机其他进程预测；
    // 探测时校验目标必须是 Codex 页面（app://-），不会误连其他调试端点。
    let debug_port = pick_debug_port();
    store.save_last_debug_port(debug_port)?;
    platform::dashboard_launch_app_with_debug(debug_port, configured.as_deref())
        .map_err(|error| AppError::Internal(format!("无法以调试模式启动 Codex：{error}")))?;
    let deadline = Instant::now() + WAIT_LAUNCH_TIMEOUT;
    let (port, ws_url) = loop {
        if let Some(page) = find_codex_debug_page_on(&debug_probe_ports(store)).await {
            break page;
        }
        if Instant::now() >= deadline {
            if platform::codex_app_running(configured.as_deref())? {
                return Ok(ModelUnlockResult {
                    launch: "launched",
                    state: "debug_failed",
                    port: debug_port,
                    injected: false,
                    model_count: catalog.len(),
                    message: "请先保存工作并完全退出 Codex，再重新启动。".into(),
                });
            }
            return Err(AppError::InvalidConfig(
                "等待 Codex 调试端口超时（30 秒）。请核对启动程序路径。".into(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    if catalog.is_empty() {
        return Ok(ModelUnlockResult {
            launch: "launched",
            state: model_state(active_kind, true, false, None, false),
            port,
            injected: false,
            model_count: 0,
            message: empty_catalog_message(active_kind, true).into(),
        });
    }
    launch_injection(port, &ws_url, &catalog, "launched").await
}
async fn launch_injection(
    port: u16,
    ws_url: &str,
    catalog: &[CodexModelInfo],
    launch: &'static str,
) -> Result<ModelUnlockResult, AppError> {
    let result = match inject(port, ws_url, catalog).await {
        Ok(result) => ModelUnlockResult { launch, ..result },
        Err(error) => ModelUnlockResult {
            launch,
            state: "unlock_failed",
            port,
            injected: false,
            model_count: catalog.len(),
            message: error.to_string(),
        },
    };
    Ok(result)
}

fn ensure_active_official_account_usable(
    store: &Store,
    active_kind: ActiveKind,
) -> Result<(), AppError> {
    if !matches!(active_kind, ActiveKind::Official) {
        return Ok(());
    }
    let account_id = store
        .read(|state| state.active.account_id.clone())?
        .ok_or_else(|| {
            AppError::InvalidConfig("当前 OpenAI 登录信息不完整，请重新登录。".into())
        })?;
    let account = store.official_account(&account_id)?;
    crate::official_quota::ensure_account_usable(&account)
}

const UNLOCK_STATUS: &str = r#"(() => {
  const runtime = window.__CODEX_TOOLS_MODEL_UNLOCK_RUNTIME__;
  const injected = window.__CODEX_TOOLS_MODEL_UNLOCKED__ === true && !runtime?.disposed;
  const state = !injected ? null : runtime?.version === 6 ? runtime.status()?.state : "restart_required";
  return { injected, state, models: state === "active" ? window.__CODEX_TOOLS_MODEL_CATALOG__?.models : undefined };
})()"#;

fn unlock_warning(state: Option<&str>) -> Option<&'static str> {
    match state {
        Some("active") => None,
        Some("restart_required") => {
            Some("检测到旧版模型脚本。请先保存工作并完全退出 Codex，再点击顶部的“启动 Codex”。")
        }
        Some("no_models") => Some(empty_catalog_message(ActiveKind::Provider, true)),
        Some("waiting_for_client") => Some("请等待 Codex 加载完成。"),
        Some("waiting_for_selector") => Some("请打开 Codex 的模型选择器。"),
        Some("waiting_for_result") => Some("模型列表尚未就绪，请稍后刷新状态。"),
        _ => Some("无法确认模型列表是否生效，请重新解锁。"),
    }
}

/// 在同一次执行中校验脚本版本、更新目录并检查当前选择器结果。
async fn inject(
    port: u16,
    ws_url: &str,
    catalog: &[CodexModelInfo],
) -> Result<ModelUnlockResult, AppError> {
    let catalog_json = serde_json::to_string(&json!({ "models": catalog }))
        .map_err(|error| AppError::Internal(error.to_string()))?;
    let script = UNLOCK_SCRIPT.replacen(
        "/* install catalog */",
        &format!("window.__CODEX_TOOLS_MODEL_CATALOG__ = {catalog_json};"),
        1,
    );
    let result = evaluate(ws_url, &script).await?;
    let state = result.pointer("/diagnostics/state").and_then(Value::as_str);
    let injected = matches!(
        result["status"].as_str(),
        Some("ok" | "pending" | "no_models")
    );
    let message = unlock_warning(state)
        .unwrap_or("模型列表已解锁。")
        .to_owned();
    if !injected {
        return Err(AppError::InvalidConfig(message));
    }
    Ok(ModelUnlockResult {
        launch: "manual",
        state: model_state(
            ActiveKind::Provider,
            catalog.is_empty(),
            injected,
            state,
            result["status"] == "ok",
        ),
        port,
        injected,
        model_count: catalog.len(),
        message,
    })
}

/// 注入到 Codex 渲染进程的解锁脚本。
///
/// - 从 `window.__CODEX_TOOLS_MODEL_CATALOG__` 读取模型目录；
/// - 修补 `Response.prototype.json`，给所有模型列表响应补上白名单外的模型、
///   并取消隐藏被锁的模型；
/// - 修补 Statsig 模型白名单动态配置（`107580212`）的 `available_models`；
/// - 幂等：重复注入只刷新目录，不重复包裹补丁。
const UNLOCK_SCRIPT: &str = r#"(function () {
  var runtimeKey = "__CODEX_TOOLS_MODEL_UNLOCK_RUNTIME__";
  var runtime = window[runtimeKey];
  // Marker-only installations have no safe disposer. Older disposers may
  // also overwrite hooks installed later by other clients.
  if ((runtime || window.__CODEX_TOOLS_MODEL_UNLOCKED__ === true)
      && !runtime?.disposed && runtime?.version !== 6) {
    return { status: "restart_required", diagnostics: { state: "restart_required" } };
  }
  if (runtime && runtime.disposed) runtime = null;
  /* install catalog */
  function currentModels() {
    var catalog = window.__CODEX_TOOLS_MODEL_CATALOG__ || { models: [] };
    var entries = Array.isArray(catalog.models) ? catalog.models : [];
    var names = [];
    for (var i = 0; i < entries.length; i++) {
      var slug = entries[i] && typeof entries[i].slug === "string" ? entries[i].slug : "";
      if (slug && names.indexOf(slug) === -1) names.push(slug);
    }
    return { entries: entries, names: names };
  }
  function metaFor(slug, entries) {
    for (var i = 0; i < entries.length; i++) if (entries[i] && entries[i].slug === slug) return entries[i];
    return null;
  }
  function descriptor(slug, entries, includeSpeedTiers) {
    var meta = metaFor(slug, entries) || {};
    var levels = meta.supported_reasoning_levels || meta.supportedReasoningLevels;
    var supported;
    if (Array.isArray(levels)) {
      supported = levels.map(function (l) { return { reasoningEffort: l.effort, description: l.description || l.effort }; });
    } else {
      supported = ["low", "medium", "high", "xhigh"].map(function (e) { return { reasoningEffort: e, description: e + " effort" }; });
    }
    var defaultEffort = meta.default_reasoning_level || meta.defaultReasoningLevel;
    if (!supported.some(function (level) { return level.reasoningEffort === defaultEffort; })) {
      var fallback = supported.find(function (level) { return level.reasoningEffort === "low"; }) || supported[0];
      defaultEffort = fallback && fallback.reasoningEffort;
    }
    var model = {
      id: slug, model: slug, slug: slug, name: slug,
      displayName: meta.display_name || meta.displayName || slug,
      description: meta.description || "",
      hidden: false, isDefault: false,
      defaultReasoningEffort: defaultEffort,
      supportedReasoningEfforts: supported,
      input_modalities: ["text", "image"], supports_personality: false,
      model_specialty: null
    };
    if (includeSpeedTiers) {
      model.serviceTiers = meta.service_tiers || [];
      model.additionalSpeedTiers = meta.additional_speed_tiers || [];
      // 能力声明不改变用户选定的速度，也不自动采用服务商的默认付费档位。
      model.defaultServiceTier = null;
    }
    return model;
  }
  function patchArray(list, includeSpeedTiers) {
    if (!Array.isArray(list)) return false;
    var models = currentModels();
    if (!models.names.length) return false;
    var changed = false;
    var seen = new Set();
    for (var i = 0; i < list.length; i++) {
      var item = list[i];
      if (!item || typeof item !== "object") continue;
      if (typeof item.model === "string" && item.model) seen.add(item.model);
      if (models.names.indexOf(item.model) !== -1) {
        var next = Object.assign({}, item);
        var itemChanged = false;
        if (item.hidden !== false) { next.hidden = false; itemChanged = true; }
        var meta = metaFor(item.model, models.entries);
        if (meta && meta.display_name && item.displayName !== meta.display_name) { next.displayName = meta.display_name; itemChanged = true; }
        var providerDescriptor = descriptor(item.model, models.entries, includeSpeedTiers);
        if (JSON.stringify(item.supportedReasoningEfforts) !== JSON.stringify(providerDescriptor.supportedReasoningEfforts)) {
          next.supportedReasoningEfforts = providerDescriptor.supportedReasoningEfforts;
          itemChanged = true;
        }
        if (item.defaultReasoningEffort !== providerDescriptor.defaultReasoningEffort) {
          next.defaultReasoningEffort = providerDescriptor.defaultReasoningEffort;
          itemChanged = true;
        }
        if (includeSpeedTiers) {
          for (var speedKey of ["serviceTiers", "additionalSpeedTiers", "defaultServiceTier"]) {
            if (JSON.stringify(item[speedKey]) !== JSON.stringify(providerDescriptor[speedKey])) {
              next[speedKey] = providerDescriptor[speedKey];
              itemChanged = true;
            }
          }
        }
        if (itemChanged) { list[i] = next; changed = true; }
      }
    }
    for (var j = 0; j < models.names.length; j++) {
      if (!seen.has(models.names[j])) { list.push(descriptor(models.names[j], models.entries, includeSpeedTiers)); changed = true; }
    }
    return changed;
  }
  function patchContainer(value) {
    if (!value || typeof value !== "object") return false;
    var changed = false;
    if (patchArray(value.models)) changed = true;
    if (patchArray(value.data)) changed = true;
    if (patchArray(value.result)) changed = true;
    if (value.result && patchArray(value.result.data)) changed = true;
    if (value.result && patchArray(value.result.models)) changed = true;
    if (value.message && value.message.result && patchArray(value.message.result.data)) changed = true;
    if (value.pages && value.pages[0] && patchArray(value.pages[0].data)) changed = true;
    var models = currentModels();
    if (Array.isArray(value.availableModels)) {
      models.names.forEach(function (n) { if (value.availableModels.indexOf(n) === -1) { value.availableModels.push(n); changed = true; } });
    }
    if (Array.isArray(value.available_models)) {
      models.names.forEach(function (n) { if (value.available_models.indexOf(n) === -1) { value.available_models.push(n); changed = true; } });
    }
    for (var listKey of ["hiddenModels", "hidden_models"]) {
      if (Array.isArray(value[listKey])) {
        var before = value[listKey].length;
        value[listKey] = value[listKey].filter(function (n) { return models.names.indexOf(n) === -1; });
        if (value[listKey].length !== before) changed = true;
      }
    }
    return changed;
  }
  // ---- Statsig：setter hook + 客户端补丁 ----
  function patchStatsigModelDynamicConfig(config) {
    var models = currentModels();
    var value = config && config.value;
    if (!models.names.length || !value || typeof value !== "object") return config;
    var available = Array.isArray(value.available_models) ? value.available_models.slice() : [];
    var changed = false;
    models.names.forEach(function (n) { if (available.indexOf(n) === -1) { available.push(n); changed = true; } });
    var next = {};
    for (var key in value) if (Object.prototype.hasOwnProperty.call(value, key)) next[key] = value[key];
    next.available_models = available;
    if (!changed && next.default_model === value.default_model) return config;
    next.default_model = models.names[0];
    try { config.value = next; } catch (e) { return Object.assign({}, config, { value: next }); }
    return config;
  }
  function patchStatsigClient(client) {
    if (!client || typeof client.getDynamicConfig !== "function") return;
    if (!client.__CODEX_TOOLS_MODEL_WHITELIST_PATCHED__) {
      var originalGet = client.getDynamicConfig.bind(client);
      client.getDynamicConfig = function (name, options) {
        var config = originalGet(name, options);
        if (String(name) === "107580212") return patchStatsigModelDynamicConfig(config);
        return config;
      };
      client.__CODEX_TOOLS_MODEL_WHITELIST_PATCHED__ = true;
    }
    try { patchStatsigModelDynamicConfig(client.getDynamicConfig("107580212", { disableExposureLog: true })); } catch (e) {}
  }
  function statsigClients() {
    var root = window.__STATSIG__ || globalThis.__STATSIG__;
    if (!root || typeof root !== "object") return [];
    var clients = [];
    if (root.firstInstance) clients.push(root.firstInstance);
    if (typeof root.instance === "function") { try { clients.push(root.instance()); } catch (e) {} }
    if (root.instances && typeof root.instances === "object") {
      for (var key in root.instances) if (Object.prototype.hasOwnProperty.call(root.instances, key)) clients.push(root.instances[key]);
    }
    return clients.filter(function (c, i, arr) { return c && typeof c === "object" && arr.indexOf(c) === i; });
  }
  function patchStatsigRoot(root) {
    if (!root || typeof root !== "object") return;
    statsigClients().forEach(patchStatsigClient);
  }
  function installStatsigRootSetter() {
    try {
      var descriptor = Object.getOwnPropertyDescriptor(window, "__STATSIG__");
      if (descriptor && descriptor.configurable === false) return;
      var currentRoot = window.__STATSIG__;
      patchStatsigRoot(currentRoot);
      Object.defineProperty(window, "__STATSIG__", {
        configurable: true,
        get: function () { return currentRoot; },
        set: function (next) {
          currentRoot = next;
          patchStatsigRoot(next);
          statsigClients().forEach(patchStatsigClient);
        }
      });
    } catch (e) {}
  }
  // ---- 只修补本机 API 模型查询的最终选择结果；不改官方功能开关或用户偏好 ----
  if (!runtime) {
    runtime = {
      version: 6, clients: new Map(), observers: new Map(),
      selectors: new WeakMap(), originals: new WeakMap(), signature: null, disposed: false
    };
    window[runtimeKey] = runtime;
    runtime.dispose = function () {
      if (runtime.disposed) return;
      runtime.disposed = true;
      window.clearInterval(runtime.timer);
      runtime.clients.forEach(function (unsubscribe) {
        try { if (typeof unsubscribe === "function") unsubscribe(); } catch (e) {}
      });
      runtime.observers.forEach(function (_, observer) { restoreObserver(observer); });
      runtime.clients.clear();
      runtime.observers.clear();
    };
  }
  var signature = JSON.stringify(window.__CODEX_TOOLS_MODEL_CATALOG__ || null);
  if (signature !== runtime.signature) {
    runtime.signature = signature;
    runtime.selectors = new WeakMap();
  }
  function isProviderModelQuery(key) {
    return Array.isArray(key) && key[0] === "models" && key[1] === "list"
      && key[2] === "local" && key[3] === "apikey"
      && key.some(function (part) {
        return typeof part === "string" && /(?:^|[\\/])model-catalogs[\\/]codex-tools\.json$/.test(part);
      });
  }
  function findQueryClientsFromFiber() {
    var root = document.getElementById("root");
    if (!root) return [];
    var key = Object.keys(root).find(function (k) { return k.indexOf("__reactContainer") === 0; });
    var fiberRoot = window.__codexRoot && window.__codexRoot._internalRoot;
    var first = fiberRoot && fiberRoot.current || key && root[key];
    if (!first) return [];
    if (first.stateNode && first.stateNode.current) first = first.stateNode.current;
    var fibers = new Set(), values = new Set(), clients = new Set();
    function inspect(value, depth) {
      if (!value || typeof value !== "object" || depth > 5 || values.has(value) || values.size >= 4096) return;
      values.add(value);
      try {
        if (typeof value.getQueryCache === "function" && typeof value.setQueryData === "function") {
          clients.add(value);
          return;
        }
        if (Object.prototype.toString.call(value) === "[object Map]") {
          value.forEach(function (node) { inspect(node, depth + 1); });
          return;
        }
        for (var field of ["value", "client", "queryClient", "scope", "node", "current", "memoizedState"]) {
          inspect(value[field], depth + 1);
        }
      } catch (e) {}
    }
    var pending = [{ fiber: first, depth: 0 }];
    while (pending.length && fibers.size < 10000) {
      var item = pending.pop(), fiber = item.fiber;
      if (!fiber || fibers.has(fiber) || item.depth > 80) continue;
      fibers.add(fiber);
      inspect(fiber.memoizedProps, 0);
      for (var hook = fiber.memoizedState, hi = 0; hook && hi < 100; hook = hook.next, hi++) {
        inspect(hook, 0);
      }
      var dependency = fiber.dependencies && fiber.dependencies.firstContext;
      for (var di = 0; dependency && di < 100; dependency = dependency.next, di++) {
        inspect(dependency.memoizedValue, 0);
      }
      pending.push({ fiber: fiber.sibling, depth: item.depth });
      pending.push({ fiber: fiber.child, depth: item.depth + 1 });
    }
    return Array.from(clients);
  }
  function hasModelList(data) {
    return data && Array.isArray(data.models) && data.models.every(function (model) {
      return model && typeof model === "object" && !Array.isArray(model);
    });
  }
  function patchSelectedModels(base, verifying) {
    if (!hasModelList(base) || !currentModels().names.length) return base;
    var list = base.models.slice();
    var changed = patchArray(list, true);
    var next = Object.assign({}, base, { models: list });
    for (var pair of [["max", "hasModelSupportingMaxReasoningEffort"], ["ultra", "hasModelSupportingUltraReasoningEffort"]]) {
      if (!Object.prototype.hasOwnProperty.call(base, pair[1])) continue;
      var effort = pair[0];
      var supported = list.some(function (model) {
        return (model.supportedReasoningEfforts || []).some(function (level) { return level.reasoningEffort === effort; });
      });
      if (next[pair[1]] !== supported) { next[pair[1]] = supported; changed = true; }
    }
    if (base.defaultModel) {
      var defaultModel = list.find(function (model) { return model.model === base.defaultModel.model; });
      // A cache may return a separate copy of the same default model.
      if (defaultModel && defaultModel !== base.defaultModel &&
          (!verifying || JSON.stringify(defaultModel) !== JSON.stringify(base.defaultModel))) {
        next.defaultModel = defaultModel;
        changed = true;
      }
    }
    return changed ? next : base;
  }
  function wrapModelSelect(originalSelect) {
    originalSelect = runtime.originals.get(originalSelect) || originalSelect;
    if (runtime.selectors.has(originalSelect)) return runtime.selectors.get(originalSelect);
    var wrapped = function () {
      var result = originalSelect.apply(this, arguments);
      if (runtime.disposed) return result;
      // A new desktop result shape must not break its own selector.
      try { return patchSelectedModels(result); } catch (e) { return result; }
    };
    runtime.originals.set(wrapped, originalSelect);
    runtime.selectors.set(originalSelect, wrapped);
    return wrapped;
  }
  function modelOptions(options) {
    if (!options || typeof options.select !== "function") return options;
    var select = isProviderModelQuery(options.queryKey)
      ? wrapModelSelect(options.select)
      : runtime.originals.get(options.select) || options.select;
    return select === options.select ? options : Object.assign({}, options, { select: select });
  }
  function restoreObserver(observer) {
    var saved = runtime.observers.get(observer);
    if (!saved || saved.restoring) return;
    saved.restoring = true;
    // Never roll back a method or selector installed by somebody else.
    for (var hook of saved.hooks) {
      try {
        if (observer[hook.key] !== hook.wrapped) continue;
        if (hook.own) observer[hook.key] = hook.original;
        else delete observer[hook.key];
      } catch (e) {}
    }
    try {
      var options = observer.options;
      var select = options && runtime.originals.get(options.select);
      if (select) {
        options = Object.assign({}, options, { select: select });
        var setter = saved.hooks.find(function (hook) { return hook.key === "setOptions"; });
        if (setter) setter.original.call(observer, options);
        else {
          observer.options = options;
          if (typeof observer.updateResult === "function") observer.updateResult();
        }
      }
    } catch (e) {}
    runtime.observers.delete(observer);
  }
  function patchObserver(observer) {
    if (!observer || !observer.options || !isProviderModelQuery(observer.options.queryKey)) return;
    var saved = runtime.observers.get(observer);
    if (saved && (saved.restoring || saved.updating)) return;
    if (!saved) {
      saved = { hooks: [] };
      runtime.observers.set(observer, saved);
      for (let key of ["setOptions", "getOptimisticResult"]) {
        let original = observer[key];
        if (typeof original !== "function") continue;
        let wrapped = function (options) {
          if (runtime.disposed || saved.restoring || runtime.observers.get(observer) !== saved) {
            return original.apply(this, arguments);
          }
          var args = Array.prototype.slice.call(arguments);
          args[0] = modelOptions(options);
          return original.apply(this, args);
        };
        saved.hooks.push({ key, original, wrapped, own: Object.prototype.hasOwnProperty.call(observer, key) });
        observer[key] = wrapped;
      }
    }
    var options = modelOptions(observer.options);
    if (options === observer.options) return;
    saved.updating = true;
    try {
      if (typeof observer.setOptions === "function") observer.setOptions(options);
      else {
        observer.options = options;
        if (typeof observer.updateResult === "function") observer.updateResult();
      }
    } finally {
      saved.updating = false;
    }
  }
  function patchQuery(query) {
    if (!query || !isProviderModelQuery(query.queryKey)) return;
    if (!Array.isArray(query.observers)) return;
    query.observers.forEach(function (observer) {
      try { patchObserver(observer); } catch (e) { restoreObserver(observer); }
    });
  }
  function attachQueryClient(client) {
    try {
      var cache = client.getQueryCache();
      if (!cache || typeof cache.getAll !== "function") return;
      var queries = cache.getAll();
      if (!Array.isArray(queries)) return;
      if (!runtime.clients.has(client)) {
        runtime.clients.set(client, null);
        if (typeof cache.subscribe === "function") {
          runtime.clients.set(client, cache.subscribe(function (event) {
            if (runtime.disposed || !event) return;
            if (event.type === "observerRemoved" && event.observer
                && (typeof event.observer.hasListeners !== "function" || !event.observer.hasListeners())) {
              restoreObserver(event.observer);
            } else if (event.type === "observerAdded" || event.type === "observerOptionsUpdated") {
              patchQuery(event.query);
            }
          }));
        }
      }
      queries.forEach(patchQuery);
    } catch (e) {}
  }
  function hasModelSelector(observer) {
    var options = observer.options;
    if (!options || !isProviderModelQuery(options.queryKey)) return false;
    var original = runtime.originals.get(options.select);
    return !!original && runtime.selectors.get(original) === options.select;
  }
  runtime.status = function () {
    var count = 0, verified = 0, hasModels = currentModels().names.length > 0;
    runtime.observers.forEach(function (_, observer) {
      try {
        if (!hasModelSelector(observer)) return;
        count++;
        // Verify the current result without invoking select or writing into the cache.
        if (!hasModels || typeof observer.getCurrentResult !== "function") return;
        var result = observer.getCurrentResult();
        if (!result || result.isError || result.isPending || result.isLoading || result.isPlaceholderData ||
            result.isSuccess === false || (result.status && result.status !== "success")) return;
        var data = result.data;
        if (hasModelList(data) && patchSelectedModels(data, true) === data) verified++;
      } catch (e) {}
    });
    var state = runtime.disposed ? "disposed" : !hasModels ? "no_models"
      : !runtime.clients.size ? "waiting_for_client" : !count ? "waiting_for_selector"
      : !verified ? "waiting_for_result" : "active";
    return { state, queryClients: runtime.clients.size, patchedObservers: count, verifiedObservers: verified };
  };
  // ---- 安装 ----
  // A later integration may own the accessor now. Preserve it on reinjection.
  var rootDescriptor = Object.getOwnPropertyDescriptor(window, "__STATSIG__");
  if (!rootDescriptor || "value" in rootDescriptor) installStatsigRootSetter();
  patchStatsigRoot(window.__STATSIG__ || globalThis.__STATSIG__);
  // Only known catalog URLs may change a JSON response. A running older installation
  // did not expose its original json method, so read the untouched body in that case.
  if (typeof Response !== "undefined" && Response.prototype && Response.prototype.json.__CODEX_TOOLS_PATCHED__ !== 3) {
    var previousJson = Response.prototype.json;
    var originalJson = previousJson.__CODEX_TOOLS_PATCHED__ === 2
      ? async function () { return JSON.parse(await this.text()); }
      : previousJson;
    var wrapped = async function () {
      var payload = await originalJson.apply(this, arguments);
      if (!this.url || this.ok === false || !payload || payload.error) return payload;
      try {
        var url = new URL(this.url);
        if ((url.protocol === "https:" || url.protocol === "http:")
            && /^\/(?:v1\/models|backend-api\/(?:codex\/)?models)\/?$/.test(url.pathname)) {
          patchContainer(payload);
        }
      } catch (e) {}
      return payload;
    };
    wrapped.__CODEX_TOOLS_PATCHED__ = 3;
    Response.prototype.json = wrapped;
  }
  // 周期重试：等 Statsig SDK 初始化、React Query 就绪
  if (window.__CODEX_TOOLS_MODEL_TIMER__) window.clearInterval(window.__CODEX_TOOLS_MODEL_TIMER__);
  function refreshClients(forceDiscovery) {
    runtime.clients.forEach(function (_, client) { attachQueryClient(client); });
    // A settings-only cache may appear before the local model selector.
    // Stop walking Fiber as soon as a usable selector is attached.
    if (!forceDiscovery) {
      for (var observer of runtime.observers.keys()) {
        try { if (hasModelSelector(observer)) return; } catch (e) {}
      }
    }
    try {
      findQueryClientsFromFiber().forEach(function (client) {
        if (!runtime.clients.has(client)) attachQueryClient(client);
      });
    } catch (e) {}
  }
  refreshClients(true);
  var startedAt = Date.now();
  var timer = window.setInterval(function () {
    if (runtime.disposed || Date.now() - startedAt > 6000) return window.clearInterval(timer);
    patchStatsigRoot(window.__STATSIG__ || globalThis.__STATSIG__);
    refreshClients(false);
  }, 100);
  runtime.timer = window.__CODEX_TOOLS_MODEL_TIMER__ = timer;
  var models = currentModels();
  window.__CODEX_TOOLS_MODEL_UNLOCKED__ = true;
  var diagnostics = runtime.status();
  var status = !models.names.length ? "no_models" : diagnostics.state === "active" ? "ok" : "pending";
  return { status, models: models.names.length, diagnostics };
})()"#;

#[cfg(test)]
#[path = "model_unlock_fast_mode_test.rs"]
mod fast_mode_cli_test;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_cdp::{PROBE_PORTS, probe_port};

    #[test]
    fn empty_catalog_guidance_respects_active_provider_sync_guard() {
        let running = empty_catalog_message(ActiveKind::Provider, true);
        assert!(running.contains("退出 Codex") && running.contains("同步模型"));
        assert!(!empty_catalog_message(ActiveKind::Provider, false).contains("退出"));
        assert!(!empty_catalog_message(ActiveKind::Official, true).contains("同步模型"));
        assert!(empty_catalog_message(ActiveKind::None, false).contains("添加 API 服务"));
    }
    use crate::models::{
        ActiveKind, ActiveState, CodexAuthCredential, CodexAuthTokens, OfficialAccountSource,
        ProviderAccountQuota, ProviderApiType, ProviderProfile, QuotaStatus, StoredOfficialAccount,
    };
    use futures_util::{SinkExt, StreamExt};
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use tokio_tungstenite::tungstenite::Message;

    fn provider(id: &str, model: &str) -> ProviderProfile {
        ProviderProfile {
            id: id.into(),
            name: "Provider".into(),
            base_url: "https://example.test/v1".into(),
            headers: BTreeMap::new(),
            timeout_secs: 30,
            enabled: true,
            active: false,
            model: model.into(),
            model_context_windows: Default::default(),
            context_window_override: None,
            available_models: if model.trim().is_empty() {
                Vec::new()
            } else {
                vec![model.to_string()]
            },
            selected_models: None,
            custom_models: Default::default(),
            models_dev_meta: Default::default(),
            api_type: ProviderApiType::Responses,
            api_key: Some("secret".into()),
            has_api_key: true,
            created_at: 0,
            updated_at: 0,
        }
    }

    fn provider_with_models(id: &str, model: &str, models: &[&str]) -> ProviderProfile {
        let mut provider = provider(id, model);
        provider.available_models = models.iter().map(|slug| slug.to_string()).collect();
        provider
    }

    fn test_catalog(provider: &ProviderProfile) -> Vec<CodexModelInfo> {
        let temp = tempfile::tempdir().unwrap();
        build_model_catalog_with_windows_for_provider(provider, temp.path())
    }

    fn efforts(model: &CodexModelInfo) -> Vec<&str> {
        model
            .supported_reasoning_levels
            .as_ref()
            .unwrap()
            .iter()
            .map(|level| level.effort.as_str())
            .collect()
    }

    #[test]
    fn fast_mode_requires_responses_and_never_uses_official_cached_tiers() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join("models_cache.json"),
            json!({"models": [{
                "slug": "gpt-6-astra",
                "service_tiers": [{"id": "priority", "name": "Fast", "description": ""}],
                "additional_speed_tiers": ["fast"]
            }]})
            .to_string(),
        )
        .unwrap();
        let mut p = provider("p", "gpt-6-astra");
        let undeclared = build_model_catalog_with_windows_for_provider(&p, temp.path());
        assert!(undeclared[0].service_tiers.is_empty());
        assert!(undeclared[0].additional_speed_tiers.is_empty());
        p.models_dev_meta.insert(
            "gpt-6-astra".into(),
            serde_json::from_value(json!({
                "serviceTiers": [{"id": "priority", "name": "Fast", "description": ""}]
            }))
            .unwrap(),
        );
        let declared = build_model_catalog_with_windows_for_provider(&p, temp.path());
        assert_eq!(declared[0].service_tiers[0].id, "priority");
        assert_eq!(declared[0].additional_speed_tiers, ["fast"]);
        assert!(declared[0].default_service_tier.is_none());
        p.api_type = ProviderApiType::Chat;
        let chat = build_model_catalog_with_windows_for_provider(&p, temp.path());
        assert!(chat[0].service_tiers.is_empty());
        assert!(chat[0].additional_speed_tiers.is_empty());
    }

    fn write_cache(home: &Path) {
        fs::write(
            home.join("models_cache.json"),
            json!({
                "models": [
                    {"slug": "gpt-6-astra", "default_reasoning_level": "ultra",
                     "supported_reasoning_levels": [
                         {"effort": "low"}, {"effort": "medium"}, {"effort": "high"},
                         {"effort": "xhigh"}, {"effort": "max"}, {"effort": "ultra"}
                     ]},
                    {"slug": "max-only", "supported_reasoning_levels": ["low", "max"]},
                    {"slug": "cache-only", "supported_reasoning_levels": ["ultra"]}
                ]
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn reasoning_cache_matches_exact_ids_without_adding_models_or_upgrading_defaults() {
        let temp = tempfile::tempdir().unwrap();
        write_cache(temp.path());
        let p = provider_with_models(
            "p",
            "",
            &[
                "gpt-6-astra",
                "max-only",
                "unknown",
                "Gpt-6-astra",
                "vendor/gpt-6-astra",
            ],
        );
        let catalog = build_model_catalog_with_windows_for_provider(&p, temp.path());
        assert_eq!(catalog.len(), 5);
        for model in &catalog {
            let expected: &[&str] = match model.slug.as_str() {
                "gpt-6-astra" => &["low", "medium", "high", "xhigh", "max", "ultra"],
                "max-only" => &["low", "max"],
                _ => DEFAULT_REASONING_LEVELS,
            };
            assert_eq!(efforts(model), expected);
            assert_eq!(model.default_reasoning_level.as_deref(), Some("low"));
        }
    }

    #[test]
    fn reasoning_persistent_works_without_an_official_login_for_known_responses_models() {
        let p = provider_with_models(
            "p",
            "",
            &[
                "gpt-6.3-astra",
                "openai/gpt-6.3-astra",
                "gpt-6.3-astra-other",
            ],
        );
        let catalog = test_catalog(&p);
        assert_eq!(catalog.len(), 3);
        for model in catalog {
            if model.slug == "gpt-6.3-astra-other" {
                assert_eq!(efforts(&model), DEFAULT_REASONING_LEVELS);
                assert_eq!(model.default_reasoning_level.as_deref(), Some("low"));
            } else {
                assert_eq!(efforts(&model), ASTRA_63_REASONING_LEVELS);
                assert_eq!(model.default_reasoning_level.as_deref(), Some("persistent"));
            }
            assert!(model.service_tiers.is_empty());
        }
    }

    #[test]
    fn reasoning_persistent_is_default_only_when_the_effective_catalog_supports_it() {
        let temp = tempfile::tempdir().unwrap();
        let mut p = provider_with_models("p", "", &["gpt-6.3-astra", "relay"]);
        fs::write(
            temp.path().join("models_cache.json"),
            json!({"models": [
                {"slug":"gpt-6.3-astra", "supported_reasoning_levels":["low","persistent"]},
                {"slug":"relay", "supported_reasoning_levels":[{"effort":"high"},{"effort":"persistent"}]}
            ]}).to_string(),
        ).unwrap();
        let cached = build_model_catalog_with_windows_for_provider(&p, temp.path());
        assert_eq!(efforts(&cached[1]), ["high", "persistent"]);
        assert_eq!(
            cached[1].default_reasoning_level.as_deref(),
            Some("persistent")
        );
        p.models_dev_meta.insert(
            "gpt-6.3-astra".into(),
            serde_json::from_value(json!({"supportedReasoningLevels":["low","high"]})).unwrap(),
        );
        p.models_dev_meta.insert(
            "relay".into(),
            serde_json::from_value(json!({
                "supportedReasoningLevels":["persistent","medium"],
                "defaultReasoningLevel":"medium"
            }))
            .unwrap(),
        );
        let catalog = build_model_catalog_with_windows_for_provider(&p, temp.path());
        assert_eq!(efforts(&catalog[0]), ["low", "high"]);
        assert_eq!(catalog[0].default_reasoning_level.as_deref(), Some("low"));
        assert_eq!(efforts(&catalog[1]), ["persistent", "medium"]);
        assert_eq!(
            catalog[1].default_reasoning_level.as_deref(),
            Some("persistent")
        );
    }

    #[test]
    fn reasoning_provider_declarations_override_cache_including_empty_lists() {
        let temp = tempfile::tempdir().unwrap();
        write_cache(temp.path());
        let mut p = provider("p", "gpt-6-astra");
        for (levels, declared_default, expected_default) in [
            (vec!["low", "max"], Some("max"), Some("max")),
            (vec!["low", "max"], Some("ultra"), Some("low")),
            (vec!["high", "max"], None, Some("high")),
            (vec![], Some("ultra"), None),
        ] {
            p.models_dev_meta.insert(
                "gpt-6-astra".into(),
                crate::models::ProviderModelsDevMeta {
                    supported_reasoning_levels: Some(levels.iter().map(|s| (*s).into()).collect()),
                    default_reasoning_level: declared_default.map(str::to_owned),
                    ..Default::default()
                },
            );
            let catalog = build_model_catalog_with_windows_for_provider(&p, temp.path());
            assert_eq!(efforts(&catalog[0]), levels);
            assert_eq!(
                catalog[0].default_reasoning_level.as_deref(),
                expected_default
            );
        }
    }

    #[test]
    fn reasoning_default_only_declaration_uses_the_effective_cached_levels() {
        let temp = tempfile::tempdir().unwrap();
        write_cache(temp.path());
        let mut p = provider("p", "gpt-6-astra");
        p.models_dev_meta.insert(
            "gpt-6-astra".into(),
            crate::models::ProviderModelsDevMeta {
                default_reasoning_level: Some("max".into()),
                ..Default::default()
            },
        );
        let catalog = build_model_catalog_with_windows_for_provider(&p, temp.path());
        assert_eq!(efforts(&catalog[0]).last(), Some(&"ultra"));
        assert_eq!(catalog[0].default_reasoning_level.as_deref(), Some("max"));
    }

    #[test]
    fn reasoning_cache_failures_preserve_the_four_level_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let p = provider("p", "gpt-6-astra");
        let path = temp.path().join("models_cache.json");
        let check = || {
            let catalog = build_model_catalog_with_windows_for_provider(&p, temp.path());
            assert_eq!(efforts(&catalog[0]), DEFAULT_REASONING_LEVELS);
        };
        check();
        for invalid in [
            "{",
            r#"{"models":{}}"#,
            r#"{"models":[{"slug":"gpt-6-astra","supported_reasoning_levels":["future-invalid"]}]}"#,
        ] {
            fs::write(&path, invalid).unwrap();
            check();
        }
        fs::File::create(&path)
            .unwrap()
            .set_len(MAX_MODEL_CACHE_BYTES + 1)
            .unwrap();
        check();
    }

    #[test]
    fn reasoning_catalog_uses_configured_home_and_does_not_modify_cache() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("data")).unwrap();
        write_cache(temp.path());
        let cache_path = temp.path().join("models_cache.json");
        let before = fs::read(&cache_path).unwrap();
        store
            .update(|state| {
                state.codex.home = temp.path().to_string_lossy().into_owned();
                Ok(())
            })
            .unwrap();
        store
            .connections_save_provider(provider("p", "gpt-6-astra"))
            .unwrap();
        store.activate("p").unwrap();
        let catalog = model_catalog(&store).unwrap();
        assert_eq!(efforts(&catalog[0]).last(), Some(&"ultra"));
        assert_eq!(fs::read(&cache_path).unwrap(), before);
        assert!(store.provider("p").unwrap().models_dev_meta.is_empty());
    }

    #[test]
    fn debug_launch_preflight_rejects_an_active_deactivated_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("data")).unwrap();
        let saved = store
            .save_official_account(&StoredOfficialAccount {
                id: String::new(),
                name: "停用账号".into(),
                remark: String::new(),
                account_id: "workspace-1".into(),
                email: "account@example.test".into(),
                credential: CodexAuthCredential {
                    auth_mode: "chatgpt".into(),
                    openai_api_key: None,
                    tokens: CodexAuthTokens {
                        id_token: String::new(),
                        access_token: "access-secret".into(),
                        refresh_token: String::new(),
                        account_id: "workspace-1".into(),
                    },
                    last_refresh: "2026-08-20T00:00:00Z".into(),
                },
                source: OfficialAccountSource::ProxyImport,
                expires_at: None,
                quota: ProviderAccountQuota {
                    status: QuotaStatus::Unauthorized,
                    error_code: Some(crate::official_quota::DEACTIVATED_WORKSPACE_CODE.into()),
                    ..Default::default()
                },
                created_at: 0,
                updated_at: 0,
            })
            .unwrap();
        store
            .connections_activate_official_account(&saved.id)
            .unwrap();

        let error = ensure_active_official_account_usable(&store, ActiveKind::Official)
            .expect_err("停用工作区必须在启动 Codex 前被拦截");

        assert!(error.to_string().contains("工作区已停用"));
    }

    #[test]
    fn built_catalog_is_valid_for_codex_cli_schema() {
        let catalog = test_catalog(&provider("provider", "deepseek-v4-pro"));
        // 只含当前服务商 `/models` 返回的模型，不含任何内置模型。
        assert_eq!(catalog.len(), 1);
        let deepseek = &catalog[0];
        assert_eq!(deepseek.slug, "deepseek-v4-pro");
        // CLI 要求 base_instructions 是字符串、supported_reasoning_levels 存在。
        assert!(
            deepseek
                .base_instructions
                .as_deref()
                .is_some_and(|s| !s.is_empty())
        );
        // 提示词不绑定具体模型版本（不写 GPT-5）。
        let instructions = deepseek.base_instructions.as_deref().unwrap();
        assert!(instructions.contains("You are Codex"));
        assert!(!instructions.contains("GPT-5"));
        assert!(
            deepseek
                .supported_reasoning_levels
                .as_ref()
                .is_some_and(|levels| !levels.is_empty())
        );
        assert_eq!(deepseek.visibility.as_deref(), Some("list"));
        assert_eq!(deepseek.context_window, Some(128_000));
        // 序列化后字段名必须与 CLI 一致（snake_case）。
        let value = serde_json::to_value(deepseek).unwrap();
        assert!(value.get("display_name").is_some());
        assert!(value.get("base_instructions").is_some());
        assert!(value.get("supported_reasoning_levels").is_some());
        assert!(value.get("displayName").is_none());
    }

    #[test]
    fn write_model_catalog_persists_file_and_returns_relative_path() {
        let temp = tempfile::tempdir().unwrap();
        let catalog = test_catalog(&provider("provider", "deepseek-v4-flash"));

        let relative = write_model_catalog(temp.path(), &catalog).unwrap();

        assert_eq!(
            relative,
            format!("{MODEL_CATALOG_DIR}/{MODEL_CATALOG_FILE}")
        );
        let path = temp.path().join(&relative);
        assert!(path.is_file());
        let value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let models = value["models"].as_array().unwrap();
        assert!(models.iter().any(|m| m["slug"] == "deepseek-v4-flash"));
        // 目录可被 Codex CLI 的 model_catalog_json 解析。
        assert!(models.iter().all(|m| {
            m.get("supported_reasoning_levels").is_some()
                && m.get("base_instructions")
                    .and_then(serde_json::Value::as_str)
                    .is_some()
        }));
    }

    #[test]
    fn provider_catalog_contains_only_provider_models() {
        let mut provider = provider_with_models(
            "provider",
            "deepseek-v4-pro",
            &["deepseek-v4-pro", "deepseek-v4-flash"],
        );
        // 手动窗口里即使有与 API 不一致的键（如 "5"），也不能产生模型。
        provider.model_context_windows = BTreeMap::from([
            ("deepseek-chat".into(), 131_072u64),
            ("5".into(), 200_000u64),
        ]);
        provider.models_dev_meta = BTreeMap::from([(
            "deepseek-v4-pro".into(),
            crate::models::ProviderModelsDevMeta {
                name: Some("DeepSeek V4 Pro".into()),
                context_window: Some(1_000_000),
                description: Some("百万 token 上下文旗舰模型".into()),
                ..Default::default()
            },
        )]);

        let catalog = test_catalog(&provider);
        let by_slug: BTreeMap<_, _> = catalog
            .iter()
            .map(|model| (model.slug.as_str(), model))
            .collect();

        // 只包含 /models 接口返回的可用模型；窗口键不产生模型。
        assert_eq!(by_slug.len(), 2);
        assert!(!by_slug.contains_key("deepseek-chat"));
        assert!(!by_slug.contains_key("5"));
        // models.dev 元数据精确匹配补充名称/窗口/简介。
        assert_eq!(by_slug["deepseek-v4-pro"].display_name, "DeepSeek V4 Pro");
        assert_eq!(by_slug["deepseek-v4-pro"].context_window, Some(1_000_000));
        assert_eq!(
            by_slug["deepseek-v4-pro"].description.as_deref(),
            Some("百万 token 上下文旗舰模型")
        );
        // 无元数据的模型用 slug、默认窗口、无简介。
        assert_eq!(
            by_slug["deepseek-v4-flash"].display_name,
            "deepseek-v4-flash"
        );
        assert_eq!(by_slug["deepseek-v4-flash"].context_window, Some(128_000));
        assert_eq!(by_slug["deepseek-v4-flash"].description, None);
        // 不包含任何内置 GPT / codex 模型。
        assert!(!by_slug.contains_key("gpt-5.6-sol"));
        assert!(!by_slug.contains_key("codex-latest"));
        assert!(!by_slug.contains_key("o4-mini"));
    }

    #[test]
    fn context_window_keys_never_create_models() {
        // 回归：之前窗口键会被当成模型（如用户手动填写的 "5"），
        // 现在只有 /models 接口返回的 id 才算模型。
        let mut provider = provider_with_models("provider", "", &["deepseek-v4-pro"]);
        provider.model_context_windows = BTreeMap::from([("5".into(), 200_000u64)]);

        let catalog = test_catalog(&provider);
        let slugs: Vec<_> = catalog.iter().map(|model| model.slug.as_str()).collect();
        assert_eq!(slugs, vec!["deepseek-v4-pro"]);
    }

    #[test]
    fn provider_catalog_api_model_uses_stored_window() {
        let mut provider =
            provider_with_models("provider", "deepseek-v4-pro", &["deepseek-v4-pro"]);
        provider.model_context_windows = BTreeMap::from([("deepseek-v4-pro".into(), 1_000_000u64)]);

        let catalog = test_catalog(&provider);
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].context_window, Some(1_000_000));
    }

    #[test]
    fn provider_catalog_context_window_override_wins_for_every_model() {
        let mut provider = provider_with_models("provider", "model-a", &["model-a", "model-b"]);
        provider.model_context_windows =
            BTreeMap::from([("model-a".into(), 128_000), ("model-b".into(), 256_000)]);
        provider.models_dev_meta = BTreeMap::from([(
            "model-b".into(),
            crate::models::ProviderModelsDevMeta {
                context_window: Some(512_000),
                ..Default::default()
            },
        )]);
        provider.context_window_override = Some(1_000_000);

        let catalog = test_catalog(&provider);
        assert_eq!(catalog.len(), 2);
        for model in catalog {
            assert_eq!(model.context_window, Some(1_000_000));
            assert_eq!(model.max_context_window, Some(1_000_000));
        }
    }

    #[test]
    fn legacy_default_model_never_creates_a_catalog_entry() {
        let mut provider = provider("provider", "legacy-manual-model");
        provider.available_models.clear();

        assert!(test_catalog(&provider).is_empty());
    }

    #[test]
    fn provider_catalog_filters_selected_models_to_available_ones() {
        let mut provider =
            provider_with_models("provider", "model-a", &["model-a", "model-b", "model-c"]);
        // 未设置选择时使用全部可用模型。
        let slugs = |provider: &ProviderProfile| {
            test_catalog(provider)
                .into_iter()
                .map(|model| model.slug)
                .collect::<Vec<_>>()
        };
        assert_eq!(slugs(&provider), vec!["model-a", "model-b", "model-c"]);

        // 只选择可用模型的子集。
        provider.selected_models = Some(vec!["model-c".into(), "model-a".into()]);
        assert_eq!(slugs(&provider), vec!["model-a", "model-c"]);

        // 选择列表中混入未同步/不可用的模型时应被过滤掉。
        provider.selected_models = Some(vec![
            "model-b".into(),
            "removed-model".into(),
            "model-a".into(),
        ]);
        assert_eq!(slugs(&provider), vec!["model-a", "model-b"]);

        // 显式空选择表示不写入任何模型。
        provider.selected_models = Some(Vec::new());
        assert!(slugs(&provider).is_empty());
    }
    #[test]
    fn custom_models_enter_catalog_without_selection() {
        // 未设置 selected_models 时，有效模型 = available_models ∪ custom_models。
        let mut provider = provider_with_models("provider", "model-a", &["model-a", "model-b"]);
        provider.custom_models = vec!["custom-1".into(), "custom-2".into()];

        let catalog = test_catalog(&provider);
        let slugs: Vec<_> = catalog.iter().map(|model| model.slug.as_str()).collect();
        // 目录按 slug 排序（内部 BTreeMap）。
        assert_eq!(slugs, vec!["custom-1", "custom-2", "model-a", "model-b"]);
        // 自定义模型无元数据：展示名用 slug、回退默认窗口。
        let custom = catalog
            .iter()
            .find(|model| model.slug == "custom-1")
            .unwrap();
        assert_eq!(custom.display_name, "custom-1");
        assert_eq!(custom.context_window, Some(128_000));
    }

    #[test]
    fn custom_models_respect_selected_models() {
        // 设置 selected_models 时只保留同时出现在有效集合（available ∪ custom）的项。
        let mut provider = provider_with_models("provider", "model-a", &["model-a", "model-b"]);
        provider.custom_models = vec!["custom-1".into()];
        provider.selected_models =
            Some(vec!["custom-1".into(), "custom-2".into(), "model-b".into()]);

        let catalog = test_catalog(&provider);
        let slugs: Vec<_> = catalog.iter().map(|model| model.slug.as_str()).collect();
        // custom-2 不在有效集合内，被过滤；custom-1 是自定义模型，被保留。
        assert_eq!(slugs, vec!["custom-1", "model-b"]);

        // 显式空选择表示不写入任何模型（含自定义）。
        provider.selected_models = Some(Vec::new());
        assert!(test_catalog(&provider).is_empty());
    }

    #[test]
    fn normalize_custom_models_drops_duplicates_and_blank() {
        // 重复、空白、与 available_models 重复的自定义模型都被规范化掉。
        let mut provider = provider_with_models("provider", "model-a", &["model-a"]);
        provider.custom_models = vec![
            "  custom-1  ".into(),
            "custom-1".into(),
            "".into(),
            "   ".into(),
            "model-a".into(),
        ];

        provider.normalize_and_validate().unwrap();
        assert_eq!(provider.custom_models, vec!["custom-1"]);
    }

    #[test]
    fn model_catalog_uses_only_active_provider() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("data")).unwrap();
        store
            .connections_save_provider(provider("provider-a", "deepseek-v4-pro"))
            .unwrap();
        store
            .connections_save_provider(provider("provider-b", "kimi-k2"))
            .unwrap();
        store.activate("provider-a").unwrap();

        let catalog = model_catalog(&store).unwrap();
        let slugs: Vec<_> = catalog.iter().map(|model| model.slug.as_str()).collect();
        // 只含激活服务商 provider-a 的模型，不合并其他服务商或内置模型。
        assert_eq!(slugs, vec!["deepseek-v4-pro"]);
        assert!(!slugs.contains(&"kimi-k2"));
        assert!(!slugs.contains(&"gpt-5.6-sol"));
        assert!(!slugs.contains(&"codex-latest"));
    }

    #[tokio::test]
    async fn catalog_writer_rereads_active_after_waiting_for_transaction_locks() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(temp.path().join("data")).unwrap());
        store
            .connections_save_provider(provider("provider-a", "model-a"))
            .unwrap();
        store
            .connections_save_provider(provider("provider-b", "model-b"))
            .unwrap();
        store.activate("provider-a").unwrap();
        let activation = Arc::new(ActivationLock::default());

        // 模拟激活事务持有统一锁并切到 B；目录写入口已开始排队，但只能在
        // 激活提交并释放锁后读取，因此不能携带旧的 A 目录继续写入。
        let model_transaction = activation.2.lock().await;
        let activation_guard = activation.0.lock().await;
        let waiting_store = store.clone();
        let waiting_activation = activation.clone();
        let writer = tokio::spawn(async move {
            let context = model_catalog_write_context(&waiting_store, &waiting_activation)
                .await
                .unwrap();
            (
                context.active_kind,
                context
                    .catalog
                    .into_iter()
                    .map(|model| model.slug)
                    .collect::<Vec<_>>(),
            )
        });
        tokio::task::yield_now().await;
        store.activate("provider-b").unwrap();
        drop(activation_guard);
        drop(model_transaction);

        let (kind, models) = writer.await.unwrap();
        assert!(matches!(kind, ActiveKind::Provider));
        assert_eq!(models, vec!["model-b"]);
    }

    #[test]
    fn model_catalog_is_empty_for_official_or_no_active_source() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("data")).unwrap();
        // 未激活任何服务。
        assert!(model_catalog(&store).unwrap().is_empty());
        // 官方 OpenAI：不注入默认 GPT 模型。
        store
            .update(|state| {
                state.active = ActiveState {
                    kind: ActiveKind::Official,
                    provider_id: None,
                    account_id: None,
                    ..ActiveState::default()
                };
                Ok(())
            })
            .unwrap();
        assert!(model_catalog(&store).unwrap().is_empty());
    }

    #[test]
    fn catalog_serializes_to_valid_snake_case_json() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("data")).unwrap();
        store
            .connections_save_provider(provider("provider", "deepseek-v4-pro"))
            .unwrap();
        store.activate("provider").unwrap();
        let catalog = model_catalog(&store).unwrap();
        let value = serde_json::to_value(json!({ "models": catalog })).unwrap();
        let first = &value["models"][0];
        assert!(first.get("slug").is_some());
        assert!(first.get("display_name").is_some());
        assert!(first.get("displayName").is_none());
    }

    #[test]
    fn unlock_script_contains_required_patch_markers() {
        assert!(UNLOCK_SCRIPT.contains("Response.prototype.json"));
        assert!(UNLOCK_SCRIPT.contains("107580212"));
        assert!(UNLOCK_SCRIPT.contains("__CODEX_TOOLS_MODEL_UNLOCKED__"));
        assert!(UNLOCK_SCRIPT.contains("available_models"));
        assert!(UNLOCK_SCRIPT.contains("hiddenModels"));
    }

    #[tokio::test]
    async fn inject_exchanges_catalog_script_and_verification() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        let listener = loop {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            if !PROBE_PORTS.contains(&listener.local_addr().unwrap().port()) {
                break listener;
            }
        };
        let port = listener.local_addr().unwrap().port();
        let expected_ws_url = format!("ws://127.0.0.1:{port}/devtools/page/abc");

        let server = tokio::spawn(async move {
            // 1) /json 探测：返回 Codex 页面目标。
            let (mut probe, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0_u8; 4096];
            loop {
                let read = probe.read(&mut buf).await.unwrap();
                request.extend_from_slice(&buf[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let body = format!(
                r#"[{{"id":"page-1","type":"page","url":"app://-/index.html","webSocketDebuggerUrl":"{expected_ws_url}"}}]"#
            );
            probe
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            drop(probe);
            // 一次注入内完成目录更新与校验。
            let mut received = Vec::new();
            loop {
                let (ws_stream, _) = listener.accept().await.expect("server: accept ws failed");
                let mut socket = accept_async(ws_stream)
                    .await
                    .expect("server: handshake failed");
                if let Some(Ok(Message::Text(text))) = socket.next().await {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    let expression = value
                        .pointer("/params/expression")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    received.push(expression.to_string());
                    let reply = json!({
                        "id": 1,
                        "result": {"result": {"type": "object", "value": {"status": "ok", "models": 3, "diagnostics":{"state":"active"}}}}
                    });
                    socket.send(Message::Text(reply.to_string())).await.unwrap();
                }
                if !received.is_empty() {
                    break;
                }
            }
            received
        });

        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("data")).unwrap();
        store
            .connections_save_provider(provider("provider", "deepseek-v4-pro"))
            .unwrap();
        store.activate("provider").unwrap();
        let catalog = model_catalog(&store).unwrap();
        let ws_url = probe_port(port).await.unwrap();
        let result = inject(port, &ws_url, &catalog).await.unwrap();

        assert!(result.injected);
        assert_eq!(result.port, port);
        assert!(result.message.contains("解锁"));

        let received = server.await.unwrap();
        assert_eq!(received.len(), 1);
        assert!(received[0].contains("__CODEX_TOOLS_MODEL_CATALOG__"));
        assert!(received[0].contains("deepseek-v4-pro"));
        assert!(received[0].contains("Response.prototype.json"));
        assert!(
            received[0].find("restart_required")
                < received[0].find("window.__CODEX_TOOLS_MODEL_CATALOG__ =")
        );
    }

    #[test]
    fn model_state_never_claims_success_from_injection_alone() {
        let provider = ActiveKind::Provider;
        assert_eq!(
            model_state(provider, false, true, Some("active"), false),
            "unconfirmed"
        );
        assert_eq!(
            model_state(provider, false, true, Some("waiting_for_selector"), true),
            "waiting"
        );
        assert_eq!(
            model_state(provider, false, false, Some("active"), true),
            "idle"
        );
        assert_eq!(
            model_state(provider, false, true, Some("active"), true),
            "active"
        );
        assert_eq!(model_state(provider, true, false, None, false), "empty");
        assert_eq!(
            model_state(ActiveKind::Official, true, false, None, false),
            "official"
        );
    }
    #[test]
    fn pending_unlock_points_to_an_action_that_can_resolve_each_state() {
        let client = unlock_warning(Some("waiting_for_client")).unwrap();
        assert_eq!(client, "请等待 Codex 加载完成。");
        assert_eq!(
            unlock_warning(Some("waiting_for_selector")),
            Some("请打开 Codex 的模型选择器。")
        );
        assert!(
            unlock_warning(Some("waiting_for_result"))
                .unwrap()
                .contains("刷新状态")
        );
        assert!(unlock_warning(Some("active")).is_none());
    }

    #[tokio::test]
    async fn status_reports_running_without_debug_port() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("data")).unwrap();
        store
            .connections_save_provider(provider("provider", "deepseek-v4-pro"))
            .unwrap();
        store.activate("provider").unwrap();

        let status = status(&store).await.unwrap();

        // 不依赖真实安装：只校验结构与目录内容的一致性，避免被环境中的
        // Codex 调试实例干扰。
        assert_eq!(status.models, vec!["deepseek-v4-pro"]);
        assert_eq!(status.model_count, status.models.len());
    }

    #[test]
    fn unlock_without_debug_port_returns_actionable_error() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("data")).unwrap();
        store
            .connections_save_provider(provider("provider", "deepseek-v4-pro"))
            .unwrap();
        store.activate("provider").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        // 端口 1 通常不可连接，用来验证“未找到调试端口”的错误提示。
        let result = runtime.block_on(unlock_on(&store, &ActivationLock::default(), &[1]));

        assert!(result.is_err());
        let message = result.unwrap_err().to_string();
        assert!(message.contains("调试端口") && message.contains("启动调试实例"));
    }
}
