import assert from 'node:assert/strict'
import test from 'node:test'
import {
  changedServerSettings,
  defaultSettings,
  mergeSettingsDraft,
  parseKeyLoginMaxFailed,
  pickInterfacePreferences,
  readBrowserSettings,
  serverSettingKeys,
  parseProviderMonitorStatusCodes,
  sharedThemeSettingKeys,
  showingSharedTheme,
  withBrowserTheme,
} from './settings.ts'

test('provider monitor status code exemptions parse, deduplicate and reject invalid values', () => {
  assert.deepEqual(parseProviderMonitorStatusCodes('401, 403 404,401'), [401, 403, 404])
  assert.deepEqual(parseProviderMonitorStatusCodes(''), [])
  assert.equal(parseProviderMonitorStatusCodes('99, 500'), null)
  assert.equal(parseProviderMonitorStatusCodes('401, nope'), null)
})

test('provider monitor settings serialize global thresholds and HTTP exemptions', () => {
  const baseline = { ...defaultSettings }
  const edited = {
    ...baseline,
    providerMonitorInterval: '300',
    providerMonitorTimeout: '15',
    providerMonitorFailureThreshold: '2',
    providerMonitorRecoveryThreshold: '3',
    providerMonitorExemptStatusCodes: '401, 403, 401',
  }
  assert.deepEqual(changedServerSettings(edited, baseline), {
    provider_monitor_interval_seconds: 300,
    provider_monitor_timeout_seconds: 15,
    provider_monitor_failure_threshold: 2,
    provider_monitor_recovery_threshold: 3,
    provider_monitor_exempt_status_codes: [401, 403],
  })
})

test('failed sign-in limits are JSON integers in the same update as the workspace name', () => {
  for (const limit of [1, 7, 100]) {
    const draft = { ...defaultSettings, workspace: 'Changed', keyLoginMaxFailed: String(limit) }
    assert.deepEqual(changedServerSettings(draft, defaultSettings), {
      workspace_name: 'Changed',
      key_login_max_failed: limit,
    })
  }
})

test('failed sign-in limits outside 1–100 or not whole numbers fail validation', () => {
  for (const value of ['0', '101', '-1', '1.5', '', 'invalid']) {
    assert.equal(parseKeyLoginMaxFailed(value), null)
  }
})

test('external settings replace untouched fields without manufacturing a dirty draft', () => {
  const baseline = { ...defaultSettings }
  const latest = { ...baseline, workspace: 'Other window', retries: '7' }
  assert.deepEqual(mergeSettingsDraft(baseline, baseline, latest), latest)
})

test('external settings merge alongside local preference and normalization edits', () => {
  const baseline = { ...defaultSettings, normalizePrefixes: ['router-'] }
  const local = { ...baseline, themeMode: 'light', logStyle: 'octopus', normalizePrefixes: ['local-'] }
  const latest = { ...baseline, workspace: 'Other window', retries: '7', normalizePrefixes: ['remote-'] }
  const merged = mergeSettingsDraft(local, baseline, latest)
  assert.equal(merged.themeMode, 'light')
  assert.equal(merged.logStyle, 'octopus')
  assert.deepEqual(merged.normalizePrefixes, ['local-'])
  assert.equal(merged.workspace, 'Other window')
  assert.equal(merged.retries, '7')
})

test('browser storage restores interface preferences and ignores server settings', () => {
  // Storage written before themes split has no skin, mode or log style of its
  // own, so the server fields alone are spread here.
  const { themeSkin, themeMode, logStyle, ...serverFields } = defaultSettings
  assert.equal(themeSkin, 'sepia')
  assert.equal(themeMode, 'dark')
  assert.equal(logStyle, 'sepia')
  const raw = JSON.stringify({
    settings: {
      ...serverFields,
      language: '简体中文',
      theme: 'Octopus light',
      accent: 'Sky',
      reducedMotion: true,
      compact: true,
      workspace: 'Old workspace',
      host: 'old.example',
      port: '3425',
      retries: '9',
      logBodies: true,
      bodyRetentionDays: '30',
      normalizePrefixes: ['legacy-'],
      normalizeSuffixes: ['-legacy'],
      normalizeMappings: [{ variant: 'old', canonical: 'new' }],
      aiPoolEnabled: true,
      mcpServerEnabled: false,
      proxyPoolEnabled: true,
      singBoxPath: '/old/sing-box',
    },
  })
  // The combined theme name saved by an older console still selects the same
  // look, and with it the log style that theme used to show.
  const restored = readBrowserSettings(raw)
  assert.equal(restored.language, '简体中文')
  assert.equal(restored.themeSkin, 'octopus')
  assert.equal(restored.themeMode, 'light')
  assert.equal(restored.logStyle, 'octopus')
  assert.equal(restored.accent, 'Sky')
  assert.equal(restored.reducedMotion, true)
  assert.equal(restored.compact, true)
  assert.deepEqual(pickInterfacePreferences(restored), {
    language: '简体中文',
    themeSkin: 'octopus',
    themeMode: 'light',
    logStyle: 'octopus',
    accent: 'Sky',
    reducedMotion: true,
    compact: true,
    chinaMode: false,
    exchangeRate: 7.2,
  })
  // A stored choice made after the split is never overridden by the legacy name.
  const explicit = readBrowserSettings(
    JSON.stringify({ settings: { theme: 'Octopus light', themeSkin: 'sepia', themeMode: 'system', logStyle: 'sepia' } }),
  )
  assert.equal(explicit.themeSkin, 'sepia')
  assert.equal(explicit.themeMode, 'system')
  assert.equal(explicit.logStyle, 'sepia')
  // Every gateway-owned field keeps its default: storage never supplies one.
  // The theme parts are a gateway setting only while a theme is shared; off,
  // they are this browser's preferences and were asserted above.
  for (const key of serverSettingKeys) {
    if (sharedThemeSettingKeys.includes(key)) continue
    assert.deepEqual(restored[key], defaultSettings[key], key)
  }
  assert.equal(restored.sharedThemeEnabled, false)
  assert.equal(restored.navLayout, 'sepia')
  assert.equal(restored.sidebarWidth, 216)
  // Malformed or missing storage never breaks startup.
  assert.deepEqual(readBrowserSettings('{not json'), defaultSettings)
  assert.deepEqual(readBrowserSettings(null), defaultSettings)
})

test('a shared theme is never written over the theme this browser keeps for itself', () => {
  const shared = {
    ...defaultSettings,
    sharedThemeEnabled: true,
    language: '简体中文',
    themeSkin: 'octopus',
    themeMode: 'light',
    logStyle: 'octopus',
    accent: 'Sky',
  }
  const own = { themeSkin: 'sepia', themeMode: 'dark', logStyle: 'sepia', accent: 'Sand' }
  // What this browser stores while the gateway shares a theme: its other
  // preferences from the settings, the theme it had before sharing.
  assert.deepEqual(pickInterfacePreferences(shared, own), {
    language: '简体中文',
    themeSkin: 'sepia',
    themeMode: 'dark',
    logStyle: 'sepia',
    accent: 'Sand',
    reducedMotion: false,
    compact: false,
    chinaMode: false,
    exchangeRate: 7.2,
  })
  // Off, the theme fields are this browser's own and are stored as before.
  assert.deepEqual(pickInterfacePreferences({ ...shared, sharedThemeEnabled: false }), {
    language: '简体中文',
    themeSkin: 'octopus',
    themeMode: 'light',
    logStyle: 'octopus',
    accent: 'Sky',
    reducedMotion: false,
    compact: false,
    chinaMode: false,
    exchangeRate: 7.2,
  })
})

test('sharing a theme stores every part of it, then only the parts that change', () => {
  const own = {
    ...defaultSettings,
    themeSkin: 'octopus',
    themeMode: 'light',
    logStyle: 'octopus',
    accent: 'Sky',
  }
  // Off, this browser's theme changes never reach the gateway.
  assert.deepEqual(changedServerSettings({ ...own, themeMode: 'dark' }, own), {})
  const sharing = { ...own, sharedThemeEnabled: true }
  assert.deepEqual(changedServerSettings(sharing, own), {
    shared_theme_enabled: true,
    shared_theme_skin: 'octopus',
    shared_theme_mode: 'light',
    shared_theme_log_style: 'octopus',
    shared_theme_accent: 'Sky',
    shared_theme_nav_layout: 'sepia',
    shared_theme_sidebar_width: 216,
  })
  assert.deepEqual(
    changedServerSettings({ ...sharing, themeMode: 'system', sidebarWidth: 288 }, sharing),
    { shared_theme_mode: 'system', shared_theme_sidebar_width: 288 },
  )
  // Turning sharing off stores the switch alone: the theme fields belong to
  // this browser again.
  assert.deepEqual(
    changedServerSettings({ ...sharing, sharedThemeEnabled: false, themeSkin: 'sepia' }, sharing),
    { shared_theme_enabled: false },
  )
})

test('the shared theme replaces the browser theme and the browser theme returns when sharing ends', () => {
  const own = { ...defaultSettings, themeSkin: 'octopus', themeMode: 'light' }
  const showing = showingSharedTheme(own, {
    skin: 'sepia',
    mode: 'dark',
    accent: 'Sand',
    logStyle: 'sepia',
    navLayout: 'octopus',
    sidebarWidth: 288,
  })
  assert.deepEqual(
    [
      showing.sharedThemeEnabled,
      showing.themeSkin,
      showing.themeMode,
      showing.accent,
      showing.logStyle,
      showing.navLayout,
      showing.sidebarWidth,
    ],
    [true, 'sepia', 'dark', 'Sand', 'sepia', 'octopus', 288],
  )
  // Nothing shared and nothing shown: the settings are handed back untouched.
  assert.equal(showingSharedTheme(own, null), own)
  // Sharing ends: the theme fields held the shared theme, so this browser's
  // own, kept in its storage meanwhile, takes their place.
  const storage = {
    getItem: () => JSON.stringify({
      settings: { themeSkin: 'octopus', themeMode: 'light', logStyle: 'octopus', accent: 'Sky' },
    }),
  }
  const restored = showingSharedTheme(showing, null, storage)
  assert.deepEqual(
    [
      restored.sharedThemeEnabled,
      restored.themeSkin,
      restored.themeMode,
      restored.logStyle,
      restored.accent,
    ],
    [false, 'octopus', 'light', 'octopus', 'Sky'],
  )
  // Saving with sharing turned off hands over settings that already read as
  // unshared while their theme fields still hold the shared theme.
  const saved = withBrowserTheme({ ...showing, sharedThemeEnabled: false }, storage)
  assert.deepEqual(
    [saved.sharedThemeEnabled, saved.themeSkin, saved.themeMode, saved.logStyle, saved.accent],
    [false, 'octopus', 'light', 'octopus', 'Sky'],
  )
})

test('settings save sends only the server fields intentionally changed', () => {
  const baseline = readBrowserSettings(JSON.stringify({
    settings: { language: '简体中文', themeMode: 'light' },
  }))
  const renamed = { ...baseline, workspace: 'Renamed' }
  const workspacePatch = changedServerSettings(renamed, baseline)
  assert.deepEqual(workspacePatch, { workspace_name: 'Renamed' })
  assert.equal('log_bodies' in workspacePatch, false)
  assert.equal('body_retention_days' in workspacePatch, false)
  assert.equal('stats_retention_days' in workspacePatch, false)
  assert.equal('model_normalize_router_prefixes' in workspacePatch, false)
  assert.equal('proxy_pool_enabled' in workspacePatch, false)

  const edited = {
    ...renamed,
    retries: '5',
    bodyRetentionDays: '14',
    statsRetentionDays: '90',
    normalizePrefixes: ['router-'],
    proxyPoolEnabled: true,
    requireTotpForKeyCopy: false,
  }
  const patch = changedServerSettings(edited, baseline)
  assert.deepEqual(patch, {
    workspace_name: 'Renamed',
    max_attempts: 5,
    body_retention_days: 14,
    stats_retention_days: 90,
    model_normalize_router_prefixes: ['router-'],
    proxy_pool_enabled: true,
    require_totp_for_key_copy: false,
  })
  assert.equal('mcp_server_enabled' in patch, false)
})

test('the two retentions serialize independently as JSON integers', () => {
  const baseline = { ...defaultSettings }
  const edited = { ...baseline, bodyRetentionDays: '7', statsRetentionDays: '30' }
  assert.deepEqual(changedServerSettings(edited, baseline), {
    body_retention_days: 7,
    stats_retention_days: 30,
  })
  // 0 keeps forever and is still sent: it is an intentional choice.
  const forever = { ...edited, statsRetentionDays: '0' }
  assert.deepEqual(changedServerSettings(forever, edited), { stats_retention_days: 0 })
})
