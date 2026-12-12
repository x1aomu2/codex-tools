# 官方订阅本机用量与速度计价设计

资料核对日期为 2026 年 12 月 12 日。本文记录正在落地的设计，功能状态和测试结果以实际代码与验收结果为准。

## 结论

官方速度明细仅统计已确认通过 `openai_oauth` 或 `proxy_import` 激活的官方登录账户。第三方 API、API Key 和仅根据来源推测归属的事件不进入官方速度明细，现有 API 美元计价规则保持原样。用量明细按模型或账号展示请求次数、原始 Token 和美元参考费用，点开后可查看官方账号各速度档位的用量和套餐倍率。

日志通常能告诉我们用户设置了什么速度，但不足以逐笔证明实际服务速度、具体扣费来源和实收金额。因此界面需要明确标出数据来源及估算状态，最终实扣以官方用量或账单为准。

设置快照包含 `service_tier`，用量事件包含 Token 及部分套餐和余额快照。线程设置可能在会话中途变化，因此需要按事件关联当时的设置。日志不足以逐笔确认实收金额、扣费来源或实际服务档位。官方协议将线程设置和用量快照分开定义。[线程设置协议](https://github.com/openai/codex/blob/main/codex-rs/protocol/src/protocol.rs#L2402-L2428) [用量协议](https://github.com/openai/codex/blob/main/codex-rs/protocol/src/protocol.rs#L2570-L2648)

## 官方速度计价

下表是核对日的示例，倍率均以同一模型的 Standard 为 1 倍。具体支持情况取决于模型、账号、工作区权限和生效日期。完整模型及当日倍率应以[官方价格表](https://learn.chatgpt.com/docs/pricing?codex-pricing-speed=fast)为准。

| 速度与模型 | 套餐内用量倍率 | 已购积分或符合条件的企业按量计费倍率 |
| --- | --- | --- |
| Standard | 1 倍 | 1 倍 |
| Fast，GPT-6.3 Astra、GPT-6.2 Astra 和 GPT-6.2 Sol | 2 倍 | 2 倍 |
| Fast，GPT-6.1 Sol、GPT-6.1 Terra、GPT-6 Astra、GPT-6 Sol 和 GPT-6 Luna | 2.5 倍 | 2 倍 |
| Ultrafast，GPT-6.2 Astra 和 GPT-6.2 Sol | 6 倍 | 截至 2027 年 2 月 28 日（含当日）为 3 倍，2027 年 3 月 1 日太平洋时间起为 6 倍 |
| Ultrafast，GPT-6 Astra 和 GPT-6.1 Sol | 8 倍 | 6 倍 |

其他模型的 Fast 倍率应按官方表逐项校验，不能套用同一倍率。Business Standard 和 Premium 席位的 Fast 活动截至 2026 年 12 月 31 日，套餐用量及工作区积分按 Standard 费率计算，活动范围不能扩展到其他套餐。[Business 活动说明](https://help.openai.com/en/articles/20001275-chatgpt-work-and-codex)

速度档位、模型与推理强度分别记录，推理强度不能当作速度倍率。OpenAI API 使用独立价格。本次不新增 API 或第三方的速度计价。[API Fast 说明](https://help.openai.com/en/articles/11647665-fast-mode-faq)

Codex 的档位定义中，明确设置的 `default` 对应 Standard，`priority` 和 `fast` 对应 Fast，`flex` 为独立档位。缺失值不能直接等同于明确设置的 `default`。[Codex 档位定义](https://github.com/openai/codex/blob/main/codex-rs/protocol/src/config_types.rs#L499-L524)

## 应展示的数字

| 显示项 | 含义与边界 |
| --- | --- |
| 原始 Token | 分别展示输入、缓存输入、输出与总量，速度倍率不会改变原始 Token 数。 |
| 套餐倍率 | 在官方速度详情中展示同模型相对 Standard 的套餐用量倍率。没有依据时不把积分或美元换算成实际额度百分比。 |
| 美元参考费用 | 使用已有事件的 API 参考费用汇总。部分计价、未定价和零价分别显示，套餐倍率不再乘到该金额上。 |
| 档位依据 | 详情展示账号或模型、速度、Token、请求次数以及实际档位与设置档位的信息。仅有设置时标记为按设置估算。 |

对于支持的 Enterprise 和 Edu 工作区，[官方 Analytics](https://help.openai.com/en/articles/20001478-reviewing-work-and-codex-usage-and-using-personal-analytics-in-chatgpt-desktop) 可在 7 天或 30 天范围内按速度查看用量。Top chats 显示会话全期估算，可能不包含子代理等用量，不能当作逐笔账单。

个人套餐达到包含额度后可用购买的积分继续使用。多个产品可能共用积分余额，不能把两次余额快照的差额归给某一次请求。ChatGPT 登录时的 auto-review 安全检查免费，能够明确识别的此类检查应从订阅计价中排除并保留原始 Token，普通代码审查仍按适用规则计价。[个人积分说明](https://help.openai.com/en/articles/12642688-using-credits-for-flexible-usage-in-chatgpt-personal-plans)

后台积分计算参考示例中，GPT-6.3 Astra 输入 10,000 Token，其中 8,000 为缓存输入，输出 1,000 Token，总量为 11,000。按官方每百万 Token 的 Standard 积分价，未缓存输入、缓存输入、输出分别为 200、10、1,000 积分，则 `2000 × 200 / 1000000 + 8000 × 10 / 1000000 + 1000 × 1000 / 1000000 = 1.48` 积分。符合 2 倍规则时 Fast 试算为 2.96 积分。该例假设全部用积分且无特殊活动，不代表真实扣费，也不在界面展示。推理 Token 如已包含在输出中不再重复计数，订阅积分计费没有单独缓存写入费。[官方积分价](https://learn.chatgpt.com/docs/pricing?codex-pricing-speed=fast)

## 记录、分组和展示

订阅用量记录保留速度、事件时间和证据，按线程生效设置关联用量。子代理按自身线程的设置处理，不直接采用父线程快照。仅有设置时标记“按设置估算”，缺失则显示“未知”。历史记录不能用当前设置回填。累计用量跨档时不能把整个累计差额记到最后一档，无法可靠拆分的部分应单独标为未知。

现有 `UsageOverview` 携带订阅行。用量明细按模型或账号汇总，详情在对应行中展示官方账号的速度拆分。每个档位的美元参考费用沿用已有事件费用汇总，不将积分换算为美元。同一会话中途切换速度时按事件拆分汇总。混合来源的模型行只在汇总中计入一次，官方速度详情仅展示其中的官方部分。未知档位保留原值并单独汇总，`auto`、`flex` 和自定义档位不套用 Fast 倍率。未知套餐或档位、缺失合同以及部分用量均不编造计费。

## 数据与计价设计

在 [usage_log.rs](../src-tauri/src/usage_log.rs) 解析线程速度设置，复用 [local_usage.rs](../src-tauri/src/local_usage.rs) 中的增量读取、去重、账号激活历史与事件键。订阅事件存入独立的 `subscription_usage` 表，游标通过 `speed_state` 保存速度状态，价格历史存入 `subscription_catalogs`。现有[用量页面](../src/features/usage/usage-page.tsx)在明细中展示官方速度信息。

订阅价目以 [Codex 官方可读价目](https://learn.chatgpt.com/docs/pricing.md)中的速度与积分表为依据，按事件发生时的套餐和日期选择版本。内置基线从 2026 年 12 月 11 日 UTC 起生效，此前没有有效快照的事件不估价。新版本不会追溯覆盖旧账。Business 优惠在官方未明示时区时按 UTC 处理，Ultrafast 活动按太平洋时间处理。活动过期后不自动延长。

重算沿用原采集起点和 90 天保留范围。可重放的日志按原事件键安全重算，缺失原始日志时保留已有账本并标出未知。积分不得写入 `estimated_cost_microusd`，避免影响 `estimate_account_quota` 的美元估算。账户区间差额不能分摊到单笔。

## 验收

使用临时账本和模拟日志验证 Standard、Fast、Ultrafast、同一会话切档、子代理独立设置及未知档位。验证官方激活和来源猜测的边界、账号切换、缓存输入、推理输出不重复、活动起止边界和历史价格选择。升级或重复重算不得产生重复事件，源日志缺失时旧账仍可查看。订阅积分、API 美元和原始 Token 不混加，无法确认实扣时明确显示估算或未知。本文不作为测试通过的证明。
