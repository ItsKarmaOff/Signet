// Page side of the OS APIs (loaded after api-custom-bindings.js): chrome.tts.speak keeps the `onEvent` callback here, and
// chrome.publicSuffix answers synchronously from the list generated into public-suffix.js (the same list the host reads,
// see src/api/public_suffix.rs). Chromium has the same split: tts_custom_bindings.js and a synchronous native handler.
(function (root) {
  'use strict'
  var registry = root.__signetApiBinder
  if (!registry) return
  var fns = registry.functions

  // ---- tts ----
  var handlers = {}
  var nextSrcId = 1
  var listening = false
  // `speak(text, { onEvent })`: the function stays here, the host gets a `srcId` and sends it back on every event.
  fns['tts.speak'] = {
    before: function (values, cx) {
      var options = values[1]
      if (!options || typeof options.onEvent !== 'function') return values
      if (!listening) {
        listening = true
        cx.ensureEvent('tts.onEvent').addListener(function (event) {
          var handler = handlers[event.srcId]
          if (!handler) return
          if (event.isFinalEvent) delete handlers[event.srcId]
          handler(event)
        })
      }
      var id = nextSrcId++
      handlers[id] = options.onEvent
      var copy = {}
      Object.keys(options).forEach(function (k) { if (k !== 'onEvent') copy[k] = options[k] })
      copy.srcId = id
      var out = values.slice()
      out[1] = copy
      return out
    }
  }

  // ---- publicSuffix ----
  var table = null
  function load() {
    if (table) return table
    var text = root.__signetPublicSuffixRules
    if (typeof text !== 'string') throw new Error('The public suffix list is not available.')
    table = { rules: Object.create(null), wild: Object.create(null), except: Object.create(null) }
    text.split('\n').forEach(function (line) {
      if (!line) return
      if (line.charAt(0) === '!') table.except[line.slice(1)] = true
      else if (line.slice(0, 2) === '*.') table.wild[line.slice(2)] = true
      else table.rules[line] = true
    })
    return table
  }

  // A host in canonical form (lowercase, punycode) or an IP address; null when it is not a host name.
  function parseHost(input) {
    var s = String(input === undefined || input === null ? '' : input).trim().replace(/\.$/, '')
    if (!s) return null
    var wrapped = s.indexOf(':') >= 0 && s.charAt(0) !== '[' ? '[' + s + ']' : s
    var host
    try { host = new URL('http://' + wrapped + '/').hostname } catch (e) { return null }
    if (!host) return null
    if (host.charAt(0) === '[') return { ip: host.slice(1, -1) }
    if (/^\d+\.\d+\.\d+\.\d+$/.test(host)) return { ip: host }
    return { domain: host }
  }

  // Index of the first label of the public suffix, and whether the list knows it.
  function suffixStart(labels) {
    var t = load()
    for (var i = 0; i < labels.length; i++) {
      var candidate = labels.slice(i).join('.')
      if (t.except[candidate]) return { start: i + 1, known: true }
      var parent = labels.slice(i + 1).join('.')
      if (t.rules[candidate] || (i + 1 < labels.length && t.wild[parent])) return { start: i, known: true }
    }
    return { start: labels.length - 1, known: false }
  }

  function decodePunycode(input) {
    var out = []
    var n = 128, bias = 72, i = 0
    var basic = input.lastIndexOf('-')
    for (var j = 0; j < Math.max(basic, 0); j++) out.push(input.charCodeAt(j))
    for (var idx = basic > 0 ? basic + 1 : 0; idx < input.length;) {
      var old = i
      for (var w = 1, k = 36; ; k += 36) {
        var c = input.charCodeAt(idx++)
        var digit = c - 48 < 10 ? c - 22 : c - 65 < 26 ? c - 65 : c - 97 < 26 ? c - 97 : 36
        if (digit >= 36) return input
        i += digit * w
        var t = k <= bias ? 1 : k >= bias + 26 ? 26 : k - bias
        if (digit < t) break
        w *= 36 - t
      }
      var len = out.length + 1
      var delta = old === 0 ? Math.floor((i - old) / 700) : (i - old) >> 1
      delta += Math.floor(delta / len)
      var kk = 0
      while (delta > 455) { delta = Math.floor(delta / 35); kk += 36 }
      bias = kk + Math.floor(36 * delta / (delta + 38))
      n += Math.floor(i / len)
      i %= len
      out.splice(i++, 0, n)
    }
    return String.fromCodePoint.apply(null, out)
  }
  function toDisplay(domain) {
    return domain.split('.').map(function (l) { return l.slice(0, 4) === 'xn--' ? decodePunycode(l.slice(4)) : l }).join('.')
  }

  fns['publicSuffix.isKnownSuffix'] = {
    sync: function (v) {
      var h = parseHost(v[0])
      if (!h || !h.domain) return false
      var labels = h.domain.split('.')
      var s = suffixStart(labels)
      return s.known && s.start === 0
    }
  }
  fns['publicSuffix.getKnownSuffix'] = {
    sync: function (v) {
      var h = parseHost(v[0])
      if (!h || !h.domain) return null
      var labels = h.domain.split('.')
      var s = suffixStart(labels)
      return s.known ? labels.slice(s.start).join('.') : null
    }
  }
  fns['publicSuffix.getDomain'] = {
    sync: function (v) {
      var o = v[1] || {}
      var h = parseHost(v[0])
      if (!h) return null
      if (h.ip !== undefined) return o.allowIPAddress ? h.ip : null
      var labels = h.domain.split('.')
      var s = suffixStart(labels)
      if (!s.known && !o.allowUnknownSuffix) return null
      var out
      if (s.start > 0) out = labels.slice(s.start - 1).join('.')
      else if (o.allowPlainSuffix) out = h.domain
      else return null
      return o.encoding === 'display' ? toDisplay(out) : out
    }
  }
})(typeof globalThis !== 'undefined' ? globalThis : this)
