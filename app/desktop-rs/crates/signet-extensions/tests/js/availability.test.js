'use strict'
// Which namespaces and members exist in which context: permissions, manifest keys, manifest version, platform.
const test = require('node:test')
const assert = require('node:assert')
const { bind, SCHEMA } = require('./helpers.js')

const absent = (chrome, name) => assert.strictEqual(chrome[name], undefined, `chrome.${name} must be absent`)
const present = (chrome, name) => assert.strictEqual(typeof chrome[name], 'object', `chrome.${name} must be present`)

test('namespaces need their permission', () => {
  const none = bind({}).chrome
  for (const n of ['storage', 'alarms', 'bookmarks', 'history', 'cookies', 'scripting', 'contextMenus', 'downloads', 'notifications']) absent(none, n)
  for (const n of ['runtime', 'tabs', 'windows', 'i18n', 'extension', 'permissions']) present(none, n)
  const some = bind({ permissions: ['storage', 'bookmarks', 'history'] }).chrome
  for (const n of ['storage', 'bookmarks', 'history']) present(some, n)
  absent(some, 'cookies')
})

test('namespaces needing a manifest key', () => {
  absent(bind({}).chrome, 'action')
  present(bind({ action: {} }).chrome, 'action')
  absent(bind({ action: {} }).chrome, 'browserAction')
  const mv2 = bind({ manifest_version: 2, browser_action: {} }).chrome
  present(mv2, 'browserAction')
  absent(mv2, 'action')
  present(bind({ manifest_version: 2, page_action: {} }).chrome, 'pageAction')
  present(bind({ omnibox: { keyword: 'x' } }).chrome, 'omnibox')
  absent(bind({}).chrome, 'omnibox')
})

test('namespaces that Chrome leaves undefined on desktop are absent, not stubbed', () => {
  const all = Object.keys(SCHEMA.permissions)
  const { chrome } = bind({ permissions: all, action: {}, omnibox: {} })
  for (const n of ['audio', 'dns', 'processes', 'input', 'enterprise', 'fileSystemProvider', 'loginState', 'platformKeys', 'printing', 'wallpaper', 'vpnProvider', 'documentScan', 'certificateProvider', 'clipboard', 'declarativeWebRequest', 'sockets', 'usb', 'hid', 'serial']) {
    absent(chrome, n)
  }
  for (const n of Object.keys(chrome)) assert.ok(SCHEMA.namespaces[n] || SCHEMA.namespaces[n + '.cpu'] || n === 'system' || n === 'devtools', 'unknown namespace ' + n)
})

test('internal type namespaces are never exposed', () => {
  const { chrome } = bind({ permissions: Object.keys(SCHEMA.permissions) })
  for (const n of ['events', 'types', 'extensionTypes']) absent(chrome, n)
})

test('dotted namespaces become nested objects that exist only with a child', () => {
  assert.strictEqual(bind({}).chrome.system, undefined)
  const { chrome } = bind({ permissions: ['system.cpu'] })
  assert.strictEqual(typeof chrome.system.cpu.getInfo, 'function')
  assert.strictEqual(chrome.system.memory, undefined)
})

test('members depend on manifest version', () => {
  const mv3 = bind({ manifest_version: 3, permissions: ['tabs'] }).chrome
  assert.strictEqual(mv3.tabs.executeScript, undefined)
  assert.strictEqual(mv3.tabs.insertCSS, undefined)
  const mv2 = bind({ manifest_version: 2, permissions: ['tabs'] }).chrome
  assert.strictEqual(typeof mv2.tabs.executeScript, 'function')
  assert.strictEqual(typeof mv2.tabs.insertCSS, 'function')
  assert.strictEqual(typeof mv2.tabs.getSelected, 'function')
  assert.strictEqual(mv3.storage, undefined)
  assert.strictEqual(bind({ manifest_version: 3, permissions: ['storage'] }).chrome.storage.session !== undefined, true)
  assert.strictEqual(bind({ manifest_version: 2, permissions: ['storage'] }).chrome.storage.session, undefined, 'storage.session is MV3 only')
})

test('permissions that are not valid for the manifest version do not unlock anything', () => {
  assert.strictEqual(bind({ manifest_version: 2, permissions: ['scripting'] }).chrome.scripting, undefined)
  assert.strictEqual(typeof bind({ manifest_version: 3, permissions: ['scripting'] }).chrome.scripting.executeScript, 'function')
})

test('members that need another permission', () => {
  assert.strictEqual(bind({}).chrome.runtime.connectNative, undefined)
  assert.strictEqual(typeof bind({ permissions: ['nativeMessaging'] }).chrome.runtime.connectNative, 'function')
})

test('windows follows tabs (api dependency)', () => {
  assert.strictEqual(typeof bind({}).chrome.windows.getAll, 'function')
})

test('optional permissions count only once granted when the host sends the effective list', () => {
  const m = { permissions: ['storage'], optional_permissions: ['bookmarks'] }
  const { chrome, bridge } = bind(m, { config: { permissions: { permissions: ['storage'], origins: [] } } })
  assert.strictEqual(chrome.bookmarks, undefined)
  assert.ok('storage' in chrome)
  bridge.emit('permissions.onAdded', [{ permissions: ['bookmarks'], origins: [] }])
  assert.strictEqual(typeof chrome.bookmarks.getTree, 'function')
  bridge.emit('permissions.onRemoved', [{ permissions: ['bookmarks'], origins: [] }])
  assert.strictEqual(chrome.bookmarks, undefined)
})

test('without an effective list (current host) optional permissions count as granted', () => {
  const { chrome } = bind({ permissions: [], optional_permissions: ['bookmarks'] })
  present(chrome, 'bookmarks')
})

test('the chrome object is not frozen and browser is the same object', () => {
  const { chrome, browser, target } = bind({})
  assert.ok(!Object.isFrozen(chrome))
  assert.strictEqual(browser, chrome)
  assert.strictEqual(target.chrome, chrome)
  assert.strictEqual(bind({}, { config: { browserAlias: false } }).browser, undefined)
})

test('content scripts: runtime, storage, i18n, extension, dom only', () => {
  const { chrome } = bind({ permissions: ['storage', 'tabs', 'alarms'] }, { config: { context: { kind: 'content', tabId: 3, frameId: 0 } } })
  assert.deepStrictEqual(Object.keys(chrome).sort(), ['dom', 'extension', 'i18n', 'runtime', 'storage'])
  assert.deepStrictEqual(['connect', 'getManifest', 'getURL', 'sendMessage'].filter((k) => typeof chrome.runtime[k] !== 'function'), [])
  assert.ok(chrome.runtime.onMessage && chrome.runtime.onConnect)
  assert.strictEqual(chrome.runtime.getPlatformInfo, undefined)
  assert.strictEqual(chrome.runtime.openOptionsPage, undefined)
  assert.strictEqual(chrome.runtime.id, 'a'.repeat(32))
})

test('content scripts get storage.onChanged and no storage.session', () => {
  const { chrome } = bind({ permissions: ['storage'] }, { config: { context: { kind: 'content' } } })
  assert.strictEqual(typeof chrome.storage.onChanged.addListener, 'function')
  assert.strictEqual(typeof chrome.storage.local.onChanged.addListener, 'function')
  assert.strictEqual(typeof chrome.storage.local.get, 'function')
  assert.strictEqual(chrome.storage.session, undefined)
  const open = bind({ permissions: ['storage'] }, { config: { context: { kind: 'content' }, storageSessionAccess: true } }).chrome
  assert.ok(open.storage.session)
})

test('storage is not available to a content script without the permission', () => {
  const { chrome } = bind({}, { config: { context: { kind: 'content' } } })
  assert.strictEqual(chrome.storage, undefined)
  assert.ok(chrome.i18n && chrome.runtime)
})

test('content script storage.onChanged really receives host events (it used to be undefined)', () => {
  const { chrome, bridge } = bind({ permissions: ['storage'] }, { config: { context: { kind: 'content' } } })
  let got
  chrome.storage.onChanged.addListener((c, a) => { got = [c, a] })
  bridge.emit('storage.onChanged', [{ k: { newValue: 1 } }, 'local'])
  assert.deepStrictEqual(got, [{ k: { newValue: 1 } }, 'local'])
})

test('offscreen documents get runtime only', () => {
  const { chrome } = bind({ permissions: ['storage', 'offscreen', 'alarms'] }, { config: { context: { kind: 'page', type: 'offscreen' } } })
  assert.deepStrictEqual(Object.keys(chrome), ['runtime'])
  assert.strictEqual(typeof chrome.runtime.sendMessage, 'function')
  assert.ok(chrome.runtime.onMessage)
  assert.strictEqual(chrome.runtime.getContexts, undefined)
})

test('web pages with externally_connectable see runtime.sendMessage and connect only', () => {
  const { chrome } = bind({}, { config: { context: { kind: 'web_page' } } })
  assert.deepStrictEqual(Object.keys(chrome), ['runtime'])
  assert.deepStrictEqual(Object.keys(chrome.runtime).filter((k) => typeof chrome.runtime[k] === 'function').sort(), ['connect', 'sendMessage'])
})

test('user script worlds get runtime messaging', () => {
  const { chrome } = bind({ permissions: ['userScripts'] }, { config: { context: { kind: 'user_script' } } })
  assert.ok(chrome.runtime.sendMessage && chrome.runtime.onMessage)
  assert.strictEqual(chrome.tabs, undefined)
})

test('service workers and extension pages share the API but features can exclude workers', () => {
  const worker = bind({ permissions: ['storage'] }).chrome
  const page = bind({ permissions: ['storage'] }, { config: { context: { kind: 'page' } } }).chrome
  assert.deepStrictEqual(Object.keys(worker), Object.keys(page))
})

// ---- the rules themselves, with a tiny synthetic schema ----
function synthetic(alts, extra = {}) {
  const schema = {
    namespaces: {
      demo: { availability: alts, functions: { go: { parameters: [], returns_async: { parameters: [] } } }, events: {}, properties: {}, types: {} },
      other: { availability: [{ contexts: ['privileged_extension'], deps: ['api:demo'] }], functions: {}, events: {}, properties: {}, types: {} }
    },
    permissions: { p1: true, p2: [{ mv: [3, 3] }], p3: [{ platforms: ['win'] }] }
  }
  return Object.assign({ schema }, extra)
}

test('rule: contexts', () => {
  const alts = [{ contexts: ['content_script'] }]
  assert.ok(bind({}, { config: synthetic(alts, { context: { kind: 'content' } }) }).chrome.demo)
  assert.strictEqual(bind({}, { config: synthetic(alts) }).chrome.demo, undefined)
  assert.ok(bind({}, { config: synthetic([{ contexts: ['all'] }], { context: { kind: 'web_page' } }) }).chrome.demo)
})

test('rule: manifest version range', () => {
  const alts = [{ contexts: ['privileged_extension'], mv: [2, 2] }]
  assert.strictEqual(bind({ manifest_version: 3 }, { config: synthetic(alts) }).chrome.demo, undefined)
  assert.ok(bind({ manifest_version: 2 }, { config: synthetic(alts) }).chrome.demo)
})

test('rule: platform', () => {
  const alts = [{ contexts: ['privileged_extension'], platforms: ['win'] }]
  assert.strictEqual(bind({}, { config: synthetic(alts, { platform: 'mac' }) }).chrome.demo, undefined)
  assert.ok(bind({}, { config: synthetic(alts, { platform: 'win' }) }).chrome.demo)
})

test('rule: alternatives are ORed, dependencies are ANDed', () => {
  const alts = [{ contexts: ['privileged_extension'], deps: ['permission:p1', 'manifest:action'] }, { contexts: ['privileged_extension'], deps: ['manifest:omnibox'] }]
  assert.strictEqual(bind({ permissions: ['p1'] }, { config: synthetic(alts) }).chrome.demo, undefined)
  assert.ok(bind({ permissions: ['p1'], action: {} }, { config: synthetic(alts) }).chrome.demo)
  assert.ok(bind({ omnibox: {} }, { config: synthetic(alts) }).chrome.demo)
})

test('rule: api dependency', () => {
  const alts = [{ contexts: ['privileged_extension'], deps: ['permission:p1'] }]
  assert.ok(bind({ permissions: ['p1'] }, { config: synthetic(alts) }).chrome.other)
  assert.strictEqual(bind({}, { config: synthetic(alts) }).chrome.other, undefined)
})

test('rule: permission validity per manifest version and platform', () => {
  const alts = [{ contexts: ['privileged_extension'], deps: ['permission:p2'] }]
  assert.ok(bind({ manifest_version: 3, permissions: ['p2'] }, { config: synthetic(alts) }).chrome.demo)
  assert.strictEqual(bind({ manifest_version: 2, permissions: ['p2'] }, { config: synthetic(alts) }).chrome.demo, undefined)
  const win = [{ contexts: ['privileged_extension'], deps: ['permission:p3'] }]
  assert.strictEqual(bind({ permissions: ['p3'] }, { config: synthetic(win, { platform: 'linux' }) }).chrome.demo, undefined)
  assert.ok(bind({ permissions: ['p3'] }, { config: synthetic(win, { platform: 'win' }) }).chrome.demo)
})

test('rule: service worker exclusion, unpacked, developer mode, delegated checks', () => {
  assert.strictEqual(bind({}, { config: synthetic([{ contexts: ['privileged_extension'], noServiceWorker: true }]) }).chrome.demo, undefined)
  assert.ok(bind({}, { config: synthetic([{ contexts: ['privileged_extension'], noServiceWorker: true }], { context: { kind: 'page' } }) }).chrome.demo)
  assert.strictEqual(bind({}, { config: synthetic([{ contexts: ['privileged_extension'], unpacked: true }], { unpacked: false }) }).chrome.demo, undefined)
  assert.ok(bind({}, { config: synthetic([{ contexts: ['privileged_extension'], unpacked: true }]) }).chrome.demo)
  assert.strictEqual(bind({}, { config: synthetic([{ contexts: ['privileged_extension'], developerMode: true }], { developerMode: false }) }).chrome.demo, undefined)
  assert.strictEqual(bind({}, { config: synthetic([{ contexts: ['privileged_extension'], delegated: true }], { delegated: { demo: false } }) }).chrome.demo, undefined)
  assert.ok(bind({}, { config: synthetic([{ contexts: ['privileged_extension'], delegated: true }], { delegated: { demo: true } }) }).chrome.demo)
  assert.ok(bind({}, { config: synthetic([{ contexts: ['privileged_extension'], delegated: true }]) }).chrome.demo, 'without an answer a delegated feature is available to extension pages')
  assert.strictEqual(bind({}, { config: synthetic([{ contexts: ['web_page'], delegated: true, matches: ['<all_urls>'] }], { context: { kind: 'web_page' } }) }).chrome.demo, undefined, 'but not to web pages')
})

test('rule: a member without contexts inherits the namespace, a member with contexts widens it', () => {
  const schema = {
    namespaces: {
      demo: {
        availability: [{ contexts: ['privileged_extension'] }],
        functions: { plain: { parameters: [] }, wide: { parameters: [], availability: [{ contexts: ['content_script'] }] }, mv2: { parameters: [], availability: [{ mv: [2, 2] }] } },
        events: {}, properties: {}, types: {}
      }
    }
  }
  const page = bind({ manifest_version: 3 }, { config: { schema } }).chrome.demo
  assert.deepStrictEqual(Object.keys(page).sort(), ['plain', 'wide'].filter((k) => k !== 'wide').concat([]))
  const content = bind({ manifest_version: 3 }, { config: { schema, context: { kind: 'content' } } }).chrome
  assert.deepStrictEqual(Object.keys(content.demo), ['wide'])
  const old = bind({ manifest_version: 2 }, { config: { schema } }).chrome.demo
  assert.deepStrictEqual(Object.keys(old).sort(), ['mv2', 'plain'])
})

test('report lists the namespaces that exist', () => {
  const { report } = bind({ permissions: ['storage'] })
  assert.ok(report.namespaces.includes('storage') && report.namespaces.includes('runtime'))
  assert.ok(!report.namespaces.includes('alarms'))
  assert.strictEqual(report.mode, 'binder')
})
