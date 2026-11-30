'use strict'
// Custom bindings: runtime messaging and ports, i18n, contextMenus, action icons, settings, MV2 extension, dom.
const test = require('node:test')
const assert = require('node:assert')
const { bind, tick, SCHEMA } = require('./helpers.js')

const ID = 'a'.repeat(32)

test('runtime.id, getURL, getManifest', () => {
  const { chrome } = bind({ name: 'N' })
  assert.strictEqual(chrome.runtime.id, ID)
  assert.strictEqual(chrome.runtime.getURL('/a/b.html'), `chrome-extension://${ID}/a/b.html`)
  assert.strictEqual(chrome.runtime.getURL(''), `chrome-extension://${ID}/`)
  const m = chrome.runtime.getManifest()
  assert.strictEqual(m.name, 'N')
  m.name = 'changed'
  assert.strictEqual(chrome.runtime.getManifest().name, 'N', 'a copy each time')
  assert.throws(() => chrome.runtime.getURL(), /No matching signature/)
})

test('the context opens itself on the host (messaging targets, getContexts)', () => {
  const { bridge } = bind({}, { config: { context: { kind: 'content', tabId: 9, frameId: 2 } } })
  const open = bridge.calls.find((c) => c.method === 'runtime.__openContext')
  assert.deepStrictEqual(open.args, [{ contentScript: true, tabId: 9, frameId: 2 }])
})

test('runtime.getBackgroundPage: MV3 rejects like Chrome, MV2 resolves null', async () => {
  const page = { context: { kind: 'page' } }
  await assert.rejects(bind({}, { config: page }).chrome.runtime.getBackgroundPage(), /You do not have a background page\./)
  assert.strictEqual(await bind({ manifest_version: 2 }, { config: page }).chrome.runtime.getBackgroundPage(), null)
  assert.strictEqual(bind({}).chrome.runtime.getBackgroundPage, undefined, 'a service worker has no getBackgroundPage')
})

test('runtime.restart reports the ChromeOS kiosk text', () => {
  assert.throws(() => bind({}).chrome.runtime.restart(), /Function available only for ChromeOS kiosk mode\./)
})

test('getContexts sends the real enum values (the offscreen pattern)', async () => {
  const { chrome, bridge } = bind({ permissions: ['offscreen'] }, { responders: { 'runtime.getContexts': () => [] } })
  await chrome.runtime.getContexts({ contextTypes: [chrome.runtime.ContextType.OFFSCREEN_DOCUMENT] })
  assert.deepStrictEqual(bridge.calls.find((c) => c.method === 'runtime.getContexts').args, [{ contextTypes: ['OFFSCREEN_DOCUMENT'] }])
  assert.throws(() => chrome.runtime.getContexts({ contextTypes: [null] }), /No matching signature|Error at/)
})

// ---- messaging ----
test('onMessage: sendResponse, returning true, returning a promise', async () => {
  const { chrome, bridge } = bind({})
  chrome.runtime.onMessage.addListener((m, s, send) => { if (m === 'sync') send({ echo: m }) })
  chrome.runtime.onMessage.addListener((m, s, send) => { if (m === 'later') { setTimeout(() => send('late'), 1); return true } })
  chrome.runtime.onMessage.addListener((m) => (m === 'promise' ? Promise.resolve('p') : undefined))
  const replies = () => bridge.calls.filter((c) => c.method === 'runtime.__reply').map((c) => c.args)
  bridge.emit('runtime.onMessage', ['sync', { id: ID }, 1])
  bridge.emit('runtime.onMessage', ['later', { id: ID }, 2])
  bridge.emit('runtime.onMessage', ['promise', { id: ID }, 3])
  bridge.emit('runtime.onMessage', ['ignored', { id: ID }, 4])
  await new Promise((r) => setTimeout(r, 10))
  assert.deepStrictEqual(replies().find((r) => r[0] === 1)[1], { handled: true, hasListener: true, response: { echo: 'sync' } })
  assert.deepStrictEqual(replies().find((r) => r[0] === 2)[1], { handled: true, hasListener: true, response: 'late' })
  assert.deepStrictEqual(replies().find((r) => r[0] === 3)[1], { handled: true, hasListener: true, response: 'p' })
  assert.deepStrictEqual(replies().find((r) => r[0] === 4)[1], { handled: false, hasListener: true, response: null })
})

test('onMessage without a listener tells the host nobody is there', () => {
  const { bridge } = bind({})
  bridge.emit('runtime.onMessage', ['x', {}, 5])
  assert.deepStrictEqual(bridge.calls.find((c) => c.method === 'runtime.__reply').args, [5, { handled: false, hasListener: false, response: null }])
})

test('onMessage works even when the page never read chrome.runtime before the message arrived', () => {
  const { bridge } = bind({})
  assert.doesNotThrow(() => bridge.emit('runtime.onMessage', ['x', {}, 6]))
  assert.ok(bridge.calls.some((c) => c.method === 'runtime.__reply'))
})

test('connect: messages posted right after connect() are queued and flushed (they used to be lost)', async () => {
  const { chrome, bridge } = bind({}, { responders: { 'runtime.connect': () => 41 } })
  const port = chrome.runtime.connect({ name: 'chan' })
  assert.strictEqual(port.name, 'chan')
  port.postMessage({ n: 1 })
  port.postMessage({ n: 2 })
  assert.deepStrictEqual(bridge.calls.filter((c) => c.method === 'runtime.__portPost'), [])
  await tick()
  await tick()
  assert.deepStrictEqual(bridge.calls.filter((c) => c.method === 'runtime.__portPost').map((c) => c.args), [[41, { n: 1 }], [41, { n: 2 }]])
  port.postMessage({ n: 3 })
  assert.deepStrictEqual(bridge.calls.filter((c) => c.method === 'runtime.__portPost').pop().args, [41, { n: 3 }])
  const got = []
  port.onMessage.addListener((m, p) => got.push([m, p === port]))
  bridge.emit('port.onMessage:41', [{ hi: 1 }])
  assert.deepStrictEqual(got, [[{ hi: 1 }, true]])
})

test('tabs.connect: a port to a tab, queued messages, argument forms and a failed connect', async () => {
  const { chrome, bridge } = bind({ permissions: ['tabs'] }, { responders: { 'tabs.connect': () => 52 } })
  const port = chrome.tabs.connect(7, { name: 'tabport', frameId: 2 })
  assert.strictEqual(port.name, 'tabport')
  port.postMessage({ n: 1 })
  await tick()
  await tick()
  assert.deepStrictEqual(bridge.calls.filter((c) => c.method === 'tabs.connect').map((c) => c.args), [[7, { name: 'tabport', frameId: 2 }]])
  assert.deepStrictEqual(bridge.calls.filter((c) => c.method === 'runtime.__portPost').map((c) => c.args), [[52, { n: 1 }]])
  const got = []
  port.onMessage.addListener((m) => got.push(m))
  bridge.emit('port.onMessage:52', ['back'])
  assert.deepStrictEqual(got, ['back'])
  chrome.tabs.connect(7)
  assert.deepStrictEqual(bridge.calls.filter((c) => c.method === 'tabs.connect').pop().args, [7, {}])
  assert.throws(() => chrome.tabs.connect('x'), /Error in invocation of tabs\.connect/)
  assert.throws(() => chrome.tabs.connect(), /Error in invocation of tabs\.connect/)
  const failing = bind({ permissions: ['tabs'] }, { responders: { 'tabs.connect': () => ({ error: 'No tab with id: 9.' }) } })
  const p = failing.chrome.tabs.connect(9)
  const seen = await new Promise((resolve) => p.onDisconnect.addListener(() => resolve(failing.chrome.runtime.lastError && failing.chrome.runtime.lastError.message)))
  assert.strictEqual(seen, 'No tab with id: 9.')
})

test('tabs.onUpdated and windows events accept their filters and report them to the host', () => {
  const { chrome, bridge } = bind({ permissions: ['tabs'] }, { config: { reportListeners: true } })
  chrome.tabs.onUpdated.addListener(() => {}, { urls: ['*://a.test/*'], properties: ['status'], tabId: 3, windowId: 1 })
  chrome.windows.onRemoved.addListener(() => {}, { windowTypes: ['normal'] })
  const listens = bridge.calls.filter((c) => c.method === '__listen').map((c) => [c.args[0].event, c.args[0].filter])
  assert.deepStrictEqual(listens, [['tabs.onUpdated', { urls: ['*://a.test/*'], properties: ['status'], tabId: 3, windowId: 1 }], ['windows.onRemoved', { windowTypes: ['normal'] }]])
  assert.throws(() => chrome.tabs.onUpdated.addListener(() => {}, { tabId: 'x' }), /No matching signature/)
})

test('connect argument forms', async () => {
  const { chrome, bridge } = bind({}, { responders: { 'runtime.connect': () => 1 } })
  chrome.runtime.connect()
  chrome.runtime.connect({ name: 'a' })
  chrome.runtime.connect('b'.repeat(32))
  chrome.runtime.connect('c'.repeat(32), { name: 'z' })
  assert.deepStrictEqual(bridge.calls.filter((c) => c.method === 'runtime.connect').map((c) => c.args), [
    [ID, { name: '' }], [ID, { name: 'a' }], ['b'.repeat(32), { name: '' }], ['c'.repeat(32), { name: 'z' }]
  ])
  assert.throws(() => chrome.runtime.connect(1, 2, 3), /Error in invocation of runtime\.connect\(optional string extensionId, optional object connectInfo\): No matching signature\./)
  assert.throws(() => chrome.runtime.connect({ name: 5 }), /No matching signature/)
})

test('a failed connect disconnects the port with runtime.lastError set', async () => {
  const { chrome } = bind({}, { responders: { 'runtime.connect': () => ({ error: 'Could not establish connection. Receiving end does not exist.' }) } })
  const port = chrome.runtime.connect()
  const seen = await new Promise((resolve) => port.onDisconnect.addListener(() => resolve(chrome.runtime.lastError && chrome.runtime.lastError.message)))
  assert.strictEqual(seen, 'Could not establish connection. Receiving end does not exist.')
  assert.throws(() => port.postMessage(1), /Attempting to use a disconnected port object/)
})

test('port.disconnect tells the host once, also when it happens before the id is known', async () => {
  const { chrome, bridge } = bind({}, { responders: { 'runtime.connect': () => 7 } })
  const port = chrome.runtime.connect()
  port.disconnect()
  port.disconnect()
  await tick()
  await tick()
  assert.strictEqual(bridge.calls.filter((c) => c.method === 'runtime.__portClose').length, 1)
})

test('onConnect: accepted when somebody listens, declined otherwise', () => {
  const { chrome, bridge } = bind({})
  bridge.emit('runtime.onConnect', [{ portId: 3, name: 'x', sender: { id: ID } }])
  assert.deepStrictEqual(bridge.calls.find((c) => c.method === 'runtime.__decline').args, [3])
  let port
  chrome.runtime.onConnect.addListener((p) => { port = p })
  bridge.emit('runtime.onConnect', [{ portId: 4, name: 'chan', sender: { id: ID } }])
  assert.deepStrictEqual(bridge.calls.find((c) => c.method === 'runtime.__accept').args, [4])
  assert.strictEqual(port.name, 'chan')
  assert.deepStrictEqual(port.sender, { id: ID })
  port.postMessage('reply')
  assert.deepStrictEqual(bridge.calls.find((c) => c.method === 'runtime.__portPost').args, [4, 'reply'])
  let closed = false
  port.onDisconnect.addListener(() => { closed = true })
  bridge.emit('port.onDisconnect:4', [])
  assert.ok(closed)
  assert.throws(() => port.postMessage('x'), /disconnected port/)
})

// ---- i18n ----
const MESSAGES = { messages: { hello: { message: 'Hello $WHO$ $1 $$ $2', placeholders: { who: { content: 'world' } } }, lt: { message: '<b>' }, both: { message: '$1-$2' } }, locale: 'en_US' }

test('i18n.getMessage: placeholders, substitutions, case, missing messages', () => {
  const { chrome } = bind({}, { config: { messages: MESSAGES } })
  assert.strictEqual(chrome.i18n.getMessage('hello', 'there'), 'Hello world there $ ')
  assert.strictEqual(chrome.i18n.getMessage('HELLO', ['a', 'b']), 'Hello world a $ b')
  assert.strictEqual(chrome.i18n.getMessage('nope'), '')
  assert.strictEqual(chrome.i18n.getMessage('both', ['x', 'y']), 'x-y')
  assert.strictEqual(chrome.i18n.getMessage('lt'), '<b>')
  assert.strictEqual(chrome.i18n.getMessage('lt', undefined, { escapeLt: true }), '&lt;b>')
})

test('i18n predefined messages', () => {
  const { chrome } = bind({}, { config: { messages: MESSAGES } })
  assert.strictEqual(chrome.i18n.getMessage('@@extension_id'), ID)
  assert.strictEqual(chrome.i18n.getMessage('@@ui_locale'), 'en_US')
  assert.strictEqual(chrome.i18n.getMessage('@@bidi_dir'), 'ltr')
  assert.strictEqual(chrome.i18n.getMessage('@@bidi_reverse_dir'), 'rtl')
  assert.strictEqual(chrome.i18n.getMessage('@@bidi_start_edge'), 'left')
  assert.strictEqual(chrome.i18n.getMessage('@@bidi_end_edge'), 'right')
  const rtl = bind({}, { config: { messages: { messages: {}, locale: 'ar' } } }).chrome
  assert.strictEqual(rtl.i18n.getMessage('@@bidi_dir'), 'rtl')
  assert.strictEqual(rtl.i18n.getMessage('@@bidi_start_edge'), 'right')
})

test('i18n.getUILanguage is the browser language, getAcceptLanguages and detectLanguage ask the host', async () => {
  const { chrome, bridge } = bind({}, { config: { messages: MESSAGES, uiLanguage: 'fr-FR' }, responders: { 'i18n.getAcceptLanguages': () => ['fr-FR', 'fr'] } })
  assert.strictEqual(chrome.i18n.getUILanguage(), 'fr-FR')
  assert.deepStrictEqual(await chrome.i18n.getAcceptLanguages(), ['fr-FR', 'fr'])
  chrome.i18n.detectLanguage('bonjour', () => {})
  assert.ok(bridge.calls.some((c) => c.method === 'i18n.detectLanguage' && c.args[0] === 'bonjour'))
  assert.throws(() => chrome.i18n.getMessage(), /No matching signature/)
  assert.throws(() => chrome.i18n.getMessage(5), /Invalid type: expected string, found integer/)
})

// ---- contextMenus ----
test('contextMenus.create returns the id synchronously and runs onclick', async () => {
  const { chrome, bridge } = bind({ permissions: ['contextMenus'] })
  let clicked
  const id = chrome.contextMenus.create({ title: 'T', contexts: ['page'], onclick: (info, tab) => { clicked = [info.menuItemId, tab] } })
  assert.strictEqual(typeof id, 'string')
  const call = bridge.calls.find((c) => c.method === 'contextMenus.create')
  assert.strictEqual(call.args[0].id, id)
  assert.ok(!('onclick' in call.args[0]))
  bridge.emit('contextMenus.onClicked', [{ menuItemId: id }, { id: 1 }])
  assert.deepStrictEqual(clicked, [id, { id: 1 }])
  assert.strictEqual(chrome.contextMenus.create({ id: 'mine', title: 'x' }), 'mine')
  await tick()
})

test('contextMenus.create validates and keeps the callback', async () => {
  const { chrome } = bind({ permissions: ['contextMenus'] })
  assert.throws(() => chrome.contextMenus.create({ title: 'x', type: 'bogus' }), /Error at property 'type': Value must be one of \[normal, checkbox, radio, separator\]\./)
  await new Promise((resolve) => chrome.contextMenus.create({ title: 'x' }, resolve))
})

test('contextMenus.create of a failed call logs the unchecked error without throwing', async () => {
  const { chrome } = bind({ permissions: ['contextMenus'] }, { responders: { 'contextMenus.create': () => ({ error: 'Cannot create item with duplicate id x' }) } })
  const logged = []
  const original = console.error
  console.error = (...a) => logged.push(a.join(' '))
  try {
    chrome.contextMenus.create({ id: 'x', title: 'x' })
    await tick()
  } finally {
    console.error = original
  }
  assert.ok(logged.some((l) => /duplicate id x/.test(l)))
})

// ---- action ----
test('action.setIcon turns ImageData into plain data', async () => {
  const { chrome, bridge } = bind({ action: {} })
  const img = { width: 2, height: 1, data: new Uint8ClampedArray([1, 2, 3, 4, 5, 6, 7, 8]) }
  await chrome.action.setIcon({ imageData: img, tabId: 3 })
  assert.deepStrictEqual(bridge.calls.find((c) => c.method === 'action.setIcon').args, [{ tabId: 3, imageData: { width: 2, height: 1, data: [1, 2, 3, 4, 5, 6, 7, 8] } }])
  await chrome.action.setIcon({ imageData: { 16: img } })
  assert.deepStrictEqual(bridge.calls.filter((c) => c.method === 'action.setIcon').pop().args[0].imageData[16].data, [1, 2, 3, 4, 5, 6, 7, 8])
  await chrome.action.setIcon({ path: 'a.png' })
  assert.deepStrictEqual(bridge.calls.filter((c) => c.method === 'action.setIcon').pop().args, [{ path: 'a.png' }])
})

test('action.onClicked exists and receives the host event', () => {
  const { chrome, bridge } = bind({ action: {} })
  let tab
  chrome.action.onClicked.addListener((t) => { tab = t })
  bridge.emit('action.onClicked', [{ id: 4 }])
  assert.deepStrictEqual(tab, { id: 4 })
})

// ---- settings (chrome_setting.js) ----
test('ChromeSetting objects come from the schema: proxy, privacy and the others', async () => {
  const { chrome, bridge } = bind({ permissions: ['proxy', 'privacy', 'contentSettings', 'fontSettings'] })
  assert.strictEqual(typeof chrome.proxy.settings.get, 'function')
  assert.strictEqual(typeof chrome.proxy.settings.onChange.addListener, 'function')
  assert.strictEqual(typeof chrome.privacy.network.webRTCIPHandlingPolicy.set, 'function')
  assert.strictEqual(typeof chrome.privacy.services.autofillEnabled.get, 'function')
  assert.strictEqual(typeof chrome.privacy.websites.thirdPartyCookiesAllowed.clear, 'function')
  assert.strictEqual(typeof chrome.contentSettings.cookies.set, 'function')
  await chrome.privacy.network.webRTCIPHandlingPolicy.get({})
  assert.ok(bridge.names().includes('privacy.network.webRTCIPHandlingPolicy.get'))
  const seen = []
  chrome.proxy.settings.onChange.addListener((d) => seen.push(d))
  bridge.emit('proxy.settings.onChange', [{ value: { mode: 'direct' }, levelOfControl: 'controlled_by_this_extension' }])
  assert.strictEqual(seen.length, 1)
})

test('proxy.settings.set validates the value against ProxyConfig', async () => {
  const { chrome, bridge } = bind({ permissions: ['proxy'] })
  await chrome.proxy.settings.set({ value: { mode: 'direct' }, scope: 'regular' })
  assert.ok(bridge.names().includes('proxy.settings.set'))
  assert.throws(() => chrome.proxy.settings.set({ value: { mode: 'bogus' } }), /Error at parameter 'details': Error at property 'value': Error at property 'mode': Value must be one of/)
  assert.throws(() => chrome.proxy.settings.set({ value: 5 }), /Error at property 'value'/)
  assert.throws(() => chrome.proxy.settings.set({ scope: 'moon' }), /Error at property 'scope'/)
})

// ---- extension (MV2) ----
test('chrome.extension in MV2: getURL, lastError, inIncognitoContext, views', async () => {
  const { chrome, bridge } = bind({ manifest_version: 2 }, { config: { context: { kind: 'page' } }, responders: { 'extension.isAllowedIncognitoAccess': () => false } })
  assert.strictEqual(chrome.extension.getURL('a.html'), `chrome-extension://${ID}/a.html`)
  assert.strictEqual(chrome.extension.inIncognitoContext, false)
  // A page can only list its own window (CEF has no window shared between documents).
  assert.deepStrictEqual(chrome.extension.getViews(), [globalThis])
  assert.deepStrictEqual(chrome.extension.getViews({ type: 'popup' }), [])
  assert.deepStrictEqual(chrome.extension.getViews({ type: 'tab' }), [globalThis])
  assert.strictEqual(chrome.extension.getBackgroundPage(), null)
  assert.throws(() => chrome.extension.sendRequest({ q: 1 }), /extension\.sendRequest is deprecated\. Please use runtime\.sendMessage instead\./)
  const bg = bind({ manifest_version: 2 }, { config: { context: { kind: 'worker' } } }).chrome
  assert.strictEqual(bg.extension.getBackgroundPage(), globalThis)
  assert.deepStrictEqual(bg.extension.getViews(), [globalThis])
  assert.deepStrictEqual(bg.extension.getViews({ type: 'tab' }), [])
  assert.strictEqual(await bg.runtime.getBackgroundPage(), globalThis)
  assert.strictEqual(bind({}, { config: { browserVersion: '156.0.1' } }).chrome.runtime.getVersion(), '156.0.1')
  assert.strictEqual(bind({}).chrome.identity === undefined, true, 'identity needs its permission')
  assert.strictEqual(bind({ permissions: ['identity'] }).chrome.identity.getRedirectURL('/cb/x'), `https://${ID}.chromiumapp.org/cb/x`)
  assert.strictEqual(bind({ permissions: ['identity'] }).chrome.identity.getRedirectURL(), `https://${ID}.chromiumapp.org/`)
  assert.strictEqual(await chrome.extension.isAllowedIncognitoAccess(), false)
  assert.ok(bridge.names().includes('extension.isAllowedIncognitoAccess'), 'the host answers the access questions')
  assert.strictEqual(chrome.extension.lastError, undefined)
})

test('chrome.extension in MV3 has no lastError nor inIncognitoContext', () => {
  const { chrome } = bind({ manifest_version: 3 })
  assert.strictEqual(chrome.extension.lastError, undefined)
  assert.ok(!('lastError' in chrome.extension))
})

test('MV2 extension.lastError mirrors runtime.lastError during a callback', async () => {
  const { chrome } = bind({ manifest_version: 2, permissions: ['alarms'] }, { responders: { 'alarms.clearAll': () => ({ error: 'oops' }) } })
  const seen = await new Promise((resolve) => chrome.alarms.clearAll(() => resolve(chrome.extension.lastError && chrome.extension.lastError.message)))
  assert.strictEqual(seen, 'oops')
})

test('dom.openOrClosedShadowRoot', () => {
  const { chrome } = bind({}, { config: { context: { kind: 'content' } } })
  const root = {}
  assert.strictEqual(chrome.dom.openOrClosedShadowRoot({ shadowRoot: root }), root)
  assert.strictEqual(chrome.dom.openOrClosedShadowRoot({}), null)
})

// ---- storage ----
test('storage areas: get/set/remove/clear go to the host with their area', async () => {
  const { chrome, bridge } = bind({ permissions: ['storage'] })
  for (const area of ['local', 'sync', 'session', 'managed']) {
    assert.strictEqual(typeof chrome.storage[area].get, 'function')
    assert.strictEqual(typeof chrome.storage[area].onChanged.addListener, 'function')
  }
  await chrome.storage.local.set({ a: 1 })
  await chrome.storage.sync.remove('a')
  await chrome.storage.local.clear()
  await chrome.storage.local.getBytesInUse(null)
  assert.deepStrictEqual(bridge.names().filter((n) => n.startsWith('storage.')), ['storage.local.set', 'storage.sync.remove', 'storage.local.clear', 'storage.local.getBytesInUse'])
  assert.strictEqual(chrome.storage.AccessLevel.TRUSTED_CONTEXTS, 'TRUSTED_CONTEXTS')
})

// ---- schema sanity ----
test('the schema has the namespaces and members the audit lists', () => {
  const ns = SCHEMA.namespaces
  for (const n of ['runtime', 'tabs', 'windows', 'action', 'alarms', 'storage', 'scripting', 'cookies', 'history', 'bookmarks', 'downloads', 'webRequest', 'webNavigation', 'declarativeNetRequest', 'userScripts', 'sidePanel', 'omnibox', 'privacy', 'proxy', 'identity']) assert.ok(ns[n], n)
  for (const n of ['audio', 'dns', 'processes', 'input.ime', 'enterprise.platformKeys', 'wallpaper', 'printing']) assert.ok(!ns[n], n + ' must be dropped')
  assert.ok(ns.runtime.events.onInstalled && ns.runtime.functions.getContexts && ns.tabs.functions.captureVisibleTab)
  assert.deepStrictEqual(ns.runtime.types.OnInstalledReason.enum, ['install', 'update', 'chrome_update', 'shared_module_update'])
})
