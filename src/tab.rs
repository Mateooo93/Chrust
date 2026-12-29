// Original work by Mateooo93 and contributors. See ATTRIBUTION.md for GPLv3 section 7(b) attribution terms.
//! One browser tab: a WebView2 instance plus the state the UI shows for it.

use std::borrow::Cow;
use std::path::PathBuf;

use futures::channel::mpsc::UnboundedSender;
use gpui_kit::{App, AppContext as _, Entity, Window};
use gpui_webview::WebView;
use wry::{NewWindowResponse, PageLoadEvent, WebContext, WebViewBuilder, http};

use crate::library::Shared;
use crate::native::{self, NativeEvent};
use crate::{address, browser, extensions, pages, signin, storage, youtube};

pub type TabId = u64;

/// What a built-in page is rendered with: the shared browser state and
/// whether the tab is private. Pages ask for it on every request, so they
/// show current data without being reloaded by hand.
pub struct PageContext {
    pub lib: Shared,
    pub private: bool,
}

pub fn page_context(lib: &Shared, private: bool) -> PageContext {
    PageContext { lib: lib.clone(), private }
}

/// Something that happened inside a page. WebView2 reports these from its own
/// callbacks; they reach the UI through a channel so no UI state is borrowed
/// while WebView2 is calling us.
#[derive(Debug)]
pub enum PageEvent {
    TitleChanged(String),
    LoadStarted(String),
    LoadFinished(String),
    /// Navigation result from engines that report it (WebView2): the tab,
    /// the address that was being opened, and whether it rendered. Unlike
    /// `UrlMaybeChanged` this cannot be produced by page scripts.
    Navigation(TabId, String, crate::native::NavigationStatus),
    /// The page changed its URL without a load (history.pushState, #hash).
    UrlMaybeChanged,
    OpenInNewTab(String),
    Shortcut(Shortcut),
    DownloadStarted(PathBuf),
    DownloadFinished { path: Option<PathBuf>, success: bool },
    /// The page itself says its document is complete; the engine's own
    /// load-finished message went missing.
    DocumentReady,
    Fullscreen(bool),
    Audio(bool),
    FindResult(usize),
    /// A command from a built-in page (settings, new tab).
    Internal(serde_json::Value),
}

/// Browser shortcuts pressed while the page has keyboard focus. GPUI never
/// sees those key presses, so a page script forwards them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Shortcut {
    NewTab,
    NewWindow,
    NewPrivateWindow,
    CloseTab,
    ReopenClosedTab,
    NextTab,
    PrevTab,
    SelectTab(usize),
    FocusAddress,
    ToggleBookmark,
    Find,
    History,
    Downloads,
    Bookmarks,
    Settings,
    ToggleBookmarksBar,
    ViewSource,
    Fullscreen,
    CheckForUpdates,
}

impl Shortcut {
    fn parse(action: &str) -> Option<Self> {
        Some(match action {
            "new_tab" => Self::NewTab,
            "new_window" => Self::NewWindow,
            "new_private_window" => Self::NewPrivateWindow,
            "close_tab" => Self::CloseTab,
            "reopen_tab" => Self::ReopenClosedTab,
            "next_tab" => Self::NextTab,
            "prev_tab" => Self::PrevTab,
            "focus_address" => Self::FocusAddress,
            "bookmark" => Self::ToggleBookmark,
            "find" => Self::Find,
            "history" => Self::History,
            "downloads" => Self::Downloads,
            "bookmarks" => Self::Bookmarks,
            "settings" => Self::Settings,
            "bookmarks_bar" => Self::ToggleBookmarksBar,
            "view_source" => Self::ViewSource,
            "check_for_updates" => Self::CheckForUpdates,
            "fullscreen" => Self::Fullscreen,
            _ => {
                let n: usize = action.strip_prefix("tab_")?.parse().ok()?;
                if !(1..=9).contains(&n) {
                    return None;
                }
                Self::SelectTab(n)
            }
        })
    }
}

/// The page-side half of `youtube::applies`: the script is injected into every
/// top-level page, so it has to check the address it actually landed on.
const YOUTUBE_PAGE_TEST: &str = r#"() => {
  const h = location.hostname.toLowerCase();
  return h === "youtube.com" || h.endsWith(".youtube.com")
    || h === "youtube-nocookie.com" || h.endsWith(".youtube-nocookie.com");
}"#;

/// Injected into every top-level page. Only reports *that* something
/// happened; the browser reads the real URL from WebView2 itself, so a page
/// cannot spoof the address bar through this channel.
const PAGE_SCRIPT: &str = r#"
(() => {
  if (window.__chrustport) return;
  window.__chrustport = true;
  const send = (m) => { try { window.ipc.postMessage(JSON.stringify(m)); } catch (_) {} };
  const urlChanged = () => send({ kind: "url" });
  for (const name of ["pushState", "replaceState"]) {
    const original = history[name];
    history[name] = function (...args) { const r = original.apply(this, args); urlChanged(); return r; };
  }
  addEventListener("popstate", urlChanged);
  addEventListener("hashchange", urlChanged);
  addEventListener("keydown", (e) => {
    const k = e.key.length === 1 ? e.key.toLowerCase() : e.key;
    const c = e.ctrlKey && !e.altKey && !e.metaKey, s = e.shiftKey;
    let a = null;
    if (c) {
      if (k === "t") a = s ? "reopen_tab" : "new_tab";
      else if (k === "n") a = s ? "new_private_window" : "new_window";
      else if (k === "w" || k === "F4") a = "close_tab";
      else if (k === "l") a = "focus_address";
      else if (k === "d" && !s) a = "bookmark";
      else if (k === "f" && !s) a = "find";
      else if (k === "h" && !s) a = "history";
      else if (k === "j" && !s) a = "downloads";
      else if (k === "o" && s) a = "bookmarks";
      else if (k === "b" && s) a = "bookmarks_bar";
      else if (k === "," ) a = "settings";
      else if (k === "u" && !s) a = "view_source";
      else if (k === "Tab") a = s ? "prev_tab" : "next_tab";
      else if (k === "PageDown") a = "next_tab";
      else if (k === "PageUp") a = "prev_tab";
      else if (/^[1-9]$/.test(k) && !s) a = "tab_" + k;
    } else if (e.altKey && !e.ctrlKey && k === "d") a = "focus_address";
    else if (k === "F6") a = "focus_address";
    else if (k === "F11") a = "fullscreen";
    if (a) { e.preventDefault(); e.stopImmediatePropagation(); send({ kind: "shortcut", action: a }); }
  }, true);
})();
"#;

pub struct Tab {
    pub id: TabId,
    pub webview: Entity<WebView>,
    pub title: String,
    pub url: String,
    pub loading: bool,
    /// When `loading` was last switched on, so a load whose finishing event
    /// never arrives cannot leave the spinner turning forever.
    pub loading_since: Option<std::time::Instant>,
    /// Whether this load already asked the page whether it finished, so a
    /// slow page is asked once instead of on every frame.
    pub ready_probed: bool,
    /// Latest engine navigation result; only valid while `url` matches the
    /// navigation it describes.
    pub navigation: Option<crate::native::NavigationStatus>,
    pub audible: bool,
    pub muted: bool,
    pub zoom: f64,
    /// Whether the page engine currently has this tab at full memory or is
    /// holding it low; switching tabs only tells it when that changes.
    pub memory_active: bool,
}

impl Tab {
    /// Turns the loading state on or off, and records when it started.
    ///
    /// Logged at debug level because a spinner that does not stop is the kind
    /// of bug that needs a trace of who set it: `RUST_LOG=debug` shows every
    /// transition.
    pub fn set_loading(&mut self, loading: bool) {
        if self.loading != loading {
            log::debug!("tab {} loading: {loading}", self.id);
        }
        self.loading = loading;
        self.loading_since = loading.then(std::time::Instant::now);
        self.ready_probed = false;
    }

    /// Whether the loading state has been on for longer than any page should
    /// take, which means the event that ends it was lost.
    pub fn loading_expired(&self, now: std::time::Instant, limit: std::time::Duration) -> bool {
        self.loading_since.is_some_and(|since| now.duration_since(since) > limit)
    }
}

/// Bytes Chrust serves to its own pages, kept in memory.
///
/// They used to be read from disk inside the page request, which runs on the
/// thread that draws the window: a custom background can be many megabytes, so
/// every new tab waited on the disk for it. A file is re-read only when its
/// length or time on disk changes.
mod cache {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};

    /// Beyond this many files the cache starts again; it only ever holds the
    /// background and a handful of site icons.
    const MAX_FILES: usize = 512;

    struct Cached {
        len: u64,
        modified: Option<std::time::SystemTime>,
        bytes: &'static [u8],
    }

    /// Identifies the version of a file: its length and modification time.
    fn version(path: &Path) -> Option<(u64, Option<std::time::SystemTime>)> {
        let meta = std::fs::metadata(path).ok()?;
        Some((meta.len(), meta.modified().ok()))
    }

    /// The whole file, cached for the life of the process. The bytes are
    /// leaked so a response can point at them without copying; a file that
    /// changes leaves one old copy behind, which only happens when a new
    /// background is uploaded.
    pub fn file(path: &Path) -> Option<&'static [u8]> {
        static FILES: OnceLock<Mutex<HashMap<PathBuf, Cached>>> = OnceLock::new();
        let cache = FILES.get_or_init(|| Mutex::new(HashMap::new()));
        let (len, modified) = version(path)?;
        let mut cache = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = cache.get(path) {
            if cached.len == len && cached.modified == modified {
                return Some(cached.bytes);
            }
        }
        let bytes: &'static [u8] = Box::leak(std::fs::read(path).ok()?.into_boxed_slice());
        if cache.len() >= MAX_FILES {
            cache.clear();
        }
        cache.insert(path.to_path_buf(), Cached { len, modified, bytes });
        Some(bytes)
    }
}

/// Chrome Web Store pages send their install button at the browser itself,
/// which is what makes "Add to Chrome" fail in a shell that is not Chrome.
/// Chrust's answer is a page that asks it to fetch and install the extension
/// and then shows whether that worked.
fn install_redirect(context: &PageContext, target: Option<&str>) -> http::Response<Cow<'static, [u8]>> {
    let id = target.and_then(crate::extensions::extension_id);
    let (status, body) = match id {
        Some(id) => (200, pages::install(&context.lib.borrow(), id)),
        None => (400, pages::install_nothing()),
    };
    http::Response::builder()
        .status(status)
        .header("Content-Type", "text/html; charset=utf-8")
        .header("Cache-Control", "no-store")
        .body(Cow::Owned(body.into_bytes()))
        .expect("static response parts are valid")
}

/// Built-in page name from a custom-protocol request URI, which arrives as
/// `http://chrustport.settings/...` or `chrustport://settings/...`.
fn page_of(uri: &http::Uri) -> String {
    let host = uri.host().unwrap_or_default();
    host.strip_prefix("chrustport.").unwrap_or(host).to_string()
}

fn serve(context: &PageContext, request: &http::Request<Vec<u8>>) -> http::Response<Cow<'static, [u8]>> {
    let lib = &context.lib;
    let private = context.private;
    let page = page_of(request.uri());
    let path = request.uri().path();
    // The store page's install button posts here; the form's target names
    // the extension ("chromewebstore" is the store itself, not one).
    if page == "install" && path == "/add" {
        let target = request.uri().query().and_then(|q| q.split('&').find_map(|p| p.strip_prefix("target=")));
        return install_redirect(context, target);
    }
    // Bodies borrow from static memory where they can: a background image or a
    // site icon is served without being copied, and without touching the disk
    // once it is cached.
    let (status, mime, body): (u16, &str, Cow<'static, [u8]>) = match (page.as_str(), path) {
        // The name carries a fingerprint, so pages can cache the image.
        (_, logo_path) if logo_path == browser::LOGO_PATH => {
            (200, "image/png", Cow::Borrowed(browser::LOGO_PNG))
        }
        ("newtab", "/background") => match cache::file(&storage::background_file()) {
            Some(bytes) => (200, image_mime(bytes), Cow::Borrowed(bytes)),
            None => (404, "text/plain", Cow::Borrowed(&b"no background"[..])),
        },
        // Site icons the browser already cached, so the new tab page does
        // not ask Google again for every tile.
        ("newtab", "/favicon") => {
            let host = request.uri().query().and_then(|q| q.split('&').find_map(|p| p.strip_prefix("h=")));
            match host {
                Some(host) if crate::favicons::safe_host(host) => {
                    let path = storage::favicon_dir().join(format!("{host}.png"));
                    match cache::file(&path) {
                        Some(bytes) if !bytes.is_empty() => (200, "image/png", Cow::Borrowed(bytes)),
                        _ => (404, "text/plain", Cow::Borrowed(&b"no icon"[..])),
                    }
                }
                _ => (400, "text/plain", Cow::Borrowed(&b"bad host"[..])),
            }
        }
        // Everything the browser reports on the pages: the last update or
        // extension result, shown once.
        ("settings", "/report") | ("newtab", "/report") => {
            let text = lib.borrow_mut().update_message.take().unwrap_or_default();
            (200, "application/json", Cow::Owned(serde_json::to_vec(&text).unwrap_or_default()))
        }
        ("newtab", _) => (
            200,
            "text/html; charset=utf-8",
            Cow::Owned(pages::new_tab(&lib.borrow(), private).into_bytes()),
        ),
        ("settings", _) => (200, "text/html; charset=utf-8", Cow::Owned(pages::settings(&lib.borrow()).into_bytes())),
        _ => (404, "text/plain", Cow::Borrowed(&b"Not found"[..])),
    };
    // The logo only changes with a build, so it can be cached for good (its
    // address carries the version). Everything else reflects live data.
    let cache = if path == browser::LOGO_PATH { "public, max-age=31536000, immutable" } else { "no-store" };
    http::Response::builder()
        .status(status)
        .header("Content-Type", mime)
        .header("Cache-Control", cache)
        .body(body)
        .expect("static response parts are valid")
}

fn image_mime(bytes: &[u8]) -> &'static str {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [0xff, 0xd8, ..] => "image/jpeg",
        [b'G', b'I', b'F', ..] => "image/gif",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
        _ => "application/octet-stream",
    }
}

impl Tab {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: TabId,
        url: &str,
        private: bool,
        // The tab is the one being shown; hidden tabs must not take keyboard
        // focus away from the window.
        focused: bool,
        context: &mut WebContext,
        lib: Shared,
        events: UnboundedSender<(TabId, PageEvent)>,
        window: &mut Window,
        cx: &mut App,
    ) -> anyhow::Result<Self> {
        let send = move |event: PageEvent| {
            let _ = events.unbounded_send((id, event));
        };
        let save_passwords = !private && lib.borrow().settings.save_passwords;
        let background = crate::themes::css_bg(lib.borrow().palette);
        // Hidden pages get less digital-rights-management CPU; the visible
        // one gets the normal budget.
        let throttling = if focused {
            wry::BackgroundThrottlingPolicy::Suspend
        } else {
            wry::BackgroundThrottlingPolicy::Throttle
        };

        let builder = WebViewBuilder::new_with_web_context(context)
            .with_url(url)
            .with_incognito(private)
            .with_background_color(background)
            .with_devtools(true)
            .with_hotkeys_zoom(true)
            .with_background_throttling(throttling)
            .with_clipboard(true)
            .with_focused(focused)
            .with_back_forward_navigation_gestures(true)
            .with_initialization_script_for_main_only(PAGE_SCRIPT, true)
            // An initialization script also runs on later navigations, but
            // only YouTube pages should get the ad skipper; every other page
            // keeps its own JSON parser untouched.
            .with_initialization_script_for_main_only(
                &format!("if ({}()) {{ {} }}", YOUTUBE_PAGE_TEST, youtube::SCRIPT),
                true,
            )
            .with_custom_protocol("chrustport".into(), {
                let page = page_context(&lib, private);
                move |_, request| serve(&page, &request)
            })
            .with_document_title_changed_handler({
                let send = send.clone();
                move |title| send(PageEvent::TitleChanged(title))
            })
            .with_on_page_load_handler({
                let send = send.clone();
                move |event, url| {
                    send(match event {
                        PageLoadEvent::Started => PageEvent::LoadStarted(url),
                        PageLoadEvent::Finished => PageEvent::LoadFinished(url),
                    })
                }
            })
            .with_ipc_handler({
                let send = send.clone();
                move |request| {
                    let Ok(msg) = serde_json::from_str::<serde_json::Value>(request.body()) else {
                        return;
                    };
                    // Built-in page commands are only accepted from built-in pages.
                    let from_internal = request.uri().scheme_str() == Some("http")
                        && request.uri().host().is_some_and(|h| {
                            h.strip_prefix("chrustport.").is_some_and(|p| address::INTERNAL_PAGES.contains(&p))
                        });
                    match msg["kind"].as_str() {
                        Some("url") => send(PageEvent::UrlMaybeChanged),
                        Some("shortcut") => {
                            if let Some(s) = msg["action"].as_str().and_then(Shortcut::parse) {
                                send(PageEvent::Shortcut(s));
                            }
                        }
                        Some("ready") => send(PageEvent::DocumentReady),
                        Some("chrustport") if from_internal => send(PageEvent::Internal(msg)),
                        _ => {}
                    }
                }
            })
            .with_new_window_req_handler({
                let send = send.clone();
                move |url, features| {
                    // A popup that asks for a size is a window the page means
                    // to talk back to (Google's sign-in, payment dialogs): it
                    // needs `window.opener`, so WebView2 opens it itself. A
                    // plain `target=_blank` link becomes an ordinary tab.
                    if let Some(size) = features.size {
                        if signin::is_sign_in_window(&url) {
                            log::debug!("sign-in popup opened at {}x{}", size.width, size.height);
                        }
                        NewWindowResponse::Allow
                    } else {
                        send(PageEvent::OpenInNewTab(url));
                        NewWindowResponse::Deny
                    }
                }
            })
            .with_download_started_handler({
                let send = send.clone();
                move |_url, path| {
                    send(PageEvent::DownloadStarted(path.clone()));
                    true
                }
            })
            .with_download_completed_handler({
                let send = send.clone();
                move |_url, path, success| send(PageEvent::DownloadFinished { path, success })
            });
        // Extensions are a Windows feature: WebView2 loads every folder in
        // this path as each view starts.
        #[cfg(windows)]
        let builder = {
            use wry::WebViewBuilderExtWindows as _;
            let folder = extensions::extensions_dir();
            let mut builder = builder
                .with_browser_extensions_enabled(true)
                .with_additional_browser_args(crate::engine::browser_args());
            if std::fs::create_dir_all(&folder).is_ok() {
                builder = builder.with_extensions_path(folder);
            }
            builder
        };
        // Elsewhere the engine takes the proxy directly.
        #[cfg(not(windows))]
        let builder = match crate::proxy::configured() {
            Some(proxy) => builder.with_proxy_config(proxy.for_webview()),
            None => builder,
        };
        #[cfg(windows)]
        let builder = builder;
        // Joins the engine process the browser already started, instead of
        // starting one for this page; see `engine`.
        let builder = crate::engine::attach(builder);

        let webview = WebView::build(builder, window, cx)?;
        crate::engine::remember(webview.raw());
        native::set_save_passwords(webview.raw(), save_passwords);
        // Ads and trackers are stopped by the engine before they load; a
        // private page blocks even when the setting is off.
        native::watch_requests(webview.raw(), private);
        native::watch(webview.raw(), move |event| {
            send(match event {
                NativeEvent::Fullscreen(on) => PageEvent::Fullscreen(on),
                NativeEvent::Audio(on) => PageEvent::Audio(on),
                NativeEvent::Navigation(url, status) => PageEvent::Navigation(id, url, status),
            })
        });
        crate::perf::mark_once("first page ready");

        Ok(Self {
            id,
            webview: cx.new(|_| webview),
            title: String::new(),
            url: url.to_string(),
            loading: true,
            loading_since: Some(std::time::Instant::now()),
            ready_probed: false,
            navigation: None,
            audible: false,
            muted: false,
            zoom: 1.0,
            memory_active: focused,
        })
    }

    pub fn display_title(&self) -> String {
        if !self.title.trim().is_empty() && !self.title.starts_with("http://chrustport.") {
            self.title.clone()
        } else {
            match address::internal_page(&self.url) {
                Some("newtab") => "New Tab".into(),
                Some("settings") => "Settings".into(),
                _ => self.url.clone(),
            }
        }
    }

    pub fn raw<'a>(&self, cx: &'a App) -> &'a wry::WebView {
        self.webview.read(cx).raw()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_shortcuts() {
        assert_eq!(Shortcut::parse("new_tab"), Some(Shortcut::NewTab));
        assert_eq!(Shortcut::parse("find"), Some(Shortcut::Find));
        assert_eq!(Shortcut::parse("tab_3"), Some(Shortcut::SelectTab(3)));
        assert_eq!(Shortcut::parse("tab_0"), None);
        assert_eq!(Shortcut::parse("navigate"), None);
    }

    #[test]
    fn request_pages() {
        let uri: http::Uri = "http://chrustport.settings/x".parse().unwrap();
        assert_eq!(page_of(&uri), "settings");
        let uri: http::Uri = "chrustport://newtab/background".parse().unwrap();
        assert_eq!(page_of(&uri), "newtab");
        assert_eq!(image_mime(&[0x89, b'P', b'N', b'G', 0]), "image/png");
    }
}
