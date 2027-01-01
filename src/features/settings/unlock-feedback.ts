import type { ActionFeedback } from "@/hooks/use-async-action"
import type { ModelUnlockResult, ModelUnlockStatus } from "@/types"

export function unlockLabel(status: ModelUnlockStatus | ModelUnlockResult) {
  switch (status.state) {
    case "official":
      return "无需解锁"
    case "empty":
      return "暂无可解锁模型"
    case "active":
      return `已解锁 ${status.modelCount} 个模型`
    case "waiting":
      return "等待模型列表"
    case "unconfirmed":
      return "模型状态待确认"
    case "debug_failed":
      return "调试连接失败"
    case "unlock_failed":
      return "模型解锁失败"
    default:
      return status.injected ? "脚本已加载，等待模型列表" : "解锁脚本未加载"
  }
}

export function launchFeedback(result: ModelUnlockResult): ActionFeedback {
  const title =
    result.launch === "reused"
      ? "已连接运行中的 Codex"
      : result.launch === "launched"
        ? "Codex 已启动"
        : "已收到 Codex 启动结果"
  const failed =
    result.state === "debug_failed" || result.state === "unlock_failed"
  return {
    title: failed ? title + "，" + unlockLabel(result) : title,
    description:
      failed || !result.state
        ? result.message
        : result.state === "active"
          ? unlockLabel(result)
          : result.state === "waiting"
            ? unlockLabel(result) + "。" + result.message
            : result.message,
    type:
      failed || result.state === "unconfirmed"
        ? "warning"
        : result.state === "waiting" || !result.launch
          ? "info"
          : "success",
  }
}
