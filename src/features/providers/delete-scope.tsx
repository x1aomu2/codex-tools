import type { DeletePlan } from "./connection-deletion"

export function DeleteScope({ plan }: { plan: DeletePlan }) {
  return (
    <div className="max-h-[35vh] min-w-0 space-y-2 overflow-y-auto text-sm [overflow-wrap:anywhere]">
      <ul aria-label="将删除的连接" className="space-y-1">
        {plan.targets.map((t) => (
          <li key={t.id}>
            {t.label}
            {t.active ? "（当前连接）" : ""}
          </li>
        ))}
      </ul>
      {plan.fallbacks.length > 0 && (
        <div className="text-muted-foreground">
          先切换至“{plan.fallbacks[0]!.label}”。
          {plan.fallbacks.length > 1 && (
            <details>
              <summary className="cursor-pointer">
                若不可用，将依次尝试其他 {plan.fallbacks.length - 1} 个连接
              </summary>
              <ol className="list-decimal pl-5">
                {plan.fallbacks.slice(1).map((item) => (
                  <li key={item.kind + item.id}>{item.label}</li>
                ))}
              </ol>
            </details>
          )}
        </div>
      )}
    </div>
  )
}
