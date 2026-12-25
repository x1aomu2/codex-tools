import { useState } from "react"
import { Button } from "@/components/ui/button"
import { Field, FieldError, FieldLabel } from "@/components/ui/field"
import { Input } from "@/components/ui/input"
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group"
import {
  customRange,
  localMinute,
  periodRange,
  type UsagePeriod,
} from "./period"

const options = [
  [1, "今天"],
  ["yesterday", "昨天"],
  [7, "7 天"],
  [30, "30 天"],
  ["custom", "自定义"],
] as const

export function UsagePeriodField({
  period,
  onChange,
  onApply,
}: {
  period: UsagePeriod
  onChange: (period: UsagePeriod) => void
  onApply: () => void
}) {
  const [editing, setEditing] = useState(false)
  const [error, setError] = useState("")
  const custom = editing || typeof period === "object"
  const initial = custom ? periodRange(period) : null

  return (
    <>
      <Field>
        <FieldLabel id="usage-period">时间范围</FieldLabel>
        <ToggleGroup
          aria-labelledby="usage-period"
          variant="outline"
          spacing={0}
          value={[custom ? "custom" : String(period)]}
          onValueChange={([value]) => {
            const choice = options.find(([key]) => String(key) === value)?.[0]
            if (!choice) return
            setError("")
            setEditing(choice === "custom")
            if (choice !== "custom") onChange(choice)
          }}
        >
          {options.map(([value, label]) => (
            <ToggleGroupItem
              key={value}
              value={String(value)}
              className="flex-1"
            >
              {label}
            </ToggleGroupItem>
          ))}
        </ToggleGroup>
      </Field>
      {initial && (
        <form
          className="flex flex-col gap-3"
          onChange={() => setError("")}
          onSubmit={(event) => {
            event.preventDefault()
            const data = new FormData(event.currentTarget)
            const range = customRange(
              String(data.get("start")),
              String(data.get("end"))
            )
            if (typeof range === "string") {
              setError(range)
              return
            }
            onChange(range)
            onApply()
          }}
        >
          <Field>
            <FieldLabel htmlFor="usage-start">开始时间</FieldLabel>
            <Input
              id="usage-start"
              name="start"
              type="datetime-local"
              required
              defaultValue={localMinute(initial.startAtMs)}
              className="text-sm tabular-nums dark:scheme-dark"
            />
          </Field>
          <Field>
            <FieldLabel htmlFor="usage-end">结束时间</FieldLabel>
            <Input
              id="usage-end"
              name="end"
              type="datetime-local"
              required
              defaultValue={localMinute(initial.endAtMs - 1)}
              className="text-sm tabular-nums dark:scheme-dark"
            />
            <FieldError>{error}</FieldError>
          </Field>
          <Button type="submit">应用时间范围</Button>
        </form>
      )}
    </>
  )
}
