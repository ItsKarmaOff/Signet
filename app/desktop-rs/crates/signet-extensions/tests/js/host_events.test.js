'use strict'
// What the Rust dispatcher added on top of the binder: external messaging events, the reason a port could not connect,
// and the webRequest / webNavigation / downloads events of extension-apis-net.js handed to the namespaces they belong to.
const test = require('node:test')
const assert = require('node:assert')
const path = require('path')
const { bind, tick, ASSETS } = require('./helpers.js')

const ID = 'a'.repeat(32)
const OTHER = 'b'.repeat(32)

test('onMessageExternal is answered like onMessage, through runtime.__reply', async () => {
  const { chrome, bridge } = bind({})
  chrome.runtime.onMessageExternal.addListener((m, sender, send) => { send({ echo: m, from: sender.id }); return true })
  bridge.emit('runtime.onMessageExternal', ['hi', { id: OTHER }, 11])
  await tick()
  const reply = bridge.calls.find((c) => c.method === 'runtime.__reply')
  assert.deepStrictEqual(reply.args, [11, { handled: true, hasListener: true, response: { echo: 'hi', from: OTHER } }])
})

test('onMessageExternal without a listener tells the host nobody is there', () => {
  const { bridge } = bind({})
  bridge.emit('runtime.onMessageExternal', ['x', {}, 12])
  assert.deepStrictEqual(bridge.calls.find((c) => c.method === 'runtime.__reply').args, [12, { handled: false, hasListener: false, response: null }])
})

test('onConnectExternal accepts the port when somebody listens', () => {
  const { chrome, bridge } = bind({})
  let seen
  chrome.runtime.onConnectExternal.addListener((port) => { seen = port })
  bridge.emit('runtime.onConnectExternal', [{ portId: 8, name: 'ext', sender: { id: OTHER } }])
  assert.strictEqual(seen.name, 'ext')
  assert.ok(bridge.names().includes('runtime.__accept'))
})

test('a port nobody accepted disconnects with the reason in runtime.lastError', () => {
  // connect() is answered with the port id, then the host reports that nobody took the port
  const { chrome, bridge } = bind({}, { responders: { 'runtime.connect': 1 } })
  let reason
  const port = chrome.runtime.connect({ name: 'q' })
  port.onDisconnect.addListener(() => { reason = chrome.runtime.lastError && chrome.runtime.lastError.message })
  return tick().then(() => {
    bridge.emit('port.onDisconnect:1', [{ message: 'Could not establish connection. Receiving end does not exist.' }])
    assert.strictEqual(reason, 'Could not establish connection. Receiving end does not exist.')
    assert.strictEqual(chrome.runtime.lastError, undefined, 'only while the listener runs')
  })
})

test('webNavigation events register with the host through extension-apis-net.js', () => {
  const net = path.join(ASSETS, 'extension-apis-net.js')
  delete require.cache[require.resolve(net)]
  require(net)
  const { chrome, bridge } = bind({ permissions: ['webNavigation', 'downloads'] })
  chrome.webNavigation.onCommitted.addListener(() => {}, { url: [{ hostEquals: 'a.test' }] })
  const add = bridge.calls.find((c) => c.method === 'webNavigation.__addListener')
  assert.strictEqual(add.args[0].event, 'webNavigation.onCommitted')
  assert.strictEqual(add.args[0].filter.url[0].hostEquals, 'a.test')
  assert.throws(() => chrome.webNavigation.onCommitted.addListener(() => {}, 5), /No matching signature/)
  chrome.downloads.onDeterminingFilename.addListener(() => {})
  assert.deepStrictEqual(bridge.calls.find((c) => c.method === 'downloads.__filenameListener').args, [1])
  assert.strictEqual(typeof chrome.downloads.search, 'function')
  assert.strictEqual(chrome.webRequest, undefined, 'no webRequest permission, no namespace')
  delete globalThis.__signetInstallNetApis
})
