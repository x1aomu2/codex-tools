// Development fixtures only. Never keep login data in the mock account list.
type Row = Record<string, unknown>
type ImportRow = {
  accountId?: string
  name?: string
  email?: string
  subject?: string
  localId?: () => Promise<string>
  format: string
}

function object(value: unknown): Row {
  return value && typeof value === "object" && !Array.isArray(value)
    ? (value as Row)
    : {}
}
function first(row: Row, ...paths: string[]) {
  for (const path of paths) {
    const value = path.split(".").reduce<unknown>((v, k) => object(v)[k], row)
    if (typeof value === "string" && value.trim()) return value.trim()
  }
}
// Only the identity fields of synthetic data are needed. The mock never
// authenticates a token or stores the payload in the returned account.
function identity(token?: string) {
  const payload = token?.split(".")[1]
  if (!payload) return {}
  try {
    const data = object(
      JSON.parse(
        new TextDecoder().decode(
          Uint8Array.from(
            atob(payload.replaceAll("-", "+").replaceAll("_", "/")),
            (c) => c.charCodeAt(0)
          )
        )
      )
    )
    return {
      subject: first(data, "sub"),
      email:
        first(data, "email") ??
        first(object(data["https://api.openai.com/profile"]), "email"),
      accountId:
        first(data, "chatgpt_account_id") ??
        first(
          object(data["https://api.openai.com/auth"]),
          "chatgpt_account_id"
        ) ??
        (Array.isArray(data.organizations)
          ? first(object(data.organizations[0]), "id")
          : undefined),
    }
  } catch {
    return {}
  }
}

async function localIdentity(token: string) {
  const digest = await crypto.subtle.digest(
    "SHA-256",
    new TextEncoder().encode(token)
  )
  return (
    "proxy-" +
    Array.from(new Uint8Array(digest, 0, 12), (byte) =>
      byte.toString(16).padStart(2, "0")
    ).join("")
  )
}

function entry(
  value: unknown,
  seen: Map<string, boolean>,
  wrapped = false
): ImportRow {
  const row = object(value)
  const sources = [row, row.token, row.tokens, row.credentials].map(object)
  const access =
    first(
      row,
      "access_token",
      "accessToken",
      "personal_access_token",
      "personalAccessToken"
    ) ??
    sources
      .slice(1)
      .map((v) => first(v, "access_token", "accessToken"))
      .find(Boolean) ??
    first(row, "credentials.token")
  const idClaims = identity(
    sources.map((v) => first(v, "id_token", "idToken")).find(Boolean)
  )
  const accessClaims = identity(access)
  const refresh = sources
    .map((v) => first(v, "refresh_token", "refreshToken"))
    .find(Boolean)
  if (!access && !refresh) throw new Error("未找到登录 Token。")
  if (refresh) {
    if (seen.has(refresh) && (!access || seen.get(refresh)))
      throw new Error("重复使用待换发凭据。")
    seen.set(refresh, !access)
  }
  const email =
    first(
      row,
      "email",
      "user.email",
      "account.email",
      "credentials.email",
      "providerSpecificData.email"
    ) ??
    idClaims.email ??
    accessClaims.email
  if (email && [...email].length > 320) throw new Error("账号邮箱过长。")
  const nine =
    first(row, "provider")?.toLowerCase() === "codex" ||
    "providerSpecificData" in row
  const sub =
    first(row, "platform")?.toLowerCase() === "openai" && "credentials" in row
  const cpa = [
    "chatgpt_account_id",
    "chatgpt_plan_type",
    "id_token_synthetic",
    "disabled",
  ].some((k) => k in row)
  const format = wrapped
    ? "Sub2API"
    : nine
      ? "9router"
      : sub
        ? "Sub2API"
        : first(row, "type")?.toLowerCase() === "codex"
          ? cpa
            ? "CPA"
            : "Cockpit"
          : "通用登录凭据 JSON"
  return {
    format,
    email,
    subject: idClaims.subject ?? accessClaims.subject,
    name: first(
      row,
      "name",
      "account_name",
      "accountName",
      "account.name",
      "user.name"
    ),
    accountId:
      first(
        row,
        "chatgpt_account_id",
        "chatgptAccountId",
        "account_id",
        "accountId",
        "account.id",
        "account.accountId",
        "account.account_id",
        "account.chatgpt_account_id",
        "token.account_id",
        "tokens.account_id",
        "tokens.accountId",
        "credentials.chatgpt_account_id",
        "credentials.chatgptAccountId",
        "credentials.account_id",
        "credentials.accountId",
        "providerSpecificData.chatgptAccountId",
        "providerSpecificData.chatgpt_account_id"
      ) ??
      (format === "9router" ? first(row, "id") : undefined) ??
      idClaims.accountId ??
      accessClaims.accountId,
    localId: access ? () => localIdentity(access) : undefined,
  }
}

function parse(value: unknown, seen = new Map<string, boolean>()): ImportRow[] {
  if (Array.isArray(value)) return value.flatMap((v) => parse(v, seen))
  const accounts = object(value).accounts
  return Array.isArray(accounts)
    ? accounts.map((v) => entry(v, seen, true))
    : [entry(value, seen)]
}

export async function mockImportRows({
  content,
  name,
  nameOffset = 0,
  accountId,
}: {
  content: string
  name?: string
  nameOffset?: number
  accountId?: string
}) {
  const input = content.trim()
  if (!input || [...input].length > 262144)
    throw new Error("登录数据为空或过长。")
  if (
    !Number.isInteger(nameOffset) ||
    nameOffset < 0 ||
    nameOffset > 0xffffffff
  )
    throw new Error("账号序号无效。")
  let rows: ImportRow[]
  if (input.startsWith("[") || input.startsWith("{")) {
    let json: unknown
    try {
      json = JSON.parse(input)
    } catch {
      throw new Error("JSON 格式不正确。")
    }
    rows = parse(json)
  } else {
    const refresh =
      /^(rt|refresh)[-_]/.test(input) && !/^[^.]+\.[^.]+\.[^.]+$/.test(input)
    rows = [
      {
        ...identity(input),
        localId: refresh ? undefined : () => localIdentity(input),
        format: refresh ? "Refresh Token" : "Access Token",
      },
    ]
  }
  if (!rows.length) throw new Error("未找到登录 Token。")
  if (accountId?.trim() && rows.length !== 1)
    throw new Error("多账号导入请清空统一的 Account ID。")
  const prefix = name?.trim()
  return Promise.all(
    rows.map(async ({ localId, ...row }, index) => {
      const fallback =
        row.email && [...row.email].length <= 100 ? row.email : "Cookie 账号"
      const display = prefix
        ? rows.length === 1 && !nameOffset
          ? prefix
          : `${prefix} #${nameOffset + index + 1}`
        : row.name || fallback
      const id = accountId?.trim() || row.accountId || (await localId?.())
      if ([...display].length > 100)
        throw new Error("账号名称不能超过 100 个字符。")
      if (id && [...id].length > 512)
        throw new Error("账号标识不能超过 512 个字符。")
      return { ...row, name: display, accountId: id }
    })
  )
}
