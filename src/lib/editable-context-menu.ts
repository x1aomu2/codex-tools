export type EditableTargetDescription = {
  tagName: string
  inputType?: string
  isContentEditable?: boolean
  disabled?: boolean
}

export type EditableTargetKind = "input" | "textarea" | "contenteditable"

const textInputTypes = new Set([
  "email",
  "password",
  "search",
  "tel",
  "text",
  "url",
])

export function editableTargetKind(
  target: EditableTargetDescription
): EditableTargetKind | null {
  if (target.disabled) return null

  const tagName = target.tagName.toLowerCase()
  if (tagName === "textarea") return "textarea"
  if (tagName === "input") {
    return textInputTypes.has((target.inputType || "text").toLowerCase())
      ? "input"
      : null
  }
  return target.isContentEditable ? "contenteditable" : null
}

// maxLength and the selection API both count UTF-16 code units.
export function fitPaste(text: string, maxLength: number, retained: number) {
  if (maxLength < 0 || text.length + retained <= maxLength) return text
  const available = Math.max(0, maxLength - retained)
  const last = text.charCodeAt(available - 1)
  return text.slice(
    0,
    last >= 0xd800 && last <= 0xdbff ? available - 1 : available
  )
}

export function selectedTextFromRange(
  value: string,
  selectionStart: number,
  selectionEnd: number
) {
  const start = Math.max(0, Math.min(selectionStart, value.length))
  const end = Math.max(start, Math.min(selectionEnd, value.length))
  return value.slice(start, end)
}

export function editableMenuAvailability({
  selectedText,
  readOnly,
}: {
  selectedText: string
  readOnly: boolean
}) {
  return {
    canCopy: selectedText.length > 0,
    canPaste: !readOnly,
  }
}
