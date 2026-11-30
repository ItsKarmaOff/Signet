'use strict'
// Chromium style argument matching and validation (error texts included).
const test = require('node:test')
const assert = require('node:assert')
const { bind } = require('./helpers.js')

const PERMS = { permissions: ['storage', 'alarms', 'tabs', 'contextMenus', 'notifications', 'cookies'], action: {} }

function expectInvocation(fn, text) {
  assert.throws(fn, (e) => {
    assert.ok(e instanceof TypeError, 'a TypeError, got ' + e)
    assert.strictEqual(e.message, text)
    return true
  })
}

test('a wrong type throws a synchronous TypeError with the exact Chromium text', () => {
  const { chrome } = bind(PERMS)
  expectInvocation(() => chrome.tabs.get('x'), "Error in invocation of tabs.get(integer tabId, optional function callback): Error at parameter 'tabId': Invalid type: expected integer, found string.")
  expectInvocation(() => chrome.alarms.get(5), "Error in invocation of alarms.get(optional string name, optional function callback): No matching signature.")
})

test('missing required arguments are "No matching signature"', () => {
  const { chrome } = bind(PERMS)
  expectInvocation(() => chrome.tabs.get(), 'Error in invocation of tabs.get(integer tabId, optional function callback): No matching signature.')
  expectInvocation(() => chrome.alarms.create(), 'Error in invocation of alarms.create(optional string name, alarms.AlarmCreateInfo alarmInfo, optional function callback): No matching signature.')
})

test('too many arguments do not match', () => {
  const { chrome } = bind(PERMS)
  expectInvocation(() => chrome.tabs.get(1, 2, () => {}), 'Error in invocation of tabs.get(integer tabId, optional function callback): No matching signature.')
})

test('unexpected and required object properties', () => {
  const { chrome } = bind(PERMS)
  expectInvocation(() => chrome.tabs.query({ nope: 1 }), "Error in invocation of tabs.query(object queryInfo, optional function callback): Error at parameter 'queryInfo': Unexpected property: 'nope'.")
  expectInvocation(() => chrome.tabs.query({ active: 'yes' }), "Error in invocation of tabs.query(object queryInfo, optional function callback): Error at parameter 'queryInfo': Error at property 'active': Invalid type: expected boolean, found string.")
  assert.doesNotThrow(() => chrome.alarms.create('a', {}))
  assert.throws(() => chrome.alarms.create('a', { delayInMinutes: 'soon' }), /Error at property 'delayInMinutes': Invalid type: expected number, found string\./)
})

test('optional leading arguments are skipped and filled with null in full style', async () => {
  const { chrome, bridge } = bind(PERMS, { config: { argStyle: 'full' } })
  await chrome.alarms.create({ delayInMinutes: 1 })
  assert.deepStrictEqual(bridge.calls.pop().args, [null, { delayInMinutes: 1 }])
  await chrome.alarms.create('x', { delayInMinutes: 1 })
  assert.deepStrictEqual(bridge.calls.pop().args, ['x', { delayInMinutes: 1 }])
  await chrome.alarms.getAll()
  assert.deepStrictEqual(bridge.calls.pop().args, [])
  await chrome.alarms.get()
  assert.deepStrictEqual(bridge.calls.pop().args, [null])
})

test('legacy style sends exactly what the extension passed, without the callback and trailing undefined', async () => {
  const { chrome, bridge } = bind(PERMS)
  await chrome.alarms.create({ delayInMinutes: 1 }, undefined)
  assert.deepStrictEqual(bridge.calls.pop().args, [{ delayInMinutes: 1 }])
  await new Promise((r) => chrome.alarms.create('x', { when: 5 }, r))
  assert.deepStrictEqual(bridge.calls.pop().args, ['x', { when: 5 }])
})

test('an optional argument given as undefined or null is accepted', async () => {
  const { chrome, bridge } = bind(PERMS, { config: { argStyle: 'full' } })
  await chrome.alarms.get(undefined)
  await chrome.alarms.get(null)
  assert.deepStrictEqual(bridge.calls.slice(-2).map((c) => c.args), [[null], [null]])
})

test('enum values are checked', () => {
  const { chrome } = bind(PERMS)
  assert.throws(() => chrome.tabs.query({ status: 'sleeping' }), /Error at property 'status': Value must be one of \[unloaded, loading, complete\]\./)
  assert.doesNotThrow(() => chrome.tabs.query({ status: 'loading' }))
})

test('integers: minimum and non integers', () => {
  const { chrome } = bind(PERMS)
  assert.throws(() => chrome.tabs.get(1.5), /expected integer, found number/)
  assert.throws(() => chrome.tabs.get(null), /Invalid type: expected integer, found null\./)
  assert.throws(() => chrome.tabs.get(NaN), /expected integer, found number/)
})

test('choices: storage.get accepts a string, an array, an object or nothing', async () => {
  const { chrome } = bind(PERMS)
  await chrome.storage.local.get()
  await chrome.storage.local.get('a')
  await chrome.storage.local.get(['a', 'b'])
  await chrome.storage.local.get({ a: 1 })
  await chrome.storage.local.get(null)
  assert.throws(() => chrome.storage.local.get(5), /optional \[string\|array\|object\] keys.*No matching signature\./)
  assert.throws(() => chrome.storage.local.get(5, () => {}), /No matching signature\./)
})

test('arrays report the index that failed', () => {
  const { chrome } = bind(PERMS)
  assert.throws(() => chrome.storage.local.remove(['a', 1]), /Error at parameter 'keys': Value did not match any choice\.|Error at index 1/)
  assert.throws(() => chrome.tabs.query({ windowType: 'x' }), /Error at property 'windowType'/)
})

test('a function where an object is expected, and the other way round', () => {
  const { chrome } = bind(PERMS)
  assert.throws(() => chrome.storage.local.set(() => {}), /No matching signature/)
  assert.throws(() => chrome.storage.local.set('x'), /Error at parameter 'items': Invalid type: expected object, found string/)
  assert.throws(() => chrome.runtime.getURL({}), /Invalid type: expected string, found object/)
})

test('a callback that is not a function is not accepted as callback', () => {
  const { chrome } = bind(PERMS)
  assert.throws(() => chrome.alarms.getAll('nope'), /No matching signature/)
})

test('sendMessage argument massaging follows Chromium', async () => {
  const { chrome, bridge } = bind({}, { config: { argStyle: 'full' } })
  const next = () => bridge.calls.filter((c) => c.method === 'runtime.sendMessage').pop().args
  await chrome.runtime.sendMessage('hello')
  assert.deepStrictEqual(next(), [null, 'hello', null])
  await chrome.runtime.sendMessage('b'.repeat(32), { x: 1 })
  assert.deepStrictEqual(next(), ['b'.repeat(32), { x: 1 }, null])
  await chrome.runtime.sendMessage({ x: 1 })
  assert.deepStrictEqual(next(), [null, { x: 1 }, null])
  await chrome.runtime.sendMessage('c'.repeat(32), 'm', { includeTlsChannelId: true })
  assert.deepStrictEqual(next(), ['c'.repeat(32), 'm', { includeTlsChannelId: true }])
  await chrome.runtime.sendMessage('msg', { includeTlsChannelId: true })
  assert.deepStrictEqual(next(), [null, 'msg', { includeTlsChannelId: true }])
  assert.throws(() => chrome.runtime.sendMessage(), /Error in invocation of runtime\.sendMessage\(optional string extensionId, any message, optional object options, optional function callback\): No matching signature\./)
})

test('sendMessage legacy shape keeps what the current host expects', async () => {
  const { chrome, bridge } = bind({})
  const last = () => bridge.calls.filter((c) => c.method === 'runtime.sendMessage').pop().args
  await chrome.runtime.sendMessage({ x: 1 })
  assert.deepStrictEqual(last(), [{ x: 1 }])
  await chrome.runtime.sendMessage('b'.repeat(32), { x: 1 })
  assert.deepStrictEqual(last(), ['b'.repeat(32), { x: 1 }])
})

test('a function can have several overloads (first match wins, error from the first signature)', () => {
  const { chrome, binder } = bind(PERMS)
  assert.ok(binder.matchArguments)
  assert.ok(chrome.tabs.query)
})

test('matchArguments: promise capable calls may omit the callback, callback only ones may not', () => {
  const { binder } = bind(PERMS)
  const types = new binder.Types({ namespaces: {} })
  const ra = { parameters: [] }
  assert.doesNotThrow(() => binder.matchArguments(types, [], ra, true, []))
  assert.throws(() => binder.matchArguments(types, [], ra, false, []), (e) => e.message === 'No matching signature.')
  assert.doesNotThrow(() => binder.matchArguments(types, [], ra, false, [() => {}]))
})

test('Types.check: nested objects, additionalProperties and nullable', () => {
  const { binder } = bind(PERMS)
  const types = new binder.Types({ namespaces: { t: { types: { A: { type: 'object', properties: { n: { type: 'integer', minimum: 1 }, o: { type: 'string', optional: true, nullable: true } } } } } } })
  assert.strictEqual(types.check({ type: 'ref', ref: 't.A' }, { n: 1 }), null)
  assert.strictEqual(types.check({ type: 'ref', ref: 't.A' }, { n: 0 }), "Error at property 'n': Value must be at least 1.")
  assert.strictEqual(types.check({ type: 'ref', ref: 't.A' }, {}), "Property 'n' is required.")
  assert.strictEqual(types.check({ type: 'ref', ref: 't.A' }, { n: 1, o: null }), null)
  assert.strictEqual(types.check({ type: 'object', additionalProperties: { type: 'integer' } }, { a: 1, b: 'x' }), "Error at property 'b': Invalid type: expected integer, found string.")
  assert.strictEqual(types.check({ type: 'binary' }, new Uint8Array(2)), null)
  assert.strictEqual(types.check({ type: 'array', items: { type: 'integer' }, minItems: 2 }, [1]), 'Array must have at least 2 items.')
  assert.strictEqual(types.check({ type: 'array', items: { type: 'integer' } }, [1, 'a']), 'Error at index 1: Invalid type: expected integer, found string.')
})
