# Changelog

## 0.5.0 (unreleased)

- Fixed address-bar input being overwritten by host synchronization: an active edit session is now preserved even if the embedded WebView briefly loses DOM focus.
- Fixed managed downloads failing in existing but non-writable XDG folders: NOVA now tests actual file creation in each candidate folder and falls back to the WebKit suggested folder, ~/Downloads or a temporary NOVA Downloads folder; the library adopts the final path reported at completion and startup/failure reasons are shown in the status bar.
- Improved permission prompts with the committed page origin and a modal dialog attached to the NOVA window.
- Improved bookmark toggling by reading the live WebKit URL/title rather than relying only on cached tab metadata; failures are now reported in the status bar.
- Removed page-wide DOM scans, generic class/id harvesting and per-request fetch/XHR/beacon JavaScript wrappers from NOVA Shield's normal-page path; retained native WebKit network rules, URL-specific cosmetic filters applied at page load, and the YouTube-only helper to reduce browser benchmark overhead.
- Added HaGeZi Multi Pro Mini to Strict mode for broader network/domain coverage; its GPL-3.0 list remains a runtime download with separate upstream terms.

- Added an atomic local browser library for bookmarks, folders, history, search history, downloads, closed tabs, permissions and session state.
- Added a dedicated library page with bookmark folder filtering, bookmark organization, history/download cleanup, file reveal/open, download retry and permission management.
- Added toolbar controls for bookmarking, library/history/download access and site-level NOVA Shield exceptions.
- Added immediate local-history and asynchronous local SearXNG autocomplete suggestions to the address bar and start page, plus !yt, !w, !gh and !r search shortcuts.
- Personalized the start page with saved bookmarks, recent and most-visited pages; added up to 16 editable custom shortcut tiles with remove actions.
- Moved NOVA Search requests off the GTK/WebKit UI thread and added a web-search fallback only when local NOVA Search is unavailable.
- Added website permission prompts with one-time and persistent allow/block choices.
- Added session restoration, pinned tabs, tab groups, duplicate/close-other actions and recently closed tab restoration.
- Added keyboard shortcuts for bookmarks, history, downloads and recently closed tabs.
- Kept browser library data separate from the WebKit cookie/profile directory; use owner-only Unix file permissions and atomic writes.
- Added tests for local library serialization, URL validation and suggestion behavior.
- Download manager records actual WebKit lifecycle state, live bytes written, completed file sizes and retry actions; total-byte percentages are unavailable from the current Wry API.


## 0.4.12 (unreleased)

- Restricted page-originated IPC: ordinary websites can no longer change browser preferences, change the language, clear browser data or invoke settings actions.
- Limited cosmetic-filter IPC to real HTTP(S) page URLs and blocked top-level `data:` navigations.
- Added a default-deny WebView permission policy until NOVA has a user-facing per-site permission manager.
- Added managed download handling: sanitize suggested filenames, use the user's XDG Downloads directory and avoid intentionally overwriting existing files.
- Added a native, configurable pop-up blocker (enabled by default) for `window.open()` requests.
- Added a custom ABP/uBlock-compatible rule editor with persistent preferences, input limits and immediate Shield recompilation.
- Bound filter-list downloads to 40 MiB while streaming, require recognizable filter syntax and retain the last good cache on failure.
- Added tests for IPC authorization, filter-list validation and download path handling.
- Added GitHub Actions Linux CI for formatting, cargo check and unit tests.
- Avoided rebuilding the complete browser tab strip for status-only updates; tab buttons are reconciled by stable ID.
- Limited resize work to the active WebView instead of iterating every retained tab.
- Batched and bounded dynamic DOM fallback scans and deferred the initial scan until the page is idle.
- Moved remote filter-list refresh off the startup/UI thread and recompile/re-attach Shield after the worker finishes.
- Added AdGuard Base and Tracking Protection subscriptions to the default Shield set.
- Extended popup protection to intercept scripted `window.open()` calls while preserving live preference changes.
- Added best-effort YouTube skip-button, ad-overlay and temporary ad-speed handling that respects Shield and the per-site allowlist; this is not a guarantee because YouTube's first-party ad delivery and player changes limit WebKit-based blocking.

## 0.4.11

- Added URL-aware cosmetic filtering through Brave's `adblock-rust` Engine.
- Added dynamic generic class/id selector discovery with bounded IPC batches.
- Added priority network rules for reported Amazon, Meta, X/Twitter, TikTok, Yahoo, Yandex, Unity and mobile OEM ad-script endpoints.
- Added the exact narrowly-scoped cosmetic and ad-script compatibility rules documented by AdBlockTest for its own test domain.
- Added an opt-in, runtime-downloaded Turtlecute community host list to improve the reported OEM/vendor host coverage. It is not bundled; its separate CC BY-NC-SA 4.0 terms are disclosed in Settings and README.
- Added actual tab-URL validation for cosmetic IPC rather than trusting a page-supplied URL.
- Added tests for URL-specific cosmetic selectors, dynamic generic selector matching, AdBlockTest script/cosmetic rules, list opt-in and raw filter-list validation.

## 0.4.10
- Fixed an overly strict YouTube native-filter unit-test assertion. `adblock-rust` serializes host patterns as WebKit regular expressions, so the test now checks for the stable `get_midroll_info` endpoint token rather than the unescaped source hostname.
- No runtime filter behavior was changed in this hotfix.

## 0.4.9

- Fixed GLib `ToGlibPtr` type inference in the native WebKit content-filter FFI bridge.
- Explicitly typed the `GObject` pointer passed to the filter-store save call.
- Explicitly typed the `WebKitUserContentManager` pointer used to attach/remove native filters.
- No changes to NOVA Shield rules, settings, languages, or browser profile format.


## 0.4.8

- Expanded NOVA Shield from a small domain wrapper to compiled native WebKit content-blocking rules using Brave's `adblock-rust` parser.
- Added EasyList, EasyPrivacy, EasyList Germany, Brave Unbreak, uBlock Filters, uBlock Privacy, uBlock Unbreak and Peter Lowe as core subscriptions.
- Added URLhaus, uBlock Badware and Resource Abuse lists for security protection.
- Added optional uBlock Annoyances alongside Fanboy Annoyance and EasyList Cookie.
- Added native filter-store integration through the WebKitGTK 2.24 C API because webkit2gtk-rs 3.1.0 does not generate wrappers for the filter store/filter types or `add_filter`.
- Preserved per-site exceptions, Balanced/Strict modes, YouTube-specific endpoint/cosmetic rules, stale-cache fallback and 24-hour list refresh.
- Updated all eight localized Shield descriptions and filter-list attribution.
- Kept a 140,000-rule budget below WebKit's content-blocker ceiling; advanced uBlock/ABP features that WebKit cannot represent remain unsupported.
