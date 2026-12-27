//! Mesin ekstraksi metadata publik murni Rust (`ureq` + `serde_json`) untuk 6 platform media sosial
//! non-YouTube: **TikTok, Instagram, X (Twitter), Facebook, Pinterest, dan Threads**.
//!
//! Memangkas jeda cold-start proses Python `yt-dlp.exe` (~1,3–5 detik) menjadi **~150–800 ms**
//! sekaligus mengekstrak URL stream HTTPS langsung agar klik **SIMPAN** langsung melesat lewat
//! mesin unduhan paralel 16-worker murni Rust (`fast_download.rs`) tanpa mem-boot `yt-dlp`.
//!
//! Seluruh permintaan hanya menyentuh endpoint publik anonim (tanpa bypass login, DRM, atau CAPTCHA).
//! Bila suatu konten bersifat privat, slideshow khusus, atau format respons berubah, fungsi ini
//! selalu mengembalikan `None` sehingga `service.rs` otomatis fallback mulus ke `yt-dlp`.

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::core::engine::metadata::{
    is_allowed_meta_cdn_video_url, parse_public_threads_html, RawYtDlpFormat, RawYtDlpMetadata,
};
use crate::core::http::{build_http_agent, build_platform_tls_config};
#[cfg(not(target_os = "android"))]
use crate::core::models::MediaKind;
use crate::core::models::Platform;
use crate::core::platform::instagram::parse_instagram_url;
use crate::core::platform::pinterest::parse_pinterest_url;
use crate::core::platform::ParsedPlatformUrl;
use crate::core::storage::settings::validate_proxy_url;

/// Batas waktu cepat untuk jalur ekstraksi sosial murni Rust:
/// - Desktop: 6 detik agar segera fallback ke `yt-dlp` lokal bila koneksi melambat.
/// - Android: 12 detik karena tidak memakai `yt-dlp` dan redirect seluler butuh napas lebih lega.
#[cfg(target_os = "android")]
pub const FAST_SOCIAL_METADATA_TIMEOUT: Duration = Duration::from_secs(12);
#[cfg(not(target_os = "android"))]
pub const FAST_SOCIAL_METADATA_TIMEOUT: Duration = Duration::from_secs(6);

/// User-Agent browser desktop standar untuk endpoint web publik.
const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";
/// User-Agent browser seluler Android agar halaman publik TikTok langsung menyertakan
/// data `webapp.reflow.video.detail` (slideshow foto resolusi penuh + audio) dalam ~450 ms.
const MOBILE_BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 15; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Mobile Safari/537.36";

/// ID aplikasi web publik Instagram (digunakan bersama oleh klien web & `yt-dlp`).
const IG_WEB_APP_ID: &str = "936619743392459";
/// `doc_id` GraphQL publik anonim `xig_polaris_media` milik Instagram web.
const IG_POLARIS_MEDIA_DOC_ID: &str = "27130156389949648";

/// Token Bearer publik anonim web X/Twitter (identik dengan klien web publik & `yt-dlp`).
const X_PUBLIC_BEARER: &str = "Bearer AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs%3D1Zv7ttfk8LF81IUq16cHjhLTvJu4FA33AGWWjCpTnA";
const X_GUEST_ACTIVATE_URL: &str = "https://api.x.com/1.1/guest/activate.json";
const X_TWEET_GQL_ENDPOINT: &str =
    "https://api.x.com/graphql/2ICDjqPd81tulZcYrtpTuQ/TweetResultByRestId";
const X_TWEET_GQL_FEATURES: &str = r#"{"creator_subscriptions_tweet_preview_api_enabled":true,"tweetypie_unmention_optimization_enabled":true,"responsive_web_edit_tweet_api_enabled":true,"graphql_is_translatable_rweb_tweet_is_translatable_enabled":true,"view_counts_everywhere_api_enabled":true,"longform_notetweets_consumption_enabled":true,"responsive_web_twitter_article_tweet_consumption_enabled":false,"tweet_awards_web_tipping_enabled":false,"freedom_of_speech_not_reach_fetch_enabled":true,"standardized_nudges_misinfo":true,"tweet_with_visibility_results_prefer_gql_limited_actions_policy_enabled":true,"longform_notetweets_rich_text_read_enabled":true,"longform_notetweets_inline_media_enabled":true,"responsive_web_graphql_exclude_directive_enabled":true,"verified_phone_label_enabled":false,"responsive_web_media_download_video_enabled":false,"responsive_web_graphql_skip_user_profile_image_extensions_enabled":false,"responsive_web_graphql_timeline_navigation_enabled":true,"responsive_web_enhance_cards_enabled":false}"#;
const X_TWEET_GQL_TOGGLES: &str = r#"{"withArticleRichContentState":false}"#;

/// Masa berlaku cache sesi anonim Instagram & guest token X (25 menit).
const SESSION_CACHE_TTL: Duration = Duration::from_secs(1500);

/// Batas ukuran respons HTML halaman sosial (6 MiB) agar konsumsi RAM tetap sangat ringan.
const MAX_SOCIAL_HTML_BYTES: usize = 6 * 1024 * 1024;

/// Pool koneksi HTTP/1.1 Keep-Alive untuk 6 platform sosial yang dapat dilepas saat aplikasi diam.
static SHARED_SOCIAL_AGENT: Mutex<Option<ureq::Agent>> = Mutex::new(None);

/// Agen tanpa auto-redirect untuk membaca header `Location` short-link (`/share/`, `pin.it/`)
/// dalam 1 paket ringan tanpa mengunduh seluruh HTML tujuan.
static SHARED_REDIRECT_AGENT: Mutex<Option<ureq::Agent>> = Mutex::new(None);

#[derive(Debug, Clone)]
struct IgAnonSession {
    csrf_token: String,
    lsd_token: String,
    cookie_header: String,
    fetched_at: Instant,
}

#[derive(Debug, Clone)]
struct XGuestSession {
    guest_token: String,
    fetched_at: Instant,
}

static CACHED_IG_SESSION: OnceLock<RwLock<Option<IgAnonSession>>> = OnceLock::new();
static CACHED_X_GUEST: OnceLock<RwLock<Option<XGuestSession>>> = OnceLock::new();
static LAST_TIKWM_CALL: Mutex<Option<Instant>> = Mutex::new(None);

fn shared_social_agent() -> ureq::Agent {
    let mut guard = SHARED_SOCIAL_AGENT
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard
        .get_or_insert_with(|| build_http_agent(None, FAST_SOCIAL_METADATA_TIMEOUT))
        .clone()
}

/// Melepas seluruh pool koneksi TLS platform sosial yang sedang menganggur.
pub fn release_idle_social_pools() {
    if let Ok(mut guard) = SHARED_SOCIAL_AGENT.lock() {
        *guard = None;
    }
    if let Ok(mut guard) = SHARED_REDIRECT_AGENT.lock() {
        *guard = None;
    }
}

fn build_no_redirect_agent(proxy_url: Option<&str>, timeout: Duration) -> ureq::Agent {
    let tls = build_platform_tls_config();

    let mut builder = ureq::Agent::config_builder()
        .tls_config(tls)
        .no_delay(true)
        .max_idle_connections(4)
        .max_idle_connections_per_host(2)
        .max_idle_age(Duration::from_secs(15))
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .http_status_as_error(false)
        .user_agent(BROWSER_USER_AGENT);

    if let Some(raw_proxy) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(valid_proxy) = validate_proxy_url(raw_proxy) {
            if let Ok(proxy) = ureq::Proxy::new(&valid_proxy) {
                builder = builder.proxy(Some(proxy));
            }
        }
    }

    builder.build().into()
}

fn shared_redirect_agent() -> ureq::Agent {
    let mut guard = SHARED_REDIRECT_AGENT
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard
        .get_or_insert_with(|| build_no_redirect_agent(None, FAST_SOCIAL_METADATA_TIMEOUT))
        .clone()
}

fn ig_session_cache() -> &'static RwLock<Option<IgAnonSession>> {
    CACHED_IG_SESSION.get_or_init(|| RwLock::new(None))
}

fn x_guest_cache() -> &'static RwLock<Option<XGuestSession>> {
    CACHED_X_GUEST.get_or_init(|| RwLock::new(None))
}

/// Memanaskan koneksi TLS + token sesi publik anonim untuk TikTok (`vt.tiktok.com` &
/// `www.tiktok.com`), Instagram, dan X di latar belakang saat aplikasi dibuka agar tempel
/// tautan pertama langsung secepat YouTube!
pub fn prewarm_social_connections() {
    let t_vt = std::thread::spawn(|| {
        let agent = shared_social_agent();
        let _ = agent
            .head("https://vt.tiktok.com/")
            .header("User-Agent", MOBILE_BROWSER_USER_AGENT)
            .call();
    });
    let t_tt = std::thread::spawn(|| {
        let agent = shared_social_agent();
        let _ = agent
            .head("https://www.tiktok.com/")
            .header("User-Agent", BROWSER_USER_AGENT)
            .call();
    });
    let t_ig = std::thread::spawn(|| {
        let agent = shared_social_agent();
        let _ = get_or_fetch_ig_session(&agent, true, false);
    });
    let t_x = std::thread::spawn(|| {
        let agent = shared_social_agent();
        let _ = get_or_fetch_x_guest_token(&agent, true, false);
    });
    let _ = t_vt.join();
    let _ = t_tt.join();
    let _ = t_ig.join();
    let _ = t_x.join();
}

/// Titik masuk asinkron ekstraksi kilat murni Rust untuk seluruh 6 platform sosial non-YouTube.
/// Mengembalikan `None` bila tidak tersedia/tidak cocok sehingga pemanggil otomatis fallback ke `yt-dlp`.
pub async fn fetch_social_metadata_fast(
    parsed_url: &ParsedPlatformUrl,
    proxy_url: Option<&str>,
) -> Option<RawYtDlpMetadata> {
    if parsed_url.platform == Platform::YouTube {
        return None;
    }

    let parsed = parsed_url.clone();
    let proxy_owned = proxy_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    tokio::task::spawn_blocking(move || {
        fetch_social_metadata_fast_blocking(&parsed, proxy_owned.as_deref())
    })
    .await
    .ok()
    .flatten()
}

fn fetch_social_metadata_fast_blocking(
    parsed: &ParsedPlatformUrl,
    proxy_url: Option<&str>,
) -> Option<RawYtDlpMetadata> {
    let (agent, use_global_cache) = match proxy_url {
        Some(p) => (
            build_http_agent(Some(p), FAST_SOCIAL_METADATA_TIMEOUT),
            false,
        ),
        None => (shared_social_agent(), true),
    };
    let agent = &agent;

    match parsed.platform {
        Platform::TikTok => fetch_tiktok_fast_blocking(agent, parsed, proxy_url),
        Platform::Instagram => {
            fetch_instagram_fast_blocking(agent, parsed, proxy_url, use_global_cache)
        }
        Platform::X => fetch_x_fast_blocking(agent, parsed, use_global_cache),
        Platform::Facebook => fetch_facebook_fast_blocking(agent, parsed),
        Platform::Pinterest => fetch_pinterest_fast_blocking(agent, parsed, proxy_url),
        Platform::Threads => fetch_threads_fast_blocking(agent, parsed),
        Platform::YouTube => None,
    }
}

// ============================================================================
// Utilitas HTTP & Parsing Umum (Nol Dependensi Tambahan)
// ============================================================================

fn read_body_limited(resp: ureq::http::Response<ureq::Body>, max_bytes: usize) -> Option<String> {
    let mut body = resp.into_body();
    let mut limited = body.as_reader().take(max_bytes as u64);
    let mut buf = Vec::new();
    limited.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn collect_set_cookie_header(resp: &ureq::http::Response<ureq::Body>) -> String {
    let mut pairs = Vec::new();
    for val in resp.headers().get_all("set-cookie") {
        if let Ok(s) = val.to_str() {
            if let Some(first_part) = s.split(';').next().map(str::trim) {
                if first_part.contains('=') && !first_part.is_empty() {
                    pairs.push(first_part.to_string());
                }
            }
        }
    }
    pairs.join("; ")
}

fn percent_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + input.len() / 2);
    for b in input.bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

fn resolve_redirect_url_fast(
    initial_url: &str,
    proxy_url: Option<&str>,
    max_hops: usize,
    stop_when: impl Fn(&str) -> bool,
) -> Option<String> {
    let agent = match proxy_url {
        Some(p) => build_no_redirect_agent(Some(p), FAST_SOCIAL_METADATA_TIMEOUT),
        None => shared_redirect_agent(),
    };

    let mut current = initial_url.trim().to_string();
    for _ in 0..max_hops {
        if stop_when(&current) {
            return Some(current);
        }
        let resp = agent
            .get(&current)
            .header("User-Agent", BROWSER_USER_AGENT)
            .header(
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .call()
            .ok()?;

        let status = resp.status().as_u16();
        if !(300..400).contains(&status) {
            if status == 200 {
                if let Some(html) = read_body_limited(resp, 512 * 1024) {
                    if let Some(og_url) = extract_meta_content(&html, "og:url") {
                        if stop_when(&og_url) {
                            return Some(og_url);
                        }
                    }
                }
            }
            break;
        }
        let loc = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;

        let next = if loc.starts_with("http://") || loc.starts_with("https://") {
            loc.to_string()
        } else {
            url::Url::parse(&current)
                .ok()
                .and_then(|base| base.join(loc).ok())
                .map(|u| u.to_string())?
        };
        current = next;
    }

    stop_when(&current).then_some(current)
}

fn unescape_json_string_url(raw: &str) -> String {
    raw.replace("\\/", "/")
        .replace("\\u0026", "&")
        .replace("\\u002F", "/")
        .replace("\\u002f", "/")
        .replace("\\u003d", "=")
        .replace("\\u003D", "=")
}

fn decode_basic_html_entities(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn extract_meta_content(html: &str, property_or_name: &str) -> Option<String> {
    let lower_html = html.to_ascii_lowercase();
    let needle = property_or_name.to_ascii_lowercase();
    let mut search_from = 0;

    while let Some(pos) = lower_html[search_from..].find(&needle) {
        let abs_pos = search_from + pos;
        let tag_start = lower_html[..abs_pos].rfind("<meta")?;
        let tag_end_rel = lower_html[tag_start..].find('>')?;
        let tag_slice = &html[tag_start..tag_start + tag_end_rel + 1];
        let tag_lower = &lower_html[tag_start..tag_start + tag_end_rel + 1];

        if let Some(content_idx) = tag_lower.find("content=") {
            let after_eq = &tag_slice[content_idx + 8..];
            let quote = after_eq.chars().next();
            if let Some(q @ ('"' | '\'')) = quote {
                let rest = &after_eq[1..];
                if let Some(end_q) = rest.find(q) {
                    let value = decode_basic_html_entities(rest[..end_q].trim());
                    if !value.is_empty() {
                        return Some(value);
                    }
                }
            }
        }
        search_from = tag_start + tag_end_rel + 1;
    }
    None
}

fn extract_json_string_field(haystack: &str, key: &str) -> Option<String> {
    let pattern = format!("\"{key}\":\"");
    let start = haystack.find(&pattern)? + pattern.len();
    let rest = &haystack[start..];
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            return Some(unescape_json_string_url(&rest[..i]));
        }
        i += 1;
    }
    None
}

fn extract_json_u64_field(haystack: &str, key: &str) -> Option<u64> {
    let pattern = format!("\"{key}\":");
    let start = haystack.find(&pattern)? + pattern.len();
    let rest = haystack[start..].trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u64>().ok()
}

// ============================================================================
// 1. TIKTOK RESILIENT 3-TIER EXTRACTOR (HTML Rehydration -> TikWM HD API -> Embed v2)
// ============================================================================

fn fetch_tiktok_fast_blocking(
    agent: &ureq::Agent,
    parsed: &ParsedPlatformUrl,
    proxy_url: Option<&str>,
) -> Option<RawYtDlpMetadata> {
    // Di desktop, biarkan slideshow foto (`/photo/`) tetap memakai `yt-dlp` lokal.
    #[cfg(not(target_os = "android"))]
    if parsed.kind_hint == MediaKind::Carousel {
        return None;
    }

    // Di Android, pacu langsung halaman HTML TikTok paralel (Mobile UA ~450 ms untuk slideshow
    // foto resolusi asli 1808x2412 + Desktop UA ~560 ms untuk video multi-bitrate HD ber-cookie),
    // ~6x lebih cepat daripada TikWM (~3,3 detik), dengan TikWM & Embed v2 sebagai cadangan otomatis.
    #[cfg(target_os = "android")]
    {
        if let Some(meta) = fetch_tiktok_html_parallel_android(agent, parsed) {
            return Some(meta);
        }
        if let Some(meta) = fetch_tiktok_tikwm_tier2(agent, parsed) {
            return Some(meta);
        }
        return fetch_tiktok_embed_tier3(agent, parsed, proxy_url);
    }

    #[cfg(not(target_os = "android"))]
    {
        // Lapis 1: HTML publik langsung (`__UNIVERSAL_DATA_FOR_REHYDRATION__`: video-detail & reflow)
        if let Some(meta) = fetch_tiktok_html_tier1(agent, parsed) {
            return Some(meta);
        }

        // Lapis 2: TikWM Public JSON API (tahan anti-bot/captcha TikTok, mendukung HD no-watermark,
        // short-link `vt.tiktok.com`/`vm.tiktok.com`, dan audio slideshow `/photo/` tanpa cookie!)
        if let Some(meta) = fetch_tiktok_tikwm_tier2(agent, parsed) {
            return Some(meta);
        }

        // Lapis 3: Halaman publik `/embed/v2/{video_id}` sebagai jaring pengaman terakhir
        fetch_tiktok_embed_tier3(agent, parsed, proxy_url)
    }
}

#[cfg(target_os = "android")]
fn fetch_tiktok_html_parallel_android(
    agent: &ureq::Agent,
    parsed: &ParsedPlatformUrl,
) -> Option<RawYtDlpMetadata> {
    use std::sync::mpsc;

    enum RaceMsg {
        Mobile(Option<RawYtDlpMetadata>),
        Desktop(Option<RawYtDlpMetadata>),
    }

    let (tx, rx) = mpsc::channel();

    let url_m = parsed.normalized_url.clone();
    let agent_m = agent.clone();
    let tx_m = tx.clone();
    std::thread::spawn(move || {
        let res = fetch_tiktok_html_with_ua(&agent_m, &url_m, MOBILE_BROWSER_USER_AGENT, true);
        let _ = tx_m.send(RaceMsg::Mobile(res));
    });

    let url_d = parsed.normalized_url.clone();
    let agent_d = agent.clone();
    std::thread::spawn(move || {
        let res = fetch_tiktok_html_with_ua(&agent_d, &url_d, BROWSER_USER_AGENT, true);
        let _ = tx.send(RaceMsg::Desktop(res));
    });

    let is_photo_meta = |m: &RawYtDlpMetadata| {
        m.formats
            .iter()
            .any(|f| f.vcodec.as_deref() == Some("image"))
    };
    let video_count = |m: &RawYtDlpMetadata| {
        m.formats
            .iter()
            .filter(|f| f.vcodec.as_deref() != Some("none") && f.vcodec.as_deref() != Some("image"))
            .count()
    };

    let mut mobile_video_fallback: Option<RawYtDlpMetadata> = None;
    for _ in 0..2 {
        let msg = if mobile_video_fallback.is_some() {
            match rx.recv_timeout(Duration::from_millis(380)) {
                Ok(m) => m,
                Err(_) => return mobile_video_fallback,
            }
        } else {
            match rx.recv() {
                Ok(m) => m,
                Err(_) => break,
            }
        };

        match msg {
            RaceMsg::Mobile(Some(meta)) => {
                // Slideshow foto resolusi asli dari Mobile UA langsung kembali dalam ~450 ms!
                if is_photo_meta(&meta) || video_count(&meta) >= 2 {
                    return Some(meta);
                }
                mobile_video_fallback = Some(meta);
            }
            RaceMsg::Desktop(Some(meta)) => {
                // Desktop UA membawa daftar bitrateInfo lengkap (720p/1080p) beserta cookie sesi.
                return Some(meta);
            }
            RaceMsg::Mobile(None) | RaceMsg::Desktop(None) => {
                if let Some(fb) = mobile_video_fallback.take() {
                    return Some(fb);
                }
            }
        }
    }

    mobile_video_fallback
}

#[cfg(not(target_os = "android"))]
fn fetch_tiktok_html_tier1(
    agent: &ureq::Agent,
    parsed: &ParsedPlatformUrl,
) -> Option<RawYtDlpMetadata> {
    fetch_tiktok_html_with_ua(agent, &parsed.normalized_url, BROWSER_USER_AGENT, false)
}

fn fetch_tiktok_html_with_ua(
    agent: &ureq::Agent,
    normalized_url: &str,
    user_agent: &str,
    allow_photo_slideshow: bool,
) -> Option<RawYtDlpMetadata> {
    let resp = agent
        .get(normalized_url)
        .header("User-Agent", user_agent)
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("Accept-Language", "en-US,en;q=0.9")
        .call()
        .ok()?;

    if resp.status().as_u16() != 200 {
        return None;
    }

    let cookie_header = collect_set_cookie_header(&resp);
    let html = read_body_limited(resp, MAX_SOCIAL_HTML_BYTES)?;

    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), user_agent.to_string());
    headers.insert("Referer".to_string(), "https://www.tiktok.com/".to_string());
    if !cookie_header.is_empty() {
        headers.insert("Cookie".to_string(), cookie_header.clone());
    }

    let meta = parse_tiktok_html_internal(&html, normalized_url, headers, allow_photo_slideshow)?;

    // Untuk video TikTok di Android, URL `playAddr` membutuhkan cookie sesi agar tidak 403;
    // foto slideshow CDN publik (`tiktokcdn.com`) bebas cookie sehingga selalu langsung lolos.
    #[cfg(target_os = "android")]
    {
        let is_photo_post = meta
            .formats
            .iter()
            .any(|f| f.vcodec.as_deref() == Some("image"));
        if !is_photo_post && cookie_header.is_empty() {
            return None;
        }
    }

    Some(meta)
}

/// Menjaga jarak minimal 1,05 detik antar permintaan ke endpoint publik TikWM agar prefetch
/// latar belakang dan klik pengguna tidak pernah menabrak batas 1 req/detik.
fn pace_tikwm_request() {
    let min_gap = Duration::from_millis(950);
    let wait = {
        let mut guard = LAST_TIKWM_CALL.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let delay = guard
            .and_then(|last| min_gap.checked_sub(now.saturating_duration_since(last)))
            .unwrap_or(Duration::ZERO);
        *guard = Some(now + delay);
        delay
    };
    if !wait.is_zero() {
        std::thread::sleep(wait);
    }
}

fn fetch_tiktok_tikwm_tier2(
    agent: &ureq::Agent,
    parsed: &ParsedPlatformUrl,
) -> Option<RawYtDlpMetadata> {
    let target_url = if !parsed.original_url.trim().is_empty() {
        parsed.original_url.trim()
    } else {
        parsed.normalized_url.as_str()
    };
    let endpoint = format!(
        "https://www.tikwm.com/api/?url={}&hd=1",
        percent_encode_component(target_url)
    );

    for attempt in 0..2 {
        pace_tikwm_request();
        let Ok(resp) = agent
            .get(&endpoint)
            .header("User-Agent", BROWSER_USER_AGENT)
            .header("Accept", "application/json, text/plain, */*")
            .call()
        else {
            continue;
        };

        if resp.status().as_u16() != 200 {
            continue;
        }
        let Some(body) = read_body_limited(resp, 1024 * 1024) else {
            continue;
        };

        if let Some(meta) = parse_tikwm_api_json(&body, &parsed.normalized_url) {
            return Some(meta);
        }

        // Bila terkena rate-limit sementara 1 req/detik dari IP bersama, tunggu 1,1 detik & coba sekali lagi
        if attempt == 0 && body.to_ascii_lowercase().contains("limit") {
            std::thread::sleep(Duration::from_millis(1100));
            continue;
        }
        break;
    }

    None
}

fn resolve_tikwm_media_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        Some(trimmed.to_string())
    } else if trimmed.starts_with('/') {
        Some(format!("https://www.tikwm.com{trimmed}"))
    } else {
        None
    }
}

/// Mem-parsing respons JSON publik TikWM (`https://www.tikwm.com/api/?url=...&hd=1`) menjadi
/// `RawYtDlpMetadata` lengkap berisi video HD/SD tanpa watermark, ukuran berkas aktual,
/// thumbnail, durasi, serta trek audio MP3 (termasuk untuk postingan slideshow foto).
pub fn parse_tikwm_api_json(raw_json: &str, normalized_url: &str) -> Option<RawYtDlpMetadata> {
    let root: Value = serde_json::from_str(raw_json).ok()?;
    if root.get("code").and_then(Value::as_i64) != Some(0) {
        return None;
    }
    let data = root.get("data")?;
    if !data.is_object() {
        return None;
    }

    let id = data
        .get("id")
        .and_then(|v| {
            v.as_str()
                .map(ToString::to_string)
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "tiktok".to_string());

    let title = data
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let author_unique = data
        .get("author")
        .and_then(|a| a.get("unique_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let author_nick = data
        .get("author")
        .and_then(|a| a.get("nickname"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let duration = data
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|d| d.is_finite() && *d > 0.0);

    let slide_images: Vec<String> = data
        .get("images")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter_map(resolve_tikwm_media_url)
                .collect()
        })
        .unwrap_or_default();
    let is_photo_slideshow = !slide_images.is_empty();

    // Pada postingan foto/slideshow TikTok, utamakan foto slide pertama (`images[0]` berformat
    // JPEG standar) sebagai thumbnail agar tidak gagal dekode bila `origin_cover` berformat HEIC/AVIF.
    let thumbnail = if is_photo_slideshow {
        slide_images.first().cloned()
    } else {
        None
    }
    .or_else(|| {
        data.get("cover")
            .or_else(|| data.get("origin_cover"))
            .or_else(|| data.get("ai_dynamic_cover"))
            .and_then(Value::as_str)
            .and_then(resolve_tikwm_media_url)
    });

    let hd_size = data
        .get("hd_size")
        .and_then(Value::as_u64)
        .filter(|&b| b > 0);
    let sd_size = data.get("size").and_then(Value::as_u64).filter(|&b| b > 0);

    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), BROWSER_USER_AGENT.to_string());

    let mut formats = Vec::new();

    let hd_url = data
        .get("hdplay")
        .and_then(Value::as_str)
        .and_then(resolve_tikwm_media_url);
    let sd_url = data
        .get("play")
        .and_then(Value::as_str)
        .and_then(resolve_tikwm_media_url);
    let wm_url = data
        .get("wmplay")
        .and_then(Value::as_str)
        .and_then(resolve_tikwm_media_url);

    let url_looks_audio = |u: &str| {
        let low = u.to_ascii_lowercase();
        low.contains("mime_type=audio_")
            || low.contains(".mp3")
            || low.contains(".m4a")
            || low.contains("ies-music")
    };
    let hd_is_audio = is_photo_slideshow || hd_url.as_deref().is_some_and(url_looks_audio);
    let sd_is_audio = is_photo_slideshow || sd_url.as_deref().is_some_and(url_looks_audio);

    if is_photo_slideshow {
        let total_slides = slide_images.len();
        for (idx, img_url) in slide_images.into_iter().enumerate() {
            let n = idx + 1;
            let res_label = if total_slides == 1 {
                "Foto HD".to_string()
            } else {
                format!("Foto {n}/{total_slides}")
            };
            formats.push(RawYtDlpFormat {
                format_id: format!("tikwm-photo-{n}"),
                ext: Some("jpg".to_string()),
                protocol: Some("https".to_string()),
                format_note: Some("Foto HD".to_string()),
                resolution: Some(res_label),
                vcodec: Some("image".to_string()),
                acodec: Some("none".to_string()),
                url: Some(img_url),
                http_headers: headers.clone(),
                ..Default::default()
            });
        }
    } else {
        if !hd_is_audio {
            if let Some(url) = hd_url.as_ref() {
                formats.push(RawYtDlpFormat {
                    format_id: "tikwm-hd".to_string(),
                    ext: Some("mp4".to_string()),
                    protocol: Some("https".to_string()),
                    format_note: Some("HD tanpa watermark".to_string()),
                    resolution: Some("1080x1920".to_string()),
                    width: Some(1080),
                    height: Some(1920),
                    vcodec: Some("avc1".to_string()),
                    acodec: Some("mp4a".to_string()),
                    filesize: hd_size,
                    url: Some(url.clone()),
                    http_headers: headers.clone(),
                    ..Default::default()
                });
            }
        }

        if !sd_is_audio {
            if let Some(url) = sd_url.as_ref() {
                if hd_url.as_deref() != Some(url.as_str()) {
                    let (w, h, res) = if !hd_is_audio && hd_url.is_some() {
                        (Some(576), Some(1024), Some("576x1024".to_string()))
                    } else {
                        (Some(720), Some(1280), Some("720x1280".to_string()))
                    };
                    formats.push(RawYtDlpFormat {
                        format_id: "tikwm-sd".to_string(),
                        ext: Some("mp4".to_string()),
                        protocol: Some("https".to_string()),
                        format_note: Some("Standar tanpa watermark".to_string()),
                        resolution: res,
                        width: w,
                        height: h,
                        vcodec: Some("avc1".to_string()),
                        acodec: Some("mp4a".to_string()),
                        filesize: sd_size,
                        url: Some(url.clone()),
                        http_headers: headers.clone(),
                        ..Default::default()
                    });
                }
            }
        }

        if formats.is_empty() {
            if let Some(url) = wm_url.filter(|u| !url_looks_audio(u)) {
                formats.push(RawYtDlpFormat {
                    format_id: "tikwm-wm".to_string(),
                    ext: Some("mp4".to_string()),
                    protocol: Some("https".to_string()),
                    resolution: Some("720x1280".to_string()),
                    width: Some(720),
                    height: Some(1280),
                    vcodec: Some("avc1".to_string()),
                    acodec: Some("mp4a".to_string()),
                    url: Some(url),
                    http_headers: headers.clone(),
                    ..Default::default()
                });
            }
        }
    }

    // Tambahkan trek suara asli (M4A atau MP3 sesuai mime_type aktual stream)
    let music_url = data
        .get("music")
        .and_then(Value::as_str)
        .and_then(resolve_tikwm_media_url)
        .or_else(|| {
            data.get("music_info")
                .and_then(|m| m.get("play"))
                .and_then(Value::as_str)
                .and_then(resolve_tikwm_media_url)
        })
        .or(if sd_is_audio { sd_url } else { None })
        .or(if hd_is_audio { hd_url } else { None });

    if let Some(url) = music_url {
        let low = url.to_ascii_lowercase();
        let (ext, acodec) = if low.contains("mime_type=audio_mp4") || low.contains(".m4a") {
            ("m4a", "mp4a")
        } else {
            ("mp3", "mp3")
        };
        formats.push(RawYtDlpFormat {
            format_id: "tikwm-music".to_string(),
            ext: Some(ext.to_string()),
            protocol: Some("https".to_string()),
            resolution: Some("audio only".to_string()),
            vcodec: Some("none".to_string()),
            acodec: Some(acodec.to_string()),
            abr: Some(128.0),
            tbr: Some(128.0),
            url: Some(url),
            http_headers: headers,
            ..Default::default()
        });
    }

    if formats.is_empty() {
        return None;
    }

    let has_video = formats
        .iter()
        .any(|f| f.vcodec.as_deref() != Some("none") && f.vcodec.as_deref() != Some("image"));
    let default_ext = if has_video {
        "mp4"
    } else if is_photo_slideshow {
        "jpg"
    } else {
        "mp3"
    };

    Some(RawYtDlpMetadata {
        id,
        title,
        webpage_url: Some(normalized_url.to_string()),
        original_url: Some(normalized_url.to_string()),
        uploader: author_unique.clone().or_else(|| author_nick.clone()),
        uploader_id: author_unique,
        creator: author_nick,
        duration,
        thumbnail,
        ext: Some(default_ext.to_string()),
        width: if has_video { Some(1080) } else { None },
        height: if has_video { Some(1920) } else { None },
        extractor: Some("TikTok".to_string()),
        extractor_key: Some("TikTok".to_string()),
        is_live: Some(false),
        formats,
        ..Default::default()
    })
}

fn extract_tiktok_numeric_id_from_url(url: &str) -> Option<String> {
    for marker in ["/video/", "/photo/", "/v/"] {
        if let Some(pos) = url.find(marker) {
            let rest = &url[pos + marker.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.len() >= 10 {
                return Some(digits);
            }
        }
    }
    None
}

fn fetch_tiktok_embed_tier3(
    agent: &ureq::Agent,
    parsed: &ParsedPlatformUrl,
    proxy_url: Option<&str>,
) -> Option<RawYtDlpMetadata> {
    let mut video_id = parsed
        .content_id
        .as_deref()
        .filter(|id| id.len() >= 10 && id.bytes().all(|b| b.is_ascii_digit()))
        .map(ToString::to_string)
        .or_else(|| extract_tiktok_numeric_id_from_url(&parsed.normalized_url));

    if video_id.is_none() {
        let resolved = resolve_redirect_url_fast(&parsed.normalized_url, proxy_url, 5, |u| {
            extract_tiktok_numeric_id_from_url(u).is_some()
        })?;
        video_id = extract_tiktok_numeric_id_from_url(&resolved);
    }

    let vid = video_id?;
    let embed_url = format!("https://www.tiktok.com/embed/v2/{vid}");
    let resp = agent
        .get(&embed_url)
        .header("User-Agent", BROWSER_USER_AGENT)
        .header("Referer", "https://www.tiktok.com/")
        .call()
        .ok()?;
    if resp.status().as_u16() != 200 {
        return None;
    }
    let cookie_header = collect_set_cookie_header(&resp);
    let html = read_body_limited(resp, MAX_SOCIAL_HTML_BYTES)?;

    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), BROWSER_USER_AGENT.to_string());
    headers.insert("Referer".to_string(), embed_url);
    if !cookie_header.is_empty() {
        headers.insert("Cookie".to_string(), cookie_header);
    }

    parse_tiktok_embed_html(&html, &vid, &parsed.normalized_url, headers)
}

/// Mem-parsing HTML halaman publik `tiktok.com/embed/v2/{id}` (`__FRONTITY_CONNECT_STATE__`)
/// sebagai cadangan ketiga bila halaman utama maupun TikWM sedang tidak tersedia.
pub fn parse_tiktok_embed_html(
    html: &str,
    video_id: &str,
    normalized_url: &str,
    stream_headers: HashMap<String, String>,
) -> Option<RawYtDlpMetadata> {
    let marker = "id=\"__FRONTITY_CONNECT_STATE__\"";
    let marker_pos = html.find(marker)?;
    let script_open_end = html[marker_pos..].find('>')? + marker_pos + 1;
    let script_close = html[script_open_end..].find("</script>")? + script_open_end;
    let raw_json = html[script_open_end..script_close].trim();

    let root: Value = serde_json::from_str(raw_json).ok()?;
    let video_data = root
        .get("source")?
        .get("data")?
        .as_object()?
        .values()
        .find_map(|entry| entry.get("videoData"))?;
    let item = video_data.get("itemInfos")?;
    let stream_url = item
        .get("video")
        .and_then(|v| v.get("urls"))
        .and_then(Value::as_array)
        .and_then(|urls| {
            urls.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .find(|u| u.starts_with("https://") || u.starts_with("http://"))
        })?;

    let w = item
        .get("video")
        .and_then(|v| v.get("videoMeta"))
        .and_then(|m| m.get("width"))
        .and_then(Value::as_u64)
        .map(|v| v as u32);
    let h = item
        .get("video")
        .and_then(|v| v.get("videoMeta"))
        .and_then(|m| m.get("height"))
        .and_then(Value::as_u64)
        .map(|v| v as u32);
    let duration = item
        .get("video")
        .and_then(|v| v.get("videoMeta"))
        .and_then(|m| m.get("duration"))
        .and_then(Value::as_f64);
    let title = item
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let author = video_data
        .get("authorInfos")
        .and_then(|a| a.get("uniqueId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let thumbnail = item
        .get("coversOrigin")
        .or_else(|| item.get("covers"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("http"))
        .map(ToString::to_string);

    let formats = vec![RawYtDlpFormat {
        format_id: "tiktok-embed".to_string(),
        ext: Some("mp4".to_string()),
        protocol: Some("https".to_string()),
        resolution: match (w, h) {
            (Some(ww), Some(hh)) if ww > 0 && hh > 0 => Some(format!("{ww}x{hh}")),
            _ => Some("720x1280".to_string()),
        },
        width: w.or(Some(720)),
        height: h.or(Some(1280)),
        vcodec: Some("avc1".to_string()),
        acodec: Some("mp4a".to_string()),
        url: Some(stream_url.to_string()),
        http_headers: stream_headers,
        ..Default::default()
    }];

    Some(RawYtDlpMetadata {
        id: video_id.to_string(),
        title,
        webpage_url: Some(normalized_url.to_string()),
        original_url: Some(normalized_url.to_string()),
        uploader: author.clone(),
        uploader_id: author,
        duration,
        thumbnail,
        ext: Some("mp4".to_string()),
        width: w.or(Some(720)),
        height: h.or(Some(1280)),
        extractor: Some("TikTok".to_string()),
        extractor_key: Some("TikTok".to_string()),
        is_live: Some(false),
        formats,
        ..Default::default()
    })
}

fn pick_tiktok_photo_url(url_list: &[Value]) -> Option<String> {
    let urls: Vec<&str> = url_list
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        .collect();
    urls.iter()
        .copied()
        .find(|u| {
            let low = u.to_ascii_lowercase();
            !low.contains(".heic") && !low.contains(".avif") && !low.contains("heic")
        })
        .or_else(|| urls.first().copied())
        .map(ToString::to_string)
}

/// Mem-parsing HTML halaman publik TikTok (`__UNIVERSAL_DATA_FOR_REHYDRATION__`) menjadi
/// `RawYtDlpMetadata` lengkap dengan semua kualitas video MP4 (`bitrateInfo`), suara TikTok
/// (`music.playUrl`), thumbnail, durasi, dan header cookie untuk unduhan paralel langsung.
pub fn parse_tiktok_html(
    html: &str,
    normalized_url: &str,
    stream_headers: HashMap<String, String>,
) -> Option<RawYtDlpMetadata> {
    parse_tiktok_html_internal(html, normalized_url, stream_headers, false)
}

/// Varian `parse_tiktok_html` yang juga mengekstrak seluruh slide foto `imagePost.images`
/// resolusi asli (dipakai di Android agar slideshow TikTok terbuka ~450 ms tanpa menunggu TikWM).
#[cfg_attr(not(any(test, target_os = "android")), allow(dead_code))]
pub fn parse_tiktok_html_with_photos(
    html: &str,
    normalized_url: &str,
    stream_headers: HashMap<String, String>,
) -> Option<RawYtDlpMetadata> {
    parse_tiktok_html_internal(html, normalized_url, stream_headers, true)
}

fn parse_tiktok_html_internal(
    html: &str,
    normalized_url: &str,
    stream_headers: HashMap<String, String>,
    allow_photo_slideshow: bool,
) -> Option<RawYtDlpMetadata> {
    let marker = "id=\"__UNIVERSAL_DATA_FOR_REHYDRATION__\"";
    let marker_pos = html.find(marker)?;
    let script_open_end = html[marker_pos..].find('>')? + marker_pos + 1;
    let script_close = html[script_open_end..].find("</script>")? + script_open_end;
    let raw_json = html[script_open_end..script_close].trim();

    let root: Value = serde_json::from_str(raw_json).ok()?;
    let scope = root.get("__DEFAULT_SCOPE__")?;
    let item = scope
        .get("webapp.video-detail")
        .or_else(|| scope.get("webapp.reflow.video.detail"))?
        .get("itemInfo")?
        .get("itemStruct")?;

    let id = item
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("tiktok")
        .to_string();

    let desc = item
        .get("desc")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let author_unique = item
        .get("author")
        .and_then(|a| a.get("uniqueId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let author_nick = item
        .get("author")
        .and_then(|a| a.get("nickname"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    // Ekstraksi kilat slideshow foto TikTok (`imagePost.images`) langsung dari HTML seluler!
    if let Some(images) = item
        .get("imagePost")
        .and_then(|p| p.get("images"))
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
    {
        if !allow_photo_slideshow {
            return None;
        }
        let mut photo_headers = HashMap::new();
        photo_headers.insert(
            "User-Agent".to_string(),
            stream_headers
                .get("User-Agent")
                .cloned()
                .unwrap_or_else(|| MOBILE_BROWSER_USER_AGENT.to_string()),
        );

        let mut slide_entries: Vec<(String, Option<u32>, Option<u32>)> =
            Vec::with_capacity(images.len());
        for img in images {
            let Some(url_list) = img
                .get("imageURL")
                .and_then(|u| u.get("urlList"))
                .and_then(Value::as_array)
            else {
                continue;
            };
            let Some(url) = pick_tiktok_photo_url(url_list) else {
                continue;
            };
            let w = img
                .get("imageWidth")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .map(|v| v as u32);
            let h = img
                .get("imageHeight")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .map(|v| v as u32);
            slide_entries.push((url, w, h));
        }

        if slide_entries.is_empty() {
            return None;
        }

        let total = slide_entries.len();
        let thumbnail = Some(slide_entries[0].0.clone());
        let mut formats = Vec::with_capacity(total + 1);
        for (idx, (img_url, w, h)) in slide_entries.into_iter().enumerate() {
            let note = if total > 1 {
                format!("Foto {}/{}", idx + 1, total)
            } else {
                "Foto asli".to_string()
            };
            formats.push(RawYtDlpFormat {
                format_id: format!("tiktok-photo-{}", idx + 1),
                ext: Some("jpg".to_string()),
                protocol: Some("https".to_string()),
                format_note: Some(note.clone()),
                resolution: Some(note),
                width: w,
                height: h,
                vcodec: Some("image".to_string()),
                acodec: Some("none".to_string()),
                url: Some(img_url),
                http_headers: photo_headers.clone(),
                ..Default::default()
            });
        }

        if let Some(music_url) = item
            .get("music")
            .and_then(|m| m.get("playUrl"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        {
            let low = music_url.to_ascii_lowercase();
            let (ext, acodec) = if low.contains("mime_type=audio_mp4") || low.contains(".m4a") {
                ("m4a", "mp4a")
            } else {
                ("mp3", "mp3")
            };
            formats.push(RawYtDlpFormat {
                format_id: "tiktok-music".to_string(),
                ext: Some(ext.to_string()),
                protocol: Some("https".to_string()),
                resolution: Some("audio only".to_string()),
                vcodec: Some("none".to_string()),
                acodec: Some(acodec.to_string()),
                abr: Some(128.0),
                tbr: Some(128.0),
                url: Some(music_url.to_string()),
                http_headers: stream_headers,
                ..Default::default()
            });
        }

        return Some(RawYtDlpMetadata {
            id,
            title: desc,
            webpage_url: Some(normalized_url.to_string()),
            original_url: Some(normalized_url.to_string()),
            uploader: author_unique.clone().or_else(|| author_nick.clone()),
            uploader_id: author_unique,
            creator: author_nick,
            duration: None,
            thumbnail,
            ext: Some("jpg".to_string()),
            width: None,
            height: None,
            extractor: Some("TikTok".to_string()),
            extractor_key: Some("TikTok".to_string()),
            is_live: Some(false),
            formats,
            ..Default::default()
        });
    }

    let video = item.get("video")?;

    let duration = video
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|d| d.is_finite() && *d >= 0.0);

    let thumbnail = video
        .get("originCover")
        .or_else(|| video.get("cover"))
        .or_else(|| video.get("dynamicCover"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.starts_with("http"))
        .map(ToString::to_string);

    let default_w = video.get("width").and_then(Value::as_u64).map(|v| v as u32);
    let default_h = video
        .get("height")
        .and_then(Value::as_u64)
        .map(|v| v as u32);

    let mut formats = Vec::new();

    if let Some(bitrates) = video.get("bitrateInfo").and_then(Value::as_array) {
        for (idx, br) in bitrates.iter().enumerate() {
            let Some(play_addr) = br.get("PlayAddr") else {
                continue;
            };
            let Some(stream_url) = play_addr
                .get("UrlList")
                .and_then(Value::as_array)
                .and_then(|list| {
                    list.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .find(|u| u.starts_with("https://") || u.starts_with("http://"))
                })
                .map(ToString::to_string)
            else {
                continue;
            };

            let w = play_addr
                .get("Width")
                .and_then(Value::as_u64)
                .map(|v| v as u32)
                .or(default_w);
            let h = play_addr
                .get("Height")
                .and_then(Value::as_u64)
                .map(|v| v as u32)
                .or(default_h);
            let filesize = play_addr
                .get("DataSize")
                .and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
                })
                .filter(|&b| b > 0);
            let bitrate_kbps = br
                .get("Bitrate")
                .and_then(Value::as_f64)
                .filter(|b| b.is_finite() && *b > 0.0)
                .map(|b| b / 1000.0);
            let fps = br.get("BitrateFPS").and_then(Value::as_f64);
            let gear = br
                .get("GearName")
                .and_then(Value::as_str)
                .unwrap_or("video");
            let codec_raw = br
                .get("CodecType")
                .and_then(Value::as_str)
                .unwrap_or("h264")
                .to_ascii_lowercase();
            let vcodec = if codec_raw.contains("265") || codec_raw.contains("hvc") {
                "hev1".to_string()
            } else {
                "avc1".to_string()
            };

            formats.push(RawYtDlpFormat {
                format_id: format!("{gear}-{idx}"),
                ext: Some("mp4".to_string()),
                protocol: Some("https".to_string()),
                format_note: Some(gear.to_string()),
                resolution: match (w, h) {
                    (Some(ww), Some(hh)) if ww > 0 && hh > 0 => Some(format!("{ww}x{hh}")),
                    _ => None,
                },
                width: w,
                height: h,
                fps,
                vcodec: Some(vcodec),
                acodec: Some("mp4a".to_string()),
                filesize,
                filesize_approx: None,
                tbr: bitrate_kbps,
                abr: None,
                vbr: bitrate_kbps,
                url: Some(stream_url),
                http_headers: stream_headers.clone(),
            });
        }
    }

    // Fallback ke `video.playAddr` bila `bitrateInfo` kosong
    if formats.is_empty() {
        if let Some(play_url) = video
            .get("playAddr")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        {
            formats.push(RawYtDlpFormat {
                format_id: "tiktok-play".to_string(),
                ext: Some("mp4".to_string()),
                protocol: Some("https".to_string()),
                resolution: match (default_w, default_h) {
                    (Some(ww), Some(hh)) if ww > 0 && hh > 0 => Some(format!("{ww}x{hh}")),
                    _ => None,
                },
                width: default_w,
                height: default_h,
                vcodec: Some("avc1".to_string()),
                acodec: Some("mp4a".to_string()),
                url: Some(play_url.to_string()),
                http_headers: stream_headers.clone(),
                ..Default::default()
            });
        }
    }

    if formats.is_empty() {
        return None;
    }

    // Tambahkan trek suara TikTok (`music.playUrl`) bila tersedia untuk ekstraksi audio kilat
    if let Some(music_url) = item
        .get("music")
        .and_then(|m| m.get("playUrl"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
    {
        formats.push(RawYtDlpFormat {
            format_id: "tiktok-music".to_string(),
            ext: Some("mp3".to_string()),
            protocol: Some("https".to_string()),
            resolution: Some("audio only".to_string()),
            vcodec: Some("none".to_string()),
            acodec: Some("mp3".to_string()),
            abr: Some(128.0),
            tbr: Some(128.0),
            url: Some(music_url.to_string()),
            http_headers: stream_headers,
            ..Default::default()
        });
    }

    Some(RawYtDlpMetadata {
        id,
        title: desc,
        webpage_url: Some(normalized_url.to_string()),
        original_url: Some(normalized_url.to_string()),
        uploader: author_unique.clone().or_else(|| author_nick.clone()),
        uploader_id: author_unique,
        creator: author_nick,
        duration,
        thumbnail,
        ext: Some("mp4".to_string()),
        width: default_w,
        height: default_h,
        extractor: Some("TikTok".to_string()),
        extractor_key: Some("TikTok".to_string()),
        is_live: Some(false),
        formats,
        ..Default::default()
    })
}

// ============================================================================
// 2. INSTAGRAM FAST EXTRACTOR (`xig_polaris_media` GraphQL + `/share/` Resolver)
// ============================================================================

/// Mendekode shortcode base-64 URL Instagram (`CGh4a0iASGS`) menjadi `media_id` numerik
/// secara deterministik dalam 0,0001 ms (algoritma standar Instagram base-64).
pub fn decode_instagram_shortcode_to_media_id(shortcode: &str) -> Option<String> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let trimmed = shortcode.trim();
    if trimmed.is_empty() || trimmed.len() > 21 {
        return None;
    }

    let mut value: u128 = 0;
    for byte in trimmed.bytes() {
        let pos = ALPHABET.iter().position(|&b| b == byte)? as u128;
        value = value.checked_mul(64)?.checked_add(pos)?;
    }

    if value == 0 {
        None
    } else {
        Some(value.to_string())
    }
}

fn extract_ig_lsd_from_html(html: &str) -> String {
    if let Some(pos) = html.find("\"LSD\",[],{\"token\":\"") {
        let start = pos + "\"LSD\",[],{\"token\":\"".len();
        if let Some(end) = html[start..].find('"') {
            let tok = &html[start..start + end];
            if !tok.is_empty() && tok.len() < 128 {
                return tok.to_string();
            }
        }
    }
    if let Some(tok) = extract_json_string_field(html, "lsd") {
        if !tok.is_empty() && tok.len() < 128 {
            return tok;
        }
    }
    "AVqbxe3J_YA".to_string()
}

fn fetch_fresh_ig_session(agent: &ureq::Agent) -> Option<IgAnonSession> {
    let resp = agent
        .get("https://www.instagram.com/")
        .header("User-Agent", BROWSER_USER_AGENT)
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("Accept-Language", "en-US,en;q=0.9")
        .call()
        .ok()?;

    if resp.status().as_u16() != 200 {
        return None;
    }

    let cookie_header = collect_set_cookie_header(&resp);
    let mut csrf_token = String::new();
    for pair in cookie_header.split(';') {
        if let Some(val) = pair.trim().strip_prefix("csrftoken=") {
            csrf_token = val.trim().to_string();
            break;
        }
    }
    if csrf_token.is_empty() {
        return None;
    }

    let html = read_body_limited(resp, 2 * 1024 * 1024)?;
    let lsd_token = extract_ig_lsd_from_html(&html);

    Some(IgAnonSession {
        csrf_token,
        lsd_token,
        cookie_header,
        fetched_at: Instant::now(),
    })
}

fn get_or_fetch_ig_session(
    agent: &ureq::Agent,
    use_global_cache: bool,
    force_refresh: bool,
) -> Option<IgAnonSession> {
    if use_global_cache && !force_refresh {
        if let Ok(guard) = ig_session_cache().read() {
            if let Some(ref sess) = *guard {
                if sess.fetched_at.elapsed() < SESSION_CACHE_TTL {
                    return Some(sess.clone());
                }
            }
        }
    }

    let fresh = fetch_fresh_ig_session(agent)?;
    if use_global_cache {
        if let Ok(mut guard) = ig_session_cache().write() {
            *guard = Some(fresh.clone());
        }
    }
    Some(fresh)
}

fn call_ig_polaris_graphql(
    agent: &ureq::Agent,
    session: &IgAnonSession,
    media_id: &str,
    shortcode: &str,
    normalized_url: &str,
) -> Option<RawYtDlpMetadata> {
    let vars_json = format!("{{\"media_id\":\"{media_id}\"}}");
    let body = format!(
        "variables={}&doc_id={}&server_timestamps=true&lsd={}",
        percent_encode_component(&vars_json),
        IG_POLARIS_MEDIA_DOC_ID,
        percent_encode_component(&session.lsd_token)
    );

    let mut req = agent
        .post("https://www.instagram.com/api/graphql")
        .header("User-Agent", BROWSER_USER_AGENT)
        .header("Accept", "*/*")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("X-IG-App-ID", IG_WEB_APP_ID)
        .header("X-CSRFToken", &session.csrf_token)
        .header("X-FB-LSD", &session.lsd_token)
        .header("X-ASBD-ID", "129477")
        .header("Sec-Fetch-Site", "same-origin")
        .header("Sec-Fetch-Mode", "cors")
        .header("Origin", "https://www.instagram.com")
        .header("Referer", normalized_url);

    if !session.cookie_header.is_empty() {
        req = req.header("Cookie", &session.cookie_header);
    }

    let resp = req.send(body.as_bytes()).ok()?;
    if resp.status().as_u16() != 200 {
        return None;
    }

    let text = read_body_limited(resp, MAX_SOCIAL_HTML_BYTES)?;
    parse_instagram_polaris_json(&text, shortcode, normalized_url)
}

fn fetch_instagram_fast_blocking(
    agent: &ureq::Agent,
    parsed: &ParsedPlatformUrl,
    proxy_url: Option<&str>,
    use_global_cache: bool,
) -> Option<RawYtDlpMetadata> {
    // Jika tautan berupa short/share link (`/share/H_xL5NMa...` atau `instagr.am/...`),
    // ikuti header `Location` redirect secara instan tanpa mengunduh bodi HTML penuh!
    let (shortcode, effective_url) = if parsed.is_short_link {
        let resolved = resolve_redirect_url_fast(&parsed.normalized_url, proxy_url, 4, |u| {
            parse_instagram_url(u).is_some_and(|p| !p.is_short_link && p.content_id.is_some())
        })?;
        let resolved_parsed = parse_instagram_url(&resolved)?;
        (resolved_parsed.content_id?, resolved_parsed.normalized_url)
    } else {
        (parsed.content_id.clone()?, parsed.normalized_url.clone())
    };

    let media_id = decode_instagram_shortcode_to_media_id(&shortcode)?;
    let session = get_or_fetch_ig_session(agent, use_global_cache, false)?;
    if let Some(meta) =
        call_ig_polaris_graphql(agent, &session, &media_id, &shortcode, &effective_url)
    {
        return Some(meta);
    }

    // Jika token sesi anonim kedaluwarsa, segarkan 1 kali lalu coba ulang
    if use_global_cache {
        if let Some(refreshed) = get_or_fetch_ig_session(agent, true, true) {
            return call_ig_polaris_graphql(
                agent,
                &refreshed,
                &media_id,
                &shortcode,
                &effective_url,
            );
        }
    }

    None
}

fn extract_ig_video_formats(
    node: &Value,
    default_w: Option<u32>,
    default_h: Option<u32>,
    headers: &HashMap<String, String>,
) -> Vec<RawYtDlpFormat> {
    let mut formats = Vec::new();
    let mut seen_urls = Vec::new();

    if let Some(versions) = node.get("video_versions").and_then(Value::as_array) {
        for (idx, ver) in versions.iter().enumerate() {
            let Some(url) = ver
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|u| is_allowed_meta_cdn_video_url(u))
            else {
                continue;
            };
            if seen_urls.iter().any(|u: &String| u == url) {
                continue;
            }
            seen_urls.push(url.to_string());

            let w = ver
                .get("width")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .map(|v| v as u32)
                .or(default_w);
            let h = ver
                .get("height")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .map(|v| v as u32)
                .or(default_h);
            let vtype = ver
                .get("type")
                .and_then(Value::as_u64)
                .map(|t| t.to_string())
                .unwrap_or_else(|| idx.to_string());

            formats.push(RawYtDlpFormat {
                format_id: format!("ig-{vtype}-{idx}"),
                ext: Some("mp4".to_string()),
                protocol: Some("https".to_string()),
                resolution: match (w, h) {
                    (Some(ww), Some(hh)) if ww > 0 && hh > 0 => Some(format!("{ww}x{hh}")),
                    _ => None,
                },
                width: w,
                height: h,
                vcodec: Some("avc1".to_string()),
                acodec: Some("mp4a".to_string()),
                url: Some(url.to_string()),
                http_headers: headers.clone(),
                ..Default::default()
            });
        }
    }
    formats
}

fn extract_ig_thumbnail(node: &Value) -> Option<String> {
    node.get("display_uri")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| u.starts_with("http"))
        .map(ToString::to_string)
        .or_else(|| {
            node.get("image_versions2")
                .and_then(|iv| iv.get("candidates"))
                .and_then(Value::as_array)
                .and_then(|cands| {
                    cands
                        .iter()
                        .filter_map(|c| {
                            let url = c.get("url").and_then(Value::as_str)?.trim();
                            if !url.starts_with("http") {
                                return None;
                            }
                            let area = c.get("width").and_then(Value::as_u64).unwrap_or(0)
                                * c.get("height").and_then(Value::as_u64).unwrap_or(0);
                            Some((area, url.to_string()))
                        })
                        .max_by_key(|(area, _)| *area)
                        .map(|(_, url)| url)
                })
        })
}

/// Mem-parsing respons JSON `data.xig_polaris_media` dari GraphQL publik Instagram menjadi
/// `RawYtDlpMetadata` (mendukung video tunggal, Reels, serta Carousel multi-video).
pub fn parse_instagram_polaris_json(
    json: &str,
    shortcode: &str,
    normalized_url: &str,
) -> Option<RawYtDlpMetadata> {
    let root: Value = serde_json::from_str(json).ok()?;
    let polaris = root.get("data")?.get("xig_polaris_media")?;
    let media = polaris.get("if_not_gated_logged_out").unwrap_or(polaris);

    if media.is_null() {
        return None;
    }

    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), BROWSER_USER_AGENT.to_string());

    let code = media
        .get("code")
        .or_else(|| polaris.get("code"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(shortcode)
        .to_string();

    let username = media
        .get("user")
        .and_then(|u| u.get("username"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let full_name = media
        .get("user")
        .and_then(|u| u.get("full_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let caption = media
        .get("caption")
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.lines().next().unwrap_or(s).trim().to_string())
        .filter(|s| !s.is_empty());

    let title = caption.or_else(|| {
        username
            .as_deref()
            .map(|u| format!("Video oleh @{u}"))
            .or_else(|| Some(format!("Postingan Instagram {code}")))
    });

    let parent_thumb = extract_ig_thumbnail(media);
    let default_w = media
        .get("original_width")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .map(|v| v as u32);
    let default_h = media
        .get("original_height")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .map(|v| v as u32);
    let duration = media
        .get("video_duration")
        .and_then(Value::as_f64)
        .filter(|d| d.is_finite() && *d > 0.0);

    // 1. Cek postingan Carousel multi-media (`carousel_media`)
    if let Some(carousel) = media.get("carousel_media").and_then(Value::as_array) {
        let mut entries = Vec::new();
        for (idx, item) in carousel.iter().enumerate() {
            let iw = item
                .get("original_width")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .map(|v| v as u32);
            let ih = item
                .get("original_height")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .map(|v| v as u32);
            let item_formats = extract_ig_video_formats(item, iw, ih, &headers);
            if item_formats.is_empty() {
                continue;
            }
            let item_id = item
                .get("pk")
                .and_then(|v| {
                    v.as_str()
                        .map(ToString::to_string)
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                })
                .unwrap_or_else(|| format!("{code}-{}", idx + 1));

            entries.push(Some(RawYtDlpMetadata {
                id: item_id,
                title: title.clone(),
                webpage_url: Some(normalized_url.to_string()),
                original_url: Some(normalized_url.to_string()),
                uploader: username.clone().or_else(|| full_name.clone()),
                uploader_id: username.clone(),
                duration: item
                    .get("video_duration")
                    .and_then(Value::as_f64)
                    .filter(|d| d.is_finite() && *d > 0.0),
                thumbnail: extract_ig_thumbnail(item).or_else(|| parent_thumb.clone()),
                ext: Some("mp4".to_string()),
                width: iw,
                height: ih,
                playlist_index: Some(idx + 1),
                extractor: Some("Instagram".to_string()),
                extractor_key: Some("Instagram".to_string()),
                formats: item_formats,
                ..Default::default()
            }));
        }

        if entries.len() > 1 {
            return Some(RawYtDlpMetadata {
                id: code,
                title,
                webpage_url: Some(normalized_url.to_string()),
                original_url: Some(normalized_url.to_string()),
                uploader: username.clone().or_else(|| full_name.clone()),
                uploader_id: username,
                thumbnail: parent_thumb,
                extractor: Some("Instagram".to_string()),
                extractor_key: Some("Instagram".to_string()),
                entry_type: Some("playlist".to_string()),
                entries,
                ..Default::default()
            });
        } else if entries.len() == 1 {
            return entries.into_iter().next().flatten();
        }
    }

    // 2. Postingan video / Reels tunggal
    let formats = extract_ig_video_formats(media, default_w, default_h, &headers);
    if formats.is_empty() {
        return None;
    }

    Some(RawYtDlpMetadata {
        id: code,
        title,
        webpage_url: Some(normalized_url.to_string()),
        original_url: Some(normalized_url.to_string()),
        uploader: username.clone().or_else(|| full_name.clone()),
        uploader_id: username,
        creator: full_name,
        duration,
        thumbnail: parent_thumb,
        ext: Some("mp4".to_string()),
        width: default_w,
        height: default_h,
        extractor: Some("Instagram".to_string()),
        extractor_key: Some("Instagram".to_string()),
        is_live: Some(false),
        formats,
        ..Default::default()
    })
}

// ============================================================================
// 3. X / TWITTER FAST EXTRACTOR (Guest Token + TweetResultByRestId GraphQL)
// ============================================================================

fn fetch_fresh_x_guest_token(agent: &ureq::Agent) -> Option<XGuestSession> {
    let resp = agent
        .post(X_GUEST_ACTIVATE_URL)
        .header("Authorization", X_PUBLIC_BEARER)
        .header("User-Agent", BROWSER_USER_AGENT)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(&[][..])
        .ok()?;

    if resp.status().as_u16() != 200 {
        return None;
    }
    let body = read_body_limited(resp, 64 * 1024)?;
    let parsed: Value = serde_json::from_str(&body).ok()?;
    let guest_token = parsed
        .get("guest_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();

    Some(XGuestSession {
        guest_token,
        fetched_at: Instant::now(),
    })
}

fn get_or_fetch_x_guest_token(
    agent: &ureq::Agent,
    use_global_cache: bool,
    force_refresh: bool,
) -> Option<XGuestSession> {
    if use_global_cache && !force_refresh {
        if let Ok(guard) = x_guest_cache().read() {
            if let Some(ref sess) = *guard {
                if sess.fetched_at.elapsed() < SESSION_CACHE_TTL {
                    return Some(sess.clone());
                }
            }
        }
    }

    let fresh = fetch_fresh_x_guest_token(agent)?;
    if use_global_cache {
        if let Ok(mut guard) = x_guest_cache().write() {
            *guard = Some(fresh.clone());
        }
    }
    Some(fresh)
}

fn call_x_tweet_graphql(
    agent: &ureq::Agent,
    guest_token: &str,
    tweet_id: &str,
    normalized_url: &str,
) -> Option<RawYtDlpMetadata> {
    let vars = format!(
        "{{\"tweetId\":\"{tweet_id}\",\"withCommunity\":false,\"includePromotedContent\":false,\"withVoice\":false}}"
    );
    let url = format!(
        "{X_TWEET_GQL_ENDPOINT}?variables={}&features={}&fieldToggles={}",
        percent_encode_component(&vars),
        percent_encode_component(X_TWEET_GQL_FEATURES),
        percent_encode_component(X_TWEET_GQL_TOGGLES)
    );

    let resp = agent
        .get(&url)
        .header("Authorization", X_PUBLIC_BEARER)
        .header("X-Guest-Token", guest_token)
        .header("User-Agent", BROWSER_USER_AGENT)
        .call()
        .ok()?;

    if resp.status().as_u16() != 200 {
        return None;
    }

    let body = read_body_limited(resp, 2 * 1024 * 1024)?;
    parse_x_tweet_graphql_json(&body, tweet_id, normalized_url)
}

fn fetch_x_fast_blocking(
    agent: &ureq::Agent,
    parsed: &ParsedPlatformUrl,
    use_global_cache: bool,
) -> Option<RawYtDlpMetadata> {
    let tweet_id = parsed.content_id.as_deref()?;
    let sess = get_or_fetch_x_guest_token(agent, use_global_cache, false)?;
    if let Some(meta) =
        call_x_tweet_graphql(agent, &sess.guest_token, tweet_id, &parsed.normalized_url)
    {
        return Some(meta);
    }

    if use_global_cache {
        if let Some(refreshed) = get_or_fetch_x_guest_token(agent, true, true) {
            return call_x_tweet_graphql(
                agent,
                &refreshed.guest_token,
                tweet_id,
                &parsed.normalized_url,
            );
        }
    }
    None
}

/// Mengekstrak dimensi `(width, height)` dari segmen URL `video.twimg.com/.../1920x1080/...`.
fn extract_dimensions_from_url(url: &str) -> Option<(u32, u32)> {
    for seg in url.split('/') {
        let clean = seg.split('?').next().unwrap_or(seg);
        if let Some((w_str, h_str)) = clean.split_once('x') {
            if !w_str.is_empty()
                && !h_str.is_empty()
                && w_str.bytes().all(|b| b.is_ascii_digit())
                && h_str.bytes().all(|b| b.is_ascii_digit())
            {
                if let (Ok(w), Ok(h)) = (w_str.parse::<u32>(), h_str.parse::<u32>()) {
                    if (64..=8192).contains(&w) && (64..=8192).contains(&h) {
                        return Some((w, h));
                    }
                }
            }
        }
    }
    None
}

/// Mem-parsing respons GraphQL `TweetResultByRestId` dari X/Twitter menjadi `RawYtDlpMetadata`
/// lengkap dengan semua varian MP4 (`video.twimg.com`), dimensi, bitrate, durasi, dan thumbnail.
pub fn parse_x_tweet_graphql_json(
    json: &str,
    tweet_id: &str,
    normalized_url: &str,
) -> Option<RawYtDlpMetadata> {
    let root: Value = serde_json::from_str(json).ok()?;
    let raw_result = root.get("data")?.get("tweetResult")?.get("result")?;
    let tweet = raw_result.get("tweet").unwrap_or(raw_result);
    let legacy = tweet.get("legacy")?;

    let user_legacy = tweet
        .get("core")
        .and_then(|c| c.get("user_results"))
        .and_then(|u| u.get("result"))
        .and_then(|r| r.get("legacy"));

    let screen_name = user_legacy
        .and_then(|u| u.get("screen_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let display_name = user_legacy
        .and_then(|u| u.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let full_text = legacy
        .get("full_text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            // Hapus tautan t.co di akhir teks agar judul lebih bersih
            let cleaned: Vec<&str> = s
                .split_whitespace()
                .filter(|tok| !tok.starts_with("https://t.co/"))
                .collect();
            let joined = cleaned.join(" ");
            if joined.is_empty() {
                s.to_string()
            } else {
                joined
            }
        });

    let media_arr = legacy
        .get("extended_entities")
        .or_else(|| legacy.get("entities"))
        .and_then(|e| e.get("media"))
        .and_then(Value::as_array)?;

    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), BROWSER_USER_AGENT.to_string());

    let mut formats = Vec::new();
    let mut best_thumb: Option<String> = None;
    let mut best_duration: Option<f64> = None;

    for (m_idx, media_item) in media_arr.iter().enumerate() {
        let media_type = media_item.get("type").and_then(Value::as_str).unwrap_or("");
        if media_type != "video" && media_type != "animated_gif" {
            continue;
        }
        let is_gif = media_type == "animated_gif";
        if best_thumb.is_none() {
            best_thumb = media_item
                .get("media_url_https")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|u| u.starts_with("http"))
                .map(ToString::to_string);
        }

        let Some(video_info) = media_item.get("video_info") else {
            continue;
        };
        if best_duration.is_none() {
            best_duration = video_info
                .get("duration_millis")
                .and_then(Value::as_f64)
                .filter(|ms| ms.is_finite() && *ms > 0.0)
                .map(|ms| ms / 1000.0);
        }

        let orig_w = media_item
            .get("original_info")
            .and_then(|o| o.get("width"))
            .and_then(Value::as_u64)
            .map(|v| v as u32);
        let orig_h = media_item
            .get("original_info")
            .and_then(|o| o.get("height"))
            .and_then(Value::as_u64)
            .map(|v| v as u32);

        if let Some(variants) = video_info.get("variants").and_then(Value::as_array) {
            for (v_idx, var) in variants.iter().enumerate() {
                let ctype = var
                    .get("content_type")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !ctype.eq_ignore_ascii_case("video/mp4") {
                    continue;
                }
                let Some(url) = var
                    .get("url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
                else {
                    continue;
                };

                let (w, h) = extract_dimensions_from_url(url)
                    .map(|(ww, hh)| (Some(ww), Some(hh)))
                    .unwrap_or((orig_w, orig_h));

                let bitrate_kbps = var
                    .get("bitrate")
                    .and_then(Value::as_f64)
                    .filter(|b| b.is_finite() && *b > 0.0)
                    .map(|b| b / 1000.0);

                formats.push(RawYtDlpFormat {
                    format_id: format!("http-{m_idx}-{v_idx}"),
                    ext: Some("mp4".to_string()),
                    protocol: Some("https".to_string()),
                    resolution: match (w, h) {
                        (Some(ww), Some(hh)) if ww > 0 && hh > 0 => Some(format!("{ww}x{hh}")),
                        _ => None,
                    },
                    width: w,
                    height: h,
                    vcodec: Some("avc1".to_string()),
                    acodec: Some(if is_gif {
                        "none".to_string()
                    } else {
                        "mp4a".to_string()
                    }),
                    tbr: bitrate_kbps,
                    vbr: bitrate_kbps,
                    url: Some(url.to_string()),
                    http_headers: headers.clone(),
                    ..Default::default()
                });
            }
        }
        // Fokus pada video utama pertama agar format tidak tercampur lintas media
        if !formats.is_empty() {
            break;
        }
    }

    if formats.is_empty() {
        return None;
    }

    let id = legacy
        .get("id_str")
        .and_then(Value::as_str)
        .unwrap_or(tweet_id)
        .to_string();

    Some(RawYtDlpMetadata {
        id,
        title: full_text.or_else(|| {
            screen_name
                .as_deref()
                .map(|u| format!("Video X @{u}"))
                .or_else(|| Some("Video Publik X".to_string()))
        }),
        webpage_url: Some(normalized_url.to_string()),
        original_url: Some(normalized_url.to_string()),
        uploader: display_name.clone().or_else(|| screen_name.clone()),
        uploader_id: screen_name,
        creator: display_name,
        duration: best_duration,
        thumbnail: best_thumb,
        ext: Some("mp4".to_string()),
        extractor: Some("twitter".to_string()),
        extractor_key: Some("Twitter".to_string()),
        is_live: Some(false),
        formats,
        ..Default::default()
    })
}

// ============================================================================
// 4. FACEBOOK FAST EXTRACTOR (HTML Publik `browser_native_hd_url` / `sd_url`)
// ============================================================================

fn fetch_facebook_fast_blocking(
    agent: &ureq::Agent,
    parsed: &ParsedPlatformUrl,
) -> Option<RawYtDlpMetadata> {
    let resp = agent
        .get(&parsed.normalized_url)
        .header("User-Agent", BROWSER_USER_AGENT)
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("Accept-Language", "en-US,en;q=0.9")
        .header("Sec-Fetch-Mode", "navigate")
        .call()
        .ok()?;

    if resp.status().as_u16() != 200 {
        return None;
    }

    let html = read_body_limited(resp, MAX_SOCIAL_HTML_BYTES)?;
    let fallback_id = parsed.content_id.as_deref().unwrap_or("facebook");
    parse_facebook_html(&html, fallback_id, &parsed.normalized_url)
}

/// Mem-parsing HTML halaman video/reel publik Facebook menjadi `RawYtDlpMetadata`
/// berisi stream HD & SD MP4 langsung dari CDN publik Meta (`fbcdn.net` / `fbsbx.com`).
pub fn parse_facebook_html(
    html: &str,
    fallback_id: &str,
    normalized_url: &str,
) -> Option<RawYtDlpMetadata> {
    let hd_url = extract_json_string_field(html, "browser_native_hd_url")
        .or_else(|| extract_json_string_field(html, "playable_url_quality_hd"))
        .filter(|u| is_allowed_meta_cdn_video_url(u));

    let sd_url = extract_json_string_field(html, "browser_native_sd_url")
        .or_else(|| extract_json_string_field(html, "playable_url"))
        .filter(|u| is_allowed_meta_cdn_video_url(u));

    if hd_url.is_none() && sd_url.is_none() {
        return None;
    }

    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), BROWSER_USER_AGENT.to_string());

    let mut formats = Vec::new();
    if let Some(hd) = hd_url {
        formats.push(RawYtDlpFormat {
            format_id: "hd".to_string(),
            ext: Some("mp4".to_string()),
            protocol: Some("https".to_string()),
            format_note: Some("HD".to_string()),
            resolution: Some("1280x720".to_string()),
            width: Some(1280),
            height: Some(720),
            vcodec: Some("avc1".to_string()),
            acodec: Some("mp4a".to_string()),
            url: Some(hd),
            http_headers: headers.clone(),
            ..Default::default()
        });
    }
    if let Some(sd) = sd_url {
        let duplicate = formats
            .iter()
            .any(|f| f.url.as_deref() == Some(sd.as_str()));
        if !duplicate {
            formats.push(RawYtDlpFormat {
                format_id: "sd".to_string(),
                ext: Some("mp4".to_string()),
                protocol: Some("https".to_string()),
                format_note: Some("SD".to_string()),
                resolution: Some("640x360".to_string()),
                width: Some(640),
                height: Some(360),
                vcodec: Some("avc1".to_string()),
                acodec: Some("mp4a".to_string()),
                url: Some(sd),
                http_headers: headers,
                ..Default::default()
            });
        }
    }

    let raw_title = extract_meta_content(html, "og:title")
        .or_else(|| extract_meta_content(html, "twitter:title"))
        .map(|t| {
            t.trim_end_matches(" | Facebook")
                .trim_end_matches(" - Facebook")
                .trim()
                .to_string()
        })
        .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("facebook"));

    let thumbnail = extract_meta_content(html, "og:image")
        .or_else(|| extract_json_string_field(html, "preferred_thumbnail"))
        .filter(|u| u.starts_with("http"));

    let duration = extract_json_u64_field(html, "playable_duration_in_ms")
        .filter(|&ms| ms > 0)
        .map(|ms| (ms as f64) / 1000.0);

    Some(RawYtDlpMetadata {
        id: fallback_id.to_string(),
        title: raw_title.or_else(|| Some("Video Publik Facebook".to_string())),
        webpage_url: Some(normalized_url.to_string()),
        original_url: Some(normalized_url.to_string()),
        duration,
        thumbnail,
        ext: Some("mp4".to_string()),
        extractor: Some("facebook".to_string()),
        extractor_key: Some("Facebook".to_string()),
        is_live: Some(false),
        formats,
        ..Default::default()
    })
}

// ============================================================================
// 5. PINTEREST FAST EXTRACTOR (Public `PinResource/get/` JSON API)
// ============================================================================

fn fetch_pinterest_fast_blocking(
    agent: &ureq::Agent,
    parsed: &ParsedPlatformUrl,
    proxy_url: Option<&str>,
) -> Option<RawYtDlpMetadata> {
    let (pin_id, effective_url) = if parsed.is_short_link || parsed.content_id.is_none() {
        let resolved = resolve_redirect_url_fast(&parsed.normalized_url, proxy_url, 4, |u| {
            parse_pinterest_url(u).is_some_and(|p| !p.is_short_link && p.content_id.is_some())
        })?;
        let resolved_parsed = parse_pinterest_url(&resolved)?;
        (resolved_parsed.content_id?, resolved_parsed.normalized_url)
    } else {
        (parsed.content_id.clone()?, parsed.normalized_url.clone())
    };

    if !pin_id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }

    let data_json = format!(
        "{{\"options\":{{\"field_set_key\":\"unauth_react_main_pin\",\"id\":\"{pin_id}\"}}}}"
    );
    let api_url = format!(
        "https://www.pinterest.com/resource/PinResource/get/?data={}",
        percent_encode_component(&data_json)
    );

    let resp = agent
        .get(&api_url)
        .header("User-Agent", BROWSER_USER_AGENT)
        .header("X-Pinterest-Pws-Handler", "www/[username].js")
        .header("Accept", "application/json, text/javascript, */*; q=0.01")
        .call()
        .ok()?;

    if resp.status().as_u16() != 200 {
        return None;
    }

    let body = read_body_limited(resp, 2 * 1024 * 1024)?;
    parse_pinterest_pin_json(&body, &pin_id, &effective_url)
}

fn collect_pinterest_video_list(
    video_list: &serde_json::Map<String, Value>,
    headers: &HashMap<String, String>,
    formats: &mut Vec<RawYtDlpFormat>,
    best_duration: &mut Option<f64>,
    best_thumb: &mut Option<String>,
) {
    for (key, entry) in video_list {
        let Some(url) = entry
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        else {
            continue;
        };

        // Hanya ambil stream MP4 langsung (bukan manifest HLS `.m3u8`) agar unduhan paralel instan
        if url.contains(".m3u8") {
            continue;
        }

        if best_thumb.is_none() {
            *best_thumb = entry
                .get("thumbnail")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|u| u.starts_with("http"))
                .map(ToString::to_string);
        }
        if best_duration.is_none() {
            *best_duration = entry
                .get("duration")
                .and_then(Value::as_f64)
                .filter(|ms| ms.is_finite() && *ms > 0.0)
                .map(|ms| if ms > 1000.0 { ms / 1000.0 } else { ms });
        }

        let w = entry
            .get("width")
            .and_then(Value::as_u64)
            .filter(|&v| v > 0)
            .map(|v| v as u32);
        let h = entry
            .get("height")
            .and_then(Value::as_u64)
            .filter(|&v| v > 0)
            .map(|v| v as u32);

        formats.push(RawYtDlpFormat {
            format_id: key.clone(),
            ext: Some("mp4".to_string()),
            protocol: Some("https".to_string()),
            format_note: Some(key.clone()),
            resolution: match (w, h) {
                (Some(ww), Some(hh)) if ww > 0 && hh > 0 => Some(format!("{ww}x{hh}")),
                _ => None,
            },
            width: w,
            height: h,
            vcodec: Some("avc1".to_string()),
            acodec: Some("mp4a".to_string()),
            url: Some(url.to_string()),
            http_headers: headers.clone(),
            ..Default::default()
        });
    }
}

/// Mem-parsing respons JSON `PinResource/get/` publik Pinterest menjadi `RawYtDlpMetadata`
/// berisi stream video MP4 langsung (`v1.pinimg.com`), judul, kreator, dan thumbnail.
pub fn parse_pinterest_pin_json(
    json: &str,
    pin_id: &str,
    normalized_url: &str,
) -> Option<RawYtDlpMetadata> {
    let root: Value = serde_json::from_str(json).ok()?;
    let data = root.get("resource_response")?.get("data")?;

    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), BROWSER_USER_AGENT.to_string());

    let mut formats = Vec::new();
    let mut best_duration: Option<f64> = None;
    let mut best_thumb: Option<String> = data
        .get("images")
        .and_then(|imgs| imgs.get("orig").or_else(|| imgs.get("736x")))
        .and_then(|img| img.get("url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| u.starts_with("http"))
        .map(ToString::to_string);

    if let Some(vl) = data
        .get("videos")
        .and_then(|v| v.get("video_list"))
        .and_then(Value::as_object)
    {
        collect_pinterest_video_list(
            vl,
            &headers,
            &mut formats,
            &mut best_duration,
            &mut best_thumb,
        );
    }

    if formats.is_empty() {
        if let Some(pages) = data
            .get("story_pin_data")
            .and_then(|s| s.get("pages"))
            .and_then(Value::as_array)
        {
            for page in pages {
                if let Some(blocks) = page.get("blocks").and_then(Value::as_array) {
                    for block in blocks {
                        if let Some(vl) = block
                            .get("video")
                            .and_then(|v| v.get("video_list"))
                            .and_then(Value::as_object)
                        {
                            collect_pinterest_video_list(
                                vl,
                                &headers,
                                &mut formats,
                                &mut best_duration,
                                &mut best_thumb,
                            );
                        }
                    }
                }
            }
        }
    }

    if formats.is_empty() {
        return None;
    }

    let title = data
        .get("title")
        .or_else(|| data.get("grid_title"))
        .or_else(|| data.get("description"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| Some(format!("Pin Video Pinterest {pin_id}")));

    let uploader = data
        .get("pinner")
        .and_then(|p| p.get("full_name").or_else(|| p.get("username")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let uploader_id = data
        .get("pinner")
        .and_then(|p| p.get("username"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    Some(RawYtDlpMetadata {
        id: data
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(pin_id)
            .to_string(),
        title,
        webpage_url: Some(normalized_url.to_string()),
        original_url: Some(normalized_url.to_string()),
        uploader,
        uploader_id,
        duration: best_duration,
        thumbnail: best_thumb,
        ext: Some("mp4".to_string()),
        extractor: Some("Pinterest".to_string()),
        extractor_key: Some("Pinterest".to_string()),
        is_live: Some(false),
        formats,
        ..Default::default()
    })
}

// ============================================================================
// 6. THREADS FAST EXTRACTOR (HTML Publik `og:video` / `video_versions`)
// ============================================================================

fn fetch_threads_fast_blocking(
    agent: &ureq::Agent,
    parsed: &ParsedPlatformUrl,
) -> Option<RawYtDlpMetadata> {
    let resp = agent
        .get(&parsed.normalized_url)
        .header("User-Agent", BROWSER_USER_AGENT)
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("Accept-Language", "en-US,en;q=0.9")
        .call()
        .ok()?;

    if resp.status().as_u16() != 200 {
        return None;
    }

    let html = read_body_limited(resp, MAX_SOCIAL_HTML_BYTES)?;
    let (meta, _) = parse_public_threads_html(&html, &parsed.normalized_url)?;
    Some(meta)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::engine::formats::{build_structured_quality_catalog, normalize_media_info};
    use crate::core::platform::detect_platform_url;

    #[test]
    fn decodes_instagram_shortcodes_accurately_to_numeric_media_ids() {
        assert_eq!(
            decode_instagram_shortcode_to_media_id("CGh4a0iASGS").as_deref(),
            Some("2423466208218128786")
        );
        assert!(decode_instagram_shortcode_to_media_id("").is_none());
        assert!(decode_instagram_shortcode_to_media_id("bad!code").is_none());
    }

    #[test]
    fn parses_tiktok_universal_rehydration_html_with_bitrates_and_music() {
        let html = r#"<!doctype html><html><body><script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json">{
            "__DEFAULT_SCOPE__": {
                "webapp.video-detail": {
                    "itemInfo": {
                        "itemStruct": {
                            "id": "7106594312292453675",
                            "desc": "Kucing lucu melompat #fyp",
                            "author": { "uniqueId": "kreator_id", "nickname": "Kreator ID" },
                            "video": {
                                "duration": 18,
                                "width": 576,
                                "height": 1024,
                                "originCover": "https://p16-sign.tiktokcdn.com/cover.jpg",
                                "bitrateInfo": [
                                    {
                                        "GearName": "normal_1080_0",
                                        "Bitrate": 1800000,
                                        "BitrateFPS": 30,
                                        "CodecType": "h264",
                                        "PlayAddr": {
                                            "Width": 1080,
                                            "Height": 1920,
                                            "DataSize": "4120000",
                                            "UrlList": ["https://v16-webapp-prime.tiktok.com/video/1080.mp4"]
                                        }
                                    },
                                    {
                                        "GearName": "normal_720_0",
                                        "Bitrate": 950000,
                                        "BitrateFPS": 30,
                                        "CodecType": "h264",
                                        "PlayAddr": {
                                            "Width": 720,
                                            "Height": 1280,
                                            "DataSize": "2100000",
                                            "UrlList": ["https://v16-webapp-prime.tiktok.com/video/720.mp4"]
                                        }
                                    }
                                ]
                            },
                            "music": {
                                "playUrl": "https://sf16-ies-music.tiktokcdn.com/sound.mp3"
                            }
                        }
                    }
                }
            }
        }</script></body></html>"#;

        let parsed_url =
            detect_platform_url("https://www.tiktok.com/@kreator_id/video/7106594312292453675")
                .unwrap();
        let mut headers = HashMap::new();
        headers.insert("Cookie".to_string(), "tt_chain_token=abc".to_string());
        let raw = parse_tiktok_html(html, &parsed_url.normalized_url, headers)
            .expect("valid TikTok HTML must parse");
        let media = normalize_media_info(&raw, &parsed_url);
        let catalog = build_structured_quality_catalog(&media);

        assert_eq!(media.id, "7106594312292453675");
        assert_eq!(media.duration_seconds, Some(18));
        assert_eq!(catalog.videos.len(), 2);
        assert_eq!(catalog.videos[0].resolution_label, "1080p");
        assert!(catalog.videos[0].direct_plan.is_some());
        assert!(!catalog.audios.is_empty());
    }

    #[test]
    fn parses_instagram_polaris_json_for_single_video_and_carousel() {
        let sample = r#"{
            "data": {
                "xig_polaris_media": {
                    "code": "CGh4a0iASGS",
                    "if_not_gated_logged_out": {
                        "code": "CGh4a0iASGS",
                        "user": { "username": "demo_ig", "full_name": "Demo IG" },
                        "caption": { "text": "Momen keren sore ini\n#reels" },
                        "original_width": 720,
                        "original_height": 1280,
                        "video_duration": 14.5,
                        "display_uri": "https://scontent.cdninstagram.com/thumb.jpg",
                        "video_versions": [
                            { "type": 101, "width": 720, "height": 1280, "url": "https://scontent.cdninstagram.com/v/hd.mp4" },
                            { "type": 102, "width": 480, "height": 854, "url": "https://scontent.cdninstagram.com/v/sd.mp4" }
                        ]
                    }
                }
            }
        }"#;

        let parsed_url = detect_platform_url("https://www.instagram.com/p/CGh4a0iASGS/").unwrap();
        let raw = parse_instagram_polaris_json(sample, "CGh4a0iASGS", &parsed_url.normalized_url)
            .expect("valid IG JSON must parse");
        let media = normalize_media_info(&raw, &parsed_url);
        let catalog = build_structured_quality_catalog(&media);

        assert_eq!(media.title, "Momen keren sore ini");
        assert_eq!(media.uploader.as_deref(), Some("demo_ig"));
        assert_eq!(catalog.videos.len(), 2);
        assert!(catalog.videos[0].direct_plan.is_some());
    }

    #[test]
    fn parses_x_graphql_json_with_multiple_mp4_variants_and_dimensions() {
        let sample = r#"{
            "data": {
                "tweetResult": {
                    "result": {
                        "core": {
                            "user_results": {
                                "result": {
                                    "legacy": { "screen_name": "SpaceX", "name": "SpaceX" }
                                }
                            }
                        },
                        "legacy": {
                            "id_str": "1845442658397049011",
                            "full_text": "Mechazilla has caught the Super Heavy booster! https://t.co/xyz",
                            "extended_entities": {
                                "media": [
                                    {
                                        "type": "video",
                                        "media_url_https": "https://pbs.twimg.com/thumb.jpg",
                                        "video_info": {
                                            "duration_millis": 42500,
                                            "variants": [
                                                { "content_type": "application/x-mpegURL", "url": "https://video.twimg.com/playlist.m3u8" },
                                                { "bitrate": 6144000, "content_type": "video/mp4", "url": "https://video.twimg.com/amplify_video/1/vid/avc1/1920x1080/hd.mp4?tag=16" },
                                                { "bitrate": 2176000, "content_type": "video/mp4", "url": "https://video.twimg.com/amplify_video/1/vid/avc1/1280x720/med.mp4?tag=16" }
                                            ]
                                        }
                                    }
                                ]
                            }
                        }
                    }
                }
            }
        }"#;

        let parsed_url =
            detect_platform_url("https://x.com/SpaceX/status/1845442658397049011").unwrap();
        let raw =
            parse_x_tweet_graphql_json(sample, "1845442658397049011", &parsed_url.normalized_url)
                .expect("valid X JSON must parse");
        let media = normalize_media_info(&raw, &parsed_url);
        let catalog = build_structured_quality_catalog(&media);

        assert_eq!(
            media.title,
            "Mechazilla has caught the Super Heavy booster!"
        );
        assert_eq!(media.duration_seconds, Some(43));
        assert_eq!(catalog.videos.len(), 2);
        assert_eq!(catalog.videos[0].resolution_label, "1080p");
        assert!(catalog.videos[0].direct_plan.is_some());
    }

    #[test]
    fn parses_facebook_html_and_pinterest_pin_json() {
        let fb_html = r#"<html><head><meta property="og:title" content="Demo FB Video | Facebook"/><meta property="og:image" content="https://scontent.fbcdn.net/thumb.jpg"/></head><body>
            "playable_duration_in_ms":35000,"browser_native_hd_url":"https:\/\/video.xx.fbcdn.net\/hd.mp4?a=1\u0026b=2","browser_native_sd_url":"https:\/\/video.xx.fbcdn.net\/sd.mp4"
        </body></html>"#;
        let fb_url =
            detect_platform_url("https://www.facebook.com/watch/?v=10153231379946729").unwrap();
        let fb_raw = parse_facebook_html(fb_html, "10153231379946729", &fb_url.normalized_url)
            .expect("valid FB HTML must parse");
        assert_eq!(fb_raw.title.as_deref(), Some("Demo FB Video"));
        assert_eq!(fb_raw.formats.len(), 2);
        assert_eq!(
            fb_raw.formats[0].url.as_deref(),
            Some("https://video.xx.fbcdn.net/hd.mp4?a=1&b=2")
        );

        let pin_json = r#"{
            "resource_response": {
                "data": {
                    "id": "1234567890",
                    "title": "Desain Kamar Minimalis",
                    "pinner": { "full_name": "Studio ID", "username": "studio_id" },
                    "images": { "orig": { "url": "https://i.pinimg.com/originals/a.jpg" } },
                    "videos": {
                        "video_list": {
                            "V_720P": { "url": "https://v1.pinimg.com/videos/mc/720p/demo.mp4", "width": 720, "height": 1280, "duration": 15000 },
                            "V_HLSV4": { "url": "https://v1.pinimg.com/videos/iht/hls/demo.m3u8", "width": 720, "height": 1280, "duration": 15000 }
                        }
                    }
                }
            }
        }"#;
        let pin_url = detect_platform_url("https://www.pinterest.com/pin/1234567890/").unwrap();
        let pin_raw = parse_pinterest_pin_json(pin_json, "1234567890", &pin_url.normalized_url)
            .expect("valid Pinterest JSON must parse");
        assert_eq!(pin_raw.title.as_deref(), Some("Desain Kamar Minimalis"));
        assert_eq!(pin_raw.formats.len(), 1);
        assert_eq!(pin_raw.formats[0].height, Some(1280));
        assert_eq!(pin_raw.duration, Some(15.0));
    }

    #[test]
    fn parses_tikwm_api_json_with_hd_sd_and_music() {
        let json = r#"{
            "code": 0,
            "msg": "success",
            "data": {
                "id": "7723410605687835905",
                "title": "Indonesia itu ada siklusnya #fyp",
                "duration": 26,
                "cover": "/video/cover/7723410605687835905.webp",
                "hdplay": "https://v16-notes.tiktokcdn-us.com/hd.mp4",
                "hd_size": 1190728,
                "play": "/video/media/play/7723410605687835905.mp4",
                "size": 950000,
                "music": "https://v16-ies-music.tiktokcdn-us.com/sound.mp3",
                "author": { "unique_id": "veeclip2", "nickname": "Vee Clip" }
            }
        }"#;
        let meta = parse_tikwm_api_json(json, "https://vt.tiktok.com/ZSt8EEg79")
            .expect("TikWM JSON harus terurai");
        assert_eq!(meta.id, "7723410605687835905");
        assert_eq!(meta.uploader.as_deref(), Some("veeclip2"));
        assert_eq!(meta.duration, Some(26.0));
        assert_eq!(
            meta.thumbnail.as_deref(),
            Some("https://www.tikwm.com/video/cover/7723410605687835905.webp")
        );
        assert_eq!(meta.formats.len(), 3);
        assert_eq!(meta.formats[0].format_id, "tikwm-hd");
        assert_eq!(meta.formats[0].filesize, Some(1_190_728));
        assert_eq!(
            meta.formats[1].url.as_deref(),
            Some("https://www.tikwm.com/video/media/play/7723410605687835905.mp4")
        );
        assert_eq!(meta.formats[2].ext.as_deref(), Some("mp3"));
    }

    #[test]
    fn parses_tikwm_photo_slideshow_to_jpg_photos_and_audio() {
        let json = r#"{
            "code": 0,
            "data": {
                "id": "7721190460546501896",
                "title": "Slide foto keren",
                "duration": 0,
                "hdplay": "https://v16-ies-music.tiktokcdn-us.com/track?mime_type=audio_mp4",
                "play": "https://v16-ies-music.tiktokcdn-us.com/track?mime_type=audio_mp4",
                "music": "https://v16-ies-music.tiktokcdn-us.com/sound?mime_type=audio_mp4",
                "images": ["https://cdn.example/1.jpg", "https://cdn.example/2.jpg"],
                "author": { "unique_id": "techgithub" }
            }
        }"#;
        let meta = parse_tikwm_api_json(json, "https://vt.tiktok.com/ZSt8otBP3")
            .expect("Slideshow TikTok harus menyediakan foto JPG + audio");
        assert_eq!(meta.duration, None);
        assert_eq!(meta.ext.as_deref(), Some("jpg"));
        assert_eq!(meta.thumbnail.as_deref(), Some("https://cdn.example/1.jpg"));
        assert_eq!(meta.formats.len(), 3);
        assert_eq!(meta.formats[0].ext.as_deref(), Some("jpg"));
        assert_eq!(meta.formats[0].vcodec.as_deref(), Some("image"));
        assert_eq!(meta.formats[0].resolution.as_deref(), Some("Foto 1/2"));
        assert_eq!(meta.formats[1].resolution.as_deref(), Some("Foto 2/2"));
        assert_eq!(meta.formats[2].ext.as_deref(), Some("m4a"));
    }

    #[test]
    fn parses_tiktok_reflow_and_embed_v2_fallbacks() {
        let reflow_html = r#"<script id="__UNIVERSAL_DATA_FOR_REHYDRATION__">{
            "__DEFAULT_SCOPE__": {
                "webapp.reflow.video.detail": {
                    "itemInfo": {
                        "itemStruct": {
                            "id": "7723410605687835905",
                            "desc": "Video Reflow",
                            "author": { "uniqueId": "reflow_user" },
                            "video": {
                                "duration": 15,
                                "width": 720,
                                "height": 1280,
                                "playAddr": "https://v16.tiktokcdn.com/reflow.mp4"
                            }
                        }
                    }
                }
            }
        }</script>"#;
        let m1 = parse_tiktok_html(
            reflow_html,
            "https://vt.tiktok.com/ZSt8otBF",
            HashMap::new(),
        )
        .expect("webapp.reflow.video.detail harus terbaca");
        assert_eq!(m1.title.as_deref(), Some("Video Reflow"));

        let embed_html = r#"<script id="__FRONTITY_CONNECT_STATE__">{
            "source": {
                "data": {
                    "/embed/v2/7723410605687835905": {
                        "videoData": {
                            "authorInfos": { "uniqueId": "embed_user" },
                            "itemInfos": {
                                "text": "Video Embed",
                                "coversOrigin": ["https://p16.tiktokcdn.com/cover.jpg"],
                                "video": {
                                    "urls": ["https://v16.tiktokcdn.com/embed.mp4"],
                                    "videoMeta": { "width": 720, "height": 1280, "duration": 12 }
                                }
                            }
                        }
                    }
                }
            }
        }</script>"#;
        let m2 = parse_tiktok_embed_html(
            embed_html,
            "7723410605687835905",
            "https://vt.tiktok.com/ZSt8otBF",
            HashMap::new(),
        )
        .expect("embed v2 harus terbaca");
        assert_eq!(m2.title.as_deref(), Some("Video Embed"));
        assert_eq!(m2.uploader.as_deref(), Some("embed_user"));
        assert_eq!(
            m2.formats[0].url.as_deref(),
            Some("https://v16.tiktokcdn.com/embed.mp4")
        );
    }

    #[tokio::test]
    #[ignore = "benchmark langsung 4 platform sosial murni Rust vs yt-dlp"]
    async fn live_benchmark_social_platforms_rust_vs_ytdlp() {
        use crate::core::dependencies::{find_binary_in_path, YT_DLP_BINARY};
        use crate::core::engine::metadata::DEFAULT_METADATA_TIMEOUT;
        use crate::core::service::fetch_media_info_with_binary_full_options;

        // Prewarm sesi anonim IG & X seperti saat aplikasi dibuka
        let _ = tokio::task::spawn_blocking(prewarm_social_connections).await;
        let ytdlp = find_binary_in_path(YT_DLP_BINARY).expect("yt-dlp");

        let cases = [
            (
                "TikTok",
                "https://www.tiktok.com/@tiktok/video/7106594312292453675",
            ),
            ("Instagram", "https://www.instagram.com/p/CGh4a0iASGS/"),
            ("X", "https://x.com/SpaceX/status/1845442658397049011"),
            (
                "Facebook",
                "https://www.facebook.com/watch/?v=10153231379946729",
            ),
        ];

        for (label, url) in cases {
            let parsed = detect_platform_url(url).expect("parse url");
            let t0 = Instant::now();
            let rust_meta = fetch_social_metadata_fast(&parsed, None).await;
            let rust_ms = t0.elapsed().as_millis();

            let t1 = Instant::now();
            let ytdlp_resp = fetch_media_info_with_binary_full_options(
                &ytdlp,
                url,
                None,
                None,
                None,
                DEFAULT_METADATA_TIMEOUT,
            )
            .await;
            let ytdlp_ms = t1.elapsed().as_millis();

            let fmt_count = rust_meta.as_ref().map(|m| m.formats.len()).unwrap_or(0);
            println!(
                "SOCIAL BENCHMARK [{label}]: PURE RUST = {rust_ms} ms (ok={}, {fmt_count} formats) vs YT-DLP = {ytdlp_ms} ms (ok={}) | Speedup: {:.1}x",
                rust_meta.is_some(),
                ytdlp_resp.ok,
                ytdlp_ms as f64 / rust_ms.max(1) as f64
            );
            assert!(
                rust_meta.is_some(),
                "Pure-Rust fast path must succeed for {label}"
            );
        }
    }

    #[test]
    fn parse_tiktok_html_mobile_extracts_photo_slideshow_and_music() {
        let html = r#"<!DOCTYPE html><html><body>
            <script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json">
            {
              "__DEFAULT_SCOPE__": {
                "webapp.reflow.video.detail": {
                  "itemInfo": {
                    "itemStruct": {
                      "id": "7723766732510334226",
                      "desc": "mendaki ke atap jateng",
                      "author": {"uniqueId": "mdpl_story", "nickname": "MDPL"},
                      "imagePost": {
                        "images": [
                          {
                            "imageWidth": 1808,
                            "imageHeight": 2412,
                            "imageURL": {
                              "urlList": [
                                "https://cdn.example.com/slide1.heic",
                                "https://cdn.example.com/slide1.jpeg"
                              ]
                            }
                          },
                          {
                            "imageWidth": 1808,
                            "imageHeight": 2412,
                            "imageURL": {
                              "urlList": ["https://cdn.example.com/slide2.jpeg"]
                            }
                          }
                        ]
                      },
                      "music": {
                        "playUrl": "https://cdn.example.com/audio.m4a?mime_type=audio_mp4"
                      }
                    }
                  }
                }
              }
            }
            </script></body></html>"#;

        // Jalur desktop tetap mengembalikan None untuk slideshow foto (ditangani yt-dlp).
        assert!(
            parse_tiktok_html(html, "https://vt.tiktok.com/ZStLNwoAo", HashMap::new()).is_none()
        );

        // Jalur seluler langsung mengekstrak seluruh slide JPEG + trek M4A dalam 1 kali GET.
        let meta =
            parse_tiktok_html_with_photos(html, "https://vt.tiktok.com/ZStLNwoAo", HashMap::new())
                .expect("slideshow foto wajib terbaca");
        assert_eq!(meta.id, "7723766732510334226");
        assert_eq!(meta.uploader.as_deref(), Some("mdpl_story"));
        assert_eq!(
            meta.thumbnail.as_deref(),
            Some("https://cdn.example.com/slide1.jpeg")
        );
        assert_eq!(meta.duration, None);
        assert_eq!(meta.formats.len(), 3);
        assert_eq!(meta.formats[0].vcodec.as_deref(), Some("image"));
        assert_eq!(
            meta.formats[0].url.as_deref(),
            Some("https://cdn.example.com/slide1.jpeg")
        );
        assert_eq!(meta.formats[0].width, Some(1808));
        assert_eq!(meta.formats[0].height, Some(2412));
        assert_eq!(meta.formats[1].resolution.as_deref(), Some("Foto 2/2"));
        assert_eq!(meta.formats[1].format_note.as_deref(), Some("Foto 2/2"));
        assert_eq!(meta.formats[2].ext.as_deref(), Some("m4a"));
    }
}
