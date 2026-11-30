'use strict'
// Shared helpers of the binder tests: a fresh binder per test and a fake bridge that records calls.
const path = require('path')
const fs = require('fs')

const ASSETS = path.join(__dirname, '..', '..', 'assets')
const SCHEMA = JSON.parse(fs.readFileSync(path.join(ASSETS, 'api-schema.json'), 'utf8'))

function load() {
  delete globalThis.__signetApiBinder
  delete globalThis.__signetBindApis
  for (const f of ['api-binder.js', 'api-custom-bindings.js', 'api-cdp-bindings.js']) delete require.cache[require.resolve(path.join(ASSETS, f))]
  require(path.join(ASSETS, 'api-binder.js'))
  require(path.join(ASSETS, 'api-custom-bindings.js'))
  require(path.join(ASSETS, 'api-cdp-bindings.js'))
  return globalThis.__signetApiBinder
}

// responders: { 'storage.local.get': (args) => value | { error } }
function makeBridge(responders = {}) {
  const calls = []
  const subscribers = []
  return {
    calls,
    names: () => calls.map((c) => c.method),
    call(method, args) {
      calls.push({ method, args })
      const r = responders[method]
      let result = { ok: true }
      if (typeof r === 'function') {
        const v = r(args)
        result = v && typeof v === 'object' && 'error' in v ? { ok: false, error: v.error } : { ok: true, value: v }
      } else if (r !== undefined) result = { ok: true, value: r }
      return Promise.resolve(result)
    },
    subscribe(cb) { subscribers.push(cb) },
    emit(name, args) { subscribers.forEach((cb) => cb(name, args || [])) }
  }
}

// Binds a context. Returns { chrome, bridge, report, binder }.
function bind(manifest = {}, options = {}) {
  const binder = load()
  const bridge = options.bridge || makeBridge(options.responders)
  const target = {}
  const config = Object.assign(
    { id: 'a'.repeat(32), manifest: Object.assign({ manifest_version: 3, name: 'T', version: '1' }, manifest), schema: SCHEMA, context: { kind: 'worker' }, platform: 'mac' },
    options.config || {}
  )
  const report = binder.bindApis(config, bridge, target)
  return { chrome: target.chrome, browser: target.browser, bridge, report, binder, target }
}

const tick = () => new Promise((r) => setTimeout(r, 0))

module.exports = { ASSETS, SCHEMA, load, makeBridge, bind, tick }
