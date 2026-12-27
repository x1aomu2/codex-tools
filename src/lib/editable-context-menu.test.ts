import { describe, expect, it } from "vitest"

import {
  editableMenuAvailability,
  editableTargetKind,
  fitPaste,
  selectedTextFromRange,
} from "./editable-context-menu"

describe("editable context menu helpers", () => {
  it("只识别可用的文本编辑目标", () => {
    expect(editableTargetKind({ tagName: "input", inputType: "text" })).toBe(
      "input"
    )
    expect(
      editableTargetKind({ tagName: "input", inputType: "password" })
    ).toBe("input")
    expect(editableTargetKind({ tagName: "textarea" })).toBe("textarea")
    expect(
      editableTargetKind({ tagName: "div", isContentEditable: true })
    ).toBe("contenteditable")
    expect(
      editableTargetKind({ tagName: "input", inputType: "checkbox" })
    ).toBeNull()
    expect(editableTargetKind({ tagName: "input", disabled: true })).toBeNull()
  })

  it("按替换后保留的字符数限制粘贴，不拆分代理对", () => {
    expect(fitPaste("a🙂z", 4, 1)).toBe("a🙂")
    expect(fitPaste("a🙂z", 3, 1)).toBe("a")
    expect(fitPaste("🙂", 1, 0)).toBe("")
    expect(fitPaste("X", 0, 0)).toBe("")
    expect(fitPaste("X", 1, 2)).toBe("")
    expect(fitPaste("🙂", -1, 0)).toBe("🙂")
  })

  it("复制当前选区，没有选区时禁用复制", () => {
    expect(selectedTextFromRange("abcd", 1, 3)).toBe("bc")
    expect(
      editableMenuAvailability({ selectedText: "bc", readOnly: false })
    ).toEqual({ canCopy: true, canPaste: true })
    expect(
      editableMenuAvailability({ selectedText: "", readOnly: false })
    ).toEqual({ canCopy: false, canPaste: true })
  })

  it("只读字段允许复制并禁止粘贴", () => {
    expect(
      editableMenuAvailability({ selectedText: "只读内容", readOnly: true })
    ).toEqual({ canCopy: true, canPaste: false })
  })
})
