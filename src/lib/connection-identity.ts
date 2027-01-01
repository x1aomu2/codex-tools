import type {
  ConnectionIdentity,
  OfficialAccountView,
  ProviderOverview,
} from "@/types"

export function accountTitle(account: OfficialAccountView) {
  return (
    account.remark.trim() ||
    account.name.trim() ||
    account.email.trim() ||
    "OpenAI 账号"
  )
}

export function accountLabel(account: OfficialAccountView) {
  const parts = [
    accountTitle(account),
    account.email.trim(),
    account.accountId?.trim(),
  ].filter(Boolean)
  return [...new Set(parts)].join(" · ")
}

export type ConnectionTarget = ConnectionIdentity & {
  label: string
  active: boolean
}
export function identities({ officialAccounts, providers }: ProviderOverview) {
  const all: ConnectionTarget[] = [
    ...officialAccounts.map((account) => ({
      kind: "account" as const,
      id: account.id,
      name: account.name,
      accountId: account.accountId,
      email: account.email,
      remark: account.remark,
      label: accountLabel(account),
      active: account.active,
    })),
    ...providers.map((provider) => ({
      kind: "provider" as const,
      id: provider.id,
      name: provider.name,
      baseUrl: provider.baseUrl,
      label: [provider.name, provider.baseUrl].join(" · "),
      active: provider.active,
    })),
  ]
  const labels = new Set<string>()
  const repeated = new Set<string>()
  for (const item of all) {
    if (labels.has(item.label)) repeated.add(item.label)
    labels.add(item.label)
  }
  for (const item of all)
    if (repeated.has(item.label)) item.label += " · " + item.id
  return all
}
