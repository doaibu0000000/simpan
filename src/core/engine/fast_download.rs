//! Mesin unduhan paralel multi-koneksi murni Rust (`tokio` + `ureq` HTTP/1.1 Keep-Alive Range).
//!
//! Memanfaatkan langsung URL stream HTTPS bertanda tangan yang sudah diekstrak `yt-dlp`
//! saat inspeksi metadata sehingga:
//! - Tidak perlu mem-boot ulang proses `yt-dlp` (~1,3–5 detik latency awal hilang total).
//! - Mengunduh berkas besar dengan hingga 8 worker paralel berbasis antrean chunk dinamis
//!   (work-stealing) langsung ke offset berkas tanpa penggabungan ulang di disk.
//! - Untuk video DASH (`1080p`/`720p`/`480p`...), mengunduh stream Video dan Audio secara
//!   **bersamaan (simultan)** lalu menggabungkannya instan via `ffmpeg -c copy -movflags +faststart`.
//! - Bila terjadi kondisi tak terduga (URL kedaluwarsa 403/410, server tidak mendukung Range, dll.),
//!   mengembalikan `FastDownloadError::FallbackToYtDlp` agar runner otomatis beralih ke `yt-dlp`.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
#[cfg(not(target_os = "android"))]
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

#[cfg(not(target_os = "android"))]
use tokio::process::Command;
use tokio::sync::Notify;

use crate::core::engine::audio::AudioQuality;
use crate::core::engine::download::sanitize_filename_stem;
use crate::core::engine::runner::{
    CancelToken, DownloadEventSink, DownloadExecutionOutcome, DownloadStatusEvent,
};
use crate::core::filesystem::finalize_unique_temp_file;
use crate::core::http::{build_fresh_socket_agent, build_high_throughput_agent};
use crate::core::models::{DownloadProgress, DownloadQualityPreset, DownloadStatus, FormatOption};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Ukuran buffer baca awal (32 KiB) agar byte pertama langsung memicu progress UI dalam < 20 ms.
const INITIAL_READ_BUF_BYTES: usize = 32 * 1024;

/// Ukuran buffer baca sustained (128 KiB) untuk memangkas syscall pada jalur 100-500 Mbps
/// sekaligus tetap sangat ringan di memori (otomatis dilepas saat unduhan tuntas).
const READ_BUF_BYTES: usize = 128 * 1024;

/// Jumlah worker awal per stream yang terukur paling stabil & bebas kongesti (bufferbloat)
/// pada jalur 20-50 Mbps, lalu naik otomatis ke `MAX_WORKERS_PER_STREAM` saat jalur mampu > 5,5 MB/dtk.
const BASE_WORKERS_PER_STREAM: usize = 10;

/// Batas maksimum worker koneksi paralel per stream HTTP saat jalur cepat (burst 60-500 Mbps).
const MAX_WORKERS_PER_STREAM: usize = 16;

/// Batas maksimum worker koneksi paralel untuk stream audio saat DualStreamRemux agar audio
/// selalu selesai jauh sebelum video tanpa berebut jendela TCP dengan worker video utama.
const MAX_AUDIO_WORKERS_IN_REMUX: usize = 3;

/// Ambang throughput (byte/detik) agar pengendali adaptif mulai menaikkan worker di atas 10
/// (5,5 MB/dtk ~ 46 Mbps, sehingga jalur 40 Mbps tetap terkunci mulus di 10 worker tanpa drop,
/// sementara jalur burst 60-80 Mbps atau fiber 100-500 Mbps otomatis melesat hingga 16 worker).
const ADAPTIVE_SCALE_UP_THRESHOLD_BPS: f64 = 5_500_000.0;

/// Ukuran chunk sustained untuk berkas menengah (2 MiB) & berkas besar >= 24 MiB (4 MiB,
/// terbukti tercepat di CDN YouTube tanpa memicu throttling > 10 MiB).
const SUSTAINED_CHUNK_BYTES: u64 = 2 * 1024 * 1024;
const LARGE_FILE_CHUNK_BYTES: u64 = 4 * 1024 * 1024;
/// Zona ekor progresif (8 MiB terakhir): 6 MiB pertama dipecah ke 512 KiB dan 2 MiB penghujung
/// dipecah ke 256 KiB, dipadukan dengan pembelahan chunk dinamis (*dynamic tail bisection*)
/// ala IDM agar kecepatan tidak pernah merosot ke KB/dtk pada 98-99,9%.
const TAIL_ZONE_BYTES: u64 = 8 * 1024 * 1024;
const TAIL_CHUNK_BYTES: u64 = 512 * 1024;
const MICRO_TAIL_ZONE_BYTES: u64 = 2 * 1024 * 1024;
const MICRO_TAIL_CHUNK_BYTES: u64 = 256 * 1024;

/// Sisa byte minimum pada chunk aktif agar worker yang sudah selesai otomatis membelahnya
/// menjadi dua (masing-masing >= 128 KiB) secara dinamis ala IDM hingga penghujung 99,9%.
const MIN_BISECT_REMAINING_BYTES: u64 = 256 * 1024;
const MIN_BISECT_HALF_BYTES: u64 = 128 * 1024;

/// Batas retry tangguh per chunk pada gagal keras (8x) dan batas lanjut-offset tanpa buang byte
/// (16x) saat sinyal lemah/terputus di tengah chunk agar tidak pernah fallback premature ke yt-dlp.
const MAX_CHUNK_RETRIES: usize = 8;
const MAX_CHUNK_RESUME_SEGMENTS: usize = 16;

/// Deteksi soket melambat/tercekik: jika stream keseluruhan sehat (>= 1,2 MB/dtk) tetapi satu
/// soket TCP berjalan < 180 KB/dtk selama >= 2,5 dtk, tutup soket lama & lanjut di soket segar.
const HEALTHY_STREAM_EVICT_FLOOR_BPS: u64 = 1_200_000;
const SLOW_SOCKET_THRESHOLD_BPS: u64 = 180_000;
const SLOW_SOCKET_CHECK_AFTER_MS: u64 = 2500;
const MAX_SLOW_SOCKET_EVICTIONS: usize = 3;

/// Rotasi halus soket Keep-Alive tiap 16 chunk (~64 MiB) per worker agar tidak ada satu soket
/// TCP pun yang menua dan masuk batas pacing per-koneksi di edge CDN YouTube.
const KEEP_ALIVE_ROTATE_EVERY_CHUNKS: usize = 16;

/// Ambang keterlambatan (ms) sebelum worker siaga otomatis membalap (hedging) chunk ekor
/// pada soket baru (baik saat macet tanpa byte >= 650 ms maupun merangkak < 280 KB/dtk >= 900 ms).
const STRAGGLER_STALL_HEDGE_MS: u64 = 650;
const STRAGGLER_CRAWL_HEDGE_MS: u64 = 900;
const STRAGGLER_CRAWL_SPEED_BPS: u64 = 280_000;
const STRAGGLER_MIN_REMAINING_BYTES: u64 = 32 * 1024;

/// Jumlah soket Keep-Alive yang dipanaskan lebih dulu ke host CDN saat modal kualitas terbuka.
const CDN_PREWARM_SOCKETS: usize = 4;

/// Penghitung global jumlah unduhan paralel Rust yang sedang aktif bersamaan agar total soket
/// lintas antrean selalu terkendali dan tidak memicu kongesti TCP/bufferbloat.
static ACTIVE_FAST_DOWNLOADS: AtomicUsize = AtomicUsize::new(0);

/// Mengembalikan `true` bila ada unduhan paralel Rust yang sedang aktif menyedot jaringan.
pub(crate) fn has_active_fast_downloads() -> bool {
    ACTIVE_FAST_DOWNLOADS.load(Ordering::Acquire) > 0
}

struct ActiveDownloadGuard;

impl ActiveDownloadGuard {
    fn enter() -> (Self, usize) {
        let active = ACTIVE_FAST_DOWNLOADS.fetch_add(1, Ordering::AcqRel) + 1;
        (Self, active)
    }
}

impl Drop for ActiveDownloadGuard {
    fn drop(&mut self) {
        ACTIVE_FAST_DOWNLOADS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Menghitung batas worker optimal per stream video & audio secara adaptif mengikuti jumlah
/// unduhan yang aktif bersamaan (dimulai dari 10 worker bebas kongesti pada unduhan tunggal dan
/// otomatis naik hingga 16 worker saat throughput > 5,5 MB/dtk, sambil menjaga router tetap adem).
pub(crate) fn adaptive_worker_caps(active_downloads: usize) -> (usize, usize) {
    match active_downloads {
        0 | 1 => (MAX_WORKERS_PER_STREAM, MAX_AUDIO_WORKERS_IN_REMUX), // 10->16 video + 2 audio
        2 => (8, 2),                                                   // 2 x 10 = 20 soket
        3 | 4 => (6, 1),                                               // 4 x 7  = 28 soket
        _ => (4, 1),                                                   // 6 x 5  = 30 soket maks
    }
}

/// Pool koneksi HTTP/1.1 Keep-Alive yang dapat dilepas seketika saat semua unduhan selesai
/// agar puluhan sesi TLS Schannel tidak mengendap memakan RAM ketika aplikasi diam.
static SHARED_DOWNLOAD_AGENT: Mutex<Option<ureq::Agent>> = Mutex::new(None);

fn shared_download_agent(proxy_url: Option<&str>) -> ureq::Agent {
    match proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(proxy) => build_high_throughput_agent(Some(proxy)),
        None => {
            let mut guard = SHARED_DOWNLOAD_AGENT
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard
                .get_or_insert_with(|| build_high_throughput_agent(None))
                .clone()
        }
    }
}

/// Menutup dan melepas seluruh pool koneksi TLS unduhan yang sedang menganggur ketika tidak ada
/// unduhan aktif, sehingga RAM dan cache staging langsung kembali ke level minimal.
pub fn release_idle_download_pools() {
    if ACTIVE_FAST_DOWNLOADS.load(Ordering::Acquire) == 0 {
        if let Ok(mut guard) = SHARED_DOWNLOAD_AGENT.lock() {
            *guard = None;
        }
        #[cfg(target_os = "android")]
        crate::core::android_bridge::android_cleanup_staging_dir();
    }
}

/// Memanaskan 4 soket DNS + TCP + TLS Keep-Alive ke host CDN media (mis. `rr*.googlevideo.com`)
/// di latar belakang begitu modal kualitas terbuka, sehingga klik `SIMPAN` langsung menarik byte
/// pertama dalam ~15–30 ms tanpa jeda awal!
pub fn prewarm_cdn_connections(url: &str, headers: &[(String, String)], proxy_url: Option<&str>) {
    let trimmed = url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return;
    }
    let agent = shared_download_agent(proxy_url);
    let url_arc = Arc::new(trimmed.to_string());
    let headers_arc = Arc::new(headers.to_vec());

    let mut threads = Vec::with_capacity(CDN_PREWARM_SOCKETS);
    for _ in 0..CDN_PREWARM_SOCKETS {
        let a = agent.clone();
        let u = Arc::clone(&url_arc);
        let h = Arc::clone(&headers_arc);
        threads.push(std::thread::spawn(move || {
            let mut req = a
                .get(u.as_str())
                .header("Range", "bytes=0-0")
                .header("Accept-Encoding", "identity");
            for (k, v) in h.iter() {
                if !k.eq_ignore_ascii_case("range") && !k.eq_ignore_ascii_case("accept-encoding") {
                    req = req.header(k, v);
                }
            }
            if let Ok(resp) = req.call() {
                // Habiskan 1 byte respons agar soket dikembalikan bersih ke pool Keep-Alive
                let mut sink = [0u8; 16];
                let _ = resp.into_body().into_reader().read(&mut sink);
            }
        }));
    }
    for t in threads {
        let _ = t.join();
    }
}

/// Di Windows NTFS, menandai berkas `.part` sebagai *sparse* (`FSCTL_SET_SPARSE`) menghilangkan
/// jeda *synchronous zero-fill* kernel saat worker paralel menulis chunk acak di offset puluhan/ratusan MB.
#[cfg(windows)]
fn mark_file_sparse(file: &File) {
    use std::os::windows::io::AsRawHandle;

    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;

    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            h_device: *mut core::ffi::c_void,
            dw_io_control_code: u32,
            lp_in_buffer: *mut core::ffi::c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut core::ffi::c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut core::ffi::c_void,
        ) -> i32;
    }

    let mut bytes_returned: u32 = 0;
    // SAFETY: `file.as_raw_handle()` valid selama `file` hidup; `FSCTL_SET_SPARSE` tanpa buffer input
    // adalah IOCTL standar NTFS Win32 (gagal diam-diam tanpa efek pada filesystem non-NTFS).
    unsafe {
        let _ = DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            0,
            &mut bytes_returned,
            std::ptr::null_mut(),
        );
    }
}

#[cfg(not(windows))]
fn mark_file_sparse(_file: &File) {}

/// Sumber stream HTTPS langsung hasil ekstraksi `yt-dlp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectStreamSource {
    pub url: String,
    pub http_headers: Vec<(String, String)>,
    pub filesize_bytes: Option<u64>,
    pub extension: String,
}

/// Satu berkas foto di dalam rencana unduhan album multi-slide (`FastDownloadMode::PhotoAlbum`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumPhotoItem {
    pub stream: DirectStreamSource,
    pub filename_stem: String,
    pub output_ext: String,
}

/// Mode eksekusi mesin unduhan cepat murni Rust.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FastDownloadMode {
    /// Satu berkas langsung (MP4 muxed, M4A asli, TikTok/IG/X/FB MP4), rename atomik tanpa FFmpeg.
    SingleStream {
        stream: DirectStreamSource,
        output_ext: String,
    },
    /// Video + Audio diunduh bersamaan secara paralel lalu di-remux lossless (`-c copy`) via FFmpeg.
    DualStreamRemux {
        video: DirectStreamSource,
        audio: DirectStreamSource,
        output_ext: String,
    },
    /// Stream audio diunduh paralel lalu dikonversi langsung ke MP3/M4A via FFmpeg.
    AudioTranscode {
        audio: DirectStreamSource,
        output_ext: String,
        quality_arg: String,
        title: Option<String>,
        artist: Option<String>,
    },
    /// Beberapa foto slide diunduh paralel sekaligus dalam 1 tugas tunggal (1 kartu album di UI).
    PhotoAlbum { items: Vec<AlbumPhotoItem> },
}

/// Rencana unduhan langsung yang dipasang pada `DownloadCommandOptions` bila URL stream tersedia.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FastDownloadPlan {
    pub mode: FastDownloadMode,
    pub filename_stem: String,
}

/// Status hidrasi URL stream bertanda tangan penuh di latar belakang (`yt-dlp`).
#[derive(Debug, Clone)]
pub enum HydrationState {
    InFlight,
    Ready(Vec<FormatOption>),
    Failed,
}

/// Pegangan asinkron ke proses hidrasi URL stream latar belakang sehingga `runner` dapat
/// langsung menempel pada ekstraksi yang sudah berjalan tanpa mem-boot ulang `yt-dlp` dari nol.
#[derive(Debug, Clone)]
pub struct PendingHydration {
    pub rx: tokio::sync::watch::Receiver<HydrationState>,
    pub preset: DownloadQualityPreset,
    pub title: String,
    pub media_id: String,
    pub uploader: Option<String>,
    pub audio_quality: AudioQuality,
}

impl PartialEq for PendingHydration {
    fn eq(&self, other: &Self) -> bool {
        self.preset == other.preset
            && self.title == other.title
            && self.media_id == other.media_id
            && self.uploader == other.uploader
            && self.audio_quality == other.audio_quality
    }
}

impl Eq for PendingHydration {}

/// Kategori hasil gagal mesin unduhan cepat: dibatalkan oleh pengguna atau aman fallback ke `yt-dlp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FastDownloadError {
    Cancelled,
    FallbackToYtDlp(String),
}

/// Mem-parsing string batas kecepatan `yt-dlp` (mis. `"2M"`, `"500K"`, `"1.5M"`) menjadi byte/detik.
pub fn parse_rate_limit_bytes_per_sec(raw: Option<&str>) -> Option<u64> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }

    let upper = trimmed.to_ascii_uppercase();
    let (num_str, mult): (&str, f64) = if let Some(n) = upper.strip_suffix('G') {
        (n, 1024.0 * 1024.0 * 1024.0)
    } else if let Some(n) = upper.strip_suffix('M') {
        (n, 1024.0 * 1024.0)
    } else if let Some(n) = upper.strip_suffix('K') {
        (n, 1024.0)
    } else if let Some(n) = upper.strip_suffix('B') {
        (n, 1.0)
    } else {
        (upper.as_str(), 1.0)
    };

    let val: f64 = num_str.trim().parse().ok()?;
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    Some((val * mult).round() as u64)
}

/// Pembatas laju byte bersama lintas worker paralel (token bucket ringan tanpa busy-wait).
struct SharedRateLimiter {
    bytes_per_sec: u64,
    next_slot: Mutex<Instant>,
}

impl SharedRateLimiter {
    fn new(bytes_per_sec: u64) -> Self {
        Self {
            bytes_per_sec: bytes_per_sec.max(1024),
            next_slot: Mutex::new(Instant::now()),
        }
    }

    fn acquire(&self, bytes: usize, cancel: &AtomicBool) {
        if bytes == 0 || cancel.load(Ordering::Relaxed) {
            return;
        }
        let duration_ns = ((bytes as u128) * 1_000_000_000u128) / (self.bytes_per_sec as u128);
        let wait_until = {
            let mut guard = self.next_slot.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let base = if *guard > now { *guard } else { now };
            let next = base + Duration::from_nanos(duration_ns as u64);
            *guard = next;
            base
        };

        let now = Instant::now();
        if wait_until > now {
            let mut remaining = wait_until - now;
            while remaining > Duration::ZERO && !cancel.load(Ordering::Relaxed) {
                let slice = remaining.min(Duration::from_millis(25));
                std::thread::sleep(slice);
                remaining = remaining.saturating_sub(slice);
            }
        }
    }
}

/// Penjaga pembersihan otomatis berkas sementara `.part` bila tugas dibatalkan atau gagal.
struct TempFileGuard {
    paths: Vec<PathBuf>,
    disarmed: bool,
}

impl TempFileGuard {
    fn new(paths: Vec<PathBuf>) -> Self {
        Self {
            paths,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            for p in &self.paths {
                let _ = fs::remove_file(p);
            }
        }
    }
}

/// Menyusun rencana worker & daftar chunk progresif (ramp-up + ekor halus 1 MiB):
/// - 2 chunk pertama berukuran kecil (`256 KiB`) agar byte pertama langsung tiba dalam ~15-30 ms.
/// - 4 chunk berikutnya `1 MiB`, bagian tengah `2-4 MiB` dibagi merata lintas hingga 24 worker.
/// - 16 MiB terakhir pada berkas besar dipecah ke `1 MiB` agar seluruh worker selesai bersamaan
///   tanpa menyisakan satu chunk besar lambat di ujung 99%.
fn build_progressive_chunks(total_bytes: u64) -> (usize, Vec<(u64, u64)>) {
    if total_bytes < 512 * 1024 {
        return (1, vec![(0, total_bytes.saturating_sub(1))]);
    }

    let workers = if total_bytes >= 24 * 1024 * 1024 {
        MAX_WORKERS_PER_STREAM
    } else if total_bytes >= 8 * 1024 * 1024 {
        16
    } else if total_bytes >= 2 * 1024 * 1024 {
        8
    } else {
        4
    };

    let mut chunks = Vec::new();
    let mut cursor = 0u64;

    if total_bytes >= 2 * 1024 * 1024 {
        let ramp_sizes: [u64; 6] = [
            256 * 1024,
            256 * 1024,
            1024 * 1024,
            1024 * 1024,
            1024 * 1024,
            1024 * 1024,
        ];
        for sz in ramp_sizes {
            if cursor >= total_bytes {
                break;
            }
            let end = (cursor + sz - 1).min(total_bytes - 1);
            chunks.push((cursor, end));
            cursor = end + 1;
        }
        let sustained_chunk = if total_bytes >= 24 * 1024 * 1024 {
            LARGE_FILE_CHUNK_BYTES
        } else {
            SUSTAINED_CHUNK_BYTES
        };
        let tail_start = if total_bytes >= 16 * 1024 * 1024 {
            total_bytes.saturating_sub(TAIL_ZONE_BYTES)
        } else {
            total_bytes
        };
        let micro_tail_start = if total_bytes >= 8 * 1024 * 1024 {
            total_bytes.saturating_sub(MICRO_TAIL_ZONE_BYTES)
        } else {
            total_bytes
        };
        while cursor < total_bytes {
            let step = if cursor >= micro_tail_start {
                MICRO_TAIL_CHUNK_BYTES
            } else if cursor >= tail_start {
                TAIL_CHUNK_BYTES
            } else {
                sustained_chunk
            };
            let end = (cursor + step - 1).min(total_bytes - 1);
            chunks.push((cursor, end));
            cursor = end + 1;
        }
    } else {
        let step = total_bytes.div_ceil(workers as u64).max(192 * 1024);
        while cursor < total_bytes {
            let end = (cursor + step - 1).min(total_bytes - 1);
            chunks.push((cursor, end));
            cursor = end + 1;
        }
    }

    let effective_workers = workers.min(chunks.len()).max(1);
    (effective_workers, chunks)
}

/// Membuka berkas untuk penulisan paralel dengan `FILE_SHARE_READ | WRITE | DELETE` di Windows
/// agar rename atomik / FFmpeg remux langsung berjalan tanpa terhalang handle worker pembalap.
fn open_parallel_write_file(path: &Path, create_truncate: bool) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true);
    if create_truncate {
        opts.create(true).truncate(true);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ (1) | FILE_SHARE_WRITE (2) | FILE_SHARE_DELETE (4)
        opts.share_mode(0x0000_0007);
    }
    opts.open(path)
}

/// Menulis seluruh buffer ke offset berkas secara aman tanpa memindahkan cursor (lock-free lintas OS).
fn write_all_at(file: &File, mut offset: u64, mut buf: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::FileExt;
    #[cfg(windows)]
    use std::os::windows::fs::FileExt;

    while !buf.is_empty() {
        #[cfg(windows)]
        let written = file.seek_write(buf, offset)?;
        #[cfg(unix)]
        let written = file.write_at(buf, offset)?;

        if written == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write bytes to disk",
            ));
        }
        offset = offset.saturating_add(written as u64);
        buf = &buf[written..];
    }
    Ok(())
}

/// Menjalankan satu rencana unduhan cepat murni Rust dengan progress real-time dan pembatalan instan.
#[allow(clippy::too_many_arguments)]
pub async fn run_fast_download(
    task_id: &str,
    plan: &FastDownloadPlan,
    output_dir: &str,
    ffmpeg_location: Option<&Path>,
    proxy_url: Option<&str>,
    rate_limit: Option<&str>,
    sink: &dyn DownloadEventSink,
    cancel_token: Option<CancelToken>,
) -> Result<DownloadExecutionOutcome, FastDownloadError> {
    if cancel_token.as_ref().is_some_and(CancelToken::is_cancelled) {
        return Err(FastDownloadError::Cancelled);
    }

    #[cfg(target_os = "android")]
    let work_dir_buf = crate::core::android_bridge::android_staging_dir();
    #[cfg(not(target_os = "android"))]
    let work_dir_buf = {
        let p = PathBuf::from(output_dir.trim());
        if output_dir.trim().is_empty() || !p.is_dir() {
            return Err(FastDownloadError::FallbackToYtDlp(
                "Folder tujuan belum siap.".to_string(),
            ));
        }
        p
    };
    let out_dir_path = work_dir_buf.as_path();

    // Validasi kebutuhan FFmpeg sebelum mulai mengunduh (di Android memakai `libmediandk.so` bawaan OS)
    #[cfg(target_os = "android")]
    let _ = ffmpeg_location;
    #[cfg(not(target_os = "android"))]
    let ffmpeg_exe = match &plan.mode {
        FastDownloadMode::SingleStream { .. } | FastDownloadMode::PhotoAlbum { .. } => None,
        FastDownloadMode::DualStreamRemux { .. } | FastDownloadMode::AudioTranscode { .. } => {
            let Some(ff) = ffmpeg_location else {
                return Err(FastDownloadError::FallbackToYtDlp(
                    "FFmpeg tidak ditemukan untuk remux/transcode langsung.".to_string(),
                ));
            };
            Some(resolve_ffmpeg_executable(ff))
        }
    };

    let output_ext = match &plan.mode {
        FastDownloadMode::SingleStream { output_ext, .. }
        | FastDownloadMode::DualStreamRemux { output_ext, .. }
        | FastDownloadMode::AudioTranscode { output_ext, .. } => output_ext.as_str(),
        FastDownloadMode::PhotoAlbum { items } => items
            .first()
            .map(|item| item.output_ext.as_str())
            .unwrap_or("jpg"),
    };

    let clean_stem = sanitize_filename_stem(&plan.filename_stem);

    let safe_task_tag: String = task_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();

    let downloaded_bytes = Arc::new(AtomicU64::new(0));
    let total_bytes_shared = Arc::new(AtomicU64::new(match &plan.mode {
        FastDownloadMode::SingleStream { stream, .. } => stream.filesize_bytes.unwrap_or(0),
        FastDownloadMode::DualStreamRemux { video, audio, .. } => video
            .filesize_bytes
            .unwrap_or(0)
            .saturating_add(audio.filesize_bytes.unwrap_or(0)),
        FastDownloadMode::AudioTranscode { audio, .. } => audio.filesize_bytes.unwrap_or(0),
        FastDownloadMode::PhotoAlbum { items } => {
            items.iter().filter_map(|i| i.stream.filesize_bytes).sum()
        }
    }));
    let album_slide_milli: Option<Arc<Vec<AtomicU64>>> = match &plan.mode {
        FastDownloadMode::PhotoAlbum { items } if !items.is_empty() => Some(Arc::new(
            (0..items.len()).map(|_| AtomicU64::new(0)).collect(),
        )),
        _ => None,
    };
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let rate_limiter =
        parse_rate_limit_bytes_per_sec(rate_limit).map(|bps| Arc::new(SharedRateLimiter::new(bps)));

    // Jembatan CancelToken -> AtomicBool agar worker blocking langsung berhenti dalam < 10 ms
    let cancel_watcher = cancel_token.clone().map(|mut token| {
        let flag = Arc::clone(&cancel_flag);
        tokio::spawn(async move {
            token.cancelled().await;
            flag.store(true, Ordering::Relaxed);
        })
    });

    // Pemancar progress real-time super responsif: bangun seketika saat byte pertama tiba
    // (0 ms delay) lalu mengalir mulus 33 FPS (setiap 30 ms).
    let progress_done = Arc::new(AtomicBool::new(false));
    let first_byte_notified = Arc::new(AtomicBool::new(false));
    let first_byte_wake = Arc::new(Notify::new());
    let progress_task = {
        let dl_counter = Arc::clone(&downloaded_bytes);
        let tot_counter = Arc::clone(&total_bytes_shared);
        let slide_milli = album_slide_milli.clone();
        let done_flag = Arc::clone(&progress_done);
        let cancel_f = Arc::clone(&cancel_flag);
        let wake = Arc::clone(&first_byte_wake);
        let tid = task_id.to_string();
        let (ptx, prx) = tokio::sync::mpsc::unbounded_channel::<DownloadProgress>();
        let ticker = tokio::spawn(async move {
            let started = Instant::now();
            let mut speed_window: VecDeque<(Instant, u64)> = VecDeque::with_capacity(24);
            speed_window.push_back((started, 0));
            let mut last_sample_time = started;
            let mut smoothed_speed: f64 = 0.0;
            let mut peak_percent: f64 = 0.0;
            let mut peak_downloaded: u64 = 0;
            let mut waited_first_byte = false;

            while !done_flag.load(Ordering::Relaxed) && !cancel_f.load(Ordering::Relaxed) {
                if !waited_first_byte {
                    waited_first_byte = true;
                    tokio::select! {
                        _ = wake.notified() => {}
                        _ = tokio::time::sleep(Duration::from_millis(30)) => {}
                    }
                } else {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
                if done_flag.load(Ordering::Relaxed) || cancel_f.load(Ordering::Relaxed) {
                    break;
                }
                let now = Instant::now();
                let dl = dl_counter.load(Ordering::Relaxed);
                let tot = tot_counter.load(Ordering::Relaxed);

                // Jendela bergulir 1,0 detik agar pembacaan kecepatan real-time tetap stabil dan
                // tidak anjlok palsu ke KB/dtk akibat jeda paket sesaat 150 ms.
                if now.duration_since(last_sample_time) >= Duration::from_millis(60) {
                    speed_window.push_back((now, dl));
                    last_sample_time = now;
                    while speed_window.len() > 2
                        && now.duration_since(speed_window.front().unwrap().0)
                            > Duration::from_secs(1)
                    {
                        speed_window.pop_front();
                    }
                    if let Some(&(old_t, old_b)) = speed_window.front() {
                        let win_dt = now.duration_since(old_t).as_secs_f64();
                        if win_dt >= 0.18 {
                            let win_speed = dl.saturating_sub(old_b) as f64 / win_dt;
                            smoothed_speed = if smoothed_speed <= 0.0 {
                                win_speed
                            } else {
                                smoothed_speed * 0.35 + win_speed * 0.65
                            };
                        }
                    }
                }

                let elapsed = now.duration_since(started).as_secs_f64().max(0.05);
                let effective_speed = if smoothed_speed > 0.0 {
                    smoothed_speed
                } else {
                    dl as f64 / elapsed
                };
                let speed_bps = (effective_speed > 1.0).then_some(effective_speed.round() as u64);

                let (raw_percent, total_opt, eta_opt) = if let Some(ref slides) = slide_milli {
                    let sum_milli: u64 = slides.iter().map(|a| a.load(Ordering::Relaxed)).sum();
                    let pct = ((sum_milli as f64) / (slides.len() as f64 * 10.0)).clamp(0.0, 99.9);
                    let est_total = if tot > 0 { Some(tot) } else { None };
                    let eta = if (5.0..99.9).contains(&pct) {
                        let rem_sec = (elapsed * (100.0 - pct) / pct).ceil() as u64;
                        Some(rem_sec)
                    } else {
                        None
                    };
                    (pct, est_total, eta)
                } else if tot > 0 {
                    let pct = ((dl as f64 / tot as f64) * 100.0).clamp(0.0, 99.9);
                    let remaining = tot.saturating_sub(dl);
                    let eta = speed_bps.filter(|&s| s > 0).map(|s| remaining.div_ceil(s));
                    (pct, Some(tot), eta)
                } else {
                    (0.0, None, None)
                };

                // Jamin bar progres & byte terunduh selalu maju (monotonik) tanpa pernah melompat mundur.
                let percent = raw_percent.max(peak_percent);
                peak_percent = percent;
                let reported_dl = dl.max(peak_downloaded);
                peak_downloaded = reported_dl;

                let _ = ptx.send(DownloadProgress {
                    task_id: tid.clone(),
                    percent,
                    downloaded_bytes: reported_dl,
                    total_bytes: total_opt,
                    speed_bytes_per_sec: speed_bps,
                    eta_seconds: eta_opt,
                });
            }
        });
        (ticker, prx)
    };
    let (progress_ticker, mut progress_rx) = progress_task;

    let (_active_guard, active_count) = ActiveDownloadGuard::enter();
    let (video_worker_cap, audio_worker_cap) = adaptive_worker_caps(active_count);
    let proxy_owned = proxy_url.map(ToString::to_string);

    let download_result: Result<(String, u64), FastDownloadError> = match &plan.mode {
        FastDownloadMode::SingleStream { stream, .. } => {
            let part_path = out_dir_path.join(format!(".simpan-{safe_task_tag}.part"));
            let mut guard = TempFileGuard::new(vec![part_path.clone()]);

            let dl_fut = download_stream_parallel(
                stream.clone(),
                part_path.clone(),
                proxy_owned.clone(),
                video_worker_cap,
                Arc::clone(&downloaded_bytes),
                Arc::clone(&total_bytes_shared),
                true,
                Arc::clone(&cancel_flag),
                rate_limiter.clone(),
                Arc::clone(&first_byte_notified),
                Arc::clone(&first_byte_wake),
            );

            let res = drive_with_progress(dl_fut, &mut progress_rx, sink).await;
            progress_done.store(true, Ordering::Relaxed);
            first_byte_wake.notify_waiters();
            let _ = progress_ticker.await;

            match res {
                Ok(()) => {
                    if cancel_flag.load(Ordering::Relaxed) {
                        Err(FastDownloadError::Cancelled)
                    } else {
                        let file_size = fs::metadata(&part_path)
                            .map(|m| m.len())
                            .unwrap_or_else(|_| downloaded_bytes.load(Ordering::Relaxed));
                        let final_target = finalize_downloaded_artifact(
                            &part_path,
                            out_dir_path,
                            &clean_stem,
                            output_ext,
                        )?;
                        guard.disarm();
                        Ok((final_target, file_size))
                    }
                }
                Err(e) => Err(e),
            }
        }
        FastDownloadMode::DualStreamRemux { video, audio, .. } => {
            let video_part = out_dir_path.join(format!(
                ".simpan-{safe_task_tag}-v.{}",
                video.extension.as_str()
            ));
            let audio_part = out_dir_path.join(format!(
                ".simpan-{safe_task_tag}-a.{}",
                audio.extension.as_str()
            ));
            let remux_tmp = out_dir_path.join(format!(".simpan-{safe_task_tag}-out.{output_ext}"));
            let mut guard = TempFileGuard::new(vec![
                video_part.clone(),
                audio_part.clone(),
                remux_tmp.clone(),
            ]);

            let v_fut = download_stream_parallel(
                video.clone(),
                video_part.clone(),
                proxy_owned.clone(),
                video_worker_cap,
                Arc::clone(&downloaded_bytes),
                Arc::clone(&total_bytes_shared),
                false,
                Arc::clone(&cancel_flag),
                rate_limiter.clone(),
                Arc::clone(&first_byte_notified),
                Arc::clone(&first_byte_wake),
            );
            let a_fut = download_stream_parallel(
                audio.clone(),
                audio_part.clone(),
                proxy_owned.clone(),
                audio_worker_cap,
                Arc::clone(&downloaded_bytes),
                Arc::clone(&total_bytes_shared),
                false,
                Arc::clone(&cancel_flag),
                rate_limiter.clone(),
                Arc::clone(&first_byte_notified),
                Arc::clone(&first_byte_wake),
            );

            // Unduh Video & Audio BERSAMAAN secara simultan!
            let both_fut = async move {
                tokio::try_join!(v_fut, a_fut)?;
                Ok::<(), FastDownloadError>(())
            };

            let res = drive_with_progress(both_fut, &mut progress_rx, sink).await;
            progress_done.store(true, Ordering::Relaxed);
            first_byte_wake.notify_waiters();
            let _ = progress_ticker.await;

            match res {
                Ok(()) => {
                    if cancel_flag.load(Ordering::Relaxed) {
                        Err(FastDownloadError::Cancelled)
                    } else {
                        let dl_final = downloaded_bytes.load(Ordering::Relaxed);
                        sink.on_progress(DownloadProgress {
                            task_id: task_id.to_string(),
                            percent: 100.0,
                            downloaded_bytes: dl_final,
                            total_bytes: Some(dl_final),
                            speed_bytes_per_sec: None,
                            eta_seconds: Some(0),
                        });
                        #[cfg(target_os = "android")]
                        {
                            sink.on_status(DownloadStatusEvent {
                                task_id: task_id.to_string(),
                                status: DownloadStatus::Muxing,
                                output_path: None,
                                error_message: None,
                                postprocessor: Some("Android MediaMuxer".to_string()),
                            });
                            let vp = video_part.clone();
                            let ap = audio_part.clone();
                            let op = remux_tmp.clone();
                            let cf = Arc::clone(&cancel_flag);
                            let mux_res = tokio::task::spawn_blocking(move || {
                                crate::core::engine::android_muxer::remux_mp4_native(
                                    &vp, &ap, &op, &cf,
                                )
                            })
                            .await
                            .map_err(|e| {
                                FastDownloadError::FallbackToYtDlp(format!(
                                    "Worker MediaMuxer gagal: {e}"
                                ))
                            })?;
                            if let Err(msg) = mux_res {
                                if cancel_flag.load(Ordering::Relaxed) {
                                    return Err(FastDownloadError::Cancelled);
                                }
                                return Err(FastDownloadError::FallbackToYtDlp(msg));
                            }
                        }
                        #[cfg(not(target_os = "android"))]
                        {
                            sink.on_status(DownloadStatusEvent {
                                task_id: task_id.to_string(),
                                status: DownloadStatus::Muxing,
                                output_path: None,
                                error_message: None,
                                postprocessor: Some("FFmpeg Fast Remux".to_string()),
                            });

                            let ff = ffmpeg_exe.as_ref().unwrap();
                            run_ffmpeg_remux(
                                ff,
                                &video_part,
                                &audio_part,
                                &remux_tmp,
                                cancel_token.clone(),
                            )
                            .await?;
                        }

                        let _ = fs::remove_file(&video_part);
                        let _ = fs::remove_file(&audio_part);
                        let file_size = fs::metadata(&remux_tmp)
                            .map(|m| m.len())
                            .unwrap_or_else(|_| downloaded_bytes.load(Ordering::Relaxed));
                        let final_target = finalize_downloaded_artifact(
                            &remux_tmp,
                            out_dir_path,
                            &clean_stem,
                            output_ext,
                        )?;
                        guard.disarm();
                        Ok((final_target, file_size))
                    }
                }
                Err(e) => Err(e),
            }
        }
        FastDownloadMode::AudioTranscode {
            audio,
            output_ext,
            quality_arg,
            title,
            artist,
        } => {
            let audio_part = out_dir_path.join(format!(
                ".simpan-{safe_task_tag}-a.{}",
                audio.extension.as_str()
            ));
            let audio_out_tmp =
                out_dir_path.join(format!(".simpan-{safe_task_tag}-out.{output_ext}"));
            let mut guard = TempFileGuard::new(vec![audio_part.clone(), audio_out_tmp.clone()]);

            let a_fut = download_stream_parallel(
                audio.clone(),
                audio_part.clone(),
                proxy_owned.clone(),
                video_worker_cap,
                Arc::clone(&downloaded_bytes),
                Arc::clone(&total_bytes_shared),
                true,
                Arc::clone(&cancel_flag),
                rate_limiter.clone(),
                Arc::clone(&first_byte_notified),
                Arc::clone(&first_byte_wake),
            );

            let res = drive_with_progress(a_fut, &mut progress_rx, sink).await;
            progress_done.store(true, Ordering::Relaxed);
            first_byte_wake.notify_waiters();
            let _ = progress_ticker.await;

            match res {
                Ok(()) => {
                    if cancel_flag.load(Ordering::Relaxed) {
                        Err(FastDownloadError::Cancelled)
                    } else {
                        let dl_final = downloaded_bytes.load(Ordering::Relaxed);
                        sink.on_progress(DownloadProgress {
                            task_id: task_id.to_string(),
                            percent: 100.0,
                            downloaded_bytes: dl_final,
                            total_bytes: Some(dl_final),
                            speed_bytes_per_sec: None,
                            eta_seconds: Some(0),
                        });
                        #[cfg(target_os = "android")]
                        {
                            let _ = (output_ext, quality_arg, title, artist, &audio_out_tmp);
                            let native_ext = if audio.extension.trim().is_empty() {
                                "m4a"
                            } else {
                                audio.extension.as_str()
                            };
                            let file_size = fs::metadata(&audio_part)
                                .map(|m| m.len())
                                .unwrap_or_else(|_| downloaded_bytes.load(Ordering::Relaxed));
                            let final_target = finalize_downloaded_artifact(
                                &audio_part,
                                out_dir_path,
                                &clean_stem,
                                native_ext,
                            )?;
                            guard.disarm();
                            Ok((final_target, file_size))
                        }
                        #[cfg(not(target_os = "android"))]
                        {
                            sink.on_status(DownloadStatusEvent {
                                task_id: task_id.to_string(),
                                status: DownloadStatus::Muxing,
                                output_path: None,
                                error_message: None,
                                postprocessor: Some("FFmpeg Audio".to_string()),
                            });

                            let ff = ffmpeg_exe.as_ref().unwrap();
                            run_ffmpeg_audio_transcode(
                                ff,
                                &audio_part,
                                &audio_out_tmp,
                                output_ext,
                                quality_arg,
                                title.as_deref(),
                                artist.as_deref(),
                                cancel_token.clone(),
                            )
                            .await?;

                            let _ = fs::remove_file(&audio_part);
                            let file_size = fs::metadata(&audio_out_tmp)
                                .map(|m| m.len())
                                .unwrap_or_else(|_| downloaded_bytes.load(Ordering::Relaxed));
                            let final_target = finalize_downloaded_artifact(
                                &audio_out_tmp,
                                out_dir_path,
                                &clean_stem,
                                output_ext,
                            )?;
                            guard.disarm();
                            Ok((final_target, file_size))
                        }
                    }
                }
                Err(e) => Err(e),
            }
        }
        FastDownloadMode::PhotoAlbum { items } => {
            let slides_arc = album_slide_milli
                .clone()
                .unwrap_or_else(|| Arc::new(Vec::new()));
            let album_fut = download_photo_album_parallel(
                items.clone(),
                out_dir_path.to_path_buf(),
                safe_task_tag.clone(),
                proxy_owned.clone(),
                Arc::clone(&downloaded_bytes),
                Arc::clone(&total_bytes_shared),
                slides_arc,
                Arc::clone(&cancel_flag),
                rate_limiter.clone(),
                Arc::clone(&first_byte_notified),
                Arc::clone(&first_byte_wake),
            );
            let res = drive_with_progress(album_fut, &mut progress_rx, sink).await;
            progress_done.store(true, Ordering::Relaxed);
            first_byte_wake.notify_waiters();
            let _ = progress_ticker.await;
            match res {
                Ok((first_target, all_targets, total_size)) => {
                    sink.on_album_saved(task_id, all_targets);
                    Ok((first_target, total_size))
                }
                Err(err) => Err(err),
            }
        }
    };

    if let Some(watcher) = cancel_watcher {
        watcher.abort();
    }

    match download_result {
        Ok((out_str, final_size)) => {
            sink.on_progress(DownloadProgress {
                task_id: task_id.to_string(),
                percent: 100.0,
                downloaded_bytes: final_size,
                total_bytes: Some(final_size),
                speed_bytes_per_sec: None,
                eta_seconds: Some(0),
            });
            sink.on_status(DownloadStatusEvent {
                task_id: task_id.to_string(),
                status: DownloadStatus::Completed,
                output_path: Some(out_str.clone()),
                error_message: None,
                postprocessor: None,
            });
            Ok(DownloadExecutionOutcome {
                task_id: task_id.to_string(),
                status: DownloadStatus::Completed,
                output_path: Some(out_str),
                error_message: None,
            })
        }
        Err(e) => Err(e),
    }
}

fn finalize_downloaded_artifact(
    temp_path: &Path,
    out_dir_path: &Path,
    clean_stem: &str,
    ext: &str,
) -> Result<String, FastDownloadError> {
    #[cfg(target_os = "android")]
    {
        let _ = out_dir_path;
        crate::core::android_bridge::android_publish_to_downloads(temp_path, clean_stem, ext)
            .map_err(FastDownloadError::FallbackToYtDlp)
    }
    #[cfg(not(target_os = "android"))]
    {
        finalize_unique_temp_file(temp_path, out_dir_path, clean_stem, ext)
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|err| {
                FastDownloadError::FallbackToYtDlp(format!(
                    "Gagal memindahkan hasil unduhan: {err}"
                ))
            })
    }
}

/// Mengunduh beberapa foto slide secara paralel (hingga 6 worker Keep-Alive serentak) dalam
/// 1 tugas tunggal sehingga beranda tetap bersih 1 kartu album dan seluruh slide selesai sangat cepat.
#[allow(clippy::too_many_arguments)]
async fn download_photo_album_parallel(
    items: Vec<AlbumPhotoItem>,
    out_dir_path: PathBuf,
    safe_task_tag: String,
    proxy_url: Option<String>,
    downloaded_bytes: Arc<AtomicU64>,
    total_bytes_shared: Arc<AtomicU64>,
    slide_milli: Arc<Vec<AtomicU64>>,
    cancel_flag: Arc<AtomicBool>,
    rate_limiter: Option<Arc<SharedRateLimiter>>,
    first_byte_notified: Arc<AtomicBool>,
    first_byte_wake: Arc<Notify>,
) -> Result<(String, Vec<String>, u64), FastDownloadError> {
    if items.is_empty() {
        return Err(FastDownloadError::FallbackToYtDlp(
            "Daftar foto album kosong.".to_string(),
        ));
    }

    tokio::task::spawn_blocking(move || {
        let total_items = items.len();
        let worker_count = total_items.min(6);
        let agent = shared_download_agent(proxy_url.as_deref());
        let next_idx = Arc::new(AtomicUsize::new(0));
        let abort_flag = Arc::new(AtomicBool::new(false));
        type AlbumSlideSlot = Option<(String, u64)>;
        let results: Arc<Mutex<Vec<AlbumSlideSlot>>> =
            Arc::new(Mutex::new(vec![None; total_items]));
        let first_err: Arc<Mutex<Option<FastDownloadError>>> = Arc::new(Mutex::new(None));
        let items_arc = Arc::new(items);

        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                let agent = agent.clone();
                let next_idx = Arc::clone(&next_idx);
                let abort_flag = Arc::clone(&abort_flag);
                let results = Arc::clone(&results);
                let first_err = Arc::clone(&first_err);
                let items_arc = Arc::clone(&items_arc);
                let out_dir = out_dir_path.clone();
                let tag = safe_task_tag.clone();
                let dl_bytes = Arc::clone(&downloaded_bytes);
                let tot_bytes = Arc::clone(&total_bytes_shared);
                let slide_milli = Arc::clone(&slide_milli);
                let cancel_flag = Arc::clone(&cancel_flag);
                let rate_limiter = rate_limiter.clone();
                let first_byte_notified = Arc::clone(&first_byte_notified);
                let first_byte_wake = Arc::clone(&first_byte_wake);

                scope.spawn(move || loop {
                    if cancel_flag.load(Ordering::Relaxed) || abort_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= total_items {
                        break;
                    }
                    let item = &items_arc[idx];
                    let part_path = out_dir.join(format!(".simpan-{tag}-p{idx:03}.part"));
                    let mut guard = TempFileGuard::new(vec![part_path.clone()]);

                    match download_single_album_photo(
                        &agent,
                        item,
                        &part_path,
                        idx,
                        &dl_bytes,
                        &tot_bytes,
                        &slide_milli,
                        &cancel_flag,
                        &abort_flag,
                        rate_limiter.as_deref(),
                        &first_byte_notified,
                        &first_byte_wake,
                    ) {
                        Ok(file_size) => {
                            if cancel_flag.load(Ordering::Relaxed) {
                                break;
                            }
                            let clean_item_stem = sanitize_filename_stem(&item.filename_stem);
                            match finalize_downloaded_artifact(
                                &part_path,
                                &out_dir,
                                &clean_item_stem,
                                &item.output_ext,
                            ) {
                                Ok(final_target) => {
                                    guard.disarm();
                                    if let Some(slot) = slide_milli.get(idx) {
                                        slot.store(1000, Ordering::Relaxed);
                                    }
                                    if let Ok(mut vec_guard) = results.lock() {
                                        vec_guard[idx] = Some((final_target, file_size));
                                    }
                                }
                                Err(err) => {
                                    abort_flag.store(true, Ordering::Relaxed);
                                    if let Ok(mut e) = first_err.lock() {
                                        if e.is_none() {
                                            *e = Some(err);
                                        }
                                    }
                                    break;
                                }
                            }
                        }
                        Err(err) => {
                            abort_flag.store(true, Ordering::Relaxed);
                            if let Ok(mut e) = first_err.lock() {
                                if e.is_none() {
                                    *e = Some(err);
                                }
                            }
                            break;
                        }
                    }
                });
            }
        });

        if cancel_flag.load(Ordering::Relaxed) {
            return Err(FastDownloadError::Cancelled);
        }
        if let Ok(mut err_guard) = first_err.lock() {
            if let Some(err) = err_guard.take() {
                return Err(err);
            }
        }

        let collected = results
            .lock()
            .map_err(|_| FastDownloadError::FallbackToYtDlp("Kunci hasil album rusak.".into()))?;
        let mut first_target: Option<String> = None;
        let mut all_targets: Vec<String> = Vec::with_capacity(total_items);
        let mut total_size: u64 = 0;
        for entry in collected.iter().flatten() {
            if first_target.is_none() {
                first_target = Some(entry.0.clone());
            }
            all_targets.push(entry.0.clone());
            total_size = total_size.saturating_add(entry.1);
        }

        let target = first_target.ok_or_else(|| {
            FastDownloadError::FallbackToYtDlp(
                "Tidak ada foto album yang berhasil disimpan.".into(),
            )
        })?;
        Ok((target, all_targets, total_size))
    })
    .await
    .map_err(|e| FastDownloadError::FallbackToYtDlp(format!("Worker album gagal: {e}")))?
}

#[allow(clippy::too_many_arguments)]
fn download_single_album_photo(
    agent: &ureq::Agent,
    item: &AlbumPhotoItem,
    part_path: &Path,
    idx: usize,
    downloaded_bytes: &AtomicU64,
    total_bytes_shared: &AtomicU64,
    slide_milli: &[AtomicU64],
    cancel_flag: &AtomicBool,
    abort_flag: &AtomicBool,
    rate_limiter: Option<&SharedRateLimiter>,
    first_byte_notified: &AtomicBool,
    first_byte_wake: &Notify,
) -> Result<u64, FastDownloadError> {
    const MAX_SLIDE_RETRIES: usize = 3;

    for attempt in 0..=MAX_SLIDE_RETRIES {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err(FastDownloadError::Cancelled);
        }
        if abort_flag.load(Ordering::Relaxed) {
            return Err(FastDownloadError::Cancelled);
        }

        let mut req = agent
            .get(&item.stream.url)
            .header(
                "Accept",
                "image/jpeg,image/png,image/webp,image/*,*/*;q=0.8",
            )
            .header("Accept-Encoding", "identity");
        for (k, v) in &item.stream.http_headers {
            if !k.eq_ignore_ascii_case("accept-encoding") {
                req = req.header(k, v);
            }
        }

        let resp = match req.call() {
            Ok(r) => r,
            Err(err) => {
                if attempt < MAX_SLIDE_RETRIES && !cancel_flag.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(150 * (attempt + 1) as u64));
                    continue;
                }
                return Err(FastDownloadError::FallbackToYtDlp(format!(
                    "Gagal mengunduh slide {}: {err}",
                    idx + 1
                )));
            }
        };

        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            if attempt < MAX_SLIDE_RETRIES && !cancel_flag.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(150 * (attempt + 1) as u64));
                continue;
            }
            return Err(FastDownloadError::FallbackToYtDlp(format!(
                "Server foto mengembalikan status HTTP {status} pada slide {}",
                idx + 1
            )));
        }

        let content_len = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&n| n > 0);
        if item.stream.filesize_bytes.is_none() {
            if let Some(len) = content_len {
                total_bytes_shared.fetch_add(len, Ordering::Relaxed);
            }
        }

        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(part_path)
            .map_err(|e| {
                FastDownloadError::FallbackToYtDlp(format!("Gagal membuat berkas sementara: {e}"))
            })?;

        let mut reader = resp.into_body().into_reader();
        let mut buf = vec![0u8; READ_BUF_BYTES];
        let mut written = 0u64;
        let mut read_err: Option<String> = None;

        loop {
            if cancel_flag.load(Ordering::Relaxed) {
                return Err(FastDownloadError::Cancelled);
            }
            if abort_flag.load(Ordering::Relaxed) {
                return Err(FastDownloadError::Cancelled);
            }
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if let Some(limiter) = rate_limiter {
                        limiter.acquire(n, cancel_flag);
                    }
                    use std::io::Write;
                    if let Err(e) = file.write_all(&buf[..n]) {
                        read_err = Some(e.to_string());
                        break;
                    }
                    written = written.saturating_add(n as u64);
                    downloaded_bytes.fetch_add(n as u64, Ordering::Relaxed);
                    if let Some(slot) = slide_milli.get(idx) {
                        let m = if let Some(len) = content_len {
                            ((written.saturating_mul(950)) / len.max(1)).min(950)
                        } else {
                            (written / 1024).clamp(100, 900)
                        };
                        slot.store(m, Ordering::Relaxed);
                    }
                    if !first_byte_notified.swap(true, Ordering::Relaxed) {
                        first_byte_wake.notify_waiters();
                    }
                }
                Err(e) => {
                    read_err = Some(e.to_string());
                    break;
                }
            }
        }

        let size_ok = read_err.is_none()
            && written > 0
            && content_len.is_none_or(|expected| written == expected);
        if size_ok {
            return Ok(written);
        }

        if written > 0 {
            downloaded_bytes.fetch_sub(written, Ordering::Relaxed);
        }
        if let Some(slot) = slide_milli.get(idx) {
            slot.store(0, Ordering::Relaxed);
        }
        if attempt < MAX_SLIDE_RETRIES && !cancel_flag.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(150 * (attempt + 1) as u64));
            continue;
        }
        return Err(FastDownloadError::FallbackToYtDlp(read_err.unwrap_or_else(
            || format!("Slide {} tidak lengkap ({written} byte)", idx + 1),
        )));
    }

    Err(FastDownloadError::FallbackToYtDlp(
        "Gagal mengunduh slide foto.".to_string(),
    ))
}

/// Menjalankan future unduhan sambil terus meneruskan event progress dari ticker ke `sink`.
async fn drive_with_progress<F, T>(
    fut: F,
    progress_rx: &mut tokio::sync::mpsc::UnboundedReceiver<DownloadProgress>,
    sink: &dyn DownloadEventSink,
) -> T
where
    F: std::future::Future<Output = T>,
{
    tokio::pin!(fut);
    loop {
        tokio::select! {
            biased;
            res = &mut fut => {
                while let Ok(p) = progress_rx.try_recv() {
                    sink.on_progress(p);
                }
                return res;
            }
            maybe_p = progress_rx.recv() => {
                if let Some(p) = maybe_p {
                    sink.on_progress(p);
                }
            }
        }
    }
}

/// Mengekstrak total ukuran berkas asli dari header HTTP `Content-Range: bytes 0-0/<total>`.
fn parse_content_range_total(header_val: &str) -> Option<u64> {
    let total_str = header_val.trim().rsplit('/').next()?.trim();
    if total_str.is_empty() || total_str == "*" {
        return None;
    }
    total_str.parse::<u64>().ok().filter(|&n| n > 0)
}

/// Memeriksa dukungan HTTP 206 Range sekaligus ukuran asli (`Content-Length`) di server CDN
/// dalam 1 paket ringan `Range: bytes=0-0` di atas soket Keep-Alive bersama.
fn probe_remote_range_support(
    agent: &ureq::Agent,
    source: &DirectStreamSource,
    cancel_flag: &AtomicBool,
) -> Option<u64> {
    if cancel_flag.load(Ordering::Relaxed) {
        return None;
    }
    let mut req = agent
        .get(source.url.trim())
        .header("Range", "bytes=0-0")
        .header("Accept-Encoding", "identity");
    for (k, v) in &source.http_headers {
        if !k.eq_ignore_ascii_case("range") && !k.eq_ignore_ascii_case("accept-encoding") {
            req = req.header(k, v);
        }
    }
    let resp = req.call().ok()?;
    let status = resp.status().as_u16();
    if status != 206 {
        return None;
    }
    let total = resp
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range_total)?;
    // Habiskan 1 byte payload agar koneksi langsung kembali bersih ke pool Keep-Alive
    let mut sink = [0u8; 16];
    let _ = resp.into_body().into_reader().read(&mut sink);
    Some(total)
}

/// Mengunduh satu stream HTTP ke `dest_path` menggunakan hingga 16 worker Range paralel work-stealing
/// di atas berkas NTFS *sparse* (0 ms zero-fill stall) dan pool koneksi Keep-Alive bersama.
#[allow(clippy::too_many_arguments)]
async fn download_stream_parallel(
    source: DirectStreamSource,
    dest_path: PathBuf,
    proxy_url: Option<String>,
    worker_cap: usize,
    downloaded_bytes: Arc<AtomicU64>,
    total_bytes_shared: Arc<AtomicU64>,
    can_update_total: bool,
    cancel_flag: Arc<AtomicBool>,
    rate_limiter: Option<Arc<SharedRateLimiter>>,
    first_byte_notified: Arc<AtomicBool>,
    first_byte_wake: Arc<Notify>,
) -> Result<(), FastDownloadError> {
    if cancel_flag.load(Ordering::Relaxed) {
        return Err(FastDownloadError::Cancelled);
    }

    // Validasi URL HTTP/HTTPS
    let parsed = url::Url::parse(source.url.trim())
        .map_err(|_| FastDownloadError::FallbackToYtDlp("URL stream tidak valid.".to_string()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(FastDownloadError::FallbackToYtDlp(
            "Hanya stream HTTP/HTTPS yang didukung mesin cepat.".to_string(),
        ));
    }

    let is_image_stream = matches!(
        source.extension.trim().to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "png" | "webp"
    );

    let mut known_size = source.filesize_bytes.filter(|&s| s > 0);
    if known_size.is_none() && !is_image_stream && worker_cap > 1 {
        let probe_src = source.clone();
        let probe_proxy = proxy_url.clone();
        let probe_cancel = Arc::clone(&cancel_flag);
        if let Ok(Some(probed_total)) = tokio::task::spawn_blocking(move || {
            let agent = shared_download_agent(probe_proxy.as_deref());
            probe_remote_range_support(&agent, &probe_src, &probe_cancel)
        })
        .await
        {
            known_size = Some(probed_total);
            if can_update_total {
                total_bytes_shared.store(probed_total, Ordering::Relaxed);
            } else {
                total_bytes_shared.fetch_add(probed_total, Ordering::Relaxed);
            }
        }
        if cancel_flag.load(Ordering::Relaxed) {
            return Err(FastDownloadError::Cancelled);
        }
    }

    let (raw_workers, chunk_vec) = match known_size {
        Some(total) => build_progressive_chunks(total),
        None => (1, Vec::new()),
    };
    let worker_count = raw_workers.min(worker_cap.max(1));

    // Jika ukuran diketahui & layak paralel (>= 512 KiB): gunakan 4–16 worker HTTP Range work-stealing!
    if let Some(total) = known_size.filter(|_| worker_count > 1 && !chunk_vec.is_empty()) {
        // Pra-alokasi berkas target dengan mode SPARSE di Windows NTFS agar penulisan paralel
        // pada offset puluhan/ratusan MB tidak memicu synchronous zero-fill kernel stall!
        let prealloc = open_parallel_write_file(&dest_path, true).map_err(|e| {
            FastDownloadError::FallbackToYtDlp(format!("Gagal membuat berkas sementara: {e}"))
        })?;
        mark_file_sparse(&prealloc);
        prealloc.set_len(total).map_err(|e| {
            FastDownloadError::FallbackToYtDlp(format!("Gagal mengalokasikan berkas: {e}"))
        })?;
        let shared_file = Arc::new(prealloc);

        let initial_chunk_count = chunk_vec.len();
        let slots: Arc<RwLock<Vec<Arc<ChunkSlot>>>> = Arc::new(RwLock::new(
            chunk_vec
                .into_iter()
                .map(|(start, end)| Arc::new(ChunkSlot::new(start, end)))
                .collect(),
        ));
        let stream_started = Instant::now();
        let next_chunk = Arc::new(AtomicUsize::new(0));
        let remaining_chunks = Arc::new(AtomicUsize::new(initial_chunk_count));
        let tail_watchers = Arc::new(AtomicUsize::new(0));
        let stream_done_notify = Arc::new(Notify::new());
        let aborted_error: Arc<Mutex<Option<FastDownloadError>>> = Arc::new(Mutex::new(None));
        let abort_flag = Arc::new(AtomicBool::new(false));
        let stream_dl_bytes = Arc::new(AtomicU64::new(0));
        let recent_stream_bps = Arc::new(AtomicU64::new(0));
        let source_arc = Arc::new(source.clone());

        // Pengendali paralelisme adaptif (AIMD): mulai mulus di 10 worker agar jalur 20-50 Mbps
        // bebas bufferbloat, lalu bangunkan hingga 16 worker otomatis bila jalur mampu > 5,5 MB/dtk.
        let initial_workers = worker_count.clamp(1, BASE_WORKERS_PER_STREAM);
        let active_worker_limit = Arc::new(AtomicUsize::new(initial_workers));
        let scale_gate = Arc::new((Mutex::new(()), Condvar::new()));

        // Gunakan pool koneksi Keep-Alive persisten bersama + agen soket segar khusus eviksi & hedging
        let shared_agent = shared_download_agent(proxy_url.as_deref());
        let fresh_agent = build_fresh_socket_agent(proxy_url.as_deref());
        let mut handles = Vec::with_capacity(worker_count);
        for worker_idx in 0..worker_count {
            let slots_ref = Arc::clone(&slots);
            let next_ref = Arc::clone(&next_chunk);
            let rem_ref = Arc::clone(&remaining_chunks);
            let watchers_ref = Arc::clone(&tail_watchers);
            let done_notify_ref = Arc::clone(&stream_done_notify);
            let src_ref = Arc::clone(&source_arc);
            let file_ref = Arc::clone(&shared_file);
            let dl_ref = Arc::clone(&downloaded_bytes);
            let stream_dl_ref = Arc::clone(&stream_dl_bytes);
            let stream_bps_ref = Arc::clone(&recent_stream_bps);
            let cancel_ref = Arc::clone(&cancel_flag);
            let abort_ref = Arc::clone(&abort_flag);
            let err_ref = Arc::clone(&aborted_error);
            let agent = shared_agent.clone();
            let fresh = fresh_agent.clone();
            let limiter_ref = rate_limiter.clone();
            let fb_flag = Arc::clone(&first_byte_notified);
            let fb_wake = Arc::clone(&first_byte_wake);
            let limit_ref = Arc::clone(&active_worker_limit);
            let gate_ref = Arc::clone(&scale_gate);

            handles.push(tokio::task::spawn_blocking(move || {
                let mut buf = vec![0u8; READ_BUF_BYTES];
                let mut chunks_on_worker: usize = 0;

                loop {
                    if cancel_ref.load(Ordering::Relaxed)
                        || abort_ref.load(Ordering::Relaxed)
                        || rem_ref.load(Ordering::Acquire) == 0
                    {
                        return;
                    }

                    // Worker cadangan (10..16) tidur tanpa CPU/soket sampai pengendali adaptif
                    // membangunkannya saat jalur internet memiliki ruang > 5,5 MB/dtk.
                    if worker_idx >= limit_ref.load(Ordering::Acquire) {
                        let (lock, cvar) = &*gate_ref;
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while worker_idx >= limit_ref.load(Ordering::Acquire)
                            && !cancel_ref.load(Ordering::Relaxed)
                            && !abort_ref.load(Ordering::Relaxed)
                            && rem_ref.load(Ordering::Acquire) > 0
                        {
                            let (g, _) = cvar
                                .wait_timeout(guard, Duration::from_millis(250))
                                .unwrap_or_else(|e| e.into_inner());
                            guard = g;
                        }
                        continue;
                    }

                    let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                    let claimed_slot: Option<Arc<ChunkSlot>> = if idx < initial_chunk_count {
                        let slot = slots_ref
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(idx)
                            .cloned();
                        if let Some(ref s) = slot {
                            let elapsed_ms = (stream_started.elapsed().as_millis() as u64).max(1);
                            s.started_at_ms.store(elapsed_ms, Ordering::Relaxed);
                            s.last_progress_ms.store(elapsed_ms, Ordering::Relaxed);
                        }
                        slot
                    } else {
                        // Antrean awal habis: belah 2 sisa chunk aktif terbesar secara dinamis
                        // ala IDM agar semua worker tetap menyedot paralel hingga 99,9%!
                        let now_ms = (stream_started.elapsed().as_millis() as u64).max(1);
                        try_bisect_largest_active_slot(&slots_ref, &rem_ref, now_ms)
                    };

                    if let Some(slot) = claimed_slot {
                        chunks_on_worker += 1;
                        let rotate_conn =
                            chunks_on_worker.is_multiple_of(KEEP_ALIVE_ROTATE_EVERY_CHUNKS);
                        match download_single_chunk(
                            &agent,
                            &fresh,
                            &src_ref,
                            file_ref.as_ref(),
                            &slot,
                            stream_started,
                            rotate_conn,
                            &mut buf,
                            &dl_ref,
                            &stream_dl_ref,
                            &stream_bps_ref,
                            &rem_ref,
                            &done_notify_ref,
                            &cancel_ref,
                            &abort_ref,
                            limiter_ref.as_deref(),
                            &fb_flag,
                            &fb_wake,
                        ) {
                            Ok(()) => continue,
                            Err(err) => {
                                record_worker_error(&err_ref, &abort_ref, err);
                                done_notify_ref.notify_waiters();
                                let _g = gate_ref.0.lock().unwrap_or_else(|e| e.into_inner());
                                gate_ref.1.notify_all();
                                return;
                            }
                        }
                    }

                    // Semua chunk tersisa sudah < 256 KiB: hingga 6 worker siaga tetap memantau,
                    // membelah bila masih bisa, dan langsung membalap chunk lambat pada soket segar!
                    if watchers_ref.fetch_add(1, Ordering::AcqRel) >= 6 {
                        return;
                    }
                    while !cancel_ref.load(Ordering::Relaxed)
                        && !abort_ref.load(Ordering::Relaxed)
                        && rem_ref.load(Ordering::Acquire) > 0
                    {
                        let now_ms = (stream_started.elapsed().as_millis() as u64).max(1);
                        if let Some(bisected) =
                            try_bisect_largest_active_slot(&slots_ref, &rem_ref, now_ms)
                        {
                            if let Err(err) = download_single_chunk(
                                &agent,
                                &fresh,
                                &src_ref,
                                file_ref.as_ref(),
                                &bisected,
                                stream_started,
                                false,
                                &mut buf,
                                &dl_ref,
                                &stream_dl_ref,
                                &stream_bps_ref,
                                &rem_ref,
                                &done_notify_ref,
                                &cancel_ref,
                                &abort_ref,
                                limiter_ref.as_deref(),
                                &fb_flag,
                                &fb_wake,
                            ) {
                                record_worker_error(&err_ref, &abort_ref, err);
                                done_notify_ref.notify_waiters();
                                let _g = gate_ref.0.lock().unwrap_or_else(|e| e.into_inner());
                                gate_ref.1.notify_all();
                                return;
                            }
                            continue;
                        }
                        if let Some((straggler, frozen_end)) =
                            pick_straggler_slot(&slots_ref, now_ms)
                        {
                            let _ = hedge_straggler_chunk(
                                &fresh,
                                &src_ref,
                                file_ref.as_ref(),
                                &straggler,
                                frozen_end,
                                &mut buf,
                                &dl_ref,
                                &stream_dl_ref,
                                &rem_ref,
                                &done_notify_ref,
                                &cancel_ref,
                                &abort_ref,
                                limiter_ref.as_deref(),
                                &fb_flag,
                                &fb_wake,
                            );
                        } else {
                            std::thread::sleep(Duration::from_millis(60));
                        }
                    }
                    return;
                }
            }));
        }

        // Begitu seluruh chunk tuntas 100% (atau batal/error), langsung lanjut tanpa menunggu
        // koneksi zombie lambat yang sudah kalah balapan; sambil memantau throughput berkala
        // untuk menaikkan worker otomatis (10 -> 12 -> 14 -> 16) serta memberi acuan eviksi soket lambat.
        let all_done_fut = async {
            let mut last_probe = Instant::now();
            let mut last_bytes = 0u64;
            let mut last_bps_probe = Instant::now();
            let mut last_bps_bytes = 0u64;
            let mut prev_window_bps = 0.0_f64;
            let mut just_scaled_up = false;
            let mut scaling_locked = worker_count <= initial_workers;

            while remaining_chunks.load(Ordering::Acquire) > 0
                && !cancel_flag.load(Ordering::Relaxed)
                && !abort_flag.load(Ordering::Relaxed)
            {
                tokio::select! {
                    _ = stream_done_notify.notified() => {}
                    _ = tokio::time::sleep(Duration::from_millis(80)) => {}
                }

                if last_bps_probe.elapsed() >= Duration::from_millis(600) {
                    let now = Instant::now();
                    let cur_b = stream_dl_bytes.load(Ordering::Relaxed);
                    let dt = now.duration_since(last_bps_probe).as_secs_f64().max(0.1);
                    let inst = (cur_b.saturating_sub(last_bps_bytes) as f64 / dt).round() as u64;
                    let prev = recent_stream_bps.load(Ordering::Relaxed);
                    let smooth = if prev == 0 {
                        inst
                    } else {
                        (prev.saturating_mul(5) + inst.saturating_mul(5)) / 10
                    };
                    recent_stream_bps.store(smooth, Ordering::Relaxed);
                    last_bps_probe = now;
                    last_bps_bytes = cur_b;
                }

                if !scaling_locked && last_probe.elapsed() >= Duration::from_millis(1200) {
                    let now = Instant::now();
                    let cur_bytes = stream_dl_bytes.load(Ordering::Relaxed);
                    let dt = now.duration_since(last_probe).as_secs_f64().max(0.1);
                    let window_bps = cur_bytes.saturating_sub(last_bytes) as f64 / dt;
                    last_probe = now;
                    last_bytes = cur_bytes;

                    let cur_limit = active_worker_limit.load(Ordering::Acquire);
                    if just_scaled_up && window_bps < prev_window_bps * 0.92 {
                        // Penambahan worker menurunkan throughput (tanda kongesti): kembali -2 & kunci
                        let rolled_back = cur_limit.saturating_sub(2).max(initial_workers);
                        active_worker_limit.store(rolled_back, Ordering::Release);
                        scaling_locked = true;
                        just_scaled_up = false;
                    } else if cur_limit < worker_count
                        && window_bps >= ADAPTIVE_SCALE_UP_THRESHOLD_BPS
                    {
                        let next_limit = (cur_limit + 2).min(worker_count);
                        active_worker_limit.store(next_limit, Ordering::Release);
                        {
                            let _g = scale_gate.0.lock().unwrap_or_else(|e| e.into_inner());
                            scale_gate.1.notify_all();
                        }
                        prev_window_bps = window_bps;
                        just_scaled_up = true;
                    } else {
                        just_scaled_up = false;
                        prev_window_bps = window_bps;
                    }
                }
            }
        };
        all_done_fut.await;
        abort_flag.store(true, Ordering::Release);
        {
            let _g = scale_gate.0.lock().unwrap_or_else(|e| e.into_inner());
            scale_gate.1.notify_all();
        }
        drop(shared_file);

        // Jika tidak ada chunk lambat yang perlu dibalap, tunggu semua handle keluar rapi;
        // bila ada worker zombie yang sudah kalah balap, jangan blokir penyelesaian file!
        let any_hedged = slots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|s| s.hedged.load(Ordering::Relaxed));
        if !any_hedged
            || abort_flag.load(Ordering::Acquire) && remaining_chunks.load(Ordering::Acquire) > 0
        {
            for h in handles {
                let _ = h.await;
            }
        }

        if cancel_flag.load(Ordering::Relaxed) {
            return Err(FastDownloadError::Cancelled);
        }
        let parallel_err = aborted_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(err) = parallel_err {
            // Bila CDN menolak Range (416/200) atau panjang file meleset, lanjut otomatis via single-stream
            let should_retry_single = matches!(
                &err,
                FastDownloadError::FallbackToYtDlp(msg)
                    if msg.contains("416")
                        || msg.contains("status HTTP 200")
                        || msg.contains("Chunk tidak lengkap")
            );
            if should_retry_single {
                let rolled_back = stream_dl_bytes.load(Ordering::Relaxed);
                if rolled_back > 0 {
                    let mut cur = downloaded_bytes.load(Ordering::Relaxed);
                    while let Err(next) = downloaded_bytes.compare_exchange_weak(
                        cur,
                        cur.saturating_sub(rolled_back),
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        cur = next;
                    }
                }
                if can_update_total {
                    total_bytes_shared.store(0, Ordering::Relaxed);
                }
            } else {
                return Err(err);
            }
        } else {
            return Ok(());
        }
    }

    // Stream kecil (< 512 KiB) atau ukuran belum diketahui: 1 koneksi HTTP streaming cepat
    let proxy_ref = proxy_url;
    let dl_ref = Arc::clone(&downloaded_bytes);
    let tot_ref = Arc::clone(&total_bytes_shared);
    let cancel_ref = Arc::clone(&cancel_flag);
    let limiter_ref = rate_limiter;
    let fb_flag = Arc::clone(&first_byte_notified);
    let fb_wake = Arc::clone(&first_byte_wake);

    tokio::task::spawn_blocking(move || {
        let agent = shared_download_agent(proxy_ref.as_deref());
        let mut req = agent.get(source.url.trim());
        for (k, v) in &source.http_headers {
            if !k.eq_ignore_ascii_case("range") && !k.eq_ignore_ascii_case("accept-encoding") {
                req = req.header(k, v);
            }
        }
        // Hindari kompresi gzip pada stream media biner
        req = req.header("Accept-Encoding", "identity");

        let response = req.call().map_err(|e| {
            FastDownloadError::FallbackToYtDlp(format!("Permintaan stream langsung gagal: {e}"))
        })?;

        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(FastDownloadError::FallbackToYtDlp(format!(
                "Status HTTP tidak terduga: {status}"
            )));
        }

        if can_update_total && tot_ref.load(Ordering::Relaxed) == 0 {
            if let Some(cl) = response
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
            {
                tot_ref.store(cl, Ordering::Relaxed);
            }
        }

        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&dest_path)
            .map_err(|e| {
                FastDownloadError::FallbackToYtDlp(format!("Gagal membuat berkas: {e}"))
            })?;

        let mut reader = response.into_body().into_reader();
        let mut buf = vec![0u8; READ_BUF_BYTES];
        let mut offset = 0u64;

        loop {
            if cancel_ref.load(Ordering::Relaxed) {
                return Err(FastDownloadError::Cancelled);
            }
            let slice_len = if offset < 256 * 1024 {
                INITIAL_READ_BUF_BYTES
            } else {
                buf.len()
            };
            let n = reader.read(&mut buf[..slice_len]).map_err(|e| {
                FastDownloadError::FallbackToYtDlp(format!("Gagal membaca stream: {e}"))
            })?;
            if n == 0 {
                break;
            }
            if let Some(limiter) = &limiter_ref {
                limiter.acquire(n, &cancel_ref);
            }
            write_all_at(&file, offset, &buf[..n]).map_err(|e| {
                FastDownloadError::FallbackToYtDlp(format!("Gagal menulis ke disk: {e}"))
            })?;
            offset = offset.saturating_add(n as u64);
            dl_ref.fetch_add(n as u64, Ordering::Relaxed);
            if !fb_flag.swap(true, Ordering::Relaxed) {
                fb_wake.notify_waiters();
            }
        }

        Ok(())
    })
    .await
    .map_err(|e| FastDownloadError::FallbackToYtDlp(format!("Worker terhenti: {e}")))?
}

fn record_worker_error(
    slot: &Mutex<Option<FastDownloadError>>,
    abort_flag: &AtomicBool,
    err: FastDownloadError,
) {
    abort_flag.store(true, Ordering::Relaxed);
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = Some(err);
    }
}

/// Status satu chunk untuk mendukung lanjut-offset tanpa buang byte, pembelahan dinamis
/// ala IDM (*dynamic tail bisection*), dan balap straggler (*speculative tail hedging*)
/// yang 100% bebas data race.
struct ChunkSlot {
    start: u64,
    /// Batas akhir inklusif chunk ini; hanya boleh menyusut monotonik di bawah `write_guard`
    /// saat worker lain membelah paruh belakang chunk ini.
    end: AtomicU64,
    done: AtomicBool,
    hedged: AtomicBool,
    started_at_ms: AtomicU64,
    last_progress_ms: AtomicU64,
    written: AtomicU64,
    write_guard: Mutex<()>,
}

impl ChunkSlot {
    fn new(start: u64, end: u64) -> Self {
        Self {
            start,
            end: AtomicU64::new(end),
            done: AtomicBool::new(false),
            hedged: AtomicBool::new(false),
            started_at_ms: AtomicU64::new(0),
            last_progress_ms: AtomicU64::new(0),
            written: AtomicU64::new(0),
            write_guard: Mutex::new(()),
        }
    }

    #[inline]
    fn current_end(&self) -> u64 {
        self.end.load(Ordering::Acquire)
    }

    #[inline]
    fn current_expected_len(&self) -> u64 {
        self.current_end()
            .saturating_sub(self.start)
            .saturating_add(1)
    }
}

/// Membelah 2 sisa byte yang belum tertulis pada chunk aktif terbesar (>= `MIN_BISECT_REMAINING_BYTES`)
/// saat antrean utama habis, sehingga seluruh worker tetap bekerja paralel sampai garis akhir ala IDM.
fn try_bisect_largest_active_slot(
    slots: &RwLock<Vec<Arc<ChunkSlot>>>,
    remaining_chunks: &AtomicUsize,
    now_ms: u64,
) -> Option<Arc<ChunkSlot>> {
    let snapshot: Vec<Arc<ChunkSlot>> = slots.read().unwrap_or_else(|e| e.into_inner()).clone();
    let mut best: Option<(Arc<ChunkSlot>, u64)> = None;

    for slot in snapshot {
        if slot.done.load(Ordering::Acquire) || slot.hedged.load(Ordering::Acquire) {
            continue;
        }
        if slot.started_at_ms.load(Ordering::Relaxed) == 0 {
            continue;
        }
        let end = slot.current_end();
        let cur_pos = slot
            .start
            .saturating_add(slot.written.load(Ordering::Acquire));
        if end < cur_pos {
            continue;
        }
        let rem = end - cur_pos + 1;
        if rem < MIN_BISECT_REMAINING_BYTES {
            continue;
        }
        if best.as_ref().is_none_or(|(_, best_rem)| rem > *best_rem) {
            best = Some((slot, rem));
        }
    }

    let (candidate, _) = best?;
    let stolen = {
        let _g = candidate
            .write_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if candidate.done.load(Ordering::Acquire) || candidate.hedged.load(Ordering::Acquire) {
            return None;
        }
        let cur_end = candidate.current_end();
        let cur_pos = candidate
            .start
            .saturating_add(candidate.written.load(Ordering::Acquire));
        if cur_end < cur_pos {
            return None;
        }
        let rem = cur_end - cur_pos + 1;
        if rem < MIN_BISECT_REMAINING_BYTES {
            return None;
        }
        let half = (rem / 2) & !4095u64;
        if half < MIN_BISECT_HALF_BYTES || half >= rem {
            return None;
        }
        let split_at = cur_pos + half;
        // Wajib tambah `remaining_chunks` lebih dulu sebelum menyusutkan batas `candidate.end`
        // agar penghitung sisa chunk tidak pernah turun ke 0 sebelum paruh curian selesai!
        remaining_chunks.fetch_add(1, Ordering::AcqRel);
        candidate.end.store(split_at - 1, Ordering::Release);
        let new_slot = Arc::new(ChunkSlot::new(split_at, cur_end));
        new_slot.started_at_ms.store(now_ms, Ordering::Relaxed);
        new_slot.last_progress_ms.store(now_ms, Ordering::Relaxed);
        new_slot
    };

    slots
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .push(Arc::clone(&stolen));
    Some(stolen)
}

/// Memilih 1 chunk ekor yang macet (>= 650 ms tanpa byte) atau merangkak lambat (< 280 KB/dtk
/// selama >= 900 ms) tanpa blindspot 85%, lalu mengunci batas akhirnya di bawah `write_guard`.
fn pick_straggler_slot(
    slots: &RwLock<Vec<Arc<ChunkSlot>>>,
    now_ms: u64,
) -> Option<(Arc<ChunkSlot>, u64)> {
    let snapshot: Vec<Arc<ChunkSlot>> = slots.read().unwrap_or_else(|e| e.into_inner()).clone();
    let mut best: Option<(Arc<ChunkSlot>, u64)> = None;
    for slot in snapshot {
        if slot.done.load(Ordering::Acquire) || slot.hedged.load(Ordering::Acquire) {
            continue;
        }
        let started = slot.started_at_ms.load(Ordering::Relaxed);
        if started == 0 {
            continue;
        }
        let expected = slot.current_expected_len().max(1);
        let written = slot.written.load(Ordering::Acquire);
        let remaining = expected.saturating_sub(written);
        if remaining < STRAGGLER_MIN_REMAINING_BYTES {
            continue;
        }
        let last_prog = slot.last_progress_ms.load(Ordering::Relaxed).max(started);
        let stall_ms = now_ms.saturating_sub(last_prog);
        let age_ms = now_ms.saturating_sub(started);

        let is_stalled = stall_ms >= STRAGGLER_STALL_HEDGE_MS;
        let is_crawling = age_ms >= STRAGGLER_CRAWL_HEDGE_MS
            && written.saturating_mul(1000) / age_ms.max(1) < STRAGGLER_CRAWL_SPEED_BPS;

        if !is_stalled && !is_crawling {
            continue;
        }
        let score = stall_ms.max(age_ms);
        if best
            .as_ref()
            .is_none_or(|(_, best_score)| score > *best_score)
        {
            best = Some((slot, score));
        }
    }
    let (candidate, _) = best?;
    let frozen_end = {
        let _g = candidate
            .write_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if candidate.done.load(Ordering::Acquire) || candidate.hedged.swap(true, Ordering::AcqRel) {
            return None;
        }
        candidate.current_end()
    };
    Some((candidate, frozen_end))
}

#[inline]
fn mark_slot_completed(slot: &ChunkSlot, remaining_chunks: &AtomicUsize, done_notify: &Notify) {
    if !slot.done.swap(true, Ordering::AcqRel)
        && remaining_chunks.fetch_sub(1, Ordering::AcqRel) == 1
    {
        done_notify.notify_waiters();
    }
}

#[allow(clippy::too_many_arguments)]
fn download_single_chunk(
    agent: &ureq::Agent,
    fresh_agent: &ureq::Agent,
    source: &DirectStreamSource,
    file: &File,
    slot: &ChunkSlot,
    stream_started: Instant,
    rotate_keep_alive: bool,
    buf: &mut [u8],
    downloaded_bytes: &AtomicU64,
    stream_dl_bytes: &AtomicU64,
    recent_stream_bps: &AtomicU64,
    remaining_chunks: &AtomicUsize,
    done_notify: &Notify,
    cancel_flag: &AtomicBool,
    abort_flag: &AtomicBool,
    rate_limiter: Option<&SharedRateLimiter>,
    first_byte_notified: &AtomicBool,
    first_byte_wake: &Notify,
) -> Result<(), FastDownloadError> {
    let start = slot.start;
    let base_url = source.url.trim();
    // Pada CDN YouTube (`googlevideo.com/videoplayback`), query `&range=start-end` menempuh
    // jalur DASH edge native YouTube (status 200 OK langsung tanpa overhead header Range).
    let use_yt_query_range =
        base_url.contains("googlevideo.com/videoplayback") && !base_url.contains("range=");

    let mut chunk_written = 0u64;
    let mut hard_failures = 0usize;
    let mut resume_segments = 0usize;
    let mut slow_evictions = 0usize;
    let mut use_fresh_socket = false;

    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err(FastDownloadError::Cancelled);
        }
        if abort_flag.load(Ordering::Relaxed) || slot.done.load(Ordering::Acquire) {
            return Ok(());
        }
        let end = slot.current_end();
        let expected_len = end.saturating_sub(start).saturating_add(1);
        if chunk_written >= expected_len {
            let _g = slot.write_guard.lock().unwrap_or_else(|e| e.into_inner());
            mark_slot_completed(slot, remaining_chunks, done_notify);
            return Ok(());
        }

        // Lanjutkan persis dari offset terakhir yang sudah tertulis di disk (0 byte terbuang!)
        let cur_start = start + chunk_written;
        let active_agent = if use_fresh_socket { fresh_agent } else { agent };
        let mut req = if use_yt_query_range {
            let sep = if base_url.contains('?') { '&' } else { '?' };
            let ranged_url = format!("{base_url}{sep}range={cur_start}-{end}");
            active_agent
                .get(&ranged_url)
                .header("Accept-Encoding", "identity")
        } else {
            active_agent
                .get(base_url)
                .header("Range", format!("bytes={cur_start}-{end}"))
                .header("Accept-Encoding", "identity")
        };
        if rotate_keep_alive && chunk_written == 0 && !use_fresh_socket {
            req = req.header("Connection", "close");
        }

        for (k, v) in &source.http_headers {
            if !k.eq_ignore_ascii_case("range") && !k.eq_ignore_ascii_case("accept-encoding") {
                req = req.header(k, v);
            }
        }

        let resp_res = req.call();
        let response = match resp_res {
            Ok(r) => r,
            Err(err) => {
                if slot.done.load(Ordering::Acquire) {
                    return Ok(());
                }
                let err_txt = err.to_string();
                let is_transient_midstream_403 = err_txt.contains("403")
                    && stream_dl_bytes.load(Ordering::Relaxed) > 0
                    && hard_failures < 2;
                let is_hard_deny = (err_txt.contains("403") && !is_transient_midstream_403)
                    || err_txt.contains("404")
                    || err_txt.contains("410");
                if !is_hard_deny
                    && hard_failures < MAX_CHUNK_RETRIES
                    && !cancel_flag.load(Ordering::Relaxed)
                {
                    hard_failures += 1;
                    if is_transient_midstream_403 {
                        use_fresh_socket = true;
                        std::thread::sleep(Duration::from_millis(300 * hard_failures as u64));
                    } else {
                        let delay_ms = 100 * (hard_failures as u64).min(5);
                        std::thread::sleep(Duration::from_millis(delay_ms));
                    }
                    continue;
                }
                return Err(FastDownloadError::FallbackToYtDlp(format!(
                    "Chunk HTTP gagal ({cur_start}-{end}): {err}"
                )));
            }
        };

        let status = response.status().as_u16();
        let status_ok = if use_yt_query_range {
            status == 200 || status == 206
        } else {
            status == 206
        };
        if !status_ok {
            let is_transient_midstream_403 =
                status == 403 && stream_dl_bytes.load(Ordering::Relaxed) > 0 && hard_failures < 2;
            if (status == 429 || status >= 500 || is_transient_midstream_403)
                && hard_failures < MAX_CHUNK_RETRIES
                && !cancel_flag.load(Ordering::Relaxed)
            {
                hard_failures += 1;
                if is_transient_midstream_403 {
                    use_fresh_socket = true;
                }
                let delay_ms = 250 * (hard_failures as u64);
                std::thread::sleep(Duration::from_millis(delay_ms));
                continue;
            }
            return Err(FastDownloadError::FallbackToYtDlp(format!(
                "Server mengembalikan status HTTP {status} untuk chunk ({cur_start}-{end})"
            )));
        }

        let mut reader = response.into_body().into_reader();
        let attempt_started = Instant::now();
        let mut attempt_written = 0u64;
        let mut read_failed: Option<String> = None;
        let mut evicted_slow_socket = false;

        loop {
            if cancel_flag.load(Ordering::Relaxed) {
                return Err(FastDownloadError::Cancelled);
            }
            if abort_flag.load(Ordering::Relaxed) || slot.done.load(Ordering::Acquire) {
                return Ok(());
            }
            let cur_expected = slot.current_expected_len();
            let remaining = cur_expected.saturating_sub(chunk_written) as usize;
            if remaining == 0 {
                let _g = slot.write_guard.lock().unwrap_or_else(|e| e.into_inner());
                mark_slot_completed(slot, remaining_chunks, done_notify);
                return Ok(());
            }
            let max_slice = if !first_byte_notified.load(Ordering::Relaxed) {
                INITIAL_READ_BUF_BYTES
            } else {
                buf.len()
            };
            let to_read = remaining.min(max_slice);
            match reader.read(&mut buf[..to_read]) {
                Ok(0) => break,
                Ok(n) => {
                    if let Some(limiter) = rate_limiter {
                        limiter.acquire(n, cancel_flag);
                    }
                    let write_offset = start + chunk_written;
                    let finished_now = {
                        let _g = slot.write_guard.lock().unwrap_or_else(|e| e.into_inner());
                        if slot.done.load(Ordering::Acquire) {
                            true
                        } else {
                            // Baca ulang `end` di bawah lock agar bila worker lain baru saja
                            // membelah paruh belakang slot ini, tidak 1 byte pun menulis melampaui batas.
                            let locked_expected = slot.current_expected_len();
                            let allowed = locked_expected.saturating_sub(chunk_written) as usize;
                            let write_n = n.min(allowed);
                            if write_n > 0 {
                                write_all_at(file, write_offset, &buf[..write_n]).map_err(|e| {
                                    FastDownloadError::FallbackToYtDlp(format!(
                                        "Gagal menulis chunk ke disk: {e}"
                                    ))
                                })?;
                                chunk_written += write_n as u64;
                                attempt_written += write_n as u64;
                                slot.written.store(chunk_written, Ordering::Release);
                                let now_ms = (stream_started.elapsed().as_millis() as u64).max(1);
                                slot.last_progress_ms.store(now_ms, Ordering::Relaxed);
                                downloaded_bytes.fetch_add(write_n as u64, Ordering::Relaxed);
                                stream_dl_bytes.fetch_add(write_n as u64, Ordering::Relaxed);
                            }
                            if chunk_written >= locked_expected {
                                mark_slot_completed(slot, remaining_chunks, done_notify);
                                true
                            } else {
                                false
                            }
                        }
                    };
                    if !first_byte_notified.swap(true, Ordering::Relaxed) {
                        first_byte_wake.notify_waiters();
                    }
                    if finished_now {
                        return Ok(());
                    }

                    // Deteksi soket TCP tercekik/degradasi di jalur cepat: bila stream sehat
                    // (>= 1,2 MB/dtk) tetapi soket ini < 180 KB/dtk setelah 2,5 dtk dan sisa >= 128 KiB,
                    // tutup soket lambat ini & lanjutkan di soket baru tanpa membuang 1 byte pun!
                    if rate_limiter.is_none()
                        && slow_evictions < MAX_SLOW_SOCKET_EVICTIONS
                        && recent_stream_bps.load(Ordering::Relaxed)
                            >= HEALTHY_STREAM_EVICT_FLOOR_BPS
                    {
                        let attempt_ms = attempt_started.elapsed().as_millis() as u64;
                        if attempt_ms >= SLOW_SOCKET_CHECK_AFTER_MS {
                            let rem_after =
                                slot.current_expected_len().saturating_sub(chunk_written);
                            let live_bps = attempt_written.saturating_mul(1000) / attempt_ms.max(1);
                            if rem_after >= MIN_BISECT_HALF_BYTES
                                && live_bps < SLOW_SOCKET_THRESHOLD_BPS
                            {
                                evicted_slow_socket = true;
                                break;
                            }
                        }
                    }
                }
                Err(e) => {
                    read_failed = Some(e.to_string());
                    break;
                }
            }
        }

        // Pastikan reader dijatuhkan sebelum membuka koneksi segar (soket lambat langsung ditutup OS)
        drop(reader);

        if slot.done.load(Ordering::Acquire) {
            return Ok(());
        }
        let latest_expected = slot.current_expected_len();
        if read_failed.is_none() && chunk_written >= latest_expected {
            let _g = slot.write_guard.lock().unwrap_or_else(|e| e.into_inner());
            mark_slot_completed(slot, remaining_chunks, done_notify);
            return Ok(());
        }

        if evicted_slow_socket {
            slow_evictions += 1;
            use_fresh_socket = true;
            hard_failures = 0;
            continue;
        }

        // Bila sambungan terputus setelah berhasil memajukan byte, langsung sambung dari
        // offset terakhir tanpa membuang satu byte pun!
        if attempt_written > 0 && resume_segments < MAX_CHUNK_RESUME_SEGMENTS {
            resume_segments += 1;
            use_fresh_socket = true;
            hard_failures = 0;
            std::thread::sleep(Duration::from_millis(60));
            continue;
        }

        if hard_failures < MAX_CHUNK_RETRIES && !cancel_flag.load(Ordering::Relaxed) {
            hard_failures += 1;
            std::thread::sleep(Duration::from_millis(120 * hard_failures as u64));
            continue;
        }

        return Err(FastDownloadError::FallbackToYtDlp(
            read_failed.unwrap_or_else(|| {
                format!("Chunk tidak lengkap ({chunk_written}/{latest_expected} byte)")
            }),
        ));
    }
}

/// Membalap 1 chunk lambat (straggler) pada koneksi baru mulai dari offset terakhir yang belum
/// tertulis, lalu menulis atomik hanya jika pembalap lebih dulu selesai (0 data race, 0 efek bila kalah).
#[allow(clippy::too_many_arguments)]
fn hedge_straggler_chunk(
    agent: &ureq::Agent,
    source: &DirectStreamSource,
    file: &File,
    slot: &ChunkSlot,
    frozen_end: u64,
    buf: &mut [u8],
    downloaded_bytes: &AtomicU64,
    stream_dl_bytes: &AtomicU64,
    remaining_chunks: &AtomicUsize,
    done_notify: &Notify,
    cancel_flag: &AtomicBool,
    abort_flag: &AtomicBool,
    rate_limiter: Option<&SharedRateLimiter>,
    first_byte_notified: &AtomicBool,
    first_byte_wake: &Notify,
) -> Result<(), ()> {
    let start = slot.start;
    let end = frozen_end;
    let expected_len = end.saturating_sub(start).saturating_add(1);
    if expected_len > LARGE_FILE_CHUNK_BYTES {
        return Err(());
    }
    let hedge_written_base = slot.written.load(Ordering::Acquire).min(expected_len);
    if hedge_written_base >= expected_len {
        return Ok(());
    }
    let hedge_start = start + hedge_written_base;
    let hedge_len = end - hedge_start + 1;

    let base_url = source.url.trim();
    let use_yt_query_range =
        base_url.contains("googlevideo.com/videoplayback") && !base_url.contains("range=");

    let mut req = if use_yt_query_range {
        let sep = if base_url.contains('?') { '&' } else { '?' };
        let ranged_url = format!("{base_url}{sep}range={hedge_start}-{end}");
        agent.get(&ranged_url).header("Accept-Encoding", "identity")
    } else {
        agent
            .get(base_url)
            .header("Range", format!("bytes={hedge_start}-{end}"))
            .header("Accept-Encoding", "identity")
    };
    for (k, v) in &source.http_headers {
        if !k.eq_ignore_ascii_case("range") && !k.eq_ignore_ascii_case("accept-encoding") {
            req = req.header(k, v);
        }
    }

    let response = req.call().map_err(|_| ())?;
    let status = response.status().as_u16();
    let status_ok = if use_yt_query_range {
        status == 200 || status == 206
    } else {
        status == 206
    };
    if !status_ok {
        return Err(());
    }

    let mut reader = response.into_body().into_reader();
    let mut hedge_data = Vec::with_capacity(hedge_len as usize);

    while (hedge_data.len() as u64) < hedge_len {
        if cancel_flag.load(Ordering::Relaxed)
            || abort_flag.load(Ordering::Relaxed)
            || slot.done.load(Ordering::Acquire)
        {
            return Ok(());
        }
        let rem = (hedge_len as usize) - hedge_data.len();
        let to_read = rem.min(buf.len());
        match reader.read(&mut buf[..to_read]) {
            Ok(0) => return Err(()),
            Ok(n) => {
                if let Some(limiter) = rate_limiter {
                    limiter.acquire(n, cancel_flag);
                }
                hedge_data.extend_from_slice(&buf[..n]);
            }
            Err(_) => return Err(()),
        }
    }

    let _g = slot.write_guard.lock().unwrap_or_else(|e| e.into_inner());
    if slot.done.load(Ordering::Acquire) {
        return Ok(());
    }
    if write_all_at(file, hedge_start, &hedge_data).is_err() {
        return Err(());
    }
    let prev_written = slot.written.swap(expected_len, Ordering::AcqRel);
    let delta = expected_len.saturating_sub(prev_written);
    if delta > 0 {
        downloaded_bytes.fetch_add(delta, Ordering::Relaxed);
        stream_dl_bytes.fetch_add(delta, Ordering::Relaxed);
    }
    mark_slot_completed(slot, remaining_chunks, done_notify);
    if !first_byte_notified.swap(true, Ordering::Relaxed) {
        first_byte_wake.notify_waiters();
    }
    Ok(())
}

#[cfg(not(target_os = "android"))]
fn resolve_ffmpeg_executable(location: &Path) -> PathBuf {
    if location.is_dir() {
        #[cfg(windows)]
        let candidate = location.join("ffmpeg.exe");
        #[cfg(not(windows))]
        let candidate = location.join("ffmpeg");
        if candidate.is_file() {
            return candidate;
        }
    }
    location.to_path_buf()
}

/// Menggabungkan berkas Video + Audio secara instan tanpa re-encoding (`-c copy -movflags +faststart`).
#[cfg(not(target_os = "android"))]
async fn run_ffmpeg_remux(
    ffmpeg: &Path,
    video_path: &Path,
    audio_path: &Path,
    output_path: &Path,
    cancel_token: Option<CancelToken>,
) -> Result<(), FastDownloadError> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(video_path)
        .arg("-i")
        .arg(audio_path)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c",
            "copy",
            "-movflags",
            "+faststart",
        ])
        .arg(output_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    run_ffmpeg_child(cmd, cancel_token).await
}

/// Mengonversi stream audio yang sudah diunduh menjadi MP3 VBR / M4A langsung lewat FFmpeg.
#[cfg(not(target_os = "android"))]
#[allow(clippy::too_many_arguments)]
async fn run_ffmpeg_audio_transcode(
    ffmpeg: &Path,
    input_path: &Path,
    output_path: &Path,
    output_ext: &str,
    quality_arg: &str,
    title: Option<&str>,
    artist: Option<&str>,
    cancel_token: Option<CancelToken>,
) -> Result<(), FastDownloadError> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(input_path)
        .arg("-vn");

    if output_ext.eq_ignore_ascii_case("mp3") {
        cmd.args(["-c:a", "libmp3lame"]);
        if quality_arg == "0" {
            cmd.args(["-q:a", "0"]);
        } else {
            cmd.args(["-b:a", quality_arg]);
        }
    } else {
        cmd.args(["-c:a", "aac"]);
        if quality_arg == "0" {
            cmd.args(["-b:a", "192k"]);
        } else {
            cmd.args(["-b:a", quality_arg]);
        }
        cmd.args(["-movflags", "+faststart"]);
    }

    if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.args(["-metadata", &format!("title={t}")]);
    }
    if let Some(a) = artist.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.args(["-metadata", &format!("artist={a}")]);
    }

    cmd.arg(output_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    run_ffmpeg_child(cmd, cancel_token).await
}

#[cfg(not(target_os = "android"))]
async fn run_ffmpeg_child(
    mut cmd: Command,
    mut cancel_token: Option<CancelToken>,
) -> Result<(), FastDownloadError> {
    let mut child = cmd.spawn().map_err(|e| {
        FastDownloadError::FallbackToYtDlp(format!("Gagal menjalankan FFmpeg: {e}"))
    })?;

    let status = match cancel_token.as_mut() {
        Some(token) => {
            tokio::select! {
                biased;
                _ = token.cancelled() => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Err(FastDownloadError::Cancelled);
                }
                res = child.wait() => res.map_err(|e| {
                    FastDownloadError::FallbackToYtDlp(format!("FFmpeg gagal menunggu selesai: {e}"))
                })?,
            }
        }
        None => child.wait().await.map_err(|e| {
            FastDownloadError::FallbackToYtDlp(format!("FFmpeg gagal menunggu selesai: {e}"))
        })?,
    };

    if status.success() {
        Ok(())
    } else {
        Err(FastDownloadError::FallbackToYtDlp(format!(
            "FFmpeg keluar dengan status {status}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct RecordingSink {
        progress: Mutex<Vec<DownloadProgress>>,
        statuses: Mutex<Vec<DownloadStatusEvent>>,
    }

    impl Default for RecordingSink {
        fn default() -> Self {
            Self {
                progress: Mutex::new(Vec::new()),
                statuses: Mutex::new(Vec::new()),
            }
        }
    }

    impl DownloadEventSink for RecordingSink {
        fn on_progress(&self, p: DownloadProgress) {
            self.progress.lock().unwrap().push(p);
        }

        fn on_status(&self, s: DownloadStatusEvent) {
            self.statuses.lock().unwrap().push(s);
        }
    }

    /// Server HTTP lokal kecil yang mendukung `Range: bytes=start-end` (`206 Partial Content`).
    fn spawn_range_server(payload: Arc<Vec<u8>>, reject_with_403: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        std::thread::spawn(move || {
            for stream_res in listener.incoming() {
                let Ok(mut stream) = stream_res else {
                    break;
                };
                let data = Arc::clone(&payload);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).is_err() || req_line.is_empty() {
                        return;
                    }
                    let mut range_hdr: Option<String> = None;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("range") {
                                range_hdr = Some(v.trim().to_string());
                            }
                        }
                    }

                    if reject_with_403 {
                        let _ = stream.write_all(
                            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        return;
                    }

                    if let Some(r) =
                        range_hdr.and_then(|s| s.strip_prefix("bytes=").map(str::to_string))
                    {
                        if let Some((s_str, e_str)) = r.split_once('-') {
                            if let (Ok(s), Ok(e)) = (s_str.parse::<usize>(), e_str.parse::<usize>())
                            {
                                let end = e.min(data.len().saturating_sub(1));
                                let slice = &data[s..=end];
                                let header = format!(
                                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {s}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    data.len(),
                                    slice.len()
                                );
                                let _ = stream.write_all(header.as_bytes());
                                let _ = stream.write_all(slice);
                                return;
                            }
                        }
                    }

                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&data);
                });
            }
        });
        format!("http://{addr}/video.mp4")
    }

    #[test]
    fn progressive_chunks_ramp_up_smoothly_and_cover_exact_range() {
        // File kecil (< 512 KiB) -> 1 worker tunggal
        let (w_small, c_small) = build_progressive_chunks(100_000);
        assert_eq!(w_small, 1);
        assert_eq!(c_small, vec![(0, 99_999)]);

        // File 182 MB -> 24 worker, 2x 256 KiB ramp-up, 4x 1 MiB, tengah 4 MiB, ekor 1 MiB tanpa celah
        let total = 182 * 1024 * 1024u64;
        let (workers, chunks) = build_progressive_chunks(total);
        assert_eq!(workers, MAX_WORKERS_PER_STREAM);
        assert_eq!(chunks[0], (0, 256 * 1024 - 1));
        assert_eq!(chunks[1], (256 * 1024, 512 * 1024 - 1));
        assert_eq!(chunks[2], (512 * 1024, 512 * 1024 + 1024 * 1024 - 1));
        let last_len = chunks.last().map(|&(s, e)| e - s + 1).unwrap_or(0);
        assert!(last_len <= TAIL_CHUNK_BYTES);
        let mut expected_start = 0u64;
        for &(s, e) in &chunks {
            assert_eq!(s, expected_start);
            assert!(e >= s);
            expected_start = e + 1;
        }
        assert_eq!(expected_start, total);
    }

    #[test]
    fn adaptive_worker_caps_prevent_socket_congestion_during_parallel_playlists() {
        assert_eq!(adaptive_worker_caps(1), (16, 3));
        assert_eq!(adaptive_worker_caps(2), (8, 2));
        assert_eq!(adaptive_worker_caps(4), (6, 1));
        assert_eq!(adaptive_worker_caps(6), (4, 1));
    }

    #[tokio::test]
    async fn mid_chunk_disconnect_resumes_from_exact_offset_without_wasting_bytes() {
        use std::io::Write;
        use std::net::TcpListener;

        let size = 768 * 1024;
        let payload: Arc<Vec<u8>> =
            Arc::new((0..size).map(|i| ((i * 29 + 7) % 251) as u8).collect());
        let payload_srv = Arc::clone(&payload);
        let saw_resumed_range = Arc::new(AtomicBool::new(false));
        let saw_resumed_srv = Arc::clone(&saw_resumed_range);

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local tcp");
        let addr = listener.local_addr().unwrap();

        let dropped_once = Arc::new(AtomicBool::new(false));
        let dropped_srv = Arc::clone(&dropped_once);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let data = Arc::clone(&payload_srv);
                let dropped = Arc::clone(&dropped_srv);
                let saw_resume = Arc::clone(&saw_resumed_srv);
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let mut req_buf = [0u8; 2048];
                    let n = match stream.read(&mut req_buf) {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let req_str = String::from_utf8_lossy(&req_buf[..n]);
                    let mut start = 0usize;
                    let mut end = data.len() - 1;
                    for line in req_str.lines() {
                        let lower = line.to_ascii_lowercase();
                        if let Some(rest) = lower.strip_prefix("range: bytes=") {
                            let parts: Vec<&str> = rest.trim().split('-').collect();
                            if parts.len() == 2 {
                                start = parts[0].parse().unwrap_or(0);
                                end = parts[1].parse().unwrap_or(data.len() - 1);
                            }
                        }
                    }
                    let slice = &data[start..=end.min(data.len() - 1)];
                    if start > 0 && !start.is_multiple_of(192 * 1024) {
                        saw_resume.store(true, Ordering::Relaxed);
                    }
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len(),
                        slice.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    // Simulasikan sinyal terputus tepat di tengah chunk pertama!
                    if start == 0 && !dropped.swap(true, Ordering::AcqRel) {
                        let half = slice.len() / 2;
                        let _ = stream.write_all(&slice[..half]);
                        let _ = stream.flush();
                        return;
                    }
                    let _ = stream.write_all(slice);
                    let _ = stream.flush();
                });
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "simpan_resume_chunk_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        let plan = FastDownloadPlan {
            filename_stem: "Sinyal Putus Test".to_string(),
            mode: FastDownloadMode::SingleStream {
                stream: DirectStreamSource {
                    url: format!("http://{addr}/video.mp4"),
                    http_headers: Vec::new(),
                    filesize_bytes: Some(payload.len() as u64),
                    extension: "mp4".to_string(),
                },
                output_ext: "mp4".to_string(),
            },
        };

        let sink = RecordingSink::default();
        let outcome = run_fast_download(
            "resume-1",
            &plan,
            &dir.to_string_lossy(),
            None,
            None,
            None,
            &sink,
            None,
        )
        .await
        .expect("unduhan harus melanjutkan dari offset terakhir tanpa gagal");

        assert_eq!(outcome.status, DownloadStatus::Completed);
        assert!(
            saw_resumed_range.load(Ordering::Relaxed),
            "worker wajib melanjutkan tepat dari offset terputus tanpa membuang byte"
        );
        let saved = fs::read(outcome.output_path.unwrap()).unwrap();
        assert_eq!(saved, *payload);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dynamic_tail_bisection_splits_slow_tail_chunk_with_exact_bytes() {
        use std::io::Write;
        use std::net::TcpListener;

        // 2,5 MiB -> ramp-up: 256K, 256K, 1M, 1M; chunk terakhir (1,5M..2,5M) berukuran 1 MiB
        let size = (2 * 1024 + 512) * 1024;
        let payload: Arc<Vec<u8>> =
            Arc::new((0..size).map(|i| ((i * 37 + 11) % 251) as u8).collect());
        let payload_srv = Arc::clone(&payload);
        let saw_bisected_start = Arc::new(AtomicBool::new(false));
        let saw_bisected_srv = Arc::clone(&saw_bisected_start);
        let slow_tail_start = (1024 + 512) * 1024; // 1.5 MiB

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local tcp");
        let addr = listener.local_addr().unwrap();

        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let data = Arc::clone(&payload_srv);
                let saw_bisect = Arc::clone(&saw_bisected_srv);
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let mut req_buf = [0u8; 2048];
                    let n = match stream.read(&mut req_buf) {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let req_str = String::from_utf8_lossy(&req_buf[..n]);
                    let mut start = 0usize;
                    let mut end = data.len() - 1;
                    for line in req_str.lines() {
                        let lower = line.to_ascii_lowercase();
                        if let Some(rest) = lower.strip_prefix("range: bytes=") {
                            let parts: Vec<&str> = rest.trim().split('-').collect();
                            if parts.len() == 2 {
                                start = parts[0].parse().unwrap_or(0);
                                end = parts[1].parse().unwrap_or(data.len() - 1);
                            }
                        }
                    }
                    let end = end.min(data.len() - 1);
                    let slice = &data[start..=end];
                    // Permintaan yang mulai di dalam zona chunk 1 MiB terakhir membuktikan pembelahan dinamis terjadi!
                    if start > slow_tail_start {
                        saw_bisect.store(true, Ordering::Relaxed);
                    }
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len(),
                        slice.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    if start == slow_tail_start {
                        // Simulasikan 1 worker ekor melambat (~160 KB/s) agar worker menganggur membelahnya!
                        for part in slice.chunks(32 * 1024) {
                            if stream.write_all(part).is_err() {
                                break;
                            }
                            let _ = stream.flush();
                            std::thread::sleep(Duration::from_millis(200));
                        }
                    } else {
                        let _ = stream.write_all(slice);
                        let _ = stream.flush();
                    }
                });
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "simpan_bisect_test_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        let plan = FastDownloadPlan {
            filename_stem: "Tail Bisection Test".to_string(),
            mode: FastDownloadMode::SingleStream {
                stream: DirectStreamSource {
                    url: format!("http://{addr}/video.mp4"),
                    http_headers: Vec::new(),
                    filesize_bytes: Some(payload.len() as u64),
                    extension: "mp4".to_string(),
                },
                output_ext: "mp4".to_string(),
            },
        };

        let sink = RecordingSink::default();
        let outcome = run_fast_download(
            "bisect-1",
            &plan,
            &dir.to_string_lossy(),
            None,
            None,
            None,
            &sink,
            None,
        )
        .await
        .expect("dynamic tail bisection harus menyelesaikan berkas secara utuh");

        assert_eq!(outcome.status, DownloadStatus::Completed);
        assert!(
            saw_bisected_start.load(Ordering::Relaxed),
            "worker menganggur wajib membelah chunk ekor lambat secara dinamis"
        );
        let saved = fs::read(outcome.output_path.unwrap()).unwrap();
        assert_eq!(saved.len(), payload.len());
        assert_eq!(saved, *payload);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn straggler_hedging_overtakes_stalled_tail_worker_with_exact_bytes() {
        use std::io::Write;
        use std::net::TcpListener;

        let size = 1024 * 1024; // 1 MiB -> 4 worker x 256 KiB
        let payload: Arc<Vec<u8>> =
            Arc::new((0..size).map(|i| ((i * 19 + 13) % 251) as u8).collect());
        let payload_srv = Arc::clone(&payload);
        let stalled_once = Arc::new(AtomicBool::new(false));
        let stalled_srv = Arc::clone(&stalled_once);

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local tcp");
        let addr = listener.local_addr().unwrap();

        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let data = Arc::clone(&payload_srv);
                let stalled = Arc::clone(&stalled_srv);
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let mut req_buf = [0u8; 2048];
                    let n = match stream.read(&mut req_buf) {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let req_str = String::from_utf8_lossy(&req_buf[..n]);
                    let mut start = 0usize;
                    let mut end = data.len() - 1;
                    for line in req_str.lines() {
                        let lower = line.to_ascii_lowercase();
                        if let Some(rest) = lower.strip_prefix("range: bytes=") {
                            let parts: Vec<&str> = rest.trim().split('-').collect();
                            if parts.len() == 2 {
                                start = parts[0].parse().unwrap_or(0);
                                end = parts[1].parse().unwrap_or(data.len() - 1);
                            }
                        }
                    }
                    let slice = &data[start..=end.min(data.len() - 1)];
                    // Simulasikan 1 koneksi ekor macet 5 detik; worker lain harus membalap di 1,6 dtk!
                    if start >= 768 * 1024 && !stalled.swap(true, Ordering::AcqRel) {
                        std::thread::sleep(Duration::from_secs(5));
                    }
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len(),
                        slice.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(slice);
                    let _ = stream.flush();
                });
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "simpan_hedge_test_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        let plan = FastDownloadPlan {
            filename_stem: "Straggler Hedge Test".to_string(),
            mode: FastDownloadMode::SingleStream {
                stream: DirectStreamSource {
                    url: format!("http://{addr}/video.mp4"),
                    http_headers: Vec::new(),
                    filesize_bytes: Some(payload.len() as u64),
                    extension: "mp4".to_string(),
                },
                output_ext: "mp4".to_string(),
            },
        };

        let sink = RecordingSink::default();
        let t0 = Instant::now();
        let outcome = run_fast_download(
            "hedge-1",
            &plan,
            &dir.to_string_lossy(),
            None,
            None,
            None,
            &sink,
            None,
        )
        .await
        .expect("hedging harus menuntaskan unduhan tanpa macet");
        let elapsed = t0.elapsed();

        assert_eq!(outcome.status, DownloadStatus::Completed);
        assert!(
            elapsed < Duration::from_secs(4),
            "worker pembalap seharusnya menyelesaikan sebelum koneksi macet 5 detik (aktual: {elapsed:?})"
        );
        let saved = fs::read(outcome.output_path.unwrap()).unwrap();
        assert_eq!(saved, *payload);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn late_tail_straggler_above_85_percent_is_hedged_without_crawling() {
        use std::io::Write;
        use std::net::TcpListener;

        let size = 1024 * 1024; // 1 MiB -> 4 worker x 256 KiB
        let payload: Arc<Vec<u8>> =
            Arc::new((0..size).map(|i| ((i * 23 + 5) % 251) as u8).collect());
        let payload_srv = Arc::clone(&payload);
        let stalled_tail_once = Arc::new(AtomicBool::new(false));
        let stalled_srv = Arc::clone(&stalled_tail_once);

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local tcp");
        let addr = listener.local_addr().unwrap();

        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let data = Arc::clone(&payload_srv);
                let stalled = Arc::clone(&stalled_srv);
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let mut req_buf = [0u8; 2048];
                    let n = match stream.read(&mut req_buf) {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let req_str = String::from_utf8_lossy(&req_buf[..n]);
                    let mut start = 0usize;
                    let mut end = data.len() - 1;
                    for line in req_str.lines() {
                        let lower = line.to_ascii_lowercase();
                        if let Some(rest) = lower.strip_prefix("range: bytes=") {
                            let parts: Vec<&str> = rest.trim().split('-').collect();
                            if parts.len() == 2 {
                                start = parts[0].parse().unwrap_or(0);
                                end = parts[1].parse().unwrap_or(data.len() - 1);
                            }
                        }
                    }
                    let slice = &data[start..=end.min(data.len() - 1)];
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len(),
                        slice.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    // Simulasikan chunk terakhir mengirim 86% cepat lalu macet 5 detik di 36 KiB sisa
                    // (sebelumnya tidak pernah dibalap karena blindspot >= 85%!)
                    if start == 768 * 1024 && !stalled.swap(true, Ordering::AcqRel) {
                        let split = (slice.len() * 86) / 100;
                        let _ = stream.write_all(&slice[..split]);
                        let _ = stream.flush();
                        std::thread::sleep(Duration::from_secs(5));
                        let _ = stream.write_all(&slice[split..]);
                        let _ = stream.flush();
                        return;
                    }
                    let _ = stream.write_all(slice);
                    let _ = stream.flush();
                });
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "simpan_late_tail_hedge_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        let plan = FastDownloadPlan {
            filename_stem: "Late Tail Hedge Test".to_string(),
            mode: FastDownloadMode::SingleStream {
                stream: DirectStreamSource {
                    url: format!("http://{addr}/video.mp4"),
                    http_headers: Vec::new(),
                    filesize_bytes: Some(payload.len() as u64),
                    extension: "mp4".to_string(),
                },
                output_ext: "mp4".to_string(),
            },
        };

        let sink = RecordingSink::default();
        let t0 = Instant::now();
        let outcome = run_fast_download(
            "late-hedge-1",
            &plan,
            &dir.to_string_lossy(),
            None,
            None,
            None,
            &sink,
            None,
        )
        .await
        .expect("hedging harus membalap sisa >85% yang macet");
        let elapsed = t0.elapsed();

        assert_eq!(outcome.status, DownloadStatus::Completed);
        assert!(
            elapsed < Duration::from_secs(3),
            "sisa >85% yang macet 5 dtk wajib dibalap < 3 dtk (aktual: {elapsed:?})"
        );
        let saved = fs::read(outcome.output_path.unwrap()).unwrap();
        assert_eq!(saved, *payload);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_rate_limits_accurately() {
        assert_eq!(parse_rate_limit_bytes_per_sec(None), None);
        assert_eq!(parse_rate_limit_bytes_per_sec(Some("  ")), None);
        assert_eq!(parse_rate_limit_bytes_per_sec(Some("500K")), Some(512_000));
        assert_eq!(parse_rate_limit_bytes_per_sec(Some("2M")), Some(2_097_152));
        assert_eq!(
            parse_rate_limit_bytes_per_sec(Some("1.5m")),
            Some(1_572_864)
        );
    }

    #[tokio::test]
    async fn parallel_range_single_stream_downloads_exact_bytes_and_emits_completed() {
        // 1.5 MiB payload deterministik (memicu 4 worker paralel × 256 KiB chunk)
        let size = 1_536 * 1024;
        let payload: Arc<Vec<u8>> =
            Arc::new((0..size).map(|i| ((i * 31 + 17) % 251) as u8).collect());
        let url = spawn_range_server(Arc::clone(&payload), false);

        let dir = std::env::temp_dir().join(format!(
            "simpan_fast_dl_test_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        let plan = FastDownloadPlan {
            mode: FastDownloadMode::SingleStream {
                stream: DirectStreamSource {
                    url,
                    http_headers: vec![("User-Agent".to_string(), "SimpanTest/1.0".to_string())],
                    filesize_bytes: Some(payload.len() as u64),
                    extension: "mp4".to_string(),
                },
                output_ext: "mp4".to_string(),
            },
            filename_stem: "Video Paralel Test".to_string(),
        };

        let sink = RecordingSink::default();
        let outcome = run_fast_download(
            "fast-1",
            &plan,
            &dir.to_string_lossy(),
            None,
            None,
            None,
            &sink,
            None,
        )
        .await
        .expect("parallel download must succeed");

        assert_eq!(outcome.status, DownloadStatus::Completed);
        let out_path = PathBuf::from(outcome.output_path.expect("output path"));
        let disk_bytes = fs::read(&out_path).expect("read output file");
        assert_eq!(disk_bytes.len(), payload.len());
        assert_eq!(disk_bytes, *payload);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn expired_403_stream_triggers_clean_fallback_and_removes_part_file() {
        let payload = Arc::new(vec![0u8; 700 * 1024]);
        let url = spawn_range_server(payload, true);

        let dir = std::env::temp_dir().join(format!(
            "simpan_fast_dl_403_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        let plan = FastDownloadPlan {
            mode: FastDownloadMode::SingleStream {
                stream: DirectStreamSource {
                    url,
                    http_headers: Vec::new(),
                    filesize_bytes: Some(700 * 1024),
                    extension: "mp4".to_string(),
                },
                output_ext: "mp4".to_string(),
            },
            filename_stem: "Expired Stream".to_string(),
        };

        let sink = RecordingSink::default();
        let err = run_fast_download(
            "fast-403",
            &plan,
            &dir.to_string_lossy(),
            None,
            None,
            None,
            &sink,
            None,
        )
        .await
        .expect_err("403 must request yt-dlp fallback");

        assert!(matches!(err, FastDownloadError::FallbackToYtDlp(_)));
        // Pastikan tidak ada berkas .part tersisa di folder
        let leftover: Vec<_> = fs::read_dir(&dir).unwrap().collect();
        assert!(leftover.is_empty(), "temp .part file must be cleaned up");

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[ignore = "benchmark jaringan langsung melawan YouTube & yt-dlp"]
    async fn live_benchmark_rust_fast_download_vs_ytdlp() {
        use crate::core::dependencies::{find_binary_in_path, FFMPEG_BINARY, YT_DLP_BINARY};
        use crate::core::engine::formats::build_structured_quality_catalog;
        use crate::core::service::fetch_media_info;
        use crate::core::storage::settings::AppSettings;

        let url = "https://youtube.com/shorts/QD19ZW4zTxE";
        let settings = AppSettings::default();
        let meta_resp = fetch_media_info(url, &settings).await;
        assert!(
            meta_resp.ok,
            "fetch_media_info gagal: {:?}",
            meta_resp.error
        );
        let media = meta_resp.media.expect("media");
        let catalog = build_structured_quality_catalog(&media);
        let top_video = catalog.videos.first().expect("video option");
        let plan = top_video
            .direct_plan
            .clone()
            .expect("harus memiliki FastDownloadPlan langsung");

        let dir = std::env::temp_dir().join(format!("simpan_live_bench_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let ff = find_binary_in_path(FFMPEG_BINARY);
        let ytdlp = find_binary_in_path(YT_DLP_BINARY).expect("yt-dlp");

        // Simulasikan pre-warm CDN saat modal kualitas terbuka
        if let FastDownloadMode::DualStreamRemux { ref video, .. } = plan.mode {
            let u = video.url.clone();
            let h = video.http_headers.clone();
            let _ =
                tokio::task::spawn_blocking(move || prewarm_cdn_connections(&u, &h, None)).await;
        }

        // 1. Ukur jalur BARU: Pure-Rust 16-Worker Parallel Range + NTFS Sparse + Pre-warmed Pool
        struct TimedSink {
            started: Instant,
            first_byte_ms: Mutex<Option<u128>>,
            ticks: AtomicUsize,
        }
        impl DownloadEventSink for TimedSink {
            fn on_progress(&self, p: DownloadProgress) {
                self.ticks.fetch_add(1, Ordering::Relaxed);
                if p.downloaded_bytes > 0 {
                    let mut g = self.first_byte_ms.lock().unwrap();
                    if g.is_none() {
                        *g = Some(self.started.elapsed().as_millis());
                    }
                }
            }
            fn on_status(&self, _s: DownloadStatusEvent) {}
        }

        let t0 = Instant::now();
        let sink = TimedSink {
            started: t0,
            first_byte_ms: Mutex::new(None),
            ticks: AtomicUsize::new(0),
        };
        let fast_res = run_fast_download(
            "bench-fast",
            &plan,
            &dir.to_string_lossy(),
            ff.as_deref(),
            None,
            None,
            &sink,
            None,
        )
        .await
        .expect("run_fast_download harus sukses langsung pada YouTube nyata");
        let fast_ms = t0.elapsed().as_millis();
        let ttfp_ms = sink.first_byte_ms.lock().unwrap().unwrap_or(fast_ms);
        let fast_path = PathBuf::from(fast_res.output_path.as_deref().unwrap());
        let fast_size = fs::metadata(&fast_path).unwrap().len();
        let progress_count = sink.ticks.load(Ordering::Relaxed);

        // 2. Ukur jalur LAMA: stock yt-dlp default (re-extract + download + merge)
        let old_dir = dir.join("old");
        fs::create_dir_all(&old_dir).unwrap();
        let t1 = Instant::now();
        let status = Command::new(&ytdlp)
            .args([
                "--no-playlist",
                "-f",
                "136+140/bv*[height<=720]+ba/b",
                "--merge-output-format",
                "mp4",
                "--paths",
                &old_dir.to_string_lossy(),
                "--",
                url,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .unwrap();
        let old_ms = t1.elapsed().as_millis();
        assert!(status.success(), "stock yt-dlp gagal");

        println!(
            "LIVE BENCHMARK ({} {}): TTFP = {} ms | RUST FAST ENGINE = {} ms ({:.2} MB/s, {} bytes, {} ticks) vs STOCK YT-DLP = {} ms (Speedup: {:.2}x)",
            top_video.resolution_label,
            top_video.container_label,
            ttfp_ms,
            fast_ms,
            (fast_size as f64 / 1_048_576.0) / (fast_ms.max(1) as f64 / 1000.0),
            fast_size,
            progress_count,
            old_ms,
            old_ms as f64 / fast_ms.max(1) as f64
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn photo_album_downloads_multiple_slides_in_parallel_into_single_task() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local tcp");
        let addr = listener.local_addr().unwrap();
        let payloads = [
            vec![0xFFu8, 0xD8, 0xFF, 0xE0, 1, 2, 3, 4],
            vec![0xFFu8, 0xD8, 0xFF, 0xE0, 5, 6, 7, 8, 9, 10],
            vec![0xFFu8, 0xD8, 0xFF, 0xE0, 11, 12, 13, 14, 15, 16, 17, 18],
        ];
        let payloads_srv = payloads.clone();

        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut req_buf = [0u8; 1024];
                    let n = stream.read(&mut req_buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let body = if req.contains("/slide2.jpg") {
                        &payloads_srv[1]
                    } else if req.contains("/slide3.jpg") {
                        &payloads_srv[2]
                    } else {
                        &payloads_srv[0]
                    };
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(body);
                    let _ = stream.flush();
                }
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "simpan_album_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();

        let plan = FastDownloadPlan {
            filename_stem: "album_gunung".to_string(),
            mode: FastDownloadMode::PhotoAlbum {
                items: vec![
                    AlbumPhotoItem {
                        stream: DirectStreamSource {
                            url: format!("http://{addr}/slide1.jpg"),
                            http_headers: Vec::new(),
                            filesize_bytes: None,
                            extension: "jpg".to_string(),
                        },
                        filename_stem: "album_gunung - Slide 01".to_string(),
                        output_ext: "jpg".to_string(),
                    },
                    AlbumPhotoItem {
                        stream: DirectStreamSource {
                            url: format!("http://{addr}/slide2.jpg"),
                            http_headers: Vec::new(),
                            filesize_bytes: None,
                            extension: "jpg".to_string(),
                        },
                        filename_stem: "album_gunung - Slide 02".to_string(),
                        output_ext: "jpg".to_string(),
                    },
                    AlbumPhotoItem {
                        stream: DirectStreamSource {
                            url: format!("http://{addr}/slide3.jpg"),
                            http_headers: Vec::new(),
                            filesize_bytes: None,
                            extension: "jpg".to_string(),
                        },
                        filename_stem: "album_gunung - Slide 03".to_string(),
                        output_ext: "jpg".to_string(),
                    },
                ],
            },
        };

        struct DummySink {
            last_pct: Mutex<f64>,
            last_bytes: Mutex<u64>,
        }
        impl DownloadEventSink for DummySink {
            fn on_progress(&self, p: DownloadProgress) {
                *self.last_pct.lock().unwrap() = p.percent;
                *self.last_bytes.lock().unwrap() = p.downloaded_bytes;
            }
            fn on_status(&self, _e: DownloadStatusEvent) {}
        }
        let sink = DummySink {
            last_pct: Mutex::new(0.0),
            last_bytes: Mutex::new(0),
        };

        let outcome = run_fast_download(
            "album-test-1",
            &plan,
            &dir.to_string_lossy(),
            None,
            None,
            None,
            &sink,
            None,
        )
        .await
        .expect("PhotoAlbum harus sukses menyimpan semua slide paralel");

        let _ = server.join();
        assert_eq!(outcome.status, DownloadStatus::Completed);
        assert_eq!(*sink.last_pct.lock().unwrap(), 100.0);
        let expected_total = (payloads[0].len() + payloads[1].len() + payloads[2].len()) as u64;
        assert_eq!(*sink.last_bytes.lock().unwrap(), expected_total);

        assert_eq!(
            fs::read(dir.join("album_gunung - Slide 01.jpg")).unwrap(),
            payloads[0]
        );
        assert_eq!(
            fs::read(dir.join("album_gunung - Slide 02.jpg")).unwrap(),
            payloads[1]
        );
        assert_eq!(
            fs::read(dir.join("album_gunung - Slide 03.jpg")).unwrap(),
            payloads[2]
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
