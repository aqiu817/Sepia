import { useEffect, useLayoutEffect, useReducer, useRef, useState } from 'react'
import {
  Bot,
  Check,
  Cloud,
  Copy,
  Database,
  Download,
  EyeOff,
  HardDrive,
  Monitor,
  Moon,
  Network,
  RotateCcw,
  Save,
  Settings2,
  ShieldCheck,
  SlidersHorizontal,
  Sun,
  Trash2,
  Waypoints,
} from 'lucide-react'
import { downloadFile, useLocale, useWorkspace, useTranslation, type Settings } from '../workspace'
import { api } from '../api'
import { gatewayPreviewUrl, gatewayUrl } from '../gateway'
import { isSiteLocalSetting } from '../site'
import { changedServerSettings, interfacePreferenceKeys, parseKeyLoginMaxFailed, parseProviderMonitorStatusCodes, serverSettingKeys, sharedThemeSettingKeys, siteLocalServerSettingKeys } from '../settings'
import { formatRequestDateTime } from '../analytics'
import { formatVersion } from '../self-update'
import { DialogActions, Field, InfoTip, Modal, Toggle, SectionHeading } from '../components/UI'
import { Dropdown } from './Dropdown'
import ModelNormalizeEditor from './ModelNormalizeEditor'
import { SiteSection } from './SiteSection'
import { validateNormalizeRules } from '../model-normalize'
import type { TranslationKey } from '../i18n'
import { defaultNavPrefs, lockedPages, movePageInGroup, navGroups, navPages, orderedGroupPages, readNavPrefs, setNavLayout, setPageHidden, setSidebarWidth, sidebarWidths, toggleGroupFolded, writeNavPrefs, type NavLayout, type NavPrefs } from '../nav'
import { ArrowDown, ArrowUp, ChevronDown, PanelLeft } from 'lucide-react'
import { PasskeySection, TotpSection, UserManagementSection } from './UserSecurity'
import { AiPoolSection } from './AiPoolSection'
import { ProxyPoolSection, TunnelStatusCard } from './ProxyPoolSection'
import { DatabaseSection } from './DatabaseSection'
import { BackupSection } from './BackupSection'
import { PrivacySection } from './PrivacySection'
import { themeSkins, type ThemeModeChoice, type ThemeSkin } from '../theme'

/** Preview swatch of one theme under the selected colour mode. */
function themePreview(skin: ThemeSkin, mode: ThemeModeChoice): string {
  if (mode === 'system') {
    return skin === 'octopus' ? 'octopus-system-preview' : 'system-preview'
  }
  return `${skin === 'octopus' ? 'octopus-' : ''}${mode}-preview`
}

type SettingsTab =
  | 'General'
  | 'Gateway'
  | 'Routing'
  | 'AI'
  | 'Proxy'
  | 'Appearance'
  | 'Security'
  | 'Navigation'
  | 'Privacy'
  | 'Database'
  | 'Site'

const tabs = [
  { name: 'General', icon: Settings2, key: 'general', description: 'generalDescription' },
  { name: 'Gateway', icon: Network, key: 'gateway', description: 'gatewayDescription' },
  {
    name: 'Routing',
    icon: SlidersHorizontal,
    key: 'routing',
    description: 'routingDefaultsDescription',
  },
  { name: 'AI', icon: Bot, key: 'ai', description: 'aiDescription' },
  { name: 'Proxy', icon: Network, key: 'proxy', description: 'proxyDescription' },
  { name: 'Appearance', icon: Sun, key: 'appearance', description: 'appearanceDescription' },
  { name: 'Security', icon: ShieldCheck, key: 'security', description: 'securityDescription' },
  { name: 'Privacy', icon: EyeOff, key: 'privacy', description: 'privacyTabDescription' },
  { name: 'Navigation', icon: PanelLeft, key: 'navCustomize', description: 'navCustomizeDescription' },
  // The ninth destination is the approved admin-only database exception.
  { name: 'Database', icon: Database, key: 'database', description: 'databaseDescription' },
  { name: 'Site', icon: Waypoints, key: 'siteTab', description: 'siteTabDescription' },
] as const


function SettingRow({
  title,
  description,
  descriptionTip = false,
  children,
}: {
  title: string
  description: string
  descriptionTip?: boolean
  children: React.ReactNode
}) {
  return (
    <div className="setting-row">
      <div>
        <h4>{title}{descriptionTip && <InfoTip text={description} />}</h4>
        {!descriptionTip && <p>{description}</p>}
      </div>
      <div className="setting-control">{children}</div>
    </div>
  )
}

function SettingsField({
  label,
  value,
  onChange,
  type = 'text',
  hint,
  required = true,
  disabled = false,
}: {
  label: string
  value: string
  onChange: (value: string) => void
  type?: string
  hint?: string
  required?: boolean
  disabled?: boolean
}) {
  return (
    <label className="settings-field">
      <span>{label}{hint && <InfoTip text={hint} />}</span>
      <input
        className="field"
        type={type}
        value={value}
        required={required}
        onChange={(e) => onChange(e.target.value)}
        disabled={disabled}
      />
    </label>
  )
}

function SelectField({
  label,
  value,
  options,
  onChange,
  optionLabels = {},
}: {
  label: string
  value: string
  options: string[]
  onChange: (value: string) => void
  optionLabels?: Record<string, string>
}) {
  return (
    <Dropdown
      label={label}
      value={value}
      options={options.map((option) => ({ value: option, label: optionLabels[option] || option }))}
      onChange={onChange}
    />
  )
}

/** The clear-history job: `DELETE /api/v1/requests` starts it and `GET /api/v1/requests/clear` reports its progress. */
type RequestClearJob = {
  started_at?: string
  phase?: 'deleting' | 'done' | 'failed'
  deleted_rows: number
  error: string | null
  keep_stats?: boolean
}

type Patch = Partial<Settings>

// The shell remains mounted if the user leaves Settings during the readback.
export type ThemeSwitch = {
  phase: 'saving' | 'unconfirmed'
  theme: Pick<Settings, 'sharedThemeEnabled'> & Partial<Pick<Settings, (typeof sharedThemeSettingKeys)[number]>>
}

type DraftState = {
  sent: Patch | null
  edits: Patch
  shared: boolean
  pendingShared?: boolean
  awaitingRead: readonly (keyof Settings)[]
}
type DraftAction =
  | { type: 'edit'; patch: Patch; settings: Settings }
  | { type: 'sync'; settings: Settings; locked: readonly (keyof Settings)[]; unconfirmed: boolean }
  | { type: 'ack'; confirmed: boolean }
  | { type: 'begin' | 'reject' | 'discard' }

const themeKeys: readonly (keyof Settings)[] = sharedThemeSettingKeys
const patchKeys = (patch: Patch) => Object.keys(patch) as (keyof Settings)[]
const equalValue = (left: unknown, right: unknown) => JSON.stringify(left) === JSON.stringify(right)

function draftReducer(state: DraftState, action: DraftAction): DraftState {
  switch (action.type) {
    case 'begin': {
      // While a read is outstanding, a local-only save cannot confirm server edits.
      const sent = { ...state.edits }
      const edits: Patch = {}
      for (const key of state.awaitingRead) {
        if (!(key in sent)) continue
        Object.assign(edits, { [key]: sent[key] })
        delete sent[key]
      }
      return { ...state, sent, edits }
    }
    case 'ack': {
      const sent = state.sent ?? {}
      const shared = sent.sharedThemeEnabled ?? state.shared
      const pendingShared = action.confirmed ? state.pendingShared : sent.sharedThemeEnabled
      // The refresh and ACK can land together, before sync has seen the switch.
      return {
        ...state, sent: null, pendingShared,
        shared: action.confirmed ? shared : state.shared,
        // A sharing switch changes ownership of the entire theme, even fields
        // absent from sent. Keep later edits separate until the read confirms it.
        awaitingRead: action.confirmed ? state.awaitingRead : serverSettingKeys.filter((key) => {
          if (!themeKeys.includes(key)) return key in sent
          return pendingShared !== undefined || (shared && key in sent)
        }),
      }
    }
    case 'reject':
      return { ...state, sent: null, edits: { ...state.sent, ...state.edits } }
    case 'discard':
      return { ...state, sent: null, edits: {} }
    case 'edit': {
      const edits = { ...state.edits, ...action.patch }
      // Even a return to the pre-save value is an edit while the POST is pending.
      if (!state.sent) {
        if (action.patch.sharedThemeEnabled === false && !action.settings.sharedThemeEnabled) {
          delete edits.navLayout
          delete edits.sidebarWidth
        }
        for (const key of patchKeys(action.patch)) {
          if (!state.awaitingRead.includes(key) && equalValue(edits[key], action.settings[key])) delete edits[key]
        }
      }
      return { ...state, edits }
    }
    case 'sync': {
      const { settings, locked } = action
      const shared = settings.sharedThemeEnabled
      if (shared === state.shared && !state.sent && !state.awaitingRead.length && !patchKeys(state.edits).length) return state
      const awaitingRead = action.unconfirmed ? state.awaitingRead : []
      const sent = state.sent && { ...state.sent }
      const edits = { ...state.edits }
      // An external ownership change must not turn a browser edit into a server write.
      const ownerChanged = state.pendingShared === undefined
        ? shared !== state.shared
        : !action.unconfirmed && shared !== state.pendingShared
      const switched = ownerChanged && sent?.sharedThemeEnabled !== shared && edits.sharedThemeEnabled !== shared
      for (const key of patchKeys({ ...sent, ...edits })) {
        if (locked.includes(key) || (switched && themeKeys.includes(key))) {
          if (sent) delete sent[key]
          delete edits[key]
        } else if (!sent && !awaitingRead.includes(key) && equalValue(edits[key], settings[key])) {
          delete edits[key]
        }
      }
      // With sharing off, navigation lives entirely in navPrefs. A later
      // re-enable is the only draft that can still submit these two fields.
      if (!sent && !shared && !edits.sharedThemeEnabled && !awaitingRead.includes('sharedThemeEnabled')) {
        delete edits.navLayout
        delete edits.sidebarWidth
      }
      return { sent, edits, shared, awaitingRead, pendingShared: action.unconfirmed ? state.pendingShared : undefined }
    }
  }
}

function localDelta(before: Settings, submitted: Settings) {
  return interfacePreferenceKeys
    .filter((key) => key !== 'language' && before[key] !== submitted[key] &&
      !(themeKeys.includes(key) && (before.sharedThemeEnabled || submitted.sharedThemeEnabled)))
    .map((key) => ({ key, before: before[key], value: submitted[key] }))
}

function applyLocalDelta(current: Settings, delta: ReturnType<typeof localDelta>): Settings {
  const next = { ...current }
  for (const { key, before, value } of delta) {
    if (current[key] !== before || (current.sharedThemeEnabled && themeKeys.includes(key))) continue
    Object.assign(next, { [key]: value })
  }
  return next
}

export default function SettingsView({ themeSwitch, setThemeSwitch }: {
  themeSwitch: ThemeSwitch | undefined
  setThemeSwitch: React.Dispatch<React.SetStateAction<ThemeSwitch | undefined>>
}) {
  const {
    settings,
    setSettings,
    notify,
    requests,
    providers,
    routes,
    plugins,
    refresh,
    run,
    version,
    session,
    status,
  } = useWorkspace()
  const t = useTranslation()
  const locale = useLocale()
  const [tab, setTab] = useState<SettingsTab>('General')
  const isAdmin = session?.role === 'admin' && session.can_edit
  // A replica mirrors every server setting that is not site-local; those
  // fields stay read-only here exactly like they do for a non-administrator.
  const isReplica = session?.site_role === 'replica'
  const siteLocalKeys = siteLocalServerSettingKeys()
  // The parts of a shared theme are gateway settings only while a theme is
  // shared; otherwise they are this browser's own preferences and stay editable.
  const lockedServerKeys: readonly (typeof serverSettingKeys)[number][] = (!isAdmin
    ? serverSettingKeys
    : isReplica
      ? serverSettingKeys.filter((key) => !siteLocalKeys.includes(key))
      : []
  ).filter((key) => !(themeKeys.includes(key) && !settings.sharedThemeEnabled))
  const [{ sent, edits, awaitingRead }, dispatch] = useReducer(draftReducer, {
    sent: null, edits: {}, shared: settings.sharedThemeEnabled, awaitingRead: [],
  })
  const saving = sent !== null || themeSwitch?.phase === 'saving'
  // The submitting form can still collect later edits. A remounted form has
  // no sent layer, so it must wait for ownership to settle before editing.
  const pendingTheme = !sent || themeSwitch?.phase === 'unconfirmed' ? themeSwitch?.theme : undefined
  const pendingThemeKeys: readonly (keyof Settings)[] = pendingTheme ? ['sharedThemeEnabled', ...themeKeys] : []
  const draft = { ...settings, ...pendingTheme, ...sent, ...edits }
  const [rateText, setRateText] = useState<string | null>(null)
  const rateInput = rateText ?? String(draft.exchangeRate)
  const active = !!session && status === 'ready'
  const generation = useRef(0)
  const inFlight = useRef(false)
  const [readFailures, setReadFailures] = useState(0)
  const unconfirmed = readFailures > 0 || themeSwitch?.phase === 'unconfirmed'
  const [retrying, setRetrying] = useState(false)
  const endpointPreview = gatewayPreviewUrl(draft)
  const [endpointCopied, setEndpointCopied] = useState(false)
  const [aiPoolBusy, setAiPoolBusy] = useState(false)
  const [mcpBusy, setMcpBusy] = useState(false)
  const [proxyBusy, setProxyBusy] = useState(false)
  const [deleteAllRoutesOpen, setDeleteAllRoutesOpen] = useState(false)
  const [clearHistoryOpen, setClearHistoryOpen] = useState(false)
  const [clearDetailsOpen, setClearDetailsOpen] = useState(false)
  // Rows the running clear job has deleted so far; null when no clear runs.
  const [clearHistoryProgress, setClearHistoryProgress] = useState<number | null>(null)
  const clearHistoryMounted = useRef(true)
  useEffect(() => {
    clearHistoryMounted.current = true
    return () => {
      clearHistoryMounted.current = false
    }
  }, [])
  const clearHistory = async (keepStats: boolean) => {
    // The clear runs as a job: the DELETE starts it, the dialog follows the
    // deleted row count until the job ended, then the emptied log is re-read.
    // (An older gateway answers the finished clear with no job.) `keep_stats`
    // clears the details only and keeps the hourly usage statistics.
    setClearHistoryProgress(0)
    try {
      let job = await api<RequestClearJob>(
        `/api/v1/requests${keepStats ? '?keep_stats=1' : ''}`,
        { method: 'DELETE' },
      )
      while (job.phase === 'deleting') {
        await new Promise<void>((resume) => setTimeout(resume, 1000))
        if (!clearHistoryMounted.current) return
        job = await api<RequestClearJob>('/api/v1/requests/clear')
        setClearHistoryProgress(job.deleted_rows)
      }
      if (job.phase === 'failed') {
        setClearHistoryProgress(null)
        notify(`${t('clearHistoryFailed')} ${job.error ?? ''}`.trim())
        return
      }
      setClearHistoryOpen(false)
      setClearDetailsOpen(false)
      setClearHistoryProgress(null)
      await refresh(undefined, ['requests', 'analytics'])
      // A second DELETE joins a running job, so the job's own mode decides
      // the notice, not the button that started this call.
      notify(t(job.keep_stats ? 'detailsCleared' : 'historyCleared'))
    } catch (cause) {
      setClearHistoryProgress(null)
      notify(cause instanceof Error ? cause.message : String(cause))
    }
  }
  const [navPrefs, setNavPrefs] = useState<NavPrefs>(() => readNavPrefs())
  const persistNav = (next: NavPrefs) => {
    setNavPrefs(next)
    writeNavPrefs(next)
    window.dispatchEvent(new Event('sepia-nav-prefs'))
  }
  useEffect(() => {
    const sync = () => setNavPrefs(readNavPrefs())
    window.addEventListener('sepia-nav-prefs', sync)
    return () => window.removeEventListener('sepia-nav-prefs', sync)
  }, [])

  useLayoutEffect(() => {
    inFlight.current = false
    dispatch({ type: 'discard' })
    setRateText(null)
    setReadFailures(0)
    setRetrying(false)
    setAiPoolBusy(false)
    setMcpBusy(false)
    setProxyBusy(false)
    return () => { generation.current++ }
  }, [session, active])

  useLayoutEffect(() => {
    dispatch({ type: 'sync', settings, locked: lockedServerKeys, unconfirmed })
  }, [settings, saving, isAdmin, isReplica, unconfirmed])

  const dirty = patchKeys({ ...sent, ...edits }).some((key) =>
    !pendingThemeKeys.includes(key) && !equalValue(draft[key], settings[key])) ||
    (draft.chinaMode && Number(rateInput) !== draft.exchangeRate)
  const hasDraft = dirty || awaitingRead.some((key) => key in edits)
  const patchDraft = (patch: Patch) => {
    if (pendingThemeKeys.some((key) => key in patch)) return
    dispatch({ type: 'edit', patch, settings })
  }
  const update = <K extends keyof Settings>(key: K, value: Settings[K]) =>
    patchDraft({ [key]: value })
  // While a theme is shared its parts belong to the gateway: only an
  // administrator of a primary gateway may change them, and the navigation
  // style and width shown are the shared ones rather than this browser's.
  const themeLocked = !!pendingTheme || lockedServerKeys.includes('themeSkin')
  const shownNavLayout = draft.sharedThemeEnabled ? draft.navLayout : navPrefs.layout
  const shownNavWidth = draft.sharedThemeEnabled ? draft.sidebarWidth : navPrefs.width

  const serverChanges = (values: Settings) => {
    if (!isAdmin) return {}
    // A pending switch must neither replay the POST nor block unrelated local saves.
    const candidate = { ...values }
    for (const key of pendingThemeKeys) Object.assign(candidate, { [key]: settings[key] })
    return Object.fromEntries(
      Object.entries(changedServerSettings(candidate, settings)).filter(([key]) => !isReplica || isSiteLocalSetting(key)),
    )
  }
  const blocked = unconfirmed && Object.keys(serverChanges(draft)).length > 0

  // run resolves after a committed POST even if the subsequent settings read failed.
  const postSettings = async (body: Record<string, unknown>) => {
    const epoch = generation.current
    let readFailed = false
    const change: ThemeSwitch | undefined = 'shared_theme_enabled' in body ? {
      phase: 'saving',
      theme: draft.sharedThemeEnabled
        ? { sharedThemeEnabled: true, ...Object.fromEntries(themeKeys.map((key) => [key, draft[key]])) }
        : { sharedThemeEnabled: false },
    } : undefined
    if (change) setThemeSwitch(change)
    try {
      await run(
        () => api('/api/v1/settings', { method: 'POST', body: JSON.stringify(body) }),
        ['settings'],
        () => {
          readFailed = true
          return epoch === generation.current
        },
      )
    } finally {
      // Release on rejection or confirmed read, even off-page. A different
      // session or a newer switch must never be affected by this completion.
      if (change) setThemeSwitch((current) => {
        if (current !== change) return current
        return readFailed ? { ...change, phase: 'unconfirmed' } : undefined
      })
    }
    if (epoch !== generation.current) return false
    if (readFailed) setReadFailures((count) => count + 1)
    return !readFailed
  }

  const retryRead = async () => {
    if (!active || retrying) return
    const epoch = generation.current
    setRetrying(true)
    try {
      await refresh(undefined, ['settings'], { background: true })
      if (themeSwitch?.phase === 'unconfirmed') setThemeSwitch((current) => current === themeSwitch ? undefined : current)
      if (epoch === generation.current) setReadFailures((count) => count === readFailures ? 0 : count)
    } catch {
      // Keep the committed-but-unconfirmed notice and its read-only retry.
    } finally {
      if (epoch === generation.current) setRetrying(false)
    }
  }

  const save = async (event: React.FormEvent) => {
    event.preventDefault()
    if (!active || inFlight.current || saving || blocked || !dirty) return
    const nextSettings =
      draft.deployment === 'local'
        ? { ...draft, protocol: 'http' as const }
        : draft.deployment === 'cloud' && draft.protocol === 'https'
          ? { ...draft, port: draft.port.trim() || '5000' }
          : draft

    if (!nextSettings.host.trim()) {
      notify(t('gatewayValidation'))
      return
    }
    const requiresPort = nextSettings.deployment === 'local' || nextSettings.protocol === 'http'
    const port = Number(nextSettings.port)
    if (requiresPort && (!Number.isInteger(port) || port < 1 || port > 65535)) {
      notify(t('gatewayValidation'))
      return
    }
    try {
      gatewayUrl(nextSettings)
    } catch {
      notify(t('gatewayValidation'))
      return
    }
    const numericRanges: [keyof Settings, number][] = [
      ['connectTimeout', 60],
      ['firstByteTimeout', 600],
      ['streamIdleTimeout', 600],
      ['retryAfterCap', 60],
    ]
    // Attempts allow 0 (unlimited retries); the other budgets start at 1.
    const retries = Number(nextSettings.retries)
    if (
      !Number.isInteger(retries) || retries < 0 || retries > 64 ||
      numericRanges.some(([key, max]) => {
        const value = Number(nextSettings[key])
        return !Number.isInteger(value) || value < 1 || value > max
      })
    ) {
      notify(t('timeoutValidation'))
      return
    }
    const retentionDays = Number(nextSettings.bodyRetentionDays)
    if (!Number.isInteger(retentionDays) || retentionDays < 0 || retentionDays > 3650) {
      notify(t('bodyRetentionValidation'))
      return
    }
    const statsRetentionDays = Number(nextSettings.statsRetentionDays)
    if (!Number.isInteger(statsRetentionDays) || statsRetentionDays < 0 || statsRetentionDays > 3650) {
      notify(t('statsRetentionValidation'))
      return
    }
    if (parseKeyLoginMaxFailed(nextSettings.keyLoginMaxFailed) === null) {
      notify(t('keyLoginMaxFailedValidation'))
      return
    }
    if (
      !Number.isFinite(nextSettings.exchangeRate) || nextSettings.exchangeRate <= 0 ||
      (nextSettings.chinaMode && (!Number.isFinite(Number(rateInput)) || Number(rateInput) <= 0))
    ) {
      notify(t('exchangeRateHint'))
      return
    }
    const monitorInterval = Number(nextSettings.providerMonitorInterval)
    const monitorTimeout = Number(nextSettings.providerMonitorTimeout)
    const monitorFailureThreshold = Number(nextSettings.providerMonitorFailureThreshold)
    const monitorRecoveryThreshold = Number(nextSettings.providerMonitorRecoveryThreshold)
    if (
      !Number.isInteger(monitorInterval) || monitorInterval < 5 || monitorInterval > 86400 ||
      !Number.isInteger(monitorTimeout) || monitorTimeout < 1 || monitorTimeout > 120 ||
      !Number.isInteger(monitorFailureThreshold) || monitorFailureThreshold < 1 || monitorFailureThreshold > 10 ||
      !Number.isInteger(monitorRecoveryThreshold) || monitorRecoveryThreshold < 1 || monitorRecoveryThreshold > 10 ||
      parseProviderMonitorStatusCodes(nextSettings.providerMonitorExemptStatusCodes) === null
    ) {
      notify(t('providerMonitorSettingsValidation'))
      return
    }
    const ruleError = validateNormalizeRules({
      routerPrefixes: nextSettings.normalizePrefixes,
      functionalSuffixes: nextSettings.normalizeSuffixes,
      explicitMappings: nextSettings.normalizeMappings,
    })
    if (ruleError) {
      notify(t(ruleError.key as TranslationKey, ruleError.params))
      return
    }

    const normalized = {
      ...nextSettings,
      workspace: nextSettings.workspace.trim(),
      host: nextSettings.host.trim(),
      port: nextSettings.port.trim(),
      exchangeRate: nextSettings.chinaMode ? Number(rateInput) : nextSettings.exchangeRate,
    }
    const serverPatch = serverChanges(normalized)
    const requiresPost = Object.keys(serverPatch).length > 0
    if (requiresPost && unconfirmed) return
    const delta = localDelta(settings, normalized).filter(({ key }) =>
      !awaitingRead.includes(key) && !pendingThemeKeys.includes(key))
    const epoch = generation.current
    inFlight.current = true
    if (rateText !== null && draft.chinaMode) {
      update('exchangeRate', normalized.exchangeRate)
      setRateText(null)
    }
    dispatch({ type: 'begin' })
    try {
      const confirmed = !requiresPost || await postSettings(serverPatch)
      if (epoch !== generation.current) return
      if (delta.length) setSettings((current) => applyLocalDelta(current, delta))
      dispatch({ type: 'ack', confirmed })
      if (confirmed && (requiresPost || delta.length)) notify(t('settingsSaved'))
    } catch (cause) {
      if (epoch !== generation.current) return
      dispatch({ type: 'reject' })
      notify(cause instanceof Error ? cause.message : String(cause))
    } finally {
      if (epoch === generation.current) inFlight.current = false
    }
  }

  const toggleService = async (body: Record<string, boolean>, setBusy: (busy: boolean) => void) => {
    if (!active || !isAdmin || isReplica || unconfirmed) return
    const epoch = generation.current
    setBusy(true)
    try {
      const confirmed = await postSettings(body)
      if (epoch === generation.current && confirmed) notify(t('settingsSaved'))
    } catch (cause) {
      if (epoch === generation.current) notify(cause instanceof Error ? cause.message : String(cause))
    } finally {
      if (epoch === generation.current) setBusy(false)
    }
  }

  const copyEndpoint = async () => {
    if (!endpointPreview) return
    try {
      await navigator.clipboard.writeText(endpointPreview)
      setEndpointCopied(true)
      setTimeout(() => setEndpointCopied(false), 1500)
      notify(t('endpointCopied'))
    } catch {
      notify(t('clipboardUnavailable'))
    }
  }

  const [mcpEndpointCopied, setMcpEndpointCopied] = useState(false)
  const copyMcpEndpoint = async () => {
    try {
      // The console is served by the gateway itself, so its own origin is the
      // endpoint an MCP client must reach — not the stored inference address,
      // which may point at a different port or a reverse-proxied host.
      await navigator.clipboard.writeText(`${window.location.origin}/mcp`)
      setMcpEndpointCopied(true)
      setTimeout(() => setMcpEndpointCopied(false), 1500)
      notify(t('endpointCopied'))
    } catch {
      notify(t('clipboardUnavailable'))
    }
  }

  const changeDeployment = (deployment: Settings['deployment']) =>
    patchDraft({ deployment, protocol: deployment === 'local' ? 'http' : 'https' })

  const exportWorkspace = () => {
    downloadFile(
      'sepia-workspace.json',
      JSON.stringify(
        { settings, providers, routes, plugins, requests, exportedAt: new Date().toISOString() },
        null,
        2,
      ),
    )
    notify(t('workspaceExported'))
  }

  // Request-log export lives here (the Requests page is a pure log view): the
  // gateway returns the latest 200 records, exported in full — the settings
  // page has no request filters.
  const exportRequests = (format: 'json' | 'csv') => {
    const exported = requests.map((row) => ({
      ...row,
      time: formatRequestDateTime(row.createdAt, locale),
      tokens: Number(row.tokens.split(',').join('')).toLocaleString(locale),
    }))
    if (format === 'json') {
      downloadFile('sepia-requests.json', JSON.stringify({
        scope: t('requestExportScope'),
        exported_at: new Date().toISOString(),
        count: requests.length,
        requests: exported,
      }, null, 2))
    } else {
      const header =
        'id,time,model,route,provider,tokens,input_tokens,output_tokens,cached_tokens,cache_write_tokens,reasoning_tokens,reasoning_effort,origin_site,latency_ms,first_byte_ms,client_ip,user_agent,status,key,cost\n'
      // Quote-doubling alone does not stop Excel/LibreOffice evaluating a
      // cell that starts with =, +, -, @ or a tab as a formula; client-sent
      // fields (user_agent, model) are attacker-controlled, so neutralize the
      // prefix with an apostrophe before quoting.
      const escape = (value: string | number) => {
        const text = String(value)
        const safe = /^[=+\-@\t]/.test(text) ? `'${text}` : text
        return `"${safe.replace(/"/g, '""')}"`
      }
      downloadFile(
        'sepia-requests.csv',
        `# ${t('requestExportScope')}\n` + header +
          exported
            .map((row) =>
              [
                row.id,
                row.time,
                row.model,
                row.route,
                row.provider,
                row.tokens,
                row.inputTokens,
                row.outputTokens,
                row.cachedTokens,
                row.cacheWriteTokens,
                row.reasoningTokens,
                row.reasoningEffort ?? '',
                row.originSite,
                row.latencyMs,
                row.firstByteMs ?? '',
                row.clientIp ?? '',
                row.userAgent ?? '',
                row.status,
                row.key,
                row.cost,
              ]
                .map(escape)
                .join(','),
            )
            .join('\n'),
        'text/csv',
      )
    }
    notify(`${requests.length} ${t('requestRecordsExported')} · ${format.toUpperCase()}`)
  }

  const activeTabMeta = tabs.find((item) => item.name === tab)!

  return (
    <div className="settings-view">
      <SectionHeading
        eyebrow={t('settings')}
        title={t('settings')}
        description={t('settingsSubtitle')}
        action={
          dirty || saving || unconfirmed ? (
            <button
              className="button primary"
              type="submit"
              form="settings-form"
              disabled={!active || !dirty || saving || blocked}
            >
              <Save size={15} />
              {t('saveChanges')}
            </button>
          ) : (
            <span className="settings-saved">
              <Check size={15} />
              {t('allSaved')}
            </span>
          )
        }
      />

      {unconfirmed && (
        <div role="alert" className="setting-note">
          {t('settingsSaved')} · {t('refresh')} {t('plazaUnavailable')}{' '}
          <button type="button" className="button secondary" disabled={retrying} onClick={() => void retryRead()}>
            {t('retry')}
          </button>
        </div>
      )}

      <div className="settings-layout">
        <nav className="settings-nav glass-panel" aria-label={t('settings')}>
          {tabs.filter((item) => item.name !== 'Database' || isAdmin).map(({ name, icon: Icon, key }) => (
            <button
              type="button"
              key={name}
              className={tab === name ? 'active' : ''}
              aria-pressed={tab === name}
              onClick={(event) => {
                const item = event.currentTarget
                const nav = item.parentElement
                if (nav && nav.scrollWidth > nav.clientWidth) {
                  nav.scrollLeft = item.offsetLeft - (nav.clientWidth - item.offsetWidth) / 2
                }
                setTab(name)
              }}
            >
              <Icon size={16} />
              <span>{t(key)}</span>
            </button>
          ))}
          <div className="settings-local-note">
            <ShieldCheck size={17} />
            <strong>{t('browserStorage')}</strong>
            <p>{t('browserStorageDescription')}</p>
          </div>
        </nav>

        {/* `save` validates every field it posts and says what is wrong in a
            notice. Browser validation would instead stop the whole save on
            the first invalid control anywhere in the form, such as the empty
            required fields of the console-user card on the Security tab. */}
        <form id="settings-form" className="settings-content" onSubmit={save} noValidate>
          <div className="settings-section-heading">
            <h2>{t(activeTabMeta.key)}</h2>
            <p>{t(activeTabMeta.description)}</p>
          </div>

          {tab === 'General' && (
            <>
              <section className="settings-card glass-panel">
                <h3>{t('workspaceSection')}</h3>
                <div className="settings-fields">
                  <SettingsField
                    label={t('workspaceName')}
                    value={draft.workspace}
                    onChange={(v) => update('workspace', v)}
                    disabled={!isAdmin}
                  />
                  <SelectField
                    label={t('language')}
                    value={draft.language}
                    options={['English', '简体中文', '日本語']}
                    onChange={(v) => setSettings((current) => ({ ...current, language: v }))}
                  />
                </div>
                {!isAdmin && <p className="setting-note">{t('settingsAdminOnly')}</p>}
              </section>

              <section className="settings-card glass-panel">
                <h3>{t('preferences')}</h3>
                <SettingRow
                  title={t('reduceMotion')}
                  description={t('reduceMotionDescription')}
                >
                  <Toggle
                    label={t('reduceMotion')}
                    checked={draft.reducedMotion}
                    onChange={() => update('reducedMotion', !draft.reducedMotion)}
                  />
                </SettingRow>
                <SettingRow
                  title={t('compactTables')}
                  description={t('compactTablesDescription')}
                >
                  <Toggle
                    label={t('compactTables')}
                    checked={draft.compact}
                    onChange={() => update('compact', !draft.compact)}
                  />
                </SettingRow>
                <div className="settings-version">
                  <span>{t('frontendVersion')}</span>
                  <span className="mono">
                    {formatVersion(version)} · {t('browserWorkspace')}
                  </span>
                </div>
              </section>

              <section className="settings-card glass-panel">
                <h3>{t('loggingSection')}</h3>
                <fieldset className="settings-readonly-group" disabled={!isAdmin || isReplica}>
                  <SettingRow
                    title={t('logBodies')}
                    description={t('logBodiesDescription')}
                  >
                    <Toggle
                      checked={draft.logBodies}
                      onChange={() => update('logBodies', !draft.logBodies)}
                      label={t('logBodies')}
                    />
                  </SettingRow>
                  <SettingRow
                    title={t('bodyRetentionDays')}
                    description={t('bodyRetentionDaysDescription')}
                  >
                    <input
                      className="field"
                      type="number"
                      min={0}
                      max={3650}
                      value={draft.bodyRetentionDays}
                      onChange={(e) => update('bodyRetentionDays', e.target.value)}
                      aria-label={t('bodyRetentionDays')}
                    />
                  </SettingRow>
                  <SettingRow
                    title={t('statsRetentionDays')}
                    description={t('statsRetentionDaysDescription')}
                  >
                    <input
                      className="field"
                      type="number"
                      min={0}
                      max={3650}
                      value={draft.statsRetentionDays}
                      onChange={(e) => update('statsRetentionDays', e.target.value)}
                      aria-label={t('statsRetentionDays')}
                    />
                  </SettingRow>
                </fieldset>
                {!isAdmin && <p className="setting-note">{t('settingsAdminOnly')}</p>}
                {isAdmin && isReplica && <p className="setting-note">{t('settingsReplicaOnly')}</p>}
                <p className="setting-note">{t('logBodiesRetentionNote')}</p>
              </section>

              <section className="settings-card glass-panel">
                <h3>{t('yourData')}</h3>
                <SettingRow
                  title={t('exportWorkspace')}
                  description={t('exportWorkspaceDescription')}
                >
                  <button
                    type="button"
                    className="button secondary"
                    onClick={exportWorkspace}
                  >
                    <Download size={14} />
                    {t('export')}
                  </button>
                </SettingRow>
                <SettingRow
                  title={t('exportRequests')}
                  description={t('exportRequestsDescription')}
                >
                  <div className="settings-export-buttons">
                    <button
                      type="button"
                      className="button secondary"
                      disabled={requests.length === 0}
                      onClick={() => exportRequests('csv')}
                    >
                      <Download size={14} />
                      CSV
                    </button>
                    <button
                      type="button"
                      className="button secondary"
                      disabled={requests.length === 0}
                      onClick={() => exportRequests('json')}
                    >
                      <Download size={14} />
                      JSON
                    </button>
                  </div>
                </SettingRow>
              </section>

              {isAdmin && (
                <section className="settings-card glass-panel">
                  <div className="settings-card-title">
                    <div>
                      <h3>{t('requests')}</h3>
                      <p>{t('clearHistoryCardDescription')}</p>
                    </div>
                    <div className="settings-export-buttons">
                      <button
                        type="button"
                        className="button secondary"
                        disabled={requests.length === 0}
                        onClick={() => setClearDetailsOpen(true)}
                      >
                        <Trash2 size={14} />
                        {t('clearDetails')}
                      </button>
                      <button
                        type="button"
                        className="button danger-solid"
                        disabled={requests.length === 0}
                        onClick={() => setClearHistoryOpen(true)}
                      >
                        <Trash2 size={14} />
                        {t('clearHistory')}
                      </button>
                    </div>
                  </div>
                  {requests.length === 0 && (
                    <div className="empty-state">{t('noRequestsToClear')}</div>
                  )}
                </section>
              )}
            </>
          )}

          {tab === 'Gateway' && (
            <section className="settings-card glass-panel gateway-network">
              <div className="settings-card-title gateway-network-title">
                <div>
                  <h3>{t('network')}</h3>
                  <p>{t('gatewayDescription')}</p>
                </div>
                <Network size={18} />
              </div>
              <fieldset className="settings-readonly-group" disabled={!isAdmin}>
              <div
                className="gateway-deployment-options"
                role="group"
                aria-label={t('deployment')}
              >
                <button
                  type="button"
                  className={draft.deployment === 'local' ? 'selected' : ''}
                  aria-pressed={draft.deployment === 'local'}
                  onClick={() => changeDeployment('local')}
                >
                  <span className="gateway-deployment-icon">
                    <HardDrive size={19} />
                  </span>
                  <span>
                    <strong>{t('local')}</strong>
                    <small>
                      {t('localDeploymentHint')}
                    </small>
                  </span>
                  {draft.deployment === 'local' && <Check size={15} />}
                </button>
                <button
                  type="button"
                  className={draft.deployment === 'cloud' ? 'selected' : ''}
                  aria-pressed={draft.deployment === 'cloud'}
                  onClick={() => changeDeployment('cloud')}
                >
                  <span className="gateway-deployment-icon">
                    <Cloud size={19} />
                  </span>
                  <span>
                    <strong>{t('cloud')}</strong>
                    <small>
                      {t('cloudDeploymentHint')}
                    </small>
                  </span>
                  {draft.deployment === 'cloud' && <Check size={15} />}
                </button>
              </div>

              <div className="gateway-endpoint">
                <div>
                  <span>{t('gatewayEndpoint')}</span>
                  <code className="mono">{endpointPreview ?? t('gatewayValidation')}</code>
                  <small>
                    {t('gatewayEndpointHint')}
                  </small>
                </div>
                <button type="button" className="button secondary" onClick={copyEndpoint} disabled={!endpointPreview}>
                  {endpointCopied ? <Check size={14} /> : <Copy size={14} />}
                  {endpointCopied ? t('copied') : t('copyClipboard')}
                </button>
              </div>

              <div className="settings-fields gateway-fields">
                <label className="settings-field">
                  <span>{t('channelProtocol')}</span>
                  {draft.deployment === 'local' ? (
                    <div className="gateway-protocol-static">
                      <ShieldCheck size={14} />
                      HTTP
                      <small>
                        {t('localProtocolHint')}
                      </small>
                    </div>
                  ) : (
                    <div
                      className="gateway-protocol-options"
                      role="group"
                      aria-label={t('channelProtocol')}
                    >
                      <button
                        type="button"
                        className={draft.protocol === 'http' ? 'active' : ''}
                        aria-pressed={draft.protocol === 'http'}
                        onClick={() => update('protocol', 'http')}
                      >
                        HTTP
                      </button>
                      <button
                        type="button"
                        className={draft.protocol === 'https' ? 'active' : ''}
                        aria-pressed={draft.protocol === 'https'}
                        onClick={() => update('protocol', 'https')}
                      >
                        HTTPS
                      </button>
                    </div>
                  )}
                </label>

                <div
                  className={`gateway-address-fields ${
                    draft.deployment === 'cloud' && draft.protocol === 'https'
                      ? 'https-display'
                      : ''
                  }`}
                >
                  <SettingsField
                    label={t('host')}
                    value={draft.host}
                    onChange={(v) => update('host', v)}
                    hint={draft.deployment === 'cloud' ? t('cloudHostHint') : undefined}
                  />
                  <SettingsField
                    label={t('port')}
                    type="number"
                    value={draft.port}
                    onChange={(v) => update('port', v)}
                    required={!(draft.deployment === 'cloud' && draft.protocol === 'https')}
                    hint={
                      draft.deployment === 'cloud' && draft.protocol === 'https'
                        ? t('httpsPortHint')
                        : undefined
                    }
                  />
                </div>
              </div>
              </fieldset>
              {!isAdmin && <p className="setting-note">{t('settingsAdminOnly')}</p>}
            </section>
          )}

          {tab === 'Routing' && (
            <>
              <fieldset className="settings-readonly-group" disabled={!isAdmin || isReplica}>
                <section className="settings-card glass-panel">
                  <h3>{t('reliability')}</h3>
                  <div className="settings-fields">
                    <SelectField
                      label={t('maximumAttempts')}
                      value={draft.retries}
                      options={['0', ...Array.from({ length: 64 }, (_, index) => String(index + 1))]}
                      optionLabels={{ '0': t('unlimitedAttempts') }}
                      onChange={(v) => update('retries', v)}
                    />
                    <SettingsField
                      label={t('connectTimeout')}
                      type="number"
                      value={draft.connectTimeout}
                      onChange={(v) => update('connectTimeout', v)}
                      hint={t('connectTimeoutHint')}
                    />
                    <SettingsField
                      label={t('firstByteTimeout')}
                      type="number"
                      value={draft.firstByteTimeout}
                      onChange={(v) => update('firstByteTimeout', v)}
                      hint={t('firstByteTimeoutHint')}
                    />
                    <SettingsField
                      label={t('streamIdleTimeout')}
                      type="number"
                      value={draft.streamIdleTimeout}
                      onChange={(v) => update('streamIdleTimeout', v)}
                      hint={t('streamIdleTimeoutHint')}
                    />
                    <SettingsField
                      label={t('retryAfterCap')}
                      type="number"
                      value={draft.retryAfterCap}
                      onChange={(v) => update('retryAfterCap', v)}
                      hint={t('retryAfterCapHint')}
                    />
                  </div>
                </section>
                <section className="settings-card glass-panel">
                  <h3>{t('providerHealthSettings')}</h3>
                  <div className="settings-fields">
                    <SettingsField
                      label={t('providerHealthInterval')}
                      type="number"
                      value={draft.providerMonitorInterval}
                      onChange={(value) => update('providerMonitorInterval', value)}
                      hint={t('providerHealthIntervalHint')}
                    />
                    <SettingsField
                      label={t('providerHealthTimeout')}
                      type="number"
                      value={draft.providerMonitorTimeout}
                      onChange={(value) => update('providerMonitorTimeout', value)}
                      hint={t('providerHealthTimeoutHint')}
                    />
                    <SettingsField
                      label={t('providerHealthFailureThreshold')}
                      type="number"
                      value={draft.providerMonitorFailureThreshold}
                      onChange={(value) => update('providerMonitorFailureThreshold', value)}
                      hint={t('providerHealthFailureThresholdHint')}
                    />
                    <SettingsField
                      label={t('providerHealthRecoveryThreshold')}
                      type="number"
                      value={draft.providerMonitorRecoveryThreshold}
                      onChange={(value) => update('providerMonitorRecoveryThreshold', value)}
                      hint={t('providerHealthRecoveryThresholdHint')}
                    />
                    <SettingsField
                      label={t('providerHealthExemptStatusCodes')}
                      value={draft.providerMonitorExemptStatusCodes}
                      onChange={(value) => update('providerMonitorExemptStatusCodes', value)}
                      hint={t('providerHealthExemptStatusCodesHint')}
                      required={false}
                    />
                  </div>
                </section>
                <ModelNormalizeEditor
                  prefixes={draft.normalizePrefixes}
                  suffixes={draft.normalizeSuffixes}
                  mappings={draft.normalizeMappings}
                  onChange={({ prefixes, suffixes, mappings }) => {
                    // Single edits reuse untouched arrays. An import replaces all three.
                    const patch: Patch = {}
                    if (prefixes !== draft.normalizePrefixes) patch.normalizePrefixes = prefixes
                    if (suffixes !== draft.normalizeSuffixes) patch.normalizeSuffixes = suffixes
                    if (mappings !== draft.normalizeMappings) patch.normalizeMappings = mappings
                    patchDraft(patch)
                  }}
                />
              </fieldset>
              {!isAdmin && <p className="setting-note">{t('settingsAdminOnly')}</p>}
            </>
          )}

          {tab === 'AI' && (
            <>
              <section className="settings-card glass-panel">
                <h3>{t('aiPoolTitle')}</h3>
                <fieldset className="settings-readonly-group" disabled={!isAdmin || isReplica || unconfirmed || aiPoolBusy}>
                  <SettingRow
                    title={t('aiPoolEnable')}
                    description={t('aiPoolEnableDescription')}
                  >
                    <Toggle
                      checked={draft.aiPoolEnabled}
                      onChange={() => void toggleService({ ai_pool_enabled: !draft.aiPoolEnabled }, setAiPoolBusy)}
                      label={t('aiPoolEnable')}
                    />
                  </SettingRow>
                </fieldset>
                <p className="setting-note">{t('aiPoolDispatchNote')}</p>
                {isAdmin && isReplica && <p className="setting-note">{t('settingsReplicaOnly')}</p>}
              </section>
              {isAdmin && !isReplica && <AiPoolSection />}
              {!isAdmin && <p className="setting-note">{t('aiPoolAdminOnly')}</p>}
            </>
          )}

          {tab === 'Proxy' && (
            <>
              <section className="settings-card glass-panel">
                <h3>{t('proxyPoolTitle')}</h3>
                <fieldset className="settings-readonly-group" disabled={!isAdmin || isReplica || unconfirmed || proxyBusy}>
                  <SettingRow
                    title={t('proxyPoolEnable')}
                    description={t('proxyPoolEnableDescription')}
                  >
                    <Toggle
                      checked={draft.proxyPoolEnabled}
                      onChange={() => void toggleService({ proxy_pool_enabled: !draft.proxyPoolEnabled }, setProxyBusy)}
                      label={t('proxyPoolEnable')}
                    />
                  </SettingRow>
                </fieldset>
                <p className="setting-note">{t('proxyPoolScopeNote')}</p>
                {isAdmin && isReplica && <p className="setting-note">{t('settingsReplicaOnly')}</p>}
              </section>
              <section className="settings-card glass-panel">
                <h3>{t('tunnelTitle')}</h3>
                <p className="setting-note">{t('tunnelDescription')}</p>
                <TunnelStatusCard />
                <fieldset className="settings-readonly-group" disabled={!isAdmin}>
                  <Field
                    label={t('singBoxPath')}
                    value={draft.singBoxPath}
                    onChange={(value) => update('singBoxPath', value)}
                    placeholder={t('singBoxPathPlaceholder')}
                    hint={t('singBoxPathHint')}
                  />
                </fieldset>
              </section>
              {isAdmin && !isReplica && <ProxyPoolSection />}
              {!isAdmin && <p className="setting-note">{t('proxyPoolAdminOnly')}</p>}
            </>
          )}

          {tab === 'Appearance' && (
            <>
              <section className="settings-card glass-panel">
                <h3>{t('theme')}</h3>
                <SettingRow title={t('sharedTheme')} description={t('sharedThemeDescription')} descriptionTip>
                  <Toggle
                    label={t('sharedTheme')}
                    checked={draft.sharedThemeEnabled}
                    disabled={!isAdmin || isReplica || !!pendingTheme}
                    onChange={() =>
                      patchDraft(
                        draft.sharedThemeEnabled
                          ? { sharedThemeEnabled: false }
                          : // Sharing starts from the theme this browser shows right now.
                            { sharedThemeEnabled: true, navLayout: navPrefs.layout, sidebarWidth: navPrefs.width },
                      )
                    }
                  />
                </SettingRow>
                {themeLocked && !isAdmin && <p className="setting-note">{t('sharedThemeReadOnly')}</p>}
                <fieldset className="settings-readonly-group" disabled={themeLocked}>
                <div className="theme-options">
                  {themeSkins.map((skin) => (
                    <button
                      type="button"
                      key={skin}
                      className={`theme-option ${draft.themeSkin === skin ? 'selected' : ''}`}
                      onClick={() => {
                        patchDraft({ themeSkin: skin, logStyle: skin })
                      }}
                    >
                      <div className={`theme-preview ${themePreview(skin, draft.themeMode)}`}>
                        <i />
                        <span />
                        <span />
                      </div>
                      <span>
                        {t(skin === 'sepia' ? 'sepiaTheme' : 'octopusTheme')}
                        {draft.themeSkin === skin && <Check size={14} />}
                      </span>
                    </button>
                  ))}
                </div>
                <SettingRow title={t('themeMode')} description={t('themeModeDescription')} descriptionTip>
                  <div className="segmented" role="group" aria-label={t('themeMode')}>
                    {(
                      [
                        ['dark', Moon, 'darkTheme'],
                        ['light', Sun, 'lightTheme'],
                        ['system', Monitor, 'followBrowser'],
                      ] as const satisfies readonly (readonly [ThemeModeChoice, typeof Moon, TranslationKey])[]
                    ).map(([mode, Icon, labelKey]) => (
                      <button
                        key={mode}
                        type="button"
                        className={draft.themeMode === mode ? 'active' : ''}
                        aria-pressed={draft.themeMode === mode}
                        onClick={() => update('themeMode', mode)}
                      >
                        <Icon size={14} aria-hidden="true" />
                        {t(labelKey)}
                      </button>
                    ))}
                  </div>
                </SettingRow>
                <SettingRow title={t('logStyle')} description={t('logStyleDescription')} descriptionTip>
                  <div className="segmented" role="group" aria-label={t('logStyle')}>
                    {(
                      [
                        ['sepia', 'logStyleSepia'],
                        ['octopus', 'logStyleOctopus'],
                      ] as const satisfies readonly (readonly ['sepia' | 'octopus', TranslationKey])[]
                    ).map(([style, labelKey]) => (
                      <button
                        key={style}
                        type="button"
                        className={draft.logStyle === style ? 'active' : ''}
                        aria-pressed={draft.logStyle === style}
                        onClick={() => update('logStyle', style)}
                      >
                        {t(labelKey)}
                      </button>
                    ))}
                  </div>
                </SettingRow>
                <p className="setting-note octopus-skin-note">{t('octopusSkinNote')}</p>
                </fieldset>
              </section>

              <section className="settings-card glass-panel">
                <h3>{t('navLayout')}</h3>
                <fieldset className="settings-readonly-group" disabled={themeLocked}>
                <SettingRow title={t('navLayout')} description={t('navLayoutDescription')} descriptionTip>
                  <div className="segmented" role="group" aria-label={t('navLayout')}>
                    {(
                      [
                        ['sepia', 'navLayoutSepia'],
                        ['octopus', 'navLayoutOctopus'],
                      ] as const satisfies readonly (readonly [NavLayout, TranslationKey])[]
                    ).map(([layout, labelKey]) => (
                      <button
                        key={layout}
                        type="button"
                        className={shownNavLayout === layout ? 'active' : ''}
                        aria-pressed={shownNavLayout === layout}
                        onClick={() => {
                          if (themeLocked) return
                          if (draft.sharedThemeEnabled) update('navLayout', layout)
                          else persistNav(setNavLayout(navPrefs, layout))
                        }}
                      >
                        {t(labelKey)}
                      </button>
                    ))}
                  </div>
                </SettingRow>
                <SettingRow title={t('navWidth')} description={t('navWidthDescription')} descriptionTip>
                  <SelectField
                    label={t('navWidth')}
                    value={String(shownNavWidth)}
                    options={sidebarWidths.map((width) => String(width))}
                    onChange={(value) => {
                      if (themeLocked) return
                      if (draft.sharedThemeEnabled) update('sidebarWidth', Number(value))
                      else persistNav(setSidebarWidth(navPrefs, Number(value)))
                    }}
                  />
                </SettingRow>
                </fieldset>
              </section>

              <section className="settings-card glass-panel">
                <h3>{t('accentColor')}</h3>
                <fieldset className="settings-readonly-group" disabled={themeLocked}>
                <div className="accent-options">
                  {[
                    ['Sage', '#c4eaaa'],
                    ['Sky', '#a5cfe5'],
                    ['Lavender', '#c3b3e5'],
                    ['Sand', '#dfc49f'],
                  ].map(([name, color]) => (
                    <button
                      type="button"
                      key={name}
                      className={draft.accent === name ? 'selected' : ''}
                      onClick={() => update('accent', name)}
                    >
                      <i style={{ background: color }} />
                        {name === 'Sage'
                          ? t('sage')
                          : name === 'Sky'
                            ? t('sky')
                            : name === 'Lavender'
                              ? t('lavender')
                              : t('sand')}
                        {draft.accent === name && <Check size={13} />}
                      </button>
                    ))}
                </div>
                </fieldset>
              </section>

              <section className="settings-card glass-panel">
                <h3>{t('chinaMode')}</h3>
                <SettingRow title={t('chinaMode')} description={t('chinaModeDescription')}>
                  <Toggle
                    label={t('chinaMode')}
                    checked={draft.chinaMode}
                    onChange={() => update('chinaMode', !draft.chinaMode)}
                  />
                </SettingRow>
                {draft.chinaMode && (
                  <SettingRow title={t('exchangeRate')} description={t('exchangeRateHint')}>
                    <input
                      className="field"
                      type="number"
                      min={0}
                      step={0.01}
                      value={rateInput}
                      onChange={(event) => setRateText(event.target.value)}
                      onBlur={() => {
                        const parsed = Number(rateInput)
                        if (Number.isFinite(parsed) && parsed > 0) update('exchangeRate', parsed)
                        setRateText(null)
                      }}
                      aria-label={t('exchangeRate')}
                    />
                  </SettingRow>
                )}
              </section>
            </>
          )}

          {tab === 'Navigation' && (
            <section className="settings-card glass-panel">
              <h3>{t('navCustomize')}</h3>
              {navGroups.map((group) => {
                const folded = navPrefs.folded.includes(group.id)
                const pages = orderedGroupPages(navPrefs, group.id)
                return (
                  <div className="nav-editor-group" key={group.id}>
                    <div className="nav-editor-head">
                      <strong>{t(group.labelKey)}</strong>
                      <button
                        className="icon-button"
                        type="button"
                        disabled={(settings.sharedThemeEnabled ? settings.navLayout : navPrefs.layout) === 'octopus'}
                        aria-expanded={!folded}
                        aria-label={folded ? t('navShow') : t('navFolded')}
                        onClick={() => persistNav(toggleGroupFolded(navPrefs, group.id))}
                      >
                        <ChevronDown size={14} />
                      </button>
                    </div>
                    {pages.map((page, index) => {
                      const hidden = navPrefs.hidden.includes(page)
                      const locked = lockedPages.includes(page)
                      return (
                        <div className="nav-editor-row" key={page}>
                          <span>{t(navPages[page].labelKey)}</span>
                          <div className="row-actions">
                            <button
                              className="icon-button"
                              type="button"
                              disabled={index === 0}
                              aria-label={t('navMoveUp')}
                              onClick={() => persistNav(movePageInGroup(navPrefs, page, -1))}
                            >
                              <ArrowUp size={14} />
                            </button>
                            <button
                              className="icon-button"
                              type="button"
                              disabled={index === pages.length - 1}
                              aria-label={t('navMoveDown')}
                              onClick={() => persistNav(movePageInGroup(navPrefs, page, 1))}
                            >
                              <ArrowDown size={14} />
                            </button>
                            {locked ? (
                              <span className="nav-editor-locked">{t('navShow')}</span>
                            ) : (
                              <Toggle
                                label={hidden ? t('navHidden') : t('navShow')}
                                checked={!hidden}
                                onChange={() => persistNav(setPageHidden(navPrefs, page, !hidden))}
                              />
                            )}
                          </div>
                        </div>
                      )
                    })}
                  </div>
                )
              })}
              <button
                className="text-button"
                type="button"
                disabled={!!themeSwitch}
                onClick={() => {
                  if (!themeSwitch) persistNav(defaultNavPrefs)
                }}
              >
                {t('navReset')}
              </button>
            </section>
          )}

          {tab === 'Database' && (
            isAdmin
              ? (
                <>
                  <DatabaseSection />
                  <BackupSection />
                </>
              )
              : <p className="setting-note">{t('settingsAdminOnly')}</p>
          )}

          {tab === 'Privacy' && <PrivacySection isAdmin={isAdmin && !isReplica} />}
          {tab === 'Site' && <SiteSection isAdmin={isAdmin} />}

          {tab === 'Security' && (
            <>
              {isAdmin && !isReplica && <TotpSection />}
              {isAdmin && <UserManagementSection />}
              <section className="settings-card glass-panel">
                <h3>{t('keyLoginTitle')}</h3>
                <fieldset className="settings-readonly-group" disabled={!isAdmin || isReplica}>
                  <SettingRow title={t('keyLoginMaxFailed')} description={t('keyLoginMaxFailedDescription')}>
                    <input
                      className="field"
                      type="number"
                      min={1}
                      max={100}
                      value={draft.keyLoginMaxFailed}
                      onChange={(e) => update('keyLoginMaxFailed', e.target.value)}
                      aria-label={t('keyLoginMaxFailed')}
                    />
                  </SettingRow>
                </fieldset>
                {!isAdmin && <p className="setting-note">{t('settingsAdminOnly')}</p>}
                {isAdmin && isReplica && <p className="setting-note">{t('settingsReplicaOnly')}</p>}
              </section>
              <PasskeySection />
              <section className="settings-card glass-panel">
                <h3>{t('mcpServerTitle')}</h3>
                <fieldset className="settings-readonly-group" disabled={!isAdmin || isReplica || unconfirmed || mcpBusy}>
                  <SettingRow title={t('mcpServerEnable')} description={t('mcpServerEnableDescription')}>
                    <Toggle
                      checked={draft.mcpServerEnabled}
                      onChange={() => void toggleService({ mcp_server_enabled: !draft.mcpServerEnabled }, setMcpBusy)}
                      label={t('mcpServerEnable')}
                    />
                  </SettingRow>
                </fieldset>
                <div className="settings-fields">
                  <label className="settings-field">
                    <span>{t('mcpEndpoint')}</span>
                    <code className="mono">{`${window.location.origin}/mcp`}</code>
                    <small>{t('mcpEndpointHint')}</small>
                  </label>
                </div>
                <button type="button" className="button secondary" onClick={copyMcpEndpoint}>
                  {mcpEndpointCopied ? <Check size={14} /> : <Copy size={14} />}
                  {mcpEndpointCopied ? t('copied') : t('copyClipboard')}
                </button>
                <p className="setting-note">{t('mcpServerNote')}</p>
                {!isAdmin && <p className="setting-note">{t('settingsAdminOnly')}</p>}
                {isAdmin && isReplica && <p className="setting-note">{t('settingsReplicaOnly')}</p>}
              </section>
              <section className="settings-card glass-panel">
                <h3>{t('privacy')}</h3>
                <SettingRow
                  title={t('redaction')}
                  description={t('redactionDescription')}
                >
                  <span className="always-on">
                    <Check size={13} />
                    {t('alwaysOn')}
                  </span>
                </SettingRow>
                <SettingRow
                  title={t('credentialHandling')}
                  description={t('credentialHandlingDescription')}
                >
                  <span className="always-on">
                    <Check size={13} />
                    {t('protected')}
                  </span>
                </SettingRow>
              </section>

              {isAdmin && (
                <section className="settings-card glass-panel">
                  <div className="settings-card-title">
                    <div>
                      <h3>{t('removeAllRoutes')}</h3>
                      <p>{t('removeAllRoutesCardDescription')}</p>
                    </div>
                    <button
                      type="button"
                      className="button danger-solid"
                      disabled={routes.length === 0}
                      onClick={() => setDeleteAllRoutesOpen(true)}
                    >
                      <Trash2 size={14} />
                      {t('removeAllRoutes')}
                    </button>
                  </div>
                  {routes.length === 0 && (
                    <div className="empty-state">{t('noRoutesToDelete')}</div>
                  )}
                </section>
              )}
            </>
          )}

          <div className="settings-bottom">
            <span>
              {hasDraft
                ? t('unsavedChanges')
                : t(settings.sharedThemeEnabled ? 'sharedThemeSaved' : 'savedInBrowser')}
            </span>
            <button
              type="button"
              className="button text-button"
              disabled={!hasDraft || saving}
              onClick={() => {
                if (inFlight.current) return
                dispatch({ type: 'discard' })
                setRateText(null)
                notify(t('changesDiscarded'))
              }}
            >
              <RotateCcw size={13} />
              {t('discardChanges')}
            </button>
          </div>
        </form>
      </div>

      <Modal
        open={deleteAllRoutesOpen}
        onClose={() => setDeleteAllRoutesOpen(false)}
        title={t('removeAllRoutesTitle')}
        description={t('removeAllRoutesDescription', { count: routes.length })}
      >
        <form
          onSubmit={(event) => {
            event.preventDefault()
            setDeleteAllRoutesOpen(false)
            run(() => api('/api/v1/routes', { method: 'DELETE' }), ['routes'])
              .then(() => notify(t('allRoutesRemoved')))
              .catch((cause) => notify(cause instanceof Error ? cause.message : String(cause)))
          }}
        >
          <DialogActions
            onClose={() => setDeleteAllRoutesOpen(false)}
            label={t('removeAllRoutesConfirm', { count: routes.length })}
            danger
          />
        </form>
      </Modal>

      <Modal
        open={clearHistoryOpen}
        onClose={() => setClearHistoryOpen(false)}
        title={t('clearHistoryTitle')}
        description={t('clearHistoryDescription', { count: requests.length })}
      >
        <form
          onSubmit={(event) => {
            event.preventDefault()
            void clearHistory(false)
          }}
        >
          {clearHistoryProgress !== null && (
            <p className="setting-note" role="status">
              {t('clearHistoryProgress', { count: clearHistoryProgress })}
            </p>
          )}
          <DialogActions
            onClose={() => setClearHistoryOpen(false)}
            label={t('clearHistoryConfirmAction')}
            disabled={clearHistoryProgress !== null}
            danger
          />
        </form>
      </Modal>

      <Modal
        open={clearDetailsOpen}
        onClose={() => setClearDetailsOpen(false)}
        title={t('clearDetailsTitle')}
        description={t('clearDetailsDescription')}
      >
        <form
          onSubmit={(event) => {
            event.preventDefault()
            void clearHistory(true)
          }}
        >
          {clearHistoryProgress !== null && (
            <p className="setting-note" role="status">
              {t('clearHistoryProgress', { count: clearHistoryProgress })}
            </p>
          )}
          <DialogActions
            onClose={() => setClearDetailsOpen(false)}
            label={t('clearDetailsConfirmAction')}
            disabled={clearHistoryProgress !== null}
            danger
          />
        </form>
      </Modal>

    </div>
  )
}
