// Generic page-side binder: builds the `chrome` / `browser` objects of an extension context from api-schema.json.
// Same idea as Chromium's native bindings (extensions/renderer/bindings): the schema drives everything (what exists,
// argument matching and validation, enums, events), and a small set of custom bindings (api-custom-bindings.js, named
// after Chromium's *_custom_bindings.js) covers what cannot be generic.
//
//   __signetBindApis(config, bridge, target) -> report { namespaces, mode: 'binder', stubbed, fixedEvents }
//     config: { id, manifest, messages, implemented?, status?, schema?, permissions?, platform?, argStyle?, reportListeners?,
//               plan?, context: { kind: 'worker'|'page'|'content'|'user_script'|'web_page', type?, tabId?, frameId? } }
//     bridge: { call(method, args) -> Promise<{ok, value?|error?}>, subscribe(cb(name, args)) }
//     target: object that receives `chrome` and `browser`
//
// It is a drop-in for __signetInstallApis (extension-apis-install.js) and is chosen by the config flag `apiBinder`.
// Pure JS with no browser API besides console, so it runs in Node with a fake bridge (tests/js/).
//
// Host protocol (see crates/signet-extensions/README.md, section "API binder"):
//   - calls: bridge.call('<ns>.<fn>', args). argStyle 'legacy' (default): the arguments the extension passed, callback removed,
//     trailing undefined removed (what the current host expects). argStyle 'full': the validated, full-arity list, with null for
//     every skipped optional argument.
//   - results: { ok: true, value } or { ok: false, error: '<message>' }; the message becomes runtime.lastError / the rejection.
//   - events: bridge.subscribe(cb) gets (name, args), name = '<ns>.<event>' (type events: '<ns>.<area>.<event>').
//   - listeners (reportListeners): bridge.call('__listen', [{ event, listenerId, filter, extraInfoSpec }]) and
//     bridge.call('__unlisten', [{ event, listenerId }]) on every addListener / removeListener.
(function (root) {
  'use strict'

  // ---- Chromium's error texts (extensions/renderer/bindings/api_errors.cc), in one place ----
  var MSG = {
    noMatch: 'No matching signature.',
    invalidType: function (expected, found) { return 'Invalid type: expected ' + expected + ', found ' + found + '.' },
    enumValue: function (values) { return 'Value must be one of [' + values.join(', ') + '].' },
    property: function (name, msg) { return "Error at property '" + name + "': " + msg },
    parameter: function (name, msg) { return "Error at parameter '" + name + "': " + msg },
    index: function (i, msg) { return 'Error at index ' + i + ': ' + msg },
    missing: function (name) { return "Property '" + name + "' is required." },
    unexpected: function (name) { return "Unexpected property: '" + name + "'." },
    choice: 'Value did not match any choice.',
    tooSmall: function (n) { return 'Value must be at least ' + n + '.' },
    tooLarge: function (n) { return 'Value must be at most ' + n + '.' },
    tooShort: function (n) { return 'String must be at least ' + n + ' characters.' },
    tooLong: function (n) { return 'String must be at most ' + n + ' characters.' },
    tooFewItems: function (n) { return 'Array must have at least ' + n + ' items.' },
    tooManyItems: function (n) { return 'Array must have at most ' + n + ' items.' },
    invocation: function (name, signature, msg) { return 'Error in invocation of ' + name + '(' + signature + '): ' + msg },
    notSupported: function (path) { return 'chrome.' + path + ' is not supported in Signet.' }
  }

  // ---- custom bindings registry (filled by api-custom-bindings.js) ----
  // functions[path] = { massage(args, cx) -> args, local(args, cx) -> value|Promise, sync(args, cx) -> value, before(args, cx) -> args,
  //                     after(value, args, cx) -> value, raw(cx) -> function }
  // events[path]    = { onListenerChange(event, listeners, cx), onDispatch(args, event, cx) -> true when handled }
  // namespaces[ns]  = { install(nsObject, cx) }   cx = binding context, see makeContext()
  // hostEvents[name](args, event, cx) -> true when handled; hostEventMatchers: [{re, fn(match, args, cx)}]; initHooks: [fn(cx)]
  var registry = root.__signetApiBinder || { functions: {}, events: {}, namespaces: {}, hostEvents: {}, hostEventMatchers: [], initHooks: [] }
  registry.MSG = MSG
  root.__signetApiBinder = registry

  // ---- helpers ----
  function typeOf(v) {
    if (v === null) return 'null'
    if (v === undefined) return 'undefined'
    if (typeof v === 'function') return 'function'
    if (Array.isArray(v)) return 'array'
    if (typeof v === 'number') return isInt32(v) ? 'integer' : 'number'
    return typeof v
  }
  function isInt32(n) {
    return typeof n === 'number' && isFinite(n) && Math.floor(n) === n && n >= -2147483648 && n <= 2147483647
  }
  function isBinary(v) {
    return typeof ArrayBuffer !== 'undefined' && (v instanceof ArrayBuffer || (ArrayBuffer.isView && ArrayBuffer.isView(v)))
  }
  function clone(v) {
    if (v === null || typeof v !== 'object') return v
    if (typeof Blob !== 'undefined' && v instanceof Blob) return v
    // The window of the page itself (extension.getViews, getBackgroundPage) is a live object, not data.
    if (v === globalThis) return v
    if (Array.isArray(v) && v.indexOf(globalThis) >= 0) return v.map(clone)
    return JSON.parse(JSON.stringify(v))
  }
  function define(obj, key, value, enumerable) {
    Object.defineProperty(obj, key, { value: value, enumerable: enumerable !== false, configurable: true, writable: true })
  }
  // 'chrome_update' -> CHROME_UPDATE, 'modifyHeaders' -> MODIFY_HEADERS, 'main_frame' -> MAIN_FRAME.
  function enumKey(value) {
    return String(value).replace(/([a-z0-9])([A-Z])/g, '$1_$2').replace(/[^A-Za-z0-9]+/g, '_').toUpperCase()
  }

  // ---- type checking (port of ArgumentSpec) ----
  function Types(schema) {
    this.index = {}
    var self = this
    Object.keys(schema.namespaces).forEach(function (ns) {
      var types = schema.namespaces[ns].types || {}
      Object.keys(types).forEach(function (t) { self.index[ns + '.' + t] = types[t] })
    })
  }
  Types.prototype.resolve = function (spec) {
    var guard = 0
    while (spec && spec.type === 'ref' && guard++ < 20) {
      var target = this.index[spec.ref]
      if (!target) return { type: 'any' }
      // keep the usage-site flags (optional, nullable) on top of the referenced type
      spec = Object.assign({}, target, { optional: spec.optional, nullable: spec.nullable || target.nullable, name: spec.name })
    }
    return spec
  }
  Types.prototype.name = function (spec) {
    if (spec.type === 'ref') {
      var t = this.resolve(spec)
      return t.type === 'string' && t.enum ? 'string' : t.type === 'ref' ? spec.ref : t.type === 'any' && !this.index[spec.ref] ? spec.ref : spec.ref
    }
    if (spec.choices) return '[' + spec.choices.map(this.name, this).join('|') + ']'
    if (spec.type === 'string' && spec.enum) return 'string'
    return spec.type
  }
  // Returns null when `value` matches `spec`, else the Chromium error message.
  Types.prototype.check = function (spec, value, depth) {
    depth = depth || 0
    if (depth > 40) return null
    var s = this.resolve(spec)
    if (value === null && (s.nullable || spec.nullable)) return null
    if (s.choices) {
      for (var i = 0; i < s.choices.length; i++) if (this.check(s.choices[i], value, depth + 1) === null) return null
      return MSG.choice
    }
    switch (s.type) {
      case 'any':
        return null
      case 'integer':
        if (!isInt32(value)) return MSG.invalidType('integer', typeOf(value))
        return this.range(s, value)
      case 'number':
        if (typeof value !== 'number' || !isFinite(value)) return MSG.invalidType('number', typeOf(value))
        return this.range(s, value)
      case 'boolean':
        return typeof value === 'boolean' ? null : MSG.invalidType('boolean', typeOf(value))
      case 'string':
        if (typeof value !== 'string') return MSG.invalidType('string', typeOf(value))
        if (s.enum && s.enum.indexOf(value) < 0) return MSG.enumValue(s.enum)
        if (s.minLength !== undefined && value.length < s.minLength) return MSG.tooShort(s.minLength)
        if (s.maxLength !== undefined && value.length > s.maxLength) return MSG.tooLong(s.maxLength)
        return null
      case 'function':
        return typeof value === 'function' ? null : MSG.invalidType('function', typeOf(value))
      case 'binary':
        return isBinary(value) ? null : MSG.invalidType('binary', typeOf(value))
      case 'null':
        return value === null ? null : MSG.invalidType('null', typeOf(value))
      case 'array':
        if (!Array.isArray(value)) return MSG.invalidType('array', typeOf(value))
        if (s.minItems !== undefined && value.length < s.minItems) return MSG.tooFewItems(s.minItems)
        if (s.maxItems !== undefined && value.length > s.maxItems) return MSG.tooManyItems(s.maxItems)
        if (s.items) {
          for (var j = 0; j < value.length; j++) {
            var e = this.check(s.items, value[j], depth + 1)
            if (e) return MSG.index(j, e)
          }
        }
        return null
      case 'object':
        return this.checkObject(s, value, depth)
      default:
        return null
    }
  }
  Types.prototype.range = function (s, v) {
    if (s.minimum !== undefined && v < s.minimum) return MSG.tooSmall(s.minimum)
    if (s.maximum !== undefined && v > s.maximum) return MSG.tooLarge(s.maximum)
    return null
  }
  Types.prototype.checkObject = function (s, value, depth) {
    if (value === null || typeof value !== 'object' || Array.isArray(value)) return MSG.invalidType('object', typeOf(value))
    var props = s.properties
    if (!props && s.additionalProperties === undefined) return null // free form object
    props = props || {}
    var keys = Object.keys(value)
    for (var i = 0; i < keys.length; i++) {
      var k = keys[i]
      var v = value[k]
      if (Object.prototype.hasOwnProperty.call(props, k)) {
        if (v === undefined || (v === null && props[k].optional)) continue
        var e = this.check(props[k], v, depth + 1)
        if (e) return MSG.property(k, e)
      } else if (s.additionalProperties !== undefined) {
        if (s.additionalProperties !== true) {
          var e2 = this.check(s.additionalProperties, v, depth + 1)
          if (e2) return MSG.property(k, e2)
        }
      } else if (v !== undefined) {
        return MSG.unexpected(k)
      }
    }
    var names = Object.keys(props)
    for (var j = 0; j < names.length; j++) {
      var p = props[names[j]]
      if (!p.optional && (value[names[j]] === undefined || (value[names[j]] === null && !this.resolve(p).nullable && this.resolve(p).type !== 'any'))) return MSG.missing(names[j])
    }
    return null
  }

  // ---- argument matching (port of APISignature::ParseArguments) ----
  // Returns { values, callback } or throws a plain object { message } (the caller wraps it in the invocation error).
  function matchArguments(types, params, ra, promiseCapable, args) {
    var list = Array.prototype.slice.call(args)
    var callback
    if (ra) {
      var last = list[list.length - 1]
      if (typeof last === 'function') callback = list.pop()
      else if (list.length && (ra.optional || promiseCapable) && (last === undefined || (last === null && list.length > params.length))) list.pop()
    }
    var values = []
    var idx = 0
    for (var i = 0; i < params.length; i++) {
      var p = params[i]
      if (idx >= list.length) {
        if (p.optional) { values.push(null); continue }
        throw { message: MSG.noMatch }
      }
      var arg = list[idx]
      if (p.optional && (arg === undefined || arg === null)) { values.push(null); idx++; continue }
      var err = types.check(p, arg)
      if (!err) { values.push(arg); idx++ } else if (p.optional) values.push(null)
      else throw { message: MSG.parameter(p.name, err) }
    }
    if (idx < list.length) throw { message: MSG.noMatch }
    if (callback === undefined && ra && !ra.optional && !promiseCapable) throw { message: MSG.noMatch }
    return { values: values, callback: callback, args: list }
  }
  function signatureString(types, params, ra) {
    var parts = params.map(function (p) { return (p.optional ? 'optional ' : '') + types.name(p) + ' ' + p.name })
    if (ra) parts.push('optional function callback')
    return parts.join(', ')
  }

  // ---- url filters (events.UrlFilter), used by events that support filters ----
  function matchesUrlFilter(f, urlString) {
    var u
    try { u = new URL(urlString) } catch (e) { return false }
    var host = u.hostname
    var path = u.pathname
    var query = u.search.replace(/^\?/, '')
    var href = u.href
    var checks = {
      hostEquals: function (v) { return host === v },
      hostContains: function (v) { return host.indexOf(v) >= 0 },
      hostPrefix: function (v) { return host.indexOf(v) === 0 },
      hostSuffix: function (v) { return host.length >= v.length && host.lastIndexOf(v) === host.length - v.length },
      pathEquals: function (v) { return path === v },
      pathContains: function (v) { return path.indexOf(v) >= 0 },
      pathPrefix: function (v) { return path.indexOf(v) === 0 },
      pathSuffix: function (v) { return path.length >= v.length && path.lastIndexOf(v) === path.length - v.length },
      queryEquals: function (v) { return query === v },
      queryContains: function (v) { return query.indexOf(v) >= 0 },
      queryPrefix: function (v) { return query.indexOf(v) === 0 },
      querySuffix: function (v) { return query.length >= v.length && query.lastIndexOf(v) === query.length - v.length },
      urlContains: function (v) { return href.indexOf(v) >= 0 },
      urlEquals: function (v) { return href === v },
      urlMatches: function (v) { try { return new RegExp(v).test(href) } catch (e) { return false } },
      originAndPathMatches: function (v) { try { return new RegExp(v).test(u.origin + path) } catch (e) { return false } },
      urlPrefix: function (v) { return href.indexOf(v) === 0 },
      urlSuffix: function (v) { return href.length >= v.length && href.lastIndexOf(v) === href.length - v.length },
      schemes: function (v) { return v.indexOf(u.protocol.replace(':', '')) >= 0 },
      ports: function (v) {
        var port = Number(u.port || ({ 'http:': 80, 'https:': 443, 'ftp:': 21 })[u.protocol] || 0)
        return v.some(function (r) { return Array.isArray(r) ? port >= r[0] && port <= r[1] : port === r })
      }
    }
    return Object.keys(f).every(function (k) { return !checks[k] || checks[k](f[k]) })
  }

  // ---- the binder ----
  function bindApis(config, bridge, target) {
    var schema = config.schema || root.__signetApiSchema
    if (!schema) throw new Error('api-schema.json is missing from the extension config')
    var manifest = config.manifest || {}
    var ctxInfo = config.context || {}
    var kind = ctxInfo.kind || 'page'
    var manifestVersion = Number(manifest.manifest_version) || 2
    var platform = config.platform || detectPlatform()
    var types = new Types(schema)
    var argStyle = config.argStyle === 'full' ? 'full' : 'legacy'
    var reportListeners = config.reportListeners !== undefined ? !!config.reportListeners : argStyle === 'full'
    var implemented = config.implemented ? new Set(config.implemented) : null
    var status = config.status || {}
    var plan = config.plan || {}

    // Feature context this page belongs to (see _api_features.json).
    var featureContext = ({ content: 'content_script', user_script: 'user_script', web_page: 'web_page' })[kind] ||
      (ctxInfo.type === 'offscreen' ? 'offscreen_extension' : ctxInfo.type === 'sandbox' ? 'unprivileged_extension' : 'privileged_extension')

    // Permissions that count as granted. Without an explicit list (current host) optional permissions count too.
    var granted = new Set()
    function setPermissions(list) {
      granted = new Set(list.map(String))
    }
    if (config.permissions && config.permissions.permissions) setPermissions(config.permissions.permissions)
    else setPermissions([].concat(manifest.permissions || [], manifest.optional_permissions || []))

    // ---- availability ----
    var nsAvail = {}
    var specName = new Map()
    Object.keys(schema.namespaces).forEach(function (n) { specName.set(schema.namespaces[n], n) })
    // A permission name only counts when Chrome knows it for this manifest version and platform (permission features).
    function permissionValid(name) {
      var entry = schema.permissions && schema.permissions[name]
      if (entry === undefined) return !schema.permissions
      if (entry === true) return true
      return entry.some(function (a) {
        return (!a.mv || (manifestVersion >= a.mv[0] && manifestVersion <= a.mv[1])) && (!a.platforms || a.platforms.indexOf(platform) >= 0)
      })
    }
    function depOk(dep) {
      var i = dep.indexOf(':')
      var kindOfDep = dep.slice(0, i)
      var name = dep.slice(i + 1)
      if (kindOfDep === 'permission') return granted.has(name) && permissionValid(name)
      if (kindOfDep === 'manifest') return manifest[name] !== undefined
      if (kindOfDep === 'api') return namespaceAvailable(name)
      return false
    }
    // Features for web pages are limited to URL patterns (the Web Store, externally_connectable): <all_urls> or the page URL.
    function matchesPage(patterns) {
      if (patterns.indexOf('<all_urls>') >= 0) return true
      var url = ctxInfo.url
      if (!url) return false
      return patterns.some(function (p) {
        var re = new RegExp('^' + p.replace(/[.+?^${}()|[\]\\]/g, '\\$&').replace(/\*/g, '.*') + '$')
        return re.test(url)
      })
    }
    function altOk(alt, parentAlts, nsName) {
      if (alt.contexts && alt.contexts.indexOf('all') < 0 && alt.contexts.indexOf(featureContext) < 0) return false
      if (alt.matches && featureContext === 'web_page' && !matchesPage(alt.matches)) return false
      if (alt.mv && (manifestVersion < alt.mv[0] || manifestVersion > alt.mv[1])) return false
      if (alt.platforms && alt.platforms.indexOf(platform) < 0) return false
      if (alt.noServiceWorker && kind === 'worker' && manifestVersion >= 3) return false // an MV2 background is a page
      if (alt.unpacked && config.unpacked === false) return false
      if (alt.developerMode && config.developerMode === false) return false
      // Delegated availability checks (userScripts needs developer mode, management for web pages...) are answered by the host.
      if (alt.delegated && (config.delegated ? config.delegated[nsName] !== true : featureContext === 'web_page')) return false
      if (alt.deps && !alt.deps.every(depOk)) return false
      if (!alt.contexts && parentAlts) {
        // A member with a feature of its own (`"dependencies": []`) takes the contexts of the namespace but not its permission.
        var inherit = alt.noParent ? parentAlts.map(function (a) { return Object.assign({}, a, { deps: undefined }) }) : parentAlts
        if (!inherit.some(function (a) { return altOk(a, undefined, nsName) })) return false
      }
      return true
    }
    function anyAlt(alts, parentAlts, nsName) {
      return !!alts && alts.some(function (a) { return altOk(a, parentAlts, nsName) })
    }
    // A namespace is available when its own feature is, or when one of the members that have their own feature is
    // (that is how `chrome.runtime` and `chrome.storage` exist in content scripts).
    function memberTables(spec) {
      return [spec.functions, spec.events, spec.properties]
    }
    function namespaceAvailable(name) {
      if (nsAvail[name] !== undefined) return nsAvail[name]
      nsAvail[name] = false // cycle guard
      var spec = schema.namespaces[name]
      var ok = false
      // An 'absent' namespace is not defined at all (chrome.devtools: Signet has no DevTools UI to host it).
      if (spec && !spec.internal && !(status[name] && status[name].status === 'absent')) {
        ok = anyAlt(spec.availability, undefined, name)
        if (!ok) {
          ok = memberTables(spec).some(function (table) {
            return Object.keys(table || {}).some(function (m) {
              var alts = memberAlts(table[m])
              return alts && alts.some(function (a) { return (a.contexts || a.noParent) && altOk(a, a.noParent ? spec.availability : undefined, name) })
            })
          })
        }
      }
      nsAvail[name] = ok
      return ok
    }
    function memberAlts(m) {
      var s = m.overloads ? m.overloads[0] : m
      return s.availability
    }
    function memberAvailable(spec, m) {
      var alts = memberAlts(m)
      if (!alts) return anyAlt(spec.availability, undefined, specName.get(spec))
      return anyAlt(alts, spec.availability, specName.get(spec))
    }

    // ---- events ----
    var events = {} // path -> ChromeEvent
    var listenerCounter = 0
    var hostEventHooks = []
    function ChromeEvent(path, spec) {
      define(this, '__path', path, false)
      define(this, '__spec', spec, false)
      define(this, '__listeners', [], false)
    }
    ChromeEvent.prototype.addListener = function (callback) {
      var spec = this.__spec
      var extraSpecs = (spec.extraParameters || [])
      var filterSpec = spec.filters && spec.filters.length ? {
        name: 'filters', optional: true, type: 'object',
        properties: spec.filters.reduce(function (o, f) { o[f.name] = Object.assign({}, f, { optional: true }); return o }, {})
      } : null
      var params = [{ name: 'callback', type: 'function' }].concat(extraSpecs).concat(filterSpec ? [filterSpec] : [])
      var matched
      try {
        matched = matchArguments(types, params, null, false, arguments)
      } catch (e) {
        throw new TypeError(MSG.invocation(this.__path + '.addListener', signatureString(types, params, null), e.message))
      }
      var fn = matched.values[0]
      var rest = matched.values.slice(1)
      var filter = filterSpec ? rest.pop() : null
      var entry = { fn: fn, filter: filter, extra: rest.length ? rest : null, id: ++listenerCounter }
      if (this.__listeners.some(function (l) { return l.fn === fn })) return
      this.__listeners.push(entry)
      if (reportListeners) {
        var msg = { event: this.__path, listenerId: entry.id }
        if (filter) msg.filter = filter
        if (entry.extra) { msg.filter = entry.extra[0]; if (entry.extra[1]) msg.extraInfoSpec = entry.extra[1] }
        bridge.call('__listen', [msg])
      }
      notifyChange(this)
    }
    ChromeEvent.prototype.removeListener = function (callback) {
      if (typeof callback !== 'function') throw new TypeError(MSG.invocation(this.__path + '.removeListener', 'function callback', MSG.noMatch))
      for (var i = 0; i < this.__listeners.length; i++) {
        if (this.__listeners[i].fn === callback) {
          var entry = this.__listeners.splice(i, 1)[0]
          if (reportListeners) bridge.call('__unlisten', [{ event: this.__path, listenerId: entry.id }])
          notifyChange(this)
          return
        }
      }
    }
    ChromeEvent.prototype.hasListener = function (callback) {
      if (typeof callback !== 'function') throw new TypeError(MSG.invocation(this.__path + '.hasListener', 'function callback', MSG.noMatch))
      return this.__listeners.some(function (l) { return l.fn === callback })
    }
    ChromeEvent.prototype.hasListeners = function () {
      return this.__listeners.length > 0
    }
    // Rules (declarative events): addRules / getRules / removeRules go to the host.
    function RulesEvent(path, spec) { ChromeEvent.call(this, path, spec) }
    RulesEvent.prototype = Object.create(ChromeEvent.prototype)
    RulesEvent.prototype.constructor = RulesEvent
    ;['addRules', 'getRules', 'removeRules'].forEach(function (name) {
      RulesEvent.prototype[name] = function () {
        var path = this.__path + '.' + name
        var params = name === 'addRules' ? [{ name: 'rules', type: 'array', items: { type: 'object' } }]
          : [{ name: 'ruleIdentifiers', type: 'array', items: { type: 'string' }, optional: true }]
        var ra = { parameters: [], optional: true }
        return invoke(path, { parameters: params, returns_async: ra, availability: null }, arguments, { stubCheck: path })
      }
    })
    function notifyChange(event) {
      var hook = registry.events[event.__path]
      if (hook && hook.onListenerChange) hook.onListenerChange(event, event.__listeners.slice(), makeContext())
    }
    function eventFor(path, spec) {
      var e = events[path]
      if (!e) {
        var rules = spec.options && spec.options.supportsRules
        e = events[path] = rules ? new RulesEvent(path, spec) : new ChromeEvent(path, spec)
      }
      return e
    }
    // Dispatches a host event to the listeners of this context. Returns the listeners' return values.
    function dispatch(event, args) {
      var results = []
      var list = event.__listeners.slice()
      var details = args[0]
      for (var i = 0; i < list.length; i++) {
        var l = list[i]
        if (l.filter && l.filter.url && details && typeof details.url === 'string' && !l.filter.url.some(function (f) { return matchesUrlFilter(f, details.url) })) continue
        try {
          results.push(l.fn.apply(undefined, args))
        } catch (e) {
          console.error('Error in event handler:', e)
        }
      }
      return results
    }
    bridge.subscribe(function (name, args) {
      var hook = registry.hostEvents[name]
      var event = events[name]
      var cx = makeContext()
      if (hook && hook(args, event, cx) === true) return
      var matchers = registry.hostEventMatchers || []
      for (var mi = 0; mi < matchers.length; mi++) {
        var mm = matchers[mi].re.exec(name)
        if (mm && matchers[mi].fn(mm, args, cx) === true) return
      }
      var evHook = registry.events[name]
      if (evHook && evHook.onDispatch && evHook.onDispatch(args, event, cx) === true) return
      if (event) dispatch(event, args)
      for (var i = 0; i < hostEventHooks.length; i++) hostEventHooks[i](name, args)
    })

    // ---- calls ----
    // runtime.lastError: set only while a callback runs; an unchecked one is logged like Chrome does.
    var lastError = { value: undefined, checked: false }
    function withLastError(message, callback, name) {
      lastError.value = { message: message }
      lastError.checked = false
      try {
        callback()
      } finally {
        var unchecked = !lastError.checked
        lastError.value = undefined
        if (unchecked) console.error('Unchecked runtime.lastError: ' + message + (name ? ' (' + name + ')' : ''))
      }
    }
    function readLastError() {
      lastError.checked = true
      return lastError.value
    }

    // api-status: the longest namespace prefix with a status entry, then a member override, else the namespace status.
    function statusOf(path) {
      var parts = path.split('.')
      for (var n = parts.length - 1; n >= 1; n--) {
        var entry = status[parts.slice(0, n).join('.')]
        if (!entry) continue
        var rest = parts.slice(n)
        for (var k = rest.length; k >= 1; k--) {
          var m = entry.members && entry.members[rest.slice(0, k).join('.')]
          if (m) return m.status
        }
        return entry.status
      }
      return undefined
    }
    function isStub(path) {
      var c = registry.functions[path]
      if (c && (c.local || c.sync)) return false
      if (implemented) return !implemented.has(path)
      return statusOf(path) === 'stub'
    }

    // Calls the host (or a local implementation) and settles through the callback or a promise.
    function invoke(path, fnSpec, args, opts) {
      opts = opts || {}
      var sigs = fnSpec.overloads || [fnSpec]
      var custom = registry.functions[path] || {}
      var list = Array.prototype.slice.call(args)
      if (custom.massage) list = custom.massage(list, makeContext())
      var matched, sig, lastErr
      for (var s = 0; s < sigs.length; s++) {
        try {
          sig = sigs[s]
          matched = matchArguments(types, sig.parameters, sig.returns_async, sig.promises !== false && (manifestVersion >= 3 || config.promisesInMv2 !== false), list)
          break
        } catch (e) {
          lastErr = e
          matched = null
        }
      }
      if (!matched) {
        var show = sigs[0]
        throw new TypeError(MSG.invocation(path, signatureString(types, show.parameters, show.returns_async), (lastErr && lastErr.message) || MSG.noMatch))
      }
      var values = matched.values
      var callback = matched.callback
      var hasAsync = !!sig.returns_async
      if (custom.before) values = custom.before(values, makeContext())
      if (custom.sync) return custom.sync(values, makeContext())
      var cx = makeContext()
      var outcome
      if (custom.local) {
        try {
          outcome = Promise.resolve(custom.local(values, cx)).then(function (v) { return { ok: true, value: v } }, function (e) { return { ok: false, error: (e && e.message) || String(e) } })
        } catch (e2) {
          outcome = Promise.resolve({ ok: false, error: (e2 && e2.message) || String(e2) })
        }
      } else if (isStub(opts.stubCheck || path)) {
        outcome = Promise.resolve({ ok: false, error: MSG.notSupported(opts.stubCheck || path) })
      } else {
        var sent = argStyle === 'full' ? values : custom.legacy ? custom.legacy(values, matched.args) : custom.before ? trimTrailing(values) : legacyArgs(matched.args)
        outcome = bridge.call(path, sent)
      }
      if (custom.after) outcome = outcome.then(function (r) { return r.ok ? { ok: true, value: custom.after(r.value, values, cx) } : r })
      if (!hasAsync) {
        outcome.then(function (r) { if (!r.ok) console.error('chrome.' + path + ': ' + r.error) })
        return undefined
      }
      var arity = sig.returns_async.parameters.length
      if (callback) {
        outcome.then(function (r) {
          if (r.ok) {
            if (arity === 0) callback()
            else callback(clone(r.value))
          } else withLastError(r.error, function () { callback() }, path)
        })
        return undefined
      }
      return outcome.then(function (r) {
        if (!r.ok) throw new Error(r.error)
        return arity === 0 ? undefined : clone(r.value)
      })
    }
    function trimTrailing(values) {
      var out = values.slice()
      while (out.length && (out[out.length - 1] === null || out[out.length - 1] === undefined)) out.pop()
      return out
    }
    function legacyArgs(list) {
      var out = list.slice()
      while (out.length && out[out.length - 1] === undefined) out.pop()
      return out
    }

    function makeFunction(path, fnSpec, memberName) {
      var custom = registry.functions[path] || {}
      var fn
      if (custom.raw) fn = custom.raw(makeContext(), fnSpec)
      else fn = function () { return invoke(path, fnSpec, arguments) }
      try { Object.defineProperty(fn, 'name', { value: memberName, configurable: true }) } catch (e) { /* ignore */ }
      return fn
    }

    // ---- namespace objects ----
    function makeContext() {
      return {
        id: config.id, manifest: manifest, config: config, bridge: bridge, kind: kind, context: ctxInfo, types: types,
        manifestVersion: manifestVersion, platform: platform, define: define, clone: clone, MSG: MSG, schema: schema,
        event: function (path) { return events[path] },
        invoke: invoke, withLastError: withLastError, dispatch: dispatch, readLastError: readLastError,
        onHostEvent: function (fn) { hostEventHooks.push(fn) },
        granted: function (p) { return granted.has(p) },
        hasListeners: function (path) { return !!events[path] && events[path].hasListeners() },
        resync: function () { syncNamespaces() },
        setPermissions: function (list) { setPermissions(list); nsAvail = {}; syncNamespaces() },
        listeners: function (path) { return events[path] ? events[path].__listeners.slice() : [] },
        // The event object of `path` ('runtime.onMessage'), created on demand even when its namespace was never read.
        ensureEvent: function (path) {
          var i = path.lastIndexOf('.')
          var spec = schema.namespaces[path.slice(0, i)]
          var ev = spec && spec.events && spec.events[path.slice(i + 1)]
          return ev ? eventFor(path, ev) : undefined
        },
        // A free standing event (Port.onMessage...): same API, never registered with the host.
        newEvent: function (path) { return new ChromeEvent(path, { parameters: [] }) },
        memberAvailable: function (ns, table, name) {
          var spec = schema.namespaces[ns]
          return !!spec && !!(spec[table] || {})[name] && memberAvailable(spec, spec[table][name])
        }
      }
    }

    function buildType(obj, path, typeSpec, instanceArgs) {
      var fns = typeSpec.functions || {}
      Object.keys(fns).forEach(function (f) { define(obj, f, makeFunction(path + '.' + f, fns[f], f)) })
      var evs = typeSpec.events || {}
      Object.keys(evs).forEach(function (e) { define(obj, e, eventFor(path + '.' + e, evs[e])) })
      return obj
    }
    function buildProperty(path, name, spec) {
      if (spec.type === 'ref' && spec.value !== undefined && Array.isArray(spec.value)) {
        var t = types.index[spec.ref]
        var inst = {}
        if (t) buildType(inst, path, t, spec.value)
        Object.keys(spec.properties || {}).forEach(function (k) { if ('value' in spec.properties[k]) define(inst, k, clone(spec.properties[k].value)) })
        var cs = registry.chromeSetting
        if (spec.ref === 'types.ChromeSetting' && cs) cs(inst, path, spec, makeContext())
        return inst
      }
      if (spec.properties && spec.type !== 'ref' && !Array.isArray(spec.value)) {
        var nested = {}
        Object.keys(spec.properties).forEach(function (k) {
          var child = buildProperty(path + '.' + k, k, spec.properties[k])
          if (child !== undefined) define(nested, k, child)
        })
        return nested
      }
      if ('value' in spec) return clone(spec.value)
      return undefined
    }
    function buildNamespace(name) {
      var spec = schema.namespaces[name]
      var obj = {}
      var fns = spec.functions || {}
      Object.keys(fns).forEach(function (f) {
        if (!memberAvailable(spec, fns[f])) return
        define(obj, f, makeFunction(name + '.' + f, fns[f], f))
      })
      var evs = spec.events || {}
      Object.keys(evs).forEach(function (e) {
        if (!memberAvailable(spec, evs[e])) return
        define(obj, e, eventFor(name + '.' + e, evs[e]))
      })
      var props = spec.properties || {}
      Object.keys(props).forEach(function (p) {
        if (!memberAvailable(spec, props[p])) return
        var v = buildProperty(name + '.' + p, p, props[p])
        if (v !== undefined) define(obj, p, v)
      })
      // Enums: every named string type with values becomes a constants object (OnInstalledReason.INSTALL === 'install').
      var tys = spec.types || {}
      Object.keys(tys).forEach(function (t) {
        var ty = tys[t]
        if (ty.type === 'string' && ty.enum && ty.enum.length) {
          var consts = {}
          ty.enum.forEach(function (v) { if (v !== '') consts[enumKey(v)] = v })
          define(obj, t, Object.freeze(consts))
        }
      })
      var custom = registry.namespaces[name]
      if (custom && custom.install) custom.install(obj, makeContext())
      return obj
    }

    // chrome.<a>.<b> lazy accessors; containers (chrome.system) exist only while some child does.
    var chrome = {}
    var cache = {}
    function containerFor(parts, create) {
      var cur = chrome
      for (var i = 0; i < parts.length - 1; i++) {
        var key = parts[i]
        var d = Object.getOwnPropertyDescriptor(cur, key)
        if (!d) {
          if (!create) return null
          define(cur, key, {})
        }
        cur = cur[key]
      }
      return cur
    }
    var generation = 0
    function namespaceGetter(name) {
      return function () {
        var c = cache[name]
        if (!c || c.gen !== generation) c = cache[name] = { gen: generation, obj: buildNamespace(name) }
        return c.obj
      }
    }
    function syncNamespaces() {
      generation++
      Object.keys(schema.namespaces).forEach(function (name) {
        var parts = name.split('.')
        var last = parts[parts.length - 1]
        if (namespaceAvailable(name)) {
          Object.defineProperty(containerFor(parts, true), last, { enumerable: true, configurable: true, get: namespaceGetter(name) })
        } else {
          var holder = containerFor(parts, false)
          if (holder && Object.getOwnPropertyDescriptor(holder, last)) delete holder[last]
        }
        delete cache[name]
      })
    }
    syncNamespaces()

    // The host tells when optional permissions are granted or revoked (permissions.onAdded / onRemoved).
    hostEventHooks.push(function (name, args) {
      if (name !== 'permissions.onAdded' && name !== 'permissions.onRemoved') return
      var set = new Set(granted)
      ;((args[0] && args[0].permissions) || []).forEach(function (p) { if (name === 'permissions.onAdded') set.add(p); else set.delete(p) })
      granted = set
      nsAvail = {}
      syncNamespaces()
    })

    // Custom bindings that must listen to the host from the start (ports, message replies), even if their namespace is never read.
    ;(registry.initHooks || []).forEach(function (hook) { hook(makeContext()) })

    if (config.browserAlias !== false) target.browser = chrome
    target.chrome = chrome

    // Tell the host this context exists (messaging targets, getContexts): same protocol as extension-apis-install.js.
    if (config.legacyHostProtocol !== false) {
      bridge.call('runtime.__openContext', [{ contentScript: kind === 'content', tabId: ctxInfo.tabId, frameId: ctxInfo.frameId || 0 }])
    }

    var present = Object.keys(schema.namespaces).filter(namespaceAvailable)
    var stubbed = []
    present.forEach(function (name) {
      var spec = schema.namespaces[name]
      Object.keys(spec.functions || {}).forEach(function (f) {
        if (memberAvailable(spec, spec.functions[f]) && isStub(name + '.' + f)) stubbed.push(name + '.' + f)
      })
    })
    return { namespaces: present, mode: 'binder', stubbed: stubbed, fixedEvents: [] }
  }

  function detectPlatform() {
    try {
      if (typeof process !== 'undefined' && process.platform) return ({ darwin: 'mac', win32: 'win' })[process.platform] || 'linux'
    } catch (e) { /* ignore */ }
    try {
      var p = (root.navigator && (root.navigator.userAgentData && root.navigator.userAgentData.platform || root.navigator.platform)) || ''
      if (/mac/i.test(p)) return 'mac'
      if (/win/i.test(p)) return 'win'
    } catch (e2) { /* ignore */ }
    return 'linux'
  }

  registry.bindApis = bindApis
  registry.enumKey = enumKey
  registry.Types = Types
  registry.matchArguments = matchArguments
  registry.signatureString = signatureString
  registry.matchesUrlFilter = matchesUrlFilter
  root.__signetBindApis = bindApis
  if (typeof module !== 'undefined' && module.exports) module.exports = registry
})(typeof globalThis !== 'undefined' ? globalThis : this)
