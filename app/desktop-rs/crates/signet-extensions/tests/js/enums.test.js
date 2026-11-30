'use strict'
// Real enums and constants come from the schema, not from hand written tables.
const test = require('node:test')
const assert = require('node:assert')
const { bind, SCHEMA } = require('./helpers.js')

test('enumKey turns values into Chromium constant names', () => {
  const { binder } = bind()
  assert.strictEqual(binder.enumKey('chrome_update'), 'CHROME_UPDATE')
  assert.strictEqual(binder.enumKey('modifyHeaders'), 'MODIFY_HEADERS')
  assert.strictEqual(binder.enumKey('main_frame'), 'MAIN_FRAME')
  assert.strictEqual(binder.enumKey('xmlhttprequest'), 'XMLHTTPREQUEST')
  assert.strictEqual(binder.enumKey('TRUSTED_CONTEXTS'), 'TRUSTED_CONTEXTS')
  assert.strictEqual(binder.enumKey('device-bound'), 'DEVICE_BOUND')
})

test('runtime enums are not empty any more', () => {
  const { chrome } = bind()
  assert.strictEqual(chrome.runtime.OnInstalledReason.INSTALL, 'install')
  assert.strictEqual(chrome.runtime.OnInstalledReason.UPDATE, 'update')
  assert.strictEqual(chrome.runtime.OnInstalledReason.CHROME_UPDATE, 'chrome_update')
  assert.strictEqual(chrome.runtime.OnInstalledReason.SHARED_MODULE_UPDATE, 'shared_module_update')
  assert.strictEqual(chrome.runtime.ContextType.OFFSCREEN_DOCUMENT, 'OFFSCREEN_DOCUMENT')
  assert.strictEqual(chrome.runtime.ContextType.TAB, 'TAB')
  assert.strictEqual(chrome.runtime.PlatformOs.MAC, 'mac')
  assert.strictEqual(chrome.runtime.PlatformArch.ARM64, 'arm64')
  assert.strictEqual(chrome.runtime.PlatformArch.X86_64, 'x86-64')
  assert.strictEqual(chrome.runtime.RequestUpdateCheckStatus.NO_UPDATE, 'no_update')
  assert.strictEqual(chrome.runtime.OnLoadedReason.INSTALL, 'install')
})

test('tabs, windows and the others have their enums', () => {
  const { chrome } = bind({ permissions: ['contextMenus', 'notifications', 'scripting', 'offscreen', 'declarativeNetRequest', 'downloads'] })
  assert.deepStrictEqual(Object.assign({}, chrome.tabs.TabStatus), { UNLOADED: 'unloaded', LOADING: 'loading', COMPLETE: 'complete' })
  assert.strictEqual(chrome.tabs.ZoomSettingsMode.AUTOMATIC, 'automatic')
  assert.strictEqual(chrome.windows.WindowType.POPUP, 'popup')
  assert.strictEqual(chrome.windows.WindowState.FULLSCREEN, 'fullscreen')
  assert.strictEqual(chrome.contextMenus.ContextType.PAGE_ACTION, 'page_action')
  assert.strictEqual(chrome.contextMenus.ItemType.CHECKBOX, 'checkbox')
  assert.strictEqual(chrome.notifications.TemplateType.BASIC, 'basic')
  assert.strictEqual(chrome.scripting.ExecutionWorld.MAIN, 'MAIN')
  assert.strictEqual(chrome.scripting.StyleOrigin.USER, 'USER')
  assert.ok(chrome.offscreen.Reason.AUDIO_PLAYBACK)
  assert.strictEqual(chrome.declarativeNetRequest.RuleActionType.MODIFY_HEADERS, 'modifyHeaders')
  assert.strictEqual(chrome.declarativeNetRequest.ResourceType.XMLHTTPREQUEST, 'xmlhttprequest')
  assert.strictEqual(chrome.downloads.State.IN_PROGRESS, 'in_progress')
})

test('constants come with their values', () => {
  const { chrome } = bind({ permissions: ['storage', 'declarativeNetRequest'] })
  assert.strictEqual(chrome.tabs.TAB_ID_NONE, -1)
  assert.strictEqual(chrome.windows.WINDOW_ID_CURRENT, -2)
  assert.strictEqual(chrome.windows.WINDOW_ID_NONE, -1)
  assert.strictEqual(chrome.storage.sync.QUOTA_BYTES, 102400)
  assert.strictEqual(chrome.storage.sync.QUOTA_BYTES_PER_ITEM, 8192)
  assert.strictEqual(chrome.storage.sync.MAX_ITEMS, 512)
  assert.strictEqual(chrome.storage.local.QUOTA_BYTES, 10485760)
  assert.strictEqual(chrome.declarativeNetRequest.MAX_NUMBER_OF_DYNAMIC_RULES, 30000)
  assert.strictEqual(chrome.declarativeNetRequest.DYNAMIC_RULESET_ID, '_dynamic')
})

test('enum objects are frozen constants', () => {
  const { chrome } = bind()
  assert.ok(Object.isFrozen(chrome.runtime.OnInstalledReason))
})

test('every named string enum of an available namespace is non empty', () => {
  const perms = Object.keys(SCHEMA.permissions)
  const { chrome } = bind({ permissions: perms, action: {}, browser_action: {}, page_action: {}, omnibox: {}, devtools_page: 'x.html' })
  let count = 0
  for (const [ns, spec] of Object.entries(SCHEMA.namespaces)) {
    if (spec.internal) continue
    const parts = ns.split('.')
    let obj = chrome
    for (const p of parts) obj = obj && obj[p]
    if (!obj) continue
    for (const [name, t] of Object.entries(spec.types)) {
      if (t.type === 'string' && t.enum && t.enum.length) {
        assert.ok(obj[name] && Object.keys(obj[name]).length > 0, `${ns}.${name} should have constants`)
        count++
      }
    }
  }
  assert.ok(count > 50, 'checked ' + count)
})
