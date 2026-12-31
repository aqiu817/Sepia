import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import { runInNewContext } from 'node:vm'
import * as React from 'react'
import { createRoot } from 'react-dom/client'
import * as jsx from 'react/jsx-runtime'
import ts from 'typescript'
import * as navigation from './nav.ts'
import * as settings from './settings.ts'
import * as site from './site.ts'
import * as theme from './theme.ts'

function compile(path) {
  return ts.transpileModule(readFileSync(new URL(path, import.meta.url), 'utf8'), {
    compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX },
  }).outputText
}
const viewSource = compile('./components/SettingsView.tsx')
const shellSource = compile('./components/AppShell.tsx')
const appSource = compile('./App.tsx')
const editorSource = compile('./use-provider-editor.ts')

function* nodes(tree) {
  for (const node of React.Children.toArray(tree)) {
    if (!React.isValidElement(node)) continue
    yield node
    yield* nodes(node.props.children)
    yield* nodes(node.props.action)
  }
}

const elements = (tree) => [...nodes(tree)].map((node) => node.props)

async function mount(t, initial = {}, role = {}) {
  const posts = [], reads = [], notices = [], updates = []
  const nav = { ...navigation.defaultNavPrefs }
  const workspace = {
    requests: [], routes: [], providers: [], plugins: [],
    status: 'ready', session: { role: 'admin', can_edit: true, ...role },
    notify: (message) => notices.push(message),
    async run(operation, domains, shouldNotify = () => true) {
      assert.deepEqual([...domains], ['settings'])
      const result = await operation()
      if (result === false) {
        if (shouldNotify()) workspace.notify('read failed')
      } else if (result) refreshSettings(result)
    },
    async refresh(period, domains, options) {
      const read = Promise.withResolvers()
      reads.push({ ...read, period, domains: [...domains], background: options.background })
      refreshSettings(await read.promise)
    },
  }
  const modules = {
    react: React, 'react/jsx-runtime': jsx, '../settings': settings, '../site': site, '../theme': theme,
    '../workspace': { useWorkspace: () => workspace, useTranslation: () => (key) => key, useLocale: () => 'en' },
    '../gateway': { gatewayPreviewUrl() {}, gatewayUrl() {} },
    '../self-update': { formatVersion: () => '', updateHintAvailable: () => false },
    '../use-update-hint': { useUpdateHint: () => ({ hint: null, ignoredVersion: null, ignore: () => {}, restore: () => {} }), UPDATE_HINT_EVENT: 'sepia-update-hint' },
    '../model-normalize': { validateNormalizeRules: () => null },
    '../nav': {
      ...navigation,
      readNavPrefs: () => ({ ...nav }),
      writeNavPrefs: (prefs) => Object.assign(nav, prefs),
    },
    '../api': { api(path, options) {
      assert.equal(path, '/api/v1/settings')
      assert.equal(options.method, 'POST')
      const post = Promise.withResolvers()
      posts.push({ ...post, body: JSON.parse(options.body) })
      return post.promise
    } },
  }
  const unused = new Proxy({}, { get: () => () => null })
  globalThis.window = Object.assign(new EventTarget(), {
    HTMLIFrameElement: class {}, location: { origin: '', hash: '#Settings' }, matchMedia: () => ({ matches: false }),
  })
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  function load(source) {
    const exports = {}
    runInNewContext(source, { exports, window, Event, require: (name) => modules[name] ?? unused })
    return exports
  }
  modules['./workspace'] = modules['../workspace']
  modules['./nav'] = navigation
  modules['./use-live-read'] = { useLiveRead: () => ({}) }
  modules['./use-provider-editor'] = load(editorSource)
  modules['./components/SettingsView'] = load(viewSource)
  modules['./components/AppShell'] = load(shellSource)
  const { default: App } = load(appSource)
  const { default: SettingsView } = modules['./components/SettingsView']
  const { Topbar } = modules['./components/AppShell']
  const root = createRoot({ nodeType: 1, tagName: 'DIV', addEventListener() {}, ownerDocument: { addEventListener() {} } })
  let tree, topbar, refreshSettings
  // Drive the real shell props and mount/unmount the form as the hash changes.
  function ViewProbe(props) {
    tree = SettingsView(props)
    return null
  }
  function Probe() {
    const [current, setCurrent] = React.useState({ ...settings.defaultSettings, ...initial })
    workspace.settings = current
    workspace.setSettings = (value) => { updates.push(value); setCurrent(value) }
    refreshSettings = (patch) => setCurrent((previous) => ({ ...previous, ...patch }))
    const children = [...nodes(App())]
    topbar = Topbar(children.find((node) => node.type === Topbar).props)
    const view = children.find((node) => node.type === SettingsView)
    return view ? React.createElement(ViewProbe, view.props) : null
  }
  const render = () => React.act(async () => root.render(React.createElement(Probe)))
  const unmount = () => React.act(async () => root.unmount())
  t.after(async () => {
    await unmount()
    delete globalThis.window
    delete globalThis.IS_REACT_ACT_ENVIRONMENT
  })
  await render()
  const find = (predicate) => elements(tree).find(predicate)
  const themeToggle = () => elements(topbar).find((p) => p.className?.includes('top-theme-toggle'))
  const field = (name) => find((p) => p.label === name || p['aria-label'] === name && p.onChange)
  const button = (name) => find((p) => p.onClick && [...React.Children.toArray(p.children)].some(
    (item) => item === name || item.props?.children === name,
  ))
  const submit = () => find((p) => p.id === 'settings-form').onSubmit({ preventDefault() {} })
  return {
    workspace, posts, reads, notices, updates, nav, render, unmount, find, field, button,
    themeToggle,
    toggleTheme: () => React.act(async () => { void themeToggle().onClick() }),
    navigate: (page) => React.act(async () => {
      window.location.hash = '#' + page
      window.dispatchEvent(new Event('hashchange'))
    }),
    click: (name) => React.act(async () => { button(name).onClick({ currentTarget: {} }) }),
    change: (name, value) => React.act(async () => { field(name).onChange(value) }),
    save: (twice = false) => React.act(async () => { void submit(); if (twice) void submit() }),
    refresh: (patch) => React.act(async () => refreshSettings(patch)),
    finish: (patch) => React.act(async () => posts.at(-1).resolve(patch)),
  }
}

for (const split of [false, true]) {
  test('F01 save keeps normalized and concurrent settings, split render = ' + split, async (t) => {
    const s = await mount(t)
    await s.change('workspaceName', ' submitted ')
    await s.save()
    assert.deepEqual(s.posts[0].body, { workspace_name: 'submitted' })
    const patch = { workspace: 'normalized', logBodies: true }
    if (split) await s.refresh(patch)
    await s.finish(split ? undefined : patch)
    assert.equal(s.workspace.settings.workspace, 'normalized')
    assert.equal(s.field('workspaceName').value, 'normalized')
    assert.equal(s.field('logBodies').checked, true)
    assert.equal(s.updates.length, 0)
    assert.equal(s.button('discardChanges').disabled, true)
    await s.change('workspaceName', 'next')
    await s.save()
    assert.deepEqual(s.posts[1].body, { workspace_name: 'next' })
  })
}

test('F02 preserve edits including reversion, language and new browser preferences', async (t) => {
  const s = await mount(t, { workspace: 'old' })
  await s.change('workspaceName', 'first')
  await s.change('compactTables')
  await s.save()
  await s.change('workspaceName', 'second')
  await s.change('workspaceName', 'old')
  await s.change('logBodies')
  await s.change('language', '日本語')
  await s.finish({ workspace: 'first', bodyRetentionDays: '7' })
  assert.equal(s.workspace.settings.workspace, 'first')
  assert.equal(s.workspace.settings.language, '日本語')
  assert.equal(s.workspace.settings.compact, true)
  assert.ok(s.updates.every((update) => typeof update === 'function'))
  assert.equal(s.field('workspaceName').value, 'old')
  assert.equal(s.field('logBodies').checked, true)
  assert.equal(s.button('discardChanges').disabled, false)
  await s.save()
  assert.deepEqual(s.posts[1].body, { workspace_name: 'old', log_bodies: true })
})

test('F03 rejected writes restore sent fields under newer edits', async (t) => {
  const s = await mount(t)
  await s.change('workspaceName', 'one')
  await s.change('logBodies')
  await s.save()
  await s.change('workspaceName', 'two')
  await React.act(async () => s.posts[0].reject(new Error('rejected')))
  assert.equal(s.updates.length, 0)
  assert.equal(s.field('workspaceName').value, 'two')
  assert.equal(s.field('logBodies').checked, true)
  await s.save()
  assert.deepEqual(s.posts[1].body, { workspace_name: 'two', log_bodies: true })
})

test('F03 committed write with failed read blocks replay, retry only refreshes settings', async (t) => {
  const s = await mount(t, { workspace: 'old' })
  await s.change('workspaceName', 'one')
  await s.change('compactTables')
  await s.save()
  await s.change('logBodies')
  await s.finish(false)
  assert.deepEqual(s.notices, ['read failed'])
  assert.equal(s.workspace.settings.compact, true)
  assert.equal(s.field('workspaceName').value, 'old')
  assert.equal(s.field('logBodies').checked, true)
  assert.ok(s.find((p) => p.role === 'alert'))
  await s.save()
  assert.equal(s.posts.length, 1)
  await s.click('retry')
  assert.equal(s.reads[0].period, undefined)
  assert.deepEqual(s.reads[0].domains, ['settings'])
  assert.equal(s.reads[0].background, true)
  await React.act(async () => s.reads[0].reject(new Error('unavailable')))
  assert.ok(s.button('retry'))
  await s.click('retry')
  await React.act(async () => s.reads[1].resolve({ workspace: 'one' }))
  assert.equal(s.button('retry'), undefined)
  assert.equal(s.field('workspaceName').value, 'one')
  assert.equal(s.posts.length, 1)
  await s.save()
  assert.deepEqual(s.posts[1].body, { log_bodies: true })
})

test('F04 local preferences, nav and external shared theme keep separate owners', async (t) => {
  const s = await mount(t, {}, { role: 'viewer', can_edit: false })
  await s.click('appearance')
  await s.click('lightTheme')
  await s.change('navWidth', '240')
  await s.refresh({ sharedThemeEnabled: true, themeMode: 'system' })
  assert.equal(s.button('followBrowser')['aria-pressed'], true)
  await s.change('chinaMode')
  await s.save()
  assert.equal(s.workspace.settings.chinaMode, true)
  assert.equal(s.workspace.settings.themeMode, 'system')
  assert.equal(s.workspace.settings.sidebarWidth, 216)
  assert.equal(s.nav.width, 240)
  assert.equal(s.posts.length, 0)
})

test('F04 site-local writes only, external updates satisfying edits clear them', async (t) => {
  const s = await mount(t, {}, { site_role: 'replica' })
  await s.change('workspaceName', 'site')
  await s.refresh({ workspace: 'site' })
  await s.refresh({ workspace: 'new site' })
  assert.equal(s.field('workspaceName').value, 'new site')
  await s.change('workspaceName', 'renamed')
  await s.change('logBodies')
  await s.save()
  assert.deepEqual(s.posts[0].body, { workspace_name: 'renamed' })
})

test('F04 share and unshare take the refreshed theme, including restored browser settings', async (t) => {
  const s = await mount(t)
  await s.click('appearance')
  await s.click('lightTheme')
  await s.change('sharedTheme')
  await s.save()
  assert.equal(s.posts[0].body.shared_theme_mode, 'light')
  await s.finish({ sharedThemeEnabled: true, themeMode: 'system' })
  assert.equal(s.button('followBrowser')['aria-pressed'], true)
  await s.change('sharedTheme')
  await s.save()
  assert.deepEqual(s.posts[1].body, { shared_theme_enabled: false })
  await s.finish({ sharedThemeEnabled: false, themeMode: 'light' })
  assert.equal(s.button('lightTheme')['aria-pressed'], true)
  assert.equal(s.updates.length, 0)
})

test('F04 rate uses visible input, preserves concurrent external value and later typing', async (t) => {
  const s = await mount(t, { chinaMode: true, exchangeRate: 7 })
  await s.change('workspaceName', 'changed')
  await s.click('appearance')
  await s.change('exchangeRate', { target: { value: '8' } })
  await s.save()
  await s.change('exchangeRate', { target: { value: '9.1' } })
  await s.finish({ workspace: 'changed', exchangeRate: 7.5 })
  assert.equal(s.workspace.settings.exchangeRate, 7.5)
  assert.equal(s.field('exchangeRate').value, '9.1')
  await s.save()
  assert.equal(s.workspace.settings.exchangeRate, 9.1)
  assert.equal(s.posts.length, 1)
  await s.change('exchangeRate', { target: { value: '10' } })
  await s.click('discardChanges')
  assert.equal(s.field('exchangeRate').value, '9.1')
})

for (const [tab, field, key, before] of [
  ['ai', 'aiPoolEnable', 'ai_pool_enabled', false],
  ['proxy', 'proxyPoolEnable', 'proxy_pool_enabled', false],
  ['security', 'mcpServerEnable', 'mcp_server_enabled', true],
]) {
  test('F04 immediate ' + tab + ' switch follows readback and stays out of form POST', async (t) => {
    const s = await mount(t)
    await s.click(tab)
    await s.change(field)
    assert.deepEqual(s.posts[0].body, { [key]: !before })
    await s.finish({})
    assert.equal(s.field(field).checked, before)
    await s.click('general')
    await s.change('workspaceName', 'next')
    await s.save()
    assert.deepEqual(s.posts[1].body, { workspace_name: 'next' })
  })
}

for (const unmount of [false, true]) {
  test('F05 guard double submit and stale completion, unmount = ' + unmount, async (t) => {
    const s = await mount(t)
    await s.change('workspaceName', 'old session')
    await s.change('compactTables')
    await s.save(true)
    assert.equal(s.posts.length, 1)
    assert.equal(s.find((p) => p.form === 'settings-form').disabled, true)
    assert.equal(s.button('discardChanges').disabled, true)
    if (unmount) await s.unmount()
    else {
      s.workspace.session = { ...s.workspace.session }
      await s.render()
    }
    await s.finish(false)
    assert.deepEqual(s.notices, [])
    assert.equal(s.updates.length, 0)
  })
}

test('F03 failure in another domain does not mark successful settings unavailable', async (t) => {
  const s = await mount(t)
  await s.change('workspaceName', 'new')
  await s.save()
  // Only the failed domain's subscriber receives the refresh error.
  s.workspace.notify('other domain failed')
  await s.finish({ workspace: 'current' })
  assert.equal(s.button('retry'), undefined)
  assert.equal(s.field('workspaceName').value, 'current')
  assert.deepEqual(s.notices, ['other domain failed', 'settingsSaved'])
})

test('F03 switch read failure permits local-only changes, but no further server writes', async (t) => {
  const s = await mount(t)
  await s.click('ai')
  await s.change('aiPoolEnable')
  await s.finish(false)
  assert.deepEqual(s.notices, ['read failed'])
  assert.equal(s.field('aiPoolEnable').checked, false)
  await s.change('aiPoolEnable')
  await s.click('general')
  await s.change('compactTables')
  await s.save()
  assert.equal(s.workspace.settings.compact, true)
  assert.ok(s.button('retry'))
  assert.equal(s.posts.length, 1)
})

test('F02 editing only a prefix during save keeps concurrently refreshed suffixes', async (t) => {
  const s = await mount(t)
  await s.change('workspaceName', 'renamed')
  await s.save()
  await s.click('routing')
  const editor = () => s.find((p) => p.prefixes && p.suffixes && p.mappings)
  const { onChange, prefixes, suffixes, mappings } = editor()
  await React.act(async () => onChange({ prefixes: [...prefixes, 'edge-'], suffixes, mappings }))
  await s.finish({ workspace: 'renamed', normalizeSuffixes: ['-remote'] })
  assert.deepEqual(s.workspace.settings.normalizeSuffixes, ['-remote'])
  assert.deepEqual(editor().suffixes, ['-remote'])
  await s.save()
  assert.deepEqual(s.posts[1].body, { model_normalize_router_prefixes: ['edge-'] })
})

test('F02 a full rule import during save explicitly replaces all three lists', async (t) => {
  const s = await mount(t)
  await s.change('workspaceName', 'renamed')
  await s.save()
  await s.click('routing')
  const editor = s.find((p) => p.prefixes && p.suffixes && p.mappings)
  await React.act(async () => editor.onChange({ prefixes: [], suffixes: [], mappings: [] }))
  await s.finish({
    workspace: 'renamed', normalizePrefixes: ['edge-'], normalizeSuffixes: ['-remote'],
    normalizeMappings: [{ variant: 'alias', canonical: 'model' }],
  })
  await s.save()
  assert.deepEqual(s.posts[1].body, {
    model_normalize_router_prefixes: [], model_normalize_functional_suffixes: [], model_normalize_explicit_mappings: [],
  })
})

for (const timing of ['same batch', 'retry', 'retry after local save']) {
  test('F04 an intentional sharing change preserves later theme edits, ' + timing, async (t) => {
    const s = await mount(t)
    await s.click('appearance')
    await s.change('sharedTheme')
    await s.save()
    assert.equal(s.posts[0].body.shared_theme_enabled, true)
    assert.equal(s.posts[0].body.shared_theme_mode, 'dark')
    await s.click('lightTheme')
    const readback = { sharedThemeEnabled: true, themeMode: 'dark' }
    if (timing === 'same batch') {
      await s.finish(readback)
    } else {
      await s.finish(false)
      assert.equal(s.button('lightTheme')['aria-pressed'], true)
      if (timing === 'retry after local save') {
        await s.click('general')
        await s.change('compactTables')
        await s.save()
        assert.equal(s.workspace.settings.compact, true)
        assert.equal(s.workspace.settings.themeMode, 'dark')
        assert.equal(s.find((p) => p.form === 'settings-form').disabled, true)
        await s.click('appearance')
      }
      await s.click('retry')
      assert.equal(s.reads.length, 1)
      assert.deepEqual(s.reads[0].domains, ['settings'])
      await React.act(async () => s.reads[0].resolve(readback))
      assert.equal(s.button('retry'), undefined)
    }
    assert.equal(s.posts.length, 1)
    assert.equal(s.button('lightTheme')['aria-pressed'], true)
    await s.save()
    assert.deepEqual(s.posts[1].body, { shared_theme_mode: 'light' })
  })
}

test('F04 retry clears satisfied theme edits and a later external switch clears new edits', async (t) => {
  const s = await mount(t)
  await s.click('appearance')
  await s.change('sharedTheme')
  await s.save()
  await s.click('lightTheme')
  await s.finish(false)
  await s.click('retry')
  await React.act(async () => s.reads[0].resolve({ sharedThemeEnabled: true, themeMode: 'light' }))
  assert.equal(s.button('discardChanges').disabled, true)
  await s.click('darkTheme')
  await s.refresh({ sharedThemeEnabled: false, themeMode: 'system' })
  assert.equal(s.button('followBrowser')['aria-pressed'], true)
  assert.equal(s.button('discardChanges').disabled, true)
  assert.equal(s.posts.length, 1)
})

test('F04 failed share read keeps the in-flight width visible through a cross-tab save', async (t) => {
  const s = await mount(t)
  await s.click('appearance')
  await s.change('sharedTheme')
  await s.save()
  assert.equal(s.posts[0].body.shared_theme_sidebar_width, 216)
  await s.change('navWidth', '240')
  await s.finish(false)
  // Invoke the callbacks directly even when their fieldsets are disabled.
  await s.change('navWidth', '264')
  const shownWidth = s.field('navWidth').value
  await s.click('general')
  await s.click('retry')
  await React.act(async () => s.reads[0].resolve({ sharedThemeEnabled: true, sidebarWidth: 216 }))
  assert.equal(s.posts.length, 1)
  await s.change('compactTables')
  await s.save()
  assert.deepEqual(s.posts[1].body, { shared_theme_sidebar_width: Number(shownWidth) })
  assert.equal(shownWidth, '240')
  await s.finish({ sidebarWidth: 240 })
  assert.equal(s.workspace.settings.compact, true)
  assert.equal(s.nav.width, 216)
})

test('F04 failed share read cannot turn a later local preference save into a shared theme write', async (t) => {
  const s = await mount(t)
  await s.click('appearance')
  await s.change('sharedTheme')
  await s.save()
  await s.finish(false)
  await s.change('sharedTheme')
  await s.change('navWidth', '264')
  await s.click('navLayoutOctopus')
  await s.click('lightTheme')
  assert.equal(s.field('sharedTheme').checked, true)
  assert.equal(s.field('sharedTheme').disabled, true)
  for (const control of [s.field('navWidth'), s.button('lightTheme'), s.button('sky')]) {
    assert.ok(s.find((p) => p.disabled && [...elements(p.children)].includes(control)))
  }
  await s.click('retry')
  await s.change('navWidth', '240')
  await React.act(async () => s.reads[0].resolve({ sharedThemeEnabled: true, sidebarWidth: 216 }))
  assert.equal(s.field('sharedTheme').disabled, false)
  await s.click('general')
  await s.change('compactTables')
  await s.save()
  assert.equal(s.posts.length, 1)
  assert.equal(s.workspace.settings.compact, true)
  assert.deepEqual(s.nav, navigation.defaultNavPrefs)
})

test('F04 failed unshare read cannot leave a hidden width or report an empty save', async (t) => {
  const s = await mount(t)
  await s.click('appearance')
  await s.change('navWidth', '264')
  await s.refresh({ sharedThemeEnabled: true, sidebarWidth: 216 })
  await s.change('sharedTheme')
  await s.save()
  assert.deepEqual(s.posts[0].body, { shared_theme_enabled: false })
  await s.finish(false)
  await s.change('navWidth', '240')
  const toggle = s.field('sharedTheme')
  await s.click('retry')
  await React.act(async () => s.reads[0].resolve({ sharedThemeEnabled: false }))
  assert.equal(s.field('navWidth').value, '264')
  const dirty = !s.button('discardChanges').disabled
  await s.save()
  assert.deepEqual(s.notices, ['read failed'])
  assert.equal(dirty, false)
  assert.equal(toggle.checked, false)
  assert.equal(toggle.disabled, true)
  assert.equal(s.posts.length, 1)
  await s.change('navWidth', '240')
  assert.equal(s.nav.width, 240)
})

test('F04 pending unshare keeps earlier theme edits separate from local-only saves', async (t) => {
  const s = await mount(t, { sharedThemeEnabled: true })
  await s.click('appearance')
  await s.change('sharedTheme')
  await s.save()
  await s.click('lightTheme')
  await s.finish(false)
  await s.click('general')
  await s.change('compactTables')
  await s.save()
  assert.equal(s.workspace.settings.compact, true)
  assert.equal(s.workspace.settings.themeMode, 'dark')
  await s.click('retry')
  await React.act(async () => s.reads[0].resolve({ sharedThemeEnabled: false, themeMode: 'dark' }))
  await s.save()
  assert.equal(s.workspace.settings.themeMode, 'light')
  assert.equal(s.posts.length, 1)
})

for (const timing of ['immediate', 'retry']) {
  test('F04 confirming unshare drops navigation edits after on/off during save, ' + timing, async (t) => {
    const s = await mount(t)
    await s.click('appearance')
    await s.change('navWidth', '264')
    await s.refresh({ sharedThemeEnabled: true, sidebarWidth: 216 })
    await s.change('sharedTheme')
    await s.save()
    await s.change('sharedTheme')
    await s.change('navWidth', '240')
    await s.click('navLayoutOctopus')
    await s.change('sharedTheme')
    const off = settings.withBrowserTheme(s.workspace.settings)
    if (timing === 'retry') {
      await s.finish(false)
      await s.click('retry')
      await React.act(async () => s.reads[0].resolve(off))
    } else {
      await s.finish(off)
    }
    assert.equal(s.field('navWidth').value, '264')
    assert.equal(s.button('navLayoutSepia')['aria-pressed'], true)
    const before = [...s.notices]
    await s.save()
    assert.deepEqual(s.notices, before)
    assert.equal(s.posts.length, 1)
    assert.equal(s.updates.length, 0)
    assert.equal(s.button('discardChanges').disabled, true)
    assert.equal(s.find((p) => p.form === 'settings-form'), undefined)
  })
}

test('F04 confirming unshare keeps navigation edits for a deliberate re-enable', async (t) => {
  const s = await mount(t, { sharedThemeEnabled: true })
  await s.click('appearance')
  await s.change('sharedTheme')
  await s.save()
  await s.change('sharedTheme')
  await s.change('navWidth', '240')
  await s.click('navLayoutOctopus')
  await s.finish(false)
  await s.click('retry')
  await React.act(async () => s.reads[0].resolve({ sharedThemeEnabled: false }))
  assert.equal(s.field('sharedTheme').checked, true)
  assert.equal(s.field('navWidth').value, '240')
  await s.save()
  assert.equal(s.posts[1].body.shared_theme_enabled, true)
  assert.equal(s.posts[1].body.shared_theme_sidebar_width, 240)
  assert.equal(s.posts[1].body.shared_theme_nav_layout, 'octopus')
})

test('F04 normalized input with no server or browser delta cannot announce a save', async (t) => {
  const s = await mount(t, { workspace: 'same' })
  await s.change('workspaceName', ' same ')
  await s.save()
  assert.equal(s.posts.length, 0)
  assert.equal(s.updates.length, 0)
  assert.deepEqual(s.notices, [])
  assert.equal(s.field('workspaceName').value, 'same')
  assert.equal(s.button('discardChanges').disabled, true)
})

test('F04 failed share read displays submitted navigation until the authoritative read', async (t) => {
  const s = await mount(t)
  await s.click('appearance')
  await s.change('navWidth', '264')
  await s.click('navLayoutOctopus')
  await s.change('sharedTheme')
  await s.save()
  assert.equal(s.posts[0].body.shared_theme_sidebar_width, 264)
  await s.finish(false)
  assert.equal(s.field('navWidth').value, '264')
  assert.equal(s.button('navLayoutOctopus')['aria-pressed'], true)
  await s.click('general')
  await s.change('compactTables')
  await s.save()
  await s.click('appearance')
  assert.equal(s.field('navWidth').value, '264')
  await s.click('retry')
  await React.act(async () => s.reads[0].resolve({ sharedThemeEnabled: true, sidebarWidth: 240 }))
  assert.equal(s.field('navWidth').value, '240')
  assert.equal(s.button('navLayoutSepia')['aria-pressed'], true)
  assert.equal(s.button('discardChanges').disabled, true)
  assert.equal(s.posts.length, 1)
})

for (const sharing of [true, false]) {
  test('F04 topbar follows confirmed ownership through failed reads, sharing = ' + sharing, async (t) => {
    const s = await mount(t, { sharedThemeEnabled: !sharing })
    await s.click('appearance')
    await s.change('sharedTheme')
    await s.save()
    await s.finish(false)
    // Exercise the handler as well as the disabled attribute.
    await s.toggleTheme()
    assert.equal(s.updates.length, 0)
    assert.equal(s.posts.length, 1)
    assert.equal(s.themeToggle().disabled, true)
    await s.click('retry')
    await React.act(async () => s.reads[0].reject(new Error('unavailable')))
    await s.click('retry')
    await s.toggleTheme()
    assert.equal(s.themeToggle().disabled, true)
    assert.equal(s.updates.length, 0)
    assert.equal(s.posts.length, 1)
    await React.act(async () => s.reads[1].resolve({ sharedThemeEnabled: sharing }))
    assert.equal(s.themeToggle().disabled, false)
    await s.toggleTheme()
    if (sharing) {
      assert.deepEqual(s.posts[1].body, { shared_theme_mode: 'light' })
      await s.finish({ themeMode: 'light', workspace: 'new' })
      assert.equal(s.workspace.settings.workspace, 'new')
    } else {
      assert.equal(s.posts.length, 1)
    }
    assert.equal(s.workspace.settings.themeMode, 'light')
  })

  test('F04 navigation reset cannot overwrite browser preferences while switching, sharing = ' + sharing, async (t) => {
    const s = await mount(t)
    await s.click('appearance')
    await s.change('navWidth', '264')
    await s.click('navLayoutOctopus')
    if (!sharing) await s.refresh({ sharedThemeEnabled: true })
    await s.change('sharedTheme')
    await s.save()
    await s.finish(false)
    await s.click('navCustomize')
    await s.click('navReset')
    assert.equal(s.nav.width, 264)
    assert.equal(s.nav.layout, 'octopus')
    assert.equal(s.button('navReset').disabled, true)
    await s.click('retry')
    await s.click('navReset')
    assert.equal(s.nav.width, 264)
    await React.act(async () => s.reads[0].resolve({ sharedThemeEnabled: sharing }))
    assert.equal(s.button('navReset').disabled, false)
    await s.click('navReset')
    assert.deepEqual(s.nav, navigation.defaultNavPrefs)
  })
}

test('F04 switching is protected across navigation, even if readback fails off-page', async (t) => {
  const s = await mount(t)
  await s.click('appearance')
  await s.change('navWidth', '264')
  await s.change('sharedTheme')
  await s.save()
  await s.navigate('Overview')
  assert.equal(s.themeToggle().disabled, true)
  await s.finish(false)
  await s.toggleTheme()
  assert.equal(s.updates.length, 0)
  await s.navigate('Settings')
  await s.click('appearance')
  assert.equal(s.field('sharedTheme').disabled, true)
  assert.equal(s.field('navWidth').value, '264')
  await s.click('retry')
  await React.act(async () => s.reads[0].resolve({ sharedThemeEnabled: true, sidebarWidth: 264 }))
  assert.equal(s.themeToggle().disabled, false)
  assert.equal(s.field('sharedTheme').disabled, false)
  assert.equal(s.posts.length, 1)
})

test('F04 rejecting a switch unlocks the shell and leaves the draft editable', async (t) => {
  const s = await mount(t)
  await s.click('appearance')
  await s.change('sharedTheme')
  await s.save()
  assert.equal(s.themeToggle().disabled, true)
  await s.change('navWidth', '240')
  await React.act(async () => s.posts[0].reject(new Error('rejected')))
  assert.equal(s.themeToggle().disabled, false)
  assert.equal(s.field('sharedTheme').disabled, false)
  assert.equal(s.field('navWidth').value, '240')
  assert.equal(s.button('retry'), undefined)
  await s.save()
  assert.equal(s.posts[1].body.shared_theme_sidebar_width, 240)
  await s.finish({ sharedThemeEnabled: true, sidebarWidth: 240 })
  assert.equal(s.themeToggle().disabled, false)
})

test('F04 a late topbar write cannot restore the old shared theme over a confirmed unshare', async (t) => {
  const s = await mount(t, { sharedThemeEnabled: true })
  await s.toggleTheme()
  assert.deepEqual(s.posts[0].body, { shared_theme_mode: 'light' })
  await s.click('appearance')
  await s.change('sharedTheme')
  await s.save()
  await s.finish({ sharedThemeEnabled: false, themeMode: 'system' })
  await React.act(async () => s.posts[0].resolve({ workspace: 'updated' }))
  assert.equal(s.workspace.settings.sharedThemeEnabled, false)
  assert.equal(s.workspace.settings.themeMode, 'system')
  assert.equal(s.workspace.settings.workspace, 'updated')
  assert.equal(s.updates.length, 0)
})

test('F05 a stale switch cannot lock or unlock the new session', async (t) => {
  const s = await mount(t)
  await s.click('appearance')
  await s.change('sharedTheme')
  await s.save()
  s.workspace.session = { ...s.workspace.session }
  await s.render()
  assert.equal(s.themeToggle().disabled, false)
  assert.equal(s.field('sharedTheme').checked, false)
  await s.change('sharedTheme')
  await s.save()
  await React.act(async () => s.posts[0].resolve(false))
  assert.equal(s.themeToggle().disabled, true)
  assert.equal(s.button('retry'), undefined)
  assert.deepEqual(s.notices, [])
  await s.finish({ sharedThemeEnabled: true })
  assert.equal(s.themeToggle().disabled, false)
})

for (const timing of ['during POST', 'after failed read']) {
  test('F03 a reversion ' + timing + ' survives local save and read-only retry', async (t) => {
    const s = await mount(t, { workspace: 'original' })
    await s.change('workspaceName', 'submitted')
    await s.save()
    if (timing === 'after failed read') await s.finish(false)
    await s.change('workspaceName', 'later')
    await s.change('workspaceName', 'original')
    if (timing === 'during POST') await s.finish(false)

    await s.change('compactTables')
    await s.save()
    assert.equal(s.workspace.settings.compact, true)
    assert.equal(s.posts.length, 1)
    await s.click('retry')
    await React.act(async () => s.reads[0].resolve({ workspace: 'canonical' }))
    assert.equal(s.workspace.settings.workspace, 'canonical')
    assert.equal(s.field('workspaceName').value, 'original')
    assert.equal(s.button('discardChanges').disabled, false)
    assert.equal(s.posts.length, 1)
    await s.save()
    assert.deepEqual(s.posts[1].body, { workspace_name: 'original' })
  })
}

test('F03 retry drops an edit satisfied by the confirmed read and never replays the submitted draft', async (t) => {
  const s = await mount(t, { workspace: 'original' })
  await s.change('workspaceName', 'submitted')
  await s.change('logBodies')
  await s.save()
  await s.change('workspaceName', 'original')
  await s.finish(false)
  await s.click('retry')
  await React.act(async () => s.reads[0].resolve({ workspace: 'original', logBodies: false }))
  assert.equal(s.button('discardChanges').disabled, true)
  await s.refresh({ workspace: 'external' })
  assert.equal(s.field('workspaceName').value, 'external')
  assert.equal(s.field('logBodies').checked, false)
  assert.equal(s.posts.length, 1)
})

test('F03 a retained reversion can be discarded before retry without sending it', async (t) => {
  const s = await mount(t, { workspace: 'original' })
  await s.change('workspaceName', 'submitted')
  await s.save()
  await s.change('workspaceName', 'original')
  await s.finish(false)
  assert.equal(s.button('discardChanges').disabled, false)
  assert.equal(s.find((p) => p.form === 'settings-form').disabled, true)
  await s.click('discardChanges')
  assert.equal(s.button('discardChanges').disabled, true)
  await s.click('retry')
  await React.act(async () => s.reads[0].resolve({ workspace: 'canonical' }))
  assert.equal(s.field('workspaceName').value, 'canonical')
  assert.equal(s.posts.length, 1)
})
