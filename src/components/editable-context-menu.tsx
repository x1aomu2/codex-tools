import { useEffect, useRef, useState } from "react"
import { Menu } from "@base-ui/react/menu"
import { ClipboardPasteIcon, Copy01Icon } from "@hugeicons/core-free-icons"
import { HugeiconsIcon } from "@hugeicons/react"

import { floatingSurfaceStyles } from "@/components/ui/overlay-styles"
import { toast } from "@/components/ui/toast"
import { readClipboardText, writeClipboardText } from "@/lib/clipboard"
import {
  editableMenuAvailability,
  editableTargetKind,
  fitPaste,
  selectedTextFromRange,
} from "@/lib/editable-context-menu"
import { cn } from "@/lib/utils"

type TextControlSnapshot = {
  value: string
  inputType: string
  kind: "input" | "textarea"
  element: HTMLInputElement | HTMLTextAreaElement
  start: number
  end: number
  selectedText: string
  readOnly: boolean
}

type ContentEditableSnapshot = {
  kind: "contenteditable"
  element: HTMLElement
  range: Range
  text: string
  selectedText: string
}

type EditableSnapshot = TextControlSnapshot | ContentEditableSnapshot

type MenuState = {
  id: number
  anchor: { getBoundingClientRect: () => DOMRect }
  snapshot: EditableSnapshot
}

function snapshotEditableTarget(target: EventTarget | null) {
  if (!(target instanceof Element)) return null
  const element = target.closest("input, textarea, [contenteditable]")
  if (!(element instanceof HTMLElement)) return null

  const kind = editableTargetKind({
    tagName: element.tagName,
    inputType: element instanceof HTMLInputElement ? element.type : undefined,
    isContentEditable: element.isContentEditable,
    disabled: element.matches(":disabled"),
  })
  if (!kind) return null

  if (
    element instanceof HTMLInputElement ||
    element instanceof HTMLTextAreaElement
  ) {
    const { value, type: inputType, selectionStart, selectionEnd } = element
    // Email inputs expose no range. Never guess a cursor in existing text.
    if ((selectionStart == null || selectionEnd == null) && value) return null
    const start = selectionStart ?? 0
    const end = selectionEnd ?? start
    return {
      kind: element instanceof HTMLInputElement ? "input" : "textarea",
      element,
      value,
      inputType,
      start,
      end,
      selectedText:
        inputType === "password"
          ? ""
          : selectedTextFromRange(value, start, end),
      readOnly: element.readOnly,
    } satisfies TextControlSnapshot
  }

  if (!element.isContentEditable) return null
  const selection = window.getSelection()
  const hasSelectionRange = Boolean(
    selection &&
    selection.rangeCount > 0 &&
    element.contains(selection.getRangeAt(0).commonAncestorContainer)
  )
  const range = hasSelectionRange
    ? selection!.getRangeAt(0).cloneRange()
    : document.createRange()
  if (!hasSelectionRange) {
    range.selectNodeContents(element)
    range.collapse(false)
  }
  return {
    kind: "contenteditable",
    element,
    range,
    text: element.textContent,
    selectedText: range.toString(),
  } satisfies ContentEditableSnapshot
}

function dispatchEditEvents(element: HTMLElement, insertedText: string) {
  element.dispatchEvent(
    new InputEvent("input", {
      bubbles: true,
      inputType: "insertFromPaste",
      data: insertedText,
    })
  )
  element.dispatchEvent(new Event("change", { bubbles: true }))
}

function pasteIntoTextControl(
  snapshot: TextControlSnapshot,
  insertion: string
) {
  const { element, start, end, value, inputType } = snapshot
  if (
    element.readOnly ||
    element.matches(":disabled") ||
    element.type !== inputType ||
    (element.selectionStart != null &&
      (element.selectionStart !== start || element.selectionEnd !== end)) ||
    element.value !== value
  )
    return
  const text = fitPaste(
    element instanceof HTMLTextAreaElement
      ? insertion.replace(/\r\n?/g, "\n")
      : insertion.replace(/[\r\n]/g, ""),
    element.maxLength,
    value.length - (end - start)
  )
  if (!text) return
  element.focus({ preventScroll: true })
  if (
    document.activeElement !== element ||
    element.value !== value ||
    element.readOnly
  )
    return
  if (element.selectionStart != null) {
    element.setRangeText(text, start, end, "end")
  } else if (!value && element instanceof HTMLInputElement) {
    // Bypass React's value tracker just as a native edit would.
    Object.getOwnPropertyDescriptor(
      HTMLInputElement.prototype,
      "value"
    )!.set!.call(element, text)
  } else return
  dispatchEditEvents(element, text)
}

function pasteIntoContentEditable(
  snapshot: ContentEditableSnapshot,
  insertion: string
) {
  const { element, range } = snapshot
  if (
    !element.isContentEditable ||
    element.textContent !== snapshot.text ||
    !element.contains(range.commonAncestorContainer)
  )
    return
  element.focus({ preventScroll: true })
  if (
    document.activeElement !== element ||
    element.textContent !== snapshot.text
  )
    return
  range.deleteContents()
  const textNode = document.createTextNode(insertion)
  range.insertNode(textNode)
  range.setStartAfter(textNode)
  range.collapse(true)
  const selection = window.getSelection()
  selection?.removeAllRanges()
  selection?.addRange(range)
  dispatchEditEvents(element, insertion)
}

export function EditableContextMenu() {
  const [menu, setMenu] = useState<MenuState | null>(null)
  const request = useRef(0)
  const pendingPaste = useRef<AbortController | null>(null)
  const popup = useRef<HTMLDivElement>(null)

  useEffect(() => {
    const openMenu = (event: MouseEvent) => {
      pendingPaste.current?.abort()
      event.preventDefault()
      const id = ++request.current
      const snapshot = snapshotEditableTarget(event.target)
      if (!snapshot) {
        setMenu(null)
        return
      }
      const rect = new DOMRect(event.clientX, event.clientY, 0, 0)
      setMenu({ id, snapshot, anchor: { getBoundingClientRect: () => rect } })
    }
    document.addEventListener("contextmenu", openMenu)
    return () => {
      pendingPaste.current?.abort()
      document.removeEventListener("contextmenu", openMenu)
    }
  }, [])

  useEffect(() => {
    if (!menu) return
    const closeMenu = () => setMenu(null)
    window.addEventListener("blur", closeMenu)
    window.addEventListener("resize", closeMenu)
    window.addEventListener("scroll", closeMenu, true)
    return () => {
      window.removeEventListener("blur", closeMenu)
      window.removeEventListener("resize", closeMenu)
      window.removeEventListener("scroll", closeMenu, true)
    }
  }, [menu])

  if (!menu) return null

  const { canCopy, canPaste } = editableMenuAvailability({
    selectedText: menu.snapshot.selectedText,
    readOnly:
      menu.snapshot.kind === "contenteditable" ? false : menu.snapshot.readOnly,
  })

  const copy = async () => {
    const target = menu.snapshot.element
    if (
      !canCopy ||
      !target.isConnected ||
      (target instanceof HTMLInputElement && target.type === "password")
    )
      return
    try {
      await writeClipboardText(menu.snapshot.selectedText)
    } catch {
      toast.add({ title: "无法复制到剪贴板", type: "error" })
    }
  }

  const paste = async () => {
    if (!canPaste) return
    pendingPaste.current?.abort()
    const controller = new AbortController()
    pendingPaste.current = controller
    const cancel = () => controller.abort()
    const options = { capture: true, signal: controller.signal }
    // Menu dismissal can transiently focus BODY. An explicit click or a
    // different focus target invalidates the paste even if focus later returns.
    document.addEventListener("pointerdown", cancel, options)
    document.addEventListener("click", cancel, options)
    document.addEventListener("keydown", cancel, options)
    menu.snapshot.element.addEventListener(
      "blur",
      (event) => {
        if (!(
          event instanceof FocusEvent &&
          event.relatedTarget instanceof Node &&
          popup.current?.contains(event.relatedTarget)
        ))
          cancel()
      },
      { signal: controller.signal }
    )
    window.addEventListener("blur", cancel, { signal: controller.signal })
    document.addEventListener(
      "focusin",
      (event) => {
        const target = event.target
        if (
          target instanceof Node &&
          target !== menu.snapshot.element &&
          !menu.snapshot.element.contains(target) &&
          !popup.current?.contains(target)
        )
          cancel()
      },
      options
    )
    try {
      const insertion = await readClipboardText()
      const active = document.activeElement
      if (
        !insertion ||
        controller.signal.aborted ||
        request.current !== menu.id ||
        (active &&
          active !== document.body &&
          active !== menu.snapshot.element &&
          !popup.current?.contains(active)) ||
        !menu.snapshot.element.isConnected
      )
        return
      if (menu.snapshot.kind === "contenteditable") {
        pasteIntoContentEditable(menu.snapshot, insertion)
      } else {
        pasteIntoTextControl(menu.snapshot, insertion)
      }
    } catch {
      if (!controller.signal.aborted)
        toast.add({ title: "无法读取剪贴板", type: "error" })
    } finally {
      controller.abort()
      if (pendingPaste.current === controller) pendingPaste.current = null
    }
  }

  const itemStyles =
    "flex w-full items-center gap-2.5 rounded-xl px-3 py-2 text-left text-sm outline-none select-none transition-colors duration-150 ease-[var(--motion-ease-out)] hover:bg-accent focus-visible:bg-accent focus-visible:text-accent-foreground disabled:pointer-events-none disabled:opacity-50"
  const itemClassName = cn(
    itemStyles,
    "data-disabled:pointer-events-none data-disabled:opacity-50"
  )

  const surfaceStyles = cn(
    "fixed z-50 w-40 rounded-2xl p-1 outline-none",
    floatingSurfaceStyles
  )
  // A single document listener also covers fields in portalled dialogs.
  // A non-modal menu keeps outside clicks available to the underlying form.
  return (
    <Menu.Root
      key={menu.id}
      defaultOpen
      modal={false}
      onOpenChange={(open) => {
        if (!open) setMenu((current) => (current === menu ? null : current))
      }}
    >
      <Menu.Portal>
        <Menu.Positioner
          anchor={menu.anchor}
          positionMethod="fixed"
          align="start"
          side="bottom"
          collisionPadding={8}
          className={surfaceStyles}
        >
          <Menu.Popup
            ref={popup}
            aria-label="编辑菜单"
            className="outline-none"
          >
            <Menu.Item
              nativeButton
              render={<button type="button" />}
              className={itemClassName}
              disabled={!canCopy}
              onClick={() => void copy()}
            >
              <HugeiconsIcon icon={Copy01Icon} className="size-4" />
              复制
            </Menu.Item>
            <Menu.Item
              nativeButton
              render={<button type="button" />}
              className={itemClassName}
              disabled={!canPaste}
              onClick={() => void paste()}
            >
              <HugeiconsIcon icon={ClipboardPasteIcon} className="size-4" />
              粘贴
            </Menu.Item>
          </Menu.Popup>
        </Menu.Positioner>
      </Menu.Portal>
    </Menu.Root>
  )
}
