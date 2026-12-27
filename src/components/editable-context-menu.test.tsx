// @vitest-environment jsdom
import { useState } from "react"
import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react"
import { afterEach, beforeEach, expect, it, vi } from "vitest"

import { readClipboardText, writeClipboardText } from "@/lib/clipboard"
import { EditableContextMenu } from "./editable-context-menu"
import { Dialog, DialogContent, DialogTitle } from "./ui/dialog"

vi.mock("@/lib/clipboard", () => ({
  readClipboardText: vi.fn(),
  writeClipboardText: vi.fn(),
}))

beforeEach(() => {
  vi.mocked(writeClipboardText).mockResolvedValue(undefined)
  vi.mocked(readClipboardText).mockResolvedValue("XY")
})
afterEach(() => {
  cleanup()
  vi.resetAllMocks()
})

function openMenu(target: HTMLElement) {
  target.focus()
  fireEvent.contextMenu(target, { clientX: 245, clientY: 125 })
}
const item = (name: string) => screen.findByRole("menuitem", { name })

it("用原生选区替换受控输入，限制 UTF-16 长度并保留光标", async () => {
  function Form() {
    const [value, setValue] = useState("abcd")
    return (
      <>
        <input
          value={value}
          onChange={(e) => setValue(e.target.value)}
          maxLength={5}
        />
        <output>{value}</output>
      </>
    )
  }
  render(
    <>
      <Form />
      <EditableContextMenu />
    </>
  )
  const field = screen.getByRole("textbox") as HTMLInputElement
  field.setSelectionRange(1, 3)
  vi.mocked(readClipboardText).mockResolvedValue("X🙂Y")
  openMenu(field)
  fireEvent.click(await item("粘贴"))
  await screen.findByText("aX🙂d")
  expect(field.value).toBe("aX🙂d")
  expect(field.selectionStart).toBe(4)
  expect(field.selectionEnd).toBe(4)
  expect(screen.queryByRole("menu")).toBeNull()
})

it("只读选区可复制，粘贴不可用", async () => {
  render(
    <>
      <textarea defaultValue="abcd" readOnly />
      <EditableContextMenu />
    </>
  )
  const field = screen.getByRole("textbox") as HTMLTextAreaElement
  field.setSelectionRange(1, 3)
  openMenu(field)
  expect((await item("粘贴")).getAttribute("aria-disabled")).toBe("true")
  fireEvent.click(await item("复制"))
  expect(writeClipboardText).toHaveBeenCalledWith("bc")
  expect(readClipboardText).not.toHaveBeenCalled()
})

it("密码仅允许粘贴，禁用字段及不能确定光标的非空邮箱不开放编辑", async () => {
  render(
    <>
      <input aria-label="密钥" type="password" defaultValue="key" />
      <input type="email" defaultValue="a@b.test" />
      <input aria-label="禁用" disabled />
      <EditableContextMenu />
    </>
  )
  const field = screen.getByLabelText("密钥") as HTMLInputElement
  field.select()
  openMenu(field)
  const copy = await item("复制")
  expect(copy.getAttribute("aria-disabled")).toBe("true")
  fireEvent.click(copy)
  expect(writeClipboardText).not.toHaveBeenCalled()
  fireEvent.click(await item("粘贴"))
  await waitFor(() => expect(field.value).toBe("XY"))
  openMenu(screen.getByDisplayValue("a@b.test"))
  expect(screen.queryByRole("menu")).toBeNull()
  openMenu(screen.getByLabelText("禁用"))
  expect(screen.queryByRole("menu")).toBeNull()
})

it("读取剪贴板期间不覆盖用户的新内容", async () => {
  let finish!: (text: string) => void
  vi.mocked(readClipboardText).mockReturnValue(
    new Promise((resolve) => {
      finish = resolve
    })
  )
  render(
    <>
      <input defaultValue="before" />
      <EditableContextMenu />
    </>
  )
  const field = screen.getByRole("textbox") as HTMLInputElement
  openMenu(field)
  fireEvent.click(await item("粘贴"))
  fireEvent.input(field, { target: { value: "latest" } })
  await act(async () => finish("stale"))
  expect(field.value).toBe("latest")
})

it("菜单正常关闭后，延迟返回的剪贴板仍能替换原选区", async () => {
  let finish!: (text: string) => void
  vi.mocked(readClipboardText).mockReturnValue(
    new Promise((resolve) => {
      finish = resolve
    })
  )
  render(
    <>
      <input defaultValue="abcd" />
      <EditableContextMenu />
    </>
  )
  const field = screen.getByRole("textbox") as HTMLInputElement
  field.setSelectionRange(1, 3)
  openMenu(field)
  fireEvent.click(await item("粘贴"))
  await waitFor(() => expect(screen.queryByRole("menu")).toBeNull())
  await act(async () => finish("XY"))
  expect(field.value).toBe("aXYd")
})

it.each([
  "focus",
  "caret",
  "readOnly",
  "reopen",
  "blank",
  "blur",
  "click",
  "focusThenBlur",
  "windowBlur",
  "unmount",
])("延迟粘贴不会在编辑目标改变后抢回焦点或覆盖旧选区 %s", async (change) => {
  let finish!: (text: string) => void
  vi.mocked(readClipboardText).mockReturnValue(
    new Promise((resolve) => {
      finish = resolve
    })
  )
  const view = render(
    <>
      <input defaultValue="abcd" />
      <input defaultValue="other" />
      <EditableContextMenu />
    </>
  )
  const field = screen.getByDisplayValue("abcd") as HTMLInputElement
  const other = screen.getByDisplayValue("other")
  field.setSelectionRange(1, 3)
  openMenu(field)
  fireEvent.click(await item("粘贴"))
  await waitFor(() => expect(screen.queryByRole("menu")).toBeNull())
  if (change === "focus") other.focus()
  if (change === "caret") field.setSelectionRange(4, 4)
  if (change === "readOnly") field.readOnly = true
  if (change === "reopen") openMenu(other)
  if (change === "blur") {
    field.focus()
    field.blur()
  }
  if (change === "click") fireEvent.click(document.body)
  if (change === "blank") {
    fireEvent.pointerDown(document.body)
    field.blur()
  }
  if (change === "focusThenBlur") {
    other.focus()
    other.blur()
  }
  if (change === "windowBlur") fireEvent.blur(window)
  if (change === "unmount") view.rerender(<input defaultValue="abcd" />)
  await act(async () => finish("unexpected"))
  expect(field.value).toBe("abcd")
  if (change === "focus") expect(document.activeElement).toBe(other)
  if (change === "caret") expect(field.selectionStart).toBe(4)
  if (change === "reopen") expect(screen.getByRole("menu")).toBeDefined()
})

it("方向键切换菜单项，Escape 退出，外部点击关闭", async () => {
  render(
    <>
      <input defaultValue="abcd" />
      <button>外部</button>
      <EditableContextMenu />
    </>
  )
  const field = screen.getByRole("textbox") as HTMLInputElement
  field.select()
  openMenu(field)
  const copy = await item("复制")
  const paste = await item("粘贴")
  await waitFor(() =>
    expect(screen.getByRole("menu").contains(document.activeElement)).toBe(true)
  )
  fireEvent.keyDown(document.activeElement!, { key: "ArrowDown" })
  await waitFor(() => expect([copy, paste]).toContain(document.activeElement))
  const next = document.activeElement === copy ? paste : copy
  fireEvent.keyDown(document.activeElement!, { key: "ArrowDown" })
  await waitFor(() => expect(document.activeElement).toBe(next))
  fireEvent.keyDown(next, { key: "Escape" })
  await waitFor(() => expect(screen.queryByRole("menu")).toBeNull())
  openMenu(field)
  await item("粘贴")
  fireEvent.pointerDown(screen.getByText("外部"), { button: 0 })
  await waitFor(() => expect(screen.queryByRole("menu")).toBeNull())
})

it("在弹窗中的文本域粘贴，换行归一化且不关闭弹窗", async () => {
  vi.mocked(readClipboardText).mockResolvedValue("x\r\ny")
  render(
    <>
      <Dialog defaultOpen>
        <DialogContent>
          <DialogTitle>测试</DialogTitle>
          <textarea defaultValue="ab" />
        </DialogContent>
      </Dialog>
      <EditableContextMenu />
    </>
  )
  const field = (await screen.findByRole("textbox")) as HTMLTextAreaElement
  field.setSelectionRange(1, 1)
  openMenu(field)
  const paste = await item("粘贴")
  fireEvent.pointerDown(paste, { button: 0 })
  fireEvent.click(paste)
  await waitFor(() => expect(field.value).toBe("ax\nyb"))
  expect(screen.getByRole("dialog")).toBeDefined()
})
