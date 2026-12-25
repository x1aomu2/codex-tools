import { describe, expect, it } from "vitest"
import { formatRange, isSingleDay } from "@/lib/format"
import { customRange, localMinute, periodRange } from "./period"

describe("usage periods", () => {
  it("resolves yesterday at local midnights, including year boundaries", () => {
    const now = new Date(2026, 0, 1, 14, 30)
    const yesterday = periodRange("yesterday", now)
    expect(yesterday).toEqual({
      startAtMs: new Date(2025, 11, 31).getTime(),
      endAtMs: new Date(2026, 0, 1).getTime(),
    })
    expect(isSingleDay(yesterday)).toBe(true)
    expect(periodRange(1, now).startAtMs).toBe(yesterday.endAtMs)
    expect(now.getDate()).toBe(1)
  })

  it("round-trips local boundaries and keeps a custom range fixed after midnight", () => {
    const day = periodRange(1, new Date(2026, 2, 8, 12))
    expect(localMinute(day.startAtMs)).toBe("2026-03-08T00:00")
    expect(localMinute(day.endAtMs - 1)).toBe("2026-03-08T23:59")
    expect(customRange("2026-03-08T00:00", "2026-03-08T23:59")).toEqual(day)
    expect(periodRange(day, new Date(2026, 2, 9))).toBe(day)
  })

  it("includes the last minute without spilling into the next day", () => {
    const range = customRange("2026-01-01T23:59", "2026-01-01T23:59")
    if (typeof range === "string") throw new Error(range)
    expect(range.endAtMs - range.startAtMs).toBe(60_000)
    expect(isSingleDay(range)).toBe(true)
    expect(formatRange(range)).toContain("23:59")
    expect(isSingleDay({ ...range, endAtMs: range.endAtMs + 1 })).toBe(false)
  })

  it("shows both boundaries for cross-year partial days", () => {
    const range = customRange("2025-12-31T23:45", "2026-01-01T00:05")
    if (typeof range === "string") throw new Error(range)
    expect(formatRange(range)).toBe("2025/12/31 23:45 – 2026/01/01 00:05")
  })

  it("rejects invalid or reversed dates and matches the ledger's 366-day limit", () => {
    const start = "2024-01-01T00:00"
    expect(customRange(start, "")).toContain("有效")
    expect(customRange(start, "2024-02-30T00:00")).toContain("有效")
    expect(customRange(start, "2023-12-31T23:59")).toContain("早于")
    expect(customRange(start, "2024-12-31T23:59")).toBeTypeOf("object")
    expect(customRange(start, "2025-01-01T00:00")).toContain("366")
  })
})
