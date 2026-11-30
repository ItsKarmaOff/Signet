// Custom bindings for api-binder.js. Each section is named after the Chromium custom binding it mirrors
// (extensions/renderer/resources/*_custom_bindings.js, messaging_utils.js, chrome_setting.js...) and exists only where Chromium
// has one too. Everything else comes from the schema.
//
// Registration points (see api-binder.js): registry.functions[path], registry.events[path], registry.namespaces[ns],
// registry.hostEvents[name], registry.hostEventMatchers, registry.initHooks, registry.chromeSetting.
(function (root) {
  'use strict'
  var registry = root.__signetApiBinder
  if (!registry) throw new Error('api-binder.js must be loaded before api-custom-bindings.js')
  var MSG = registry.MSG
  var fns = registry.functions

  function define(obj, key, value, enumerable) {
    Object.defineProperty(obj, key, { value: value, enumerable: enumerable !== false, configurable: true, writable: true })
  }
  function lastErrorProperty(obj, cx) {
    Object.defineProperty(obj, 'lastError', { enumerable: true, configurable: true, get: cx.readLastError })
  }

  // ---- runtime (runtime_custom_bindings.js, messaging.js, messaging_utils.js) ----
  function isSendOptions(v) {
    if (v === null || typeof v !== 'object' || Array.isArray(v)) return false
    var keys = Object.keys(v)
    return keys.length > 0 && keys.every(function (k) { return k === 'includeTlsChannelId' })
  }
  // sendMessage([extensionId], message, [options], [callback]) -> [extensionId|null, message, options|null, callback?]
  fns['runtime.sendMessage'] = {
    massage: function (list) {
      var args = list.slice()
      var callback
      if (typeof args[args.length - 1] === 'function') callback = args.pop()
      var id = null
      var message
      var options = null
      if (args.length === 1) message = args[0]
      else if (args.length === 2) {
        if (typeof args[0] === 'string' && !isSendOptions(args[1])) { id = args[0]; message = args[1] } else { message = args[0]; options = args[1] }
      } else if (args.length === 3) { id = args[0]; message = args[1]; options = args[2] } else return list
      var out = [id, message, options]
      if (callback) out.push(callback)
      return out
    },
    // The current host guesses the optional leading id from the shape of the arguments.
    legacy: function (values) {
      var out = values[0] !== null ? [values[0], values[1]] : [values[1]]
      if (values[2] !== null) out.push(values[2])
      return out
    }
  }

  // Ports: messages sent right after connect() are queued until the host answers with the port id.
  var ports = {}
  function newPort(cx, name, sender, id) {
    var state = { id: id === undefined ? null : id, queue: [], closed: false }
    var port = {}
    define(port, 'name', name)
    if (sender) define(port, 'sender', sender)
    var onMessage = cx.newEvent('runtime.Port.onMessage')
    var onDisconnect = cx.newEvent('runtime.Port.onDisconnect')
    define(port, 'onMessage', onMessage)
    define(port, 'onDisconnect', onDisconnect)
    define(port, 'postMessage', function (message) {
      if (arguments.length === 0) throw new TypeError(MSG.invocation('runtime.Port.postMessage', 'any message', MSG.noMatch))
      if (state.closed) throw new Error('Attempting to use a disconnected port object')
      if (state.id === null) state.queue.push(message)
      else cx.bridge.call('runtime.__portPost', [state.id, message])
    })
    define(port, 'disconnect', function () {
      if (state.closed) return
      state.closed = true
      if (state.id !== null) {
        delete ports[state.id]
        cx.bridge.call('runtime.__portClose', [state.id])
      }
    })
    var entry = { port: port, state: state, onMessage: onMessage, onDisconnect: onDisconnect }
    if (state.id !== null) ports[state.id] = entry
    return entry
  }
  // The host answers connect() with the port id, or with the reason it failed (the port then disconnects with lastError).
  function attach(cx, entry, answer, label) {
    answer.then(function (r) {
      if (!r.ok) {
        entry.state.closed = true
        cx.withLastError(r.error, function () { cx.dispatch(entry.onDisconnect, [entry.port]) }, label)
        return
      }
      entry.state.id = r.value
      ports[r.value] = entry
      entry.state.queue.splice(0).forEach(function (m) { cx.bridge.call('runtime.__portPost', [r.value, m]) })
      if (entry.state.closed) {
        delete ports[r.value]
        cx.bridge.call('runtime.__portClose', [r.value])
      }
    })
  }
  fns['runtime.connect'] = {
    raw: function (cx, spec) {
      return function () {
        var a = Array.prototype.slice.call(arguments)
        var target = null
        var info = null
        if (a.length === 2) { target = a[0]; info = a[1] } else if (a.length === 1) { if (typeof a[0] === 'string') target = a[0]; else info = a[0] } else if (a.length > 2) a = null
        try {
          if (!a) throw { message: MSG.noMatch }
          registry.matchArguments(cx.types, spec.parameters, null, false, [target, info])
        } catch (e) {
          throw new TypeError(MSG.invocation('runtime.connect', registry.signatureString(cx.types, spec.parameters, null), e.message))
        }
        var entry = newPort(cx, (info && info.name) || '', undefined)
        attach(cx, entry, cx.bridge.call('runtime.connect', [target || cx.id, { name: (info && info.name) || '' }]), 'runtime.connect')
        return entry.port
      }
    }
  }
  // connectNative(application): same port, the peer is a native messaging host process.
  fns['runtime.connectNative'] = {
    raw: function (cx, spec) {
      return function (application) {
        try {
          if (arguments.length !== 1) throw { message: MSG.noMatch }
          registry.matchArguments(cx.types, spec.parameters, null, false, [application])
        } catch (e) {
          throw new TypeError(MSG.invocation('runtime.connectNative', registry.signatureString(cx.types, spec.parameters, null), e.message))
        }
        var entry = newPort(cx, String(application), undefined)
        attach(cx, entry, cx.bridge.call('runtime.connectNative', [application]), 'runtime.connectNative')
        return entry.port
      }
    }
  }
  fns['runtime.getBackgroundPage'] = {
    local: function (values, cx) {
      // MV3 Chrome has no background page. In MV2 the background sees its own window; the other pages cannot get at it
      // (CEF has no window shared between browsers), so they get null, which is what Chrome answers when there is none.
      if (cx.manifestVersion >= 3) throw new Error('You do not have a background page.')
      return cx.kind === 'worker' ? root : null
    }
  }
  // The version of the browser engine, as sent to the Web Store.
  fns['runtime.getVersion'] = { sync: function (v, cx) { return String(cx.config.browserVersion || '') } }
  fns['runtime.restart'] = { sync: function () { throw new Error('Function available only for ChromeOS kiosk mode.') } }
  fns['runtime.restartAfterDelay'] = fns['runtime.restart']
  fns['runtime.getManifest'] = { sync: function (v, cx) { return cx.clone(cx.manifest) } }
  fns['runtime.getURL'] = { sync: function (v, cx) { return 'chrome-extension://' + cx.id + '/' + String(v[0] || '').replace(/^\/+/, '') } }

  // identity.getRedirectURL(path): where a web auth flow ends. Runs in the page, the host does the same sum.
  fns['identity.getRedirectURL'] = { sync: function (v, cx) { return 'https://' + cx.id + '.chromiumapp.org/' + String(v[0] || '').replace(/^\/+/, '') } }

  registry.namespaces.runtime = {
    install: function (ns, cx) {
      define(ns, 'id', cx.id)
      lastErrorProperty(ns, cx)
    }
  }

  registry.initHooks.push(function (cx) {
    function reply(token, handled, hasListener, response) {
      cx.bridge.call('runtime.__reply', [token, { handled: handled, hasListener: hasListener, response: response }])
    }
    // The host delivers runtime.onMessage with [message, sender, token]; a listener answers through sendResponse, by
    // returning true (answer later) or by returning a promise.
    function messageHandler(eventName) { return function (args, event) {
      var onMessage = cx.ensureEvent(eventName)
      var message = args[0]
      var sender = args[1]
      var token = args[2]
      var list = (event || onMessage).__listeners.slice()
      if (!list.length) { reply(token, false, false, null); return true }
      var answered = false
      var async = false
      var sendResponse = function (response) {
        if (answered) return
        answered = true
        reply(token, true, true, response)
      }
      list.forEach(function (l) {
        try {
          var r = l.fn(message, sender, sendResponse)
          if (r === true) async = true
          else if (r && typeof r.then === 'function') {
            async = true
            r.then(sendResponse, function () { sendResponse(undefined) })
          }
        } catch (e) {
          console.error('Error in event handler:', e)
        }
      })
      if (!async && !answered) reply(token, false, true, null)
      return true
    } }
    registry.hostEvents['runtime.onMessage'] = messageHandler('runtime.onMessage')
    registry.hostEvents['runtime.onMessageExternal'] = messageHandler('runtime.onMessageExternal')
    registry.hostEvents['runtime.onUserScriptMessage'] = messageHandler('runtime.onUserScriptMessage')
    // runtime.onConnect and onConnectExternal: the port is accepted by the first context that has a listener.
    function connectHandler(eventName) { return function (args) {
      var onConnect = cx.ensureEvent(eventName)
      var info = args[0]
      if (!onConnect.hasListeners()) {
        cx.bridge.call('runtime.__decline', [info.portId])
        return true
      }
      var entry = newPort(cx, info.name, info.sender, info.portId)
      cx.bridge.call('runtime.__accept', [info.portId])
      cx.dispatch(onConnect, [entry.port])
      return true
    } }
    registry.hostEvents['runtime.onConnect'] = connectHandler('runtime.onConnect')
    registry.hostEvents['runtime.onConnectExternal'] = connectHandler('runtime.onConnectExternal')
    registry.hostEvents['runtime.onUserScriptConnect'] = connectHandler('runtime.onUserScriptConnect')
    registry.hostEventMatchers.push({
      re: /^port\.(onMessage|onDisconnect|accepted):(\d+)$/,
      fn: function (m, args, cxx) {
        var entry = ports[Number(m[2])]
        if (!entry) return true
        if (m[1] === 'onMessage') cxx.dispatch(entry.onMessage, [args[0], entry.port])
        else if (m[1] === 'onDisconnect') {
          delete ports[Number(m[2])]
          entry.state.closed = true
          // The host says why when nobody took the port ("Could not establish connection. Receiving end does not exist.").
          var why = args[0] && args[0].message
          if (why) cxx.withLastError(why, function () { cxx.dispatch(entry.onDisconnect, [entry.port]) }, 'runtime.connect')
          else cxx.dispatch(entry.onDisconnect, [entry.port])
        }
        return true
      }
    })
  })

  // ---- tabs.connect: a port to the content scripts of a tab (same port plumbing as runtime.connect) ----
  fns['tabs.connect'] = {
    raw: function (cx, spec) {
      return function () {
        var a = Array.prototype.slice.call(arguments)
        var tabId = a.length > 0 ? a[0] : null
        var info = a.length > 1 ? a[1] : null
        try {
          if (a.length < 1 || a.length > 2) throw { message: MSG.noMatch }
          registry.matchArguments(cx.types, spec.parameters, null, false, [tabId, info])
        } catch (e) {
          throw new TypeError(MSG.invocation('tabs.connect', registry.signatureString(cx.types, spec.parameters, null), e.message))
        }
        var entry = newPort(cx, (info && info.name) || '', undefined)
        cx.bridge.call('tabs.connect', [tabId, info || {}]).then(function (r) {
          if (!r.ok) {
            entry.state.closed = true
            cx.withLastError(r.error, function () { cx.dispatch(entry.onDisconnect, [entry.port]) }, 'tabs.connect')
            return
          }
          entry.state.id = r.value
          ports[r.value] = entry
          entry.state.queue.splice(0).forEach(function (m) { cx.bridge.call('runtime.__portPost', [r.value, m]) })
          if (entry.state.closed) {
            delete ports[r.value]
            cx.bridge.call('runtime.__portClose', [r.value])
          }
        })
        return entry.port
      }
    }
  }

  // ---- webRequest, webNavigation, downloads: events with filters, blocking answers and filename suggestions ----
  // extension-apis-net.js owns the host protocol of these three (`<ns>.__addListener`, blocking keys, `__suggest`); the binder
  // only hands it the namespace being built and the permissions it needs.
  var NET_PERMISSIONS = { webRequest: ['webRequest', 'webRequestBlocking'], webNavigation: ['webNavigation'], downloads: ['downloads'] }
  Object.keys(NET_PERMISSIONS).forEach(function (name) {
    registry.namespaces[name] = {
      install: function (ns, cx) {
        if (!root.__signetInstallNetApis || cx.kind === 'content') return
        root.__signetInstallNetApis({
          bridge: cx.bridge,
          plan: cx.config.plan,
          granted: NET_PERMISSIONS[name].filter(function (p) { return cx.granted(p) }),
          contentScript: false,
          installed: [],
          ns: function (n) { return n === name ? ns : {} },
          event: function (path) { return cx.ensureEvent(path) || cx.newEvent(path) }
        })
      }
    }
  })

  // ---- extension (extension_custom_bindings.js, MV2) ----
  // Views: a page can only see its own window (CEF gives no access to the windows of other documents), so getViews
  // lists the calling window when it matches the filter, and getBackgroundPage answers for the background itself.
  function ownViewType(cx) {
    if (cx.kind === 'worker') return 'BACKGROUND'
    var popup = cx.config.popupPath
    return popup && root.location && root.location.pathname.replace(/^\//, '') === popup ? 'POPUP' : 'TAB'
  }
  fns['extension.getURL'] = fns['runtime.getURL']
  fns['extension.getBackgroundPage'] = { sync: function (v, cx) { return cx.kind === 'worker' && cx.manifestVersion < 3 ? root : null } }
  fns['extension.getViews'] = {
    sync: function (v, cx) {
      if (cx.kind === 'content') return []
      var f = v[0] || {}
      if (f.type && String(f.type).toUpperCase() !== ownViewType(cx)) return []
      if (typeof f.windowId === 'number' && f.windowId !== -1 && ownViewType(cx) === 'BACKGROUND') return []
      return [root]
    }
  }
  fns['extension.getExtensionTabs'] = { sync: function (v, cx) { return cx.kind !== 'content' && ownViewType(cx) === 'TAB' ? [root] : [] } }
  fns['extension.sendRequest'] = { sync: function () { throw new Error('extension.sendRequest is deprecated. Please use runtime.sendMessage instead.') } }
  fns['extension.setUpdateUrlData'] = { local: function () { return undefined } }
  registry.namespaces.extension = {
    install: function (ns, cx) {
      if (cx.memberAvailable('extension', 'properties', 'lastError')) lastErrorProperty(ns, cx)
      if (cx.memberAvailable('extension', 'properties', 'inIncognitoContext')) define(ns, 'inIncognitoContext', false)
    }
  }

  // ---- i18n (i18n_custom_bindings.js) ----
  function i18nData(cx) {
    var data = cx.config.messages || {}
    return { messages: data.messages || {}, locale: String(data.locale || 'en').replace('_', '-') }
  }
  var RTL = /^(ar|fa|he|iw|ur|ps|sd|ug|yi|dv|ckb)(-|$)/i
  // The language of the browser interface; getAcceptLanguages and detectLanguage are answered by the host.
  fns['i18n.getUILanguage'] = { sync: function (v, cx) { return String(cx.config.uiLanguage || i18nData(cx).locale).replace('_', '-') } }
  fns['i18n.getMessage'] = {
    sync: function (v, cx) {
      var d = i18nData(cx)
      var name = String(v[0])
      var options = v[2]
      var rtl = RTL.test(d.locale)
      var predefined = {
        '@@extension_id': cx.id, '@@ui_locale': d.locale.replace('-', '_'), '@@bidi_dir': rtl ? 'rtl' : 'ltr',
        '@@bidi_reverse_dir': rtl ? 'ltr' : 'rtl', '@@bidi_start_edge': rtl ? 'right' : 'left', '@@bidi_end_edge': rtl ? 'left' : 'right'
      }
      var key = name.toLowerCase()
      var entry = Object.prototype.hasOwnProperty.call(predefined, key) ? { message: predefined[key] } : d.messages[key]
      if (!entry || typeof entry.message !== 'string') return ''
      var subs = v[1] === null || v[1] === undefined ? [] : [].concat(v[1])
      if (subs.length > 9) return undefined
      var placeholders = {}
      Object.keys(entry.placeholders || {}).forEach(function (k) { placeholders[k.toLowerCase()] = (entry.placeholders[k] || {}).content || '' })
      var out = entry.message.replace(/\$([A-Za-z0-9_@]+)\$|\$\$|\$([1-9])/g, function (all, n, digit) {
        if (n) {
          var c = placeholders[n.toLowerCase()]
          return c === undefined ? all : c.replace(/\$([1-9])/g, function (_a, dd) { return subs[Number(dd) - 1] === undefined ? '' : String(subs[Number(dd) - 1]) })
        }
        if (digit) return subs[Number(digit) - 1] === undefined ? '' : String(subs[Number(digit) - 1])
        return '$'
      })
      if (options && options.escapeLt) out = out.replace(/</g, '&lt;')
      return out
    }
  }

  // ---- context_menus_handlers.js: onclick, and the id is returned synchronously ----
  var menuClicks = {}
  var menuCounter = 0
  fns['contextMenus.create'] = {
    raw: function (cx, spec) {
      return function (props, callback) {
        var p = props !== null && typeof props === 'object' && !Array.isArray(props) ? Object.assign({}, props) : props
        var onclick
        if (p && typeof p === 'object') {
          if (p.id === undefined) p.id = 'signet-menu-' + Date.now().toString(36) + '-' + ++menuCounter
          onclick = p.onclick
          delete p.onclick
        }
        var args = Array.prototype.slice.call(arguments)
        args[0] = p
        var result = cx.invoke('contextMenus.create', spec, args)
        if (typeof onclick === 'function') {
          menuClicks[String(p.id)] = onclick
          var ev = cx.ensureEvent('contextMenus.onClicked')
          if (!menuClicks.__listening) {
            menuClicks.__listening = true
            ev.addListener(function (info, tab) {
              var fn = menuClicks[String(info.menuItemId)]
              if (fn) fn(info, tab)
            })
          }
        }
        if (result && typeof result.catch === 'function') result.catch(function (e) { console.error('Unchecked runtime.lastError:', e.message) })
        return p && p.id
      }
    }
  }

  // ---- set_icon.js: ImageData cannot cross the bridge, it is turned into plain arrays ----
  function plainImage(img) {
    return { width: img.width, height: img.height, data: Array.from(img.data) }
  }
  function serializeIconArgs(values) {
    var details = values[0]
    var data = details && details.imageData
    if (!data || typeof data !== 'object') return values
    var imageData = 'width' in data && 'data' in data ? plainImage(data) : Object.keys(data).reduce(function (o, k) { o[k] = plainImage(data[k]); return o }, {})
    var out = Object.assign({}, details, { imageData: imageData })
    return [out].concat(values.slice(1))
  }
  ;['action', 'browserAction', 'pageAction'].forEach(function (ns) {
    fns[ns + '.setIcon'] = { before: serializeIconArgs }
  })

  // ---- omnibox_custom_bindings.js: onInputChanged gets a `suggest` callback bound to the request the host numbered ----
  registry.events['omnibox.onInputChanged'] = {
    onDispatch: function (args, event, cx) {
      if (!event) return true
      var text = args[0]
      var requestId = args[1]
      event.__listeners.slice().forEach(function (l) {
        try {
          l.fn(text, function (results) { cx.bridge.call('omnibox.sendSuggestions', [requestId, Array.isArray(results) ? results : []]) })
        } catch (e) {
          console.error('Error in event handler:', e)
        }
      })
      return true
    }
  }

  // ---- storage_custom_bindings.js: storage.session is hidden from content scripts unless the extension opens it up ----
  registry.namespaces.storage = {
    install: function (ns, cx) {
      if (cx.kind === 'content' && !cx.config.storageSessionAccess) delete ns.session
    }
  }

  // ---- chrome_setting.js: set() validates the value against the setting's own schema ----
  registry.chromeSetting = function (inst, path, spec, cx) {
    var valueSpec = spec.value && spec.value[1]
    var set = inst.set
    if (!valueSpec || typeof set !== 'function') return
    var top = path.split('.')[0]
    var resolved = valueSpec.$ref ? { type: 'ref', ref: valueSpec.$ref.indexOf('.') >= 0 ? valueSpec.$ref : top + '.' + valueSpec.$ref } : valueSpec
    define(inst, 'set', function (details) {
      if (details && typeof details === 'object' && details.value !== undefined) {
        var err = cx.types.check(resolved, details.value)
        if (err) throw new TypeError(MSG.invocation(path + '.set', 'object details, optional function callback', MSG.parameter('details', MSG.property('value', err))))
      }
      return set.apply(this, arguments)
    })
  }

  // ---- dom_custom_bindings: closed shadow roots need an isolated world, so only open ones are reachable for now ----
  fns['dom.openOrClosedShadowRoot'] = { sync: function (v) { return v[0] && (v[0].openOrClosedShadowRoot || v[0].shadowRoot) || null } }

  // ---- web_request.js: onAuthRequired answers asynchronously through the host (proxy 407 and server 401) ----
  registry.events['webRequest.onAuthRequired'] = {
    onListenerChange: function (event, listeners, cx) {
      var plan = cx.config.plan || {}
      cx.bridge.call(plan.authListenersMethod || 'webRequest.authListeners', [listeners.length])
    },
    onDispatch: function (args, event, cx) {
      var plan = cx.config.plan || {}
      if (!event || !event.__listeners.length) return true
      var key = args[0]
      var details = args[1]
      var listeners = event.__listeners.slice()
      var sent = false
      var remaining = listeners.length
      var last = {}
      var isDecision = function (r) { return !!r && typeof r === 'object' && (r.cancel === true || !!r.authCredentials) }
      var send = function (response) {
        if (sent) return
        sent = true
        cx.bridge.call(plan.authResponseMethod || 'webRequest.authResponse', [key, response || {}])
      }
      var answer = function (response) {
        if (sent) return
        if (isDecision(response) && response.authCredentials) return send(response)
        if (isDecision(response)) last = response
        if (--remaining <= 0) send(last)
      }
      listeners.forEach(function (l) {
        var called = false
        var once = function (r) { if (called) return; called = true; answer(r) }
        try {
          var returned = l.fn(details, once)
          var usesCallback = l.fn.length >= 2
          if (returned && typeof returned === 'object') {
            Promise.resolve(returned).then(
              function (r) { if (usesCallback) { if (isDecision(r)) once(r) } else once(r) },
              function () { if (!usesCallback) once({}) }
            )
          } else if (!usesCallback) once({})
        } catch (e) {
          console.error('Error in event handler:', e)
          once({})
        }
      })
      return true
    }
  }
})(typeof globalThis !== 'undefined' ? globalThis : this)
