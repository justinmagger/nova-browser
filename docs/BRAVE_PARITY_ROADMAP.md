# NOVA browser parity roadmap

Status: 2026-12-25

This roadmap separates features that can be added to the current WebKitGTK build from capabilities that depend on the browser engine. The goal is Brave-like daily usability and privacy controls without pretending that an adblock filter count alone means feature parity.

## Current baseline

NOVA currently uses:
- Rust for the browser host, tab management, preferences, address resolution, filter compilation and application logic.
- Tao + Wry for the desktop shell and WebView lifecycle.
- System WebKitGTK for website rendering and networking.
- `adblock-rust` for parsing filter lists, network rules and supported cosmetic filters.
- Native WebKit content-blocking rules plus a bounded cosmetic-filter IPC pipeline.
- Local SearXNG as an optional search service.

The interface is currently HTML/CSS/JavaScript hosted in a local WebView. The browser host is Rust, but the complete application is not yet a pure-Rust UI.

## Shipped in the 0.4.12 development branch

- Origin-scoped page IPC: ordinary websites cannot change NOVA preferences, clear website data or invoke settings actions.
- Cosmetic-filter IPC accepts only HTTP(S) page URLs.
- Top-level `data:` navigations are rejected.
- Filter-list refresh streams downloads with a 40 MiB cap, checks UTF-8 and recognizable ABP/uBO syntax, and retains the last known-good cached list on failure.
- Downloads use the user's XDG Downloads directory, sanitized names and collision-resistant destination names.
- WebView permission requests are denied until a user-facing per-site permission manager exists.
- Native pop-up blocking for `window.open()`, enabled by default and configurable in Settings.
- Unit tests for IPC authorization, cosmetic IPC, filter-list validation, download path handling and popup defaults.
- GitHub Actions Linux pipeline for formatting, cargo check and unit tests.

## Remaining Brave-like browser features

| Area | NOVA status | Next implementation |
|---|---|---|
| Tabs | Basic tabs and switching | Tab restore, pinned tabs, groups, drag/reorder, duplicate tab |
| Bookmarks | Static quick links | Persistent bookmark model, folders, import/export, toolbar editing |
| History | No usable history UI | SQLite history store, search, delete range, clear on exit |
| Downloads | Auto-save to XDG Downloads | Download shelf/manager, progress, pause/resume/cancel, open/show in folder |
| Private browsing | Not implemented | Ephemeral profile/window, clear visual private mode, do not persist history/download metadata |
| Permissions | Requests denied by default | Per-site camera, microphone, location, notifications, clipboard and autoplay controls |
| Privacy | Basic allowlist + filter subscriptions | Third-party cookie/storage blocking, site isolation where engine allows it, GPC/DNT, clear-on-exit |
| HTTPS | Address parser accepts HTTPS | HTTPS-first upgrades, downgrade warnings, mixed-content controls |
| Shield controls | Global Balanced/Strict + allowlist | Per-site controls, request/block counters, first-party blocking, rule diagnostics |
| Anti-fingerprinting | No comprehensive protection | Engine-supported controls for canvas, WebGL, fonts, locale, screen and device APIs |
| Malicious sites | URLhaus lists in filter engine | Dedicated phishing/malware warning interstitial and update strategy |
| Extensions | Not implemented | Extension API and compatibility layer; requires an engine with suitable extension hooks |
| Passwords/autofill | No password manager or sync | Local encrypted vault, autofill UI, import/export; sync only after security design |
| Performance | Multiple WebViews in one process model | Memory/task diagnostics, background tab lifecycle, crash recovery |
| Sync | Not implemented | Optional end-to-end encrypted sync; never store plaintext secrets server-side |

## NOVA Shield engineering plan

### On the current WebKitGTK runtime

1. Build a single Rust request-policy layer for navigation, redirects where exposed, subresource policy and per-site exceptions.
2. Add proper per-site settings, request counters and an explainable log of blocked resources.
3. Improve filter compatibility tests against EasyList, EasyPrivacy, uBlock filters and regional lists. Measure accepted, converted and dropped rules separately.
4. Implement HTTPS-first navigation and safe downgrade handling.
5. Add third-party cookie/storage controls only where WebKitGTK exposes reliable APIs; make unsupported controls unavailable rather than displaying non-functional switches.
6. Add phishing/malware interstitials using a maintained feed with clear update timestamps and fail-safe behavior.

### Engine-dependent work

Brave Shields includes functionality beyond filter-list parsing: first-party and third-party tracker blocking, HTTPS upgrades, script blocking, fingerprinting protections, cookie/storage controls, resource replacement and phishing/malware protection. See the [Brave Shields feature matrix](https://github.com/brave/brave-browser/wiki/Features-controlled-by-Shields) and [Brave Shields overview](https://brave.com/shields/).

WebKit's native content-blocker conversion cannot represent every uBlock/ABP feature. Do not promise full uBlock Origin or Brave Shields parity on this backend.

## Rendering engine decision

There are two different goals that should not be conflated:

### Option A — prioritize Chromium/Brave compatibility

Prototype a CEF backend using Rust bindings such as [Tauri's cef-rs](https://github.com/tauri-apps/cef-rs) or its [CEF runtime documentation](https://v3.tauri.app/develop/cef/). This can provide Chromium rendering, DevTools Protocol and Chromium permission/content-setting primitives. The host/browser logic can remain Rust, but the actual Chromium/CEF runtime is native code; this is not a fully Rust rendering engine.

### Option B — prioritize a Rust rendering engine

Run a separate embedding proof-of-concept with [Servo](https://servo.org/) and its [Rust API documentation](https://doc.servo.org/servo/). Servo is a Rust browser engine with an embeddable WebView API. Its own project describes its current focus as moving toward production readiness and stabilizing embedding/user-interaction APIs. It is the closer match to a Rust-engine requirement, but Brave/Chromium compatibility and full site support must be measured rather than assumed.

### Decision gate

Do not replace WebKitGTK in the production branch on the strength of a demo. Build small, separate proof-of-concepts and compare:
- Linux/CachyOS build and packaging complexity.
- Modern site compatibility (YouTube, Google Docs, banking, DRM/media, WebGL).
- Process isolation and sandboxing.
- Download, permission, cookie and proxy APIs.
- Adblock interception hooks and extension support.
- Startup time, RAM per tab and renderer crash recovery.
- Update cadence and security patch turnaround.

Choose CEF if Chromium compatibility wins. Choose Servo only if a Rust rendering engine is a hard requirement and its compatibility is sufficient for the target sites. Keep the existing WebKitGTK backend as a known-good fallback until the replacement passes the same automated browser test suite.

## Release gate

A release claiming Brave-like parity must have automated evidence for:
- Network and cosmetic ad blocking, including first-party and third-party cases.
- Cookie/storage isolation and private-session cleanup.
- HTTPS-first navigation and downgrade behavior.
- Per-site permissions and popup handling.
- Download lifecycle and safe file handling.
- Keyboard, tab, history, bookmark and restore flows.
- Common media, DRM-dependent sites and modern web APIs.
- Security regression tests and dependency/runtime update checks.

A passing `cargo check` is necessary, but it does not prove browser behavior, site compatibility or security.
