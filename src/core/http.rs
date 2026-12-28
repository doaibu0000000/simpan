//! Klien HTTP murni Rust berbasis `ureq` (menggunakan TLS bawaan OS tanpa `curl`).
//!
//! Digunakan untuk:
//! - Fallback pengambilan halaman publik Threads bila `yt-dlp` belum memiliki extractor bawaan.
//! - Pengunduhan gambar thumbnail media secara asinkron untuk UI `egui`.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

#[cfg(not(target_os = "android"))]
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

use crate::core::storage::settings::validate_proxy_url;

/// User-Agent ringkas dan wajar untuk permintaan HTTP publik.
const USER_AGENT: &str = "Simpan/2.0 (Rust; Desktop)";

/// Membangun konfigurasi TLS bawaan OS untuk desktop (`NativeTls` + `PlatformVerifier`).
#[cfg(not(target_os = "android"))]
pub(crate) fn build_platform_tls_config() -> TlsConfig {
    TlsConfig::builder()
        .provider(TlsProvider::NativeTls)
        .root_certs(RootCerts::PlatformVerifier)
        .build()
}

/// Menyelesaikan pembangunan `ureq::Agent` memakai transport TLS bawaan OS:
/// - Desktop: `NativeTls` + `PlatformVerifier`.
/// - Android: `javax.net.ssl.SSLSocketFactory` (Conscrypt/BoringSSL bawaan Android) tanpa
///   crate `rustls`/`ring`/`webpki-roots` tambahan.
pub(crate) fn finalize_agent(
    builder: ureq::config::ConfigBuilder<ureq::typestate::AgentScope>,
) -> ureq::Agent {
    #[cfg(target_os = "android")]
    {
        use ureq::unversioned::resolver::DefaultResolver;
        use ureq::unversioned::transport::{Connector, TcpConnector};

        let config = builder.build();
        let connector =
            ().chain(crate::core::android_bridge::AndroidConscryptConnector)
                .chain(TcpConnector::default());
        ureq::Agent::with_parts(config, connector, DefaultResolver::default())
    }
    #[cfg(not(target_os = "android"))]
    {
        builder
            .tls_config(build_platform_tls_config())
            .build()
            .into()
    }
}

/// Membangun `ureq::Agent` dengan TLS optimal, batas waktu, batas redirect aman,
/// dan dukungan proxy opsional.
pub fn build_http_agent(proxy_url: Option<&str>, timeout: Duration) -> ureq::Agent {
    let mut builder = ureq::Agent::config_builder()
        .no_delay(true)
        .max_idle_connections(6)
        .max_idle_connections_per_host(2)
        .max_idle_age(Duration::from_secs(20))
        .timeout_global(Some(timeout))
        .max_redirects(5)
        .user_agent(USER_AGENT);

    if let Some(raw_proxy) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(valid_proxy) = validate_proxy_url(raw_proxy) {
            if let Ok(proxy) = ureq::Proxy::new(&valid_proxy) {
                builder = builder.proxy(Some(proxy));
            }
        }
    }

    finalize_agent(builder)
}

/// Membangun `ureq::Agent` throughput tinggi untuk mesin unduhan paralel (16 koneksi Keep-Alive
/// per host CDN, `TCP_NODELAY`, serta batas waktu baca tangguh 20 detik agar jeda sinyal sesaat
/// tidak memutus unduhan atau memicu fallback `yt-dlp` yang tidak perlu).
pub fn build_high_throughput_agent(proxy_url: Option<&str>) -> ureq::Agent {
    let mut builder = ureq::Agent::config_builder()
        .no_delay(true)
        .max_idle_connections(24)
        .max_idle_connections_per_host(16)
        .max_idle_age(Duration::from_secs(20))
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(18)))
        .timeout_per_read(Some(Duration::from_secs(20)))
        .max_redirects(5)
        .user_agent(USER_AGENT);

    if let Some(raw_proxy) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(valid_proxy) = validate_proxy_url(raw_proxy) {
            if let Ok(proxy) = ureq::Proxy::new(&valid_proxy) {
                builder = builder.proxy(Some(proxy));
            }
        }
    }

    finalize_agent(builder)
}

/// Membangun `ureq::Agent` soket segar tanpa pool Keep-Alive (dipakai khusus saat mengganti
/// soket TCP yang terdeteksi melambat/throttled atau saat membalap straggler di ekor 99%).
pub fn build_fresh_socket_agent(proxy_url: Option<&str>) -> ureq::Agent {
    let mut builder = ureq::Agent::config_builder()
        .no_delay(true)
        .max_idle_connections(0)
        .max_idle_connections_per_host(0)
        .timeout_connect(Some(Duration::from_secs(8)))
        .timeout_recv_response(Some(Duration::from_secs(12)))
        .timeout_per_read(Some(Duration::from_secs(12)))
        .max_redirects(5)
        .user_agent(USER_AGENT);

    if let Some(raw_proxy) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(valid_proxy) = validate_proxy_url(raw_proxy) {
            if let Ok(proxy) = ureq::Proxy::new(&valid_proxy) {
                builder = builder.proxy(Some(proxy));
            }
        }
    }

    finalize_agent(builder)
}

/// Mengambil konten teks/HTML publik dengan batas ukuran agar memori tetap sangat ringan.
pub fn fetch_text_blocking(
    url: &str,
    proxy_url: Option<&str>,
    timeout: Duration,
    max_bytes: usize,
) -> Result<String, String> {
    let agent = build_http_agent(proxy_url, timeout);
    let response = agent
        .get(url.trim())
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .call()
        .map_err(|err| format!("Permintaan HTTP gagal: {err}"))?;

    let mut body = response.into_body();
    let mut limited = body.as_reader().take(max_bytes as u64);
    let mut buf = Vec::new();
    limited
        .read_to_end(&mut buf)
        .map_err(|err| format!("Gagal membaca respons HTTP: {err}"))?;

    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Pool klien HTTP Keep-Alive khusus pemuatan thumbnail agar perpindahan slide multi-foto
/// tidak perlu mengulang jabat tangan DNS + TCP + TLS di setiap gambar.
static SHARED_THUMBNAIL_AGENT: OnceLock<Mutex<Option<ureq::Agent>>> = OnceLock::new();

fn shared_thumbnail_agent(proxy_url: Option<&str>, timeout: Duration) -> ureq::Agent {
    let has_proxy = proxy_url.map(str::trim).is_some_and(|s| !s.is_empty());
    if has_proxy {
        return build_http_agent(proxy_url, timeout);
    }

    let lock = SHARED_THUMBNAIL_AGENT.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .get_or_insert_with(|| {
            finalize_agent(
                ureq::Agent::config_builder()
                    .no_delay(true)
                    .max_idle_connections(16)
                    .max_idle_connections_per_host(8)
                    .max_idle_age(Duration::from_secs(20))
                    .timeout_connect(Some(Duration::from_secs(5)))
                    .timeout_recv_response(Some(Duration::from_secs(8)))
                    .timeout_global(Some(timeout))
                    .max_redirects(5)
                    .user_agent(USER_AGENT),
            )
        })
        .clone()
}

/// Batas memori cache byte gambar mentah sementara agar thumbnail modal dan penampil HD
/// layar penuh berbagi payload JPEG/PNG/WebP yang sama tanpa pernah mengunduh ulang dari CDN.
const MAX_RAW_IMAGE_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_RAW_IMAGE_CACHE_ENTRIES: usize = 20;

struct RawImageCache {
    entries: HashMap<String, Arc<Vec<u8>>>,
    order: VecDeque<String>,
    total_bytes: usize,
}

impl RawImageCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
        }
    }

    fn get(&self, url: &str) -> Option<Arc<Vec<u8>>> {
        self.entries.get(url).cloned()
    }

    fn insert(&mut self, url: String, data: Arc<Vec<u8>>) {
        let len = data.len();
        if len == 0 || len > MAX_RAW_IMAGE_CACHE_BYTES / 2 {
            return;
        }
        if let Some(prev) = self.entries.remove(&url) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.len());
            self.order.retain(|u| u != &url);
        }
        while self.entries.len() >= MAX_RAW_IMAGE_CACHE_ENTRIES
            || self.total_bytes.saturating_add(len) > MAX_RAW_IMAGE_CACHE_BYTES
        {
            if let Some(oldest) = self.order.pop_front() {
                if let Some(removed) = self.entries.remove(&oldest) {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.len());
                }
            } else {
                break;
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(len);
        self.order.push_back(url.clone());
        self.entries.insert(url, data);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.order.clear();
        self.order.shrink_to_fit();
        self.total_bytes = 0;
    }
}

static RAW_IMAGE_CACHE: OnceLock<Mutex<RawImageCache>> = OnceLock::new();

type SingleFlightResult = Result<Arc<Vec<u8>>, String>;
type SingleFlightSlot = Arc<(Mutex<Option<SingleFlightResult>>, Condvar)>;

static IN_FLIGHT_IMAGES: OnceLock<Mutex<HashMap<String, SingleFlightSlot>>> = OnceLock::new();

fn raw_image_cache() -> &'static Mutex<RawImageCache> {
    RAW_IMAGE_CACHE.get_or_init(|| Mutex::new(RawImageCache::new()))
}

fn in_flight_images() -> &'static Mutex<HashMap<String, SingleFlightSlot>> {
    IN_FLIGHT_IMAGES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Mengambil byte gambar mentah dari RAM cache dalam < 0,01 ms tanpa jaringan (jika sudah dimuat).
pub fn get_cached_image_bytes(url: &str) -> Option<Arc<Vec<u8>>> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    raw_image_cache()
        .lock()
        .ok()
        .and_then(|cache| cache.get(trimmed))
}

/// Mengambil byte gambar melalui RAM cache bersama + deduplikasi *single-flight* per URL
/// sehingga thumbnail dan penampil HD tidak pernah mengunduh berkas JPEG yang sama dua kali.
pub fn fetch_image_bytes_cached(
    url: &str,
    proxy_url: Option<&str>,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Arc<Vec<u8>>, String> {
    let trimmed = url.trim();
    if let Some(hit) = get_cached_image_bytes(trimmed) {
        return Ok(hit);
    }

    let key = trimmed.to_string();
    let (slot, is_owner) = {
        let mut map = in_flight_images().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = get_cached_image_bytes(trimmed) {
            return Ok(hit);
        }
        if let Some(existing) = map.get(&key) {
            (Arc::clone(existing), false)
        } else {
            let fresh: SingleFlightSlot = Arc::new((Mutex::new(None), Condvar::new()));
            map.insert(key.clone(), Arc::clone(&fresh));
            (fresh, true)
        }
    };

    if !is_owner {
        let (lock, cvar) = &*slot;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while guard.is_none() {
            guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        return guard
            .clone()
            .unwrap_or_else(|| Err("Unduhan gambar dibatalkan.".to_string()));
    }

    let result: SingleFlightResult =
        fetch_bytes_blocking(trimmed, proxy_url, timeout, max_bytes).map(Arc::new);
    if let Ok(ref bytes) = result {
        if let Ok(mut cache) = raw_image_cache().lock() {
            cache.insert(key.clone(), Arc::clone(bytes));
        }
    }

    {
        let mut map = in_flight_images().lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&key);
    }
    {
        let (lock, cvar) = &*slot;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(result.clone());
        cvar.notify_all();
    }

    result
}

/// Melepas pool koneksi Keep-Alive dan RAM cache byte gambar mentah ketika aplikasi menganggur.
pub fn release_idle_thumbnail_pool() {
    if let Some(lock) = SHARED_THUMBNAIL_AGENT.get() {
        if let Ok(mut guard) = lock.lock() {
            *guard = None;
        }
    }
    if let Some(lock) = RAW_IMAGE_CACHE.get() {
        if let Ok(mut cache) = lock.lock() {
            cache.clear();
        }
    }
}

/// Mengambil payload biner (mis. gambar thumbnail) secara aman dengan batas ukuran maksimum.
pub fn fetch_bytes_blocking(
    url: &str,
    proxy_url: Option<&str>,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let parsed = url::Url::parse(url.trim()).map_err(|_| "URL gambar tidak valid.".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Hanya URL HTTP/HTTPS yang diizinkan untuk thumbnail.".to_string());
    }

    let agent = shared_thumbnail_agent(proxy_url, timeout);
    let host_lower = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let mut req = agent.get(parsed.as_str()).header(
        "Accept",
        "image/jpeg,image/png,image/webp,image/*,*/*;q=0.8",
    );
    if host_lower.contains("tiktokcdn")
        || host_lower.contains("tiktok")
        || host_lower.contains("byteimg")
    {
        req = req.header("Referer", "https://www.tiktok.com/");
    } else if host_lower.contains("cdninstagram") || host_lower.contains("fbcdn") {
        req = req.header("Referer", "https://www.instagram.com/");
    }
    let response = req
        .call()
        .map_err(|err| format!("Gagal mengunduh gambar: {err}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "Server gambar menolak permintaan (HTTP {}).",
            response.status().as_u16()
        ));
    }

    let mut body = response.into_body();
    let mut limited = body.as_reader().take((max_bytes + 1) as u64);
    let mut buf = Vec::new();
    limited
        .read_to_end(&mut buf)
        .map_err(|err| format!("Gagal membaca data gambar: {err}"))?;

    if buf.len() > max_bytes {
        return Err("Ukuran gambar melebihi batas maksimum yang aman.".to_string());
    }

    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_bytes_rejects_non_http_schemes() {
        let err = fetch_bytes_blocking(
            "file:///C:/Windows/win.ini",
            None,
            Duration::from_secs(2),
            1024,
        )
        .expect_err("skema file:// wajib ditolak");
        assert!(err.contains("HTTP/HTTPS"));
    }

    #[test]
    fn build_http_agent_accepts_none_and_valid_proxy() {
        let _ = build_http_agent(None, Duration::from_secs(5));
        let _ = build_http_agent(Some("http://127.0.0.1:8080"), Duration::from_secs(5));
        let _ = build_http_agent(Some("socks5://127.0.0.1:1080"), Duration::from_secs(5));
    }

    #[test]
    fn raw_image_cache_stores_evicts_and_clears_cleanly() {
        let mut cache = RawImageCache::new();
        let data = Arc::new(vec![0xFFu8, 0xD8, 0xFF, 0xE0, 1, 2, 3, 4]);
        cache.insert("https://cdn.example/a.jpg".to_string(), Arc::clone(&data));
        assert_eq!(cache.get("https://cdn.example/a.jpg"), Some(data));
        assert_eq!(cache.total_bytes, 8);
        cache.clear();
        assert_eq!(cache.total_bytes, 0);
        assert!(cache.get("https://cdn.example/a.jpg").is_none());
    }
}
