# signet-extensions

Chrome extensions for Signet GPUI: manifest, install (Web Store CRX, unpacked), the `chrome.*` APIs Signet implements itself
(port of `app/desktop/src/main/features/extensions/**`), and the page-side JavaScript that builds the `chrome` object in
extension contexts. **No CEF call inside this crate**: the app drives an `ExtensionHost` (events in, decisions out).

```sh
cd app/desktop-rs
CARGO_TARGET_DIR=target-extensions CARGO_BUILD_JOBS=4 cargo test -p signet-extensions
```

(about 470 unit tests, Node based tests of the page scripts that are skipped when `node` is missing. No network: CRX fixtures
are checked in, `tests/fixtures/make_fixtures.py` rebuilds them with openssl.)

## 1. Research: Chrome extensions in CEF 156

Sources: the CEF 156.0.15 headers (`.cache/cef/156.0.15/.../include`), the `cef` crate 156.3 sources, CEF's architecture
page and issue #3048 (extensions in the Alloy runtime).

What the headers and the crate say:

- **There is no extension API in CEF 156.** The headers have no `CefExtension`, `CefExtensionHandler` or
  `CefRequestContext::LoadExtension` (removed with the Alloy bootstrap around M127/M128), and `cef` 156.3 has no binding
  for them. Only `IDC_MANAGE_EXTENSIONS`-style command ids (Chrome UI) and `chrome://` resources remain.
- **Two runtime styles per browser** (`internal/cef_types_runtime.h`), both running on the Chrome bootstrap since M125:
  - *Chrome style* is the Chrome UI layer (`Browser`, `TabStripModel`, toolbar, `chrome://extensions`, Web Store install
    bubble, real extension system: service workers, content scripts, `chrome.*`). cefclient lists extension loading as a
    Chrome style feature.
  - *Alloy style* is the content layer: no Chrome UI, no extension system. Issue #3048 and the CEF maintainers: Alloy only
    keeps the few extension pieces the PDF viewer needs and will get no more extension APIs.
- **Embedding rules** (same header, `internal/cef_types_mac.h`): "Alloy style will always be used if windowless rendering is
  enabled or if `parent_view` is provided". A Views window of Alloy style hosts only Alloy browser views; a Chrome style
  window hosts at most **one** Chrome style browser view (plus any number of Alloy ones). A Chrome style browser cannot be a
  child view inside a foreign native window (GPUI).

What this means for Signet (one GPUI window, many tabs as native child views):

| Feature | Chrome style | Alloy style child view (what Signet uses) |
| --- | --- | --- |
| `--load-extension`, `--disable-extensions-except` | Chromium's own switches: expected to work (not verified here, see below) | no extension system, ignored |
| Web Store "Add to Chrome", `chrome://extensions` | yes, with Chrome UI | no |
| Toolbar action popups, shortcuts, context menu items | Chrome toolbar only; not our GPUI toolbar | we draw them |
| Content scripts, `chrome.*`, service workers | yes, for tabs of that Chrome `Browser` | **none** |
| Many tabs inside one GPUI window | no (one Chrome browser view per window, no foreign parent) | yes |

To verify before relying on the "expected" cell: run cefclient/cefsimple with `--use-chrome-runtime --load-extension=<dir>`
and open `chrome://extensions`. It cannot help Signet's layout anyway (see the decision).

### Decision

Chromium's real extension system cannot serve Signet tabs. The Electron app had the same shape: its extension APIs came from
`electron-chrome-extensions` and Signet's own APIs (`apis/*`) covered the gaps. With CEF the library layer disappears, so
**Signet owns the whole extension runtime** and Chromium only provides what it provides to any embedder:

| Delegated to Chromium (CEF Alloy) | Reimplemented by Signet (this crate + signet-web) |
| --- | --- |
| Rendering, V8, network stack, cookies, storage per origin | Manifest parsing and validation (`manifest`) |
| Custom scheme plumbing (`CefRegisterSchemeHandlerFactory`) | `chrome-extension://<id>/` served from the extension folder, `web_accessible_resources` checks (web layer, with `manifest`, `urlmatch`) |
| `ExecuteJavaScript` in any frame, `CefRenderProcessHandler::OnContextCreated` | Content script matching and wrapping (`contentscripts`), injection by the web layer |
| Request hooks (`CefResourceRequestHandler`) | declarativeNetRequest engine (`dnr*`), webRequest auth (`auth`) |
| `SetPreference("proxy" / "webrtc.ip_handling_policy")` | `chrome.proxy`, `chrome.privacy` models (`settings`, `proxyconfig`) |
| Hidden Alloy browser for the background | Background as a generated page that loads the service worker script (web layer), lifecycle and event wake-up (`router`) |
| (nothing) | CRX download/verify/unzip, install layout, updates, id computation (`crx`, `id`, `registry`, `unpacked`) |
| (nothing) | `chrome.storage`, messaging and ports, alarms, permissions, commands, context menus, notifications, action state, tabs mapping, offscreen, contexts (all modules below) |
| (nothing) | The page side: `chrome` object, safety net for missing APIs, Web Store install bridge (`assets/*.js`) |

How Signet's APIs reach extension contexts: every extension page, background page and content script gets
`ExtensionHost::page_script(...)` evaluated first (before any page script). It sets the config, loads `bridge.js` (a promise
based request/response over `window.__signetPost` / `window.__signetDispatch`) and builds `chrome`/`browser`. Calls go to
`ExtensionHost::call`, events come back through `Effect`s.

Known limitations of this strategy (Electron had them partly, others are new):

- The background is a **page, not a service worker**: no `install`/`fetch` events, no `self.registration`, no 30 s idle stop
  (it stays alive; the wake logic only matters if the web layer stops it). `importScripts` and module workers must be
  emulated by the generated background page (`<script>` tags, `type=module` honoured).
- Content scripts run in a **real isolated world** (CDP, see section 9 "Isolation"); the old function scope emulation is gone.
  `world: "MAIN"` runs in the page without `chrome`.
- Strict page CSP does not block injection (the browser process executes the script), but extensions that inject `<script>`
  elements see the CSP.
- Not provided (placeholders that report "not supported in Signet", from `assets/api-catalog.json`): `sidePanel`,
  `tabCapture`, `identity` flows, `nativeMessaging`, `declarativeContent`. `tabs` and `windows` cover query/get and delegate
  `create/update/remove/reload` to the browser (`Effect::Browser`, section 9).
  The next batches in order of value: `nativeMessaging`, `declarativeContent`, `sidePanel`, `identity`, `tabCapture`
- Web Store: the `chrome.webstorePrivate` method names and result strings were written from memory of the Electron library;
  verify them against the live store (`assets/webstore.js`).

## 2. Module map

| Rust module | Port of (`app/desktop/src`) | Tests |
| --- | --- | --- |
| `common` | `main/features/extensions/apis/types.ts`, `core/atomic.ts` | via users |
| `urlmatch` | `apis/urlmatch.ts`, `patternCovers` of `apis/permissions.ts`, `compilePattern` of `main/web/network.ts` | 5 |
| `permissions` | `apis/permissions.ts` and the install dialog lines of `extensions.ts` | 15 |
| `commands` | `shared/extension-commands.ts`, `apis/commands.ts` | 21 |
| `catalog` + `assets/api-catalog.json` | `shared/extension-api-catalog.ts` (JSON generated from the TS); only the old installer reads it now | 8 |
| `api` | new: the dispatcher, one module per namespace (section 9) | 14 + `tests/js_host_gate.rs` |
| `shared` | `shared/extension-apis.ts` | 5 |
| `scripting` | new (`chrome.scripting`: executeScript, insertCSS/removeCSS, registered content scripts; per frame permission checks; the injection JS reports results on `signet-crx-script`) | 10 + Node test |
| `userscripts` | new (`chrome.userScripts`: register/update/unregister/getScripts, worlds, execute; `USER_SCRIPT` world is a function scope without `chrome`, `csp` and `messaging` are stored only) | 4 |
| `reload` | `unpacked-reload.ts`, `action-relay.ts` | 14 |
| `unpacked` | `unpacked.ts` (folders, `notify` watcher, state for Settings) | 7 |
| `dnr_match` | `apis/dnr-match.ts` | 33 |
| `dnr` | `apis/dnr.ts`, `apis/lifecycle.ts` | 9 |
| `dnr_engine` | `apis/dnr-engine.ts` | 23 |
| `schedule` | `apis/schedule.ts`, `apis/alarms.ts` | 12 |
| `proxyconfig`, `settings` | `apis/proxyconfig.ts`, `proxy.ts`, `privacy.ts`, `settings.ts` | 8 + 9 |
| `contextmenus` | `apis/contextmenus.ts` | 15 |
| `contexts` | `apis/contexts.ts`, `stubs.ts`, `offscreen.ts` | 6 |
| `auth` | `apis/auth.ts` | 9 |
| `action` | `apis/action.ts` (+ badge text/title/popup model, new) | 9 |
| `notifications` | `apis/notifications.ts` | 9 |
| `navigation` | `apis/navigation.ts` | 7 |
| `tabs` | `apis/tabs.ts`, `TabInfo::to_chrome_tab` (new) | 12 |
| `router` | `apis/router.ts` (permission check, event wake/queue/backoff) | 12 |
| `assets` + `assets/*.js` | `preload/extension-apis.ts`, `extension-apis-install.ts` (rewritten, see below), `webstore.js` (new) | 1 + `tests/js_smoke.rs` |
| `manifest` | new (MV2/MV3 parsing and validation) | 9 |
| `id` | new (extension ids: public key, path) | 4 |
| `crx` | new (Web Store URLs, CRX2/CRX3 verify, unzip, install, updates) | 14 |
| `registry` | new (installed list, enabled, pinned/toolbar helpers, Settings list) | 7 |
| `storage` | new (`chrome.storage` areas, quotas, events) | 7 |
| `contentscripts` | new (matching, globs, JS/CSS to inject) | 6 |
| `messaging` | new (`sendMessage`, `tabs.sendMessage`, ports) | 10 |
| `host` | `extensions.ts` (+ `apis/index.ts`): the facade | 19 |
| `webrequest` | new (`chrome.webRequest`: listeners, filters, details, blocking merge, quota) | 9 |
| `webnavigation` | new (`chrome.webNavigation`: frames, `UrlFilter`, events, `getFrame`, `getAllFrames`) | 6 |
| `downloads` | new (`chrome.downloads`: items, `search`, calls, events, `onDeterminingFilename`) | 10 |
| `host/web.rs` | new (`impl ExtensionHost` for the three APIs: `web_request_stage`, `nav_event`, `download_created`...) | 7 |
| `host/data_calls` | new: registration, permission checks and event delivery of the data namespaces below | 6 |
| `datacommon` | new: Chrome style argument errors | 2 |
| `cookies` | new: `chrome.cookies` (matching, `set` rules, `Cookie` shape, jar diff for `onChanged`) | 8 |
| `browsing_data` | new: `chrome.browsingData` (options, data types, `settings()`, removal plan) | 8 |
| `content_settings` | new: `chrome.contentSettings` (value sets, patterns, precedence, scopes, persistence) | 6 |
| `history` | new: `chrome.history` and `chrome.topSites` over Signet's per URL history | 7 |
| `bookmarks` | new: `chrome.bookmarks` (Chrome shaped tree over the active space, diff for outside edits) | 9 |
| `sessions` | new: `chrome.sessions` and `chrome.search` | 4 |
| `reading_list` | new: `chrome.readingList` (own list in `extension-reading-list.json`) | 2 |
| `data_exec` | new: runs history, topSites, bookmarks, sessions and search calls over the app's `AppData` | 6 |

Data APIs (cookies, browsingData, contentSettings, history, bookmarks, topSites, sessions, search, readingList). Calls that
need the browser's data leave the host as `Effect::Browser { op: BrowserOp::Data { method, args } }` (same method name); the app answers synchronously through
`data_exec::exec` or, for cookies and browsing data (CEF is asynchronous), later through `browser_done`. Events come
back through `ExtensionHost::data_events`. Known gaps: no `partitionKey` (CEF cookies have none), `cookies.onChanged` is
derived from a 2 s diff of the jar plus the changes made through the API, `history.getVisits` reports only the last visit
(Signet keeps no visit list), `sessions.restore` reopens only the newest closed tab and `getDevices` is empty, bookmarks
cover the active space only and have no dates, `contentSettings` rules are stored and exposed through
`ExtensionHost::content_setting` but are not enforced by CEF yet, `browsingData` does not remove passwords, form data
or plugin data and clears web storage only for origins known from history or named by the call.

Not ported one to one: `extension-apis-install.test.ts` (262 lines) tested the Electron specific "frozen chrome" dance; the
new installer is covered by `tests/js_smoke.rs` (Node, real Rust generated config). `electron-chrome-extensions` behaviour
(tabs/windows/action buttons/context menu UI) is replaced by the new modules above.

### Page side (`assets/`)

| File | Role |
| --- | --- |
| `bridge.js` | Promise request/response helper over `window.__signetPost` / `window.__signetDispatch`; subscription for pushed events. |
| `extension-apis-install.js` | `installApis(config, bridge, target)`: builds `chrome`/`browser` from `config.implemented`, hand written members (runtime messaging, ports, i18n, contextMenus `onclick`, `action.setIcon` imageData, `onAuthRequired`, settings, DNR enums) and the catalog safety net. Testable in Node. |
| `extension-apis.js` | Entry point: context check (`chrome-extension://`, not sandboxed), install, report `__installed`. Content scripts get a private object in `window.__signetContent[id]`. |
| `api-binder.js`, `api-custom-bindings.js`, `api-schema.json`, `api-status.json` | The schema driven alternative to `extension-apis-install.js`, behind a flag (section 7). |
| `webstore.js` | `chrome.webstorePrivate` for Web Store pages. |
| `api-catalog.json` | The API catalog (also read by Rust). |

Each file starts with a comment stating the bridge assumption.

## 3. The API (`host::ExtensionHost`)

```rust
let mut host = ExtensionHost::new(HostConfig::new(data_dir)); // data_dir = <config>/Signet GPUI
let effects = host.startup(unpacked_paths, pinned, order);    // settings.unpackedExtensions / pinnedExtensions / extensionOrder
```

Everything returns `Vec<Effect>`; the app carries them out. Main groups:

- **Calls**: `call(Call { id, extension_id, context, method, args }, &dyn TabHost)` -> `Effect::Reply`. Never on the UI thread
  (`TabHost` may block). Web pages of the Web Store use `webstore_call(call_id, page_url, method, args)` instead.
- **Install**: `install_from_store(&dyn Fetcher, id)` (blocking), `install_crx_bytes`, `update_all`, `remove_extension`,
  `set_enabled`, `describe_install(&Manifest)` (lines for the dialog), `install_decision`, `store_install_done`.
- **Unpacked**: `add_unpacked`, `reload_unpacked`, `remove_unpacked`, watcher through `tick()` (`Effect::ReloadExtension`).
- **Toolbar / Settings**: `infos()` (`ExtensionInfo`, same JSON as Electron), `toolbar()`, `with_button()`, `set_pinned`,
  `reorder`, `popup_url`, `action_clicked`, `button_state`, `action_counts`, `menu_items`, `button_menu_items`, `menu_clicked`.
- **Shortcuts**: `command_bindings()` (rebuild the menu on `Effect::CommandsChanged`), `run_command`.
- **Engine events in**: `worker_running/stopped`, `wake_result`, `context_opened/closed`, `tab_created/tab_gone`,
  `frame_navigated`, `navigated_in_page`, `load_failed`, `permission_answer`, `offscreen_loaded/failed/page_closed`,
  `browser_done`, `notification_clicked/action/closed`, `proxy_auth_challenge`.
- **Request hooks**: `before_request(&RequestDetails)` -> `Pass | Cancel | Redirect(url)`; `host.dnr.send_headers` /
  `received_headers` for header changes; `Effect::NetworkHooks(events)` says which hooks to wire.
- **Content scripts**: `injections(&Frame, Option<RunAt>)` -> CSS and JS strings per extension.
- **Page scripts**: `page_script(ext_id, kind, context_id, tab_id, frame_id)`; `assets::webstore_script()`.
- **Time**: `tick()` about every 250 ms (alarms, retries, DNR rebuild/counts, watchers, persistence), `next_wakeup()`, `flush()` at quit.
- **Effects**: `Reply`, `Router(DeliverRunning | StartWorker | DeliverToWorker)`, `ToContext`, `LoadExtension`,
  `UnloadExtension`, `ReloadExtension`, `PermissionPrompt`, `InstallPrompt`, `InstallFromStore`, `Notification`,
  `ApplySetting`, `SetActionIcon`, `ActionChanged`, `ActionStates`, `ActionCounts`, `NetworkHooks`, `CommandsChanged`, `OffscreenOpen/Close`,
  `Browser`, `OpenOptions`, `RunAction`, `ExtensionsChanged`, `Unpacked/Pinned/OrderChanged`, `ProxyAuth`, `OpenUrl`, `Log`.

Persistence (same names as Electron, in the data folder): `extension-permissions.json`, `extension-alarms.json`,
`extension-settings.json`, `extension-dnr.json`, `extension-context-menus.json`, plus new `Extensions/<id>/<version>_0/`,
`extensions-state.json` and `Extension Storage/<id>/{local,sync}.json`. Pinned extensions, their order and the unpacked
folders stay in `state.json` settings (signet-core); the host returns the new lists as effects.

## 4. What signet-web must do

1. **Bridge**: expose `window.__signetPost(channel, json)` (page to app) and call `window.__signetDispatch(channel, json)` in
   the page (app to page) for extension contexts and Web Store pages. Channels: `signet-crx` (call), `signet-crx-reply`,
   `signet-crx-event`, `signet-crx-ctx`. The app maps `signet-crx` messages to `Call`s, **deriving `extension_id` and `context`
   from the sender** (the scheme/host of the frame), never from the message. Reject frames that are not
   `chrome-extension://` (sandboxed pages included) and send Web Store frames to `webstore_call`.
2. **`chrome-extension://` scheme**: register it standard + secure + CORS + fetch enabled, one origin per host (the id). Serve
   files from `Effect::LoadExtension.dir` (path traversal checks with `urlmatch::extension_file_path`). Requests from web pages
   only to `Manifest::web_accessible_resources`. Serve `_generated_background_page.html` for MV3 workers
   (`BackgroundEntry::ServiceWorker { path, module }` -> `<script src=path [type=module]>`), MV2 `Page`/`Scripts` likewise.
3. **Background**: for each `LoadExtension` with a background, open a hidden Alloy browser (windowless, 1x1, no throttling)
   on that page, run `page_script(.., "worker", ..)` first, report `worker_running/stopped`. Honour `StartWorker`
   (`wake_result`). Same for `OffscreenOpen` (a second hidden browser, `offscreen_loaded`).
4. **Extension pages** (popup, options, tabs on `chrome-extension://`): run `page_script(.., "page", ..)` before page scripts
   (render process `OnContextCreated` or `LoadStart`). Popups open under the button using `popup_url`.
5. **Content scripts**: on each frame at `document_start` / `end` / `idle` call `injections`, execute `css` then `js` with
   `ExecuteJavaScript`, preceded by `page_script(.., "content", ..)` once per frame. Run it for subframes (`all_frames`).
6. **Network**: wire `before_request` (and header hooks when `NetworkHooks` asks) in `CefResourceRequestHandler`; map CEF
   resource types to the names of `dnr_match::dnr_type`; call `tab_gone` on browser close. Provide the proxy 407 challenge to
   `proxy_auth_challenge`.
7. **Settings**: `ApplySetting` `proxy.settings` -> `CefRequestContext::SetPreference("proxy", EngineProxy::to_cef_preference())`;
   `privacy.network.webRTCIPHandlingPolicy` -> `webrtc.ip_handling_policy`.
8. **Web Store**: inject `assets::webstore_script()` into the main frame of `crx::is_store_url` pages; hide the "switch browser"
   banners with CSS. Implement `crx::Fetcher` (HTTP GET following redirects) and run `install_from_store` on a worker thread.
9. **Navigation events**: report `frame_navigated`, `navigated_in_page`, `load_failed` with frame ids as `webNavigation` names them.

## 5. What the app must do

- Create the host after `signet-core` has loaded settings; `startup(settings.unpacked, pinned, order)`; keep calling `tick()`.
- Implement `tabs::TabHost` over the browser model: tab ids are CEF browser ids (as `cef_browser.h` says, usable as `tabId`).
- Carry out effects: dialogs (`PermissionPrompt`, `InstallPrompt`, built with `permissions::PermissionLine` keys and the
  existing `dialog.extension.*` translations), notifications (`Notification`; macOS actions only), the toolbar (buttons from
  `toolbar()`, badge from `button_state`, counts, Extensions menu, right click menu: Options, Unpin, Manage, Remove), menus
  (`command_bindings`, context menu entries from `menu_items`), `Browser` operations (`BrowserOp`: tabs, screenshots, language probe, data calls),
  `OpenOptions`, storing `Unpacked/Pinned/OrderChanged` into settings.
- `reload::ActionRelay` is available for the "shortcut opens the popup under the toolbar button" handshake (`RunAction`).
- Persist: call `flush()` on quit.

## 6. Risks

- Biggest: no real service worker (above) and isolated worlds that start after the commit (section 9); some extensions (Bitwarden, uBlock Origin) lean on both.
  uBO Lite style DNR-only extensions are the best fit; password managers need `nativeMessaging`/`scripting` first.
- `chrome.tabs`/`scripting`/`cookies`/`webRequest` coverage is the main gap to close for popular extensions.
- CEF hooks for header rewriting are weaker than Electron's `session.webRequest`: request headers can be set, response header
  rewriting needs a resource filter; the DNR engine already produces the decisions.
- Extension id of unpacked folders hashes the canonical path (UTF-16 on Windows) like Chromium: unverified on Windows/Linux.
- `crx::unzip` caps the extracted size at 512 MB; the CRX3 verification checks every proof and the `crx_id` binding but not a
  publisher key allow list.
- The `notify` based watcher test is timing dependent on Linux inotify and Windows.

## 7. webRequest, webNavigation, downloads

- **Page side**: `assets/extension-apis-net.js` defines the events with filters. `addListener(cb, filter, extraInfoSpec)` validates
  synchronously (Chrome's messages), registers with the host (`<ns>.__addListener`) and receives `[listenerId, details, key?]`.
  Blocking listeners answer with `webRequest.__blockingResponse`.
- **webRequest**: the web layer (`signet_web::set_net_hook`, IO thread) reports `onBeforeRequest`, `onBeforeSendHeaders`,
  `onSendHeaders`, `onHeadersReceived`, `onResponseStarted`, `onBeforeRedirect`, `onCompleted`, `onErrorOccurred`; the app waits at most
  5 s for blocking listeners. Without a listener the hook is not even built (`WebEffect::Hooks`). Conflicts between extensions: cancel
  wins, then the later extension; losers get `onActionIgnored`. `handlerBehaviorChanged` has Chrome's quota (20 per 10 minutes).
- **CEF limits**: request headers (as CEF sees them, before the network stack adds Cookie, Host...), cancel and redirect work before
  the request is sent; a response cannot be rewritten, so a blocking `onHeadersReceived` can only redirect, and its cancel and header
  changes are ignored. `ip` is never set, `fromCache` is always false, `documentId` is not given, WebSocket requests are only seen if
  CEF reports them. `handlerBehaviorChanged` does not clear the HTTP cache.
- **webNavigation**: frame events come from `signet_web::set_frame_hook`. `onDOMContentLoaded` is raised together with `onCompleted`
  (CEF has no DOM event). `onTabReplaced` is never raised (Signet has no tab swap). `onCreatedNavigationTarget` is raised for tabs
  opened by another tab when the tab model knows the opener. Frame state only exists while a listener is registered.
- **downloads**: the browser's own download path reports to `download_created` / `download_progress`. `download()` starts the file
  through a view (GET only: `method: "POST"`, `headers` and `body` are validated but not sent), `saveAs` is treated as a plain
  download. `onDeterminingFilename` holds the download until the listener answers (10 s). Items are kept in `extension-downloads.json`.
  `getFileIcon` draws a generic icon, nothing is ever dangerous (`acceptDanger` fails like Chrome does for a safe file).

## 8. API binder (schema driven `chrome` object)

A second page-side installer, built from Chromium's own API schemas, sits next to `extension-apis-install.js` and is chosen by a
flag, so nothing changes until the Rust dispatcher migrates.

| Piece | Role |
| --- | --- |
| `schema/chromium/` | Vendored inputs: Chromium `chrome/common/extensions/api` and `extensions/common/api` schemas (`.json`, `.idl`, `.webidl`) and the six `_{api,manifest,permission}_features.json` files (BSD, headers kept). Refresh by copying newer files over them. |
| `tools/gen_api_schema.py` | Python 3, standard library only. `python3 tools/gen_api_schema.py` writes `assets/api-schema.json` and `assets/api-status.json`; `--check` fails when they are stale (also run by `cargo test`, `tests/js_binder.rs`); `--lint-status` checks the status files; `--init-status` creates missing status files. |
| `assets/api-schema.json` | Normalized schema, one namespace per line: functions with typed parameters, overloads, `returns_async`; events with filters and `extraParameters`; properties and constants; types with real enum values; `availability` (contexts, manifest version, dependencies on permissions, manifest keys and other APIs, platform); `permissions` and `manifestKeys` tables. Only what a stable desktop Chrome gives an `extension` is kept, so ChromeOS, dev/trunk, allowlisted, policy and flagged namespaces and members are absent. |
| `assets/api-status/<ns>.json` | One small file per namespace (so parallel work never conflicts): `{ "status": "implemented" or "partial" or "stub", "notes", "members": { "<member>": { "status", "notes" } } }`. `stub` members reject with `chrome.<ns>.<member> is not supported in Signet.`. `assets/api-status.json` is the generated bundle the page receives (regenerate it on a merge conflict). |
| `assets/api-binder.js` | `__signetBindApis(config, bridge, target)`, same signature and report as `installApis`: lazy namespace accessors, Chromium argument matching and error texts, callback and promise forms, `runtime.lastError` (with the "Unchecked runtime.lastError" log), enums and constants, events (`addListener/removeListener/hasListener/hasListeners`, URL filters, `extraParameters`, rules events). |
| `assets/api-custom-bindings.js` | Custom bindings, each named after the Chromium one it mirrors: `runtime` (messaging, ports), `i18n`, `contextMenus` (`context_menus_handlers`), `set_icon`, `storage`, `chrome_setting`, `web_request`, `dom`, `extension`. |
| `tests/js/*.test.js` | Node tests of the binder (`node --test tests/js/`), run by `cargo test` through `tests/js_binder.rs`. |

**Switching it**: the binder is the default. `ExtensionHost::page_script` sends `"apiBinder": true` and `"argStyle": "full"`
with the effective permissions, platform, `delegated`, `unpacked` and `developerMode`. Run the app with `SIGNET_API_BINDER=0`
(or `false`, or `HostConfig::api_binder = false`) to bring back the old installer `extension-apis-install.js` for one release;
it is removed after that, with `api-catalog.json` and the catalog code. The old installer sends the arguments as written
and the host skips the shape check for it. `extension-apis-net.js` (webRequest, webNavigation, downloads) is shared by both:
the binder hands it each namespace through the `registry.namespaces` hooks of `api-custom-bindings.js`.

**Host protocol** (what the Rust dispatcher has to provide):

- `argStyle`: `"legacy"` (default) sends the arguments exactly as the extension passed them (callback removed, trailing
  `undefined` removed), which is what `host.rs` parses today. `"full"` sends the validated, full-arity list with `null` for
  every skipped optional argument, so a handler can read `args[i]` positionally with no guessing. `runtime.sendMessage` is
  `[extensionId or null, message, options or null]` in full style.
- Results: `{ "ok": true, "value": ... }` or `{ "ok": false, "error": "<message>" }`; the message becomes the rejection and
  `runtime.lastError.message`. Use Chrome's texts (`No tab with id: 5.`, `Could not establish connection. Receiving end does not exist.`).
- Listener registration (`reportListeners`, on by default with `argStyle: "full"`): `__listen` with `{ event, listenerId, filter?, extraInfoSpec? }`
  on every `addListener` (`filter` is the `filters` object of events such as `webNavigation.*`, or the first extra parameter of
  `webRequest.*`) and `__unlisten` with `{ event, listenerId }` on removal. Use it to wake a worker lazily and to filter on the host side.
- Config the binder reads, besides today's: `permissions: { permissions: [...], origins: [...] }` (the EFFECTIVE grants; without it
  optional permissions count as granted, like the current installer), `status` (the api-status bundle; ignored when `implemented` is
  sent, which then decides what is a stub), `platform` (`mac`, `win` or `linux`), `context.type` (`background`, `popup`, `tab`, `options`,
  `side_panel`, `offscreen`, `sandbox`; `offscreen` and `sandbox` change the feature context), `context.kind` (`worker`, `page`, `content`,
  `user_script`, `web_page`), `context.url` (web pages), `delegated: { <namespace>: bool }` (answers for features with a delegated check,
  such as `userScripts` needing developer mode), `unpacked`, `developerMode`, `storageSessionAccess`, `promisesInMv2` (default true),
  `browserAlias` (default true).
- Events pushed by the host keep the current names (`<ns>.<event>`, `storage.local.onChanged`, `port.onMessage:<id>`...).
  `permissions.onAdded` and `permissions.onRemoved` make namespaces appear and disappear.
- Calls the binder makes that the host already knows: `runtime.__openContext`, `runtime.__reply`, `__accept`, `__decline`, `__portPost`,
  `__portClose`, `webRequest.authListeners`, `webRequest.authResponse`, and `__installed` (from `extension-apis.js`).

## 9. Dispatcher (`src/api`)

One module per namespace behind one trait, one gate for every call. `ExtensionHost::call` is `api::dispatch`:

1. **Lookup**: the method must be registered by a namespace module (`api::all()`); the module lists its methods
   (`ApiNamespace::methods`). The registry is the single source of truth for "what is implemented": `implemented_methods()`
   (sent to the pages) is derived from it, and the unit test `the_status_files_agree_with_the_registered_methods` fails when
   `assets/api-status/*.json` says otherwise (it counts the members the page binder answers itself, `fns['ns.member']` in
   `api-custom-bindings.js`). After adding or removing a method run `python3 tools/gen_api_schema.py` (rewrites the status
   bundle; edit the status files first).
2. **Loaded**: the extension must be enabled and loaded (`Extension context invalidated.`).
3. **Available**: `api::schema` evaluates the generated schema for the caller (context kind and page type, manifest version,
   platform, permissions, manifest keys, `unpacked`, delegated features) like the binder does, so a forged call gets the same
   answer as the missing function. The caller's context kind is assigned by the app from the frame (`ContextKind`: worker,
   extension page, content script, user script, web page), never by the page. Content scripts, user scripts and web pages
   are refused privileged APIs here (the schema says which members they keep: `storage`, `runtime` messaging, `i18n`...).
   Internal methods of the page scripts (`__reply`, `__listen`, `webRequest.__addListener`...) skip the schema; the module
   names the permissions they need (`ApiNamespace::internal`) and a web page may never call them.
4. **Shape**: with the binder (`cfg.api_binder`) arguments arrive in full arity (`null` for skipped optionals) and are checked
   again against the schema (`schema::check_args`, basic types), because page JavaScript can be tampered with.
5. **Run**: `ApiNamespace::call(host, cx, method, args, fx) -> Reply` (`Now(result)` or `Later`). Errors have one set of texts
   (`api::errors`): `chrome.<member> is not supported in Signet.`, `...is not available in this context.`, the permission
   text, `Error in invocation of <member>: No matching signature.`.

To add an API: write `src/api/<ns>.rs` (`impl ApiNamespace`), add it to `all()`, list its members in
`assets/api-status/<ns>.json` (members not listed follow the namespace status), run the tests. Namespaces keep their domain code in
their own modules (`alarms`, `cookies`, `scripting`...); the `api` module is only the entry point. `scripting`, the data namespaces
and `web` are still thin entry points over `host::scripting_ext`, `host::data_calls` and `host::web`.

**Browser operations** (`api::browser::BrowserOp`): what a namespace asks of the app. `Effect::Browser { call_id, extension_id, op }`
is answered with `ExtensionHost::browser_done(call_id, result)`. `tabs.captureVisibleTab` (DevTools `Page.captureScreenshot`) and
`tabs.detectLanguage` (a `Runtime.evaluate` probe) are asynchronous ops; the blocking `TabHost::capture` and `page_language` are gone.
`TabHost` only gives synchronous snapshots now. The data namespaces travel as `BrowserOp::Data { method, args }` (still a method
name: their op set belongs to `data_exec`).

**Listeners** (`api::listeners::ListenerRegistry`): the binder reports `__listen { event, listenerId, filter }` and `__unlisten`;
contexts closing drop theirs. The listeners a background worker registered are remembered per extension version
(`extension-listeners.json`, like Chromium's lazy listeners): an event only starts a stopped worker when it listened to that event
before, and an event whose listeners all carry a `url` filter that does not match is not delivered. An extension the registry
knows nothing about (first run, old installer) behaves as before.

**Events** the host raises on its own: `runtime.onInstalled` for unpacked add (`install`) and reload (`update`),
`runtime.onExtensionLoaded` (`startup`, `install`, `update`, `reload`, `enable`) and `runtime.onEnabled`.
**Messaging**: `runtime.sendMessage(otherId)` and `connect(otherId)` reach the other extension's `onMessageExternal` and
`onConnectExternal` when it is loaded and its `externally_connectable.ids` (if declared) allow the caller (web pages: see below); the sender carries the full `tabs.Tab`, `origin` (the page origin for content scripts), `documentId` and
`documentLifecycle`; messages posted on a port before the peer accepted are kept; a port nobody accepts disconnects with
`runtime.lastError`. `runtime.getContexts` reports `POPUP` for the popup and `TAB` with `tabId` for pages in a tab.

Known gaps of this layer: a sleeping worker is not started for an external message, user script messaging has no
bridge yet, and `chrome.userScripts` is always available (the host answers the delegated check with `true`). Offscreen
pages and side panels are told apart by the app (`Shared::set_view_role`; the side panel view must call it), so the binder
(`context.type`) and the gate agree.

## 10. Isolation

Package S: a web page must not act with an extension's privileges. Rules are pure functions in `src/isolation.rs`; the
engine side is `signet-web` (`isolated.rs`, `isolated_core.rs`, `initiator.rs`); the glue is `signet-app`
`phase3/extensions/{isolation,bridge,wire,files,scripting}.rs`.

### Worlds

| Script | World | Name | `chrome` | Bridge |
| --- | --- | --- | --- | --- |
| Content script `ISOLATED` (manifest, `registerContentScripts`, `executeScript`) | CDP isolated world, one per extension | `signet:cs:<id>` | yes (content namespaces) | `__signetIso` binding, that world only |
| `USER_SCRIPT` (`userScripts`) | CDP isolated world per extension and `worldId` | `signet:us:<id>:<hex worldId>` | none | binding only, no messaging yet |
| `world: "MAIN"` (any API) | the page's world, from the bundle | none | none | none |
| Extension page, background | its own page (extension origin) | none | yes | `__signetPost` (main world of that page) |

How a content script starts: the engine attaches the DevTools agent to every non private tab once an extension needs worlds
(`set_isolated_enabled`, called by `isolation::tick`). Each commit (`Page.frameNavigated`) asks the app which worlds the
document gets (`isolation::plan`: `host.injections` grouped by extension and world). The engine binds `__signetIso` to
each world name with `Runtime.addBinding {executionContextName}` (so the binding does not exist in the page's world),
creates the world with `Page.createIsolatedWorld`, and evaluates the setup (bridge, `chrome`) and the scripts in it.
Frames in other processes are attached with `Target.setAutoAttach` (flat sessions) and handled the same way. Worlds are
recreated at each navigation, forgotten when a frame detaches, and the state of a view is dropped when it closes.

How a call travels: world code calls `__signetPost`, a wrapper over the binding, which gives `Runtime.bindingCalled` with
the execution context id. Only contexts the engine created are accepted, so the world (and so the extension and kind) is
known by the engine, not by the payload. The engine turns it into a `PageMessage` on `signet-crx` whose payload is an
**envelope** `{method: "__ext", args: [ext, context id, method, args, key, kind]}`. `key` is a secret of the process
(`isolation::key`) that a page never sees: `bridge::unwrap_content` refuses an envelope without it, so a page that posts
on the same channel from its own world (`__signetPost` still exists there) is dropped. Replies and events go back with
`/*@world:NAME*/` in front of the program: `WebView::execute_js_in` runs such a program in that world of the targeted
frames (DevTools frame ids; a world that does not exist is created from the `base` hook). Call ids of a world are
`@<world>|c<n>`, which is how `reply_js` knows where to send the answer.

### What the host is told (API for the dispatcher)

- `isolation::resolve_sender(shared, view, frame_url, frame_id, msg, PageHints) -> Option<Resolved>` gives the true
  `ContextKind` (`Worker`, `ExtensionPage`, `ContentScript`, `UserScript`; `WebPage` never gets through), the `PageType`
  of extension pages (`Background`, `Popup`, `Tab`, `Options`, `SidePanel`, `Offscreen`; sandboxed pages are refused), the
  extension, the context id and the unwrapped call. `events.rs::ext_sender` calls it and puts `kind` and `page_type` in
  `ApiContext`; the hints (popup, offscreen, side panel) come from `Shared::page_hints(view)`.
- `bridge::unwrap_content_ex` is the same for envelopes only. `signet_extensions::isolation::method_allowed(kind, method)`
  is the table of who may call what (content scripts: `runtime`, `storage`, `i18n`, `extension`, `dom`; user scripts and web
  pages: their messaging only); it is applied when an envelope is opened and again by the dispatcher gate for every kind
  (`chrome.<member> is not available in this context.`, before the schema check).
- `isolation::set_file_access(data_dir, ext, allowed)` is the "Allow access to file URLs" toggle (kept in
  `extension-file-access.json`); `signet_extensions::isolation::file_scheme_allowed(ext)` must back
  `extension.isAllowedFileSchemeAccess` (answered by the host, `api/runtime.rs`). Without the toggle `file:` frames are not injected (`contentscripts::scripts_for`,
  `scripting::dynamic_applies`, `scripting::frame_access_error`). Pages of extensions are never injectable by content
  scripts, and `executeScript` only enters the extension's own pages.
- `isolation::screen_call(method, args)` returns Chrome's message ("I'm sorry. I'm afraid I can't do that.") for
  `tabs.create`, `tabs.update` and `windows.create` with a `javascript:` URL. The dispatcher calls it after the gate for
  every context, so the answer is Chrome's text whatever the entry point (envelopes included).

### Extension files

`files::serve` decides from the request's real initiator (`signet_web::Initiator`: the frame the engine ties the request to,
its embedder for iframes, the browser for address bar navigations), never from the referrer (a page can send none).
Own pages and the browser read everything; others only `web_accessible_resources` matching their origin (`matches`) or
extension id (`extension_ids`); MV2 lists are open to every page. CORS answers echo the exact `Origin` of an allowed request
and never send `*`. HTML pages get the manifest `content_security_policy` (MV3 `extension_pages` refused when it allows
more than `'self'`; defaults for MV2 and MV3), sandbox pages (`sandbox.pages`) the sandbox CSP and no page script, and COEP /
COOP when declared. `use_dynamic_url` resources are also served under a session id (`isolation::dynamic_id`).

### Residual risk and limits

- **Start time.** Isolated scripts start after the commit through the DevTools channel, not before the first page script:
  `run_at: document_start` is "as soon as possible" (milliseconds), not guaranteed. `world: "MAIN"` scripts start in the
  bundle, before the page. The first document of a new tab can be missed when its commit beats the CDP setup.
- **Attached agent.** Attaching DevTools to every tab can make Chromium resize the view after navigations (the flash the
  CDP helper documents). It is only done once an extension needs worlds, and not for private tabs.
- **Frame ids.** Content script senders and `scripting` frame ids in isolated worlds are DevTools ids; `scripting` results
  use the engine's numbers matched by URL and order (`match_frames`), content script `sender.frameId` of sub frames is a hash.
- **Document ids.** The `documentId` of `scripting` reports is minted per world, so the isolated and main worlds of one
  document report different ids.
- **User scripts.** `csp` of a world is stored but cannot be enforced; `messaging` has no bridge yet (the sender API is ready).
- **`about:blank` frames** get no content scripts (`match_about_blank` is not honoured by the world plan).
- **Dynamic URLs.** Real ids still work for `use_dynamic_url` resources (`STRICT_DYNAMIC_URL` is off) until `runtime.getURL`
  hands out dynamic ones; extension pages under a dynamic id get no APIs.
- **Background CSP.** The generated page that stands in for a service worker gets `'unsafe-eval'` (the `importScripts`
  emulation evaluates files); other extension pages never do.
- **Fallback.** If CDP cannot be set up (an error answer), content scripts of that tab do not run: there is no silent
  fallback to the page's world. The page's own world never gets `chrome`.

### Manual test checklist (needs the running app)

Not covered by the tests above; try with an unpacked extension that has a content script, a popup, an options page, an
offscreen document, a sandbox page and a `userScripts` registration.

1. Content script on an `https` page: `chrome.storage.local.set/get` and `chrome.runtime.sendMessage` work;
   `typeof chrome.tabs` and `typeof chrome.cookies` are `undefined`; the page's own console has no `chrome.runtime.id`.
2. From the content script world, forge a call (`__signetPost("signet-crx", ...)` in the page's main world): nothing happens.
3. Background `chrome.tabs.create({url: "javascript:alert(1)"})`, `chrome.tabs.update` and `chrome.windows.create` with the
   same URL: each rejects with "I'm sorry. I'm afraid I can't do that." and no tab or window opens.
4. Popup, options page and an extension tab page: all of `chrome.tabs`, `chrome.storage`, `chrome.runtime` work.
   `chrome.runtime.getContexts({})` reports `POPUP`, `TAB` and `OFFSCREEN_DOCUMENT` for the right pages.
5. Offscreen document (`chrome.offscreen.createDocument`): `chrome.runtime.sendMessage` works, `typeof chrome.tabs` is
   `undefined`; a forged `tabs.query` call is refused.
6. Sandbox page: no `chrome` object, nothing it posts reaches the host.
7. `chrome.extension.isAllowedFileSchemeAccess()` is `false` by default; after `isolation::set_file_access(.., true)` (no UI
   yet) it is `true` and content scripts run on a `file://` page, and stop again when switched off.
8. Side panel (once a view for it exists and calls `Shared::set_view_role(view, PageType::SidePanel)`): it behaves as a tab
   page for `chrome.tabs` and is listed as `SIDE_PANEL` by `runtime.getContexts`.
9. With `SIGNET_DEBUG_EXT=1`, check the `[ext-call]` lines: a content script call of `tabs.query` shows
   `-> ERROR chrome.tabs.query is not available in this context.` and storage calls show no error.

## 11. tabs, windows, tabGroups

`api/tabs.rs`, `windows.rs` and `tab_groups.rs` answer from the `TabHost` snapshot (`tab`, `active_tab`, `all_tab_ids`, `windows`,
`groups`) and validate like Chrome (unknown ids, windows, groups, openers, zoom rules, history). What changes the browser leaves as
`BrowserOp::Tab(TabOp)`, `Window(WindowOp)` or `Group(GroupOp)` (`api/tab_ops.rs`); the app answers with raw Chrome objects and the
host hides `url`, `title`, `favIconUrl` and `pendingUrl` of tabs the caller may not see (`Pending::Scrub`: a `tabs` permission or a
host permission for the page is needed; `tabs.query` on `url` or `title` only looks at tabs the caller may see).

Events: the app compares snapshots (at each tick and right after an operation, `phase3/extensions/ops_tabs.rs::diff`) and calls
`ExtensionHost::emit_tab_event(TabEvent)`; `api/tab_events.rs` builds each extension's arguments (scrubbed `onUpdated.changeInfo`,
`tabGroups` events only for holders of the permission, the deprecated MV2 names next to the current ones) and queues them like any
event. `tabs.onUpdated` filters (`urls`, `properties`, `tabId`, `windowId`) and `windows` event filters (`windowTypes`) are applied by
the listener registry. Nothing is raised for a change of space (the list is swapped silently, the new active tab is announced).

Model mapping: one main window (id 1; private windows are in-memory profiles extensions do not run in, so they are never listed and
`windows.create({ incognito: true })` opens one and answers nothing, like Chrome for an extension not allowed in incognito); a tab
index is the position in the bar's order (favorites, pinned, day tabs of the active space) and a move never leaves the tab's zone;
`tabGroups` are Signet's day tab groups (a run of at least two items, name, hue, collapsed): a new group of one tab is refused, `grey`
reads back as `blue`, a new group takes Signet's default name. `windows.create` opens the URLs as tabs of the main window.
`tabs.connect` is a page-side binding (`api-custom-bindings.js`) next to `runtime.connect`. Not implemented: `tabs.executeScript` and
`sendRequest` (Manifest V2, removed upstream), `onAttached`, `onDetached` and `onReplaced` (never fire: one window, no prerender),
multiple selection (`highlight` activates the first tab only), window position (`left` and `top` are read, not set).

## 12. OS integration APIs (`api/os.rs` and friends)

`idle`, `power`, `system.cpu|memory|display|storage`, `tts`, `fontSettings`, `publicSuffix`, `accessibilityFeatures` and the
engine side of `privacy` and `proxy.onProxyError` live in `src/api/`. The crate knows no platform: the app hands the host an
`OsBackend` (`ExtensionHost::set_os_backend`, implemented in `signet-app/src/phase3/extensions/os/`) and the modules only talk
to that trait, so their behaviour is tested with a fake. Without a backend (`NullOs`) every API answers like an empty machine.

- `OsHub` (`os.rs`) holds the per-extension state (keep-awake requests, idle intervals, the speech queue, font settings) and
  is ticked by `ExtensionHost::tick` (at most once a second, speech progress on every tick).
- `idle.rs`, `power.rs`, `system.rs`, `tts.rs`, `font_settings.rs` are pure logic over the trait. `os_parse.rs` parses what the
  platform tools print (`xrandr`, `lsblk`, `vm_stat`, `say -v ?`...), so the app side only runs commands.
- `prefmap.rs` is the table from `privacy.*`, `accessibilityFeatures.*` and `fontSettings.*` values to Chromium preferences.
  A setting without a preference is `not_controllable` (reads its default, ignores writes). The app applies the result with
  `signet_web::set_preference_json` and `clear_preference`.
- `publicSuffix` functions return plain values, so the page answers them itself from `assets/public-suffix.js` (generated by
  `tools/gen_public_suffix.py` from the same list the `psl` crate carries); `public_suffix.rs` is the host's copy.
- `tts.speak`'s `onEvent` callback stays in the page (`assets/api-os-bindings.js`), which sends a `srcId` and routes
  `tts.onEvent` back to it.
- Notifications: `notifications.rs` is the model; `signet-app/.../os/notify.rs` shows them with `notify-rust` and reports
  clicks, buttons and closures with `notification_clicked|action|closed|permission`.

### 9.1 Runtime, native messaging, management, identity (WP3)

- **State** lives in `host::rtstate::RtState` (`host.rt`); what only the app can do is `Effect::Rt(RtOp)` (native host
  processes, the store update check, the web auth page) and the answers come back as `ExtensionHost::rt_answer(RtAnswer)`.
  The app side is `signet-app/src/phase3/extensions/ops_native.rs`, `ops_auth_window.rs` and `ops_external.rs`.
- **Native messaging** (`src/native_messaging`): `manifest` finds `<name>.json` in Signet's own folder, then in the Chrome and
  Chromium locations of the OS (macOS `~/Library/Application Support/{Google/Chrome,Chromium}/NativeMessagingHosts` and
  `/Library/...`, Linux `~/.config/{google-chrome,chromium}/NativeMessagingHosts`, `/etc/opt/chrome/native-messaging-hosts`,
  `/etc/chromium/native-messaging-hosts`, Windows `HKCU` then `HKLM` `Software\{Google\Chrome,Chromium}\NativeMessagingHosts\<name>`
  through `reg query`), checks the name, `type: stdio`, an absolute `path` and `allowed_origins`; `frame` is the 4 byte
  native endian length prefix (1 MB limit from the host); `process` starts the host with the extension origin as argument,
  closes stdin when the port closes and kills it after 2 seconds. The port is a normal `Messaging` port whose peer is the pseudo
  context `native:<port>`. Errors are Chrome's texts. `onConnectNative` never fires (no inbound channel).
- **Web pages** (`host::external`): `externally_connectable.matches` (broad patterns are refused like Chrome: no `<all_urls>`,
  no whole TLD) decides which frames get `chrome.runtime.sendMessage(id, ...)` and `connect(id, ...)` (`assets/web-page-runtime.js`,
  a bundle part). Every call is checked against the address of the frame the browser saw; only those two calls and the port
  calls are reachable. A page is a `Kind::WebPage` context (no extension id in its `MessageSender`), its events travel to the frame
  through `web:<view>:<frame>` context ids.
- **Management**: full `ExtensionInfo`, events, warnings with Chrome's sentences; no apps (`launchApp`... answer "is not an App").
  `uninstall` of another extension always asks; `uninstallSelf` asks only with `showConfirmDialog`. Shared modules are hidden.
- **Shared modules** (`host::shared_modules`): `import` modules are installed from the store before the importer; their files
  are copied into the importer's folder (its own files win, a marker lists the copies); `onInstalled` `shared_module_update`.
  Unpacked importers are never written to.
- **Identity**: `launchWebAuthFlow` opens a tab (interactive) or a hidden view and ends on `https://<id>.chromiumapp.org/...`
  (blocked before it is sent); token calls answer as Chrome does with nobody signed in.
- **Runtime** details: `setUninstallURL` is kept in `extension-uninstall-urls.json` and opened on uninstall, `requestUpdateCheck`
  asks the store (`throttled` within 5 minutes), `reload` works for store extensions too, `onInstalled` `chrome_update` and
  `onExtensionLoaded` `browser_update` when the engine version changed, `getContexts` knows `POPUP`, `TAB`, `SIDE_PANEL`,
  `BACKGROUND`, `OFFSCREEN_DOCUMENT`. `i18n.detectLanguage` uses `whatlang`, `getAcceptLanguages` the site languages setting.

## 13. Browser UI surfaces (`surfaces`, `sidepanel`, `omnibox`, `manifest_ui`, `favicon`)

What extensions show in the browser itself. State lives in `surfaces::Surfaces` (one per host, `host.ui`), the `chrome.*` entry
points are `api/{action,page_action,side_panel,omnibox}.rs`, and the app reads and drives it through `ExtensionHost` methods.

| Surface | Host side | App side (`signet-app/src/phase3/extensions`) |
| --- | --- | --- |
| Toolbar button | `button_visible(id, tab)` (a `page_action` is visible only after `pageAction.show`, reset when the main frame commits a navigation), `button_icon(id, tab, px)` (`setIcon` with `path` resolved inside the extension, or `imageData` as PNG; the smallest icon that is big enough), `button_click` (side panel, popup or `onClicked`) | `ui.rs` draws it, `popup.rs` opens the popup |
| `action.openPopup`, `getUserSettings`, `onUserSettingsChanged` | `Effect::RunAction` for the active tab's popup; `isOnToolbar` is the pinned state; the event only goes to extensions that listen | `popup.rs` (`ext_run_action`) |
| Side panel | `sidepanel::SidePanels` (options per tab and global, behavior, which panel is open); `side_panel_visible(tab)`; `side_panel_tick` raises `onOpened` / `onClosed` when what is visible changes | `sidepanel.rs`: a CEF view docked on the right, `layout_update` reserves its strip (360 px) and places it; the Extensions menu and a button's right-click menu toggle it |
| Omnibox | `omnibox::Omnibox` (keyword session, default suggestion, rows, stale answers dropped), `omnibox_keywords`, `omnibox_input_started/changed/entered/cancelled`, `omnibox_view` | `omnibox.rs`: typing `<keyword> ` in the command bar starts the session; the default row comes from `palette_query`, the extension's rows from the suggestion channel |
| Manifest keys | `manifest_ui::UiManifest::parse` reads `omnibox`, `side_panel`, `chrome_url_overrides`, `chrome_settings_overrides`, `homepage_url`, `protocol_handlers` | `overrides.rs`, see below |
| `_favicon` endpoint | `favicon::parse_request`, `permitted`, `fallback_icon_url` | not wired (see below) |

Panels and popups are told apart by URL: `page_type_of` reports `PageType::SidePanel` for the open panel's page.

Keys: `chrome_url_overrides.history` opens the extension page when the user opens the history section of the Library; `newtab`
and `bookmarks` are parsed but not applied (Signet's new tab is the command bar and it has no bookmarks page).
`chrome_settings_overrides.search_provider` becomes a keyword search engine of the command bar (never the default engine: Signet
does not change the user's default silently); `homepage` and `startup_pages` are parsed and ignored (Signet restores spaces).
`homepage_url` is a link in the extension's Settings row. `protocol_handlers` rewrite a typed address whose scheme matches.

Known gaps: omnibox rows are plain text (the `<match>`, `<dim>`, `<url>` styles are parsed but not drawn), `Shift+Delete` does not
raise `onDeleteSuggestion` yet, `sidePanel.open` does not require a user gesture, the side panel has no resize handle, and the
`_favicon` endpoint is parsed and validated here but `signet-app/.../files.rs` does not serve it yet.

## 14. DevTools protocol APIs (`debugger`, `pageCapture`, absent `devtools`)

- `api/debugger.rs` keeps the bookkeeping (who debugs which tab, the domains and child sessions each extension enabled);
  the engine side is `BrowserOp::Cdp(CdpOp)` (attach, send, target ids, MHTML), carried out by the app in
  `signet-app/.../ops_cdp.rs` over `WebView::execute_devtools_session`. The extension is a separate client of the same
  tab as Signet's isolated worlds (section 10), but the engine connection is shared, so:
  - only events of domains the extension enabled itself are forwarded (`WebView::devtools_tap` sends every event of an attached
    view as `WebEvent::DebuggerEvent`, the host filters);
  - `Page.disable`, `Runtime.disable` and `Target.setAutoAttach {autoAttach:false}` on the page session are answered
    without being sent, and `Target.setAutoAttach` on the page session is forced to `flatten: true,
    waitForDebuggerOnStart: false`;
  - a child session is usable only after the extension's own auto-attach announced it.
- Refused with Chrome's text: other extensions' pages, `chrome://`, `devtools://` and Signet pages, the Web Store, other
  extensions' background pages. `attach` by `targetId` works with ids from the last `getTargets`.
- While an extension debugs, the app shows a native notification "<name> started debugging this browser" with a Cancel button
  (`Effect::Debugger(Banner)`); Cancel calls `debugger_cancel` (`onDetach` with `canceled_by_user`). A closed tab detaches with
  `target_closed`; an unload drops the attachments silently. `DetachReason::ReplacedWithDevtools` is for the app to use
  (`debugger_detach_target`) if it ever opens the DevTools frontend on a debugged tab.
- `pageCapture.saveAsMHTML` is `Page.captureSnapshot`; the host returns the text and `assets/api-cdp-bindings.js` builds the Blob.
- `chrome.devtools.*` needs the DevTools UI that hosts extension panels, which Signet does not embed. Its three status files
  say `absent`: the binder does not define `chrome.devtools` at all, and an extension that declares `devtools_page` gets a
  warning in the load log (`manifest.rs`).

## 15. Declarative and remaining gaps (WP6)

- **declarativeContent** (`src/api/declarative_content.rs`, host glue `src/host/wp6.rs`): `onPageChanged.addRules/removeRules/getRules`
  (atomic adds, `Duplicate rule ID`, default priority 100, generated ids `_N_`). Conditions: `pageUrl` (`events.UrlFilter`), `css`
  (compound selectors only), `isBookmarked` (needs `bookmarks`). Actions: `ShowAction` (the button is enabled for the tab while a
  rule matches, `ActionStates::set_shown`; MV2 `ShowPageAction` too), `SetIcon` (an `Effect::SetActionIcon` with the tab, empty
  images = back to the default), `RequestContentScript` (a scripting job on the tab, isolated world, once per document; call ids
  start at `1 << 62`). CSS selectors are watched by `assets/declarative-content-observer.js`, added by
  `ExtensionHost::declarative_injection` to the isolated world of the extension in every page; it reports
  `declarativeContent.__css` (the only non standard method a content script may call) and listens to
  `declarativeContent.__watch` when the rules change. Selectors of frames of the main frame's origin count together. Rules are
  stored in `extension-declarative-content.json` per version and dropped on update; `event_rules` of the manifest apply
  and are not listed by `getRules`. Tab state comes from tab events (`wp6_tab_event`); `page_bookmarked(tab, on)` is fed by the app
  (`ops_headers::ext_sync_bookmarks`) only while `bookmarks_wanted()`.
- **dom.openOrClosedShadowRoot** answers `element.shadowRoot` (open roots). A closed root cannot be reached from an isolated
  world without Blink: the page creates it, no DOM API returns it to another world, and CDP is asynchronous.
- **storage**: `setAccessLevel` per area (`session` is closed to content scripts by default; `onChanged` of a closed area does not
  reach them, see `ExtensionHost::event_hidden_from_content`). `managed` (`src/managed.rs`): the manifest `storage.managed_schema`
  is checked at load; policy comes from `3rdparty.extensions.<id>` of the `*.json` files of `<data>/policies/managed` (and the
  Chrome and Chromium policy folders on Linux), sanitized by the schema (`type`, `properties`, `items`, `additionalProperties`,
  `enum`, `minimum`, `maximum`, `$ref`), empty without a policy; `reload_policies()` re-reads it and raises `onChanged`.
- **permissions.addHostAccessRequest / removeHostAccessRequest**: the request is part of the action state of the tab
  (`hostAccessRequest`: the patterns, empty for the origin) and ends on navigation. Nothing is recorded when the extension already
  has access or could never be granted it. `answer_host_access_request(ext, tab, allowed)` is what the toolbar calls.
- **declarativeNetRequest**: `modifyHeaders` request headers are applied through the network stage `BeforeSendHeaders`
  (`ops_headers::dnr_net_event`, after the `webRequest` listeners); response header operations are decided but cannot be applied
  (CEF cannot rewrite a response). `updateStaticRules` / `getDisabledRuleIds` (persisted per version, cap 5000),
  `responseHeaders` / `excludedResponseHeaders` conditions (`src/dnr_headers.rs`, judged at `HeadersReceived`, redirect only),
  `onRuleMatchedDebug` for unpacked extensions with the feedback permission, `getMatchedRules` also with `activeTab` and a `tabId`.
