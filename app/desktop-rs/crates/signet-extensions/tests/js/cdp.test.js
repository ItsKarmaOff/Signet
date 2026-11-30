'use strict'
// debugger, pageCapture (Blob result) and the absent chrome.devtools.
const test = require('node:test')
const assert = require('node:assert')
const { bind } = require('./helpers.js')

const ABSENT = { 'devtools.inspectedWindow': { status: 'absent' }, 'devtools.network': { status: 'absent' }, 'devtools.panels': { status: 'absent' } }

test('chrome.devtools is not defined, even for an extension that declares devtools_page', () => {
  const { chrome } = bind({ devtools_page: 'devtools.html' }, { config: { context: { kind: 'page' }, status: ABSENT } })
  assert.strictEqual(chrome.devtools, undefined)
})

test('pageCapture.saveAsMHTML resolves a Blob made of the text the host returns', async () => {
  const { chrome, bridge } = bind({ permissions: ['pageCapture'] }, { responders: { 'pageCapture.saveAsMHTML': () => 'MIME-Version: 1.0' } })
  const blob = await chrome.pageCapture.saveAsMHTML({ tabId: 3 })
  assert.ok(blob instanceof Blob)
  assert.strictEqual(await blob.text(), 'MIME-Version: 1.0')
  assert.strictEqual(blob.type, 'multipart/related')
  assert.deepStrictEqual(bridge.calls.find((c) => c.method === 'pageCapture.saveAsMHTML').args, [{ tabId: 3 }])
  const viaCallback = await new Promise((resolve) => chrome.pageCapture.saveAsMHTML({ tabId: 3 }, resolve))
  assert.ok(viaCallback instanceof Blob)
})

test('debugger calls reach the host with full arity arguments', async () => {
  const { chrome, bridge } = bind({ permissions: ['debugger'] }, { responders: { 'debugger.sendCommand': () => ({ result: { value: 2 } }) } })
  assert.strictEqual(typeof chrome.debugger.onEvent.addListener, 'function')
  assert.strictEqual(typeof chrome.debugger.onDetach.addListener, 'function')
  await chrome.debugger.attach({ tabId: 1 }, '1.3')
  const out = await chrome.debugger.sendCommand({ tabId: 1 }, 'Runtime.evaluate', { expression: '1+1' })
  assert.deepStrictEqual(out, { result: { value: 2 } })
  assert.deepStrictEqual(bridge.calls.find((c) => c.method === 'debugger.attach').args, [{ tabId: 1 }, '1.3'])
})
