//! `ExtensionHost`: the object the app drives. Events in, decisions out, no engine calls inside.
//!
//! The host owns every model of this crate (registry, permissions, alarms, settings, DNR, menus, commands, notifications,
//! action state, storage, messaging, event routing). The app (and the web layer under it) feeds it:
//!
//! - **calls** from extension contexts ([`ExtensionHost::call`]): the web layer derives the extension id and the context
//!   from the sender, never from the arguments;
//! - **events** from the browser: tabs, navigations, requests, shortcuts, dialogs, workers, notifications, files;
//! - **time** ([`ExtensionHost::tick`]).
//!
//! and carries out the returned [`Effect`]s. `call` may block on [`TabHost`] (screenshots...): do not call it on the UI
//! thread.

use crate::action::{ActionModel, ActionStates, IconUpdate};
use crate::auth::{AuthOutcome, Handled, ProxyAuthBroker, ProxyChallenge};
use crate::commands::{CommandBinding, CommandPlatform, CommandRun, CommandsDeps, ExtensionCommands};
use crate::api::browser::{BrowserOp, Pending};
use crate::api::listeners::ListenerRegistry;
use crate::common::{ApiContext, ApiResult, CrxResult, Emitter, Outbox};
use crate::contentscripts::{scripts_for, FrameContext};
use crate::contextmenus::{contexts_of, ContextMenus, MenuNode, MenuTarget, ACTION_CONTEXTS};
use crate::contexts::{Offscreen, StubRegistry};
use crate::crx::{install_crx, install_from_store, is_store_url, update_from_store, CrxError, Fetcher};
use crate::dnr::PersistedStore;
use crate::dnr_engine::{ActionCounts, DnrEngine, DnrEvent, GrantSource, RequestDetails, RequestOutcome};
use crate::manifest::{BackgroundEntry, Manifest, RunAt};
use crate::messaging::{Delivery, Messaging, MsgContext};
use crate::navigation::{FrameInfo, NavigationExtras};
use crate::notifications::{ExtensionNotifications, NotifEffect};
use crate::permissions::{describe_manifest, PermEvent, PermissionGrants, PermissionLine, PermissionSet};
use crate::registry::{ExtensionInfo, ExtensionRegistry, Installed, Source};
use crate::router::{EventRouter, RouterAction};
use crate::schedule::Alarms;
use crate::settings::{accessibility_defs, privacy_defs, proxy_setting, Apply, ChromeSettings};
use crate::storage::ExtensionStorage;
use crate::tabs::{TabHost, TabsExtras};
use crate::unpacked::Unpacked;
use crate::urlmatch::{extension_file_path, Access};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub(crate) mod scripting_ext;
pub(crate) mod web;
pub(crate) mod wp6;
pub use web::{NavEvent, WebApis, WebEffect};
pub(crate) mod data_calls;
pub(crate) mod external;
pub(crate) mod lifecycle;
pub(crate) mod native;
pub(crate) mod rtstate;
pub(crate) mod shared_modules;
pub use external::WebPageCtx;
use rtstate::RtState;
pub use native::NativeOp;
pub use rtstate::{AuthSpec, RtAnswer, RtOp, WebAuthOutcome};

/// Permissions whose holders the emitter must know (`extensions_with`).
const WATCHED_PERMISSIONS: [&str; 14] = [
    "proxy",
    "privacy",
    "webNavigation",
    "webRequest",
    "webRequestAuthProvider",
    "downloads",
    "idle",
    "tts",
    "fontSettings",
    "system.display",
    "system.storage",
    "accessibilityFeatures.read",
    "notifications",
    "management",
];

pub struct HostConfig {
    /// Data folder of the app (`Signet GPUI/`): extensions, storage and state files live under it.
    pub data_dir: PathBuf,
    pub platform: CommandPlatform,
    pub app_name: String,
    /// Language of the interface, for `__MSG_key__` (`fr-FR`).
    pub locale: String,
    /// Signet's own shortcuts by identity key (`ctrl+shift+T`) to owner label; extension shortcuts never take these.
    pub signet_keys: Arc<dyn Fn() -> HashMap<String, String> + Send + Sync>,
    /// Chromium version sent to the Web Store (`prodversion`).
    pub prodversion: String,
    /// Milliseconds since the epoch.
    pub now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// Pages build `chrome` with the schema driven binder, which sends full arity arguments and reports listeners.
    /// `SIGNET_API_BINDER=0` brings back the old installer for one release.
    pub api_binder: bool,
    /// The user's languages in order (`chrome.i18n.getAcceptLanguages`); empty falls back to `locale`.
    pub accept_languages: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
}

/// `SIGNET_API_BINDER=0` (or `false`) switches the binder off.
pub fn binder_default() -> bool {
    !matches!(std::env::var("SIGNET_API_BINDER").as_deref(), Ok("0") | Ok("false"))
}

impl HostConfig {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        HostConfig {
            data_dir: data_dir.into(),
            platform: CommandPlatform::current(),
            app_name: "Signet".into(),
            locale: "en-US".into(),
            signet_keys: Arc::new(HashMap::new),
            prodversion: crate::crx::DEFAULT_PRODVERSION.into(),
            now_ms: Arc::new(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)),
            api_binder: binder_default(),
            accept_languages: Arc::new(Vec::new),
        }
    }
}

/// A call from an extension context.
#[derive(Debug, Clone)]
pub struct Call {
    /// Id the web layer gave the call, echoed in the `Reply` effect.
    pub id: u64,
    pub extension_id: String,
    pub context: ApiContext,
    pub method: Value,
    pub args: Value,
}

/// `SIGNET_DEBUG_STORE=1` logs every call a Web Store page makes (to find which methods a new store version uses).
fn store_debug() -> bool {
    std::env::var_os("SIGNET_DEBUG_STORE").is_some_and(|v| !v.is_empty() && v != "0")
}

/// What the app must do.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Answer a call: give `result.to_json()` to the context (`window.__signetDispatch("reply", ...)`).
    Reply { call_id: u64, result: CrxResult },
    /// Deliver an event to extension contexts (see [`RouterAction`]).
    Router(RouterAction),
    /// Deliver an event to one context (messaging, ports).
    ToContext { context_id: String, name: String, args: Vec<Value> },
    /// Register the extension with the engine: serve `chrome-extension://<id>/` from `dir`, start its background, inject
    /// content scripts. `manifest` is the raw manifest.
    LoadExtension { id: String, dir: PathBuf, manifest: Value, background: BackgroundEntry },
    /// Stop its background and forget it (the files stay).
    UnloadExtension { id: String },
    /// Unload, wait until its worker stopped, load again (an unpacked folder changed).
    ReloadExtension { id: String, dir: PathBuf },
    /// Show the permission dialog for `need`, then call `permission_answer(ticket, allowed)`.
    PermissionPrompt { ticket: u64, extension_id: String, name: String, lines: Vec<PermissionLine>, need: PermissionSet },
    Notification(NotifEffect),
    /// Make a setting effective (proxy, WebRTC policy).
    ApplySetting(Apply),
    /// Draw this icon on the extension's button.
    SetActionIcon(IconUpdate),
    /// Badge text or color, title or popup of the extension's button changed: redraw the toolbar.
    ActionChanged { extension_id: String },
    /// Button state for the toolbar (`{ extId: { enabled?, textColor?, tabs? } }`).
    ActionStates(Value),
    /// Blocked-request counts for the toolbar badges.
    ActionCounts(ActionCounts),
    /// The network hooks that must be wired changed.
    NetworkHooks(Vec<DnrEvent>),
    /// Shortcuts of extensions changed: rebuild the menu (`command_bindings`).
    CommandsChanged,
    /// Open a hidden page for `chrome.offscreen`; report with `offscreen_loaded` / `offscreen_failed`.
    OffscreenOpen { extension_id: String, url: String },
    OffscreenClose { page_id: i64 },
    /// A browser operation the host cannot do itself (open a tab, take a screenshot, read the history...): do it, then
    /// call `browser_done(call_id, result)`.
    Browser { call_id: u64, extension_id: String, op: BrowserOp },
    /// Run a `chrome.scripting` / `chrome.userScripts` job in the frames of a tab, then call `script_finished(call_id, ...)`.
    Scripting { call_id: u64, job: Box<crate::scripting::ScriptJob> },
    /// Open the extension's options page in a tab.
    OpenOptions { extension_id: String },
    /// A shortcut asks to click the extension's button: open `popup_url` under it (ask the toolbar first, see
    /// `reload::ActionRelay`), or nothing to do when the button has no popup (`action.onClicked` was raised).
    RunAction { extension_id: String, popup_url: Option<String> },
    /// The Settings list or the toolbar changed.
    ExtensionsChanged,
    /// New `settings.unpackedExtensions` / `settings.pinnedExtensions` / `settings.extensionOrder` to store.
    UnpackedPathsChanged(Vec<String>),
    PinnedChanged(Vec<String>),
    OrderChanged(Vec<String>),
    /// The outcome of a proxy authentication challenge (`proxy_auth_challenge` returned `Pending(key)`).
    ProxyAuth { key: String, outcome: AuthOutcome },
    /// The Web Store asks to install `extension_id`: show the dialog, then call `install_decision(ticket, allowed)`.
    InstallPrompt { ticket: u64, extension_id: String, name: String, lines: Vec<PermissionLine> },
    /// Download and install from the store (`install_from_store`), then call `store_install_done(call_id, result)`.
    InstallFromStore { call_id: u64, extension_id: String },
    /// A store page asks to remove `extension_id`: confirm, then call `store_uninstall_done(call_id, id, allowed)`.
    UninstallPrompt { call_id: u64, extension_id: String, name: String },
    /// Open a URL in a tab (uninstall URL...).
    OpenUrl { url: String },
    /// webRequest, webNavigation and downloads (see `host/web.rs`).
    Web(WebEffect),
    /// Work of the runtime, native messaging and identity APIs that only the app can do (see [`RtOp`]).
    Rt(RtOp),
    /// `chrome.debugger`: release a tapped target, show or hide the "is debugging this browser" warning.
    Debugger(crate::api::debugger::DebuggerEffect),
    /// Development log line.
    Log(String),
}

/// One frame of a page, for content scripts.
#[derive(Debug, Clone)]
pub struct Frame<'a> {
    pub url: &'a str,
    pub is_main_frame: bool,
    pub fallback_url: Option<&'a str>,
}

/// Content scripts for one frame, ready to inject.
#[derive(Debug, Clone, PartialEq)]
pub struct Injection {
    pub extension_id: String,
    pub run_at: RunAt,
    pub css: String,
    pub js: String,
}

/// State the closures given to sub-models read.
#[derive(Default)]
struct Shared {
    dirs: HashMap<String, PathBuf>,
    grants: HashMap<String, (Vec<String>, Vec<String>)>,
    proxy_responder: Option<String>,
}

struct SharedGrants(Arc<Mutex<Shared>>);
impl GrantSource for SharedGrants {
    fn permissions_of(&self, id: &str) -> Vec<String> {
        self.0.lock().map(|s| s.grants.get(id).map(|g| g.0.clone()).unwrap_or_default()).unwrap_or_default()
    }
    fn origins_of(&self, id: &str) -> Vec<String> {
        self.0.lock().map(|s| s.grants.get(id).map(|g| g.1.clone()).unwrap_or_default()).unwrap_or_default()
    }
}

/// `__MSG_key__` in the locale of the interface, read from the extension's `_locales`.
fn localize_in(dir: &Path, locale: &str, text: &str) -> String {
    let default_locale = crate::registry::read_manifest(dir).ok().and_then(|m| m.default_locale);
    let candidates = crate::commands::locale_candidates(locale, default_locale.as_deref());
    let load = |l: &str| -> Option<Value> { serde_json::from_str(&std::fs::read_to_string(dir.join("_locales").join(l).join("messages.json")).ok()?).ok() };
    crate::commands::localize_text(text, &candidates, &load)
}

fn finish(r: ApiResult<Value>) -> CrxResult {
    match r {
        Ok(Value::Null) => CrxResult::Ok(None),
        Ok(v) => CrxResult::ok(v),
        Err(e) => CrxResult::err(e.0),
    }
}

/// The user's home folder (native messaging hosts of Chrome live under it).
fn home_dir() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

fn reply(call_id: u64, result: CrxResult) -> Effect {
    Effect::Reply { call_id, result }
}

pub struct ExtensionHost {
    pub(crate) cfg: HostConfig,
    pub registry: ExtensionRegistry,
    pub unpacked: Unpacked,
    pub(crate) unpacked_paths: Vec<String>,
    pub(crate) pinned: Vec<String>,
    pub(crate) order: Vec<String>,
    pub(crate) out: Arc<Outbox>,
    pub(crate) shared: Arc<Mutex<Shared>>,
    pub(crate) apis: crate::api::Registry,
    pub(crate) listeners: ListenerRegistry,
    pub(crate) events: EventRouter,
    pub(crate) grants: PermissionGrants,
    pub(crate) alarms: Alarms,
    pub(crate) settings: ChromeSettings,
    pub dnr: DnrEngine,
    pub(crate) menus: ContextMenus,
    pub(crate) commands: ExtensionCommands,
    pub(crate) actions: ActionStates,
    pub(crate) action_model: ActionModel,
    pub(crate) ui: crate::surfaces::Surfaces,
    pub(crate) notifications: ExtensionNotifications,
    /// idle, power, system.*, tts and fontSettings: the OS behind them is `set_os_backend`.
    pub(crate) os: crate::api::os::OsHub,
    pub(crate) navigation: NavigationExtras,
    pub(crate) web: WebApis,
    pub(crate) tabs_extras: TabsExtras,
    pub(crate) storage: ExtensionStorage,
    pub(crate) declarative: crate::api::declarative_content::DeclarativeContent,
    pub(crate) offscreen: Offscreen,
    pub(crate) auth: ProxyAuthBroker,
    pub(crate) messaging: Messaging,
    pub(crate) stubs: StubRegistry,
    /// Calls waiting for an answer.
    pub(crate) perm_calls: HashMap<u64, u64>,
    pub(crate) offscreen_calls: HashMap<String, u64>,
    /// Browser operations in flight: call id to how the answer becomes the reply.
    pub(crate) browser_calls: HashMap<u64, Pending>,
    /// Scripting jobs in flight: call id to whether it answers with injection results.
    pub(crate) script_calls: HashMap<u64, bool>,
    pub(crate) scripts: crate::scripting::Scripts,
    /// Extensions currently loaded in the engine.
    pub(crate) active: HashSet<String>,
    pub(crate) install_ticket: u64,
    pub(crate) install_prompts: HashMap<u64, (u64, String)>,
    pub(crate) approved_installs: HashSet<String>,
    /// `completeInstall` calls in flight: call id -> extension id (to pin the button once installed).
    pub(crate) store_installs: HashMap<u64, String>,
    pub(crate) last_hooks: Vec<DnrEvent>,
    pub(crate) last_commands_key: String,
    pub(crate) data: data_calls::DataApis,
    /// Where native messaging host manifests are looked for.
    pub(crate) native_locations: crate::native_messaging::manifest::Locations,
    pub(crate) rt: RtState,
    pub(crate) debugger: crate::api::debugger::State,
}

impl ExtensionHost {
    pub fn new(cfg: HostConfig) -> Self {
        let data = cfg.data_dir.clone();
        let out = Arc::new(Outbox::new());
        let emitter: Arc<dyn Emitter> = out.clone();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let registry = ExtensionRegistry::load(data.join("Extensions"), data.join("extensions-state.json"));

        let keys = cfg.signet_keys.clone();
        let (s1, locale) = (shared.clone(), cfg.locale.clone());
        let commands = ExtensionCommands::new(CommandsDeps {
            platform: cfg.platform,
            emitter: emitter.clone(),
            signet_keys: Box::new(move || keys()),
            localize: Box::new(move |id, text| match s1.lock().ok().and_then(|s| s.dirs.get(id).cloned()) {
                Some(dir) => localize_in(&dir, &locale, text),
                None => text.to_string(),
            }),
            active_tab: Box::new(|_| None),
        });

        let mut defs = vec![proxy_setting()];
        defs.extend(privacy_defs());
        defs.extend(accessibility_defs());
        let settings = ChromeSettings::new(data.join("extension-settings.json"), defs, emitter.clone());

        let mut dnr = DnrEngine::new(crate::dnr::DnrStore::new(data.join("extension-dnr.json")));
        dnr.set_grants(Arc::new(SharedGrants(shared.clone())));
        dnr.set_now((cfg.now_ms)());

        let mut menus = ContextMenus::new(emitter.clone());
        menus.persist(data.join("extension-context-menus.json"));

        let s2 = shared.clone();
        let notifications = ExtensionNotifications::new(
            emitter.clone(),
            cfg.platform,
            &cfg.app_name,
            Box::new(move |ext, url| {
                if url.starts_with("data:") {
                    return Some(url.to_string());
                }
                let dir = s2.lock().ok()?.dirs.get(ext).cloned()?;
                let p = extension_file_path(&dir, ext, url)?;
                p.exists().then(|| p.to_string_lossy().into_owned())
            }),
            true,
        );

        let s3 = shared.clone();
        let auth = ProxyAuthBroker::new(emitter.clone(), Box::new(move || s3.lock().ok().and_then(|s| s.proxy_responder.clone())));

        let mut host = ExtensionHost {
            registry,
            unpacked: Unpacked::new(),
            unpacked_paths: vec![],
            pinned: vec![],
            order: vec![],
            apis: crate::api::Registry::default(),
            listeners: ListenerRegistry::persistent(data.join("extension-listeners.json")),
            events: EventRouter::new(),
            grants: PermissionGrants::new(data.join("extension-permissions.json"), emitter.clone()),
            alarms: Alarms::new(data.join("extension-alarms.json"), emitter.clone()),
            settings,
            dnr,
            menus,
            commands,
            actions: ActionStates::new(),
            action_model: ActionModel::new(),
            ui: Default::default(),
            notifications,
            os: crate::api::os::OsHub::new(emitter.clone(), &data),
            navigation: NavigationExtras::new(emitter.clone()),
            web: WebApis::new(emitter.clone(), &data),
            tabs_extras: TabsExtras::default(),
            storage: ExtensionStorage::new(data.join("Extension Storage"), emitter.clone()),
            declarative: crate::api::declarative_content::DeclarativeContent::new(data.join("extension-declarative-content.json")),
            offscreen: Offscreen::default(),
            auth,
            messaging: Messaging::new(),
            stubs: StubRegistry::default(),
            perm_calls: HashMap::new(),
            offscreen_calls: HashMap::new(),
            browser_calls: HashMap::new(),
            script_calls: HashMap::new(),
            scripts: crate::scripting::Scripts::new(data.join("extension-scripts.json")),
            active: HashSet::new(),
            install_ticket: 0,
            install_prompts: HashMap::new(),
            approved_installs: HashSet::new(),
            store_installs: HashMap::new(),
            last_hooks: vec![],
            last_commands_key: String::new(),
            data: data_calls::DataApis::new(&data),
            native_locations: crate::native_messaging::manifest::locations(cfg.platform, home_dir().as_deref(), &data),
            rt: RtState::new(&data),
            debugger: Default::default(),
            out,
            shared,
            cfg,
        };
        host.apis = crate::api::Registry::build(&host);
        host
    }

    pub(crate) fn now(&self) -> u64 {
        (self.cfg.now_ms)()
    }

    // ---------------------------------------------------------------- method table

    /// Methods an extension may call (the registered ones, for the web layer's own filtering).
    pub fn knows_method(&self, method: &str) -> bool {
        self.apis.knows(method)
    }

    // ---------------------------------------------------------------- startup, load, unload

    /// Startup: remembered folders and pinned buttons come from `state.json` settings. Returns the load effects of every
    /// enabled extension (store ones first, then unpacked ones, like Electron).
    pub fn startup(&mut self, unpacked_paths: Vec<String>, pinned: Vec<String>, order: Vec<String>) -> Vec<Effect> {
        self.unpacked.restore(&unpacked_paths);
        self.unpacked_paths = unpacked_paths.clone();
        self.pinned = pinned;
        self.order = order;
        let mut fx = Vec::new();
        let ids: Vec<String> = self.registry.enabled().map(|i| i.id.clone()).collect();
        for id in ids {
            self.activate(&id, &mut fx);
        }
        for p in unpacked_paths {
            let path = PathBuf::from(&p);
            fx.extend(self.load_unpacked(&path, false, false));
        }
        self.collect_garbage();
        let updated = self.browser_updated();
        for id in self.active.clone() {
            if updated {
                self.out.emit(&id, "runtime.onInstalled", vec![json!({ "reason": "chrome_update" })], true, true);
            }
            self.out.emit(&id, "runtime.onStartup", vec![], true, true);
            self.loaded(&id, if updated { "browser_update" } else { "startup" });
        }
        self.pump(&mut fx);
        fx
    }

    fn collect_garbage(&mut self) {
        // Skipped while an unpacked extension failed to load: a missing id then proves nothing.
        if !self.unpacked.failures(&self.unpacked_paths).is_empty() {
            return;
        }
        let installed: HashSet<String> = self.registry.list().iter().map(|i| i.id.clone()).collect();
        let mut known = self.menus.known_ids();
        known.extend(self.settings.known_ids());
        known.extend(self.grants.known_ids());
        known.extend(self.alarms.scheduler.known_ids());
        known.extend(self.storage.known_ids());
        known.extend(self.declarative.known_ids());
        known.extend(self.scripts.known_ids());
        known.extend(PersistedStore::known_ids(&self.dnr.store));
        known.sort();
        known.dedup();
        for id in known.into_iter().filter(|id| !installed.contains(id)) {
            self.forget_data(&id);
        }
    }

    fn activate(&mut self, id: &str, fx: &mut Vec<Effect>) {
        let Some(item) = self.registry.get(id).cloned() else { return };
        let raw = item.manifest.raw.clone();
        {
            let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            s.dirs.insert(id.to_string(), item.dir.clone());
        }
        self.listeners.begin(id, &item.version);
        self.grants.reconcile(id, &raw);
        self.commands.register(id, &item.name, &raw);
        self.menus.restore(id);
        self.settings.reapply(id);
        self.os.fonts.reapply(id);
        self.alarms.scheduler.activate(id);
        self.storage.set_unlimited(id, item.manifest.permissions.iter().any(|p| p == "unlimitedStorage"));
        self.dnr.add_extension(id, &item.dir, &item.version, &raw);
        self.active.insert(id.to_string());
        self.refresh_holders();
        self.wp6_activate(id, fx);
        fx.push(Effect::LoadExtension { id: id.to_string(), dir: item.dir.clone(), manifest: raw, background: item.manifest.background_entry() });
        for w in &item.manifest.warnings {
            fx.push(Effect::Log(format!("[extensions] {} ({id}): {w}", item.name)));
        }
        fx.push(Effect::ExtensionsChanged);
    }

    /// An unload is not an uninstall (reload of an unpacked extension, store update): only runtime state goes.
    fn deactivate(&mut self, id: &str, fx: &mut Vec<Effect>) {
        if !self.active.remove(id) {
            return;
        }
        self.commands.unregister(id);
        self.notifications.unload(id);
        self.os.forget_extension(id);
        self.tabs_extras.forget_extension(id);
        self.actions.forget_extension(id);
        self.action_model.forget_extension(id);
        self.ui_forget_extension(id);
        if let Some(page) = self.offscreen.close_for(id) {
            fx.push(Effect::OffscreenClose { page_id: page });
        }
        self.declarative.unload_extension(id);
        self.dnr.store.clear_session(id);
        self.dnr.remove_extension(id);
        self.alarms.scheduler.suspend(id);
        self.storage.clear_session(id);
        self.scripts.unload(id);
        self.debugger_extension_gone(id);
        self.events.forget(id);
        self.listeners.unloaded(id);
        self.web_extension_gone(id);
        self.web_hooks(fx);
        self.refresh_holders();
        fx.push(Effect::UnloadExtension { id: id.to_string() });
        fx.push(Effect::ExtensionsChanged);
    }

    /// Everything kept per extension until it is uninstalled.
    fn forget_data(&mut self, id: &str) {
        self.menus.unload(id);
        self.settings.release(id);
        self.os.fonts.release(id);
        self.dnr.store.remove(id);
        self.declarative.forget_extension(id);
        self.grants.drop_extension(id);
        self.alarms.scheduler.remove(id);
        self.storage.forget(id);
        self.scripts.remove(id);
        self.rt.uninstall_urls.remove(id);
        self.listeners.forget(id);
    }

    pub(crate) fn refresh_holders(&mut self) {
        for perm in WATCHED_PERMISSIONS {
            let ids: Vec<String> = self
                .registry
                .enabled()
                .filter(|i| self.active.contains(&i.id) && crate::router::has_permission(&i.manifest.raw, perm, &self.grants.permissions_of(&i.id)))
                .map(|i| i.id.clone())
                .collect();
            self.out.set_holders(perm, ids);
        }
        let controller = self.settings.controller_of("proxy.settings").map(String::from);
        let responder = controller.filter(|id| self.out.extensions_with("webRequest").contains(id) || self.out.extensions_with("webRequestAuthProvider").contains(id));
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).proxy_responder = responder;
    }

    fn sync_grants(&mut self) {
        let ids = self.grants.known_ids();
        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        s.grants = ids.into_iter().map(|id| (id.clone(), (self.grants.permissions_of(&id), self.grants.origins_of(&id)))).collect();
    }

    // ---------------------------------------------------------------- install, remove, update

    /// Lines of the install dialog for a manifest.
    pub fn describe_install(manifest: &Manifest) -> Vec<PermissionLine> {
        describe_manifest(&manifest.raw)
    }

    /// Downloads an extension from the Web Store and installs it. Blocking: call from a worker thread. The user must have
    /// accepted `describe_install` lines before (the app shows the dialog with the manifest from the store page).
    pub fn install_from_store(&mut self, fetcher: &dyn Fetcher, id: &str) -> Result<Vec<Effect>, CrxError> {
        let installed = install_from_store(fetcher, id, &self.cfg.prodversion, self.registry.extensions_dir())?;
        let mut fx = self.install_missing_imports(fetcher, &installed.dir)?;
        fx.extend(self.register_installed(installed.id, installed.dir));
        Ok(fx)
    }

    /// Installs a CRX file already in memory (backup restore, drag and drop).
    pub fn install_crx_bytes(&mut self, bytes: &[u8], expected_id: Option<&str>) -> Result<Vec<Effect>, CrxError> {
        let installed = install_crx(bytes, self.registry.extensions_dir(), expected_id)?;
        Ok(self.register_installed(installed.id, installed.dir))
    }

    fn register_installed(&mut self, id: String, dir: PathBuf) -> Vec<Effect> {
        let mut fx = Vec::new();
        let Ok(manifest) = crate::registry::read_manifest(&dir) else { return fx };
        let was = self.active.contains(&id);
        let previous = self.registry.get(&id).map(|i| i.version.clone());
        if was {
            self.deactivate(&id, &mut fx);
        }
        let item = Installed { id: id.clone(), version: manifest.version.clone(), name: manifest.name.clone(), dir, source: Source::Store, enabled: true, installed_at: 0, manifest };
        let now = self.now();
        self.registry.add(item, now);
        self.registry.flush();
        fx.extend(self.link_shared_modules(&id).into_iter().map(Effect::Log));
        if self.registry.get(&id).is_some_and(Self::is_shared_module) {
            fx.extend(self.shared_module_updated(&id, previous.as_deref()));
        }
        // An installed, imported or restored extension is never pinned by default.
        self.activate(&id, &mut fx);
        let details = match previous {
            Some(v) => json!({ "reason": "update", "previousVersion": v }),
            None => json!({ "reason": "install" }),
        };
        self.out.emit(&id, "runtime.onInstalled", vec![details], true, true);
        self.loaded(&id, if was { "update" } else { "install" });
        self.management_installed(&id);
        self.pump(&mut fx);
        fx
    }

    /// `runtime.onExtensionLoaded` (and `onEnabled` when the user turned the extension on).
    fn loaded(&mut self, id: &str, reason: &str) {
        self.out.emit(id, "runtime.onExtensionLoaded", vec![json!({ "reason": reason })], true, true);
        if reason == "enable" {
            self.out.emit(id, "runtime.onEnabled", vec![], true, true);
        }
    }

    /// Checks the store for newer versions of the installed store extensions and installs them. Blocking.
    pub fn update_all(&mut self, fetcher: &dyn Fetcher) -> Vec<Result<Vec<Effect>, CrxError>> {
        let installed: Vec<(String, String)> = self.registry.list().iter().filter(|i| i.source == Source::Store).map(|i| (i.id.clone(), i.version.clone())).collect();
        let results = update_from_store(fetcher, &installed, &self.cfg.prodversion, self.registry.extensions_dir());
        results.into_iter().map(|r| r.map(|i| self.register_installed(i.id, i.dir))).collect()
    }

    /// Removes an extension (confirmed by the user): unload, forget its data, erase a store extension's folder.
    pub fn remove_extension(&mut self, id: &str) -> Vec<Effect> {
        let mut fx = Vec::new();
        if let Some(path) = self.unpacked.path_of(id).map(PathBuf::from) {
            return self.remove_unpacked(&path);
        }
        self.deactivate(id, &mut fx);
        let goodbye = self.uninstall_url(id).map(String::from);
        if self.registry.remove(id).is_some() {
            self.forget_data(id);
            fx.extend(goodbye.map(|url| Effect::OpenUrl { url }));
            self.registry.flush();
            if self.pinned.iter().any(|p| p == id) {
                self.pinned = crate::registry::set_pinned(&self.pinned, id, false);
                fx.push(Effect::PinnedChanged(self.pinned.clone()));
            }
            self.management_event("management.onUninstalled", vec![json!(id)]);
            fx.push(Effect::ExtensionsChanged);
        }
        self.pump(&mut fx);
        fx
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> Vec<Effect> {
        let mut fx = Vec::new();
        if self.registry.set_enabled(id, enabled) {
            if enabled {
                self.activate(id, &mut fx);
                self.loaded(id, "enable");
            } else {
                self.deactivate(id, &mut fx);
            }
            self.registry.flush();
            if let Some(i) = self.registry.get(id) {
                let info = self.management_info(i);
                self.management_event(if enabled { "management.onEnabled" } else { "management.onDisabled" }, vec![info]);
            }
        }
        self.pump(&mut fx);
        fx
    }

    // ---------------------------------------------------------------- unpacked

    /// "Load a folder...": the folder must contain `manifest.json`.
    pub fn add_unpacked(&mut self, path: &Path) -> Result<Vec<Effect>, String> {
        Unpacked::check_folder(path)?;
        let (list, loadable) = self.unpacked.add(&self.unpacked_paths.clone(), path);
        self.unpacked_paths = list.clone();
        let mut fx = vec![Effect::UnpackedPathsChanged(list)];
        match loadable {
            Ok(_) => fx.extend(self.load_unpacked(path, false, true)),
            Err(e) => {
                self.unpacked.load_failed(path, &e);
                fx.push(Effect::ExtensionsChanged);
                return Err(e);
            }
        }
        Ok(fx)
    }

    /// Loads an unpacked folder. `fresh`: the user just added it (`onInstalled` reason `install`); `reloading`: a reload
    /// (`update`, with the same version as `previousVersion`). A plain startup raises neither.
    fn load_unpacked(&mut self, path: &Path, reloading: bool, fresh: bool) -> Vec<Effect> {
        let mut fx = Vec::new();
        match self.unpacked.read(path) {
            Ok(l) => {
                let previous = self.registry.get(&l.id).map(|i| i.version.clone());
                let was = self.active.contains(&l.id);
                if was {
                    self.deactivate(&l.id, &mut fx);
                }
                let item = Installed { id: l.id.clone(), version: l.manifest.version.clone(), name: l.manifest.name.clone(), dir: path.to_path_buf(), source: Source::Unpacked, enabled: true, installed_at: 0, manifest: l.manifest };
                let now = self.now();
                self.registry.add(item, now);
                self.activate(&l.id, &mut fx);
                let name = self.registry.get(&l.id).map(|i| i.name.clone()).unwrap_or_default();
                self.unpacked.loaded(path, &l.id, &name, reloading, now as i64);
                if fresh {
                    self.out.emit(&l.id, "runtime.onInstalled", vec![json!({ "reason": "install" })], true, true);
                    self.management_installed(&l.id);
                } else if reloading {
                    self.out.emit(&l.id, "runtime.onInstalled", vec![json!({ "reason": "update", "previousVersion": previous.unwrap_or_default() })], true, true);
                }
                self.loaded(&l.id, if reloading { "reload" } else if fresh { "install" } else { "startup" });
            }
            Err(e) => {
                self.unpacked.load_failed(path, &e);
                fx.push(Effect::Log(format!("[extensions] unpacked {}: {e}", path.display())));
                fx.push(Effect::ExtensionsChanged);
            }
        }
        self.pump(&mut fx);
        fx
    }

    /// The folder changed (watcher) or the user pressed Reload.
    pub fn reload_unpacked(&mut self, path: &Path) -> Vec<Effect> {
        if !self.unpacked_paths.iter().any(|p| Path::new(p) == path) {
            return vec![];
        }
        let before = self.unpacked.state_of(path);
        let _ = before;
        self.load_unpacked(path, true, false)
    }

    /// Removes the extension from Signet; its folder stays as is.
    pub fn remove_unpacked(&mut self, path: &Path) -> Vec<Effect> {
        let mut fx = Vec::new();
        let (list, id) = self.unpacked.remove(&self.unpacked_paths.clone(), path);
        self.unpacked_paths = list.clone();
        if let Some(id) = id {
            self.deactivate(&id, &mut fx);
            let goodbye = self.uninstall_url(&id).map(String::from);
            self.registry.remove(&id);
            self.forget_data(&id);
            fx.extend(goodbye.map(|url| Effect::OpenUrl { url }));
            self.management_event("management.onUninstalled", vec![json!(id)]);
        }
        fx.push(Effect::UnpackedPathsChanged(list));
        fx.push(Effect::ExtensionsChanged);
        self.pump(&mut fx);
        fx
    }

    // ---------------------------------------------------------------- toolbar, Settings

    /// Settings list.
    pub fn infos(&mut self) -> Vec<ExtensionInfo> {
        let commands: HashMap<String, Vec<Value>> = self.commands.list_all().into_iter().map(|(id, l)| (id, l.iter().map(|c| c.to_json()).collect())).collect();
        let failed = self.unpacked.failures(&self.unpacked_paths);
        let unpacked = &self.unpacked;
        let mut infos = self.registry.infos(&commands, &|id| unpacked.path_of(id).map(|p| unpacked.state_of(p)), failed);
        // Shared modules are files for other extensions, not extensions the user manages.
        infos.retain(|i| !self.registry.get(&i.id).is_some_and(Self::is_shared_module));
        infos
    }

    pub fn pinned(&self) -> &[String] {
        &self.pinned
    }

    pub fn set_pinned(&mut self, id: &str, on: bool) -> Vec<Effect> {
        let before = self.is_on_toolbar(id);
        self.pinned = crate::registry::set_pinned(&self.pinned, id, on);
        // Only an extension that asked for the event hears about it (an install pins the button without waking anything).
        if before != self.is_on_toolbar(id) && self.listeners.has_listener(id, "action.onUserSettingsChanged") {
            self.out.emit(id, "action.onUserSettingsChanged", vec![json!({ "isOnToolbar": !before })], true, false);
        }
        let mut fx = vec![Effect::PinnedChanged(self.pinned.clone())];
        self.pump(&mut fx);
        fx
    }

    pub fn reorder(&mut self, id: &str, before: Option<&str>) -> Vec<Effect> {
        self.order = crate::registry::move_in_order(&self.order, id, before);
        vec![Effect::OrderChanged(self.order.clone())]
    }

    /// Extensions with a toolbar button, in toolbar order.
    pub fn toolbar(&self) -> Vec<String> {
        let has = |id: &str| self.registry.get(id).is_some_and(|i| i.enabled && i.manifest.has_action());
        crate::registry::toolbar_ids(&self.pinned, &self.order, &has)
    }

    /// Extensions that have a button at all (the Extensions menu lists them).
    pub fn with_button(&self) -> Vec<String> {
        self.registry.enabled().filter(|i| i.manifest.has_action()).map(|i| i.id.clone()).collect()
    }

    /// Popup of an extension's button for a tab: the URL to open in the popup view, or None (then `action.onClicked`).
    pub fn popup_url(&self, id: &str, tab: Option<i64>) -> Option<String> {
        let item = self.registry.get(id)?;
        if !self.actions.is_enabled(id, tab) {
            return None;
        }
        let popup = self.action_model.get(id, tab, "popup").and_then(|p| p.as_str().map(String::from)).or_else(|| item.manifest.popup().map(String::from)).filter(|p| !p.is_empty())?;
        Some(format!("chrome-extension://{id}/{}", popup.trim_start_matches('/')))
    }

    /// The button was clicked and has no popup: raise `action.onClicked` with the tab.
    pub fn action_clicked(&mut self, id: &str, tab: Option<Value>) -> Vec<Effect> {
        let mut fx = Vec::new();
        let args = tab.map(|t| vec![t]).unwrap_or_default();
        for name in ["action.onClicked", "browserAction.onClicked", "pageAction.onClicked"] {
            self.out.emit(id, name, args.clone(), true, true);
        }
        self.pump(&mut fx);
        fx
    }

    /// Badge text, colour, title and icon state for the toolbar.
    pub fn button_state(&self, id: &str, tab: Option<i64>) -> Value {
        let g = |k: &str| self.action_model.get(id, tab, k);
        json!({
            "enabled": self.actions.is_enabled(id, tab),
            "badgeText": g("text").unwrap_or(json!("")),
            "badgeColor": g("color").unwrap_or(json!([217, 48, 37, 255])),
            "badgeTextColor": self.actions.text_color(id, tab),
            "title": g("title").or_else(|| self.registry.get(id).and_then(|i| i.manifest.action.as_ref()?.default_title.clone()).map(Value::String)).unwrap_or_else(|| json!(self.registry.get(id).map(|i| i.name.clone()).unwrap_or_default())),
        })
    }

    pub fn action_counts(&self) -> ActionCounts {
        self.dnr.action_counts()
    }

    // ---------------------------------------------------------------- context menus, commands

    /// Entries added by extensions for a page right-click: `(extension id, extension name, nodes)`.
    pub fn menu_items(&self, target: &MenuTarget) -> Vec<(String, String, Vec<MenuNode>)> {
        let contexts = contexts_of(target);
        self.registry
            .enabled()
            .filter(|i| self.active.contains(&i.id))
            .map(|i| (i.id.clone(), i.name.clone(), self.menus.tree(&i.id, &contexts, Some(target))))
            .filter(|(_, _, n)| !n.is_empty())
            .collect()
    }

    /// Entries an extension added to its own button's menu.
    pub fn button_menu_items(&self, id: &str) -> Vec<MenuNode> {
        let mut contexts: HashSet<String> = HashSet::from(["all".to_string()]);
        contexts.extend(ACTION_CONTEXTS.iter().map(|c| c.to_string()));
        self.menus.tree(id, &contexts, None)
    }

    /// A menu entry was chosen: flips checkboxes and raises `contextMenus.onClicked`.
    pub fn menu_clicked(&mut self, id: &str, item_id: &Value, target: &MenuTarget, tab: Option<Value>) -> Vec<Effect> {
        let info = self.menus.click(id, item_id);
        let mut j = info.to_json();
        if let Some(u) = target.page_url.as_ref() {
            j["pageUrl"] = json!(u);
        }
        if let Some(u) = target.link_url.as_ref() {
            j["linkUrl"] = json!(u);
        }
        if let Some(u) = target.src_url.as_ref() {
            j["srcUrl"] = json!(u);
        }
        if let Some(u) = target.selection_text.as_ref() {
            j["selectionText"] = json!(u);
        }
        if let Some(u) = target.frame_url.as_ref() {
            j["frameUrl"] = json!(u);
        }
        j["editable"] = json!(target.is_editable);
        let mut args = vec![j];
        args.extend(tab);
        self.out.emit(id, crate::contextmenus::MENU_CLICK_EVENT, args, true, true);
        let mut fx = Vec::new();
        self.pump(&mut fx);
        fx
    }

    /// Shortcuts of extensions to register in the application menu.
    pub fn command_bindings(&mut self) -> Vec<CommandBinding> {
        self.commands.bindings()
    }

    /// A shortcut of an extension was pressed on `tab`.
    pub fn run_command(&mut self, extension_id: &str, name: &str, tab: Option<&str>, tab_json: Option<Value>) -> Vec<Effect> {
        let mut fx = Vec::new();
        match self.commands.run(extension_id, name, tab) {
            CommandRun::RunAction { extension_id, .. } => {
                // A disabled button (action.disable) does nothing, shortcuts included.
                if self.actions.is_enabled(&extension_id, None) {
                    match self.popup_url(&extension_id, None) {
                        Some(url) => fx.push(Effect::RunAction { extension_id, popup_url: Some(url) }),
                        None => fx.extend(self.action_clicked(&extension_id, tab_json)),
                    }
                }
            }
            CommandRun::Emitted => {
                // `active_tab` has no tab object here: the event carries it when the app knows it.
                if let Some(t) = tab_json {
                    let mut evs = self.out.drain();
                    for e in evs.iter_mut() {
                        if e.name == crate::commands::COMMAND_EVENT && e.extension_id == extension_id {
                            e.args.push(t.clone());
                        }
                    }
                    for e in evs {
                        self.out.emit(&e.extension_id, &e.name, e.args, e.wake, e.queue);
                    }
                }
            }
        }
        self.pump(&mut fx);
        fx
    }

    // ---------------------------------------------------------------- contexts and workers

    /// A context (worker, extension page, content script) came up. The web layer calls this when its bootstrap script
    /// reports `runtime.__openContext`, or itself when it knows first.
    pub fn context_opened(&mut self, c: MsgContext) {
        self.messaging.open_context(c);
    }

    pub fn context_closed(&mut self, context_id: &str) -> Vec<Effect> {
        let d = self.messaging.close_context(context_id);
        self.listeners.context_gone(context_id);
        let mut fx = Vec::new();
        let ext = context_id.split(':').next().unwrap_or("").to_string();
        for (e, outcome) in self.auth.context_gone(&ext, context_id) {
            fx.push(Effect::ProxyAuth { key: e, outcome });
        }
        self.web_context_gone(context_id, &mut fx);
        self.deliveries(d, &mut fx);
        fx
    }

    /// The engine started the extension's service worker (or background page).
    pub fn worker_running(&mut self, extension_id: &str, worker_id: &str) -> Vec<Effect> {
        let now = self.now();
        self.events.worker_running(extension_id, worker_id, now);
        vec![]
    }

    pub fn worker_stopped(&mut self, extension_id: &str, worker_id: &str) -> Vec<Effect> {
        self.events.worker_stopped(extension_id, worker_id);
        vec![]
    }

    /// The engine's answer to a `RouterAction::StartWorker`.
    pub fn wake_result(&mut self, ticket: u64, ok: bool) -> Vec<Effect> {
        let now = self.now();
        let mut fx: Vec<Effect> = self.events.wake_result(ticket, ok, now).into_iter().map(Effect::Router).collect();
        self.events.retry_result(ticket, ok, now);
        self.pump(&mut fx);
        fx
    }

    // ---------------------------------------------------------------- tabs and navigation events

    /// A tab was destroyed: forget what extensions set for it.
    pub fn tab_gone(&mut self, tab_id: i64) {
        self.tabs_extras.forget_tab(tab_id);
        self.actions.forget_tab(tab_id);
        self.action_model.forget_tab(tab_id);
        self.ui_tab_gone(tab_id);
        self.dnr.tab_gone(tab_id);
        self.wp6_tab_gone(tab_id);
        self.navigation.forget(tab_id);
        self.web_forget_tab(tab_id);
        self.debugger_tab_gone(tab_id);
    }

    /// A tab is tracked for `webNavigation`.
    pub fn tab_created(&mut self, tab_id: i64, url: &str) {
        self.navigation.watch(tab_id, url);
        self.wp6_tab_url(tab_id, url);
    }

    pub fn frame_navigated(&mut self, tab: i64, frame_key: &str, main: bool, url: &str) {
        self.navigation.frame_navigated(tab, frame_key, main, url);
    }

    pub fn navigated_in_page(&mut self, tab: i64, frame_key: &str, main: bool, url: &str, frame: Option<&FrameInfo>) -> Vec<Effect> {
        let now = self.now();
        self.navigation.navigated_in_page(tab, frame_key, main, url, frame, now);
        let mut fx = Vec::new();
        self.pump(&mut fx);
        fx
    }

    pub fn load_failed(&mut self, tab: i64, code: i64, description: &str, url: &str, frame: Option<&FrameInfo>) -> Vec<Effect> {
        let now = self.now();
        self.navigation.load_failed(tab, code, description, url, frame, now);
        let mut fx = Vec::new();
        self.pump(&mut fx);
        fx
    }

    /// Content scripts for a frame at one phase: the CSS and JS to inject, in manifest order.
    pub fn injections(&self, frame: &Frame, phase: Option<RunAt>) -> Vec<Injection> {
        let ctx = FrameContext { url: frame.url, is_main_frame: frame.is_main_frame, fallback_url: frame.fallback_url };
        let mut out = Vec::new();
        for item in self.registry.enabled().filter(|i| self.active.contains(&i.id)) {
            for plan in scripts_for(&item.id, &item.manifest, &ctx, phase) {
                let (js, css) = plan.load(&item.dir);
                out.push(Injection { extension_id: item.id.clone(), run_at: plan.run_at, css: plan.css_source(&css), js: plan.js_source(&js) });
            }
            out.extend(self.dynamic_injections(&item.id, &item.dir, &ctx, phase));
            out.extend(self.declarative_injection(&item.id, &item.manifest.raw, phase));
        }
        out
    }

    /// Network hooks (declarativeNetRequest).
    pub fn before_request(&mut self, d: &RequestDetails) -> RequestOutcome {
        self.dnr.before_request(d)
    }

    // ---------------------------------------------------------------- dialogs and async answers

    /// The user's answer to a `PermissionPrompt`.
    pub fn permission_answer(&mut self, ticket: u64, allowed: bool) -> Vec<Effect> {
        let events = self.grants.answer(ticket, allowed);
        let mut fx = Vec::new();
        self.perm_events(events, &mut fx);
        self.pump(&mut fx);
        fx
    }

    pub(crate) fn perm_events(&mut self, events: Vec<PermEvent>, fx: &mut Vec<Effect>) {
        for e in events {
            match e {
                PermEvent::Prompt { ticket, extension_id, need } => {
                    let name = self.registry.get(&extension_id).map(|i| i.name.clone()).unwrap_or_else(|| extension_id.clone());
                    let lines = crate::permissions::describe_access(&need.permissions, &need.origins);
                    if lines.is_empty() {
                        // Nothing worth warning about (quiet permissions only): granted without a dialog.
                        let more = self.grants.answer(ticket, true);
                        self.perm_events(more, fx);
                    } else {
                        fx.push(Effect::PermissionPrompt { ticket, extension_id, name, lines, need });
                    }
                }
                PermEvent::Resolved { ticket, granted } => {
                    if let Some(call_id) = self.perm_calls.remove(&ticket) {
                        fx.push(reply(call_id, CrxResult::ok(json!(granted))));
                    }
                }
            }
        }
        for id in self.grants.take_changed() {
            self.sync_grants();
            self.dnr.refresh_access(&id);
        }
        self.sync_grants();
        self.refresh_holders();
    }

    pub fn offscreen_loaded(&mut self, extension_id: &str, page_id: i64) -> Vec<Effect> {
        self.offscreen.loaded(extension_id, page_id);
        self.offscreen_calls.remove(extension_id).map(|c| vec![reply(c, CrxResult::Ok(None))]).unwrap_or_default()
    }

    pub fn offscreen_failed(&mut self, extension_id: &str, reason: &str) -> Vec<Effect> {
        let e = self.offscreen.load_failed(extension_id, reason);
        self.offscreen_calls.remove(extension_id).map(|c| vec![reply(c, CrxResult::err(e.0))]).unwrap_or_default()
    }

    pub fn offscreen_page_closed(&mut self, page_id: i64) {
        self.offscreen.page_closed(page_id);
    }

    pub fn is_offscreen_page(&self, page_id: i64) -> bool {
        self.offscreen.owns(page_id)
    }

    /// The app's answer to an `Effect::Browser`.
    pub fn browser_done(&mut self, call_id: u64, result: Result<Value, String>) -> Vec<Effect> {
        let Some(pending) = self.browser_calls.remove(&call_id) else { return vec![] };
        let result = match (pending, result) {
            // Chrome answers `und` when it cannot tell the page's language.
            (Pending::Language, Err(_)) => CrxResult::ok(json!("und")),
            (Pending::Debugger(d), r) => self.debugger_done(d, r),
            (_, Err(e)) => CrxResult::err(e),
            (Pending::Language, Ok(raw)) => CrxResult::ok(json!(crate::tabs::primary_language(raw.as_str().unwrap_or("")))),
            (Pending::Plain, Ok(Value::Null)) => CrxResult::Ok(None),
            (Pending::Plain, Ok(v)) => CrxResult::ok(v),
            (Pending::Scrub(_), Ok(Value::Null)) => CrxResult::Ok(None),
            (Pending::Scrub(ext), Ok(mut v)) => {
                if let Some(item) = self.registry.get(&ext) {
                    let access = self.access_of(&ext, &item.manifest.raw.clone());
                    crate::api::tab_ops::scrub_value(&mut v, &ext, &access);
                }
                CrxResult::ok(v)
            }
        };
        let mut fx = vec![reply(call_id, result)];
        self.pump(&mut fx);
        fx
    }

    /// The platform layer for idle, power, system.*, tts and fontSettings (the host starts with none).
    pub fn set_os_backend(&mut self, backend: Arc<dyn crate::api::os::OsBackend>) {
        self.os.set_backend(backend);
    }

    /// The OS permission to show notifications changed.
    pub fn notification_permission(&mut self, granted: bool) -> Vec<Effect> {
        self.notifications.set_permission(granted);
        self.pumped()
    }
    pub fn notification_clicked(&mut self, handle: u64) -> Vec<Effect> {
        self.notifications.clicked(handle);
        self.pumped()
    }
    pub fn notification_action(&mut self, handle: u64, index: i64) -> Vec<Effect> {
        self.notifications.action(handle, index);
        self.pumped()
    }
    pub fn notification_closed(&mut self, handle: u64) -> Vec<Effect> {
        self.notifications.closed(handle);
        self.pumped()
    }

    pub(crate) fn pumped(&mut self) -> Vec<Effect> {
        let mut fx = Vec::new();
        self.pump(&mut fx);
        fx
    }

    /// A proxy 407 challenge: `Pending(key)` means an extension was asked; the outcome comes later as `Effect::ProxyAuth`.
    pub fn proxy_auth_challenge(&mut self, c: &ProxyChallenge) -> (Handled, Vec<Effect>) {
        let now = self.now();
        let h = self.auth.handle(c, now);
        (h, self.pumped())
    }

    // ---------------------------------------------------------------- time

    /// Call about every 250 ms (and at `next_wakeup`): alarms, retries, rebuilds, file watchers, persistence.
    pub fn tick(&mut self) -> Vec<Effect> {
        let now = self.now();
        let mut fx = Vec::new();
        self.alarms.tick(now as f64);
        let loaded = |id: &str| self.active.contains(id);
        let actions = self.events.tick(now, &loaded);
        fx.extend(actions.into_iter().map(Effect::Router));
        if let Some(counts) = self.dnr.tick(now) {
            fx.push(Effect::ActionCounts(counts));
        }
        for (key, outcome) in self.auth.tick(now) {
            fx.push(Effect::ProxyAuth { key, outcome });
        }
        for path in self.unpacked.poll(now) {
            if let Some(id) = self.unpacked_id(&path) {
                fx.push(Effect::ReloadExtension { id, dir: path.clone() });
            }
            fx.extend(self.reload_unpacked(&path));
        }
        self.web_tick(now, &mut fx);
        self.os.tick(now);
        self.flush_due();
        self.pump(&mut fx);
        fx
    }

    fn unpacked_id(&self, path: &Path) -> Option<String> {
        self.registry.list().iter().find(|i| i.dir == path).map(|i| i.id.clone())
    }

    /// Earliest time (ms since the epoch) something is due; sleep until then.
    pub fn next_wakeup(&self) -> Option<u64> {
        [self.alarms.scheduler.next_due().map(|t| t as u64)].into_iter().flatten().min()
    }

    fn flush_due(&mut self) {
        if self.storage.has_unsaved() {
            self.storage.flush();
        }
        self.alarms.flush();
        self.grants.flush();
        self.settings.flush();
        self.os.fonts.flush();
        self.dnr.store.flush();
        self.declarative.flush();
        self.menus.flush();
        self.scripts.flush();
        self.registry.flush();
        self.data.flush();
        self.listeners.flush();
    }

    /// Writes everything now (app quit).
    pub fn flush(&mut self) {
        self.flush_due();
        self.storage.flush();
        self.rt.uninstall_urls.flush();
    }

    // ---------------------------------------------------------------- pumping

    /// Moves what the models produced into effects: events, settings to apply, notifications, button state, hooks.
    pub(crate) fn pump(&mut self, fx: &mut Vec<Effect>) {
        let mut guard = 0;
        loop {
            guard += 1;
            self.wp6_pump(fx);
            let events = self.out.drain();
            let had = !events.is_empty();
            for mut e in events {
                // Only events a context can listen to are judged by the listener registry (internal ones always go through).
                if crate::api::schema::locate(&e.name).is_some_and(|l| matches!(l.member, Some((crate::api::schema::MemberKind::Event, _)))) {
                    let w = self.listeners.wants(&e.extension_id, &e.name, &e.args);
                    if !w.deliver {
                        continue;
                    }
                    e.wake &= w.wake;
                }
                fx.extend(self.events.emit(e).into_iter().map(Effect::Router));
            }
            fx.extend(self.debugger.take_fx());
            for a in self.settings.take_applies() {
                fx.push(Effect::ApplySetting(a));
            }
            for a in self.os.fonts.take_applies() {
                fx.push(Effect::ApplySetting(a));
            }
            for n in self.notifications.take_effects() {
                fx.push(Effect::Notification(n));
            }
            if self.actions.take_changed() {
                fx.push(Effect::ActionStates(self.actions.snapshot()));
            }
            for l in self.dnr.take_log().into_iter().chain(self.events.take_log()).chain(self.auth.take_log()).chain(self.commands.take_log()) {
                fx.push(Effect::Log(l));
            }
            if !had || guard > 4 {
                break;
            }
        }
        if self.dnr.store.take_changed() || self.dnr.wanted_events() != self.last_hooks {
            self.dnr.rebuild();
        }
        let wanted = self.dnr.wanted_events();
        if wanted != self.last_hooks {
            self.last_hooks = wanted.clone();
            fx.push(Effect::NetworkHooks(wanted));
        }
        let key = self.commands.key();
        if key != self.last_commands_key {
            self.last_commands_key = key;
            fx.push(Effect::CommandsChanged);
        }
        self.refresh_holders();
    }

    pub(crate) fn deliveries(&mut self, ds: Vec<Delivery>, fx: &mut Vec<Effect>) {
        for d in ds {
            match d {
                Delivery::ToContext { context_id, name, args } if context_id.starts_with(crate::messaging::NATIVE_PREFIX) => self.native_delivery(&context_id, &name, args, fx),
                Delivery::ToContext { context_id, name, args } => fx.push(Effect::ToContext { context_id, name, args }),
                Delivery::Reply { call_id, result } => fx.push(reply(call_id, match result {
                    Ok(Value::Null) => CrxResult::Ok(None),
                    Ok(v) => CrxResult::ok(v),
                    Err(e) => CrxResult::err(e),
                })),
            }
        }
    }

    // ---------------------------------------------------------------- page scripts

    /// Methods an extension context can call (the page-side installer turns each one into a function).
    pub fn implemented_methods(&self) -> Vec<String> {
        self.apis.methods().into_iter().filter(|m| !m.contains("__")).collect()
    }

    /// The script to run first in an extension context (`chrome-extension://` page or background page) or in a content
    /// script scope. `kind` is `worker` (the hidden background), `page` or `content`; `context_id` is the id the app gave this
    /// context (it comes back as `Call::context.id`); `tab_id` / `frame_id` describe a content script's frame.
    pub fn page_script(&self, extension_id: &str, kind: &str, context_id: &str, tab_id: Option<i64>, frame_id: i64) -> Option<String> {
        self.page_script_typed(extension_id, kind, context_id, tab_id, frame_id, None)
    }

    /// `page_script` that also tells the binder what the page is (`context.type`: offscreen pages get `runtime` only,
    /// sandboxed pages nothing privileged).
    pub fn page_script_typed(&self, extension_id: &str, kind: &str, context_id: &str, tab_id: Option<i64>, frame_id: i64, page_type: Option<crate::context_kind::PageType>) -> Option<String> {
        let item = self.registry.get(extension_id).filter(|i| i.enabled)?;
        let mut messages = self.all_messages(extension_id, &item.manifest.raw);
        if messages.is_null() {
            messages = json!({});
        }
        let mut config = json!({
            "id": extension_id,
            "manifest": item.manifest.raw,
            "messages": messages,
            "implemented": self.implemented_methods(),
            "plan": crate::shared::install_plan(),
            "context": { "kind": kind, "id": context_id, "tabId": tab_id, "frameId": frame_id },
        });
        if let Some(t) = page_type.and_then(|t| serde_json::to_value(t).ok()) {
            config["context"]["type"] = t;
        }
        if self.cfg.api_binder {
            // The binder reads the schema; these tell it what the dispatcher's gate will decide, so both agree.
            let eff = self.access_of(extension_id, &item.manifest.raw);
            config["apiBinder"] = json!(true);
            config["argStyle"] = json!("full");
            config["permissions"] = json!({ "permissions": eff.permissions, "origins": eff.origins });
            config["platform"] = json!(self.platform_name());
            config["delegated"] = json!({ "userScripts": true, "management": false });
            config["unpacked"] = json!(item.source == Source::Unpacked);
            config["developerMode"] = json!(true);
        } else {
            config["apiBinder"] = json!(false);
            config["catalog"] = json!(crate::catalog::catalog().iter().map(|(k, v)| (k.clone(), catalog_json(v))).collect::<serde_json::Map<_, _>>());
        }
        Some(crate::assets::context_script(&config))
    }

    // ---------------------------------------------------------------- Web Store pages

    /// A call from a Web Store page (`chrome.webstorePrivate`). `page_url` is the URL of the calling frame: anything that is
    /// not a store page is refused.
    pub fn webstore_call(&mut self, call_id: u64, page_url: &str, method: &str, args: &[Value]) -> Vec<Effect> {
        if !is_store_url(page_url) {
            return vec![reply(call_id, CrxResult::err("Access to extension API denied."))];
        }
        let a = |i: usize| args.get(i).cloned().unwrap_or(Value::Null);
        let mut fx = match method {
            "webstorePrivate.beginInstallWithManifest3" => {
                let d = a(0);
                let id = d.get("id").and_then(|i| i.as_str()).unwrap_or("");
                let manifest = d.get("manifest").and_then(|m| m.as_str()).map(Manifest::parse);
                match (crate::id::is_valid_id(id), manifest) {
                    (true, Some(Ok(m))) => {
                        self.install_ticket += 1;
                        let ticket = self.install_ticket;
                        self.install_prompts.insert(ticket, (call_id, id.to_string()));
                        let name = d.get("localizedName").and_then(|n| n.as_str()).map(String::from).unwrap_or_else(|| m.name.clone());
                        vec![Effect::InstallPrompt { ticket, extension_id: id.to_string(), name, lines: Self::describe_install(&m) }]
                    }
                    _ => vec![reply(call_id, CrxResult::ok(json!("manifest_error")))],
                }
            }
            "webstorePrivate.completeInstall" | "webstorePrivate.install" => {
                let id = a(0).as_str().unwrap_or("").to_string();
                if !crate::id::is_valid_id(&id) {
                    return vec![reply(call_id, CrxResult::err("Invalid extension id."))];
                }
                if !self.approved_installs.contains(&id) && method == "webstorePrivate.completeInstall" {
                    return vec![reply(call_id, CrxResult::err("The installation was not approved."))];
                }
                self.approved_installs.remove(&id);
                self.store_installs.insert(call_id, id.clone());
                vec![Effect::InstallFromStore { call_id, extension_id: id }]
            }
            "webstorePrivate.getExtensionStatus" => {
                let status = match self.registry.get(a(0).as_str().unwrap_or("")) {
                    Some(i) if i.enabled => "enabled",
                    Some(_) => "disabled",
                    None => "installable",
                };
                vec![reply(call_id, CrxResult::ok(json!(status)))]
            }
            "management.getAll" => {
                let all: Vec<Value> = self.management_all();
                vec![reply(call_id, CrxResult::ok(Value::Array(all)))]
            }
            "management.get" => match self.registry.get(a(0).as_str().unwrap_or("")) {
                Some(i) => vec![reply(call_id, CrxResult::ok(self.management_info(i)))],
                None => vec![reply(call_id, CrxResult::err("Failed to find extension."))],
            },
            "management.setEnabled" => {
                let id = a(0).as_str().unwrap_or("").to_string();
                if self.registry.get(&id).is_none() {
                    return vec![reply(call_id, CrxResult::err("Failed to find extension."))];
                }
                let mut fx = self.set_enabled(&id, a(1).as_bool().unwrap_or(true));
                fx.push(reply(call_id, CrxResult::Ok(None)));
                fx
            }
            "management.uninstall" => {
                let id = a(0).as_str().unwrap_or("").to_string();
                match self.registry.get(&id) {
                    Some(i) => vec![Effect::UninstallPrompt { call_id, extension_id: id.clone(), name: i.name.clone() }],
                    None => vec![reply(call_id, CrxResult::err("Failed to find extension."))],
                }
            }
            "webstorePrivate.getFullChromeVersion" => vec![reply(call_id, CrxResult::ok(json!({ "version_number": self.cfg.prodversion, "app_name": self.cfg.app_name })))],
            _ => {
                let mut fx = vec![reply(call_id, CrxResult::Ok(None))];
                if store_debug() {
                    fx.insert(0, Effect::Log(format!("[webstore] unhandled {method}")));
                }
                fx
            }
        };
        if store_debug() {
            let shown: String = Value::Array(args.to_vec()).to_string().chars().take(160).collect();
            fx.insert(0, Effect::Log(format!("[webstore] {method} {shown}")));
        }
        fx
    }

    /// The user's answer to an `UninstallPrompt` (`management.uninstall` from a store page).
    pub fn store_uninstall_done(&mut self, call_id: u64, id: &str, allowed: bool) -> Vec<Effect> {
        if !allowed {
            return vec![reply(call_id, CrxResult::err("User cancelled uninstall."))];
        }
        let mut fx = self.remove_extension(id);
        fx.push(reply(call_id, CrxResult::Ok(None)));
        fx
    }

    /// The user's decision on an `InstallPrompt`: answers the store page's `beginInstallWithManifest3`.
    pub fn install_decision(&mut self, ticket: u64, allow: bool) -> Vec<Effect> {
        let Some((call_id, id)) = self.install_prompts.remove(&ticket) else { return vec![] };
        if allow {
            self.approved_installs.insert(id);
        }
        vec![reply(call_id, CrxResult::ok(json!(if allow { "" } else { "user_cancelled" })))]
    }

    /// The result of an `Effect::InstallFromStore` (the app ran `install_from_store` / `install_crx_bytes`).
    pub fn store_install_done(&mut self, call_id: u64, result: Result<Vec<Effect>, String>) -> Vec<Effect> {
        match result {
            Ok(mut fx) => {
                // An extension the user just added from the store gets its button on the toolbar (Chrome points at it
                // after an install); imports and restores stay unpinned.
                if let Some(id) = self.store_installs.remove(&call_id)
                    && self.registry.get(&id).is_some_and(|i| i.manifest.has_action())
                    && !self.pinned.iter().any(|p| *p == id)
                {
                    fx.extend(self.set_pinned(&id, true));
                }
                fx.push(reply(call_id, CrxResult::Ok(None)));
                fx
            }
            Err(e) => {
                self.store_installs.remove(&call_id);
                vec![reply(call_id, CrxResult::err(e))]
            }
        }
    }

    // ---------------------------------------------------------------- calls

    /// Runs a call from an extension context: the dispatcher's gate, then the namespace. `tabs` answers tab queries; it may block.
    pub fn call(&mut self, call: Call, tabs: &dyn TabHost) -> Vec<Effect> {
        crate::api::dispatch(self, call, tabs)
    }

    pub(crate) fn access_of(&self, ext: &str, manifest: &Value) -> Access {
        let s = self.grants.effective(manifest, ext);
        Access { permissions: s.permissions, origins: s.origins }
    }

    /// `os` name of the platform in the schema's words.
    pub(crate) fn platform_name(&self) -> &'static str {
        match self.cfg.platform {
            CommandPlatform::Darwin => "mac",
            CommandPlatform::Win32 => "win",
            CommandPlatform::Linux => "linux",
        }
    }

    /// What an extension page is for: the app says, or the host works it out from its registries.
    pub(crate) fn page_type_of(&self, ext: &str, ctx: &ApiContext) -> Option<crate::context_kind::PageType> {
        use crate::context_kind::{ContextKind as K, PageType};
        if ctx.kind != K::ExtensionPage {
            return None;
        }
        if ctx.page_type.is_some() {
            return ctx.page_type;
        }
        let page_id = ctx.id.rsplit('-').next().and_then(|n| n.parse::<i64>().ok());
        if page_id.is_some_and(|p| self.offscreen.owns(p)) {
            return Some(PageType::Offscreen);
        }
        let popup = self.popup_url(ext, None).map(|u| u.split(['?', '#']).next().unwrap_or("").to_string());
        if popup.as_deref() == Some(ctx.url.split(['?', '#']).next().unwrap_or("")) {
            return Some(PageType::Popup);
        }
        if self.ui_is_side_panel_page(ext, &ctx.url) {
            return Some(PageType::SidePanel);
        }
        Some(PageType::Tab)
    }

    /// May `from` message `to`? Chrome lets any extension in unless `to` declares `externally_connectable` without it.
    pub(crate) fn external_allowed(&self, from: &str, to: &str) -> bool {
        let Some(item) = self.registry.get(to).filter(|i| i.enabled && self.active.contains(&i.id)) else { return false };
        match item.manifest.raw.get("externally_connectable") {
            None => true,
            Some(ec) => ec.get("ids").and_then(|i| i.as_array()).is_some_and(|ids| ids.iter().any(|i| i.as_str() == Some("*") || i.as_str() == Some(from))),
        }
    }

    /// Queues a browser operation for the app; the reply comes with `browser_done`.
    pub(crate) fn browser(&mut self, cx: &crate::api::CallCx<'_>, fx: &mut Vec<Effect>, pending: Pending, op: BrowserOp) -> crate::api::Reply {
        self.browser_calls.insert(cx.call.id, pending);
        fx.push(Effect::Browser { call_id: cx.call.id, extension_id: cx.ext.to_string(), op });
        crate::api::Reply::Later
    }

    /// Like `deliveries`, but the `sender.tab` of messages becomes the full `tabs.Tab` of the sender's tab.
    pub(crate) fn deliver_with_tabs(&mut self, mut ds: Vec<Delivery>, tabs: &dyn TabHost, fx: &mut Vec<Effect>) {
        let full = |tab: i64| tabs.tab(tab).map(|t| t.to_chrome_tab(true));
        for d in ds.iter_mut() {
            if let Delivery::ToContext { name, args, .. } = d {
                let sender = match name.as_str() {
                    "runtime.onMessage" | "runtime.onMessageExternal" | "runtime.onUserScriptMessage" => args.get_mut(1),
                    "runtime.onConnect" | "runtime.onConnectExternal" | "runtime.onUserScriptConnect" => args.get_mut(0).and_then(|i| i.get_mut("sender")),
                    _ => None,
                };
                if let Some(s) = sender {
                    if let Some(tab) = s.get("tabId").and_then(|t| t.as_i64()).and_then(full) {
                        s["tab"] = tab;
                    }
                    // `tabId` only served to find the tab: it is not a field of `runtime.MessageSender`.
                    if let Some(o) = s.as_object_mut() {
                        o.remove("tabId");
                    }
                }
            }
        }
        self.deliveries(ds, fx);
    }

    /// A first or last listener of `event` appeared: tells the module that produces it.
    pub(crate) fn listeners_changed(&mut self, ext: &str, event: &str, count: usize, fx: &mut Vec<Effect>) {
        if let Some(ns) = self.apis.owner_of_event(event) {
            ns.listeners_changed(self, ext, event, count, fx);
        }
    }

    pub(crate) fn log_installed(&mut self, ext: &str, report: &Value, fx: &mut Vec<Effect>) {
        let version = self.registry.get(ext).map(|i| i.version.clone()).unwrap_or_default();
        let names: Vec<String> = report.get("stubbed").and_then(|s| s.as_array()).map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default();
        if self.stubs.record(ext, &version, &names) {
            fx.push(Effect::Log(format!("[extension-apis] {ext} stubbed: {}", if names.is_empty() { "none".into() } else { names.join(", ") })));
        }
        let ns = report.get("namespaces").and_then(|n| n.as_array()).map(|a| a.iter().filter_map(|s| s.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default();
        fx.push(Effect::Log(format!("[extension-apis] {ext} {}: {} ({})", report.get("context").and_then(|c| c.as_str()).unwrap_or("worker"), if ns.is_empty() { "none" } else { &ns }, report.get("mode").and_then(|c| c.as_str()).unwrap_or("?"))));
    }

    /// What the placeholders replaced, per extension (a later Settings line).
    pub fn stubbed_of(&self, extension_id: &str) -> Vec<String> {
        self.stubs.of(extension_id, None)
    }

    /// URL to open after an uninstall (`runtime.setUninstallURL`), if the extension set one.
    pub fn uninstall_url(&self, id: &str) -> Option<&str> {
        self.rt.uninstall_urls.get(id)
    }

    /// All the messages of the interface locale for `chrome.i18n.getMessage` (merged with the default locale).
    pub(crate) fn all_messages(&self, ext: &str, manifest: &Value) -> Value {
        let Some(item) = self.registry.get(ext) else { return json!({}) };
        let default_locale = manifest.get("default_locale").and_then(|d| d.as_str());
        let candidates = crate::commands::locale_candidates(&self.cfg.locale, default_locale);
        let mut merged = serde_json::Map::new();
        for locale in candidates.iter().rev() {
            if let Ok(text) = std::fs::read_to_string(item.dir.join("_locales").join(locale).join("messages.json")) {
                if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&crate::manifest::strip_json_comments(&text)) {
                    for (k, v) in m {
                        merged.insert(k.to_lowercase(), v);
                    }
                }
            }
        }
        json!({ "locale": candidates.first().cloned().unwrap_or_default(), "messages": merged })
    }
}

/// The catalog entry in the JSON shape the page-side installer reads (camelCase keys of the TypeScript catalog).
fn catalog_json(spec: &crate::catalog::NamespaceSpec) -> Value {
    let mut v = json!({
        "permissions": spec.permissions, "methods": spec.methods, "events": spec.events,
    });
    let o = v.as_object_mut().expect("object");
    if let Some(k) = &spec.manifest_key {
        o.insert("manifestKey".into(), json!(k));
    }
    if !spec.soft.is_empty() {
        o.insert("soft".into(), json!(spec.soft));
    }
    if !spec.declarative_events.is_empty() {
        o.insert("declarativeEvents".into(), json!(spec.declarative_events));
    }
    if !spec.constants.is_empty() {
        o.insert("constants".into(), json!(spec.constants));
    }
    if !spec.classes.is_empty() {
        o.insert("classes".into(), json!(spec.classes));
    }
    if !spec.crashes.is_empty() {
        o.insert("crashes".into(), json!(spec.crashes));
    }
    if spec.unsupported {
        o.insert("unsupported".into(), json!(true));
    }
    if spec.content_script_only {
        o.insert("contentScriptOnly".into(), json!(true));
    }
    if !spec.children.is_empty() {
        o.insert("children".into(), Value::Object(spec.children.iter().map(|(k, c)| (k.clone(), catalog_json(c))).collect()));
    }
    v
}

fn ok_val(v: Value) -> CrxResult {
    CrxResult::ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::ContextKind;
    use crate::tabs::TabInfo;
    use std::fs;

    const RSA3: &[u8] = include_bytes!("../tests/fixtures/rsa3.crx");

    struct NoTabs;
    impl TabHost for NoTabs {
        fn tab(&self, id: i64) -> Option<TabInfo> {
            (id == 7).then(|| TabInfo { id: 7, window_id: 1, url: "https://a.test/page".into(), title: "A".into(), active: true, ..Default::default() })
        }
        fn active_tab(&self, _: Option<i64>) -> Option<TabInfo> {
            self.tab(7)
        }
        fn all_tab_ids(&self) -> Vec<i64> {
            vec![7]
        }
        fn insert_css(&self, _: i64, _: &str, _: &str) -> Result<String, String> {
            Ok("k".into())
        }
        fn remove_css(&self, _: i64, _: &str) {}
        fn activate_at(&self, _: i64, _: Option<i64>) -> Option<Value> {
            None
        }
        fn read_extension_file(&self, _: &str, _: &str) -> Result<String, String> {
            Err("no".into())
        }
    }

    fn host(dir: &Path) -> ExtensionHost {
        ExtensionHost::new(HostConfig::new(dir))
    }

    /// An unpacked extension with the given manifest keys; returns its id.
    fn dev_ext(h: &mut ExtensionHost, root: &Path, extra: Value) -> (String, PathBuf, Vec<Effect>) {
        let dir = root.join("dev");
        fs::create_dir_all(&dir).unwrap();
        let mut m = json!({ "manifest_version": 3, "name": "Dev", "version": "1.0" });
        for (k, v) in extra.as_object().unwrap() {
            m[k] = v.clone();
        }
        fs::write(dir.join("manifest.json"), m.to_string()).unwrap();
        fs::write(dir.join("content.js"), "window.__ran = true;").unwrap();
        let fx = h.add_unpacked(&dir).unwrap();
        let id = crate::id::id_from_path(&dir);
        (id, dir, fx)
    }

    fn ctx(kind: ContextKind, id: &str) -> ApiContext {
        ApiContext::new(kind, id, "")
    }

    fn call(h: &mut ExtensionHost, id: &str, n: u64, ctx_: ApiContext, method: &str, args: Value) -> Vec<Effect> {
        h.call(Call { id: n, extension_id: id.into(), context: ctx_, method: json!(method), args }, &NoTabs)
    }

    fn reply_of(fx: &[Effect], n: u64) -> Option<CrxResult> {
        fx.iter().find_map(|e| if let Effect::Reply { call_id, result } = e { (*call_id == n).then(|| result.clone()) } else { None })
    }

    #[test]
    fn installs_a_store_extension_loads_it_and_lists_it() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let fx = h.install_crx_bytes(RSA3, None).unwrap();
        assert!(fx.iter().any(|e| matches!(e, Effect::LoadExtension { background: BackgroundEntry::None, .. })));
        let infos = h.infos();
        assert_eq!(infos.len(), 1);
        assert_eq!((infos[0].name.as_str(), infos[0].has_action), ("Fixture", true));
        // Never pinned by default; the Extensions menu still lists it.
        assert!(h.toolbar().is_empty());
        assert_eq!(h.with_button().len(), 1);
        let id = infos[0].id.clone();
        assert_eq!(h.set_pinned(&id, true), vec![Effect::PinnedChanged(vec![id.clone()])]);
        assert_eq!(h.toolbar(), [id.clone()]);
        assert_eq!(h.popup_url(&id, None), Some(format!("chrome-extension://{id}/popup.html")));
        // A new host reads the same installed list.
        let mut again = host(d.path());
        let fx = again.startup(vec![], vec![], vec![]);
        assert!(fx.iter().any(|e| matches!(e, Effect::LoadExtension { id: i, .. } if *i == id)));
        // Removing erases the folder.
        let fx = again.remove_extension(&id);
        assert!(fx.iter().any(|e| matches!(e, Effect::UnloadExtension { .. })));
        assert!(again.infos().is_empty());
        assert!(!d.path().join("Extensions").join(&id).exists());
    }

    #[test]
    fn a_call_needs_the_permission_and_the_extension_to_be_loaded() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({ "permissions": ["storage"] }));
        let fx = call(&mut h, &id, 1, ctx(ContextKind::Worker, "w"), "alarms.getAll", json!([]));
        assert!(matches!(reply_of(&fx, 1), Some(CrxResult::Err(e)) if e.contains("'alarms' permission is required")));
        let fx = call(&mut h, &"b".repeat(32), 2, ctx(ContextKind::Worker, "w"), "storage.local.get", json!([]));
        assert!(matches!(reply_of(&fx, 2), Some(CrxResult::Err(e)) if e.contains("context invalidated")));
        let fx = call(&mut h, &id, 3, ctx(ContextKind::Worker, "w"), "nope.nope", json!([]));
        assert!(matches!(reply_of(&fx, 3), Some(CrxResult::Err(e)) if e == "chrome.nope.nope is not supported in Signet."));
    }

    #[test]
    fn storage_roundtrip_and_change_event() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({ "permissions": ["storage"] }));
        let fx = call(&mut h, &id, 1, ctx(ContextKind::ExtensionPage, "p"), "storage.local.set", json!([{ "k": 1 }]));
        assert_eq!(reply_of(&fx, 1), Some(CrxResult::Ok(None)));
        assert!(fx.iter().any(|e| matches!(e, Effect::Router(RouterAction::DeliverRunning { name, .. }) if name == "storage.onChanged")));
        let fx = call(&mut h, &id, 2, ctx(ContextKind::ExtensionPage, "p"), "storage.local.get", json!(["k"]));
        assert_eq!(reply_of(&fx, 2), Some(CrxResult::ok(json!({ "k": 1 }))));
    }

    #[test]
    fn optional_permission_request_goes_through_the_dialog() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({ "optional_permissions": ["cookies"] }));
        let fx = call(&mut h, &id, 1, ctx(ContextKind::ExtensionPage, "p"), "permissions.request", json!([{ "permissions": ["cookies"] }]));
        let ticket = fx.iter().find_map(|e| if let Effect::PermissionPrompt { ticket, lines, .. } = e { assert_eq!(lines, &vec![PermissionLine::Known("cookies")]); Some(*ticket) } else { None }).expect("a dialog");
        assert!(reply_of(&fx, 1).is_none(), "the call waits for the answer");
        // Before the grant the API is refused.
        let fx2 = call(&mut h, &id, 2, ctx(ContextKind::ExtensionPage, "p"), "permissions.contains", json!([{ "permissions": ["cookies"] }]));
        assert_eq!(reply_of(&fx2, 2), Some(CrxResult::ok(json!(false))));
        let fx = h.permission_answer(ticket, true);
        assert_eq!(reply_of(&fx, 1), Some(CrxResult::ok(json!(true))));
        let fx2 = call(&mut h, &id, 3, ctx(ContextKind::ExtensionPage, "p"), "permissions.contains", json!([{ "permissions": ["cookies"] }]));
        assert_eq!(reply_of(&fx2, 3), Some(CrxResult::ok(json!(true))));
        assert!(fx.iter().any(|e| matches!(e, Effect::Router(RouterAction::DeliverRunning { name, .. }) if name == "permissions.onAdded")));
    }

    #[test]
    fn quiet_permissions_are_granted_without_a_dialog() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({ "optional_permissions": ["alarms"] }));
        let fx = call(&mut h, &id, 1, ctx(ContextKind::ExtensionPage, "p"), "permissions.request", json!([{ "permissions": ["alarms"] }]));
        assert_eq!(reply_of(&fx, 1), Some(CrxResult::ok(json!(true))));
        assert!(!fx.iter().any(|e| matches!(e, Effect::PermissionPrompt { .. })));
    }

    #[test]
    fn messages_flow_between_contexts_of_an_extension() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({}));
        for (cid, kind) in [("w", ContextKind::Worker), ("p", ContextKind::ExtensionPage)] {
            let fx = call(&mut h, &id, 0, ctx(kind, cid), "runtime.__openContext", json!([{}]));
            assert!(reply_of(&fx, 0).is_some());
        }
        let fx = call(&mut h, &id, 10, ctx(ContextKind::ExtensionPage, "p"), "runtime.sendMessage", json!([null, { "hello": 1 }, null]));
        let token = fx.iter().find_map(|e| if let Effect::ToContext { context_id, name, args } = e { assert_eq!((context_id.as_str(), name.as_str()), ("w", "runtime.onMessage")); args[2].as_u64() } else { None }).expect("delivered to the worker");
        assert!(reply_of(&fx, 10).is_none());
        let fx = call(&mut h, &id, 11, ctx(ContextKind::Worker, "w"), "runtime.__reply", json!([token, { "handled": true, "hasListener": true, "response": { "pong": true } }]));
        assert_eq!(reply_of(&fx, 10), Some(CrxResult::ok(json!({ "pong": true }))));
    }

    #[test]
    fn content_scripts_are_prepared_for_a_frame() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({ "content_scripts": [{ "matches": ["https://a.test/*"], "js": ["content.js"], "run_at": "document_start" }] }));
        let frame = Frame { url: "https://a.test/x", is_main_frame: true, fallback_url: None };
        let inj = h.injections(&frame, Some(RunAt::DocumentStart));
        assert_eq!(inj.len(), 1);
        assert_eq!(inj[0].extension_id, id);
        assert!(inj[0].js.contains("window.__ran = true;"));
        assert!(h.injections(&Frame { url: "https://other.test/", is_main_frame: true, fallback_url: None }, None).is_empty());
        assert!(h.injections(&frame, Some(RunAt::DocumentIdle)).is_empty());
    }

    #[test]
    fn dnr_rules_wire_the_network_hooks_and_block() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({ "permissions": ["declarativeNetRequest"] }));
        let rule = json!({ "id": 1, "priority": 1, "action": { "type": "block" }, "condition": { "urlFilter": "||ads.example^" } });
        let fx = call(&mut h, &id, 1, ctx(ContextKind::Worker, "w"), "declarativeNetRequest.updateSessionRules", json!([{ "addRules": [rule] }]));
        assert_eq!(reply_of(&fx, 1), Some(CrxResult::Ok(None)));
        assert!(fx.iter().any(|e| matches!(e, Effect::NetworkHooks(v) if v == &vec![DnrEvent::OnBeforeRequest])));
        let req = RequestDetails { url: "https://ads.example/a.js".into(), method: "GET".into(), resource_type: Some("script".into()), tab_id: Some(1), referrer: Some("https://site.org/".into()), ..Default::default() };
        assert_eq!(h.before_request(&req), RequestOutcome::Cancel);
    }

    #[test]
    fn commands_alarms_and_action_state() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, fx) = dev_ext(&mut h, d.path(), json!({ "permissions": ["alarms"], "action": {}, "commands": { "go": { "description": "Go", "suggested_key": { "default": "Alt+Shift+K" } } } }));
        assert!(fx.iter().any(|e| matches!(e, Effect::CommandsChanged)));
        assert_eq!(h.command_bindings().len(), 1);
        let fx = call(&mut h, &id, 1, ctx(ContextKind::Worker, "w"), "commands.getAll", json!([]));
        assert_eq!(reply_of(&fx, 1).unwrap().to_json()["value"][0]["name"], "go");
        let fx = call(&mut h, &id, 2, ctx(ContextKind::Worker, "w"), "alarms.create", json!(["a", { "delayInMinutes": 1 }]));
        assert_eq!(reply_of(&fx, 2), Some(CrxResult::Ok(None)));
        let fx = call(&mut h, &id, 3, ctx(ContextKind::Worker, "w"), "action.disable", json!([]));
        assert!(fx.iter().any(|e| matches!(e, Effect::ActionStates(_))));
        assert!(h.popup_url(&id, None).is_none(), "a disabled button has no popup");
        let fx = call(&mut h, &id, 4, ctx(ContextKind::Worker, "w"), "action.setBadgeText", json!([{ "text": "5" }]));
        assert_eq!(reply_of(&fx, 4), Some(CrxResult::Ok(None)));
        assert!(fx.iter().any(|e| matches!(e, Effect::ActionChanged { .. })), "a badge change redraws the toolbar");
        assert_eq!(h.button_state(&id, None)["badgeText"], "5");
        let fx = call(&mut h, &id, 5, ctx(ContextKind::Worker, "w"), "action.setBadgeText", json!([{ "text": "" }]));
        assert!(fx.iter().any(|e| matches!(e, Effect::ActionChanged { .. })), "clearing the badge redraws the toolbar too");
        assert_eq!(h.button_state(&id, None)["badgeText"], "");
    }

    #[test]
    fn unpacked_extensions_load_reload_and_leave_their_folder() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, dir, fx) = dev_ext(&mut h, d.path(), json!({}));
        assert!(fx.iter().any(|e| matches!(e, Effect::UnpackedPathsChanged(l) if l == &vec![dir.to_string_lossy().into_owned()])));
        assert!(fx.iter().any(|e| matches!(e, Effect::LoadExtension { id: i, .. } if *i == id)));
        let fx = h.reload_unpacked(&dir);
        assert!(fx.iter().any(|e| matches!(e, Effect::UnloadExtension { .. })) && fx.iter().any(|e| matches!(e, Effect::LoadExtension { .. })));
        assert!(h.infos()[0].unpacked.as_ref().unwrap().reloaded_at.is_some());
        let fx = h.remove_unpacked(&dir);
        assert!(fx.iter().any(|e| matches!(e, Effect::UnpackedPathsChanged(l) if l.is_empty())));
        assert!(dir.join("manifest.json").exists());
        assert!(h.infos().is_empty());
        // A folder without a manifest is refused with Settings' message.
        let empty = d.path().join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert!(h.add_unpacked(&empty).unwrap_err().contains("has no manifest.json"));
    }

    #[test]
    fn offscreen_document_flow_and_getcontexts() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({ "permissions": ["offscreen"], "background": { "service_worker": "sw.js" } }));
        h.worker_running(&id, "1");
        let fx = call(&mut h, &id, 1, ctx(ContextKind::Worker, "w"), "offscreen.createDocument", json!([{ "url": "off.html", "reasons": ["TESTING"], "justification": "t" }]));
        assert!(fx.iter().any(|e| matches!(e, Effect::OffscreenOpen { url, .. } if url == &format!("chrome-extension://{id}/off.html"))));
        assert!(reply_of(&fx, 1).is_none());
        let fx = h.offscreen_loaded(&id, 40);
        assert_eq!(reply_of(&fx, 1), Some(CrxResult::Ok(None)));
        assert!(h.is_offscreen_page(40));
        let fx = call(&mut h, &id, 2, ctx(ContextKind::Worker, "w"), "runtime.getContexts", json!([{}]));
        let v = reply_of(&fx, 2).unwrap().to_json();
        let types: Vec<&str> = v["value"].as_array().unwrap().iter().map(|c| c["contextType"].as_str().unwrap()).collect();
        assert_eq!(types, ["BACKGROUND", "OFFSCREEN_DOCUMENT"]);
        let fx = call(&mut h, &id, 3, ctx(ContextKind::Worker, "w"), "offscreen.closeDocument", json!([]));
        assert!(fx.iter().any(|e| matches!(e, Effect::OffscreenClose { page_id: 40 })));
    }

    #[test]
    fn tab_queries_use_the_tab_host_and_hide_urls_without_permission() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({}));
        let fx = call(&mut h, &id, 1, ctx(ContextKind::Worker, "w"), "tabs.query", json!([{ "active": true }]));
        let v = reply_of(&fx, 1).unwrap().to_json();
        assert_eq!(v["value"][0]["id"], 7);
        assert!(v["value"][0].get("url").is_none(), "no tabs permission, no host access");
        let (id2, _, _) = {
            let mut h2 = host(d.path());
            let r = dev_ext(&mut h2, &d.path().join("two"), json!({ "permissions": ["tabs"] }));
            h = h2;
            r
        };
        let fx = call(&mut h, &id2, 2, ctx(ContextKind::Worker, "w"), "tabs.get", json!([7]));
        assert_eq!(reply_of(&fx, 2).unwrap().to_json()["value"]["url"], "https://a.test/page");
        // Creating a tab is the browser's job.
        let fx = call(&mut h, &id2, 3, ctx(ContextKind::Worker, "w"), "tabs.create", json!([{ "url": "https://x.test/" }]));
        assert!(fx.iter().any(|e| matches!(e, Effect::Browser { op: BrowserOp::Tab(crate::api::tab_ops::TabOp::Create { .. }), .. })));
        let fx = h.browser_done(3, Ok(json!({ "id": 9 })));
        assert_eq!(reply_of(&fx, 3), Some(CrxResult::ok(json!({ "id": 9 }))));
    }


    #[test]
    fn the_tick_fires_alarms_and_wakes_workers() {
        let d = tempfile::tempdir().unwrap();
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(1_000_000));
        let c2 = clock.clone();
        let mut cfg = HostConfig::new(d.path());
        cfg.now_ms = Arc::new(move || c2.load(std::sync::atomic::Ordering::SeqCst));
        let mut h = ExtensionHost::new(cfg);
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({ "permissions": ["alarms"] }));
        call(&mut h, &id, 1, ctx(ContextKind::Worker, "w"), "alarms.create", json!(["x", { "delayInMinutes": 1 }]));
        clock.store(1_000_000 + 60_000, std::sync::atomic::Ordering::SeqCst);
        let fx = h.tick();
        assert!(fx.iter().any(|e| matches!(e, Effect::Router(RouterAction::StartWorker { extension_id, .. }) if *extension_id == id)), "{fx:?}");
        let ticket = fx.iter().find_map(|e| if let Effect::Router(RouterAction::StartWorker { ticket, .. }) = e { Some(*ticket) } else { None }).unwrap();
        let fx = h.wake_result(ticket, true);
        assert!(fx.iter().any(|e| matches!(e, Effect::Router(RouterAction::DeliverToWorker { events, .. }) if events[0].0 == "alarms.onAlarm")));
    }

    #[test]
    fn proxy_setting_is_applied_and_survives_a_restart() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({ "permissions": ["proxy"] }));
        let fx = call(&mut h, &id, 1, ctx(ContextKind::Worker, "w"), "proxy.settings.set", json!([{ "value": { "mode": "direct" } }]));
        assert!(fx.iter().any(|e| matches!(e, Effect::ApplySetting(a) if a.key == "proxy.settings")));
        h.flush();
        let mut again = host(d.path());
        let fx = again.startup(vec![dir_of(d.path())], vec![], vec![]);
        assert!(fx.iter().any(|e| matches!(e, Effect::ApplySetting(a) if a.key == "proxy.settings")), "{fx:?}");
    }

    #[test]
    fn unload_keeps_persisted_data_and_uninstall_drops_it() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({ "permissions": ["storage", "alarms", "contextMenus"] }));
        call(&mut h, &id, 1, ctx(ContextKind::Worker, "w"), "storage.local.set", json!([{ "k": 1 }]));
        call(&mut h, &id, 2, ctx(ContextKind::Worker, "w"), "alarms.create", json!(["a", { "periodInMinutes": 1 }]));
        call(&mut h, &id, 3, ctx(ContextKind::Worker, "w"), "contextMenus.create", json!([{ "id": "m", "title": "M" }]));
        // Disabling is an unload: the data stays and comes back with the extension.
        let fx = h.set_enabled(&id, false);
        assert!(fx.iter().any(|e| matches!(e, Effect::UnloadExtension { .. })));
        assert_eq!(h.alarms.scheduler.known_ids(), [id.clone()]);
        assert!(h.menus.has(&id));
        h.set_enabled(&id, true);
        let fx = call(&mut h, &id, 4, ctx(ContextKind::Worker, "w"), "storage.local.get", json!([null]));
        assert_eq!(reply_of(&fx, 4), Some(CrxResult::ok(json!({ "k": 1 }))));
        // Removing is an uninstall.
        let dir = h.registry.get(&id).unwrap().dir.clone();
        h.remove_extension(&id);
        assert!(h.alarms.scheduler.known_ids().is_empty());
        assert!(!h.menus.has(&id));
        assert!(h.storage.known_ids().is_empty());
        assert!(dir.join("manifest.json").exists(), "unpacked folders are never erased");
    }

    #[test]
    fn startup_forgets_data_of_extensions_that_vanished() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({ "permissions": ["storage"] }));
        call(&mut h, &id, 1, ctx(ContextKind::Worker, "w"), "storage.local.set", json!([{ "k": 1 }]));
        h.flush();
        // The folder was deleted by hand and is no longer remembered.
        let mut again = host(d.path());
        again.startup(vec![], vec![], vec![]);
        assert!(again.storage.known_ids().is_empty());
    }

    #[test]
    fn the_store_install_flow_asks_then_downloads() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let id = "mpedjdfgkmlmhabmbdmnledbjbnmdfgb";
        let manifest = json!({ "manifest_version": 3, "name": "Store ext", "version": "1.0", "permissions": ["tabs"] }).to_string();
        let page = "https://chromewebstore.google.com/detail/x/mpedjdfgkmlmhabmbdmnledbjbnmdfgb";
        let fx = h.webstore_call(1, "https://evil.example/", "webstorePrivate.beginInstallWithManifest3", &[json!({ "id": id, "manifest": manifest })]);
        assert!(matches!(reply_of(&fx, 1), Some(CrxResult::Err(_))));
        let fx = h.webstore_call(2, page, "webstorePrivate.beginInstallWithManifest3", &[json!({ "id": id, "manifest": manifest })]);
        let ticket = fx.iter().find_map(|e| if let Effect::InstallPrompt { ticket, lines, .. } = e { assert_eq!(lines, &vec![PermissionLine::Known("tabs")]); Some(*ticket) } else { None }).expect("prompt");
        // completeInstall before approval is refused.
        let fx = h.webstore_call(3, page, "webstorePrivate.completeInstall", &[json!(id)]);
        assert!(matches!(reply_of(&fx, 3), Some(CrxResult::Err(_))));
        let fx = h.install_decision(ticket, true);
        assert_eq!(reply_of(&fx, 2), Some(CrxResult::ok(json!(""))));
        let fx = h.webstore_call(4, page, "webstorePrivate.completeInstall", &[json!(id)]);
        assert!(fx.iter().any(|e| matches!(e, Effect::InstallFromStore { call_id: 4, extension_id } if extension_id == id)));
        let fx = h.webstore_call(5, page, "webstorePrivate.getExtensionStatus", &[json!(id)]);
        assert_eq!(reply_of(&fx, 5), Some(CrxResult::ok(json!("installable"))));
        // Once installed, the page gets its answer and the button is pinned to the toolbar.
        let installed = h.install_crx_bytes(RSA3, None).unwrap();
        let fx = h.store_install_done(4, Ok(installed));
        assert_eq!(reply_of(&fx, 4), Some(CrxResult::Ok(None)));
        assert!(fx.iter().any(|e| matches!(e, Effect::PinnedChanged(_))));
        // A refusal is reported to the page.
        let fx = h.webstore_call(6, page, "webstorePrivate.beginInstallWithManifest3", &[json!({ "id": id, "manifest": manifest })]);
        let t2 = fx.iter().find_map(|e| if let Effect::InstallPrompt { ticket, .. } = e { Some(*ticket) } else { None }).unwrap();
        assert_eq!(reply_of(&h.install_decision(t2, false), 6), Some(CrxResult::ok(json!("user_cancelled"))));
        // A broken manifest is a manifest error, not a dialog.
        let fx = h.webstore_call(7, page, "webstorePrivate.beginInstallWithManifest3", &[json!({ "id": id, "manifest": "{ nope" })]);
        assert_eq!(reply_of(&fx, 7), Some(CrxResult::ok(json!("manifest_error"))));
    }

    #[test]
    fn a_store_page_sees_the_installed_set_through_management() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let page = "https://chromewebstore.google.com/detail/x/y";
        let list = |h: &mut ExtensionHost, n: u64| match reply_of(&h.webstore_call(n, page, "management.getAll", &[]), n) {
            Some(CrxResult::Ok(Some(Value::Array(a)))) => a,
            other => panic!("{other:?}"),
        };
        assert!(list(&mut h, 1).is_empty());
        h.install_crx_bytes(RSA3, None).unwrap();
        let all = list(&mut h, 2);
        assert_eq!(all.len(), 1);
        let id = all[0]["id"].as_str().unwrap().to_string();
        assert_eq!((all[0]["enabled"].as_bool(), all[0]["type"].as_str()), (Some(true), Some("extension")));
        let fx = h.webstore_call(3, page, "webstorePrivate.getExtensionStatus", &[json!(id)]);
        assert_eq!(reply_of(&fx, 3), Some(CrxResult::ok(json!("enabled"))));
        let fx = h.webstore_call(4, page, "management.get", &[json!(id)]);
        assert!(matches!(reply_of(&fx, 4), Some(CrxResult::Ok(Some(v))) if v["id"] == json!(id)));
        let fx = h.webstore_call(5, page, "management.get", &[json!("b".repeat(32))]);
        assert!(matches!(reply_of(&fx, 5), Some(CrxResult::Err(_))));
        // Not from a foreign page.
        let fx = h.webstore_call(6, "https://evil.example/", "management.getAll", &[]);
        assert!(matches!(reply_of(&fx, 6), Some(CrxResult::Err(_))));
        // Disabled shows as such.
        let fx = h.webstore_call(7, page, "management.setEnabled", &[json!(id), json!(false)]);
        assert_eq!(reply_of(&fx, 7), Some(CrxResult::Ok(None)));
        let fx = h.webstore_call(8, page, "webstorePrivate.getExtensionStatus", &[json!(id)]);
        assert_eq!(reply_of(&fx, 8), Some(CrxResult::ok(json!("disabled"))));
        // Uninstall asks first; a refusal keeps it, a yes removes it.
        let fx = h.webstore_call(9, page, "management.uninstall", &[json!(id), json!({ "showConfirmDialog": true })]);
        assert!(fx.iter().any(|e| matches!(e, Effect::UninstallPrompt { call_id: 9, extension_id, .. } if *extension_id == id)));
        assert!(matches!(reply_of(&h.store_uninstall_done(9, &id, false), 9), Some(CrxResult::Err(_))));
        assert_eq!(list(&mut h, 10).len(), 1);
        assert_eq!(reply_of(&h.store_uninstall_done(9, &id, true), 9), Some(CrxResult::Ok(None)));
        assert!(list(&mut h, 11).is_empty());
        let fx = h.webstore_call(12, page, "webstorePrivate.getExtensionStatus", &[json!(id)]);
        assert_eq!(reply_of(&fx, 12), Some(CrxResult::ok(json!("installable"))));
    }

    #[test]
    fn a_store_install_raises_on_installed() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let fx = h.install_crx_bytes(RSA3, None).unwrap();
        let ev = fx.iter().find_map(|e| if let Effect::Router(RouterAction::DeliverRunning { name, args, .. }) = e { (name == "runtime.onInstalled").then(|| args.clone()) } else { None });
        assert_eq!(ev, Some(vec![json!({ "reason": "install" })]));
        assert!(fx.iter().any(|e| matches!(e, Effect::Router(RouterAction::StartWorker { .. }))), "the worker is woken to receive it");
    }

    fn open_ctx(h: &mut ExtensionHost, id: &str, n: u64, kind: ContextKind, cid: &str, url: &str, info: Value) {
        let fx = h.call(Call { id: n, extension_id: id.into(), context: ApiContext::new(kind, cid, url), method: json!("runtime.__openContext"), args: json!([info]) }, &NoTabs);
        assert!(reply_of(&fx, n).is_some_and(|r| r.is_ok()), "{fx:?}");
    }

    fn err_of(fx: &[Effect], n: u64) -> String {
        match reply_of(fx, n) {
            Some(CrxResult::Err(e)) => e,
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[test]
    fn content_scripts_user_scripts_and_web_pages_are_refused_privileged_apis() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({ "permissions": ["storage", "tabs", "alarms", "cookies"], "host_permissions": ["<all_urls>"] }));
        for kind in [ContextKind::ContentScript, ContextKind::UserScript, ContextKind::WebPage] {
            for (n, method, args) in [(1, "tabs.query", json!([{}])), (2, "alarms.getAll", json!([])), (3, "cookies.getAll", json!([{}])), (4, "permissions.getAll", json!([]))] {
                let fx = call(&mut h, &id, n, ctx(kind, "c"), method, args);
                assert!(err_of(&fx, n).contains("not available in this context"), "{kind:?} {method}");
            }
        }
        // what a content script may do: storage, and messaging back to its extension
        let fx = call(&mut h, &id, 5, ctx(ContextKind::ContentScript, "c"), "storage.local.get", json!([null]));
        assert!(reply_of(&fx, 5).is_some_and(|r| r.is_ok()));
        // a web page gets nothing, not even the plumbing of the page scripts
        let fx = call(&mut h, &id, 6, ctx(ContextKind::WebPage, "c"), "runtime.__openContext", json!([{}]));
        assert!(err_of(&fx, 6).contains("not available"));
        // while the same calls work from the background
        let fx = call(&mut h, &id, 7, ctx(ContextKind::Worker, "w"), "tabs.query", json!([{}]));
        assert!(reply_of(&fx, 7).is_some_and(|r| r.is_ok()));
    }

    #[test]
    fn arguments_are_checked_once_in_the_gate_and_legacy_mode_skips_it() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({ "permissions": ["alarms"] }));
        let fx = call(&mut h, &id, 1, ctx(ContextKind::Worker, "w"), "alarms.get", json!([5]));
        assert!(err_of(&fx, 1).contains("Error in invocation of alarms.get"));
        let fx = call(&mut h, &id, 2, ctx(ContextKind::Worker, "w"), "alarms.getAll", json!("not a list"));
        assert!(err_of(&fx, 2).contains("Error in invocation"));
        let d2 = tempfile::tempdir().unwrap();
        let mut cfg = HostConfig::new(d2.path());
        cfg.api_binder = false;
        let mut legacy = ExtensionHost::new(cfg);
        let (id, _, _) = dev_ext(&mut legacy, d2.path(), json!({ "permissions": ["alarms"] }));
        // the old installer sends the arguments as written; the method still guesses its optional leading name
        let fx = call(&mut legacy, &id, 1, ctx(ContextKind::Worker, "w"), "alarms.create", json!([{ "delayInMinutes": 1 }]));
        assert!(reply_of(&fx, 1).is_some_and(|r| r.is_ok()));
        assert!(legacy.page_script(&id, "worker", "w", None, 0).unwrap().contains("\"apiBinder\":false"));
    }

    #[test]
    fn unpacked_add_and_reload_raise_on_installed_and_the_loaded_events() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, dir, fx) = dev_ext(&mut h, d.path(), json!({}));
        let named = |fx: &[Effect], name: &str| fx.iter().find_map(|e| if let Effect::Router(RouterAction::DeliverRunning { name: n, args, .. }) = e { (n == name).then(|| args.clone()) } else { None });
        assert_eq!(named(&fx, "runtime.onInstalled"), Some(vec![json!({ "reason": "install" })]));
        assert_eq!(named(&fx, "runtime.onExtensionLoaded"), Some(vec![json!({ "reason": "install" })]));
        let fx = h.reload_unpacked(&dir);
        assert_eq!(named(&fx, "runtime.onInstalled"), Some(vec![json!({ "reason": "update", "previousVersion": "1.0" })]));
        assert_eq!(named(&fx, "runtime.onExtensionLoaded"), Some(vec![json!({ "reason": "reload" })]));
        // a plain start of the browser is neither
        let mut again = host(d.path());
        let fx = again.startup(vec![dir_of(d.path())], vec![], vec![]);
        assert!(named(&fx, "runtime.onInstalled").is_none());
        assert_eq!(named(&fx, "runtime.onExtensionLoaded"), Some(vec![json!({ "reason": "startup" })]));
        // enabling an extension again raises onEnabled
        h.set_enabled(&id, false);
        let fx = h.set_enabled(&id, true);
        assert!(named(&fx, "runtime.onEnabled").is_some());
    }

    #[test]
    fn only_events_the_worker_listens_to_wake_it() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({ "permissions": ["alarms", "tabs"] }));
        open_ctx(&mut h, &id, 1, ContextKind::Worker, "w", "", json!({}));
        // the worker registers one listener (the binder reports it), then stops
        let fx = call(&mut h, &id, 2, ctx(ContextKind::Worker, "w"), "__listen", json!([{ "event": "alarms.onAlarm", "listenerId": 1 }]));
        assert!(reply_of(&fx, 2).is_some_and(|r| r.is_ok()), "{fx:?}");
        let fx = h.context_closed("w");
        assert!(fx.iter().all(|e| !matches!(e, Effect::Router(_))));
        let starts = |fx: &[Effect]| fx.iter().filter(|e| matches!(e, Effect::Router(RouterAction::StartWorker { .. }))).count();
        h.out.emit(&id, "alarms.onAlarm", vec![json!({ "name": "a" })], true, true);
        assert_eq!(starts(&h.pumped()), 1, "listened to: the worker starts");
        h.out.emit(&id, "tabs.onCreated", vec![json!({ "id": 1 })], true, true);
        assert_eq!(starts(&h.pumped()), 0, "nobody listens to this one");
        // the binder's namespace refresh still reaches running contexts, listened to or not
        h.out.emit(&id, "permissions.onAdded", vec![json!({})], true, true);
        let fx = h.pumped();
        assert!(fx.iter().any(|e| matches!(e, Effect::Router(RouterAction::DeliverRunning { name, .. }) if name == "permissions.onAdded")));
        // an event the caller could not see is not accepted for listening
        let fx = call(&mut h, &id, 3, ctx(ContextKind::Worker, "w"), "__listen", json!([{ "event": "cookies.onChanged", "listenerId": 2 }]));
        assert!(err_of(&fx, 3).contains("permission"));
    }

    #[test]
    fn messages_to_another_extension_reach_its_external_events() {
        let d1 = tempfile::tempdir().unwrap();
        let d2 = tempfile::tempdir().unwrap();
        let mut h = host(d1.path());
        let (a, _, _) = dev_ext(&mut h, d1.path(), json!({ "name": "A" }));
        let (b, _, _) = dev_ext(&mut h, d2.path(), json!({ "name": "B" }));
        assert_ne!(a, b);
        open_ctx(&mut h, &a, 1, ContextKind::Worker, &format!("{a}:worker-1"), "", json!({}));
        open_ctx(&mut h, &b, 2, ContextKind::Worker, &format!("{b}:worker-2"), "", json!({}));
        let from_a = ApiContext::new(ContextKind::Worker, &format!("{a}:worker-1"), "");
        let fx = h.call(Call { id: 3, extension_id: a.clone(), context: from_a.clone(), method: json!("runtime.sendMessage"), args: json!([b, { "hi": 1 }, null]) }, &NoTabs);
        let delivered = fx.iter().any(|e| matches!(e, Effect::ToContext { context_id, name, .. } if *context_id == format!("{b}:worker-2") && name == "runtime.onMessageExternal"));
        assert!(delivered, "{fx:?}");
        // an extension that is not installed cannot be reached
        let fx = h.call(Call { id: 4, extension_id: a.clone(), context: from_a, method: json!("runtime.sendMessage"), args: json!(["c".repeat(32), "x", null]) }, &NoTabs);
        assert!(err_of(&fx, 4).contains("Receiving end does not exist"));
    }

    #[test]
    fn a_closed_extension_refuses_outsiders() {
        let d1 = tempfile::tempdir().unwrap();
        let d2 = tempfile::tempdir().unwrap();
        let mut h = host(d1.path());
        let (a, _, _) = dev_ext(&mut h, d1.path(), json!({}));
        let (b, _, _) = dev_ext(&mut h, d2.path(), json!({ "externally_connectable": { "ids": ["dddddddddddddddddddddddddddddddd"] } }));
        open_ctx(&mut h, &a, 1, ContextKind::Worker, &format!("{a}:worker-1"), "", json!({}));
        open_ctx(&mut h, &b, 2, ContextKind::Worker, &format!("{b}:worker-2"), "", json!({}));
        let fx = h.call(Call { id: 3, extension_id: a.clone(), context: ApiContext::new(ContextKind::Worker, &format!("{a}:worker-1"), ""), method: json!("runtime.connect"), args: json!([b, { "name": "x" }]) }, &NoTabs);
        assert!(err_of(&fx, 3).contains("Receiving end does not exist"));
    }

    #[test]
    fn the_sender_of_a_message_carries_the_full_tab_and_document() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({ "host_permissions": ["<all_urls>"] }));
        open_ctx(&mut h, &id, 1, ContextKind::Worker, "w", "", json!({}));
        open_ctx(&mut h, &id, 2, ContextKind::ContentScript, "cs", "https://a.test/page", json!({ "tabId": 7, "frameId": 0 }));
        let fx = call(&mut h, &id, 3, ApiContext::new(ContextKind::ContentScript, "cs", "https://a.test/page"), "runtime.sendMessage", json!([null, "ping", null]));
        let sender = fx.iter().find_map(|e| if let Effect::ToContext { name, args, .. } = e { (name == "runtime.onMessage").then(|| args[1].clone()) } else { None }).expect("delivered");
        assert_eq!(sender["tab"]["id"], 7);
        assert_eq!(sender["tab"]["title"], "A", "the full Tab, not a stub");
        assert_eq!(sender["origin"], "https://a.test");
        assert_eq!(sender["documentId"].as_str().map(str::len), Some(32));
    }

    #[test]
    fn get_contexts_tells_a_popup_from_a_tab() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({ "action": { "default_popup": "popup.html" } }));
        open_ctx(&mut h, &id, 1, ContextKind::ExtensionPage, &format!("{id}:page-4"), &format!("chrome-extension://{id}/popup.html"), json!({}));
        open_ctx(&mut h, &id, 2, ContextKind::ExtensionPage, &format!("{id}:page-5"), &format!("chrome-extension://{id}/options.html"), json!({ "tabId": 7 }));
        let fx = call(&mut h, &id, 3, ctx(ContextKind::Worker, "w"), "runtime.getContexts", json!([{}]));
        let Some(CrxResult::Ok(Some(Value::Array(list)))) = reply_of(&fx, 3) else { panic!("{fx:?}") };
        let kind_of = |suffix: &str| list.iter().find(|c| c["documentUrl"].as_str().is_some_and(|u| u.ends_with(suffix))).map(|c| (c["contextType"].clone(), c["tabId"].clone()));
        assert_eq!(kind_of("popup.html"), Some((json!("POPUP"), json!(-1))));
        assert_eq!(kind_of("options.html"), Some((json!("TAB"), json!(7))));
    }

    #[test]
    fn capture_and_language_are_typed_browser_operations() {
        let d = tempfile::tempdir().unwrap();
        let mut h = host(d.path());
        let (id, _, _) = dev_ext(&mut h, d.path(), json!({ "host_permissions": ["<all_urls>"] }));
        let fx = call(&mut h, &id, 1, ctx(ContextKind::Worker, "w"), "tabs.captureVisibleTab", json!([null, { "format": "png" }]));
        assert!(fx.iter().any(|e| matches!(e, Effect::Browser { op: BrowserOp::CaptureVisibleTab { tab_id: 7, format, .. }, .. } if format == "png")), "{fx:?}");
        assert!(reply_of(&fx, 1).is_none());
        let fx = h.browser_done(1, Ok(json!("data:image/png;base64,AAAA")));
        assert_eq!(reply_of(&fx, 1), Some(CrxResult::ok(json!("data:image/png;base64,AAAA"))));
        let fx = call(&mut h, &id, 2, ctx(ContextKind::Worker, "w"), "tabs.detectLanguage", json!([null]));
        assert!(fx.iter().any(|e| matches!(e, Effect::Browser { op: BrowserOp::DetectLanguage { tab_id: 7 }, .. })));
        assert_eq!(reply_of(&h.browser_done(2, Ok(json!("fr-CA"))), 2), Some(CrxResult::ok(json!("fr"))));
        let fx = call(&mut h, &id, 3, ctx(ContextKind::Worker, "w"), "tabs.detectLanguage", json!([null]));
        let _ = fx;
        assert_eq!(reply_of(&h.browser_done(3, Err("no frame".into())), 3), Some(CrxResult::ok(json!("und"))));
        // a missing tab is answered by the host, without bothering the app
        let fx = call(&mut h, &id, 4, ctx(ContextKind::Worker, "w"), "tabs.remove", json!([99]));
        assert_eq!(err_of(&fx, 4), "No tab with id: 99.");
        let fx = call(&mut h, &id, 5, ctx(ContextKind::Worker, "w"), "tabs.update", json!([null, { "url": "javascript:alert(1)" }]));
        assert!(err_of(&fx, 5).contains("can't do that"));
    }

    fn dir_of(root: &Path) -> String {
        root.join("dev").to_string_lossy().into_owned()
    }
}
