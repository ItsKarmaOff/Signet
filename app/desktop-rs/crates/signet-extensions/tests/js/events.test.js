'use strict'
// Events: the Event API, filters, listener registration reported to the host, rules, blocking auth events.
const test = require('node:test')
const assert = require('node:assert')
const { bind, tick } = require('./helpers.js')

const PERMS = { permissions: ['storage', 'alarms', 'tabs', 'webNavigation', 'webRequest', 'declarativeContent'], host_permissions: ['<all_urls>'] }

test('addListener / removeListener / hasListener / hasListeners', () => {
  const { chrome } = bind(PERMS)
  const ev = chrome.alarms.onAlarm
  const a = () => {}
  const b = () => {}
  assert.strictEqual(ev.hasListeners(), false)
  ev.addListener(a)
  ev.addListener(a) // twice: still one
  ev.addListener(b)
  assert.strictEqual(ev.hasListener(a), true)
  assert.strictEqual(ev.hasListeners(), true)
  ev.removeListener(a)
  assert.strictEqual(ev.hasListener(a), false)
  assert.strictEqual(ev.hasListener(b), true)
  ev.removeListener(b)
  ev.removeListener(b) // removing a missing listener is fine
  assert.strictEqual(ev.hasListeners(), false)
})

test('listeners must be functions, with the Chromium text', () => {
  const { chrome } = bind(PERMS)
  assert.throws(() => chrome.alarms.onAlarm.addListener(5), (e) => e instanceof TypeError && e.message === "Error in invocation of alarms.onAlarm.addListener(function callback): Error at parameter 'callback': Invalid type: expected function, found integer.")
  assert.throws(() => chrome.alarms.onAlarm.addListener(), /No matching signature/)
  assert.throws(() => chrome.alarms.onAlarm.hasListener('x'), /alarms\.onAlarm\.hasListener\(function callback\)/)
  assert.throws(() => chrome.alarms.onAlarm.removeListener(null), /alarms\.onAlarm\.removeListener\(function callback\)/)
})

test('events carry their name and exist only where the schema defines them', () => {
  const { chrome } = bind(PERMS)
  for (const name of ['onAlarm']) assert.strictEqual(typeof chrome.alarms[name].addListener, 'function')
  assert.strictEqual(chrome.tabs.onUpdated.hasListeners(), false)
  assert.strictEqual(chrome.tabs.onSelectionChanged, undefined, 'removed MV2 event is absent in MV3')
})

test('host events reach listeners with their arguments, in order', () => {
  const { chrome, bridge } = bind(PERMS)
  const seen = []
  chrome.tabs.onUpdated.addListener((id, change, tab) => seen.push(['one', id, change, tab]))
  chrome.tabs.onUpdated.addListener((id) => seen.push(['two', id]))
  bridge.emit('tabs.onUpdated', [5, { url: 'https://x.test/' }, { id: 5 }])
  assert.deepStrictEqual(seen, [['one', 5, { url: 'https://x.test/' }, { id: 5 }], ['two', 5]])
})

test('a throwing listener does not stop the others and is logged', () => {
  const { chrome, bridge } = bind(PERMS)
  const logged = []
  const original = console.error
  console.error = (...a) => logged.push(a[0])
  let called = 0
  try {
    chrome.alarms.onAlarm.addListener(() => { throw new Error('bad') })
    chrome.alarms.onAlarm.addListener(() => { called++ })
    bridge.emit('alarms.onAlarm', [{ name: 'x' }])
  } finally {
    console.error = original
  }
  assert.strictEqual(called, 1)
  assert.deepStrictEqual(logged, ['Error in event handler:'])
})

test('a listener removed during dispatch is not skipped for the others', () => {
  const { chrome, bridge } = bind(PERMS)
  const order = []
  const a = () => { order.push('a'); chrome.alarms.onAlarm.removeListener(a) }
  chrome.alarms.onAlarm.addListener(a)
  chrome.alarms.onAlarm.addListener(() => order.push('b'))
  bridge.emit('alarms.onAlarm', [{}])
  bridge.emit('alarms.onAlarm', [{}])
  assert.deepStrictEqual(order, ['a', 'b', 'b'])
})

test('area events and namespace events are separate objects with their own names', () => {
  const { chrome, bridge } = bind(PERMS)
  const got = []
  chrome.storage.local.onChanged.addListener((c) => got.push(['local', c]))
  chrome.storage.onChanged.addListener((c, area) => got.push(['all', c, area]))
  bridge.emit('storage.local.onChanged', [{ k: 1 }])
  bridge.emit('storage.onChanged', [{ k: 1 }, 'local'])
  assert.deepStrictEqual(got, [['local', { k: 1 }], ['all', { k: 1 }, 'local']])
})

test('listener registration is reported to the host when reportListeners is on', () => {
  const { chrome, bridge } = bind(PERMS, { config: { reportListeners: true } })
  const fn = () => {}
  chrome.alarms.onAlarm.addListener(fn)
  chrome.tabs.onCreated.addListener(() => {})
  chrome.alarms.onAlarm.removeListener(fn)
  const m = bridge.calls.filter((c) => c.method === '__listen' || c.method === '__unlisten')
  assert.deepStrictEqual(m.map((c) => [c.method, c.args[0].event]), [['__listen', 'alarms.onAlarm'], ['__listen', 'tabs.onCreated'], ['__unlisten', 'alarms.onAlarm']])
  assert.strictEqual(m[0].args[0].listenerId, m[2].args[0].listenerId)
  assert.notStrictEqual(m[0].args[0].listenerId, m[1].args[0].listenerId)
})

test('registration is not reported to a host that does not know it (legacy style)', () => {
  const { chrome, bridge } = bind(PERMS)
  chrome.alarms.onAlarm.addListener(() => {})
  assert.ok(!bridge.names().includes('__listen'))
})

test('filters are validated, reported and applied (webNavigation url filters)', () => {
  const { chrome, bridge } = bind(PERMS, { config: { reportListeners: true } })
  const hits = []
  chrome.webNavigation.onCommitted.addListener((d) => hits.push(d.url), { url: [{ hostSuffix: 'example.com' }, { urlPrefix: 'https://other.test/a' }] })
  const listen = bridge.calls.find((c) => c.method === '__listen')
  assert.deepStrictEqual(listen.args[0].filter, { url: [{ hostSuffix: 'example.com' }, { urlPrefix: 'https://other.test/a' }] })
  bridge.emit('webNavigation.onCommitted', [{ url: 'https://www.example.com/x', tabId: 1 }])
  bridge.emit('webNavigation.onCommitted', [{ url: 'https://nope.test/', tabId: 1 }])
  bridge.emit('webNavigation.onCommitted', [{ url: 'https://other.test/abc', tabId: 1 }])
  assert.deepStrictEqual(hits, ['https://www.example.com/x', 'https://other.test/abc'])
  assert.throws(() => chrome.webNavigation.onCommitted.addListener(() => {}, { url: 'x' }), /webNavigation\.onCommitted\.addListener\(function callback, optional object filters\): No matching signature\./)
})

test('url filter matching covers the UrlFilter fields', () => {
  const { binder } = bind(PERMS)
  const m = (f, u) => binder.matchesUrlFilter(f, u)
  const u = 'https://sub.example.com:8443/a/b?x=1&y=2'
  assert.ok(m({ hostEquals: 'sub.example.com' }, u))
  assert.ok(!m({ hostEquals: 'example.com' }, u))
  assert.ok(m({ hostContains: '.example.' }, u) && m({ hostPrefix: 'sub' }, u) && m({ hostSuffix: '.com' }, u))
  assert.ok(m({ pathEquals: '/a/b' }, u) && m({ pathContains: 'a/' }, u) && m({ pathPrefix: '/a' }, u) && m({ pathSuffix: '/b' }, u))
  assert.ok(m({ queryContains: 'y=2' }, u) && m({ queryEquals: 'x=1&y=2' }, u) && m({ queryPrefix: 'x=' }, u) && m({ querySuffix: '=2' }, u))
  assert.ok(m({ urlContains: 'example' }, u) && m({ urlPrefix: 'https://sub' }, u) && m({ urlSuffix: 'y=2' }, u) && m({ urlEquals: u }, u))
  assert.ok(m({ urlMatches: '^https://.*\\.com' }, u) && m({ originAndPathMatches: '^https://sub\\.example\\.com:8443/a' }, u))
  assert.ok(m({ schemes: ['https', 'http'] }, u) && !m({ schemes: ['ftp'] }, u))
  assert.ok(m({ ports: [443, [8000, 9000]] }, u) && !m({ ports: [443] }, u))
  assert.ok(m({ hostEquals: 'sub.example.com', schemes: ['https'] }, u) && !m({ hostEquals: 'sub.example.com', schemes: ['http'] }, u))
  assert.ok(m({ ports: [443] }, 'https://a.test/'))
})

test('webRequest listeners need a filter and accept extraInfoSpec', () => {
  const { chrome, bridge } = bind(PERMS, { config: { reportListeners: true } })
  assert.throws(() => chrome.webRequest.onBeforeRequest.addListener(() => {}), /webRequest\.onBeforeRequest\.addListener\(function callback, webRequest\.RequestFilter filter, optional array extraInfoSpec\): No matching signature\./)
  chrome.webRequest.onBeforeRequest.addListener(() => {}, { urls: ['<all_urls>'] }, ['blocking'])
  const l = bridge.calls.find((c) => c.method === '__listen').args[0]
  assert.deepStrictEqual(l.filter, { urls: ['<all_urls>'] })
  assert.deepStrictEqual(l.extraInfoSpec, ['blocking'])
  assert.throws(() => chrome.webRequest.onBeforeRequest.addListener(() => {}, { urls: ['<all_urls>'] }, ['nonsense']), /webRequest\.RequestFilter filter, optional array extraInfoSpec\): No matching signature\./)
})

test('declarative events have addRules / getRules / removeRules that go to the host', async () => {
  const { chrome, bridge } = bind(PERMS, { config: { implemented: ['declarativeContent.onPageChanged.addRules', 'declarativeContent.onPageChanged.getRules', 'declarativeContent.onPageChanged.removeRules'] } })
  const ev = chrome.declarativeContent.onPageChanged
  assert.strictEqual(typeof ev.addRules, 'function')
  await ev.addRules([{ id: 'r', conditions: [], actions: [] }])
  await ev.getRules()
  await ev.removeRules(['r'])
  await new Promise((r) => ev.removeRules(r))
  assert.deepStrictEqual(bridge.names().filter((n) => n.includes('Rules')), [
    'declarativeContent.onPageChanged.addRules', 'declarativeContent.onPageChanged.getRules',
    'declarativeContent.onPageChanged.removeRules', 'declarativeContent.onPageChanged.removeRules'
  ])
  assert.throws(() => ev.addRules('x'), /No matching signature|Invalid type/)
})

test('events without rules have no addRules', () => {
  const { chrome } = bind(PERMS)
  assert.strictEqual(chrome.alarms.onAlarm.addRules, undefined)
})

test('onAuthRequired: listeners are announced and the answer goes back through the host', async () => {
  const { chrome, bridge } = bind({ permissions: ['webRequest', 'webRequestAuthProvider'], host_permissions: ['<all_urls>'] })
  chrome.webRequest.onAuthRequired.addListener((details, cb) => cb({ authCredentials: { username: 'u', password: 'p' } }), { urls: ['<all_urls>'] }, ['asyncBlocking'])
  assert.deepStrictEqual(bridge.calls.find((c) => c.method === 'webRequest.authListeners').args, [1])
  bridge.emit('webRequest.onAuthRequired', ['k1', { url: 'https://x.test/' }])
  await tick()
  const resp = bridge.calls.find((c) => c.method === 'webRequest.authResponse')
  assert.deepStrictEqual(resp.args, ['k1', { authCredentials: { username: 'u', password: 'p' } }])
})

test('onAuthRequired with no decision answers with an empty response', async () => {
  const { chrome, bridge } = bind({ permissions: ['webRequest', 'webRequestAuthProvider'], host_permissions: ['<all_urls>'] })
  chrome.webRequest.onAuthRequired.addListener(() => ({}), { urls: ['<all_urls>'] }, ['blocking'])
  bridge.emit('webRequest.onAuthRequired', ['k2', {}])
  await tick()
  assert.deepStrictEqual(bridge.calls.find((c) => c.method === 'webRequest.authResponse').args, ['k2', {}])
})

test('omnibox.onInputChanged gets a suggest callback bound to the request id the host numbered', async () => {
  const { chrome, bridge } = bind({ omnibox: { keyword: 'x' } })
  let seen
  chrome.omnibox.onInputChanged.addListener((text, suggest) => {
    seen = text
    suggest([{ content: 'a', description: 'A' }])
  })
  bridge.emit('omnibox.onInputChanged', ['rus', 7])
  await tick()
  assert.strictEqual(seen, 'rus')
  assert.deepStrictEqual(bridge.calls.find((c) => c.method === 'omnibox.sendSuggestions').args, [7, [{ content: 'a', description: 'A' }]])
})

test('events of namespaces the context may not use do not dispatch', () => {
  const { bridge } = bind({})
  assert.doesNotThrow(() => bridge.emit('tabs.onUpdated', [1, {}, {}]))
})
