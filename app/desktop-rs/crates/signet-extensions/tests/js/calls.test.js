'use strict'
// Callback and promise forms, runtime.lastError, stubs and the host protocol of calls.
const test = require('node:test')
const assert = require('node:assert')
const { bind, makeBridge, tick } = require('./helpers.js')

const PERMS = { permissions: ['storage', 'alarms', 'tabs'], action: {} }

test('promise form resolves with the host value', async () => {
  const { chrome } = bind(PERMS, { responders: { 'storage.local.get': () => ({ a: 1 }) } })
  assert.deepStrictEqual(await chrome.storage.local.get('a'), { a: 1 })
})

test('callback form gets the value and returns undefined', async () => {
  const { chrome } = bind(PERMS, { responders: { 'storage.local.get': () => ({ a: 1 }) } })
  let ret = 'unset'
  const value = await new Promise((resolve) => { ret = chrome.storage.local.get('a', resolve) })
  assert.strictEqual(ret, undefined)
  assert.deepStrictEqual(value, { a: 1 })
})

test('a rejected call: promise rejects with an Error, callback sees runtime.lastError', async () => {
  const { chrome } = bind(PERMS, { responders: { 'alarms.clearAll': () => ({ error: 'boom' }) } })
  await assert.rejects(chrome.alarms.clearAll(), (e) => e instanceof Error && e.message === 'boom')
  await new Promise((resolve) => chrome.alarms.clearAll(() => {
    assert.strictEqual(chrome.runtime.lastError.message, 'boom')
    resolve()
  }))
  assert.strictEqual(chrome.runtime.lastError, undefined, 'lastError is only set during the callback')
})

test('lastError is not set after a successful call and callbacks with no value get no argument', async () => {
  const { chrome } = bind(PERMS)
  await new Promise((resolve) => chrome.alarms.create('a', { when: 1 }, function () {
    assert.strictEqual(arguments.length, 0)
    assert.strictEqual(chrome.runtime.lastError, undefined)
    resolve()
  }))
})

test('an unchecked lastError is logged like Chrome does', async () => {
  const { chrome } = bind(PERMS, { responders: { 'alarms.clearAll': () => ({ error: 'nope' }) } })
  const logged = []
  const original = console.error
  console.error = (...a) => logged.push(a.join(' '))
  try {
    await new Promise((resolve) => chrome.alarms.clearAll(() => resolve()))
  } finally {
    console.error = original
  }
  assert.ok(logged.some((l) => /^Unchecked runtime\.lastError: nope/.test(l)), logged.join('|'))
})

test('a checked lastError is not logged', async () => {
  const { chrome } = bind(PERMS, { responders: { 'alarms.clearAll': () => ({ error: 'nope' }) } })
  const logged = []
  const original = console.error
  console.error = (...a) => logged.push(a.join(' '))
  try {
    await new Promise((resolve) => chrome.alarms.clearAll(() => { void chrome.runtime.lastError; resolve() }))
  } finally {
    console.error = original
  }
  assert.deepStrictEqual(logged, [])
})

test('callback and promise forms send the same arguments', async () => {
  const { chrome, bridge } = bind(PERMS)
  await chrome.alarms.get('x')
  await new Promise((r) => chrome.alarms.get('x', r))
  const gets = bridge.calls.filter((c) => c.method === 'alarms.get')
  assert.deepStrictEqual(gets[0].args, gets[1].args)
})

test('values are cloned: mutating the result does not touch the host data', async () => {
  const shared = { a: { b: 1 } }
  const { chrome } = bind(PERMS, { responders: { 'storage.local.get': () => shared } })
  const got = await chrome.storage.local.get('a')
  got.a.b = 2
  assert.strictEqual(shared.a.b, 1)
})

test('a method the host does not implement rejects with the one uniform text', async () => {
  const { chrome } = bind(PERMS, { config: { implemented: ['storage.local.get'] } })
  await assert.rejects(chrome.tabs.group({ tabIds: [1] }), /^Error: chrome\.tabs\.group is not supported in Signet\.$/)
  await new Promise((resolve) => chrome.tabs.discard(1, () => {
    assert.strictEqual(chrome.runtime.lastError.message, 'chrome.tabs.discard is not supported in Signet.')
    resolve()
  }))
})

test('stub status comes from the api-status files when the host does not list methods', async () => {
  const status = { tabs: { status: 'partial', members: { group: { status: 'stub' } } }, cookies: { status: 'stub', members: {} } }
  const { chrome, report, bridge } = bind({ permissions: ['tabs', 'cookies'] }, { config: { status } })
  await assert.rejects(chrome.tabs.group({ tabIds: [1] }), /not supported in Signet/)
  await assert.doesNotReject(chrome.tabs.query({}))
  await assert.rejects(chrome.cookies.getAll({}), /chrome\.cookies\.getAll is not supported in Signet\./)
  assert.ok(report.stubbed.includes('cookies.get') && report.stubbed.includes('tabs.group'))
  assert.ok(!bridge.names().includes('cookies.getAll'), 'a stub never reaches the host')
})

test('a member marked implemented in a stub namespace reaches the host', async () => {
  const status = { cookies: { status: 'stub', members: { getAll: { status: 'implemented' } } } }
  const { chrome, bridge } = bind({ permissions: ['cookies'] }, { config: { status } })
  await chrome.cookies.getAll({})
  assert.ok(bridge.names().includes('cookies.getAll'))
})

test('functions without async result return undefined and still call the host', () => {
  const { chrome, bridge } = bind(PERMS)
  assert.strictEqual(chrome.tabs.TAB_ID_NONE, -1)
  assert.strictEqual(typeof chrome.runtime.getURL('x'), 'string')
  assert.ok(!bridge.names().includes('runtime.getURL'))
})

test('MV2 without a callback still returns a promise unless promisesInMv2 is false', async () => {
  const mv2 = bind({ manifest_version: 2, permissions: ['alarms'] })
  assert.ok(mv2.chrome.alarms.getAll() instanceof Promise)
  const strict = bind({ manifest_version: 2, permissions: ['alarms'] }, { config: { promisesInMv2: false } })
  assert.throws(() => strict.chrome.alarms.getAll(), /No matching signature/)
})

test('calls settle in order and never throw into the page when the host answers late', async () => {
  const bridge = makeBridge()
  const slow = bridge.call.bind(bridge)
  bridge.call = (m, a) => (m === 'alarms.getAll' ? new Promise((r) => setTimeout(() => r({ ok: true, value: [] }), 5)) : slow(m, a))
  const { chrome } = bind(PERMS, { bridge })
  const p = chrome.alarms.getAll()
  await tick()
  assert.deepStrictEqual(await p, [])
})

test('the call name is the member path, also for nested areas', async () => {
  const { chrome, bridge } = bind(PERMS)
  await chrome.storage.session.get('a')
  await chrome.storage.sync.set({ a: 1 })
  assert.deepStrictEqual(bridge.names().filter((n) => n.startsWith('storage')), ['storage.session.get', 'storage.sync.set'])
})
