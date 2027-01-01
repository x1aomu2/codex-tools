;(function () {
  const root = document.getElementById("root")
  document.title = "Codex Tools · 正在加载"

  function reloadButton() {
    const retry = document.createElement("button")
    retry.type = "button"
    retry.textContent = "重新加载"
    retry.style.cssText =
      "margin-top:12px;padding:6px 12px;border:1px solid currentColor;border-radius:6px;background:transparent;color:inherit;cursor:pointer"
    retry.addEventListener("click", () => window.location.reload())
    return retry
  }

  const delayedRetry = setTimeout(() => {
    if (root?.dataset.startupPending !== "true") return
    const title = root.querySelector("h1")
    const content = document.createElement("div")
    if (title) {
      title.replaceWith(content)
      content.append(title)
    } else root.append(content)
    content.append(reloadButton())
  }, 10_000)

  function reportStartupFailure() {
    if (root?.dataset.startupPending !== "true") return
    clearTimeout(delayedRetry)
    document.title = "Codex Tools · 启动失败"
    root.replaceChildren()
    const panel = document.createElement("main")
    panel.setAttribute("role", "alert")
    panel.style.cssText =
      "display:grid;min-height:100vh;place-items:center;padding:24px;font-family:system-ui,sans-serif;text-align:center"
    const content = document.createElement("div")
    const title = document.createElement("h1")
    title.textContent = "Codex Tools 未能启动"
    const message = document.createElement("p")
    message.textContent = "若重新加载后仍无法启动，请重新打开 Codex Tools。"
    message.style.opacity = "0.7"
    content.append(title, message, reloadButton())
    panel.append(content)
    root.append(panel)
  }

  document.addEventListener(
    "contextmenu",
    (event) => {
      event.preventDefault()
    },
    true
  )

  window.addEventListener("error", reportStartupFailure, true)
})()
