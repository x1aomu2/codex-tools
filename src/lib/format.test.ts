import { describe, expect, it } from "vitest"

import {
  cacheHitRate,
  formatDate,
  formatPercent,
  formatTokens,
  formatUsd,
  tokenInput,
} from "@/lib/format"

describe("format helpers", () => {
  it("keeps cached token details inside the reported total input", () => {
    expect(
      tokenInput({
        inputTokens: 100,
        cachedInputTokens: 20,
        cacheWriteInputTokens: 5,
        outputTokens: 30,
        reasoningOutputTokens: 10,
        totalTokens: 165,
      })
    ).toBe(100)
  })

  it("calculates and formats cache hit rate from total input", () => {
    const rate = cacheHitRate({
      inputTokens: 100,
      cachedInputTokens: 25,
      cacheWriteInputTokens: 5,
      outputTokens: 10,
      reasoningOutputTokens: 0,
      totalTokens: 110,
    })
    expect(rate).toBe(25)
    expect(formatPercent(rate)).toBe("25.0%")
    expect(cacheHitRate()).toBeUndefined()
  })

  it("uses a compact token label", () => {
    expect(formatTokens(12_400)).toContain("万")
  })

  it.each([
    [0, "$0.00"],
    [4_999, "$0.00"],
    [5_000, "$0.01"],
    [100_000, "$0.10"],
    [1_184_300, "$1.18"],
    [1_461_358_500, "$1,461.36"],
  ] as const)(
    "formats %i microdollars to two decimal places",
    (amount, usd) => {
      expect(formatUsd(amount)).toBe(usd)
    }
  )

  it("formats invalid timestamps as unavailable", () => {
    expect(formatDate(Number.POSITIVE_INFINITY)).toBe("—")
    expect(formatDate(Number.MAX_VALUE)).toBe("—")
  })
})
