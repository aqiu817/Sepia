import {
  ApiError,
  apiClient,
  mapPlugin,
  mapProvider,
  mapRequest,
  mapRoute,
  type ApiAnalytics,
  type ApiClientKey,
  type ApiGroup,
  type ApiModelGroup,
  type ApiPlugin,
  type ApiProvider,
  type ApiRequest,
  type ApiRoute,
  type ApiSettings,
} from './api.ts'
import type { ChannelGroup, Plugin, Provider, RequestRecord, RouteRule, Settings } from './workspace.tsx'
import { BUILTIN_UPDATE_MIRRORS, defaultSettings, showingSharedTheme, type SharedTheme } from './settings.ts'

export const workspaceDomains = [
  'providers',
  'routes',
  'requests',
  'analytics',
  'keys',
  'groups',
  'modelGroups',
  'settings',
  'plugins',
] as const

export type WorkspaceDomain = typeof workspaceDomains[number]

export type WorkspaceData = {
  providers: Provider[]
  routes: RouteRule[]
  requests: RequestRecord[]
  analytics: ApiAnalytics
  /** The sliding period the `analytics` snapshot was read with; empty before the first read. */
  analyticsPeriod: string
  clientKeys: ApiClientKey[]
  channelGroups: ChannelGroup[]
  modelGroups: ApiModelGroup[]
  plugins: Plugin[]
  version: string
  settings: Settings
}

export const emptyAnalytics: ApiAnalytics = {
  requests: 0,
  successful: 0,
  failed: 0,
  cancelled: 0,
  in_flight: 0,
  input_tokens: 0,
  output_tokens: 0,
  cost_micros: 0,
}

// A full GET /api/v1/settings returns only explicitly stored keys. Absent keys
// use the gateway's own defaults, never a browser value left over from another
// database; browser-local interface preferences still come from `current`.
export function mergeServerSettings(
  current: Settings,
  server: ApiSettings,
  storage?: Pick<Storage, 'getItem'>,
): Settings {
  const merged: Settings = {
    ...current,
    retries: String(server.max_attempts ?? defaultSettings.retries),
    connectTimeout: String(server.connect_timeout_seconds ?? defaultSettings.connectTimeout),
    firstByteTimeout: String(server.first_byte_timeout_seconds ?? defaultSettings.firstByteTimeout),
    streamIdleTimeout: String(server.stream_idle_timeout_seconds ?? defaultSettings.streamIdleTimeout),
    retryAfterCap: String(server.retry_after_cap_seconds ?? defaultSettings.retryAfterCap),
    providerMonitorInterval: String(server.provider_monitor_interval_seconds ?? defaultSettings.providerMonitorInterval),
    providerMonitorTimeout: String(server.provider_monitor_timeout_seconds ?? defaultSettings.providerMonitorTimeout),
    providerMonitorFailureThreshold: String(server.provider_monitor_failure_threshold ?? defaultSettings.providerMonitorFailureThreshold),
    providerMonitorRecoveryThreshold: String(server.provider_monitor_recovery_threshold ?? defaultSettings.providerMonitorRecoveryThreshold),
    providerMonitorExemptStatusCodes: (server.provider_monitor_exempt_status_codes ?? []).join(', '),
    updateMirrors: (server.update_mirrors ?? BUILTIN_UPDATE_MIRRORS).join('\n'),
    logBodies: server.log_bodies ?? defaultSettings.logBodies,
    bodyRetentionDays: String(server.body_retention_days ?? defaultSettings.bodyRetentionDays),
    statsRetentionDays: String(server.stats_retention_days ?? defaultSettings.statsRetentionDays),
    normalizePrefixes: server.model_normalize_router_prefixes ?? defaultSettings.normalizePrefixes,
    normalizeSuffixes: server.model_normalize_functional_suffixes ?? defaultSettings.normalizeSuffixes,
    normalizeMappings: server.model_normalize_explicit_mappings ?? defaultSettings.normalizeMappings,
    aiPoolEnabled: server.ai_pool_enabled ?? defaultSettings.aiPoolEnabled,
    mcpServerEnabled: server.mcp_server_enabled ?? defaultSettings.mcpServerEnabled,
    proxyPoolEnabled: server.proxy_pool_enabled ?? defaultSettings.proxyPoolEnabled,
    requireTotpForKeyCopy: server.require_totp_for_key_copy ?? defaultSettings.requireTotpForKeyCopy,
    keyLoginMaxFailed: String(server.key_login_max_failed ?? defaultSettings.keyLoginMaxFailed),
    singBoxPath: server.sing_box_path ?? defaultSettings.singBoxPath,
    workspace: server.workspace_name ?? defaultSettings.workspace,
    deployment: server.gateway_deployment ?? defaultSettings.deployment,
    protocol: server.gateway_protocol ?? defaultSettings.protocol,
    host: server.gateway_host ?? defaultSettings.host,
    port: server.gateway_port ?? defaultSettings.port,
  }
  // While the gateway shares a theme it replaces this browser's own. A part
  // missing from the store takes the gateway's own default.
  const shared: SharedTheme | null = server.shared_theme_enabled
    ? {
        skin: server.shared_theme_skin ?? 'sepia',
        mode: server.shared_theme_mode ?? 'dark',
        accent: server.shared_theme_accent ?? 'Sage',
        logStyle: server.shared_theme_log_style ?? 'sepia',
        navLayout: server.shared_theme_nav_layout ?? 'sepia',
        sidebarWidth: server.shared_theme_sidebar_width ?? 216,
      }
    : null
  // Sharing may have been switched off by another console or by the gateway
  // since this browser's settings were read: a browser that was showing the
  // shared theme gets its own back from local storage, never the shared one
  // written over it.
  const shown = showingSharedTheme(
    { ...merged, sharedThemeEnabled: current.sharedThemeEnabled === true },
    shared,
    storage,
  )
  return { ...shown, sharedThemeEnabled: shared !== null }
}

function enrichProviders(providers: Provider[], analytics: ApiAnalytics): Provider[] {
  const stats = analytics.by_provider || []
  return providers.map((provider) => {
    const stat = stats.find((item) => item.provider_id === provider.id)
    // `requests` counts distinct client requests, `attempts` counts upstream
    // attempts (failover retries included); health is the true attempt
    // success rate so a channel is not credited for failover elsewhere.
    const requests = stat?.requests || 0
    const attempts = stat?.attempts || 0
    return {
      ...provider,
      latency: Math.round(stat?.latency_ms || 0),
      requests: String(requests),
      attempts: String(attempts),
      success: attempts ? `${((stat?.successful_attempts || 0) / attempts * 100).toFixed(2)}%` : '—',
    }
  })
}

/** A committed mutation cannot be rolled back by a failed read-after-write. */
export async function completeWorkspaceMutation<Value>(
  operation: () => Promise<Value>,
  refresh: () => Promise<void>,
  onRefreshError: (cause: unknown) => void,
  shouldNotifyRefreshError: () => boolean = () => true,
): Promise<Value> {
  const result = await operation()
  try { await refresh() } catch (cause) {
    if (shouldNotifyRefreshError()) onRefreshError(cause)
  }
  return result
}

/** Reads share one queue; a traffic hint must never invalidate a configuration read. */
export class WorkspaceRefreshQueue {
  private tail: Promise<unknown> = Promise.resolve()

  run<Value>(operation: () => Promise<Value>): Promise<Value> {
    const result = this.tail.then(operation)
    this.tail = result.catch(() => undefined)
    return result
  }
}

// Race the whole client call, including body consumption. Some transports
// ignore abort, so cancellation must also release the FIFO independently.
export async function readGatewayResource<T>(fetcher: typeof fetch, url: string, parent: AbortSignal): Promise<T> {
  const cancelled = () => new DOMException('Workspace read cancelled', 'AbortError')
  if (parent.aborted) throw cancelled()
  const child = new AbortController()
  // apiClient reads the body before constructing its error. Keep a denial
  // local to this request in case the body never finishes.
  let deniedStatus: number | undefined
  const client = apiClient(async (input, init) => {
    const response = await fetcher(input, init)
    if (!child.signal.aborted && (response.status === 401 || response.status === 403)) deniedStatus = response.status
    return response
  })
  let timer: ReturnType<typeof setTimeout> | undefined
  let cancel: (() => void) | undefined
  const deadline = new Promise<never>((_, reject) => {
    const stop = (cause: DOMException) => {
      reject(cause)
      child.abort()
    }
    cancel = () => stop(cancelled())
    timer = setTimeout(() => stop(new DOMException('Workspace read timed out', 'TimeoutError')), 15_000)
    parent.addEventListener('abort', cancel, { once: true })
  })
  try {
    return await Promise.race([client<T>(url, { signal: child.signal }), deadline])
  } catch (cause) {
    if (parent.aborted || deniedStatus === undefined) throw cause
    if (cause instanceof ApiError && cause.status === deniedStatus) throw cause
    throw new ApiError(`Request failed (${deniedStatus})`, deniedStatus)
  } finally {
    if (cancel) parent.removeEventListener('abort', cancel)
    clearTimeout(timer)
  }
}

type RawParts = {
  providers: ApiProvider[]
  routes: ApiRoute[]
  requests: ApiRequest[]
  analytics: ApiAnalytics
  keys: ApiClientKey[]
  groups: ApiGroup[]
  modelGroups: { groups: ApiModelGroup[] }
  settings: ApiSettings
  plugins: ApiPlugin[]
  version: { version: string }
}
export type ReadPart = keyof RawParts
export type ReadReport = {
  next: WorkspaceData
  applied: ReadonlySet<ReadPart>
  failed: ReadonlyMap<ReadPart, unknown>
  retry: readonly WorkspaceDomain[]
}

const readParts = [...workspaceDomains, 'version'] as const

/** Preserve the original error, independent of the order in which GETs settle. */
export function workspaceFailure(
  failed: ReadReport['failed'],
  domains: readonly WorkspaceDomain[] | 'all' = 'all',
): { cause: unknown } | undefined {
  let first: { cause: unknown } | undefined
  for (const part of readParts) {
    if (!failed.has(part) || (domains !== 'all' && (part === 'version' || !domains.includes(part)))) continue
    const cause = failed.get(part)
    if (cause instanceof ApiError && cause.status === 403) return { cause }
    first ??= { cause }
  }
  return first
}

function transientReadError(cause: unknown) {
  if (cause instanceof ApiError) return [502, 503, 504].includes(cause.status)
  return cause instanceof TypeError ||
    (cause instanceof DOMException && (cause.name === 'TimeoutError' || cause.name === 'NetworkError'))
}

export async function readWorkspaceBatch(
  fetcher: typeof fetch,
  current: WorkspaceData | (() => WorkspaceData),
  domains: readonly WorkspaceDomain[],
  period: string,
  includeVersion: boolean,
  batch = new AbortController(),
  periodIsCurrent: () => boolean = () => true,
): Promise<ReadReport> {
  const requested = new Set<ReadPart>(domains)
  if (requested.has('providers')) requested.add('routes')
  if (includeVersion) requested.add('version')
  const raw: Partial<RawParts> = {}
  const failed = new Map<ReadPart, unknown>()
  const retry = new Set<WorkspaceDomain>()
  async function read<K extends ReadPart>(part: K) {
    if (!requested.has(part)) return
    const path = part === 'modelGroups' ? 'model-groups'
      : part === 'analytics' ? `analytics?period=${encodeURIComponent(period)}` : part
    try {
      raw[part] = await readGatewayResource<RawParts[K]>(fetcher, `/api/v1/${path}`, batch.signal)
    } catch (cause) {
      if (cause instanceof ApiError && cause.status === 401) {
        batch.abort()
        throw cause
      }
      failed.set(part, cause)
      if (part !== 'version' && transientReadError(cause)) retry.add(part)
    }
  }
  await Promise.all(readParts.map(read))
  if (batch.signal.aborted) throw new DOMException('Workspace read cancelled', 'AbortError')
  if (!periodIsCurrent()) {
    requested.delete('analytics')
    failed.delete('analytics')
    retry.delete('analytics')
  }
  const snapshot = typeof current === 'function' ? current() : current
  return mergeWorkspaceParts(snapshot, period, requested, raw, failed, retry)
}

function mergeWorkspaceParts(
  snapshot: WorkspaceData,
  period: string,
  requested: ReadonlySet<ReadPart>,
  raw: Partial<RawParts>,
  failed: Map<ReadPart, unknown>,
  retry: Set<WorkspaceDomain>,
): ReadReport {
  const next = { ...snapshot }
  const applied = new Set<ReadPart>()
  // Mapping errors are local data errors, never transient transport failures.
  function apply<K extends ReadPart>(part: K, map: (value: RawParts[K]) => void) {
    if (!requested.has(part) || failed.has(part)) return
    try {
      const value = raw[part]
      if (!value || typeof value !== 'object') throw new Error(`Invalid ${part} response`)
      map(value)
      applied.add(part)
    } catch (cause) {
      failed.set(part, cause)
    }
  }

  if (requested.has('providers')) {
    // Build both before publishing either. A routes-only read has no such dependency.
    if (!failed.has('routes')) {
      apply('providers', providers => {
        const mapped = enrichProviders(providers.map(mapProvider), snapshot.analytics)
        if (!Array.isArray(raw.routes)) throw new Error('Invalid routes response')
        const routes = raw.routes.map(route => mapRoute(route, mapped))
        next.providers = mapped
        next.routes = routes
        applied.add('routes')
      })
    }
    const failure = workspaceFailure(failed, ['providers', 'routes'])
    if (failure) {
      const canRetry = (!failed.has('providers') || retry.has('providers')) &&
        (!failed.has('routes') || retry.has('routes'))
      retry.delete('routes')
      if (canRetry) retry.add('providers')
      else retry.delete('providers')
      failed.set('routes', failure.cause)
      failed.set('providers', failure.cause)
    }
  } else {
    apply('routes', routes => { next.routes = routes.map(route => mapRoute(route, next.providers)) })
  }
  apply('analytics', analytics => {
    if (typeof analytics.requests !== 'number' ||
        (analytics.by_provider != null && !Array.isArray(analytics.by_provider))) throw new Error('Invalid analytics response')
    next.providers = enrichProviders(next.providers, analytics)
    next.analytics = analytics
    next.analyticsPeriod = period
  })
  apply('settings', settings => {
    if (Array.isArray(settings)) throw new Error('Invalid settings response')
    next.settings = mergeServerSettings(snapshot.settings, settings)
  })
  apply('requests', requests => { next.requests = requests.map(mapRequest) })
  apply('plugins', plugins => { next.plugins = plugins.map(mapPlugin) })
  apply('keys', keys => {
    if (!Array.isArray(keys)) throw new Error('Invalid keys response')
    next.clientKeys = keys
  })
  apply('groups', groups => {
    if (!Array.isArray(groups)) throw new Error('Invalid groups response')
    next.channelGroups = groups
  })
  apply('modelGroups', data => {
    if (!Array.isArray(data.groups)) throw new Error('Invalid model groups response')
    next.modelGroups = data.groups
  })
  apply('version', data => {
    if (typeof data.version !== 'string' || !data.version.trim()) throw new Error('Missing gateway version')
    next.version = data.version
  })
  return { next, applied, failed, retry: workspaceDomains.filter(domain => retry.has(domain)) }
}

export async function loadWorkspaceSnapshot(
  fetcher: typeof fetch,
  current: WorkspaceData | (() => WorkspaceData),
  domains: readonly WorkspaceDomain[],
  period: string,
  includeVersion: boolean,
  commit?: (next: WorkspaceData) => WorkspaceData | void,
  batch = new AbortController(),
): Promise<WorkspaceData> {
  const report = await readWorkspaceBatch(fetcher, current, domains, period, includeVersion, batch)
  const next = report.applied.size ? commit?.(report.next) ?? report.next : report.next
  const failure = workspaceFailure(report.failed)
  if (failure) throw failure.cause
  return next
}
