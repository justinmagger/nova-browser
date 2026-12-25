# NOVA Browser 0.4.11 Beta

NOVA is an experimental Linux desktop browser written in Rust using Tao, Wry and WebKitGTK. It includes a blue-themed browser interface, persistent website profile, optional local NOVA Search (SearXNG), NOVA Shield and eight interface languages.

## NOVA Shield

NOVA Shield uses Brave's open-source `adblock-rust` engine for native network filtering and URL-aware cosmetic filtering. Supported network rules are exported to WebKitGTK's native content-blocking format; URL-specific hide selectors are computed by the same `adblock-rust` Engine and applied by NOVA's native page-load handler. Ordinary pages do not run generic class/id DOM discovery, per-request JavaScript wrappers or page-wide mutation observers. Unsupported procedural/scriptlet features remain limited.

### Filter subscriptions

Core subscriptions:

- [EasyList](https://easylist.to/easylist/easylist.txt) — ads, ad servers, banners, popups and video-ad rules.
- [AdGuard Base filter](https://filters.adtidy.org/extension/ublock/filters/2.txt) — additional maintained ad and content-blocking rules.
- [AdGuard Tracking Protection](https://filters.adtidy.org/extension/ublock/filters/3.txt) — cross-site tracking and telemetry rules.
- [EasyPrivacy](https://easylist.to/easylist/easyprivacy.txt) — analytics, tracking pixels, telemetry and trackers.
- [EasyList Germany](https://easylist.to/easylistgermany/easylistgermany.txt) — German regional rules.
- [Brave Unbreak](https://github.com/brave/adblock-lists) — compatibility exceptions to reduce site breakage.
- [uBlock filters – Ads](https://ublockorigin.github.io/uAssets/filters/filters.min.txt) — additional network and cosmetic rules.
- [uBlock filters – Privacy](https://ublockorigin.github.io/uAssets/filters/privacy.min.txt) — tracking and telemetry rules.
- [uBlock filters – Unbreak](https://ublockorigin.github.io/uAssets/filters/unbreak.min.txt) — compatibility exceptions.
- [Peter Lowe's Ad and tracking server list](https://pgl.yoyo.org/adservers/) — host-based ad and tracker blocking.
- [HaGeZi Multi Pro Mini](https://github.com/hagezi/dns-blocklists) — additional ad, tracker and threat-domain coverage in Strict mode only; downloaded at runtime from the project's Adblock-format feed and subject to its separate GPL-3.0 license.

Optional subscriptions (enabled with Strict mode or the annoyance toggle as appropriate):

- [Fanboy Annoyance](https://easylist.to/easylist/fanboy-annoyance.txt) — social widgets, overlays, newsletters and other annoyances.
- [EasyList Cookie](https://easylist-downloads.adblockplus.org/easylist-cookie.txt) — cookie-consent banners and overlays.
- [Adblock Warning Removal](https://easylist-downloads.adblockplus.org/antiadblockfilters.txt) — supported anti-adblock warning rules.
- [URLhaus Online Malicious URL Blocklist](https://urlhaus-filter.pages.dev/urlhaus-filter-ag-online.txt) — known malicious URLs.
- [uBlock Badware](https://ublockorigin.github.io/uAssets/filters/badware.txt) and [Resource Abuse](https://ublockorigin.github.io/uAssets/filters/resource-abuse.txt) — additional malicious-site and abusive-resource rules.
- [uBlock Annoyances](https://ublockorigin.github.io/uAssets/filters/annoyances.txt) — optional popups, overlays and annoyances.
- [Turtlecute AdBlockTest host list](https://adblock.turtlecute.org/d3host.adblock) — an optional extra community list for additional host, cosmetic and script test coverage. It is not bundled and is downloaded only when explicitly enabled in Settings. The source project declares CC BY-NC-SA 4.0; those terms apply to that list and are separate from NOVA's MIT source license. It is intended for non-commercial use.

NOVA also includes four narrowly scoped compatibility rules documented by the [AdBlockTest project](https://adblock.turtlecute.org/) so its own cosmetic and script-loading checks can exercise those capabilities. They only target the test hostname (or its listed test script paths).

Stale or missing lists are refreshed on a background worker so a slow network does not delay the browser window. NOVA starts with the last known-good cache and built-in fallback rules, then compiles and attaches refreshed rules in-place when downloads finish. Previous cached copies are retained if an update fails. The cache is under `$XDG_CACHE_HOME/nova-browser/filter-lists` (or `~/.cache/nova-browser/filter-lists`). NOVA keeps a 140,000-rule budget to leave margin below WebKit's content-blocker limit.

### Settings

Settings include a global on/off switch, Balanced and Strict modes, optional annoyance/cookie filtering, anti-adblock warning removal, malicious-URL filtering, an opt-in Turtlecute community list, a per-domain allowlist, and a custom ABP/uBlock-compatible filter-rules editor. Custom rules are stored in `~/.config/nova-browser/settings.json` and are limited to 1 MiB / 20,000 lines. The editor accepts common network, exception and cosmetic rule syntax; features the adblock engine or native WebKit format cannot represent are ignored. Enable the Turtlecute list and restart NOVA to fetch it. Reload open tabs after changing Shield settings.

### Limitations

`adblock-rust` is the Rust engine used by Brave and supports network rules, cosmetic filters and uBlock Origin syntax extensions. However, NOVA combines EasyList-family and uBlock Origin subscriptions using Brave's `adblock-rust`, then exports the rules that WebKit's native content-blocking format can represent. Advanced redirects, CSP, parameter-removal rules, many full-regex rules, procedural cosmetic rules and `+js` scriptlets cannot all be represented and are omitted. WebKit's content-blocker does not provide the full dynamic filtering/scriptlet system of uBlock Origin or Brave Shields. YouTube ads can still appear when delivery changes or ads are served through first-party/player paths. NOVA also attempts to click available skip controls, close ad overlays and temporarily accelerate ad segments, but this best-effort helper can break when YouTube changes its player and is not a guarantee of permanent ad removal.

The active rule statistics in Settings show compiled native rules and converted source rules, not a count of individual blocked network requests. Cosmetic rules are computed per URL and applied from NOVA's native page-load callback. Normal pages do not run page-wide class/id discovery, mutation observers or per-request fetch/XHR/beacon interceptors; request blocking stays in WebKit's compiled native filter.

## Third-party filter-list notices

Filter lists are downloaded from their respective maintainers at runtime; they are not bundled in this source archive. Their licensing terms remain separate from NOVA's MIT-licensed source. See [EasyList's repository and licensing information](https://github.com/easylist/easylist), the [uBlock filter-list license overview](https://github.com/gorhill/uBlock/wiki/Filter-list-licenses), the [Turtlecute AdBlockTest repository and license](https://github.com/Turtlecute33/adblocktest), and the [URLhaus filter project](https://gitlab.com/malware-filter/urlhaus-filter). NOVA is not affiliated with or endorsed by those projects.

## Languages

English is the default. Settings also support German, French, Spanish, Italian, Dutch, Polish and Portuguese.

## Requirements on CachyOS / Arch Linux

```fish
sudo pacman -S --needed base-devel pkgconf gtk3 webkit2gtk-4.1 gstreamer gst-plugins-base gst-plugins-good
```

For optional local NOVA Search:

```fish
./install-search.fish
./start-search.fish
```

## Build and run

```fish
chmod +x *.fish
cargo fmt --all
cargo check
cargo test
cargo run --release
```

Or use `./run.fish` (uses XWayland for the tested CachyOS Wayland setup when `DISPLAY` is available). To start SearXNG and the browser together, use `./run-with-search.fish`.

## Responsiveness

The browser shell updates status text independently from the tab strip, reconciles tab buttons by stable IDs instead of recreating them on every synchronization, resizes only the active page WebView, avoids page-wide DOM sweeps and per-request JavaScript filtering, and refreshes filter subscriptions off the UI thread.

## Persistent website sessions

NOVA uses one shared persistent Wry/WebKitGTK context for ordinary tabs. WebKitGTK stores non-session cookies and supported origin data in the local profile. Default profile: `$XDG_DATA_HOME/nova-browser/webkit`, or `~/.local/share/nova-browser/webkit`. This contains sensitive login cookies; do not upload it.

## Downloads, pop-ups and website permissions

Downloads are stored in the user's XDG Downloads directory (or `~/Downloads` when no XDG directory is configured). NOVA sanitizes suggested filenames and chooses a new filename rather than intentionally overwriting an existing file. The Downloads library shows actual bytes written and lifecycle state, supports open/reveal actions, and can retry a failed or interrupted direct download in a new tab. Wry does not expose a total response-size callback, so NOVA intentionally does not display a fabricated percentage.

Pop-up windows opened with `window.open()` are blocked by default. The behavior can be switched off under Settings → Privacy & Data for trusted sites that require a separate login or checkout window.

New WebView permission requests use a native per-origin prompt for microphone, camera, location, notifications and other available permission types. You can allow or block once, or save an always-allow/always-block choice in the NOVA library. The library can forget a saved NOVA decision. Wry's handler only receives new permission requests; a permission already retained by the WebKit backend may require clearing that website's data before it prompts again.

## Current limitations

NOVA is an early beta prototype, not a hardened consumer browser. Its current renderer is the system WebKitGTK engine, not Chromium/Blink or Firefox/Gecko. This means NOVA cannot claim feature parity with Brave while it remains on Wry/WebKitGTK: Chromium-specific extension APIs, Brave's full Shields pipeline, Chromium site isolation/process controls and equivalent fingerprinting defenses are not available through the current architecture.

The browser shell and application logic are written in Rust, but Wry embeds the system WebKitGTK engine, which is a native dependency rather than a Rust rendering engine. A realistic route toward Brave-level web compatibility is a separately tested migration to a Chromium Embedded Framework runtime using Rust bindings such as the Tauri team's CEF-RS project. That would still embed the native CEF/Chromium runtime; it would not mean Chromium itself is rewritten in Rust. Such a migration is intentionally not mixed into this WebKit hardening change.

NOVA does not yet include Tor routing, comprehensive anti-fingerprinting protections, Chrome-compatible extension support, a password manager/sync service or an independent NOVA crawler/index. Media and website compatibility depend on the installed WebKitGTK version.

## NOVA 0.5.0 · Personal browser workspace

NOVA now includes a local browser library and a refreshed toolbar/home experience.

### Browser library
- Save and remove bookmarks from the toolbar (Ctrl+D).
- Organize bookmarks into local folders, filter by folder and open them from the library.
- Browse, filter and clear local history (Ctrl+H).
- View finished, failed and active download states, see live bytes received, retry interrupted/failed transfers, open files or reveal their folder (Ctrl+J).
- Restore recently closed pages (Ctrl+Shift+T).
- Store and restore the open tab session, including pinned tabs and tab groups.
- Review and forget persistent per-origin website permission decisions.

### Privacy and search
- Browser data is written separately from the WebKit cookie/profile directory to $XDG_DATA_HOME/nova-browser/browser-data.json (or ~/.local/share/nova-browser/browser-data.json).
- The data file is written atomically and uses owner-only permissions on Unix-like systems.
- Search suggestions combine local search/history matches with the optional local SearXNG /autocompleter endpoint asynchronously. Searches use NOVA Search first; only when the local service is unavailable does the optional web-search fallback take over. Optional direct-search shortcuts: !yt, !w, !gh and !r.
- Website permissions are asked per origin. Users can choose one-time or persistent allow/block decisions.
- NOVA Shield can be paused/resumed for the current site from the toolbar. This adds/removes the current host from the Shield allowlist.

### Downloads and known platform limits
- Download destination names are sanitized and existing files are not intentionally overwritten.
- Wry 0.58.2 exposes download-start and download-completed callbacks, but not a total-byte progress callback. NOVA displays actual bytes received plus an indeterminate running indicator, rather than inventing a percentage.
- WebKitGTK content blocking remains a subset of full uBlock Origin/Brave functionality; some advanced filters and some first-party video ads may remain.

### Start page
- Add and remove up to 16 custom quick-access tiles; URLs without a scheme are normalized to HTTPS.
- Show the most visited pages using locally counted visits, alongside recent pages and bookmarks.

### Tab interactions
- Right-click a tab for pin/unpin, assign/remove a group name, duplicate, or close other unpinned tabs.
- Tabs and active selection are restored after restarting NOVA.
- Keyboard shortcuts: Ctrl+D bookmark, Ctrl+H history, Ctrl+J downloads, Ctrl+Shift+T reopen recently closed tab.

### Local data
Back up or remove browser-data.json only while NOVA is closed. This file does not contain WebKit cookies or website sessions. Clearing website data in the existing settings page remains a separate action and may sign you out.
