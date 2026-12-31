import type { Settings } from './workspace'
import { DEFAULT_EXCHANGE_RATE, normalizeExchangeRate } from './display-format.ts'
import { legacyThemePreference, type ThemeModeChoice, type ThemeSkin } from './theme.ts'
import type { NavLayout } from './nav.ts'
import { isSiteLocalSetting } from './site.ts'

/** Accelerator prefixes the gateway uses ahead of the official download when no `update_mirrors` setting is stored. */
export const BUILTIN_UPDATE_MIRRORS = ['https://ghproxy.net/', 'https://gh-proxy.com/']

/** Lines of the mirrors textarea that carry a prefix, trimmed and without duplicates. */
export function parseUpdateMirrors(value: string): string[] {
  const lines = value.split(/\r?\n/).map((line) => line.trim()).filter(Boolean)
  return [...new Set(lines)]
}

export const defaultSettings: Settings = {
  workspace: 'Personal workspace', language: 'English', telemetry: false, updates: true,
  deployment: 'local', protocol: 'http', host: '127.0.0.1', port: '5000', allowLan: false, requestLogging: true, logBodies: false, bodyRetentionDays: '0', statsRetentionDays: '0',
  retries: '3', connectTimeout: '10', firstByteTimeout: '60', streamIdleTimeout: '60', retryAfterCap: '5',
  providerMonitorInterval: '60', providerMonitorTimeout: '10', providerMonitorFailureThreshold: '1', providerMonitorRecoveryThreshold: '1', providerMonitorExemptStatusCodes: '',
  strategy: 'Failover', affinity: false, affinityTtl: '30', circuitBreaker: false,
  themeSkin: 'sepia', themeMode: 'dark', logStyle: 'sepia', accent: 'Sage', reducedMotion: false, compact: false,
  chinaMode: false, exchangeRate: DEFAULT_EXCHANGE_RATE,
  requireApproval: true, pluginNetwork: false, pluginSecrets: false,
  normalizePrefixes: [], normalizeSuffixes: [], normalizeMappings: [],
  aiPoolEnabled: false,
  mcpServerEnabled: true,
  proxyPoolEnabled: false,
  requireTotpForKeyCopy: true,
  keyLoginMaxFailed: '5',
  singBoxPath: '',
  // One GitHub accelerator prefix per line; the server's `update_mirrors`.
  updateMirrors: BUILTIN_UPDATE_MIRRORS.join('\n'),
  sharedThemeEnabled: false,
  navLayout: 'sepia',
  sidebarWidth: 216,
}

/** Browser-local interface preferences; gateway configuration is persisted by the gateway. */
export const interfacePreferenceKeys = ['language', 'themeSkin', 'themeMode', 'logStyle', 'accent', 'reducedMotion', 'compact', 'chinaMode', 'exchangeRate'] as const

/**
 * The interface preferences to keep for this browser. While the gateway
 * shares a theme the theme fields of `settings` hold that shared theme: the
 * browser keeps its own (last stored) underneath, so it is back when sharing
 * ends.
 */
export function pickInterfacePreferences(
  settings: Partial<Settings>,
  stored: Partial<Settings> = settings,
): Partial<Settings> {
  const picked: Partial<Settings> = {}
  const shared = settings.sharedThemeEnabled === true
  const sharedKeys: readonly string[] = sharedThemeSettingKeys
  for (const key of interfacePreferenceKeys) {
    const value = shared && sharedKeys.includes(key) ? stored[key] : settings[key]
    if (value !== undefined) Object.assign(picked, { [key]: value })
  }
  return picked
}

/** Restore only interface preferences; a previous database's server fields never leak across databases. */
export function readBrowserSettings(raw: string | null): Settings {
  try {
    const stored = raw ? JSON.parse(raw)?.settings : undefined
    // A theme saved before skins and modes were split apart still selects the
    // same look; an explicit newer choice wins over it.
    const legacy = typeof stored?.theme === 'string' ? legacyThemePreference(stored.theme) : {}
    const picked = {
      ...defaultSettings,
      ...legacy,
      ...pickInterfacePreferences(stored ?? {}),
    }
    return { ...picked, exchangeRate: normalizeExchangeRate(picked.exchangeRate) }
  } catch {
    return defaultSettings
  }
}

/** Every field the console persists through POST /api/v1/settings. */
export const serverSettingKeys = [
  'workspace',
  'deployment',
  'protocol',
  'host',
  'port',
  'retries',
  'connectTimeout',
  'firstByteTimeout',
  'streamIdleTimeout',
  'retryAfterCap',
  'providerMonitorInterval',
  'providerMonitorTimeout',
  'providerMonitorFailureThreshold',
  'providerMonitorRecoveryThreshold',
  'providerMonitorExemptStatusCodes',
  'logBodies',
  'bodyRetentionDays',
  'statsRetentionDays',
  'normalizePrefixes',
  'normalizeSuffixes',
  'normalizeMappings',
  'aiPoolEnabled',
  'mcpServerEnabled',
  'proxyPoolEnabled',
  'requireTotpForKeyCopy',
  'keyLoginMaxFailed',
  'singBoxPath',
  'updateMirrors',
  'sharedThemeEnabled',
  'themeSkin',
  'themeMode',
  'logStyle',
  'accent',
  'navLayout',
  'sidebarWidth',
] as const

type ServerSettingKey = (typeof serverSettingKeys)[number]

const serverSettingWireKeys: Record<ServerSettingKey, string> = {
  workspace: 'workspace_name',
  deployment: 'gateway_deployment',
  protocol: 'gateway_protocol',
  host: 'gateway_host',
  port: 'gateway_port',
  retries: 'max_attempts',
  connectTimeout: 'connect_timeout_seconds',
  firstByteTimeout: 'first_byte_timeout_seconds',
  streamIdleTimeout: 'stream_idle_timeout_seconds',
  retryAfterCap: 'retry_after_cap_seconds',
  providerMonitorInterval: 'provider_monitor_interval_seconds',
  providerMonitorTimeout: 'provider_monitor_timeout_seconds',
  providerMonitorFailureThreshold: 'provider_monitor_failure_threshold',
  providerMonitorRecoveryThreshold: 'provider_monitor_recovery_threshold',
  providerMonitorExemptStatusCodes: 'provider_monitor_exempt_status_codes',
  logBodies: 'log_bodies',
  bodyRetentionDays: 'body_retention_days',
  statsRetentionDays: 'stats_retention_days',
  normalizePrefixes: 'model_normalize_router_prefixes',
  normalizeSuffixes: 'model_normalize_functional_suffixes',
  normalizeMappings: 'model_normalize_explicit_mappings',
  aiPoolEnabled: 'ai_pool_enabled',
  mcpServerEnabled: 'mcp_server_enabled',
  proxyPoolEnabled: 'proxy_pool_enabled',
  requireTotpForKeyCopy: 'require_totp_for_key_copy',
  keyLoginMaxFailed: 'key_login_max_failed',
  singBoxPath: 'sing_box_path',
  updateMirrors: 'update_mirrors',
  sharedThemeEnabled: 'shared_theme_enabled',
  themeSkin: 'shared_theme_skin',
  themeMode: 'shared_theme_mode',
  logStyle: 'shared_theme_log_style',
  accent: 'shared_theme_accent',
  navLayout: 'shared_theme_nav_layout',
  sidebarWidth: 'shared_theme_sidebar_width',
}

/**
 * The theme every console of this gateway shows while an administrator
 * shares one (`shared_theme_*` settings). Each browser's own theme stays in
 * its local storage underneath and returns when sharing is turned off.
 */
export type SharedTheme = {
  skin: ThemeSkin
  mode: ThemeModeChoice
  accent: string
  logStyle: 'sepia' | 'octopus'
  navLayout: NavLayout
  sidebarWidth: number
}

/** Settings fields a shared theme owns while it is shared. */
export const sharedThemeSettingKeys = ['themeSkin', 'themeMode', 'logStyle', 'accent', 'navLayout', 'sidebarWidth'] as const satisfies readonly (typeof serverSettingKeys)[number][]

/**
 * `settings` with this browser's own theme in place of a shared one it was
 * showing. Local storage kept that own theme while the shared one was shown.
 */
export function withBrowserTheme(
  settings: Settings,
  storage?: Pick<Storage, 'getItem'>,
): Settings {
  // Resolved here rather than as a default argument: only this function reads
  // the browser's storage.
  const store = storage ?? (typeof localStorage === 'undefined' ? undefined : localStorage)
  const own = readBrowserSettings(store?.getItem('sepia.workspace.v1') ?? null)
  return {
    ...settings,
    sharedThemeEnabled: false,
    themeSkin: own.themeSkin,
    themeMode: own.themeMode,
    accent: own.accent,
    logStyle: own.logStyle,
  }
}

/**
 * `settings` showing `theme`, the theme the gateway shares right now
 * (`null`: none). Settings that were showing a shared theme get this
 * browser's own back.
 */
export function showingSharedTheme(
  settings: Settings,
  theme: SharedTheme | null,
  storage?: Pick<Storage, 'getItem'>,
): Settings {
  if (theme) {
    return {
      ...settings,
      sharedThemeEnabled: true,
      themeSkin: theme.skin,
      themeMode: theme.mode,
      accent: theme.accent,
      logStyle: theme.logStyle,
      navLayout: theme.navLayout,
      sidebarWidth: theme.sidebarWidth,
    }
  }
  if (!settings.sharedThemeEnabled) return settings
  return withBrowserTheme(settings, storage)
}

function serverSettingWireValue(key: ServerSettingKey, settings: Settings): unknown {
  switch (key) {
    case 'retries':
      return Number(settings.retries)
    case 'connectTimeout':
      return Number(settings.connectTimeout)
    case 'firstByteTimeout':
      return Number(settings.firstByteTimeout)
    case 'streamIdleTimeout':
      return Number(settings.streamIdleTimeout)
    case 'retryAfterCap':
      return Number(settings.retryAfterCap)
    case 'providerMonitorInterval':
      return Number(settings.providerMonitorInterval)
    case 'providerMonitorTimeout':
      return Number(settings.providerMonitorTimeout)
    case 'providerMonitorFailureThreshold':
      return Number(settings.providerMonitorFailureThreshold)
    case 'providerMonitorRecoveryThreshold':
      return Number(settings.providerMonitorRecoveryThreshold)
    case 'providerMonitorExemptStatusCodes':
      return parseProviderMonitorStatusCodes(settings.providerMonitorExemptStatusCodes)
    case 'bodyRetentionDays':
      return Number(settings.bodyRetentionDays)
    case 'statsRetentionDays':
      return Number(settings.statsRetentionDays)
    case 'keyLoginMaxFailed':
      return parseKeyLoginMaxFailed(settings.keyLoginMaxFailed)
    case 'updateMirrors':
      return parseUpdateMirrors(settings.updateMirrors)
    default:
      return settings[key]
  }
}

export function parseKeyLoginMaxFailed(value: string): number | null {
  const limit = Number(value)
  return Number.isInteger(limit) && limit >= 1 && limit <= 100 ? limit : null
}

export function parseProviderMonitorStatusCodes(value: string): number[] | null {
  const trimmed = value.trim()
  if (!trimmed) return []
  const parts = trimmed.split(/[\s,，、]+/).filter(Boolean)
  const codes = parts.map((part) => Number(part))
  if (codes.some((code) => !Number.isInteger(code) || code < 100 || code > 599)) return null
  return [...new Set(codes)].sort((left, right) => left - right)
}

/**
 * Server settings a replica may still save: the ones describing its own
 * site (name, address, local executable). Every other server setting is
 * mirrored from the primary and stays read-only there.
 */
export function siteLocalServerSettingKeys(): ServerSettingKey[] {
  return serverSettingKeys.filter((key) => isSiteLocalSetting(serverSettingWireKeys[key]))
}

/** Only server fields the admin intentionally changed; untouched server state stays out of the PATCH. */
export function changedServerSettings(draft: Settings, baseline: Settings): Record<string, unknown> {
  const changed: Record<string, unknown> = {}
  // Turning the shared theme on stores every part of it, even the parts this
  // draft left alone: until then they were only this browser's own theme.
  const sharingStarted = draft.sharedThemeEnabled && !baseline.sharedThemeEnabled
  const sharedKeys: readonly (typeof serverSettingKeys)[number][] = sharedThemeSettingKeys
  for (const key of serverSettingKeys) {
    // With no shared theme the theme fields are this browser's own preferences.
    if (sharedKeys.includes(key) && !draft.sharedThemeEnabled) continue
    if (!sharedKeys.includes(key) || !sharingStarted) {
      if (JSON.stringify(draft[key]) === JSON.stringify(baseline[key])) continue
    }
    changed[serverSettingWireKeys[key]] = serverSettingWireValue(key, draft)
  }
  return changed
}

/** Rebase only untouched fields; external refreshes are not local edits. */
export function mergeSettingsDraft(draft: Settings, baseline: Settings, latest: Settings): Settings {
  const merged = { ...latest }
  for (const key of Object.keys(draft) as (keyof Settings)[]) {
    if (JSON.stringify(draft[key]) !== JSON.stringify(baseline[key])) {
      Object.assign(merged, { [key]: draft[key] })
    }
  }
  return merged
}
