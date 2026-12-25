use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_HISTORY: usize = 5_000;
const MAX_BOOKMARKS: usize = 2_000;
const MAX_SEARCH_HISTORY: usize = 250;
const MAX_DOWNLOADS: usize = 500;
const MAX_CLOSED_TABS: usize = 40;
const MAX_HOME_SHORTCUTS: usize = 16;

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn data_file() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
        })?;
    Some(base.join("nova-browser").join("browser-data.json"))
}

pub fn is_http_url(value: &str) -> bool {
    url::Url::parse(value)
        .map(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
        .unwrap_or(false)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Bookmark {
    pub url: String,
    pub title: String,
    pub folder: String,
    pub created_at: u64,
}

impl Default for Bookmark {
    fn default() -> Self {
        Self {
            url: String::new(),
            title: String::new(),
            folder: "All bookmarks".to_string(),
            created_at: now_seconds(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryEntry {
    pub url: String,
    pub title: String,
    pub visited_at: u64,
    pub visit_count: u32,
}

impl Default for HistoryEntry {
    fn default() -> Self {
        Self {
            url: String::new(),
            title: String::new(),
            visited_at: now_seconds(),
            visit_count: 1,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct HomeShortcut {
    pub title: String,
    pub url: String,
    pub created_at: u64,
}

impl Default for HomeShortcut {
    fn default() -> Self {
        Self {
            title: String::new(),
            url: String::new(),
            created_at: now_seconds(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct DownloadEntry {
    pub url: String,
    pub path: String,
    pub status: String,
    pub started_at: u64,
    pub finished_at: u64,
    pub size_bytes: u64,
}

impl Default for DownloadEntry {
    fn default() -> Self {
        Self {
            url: String::new(),
            path: String::new(),
            status: "downloading".to_string(),
            started_at: now_seconds(),
            finished_at: 0,
            size_bytes: 0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ClosedTab {
    pub url: String,
    pub title: String,
    pub closed_at: u64,
    pub pinned: bool,
    pub group: String,
}

impl Default for ClosedTab {
    fn default() -> Self {
        Self {
            url: String::new(),
            title: String::new(),
            closed_at: now_seconds(),
            pinned: false,
            group: String::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionTab {
    pub url: String,
    pub title: String,
    pub pinned: bool,
    pub group: String,
}

impl Default for SessionTab {
    fn default() -> Self {
        Self {
            url: "nova://start".to_string(),
            title: "New tab".to_string(),
            pinned: false,
            group: String::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SitePermission {
    pub origin: String,
    pub kind: String,
    pub allowed: bool,
    pub updated_at: u64,
}

impl Default for SitePermission {
    fn default() -> Self {
        Self {
            origin: String::new(),
            kind: String::new(),
            allowed: false,
            updated_at: now_seconds(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserLibrary {
    pub bookmarks: Vec<Bookmark>,
    pub folders: Vec<String>,
    pub history: Vec<HistoryEntry>,
    pub search_history: Vec<String>,
    pub home_shortcuts: Vec<HomeShortcut>,
    pub downloads: Vec<DownloadEntry>,
    pub closed_tabs: Vec<ClosedTab>,
    pub permissions: Vec<SitePermission>,
    pub session_tabs: Vec<SessionTab>,
    pub active_session_index: usize,
}

impl Default for BrowserLibrary {
    fn default() -> Self {
        Self {
            bookmarks: Vec::new(),
            folders: vec!["All bookmarks".to_string()],
            history: Vec::new(),
            search_history: Vec::new(),
            home_shortcuts: Vec::new(),
            downloads: Vec::new(),
            closed_tabs: Vec::new(),
            permissions: Vec::new(),
            session_tabs: vec![SessionTab::default()],
            active_session_index: 0,
        }
    }
}

impl BrowserLibrary {
    pub fn load() -> Self {
        let Some(path) = data_file() else {
            return Self::default();
        };
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut data = serde_json::from_str::<Self>(&raw).unwrap_or_default();
        data.session_tabs.retain(|tab| tab.url == "nova://start" || is_http_url(&tab.url));
        data.session_tabs.truncate(50);
        data.history.retain(|entry| is_http_url(&entry.url));
        for entry in &mut data.history {
            entry.visit_count = entry.visit_count.max(1);
        }
        data.bookmarks.retain(|entry| is_http_url(&entry.url));
        data.home_shortcuts.retain(|entry| is_http_url(&entry.url));
        data.home_shortcuts.truncate(MAX_HOME_SHORTCUTS);
        data.closed_tabs.retain(|entry| is_http_url(&entry.url));
        data.history.truncate(MAX_HISTORY);
        data.bookmarks.truncate(2_000);
        data.downloads.truncate(MAX_DOWNLOADS);
        data.closed_tabs.truncate(MAX_CLOSED_TABS);
        for download in &mut data.downloads {
            if download.status == "downloading" {
                download.status = "interrupted".to_string();
                download.finished_at = now_seconds();
                download.size_bytes = fs::metadata(&download.path)
                    .map(|metadata| metadata.len())
                    .unwrap_or(download.size_bytes);
            }
        }
        data
    }

    pub fn save(&self) {
        let Some(path) = data_file() else {
            return;
        };
        let Some(parent) = path.parent() else {
            return;
        };
        if fs::create_dir_all(parent).is_err() {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        let Ok(serialized) = serde_json::to_vec_pretty(self) else {
            return;
        };
        let temporary = path.with_extension(format!("json.{}.tmp", std::process::id()));
        let _ = fs::remove_file(&temporary);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let Ok(mut file) = options.open(&temporary) else {
            let _ = fs::remove_file(&temporary);
            return;
        };
        if file.write_all(&serialized).is_err() || file.sync_all().is_err() {
            drop(file);
            let _ = fs::remove_file(&temporary);
            return;
        }
        drop(file);
        if fs::rename(&temporary, &path).is_err() {
            let _ = fs::remove_file(&temporary);
        }
    }

    pub fn add_bookmark(&mut self, url: &str, title: &str, folder: Option<&str>) -> bool {
        if !is_http_url(url) {
            return false;
        }
        let folder_name = folder
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.len() <= 80)
            .unwrap_or("All bookmarks")
            .to_string();
        if !self.folders.iter().any(|name| name == &folder_name) {
            self.folders.push(folder_name.clone());
        }
        if let Some(existing) = self.bookmarks.iter_mut().find(|item| item.url == url) {
            existing.title = title.chars().take(240).collect();
            existing.folder = folder_name;
        } else {
            self.bookmarks.insert(0, Bookmark {
                url: url.to_string(),
                title: title.chars().take(240).collect(),
                folder: folder_name,
                created_at: now_seconds(),
            });
        }
        self.bookmarks.truncate(MAX_BOOKMARKS);
        self.save();
        true
    }

    pub fn remove_bookmark(&mut self, url: &str) {
        self.bookmarks.retain(|item| item.url != url);
        self.save();
    }

    pub fn add_folder(&mut self, name: &str) -> bool {
        let name = name.trim();
        if name.is_empty() || name.len() > 80 || self.folders.iter().any(|item| item == name) {
            return false;
        }
        self.folders.push(name.to_string());
        self.folders.sort_by_key(|value| value.to_lowercase());
        self.save();
        true
    }

    pub fn move_bookmark(&mut self, url: &str, folder: &str) -> bool {
        let folder = folder.trim();
        if folder.is_empty() || folder.len() > 80 {
            return false;
        }
        if !self.folders.iter().any(|item| item == folder) {
            self.folders.push(folder.to_string());
        }
        let Some(bookmark) = self.bookmarks.iter_mut().find(|item| item.url == url) else {
            return false;
        };
        bookmark.folder = folder.to_string();
        self.save();
        true
    }

    pub fn is_bookmarked(&self, url: &str) -> bool {
        self.bookmarks.iter().any(|item| item.url == url)
    }

    pub fn record_history(&mut self, url: &str, title: &str) {
        if !is_http_url(url) {
            return;
        }
        let previous_count = self.history.iter()
            .find(|entry| entry.url == url)
            .map(|entry| entry.visit_count)
            .unwrap_or(0);
        self.history.retain(|entry| entry.url != url);
        self.history.insert(
            0,
            HistoryEntry {
                url: url.to_string(),
                title: title.chars().take(240).collect(),
                visited_at: now_seconds(),
                visit_count: previous_count.saturating_add(1).max(1),
            },
        );
        self.history.truncate(MAX_HISTORY);
        self.save();
    }

    pub fn add_home_shortcut(&mut self, title: &str, url: &str) -> bool {
        let title = title.trim();
        let url = url.trim();
        if title.is_empty() || title.len() > 80 || !is_http_url(url) {
            return false;
        }
        if let Some(item) = self.home_shortcuts.iter_mut().find(|item| item.url == url) {
            item.title = title.to_string();
        } else {
            if self.home_shortcuts.len() >= MAX_HOME_SHORTCUTS {
                return false;
            }
            self.home_shortcuts.insert(0, HomeShortcut {
                title: title.to_string(),
                url: url.to_string(),
                created_at: now_seconds(),
            });
        }
        self.save();
        true
    }

    pub fn remove_home_shortcut(&mut self, url: &str) {
        self.home_shortcuts.retain(|item| item.url != url);
        self.save();
    }

    pub fn frequent_sites(&self, limit: usize) -> Vec<HistoryEntry> {
        let mut items = self.history.clone();
        items.sort_by(|left, right| {
            right.visit_count.cmp(&left.visit_count)
                .then_with(|| right.visited_at.cmp(&left.visited_at))
        });
        items.into_iter().take(limit.min(8)).collect()
    }

    pub fn clear_history(&mut self) {
        self.history.clear();
        self.save();
    }

    pub fn record_search(&mut self, query: &str) {
        let query = query.trim();
        if query.is_empty() || query.len() > 512 {
            return;
        }
        self.search_history.retain(|item| !item.eq_ignore_ascii_case(query));
        self.search_history.insert(0, query.to_string());
        self.search_history.truncate(MAX_SEARCH_HISTORY);
        self.save();
    }

    pub fn suggestions(&self, query: &str) -> Vec<String> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        let mut suggestions = Vec::new();
        for candidate in &self.search_history {
            if candidate.to_lowercase().contains(&query)
                && !suggestions.iter().any(|value| value == candidate)
            {
                suggestions.push(candidate.clone());
                if suggestions.len() == 8 {
                    return suggestions;
                }
            }
        }
        for item in &self.history {
            let candidate = if !item.title.is_empty() {
                &item.title
            } else {
                &item.url
            };
            if candidate.to_lowercase().contains(&query)
                && !suggestions.iter().any(|value| value == &item.url)
            {
                suggestions.push(item.url.clone());
                if suggestions.len() == 8 {
                    break;
                }
            }
        }
        suggestions
    }

    pub fn record_download_started(&mut self, url: &str, path: &str) {
        self.downloads.retain(|entry| !(entry.url == url && entry.path == path));
        self.downloads.insert(
            0,
            DownloadEntry {
                url: url.to_string(),
                path: path.to_string(),
                status: "downloading".to_string(),
                started_at: now_seconds(),
                finished_at: 0,
                size_bytes: 0,
            },
        );
        self.downloads.truncate(MAX_DOWNLOADS);
        self.save();
    }

    pub fn refresh_download_progress(&mut self) -> bool {
        let mut changed = false;
        for entry in self.downloads.iter_mut().filter(|entry| entry.status == "downloading") {
            if let Ok(metadata) = fs::metadata(&entry.path) {
                let current_size = metadata.len();
                if current_size != entry.size_bytes {
                    entry.size_bytes = current_size;
                    changed = true;
                }
            }
        }
        // Keep byte counters in memory while a transfer is active. The
        // completion callback persists the final size; this avoids syncing
        // the complete local library file every polling interval.
        changed
    }

    pub fn record_download_finished(&mut self, url: &str, path: Option<&str>, success: bool) {
        let path = path.unwrap_or_default();
        let size_bytes = if path.is_empty() {
            0
        } else {
            fs::metadata(path).map(|metadata| metadata.len()).unwrap_or(0)
        };

        // Wry's shared WebContext can resolve the final destination after the
        // initial callback has recorded the download. Prefer an exact path
        // match, then update the active entry for this URL with the final path.
        let entry_index = self
            .downloads
            .iter()
            .position(|entry| entry.url == url && !path.is_empty() && entry.path == path)
            .or_else(|| {
                self.downloads
                    .iter()
                    .position(|entry| entry.url == url && entry.status == "downloading")
            });

        if let Some(index) = entry_index {
            let entry = &mut self.downloads[index];
            if !path.is_empty() {
                entry.path = path.to_string();
            }
            entry.status = if success { "complete" } else { "failed" }.to_string();
            entry.finished_at = now_seconds();
            entry.size_bytes = size_bytes;
        } else {
            self.downloads.insert(
                0,
                DownloadEntry {
                    url: url.to_string(),
                    path: path.to_string(),
                    status: if success { "complete" } else { "failed" }.to_string(),
                    started_at: now_seconds(),
                    finished_at: now_seconds(),
                    size_bytes,
                },
            );
        }
        self.downloads.truncate(MAX_DOWNLOADS);
        self.save();
    }

    pub fn clear_downloads(&mut self) {
        self.downloads.clear();
        self.save();
    }

    pub fn record_closed_tab(&mut self, mut tab: ClosedTab) {
        if !is_http_url(&tab.url) {
            return;
        }
        if tab.closed_at == 0 {
            tab.closed_at = now_seconds();
        }
        self.closed_tabs.retain(|item| item.url != tab.url);
        self.closed_tabs.insert(0, tab);
        self.closed_tabs.truncate(MAX_CLOSED_TABS);
        self.save();
    }

    pub fn take_closed_tab(&mut self, url: &str) -> Option<ClosedTab> {
        let index = self.closed_tabs.iter().position(|item| item.url == url)?;
        let item = self.closed_tabs.remove(index);
        self.save();
        Some(item)
    }

    pub fn take_last_closed_tab(&mut self) -> Option<ClosedTab> {
        let item = if self.closed_tabs.is_empty() {
            None
        } else {
            Some(self.closed_tabs.remove(0))
        };
        self.save();
        item
    }

    pub fn save_session(&mut self, mut tabs: Vec<SessionTab>, active_index: usize) {
        tabs.retain(|tab| tab.url == "nova://start" || is_http_url(&tab.url));
        tabs.truncate(50);
        if tabs.is_empty() {
            self.session_tabs = vec![SessionTab::default()];
            self.active_session_index = 0;
        } else {
            self.session_tabs = tabs;
            self.active_session_index = active_index.min(self.session_tabs.len() - 1);
        }
        self.save();
    }

    pub fn permission(&self, origin: &str, kind: &str) -> Option<bool> {
        self.permissions
            .iter()
            .find(|entry| entry.origin == origin && entry.kind == kind)
            .map(|entry| entry.allowed)
    }

    pub fn set_permission(&mut self, origin: &str, kind: &str, allowed: bool) {
        if let Some(entry) = self
            .permissions
            .iter_mut()
            .find(|entry| entry.origin == origin && entry.kind == kind)
        {
            entry.allowed = allowed;
            entry.updated_at = now_seconds();
        } else {
            self.permissions.push(SitePermission {
                origin: origin.to_string(),
                kind: kind.to_string(),
                allowed,
                updated_at: now_seconds(),
            });
        }
        self.save();
    }

    pub fn forget_permission(&mut self, origin: &str, kind: &str) {
        self.permissions
            .retain(|entry| !(entry.origin == origin && entry.kind == kind));
        self.save();
    }

    pub fn home_payload(&self) -> Value {
        json!({
            "bookmarks": self.bookmarks.iter().take(12).collect::<Vec<_>>(),
            "recent": self.history.iter().take(8).collect::<Vec<_>>(),
            "frequent": self.frequent_sites(8),
            "shortcuts": self.home_shortcuts,
            "folders": self.folders,
        })
    }

    pub fn ui_payload(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::{BrowserLibrary, SessionTab, is_http_url};

    #[test]
    fn only_http_and_https_urls_are_bookmarkable_history_entries() {
        assert!(is_http_url("https://example.com/path"));
        assert!(is_http_url("http://localhost:8080"));
        assert!(!is_http_url("nova://start"));
        assert!(!is_http_url("file:///etc/passwd"));
        assert!(!is_http_url("javascript:alert(1)"));
        assert!(!is_http_url("not a url"));
    }

    #[test]
    fn bookmarks_can_be_added_toggled_and_removed() {
        let mut data = BrowserLibrary::default();
        assert!(data.add_bookmark("https://example.com/", "Example", None));
        assert!(data.is_bookmarked("https://example.com/"));
        assert!(data.add_bookmark("https://example.com/", "Updated title", None));
        assert_eq!(data.bookmarks.len(), 1);
        assert_eq!(data.bookmarks[0].title, "Updated title");
        data.remove_bookmark("https://example.com/");
        assert!(!data.is_bookmarked("https://example.com/"));
    }

    #[test]
    fn default_library_has_a_safe_start_session() {
        let data = BrowserLibrary::default();
        assert_eq!(data.session_tabs.len(), 1);
        assert_eq!(data.session_tabs[0].url, "nova://start");
        assert_eq!(data.folders, vec!["All bookmarks"]);
    }

    #[test]
    fn custom_shortcuts_require_http_urls_and_have_visit_counts() {
        let mut data = BrowserLibrary::default();
        assert!(data.add_home_shortcut("Docs", "https://docs.example.com"));
        assert!(!data.add_home_shortcut("Bad", "javascript:alert(1)"));
        data.record_history("https://docs.example.com", "Docs");
        data.record_history("https://other.example.com", "Other");
        data.record_history("https://docs.example.com", "Docs");
        assert_eq!(data.frequent_sites(1)[0].url, "https://docs.example.com");
        assert_eq!(data.frequent_sites(1)[0].visit_count, 2);
        data.remove_home_shortcut("https://docs.example.com");
        assert!(data.home_shortcuts.is_empty());
    }

    #[test]
    fn search_suggestions_are_local_and_bounded() {
        let mut data = BrowserLibrary::default();
        data.search_history = vec![
            "rust webkit browser".to_string(),
            "rust programming".to_string(),
            "weather tomorrow".to_string(),
        ];
        let suggestions = data.suggestions("rust");
        assert_eq!(suggestions.len(), 2);
        assert_eq!(suggestions[0], "rust webkit browser");
    }

    #[test]
    fn repeated_shared_context_download_callbacks_keep_one_library_entry() {
        let mut data = BrowserLibrary::default();
        let url = "https://example.com/archive.iso";
        let path = "/tmp/nova-test-downloads/archive.iso";

        data.record_download_started(url, path);
        data.record_download_started(url, path);
        assert_eq!(data.downloads.len(), 1);
        assert_eq!(data.downloads[0].status, "downloading");

        data.record_download_finished(url, Some(path), true);
        data.record_download_finished(url, Some(path), true);
        assert_eq!(data.downloads.len(), 1);
        assert_eq!(data.downloads[0].status, "complete");
        assert_eq!(data.downloads[0].path, path);
    }

    #[test]
    fn local_library_round_trips_as_json() {
        let mut data = BrowserLibrary::default();
        data.bookmarks.push(super::Bookmark {
            url: "https://example.com".to_string(),
            title: "Example".to_string(),
            folder: "Work".to_string(),
            created_at: 1,
        });
        data.session_tabs = vec![
            SessionTab {
                url: "https://example.com".to_string(),
                title: "Example".to_string(),
                pinned: true,
                group: "Work".to_string(),
            },
        ];
        let encoded = serde_json::to_string(&data).expect("serialize local data");
        let decoded: BrowserLibrary = serde_json::from_str(&encoded).expect("deserialize local data");
        assert_eq!(decoded.bookmarks[0].url, "https://example.com");
        assert!(decoded.session_tabs[0].pinned);
    }
}

