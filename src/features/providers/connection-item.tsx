import { memo, type ReactNode } from "react"
import {
  Delete02Icon,
  Edit02Icon,
  MoreHorizontalIcon,
} from "@hugeicons/core-free-icons"
import { HugeiconsIcon } from "@hugeicons/react"

import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu"
import {
  Item,
  ItemActions,
  ItemContent,
  ItemDescription,
  ItemFooter,
  ItemHeader,
  ItemTitle,
} from "@/components/ui/item"
import { Spinner } from "@/components/ui/spinner"
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip"

import { type ConnectionKind } from "./connection-utils"

export type PendingAction = {
  action:
    "activate" | "delete" | "quota" | "login" | "test" | "models" | "remark"
  id: string
}

export type MoreAction = {
  icon: Parameters<typeof HugeiconsIcon>[0]["icon"]
  label: string
  onSelect: () => void
}

export const ConnectionItem = memo(function ConnectionItem({
  kind,
  id,
  name,
  description,
  active,
  canView,
  selected,
  unavailable,
  unavailableLabel,
  activateDisabled = false,
  frozen,
  pending,
  onView,
  onActivate,
  onEdit,
  onDelete,
  moreActions,
}: {
  kind: ConnectionKind
  id: string
  name: string
  description: ReactNode
  active: boolean
  canView: boolean
  selected: boolean
  unavailable: boolean
  unavailableLabel: string
  activateDisabled?: boolean
  frozen: boolean
  pending?: PendingAction
  onView: () => void
  onActivate: () => void
  onEdit: () => void
  onDelete: () => void
  moreActions: MoreAction[]
}) {
  const activating = pending?.action === "activate" && pending.id === id
  const rowPending = pending?.id === id

  return (
    <Item
      size="sm"
      variant="row"
      className="items-start gap-1.5 border-border py-3"
      aria-label={`${kind === "account" ? "账号" : "API 服务"} ${name}`}
    >
      <ItemHeader className="min-h-5 items-start">
        <ItemTitle
          className={
            kind === "account"
              ? "line-clamp-none min-w-0 flex-1 break-words whitespace-normal"
              : "min-w-0 flex-1"
          }
        >
          {name}
        </ItemTitle>
        <ItemActions className="max-w-[45%] flex-wrap justify-end gap-1 self-start">
          {active && <Badge>当前</Badge>}
          {selected && !active && (
            <span className="text-xs text-muted-foreground">正在查看</span>
          )}
          {unavailable && (
            <Badge variant="destructive">{unavailableLabel}</Badge>
          )}
        </ItemActions>
      </ItemHeader>
      <ItemContent
        title={typeof description === "string" ? description : undefined}
        className="basis-full"
      >
        {typeof description === "string" ? (
          <ItemDescription>{description}</ItemDescription>
        ) : (
          <div
            data-slot="item-description"
            className="min-w-0 text-left text-sm font-normal text-muted-foreground"
          >
            {description}
          </div>
        )}
      </ItemContent>
      <ItemFooter className="justify-end gap-1.5">
        {canView && !selected ? (
          <Button
            type="button"
            size="xs"
            variant="ghost"
            className="mr-auto"
            disabled={frozen}
            onClick={onView}
          >
            查看
          </Button>
        ) : (
          <span
            aria-hidden="true"
            className="mr-auto inline-flex h-6 min-w-8"
          />
        )}
        {!active && (
          <Button
            type="button"
            size="xs"
            variant="outline"
            disabled={frozen || activateDisabled}
            aria-busy={activating}
            onClick={onActivate}
          >
            {activating && <Spinner data-icon="inline-start" />}
            设为当前
          </Button>
        )}
        <Tooltip>
          <TooltipTrigger
            render={
              <Button
                type="button"
                size="icon-xs"
                variant="ghost"
                aria-label={`编辑${kind === "account" ? "账号" : "服务"}：${name}`}
                disabled={frozen}
                onClick={onEdit}
              />
            }
          >
            <HugeiconsIcon icon={Edit02Icon} />
          </TooltipTrigger>
          <TooltipContent>编辑</TooltipContent>
        </Tooltip>
        <Tooltip>
          <TooltipTrigger
            render={
              <Button
                type="button"
                size="icon-xs"
                variant="ghost"
                className="text-muted-foreground hover:text-destructive"
                aria-label={`删除${kind === "account" ? "账号" : "服务"}：${name}`}
                disabled={frozen}
                onClick={onDelete}
              />
            }
          >
            <HugeiconsIcon icon={Delete02Icon} />
          </TooltipTrigger>
          <TooltipContent>删除</TooltipContent>
        </Tooltip>
        <DropdownMenu>
          <DropdownMenuTrigger
            render={
              <Button
                type="button"
                size="icon-xs"
                variant="ghost"
                aria-label={`更多管理操作：${name}`}
                title={`更多管理操作：${name}`}
                disabled={frozen}
              />
            }
          >
            {rowPending && !activating && pending?.action !== "delete" ? (
              <Spinner />
            ) : (
              <HugeiconsIcon icon={MoreHorizontalIcon} />
            )}
          </DropdownMenuTrigger>
          <DropdownMenuContent align="end">
            <DropdownMenuGroup>
              {moreActions.map((action) => (
                <DropdownMenuItem
                  key={action.label}
                  disabled={frozen}
                  onClick={action.onSelect}
                >
                  <HugeiconsIcon icon={action.icon} />
                  {action.label}
                </DropdownMenuItem>
              ))}
            </DropdownMenuGroup>
          </DropdownMenuContent>
        </DropdownMenu>
      </ItemFooter>
    </Item>
  )
})

export const EmptyConnectionItem = memo(function EmptyConnectionItem({
  label,
}: {
  label: string
}) {
  return (
    <Item size="xs" variant="row">
      <ItemContent>
        <ItemDescription>{label}</ItemDescription>
      </ItemContent>
    </Item>
  )
})
