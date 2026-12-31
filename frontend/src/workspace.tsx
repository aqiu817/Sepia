import { createContext, useContext } from 'react'
import { useGatewayWorkspace, type GatewayWorkspace } from './gateway-workspace'

import { translations, type TranslationKey } from './i18n'
import type { HeaderRule, ParamDefaultRule, ParamReplaceRule, PromptReplaceRule } from './rewrite'
import type { RequestPrivacy } from './privacy.ts'
import type { ThemeModeChoice, ThemeSkin } from './theme.ts'
import type { NavLayout } from './nav.ts'
import { localeOf, translate } from './translation'
import { useWorkspaceToast } from './components/WorkspaceToast'

export function useTranslation() {
  const { settings } = useWorkspace()
  return (key: TranslationKey, values?: Record<string, string | number>) =>
    translate(translations, settings.language as 'English' | '简体中文' | '日本語', key, values)
}

export function useLocale() {
  return localeOf(useWorkspace().settings.language)
}

export type ProviderKeyScope = { id: number; models: string[] | null; endpointId?: number }
export type ProviderEndpoint = { id: number; endpoint: string; endpointRequiresEdit?: boolean; keys: ProviderKeyScope[] }
export type ProviderMonitor = {
  providerId: number
  enabled: boolean
  intervalSeconds: number
  timeoutSeconds: number
  failureThreshold: number
  recoveryThreshold: number
  status: 'unknown' | 'online' | 'offline' | string
  consecutiveFailures: number
  consecutiveSuccesses: number
  lastCheckedAt: string | null
  lastSuccessAt: string | null
  lastError: string
  lastLatencyMs: number | null
}
/** Why the last model sync was not clean; the console translates it. */
export type ProviderModelSyncStatus = { kind: 'failed' } | { kind: 'partial'; answered: number; total: number; failed: number[] } | { kind: 'cancelled' }

export type Provider = {
  id: number
  name: string
  short: string
  type: string
  models: number
  latency: number
  success: string
  requests: string
  attempts: string
  color: string
  enabled: boolean
  endpoint: string
  endpointRequiresEdit?: boolean
  mode: 'single' | 'unified'
  endpoints: ProviderEndpoint[]
  group: string
  modelsList: string[]
  autoSyncModels?: boolean
  modelSyncLastAttemptAt?: string | null
  modelSyncLastError?: string
  modelSyncStatus?: ProviderModelSyncStatus | null
  routeOnly?: boolean
  fetchModels?: boolean
  modelsFetchedAt?: string
  keyCount?: number
  keyScopes?: ProviderKeyScope[]
  pluginId?: string | null
  proxyPoolId?: number | null
  headers?: HeaderRule[]
  paramReplace?: ParamReplaceRule[]
  promptReplace?: PromptReplaceRule[]
  paramDefaults?: ParamDefaultRule[]
  monitor?: ProviderMonitor
}
export type ChannelGroup = { id: string; name: string; description: string }
export type RouteCandidate = {
  id: string
  providerId: number
  provider: string
  model: string
  enabled: boolean
  weight: number
}
export type RouteRule = {
  id: number
  name: string
  description: string
  strategy: string
  active: boolean
  maxAttempts?: number | null
  requests: string
  slug?: string
  candidates?: RouteCandidate[]
  patterns: string[]
  listMembers?: boolean
  rateLimit?: string
  noOutput?: string
  allBusy?: string
  context?: string
  contextTokens?: number
  session?: string
  isDefault?: boolean
  headers?: HeaderRule[]
  paramReplace?: ParamReplaceRule[]
  promptReplace?: PromptReplaceRule[]
  paramDefaults?: ParamDefaultRule[]
}
export type Plugin = {
  id: string
  name: string
  description: string
  version: string
  enabled: boolean
  status: string
  events: string[]
  permissions: string[]
  httpOrigins?: string[]
  httpOriginsInvalid?: boolean
  priority: number
  hasUi: boolean
  uiTitle: string
  configSchema: Record<string, unknown>
  config: Record<string, unknown>
  sha256: string
  installedAt: string
  updatedAt: string
}
export type RequestRecord = {
  id: string
  createdAt: string
  time: string
  model: string
  requestedModel: string
  provider: string
  tokens: string
  inputTokens: number
  outputTokens: number
  latency: string
  latencyMs: number
  status: string
  key: string
  cost: string
  route: string
  clientIp: string | null
  userAgent: string | null
  // Thinking level the client asked for (low, high, none …); null when the
  // request carried no thinking control.
  reasoningEffort: string | null
  /** Pairing name of the replica that served this request; '' when the
   *  gateway itself did (`replication.rs`). */
  originSite: string
  // What the privacy policy did with the request; null when protection was
  // off or nothing sensitive was found.
  privacy: RequestPrivacy | null
  firstByteMs: number | null
  cachedTokens: number
  cacheWriteTokens: number
  reasoningTokens: number
  protocol: string
  /** Wire id of the upstream protocol leg that actually served the request;
   *  null when no attempt succeeded or the row predates the record. */
  servedProtocol: string | null
  hasBody: boolean
  errors: string[]
}
export type AttemptRecord = {
  id: number
  requestId: string
  providerId: number | null
  providerKeyId: number | null
  model: string
  /** Wire id of the upstream protocol leg this attempt used; null on rows
   *  recorded before the gateway stored it. */
  protocol: string | null
  status: string
  error: string | null
  inputTokens: number
  outputTokens: number
  latencyMs: number
  createdAt: string
}
export type Settings = {
  workspace: string
  language: string
  telemetry: boolean
  updates: boolean
  deployment: 'local' | 'cloud'
  protocol: 'http' | 'https'
  host: string
  port: string
  allowLan: boolean
  requestLogging: boolean
  logBodies: boolean
  /** Days the request details (records, attempts, bodies) are kept; 0 keeps them forever. Hourly statistics are kept separately. */
  bodyRetentionDays: string
  /** Days the hourly usage statistics are kept; 0 keeps them forever. */
  statsRetentionDays: string
  retries: string
  connectTimeout: string
  firstByteTimeout: string
  streamIdleTimeout: string
  retryAfterCap: string
  providerMonitorInterval: string
  providerMonitorTimeout: string
  providerMonitorFailureThreshold: string
  providerMonitorRecoveryThreshold: string
  providerMonitorExemptStatusCodes: string
  strategy: string
  affinity: boolean
  affinityTtl: string
  circuitBreaker: boolean
  themeSkin: ThemeSkin
  themeMode: ThemeModeChoice
  /** Request-log layout; independent of the theme. */
  logStyle: 'sepia' | 'octopus'
  accent: string
  reducedMotion: boolean
  compact: boolean
  /** China mode: show amounts in RMB (USD × exchangeRate) and counts in 万/亿. Browser-local. */
  chinaMode: boolean
  /** USD→RMB exchange rate used by China mode (positive; default 7.2). Browser-local. */
  exchangeRate: number
  requireApproval: boolean
  pluginNetwork: boolean
  pluginSecrets: boolean
  normalizePrefixes: string[]
  normalizeSuffixes: string[]
  normalizeMappings: { variant: string; canonical: string }[]
  aiPoolEnabled: boolean
  mcpServerEnabled: boolean
  proxyPoolEnabled: boolean
  requireTotpForKeyCopy: boolean
  /** Failed sign-in attempts with a client key one client address may make within 10 minutes before it is refused. */
  keyLoginMaxFailed: string
  singBoxPath: string
  updateMirrors: string
  /** An administrator's choice to show one theme in every console of this gateway instead of each browser's own. */
  sharedThemeEnabled: boolean
  /** Navigation style and width of the shared theme; this browser keeps its own while no theme is shared. */
  navLayout: NavLayout
  sidebarWidth: number
}
export const openAIEndpointPolicies = {
  openai: 'openaiMatchClient',
  'openai-chat-first': 'openaiChatFirst',
  'openai-responses': 'openaiResponsesFirst',
  'openai-chat-only': 'openaiChatOnly',
  'openai-responses-only': 'openaiResponsesOnly',
} as const
export type OpenAIEndpointPolicy = keyof typeof openAIEndpointPolicies
export type ProtocolType = OpenAIEndpointPolicy | 'anthropic' | 'gemini'
export function protocolOf(provider: Pick<Provider, 'type'>): ProtocolType {
  if (provider.type === 'anthropic' || provider.type === 'Anthropic') return 'anthropic'
  if (provider.type === 'gemini' || provider.type === 'Google AI') return 'gemini'
  return Object.prototype.hasOwnProperty.call(openAIEndpointPolicies, provider.type) ? provider.type as OpenAIEndpointPolicy : 'openai'
}

const WorkspaceCtx = createContext<GatewayWorkspace | null>(null)

export function WorkspaceProvider({ children }: { children: React.ReactNode }) {
  const workspace = useGatewayWorkspace()
  return <WorkspaceCtx.Provider value={workspace}>{children}</WorkspaceCtx.Provider>
}
export function useWorkspace() {
  const context = useContext(WorkspaceCtx)
  if (!context) throw new Error('useWorkspace must be used within WorkspaceProvider')
  const toast = useWorkspaceToast()
  return { ...context, ...toast }
}
export function downloadFile(name: string, content: string, type = 'application/json') {
  const url = URL.createObjectURL(new Blob([content], { type }))
  const anchor = document.createElement('a')
  anchor.href = url
  anchor.download = name
  anchor.click()
  setTimeout(() => URL.revokeObjectURL(url), 100)
}
