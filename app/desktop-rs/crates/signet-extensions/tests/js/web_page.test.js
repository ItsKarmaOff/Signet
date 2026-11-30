'use strict'
// The script a web page gets when an extension lets it connect: sendMessage(extensionId, ...) and connect(extensionId, ...).
const test = require('node:test')
const assert = require('node:assert')
const path = require('path')
const { makeBridge, ASSETS } = require('./helpers.js')

const ID = 'a'.repeat(32)

function load(responders) {
  const bridge = makeBridge(responders)
  const sandbox = { __signetCrx: bridge }
  const saved = globalThis.__signetCrx
  const savedChrome = globalThis.chrome
  delete globalThis.__signetWebRuntime
  globalThis.__signetCrx = bridge
  globalThis.chrome = undefined
  const file = path.join(ASSETS, 'web-page-runtime.js')
  delete require.cache[require.resolve(file)]
  require(file)
  const chrome = globalThis.chrome
  globalThis.__signetCrx = saved
  globalThis.chrome = savedChrome
  void sandbox
  return { chrome, bridge }
}

test('sendMessage needs an extension id, like Chrome', () => {
  const { chrome } = load()
  assert.throws(() => chrome.runtime.sendMessage({ a: 1 }), /chrome\.runtime\.sendMessage\(\) called from a webpage must specify an Extension ID \(string\) for its first argument\./)
  assert.throws(() => chrome.runtime.connect(), /chrome\.runtime\.connect\(\) called from a webpage must specify an Extension ID \(string\) for its first argument\./)
  assert.strictEqual(chrome.runtime.id, undefined)
})

test('sendMessage: callback form, promise form and lastError', async () => {
  const { chrome, bridge } = load({ 'runtime.sendMessage': (args) => (args[0] === ID ? { echo: args[1] } : { error: 'Could not establish connection. Receiving end does not exist.' }) })
  const viaCallback = await new Promise((resolve) => chrome.runtime.sendMessage(ID, { q: 1 }, resolve))
  assert.deepStrictEqual(viaCallback, { echo: { q: 1 } })
  assert.deepStrictEqual(await chrome.runtime.sendMessage(ID, 'x', { includeTlsChannelId: true }), { echo: 'x' })
  assert.deepStrictEqual(bridge.calls[bridge.calls.length - 1].args, [ID, 'x', { includeTlsChannelId: true }])
  const seen = await new Promise((resolve) => chrome.runtime.sendMessage('b'.repeat(32), 1, () => resolve(chrome.runtime.lastError && chrome.runtime.lastError.message)))
  assert.match(seen, /Receiving end does not exist/)
  assert.strictEqual(chrome.runtime.lastError, undefined)
  await assert.rejects(chrome.runtime.sendMessage('b'.repeat(32), 1), /Receiving end does not exist/)
})

test('connect: messages queue until the port id is known, events reach the listeners', async () => {
  const { chrome, bridge } = load({ 'runtime.connect': () => 7 })
  const port = chrome.runtime.connect(ID, { name: 'chat' })
  assert.strictEqual(port.name, 'chat')
  const got = []
  port.onMessage.addListener((m, p) => got.push([m, p === port]))
  port.postMessage('early')
  await new Promise((r) => setTimeout(r, 0))
  assert.deepStrictEqual(bridge.calls.filter((c) => c.method === 'runtime.__portPost').map((c) => c.args), [[7, 'early']])
  bridge.emit('port.onMessage:7', ['hello'])
  assert.deepStrictEqual(got, [['hello', true]])
  let closed = 0
  port.onDisconnect.addListener(() => closed++)
  bridge.emit('port.onDisconnect:7', [])
  assert.strictEqual(closed, 1)
  assert.throws(() => port.postMessage('late'), /disconnected port/)
})

test('a refused connect disconnects the port with lastError', async () => {
  const { chrome } = load({ 'runtime.connect': () => ({ error: 'Could not establish connection. Receiving end does not exist.' }) })
  const port = chrome.runtime.connect(ID)
  const why = await new Promise((resolve) => port.onDisconnect.addListener(() => resolve(chrome.runtime.lastError && chrome.runtime.lastError.message)))
  assert.match(why, /Receiving end does not exist/)
})
