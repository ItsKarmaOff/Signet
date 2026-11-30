// What a web page sees of the extension API when an extension lists its address in `externally_connectable.matches`:
// `chrome.runtime.sendMessage(extensionId, message, [options], [callback])` and `chrome.runtime.connect(extensionId, [info])`,
// like Chrome. The host decides for every call (address of the frame, extension, `matches`); this file only carries the
// calls over the bridge (bridge.js ran first) and turns answers into callbacks, promises and ports.
(function () {
  'use strict'
  var g = globalThis
  if (!g.__signetCrx || g.__signetWebRuntime) return
  Object.defineProperty(g, '__signetWebRuntime', { value: true, enumerable: false, configurable: true })
  var bridge = g.__signetCrx
  var chromeObj = g.chrome || (g.chrome = {})
  var rt = chromeObj.runtime || (chromeObj.runtime = {})
  var ports = {}
  var lastError

  function withLastError(message, fn) {
    lastError = { message: message }
    try { fn() } finally { lastError = undefined }
  }
  Object.defineProperty(rt, 'lastError', { get: function () { return lastError }, enumerable: true, configurable: true })

  function define(obj, key, value) {
    Object.defineProperty(obj, key, { value: value, enumerable: true, configurable: true, writable: true })
  }

  function event() {
    var list = []
    return {
      addListener: function (fn) { if (typeof fn === 'function' && list.indexOf(fn) < 0) list.push(fn) },
      removeListener: function (fn) { var i = list.indexOf(fn); if (i >= 0) list.splice(i, 1) },
      hasListener: function (fn) { return list.indexOf(fn) >= 0 },
      hasListeners: function () { return list.length > 0 },
      dispatch: function (args) { list.slice().forEach(function (fn) { try { fn.apply(null, args) } catch (e) { console.error(e) } }) }
    }
  }

  function needId(name, id) {
    if (typeof id !== 'string') throw new TypeError('chrome.runtime.' + name + '() called from a webpage must specify an Extension ID (string) for its first argument.')
  }

  rt.sendMessage = function () {
    var args = Array.prototype.slice.call(arguments)
    var callback = typeof args[args.length - 1] === 'function' ? args.pop() : undefined
    needId('sendMessage', args[0])
    if (args.length < 2) throw new TypeError("Error in invocation of runtime.sendMessage(optional string extensionId, any message, optional object options, optional function callback): No matching signature.")
    var answer = bridge.call('runtime.sendMessage', [args[0], args[1], args[2] === undefined ? null : args[2]])
    if (!callback) {
      return answer.then(function (r) {
        if (!r.ok) throw new Error(r.error)
        return r.value
      })
    }
    answer.then(function (r) {
      if (!r.ok) withLastError(r.error, function () { callback() })
      else callback(r.value)
    })
    return undefined
  }

  rt.connect = function (extensionId, info) {
    needId('connect', extensionId)
    var state = { id: null, queue: [], closed: false }
    var port = {}
    var onMessage = event()
    var onDisconnect = event()
    define(port, 'name', (info && info.name) || '')
    define(port, 'onMessage', onMessage)
    define(port, 'onDisconnect', onDisconnect)
    define(port, 'postMessage', function (message) {
      if (state.closed) throw new Error('Attempting to use a disconnected port object')
      if (state.id === null) state.queue.push(message)
      else bridge.call('runtime.__portPost', [state.id, message])
    })
    define(port, 'disconnect', function () {
      if (state.closed) return
      state.closed = true
      if (state.id !== null) {
        delete ports[state.id]
        bridge.call('runtime.__portClose', [state.id])
      }
    })
    var entry = { port: port, state: state, onMessage: onMessage, onDisconnect: onDisconnect }
    bridge.call('runtime.connect', [extensionId, { name: (info && info.name) || '' }]).then(function (r) {
      if (!r.ok) {
        state.closed = true
        withLastError(r.error, function () { onDisconnect.dispatch([port]) })
        return
      }
      state.id = r.value
      ports[r.value] = entry
      state.queue.splice(0).forEach(function (m) { bridge.call('runtime.__portPost', [r.value, m]) })
      if (state.closed) {
        delete ports[r.value]
        bridge.call('runtime.__portClose', [r.value])
      }
    })
    return port
  }

  // Events of ports opened by this page: messages of the extension, and its end of the port closing.
  bridge.subscribe(function (name, args) {
    var m = /^port\.(onMessage|onDisconnect):(\d+)$/.exec(name)
    if (!m) return
    var entry = ports[Number(m[2])]
    if (!entry) return
    if (m[1] === 'onMessage') entry.onMessage.dispatch([args[0], entry.port])
    else {
      delete ports[Number(m[2])]
      entry.state.closed = true
      var why = args[0] && args[0].message
      if (why) withLastError(why, function () { entry.onDisconnect.dispatch([entry.port]) })
      else entry.onDisconnect.dispatch([entry.port])
    }
  })
})()
