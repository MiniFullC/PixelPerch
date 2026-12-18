//! Website favicon caching and custom icon loading for the AI tab.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH};
use windows::core::{PCWSTR, Result, w};

use crate::config::data_dir;
use crate::events::{AppEvent, EventSender};
use crate::log;
use crate::net::{self, Net};
use crate::render::image::decode_pixels;
use crate::taskbar::icons::icon_pixels;

const ICON_PX: u32 = 64;
const MAX_HTML_BYTES: u32 = 64 * 1024;
const MAX_ICON_BYTES: u32 = 512 * 1024;

static REQUESTED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// Normalized `scheme://host[:port]` origin of an `http(s)://` URL.
pub fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    let host = host_port.split(':').next()?;
    if !host.contains('.') || host.starts_with('.') {
        return None;
    }
    Some(format!("{scheme}://{}", host_port.to_ascii_lowercase()))
}

fn host_of(url: &str) -> Option<String> {
    let origin = origin_of(url)?;
    let host_port = origin.split_once("://")?.1;
    Some(host_port.split(':').next()?.to_string())
}

fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// On-disk cache file path for a website's favicon.
pub fn cache_path(url: &str) -> PathBuf {
    let key = origin_of(url).unwrap_or_else(|| url.trim().to_ascii_lowercase());
    data_dir().join("ai-icons").join(format!("{:016x}.img", fnv1a(&key)))
}

/// Cache key stored in `crate::ui::app_icons` for a website favicon.
pub fn site_icon_key(url: &str) -> String {
    format!("site:{}", origin_of(url).unwrap_or_else(|| url.trim().to_ascii_lowercase()))
}

/// Cache key stored in `crate::ui::app_icons` for a user-chosen custom icon file.
pub fn custom_icon_key(path: &str) -> String {
    format!("file:{}", path.trim())
}

/// Drops the in-flight marker for `key` so a changed icon can be reloaded.
pub fn forget(key: &str) {
    if let Ok(mut set) = REQUESTED.lock() {
        set.remove(key);
    }
}

/// Loads a cached website favicon (or fetches & caches it in the background),
/// delivering the decoded pixels through `AppEvent::AppIcon`.
pub fn request_site_icon(url: &str, tx: EventSender) {
    let key = site_icon_key(url);
    if !mark_once(&key) {
        return;
    }
    let url = url.to_string();
    net::spawn("ai-favicon", move || {
        if let Some((w, h, pixels)) = load_or_fetch_site(&url) {
            tx.send(AppEvent::AppIcon { aumid: key, size: (w, h), pixels });
        }
    });
}

/// Fetches and caches a website's favicon to disk in the background (no UI event needed).
pub fn prewarm_site_icon(url: &str) {
    let url = url.to_string();
    net::spawn("ai-favicon-warm", move || {
        let _ = load_or_fetch_site(&url);
    });
}

/// Loads a user-specified custom icon file (PNG/ICO/JPG/BMP/WEBP or EXE/LNK) off the UI thread.
pub fn request_custom_icon(path: &str, tx: EventSender) {
    let key = custom_icon_key(path);
    if !mark_once(&key) {
        return;
    }
    let path = path.trim().to_string();
    net::spawn("ai-custom-icon", move || {
        if let Some((w, h, pixels)) = decode_file(&path) {
            tx.send(AppEvent::AppIcon { aumid: key, size: (w, h), pixels });
        }
    });
}

fn mark_once(key: &str) -> bool {
    let Ok(mut set) = REQUESTED.lock() else { return false };
    set.insert(key.to_string())
}

fn decode_file(path: &str) -> Option<(u32, u32, Vec<u8>)> {
    if let Ok(bytes) = std::fs::read(path)
        && let Ok(decoded) = decode_pixels(&bytes, ICON_PX)
    {
        return Some(decoded);
    }
    icon_pixels(path, ICON_PX as i32).ok()
}

fn load_or_fetch_site(url: &str) -> Option<(u32, u32, Vec<u8>)> {
    let path = cache_path(url);
    if let Ok(bytes) = std::fs::read(&path)
        && let Ok(decoded) = decode_pixels(&bytes, ICON_PX)
    {
        return Some(decoded);
    }
    let client = Net::new().map_err(|e| log::debug(&format!("ai favicon net: {e}"))).ok()?;
    let candidates = candidate_urls(&client, url);
    for candidate in candidates {
        let Ok(Some(bytes)) = client.bytes_up_to(&candidate, MAX_ICON_BYTES) else { continue };
        if let Ok(decoded) = decode_pixels(&bytes, ICON_PX) {
            save_cache(&path, &bytes);
            return Some(decoded);
        }
    }
    None
}

fn save_cache(path: &Path, bytes: &[u8]) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn candidate_urls(client: &Net, url: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Some(origin) = origin_of(url) else { return out };
    if let Ok(Some(html_bytes)) = client.bytes_up_to(url, MAX_HTML_BYTES) {
        let html = String::from_utf8_lossy(&html_bytes);
        for href in extract_icon_hrefs(&html) {
            if let Some(resolved) = resolve_url(&origin, &href)
                && !out.contains(&resolved)
            {
                out.push(resolved);
            }
        }
    }
    let root_ico = format!("{origin}/favicon.ico");
    if !out.contains(&root_ico) {
        out.push(root_ico);
    }
    if let Some(host) = host_of(url) {
        let enc = net::url_encode(&host);
        out.push(format!("https://icons.duckduckgo.com/ip3/{enc}.ico"));
        out.push(format!("https://www.google.com/s2/favicons?sz=64&domain={enc}"));
    }
    out
}

/// Extracts raster icon hrefs from HTML `<link rel="...icon..." href="...">` tags,
/// preferring PNG/ICO/WebP over SVG (which WIC does not decode directly).
pub fn extract_icon_hrefs(html: &str) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let mut preferred = Vec::new();
    let mut others = Vec::new();
    let mut from = 0;
    while let Some(pos) = lower[from..].find("<link") {
        let start = from + pos;
        let Some(rel_end) = lower[start..].find('>') else { break };
        let end = start + rel_end + 1;
        from = end;
        let tag = &html[start..end];
        let tag_l = &lower[start..end];
        let rel = attr_value(tag, tag_l, "rel").unwrap_or_default().to_ascii_lowercase();
        let is_icon = rel.split_whitespace().any(|w| w == "icon" || w == "apple-touch-icon" || w == "apple-touch-icon-precomposed");
        if !is_icon {
            continue;
        }
        let Some(href) = attr_value(tag, tag_l, "href") else { continue };
        let href = href.trim();
        if href.is_empty() || href.starts_with("data:") {
            continue;
        }
        let href_l = href.to_ascii_lowercase();
        if href_l.ends_with(".svg") || href_l.contains(".svg?") {
            continue;
        }
        if href_l.ends_with(".png") || href_l.contains(".png?") || rel.contains("apple-touch-icon") {
            preferred.push(href.to_string());
        } else {
            others.push(href.to_string());
        }
    }
    preferred.extend(others);
    preferred
}

fn attr_value<'a>(tag: &'a str, tag_l: &str, name: &str) -> Option<&'a str> {
    let mut search = 0;
    while let Some(pos) = tag_l[search..].find(name) {
        let at = search + pos;
        search = at + name.len();
        if at > 0 && tag_l.as_bytes()[at - 1].is_ascii_alphanumeric() {
            continue;
        }
        let rest = tag[search..].trim_start();
        let Some(after_eq) = rest.strip_prefix('=') else { continue };
        let val = after_eq.trim_start();
        if let Some(q) = val.chars().next().filter(|c| *c == '"' || *c == '\'') {
            let inner = &val[1..];
            let end = inner.find(q)?;
            return Some(&inner[..end]);
        }
        let end = val.find(|c: char| c.is_whitespace() || c == '>' || c == '/').unwrap_or(val.len());
        return Some(&val[..end]);
    }
    None
}

pub fn resolve_url(origin: &str, href: &str) -> Option<String> {
    let href = href.trim();
    if href.starts_with("https://") || href.starts_with("http://") {
        return Some(href.to_string());
    }
    if href.starts_with("//") {
        let scheme = origin.split_once("://")?.0;
        return Some(format!("{scheme}:{href}"));
    }
    if href.starts_with('/') {
        return Some(format!("{origin}{href}"));
    }
    Some(format!("{origin}/{href}"))
}

/// Opens Windows' standard file picker for choosing a custom assistant icon.
pub fn pick_icon_file() -> Option<String> {
    fn open() -> Result<String> {
        unsafe {
            let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetOptions(dialog.GetOptions()? | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST)?;
            dialog.SetTitle(w!("Choose icon"))?;
            dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
                pszName: w!("Icon or image"),
                pszSpec: PCWSTR(w!("*.png;*.ico;*.jpg;*.jpeg;*.webp;*.bmp;*.exe").as_ptr()),
            }])?;
            dialog.Show(None)?;
            let item = dialog.GetResult()?;
            let p = item.GetDisplayName(SIGDN_FILESYSPATH)?;
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as *const _));
            Ok(s)
        }
    }
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    let got = open().ok().filter(|s| !s.is_empty());
    if com {
        unsafe {
            CoUninitialize();
        }
    }
    got
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_and_resolution_handle_standard_urls() {
        assert_eq!(origin_of("https://Chat.Example.com/v1?x=1").as_deref(), Some("https://chat.example.com"));
        assert_eq!(resolve_url("https://a.com", "/img/icon.png").as_deref(), Some("https://a.com/img/icon.png"));
        assert_eq!(resolve_url("https://a.com", "//cdn.a.com/f.ico").as_deref(), Some("https://cdn.a.com/f.ico"));
        assert_eq!(resolve_url("https://a.com", "favicon.png").as_deref(), Some("https://a.com/favicon.png"));
    }

    #[test]
    fn html_icon_extraction_prefers_png_and_skips_svg() {
        let html = r#"
            <link rel="icon" href="/logo.svg">
            <link rel="shortcut icon" href="/favicon.ico">
            <link rel="apple-touch-icon" href="/apple.png">
        "#;
        assert_eq!(extract_icon_hrefs(html), vec!["/apple.png".to_string(), "/favicon.ico".to_string()]);
    }
}
