// Watches the CSS selectors of declarativeContent rules in a page and reports the ones that match a displayed element.
// Runs in the extension's isolated world (see `api/declarative_content.rs`). It is a function that takes the selectors.
function (initial) {
  'use strict'
  var g = globalThis
  var state = g.__signetDcObserver
  if (state) {
    state.set(initial)
    return
  }
  state = g.__signetDcObserver = { selectors: [], last: null, timer: 0, first: true }
  var call = function (args) {
    try {
      g.__signetCrx.call('declarativeContent.__css', args)
    } catch (e) {
      /* the bridge is not there: nothing to report to */
    }
  }
  // Frames of another origin than the top frame are not watched (Chrome compares with the main frame's origin).
  var watchable = function () {
    try {
      return window.top === window || window.top.location.origin === location.origin
    } catch (e) {
      return false
    }
  }
  // "Displayed": the element has a box, or is display: contents (no box of its own).
  var shown = function (el) {
    try {
      return el.getClientRects().length > 0 || getComputedStyle(el).display === 'contents'
    } catch (e) {
      return false
    }
  }
  var scan = function () {
    state.timer = 0
    if (!watchable()) return
    var hit = []
    for (var i = 0; i < state.selectors.length; i++) {
      var sel = state.selectors[i]
      try {
        var list = document.querySelectorAll(sel)
        for (var j = 0; j < list.length; j++) {
          if (shown(list[j])) {
            hit.push(sel)
            break
          }
        }
      } catch (e) {
        /* a selector the engine rejects never matches */
      }
    }
    var key = JSON.stringify(hit)
    if (key === state.last) return
    state.last = key
    var first = state.first
    state.first = false
    call([hit, location.origin, first])
  }
  var schedule = function () {
    if (!state.timer) state.timer = setTimeout(scan, 50)
  }
  state.set = function (selectors) {
    state.selectors = Array.isArray(selectors) ? selectors : []
    state.last = null
    schedule()
  }
  try {
    new MutationObserver(schedule).observe(document, { subtree: true, childList: true, attributes: true })
  } catch (e) {
    /* no document yet */
  }
  document.addEventListener('DOMContentLoaded', schedule)
  addEventListener('load', schedule)
  try {
    g.__signetCrx.subscribe(function (name, args) {
      if (name === 'declarativeContent.__watch') state.set(args && args[0])
    })
  } catch (e) {
    /* events are not available */
  }
  state.set(initial)
}
