//! Klien HTTP murni Rust berbasis `ureq` (menggunakan TLS bawaan OS tanpa `curl`).
//!
//! Digunakan untuk:
//! - Fallback pengambilan halaman publik Threads bila `yt-dlp` belum memiliki extractor bawaan.
//! - Pengunduhan gambar thumbnail media secara asinkron untuk UI `egui`.

use std::io::Read;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

use crate::core::storage::settings::validate_proxy_url;

/// User-Agent ringkas dan wajar untuk permintaan HTTP publik.
const USER_AGENT: &str = "Simpan/2.0 (Rust; Desktop)";

/// Membangun konfigurasi TLS optimal sesuai sistem operasi:
/// - Desktop (Windows/macOS/Linux): TLS bawaan OS (`NativeTls` + `PlatformVerifier`).
/// - Android: `Rustls` murni Rust + `WebPki` tanpa dependensi `libssl.so` eksternal.
pub(crate) fn build_platform_tls_config() -> TlsConfig {
    #[cfg(target_os = "android")]
    {
        let _ = rustls::crypto::ring::default_provider().install_default();
        TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::WebPki)
            .build()
    }
    #[cfg(not(target_os = "android"))]
    {
        TlsConfig::builder()
            .provider(TlsProvider::NativeTls)
            .root_certs(RootCerts::PlatformVerifier)
            .build()
    }
}

/// Membangun `ureq::Agent` dengan TLS optimal, batas waktu, batas redirect aman,
/// dan dukungan proxy opsional.
pub fn build_http_agent(proxy_url: Option<&str>, timeout: Duration) -> ureq::Agent {
    let tls = build_platform_tls_config();

    let mut builder = ureq::Agent::config_builder()
        .tls_config(tls)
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

    builder.build().into()
}

/// Membangun `ureq::Agent` throughput ekstrem untuk mesin unduhan paralel (16 koneksi Keep-Alive
/// per host CDN, `TCP_NODELAY`, timeout per-read agar berkas besar tidak terputus).
pub fn build_high_throughput_agent(proxy_url: Option<&str>) -> ureq::Agent {
    let tls = build_platform_tls_config();

    let mut builder = ureq::Agent::config_builder()
        .tls_config(tls)
        .no_delay(true)
        .max_idle_connections(24)
        .max_idle_connections_per_host(16)
        .max_idle_age(Duration::from_secs(15))
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(15)))
        .timeout_per_read(Some(Duration::from_secs(25)))
        .max_redirects(5)
        .user_agent(USER_AGENT);

    if let Some(raw_proxy) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(valid_proxy) = validate_proxy_url(raw_proxy) {
            if let Ok(proxy) = ureq::Proxy::new(&valid_proxy) {
                builder = builder.proxy(Some(proxy));
            }
        }
    }

    builder.build().into()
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
            let tls = build_platform_tls_config();
            ureq::Agent::config_builder()
                .tls_config(tls)
                .no_delay(true)
                .max_idle_connections(16)
                .max_idle_connections_per_host(8)
                .max_idle_age(Duration::from_secs(20))
                .timeout_connect(Some(Duration::from_secs(5)))
                .timeout_recv_response(Some(Duration::from_secs(8)))
                .timeout_global(Some(timeout))
                .max_redirects(5)
                .user_agent(USER_AGENT)
                .build()
                .into()
        })
        .clone()
}

/// Melepas pool koneksi Keep-Alive thumbnail ketika aplikasi sedang menganggur agar RAM minimal.
pub fn release_idle_thumbnail_pool() {
    if let Some(lock) = SHARED_THUMBNAIL_AGENT.get() {
        if let Ok(mut guard) = lock.lock() {
            *guard = None;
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
}
