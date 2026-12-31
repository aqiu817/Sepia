import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { compileFunction } from 'node:vm'
import * as React from 'react'
import { createRoot } from 'react-dom/client'
import ts from 'typescript'
import * as gateway from './api.ts'
import { translations } from './i18n.ts'
import { translate } from './translation.ts'

const require = createRequire(import.meta.url)
const compiled = new Map()

// Run view hooks with React, retaining the elements and handlers above the UI primitives.
export async function mountView(t, path, name, workspace, api) {
  const ui = new Proxy({ useIsDarkSurface: () => false }, { get: (target, key) => target[key] ?? key })
  const modules = {
    '../workspace': {
      useWorkspace: () => workspace,
      useTranslation: () => (key, values) => translate(translations, workspace.language || 'English', key, values),
      useLocale: () => 'en',
    },
    '../api': { ...gateway, api },
    './UI': ui, '../components/UI': ui, './Dropdown': ui, '../components/Dropdown': ui,
    '../components/Provider': ui, '../components/PlazaReference': ui,
    '../components/PlazaPriceEditor': ui, '../components/ModelFingerprintDialog': ui,
    '../components/ContextProbeDialog': ui,
  }
  function load(file) {
    if (!compiled.has(file)) {
      const source = readFileSync(new URL(file, import.meta.url), 'utf8')
      const { outputText } = ts.transpileModule(source, {
        fileName: file,
        compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022, jsx: ts.JsxEmit.ReactJSX },
      })
      compiled.set(file, compileFunction(outputText, ['exports', 'require']))
    }
    const exports = {}
    compiled.get(file)(exports, id => {
      if (modules[id]) return modules[id]
      if (id.startsWith('./')) return load('./components/' + id.slice(2) + '.tsx')
      if (id === '../model-brand') return load('./model-brand.tsx')
      if (id.startsWith('../')) return require(id.endsWith('.ts') ? id.slice(1) : id.slice(1) + '.ts')
      return require(id)
    })
    return exports
  }
  const view = load(path)[name]
  let tree
  function Probe() {
    tree = view({ open: true })
    return null
  }
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  globalThis.window = { HTMLIFrameElement: class {} }
  const root = createRoot({ nodeType: 1, tagName: 'DIV', addEventListener() {}, ownerDocument: { addEventListener() {} } })
  t.after(async () => {
    await React.act(async () => root.unmount())
    delete globalThis.window
    delete globalThis.IS_REACT_ACT_ENVIRONMENT
  })
  const render = () => React.act(async () => root.render(React.createElement(Probe)))
  await render()
  function all(type, node) {
    if (Array.isArray(node)) return node.flatMap(child => all(type, child))
    if (!node?.props) return []
    const matches = node.type === type || node.type.name === type ? [node.props] : []
    return node.props.children ? matches.concat(all(type, node.props.children)) : matches
  }
  return { all: (type, node = tree) => all(type, node), render }
}

export const submit = form => form.onSubmit({ preventDefault() {} })
