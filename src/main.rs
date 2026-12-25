use adblock::{
    Engine, FilterSet,
    content_blocking::{CbAction, CbRule, CbTrigger, CbType},
    lists::ParseOptions,
};
use gtk::prelude::*;
use log::{info, warn};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    ffi::CString,
    fs,
    future::Future,
    io::Read,
    path::{Path, PathBuf},
    pin::Pin,
    ptr::NonNull,
    rc::Rc,
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};
use tao::{
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoop},
    platform::unix::WindowExtUnix,
    window::{Fullscreen, WindowBuilder},
};
use url::Url;
use webkit2gtk::{
    WebViewExt,
    glib::{
        self,
        thread_guard::ThreadGuard,
        translate::{ToGlibPtr, from_glib_full},
    },
};
use wry::{
    PermissionKind, PermissionResponse, Rect, WebContext, WebView, WebViewBuilder,
    WebViewBuilderExtUnix, WebViewExtUnix,
    dpi::{LogicalPosition, LogicalSize},
};

mod library;
use library::{BrowserLibrary, ClosedTab, SessionTab, is_http_url};

const CHROME_HEIGHT: u32 = 136;
const HOME_URL: &str = "nova://start";
const HOME_HTML: &str = include_str!("home.html");
const CHROME_HTML: &str = include_str!("ui.html");
const SETTINGS_HTML: &str = include_str!("settings.html");
const LIBRARY_HTML: &str = include_str!("library.html");
const LOCALE_CATALOG: &str = include_str!("locales.json");
const SUPPORTED_LANGUAGES: &[&str] = &["en", "de", "fr", "es", "it", "nl", "pl", "pt"];

type SharedTabs = Rc<RefCell<Vec<BrowserTab>>>;
type SharedChrome = Rc<RefCell<Option<Rc<WebView>>>>;
type SharedStatus = Rc<RefCell<String>>;
type SharedSize = Rc<Cell<(u32, u32)>>;
type SharedActive = Rc<Cell<u64>>;
type SharedPrefs = Rc<RefCell<BrowserPrefs>>;
type SharedWebContext = Rc<RefCell<WebContext>>;
type SharedShield = Rc<RefCell<ShieldRuntime>>;
type SharedLibrary = Arc<Mutex<BrowserLibrary>>;

// webkit2gtk-rs 3.1.0 does not generate Rust wrappers for
// WebKitUserContentFilter(Store), and omits UserContentManager::add_filter.
// The corresponding C API is available with the v2_24 feature, so keep the
// small ownership wrappers here and call the documented FFI functions.
#[derive(Clone)]
struct UserContentFilterStore {
    object: glib::Object,
}

impl UserContentFilterStore {
    fn new(storage_path: &str) -> Self {
        let path = CString::new(storage_path).expect("filter store path contains NUL");
        let pointer =
            unsafe { webkit2gtk::ffi::webkit_user_content_filter_store_new(path.as_ptr()) };
        assert!(
            !pointer.is_null(),
            "WebKit could not create the NOVA Shield filter store"
        );
        let object = unsafe { from_glib_full(pointer as *mut glib::gobject_ffi::GObject) };
        Self { object }
    }

    fn save_future(
        &self,
        identifier: &str,
        source: &glib::Bytes,
    ) -> Pin<Box<dyn Future<Output = Result<Option<UserContentFilter>, glib::Error>> + 'static>>
    {
        let identifier = CString::new(identifier).expect("filter identifier contains NUL");
        let source = source.clone();
        Box::pin(webkit2gtk::gio::GioFuture::new(
            &self.object,
            move |object, cancellable, send| {
                let completion: FilterSaveCallback = Box::new(move |result| send.resolve(result));
                let callback: Box<ThreadGuard<FilterSaveCallback>> =
                    Box::new(ThreadGuard::new(completion));
                let user_data = Box::into_raw(callback) as glib::ffi::gpointer;
                // Give GLib's generic pointer conversion an explicit GObject target.
                // The cast to WebKitUserContentFilterStore happens only after the
                // Rust binding has selected the concrete GObject pointer type.
                let object_ptr: *mut glib::gobject_ffi::GObject =
                    <glib::Object as ToGlibPtr<'_, *mut glib::gobject_ffi::GObject>>::to_glib_none(
                        object,
                    )
                    .0;
                unsafe {
                    webkit2gtk::ffi::webkit_user_content_filter_store_save(
                        object_ptr as *mut webkit2gtk::ffi::WebKitUserContentFilterStore,
                        identifier.as_ptr(),
                        source.to_glib_none().0,
                        cancellable.to_glib_none().0,
                        Some(user_content_filter_store_save_trampoline::<FilterSaveCallback>),
                        user_data,
                    );
                }
            },
        ))
    }
}

type FilterSaveResult = Result<Option<UserContentFilter>, glib::Error>;
type FilterSaveCallback = Box<dyn FnOnce(FilterSaveResult) + 'static>;

struct UserContentFilter(NonNull<webkit2gtk::ffi::WebKitUserContentFilter>);

impl UserContentFilter {
    unsafe fn from_full(pointer: *mut webkit2gtk::ffi::WebKitUserContentFilter) -> Option<Self> {
        NonNull::new(pointer).map(Self)
    }

    fn as_ptr(&self) -> *mut webkit2gtk::ffi::WebKitUserContentFilter {
        self.0.as_ptr()
    }
}

impl Clone for UserContentFilter {
    fn clone(&self) -> Self {
        unsafe {
            webkit2gtk::ffi::webkit_user_content_filter_ref(self.as_ptr());
        }
        Self(self.0)
    }
}

impl Drop for UserContentFilter {
    fn drop(&mut self) {
        unsafe {
            webkit2gtk::ffi::webkit_user_content_filter_unref(self.as_ptr());
        }
    }
}

unsafe extern "C" fn user_content_filter_store_save_trampoline<P>(
    source_object: *mut glib::gobject_ffi::GObject,
    result: *mut webkit2gtk::gio::ffi::GAsyncResult,
    user_data: glib::ffi::gpointer,
) where
    P: FnOnce(Result<Option<UserContentFilter>, glib::Error>) + 'static,
{
    let mut error = std::ptr::null_mut();
    let filter = unsafe {
        webkit2gtk::ffi::webkit_user_content_filter_store_save_finish(
            source_object as *mut webkit2gtk::ffi::WebKitUserContentFilterStore,
            result,
            &mut error,
        )
    };
    let outcome = if error.is_null() {
        Ok(unsafe { UserContentFilter::from_full(filter) })
    } else {
        Err(unsafe { from_glib_full(error) })
    };
    let callback: Box<ThreadGuard<P>> = unsafe { Box::from_raw(user_data as *mut _) };
    let callback: P = callback.into_inner();
    callback(outcome);
}

#[derive(Clone)]
struct BrowserPrefs {
    compact_tabs: bool,
    bookmark_icons: bool,
    show_status: bool,
    start_fullscreen: bool,
    adblock_enabled: bool,
    adblock_mode: String,
    adblock_allowlist: String,
    custom_filter_rules: String,
    adblock_annoyances: bool,
    adblock_anti_adblock: bool,
    adblock_malware: bool,
    adblock_turtlecute_list: bool,
    block_popups: bool,
    language: String,
}

impl Default for BrowserPrefs {
    fn default() -> Self {
        Self {
            compact_tabs: false,
            bookmark_icons: true,
            show_status: true,
            start_fullscreen: true,
            adblock_enabled: true,
            adblock_mode: "balanced".to_string(),
            adblock_allowlist: String::new(),
            custom_filter_rules: String::new(),
            adblock_annoyances: false,
            adblock_anti_adblock: true,
            adblock_malware: true,
            adblock_turtlecute_list: false,
            block_popups: true,
            language: "en".to_string(),
        }
    }
}

fn prefs_path() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".config"))
        })?;
    Some(base.join("nova-browser").join("settings.json"))
}

fn load_preferences() -> BrowserPrefs {
    let mut prefs = BrowserPrefs::default();
    let Some(path) = prefs_path() else {
        return prefs;
    };
    let Ok(contents) = std::fs::read_to_string(path) else {
        return prefs;
    };
    let Ok(value) = serde_json::from_str::<Value>(&contents) else {
        return prefs;
    };
    prefs.compact_tabs = value
        .get("compact_tabs")
        .and_then(Value::as_bool)
        .unwrap_or(prefs.compact_tabs);
    prefs.bookmark_icons = value
        .get("bookmark_icons")
        .and_then(Value::as_bool)
        .unwrap_or(prefs.bookmark_icons);
    prefs.show_status = value
        .get("show_status")
        .and_then(Value::as_bool)
        .unwrap_or(prefs.show_status);
    prefs.start_fullscreen = value
        .get("start_fullscreen")
        .and_then(Value::as_bool)
        .unwrap_or(prefs.start_fullscreen);
    prefs.adblock_enabled = value
        .get("adblock_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(prefs.adblock_enabled);
    prefs.adblock_mode = value
        .get("adblock_mode")
        .and_then(Value::as_str)
        .filter(|mode| matches!(*mode, "balanced" | "strict"))
        .unwrap_or(&prefs.adblock_mode)
        .to_string();
    prefs.adblock_allowlist = value
        .get("adblock_allowlist")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    prefs.adblock_allowlist = sanitize_allowlist(&prefs.adblock_allowlist);
    prefs.custom_filter_rules = value
        .get("custom_filter_rules")
        .and_then(Value::as_str)
        .map(sanitize_custom_filter_rules)
        .unwrap_or_default();
    prefs.adblock_annoyances = value
        .get("adblock_annoyances")
        .and_then(Value::as_bool)
        .unwrap_or(prefs.adblock_annoyances);
    prefs.adblock_anti_adblock = value
        .get("adblock_anti_adblock")
        .and_then(Value::as_bool)
        .unwrap_or(prefs.adblock_anti_adblock);
    prefs.adblock_malware = value
        .get("adblock_malware")
        .and_then(Value::as_bool)
        .unwrap_or(prefs.adblock_malware);
    prefs.adblock_turtlecute_list = value
        .get("adblock_turtlecute_list")
        .and_then(Value::as_bool)
        .unwrap_or(prefs.adblock_turtlecute_list);
    prefs.block_popups = value
        .get("block_popups")
        .and_then(Value::as_bool)
        .unwrap_or(prefs.block_popups);
    prefs.language = value
        .get("language")
        .and_then(Value::as_str)
        .filter(|language| SUPPORTED_LANGUAGES.contains(language))
        .unwrap_or("en")
        .to_string();
    prefs
}

fn save_preferences(prefs: BrowserPrefs) {
    let Some(path) = prefs_path() else { return };
    if let Some(parent) = path.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            warn!("NOVA-Einstellungen konnten nicht angelegt werden: {err}");
            return;
        }
    }
    let value = json!({
        "compact_tabs": prefs.compact_tabs,
        "bookmark_icons": prefs.bookmark_icons,
        "show_status": prefs.show_status,
        "start_fullscreen": prefs.start_fullscreen,
        "adblock_enabled": prefs.adblock_enabled,
        "adblock_mode": prefs.adblock_mode,
        "adblock_allowlist": prefs.adblock_allowlist,
        "custom_filter_rules": prefs.custom_filter_rules,
        "adblock_annoyances": prefs.adblock_annoyances,
        "adblock_anti_adblock": prefs.adblock_anti_adblock,
        "adblock_malware": prefs.adblock_malware,
        "adblock_turtlecute_list": prefs.adblock_turtlecute_list,
        "block_popups": prefs.block_popups,
        "language": prefs.language,
    });
    match serde_json::to_string_pretty(&value) {
        Ok(contents) => {
            if let Err(err) = std::fs::write(path, contents) {
                warn!("NOVA-Einstellungen konnten nicht gespeichert werden: {err}");
            }
        }
        Err(err) => warn!("NOVA-Einstellungen konnten nicht serialisiert werden: {err}"),
    }
}

/// Stable, user-private WebKit profile directory.
/// Cookies, local storage, IndexedDB and other website data live here so
/// website sessions survive browser restarts and are shared by all normal tabs.
fn web_profile_directory() -> PathBuf {
    let directory = if let Some(custom) = std::env::var_os("NOVA_WEB_DATA_DIR") {
        PathBuf::from(custom)
    } else if let Some(xdg_data_home) = std::env::var_os("XDG_DATA_HOME") {
        PathBuf::from(xdg_data_home)
            .join("nova-browser")
            .join("webkit")
    } else if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("nova-browser")
            .join("webkit")
    } else {
        panic!("HOME oder XDG_DATA_HOME ist nicht gesetzt; NOVA kann kein Browserprofil anlegen");
    };

    std::fs::create_dir_all(&directory).unwrap_or_else(|err| {
        panic!(
            "NOVA-Browserprofil kann nicht angelegt werden ({}): {err}",
            directory.display()
        )
    });
    let directory = std::fs::canonicalize(&directory)
        .unwrap_or_else(|err| panic!("NOVA-Browserprofil kann nicht aufgelöst werden: {err}"));

    // Browserprofile enthalten Login-Cookies und andere sensible Sitzungsdaten.
    // Unter Linux sollen sie nur für den aktuellen Benutzer zugänglich sein.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) =
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
        {
            warn!(
                "Berechtigungen des NOVA-Browserprofils konnten nicht auf 0700 gesetzt werden: {err}"
            );
        }
    }

    directory
}

fn locale_catalog_json() -> String {
    let catalog: Value =
        serde_json::from_str(LOCALE_CATALOG).expect("NOVA locale catalog must be valid JSON");
    serde_json::to_string(&catalog).unwrap_or_else(|_| "{}".to_string())
}

fn localized_text(language: &str, key: &str) -> String {
    let catalog: Value = serde_json::from_str(LOCALE_CATALOG).unwrap_or(Value::Null);
    catalog
        .get(language)
        .and_then(|locale| locale.get(key))
        .and_then(Value::as_str)
        .or_else(|| {
            catalog
                .get("en")
                .and_then(|locale| locale.get(key))
                .and_then(Value::as_str)
        })
        .unwrap_or(key)
        .to_string()
}

fn localized_home_html(language: &str) -> String {
    let safe_language = if SUPPORTED_LANGUAGES.contains(&language) {
        language
    } else {
        "en"
    };
    HOME_HTML
        .replace("__NOVA_TRANSLATIONS__", &locale_catalog_json())
        .replace("__CURRENT_LANGUAGE__", safe_language)
}

fn localized_library_html(language: &str, section: &str) -> String {
    let safe_language = if SUPPORTED_LANGUAGES.contains(&language) {
        language
    } else {
        "en"
    };
    let safe_section = match section {
        "history" | "downloads" | "closed" | "permissions" => section,
        _ => "bookmarks",
    };
    LIBRARY_HTML
        .replace("__CURRENT_LANGUAGE__", safe_language)
        .replace("__START_SECTION__", safe_section)
}

fn update_language(prefs: &SharedPrefs, language: &str) -> Option<BrowserPrefs> {
    if !SUPPORTED_LANGUAGES.contains(&language) {
        return None;
    }
    let snapshot = {
        let mut current = prefs.borrow_mut();
        current.language = language.to_string();
        current.clone()
    };
    save_preferences(snapshot.clone());
    Some(snapshot)
}

fn apply_chrome_locale(chrome: &SharedChrome, language: &str) {
    let chrome_view = { chrome.borrow().clone() };
    if let Some(view) = chrome_view {
        let language_json =
            serde_json::to_string(language).unwrap_or_else(|_| "\"en\"".to_string());
        let script = format!("window.novaApplyLocale && window.novaApplyLocale({language_json});");
        if let Err(err) = view.evaluate_script(&script) {
            warn!("NOVA-Oberflächensprache konnte nicht angewendet werden: {err}");
        }
    }
}

fn settings_page_html(
    prefs: &BrowserPrefs,
    native_rule_count: usize,
    converted_filter_count: usize,
) -> String {
    SETTINGS_HTML
        .replace("__SHIELD_NATIVE_RULES__", &native_rule_count.to_string())
        .replace(
            "__SHIELD_CONVERTED_FILTERS__",
            &converted_filter_count.to_string(),
        )
        .replace(
            "__COMPACT_TABS__",
            if prefs.compact_tabs { "checked" } else { "" },
        )
        .replace(
            "__BOOKMARK_ICONS__",
            if prefs.bookmark_icons { "checked" } else { "" },
        )
        .replace(
            "__SHOW_STATUS__",
            if prefs.show_status { "checked" } else { "" },
        )
        .replace(
            "__START_FULLSCREEN__",
            if prefs.start_fullscreen {
                "checked"
            } else {
                ""
            },
        )
        .replace(
            "__ADBLOCK_ENABLED__",
            if prefs.adblock_enabled { "checked" } else { "" },
        )
        .replace(
            "__ADBLOCK_ANNOYANCES__",
            if prefs.adblock_annoyances {
                "checked"
            } else {
                ""
            },
        )
        .replace(
            "__ADBLOCK_ANTI_ADBLOCK__",
            if prefs.adblock_anti_adblock {
                "checked"
            } else {
                ""
            },
        )
        .replace(
            "__ADBLOCK_MALWARE__",
            if prefs.adblock_malware { "checked" } else { "" },
        )
        .replace(
            "__ADBLOCK_TURTLECUTE__",
            if prefs.adblock_turtlecute_list {
                "checked"
            } else {
                ""
            },
        )
        .replace(
            "__BLOCK_POPUPS__",
            if prefs.block_popups { "checked" } else { "" },
        )
        .replace(
            "__ADBLOCK_BALANCED__",
            if prefs.adblock_mode == "balanced" {
                "selected"
            } else {
                ""
            },
        )
        .replace(
            "__ADBLOCK_STRICT__",
            if prefs.adblock_mode == "strict" {
                "selected"
            } else {
                ""
            },
        )
        .replace(
            "__ADBLOCK_ALLOWLIST__",
            &escape_html(&prefs.adblock_allowlist),
        )
        .replace(
            "__ADBLOCK_CUSTOM_FILTERS__",
            &escape_html(&prefs.custom_filter_rules),
        )
        .replace("__NOVA_TRANSLATIONS__", &locale_catalog_json())
        .replace(
            "__CURRENT_LANGUAGE__",
            if SUPPORTED_LANGUAGES.contains(&prefs.language.as_str()) {
                &prefs.language
            } else {
                "en"
            },
        )
}

fn apply_chrome_preferences(chrome: &SharedChrome, prefs: &BrowserPrefs) {
    let chrome_view = { chrome.borrow().clone() };
    if let Some(view) = chrome_view {
        let payload = json!({
            "compactTabs": prefs.compact_tabs,
            "bookmarkIcons": prefs.bookmark_icons,
            "showStatus": prefs.show_status,
        });
        if let Ok(encoded) = serde_json::to_string(&payload) {
            let script =
                format!("window.novaApplyPreferences && window.novaApplyPreferences({encoded});");
            if let Err(err) = view.evaluate_script(&script) {
                warn!("NOVA-Oberflächeneinstellungen konnten nicht angewendet werden: {err}");
            }
        }
    }
}

fn set_preference(prefs: &SharedPrefs, chrome: &SharedChrome, key: &str, enabled: bool) {
    let snapshot = {
        let mut current = prefs.borrow_mut();
        match key {
            "compact_tabs" => current.compact_tabs = enabled,
            "bookmark_icons" => current.bookmark_icons = enabled,
            "show_status" => current.show_status = enabled,
            "start_fullscreen" => current.start_fullscreen = enabled,
            "adblock_enabled" => current.adblock_enabled = enabled,
            "adblock_annoyances" => current.adblock_annoyances = enabled,
            "adblock_anti_adblock" => current.adblock_anti_adblock = enabled,
            "adblock_malware" => current.adblock_malware = enabled,
            "adblock_turtlecute_list" => current.adblock_turtlecute_list = enabled,
            "block_popups" => current.block_popups = enabled,
            _ => {
                warn!("Unbekannte NOVA-Einstellung: {key}");
                return;
            }
        }
        current.clone()
    };
    save_preferences(snapshot.clone());
    apply_chrome_preferences(chrome, &snapshot);
}

const BALANCED_BLOCK_DOMAINS: &[&str] = &[
    "doubleclick.net",
    "googlesyndication.com",
    "googleadservices.com",
    "googletagservices.com",
    "adservice.google.com",
    "amazon-adsystem.com",
    "adnxs.com",
    "adsrvr.org",
    "adform.net",
    "adroll.com",
    "criteo.com",
    "taboola.com",
    "outbrain.com",
    "pubmatic.com",
    "rubiconproject.com",
    "openx.net",
    "casalemedia.com",
    "sharethrough.com",
    "smartadserver.com",
    "yieldmo.com",
    "moatads.com",
    "demdex.net",
    "scorecardresearch.com",
    "quantserve.com",
    "hotjar.com",
    "segment.io",
    "segment.com",
    "mixpanel.com",
    "optimizely.com",
    "bat.bing.com",
];

const STRICT_EXTRA_DOMAINS: &[&str] = &[
    "connect.facebook.net",
    "pixel.facebook.com",
    "analytics.twitter.com",
    "ads-twitter.com",
    "analytics.tiktok.com",
    "snap.licdn.com",
    "px.ads.linkedin.com",
    "ct.pinterest.com",
    "clarity.ms",
    "fullstory.com",
    "mouseflow.com",
    "branch.io",
    "amplitude.com",
];

fn sanitize_allowlist(raw: &str) -> String {
    let mut domains = Vec::new();
    for item in raw.split(|character| character == ',' || character == '\n' || character == ';') {
        let mut host = item.trim().to_ascii_lowercase();
        if let Some(rest) = host.strip_prefix("https://") {
            host = rest.to_string();
        } else if let Some(rest) = host.strip_prefix("http://") {
            host = rest.to_string();
        }
        host = host.split('/').next().unwrap_or("").to_string();
        host = host.split(':').next().unwrap_or("").to_string();
        host = host
            .trim_start_matches("*.")
            .trim_start_matches('.')
            .trim_end_matches('.')
            .to_string();

        let valid = !host.is_empty()
            && host.len() <= 253
            && host.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && label
                        .as_bytes()
                        .first()
                        .is_some_and(u8::is_ascii_alphanumeric)
                    && label
                        .as_bytes()
                        .last()
                        .is_some_and(u8::is_ascii_alphanumeric)
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            });
        if valid && !domains.iter().any(|existing| existing == &host) {
            domains.push(host);
        }
        if domains.len() >= 100 {
            break;
        }
    }
    domains.join("\n")
}

const MAX_CUSTOM_FILTER_BYTES: usize = 1024 * 1024;
const MAX_CUSTOM_FILTER_LINES: usize = 20_000;
const MAX_CUSTOM_FILTER_LINE_BYTES: usize = 4_096;

fn sanitize_custom_filter_rules(raw: &str) -> String {
    let mut output = String::new();
    for raw_line in raw.lines().take(MAX_CUSTOM_FILTER_LINES) {
        let line = raw_line.trim();
        if line.is_empty() || line.len() > MAX_CUSTOM_FILTER_LINE_BYTES {
            continue;
        }
        if line
            .chars()
            .any(|character| character.is_control() && character != '\t')
        {
            continue;
        }
        let is_comment = line.starts_with('!');
        let is_plain_host_rule = !line.contains(char::is_whitespace)
            && line.contains('.')
            && !line.contains('<')
            && !line.contains('>');
        let looks_like_rule = line.starts_with("||")
            || line.starts_with("@@")
            || line.starts_with('|')
            || line.starts_with('/')
            || line.contains("##")
            || line.contains("#@#")
            || is_plain_host_rule;
        if !is_comment && !looks_like_rule {
            continue;
        }
        let next_len = output.len().saturating_add(line.len()).saturating_add(1);
        if next_len > MAX_CUSTOM_FILTER_BYTES {
            break;
        }
        output.push_str(line);
        output.push('\n');
    }
    output
}

fn adblock_domains_for_mode(mode: &str) -> Vec<&'static str> {
    let mut domains = BALANCED_BLOCK_DOMAINS.to_vec();
    if mode == "strict" {
        domains.extend_from_slice(STRICT_EXTRA_DOMAINS);
    }
    domains
}

/// JavaScript fallback remains as a second layer for a few known hosts and APIs.
/// The primary blocker is now WebKit's native content-filter engine.
fn adblock_initialization_script(prefs: &BrowserPrefs) -> String {
    let config = json!({
        "enabled": prefs.adblock_enabled,
        "cosmeticEnabled": prefs.adblock_enabled,
        "blockPopups": prefs.block_popups,
        "domains": adblock_domains_for_mode(&prefs.adblock_mode),
        "allowlist": prefs.adblock_allowlist.lines().map(str::trim).filter(|s| !s.is_empty()).collect::<Vec<_>>(),
    });
    let config_json = serde_json::to_string(&config)
        .unwrap_or_else(|_| "{\"enabled\":false,\"domains\":[],\"allowlist\":[]}".to_string());

    format!(
        r#"
(() => {{
  const incoming = {config_json};
  // Keep the native new-window handler as the primary guard. Preserve the
  // original function so changing the popup preference takes effect live.
  if (typeof window.open === 'function') {{
    if (!window.__NOVA_ORIGINAL_OPEN__) {{
      Object.defineProperty(window, '__NOVA_ORIGINAL_OPEN__', {{
        value: window.open.bind(window), configurable: false
      }});
    }}
    window.open = incoming.blockPopups
      ? function() {{ return null; }}
      : window.__NOVA_ORIGINAL_OPEN__;
  }}
  const novaStartYoutubeHelper = () => {{
    const host = (location.hostname || '').toLowerCase();
    const allowed = incoming.allowlist.some(domain => host === domain || host.endsWith('.' + domain));
    if (!incoming.enabled || allowed || !/(^|\.)youtube\.com$/i.test(host) || window.__NOVA_YOUTUBE_SKIP_TIMER__) return;
    let wasAd = false;
    let originalRate = 1;
    const trySkipAd = () => {{
      const player = document.querySelector('.html5-video-player');
      if (!player) return;
      const video = player.querySelector('video');
      const skip = player.querySelector('.ytp-ad-skip-button, .ytp-skip-ad-button, .ytp-ad-skip-button-modern');
      if (skip && !skip.disabled && skip.getAttribute('aria-disabled') !== 'true') skip.click();
      const adShowing = player.classList.contains('ad-showing') || player.classList.contains('ad-interrupting');
      if (video && adShowing && !wasAd) {{
        originalRate = video.playbackRate || 1;
        wasAd = true;
        try {{ video.playbackRate = 8; }} catch (_) {{}}
      }} else if (video && !adShowing && wasAd) {{
        try {{ video.playbackRate = originalRate; }} catch (_) {{}}
        wasAd = false;
      }}
      player.querySelectorAll('.ytp-ad-overlay-close-button').forEach(button => button.click());
    }};
    window.__NOVA_YOUTUBE_SKIP_TIMER__ = setInterval(trySkipAd, 800);
  }};
  const key = '__NOVA_SHIELD_STATE__';
  const previous = window[key];
  if (previous) {{
    previous.config = incoming;
    const currentHost = (location.hostname || '').toLowerCase();
    const isAllowed = incoming.allowlist.some(domain => currentHost === domain || currentHost.endsWith('.' + domain));
    if ((!incoming.enabled || isAllowed) && window.__NOVA_YOUTUBE_SKIP_TIMER__) {{
      clearInterval(window.__NOVA_YOUTUBE_SKIP_TIMER__);
      window.__NOVA_YOUTUBE_SKIP_TIMER__ = null;
    }} else {{
      novaStartYoutubeHelper();
    }}
    try {{ previous.scan(document); if (previous.requestCosmetics) previous.requestCosmetics(); }} catch (_) {{}}
    return;
  }}
  const state = {{
    config: incoming,
    hostMatches(host, domain) {{ return host === domain || host.endsWith('.' + domain); }},
    pageIsAllowed() {{ const host = (location.hostname || '').toLowerCase(); return this.config.allowlist.some(domain => this.hostMatches(host, domain)); }},
    shouldBlock(rawUrl) {{
      if (!this.config.enabled || this.pageIsAllowed() || !rawUrl) return false;
      try {{ const url = new URL(String(rawUrl), location.href); if (!['http:','https:'].includes(url.protocol)) return false;
        const host = url.hostname.toLowerCase(), page = (location.hostname || '').toLowerCase();
        if (!host || !page || host === page || host.endsWith('.' + page) || page.endsWith('.' + host)) return false;
        return this.config.domains.some(domain => this.hostMatches(host, domain));
      }} catch (_) {{ return false; }}
    }},
    inspect(element) {{ if (!(element instanceof Element) || !this.config.enabled) return; const tag=element.tagName; const attr=tag==='LINK'?'href':'src'; if (!['SCRIPT','IFRAME','IMG','SOURCE','VIDEO','AUDIO','LINK'].includes(tag)) return; const val=element.getAttribute(attr); if (val && this.shouldBlock(val)) element.remove(); }},
    scan(root) {{ if (!this.config.enabled || !root) return; if (root instanceof Element) this.inspect(root); if (root.querySelectorAll) root.querySelectorAll('script[src],iframe[src],img[src],source[src],video[src],audio[src],link[href]').forEach(el=>this.inspect(el)); }},
    requestCosmetics() {{
      if (!this.config.enabled || !this.config.cosmeticEnabled || this.pageIsAllowed() || !['http:','https:'].includes(location.protocol)) {{
        const style=document.getElementById('__nova_shield_cosmetic_rules__');
        if(style) style.remove();
        return;
      }}
      try {{ window.ipc.postMessage(JSON.stringify({{action:'nova-cosmetic-resources',url:location.href}})); }} catch (_) {{}}
    }}
  }};
  window.__NOVA_SHIELD_APPLY_COSMETIC__ = function(selectors, replace=false) {{
    if (!Array.isArray(selectors)) return;
    const apply = () => {{
      if (!document.documentElement) {{ setTimeout(apply, 25); return; }}
      let style = document.getElementById('__nova_shield_cosmetic_rules__');
      if (!style && selectors.length) {{ style = document.createElement('style'); style.id='__nova_shield_cosmetic_rules__'; (document.head || document.documentElement).appendChild(style); }}
      if (!style) return;
      const current = new Set(replace ? [] : (style.textContent || '').split('\n').filter(Boolean));
      for (const selector of selectors) {{ if (typeof selector === 'string' && selector.length > 0 && selector.length < 2048) current.add(selector + ' {{ display:none !important; }}'); }}
      if (current.size) style.textContent = Array.from(current).join('\n'); else style.remove();
    }};
    apply();
  }};
  Object.defineProperty(window,key,{{value:state,configurable:false}});
  // Start the helper on first injection and clean it up on navigation.
  novaStartYoutubeHelper();
  window.addEventListener('pagehide', () => {{
    if (window.__NOVA_YOUTUBE_SKIP_TIMER__) clearInterval(window.__NOVA_YOUTUBE_SKIP_TIMER__);
    window.__NOVA_YOUTUBE_SKIP_TIMER__ = null;
  }}, {{once:true}});
  if (typeof window.fetch==='function') {{ const native=window.fetch.bind(window); window.fetch=function(input,init) {{ const url=typeof input==='string'||input instanceof URL?input:(input&&input.url); if(state.shouldBlock(url))return Promise.reject(new TypeError('Blocked by NOVA Shield')); return native(input,init); }}; }}
  if (window.XMLHttpRequest) {{ const open=XMLHttpRequest.prototype.open,send=XMLHttpRequest.prototype.send; XMLHttpRequest.prototype.open=function(method,url,...rest){{this.__novaShieldUrl=url;return open.call(this,method,url,...rest);}}; XMLHttpRequest.prototype.send=function(...args){{if(state.shouldBlock(this.__novaShieldUrl)){{try{{this.abort();}}catch(_){{}}return;}}return send.apply(this,args);}}; }}
  if (navigator.sendBeacon) {{ const beacon=navigator.sendBeacon.bind(navigator); try{{navigator.sendBeacon=(url,data)=>state.shouldBlock(url)?false:beacon(url,data);}}catch(_){{}} }}
  if (window.WebSocket) {{ const Native=window.WebSocket; try{{window.WebSocket=new Proxy(Native,{{construct(target,args,newTarget){{if(state.shouldBlock(args[0]))throw new DOMException('Blocked by NOVA Shield','SecurityError');return Reflect.construct(target,args,newTarget);}}}});}}catch(_){{}} }}
  if (window.EventSource) {{ const Native=window.EventSource; try{{window.EventSource=new Proxy(Native,{{construct(target,args,newTarget){{if(state.shouldBlock(args[0]))throw new DOMException('Blocked by NOVA Shield','SecurityError');return Reflect.construct(target,args,newTarget);}}}});}}catch(_){{}} }}
  if (window.MutationObserver && document) {{
    // Batch dynamic DOM scans instead of recursively walking every inserted
    // subtree inside each mutation callback. Native request filtering remains
    // the immediate layer; this bounded scan is only a fallback.
    const pendingNodes = new Set();
    let scanTimer = 0;
    const flushPendingScans = () => {{
      scanTimer = 0;
      let processed = 0;
      for (const node of pendingNodes) {{
        pendingNodes.delete(node);
        state.scan(node);
        processed += 1;
        if (processed >= 80) break;
      }}
      if (pendingNodes.size && !scanTimer) scanTimer = setTimeout(flushPendingScans, 60);
    }};
    const observer = new MutationObserver(records => {{
      for (const record of records) {{
        if (record.type === 'attributes') state.inspect(record.target);
        for (const node of record.addedNodes || []) {{
          if (pendingNodes.size < 500) pendingNodes.add(node);
        }}
      }}
      if (pendingNodes.size && !scanTimer) scanTimer = setTimeout(flushPendingScans, 50);
    }});
    observer.observe(document, {{subtree:true, childList:true, attributes:true, attributeFilter:['src','href']}});
    const initialResourceScan = () => state.scan(document);
    if (typeof window.requestIdleCallback === 'function') {{
      window.requestIdleCallback(initialResourceScan, {{timeout:1200}});
    }} else {{
      setTimeout(initialResourceScan, 80);
    }}
  }}
  // Ask the native adblock-rust engine for URL-specific and generic cosmetic
  // selectors. Generic class/id discovery is incremental and bounded to avoid
  // flooding the native IPC bridge on pages with very large DOM trees.
  const isTopFrame = (()=>{{try{{return window.top===window;}}catch(_){{return false;}}}})();
  if (isTopFrame && incoming.enabled && incoming.cosmeticEnabled && !state.pageIsAllowed() && window.ipc) {{
    const sentClasses=new Set(), sentIds=new Set(), pendingClasses=new Set(), pendingIds=new Set();
    let flushTimer=0;
    const addElement=(element)=>{{
      if (!(element instanceof Element)) return;
      for (const name of element.classList||[]) {{ if(name.length<100 && !sentClasses.has(name) && pendingClasses.size<5000) pendingClasses.add(name); }}
      if(element.id && element.id.length<120 && !sentIds.has(element.id) && pendingIds.size<5000) pendingIds.add(element.id);
    }};
    const flush=()=>{{
      flushTimer=0;
      if(!state.config.enabled || !state.config.cosmeticEnabled || state.pageIsAllowed()) {{ pendingClasses.clear(); pendingIds.clear(); return; }}
      const classes=Array.from(pendingClasses).slice(0,400), ids=Array.from(pendingIds).slice(0,400);
      classes.forEach(value=>{{pendingClasses.delete(value);sentClasses.add(value);}});
      ids.forEach(value=>{{pendingIds.delete(value);sentIds.add(value);}});
      if(classes.length||ids.length){{try{{window.ipc.postMessage(JSON.stringify({{action:'nova-cosmetic-generic',url:location.href,classes,ids}}));}}catch(_){{}}}}
      if(pendingClasses.size||pendingIds.size) schedule();
    }};
    const schedule=()=>{{if(!flushTimer)flushTimer=setTimeout(flush,180);}};
    try{{window.ipc.postMessage(JSON.stringify({{action:'nova-cosmetic-resources',url:location.href}}));}}catch(_){{}}
    const scanInitial=()=>{{
      const nodes=document.querySelectorAll('body *');
      for(let i=0;i<Math.min(nodes.length,3500);i++) addElement(nodes[i]);
      schedule();
    }};
    if(document.readyState==='loading') document.addEventListener('DOMContentLoaded',scanInitial,{{once:true}}); else scanInitial();
    const cosmeticObserver=new MutationObserver(records=>{{
      for(const record of records){{
        if(record.type==='attributes') addElement(record.target);
        for(const node of record.addedNodes||[]){{
          if(node instanceof Element){{addElement(node);const descendants=node.querySelectorAll?node.querySelectorAll('*'):[];for(let i=0;i<Math.min(descendants.length,120);i++)addElement(descendants[i]);}}
        }}
      }}
      schedule();
    }});
    cosmeticObserver.observe(document,{{subtree:true,childList:true,attributes:true,attributeFilter:['class','id']}});
  }}
}})();
"#
    )
}

const FILTER_LISTS: &[(&str, &str)] = &[
    ("easylist", "https://easylist.to/easylist/easylist.txt"),
    // AdGuard's uBlock-compatible Base and Tracking Protection subscriptions
    // broaden maintained network-filter coverage.
    (
        "adguard-base",
        "https://filters.adtidy.org/extension/ublock/filters/2.txt",
    ),
    (
        "adguard-tracking",
        "https://filters.adtidy.org/extension/ublock/filters/3.txt",
    ),
    (
        "easyprivacy",
        "https://easylist.to/easylist/easyprivacy.txt",
    ),
    (
        "easylist-germany",
        "https://easylist.to/easylistgermany/easylistgermany.txt",
    ),
    (
        "brave-unbreak",
        "https://raw.githubusercontent.com/brave/adblock-lists/master/brave-unbreak.txt",
    ),
    (
        "ublock-filters",
        "https://ublockorigin.github.io/uAssets/filters/filters.min.txt",
    ),
    (
        "ublock-privacy",
        "https://ublockorigin.github.io/uAssets/filters/privacy.min.txt",
    ),
    (
        "ublock-unbreak",
        "https://ublockorigin.github.io/uAssets/filters/unbreak.min.txt",
    ),
    (
        "ublock-badware",
        "https://ublockorigin.github.io/uAssets/filters/badware.txt",
    ),
    (
        "ublock-resource-abuse",
        "https://ublockorigin.github.io/uAssets/filters/resource-abuse.txt",
    ),
    (
        "ublock-annoyances",
        "https://ublockorigin.github.io/uAssets/filters/annoyances.txt",
    ),
    (
        "peter-lowe",
        "https://pgl.yoyo.org/adservers/serverlist.php?hostformat=adblockplus&showintro=0&mimetype=plaintext",
    ),
    (
        "fanboy-annoyance",
        "https://easylist.to/easylist/fanboy-annoyance.txt",
    ),
    (
        "easylist-cookie",
        "https://easylist-downloads.adblockplus.org/easylist-cookie.txt",
    ),
    (
        "antiadblock",
        "https://easylist-downloads.adblockplus.org/antiadblockfilters.txt",
    ),
    (
        "urlhaus",
        "https://urlhaus-filter.pages.dev/urlhaus-filter-ag-online.txt",
    ),
    // Optional third-party benchmark/community list. It is fetched at runtime only
    // when the user explicitly enables it; its CC BY-NC-SA 4.0 terms are separate
    // from NOVA's MIT-licensed source code.
    (
        "turtlecute-test",
        "https://adblock.turtlecute.org/d3host.adblock",
    ),
];
const FILTER_CACHE_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
// WebKit's content-blocker implementation has a finite per-filter rule budget.
// Keep a safety margin below the commonly documented 150,000-rule ceiling.
const MAX_WEBKIT_FILTER_RULES: usize = 140_000;

struct ShieldRuntime {
    store: UserContentFilterStore,
    filter: Option<UserContentFilter>,
    cache_dir: PathBuf,
    native_rule_count: usize,
    converted_filter_count: usize,
    cosmetic_engine: Option<Engine>,
}

fn filter_cache_directory() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .unwrap_or_else(|| std::env::temp_dir());
    base.join("nova-browser").join("filter-lists")
}

const MAX_FILTER_LIST_BYTES: usize = 40 * 1024 * 1024;

fn valid_filter_list(text: &str) -> bool {
    let header = text.trim_start_matches('\u{feff}').trim_start();
    if header.len() < 16 || header.len() > MAX_FILTER_LIST_BYTES {
        return false;
    }

    let normalized = header.to_ascii_lowercase();
    if normalized.starts_with("<!doctype html")
        || normalized.starts_with("<html")
        || normalized.starts_with("{")
    {
        return false;
    }

    // A title/header alone is not proof that the server returned a filter list.
    // Require at least one recognizable ABP/uBO rule, while allowing small
    // custom lists and raw lists without metadata headers.
    header.lines().take(5_000).any(|line| {
        let line = line.trim();
        !line.is_empty()
            && !line.starts_with('!')
            && (line.starts_with("||")
                || line.starts_with("@@")
                || line.starts_with('/')
                || line.contains("##")
                || line.contains("#@#"))
    })
}

fn download_filter_list(
    client: &reqwest::blocking::Client,
    name: &str,
    url: &str,
) -> Result<String, String> {
    let response = client
        .get(url)
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .send()
        .and_then(|response| response.error_for_status())
        .map_err(|err| format!("{name} download failed: {err}"))?;

    if response
        .content_length()
        .is_some_and(|length| length > MAX_FILTER_LIST_BYTES as u64)
    {
        return Err(format!("{name} exceeded the 40 MiB download limit"));
    }

    // Enforce the size limit while streaming as Content-Length may be missing
    // or inaccurate. This prevents a broken/malicious endpoint from allocating
    // unbounded memory before validation.
    let mut limited_response = response.take(MAX_FILTER_LIST_BYTES as u64 + 1);
    let mut body = Vec::new();
    limited_response
        .read_to_end(&mut body)
        .map_err(|err| format!("{name} download could not be read: {err}"))?;

    if body.len() > MAX_FILTER_LIST_BYTES {
        return Err(format!("{name} exceeded the 40 MiB download limit"));
    }

    let text = String::from_utf8(body)
        .map_err(|err| format!("{name} response is not valid UTF-8: {err}"))?;
    if !valid_filter_list(&text) {
        return Err(format!(
            "{name} returned content that did not look like a filter list"
        ));
    }
    Ok(text)
}

fn filter_list_is_fresh(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = metadata.modified() else {
        return false;
    };
    modified
        .elapsed()
        .map(|age| age < FILTER_CACHE_MAX_AGE)
        .unwrap_or(false)
        && metadata.len() > 0
}

/// Download stale lists concurrently. Existing cache files are never removed on failure,
/// so NOVA keeps using the last known-good rules when the network is unavailable.
fn refresh_filter_list_cache(cache_dir: &Path, prefs: &BrowserPrefs) {
    if let Err(err) = fs::create_dir_all(cache_dir) {
        warn!(
            "NOVA Shield cache directory unavailable ({}): {err}",
            cache_dir.display()
        );
        return;
    }

    let client = match reqwest::blocking::Client::builder()
        .user_agent(concat!(
            "NOVA Browser/",
            env!("CARGO_PKG_VERSION"),
            " (NOVA Shield filter updater)"
        ))
        .timeout(Duration::from_secs(12))
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            warn!("NOVA Shield HTTP client could not be created: {err}");
            return;
        }
    };

    let mut tasks = Vec::new();
    for (name, url) in FILTER_LISTS {
        // Keep optional built-in lists cached so they can be enabled instantly
        // from Settings. The separately licensed Turtlecute list is fetched
        // only after the user explicitly opts in.
        if *name == "turtlecute-test" && !prefs.adblock_turtlecute_list {
            continue;
        }
        let destination = cache_dir.join(format!("{name}.txt"));
        if filter_list_is_fresh(&destination) {
            continue;
        }
        let client = client.clone();
        let name = (*name).to_string();
        let url = (*url).to_string();
        tasks.push((
            name.clone(),
            std::thread::spawn(move || {
                download_filter_list(&client, &name, &url).and_then(|text| {
                    let temporary = destination.with_extension("txt.tmp");
                    fs::write(&temporary, text.as_bytes())
                        .and_then(|_| fs::rename(&temporary, &destination))
                        .map(|_| (name.clone(), text.len()))
                        .map_err(|err| format!("could not cache {name}: {err}"))
                })
            }),
        ));
    }

    for (name, task) in tasks {
        match task.join() {
            Ok(Ok((list_name, bytes))) => info!("NOVA Shield updated {list_name} ({bytes} bytes)"),
            Ok(Err(err)) => warn!("NOVA Shield: {err}; cached version will be used when available"),
            Err(_) => warn!("NOVA Shield updater thread for {name} panicked"),
        }
    }
}

fn selected_filter_lists(prefs: &BrowserPrefs) -> Vec<&'static str> {
    // Default core: EasyList + EasyPrivacy + uBlock's maintained default
    // network rules + compatibility lists. Advanced uBO scriptlets and
    // procedural rules that WebKit cannot express are safely ignored by the
    // native converter rather than executed as page scripts.
    let mut selected = vec![
        "easylist",
        "adguard-base",
        "adguard-tracking",
        "easyprivacy",
        "easylist-germany",
        "brave-unbreak",
        "ublock-filters",
        "ublock-privacy",
        "ublock-unbreak",
        "peter-lowe",
    ];
    if prefs.adblock_malware {
        selected.extend(["urlhaus", "ublock-badware", "ublock-resource-abuse"]);
    }
    if prefs.adblock_turtlecute_list {
        selected.push("turtlecute-test");
    }
    if prefs.adblock_anti_adblock {
        selected.push("antiadblock");
    }
    if prefs.adblock_annoyances || prefs.adblock_mode == "strict" {
        selected.extend(["fanboy-annoyance", "easylist-cookie", "ublock-annoyances"]);
    }
    selected
}

// The AdBlockTest site publishes these four exact compatibility rules in its
// own FAQ. Only the two cosmetic rules are scoped to that test hostname; the
// two request patterns validate that script-level filtering works.
const TURTLECUTE_COSMETIC_RULES: &str = r#"
adblock.turtlecute.org##.adbox.banner_ads.adsbox
adblock.turtlecute.org##.textads
"#;

const PRIORITY_AD_SCRIPT_RULES: &str = r#"
! NOVA targeted ad-script rules for common ad platforms and OEM advertising SDKs
||amazon-adsystem.com^$script,xmlhttprequest,third-party
||aax.amazon-adsystem.com^$script,xmlhttprequest,third-party
||connect.facebook.net/*/fbevents.js$script,third-party
||pixel.facebook.com^$script,xmlhttprequest,third-party
||www.facebook.com/tr?$image,xmlhttprequest,third-party
||ads-api.twitter.com^$script,xmlhttprequest,third-party
||ads-twitter.com^$script,xmlhttprequest,third-party
||analytics.twitter.com/i/adsct$xmlhttprequest,third-party
||analytics.tiktok.com^$script,xmlhttprequest,third-party
||business-api.tiktok.com^$xmlhttprequest,third-party
||ads.tiktok.com^$script,xmlhttprequest,third-party
||adtech.yahooinc.com^$script,xmlhttprequest,third-party
||ads.yahoo.com^$script,xmlhttprequest,third-party
||an.yandex.ru^$script,xmlhttprequest,third-party
||mc.yandex.ru^$script,xmlhttprequest,third-party
||unityads.unity3d.com^$script,xmlhttprequest,third-party
||auction.unityads.unity3d.com^$script,xmlhttprequest,third-party
||adserver.unityads.unity3d.com^$script,xmlhttprequest,third-party
||adsfs.oppomobile.com^$script,xmlhttprequest,third-party
||adx.ads.oppomobile.com^$script,xmlhttprequest,third-party
||ads.realme.com^$script,xmlhttprequest,third-party
||ad.realme.com^$script,xmlhttprequest,third-party
||globalapi.ad.xiaomi.com^$script,xmlhttprequest,third-party
||sdkconfig.ad.xiaomi.com^$script,xmlhttprequest,third-party
||api.ad.xiaomi.com^$script,xmlhttprequest,third-party
||data.mistat.xiaomi.com^$script,xmlhttprequest,third-party
||ads.huawei.com^$script,xmlhttprequest,third-party
||ads-drcn.platform.hicloud.com^$script,xmlhttprequest,third-party
||iadsdk.apple.com^$script,xmlhttprequest,third-party
||iadcontent.apple.com^$script,xmlhttprequest,third-party

! Minimal compatibility rules recommended by the AdBlockTest project.
/pagead.js$domain=adblock.turtlecute.org
/widget/ads.
"#;

fn build_filter_set(prefs: &BrowserPrefs, cache_dir: &Path) -> (FilterSet, usize) {
    let mut filter_set = FilterSet::new(true);
    let mut available_lists = 0usize;

    // Priority host and script rules are inserted before downloaded lists so
    // they are retained if WebKit's content-blocker rule budget is reached.
    let fallback_rules = adblock_domains_for_mode(&prefs.adblock_mode)
        .into_iter()
        .map(|domain| format!("||{domain}^"))
        .collect::<Vec<_>>()
        .join("\n");
    filter_set.add_filter_list(fallback_rules, ParseOptions::default());
    filter_set.add_filter_list(
        PRIORITY_AD_SCRIPT_RULES.to_string(),
        ParseOptions::default(),
    );

    // YouTube rules supplement EasyList. They only target known ad endpoints
    // and ad containers; never block googlevideo media segments.
    const YOUTUBE_RULES: &str = r#"
||youtube.com/pagead/$script,xmlhttprequest
||youtube.com/ptracking?$xmlhttprequest
||youtube.com/api/stats/ads?$xmlhttprequest
||youtube.com/get_midroll_info?$xmlhttprequest
youtube.com##.video-ads
youtube.com##.ytp-ad-module
youtube.com##.ytp-ad-overlay-container
youtube.com##.ytp-ad-overlay-slot
youtube.com##.ytp-ad-text-overlay
youtube.com##.ytp-ad-player-overlay
youtube.com##.ytp-ad-image-overlay
youtube.com##.ytp-ad-preview-container
youtube.com##.ytp-ad-action-interstitial
youtube.com##.ytp-ad-message-container
youtube.com##.ytp-ad-text
youtube.com##.ytd-display-ad-renderer
youtube.com##.ytd-ad-slot-renderer
youtube.com##.ytd-in-feed-ad-layout-renderer
youtube.com##.ytd-banner-promo-renderer
youtube.com##.ytd-promoted-sparkles-web-renderer
youtube.com##.ytd-promoted-video-renderer
"#;
    filter_set.add_filter_list(YOUTUBE_RULES.to_string(), ParseOptions::default());

    // User-supplied ABP/uBlock-compatible rules are inserted ahead of remote
    // subscriptions so they survive WebKit's bounded rule conversion budget.
    if !prefs.custom_filter_rules.is_empty() {
        filter_set.add_filter_list(prefs.custom_filter_rules.clone(), ParseOptions::default());
    }

    filter_set.add_filter_list(
        TURTLECUTE_COSMETIC_RULES.to_string(),
        ParseOptions::default(),
    );

    // Core lists precede security supplements and optional cosmetic lists.
    // Keep the list selection centralized so native network rules and the
    // in-page cosmetic engine always use the same subscriptions.
    for name in selected_filter_lists(prefs) {
        let path = cache_dir.join(format!("{name}.txt"));
        match fs::read_to_string(&path) {
            Ok(text) if valid_filter_list(&text) => {
                filter_set.add_filter_list(text, ParseOptions::default());
                available_lists += 1;
            }
            Ok(_) => warn!("NOVA Shield ignored invalid cached list {}", path.display()),
            Err(err) => warn!("NOVA Shield list {} unavailable: {err}", path.display()),
        }
    }

    (filter_set, available_lists)
}

fn compile_native_filter_json(
    prefs: &BrowserPrefs,
    cache_dir: &Path,
) -> Result<(Vec<u8>, usize, usize), String> {
    let (filter_set, available_lists) = build_filter_set(prefs, cache_dir);
    let (rules, converted_filters) = filter_set
        .into_content_blocking()
        .map_err(|_| "adblock-rust could not convert the filter set".to_string())?;

    // WebKit exceptions are appended after block rules. Keep them intact when
    // applying the safety cap, otherwise first-party document loads may break.
    let allowlisted: Vec<String> = prefs
        .adblock_allowlist
        .lines()
        .map(str::trim)
        .filter(|domain| !domain.is_empty())
        .map(|domain| {
            format!(
                "^https?://([^/]*\\.)?{}([/:?#]|$)",
                domain.replace('.', "\\.")
            )
        })
        .collect();
    let allowlist_rules = if allowlisted.is_empty() {
        Vec::new()
    } else {
        vec![CbRule {
            action: CbAction {
                typ: CbType::IgnorePreviousRules,
                selector: None,
            },
            trigger: CbTrigger {
                url_filter: ".*".to_string(),
                if_top_url: Some(allowlisted),
                ..CbTrigger::default()
            },
        }]
    };

    let mut block_rules = Vec::with_capacity(rules.len());
    let mut exception_rules = Vec::new();
    for rule in rules {
        if matches!(&rule.action.typ, &CbType::IgnorePreviousRules) {
            exception_rules.push(rule);
        } else {
            block_rules.push(rule);
        }
    }

    let reserved = exception_rules.len() + allowlist_rules.len();
    if reserved > MAX_WEBKIT_FILTER_RULES {
        return Err("NOVA Shield exception rules exceed the WebKit rule budget".to_string());
    }
    let block_budget = MAX_WEBKIT_FILTER_RULES - reserved;
    let dropped_rules = block_rules.len().saturating_sub(block_budget);
    if dropped_rules > 0 {
        warn!(
            "NOVA Shield is trimming {dropped_rules} low-priority rules to stay below WebKit's content-filter rule limit"
        );
        block_rules.truncate(block_budget);
    }

    let mut final_rules = block_rules;
    final_rules.extend(exception_rules);
    final_rules.extend(allowlist_rules);

    let native_count = final_rules.len();
    let converted_count = converted_filters.len();
    let bytes = serde_json::to_vec(&final_rules)
        .map_err(|err| format!("could not serialize WebKit rules: {err}"))?;
    if bytes.len() > 30 * 1024 * 1024 {
        return Err("compiled NOVA Shield rules exceed the 30 MiB safety limit".to_string());
    }
    info!(
        "NOVA Shield compiled {native_count} WebKit rules from {converted_count} convertible filters ({available_lists} upstream lists; {dropped_rules} rules trimmed)"
    );
    Ok((bytes, native_count, converted_count))
}

fn rebuild_native_filter(prefs: &BrowserPrefs, shield: &SharedShield) -> Result<usize, String> {
    let cache_dir = { shield.borrow().cache_dir.clone() };
    // Build the full adblock-rust engine as well as WebKit's native network
    // rules. The Engine supplies per-URL cosmetic filters and generic hide rules.
    let (cosmetic_filter_set, _) = build_filter_set(prefs, &cache_dir);
    let cosmetic_engine = Engine::new_with_filter_set(cosmetic_filter_set);
    let (json_bytes, rule_count, converted_count) = compile_native_filter_json(prefs, &cache_dir)?;
    let store = { shield.borrow().store.clone() };
    let bytes = webkit2gtk::glib::Bytes::from_owned(json_bytes);
    let filter = webkit2gtk::glib::MainContext::default()
        .block_on(store.save_future("nova-shield", &bytes))
        .map_err(|err| format!("WebKit could not compile NOVA Shield rules: {err}"))?
        .ok_or_else(|| "WebKit returned no compiled NOVA Shield filter".to_string())?;
    {
        let mut runtime = shield.borrow_mut();
        runtime.filter = Some(filter);
        runtime.native_rule_count = rule_count;
        runtime.converted_filter_count = converted_count;
        runtime.cosmetic_engine = Some(cosmetic_engine);
    }
    Ok(rule_count)
}

fn shield_rule_count(shield: &SharedShield) -> usize {
    shield.borrow().native_rule_count
}

fn shield_rule_stats(shield: &SharedShield) -> (usize, usize) {
    let runtime = shield.borrow();
    (runtime.native_rule_count, runtime.converted_filter_count)
}

fn create_shield_runtime(
    prefs: &BrowserPrefs,
    cache_dir: PathBuf,
    store_dir: PathBuf,
) -> SharedShield {
    if let Err(err) = fs::create_dir_all(&store_dir) {
        warn!(
            "NOVA Shield filter store directory could not be created ({}): {err}",
            store_dir.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&store_dir, fs::Permissions::from_mode(0o700));
    }
    let store_path = store_dir.to_string_lossy().to_string();
    let store = UserContentFilterStore::new(&store_path);
    let runtime = Rc::new(RefCell::new(ShieldRuntime {
        store,
        filter: None,
        cache_dir,
        native_rule_count: 0,
        converted_filter_count: 0,
        cosmetic_engine: None,
    }));
    if prefs.adblock_enabled {
        if let Err(err) = rebuild_native_filter(prefs, &runtime) {
            warn!("NOVA Shield native filter unavailable; JS fallback remains active: {err}");
        }
    }
    runtime
}

fn attach_native_filter(view: &Rc<WebView>, shield: &SharedShield, enabled: bool) {
    let filter = { shield.borrow().filter.clone() };
    let manager = view.webview().user_content_manager();
    if let Some(manager) = manager {
        // Select the WebKitUserContentManager pointer type explicitly; without
        // this annotation Rust cannot infer the generic ToGlibPtr target.
        let manager_ptr: *mut webkit2gtk::ffi::WebKitUserContentManager =
            <webkit2gtk::UserContentManager as ToGlibPtr<
                '_,
                *mut webkit2gtk::ffi::WebKitUserContentManager,
            >>::to_glib_none(&manager)
            .0;
        unsafe {
            webkit2gtk::ffi::webkit_user_content_manager_remove_all_filters(manager_ptr);
        }
        if enabled {
            if let Some(filter) = filter.as_ref() {
                unsafe {
                    webkit2gtk::ffi::webkit_user_content_manager_add_filter(
                        manager_ptr,
                        filter.as_ptr(),
                    );
                }
            }
        }
    } else {
        warn!("NOVA Shield: WebKit view has no UserContentManager");
    }
}

fn is_url_allowlisted(raw_url: &str, allowlist: &str) -> bool {
    let Ok(url) = Url::parse(raw_url) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    allowlist
        .lines()
        .map(str::trim)
        .filter(|domain| !domain.is_empty())
        .any(|domain| {
            host.eq_ignore_ascii_case(domain)
                || host.to_ascii_lowercase().ends_with(&format!(".{domain}"))
        })
}

fn page_view_and_url_for_id(tabs: &SharedTabs, id: u64) -> Option<(Rc<WebView>, String)> {
    let current_tabs = tabs.borrow();
    current_tabs
        .iter()
        .find(|tab| tab.id == id)
        .map(|tab| (Rc::clone(&tab.view), tab.url.clone()))
}

fn valid_cosmetic_page_url(raw_url: &str) -> bool {
    Url::parse(raw_url)
        .map(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
        .unwrap_or(false)
}

fn downloads_directory() -> PathBuf {
    if let Some(directory) = std::env::var_os("XDG_DOWNLOAD_DIR") {
        let path = PathBuf::from(directory);
        if path.is_absolute() {
            return path;
        }
    }

    let home = std::env::var_os("HOME").map(PathBuf::from);
    if let Some(home) = home.as_ref() {
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let user_dirs = config_home.join("user-dirs.dirs");
        if let Ok(contents) = fs::read_to_string(user_dirs) {
            for line in contents.lines() {
                let Some(value) = line.trim().strip_prefix("XDG_DOWNLOAD_DIR=") else {
                    continue;
                };
                let value = value.trim().trim_matches('"').trim_matches('\'');
                let expanded = value.replace("$HOME", &home.to_string_lossy());
                let path = PathBuf::from(expanded);
                if path.is_absolute() {
                    return path;
                }
            }
        }
        return home.join("Downloads");
    }

    std::env::temp_dir().join("NOVA Downloads")
}

fn safe_download_filename(suggested_path: &Path, source_url: &str) -> String {
    let suggested = suggested_path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty());
    let from_url = Url::parse(source_url)
        .ok()
        .and_then(|url| {
            url.path_segments()
                .and_then(|mut segments| segments.next_back())
                .map(str::to_string)
        })
        .filter(|name| !name.trim().is_empty());
    let candidate = suggested.or(from_url.as_deref()).unwrap_or("download");
    let sanitized: String = candidate
        .chars()
        .filter(|character| !character.is_control() && !matches!(character, '/' | '\\' | '\0'))
        .take(180)
        .collect();
    let sanitized = sanitized.trim().trim_matches('.');
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        "download".to_string()
    } else {
        sanitized.to_string()
    }
}

fn unique_download_path(directory: &Path, filename: &str) -> PathBuf {
    let first = directory.join(filename);
    if !first.exists() {
        return first;
    }

    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("download");
    let extension = path.extension().and_then(|value| value.to_str());
    for index in 1..=9_999 {
        let candidate_name = match extension {
            Some(extension) => format!("{stem} ({index}).{extension}"),
            None => format!("{stem} ({index})"),
        };
        let candidate = directory.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
    }
    directory.join(format!("download-{}.bin", std::process::id()))
}

fn download_destination_in(
    directory: &Path,
    source_url: &str,
    suggested_path: &Path,
) -> Result<PathBuf, String> {
    fs::create_dir_all(directory).map_err(|error| {
        format!(
            "could not create downloads directory {}: {error}",
            directory.display()
        )
    })?;
    let filename = safe_download_filename(suggested_path, source_url);
    Ok(unique_download_path(directory, &filename))
}

fn download_destination(source_url: &str, suggested_path: &Path) -> Result<PathBuf, String> {
    download_destination_in(&downloads_directory(), source_url, suggested_path)
}

/// Page WebViews execute untrusted website code, so their IPC bridge must never
/// expose browser-wide preferences or destructive actions to arbitrary origins.
fn page_ipc_action_allowed(raw_page_url: &str, action: &str) -> bool {
    let is_settings_page = raw_page_url == "nova://settings";
    let is_web_page = valid_cosmetic_page_url(raw_page_url);
    let parsed = Url::parse(raw_page_url);
    let is_internal_search_page = raw_page_url == HOME_URL
        || (!raw_page_url.trim().is_empty() && !raw_page_url.contains("://") && parsed.is_err());

    let is_home_page = raw_page_url == HOME_URL;
    let is_library_page = raw_page_url == "nova://library";
    match action {
        "nova-cosmetic-resources" | "nova-cosmetic-generic" => is_web_page,
        "search" | "search-suggestions" => is_internal_search_page,
        "home-ready" | "home-action" | "activate-tab" => is_home_page,
        "library-ready" | "library-action" => is_library_page,
        "set-preference"
        | "set-adblock-mode"
        | "set-adblock-allowlist"
        | "set-adblock-custom-filters"
        | "set-language"
        | "go-home"
        | "clear-data" => is_settings_page,
        _ => false,
    }
}

fn apply_cosmetic_selectors(view: &Rc<WebView>, selectors: &[String], replace: bool) {
    let Ok(payload) = serde_json::to_string(selectors) else {
        return;
    };
    let script = format!(
        "window.__NOVA_SHIELD_APPLY_COSMETIC__ && window.__NOVA_SHIELD_APPLY_COSMETIC__({payload}, {replace});"
    );
    if let Err(err) = view.evaluate_script(&script) {
        warn!("NOVA Shield cosmetic selectors could not be applied: {err}");
    }
}

fn apply_page_cosmetics(view: &Rc<WebView>, shield: &SharedShield, raw_url: &str) {
    if !valid_cosmetic_page_url(raw_url) {
        return;
    }
    let selectors = {
        let runtime = shield.borrow();
        let Some(engine) = runtime.cosmetic_engine.as_ref() else {
            return;
        };
        let resources = engine.url_cosmetic_resources(raw_url);
        resources
            .hide_selectors
            .into_iter()
            .take(5_000)
            .collect::<Vec<_>>()
    };
    apply_cosmetic_selectors(view, &selectors, true);
}

fn apply_generic_cosmetics(
    view: &Rc<WebView>,
    shield: &SharedShield,
    raw_url: &str,
    classes: &[String],
    ids: &[String],
) {
    if !valid_cosmetic_page_url(raw_url) || (classes.is_empty() && ids.is_empty()) {
        return;
    }
    let selectors = {
        let runtime = shield.borrow();
        let Some(engine) = runtime.cosmetic_engine.as_ref() else {
            return;
        };
        let resources = engine.url_cosmetic_resources(raw_url);
        if resources.generichide {
            Vec::new()
        } else {
            engine
                .hidden_class_id_selectors(classes, ids, &resources.exceptions)
                .into_iter()
                .take(2_000)
                .collect::<Vec<_>>()
        }
    };
    apply_cosmetic_selectors(view, &selectors, false);
}

fn apply_adblock_to_new_view(view: &Rc<WebView>, prefs: &BrowserPrefs, shield: &SharedShield) {
    let script = adblock_initialization_script(prefs);
    if let Err(err) = view.evaluate_script(&script) {
        warn!("NOVA Shield JavaScript fallback could not be initialized on a new tab: {err}");
    }
    attach_native_filter(view, shield, prefs.adblock_enabled);
}

fn refresh_adblock_filter(prefs: BrowserPrefs, tabs: &SharedTabs, shield: &SharedShield) {
    let views = {
        let current_tabs = tabs.borrow();
        current_tabs
            .iter()
            .map(|tab| Rc::clone(&tab.view))
            .collect::<Vec<_>>()
    };
    let script = adblock_initialization_script(&prefs);
    for view in views {
        if let Err(err) = view.evaluate_script(&script) {
            warn!("NOVA Shield fallback could not be updated on an open page: {err}");
        }
        attach_native_filter(&view, shield, prefs.adblock_enabled);
    }
    if prefs.adblock_enabled {
        info!(
            "NOVA Shield active · {} native WebKit content rules ({})",
            shield_rule_count(shield),
            prefs.adblock_mode
        );
    } else {
        info!("NOVA Shield is disabled");
    }
}

fn update_adblock_mode(prefs: &SharedPrefs, mode: &str) -> Option<BrowserPrefs> {
    if !matches!(mode, "balanced" | "strict") {
        return None;
    }
    let snapshot = {
        let mut current = prefs.borrow_mut();
        current.adblock_mode = mode.to_string();
        current.clone()
    };
    save_preferences(snapshot.clone());
    Some(snapshot)
}

fn update_adblock_allowlist(prefs: &SharedPrefs, allowlist: &str) -> BrowserPrefs {
    let snapshot = {
        let mut current = prefs.borrow_mut();
        current.adblock_allowlist = sanitize_allowlist(allowlist);
        current.clone()
    };
    save_preferences(snapshot.clone());
    snapshot
}

fn update_adblock_custom_filters(prefs: &SharedPrefs, rules: &str) -> BrowserPrefs {
    let snapshot = {
        let mut current = prefs.borrow_mut();
        current.custom_filter_rules = sanitize_custom_filter_rules(rules);
        current.clone()
    };
    save_preferences(snapshot.clone());
    snapshot
}

struct BrowserTab {
    id: u64,
    title: String,
    url: String,
    pinned: bool,
    group: String,
    view: Rc<WebView>,
}

fn persist_session(tabs: &SharedTabs, active: &SharedActive, library: &SharedLibrary) {
    let (snapshots, active_index) = {
        let current = tabs.borrow();
        let snapshots = current
            .iter()
            .map(|tab| {
                let is_web_page = is_http_url(&tab.url);
                let url = if is_web_page {
                    tab.url.clone()
                } else {
                    HOME_URL.to_string()
                };
                SessionTab {
                    url,
                    title: if is_web_page { tab.title.clone() } else { "New tab".to_string() },
                    pinned: tab.pinned,
                    group: tab.group.clone(),
                }
            })
            .collect::<Vec<_>>();
        let active_index = current.iter().position(|tab| tab.id == active.get()).unwrap_or(0);
        (snapshots, active_index)
    };
    if let Ok(mut data) = library.lock() {
        data.save_session(snapshots, active_index);
    }
}

fn search_suggestions(query: &str, library: &SharedLibrary) -> Vec<String> {
    let query = query.trim();
    if query.is_empty() || query.len() > 120 {
        return Vec::new();
    }
    library
        .lock()
        .map(|data| data.suggestions(query))
        .unwrap_or_default()
        .into_iter()
        .take(8)
        .collect()
}

fn remote_search_suggestions(query: String) -> Vec<String> {
    let query = query.trim().to_string();
    if query.is_empty() || query.len() > 120 {
        return Vec::new();
    }

    // Only contact the local NOVA Search/SearXNG service, never a third party.
    // This function is called from a worker thread so an unavailable local
    // service cannot stall GTK/WebKit's main loop while a user is typing.
    let base = std::env::var("NOVA_SEARCH_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:8080".to_string());
    let endpoint = format!("{}/autocompleter", base.trim_end_matches('/'));
    let remote = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(900))
        .user_agent("NOVA Browser/0.5.0")
        .build()
        .ok()
        .and_then(|client| client.get(endpoint).query(&[("q", &query)]).send().ok())
        .filter(|response| response.status().is_success())
        .and_then(|response| response.json::<Value>().ok())
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default();

    let mut suggestions = Vec::new();
    for item in remote {
        let value = item.as_str().or_else(|| item.get("value").and_then(Value::as_str));
        if let Some(value) = value {
            let value = value.trim();
            if !value.is_empty()
                && value.len() <= 160
                && !suggestions.iter().any(|entry| entry == value)
            {
                suggestions.push(value.to_string());
            }
        }
        if suggestions.len() >= 8 {
            break;
        }
    }
    suggestions
}

fn merge_search_suggestions(mut local: Vec<String>, remote: Vec<String>) -> Vec<String> {
    for value in remote {
        if !local.iter().any(|entry| entry == &value) {
            local.push(value);
        }
        if local.len() >= 8 {
            break;
        }
    }
    local.truncate(8);
    local
}

fn sync_bookmark_bar(chrome: &SharedChrome, library: &SharedLibrary) {
    let bookmarks = library
        .lock()
        .map(|data| serde_json::to_value(&data.bookmarks).unwrap_or(Value::Null))
        .unwrap_or(Value::Null);
    let Ok(payload) = serde_json::to_string(&bookmarks) else { return };
    let chrome_view = { chrome.borrow().clone() };
    if let Some(view) = chrome_view {
        let script = format!("window.novaLibrarySync && window.novaLibrarySync({payload});");
        let _ = view.evaluate_script(&script);
    }
}

fn home_payload_for_tab(
    tabs: &SharedTabs,
    library: &SharedLibrary,
    current_id: u64,
) -> Value {
    let mut payload = library.lock()
        .map(|data| data.home_payload())
        .unwrap_or(Value::Null);
    let mut open_tabs = {
        let current = tabs.borrow();
        current.iter()
            .filter(|tab| tab.id != current_id && is_http_url(&tab.url))
            .map(|tab| (tab.id, json!({"id": tab.id, "title": tab.title, "url": tab.url})))
            .collect::<Vec<_>>()
    };
    open_tabs.sort_by(|left, right| right.0.cmp(&left.0));
    let values = open_tabs.into_iter()
        .take(8)
        .map(|(_, value)| value)
        .collect::<Vec<_>>();
    if let Some(object) = payload.as_object_mut() {
        object.insert("openTabs".to_string(), Value::Array(values));
    }
    payload
}

fn sync_home_pages(tabs: &SharedTabs, library: &SharedLibrary) {
    let home_views = {
        let current = tabs.borrow();
        current.iter()
            .filter(|tab| tab.url == HOME_URL)
            .map(|tab| (tab.id, Rc::clone(&tab.view)))
            .collect::<Vec<_>>()
    };
    for (id, view) in home_views {
        let payload = home_payload_for_tab(tabs, library, id);
        let Ok(payload) = serde_json::to_string(&payload) else { continue };
        let script = format!("window.novaHomeData && window.novaHomeData({payload});");
        let _ = view.evaluate_script(&script);
    }
}

fn sync_library_pages(tabs: &SharedTabs, library: &SharedLibrary) {
    let payload = library.lock().map(|data| data.ui_payload()).unwrap_or(Value::Null);
    let Ok(payload) = serde_json::to_string(&payload) else { return };
    let views = {
        let current = tabs.borrow();
        current.iter()
            .filter(|tab| tab.url == "nova://library")
            .map(|tab| Rc::clone(&tab.view))
            .collect::<Vec<_>>()
    };
    let script = format!("window.novaLibraryRefresh && window.novaLibraryRefresh({payload});");
    for view in views {
        let _ = view.evaluate_script(&script);
    }
}

fn sync_bookmark_state(
    chrome: &SharedChrome,
    tabs: &SharedTabs,
    active: &SharedActive,
    library: &SharedLibrary,
) {
    let current_url = {
        let current = tabs.borrow();
        current.iter().find(|tab| tab.id == active.get()).map(|tab| tab.url.clone())
    }.unwrap_or_default();
    let saved = library.lock().map(|data| data.is_bookmarked(&current_url)).unwrap_or(false);
    let payload = json!({"saved": saved});
    if let Ok(payload) = serde_json::to_string(&payload) {
        let chrome_view = { chrome.borrow().clone() };
        if let Some(view) = chrome_view {
            let script = format!("window.novaBookmarkState && window.novaBookmarkState({payload});");
            let _ = view.evaluate_script(&script);
        }
    }
}

fn sync_shield_site_button(
    chrome: &SharedChrome,
    tabs: &SharedTabs,
    active: &SharedActive,
    prefs: &SharedPrefs,
) {
    let current_url = {
        let current = tabs.borrow();
        current.iter().find(|tab| tab.id == active.get()).map(|tab| tab.url.clone())
    }.unwrap_or_default();
    let host = Url::parse(&current_url).ok().and_then(|url| url.host_str().map(str::to_string)).unwrap_or_default();
    let snapshot = prefs.borrow().clone();
    let paused = !snapshot.adblock_enabled
        || (!host.is_empty() && is_url_allowlisted(&current_url, &snapshot.adblock_allowlist));
    let payload = json!({
        "host": host,
        "paused": paused,
        "globallyEnabled": snapshot.adblock_enabled
    });
    if let Ok(payload) = serde_json::to_string(&payload) {
        let chrome_view = { chrome.borrow().clone() };
        if let Some(view) = chrome_view {
            let script = format!("window.novaShieldSiteState && window.novaShieldSiteState({payload});");
            let _ = view.evaluate_script(&script);
        }
    }
}

fn toggle_site_shield(
    tabs: &SharedTabs,
    active: &SharedActive,
    prefs: &SharedPrefs,
    shield: &SharedShield,
    chrome: &SharedChrome,
    status: &SharedStatus,
) {
    let current_url = {
        let current = tabs.borrow();
        current.iter().find(|tab| tab.id == active.get()).map(|tab| tab.url.clone())
    }.unwrap_or_default();
    let Some(host) = Url::parse(&current_url).ok().and_then(|url| url.host_str().map(str::to_string)) else {
        return;
    };
    if !prefs.borrow().adblock_enabled {
        set_status(
            "NOVA Shield is disabled globally. Enable it in Settings first.",
            chrome, tabs, active, status,
        );
        sync_shield_site_button(chrome, tabs, active, prefs);
        return;
    }
    let mut domains = prefs.borrow().adblock_allowlist.lines()
        .map(str::trim).filter(|line| !line.is_empty()).map(str::to_string).collect::<Vec<_>>();
    let paused = domains.iter().any(|domain| domain.eq_ignore_ascii_case(&host));
    if paused {
        domains.retain(|domain| !domain.eq_ignore_ascii_case(&host));
    } else {
        domains.push(host.clone());
    }
    let snapshot = update_adblock_allowlist(prefs, &domains.join("\n"));
    if let Err(err) = rebuild_native_filter(&snapshot, shield) {
        warn!("NOVA Shield could not rebuild after a site exception change: {err}");
    }
    refresh_adblock_filter(snapshot.clone(), tabs, shield);
    let message = if paused {
        format!("NOVA Shield resumed on {host}")
    } else {
        format!("NOVA Shield paused on {host}")
    };
    set_status(message, chrome, tabs, active, status);
    sync_shield_site_button(chrome, tabs, active, prefs);
}

fn open_download_path(path: &str, reveal: bool) {
    let selected = PathBuf::from(path);
    let target = if reveal {
        selected.parent().map(Path::to_path_buf).unwrap_or(selected)
    } else {
        selected
    };
    if !target.exists() {
        warn!("NOVA download file does not exist: {}", target.display());
        return;
    }
    if let Err(err) = Command::new("xdg-open").arg(target).spawn() {
        warn!("Could not open download location: {err}");
    }
}

fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
    Rect {
        position: LogicalPosition::new(x, y).into(),
        size: LogicalSize::new(width.max(1), height.max(1)).into(),
    }
}

fn chrome_bounds(size: (u32, u32)) -> Rect {
    rect(0, 0, size.0, CHROME_HEIGHT.min(size.1).max(1))
}

fn page_bounds(size: (u32, u32)) -> Rect {
    rect(
        0,
        CHROME_HEIGHT,
        size.0,
        size.1.saturating_sub(CHROME_HEIGHT).max(1),
    )
}

enum AddressTarget {
    Web(Url),
    Search(String),
}

fn resolve_search_shortcut(input: &str) -> Option<Url> {
    let (shortcut, query) = input.trim().split_once(char::is_whitespace)?;
    let query = query.trim();
    if query.is_empty() || query.len() > 512 {
        return None;
    }
    let (base, parameter) = match shortcut.to_ascii_lowercase().as_str() {
        "!yt" => ("https://www.youtube.com/results", "search_query"),
        "!w" => ("https://en.wikipedia.org/w/index.php", "search"),
        "!gh" => ("https://github.com/search", "q"),
        "!r" => ("https://www.reddit.com/search/", "q"),
        _ => return None,
    };
    let mut url = Url::parse(base).ok()?;
    url.query_pairs_mut().append_pair(parameter, query);
    Some(url)
}

fn resolve_address(input: &str) -> Result<AddressTarget, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("Bitte eine Adresse oder einen Suchbegriff eingeben.".to_string());
    }
    if input.len() > 4096 {
        return Err("Die Eingabe ist zu lang.".to_string());
    }

    if let Some(url) = resolve_search_shortcut(input) {
        return Ok(AddressTarget::Web(url));
    }

    if input.starts_with("http://") || input.starts_with("https://") {
        let parsed = Url::parse(input).map_err(|_| "Ungültige Webadresse".to_string())?;
        if parsed.host_str().is_none() {
            return Err("Die Webadresse enthält keinen Hostnamen.".to_string());
        }
        return Ok(AddressTarget::Web(parsed));
    }

    if input.contains("://") {
        return Err("NOVA unterstützt in der Adressleiste nur HTTP und HTTPS.".to_string());
    }

    let looks_like_host = !input.chars().any(char::is_whitespace)
        && (input.contains('.')
            || input.starts_with("localhost")
            || input.starts_with("127.0.0.1")
            || input.starts_with("[::1]"));

    if looks_like_host {
        let url = Url::parse(&format!("https://{input}"))
            .map_err(|_| "Ungültiger Hostname.".to_string())?;
        return Ok(AddressTarget::Web(url));
    }

    Ok(AddressTarget::Search(input.to_string()))
}

fn resolve_address_localized(input: &str, language: &str) -> Result<AddressTarget, String> {
    resolve_address(input).map_err(|error| {
        let key = match error.as_str() {
            "Bitte eine Adresse oder einen Suchbegriff eingeben." => "address.empty",
            "Die Eingabe ist zu lang." => "address.too_long",
            "Ungültige Webadresse" => "address.invalid_web",
            "Die Webadresse enthält keinen Hostnamen." => "address.no_host",
            "NOVA unterstützt in der Adressleiste nur HTTP und HTTPS." => {
                "address.unsupported_scheme"
            }
            "Ungültiger Hostname." => "address.invalid_host",
            _ => return error,
        };
        localized_text(language, key)
    })
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn search_with_nova(query: &str) -> Result<Vec<Value>, String> {
    let base =
        std::env::var("NOVA_SEARCH_URL").unwrap_or_else(|_| "http://127.0.0.1:8080".to_string());
    let endpoint = format!("{}/search", base.trim_end_matches('/'));
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(8))
        .user_agent("NOVA Browser/0.5.0 (NOVA Search)")
        .build()
        .map_err(|err| format!("HTTP-Client konnte nicht gestartet werden: {err}"))?;

    let response = client
        .get(&endpoint)
        .query(&[("q", query), ("format", "json")])
        .send()
        .map_err(|err| {
            format!(
                "NOVA Search ist unter {base} nicht erreichbar. Starte zuerst ./start-search.fish. ({err})"
            )
        })?
        .error_for_status()
        .map_err(|err| format!("NOVA Search hat einen Fehler zurückgegeben: {err}"))?;

    let payload: Value = response
        .json()
        .map_err(|err| format!("NOVA Search lieferte keine gültige JSON-Antwort: {err}"))?;

    let results = payload
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            "Die Such-API ist nicht aktiviert. Prüfe search.formats in settings.yml.".to_string()
        })?;

    Ok(results.iter().take(30).cloned().collect())
}

fn search_page_html(query: &str, results: &[Value], language: &str) -> String {
    let query_html = escape_html(query);
    let lang = if SUPPORTED_LANGUAGES.contains(&language) {
        language
    } else {
        "en"
    };
    let search_label = escape_html(&localized_text(lang, "search.label"));
    let search_button = escape_html(&localized_text(lang, "search.button"));
    let results_word = escape_html(&localized_text(lang, "search.results"));
    let provider_text = escape_html(&localized_text(lang, "search.provider"));
    let footer_text = escape_html(&localized_text(lang, "search.footer"));
    let mut cards = String::new();

    for item in results {
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Untitled");
        let url = item.get("url").and_then(Value::as_str).unwrap_or("");
        let content = item.get("content").and_then(Value::as_str).unwrap_or("");
        let engine = item.get("engine").and_then(Value::as_str).unwrap_or("Web");
        let parsed = match Url::parse(url) {
            Ok(value) if matches!(value.scheme(), "http" | "https") => value,
            _ => continue,
        };
        let host = parsed.host_str().unwrap_or(url);
        cards.push_str(&format!(
            r#"<article class="result"><div class="source">{}</div><a class="result-title" href="{}">{}</a><p>{}</p><div class="url">{}</div></article>"#,
            escape_html(engine), escape_html(url), escape_html(title), escape_html(content), escape_html(host)
        ));
    }

    if cards.is_empty() {
        cards.push_str(&format!(
            r#"<div class="empty"><div class="empty-icon">⌕</div><h2>{}</h2><p>{}</p></div>"#,
            escape_html(&localized_text(lang, "search.no_results")),
            escape_html(&localized_text(lang, "search.no_results_desc")),
        ));
    }

    format!(
        r#"<!doctype html>
<html lang="{lang}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{query_html} – NOVA Search</title>
<style>
:root{{color-scheme:dark;--bg:#0b111c;--panel:#121d2d;--line:rgba(166,192,228,.13);--text:#edf4ff;--muted:#91a4bf;--teal:#81e4d7;--blue:#92aaff;font-family:Inter,ui-sans-serif,system-ui,sans-serif}}*{{box-sizing:border-box}}html,body{{margin:0;min-height:100%;background:radial-gradient(ellipse at 50% 0%,#1a2a43 0%,#0b111c 570px);color:var(--text)}}body{{padding:38px 26px 60px}}.wrap{{max-width:900px;margin:0 auto}}.brand{{display:flex;align-items:center;gap:10px;margin-bottom:26px}}.mark{{width:35px;height:35px;border-radius:11px;display:grid;place-items:center;background:linear-gradient(140deg,#8fe5d6,#91aaff);color:#13273a;font-weight:900;font-size:19px}}.brand strong{{font-size:17px;letter-spacing:2px}}.brand span{{color:var(--teal);font-size:12px;letter-spacing:1.6px;margin-left:4px}}form{{height:56px;display:flex;gap:12px;align-items:center;padding:0 10px 0 17px;border-radius:16px;background:#142236;border:1px solid rgba(155,189,233,.2);box-shadow:0 12px 45px rgba(0,0,0,.2)}}form input{{flex:1;min-width:0;background:transparent;border:0;outline:0;color:var(--text);font:inherit;font-size:15px}}form button{{height:39px;padding:0 17px;border:0;border-radius:11px;background:linear-gradient(130deg,#8fe5d6,#9aafff);color:#102334;font-weight:750;cursor:pointer}}.meta{{color:#8398b5;font-size:12px;margin:24px 0 18px}}.result{{padding:17px 0 19px;border-bottom:1px solid var(--line);max-width:780px}}.source{{color:#8ba3c1;font-size:11px;text-transform:uppercase;letter-spacing:1px;margin-bottom:7px}}.result-title{{color:#9fe8de;font-size:19px;font-weight:650;text-decoration:none}}.result-title:hover{{text-decoration:underline;color:#c0fff5}}.result p{{color:#b4c2d5;font-size:13px;line-height:1.65;margin:8px 0}}.url{{color:#728ba9;font-size:11px}}.empty{{padding:65px 20px;text-align:center;color:#8da2bf}}.empty-icon{{font-size:42px;color:var(--teal)}}.empty h2{{color:var(--text);font-size:20px}}footer{{color:#60748f;font-size:11px;margin-top:35px}}@media(max-width:600px){{body{{padding:24px 15px}}.result-title{{font-size:17px}}}}
</style></head><body><main class="wrap"><div class="brand"><div class="mark">N</div><div><strong>NOVA</strong><span>SEARCH</span></div></div>
<form id="search-form"><input id="q" name="q" value="{query_html}" aria-label="{search_label}" autocomplete="off"><button type="submit">{search_button}</button></form>
<div class="meta">{count} {results_word} · {provider_text}</div>{cards}<footer>{footer_text}</footer></main>
<script>document.getElementById('search-form').addEventListener('submit',e=>{{e.preventDefault();const q=document.getElementById('q').value.trim();if(q&&window.ipc)window.ipc.postMessage(JSON.stringify({{action:'search',value:q}}));}});</script></body></html>"#,
        lang = lang,
        query_html = query_html,
        search_label = search_label,
        search_button = search_button,
        count = results.len(),
        results_word = results_word,
        provider_text = provider_text,
        cards = cards,
        footer_text = footer_text,
    )
}

fn search_error_html(query: &str, _error: &str, language: &str) -> String {
    let lang = if SUPPORTED_LANGUAGES.contains(&language) {
        language
    } else {
        "en"
    };
    let error_html = escape_html(&localized_text(lang, "search.error_generic"));
    let title = escape_html(&localized_text(lang, "search.not_started_title"));
    let desc = escape_html(&localized_text(lang, "search.not_started_desc"));
    let retry = escape_html(&localized_text(lang, "search.retry"));
    format!(
        r#"<!doctype html><html lang="{lang}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>NOVA Search</title><style>
:root{{color-scheme:dark;font-family:Inter,system-ui,sans-serif;background:#0b111c;color:#edf4ff}}body{{margin:0;min-height:100vh;display:grid;place-items:center;background:radial-gradient(ellipse at 50% 5%,#1a2a43,#0b111c 70%)}}main{{width:min(650px,calc(100% - 36px));padding:38px;border:1px solid #2a3a50;border-radius:22px;background:#121d2d;text-align:center}}.mark{{font-size:42px;color:#81e4d7;font-weight:900}}h1{{margin:8px 0}}p{{color:#a7b8cf;line-height:1.6}}code{{display:block;margin:20px 0;padding:14px;border-radius:10px;background:#0b1421;color:#9fe8de}}button{{padding:12px 20px;border:0;border-radius:10px;background:linear-gradient(130deg,#8fe5d6,#9aafff);font-weight:750;cursor:pointer}}</style></head><body><main><div class="mark">N</div><h1>{title}</h1><p>{error_html}</p><code>./start-search.fish</code><p>{desc}</p><button onclick="if(window.ipc)window.ipc.postMessage(JSON.stringify({{action:'search',value:{query_json}}}))">{retry}</button></main></body></html>"#,
        lang = lang,
        title = title,
        error_html = error_html,
        desc = desc,
        retry = retry,
        query_json = serde_json::to_string(query).unwrap_or_else(|_| "\"\"".to_string()),
    )
}

fn navigate_tab(
    id: u64,
    input: &str,
    tabs: &SharedTabs,
    active: &SharedActive,
    chrome: &SharedChrome,
    status: &SharedStatus,
    prefs: &SharedPrefs,
    library: &SharedLibrary,
) {
    let language = { prefs.borrow().language.clone() };
    let target = match resolve_address_localized(input, &language) {
        Ok(target) => target,
        Err(err) => {
            set_status(err, chrome, tabs, active, status);
            return;
        }
    };
    let view = tabs
        .borrow()
        .iter()
        .find(|tab| tab.id == id)
        .map(|tab| Rc::clone(&tab.view));
    let Some(view) = view else { return };

    match target {
        AddressTarget::Web(url) => {
            if let Err(err) = view.load_url(url.as_str()) {
                set_status(
                    format!(
                        "{}: {err}",
                        localized_text(&language, "status.navigation_failed")
                    ),
                    chrome,
                    tabs,
                    active,
                    status,
                );
            } else {
                if let Some(tab) = tabs.borrow_mut().iter_mut().find(|tab| tab.id == id) {
                    tab.url = url.to_string();
                }
                persist_session(tabs, active, library);
                set_status(
                    format!(
                        "{} {}",
                        localized_text(&language, "status.opening"),
                        url.host_str().unwrap_or("website")
                    ),
                    chrome,
                    tabs,
                    active,
                    status,
                );
            }
        }
        AddressTarget::Search(query) => {
            if let Ok(mut data) = library.lock() {
                data.record_search(&query);
            }
            if let Some(tab) = tabs.borrow_mut().iter_mut().find(|tab| tab.id == id) {
                tab.title = format!("{} – Searching", query);
                tab.url = query.clone();
            }
            sync_chrome(chrome, tabs, active, status);

            // Search in a worker so a missing local SearXNG service never
            // freezes the GTK/WebKit UI while the request is pending.
            let (sender, receiver) = std::sync::mpsc::channel();
            let worker_query = query.clone();
            let worker_spawned = std::thread::Builder::new()
                .name("nova-search".to_string())
                .spawn(move || {
                    let result = search_with_nova(&worker_query);
                    let _ = sender.send(result);
                });

            if let Err(err) = worker_spawned {
                warn!("NOVA Search worker could not start: {err}");
                set_status(
                    "NOVA Search could not start",
                    chrome,
                    tabs,
                    active,
                    status,
                );
                return;
            }

            set_status(
                "Searching with NOVA Search…",
                chrome,
                tabs,
                active,
                status,
            );

            let view_for_search = Rc::clone(&view);
            let tabs_for_search = Rc::clone(tabs);
            let active_for_search = Rc::clone(active);
            let chrome_for_search = Rc::clone(chrome);
            let status_for_search = Rc::clone(status);
            let library_for_search = Arc::clone(library);
            let query_for_search = query.clone();
            let language_for_search = language.clone();

            glib::timeout_add_local(Duration::from_millis(40), move || {
                match receiver.try_recv() {
                    Ok(Ok(results)) => {
                        let request_is_current = {
                            let current = tabs_for_search.borrow();
                            current.iter().find(|tab| tab.id == id)
                                .map(|tab| tab.url == query_for_search)
                                .unwrap_or(false)
                        };
                        if !request_is_current {
                            return glib::ControlFlow::Break;
                        }
                        let html = search_page_html(&query_for_search, &results, &language_for_search);
                        if let Err(err) = view_for_search.load_html(&html) {
                            set_status(
                                format!("{}: {err}", localized_text(&language_for_search, "status.search_results_failed")),
                                &chrome_for_search, &tabs_for_search, &active_for_search, &status_for_search,
                            );
                            return glib::ControlFlow::Break;
                        }
                        if let Some(tab) = tabs_for_search.borrow_mut().iter_mut().find(|tab| tab.id == id) {
                            tab.title = format!("{} – NOVA Search", query_for_search);
                            tab.url = query_for_search.clone();
                        }
                        persist_session(&tabs_for_search, &active_for_search, &library_for_search);
                        set_status(
                            format!(
                                "NOVA Search · {} {}",
                                results.len(),
                                localized_text(&language_for_search, "search.results")
                            ),
                            &chrome_for_search, &tabs_for_search, &active_for_search, &status_for_search,
                        );
                        glib::ControlFlow::Break
                    }
                    Ok(Err(err)) => {
                        let request_is_current = {
                            let current = tabs_for_search.borrow();
                            current.iter().find(|tab| tab.id == id)
                                .map(|tab| tab.url == query_for_search)
                                .unwrap_or(false)
                        };
                        if !request_is_current {
                            return glib::ControlFlow::Break;
                        }
                        warn!("NOVA Search failed; opening the web-search fallback: {err}");
                        let mut fallback = match Url::parse("https://duckduckgo.com/") {
                            Ok(url) => url,
                            Err(parse_err) => {
                                set_status(
                                    format!("NOVA Search unavailable: {parse_err}"),
                                    &chrome_for_search, &tabs_for_search, &active_for_search, &status_for_search,
                                );
                                return glib::ControlFlow::Break;
                            }
                        };
                        fallback.query_pairs_mut().append_pair("q", &query_for_search);
                        match view_for_search.load_url(fallback.as_str()) {
                            Ok(()) => {
                                if let Some(tab) = tabs_for_search.borrow_mut().iter_mut().find(|tab| tab.id == id) {
                                    tab.title = format!("{} – Web Search", query_for_search);
                                    tab.url = fallback.to_string();
                                }
                                persist_session(&tabs_for_search, &active_for_search, &library_for_search);
                                set_status(
                                    "NOVA Search offline · using web-search fallback",
                                    &chrome_for_search, &tabs_for_search, &active_for_search, &status_for_search,
                                );
                            }
                            Err(load_err) => {
                                let html = search_error_html(&query_for_search, &err, &language_for_search);
                                let _ = view_for_search.load_html(&html);
                                set_status(
                                    localized_text(&language_for_search, "status.search_unavailable"),
                                    &chrome_for_search, &tabs_for_search, &active_for_search, &status_for_search,
                                );
                                warn!("Web-search fallback also failed: {load_err}");
                            }
                        }
                        glib::ControlFlow::Break
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        set_status(
                            "NOVA Search worker stopped unexpectedly",
                            &chrome_for_search, &tabs_for_search, &active_for_search, &status_for_search,
                        );
                        glib::ControlFlow::Break
                    }
                }
            });
        },
    }
}

fn current_tab_index(tabs: &[BrowserTab], active_id: u64) -> Option<usize> {
    tabs.iter().position(|tab| tab.id == active_id)
}

fn sync_chrome(
    chrome: &SharedChrome,
    tabs: &SharedTabs,
    active: &SharedActive,
    status: &SharedStatus,
) {
    let payload = {
        let tabs = tabs.borrow();
        let active_id = active.get();
        let items: Vec<Value> = tabs
            .iter()
            .map(|tab| {
                json!({
                    "id": tab.id,
                    "title": tab.title,
                    "url": tab.url,
                    "active": tab.id == active_id,
                    "pinned": tab.pinned,
                    "group": tab.group
                })
            })
            .collect();
        let current = tabs.iter().find(|tab| tab.id == active_id);
        json!({
            "tabs": items,
            "active": active_id,
            "address": current.map(|tab| tab.url.clone()).unwrap_or_default(),
            "status": status.borrow().as_str()
        })
    };

    // WebView-Handle aus dem RefCell kopieren, bevor JavaScript ausgeführt wird.
    // evaluate_script kann Ereignisse auslösen; deshalb keinen RefCell-Borrow
    // über einen Aufruf in GTK/WebKit hinweg offen halten.
    let chrome_view = { chrome.borrow().clone() };
    if let Some(view) = chrome_view {
        if let Ok(encoded) = serde_json::to_string(&payload) {
            let script = format!("window.novaSync && window.novaSync({encoded});");
            if let Err(err) = view.evaluate_script(&script) {
                warn!("NOVA-Oberfläche konnte nicht aktualisiert werden: {err}");
            }
        }
    }
}

fn set_status(
    value: impl Into<String>,
    chrome: &SharedChrome,
    _tabs: &SharedTabs,
    _active: &SharedActive,
    status: &SharedStatus,
) {
    let value = value.into();
    *status.borrow_mut() = value.clone();

    // Status changes are frequent (loading, navigation, downloads). Updating
    // them must not serialize and rebuild the complete tab strip each time.
    let chrome_view = { chrome.borrow().clone() };
    if let Some(view) = chrome_view {
        if let Ok(encoded) = serde_json::to_string(&value) {
            let script = format!("window.novaStatus && window.novaStatus({encoded});");
            if let Err(err) = view.evaluate_script(&script) {
                warn!("NOVA-Status konnte nicht aktualisiert werden: {err}");
            }
        }
    }
}

fn set_video_fullscreen(
    entering: bool,
    window: &Rc<tao::window::Window>,
    fullscreen: &Rc<Cell<bool>>,
    video_fullscreen: &Rc<Cell<bool>>,
    restore_fullscreen: &Rc<Cell<bool>>,
    size: &SharedSize,
    tabs: &SharedTabs,
    active: &SharedActive,
    chrome: &SharedChrome,
) {
    if entering {
        if video_fullscreen.replace(true) {
            return;
        }

        restore_fullscreen.set(fullscreen.get());
        if !fullscreen.get() {
            window.set_fullscreen(Some(Fullscreen::Borderless(None)));
            fullscreen.set(true);
        }

        let chrome_view = { chrome.borrow().clone() };
        if let Some(view) = chrome_view {
            let _ = view.set_visible(false);
        }

        let current_size = size.get();
        let active_id = active.get();
        let active_view = {
            let current_tabs = tabs.borrow();
            current_tabs
                .iter()
                .find(|tab| tab.id == active_id)
                .map(|tab| Rc::clone(&tab.view))
        };
        if let Some(view) = active_view {
            let _ = view.set_bounds(rect(0, 0, current_size.0, current_size.1));
            let _ = view.focus();
        }
        info!("Webseiten-Vollbild aktiviert");
    } else {
        if !video_fullscreen.replace(false) {
            return;
        }

        let current_size = size.get();
        let chrome_view = { chrome.borrow().clone() };
        if let Some(view) = chrome_view {
            let _ = view.set_bounds(chrome_bounds(current_size));
            let _ = view.set_visible(true);
        }

        let page_views = {
            let current_tabs = tabs.borrow();
            current_tabs
                .iter()
                .map(|tab| Rc::clone(&tab.view))
                .collect::<Vec<_>>()
        };
        for view in page_views {
            let _ = view.set_bounds(page_bounds(current_size));
        }

        if !restore_fullscreen.get() {
            window.set_fullscreen(None);
            window.set_maximized(true);
            fullscreen.set(false);
        } else {
            fullscreen.set(true);
        }
        info!("Webseiten-Vollbild beendet");
    }
}

fn load_home_page(
    id: u64,
    tabs: &SharedTabs,
    active: &SharedActive,
    chrome: &SharedChrome,
    status: &SharedStatus,
    prefs: &SharedPrefs,
) {
    let view = {
        let current_tabs = tabs.borrow();
        current_tabs
            .iter()
            .find(|tab| tab.id == id)
            .map(|tab| Rc::clone(&tab.view))
    };
    let language = { prefs.borrow().language.clone() };
    if let Some(view) = view {
        let _ = view.load_html(&localized_home_html(&language));
    }
    if let Some(tab) = tabs.borrow_mut().iter_mut().find(|tab| tab.id == id) {
        tab.title = localized_text(&language, "chrome.new_tab");
        tab.url = HOME_URL.to_string();
    }
    if active.get() == id {
        set_status(
            localized_text(&language, "chrome.home"),
            chrome,
            tabs,
            active,
            status,
        );
    }
}

fn make_page_view(
    id: u64,
    web_context: &mut WebContext,
    fixed: &gtk::Fixed,
    initial_size: (u32, u32),
    tabs: &SharedTabs,
    active: &SharedActive,
    chrome: &SharedChrome,
    status: &SharedStatus,
    prefs: &SharedPrefs,
    window: &Rc<tao::window::Window>,
    fullscreen: &Rc<Cell<bool>>,
    video_fullscreen: &Rc<Cell<bool>>,
    restore_fullscreen: &Rc<Cell<bool>>,
    size: &SharedSize,
    shield: &SharedShield,
    library: &SharedLibrary,
) -> wry::Result<Rc<WebView>> {
    let page_origin = Arc::new(Mutex::new(String::new()));
    let tabs_for_navigation = Rc::clone(tabs);
    let active_for_navigation = Rc::clone(active);
    let chrome_for_navigation = Rc::clone(chrome);
    let status_for_navigation = Rc::clone(status);
    let prefs_for_navigation = Rc::clone(prefs);
    let tabs_for_title = Rc::clone(tabs);
    let active_for_title = Rc::clone(active);
    let chrome_for_title = Rc::clone(chrome);
    let status_for_title = Rc::clone(status);
    let tabs_for_load = Rc::clone(tabs);
    let active_for_load = Rc::clone(active);
    let chrome_for_load = Rc::clone(chrome);
    let status_for_load = Rc::clone(status);
    let prefs_for_load = Rc::clone(prefs);
    let library_for_load = Arc::clone(library);
    let permission_origin_for_navigation = Arc::clone(&page_origin);
    let library_for_navigation = Arc::clone(library);

    let page_prefs = { prefs.borrow().clone() };
    let page_language = page_prefs.language.clone();
    let shield_script = adblock_initialization_script(&page_prefs);
    let builder = WebViewBuilder::new_with_web_context(web_context)
        .with_initialization_script_for_main_only(shield_script, false)
        .with_html(localized_home_html(&page_language))
        .with_bounds(page_bounds(initial_size))
        .with_focused(false)
        .with_clipboard(true)
        .with_devtools(true)
        .with_permission_handler({
            let permission_origin = Arc::clone(&page_origin);
            let permission_library = Arc::clone(library);
            move |kind| {
                let origin = permission_origin
                    .lock()
                    .map(|value| value.clone())
                    .unwrap_or_default();
                if origin.is_empty() {
                    return PermissionResponse::Deny;
                }
                let kind_key = format!("{kind:?}");
                if let Some(saved) = permission_library
                    .lock()
                    .ok()
                    .and_then(|data| data.permission(&origin, &kind_key))
                {
                    return if saved { PermissionResponse::Allow } else { PermissionResponse::Deny };
                }

                let label = match kind {
                    PermissionKind::Microphone => "Mikrofon",
                    PermissionKind::Camera => "Kamera",
                    PermissionKind::Geolocation => "Standort",
                    PermissionKind::Notifications => "Benachrichtigungen",
                    PermissionKind::ClipboardRead => "Zwischenablage lesen",
                    PermissionKind::DisplayCapture => "Bildschirmfreigabe",
                    PermissionKind::Midi => "MIDI-Geräte",
                    PermissionKind::Sensors => "Sensoren",
                    PermissionKind::MediaKeySystemAccess => "geschützte Medien",
                    PermissionKind::LocalFonts => "lokale Schriftarten",
                    PermissionKind::WindowManagement => "Fensterverwaltung",
                    PermissionKind::PointerLock => "Mauszeiger-Steuerung",
                    PermissionKind::AutomaticDownloads => "automatische Downloads",
                    PermissionKind::FileSystemAccess => "Dateisystemzugriff",
                    PermissionKind::Autoplay => "automatische Medienwiedergabe",
                    _ => "eine Browser-Berechtigung",
                };
                let message = format!("{origin} möchte auf {label} zugreifen.");
                // Wry dispatches WebKitGTK permission requests from the GTK
                // main loop. A native modal dialog keeps the decision local.
                let dialog = gtk::MessageDialog::new(
                    None::<&gtk::Window>,
                    gtk::DialogFlags::MODAL,
                    gtk::MessageType::Question,
                    gtk::ButtonsType::None,
                    &message,
                );
                dialog.set_title("NOVA · Website-Berechtigung");
                dialog.add_button("Einmal blockieren", gtk::ResponseType::Reject);
                dialog.add_button("Immer blockieren", gtk::ResponseType::No);
                dialog.add_button("Einmal erlauben", gtk::ResponseType::Accept);
                dialog.add_button("Immer erlauben", gtk::ResponseType::Yes);
                let response = dialog.run();
                dialog.close();

                match response {
                    gtk::ResponseType::Accept => PermissionResponse::Allow,
                    gtk::ResponseType::Yes => {
                        if let Ok(mut data) = permission_library.lock() {
                            data.set_permission(&origin, &kind_key, true);
                        }
                        PermissionResponse::Allow
                    }
                    gtk::ResponseType::No => {
                        if let Ok(mut data) = permission_library.lock() {
                            data.set_permission(&origin, &kind_key, false);
                        }
                        PermissionResponse::Deny
                    }
                    _ => PermissionResponse::Deny,
                }
            }
        })
        .with_new_window_req_handler({
            let popup_prefs = Rc::clone(prefs);
            move |_url, _features| {
                if popup_prefs.borrow().block_popups {
                    wry::NewWindowResponse::Deny
                } else {
                    wry::NewWindowResponse::Allow
                }
            }
        })
        .with_download_started_handler({
            let download_library = Arc::clone(library);
            let download_tabs = Rc::clone(tabs);
            move |url, path| {
                match download_destination(&url, path) {
                    Ok(destination) => {
                        info!("NOVA download started: {} -> {}", url, destination.display());
                        *path = destination.clone();
                        if let Ok(mut data) = download_library.lock() {
                            data.record_download_started(&url, &destination.to_string_lossy());
                        }
                        sync_library_pages(&download_tabs, &download_library);
                        true
                    }
                    Err(error) => {
                        warn!("NOVA download rejected: {error}");
                        false
                    }
                }
            }
        })
        .with_download_completed_handler({
            let download_library = Arc::clone(library);
            let download_tabs = Rc::clone(tabs);
            move |url, path, success| {
                let path_text = path.as_ref().map(|value| value.to_string_lossy().to_string());
                if let Ok(mut data) = download_library.lock() {
                    data.record_download_finished(&url, path_text.as_deref(), success);
                }
                sync_library_pages(&download_tabs, &download_library);
                if success {
                    if let Some(path) = path {
                        info!("NOVA download completed: {} -> {}", url, path.display());
                    } else {
                        info!("NOVA download completed: {url}");
                    }
                } else {
                    warn!("NOVA download failed: {url}");
                }
            }
        })
        .with_navigation_handler(move |url| {
            let parsed = Url::parse(&url);
            let allowed = parsed
                .as_ref()
                .map(|parsed| matches!(parsed.scheme(), "http" | "https" | "about"))
                .unwrap_or(false);

            if allowed {
                if let Ok(mut origin) = permission_origin_for_navigation.lock() {
                    *origin = parsed
                        .as_ref()
                        .ok()
                        .filter(|value| matches!(value.scheme(), "http" | "https"))
                        .map(|value| value.origin().ascii_serialization())
                        .unwrap_or_default();
                }
                // load_html() uses about:blank internally. Do not let that
                // implementation URL overwrite NOVA's virtual nova://start
                // marker: the page IPC handler uses it to authorize the
                // built-in start-page search while rejecting website IPC.
                if parsed
                    .as_ref()
                    .map(|parsed| matches!(parsed.scheme(), "http" | "https"))
                    .unwrap_or(false)
                {
                    if let Some(tab) = tabs_for_navigation
                        .borrow_mut()
                        .iter_mut()
                        .find(|tab| tab.id == id)
                    {
                        tab.url = url.clone();
                    }
                    persist_session(&tabs_for_navigation, &active_for_navigation, &library_for_navigation);
                }
                if active_for_navigation.get() == id {
                    let language = { prefs_for_navigation.borrow().language.clone() };
                    *status_for_navigation.borrow_mut() = format!("{} · {url}", localized_text(&language, "status.loading"));
                    sync_chrome(
                        &chrome_for_navigation,
                        &tabs_for_navigation,
                        &active_for_navigation,
                        &status_for_navigation,
                    );
                    sync_shield_site_button(
                        &chrome_for_navigation,
                        &tabs_for_navigation,
                        &active_for_navigation,
                        &prefs_for_navigation,
                    );
                    sync_bookmark_state(
                        &chrome_for_navigation,
                        &tabs_for_navigation,
                        &active_for_navigation,
                        &library_for_navigation,
                    );
                }
            }
            allowed
        })
        .with_document_title_changed_handler(move |title| {
            if !title.trim().is_empty() {
                if let Some(tab) = tabs_for_title
                    .borrow_mut()
                    .iter_mut()
                    .find(|tab| tab.id == id)
                {
                    tab.title = title;
                }
                if active_for_title.get() == id {
                    sync_chrome(
                        &chrome_for_title,
                        &tabs_for_title,
                        &active_for_title,
                        &status_for_title,
                    );
                }
            }
        })
        .with_on_page_load_handler(move |event, url| {
            if matches!(event, wry::PageLoadEvent::Finished) {
                let visit = {
                    let current = tabs_for_load.borrow();
                    current.iter().find(|tab| tab.id == id)
                        .map(|tab| (tab.url.clone(), tab.title.clone()))
                };
                if let Some((visited_url, title)) = visit {
                    if is_http_url(&visited_url) {
                        if let Ok(mut data) = library_for_load.lock() {
                            data.record_history(&visited_url, &title);
                        }
                        sync_home_pages(&tabs_for_load, &library_for_load);
                    }
                }
            }
            if active_for_load.get() == id {
                let language = { prefs_for_load.borrow().language.clone() };
                *status_for_load.borrow_mut() = format!("{} · {url}", localized_text(&language, "status.page_ready"));
                sync_chrome(
                    &chrome_for_load,
                    &tabs_for_load,
                    &active_for_load,
                    &status_for_load,
                );
            }
        })
        .with_ipc_handler({
            let tabs_for_page_ipc = Rc::clone(tabs);
            let active_for_page_ipc = Rc::clone(active);
            let chrome_for_page_ipc = Rc::clone(chrome);
            let status_for_page_ipc = Rc::clone(status);
            let prefs_for_page_ipc = Rc::clone(prefs);
            let shield_for_page_ipc = Rc::clone(shield);
            let library_for_page_ipc = Arc::clone(library);
            let size_for_page_ipc = Rc::clone(size);
            let video_fullscreen_for_page_ipc = Rc::clone(video_fullscreen);
            move |request| {
                let message: Value = match serde_json::from_str(request.body()) {
                    Ok(value) => value,
                    Err(err) => {
                        warn!("Ungültige Seitennachricht: {err}");
                        return;
                    }
                };
                let action = message.get("action").and_then(Value::as_str).unwrap_or("");
                let page_url = {
                    tabs_for_page_ipc
                        .borrow()
                        .iter()
                        .find(|tab| tab.id == id)
                        .map(|tab| tab.url.clone())
                        .unwrap_or_default()
                };
                if !page_ipc_action_allowed(&page_url, action) {
                    warn!("Ignored page IPC action from an unauthorized page context: {action}");
                    return;
                }

                match action {
                    "home-ready" => {
                        let payload = home_payload_for_tab(
                            &tabs_for_page_ipc, &library_for_page_ipc, id,
                        );
                        if let (Some((view, _)), Ok(encoded)) = (
                            page_view_and_url_for_id(&tabs_for_page_ipc, id),
                            serde_json::to_string(&payload),
                        ) {
                            let script = format!("window.novaHomeData && window.novaHomeData({encoded});");
                            let _ = view.evaluate_script(&script);
                        }
                    }
                    "home-action" => {
                        let raw = message.get("value").and_then(Value::as_str).unwrap_or("{}");
                        let payload = serde_json::from_str::<Value>(raw).unwrap_or(Value::Null);
                        let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
                        match action {
                            "add-shortcut" => {
                                let title = payload.get("title").and_then(Value::as_str).unwrap_or("");
                                let url = payload.get("url").and_then(Value::as_str).unwrap_or("");
                                if let Ok(mut data) = library_for_page_ipc.lock() {
                                    if !data.add_home_shortcut(title, url) {
                                        warn!("NOVA home shortcut was not saved; check URL and the 16-shortcut limit");
                                    }
                                }
                            }
                            "remove-shortcut" => {
                                let url = payload.get("url").and_then(Value::as_str).unwrap_or("");
                                if let Ok(mut data) = library_for_page_ipc.lock() {
                                    data.remove_home_shortcut(url);
                                }
                            }
                            _ => {}
                        }
                        sync_home_pages(&tabs_for_page_ipc, &library_for_page_ipc);
                        let payload = home_payload_for_tab(
                            &tabs_for_page_ipc, &library_for_page_ipc, id,
                        );
                        if let (Some((view, _)), Ok(encoded)) = (
                            page_view_and_url_for_id(&tabs_for_page_ipc, id),
                            serde_json::to_string(&payload),
                        ) {
                            let script = format!("window.novaHomeData && window.novaHomeData({encoded});");
                            let _ = view.evaluate_script(&script);
                        }
                    }
                    "activate-tab" => {
                        let requested_id = message.get("value").and_then(Value::as_str)
                            .and_then(|value| value.parse::<u64>().ok());
                        if let Some(requested_id) = requested_id {
                            select_tab(
                                requested_id,
                                &tabs_for_page_ipc,
                                &active_for_page_ipc,
                                &chrome_for_page_ipc,
                                &status_for_page_ipc,
                                &prefs_for_page_ipc,
                                &size_for_page_ipc,
                                &video_fullscreen_for_page_ipc,
                            );
                        }
                    }
                    "library-ready" => {
                        let payload = library_for_page_ipc.lock()
                            .map(|data| data.ui_payload()).unwrap_or(Value::Null);
                        let section = message.get("value").and_then(Value::as_str).unwrap_or("bookmarks");
                        if let (Some((view, _)), Ok(encoded), Ok(section)) = (
                            page_view_and_url_for_id(&tabs_for_page_ipc, id),
                            serde_json::to_string(&payload),
                            serde_json::to_string(section),
                        ) {
                            let script = format!("window.novaLibraryRender && window.novaLibraryRender({encoded}, {section});");
                            let _ = view.evaluate_script(&script);
                        }
                    }
                    "library-action" => {
                        let raw = message.get("value").and_then(Value::as_str).unwrap_or("{}");
                        let payload = serde_json::from_str::<Value>(raw).unwrap_or(Value::Null);
                        let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
                        let section = payload.get("section").and_then(Value::as_str).unwrap_or("bookmarks");
                        let url = payload.get("url").and_then(Value::as_str).unwrap_or("");
                        match action {
                            "remove-bookmark" => if let Ok(mut data) = library_for_page_ipc.lock() { data.remove_bookmark(url); },
                            "add-folder" => {
                                let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
                                if let Ok(mut data) = library_for_page_ipc.lock() { data.add_folder(name); }
                            }
                            "move-bookmark" => {
                                let folder = payload.get("folder").and_then(Value::as_str).unwrap_or("");
                                if let Ok(mut data) = library_for_page_ipc.lock() { data.move_bookmark(url, folder); }
                            }
                            "clear-history" => if let Ok(mut data) = library_for_page_ipc.lock() { data.clear_history(); },
                            "clear-downloads" => if let Ok(mut data) = library_for_page_ipc.lock() { data.clear_downloads(); },
                            "forget-permission" => {
                                let origin = payload.get("origin").and_then(Value::as_str).unwrap_or("");
                                let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
                                if let Ok(mut data) = library_for_page_ipc.lock() { data.forget_permission(origin, kind); }
                            }
                            "open-url" => {
                                navigate_tab(id, url, &tabs_for_page_ipc, &active_for_page_ipc,
                                    &chrome_for_page_ipc, &status_for_page_ipc, &prefs_for_page_ipc,
                                    &library_for_page_ipc);
                                return;
                            }
                            "open-download" | "show-download" => {
                                let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
                                open_download_path(path, action == "show-download");
                            }
                            "retry-download" => {
                                let url = payload.get("url").and_then(Value::as_str).unwrap_or("");
                                if is_http_url(url) {
                                    if let (Some(chrome_view), Ok(encoded)) = (
                                        chrome_for_page_ipc.borrow().clone(),
                                        serde_json::to_string(url),
                                    ) {
                                        let script = format!("window.novaHostAction && window.novaHostAction('retry-download', {encoded});");
                                        let _ = chrome_view.evaluate_script(&script);
                                    }
                                }
                                return;
                            }
                            "reopen-closed" => {
                                let requested_url = payload.get("url").and_then(Value::as_str).unwrap_or("");
                                if let (Some(chrome_view), Ok(encoded)) = (
                                    chrome_for_page_ipc.borrow().clone(),
                                    serde_json::to_string(requested_url),
                                ) {
                                    let script = format!("window.novaHostAction && window.novaHostAction('reopen-closed', {encoded});");
                                    let _ = chrome_view.evaluate_script(&script);
                                }
                                return;
                            }
                            _ => {}
                        }
                        sync_bookmark_bar(&chrome_for_page_ipc, &library_for_page_ipc);
                        let refreshed = library_for_page_ipc.lock()
                            .map(|data| data.ui_payload()).unwrap_or(Value::Null);
                        if let (Some((view, _)), Ok(encoded), Ok(section)) = (
                            page_view_and_url_for_id(&tabs_for_page_ipc, id),
                            serde_json::to_string(&refreshed),
                            serde_json::to_string(section),
                        ) {
                            let script = format!("window.novaLibraryRender && window.novaLibraryRender({encoded}, {section});");
                            let _ = view.evaluate_script(&script);
                        }
                    }
                    "search-suggestions" => {
                        let query = message.get("value").and_then(Value::as_str).unwrap_or("").trim().to_string();
                        let suggestions = search_suggestions(&query, &library_for_page_ipc);
                        if let Some((view, page_url)) = page_view_and_url_for_id(&tabs_for_page_ipc, id) {
                            let function = if page_url == HOME_URL {
                                "novaHomeSuggestions"
                            } else {
                                "novaSearchSuggestions"
                            };
                            if let Ok(encoded) = serde_json::to_string(&suggestions) {
                                let query_json = serde_json::to_string(&query).unwrap_or_else(|_| "null".to_string());
                                let script = format!("window.{function} && window.{function}({encoded}, {query_json});");
                                let _ = view.evaluate_script(&script);
                            }

                            // SearXNG autocomplete is optional and intentionally asynchronous.
                            let (sender, receiver) = std::sync::mpsc::channel();
                            let worker_query = query.clone();
                            if std::thread::Builder::new()
                                .name("nova-search-suggestions".to_string())
                                .spawn(move || {
                                    let remote = remote_search_suggestions(worker_query);
                                    let _ = sender.send(remote);
                                })
                                .is_ok()
                            {
                                let view_for_remote = Rc::clone(&view);
                                let tabs_for_remote = Rc::clone(&tabs_for_page_ipc);
                                let original_page_url = page_url.clone();
                                let query_for_remote = query.clone();
                                glib::timeout_add_local(Duration::from_millis(40), move || {
                                    match receiver.try_recv() {
                                        Ok(remote) => {
                                            let still_same_page = {
                                                let current = tabs_for_remote.borrow();
                                                current.iter().find(|tab| tab.id == id)
                                                    .map(|tab| tab.url == original_page_url)
                                                    .unwrap_or(false)
                                            };
                                            if still_same_page {
                                                let merged = merge_search_suggestions(suggestions.clone(), remote);
                                                if let (Ok(encoded), Ok(query_json)) = (
                                                    serde_json::to_string(&merged),
                                                    serde_json::to_string(&query_for_remote),
                                                ) {
                                                    let script = format!("window.{function} && window.{function}({encoded}, {query_json});");
                                                    let _ = view_for_remote.evaluate_script(&script);
                                                }
                                            }
                                            glib::ControlFlow::Break
                                        }
                                        Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                                        Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
                                    }
                                });
                            }
                        }
                    }
                    "nova-cosmetic-resources" => {
                        if let Some((view, url)) = page_view_and_url_for_id(&tabs_for_page_ipc, id) {
                            let allowed = {
                                let current = prefs_for_page_ipc.borrow();
                                !current.adblock_enabled || is_url_allowlisted(&url, &current.adblock_allowlist)
                            };
                            if !allowed {
                                apply_page_cosmetics(&view, &shield_for_page_ipc, &url);
                            }
                        }
                    }
                    "nova-cosmetic-generic" => {
                        let read_values = |key: &str| -> Vec<String> {
                            message.get(key).and_then(Value::as_array).map(|values| {
                                values.iter().take(400).filter_map(Value::as_str)
                                    .filter(|value| !value.is_empty() && value.len() <= 120)
                                    .map(str::to_string).collect()
                            }).unwrap_or_default()
                        };
                        let classes = read_values("classes");
                        let ids = read_values("ids");
                        if let Some((view, url)) = page_view_and_url_for_id(&tabs_for_page_ipc, id) {
                            let allowed = {
                                let current = prefs_for_page_ipc.borrow();
                                !current.adblock_enabled || is_url_allowlisted(&url, &current.adblock_allowlist)
                            };
                            if !allowed {
                                apply_generic_cosmetics(&view, &shield_for_page_ipc, &url, &classes, &ids);
                            }
                        }
                    }
                    "search" => {
                        let query = message.get("value").and_then(Value::as_str).unwrap_or("");
                        navigate_tab(
                            id,
                            query,
                            &tabs_for_page_ipc,
                            &active_for_page_ipc,
                            &chrome_for_page_ipc,
                            &status_for_page_ipc,
                            &prefs_for_page_ipc,
                            &library_for_page_ipc,
                        );
                    }
                    "set-preference" => {
                        let key = message.get("key").and_then(Value::as_str).unwrap_or("");
                        let enabled = message.get("enabled").and_then(Value::as_bool).unwrap_or(false);
                        set_preference(&prefs_for_page_ipc, &chrome_for_page_ipc, key, enabled);
                        if matches!(key, "adblock_enabled" | "adblock_annoyances" | "adblock_anti_adblock" | "adblock_malware") {
                            let snapshot = prefs_for_page_ipc.borrow().clone();
                            if let Err(err) = rebuild_native_filter(&snapshot, &shield_for_page_ipc) {
                                warn!("NOVA Shield could not rebuild its native filter after a setting change: {err}");
                            }
                            refresh_adblock_filter(snapshot.clone(), &tabs_for_page_ipc, &shield_for_page_ipc);
                            let language = { prefs_for_page_ipc.borrow().language.clone() };
                            let status_key = if key == "adblock_enabled" && !enabled { "status.shield_disabled" } else if key == "adblock_enabled" { "status.shield_enable_pending" } else { "status.shield_mode_saved" };
                            set_status(localized_text(&language, status_key), &chrome_for_page_ipc, &tabs_for_page_ipc, &active_for_page_ipc, &status_for_page_ipc);
                        } else {
                            let language = { prefs_for_page_ipc.borrow().language.clone() };
                            set_status(localized_text(&language, "status.settings_saved"), &chrome_for_page_ipc, &tabs_for_page_ipc, &active_for_page_ipc, &status_for_page_ipc);
                        }
                    }
                    "set-adblock-mode" => {
                        let mode = message.get("value").and_then(Value::as_str).unwrap_or("balanced");
                        if let Some(snapshot) = update_adblock_mode(&prefs_for_page_ipc, mode) {
                            if let Err(err) = rebuild_native_filter(&snapshot, &shield_for_page_ipc) {
                                warn!("NOVA Shield rules could not be rebuilt after protection-level change: {err}");
                            }
                            refresh_adblock_filter(snapshot.clone(), &tabs_for_page_ipc, &shield_for_page_ipc);
                            set_status(localized_text(&snapshot.language, "status.shield_mode_saved"), &chrome_for_page_ipc, &tabs_for_page_ipc, &active_for_page_ipc, &status_for_page_ipc);
                        }
                    }
                    "set-adblock-allowlist" => {
                        let allowlist = message.get("value").and_then(Value::as_str).unwrap_or("");
                        let snapshot = update_adblock_allowlist(&prefs_for_page_ipc, allowlist);
                        if let Err(err) = rebuild_native_filter(&snapshot, &shield_for_page_ipc) {
                            warn!("NOVA Shield allowlist rule could not be rebuilt: {err}");
                        }
                        refresh_adblock_filter(snapshot.clone(), &tabs_for_page_ipc, &shield_for_page_ipc);
                        set_status(localized_text(&snapshot.language, "status.shield_allowlist_saved"), &chrome_for_page_ipc, &tabs_for_page_ipc, &active_for_page_ipc, &status_for_page_ipc);
                    }
                    "set-adblock-custom-filters" => {
                        let rules = message.get("value").and_then(Value::as_str).unwrap_or("");
                        let snapshot = update_adblock_custom_filters(&prefs_for_page_ipc, rules);
                        if let Err(err) = rebuild_native_filter(&snapshot, &shield_for_page_ipc) {
                            warn!("NOVA Shield custom filters could not be rebuilt: {err}");
                        }
                        refresh_adblock_filter(snapshot.clone(), &tabs_for_page_ipc, &shield_for_page_ipc);
                        set_status(localized_text(&snapshot.language, "status.shield_custom_filters_saved"), &chrome_for_page_ipc, &tabs_for_page_ipc, &active_for_page_ipc, &status_for_page_ipc);
                    }
                    "set-language" => {
                        let requested = message.get("value").and_then(Value::as_str).unwrap_or("en");
                        if let Some(snapshot) = update_language(&prefs_for_page_ipc, requested) {
                            apply_chrome_locale(&chrome_for_page_ipc, &snapshot.language);
                            let (settings_view, home_views) = {
                                let mut current_tabs = tabs_for_page_ipc.borrow_mut();
                                let settings_title = format!("{} · NOVA", localized_text(&snapshot.language, "settings.title"));
                                let home_title = localized_text(&snapshot.language, "chrome.new_tab");
                                for tab in current_tabs.iter_mut() {
                                    if tab.url == HOME_URL {
                                        tab.title = home_title.clone();
                                    } else if tab.url == "nova://settings" {
                                        tab.title = settings_title.clone();
                                    }
                                }
                                let settings_view = current_tabs.iter().find(|tab| tab.id == id).map(|tab| Rc::clone(&tab.view));
                                let home_views = current_tabs.iter().filter(|tab| tab.url == HOME_URL).map(|tab| Rc::clone(&tab.view)).collect::<Vec<_>>();
                                (settings_view, home_views)
                            };
                            for view in home_views {
                                let html = localized_home_html(&snapshot.language);
                                if let Err(err) = view.load_html(&html) {
                                    warn!("Startseite konnte nach Sprachwechsel nicht aktualisiert werden: {err}");
                                }
                            }
                            if let Some(view) = settings_view {
                                let (native_rules, converted_filters) = shield_rule_stats(&shield_for_page_ipc);
                                let html = settings_page_html(&snapshot, native_rules, converted_filters);
                                if let Err(err) = view.load_html(&html) {
                                    warn!("Spracheinstellung gespeichert, Einstellungsseite konnte aber nicht neu geladen werden: {err}");
                                }
                            }
                            set_status(localized_text(&snapshot.language, "settings.language_saved"), &chrome_for_page_ipc, &tabs_for_page_ipc, &active_for_page_ipc, &status_for_page_ipc);
                        }
                    }
                    "go-home" => load_home_page(id, &tabs_for_page_ipc, &active_for_page_ipc, &chrome_for_page_ipc, &status_for_page_ipc, &prefs_for_page_ipc),
                    "clear-data" => {
                        let active_view = {
                            let current_tabs = tabs_for_page_ipc.borrow();
                            current_tabs.iter().find(|tab| tab.id == id).map(|tab| Rc::clone(&tab.view))
                        };
                        if let Some(view) = active_view {
                            let language = { prefs_for_page_ipc.borrow().language.clone() };
                            match view.clear_all_browsing_data() {
                                Ok(()) => set_status(localized_text(&language, "status.website_data_cleared"), &chrome_for_page_ipc, &tabs_for_page_ipc, &active_for_page_ipc, &status_for_page_ipc),
                                Err(err) => set_status(format!("{}: {err}", localized_text(&language, "status.website_data_clear_failed")), &chrome_for_page_ipc, &tabs_for_page_ipc, &active_for_page_ipc, &status_for_page_ipc),
                            }
                        }
                    }
                    _ => {}
                }
                sync_shield_site_button(
                    &chrome_for_page_ipc,
                    &tabs_for_page_ipc,
                    &active_for_page_ipc,
                    &prefs_for_page_ipc,
                );
                sync_bookmark_state(
                    &chrome_for_page_ipc,
                    &tabs_for_page_ipc,
                    &active_for_page_ipc,
                    &library_for_page_ipc,
                );
            }
        });

    let view = builder.build_gtk(fixed).map(Rc::new)?;

    // WebKitGTK meldet den nativen Fullscreen-Wechsel des Video-Elements.
    // Wir nutzen diese Signale, um die Browserleisten auszublenden und die
    // aktive Webseitenansicht auf die gesamte Fensterfläche zu vergrößern.
    let webkit_view = view.webview();
    let weak_window = Rc::downgrade(window);
    let weak_fullscreen = Rc::downgrade(fullscreen);
    let weak_video_fullscreen = Rc::downgrade(video_fullscreen);
    let weak_restore_fullscreen = Rc::downgrade(restore_fullscreen);
    let weak_size = Rc::downgrade(size);
    let weak_tabs = Rc::downgrade(tabs);
    let weak_active = Rc::downgrade(active);
    let weak_chrome = Rc::downgrade(chrome);
    webkit_view.connect_enter_fullscreen(move |_| {
        if let (
            Some(window),
            Some(fullscreen),
            Some(video_fullscreen),
            Some(restore_fullscreen),
            Some(size),
            Some(tabs),
            Some(active),
            Some(chrome),
        ) = (
            weak_window.upgrade(),
            weak_fullscreen.upgrade(),
            weak_video_fullscreen.upgrade(),
            weak_restore_fullscreen.upgrade(),
            weak_size.upgrade(),
            weak_tabs.upgrade(),
            weak_active.upgrade(),
            weak_chrome.upgrade(),
        ) {
            if active.get() == id {
                set_video_fullscreen(
                    true,
                    &window,
                    &fullscreen,
                    &video_fullscreen,
                    &restore_fullscreen,
                    &size,
                    &tabs,
                    &active,
                    &chrome,
                );
            }
        }
        true
    });

    let weak_window = Rc::downgrade(window);
    let weak_fullscreen = Rc::downgrade(fullscreen);
    let weak_video_fullscreen = Rc::downgrade(video_fullscreen);
    let weak_restore_fullscreen = Rc::downgrade(restore_fullscreen);
    let weak_size = Rc::downgrade(size);
    let weak_tabs = Rc::downgrade(tabs);
    let weak_active = Rc::downgrade(active);
    let weak_chrome = Rc::downgrade(chrome);
    webkit_view.connect_leave_fullscreen(move |_| {
        if let (
            Some(window),
            Some(fullscreen),
            Some(video_fullscreen),
            Some(restore_fullscreen),
            Some(size),
            Some(tabs),
            Some(active),
            Some(chrome),
        ) = (
            weak_window.upgrade(),
            weak_fullscreen.upgrade(),
            weak_video_fullscreen.upgrade(),
            weak_restore_fullscreen.upgrade(),
            weak_size.upgrade(),
            weak_tabs.upgrade(),
            weak_active.upgrade(),
            weak_chrome.upgrade(),
        ) {
            if active.get() == id {
                set_video_fullscreen(
                    false,
                    &window,
                    &fullscreen,
                    &video_fullscreen,
                    &restore_fullscreen,
                    &size,
                    &tabs,
                    &active,
                    &chrome,
                );
            }
        }
        true
    });

    Ok(view)
}

fn create_tab(
    id: u64,
    title: String,
    url: String,
    pinned: bool,
    group: String,
    web_context: &SharedWebContext,
    fixed: &gtk::Fixed,
    size: &SharedSize,
    tabs: &SharedTabs,
    active: &SharedActive,
    chrome: &SharedChrome,
    status: &SharedStatus,
    prefs: &SharedPrefs,
    window: &Rc<tao::window::Window>,
    fullscreen: &Rc<Cell<bool>>,
    video_fullscreen: &Rc<Cell<bool>>,
    restore_fullscreen: &Rc<Cell<bool>>,
    shield: &SharedShield,
    library: &SharedLibrary,
) -> wry::Result<()> {
    let current_size = size.get();
    let view = {
        let mut context = web_context.borrow_mut();
        make_page_view(
            id, &mut *context, fixed, current_size, tabs, active, chrome, status,
            prefs, window, fullscreen, video_fullscreen, restore_fullscreen,
            size, shield, library,
        )?
    };
    let snapshot = prefs.borrow().clone();
    apply_adblock_to_new_view(&view, &snapshot, shield);

    let existing_views = {
        let current = tabs.borrow();
        current.iter().map(|tab| Rc::clone(&tab.view)).collect::<Vec<_>>()
    };
    for existing in existing_views {
        let _ = existing.set_visible(false);
    }

    tabs.borrow_mut().push(BrowserTab {
        id,
        title,
        url: url.clone(),
        pinned,
        group,
        view: Rc::clone(&view),
    });
    active.set(id);
    if is_http_url(&url) {
        view.load_url(&url)?;
    }
    update_visibility(tabs, id);
    resize_webviews(current_size, chrome, tabs, active, video_fullscreen);
    persist_session(tabs, active, library);
    Ok(())
}

fn create_library_tab(
    id: u64,
    section: &str,
    web_context: &SharedWebContext,
    fixed: &gtk::Fixed,
    size: &SharedSize,
    tabs: &SharedTabs,
    active: &SharedActive,
    chrome: &SharedChrome,
    status: &SharedStatus,
    prefs: &SharedPrefs,
    window: &Rc<tao::window::Window>,
    fullscreen: &Rc<Cell<bool>>,
    video_fullscreen: &Rc<Cell<bool>>,
    restore_fullscreen: &Rc<Cell<bool>>,
    shield: &SharedShield,
    library: &SharedLibrary,
) -> wry::Result<()> {
    let language = prefs.borrow().language.clone();
    create_tab(
        id,
        format!("{} · NOVA", "Library"),
        HOME_URL.to_string(),
        false,
        String::new(),
        web_context,
        fixed,
        size,
        tabs,
        active,
        chrome,
        status,
        prefs,
        window,
        fullscreen,
        video_fullscreen,
        restore_fullscreen,
        shield,
        library,
    )?;
    let view = {
        let current = tabs.borrow();
        current.iter().find(|tab| tab.id == id).map(|tab| Rc::clone(&tab.view))
    };
    if let Some(view) = view {
        view.load_html(&localized_library_html(&language, section))?;
    }
    if let Some(tab) = tabs.borrow_mut().iter_mut().find(|tab| tab.id == id) {
        tab.url = "nova://library".to_string();
        tab.title = format!("Library · {}", match section {
            "history" => "History",
            "downloads" => "Downloads",
            "closed" => "Recently closed",
            "permissions" => "Site permissions",
            _ => "Bookmarks",
        });
    }
    persist_session(tabs, active, library);
    Ok(())
}

fn update_visibility(tabs: &SharedTabs, active_id: u64) {
    // WebKit-Aufrufe erst ausführen, nachdem der RefCell-Borrow beendet ist.
    let views = {
        let current_tabs = tabs.borrow();
        current_tabs
            .iter()
            .map(|tab| (tab.id, Rc::clone(&tab.view)))
            .collect::<Vec<_>>()
    };

    for (id, view) in views {
        let _ = view.set_visible(id == active_id);
    }
}

fn select_tab(
    id: u64,
    tabs: &SharedTabs,
    active: &SharedActive,
    chrome: &SharedChrome,
    status: &SharedStatus,
    prefs: &SharedPrefs,
    size: &SharedSize,
    video_fullscreen: &Rc<Cell<bool>>,
) {
    let tab_exists = {
        let current_tabs = tabs.borrow();
        current_tab_index(&current_tabs, id).is_some()
    };
    if tab_exists {
        active.set(id);
        update_visibility(tabs, id);
        resize_webviews(size.get(), chrome, tabs, active, video_fullscreen);
        let language = { prefs.borrow().language.clone() };
        *status.borrow_mut() = localized_text(&language, "status.tab_switched");
        sync_chrome(chrome, tabs, active, status);
    }
}

fn resize_webviews(
    size: (u32, u32),
    chrome: &SharedChrome,
    tabs: &SharedTabs,
    active: &SharedActive,
    video_fullscreen: &Rc<Cell<bool>>,
) {
    let chrome_view = { chrome.borrow().clone() };
    if let Some(view) = chrome_view {
        let _ = view.set_bounds(chrome_bounds(size));
        let _ = view.set_visible(!video_fullscreen.get());
    }

    let active_id = active.get();
    let page_views = {
        let current_tabs = tabs.borrow();
        current_tabs
            .iter()
            .map(|tab| (tab.id, Rc::clone(&tab.view)))
            .collect::<Vec<_>>()
    };
    // Inactive WebViews already have page_bounds. Resizing every retained
    // tab on each window resize needlessly crosses the GTK/WebKit boundary;
    // only the visible page can affect the current frame.
    if let Some((_, view)) = page_views.into_iter().find(|(id, _)| *id == active_id) {
        let bounds = if video_fullscreen.get() {
            rect(0, 0, size.0, size.1)
        } else {
            page_bounds(size)
        };
        let _ = view.set_bounds(bounds);
    }
}

fn main() -> wry::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    info!("NOVA 0.5.0 startet – local library, permissions, sessions and privacy improvements");

    let preferences: SharedPrefs = Rc::new(RefCell::new(load_preferences()));
    let startup_prefs = preferences.borrow().clone();
    let library: SharedLibrary = Arc::new(Mutex::new(BrowserLibrary::load()));
    let (saved_session, saved_active_index) = library
        .lock()
        .map(|data| (data.session_tabs.clone(), data.active_session_index))
        .unwrap_or_default();
    let restored_session = if saved_session.is_empty() {
        vec![SessionTab::default()]
    } else {
        saved_session
    };

    let filter_cache_dir = filter_cache_directory();

    // Never block browser startup on remote filter subscriptions. Use the
    // last known-good cache immediately; refresh stale/missing lists off the
    // UI thread so a slow network cannot make the window appear frozen.
    let (filter_update_tx, filter_update_rx) = std::sync::mpsc::channel();
    let refresh_cache_dir = filter_cache_dir.clone();
    let refresh_prefs = startup_prefs.clone();
    if let Err(err) = std::thread::Builder::new()
        .name("nova-filter-updater".to_string())
        .spawn(move || {
            refresh_filter_list_cache(&refresh_cache_dir, &refresh_prefs);
            let _ = filter_update_tx.send(());
        })
    {
        warn!("NOVA Shield updater could not be started: {err}");
    }

    let event_loop = EventLoop::new();
    let base_window = WindowBuilder::new()
        .with_title("NOVA Browser")
        .with_inner_size(LogicalSize::new(1440.0, 900.0));
    let window_builder = if startup_prefs.start_fullscreen {
        base_window.with_fullscreen(Some(Fullscreen::Borderless(None)))
    } else {
        base_window.with_maximized(true)
    };
    let window = Rc::new(
        window_builder
            .build(&event_loop)
            .expect("NOVA-Fenster konnte nicht erstellt werden"),
    );

    let vbox = window
        .default_vbox()
        .expect("Tao hat keinen GTK-Container für NOVA erstellt");
    let fixed = gtk::Fixed::new();
    fixed.set_hexpand(true);
    fixed.set_vexpand(true);
    vbox.pack_start(&fixed, true, true, 0);
    fixed.show_all();

    let logical = window.inner_size().to_logical::<u32>(window.scale_factor());
    let initial_size = (logical.width.max(900), logical.height.max(600));
    let size: SharedSize = Rc::new(Cell::new(initial_size));
    let tabs: SharedTabs = Rc::new(RefCell::new(Vec::new()));
    let chrome: SharedChrome = Rc::new(RefCell::new(None));
    let status: SharedStatus = Rc::new(RefCell::new(localized_text(
        &startup_prefs.language,
        "chrome.ready",
    )));
    let active: SharedActive = Rc::new(Cell::new(1));
    let fullscreen = Rc::new(Cell::new(startup_prefs.start_fullscreen));
    let video_fullscreen = Rc::new(Cell::new(false));
    let restore_fullscreen = Rc::new(Cell::new(startup_prefs.start_fullscreen));

    // Ein gemeinsames persistentes WebKit-Profil für alle normalen Tabs.
    // Wry konfiguriert darunter den WebsiteDataManager inklusive Cookie-Datei.
    let profile_directory = web_profile_directory();
    info!(
        "Persistentes NOVA-Webprofil: {}",
        profile_directory.display()
    );
    let shield_store_dir = profile_directory
        .parent()
        .unwrap_or(&profile_directory)
        .join("adblock-filter-store");
    let shield_runtime =
        create_shield_runtime(&startup_prefs, filter_cache_dir.clone(), shield_store_dir);
    let web_context: SharedWebContext =
        Rc::new(RefCell::new(WebContext::new(Some(profile_directory))));

    // Restore the last browser session without touching the WebKit profile.
    // The persistent library stores only tab URLs and metadata, not cookies.
    let first_snapshot = restored_session.first().cloned().unwrap_or_default();
    let first_page = {
        let mut context = web_context.borrow_mut();
        make_page_view(
            1,
            &mut *context,
            &fixed,
            initial_size,
            &tabs,
            &active,
            &chrome,
            &status,
            &preferences,
            &window,
            &fullscreen,
            &video_fullscreen,
            &restore_fullscreen,
            &size,
            &shield_runtime,
            &library,
        )?
    };
    apply_adblock_to_new_view(&first_page, &startup_prefs, &shield_runtime);
    tabs.borrow_mut().push(BrowserTab {
        id: 1,
        title: if first_snapshot.title.trim().is_empty() {
            localized_text(&startup_prefs.language, "chrome.new_tab")
        } else { first_snapshot.title.clone() },
        url: if is_http_url(&first_snapshot.url) { first_snapshot.url.clone() } else { HOME_URL.to_string() },
        pinned: first_snapshot.pinned,
        group: first_snapshot.group.clone(),
        view: Rc::clone(&first_page),
    });
    if is_http_url(&first_snapshot.url) {
        let _ = first_page.load_url(&first_snapshot.url);
    }

    for (index, snapshot) in restored_session.iter().enumerate().skip(1) {
        let id = index as u64 + 1;
        let view = {
            let mut context = web_context.borrow_mut();
            make_page_view(
                id,
                &mut *context,
                &fixed,
                initial_size,
                &tabs,
                &active,
                &chrome,
                &status,
                &preferences,
                &window,
                &fullscreen,
                &video_fullscreen,
                &restore_fullscreen,
                &size,
                &shield_runtime,
                &library,
            )?
        };
        apply_adblock_to_new_view(&view, &startup_prefs, &shield_runtime);
        let restored_url = if is_http_url(&snapshot.url) { snapshot.url.clone() } else { HOME_URL.to_string() };
        tabs.borrow_mut().push(BrowserTab {
            id,
            title: if snapshot.title.trim().is_empty() {
                localized_text(&startup_prefs.language, "chrome.new_tab")
            } else { snapshot.title.clone() },
            url: restored_url.clone(),
            pinned: snapshot.pinned,
            group: snapshot.group.clone(),
            view: Rc::clone(&view),
        });
        if is_http_url(&restored_url) {
            let _ = view.load_url(&restored_url);
        }
    }

    let restored_active = {
        let current = tabs.borrow();
        current.get(saved_active_index.min(current.len().saturating_sub(1)))
            .map(|tab| tab.id).unwrap_or(1)
    };
    active.set(restored_active);
    let next_id = Rc::new(Cell::new(
        tabs.borrow().iter().map(|tab| tab.id).max().unwrap_or(1).saturating_add(1)
    ));
    update_visibility(&tabs, restored_active);
    persist_session(&tabs, &active, &library);
    refresh_adblock_filter(startup_prefs.clone(), &tabs, &shield_runtime);

    // Browser-Chrome ist eine separate lokale WebView über der Webseitenfläche.
    let fixed_for_ipc = fixed.clone();
    let tabs_for_ipc = Rc::clone(&tabs);
    let active_for_ipc = Rc::clone(&active);
    let chrome_for_ipc = Rc::clone(&chrome);
    let status_for_ipc = Rc::clone(&status);
    let size_for_ipc = Rc::clone(&size);
    let next_id_for_ipc = Rc::clone(&next_id);
    let fullscreen_for_ipc = Rc::clone(&fullscreen);
    let window_for_ipc = Rc::clone(&window);
    let preferences_for_ipc = Rc::clone(&preferences);
    let web_context_for_ipc = Rc::clone(&web_context);
    let shield_for_ipc = Rc::clone(&shield_runtime);
    let library_for_ipc = Arc::clone(&library);
    let video_fullscreen_for_ipc = Rc::clone(&video_fullscreen);
    let restore_fullscreen_for_ipc = Rc::clone(&restore_fullscreen);

    let initial_preferences_json = serde_json::to_string(&json!({
        "compactTabs": startup_prefs.compact_tabs,
        "bookmarkIcons": startup_prefs.bookmark_icons,
        "showStatus": startup_prefs.show_status,
    }))
    .unwrap_or_else(|_| "{}".to_string());
    let chrome_html = CHROME_HTML
        .replace("__NOVA_TRANSLATIONS__", &locale_catalog_json())
        .replace(
            "</body>",
            &format!("<script>window.novaApplyLocale && window.novaApplyLocale(\"{}\");window.novaApplyPreferences && window.novaApplyPreferences({initial_preferences_json});</script></body>", startup_prefs.language),
        );

    let chrome_view = WebViewBuilder::new()
        .with_html(chrome_html)
        .with_bounds(chrome_bounds(initial_size))
        .with_focused(true)
        .with_clipboard(true)
        .with_devtools(true)
        .with_ipc_handler(move |request| {
            let message: Value = match serde_json::from_str(request.body()) {
                Ok(value) => value,
                Err(err) => {
                    warn!("Ungültige UI-Nachricht: {err}");
                    return;
                }
            };
            let action = message.get("action").and_then(Value::as_str).unwrap_or("");
            let value = message.get("value").and_then(Value::as_str).unwrap_or("");

            match action {
                "navigate" => {
                    navigate_tab(
                        active_for_ipc.get(),
                        value,
                        &tabs_for_ipc,
                        &active_for_ipc,
                        &chrome_for_ipc,
                        &status_for_ipc,
                        &preferences_for_ipc,
                        &library_for_ipc,
                    );
                }
                "search-suggestions" => {
                    let query = value.trim().to_string();
                    let suggestions = search_suggestions(&query, &library_for_ipc);
                    if let Some(view) = chrome_for_ipc.borrow().clone() {
                        if let (Ok(encoded), Ok(query_json)) = (
                            serde_json::to_string(&suggestions),
                            serde_json::to_string(&query),
                        ) {
                            let script = format!("window.novaSuggestions && window.novaSuggestions({encoded}, {query_json});");
                            let _ = view.evaluate_script(&script);
                        }

                        let (sender, receiver) = std::sync::mpsc::channel();
                        let worker_query = query.clone();
                        if std::thread::Builder::new()
                            .name("nova-chrome-search-suggestions".to_string())
                            .spawn(move || {
                                let remote = remote_search_suggestions(worker_query);
                                let _ = sender.send(remote);
                            })
                            .is_ok()
                        {
                            let chrome_for_remote = Rc::clone(&chrome_for_ipc);
                            glib::timeout_add_local(Duration::from_millis(40), move || {
                                match receiver.try_recv() {
                                    Ok(remote) => {
                                        let merged = merge_search_suggestions(suggestions.clone(), remote);
                                        if let (Ok(encoded), Ok(query_json)) = (
                                            serde_json::to_string(&merged),
                                            serde_json::to_string(&query),
                                        ) {
                                            let chrome_view = { chrome_for_remote.borrow().clone() };
                                            if let Some(view) = chrome_view {
                                                let script = format!("window.novaSuggestions && window.novaSuggestions({encoded}, {query_json});");
                                                let _ = view.evaluate_script(&script);
                                            }
                                        }
                                        glib::ControlFlow::Break
                                    }
                                    Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                                    Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
                                }
                            });
                        }
                    }
                }
                "retry-download" => {
                    let url = value.trim();
                    if is_http_url(url) {
                        let id = next_id_for_ipc.get();
                        next_id_for_ipc.set(id.saturating_add(1));
                        let title = Url::parse(url).ok()
                            .and_then(|parsed| parsed.host_str().map(|host| format!("Download · {host}")))
                            .unwrap_or_else(|| "Download".to_string());
                        if let Err(err) = create_tab(
                            id,
                            title,
                            url.to_string(),
                            false,
                            String::new(),
                            &web_context_for_ipc,
                            &fixed_for_ipc,
                            &size_for_ipc,
                            &tabs_for_ipc,
                            &active_for_ipc,
                            &chrome_for_ipc,
                            &status_for_ipc,
                            &preferences_for_ipc,
                            &window_for_ipc,
                            &fullscreen_for_ipc,
                            &video_fullscreen_for_ipc,
                            &restore_fullscreen_for_ipc,
                            &shield_for_ipc,
                            &library_for_ipc,
                        ) {
                            warn!("NOVA download retry could not be opened: {err}");
                        }
                    }
                }
                "get-library" => {
                    sync_library_pages(&tabs_for_ipc, &library_for_ipc);
                }
                "bookmark-current" => {
                    let current = {
                        let current_tabs = tabs_for_ipc.borrow();
                        current_tabs.iter().find(|tab| tab.id == active_for_ipc.get())
                            .map(|tab| (tab.url.clone(), tab.title.clone()))
                    };
                    if let Some((url, title)) = current {
                        if is_http_url(&url) {
                            if let Ok(mut data) = library_for_ipc.lock() {
                                if data.is_bookmarked(&url) {
                                    data.remove_bookmark(&url);
                                    set_status("Lesezeichen entfernt", &chrome_for_ipc, &tabs_for_ipc, &active_for_ipc, &status_for_ipc);
                                } else {
                                    data.add_bookmark(&url, &title, None);
                                    set_status("Lesezeichen gespeichert", &chrome_for_ipc, &tabs_for_ipc, &active_for_ipc, &status_for_ipc);
                                }
                            }
                            sync_bookmark_bar(&chrome_for_ipc, &library_for_ipc);
                            sync_library_pages(&tabs_for_ipc, &library_for_ipc);
                            sync_home_pages(&tabs_for_ipc, &library_for_ipc);
                        }
                    }
                }
                "remove-bookmark" => {
                    if let Ok(mut data) = library_for_ipc.lock() { data.remove_bookmark(value); }
                    sync_bookmark_bar(&chrome_for_ipc, &library_for_ipc);
                    sync_library_pages(&tabs_for_ipc, &library_for_ipc);
                    sync_home_pages(&tabs_for_ipc, &library_for_ipc);
                }
                "add-folder" => {
                    if let Ok(mut data) = library_for_ipc.lock() { data.add_folder(value); }
                    sync_library_pages(&tabs_for_ipc, &library_for_ipc);
                    sync_home_pages(&tabs_for_ipc, &library_for_ipc);
                }
                "move-bookmark" => {
                    if let Ok(payload) = serde_json::from_str::<Value>(value) {
                        let url = payload.get("url").and_then(Value::as_str).unwrap_or("");
                        let folder = payload.get("folder").and_then(Value::as_str).unwrap_or("");
                        if let Ok(mut data) = library_for_ipc.lock() { data.move_bookmark(url, folder); }
                    }
                    sync_bookmark_bar(&chrome_for_ipc, &library_for_ipc);
                    sync_library_pages(&tabs_for_ipc, &library_for_ipc);
                    sync_home_pages(&tabs_for_ipc, &library_for_ipc);
                }
                "clear-history" => {
                    if let Ok(mut data) = library_for_ipc.lock() { data.clear_history(); }
                    sync_library_pages(&tabs_for_ipc, &library_for_ipc);
                    sync_home_pages(&tabs_for_ipc, &library_for_ipc);
                }
                "clear-downloads" => {
                    if let Ok(mut data) = library_for_ipc.lock() { data.clear_downloads(); }
                    sync_library_pages(&tabs_for_ipc, &library_for_ipc);
                }
                "open-library-item" => {
                    navigate_tab(active_for_ipc.get(), value, &tabs_for_ipc, &active_for_ipc,
                        &chrome_for_ipc, &status_for_ipc, &preferences_for_ipc, &library_for_ipc);
                }
                "reopen-closed" => {
                    let closed = library_for_ipc.lock().ok().and_then(|mut data| data.take_last_closed_tab());
                    if let Some(closed) = closed {
                        let id = next_id_for_ipc.get();
                        next_id_for_ipc.set(id.saturating_add(1));
                        if let Err(err) = create_tab(
                            id, closed.title, closed.url, closed.pinned, closed.group,
                            &web_context_for_ipc, &fixed_for_ipc, &size_for_ipc, &tabs_for_ipc,
                            &active_for_ipc, &chrome_for_ipc, &status_for_ipc, &preferences_for_ipc,
                            &window_for_ipc, &fullscreen_for_ipc, &video_fullscreen_for_ipc,
                            &restore_fullscreen_for_ipc, &shield_for_ipc, &library_for_ipc,
                        ) {
                            warn!("Closed NOVA tab could not be restored: {err}");
                        }
                    }
                    sync_library_pages(&tabs_for_ipc, &library_for_ipc);
                }
                "open-download" => open_download_path(value, false),
                "show-download" => open_download_path(value, true),
                "retry-download" => {
                    if is_http_url(value) {
                        let id = next_id_for_ipc.get();
                        next_id_for_ipc.set(id.saturating_add(1));
                        match create_tab(
                            id,
                            "Download retry".to_string(),
                            value.to_string(),
                            false,
                            String::new(),
                            &web_context_for_ipc,
                            &fixed_for_ipc,
                            &size_for_ipc,
                            &tabs_for_ipc,
                            &active_for_ipc,
                            &chrome_for_ipc,
                            &status_for_ipc,
                            &preferences_for_ipc,
                            &window_for_ipc,
                            &fullscreen_for_ipc,
                            &video_fullscreen_for_ipc,
                            &restore_fullscreen_for_ipc,
                            &shield_for_ipc,
                            &library_for_ipc,
                        ) {
                            Ok(()) => set_status(
                                "Retrying download in a new tab…",
                                &chrome_for_ipc, &tabs_for_ipc, &active_for_ipc, &status_for_ipc,
                            ),
                            Err(err) => set_status(
                                format!("Download retry failed: {err}"),
                                &chrome_for_ipc, &tabs_for_ipc, &active_for_ipc, &status_for_ipc,
                            ),
                        }
                    }
                }
                "reopen-closed" => {
                    let closed = library_for_ipc.lock().ok().and_then(|mut data| {
                        if value.trim().is_empty() {
                            data.take_last_closed_tab()
                        } else {
                            data.take_closed_tab(value.trim())
                        }
                    });
                    if let Some(closed) = closed {
                        let id = next_id_for_ipc.get();
                        next_id_for_ipc.set(id.saturating_add(1));
                        if let Err(err) = create_tab(
                            id,
                            closed.title,
                            closed.url,
                            closed.pinned,
                            closed.group,
                            &web_context_for_ipc,
                            &fixed_for_ipc,
                            &size_for_ipc,
                            &tabs_for_ipc,
                            &active_for_ipc,
                            &chrome_for_ipc,
                            &status_for_ipc,
                            &preferences_for_ipc,
                            &window_for_ipc,
                            &fullscreen_for_ipc,
                            &video_fullscreen_for_ipc,
                            &restore_fullscreen_for_ipc,
                            &shield_for_ipc,
                            &library_for_ipc,
                        ) {
                            warn!("Recently closed tab could not be restored: {err}");
                        }
                    } else {
                        set_status(
                            "No recently closed tab to restore",
                            &chrome_for_ipc, &tabs_for_ipc, &active_for_ipc, &status_for_ipc,
                        );
                    }
                    sync_library_pages(&tabs_for_ipc, &library_for_ipc);
                }
                "forget-permission" => {
                    if let Ok(payload) = serde_json::from_str::<Value>(value) {
                        let origin = payload.get("origin").and_then(Value::as_str).unwrap_or("");
                        let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
                        if let Ok(mut data) = library_for_ipc.lock() { data.forget_permission(origin, kind); }
                    }
                    sync_library_pages(&tabs_for_ipc, &library_for_ipc);
                }
                "toggle-site-shield" => toggle_site_shield(
                    &tabs_for_ipc, &active_for_ipc, &preferences_for_ipc, &shield_for_ipc,
                    &chrome_for_ipc, &status_for_ipc,
                ),
                "toggle-pin" => {
                    if let Ok(id) = value.parse::<u64>() {
                        if let Some(tab) = tabs_for_ipc.borrow_mut().iter_mut().find(|tab| tab.id == id) {
                            tab.pinned = !tab.pinned;
                        }
                        tabs_for_ipc.borrow_mut().sort_by_key(|tab| !tab.pinned);
                        persist_session(&tabs_for_ipc, &active_for_ipc, &library_for_ipc);
                    }
                }
                "set-tab-group" => {
                    if let Ok(payload) = serde_json::from_str::<Value>(value) {
                        let id = payload.get("id").and_then(Value::as_u64);
                        let group = payload.get("group").and_then(Value::as_str).unwrap_or("").trim();
                        if let Some(id) = id {
                            if let Some(tab) = tabs_for_ipc.borrow_mut().iter_mut().find(|tab| tab.id == id) {
                                tab.group = group.chars().take(32).collect();
                            }
                            persist_session(&tabs_for_ipc, &active_for_ipc, &library_for_ipc);
                        }
                    }
                }
                "duplicate-tab" => {
                    if let Ok(id) = value.parse::<u64>() {
                        let details = {
                            let current = tabs_for_ipc.borrow();
                            current.iter().find(|tab| tab.id == id)
                                .map(|tab| (tab.title.clone(), tab.url.clone(), tab.pinned, tab.group.clone()))
                        };
                        if let Some((title, url, pinned, group)) = details {
                            let id = next_id_for_ipc.get();
                            next_id_for_ipc.set(id.saturating_add(1));
                            let restore_url = if is_http_url(&url) { url } else { HOME_URL.to_string() };
                            if let Err(err) = create_tab(
                                id, title, restore_url, pinned, group, &web_context_for_ipc,
                                &fixed_for_ipc, &size_for_ipc, &tabs_for_ipc, &active_for_ipc,
                                &chrome_for_ipc, &status_for_ipc, &preferences_for_ipc,
                                &window_for_ipc, &fullscreen_for_ipc, &video_fullscreen_for_ipc,
                                &restore_fullscreen_for_ipc, &shield_for_ipc, &library_for_ipc,
                            ) {
                                warn!("Tab could not be duplicated: {err}");
                            }
                        }
                    }
                }
                "close-other-tabs" => {
                    if let Ok(keep_id) = value.parse::<u64>() {
                        let closed = {
                            let current = tabs_for_ipc.borrow();
                            current.iter().filter(|tab| tab.id != keep_id && !tab.pinned)
                                .map(|tab| ClosedTab { url: tab.url.clone(), title: tab.title.clone(),
                                    closed_at: 0, pinned: tab.pinned, group: tab.group.clone() })
                                .collect::<Vec<_>>()
                        };
                        if let Ok(mut data) = library_for_ipc.lock() {
                            for tab in closed { data.record_closed_tab(tab); }
                        }
                        tabs_for_ipc.borrow_mut().retain(|tab| tab.id == keep_id || tab.pinned);
                        active_for_ipc.set(keep_id);
                        update_visibility(&tabs_for_ipc, keep_id);
                        resize_webviews(size_for_ipc.get(), &chrome_for_ipc, &tabs_for_ipc,
                            &active_for_ipc, &video_fullscreen_for_ipc);
                        persist_session(&tabs_for_ipc, &active_for_ipc, &library_for_ipc);
                    }
                }
                "back" => {
                    let active_view = {
                        let current_tabs = tabs_for_ipc.borrow();
                        current_tabs
                            .iter()
                            .find(|tab| tab.id == active_for_ipc.get())
                            .map(|tab| Rc::clone(&tab.view))
                    };
                    if let Some(view) = active_view {
                        if let Err(err) = view.go_back() {
                            warn!("Zurück-Navigation nicht möglich: {err}");
                        }
                    }
                }
                "forward" => {
                    let active_view = {
                        let current_tabs = tabs_for_ipc.borrow();
                        current_tabs
                            .iter()
                            .find(|tab| tab.id == active_for_ipc.get())
                            .map(|tab| Rc::clone(&tab.view))
                    };
                    if let Some(view) = active_view {
                        if let Err(err) = view.go_forward() {
                            warn!("Vorwärts-Navigation nicht möglich: {err}");
                        }
                    }
                }
                "reload" => {
                    let active_view = {
                        let current_tabs = tabs_for_ipc.borrow();
                        current_tabs
                            .iter()
                            .find(|tab| tab.id == active_for_ipc.get())
                            .map(|tab| Rc::clone(&tab.view))
                    };
                    if let Some(view) = active_view {
                        let _ = view.reload();
                    }
                }
                "home" => {
                    load_home_page(
                        active_for_ipc.get(),
                        &tabs_for_ipc,
                        &active_for_ipc,
                        &chrome_for_ipc,
                        &status_for_ipc,
                        &preferences_for_ipc,
                    );
                    persist_session(&tabs_for_ipc, &active_for_ipc, &library_for_ipc);
                }
                "open-library" => {
                    let id = next_id_for_ipc.get();
                    next_id_for_ipc.set(id.saturating_add(1));
                    let section = match value {
                        "history" | "downloads" | "closed" | "permissions" => value,
                        _ => "bookmarks",
                    };
                    match create_library_tab(
                        id, section, &web_context_for_ipc, &fixed_for_ipc, &size_for_ipc,
                        &tabs_for_ipc, &active_for_ipc, &chrome_for_ipc, &status_for_ipc,
                        &preferences_for_ipc, &window_for_ipc, &fullscreen_for_ipc,
                        &video_fullscreen_for_ipc, &restore_fullscreen_for_ipc,
                        &shield_for_ipc, &library_for_ipc,
                    ) {
                        Ok(()) => set_status(
                            format!("NOVA Library · {section}"),
                            &chrome_for_ipc, &tabs_for_ipc, &active_for_ipc, &status_for_ipc,
                        ),
                        Err(err) => warn!("NOVA Library could not be opened: {err}"),
                    }
                }
                "open-settings" => {
                    let id = next_id_for_ipc.get();
                    next_id_for_ipc.set(id.saturating_add(1));
                    let current_size = size_for_ipc.get();
                    let page_result = {
                        let mut context = web_context_for_ipc.borrow_mut();
                        make_page_view(
                            id,
                            &mut *context,
                            &fixed_for_ipc,
                            current_size,
                            &tabs_for_ipc,
                            &active_for_ipc,
                            &chrome_for_ipc,
                            &status_for_ipc,
                            &preferences_for_ipc,
                            &window_for_ipc,
                            &fullscreen_for_ipc,
                            &video_fullscreen_for_ipc,
                            &restore_fullscreen_for_ipc,
                            &size_for_ipc,
                            &shield_for_ipc,
                            &library_for_ipc,
                        )
                    };
                    match page_result {
                        Ok(view) => {
                            let settings_snapshot = preferences_for_ipc.borrow().clone();
                            apply_adblock_to_new_view(&view, &settings_snapshot, &shield_for_ipc);
                            let (native_rules, converted_filters) =
                                shield_rule_stats(&shield_for_ipc);
                            let settings_html = settings_page_html(
                                &settings_snapshot,
                                native_rules,
                                converted_filters,
                            );
                            if let Err(err) = view.load_html(&settings_html) {
                                set_status(
                                    format!(
                                        "{}: {err}",
                                        localized_text(
                                            &settings_snapshot.language,
                                            "status.settings_open_failed"
                                        )
                                    ),
                                    &chrome_for_ipc,
                                    &tabs_for_ipc,
                                    &active_for_ipc,
                                    &status_for_ipc,
                                );
                            } else {
                                let existing_views = {
                                    let current_tabs = tabs_for_ipc.borrow();
                                    current_tabs
                                        .iter()
                                        .map(|tab| Rc::clone(&tab.view))
                                        .collect::<Vec<_>>()
                                };
                                for existing_view in existing_views {
                                    let _ = existing_view.set_visible(false);
                                }
                                tabs_for_ipc.borrow_mut().push(BrowserTab {
                                    id,
                                    title: format!(
                                        "{} · NOVA",
                                        localized_text(
                                            &settings_snapshot.language,
                                            "settings.title"
                                        )
                                    ),
                                    url: "nova://settings".to_string(),
                                    pinned: false,
                                    group: String::new(),
                                    view,
                                });
                                active_for_ipc.set(id);
                                persist_session(&tabs_for_ipc, &active_for_ipc, &library_for_ipc);
                                set_status(
                                    localized_text(
                                        &settings_snapshot.language,
                                        "status.settings_opened",
                                    ),
                                    &chrome_for_ipc,
                                    &tabs_for_ipc,
                                    &active_for_ipc,
                                    &status_for_ipc,
                                );
                            }
                        }
                        Err(err) => {
                            let language = { preferences_for_ipc.borrow().language.clone() };
                            set_status(
                                format!(
                                    "{}: {err}",
                                    localized_text(&language, "status.settings_open_failed")
                                ),
                                &chrome_for_ipc,
                                &tabs_for_ipc,
                                &active_for_ipc,
                                &status_for_ipc,
                            )
                        }
                    }
                }
                "new-tab" => {
                    let id = next_id_for_ipc.get();
                    next_id_for_ipc.set(id.saturating_add(1));
                    let current_size = size_for_ipc.get();
                    let page_result = {
                        let mut context = web_context_for_ipc.borrow_mut();
                        make_page_view(
                            id,
                            &mut *context,
                            &fixed_for_ipc,
                            current_size,
                            &tabs_for_ipc,
                            &active_for_ipc,
                            &chrome_for_ipc,
                            &status_for_ipc,
                            &preferences_for_ipc,
                            &window_for_ipc,
                            &fullscreen_for_ipc,
                            &video_fullscreen_for_ipc,
                            &restore_fullscreen_for_ipc,
                            &size_for_ipc,
                            &shield_for_ipc,
                            &library_for_ipc,
                        )
                    };
                    match page_result {
                        Ok(view) => {
                            let adblock_preferences = preferences_for_ipc.borrow().clone();
                            apply_adblock_to_new_view(&view, &adblock_preferences, &shield_for_ipc);
                            let existing_views = {
                                let current_tabs = tabs_for_ipc.borrow();
                                current_tabs
                                    .iter()
                                    .map(|tab| Rc::clone(&tab.view))
                                    .collect::<Vec<_>>()
                            };
                            for existing_view in existing_views {
                                let _ = existing_view.set_visible(false);
                            }
                            tabs_for_ipc.borrow_mut().push(BrowserTab {
                                id,
                                title: localized_text(
                                    &preferences_for_ipc.borrow().language,
                                    "chrome.new_tab",
                                ),
                                url: HOME_URL.to_string(),
                                pinned: false,
                                group: String::new(),
                                view,
                            });
                            active_for_ipc.set(id);
                            persist_session(&tabs_for_ipc, &active_for_ipc, &library_for_ipc);
                            let language = { preferences_for_ipc.borrow().language.clone() };
                            set_status(
                                localized_text(&language, "status.new_tab_opened"),
                                &chrome_for_ipc,
                                &tabs_for_ipc,
                                &active_for_ipc,
                                &status_for_ipc,
                            );
                        }
                        Err(err) => {
                            let language = { preferences_for_ipc.borrow().language.clone() };
                            set_status(
                                format!(
                                    "{}: {err}",
                                    localized_text(&language, "status.new_tab_failed")
                                ),
                                &chrome_for_ipc,
                                &tabs_for_ipc,
                                &active_for_ipc,
                                &status_for_ipc,
                            )
                        }
                    }
                }
                "activate-tab" => {
                    if let Ok(id) = value.parse::<u64>() {
                        select_tab(
                            id,
                            &tabs_for_ipc,
                            &active_for_ipc,
                            &chrome_for_ipc,
                            &status_for_ipc,
                            &preferences_for_ipc,
                            &size_for_ipc,
                            &video_fullscreen_for_ipc,
                        );
                        persist_session(&tabs_for_ipc, &active_for_ipc, &library_for_ipc);
                    }
                }
                "close-tab" => {
                    let id = active_for_ipc.get();
                    let closing = {
                        let current = tabs_for_ipc.borrow();
                        current.iter().find(|tab| tab.id == id).map(|tab| ClosedTab {
                            url: tab.url.clone(),
                            title: tab.title.clone(),
                            closed_at: 0,
                            pinned: tab.pinned,
                            group: tab.group.clone(),
                        })
                    };
                    if let Some(closed) = closing {
                        if let Ok(mut data) = library_for_ipc.lock() { data.record_closed_tab(closed); }
                    }
                    let len = tabs_for_ipc.borrow().len();
                    if len <= 1 {
                        let only_view = tabs_for_ipc
                            .borrow()
                            .first()
                            .map(|tab| Rc::clone(&tab.view));
                        if let Some(view) = only_view {
                            let language = { preferences_for_ipc.borrow().language.clone() };
                            let _ = view.load_html(&localized_home_html(&language));
                        }
                        if let Some(tab) = tabs_for_ipc.borrow_mut().first_mut() {
                            let language = { preferences_for_ipc.borrow().language.clone() };
                            tab.title = localized_text(&language, "chrome.new_tab");
                            tab.url = HOME_URL.to_string();
                        }
                    } else {
                        // Berechne den Index in einem eigenen Borrow-Scope.
                        // Ein if-let-Ausdruck kann seinen Ref-Borrow bis zum Ende
                        // des gesamten if-let-Statements halten. Ein anschließendes
                        // borrow_mut() würde dann mit "RefCell already borrowed" paniken.
                        let index = {
                            let current_tabs = tabs_for_ipc.borrow();
                            current_tab_index(&current_tabs, id)
                        };

                        if let Some(index) = index {
                            let new_id = {
                                let mut current_tabs = tabs_for_ipc.borrow_mut();
                                current_tabs.remove(index);
                                let new_index = index.min(current_tabs.len() - 1);
                                current_tabs[new_index].id
                            };

                            active_for_ipc.set(new_id);
                            update_visibility(&tabs_for_ipc, new_id);
                            resize_webviews(
                                size_for_ipc.get(),
                                &chrome_for_ipc,
                                &tabs_for_ipc,
                                &active_for_ipc,
                                &video_fullscreen_for_ipc,
                            );
                        }
                    }
                    let language = { preferences_for_ipc.borrow().language.clone() };
                    persist_session(&tabs_for_ipc, &active_for_ipc, &library_for_ipc);
                    set_status(
                        localized_text(&language, "status.tab_closed"),
                        &chrome_for_ipc,
                        &tabs_for_ipc,
                        &active_for_ipc,
                        &status_for_ipc,
                    );
                }
                "toggle-fullscreen" => {
                    let now_fullscreen = !fullscreen_for_ipc.get();
                    fullscreen_for_ipc.set(now_fullscreen);
                    if now_fullscreen {
                        window_for_ipc.set_fullscreen(Some(Fullscreen::Borderless(None)));
                    } else {
                        window_for_ipc.set_fullscreen(None);
                        window_for_ipc.set_maximized(true);
                    }
                }
                "clear-data" => {
                    let active_view = {
                        let current_tabs = tabs_for_ipc.borrow();
                        current_tabs
                            .iter()
                            .find(|tab| tab.id == active_for_ipc.get())
                            .map(|tab| Rc::clone(&tab.view))
                    };
                    if let Some(view) = active_view {
                        let language = { preferences_for_ipc.borrow().language.clone() };
                        match view.clear_all_browsing_data() {
                            Ok(()) => set_status(
                                localized_text(&language, "status.website_data_cleared"),
                                &chrome_for_ipc,
                                &tabs_for_ipc,
                                &active_for_ipc,
                                &status_for_ipc,
                            ),
                            Err(err) => set_status(
                                format!(
                                    "{}: {err}",
                                    localized_text(&language, "status.website_data_clear_failed")
                                ),
                                &chrome_for_ipc,
                                &tabs_for_ipc,
                                &active_for_ipc,
                                &status_for_ipc,
                            ),
                        }
                    }
                }
                "devtools" => {
                    let active_view = {
                        let current_tabs = tabs_for_ipc.borrow();
                        current_tabs
                            .iter()
                            .find(|tab| tab.id == active_for_ipc.get())
                            .map(|tab| Rc::clone(&tab.view))
                    };
                    if let Some(view) = active_view {
                        view.open_devtools();
                    }
                }
                _ => warn!("Unbekannte NOVA-Aktion: {action}"),
            }

            sync_chrome(
                &chrome_for_ipc,
                &tabs_for_ipc,
                &active_for_ipc,
                &status_for_ipc,
            );
            sync_bookmark_bar(&chrome_for_ipc, &library_for_ipc);
            sync_bookmark_state(&chrome_for_ipc, &tabs_for_ipc, &active_for_ipc, &library_for_ipc);
            sync_shield_site_button(
                &chrome_for_ipc,
                &tabs_for_ipc,
                &active_for_ipc,
                &preferences_for_ipc,
            );
            sync_home_pages(&tabs_for_ipc, &library_for_ipc);
        })
        .build_gtk(&fixed)?;

    *chrome.borrow_mut() = Some(Rc::new(chrome_view));
    sync_chrome(&chrome, &tabs, &active, &status);
    sync_bookmark_bar(&chrome, &library);
    sync_bookmark_state(&chrome, &tabs, &active, &library);
    sync_shield_site_button(&chrome, &tabs, &active, &preferences);
    apply_chrome_preferences(&chrome, &startup_prefs);

    // Once background downloads finish, compile and attach the refreshed
    // filter set on the GTK main context. The first launch therefore starts
    // immediately with cached/fallback rules and upgrades Shield in-place.
    let tabs_for_filter_refresh = Rc::clone(&tabs);
    let shield_for_filter_refresh = Rc::clone(&shield_runtime);
    let prefs_for_filter_refresh = Rc::clone(&preferences);
    glib::timeout_add_local(Duration::from_millis(350), move || {
        match filter_update_rx.try_recv() {
            Ok(()) => {
                let snapshot = prefs_for_filter_refresh.borrow().clone();
                if snapshot.adblock_enabled {
                    if let Err(err) = rebuild_native_filter(&snapshot, &shield_for_filter_refresh) {
                        warn!("NOVA Shield refreshed rules could not be compiled: {err}");
                    }
                }
                refresh_adblock_filter(
                    snapshot,
                    &tabs_for_filter_refresh,
                    &shield_for_filter_refresh,
                );
                glib::ControlFlow::Break
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
        }
    });

    // Poll only the active download files for real bytes written. Wry does not
    // expose total response size/progress, so the UI uses an indeterminate bar
    // and this byte counter rather than inventing a percentage.
    let download_progress_library = Arc::clone(&library);
    let download_progress_tabs = Rc::clone(&tabs);
    glib::timeout_add_local(Duration::from_millis(900), move || {
        let changed = download_progress_library
            .lock()
            .map(|mut data| data.refresh_download_progress())
            .unwrap_or(false);
        if changed {
            sync_library_pages(&download_progress_tabs, &download_progress_library);
        }
        glib::ControlFlow::Continue
    });
    fixed.show_all();

    // Vollbild wird bereits beim Erzeugen des Fensters angefordert.
    // Der Button kann es später über den Tao-Window-Handle umschalten.
    fullscreen.set(startup_prefs.start_fullscreen);

    let window_for_events = Rc::clone(&window);
    let size_for_events = Rc::clone(&size);
    let chrome_for_events = Rc::clone(&chrome);
    let tabs_for_events = Rc::clone(&tabs);
    let active_for_events = Rc::clone(&active);
    let video_fullscreen_for_events = Rc::clone(&video_fullscreen);
    let library_for_events = Arc::clone(&library);

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                persist_session(&tabs_for_events, &active_for_events, &library_for_events);
                *control_flow = ControlFlow::Exit;
            }
            Event::WindowEvent {
                event: WindowEvent::Resized(physical),
                ..
            } => {
                let logical = physical.to_logical::<u32>(window_for_events.scale_factor());
                let new_size = (logical.width.max(1), logical.height.max(1));
                size_for_events.set(new_size);
                resize_webviews(
                    new_size,
                    &chrome_for_events,
                    &tabs_for_events,
                    &active_for_events,
                    &video_fullscreen_for_events,
                );
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{
        AddressTarget, BrowserPrefs, HOME_URL, adblock_initialization_script, escape_html,
        page_ipc_action_allowed, resolve_address, resolve_search_shortcut,
        safe_download_filename, selected_filter_lists, unique_download_path,
    };
    use adblock::{FilterSet, lists::ParseOptions};
    use serde_json::Value;
    use std::path::Path;

    #[test]
    fn default_shield_includes_adguard_base_and_tracking_lists() {
        let selected = selected_filter_lists(&BrowserPrefs::default());
        assert!(selected.contains(&"adguard-base"));
        assert!(selected.contains(&"adguard-tracking"));
    }

    #[test]
    fn shield_initialization_contains_popup_and_youtube_protections() {
        let script = adblock_initialization_script(&BrowserPrefs::default());
        assert!(script.contains("\"blockPopups\":true"));
        assert!(script.contains("youtube.com"));
        assert!(script.contains("trySkipAd"));
    }

    #[test]
    fn accepts_https_urls() {
        match resolve_address("https://example.com/path").expect("valid URL") {
            AddressTarget::Web(url) => assert_eq!(url.as_str(), "https://example.com/path"),
            AddressTarget::Search(_) => panic!("expected a web URL"),
        }
    }

    #[test]
    fn adds_https_to_plain_hostnames() {
        match resolve_address("example.com").expect("valid hostname") {
            AddressTarget::Web(url) => assert_eq!(url.as_str(), "https://example.com/"),
            AddressTarget::Search(_) => panic!("expected a web URL"),
        }
    }

    #[test]
    fn treats_plain_text_as_search() {
        match resolve_address("rust browser engine").expect("search query") {
            AddressTarget::Search(query) => assert_eq!(query, "rust browser engine"),
            AddressTarget::Web(_) => panic!("expected a search query"),
        }
    }

    #[test]
    fn keyword_search_shortcuts_open_their_target_search_pages() {
        let cases = [
            ("!yt cats", "www.youtube.com", "search_query"),
            ("!w rust", "en.wikipedia.org", "search"),
            ("!gh webkit", "github.com", "q"),
            ("!r linux", "www.reddit.com", "q"),
        ];
        for (input, host, parameter) in cases {
            match resolve_address(input).expect("shortcut should resolve") {
                AddressTarget::Web(url) => {
                    assert_eq!(url.host_str(), Some(host));
                    assert!(url.query_pairs().any(|(key, value)| key == parameter && !value.is_empty()));
                }
                AddressTarget::Search(_) => panic!("expected shortcut to open a target search page"),
            }
        }
    }

    #[test]
    fn unknown_shortcut_prefix_remains_a_nova_search_query() {
        match resolve_address("!unknown query").expect("plain query") {
            AddressTarget::Search(query) => assert_eq!(query, "!unknown query"),
            AddressTarget::Web(_) => panic!("unknown keywords must not bypass NOVA Search"),
        }
    }

    #[test]
    fn rejects_unsupported_schemes() {
        assert!(resolve_address("ftp://example.com").is_err());
    }

    #[test]
    fn allowlist_matches_only_exact_hosts_and_subdomains() {
        assert!(super::is_url_allowlisted(
            "https://example.com/path",
            "example.com"
        ));
        assert!(super::is_url_allowlisted(
            "https://shop.example.com/",
            "example.com"
        ));
        assert!(!super::is_url_allowlisted(
            "https://notexample.com/",
            "example.com"
        ));
    }

    #[test]
    fn sanitizes_adblock_allowlist() {
        assert_eq!(
            super::sanitize_allowlist("https://Example.com/path\n*.test.org, invalid host"),
            "example.com\ntest.org"
        );
    }

    #[test]
    fn adblock_lists_convert_to_native_webkit_rules() {
        let mut filters = FilterSet::new(true);
        filters.add_filter_list(
            "||ads.example^$third-party\nexample.com##.ad-banner".to_string(),
            ParseOptions::default(),
        );
        let (rules, converted) = filters.into_content_blocking().expect("convert ABP rules");
        assert!(!rules.is_empty());
        assert!(!converted.is_empty());
        assert!(serde_json::to_string(&rules).is_ok());
    }

    #[test]
    fn adblock_script_contains_balanced_domains_and_allowlist() {
        let mut prefs = super::BrowserPrefs::default();
        prefs.adblock_allowlist = "example.com".to_string();
        let script = super::adblock_initialization_script(&prefs);
        assert!(script.contains("doubleclick.net"));
        assert!(script.contains("example.com"));
        assert!(script.contains("Blocked by NOVA Shield"));
    }

    #[test]
    fn strict_adblock_mode_adds_extra_domains() {
        let mut prefs = super::BrowserPrefs::default();
        prefs.adblock_mode = "strict".to_string();
        let domains = super::adblock_domains_for_mode(&prefs.adblock_mode);
        assert!(domains.contains(&"clarity.ms"));
        assert!(domains.contains(&"doubleclick.net"));
    }

    #[test]
    fn native_shield_compiles_builtin_youtube_rules_without_network() {
        let prefs = super::BrowserPrefs::default();
        let cache_dir =
            std::env::temp_dir().join(format!("nova-shield-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache_dir);
        std::fs::create_dir_all(&cache_dir).expect("test cache directory");
        let (json_bytes, native_rules, converted_filters) =
            super::compile_native_filter_json(&prefs, &cache_dir)
                .expect("built-in filters should compile without downloaded lists");
        let rules: Value = serde_json::from_slice(&json_bytes).expect("WebKit rules JSON");
        assert!(native_rules > 0);
        assert!(converted_filters > 0);
        assert!(rules.as_array().is_some());
        let text = String::from_utf8(json_bytes).expect("UTF-8 JSON");
        assert!(text.contains("ytp-ad-overlay-container"));
        // adblock-rust converts ABP host patterns to WebKit regular expressions
        // (for example, the dots in youtube.com are escaped). Check the stable
        // endpoint path rather than the uncompiled source-rule spelling.
        assert!(
            text.contains("get_midroll_info"),
            "compiled WebKit rules should retain the YouTube mid-roll endpoint"
        );
        assert!(
            !text.contains("googlevideo.com"),
            "never block YouTube video segments"
        );
        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn adblock_engine_returns_url_specific_cosmetic_selectors() {
        let mut filters = FilterSet::new(true);
        filters.add_filter_list(
            "example.com##.ad-banner\n##.generic-ad\n".to_string(),
            ParseOptions::default(),
        );
        let engine = super::Engine::new_with_filter_set(filters);
        let resources = engine.url_cosmetic_resources("https://example.com/");
        assert!(resources.hide_selectors.contains(".ad-banner"));
        assert!(!resources.generichide);
        let dynamic = engine.hidden_class_id_selectors(
            ["generic-ad"],
            std::iter::empty::<&str>(),
            &resources.exceptions,
        );
        assert!(
            dynamic
                .iter()
                .any(|selector| selector.contains("generic-ad"))
        );
    }

    #[test]
    fn turtlecute_test_host_cosmetic_rules_are_returned_by_engine() {
        let mut filters = FilterSet::new(true);
        filters.add_filter_list(
            super::TURTLECUTE_COSMETIC_RULES.to_string(),
            ParseOptions::default(),
        );
        let engine = super::Engine::new_with_filter_set(filters);
        let resources = engine.url_cosmetic_resources("https://adblock.turtlecute.org/");
        assert!(
            resources
                .hide_selectors
                .contains(".adbox.banner_ads.adsbox")
        );
        assert!(resources.hide_selectors.contains(".textads"));
    }

    #[test]
    fn turtlecute_script_rules_are_converted_for_test_site() {
        let mut filters = FilterSet::new(true);
        filters.add_filter_list(
            super::PRIORITY_AD_SCRIPT_RULES.to_string(),
            ParseOptions::default(),
        );
        let (rules, converted) = filters
            .into_content_blocking()
            .expect("convert test site script filters");
        let serialized = serde_json::to_string(&rules).expect("serialize WebKit rules");
        assert!(!converted.is_empty());
        assert!(
            serialized.contains("pagead"),
            "compiled rules should block pagead.js"
        );
        assert!(
            serialized.contains("widget/ads"),
            "compiled rules should block the ads widget path"
        );
    }

    #[test]
    fn optional_turtlecute_host_list_is_only_selected_when_enabled() {
        let mut prefs = super::BrowserPrefs::default();
        assert!(!super::selected_filter_lists(&prefs).contains(&"turtlecute-test"));
        prefs.adblock_turtlecute_list = true;
        assert!(super::selected_filter_lists(&prefs).contains(&"turtlecute-test"));
        assert!(
            super::FILTER_LISTS
                .iter()
                .any(|(name, url)| *name == "turtlecute-test"
                    && *url == "https://adblock.turtlecute.org/d3host.adblock")
        );
    }

    #[test]
    fn priority_rules_cover_reported_ad_script_providers() {
        let mut prefs = super::BrowserPrefs::default();
        let cache_dir =
            std::env::temp_dir().join(format!("nova-priority-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache_dir);
        std::fs::create_dir_all(&cache_dir).expect("test cache directory");
        let (json_bytes, _, _) = super::compile_native_filter_json(&prefs, &cache_dir)
            .expect("priority ad-script rules should compile");
        let text = String::from_utf8(json_bytes).expect("UTF-8 WebKit rules");
        for fragment in [
            "amazon-adsystem",
            "fbevents",
            "tiktok",
            "yandex",
            "unityads",
            "oppomobile",
            "xiaomi",
            "huawei",
            "iadsdk",
        ] {
            assert!(
                text.contains(fragment),
                "compiled rules should include {fragment}"
            );
        }
        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn balanced_mode_uses_core_privacy_compatibility_and_security_lists() {
        let prefs = super::BrowserPrefs::default();
        let lists = super::selected_filter_lists(&prefs);
        assert!(lists.contains(&"easylist"));
        assert!(lists.contains(&"easyprivacy"));
        assert!(lists.contains(&"easylist-germany"));
        assert!(lists.contains(&"brave-unbreak"));
        assert!(lists.contains(&"ublock-filters"));
        assert!(lists.contains(&"ublock-privacy"));
        assert!(lists.contains(&"ublock-unbreak"));
        assert!(lists.contains(&"peter-lowe"));
        assert!(lists.contains(&"ublock-badware"));
        assert!(lists.contains(&"ublock-resource-abuse"));
        assert!(lists.contains(&"antiadblock"));
        assert!(lists.contains(&"urlhaus"));
        assert!(!lists.contains(&"fanboy-annoyance"));
        assert!(!lists.contains(&"easylist-cookie"));
        for name in lists {
            assert!(
                super::FILTER_LISTS
                    .iter()
                    .any(|(available, _)| *available == name),
                "selected list {name} has a download source"
            );
        }
    }

    #[test]
    fn strict_mode_enables_annoyance_and_cookie_lists() {
        let mut prefs = super::BrowserPrefs::default();
        prefs.adblock_mode = "strict".to_string();
        let lists = super::selected_filter_lists(&prefs);
        assert!(lists.contains(&"fanboy-annoyance"));
        assert!(lists.contains(&"easylist-cookie"));
        assert!(lists.contains(&"ublock-annoyances"));
    }

    #[test]
    fn shield_defaults_enable_anti_adblock_and_malware_lists() {
        let prefs = super::BrowserPrefs::default();
        assert!(prefs.adblock_enabled);
        assert!(prefs.adblock_anti_adblock);
        assert!(prefs.adblock_malware);
        assert!(!prefs.adblock_annoyances);
    }

    #[test]
    fn escapes_html_special_characters() {
        assert_eq!(escape_html("<a & \"b\">"), "&lt;a &amp; &quot;b&quot;&gt;");
    }

    #[test]
    fn locale_catalog_contains_all_supported_languages() {
        let catalog: Value =
            serde_json::from_str(super::LOCALE_CATALOG).expect("valid locale catalog");
        let english = catalog
            .get("en")
            .and_then(Value::as_object)
            .expect("English locale exists");
        for language in super::SUPPORTED_LANGUAGES {
            let locale = catalog
                .get(*language)
                .and_then(Value::as_object)
                .unwrap_or_else(|| panic!("supported locale {language} exists"));
            assert_eq!(
                locale.len(),
                english.len(),
                "locale {language} has the same number of keys as English"
            );
            for key in english.keys() {
                assert!(
                    locale.contains_key(key),
                    "locale {language} is missing {key}"
                );
                assert!(
                    locale.get(key).and_then(Value::as_str).is_some(),
                    "locale {language} has a non-string value for {key}"
                );
            }
        }
    }

    #[test]
    fn english_is_the_default_language() {
        assert_eq!(super::BrowserPrefs::default().language, "en");
    }

    #[test]
    fn optional_community_list_is_off_by_default() {
        assert!(!super::BrowserPrefs::default().adblock_turtlecute_list);
    }

    #[test]
    fn popup_blocking_is_enabled_by_default() {
        assert!(super::BrowserPrefs::default().block_popups);
    }

    #[test]
    fn custom_filter_rules_are_empty_by_default() {
        assert!(
            super::BrowserPrefs::default()
                .custom_filter_rules
                .is_empty()
        );
    }

    #[test]
    fn custom_filter_rules_keep_abp_syntax_and_drop_unrelated_content() {
        let sanitized = super::sanitize_custom_filter_rules(
            "! user rules\n||ads.example^\nads.example.net\nexample.com##.sponsored\n<script>alert(1)</script>\nplain text\n",
        );
        assert_eq!(
            sanitized,
            "! user rules\n||ads.example^\nads.example.net\nexample.com##.sponsored\n"
        );
    }

    #[test]
    fn custom_filter_rules_obey_total_size_and_line_limits() {
        let long_rule = format!("||{}.example^\n", "a".repeat(180));
        let oversized = long_rule.repeat(super::MAX_CUSTOM_FILTER_LINES);
        let sanitized = super::sanitize_custom_filter_rules(&oversized);
        assert!(sanitized.len() <= super::MAX_CUSTOM_FILTER_BYTES);
        assert!(sanitized.lines().count() <= super::MAX_CUSTOM_FILTER_LINES);
        assert!(
            !super::sanitize_custom_filter_rules(&format!("||{}^\n", "a".repeat(5_000)))
                .contains("aaaa")
        );
    }

    #[test]
    fn accepts_small_raw_adblock_lists_without_metadata() {
        assert!(super::valid_filter_list("||ads.example.test^\n"));
        assert!(super::valid_filter_list("example.com##.ad-banner\n"));
    }

    #[test]
    fn rejects_html_and_header_only_filter_downloads() {
        assert!(!super::valid_filter_list("<html>not a filter list</html>"));
        assert!(!super::valid_filter_list(
            "[Adblock Plus 2.0]\n! Title: fake response\n! Version: 1\n"
        ));
    }

    #[test]
    fn rejects_filter_downloads_over_the_size_limit() {
        let oversized = "x".repeat(super::MAX_FILTER_LIST_BYTES + 1);
        assert!(!super::valid_filter_list(&oversized));
    }

    #[test]
    fn page_ipc_is_scoped_to_trusted_internal_contexts() {
        assert!(page_ipc_action_allowed(HOME_URL, "search"));
        assert!(page_ipc_action_allowed("rust browser", "search"));
        assert!(!page_ipc_action_allowed("https://example.com/", "search"));

        assert!(page_ipc_action_allowed("nova://settings", "set-preference"));
        assert!(page_ipc_action_allowed("nova://settings", "clear-data"));
        assert!(!page_ipc_action_allowed(
            "https://evil.example/",
            "set-preference"
        ));
        assert!(!page_ipc_action_allowed(
            "https://evil.example/",
            "clear-data"
        ));
        assert!(!page_ipc_action_allowed(
            "data:text/html,hi",
            "set-language"
        ));
    }

    #[test]
    fn cosmetic_ipc_is_only_allowed_from_http_pages() {
        assert!(page_ipc_action_allowed(
            "https://example.com/",
            "nova-cosmetic-resources"
        ));
        assert!(!page_ipc_action_allowed(
            "nova://settings",
            "nova-cosmetic-resources"
        ));
        assert!(!page_ipc_action_allowed(
            "data:text/html,hi",
            "nova-cosmetic-generic"
        ));
    }

    #[test]
    fn download_filename_is_sanitized_and_uses_url_fallback() {
        assert_eq!(
            safe_download_filename(
                Path::new("../../evil\\name.txt"),
                "https://example.com/file"
            ),
            "evilname.txt"
        );
        assert_eq!(
            safe_download_filename(Path::new(""), "https://example.com/archive.tar.gz"),
            "archive.tar.gz"
        );
        assert_eq!(
            safe_download_filename(Path::new(".."), "https://example.com/"),
            "download"
        );
    }

    #[test]
    fn download_destinations_do_not_overwrite_existing_files() {
        let directory =
            std::env::temp_dir().join(format!("nova-download-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("temporary downloads directory");
        std::fs::write(directory.join("file.txt"), b"existing").expect("existing file");
        let target = unique_download_path(&directory, "file.txt");
        assert_eq!(
            target.file_name().and_then(|name| name.to_str()),
            Some("file (1).txt")
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn download_destination_uses_a_private_safe_filename() {
        let directory = std::env::temp_dir().join(format!(
            "nova-download-destination-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        let target = super::download_destination_in(
            &directory,
            "https://example.com/report.pdf",
            Path::new("/tmp/../../report.pdf"),
        )
        .expect("download destination");
        assert_eq!(target.parent(), Some(directory.as_path()));
        assert_eq!(
            target.file_name().and_then(|name| name.to_str()),
            Some("report.pdf")
        );
        let _ = std::fs::remove_dir_all(&directory);
    }
}
