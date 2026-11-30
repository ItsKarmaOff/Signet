// webRequest, webNavigation and downloads events for an extension context. Loaded after extension-apis-install.js, which
// calls `__signetInstallNetApis(env)` once the namespaces exist and before the safety net fills what is missing.
//
// Events with arguments (filters, extraInfoSpec) cannot be plain events: addListener registers the listener with the host
// (`<ns>.__addListener`, validated and filtered there) and the host sends `[listenerId, details, blockingKey?]` back.
// Blocking listeners answer with `webRequest.__blockingResponse`.
(function (root) {
  'use strict'

  function installNetApis(env) {
    if (env.contentScript) return
    var bridge = env.bridge
    var granted = env.granted
    var plan = (env.plan && env.plan.webRequestPlan) || { stages: {}, types: [], blockingDenied: '' }
    var counter = 0
    var prefix = Math.random().toString(36).slice(2, 8)
    var nextId = function () { return prefix + '-' + ++counter }

    function decode(v) {
      if (Array.isArray(v)) return v.map(decode)
      if (v && typeof v === 'object') {
        if (typeof v.__b64 === 'string' && Object.keys(v).length === 1) {
          try {
            var bin = typeof atob === 'function' ? atob(v.__b64) : Buffer.from(v.__b64, 'base64').toString('binary')
            var bytes = new Uint8Array(bin.length)
            for (var i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i)
            return bytes.buffer
          } catch (e) {
            return new ArrayBuffer(0)
          }
        }
        var out = {}
        Object.keys(v).forEach(function (k) { out[k] = decode(v[k]) })
        return out
      }
      return v
    }

    // An event whose listeners carry a filter and are registered with the host.
    function filtered(ns, name, validate, blocking) {
      var listeners = new Map()
      var full = ns + '.' + name
      var signature = 'Error in invocation of ' + full + '.addListener(function callback, ' + (ns === 'webRequest' ? 'object filter, optional array extraInfoSpec' : 'optional object filters') + '): No matching signature.'
      var e = {
        addListener: function (fn, filter, spec) {
          if (typeof fn !== 'function') throw new Error(signature)
          var problem = validate(filter, spec)
          if (problem) throw new Error(problem === true ? signature : problem)
          if (e.hasListener(fn)) return
          var id = nextId()
          listeners.set(id, { fn: fn })
          bridge.call(ns + '.__addListener', [{ event: full, id: id, filter: filter === undefined ? null : filter, extraInfoSpec: spec || [] }]).then(function (r) {
            if (!r.ok) {
              listeners.delete(id)
              console.error('Error in ' + full + '.addListener: ' + r.error)
            }
          })
        },
        removeListener: function (fn) {
          listeners.forEach(function (l, id) {
            if (l.fn === fn) {
              listeners.delete(id)
              bridge.call(ns + '.__removeListener', [id])
            }
          })
        },
        hasListener: function (fn) {
          var found = false
          listeners.forEach(function (l) { if (l.fn === fn) found = true })
          return found
        },
        hasListeners: function () { return listeners.size > 0 }
      }
      bridge.subscribe(function (n, args) {
        if (n !== full) return
        var l = listeners.get(args[0])
        if (!l) return
        var details = decode(args[1])
        var key = args[2]
        var result
        try {
          result = l.fn(details)
        } catch (err) {
          console.error('Error in event handler:', err)
        }
        if (!blocking || key === undefined) return
        var answer = function (r) { bridge.call('webRequest.__blockingResponse', [key, args[0], r && typeof r === 'object' ? r : {}]) }
        if (result && typeof result.then === 'function') result.then(answer, function () { answer({}) })
        else answer(result)
      })
      return e
    }

    function define(obj, key, value) {
      Object.defineProperty(obj, key, { value: value, enumerable: true, configurable: true, writable: true })
    }

    if (granted.indexOf('webRequest') >= 0) {
      var wr = env.ns('webRequest')
      Object.keys(plan.stages).forEach(function (name) {
        var allowed = plan.stages[name]
        define(wr, name, filtered('webRequest', name, function (filter, spec) {
          if (!filter || typeof filter !== 'object' || Array.isArray(filter)) return true
          if (!Array.isArray(filter.urls)) return "Invalid value for argument 2. Property 'urls': Property is required."
          for (var i = 0; i < filter.urls.length; i++) {
            if (typeof filter.urls[i] !== 'string' || (filter.urls[i] !== '<all_urls>' && !/^(\*|https?|wss?|ftp|file|urn):\/\/[^/]*(\/.*)?$/.test(filter.urls[i]))) {
              return "Invalid value for argument 2. Property 'urls': Error at index " + i + ": Invalid url pattern '" + filter.urls[i] + "'"
            }
          }
          if (filter.types !== undefined) {
            if (!Array.isArray(filter.types)) return true
            for (var t = 0; t < filter.types.length; t++) {
              if (plan.types.indexOf(filter.types[t]) < 0) return "Invalid value for argument 2. Property 'types': Error at index " + t + ': Value must be one of: [' + plan.types.join(', ') + '], had value ' + JSON.stringify(filter.types[t]) + '.'
            }
          }
          if (spec !== undefined) {
            if (!Array.isArray(spec)) return 'Invalid value for argument 3. Expected an array.'
            for (var s = 0; s < spec.length; s++) {
              if (allowed.indexOf(spec[s]) < 0) return 'Invalid value for argument 3. Error at index ' + s + ': Value must be one of: [' + allowed.join(', ') + '], had value ' + JSON.stringify(spec[s]) + '.'
              if (spec[s] === 'blocking' && granted.indexOf('webRequestBlocking') < 0) return plan.blockingDenied
            }
          }
          return ''
        }, allowed.indexOf('blocking') >= 0))
      })
      define(wr, 'onActionIgnored', env.event('webRequest.onActionIgnored'))
    }

    if (granted.indexOf('webNavigation') >= 0) {
      var wn = env.ns('webNavigation')
      ;['onBeforeNavigate', 'onCommitted', 'onDOMContentLoaded', 'onCompleted', 'onErrorOccurred', 'onCreatedNavigationTarget', 'onReferenceFragmentUpdated', 'onTabReplaced', 'onHistoryStateUpdated'].forEach(function (name) {
        define(wn, name, filtered('webNavigation', name, function (filter) {
          if (filter === undefined || filter === null) return ''
          if (typeof filter !== 'object' || Array.isArray(filter)) return true
          if (filter.url !== undefined && !Array.isArray(filter.url)) return true
          return ''
        }, false))
      })
    }

    if (granted.indexOf('downloads') >= 0) {
      var dl = env.ns('downloads')
      ;['onCreated', 'onChanged', 'onErased'].forEach(function (name) { define(dl, name, env.event('downloads.' + name)) })
      var determine = null
      var announce = function () { bridge.call('downloads.__filenameListener', [determine ? 1 : 0]) }
      define(dl, 'onDeterminingFilename', {
        addListener: function (fn) {
          if (typeof fn !== 'function') throw new Error('Error in invocation of downloads.onDeterminingFilename.addListener(function callback): No matching signature.')
          if (determine && determine !== fn) throw new Error('Each extension may have at most one onDeterminingFilename listener between all of its renderer execution contexts.')
          determine = fn
          announce()
        },
        removeListener: function (fn) { if (determine === fn) { determine = null; announce() } },
        hasListener: function (fn) { return determine === fn },
        hasListeners: function () { return !!determine }
      })
      bridge.subscribe(function (n, args) {
        if (n !== 'downloads.onDeterminingFilename' || !determine) return
        var id = args[0]
        var done = false
        var suggest = function (suggestion) {
          if (done) return
          done = true
          bridge.call('downloads.__suggest', [id, suggestion && typeof suggestion === 'object' ? suggestion : null])
        }
        var async = false
        try {
          async = determine(args[1], suggest) === true
        } catch (err) {
          console.error('Error in event handler:', err)
        }
        if (!async) suggest(null)
      })
    }
    env.installed.push('webRequest', 'webNavigation', 'downloads')
  }

  root.__signetInstallNetApis = installNetApis
  if (typeof module !== 'undefined' && module.exports) module.exports = { installNetApis: installNetApis }
})(typeof globalThis !== 'undefined' ? globalThis : this)
