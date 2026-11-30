// Page side of pageCapture (loaded after api-os-bindings.js). The host answers `saveAsMHTML` with the MHTML text of the
// snapshot; Chrome hands out a Blob, so the binder wraps it here. chrome.debugger needs no custom binding: it is generic.
(function (root) {
  'use strict'
  var registry = root.__signetApiBinder
  if (!registry) return
  registry.functions['pageCapture.saveAsMHTML'] = {
    after: function (value) {
      return new Blob([typeof value === 'string' ? value : ''], { type: 'multipart/related' })
    }
  }
})(typeof globalThis !== 'undefined' ? globalThis : this)
