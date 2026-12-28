use std::path::Path;
#[cfg(not(target_os = "android"))]
use std::path::PathBuf;
#[cfg(not(target_os = "android"))]
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
#[cfg(not(target_os = "android"))]
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
#[cfg(not(target_os = "android"))]
use tokio::process::Command;
use tokio::sync::watch;

use crate::core::engine::download::DownloadCommandOptions;
#[cfg(not(target_os = "android"))]
use crate::core::engine::download::{build_download_args, build_download_args_for_direct_stream};
use crate::core::engine::fast_download::{run_fast_download, FastDownloadError, HydrationState};
use crate::core::engine::formats::{normalize_media_info, resolve_fast_plan_from_formats};
#[cfg(not(target_os = "android"))]
use crate::core::engine::metadata::{
    classify_ytdlp_stderr, fetch_public_threads_metadata_fallback, DEFAULT_METADATA_TIMEOUT,
};
#[cfg(not(target_os = "android"))]
use crate::core::engine::progress::{parse_engine_output_line, ParsedEngineLine};
use crate::core::engine::youtube_fast::{
    fetch_youtube_metadata_fast, invalidate_visitor_data_cache,
};
use crate::core::engine::EngineError;
#[cfg(not(target_os = "android"))]
use crate::core::filesystem::finalize_unique_temp_file;
use crate::core::models::{DownloadProgress, DownloadStatus, Platform};
use crate::core::platform::detect_platform_url;

/// Nama channel event Tauri untuk pembaruan progress unduhan real-time.
pub const EVENT_DOWNLOAD_PROGRESS: &str = "download://progress";

/// Nama channel event Tauri untuk perubahan status siklus hidup tugas unduhan.
pub const EVENT_DOWNLOAD_STATUS: &str = "download://status";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static TASK_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Handle pengirim sinyal pembatalan berbasis `tokio::sync::watch`.
/// Aman dipicu dari thread mana saja, baik sebelum maupun saat proses berjalan.
#[derive(Debug, Clone)]
pub struct CancelHandle {
    tx: watch::Sender<bool>,
}

impl CancelHandle {
    /// Memicu pembatalan tugas unduhan yang terhubung.
    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    /// Mengecek apakah sinyal pembatalan sudah dipicu.
    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }
}

/// Token penerima sinyal pembatalan untuk runner unduhan & antrean async.
#[derive(Debug, Clone)]
pub struct CancelToken {
    rx: watch::Receiver<bool>,
}

impl CancelToken {
    /// Membuat pasangan `(CancelHandle, CancelToken)` baru yang belum dibatalkan.
    pub fn new_pair() -> (CancelHandle, Self) {
        let (tx, rx) = watch::channel(false);
        (CancelHandle { tx }, Self { rx })
    }

    /// Mengecek secara sinkron apakah pembatalan sudah diminta.
    pub fn is_cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    /// Menunggu secara async sampai `CancelHandle::cancel()` dipanggil.
    /// Jika handle pengirim di-drop tanpa membatalkan, future ini tetap pending
    /// agar unduhan aktif tidak ikut dibatalkan secara tidak sengaja.
    pub async fn cancelled(&mut self) {
        if *self.rx.borrow() {
            return;
        }
        while self.rx.changed().await.is_ok() {
            if *self.rx.borrow() {
                return;
            }
        }
        std::future::pending::<()>().await;
    }
}

/// Payload event `download://status` yang dikirim dari Rust ke frontend React.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadStatusEvent {
    pub task_id: String,
    pub status: DownloadStatus,
    pub output_path: Option<String>,
    pub error_message: Option<String>,
    pub postprocessor: Option<String>,
}

/// Hasil akhir eksekusi satu tugas unduhan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadExecutionOutcome {
    pub task_id: String,
    pub status: DownloadStatus,
    pub output_path: Option<String>,
    pub error_message: Option<String>,
}

/// Abstraksi sink event agar runner dapat mengirim ke Tauri `Emitter` di produksi
/// maupun ke recorder deterministik saat unit/integration testing.
pub trait DownloadEventSink: Send + Sync {
    fn on_progress(&self, progress: DownloadProgress);
    fn on_status(&self, event: DownloadStatusEvent);
    /// Dipanggil saat seluruh berkas dalam album foto selesai disimpan agar setiap slide
    /// langsung menyimpan URI/path lokalnya untuk penampil galeri dalam aplikasi.
    fn on_album_saved(&self, _task_id: &str, _paths: Vec<String>) {}
}

/// Menghasilkan ID tugas unik berbasis timestamp epoch + counter atomik.
pub fn generate_task_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = TASK_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("dl-{millis}-{seq}")
}

fn cancelled_outcome(task_id: &str, sink: &dyn DownloadEventSink) -> DownloadExecutionOutcome {
    sink.on_status(DownloadStatusEvent {
        task_id: task_id.to_string(),
        status: DownloadStatus::Cancelled,
        output_path: None,
        error_message: None,
        postprocessor: None,
    });

    DownloadExecutionOutcome {
        task_id: task_id.to_string(),
        status: DownloadStatus::Cancelled,
        output_path: None,
        error_message: None,
    }
}

#[cfg(not(target_os = "android"))]
async fn terminate_child_process(
    child: &mut tokio::process::Child,
    stderr_handle: tokio::task::JoinHandle<String>,
) {
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        // Di Windows, `child.kill()` hanya menghentikan proses induk (`yt-dlp.exe`)
        // tanpa proses cucu (mis. `ffmpeg.exe`). `taskkill /T /F` membersihkan seluruh tree.
        let mut kill_tree = Command::new("taskkill");
        kill_tree
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let _ = kill_tree.status().await;
    }

    let _ = child.kill().await;
    let _ = child.wait().await;
    stderr_handle.abort();
}

/// Menjalankan proses unduhan `yt-dlp` secara async sambil memancarkan event
/// progress & status real-time ke `sink`.
pub async fn run_download_with_binary(
    task_id: &str,
    binary: &Path,
    options: &DownloadCommandOptions,
    sink: &dyn DownloadEventSink,
) -> Result<DownloadExecutionOutcome, EngineError> {
    run_download_with_binary_cancellable(task_id, binary, options, sink, None).await
}

/// Pembungkus `DownloadEventSink` yang menjamin persentase progres dan jumlah byte terunduh
/// selalu bergerak maju (monotonik) sepanjang satu eksekusi unduhan, termasuk saat
/// `yt-dlp` berpindah dari stream video ke audio, estimasi ukuran fragmen berfluktuasi,
/// atau terjadi fallback dari mesin paralel ke `yt-dlp`.
struct MonotonicProgressSink<'a> {
    inner: &'a dyn DownloadEventSink,
    state: std::sync::Mutex<MonotonicProgressState>,
}

#[derive(Default)]
struct MonotonicProgressState {
    peak_percent: f64,
    peak_downloaded: u64,
    last_total_bytes: Option<u64>,
}

impl<'a> MonotonicProgressSink<'a> {
    fn new(inner: &'a dyn DownloadEventSink) -> Self {
        Self {
            inner,
            state: std::sync::Mutex::new(MonotonicProgressState::default()),
        }
    }

    /// Memancarkan ukuran berkas akhir nyata di disk saat unduhan tuntas agar kartu selesai
    /// selalu menampilkan ukuran file MP4 hasil gabung (bukan ukuran stream audio 40-an MB).
    #[cfg(not(target_os = "android"))]
    fn emit_final_disk_size(&self, task_id: &str, disk_bytes: u64) {
        if disk_bytes == 0 {
            return;
        }
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.peak_percent = 100.0;
            st.peak_downloaded = disk_bytes;
            st.last_total_bytes = Some(disk_bytes);
        }
        self.inner.on_progress(DownloadProgress {
            task_id: task_id.to_string(),
            percent: 100.0,
            downloaded_bytes: disk_bytes,
            total_bytes: Some(disk_bytes),
            speed_bytes_per_sec: None,
            eta_seconds: Some(0),
        });
    }
}

impl DownloadEventSink for MonotonicProgressSink<'_> {
    fn on_progress(&self, mut progress: DownloadProgress) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let clamped = if progress.percent.is_finite() {
                progress.percent.clamp(0.0, 100.0)
            } else {
                st.peak_percent
            };

            if clamped < st.peak_percent {
                // Jangan pernah memundurkan bar progres atau mengganti total ukuran dengan
                // stream sekunder yang jauh lebih kecil (mis. transisi video -> audio yt-dlp).
                progress.percent = st.peak_percent;
                progress.downloaded_bytes = progress.downloaded_bytes.max(st.peak_downloaded);
                if st.last_total_bytes.is_some() {
                    progress.total_bytes = st.last_total_bytes;
                }
            } else {
                let prev_peak = st.peak_percent;
                st.peak_percent = clamped;
                progress.percent = clamped;
                st.peak_downloaded = st.peak_downloaded.max(progress.downloaded_bytes);
                progress.downloaded_bytes = st.peak_downloaded;
                if let Some(tot) = progress.total_bytes.filter(|&b| b > 0) {
                    // Saat `yt-dlp` menyelesaikan stream ke-2 (audio ~43 MB) di 100%,
                    // jangan menimpa ukuran total stream video utama (~400-800 MB).
                    let prev_tot = st.last_total_bytes.unwrap_or(0);
                    if tot >= prev_tot || prev_peak < 5.0 {
                        st.last_total_bytes = Some(tot);
                    }
                }
                if st.last_total_bytes.is_some() {
                    progress.total_bytes = st.last_total_bytes;
                }
            }
        }
        self.inner.on_progress(progress);
    }

    fn on_status(&self, event: DownloadStatusEvent) {
        self.inner.on_status(event);
    }

    fn on_album_saved(&self, task_id: &str, paths: Vec<String>) {
        self.inner.on_album_saved(task_id, paths);
    }
}

#[cfg(not(target_os = "android"))]
fn is_http_403_engine_error(err: &EngineError) -> bool {
    matches!(
        err,
        EngineError::ProcessFailed { stderr }
            if {
                let lower = stderr.to_ascii_lowercase();
                lower.contains("http error 403") || lower.contains("403: forbidden")
            }
    )
}

#[cfg(not(target_os = "android"))]
fn strip_youtube_skip_hls_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--extractor-args"
            && args
                .get(i + 1)
                .is_some_and(|v| v.eq_ignore_ascii_case("youtube:skip=hls"))
        {
            i += 2;
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

async fn sleep_cancellable(duration: Duration, cancel_token: &mut Option<CancelToken>) -> bool {
    match cancel_token.as_mut() {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => true,
            _ = tokio::time::sleep(duration) => false,
        },
        None => {
            tokio::time::sleep(duration).await;
            false
        }
    }
}

/// Menjalankan proses unduhan `yt-dlp` secara async dengan dukungan pembatalan bersih
/// melalui `CancelToken` (menghentikan child process `yt-dlp` dan memancarkan
/// `DownloadStatus::Cancelled`).
pub async fn run_download_with_binary_cancellable(
    task_id: &str,
    binary: &Path,
    options: &DownloadCommandOptions,
    sink: &dyn DownloadEventSink,
    mut cancel_token: Option<CancelToken>,
) -> Result<DownloadExecutionOutcome, EngineError> {
    let monotonic_sink = MonotonicProgressSink::new(sink);
    let sink: &dyn DownloadEventSink = &monotonic_sink;
    if cancel_token.as_ref().is_some_and(CancelToken::is_cancelled) {
        return Ok(cancelled_outcome(task_id, sink));
    }

    #[cfg(not(target_os = "android"))]
    let args = build_download_args(options)?;
    let parsed_target_url = detect_platform_url(&options.url).ok();
    let is_youtube_url = parsed_target_url
        .as_ref()
        .is_some_and(|p| p.platform == Platform::YouTube);
    #[cfg(not(target_os = "android"))]
    let is_threads_url = parsed_target_url
        .as_ref()
        .is_some_and(|p| p.platform == Platform::Threads);

    if cancel_token.as_ref().is_some_and(CancelToken::is_cancelled) {
        return Ok(cancelled_outcome(task_id, sink));
    }

    sink.on_status(DownloadStatusEvent {
        task_id: task_id.to_string(),
        status: DownloadStatus::Downloading,
        output_path: None,
        error_message: None,
        postprocessor: None,
    });

    // Jalur akselerasi ekstrem murni Rust: gunakan URL stream HTTPS hasil hidrasi
    // untuk unduhan paralel 16-worker langsung tanpa re-boot yt-dlp (~15-30 ms latency awal).
    let fast_eligible = options.effective_subtitle_mode()
        == crate::core::models::SubtitleDownloadMode::None
        && options.playlist_items.is_none()
        && !options.allow_playlist;

    let mut resolved_plan = if fast_eligible {
        options.direct_plan.clone()
    } else {
        None
    };

    // Jika modal kualitas dibuka instan lewat jalur Rust (~90 ms) dan pengguna langsung klik SIMPAN
    // sebelum hidrasi latar belakang selesai, tempel pada proses hidrasi yang *sudah berjalan*
    // agar tidak mem-boot ulang yt-dlp dari nol.
    if fast_eligible && resolved_plan.is_none() {
        if let Some(pending) = options.pending_hydration.as_ref() {
            let mut rx = pending.rx.clone();
            let hydrated = match cancel_token.as_mut() {
                Some(token) => {
                    tokio::select! {
                        biased;
                        _ = token.cancelled() => {
                            return Ok(cancelled_outcome(task_id, sink));
                        }
                        res = rx.wait_for(|state| !matches!(state, HydrationState::InFlight)) => {
                            res.ok().map(|guard| guard.clone())
                        }
                    }
                }
                None => rx
                    .wait_for(|state| !matches!(state, HydrationState::InFlight))
                    .await
                    .ok()
                    .map(|guard| guard.clone()),
            };

            if let Some(HydrationState::Ready(formats)) = hydrated {
                resolved_plan = resolve_fast_plan_from_formats(
                    &pending.preset,
                    &formats,
                    &pending.title,
                    &pending.media_id,
                    pending.uploader.as_deref(),
                    pending.audio_quality,
                );
            }
        }
    }

    if let Some(mut plan) = resolved_plan {
        if let Some(stem) = options
            .custom_filename_stem
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            plan.filename_stem = stem.to_string();
        }
        match run_fast_download(
            task_id,
            &plan,
            &options.output_dir,
            options.ffmpeg_location.as_deref(),
            options.proxy_url.as_deref(),
            options.rate_limit.as_deref(),
            sink,
            cancel_token.clone(),
        )
        .await
        {
            Ok(fast_outcome) => return Ok(fast_outcome),
            Err(FastDownloadError::Cancelled) => {
                return Ok(cancelled_outcome(task_id, sink));
            }
            Err(FastDownloadError::FallbackToYtDlp(mut reason)) => {
                if cancel_token.as_ref().is_some_and(CancelToken::is_cancelled) {
                    return Ok(cancelled_outcome(task_id, sink));
                }

                // Bila CDN YouTube menolak dengan HTTP 403 (sesi `visitorData` jenuh pada playlist
                // panjang), langsung ganti `visitorData` baru, jeda singkat 1,5 dtk, lalu ambil
                // URL stream segar dan coba ulang mesin paralel Rust 1x sebelum fallback ke `yt-dlp`.
                if is_youtube_url && reason.contains("403") {
                    invalidate_visitor_data_cache();
                    if sleep_cancellable(Duration::from_millis(1500), &mut cancel_token).await {
                        return Ok(cancelled_outcome(task_id, sink));
                    }
                    if let Some(parsed_yt) = parsed_target_url.as_ref() {
                        if let Some(vid) = parsed_yt.content_id.as_deref() {
                            if !parsed_yt.normalized_url.contains("/post/") {
                                if let Some(fresh_raw) = fetch_youtube_metadata_fast(
                                    vid,
                                    &parsed_yt.normalized_url,
                                    options.proxy_url.as_deref(),
                                )
                                .await
                                {
                                    let fresh_media = normalize_media_info(&fresh_raw, parsed_yt);
                                    if let Some(mut fresh_plan) = resolve_fast_plan_from_formats(
                                        &options.preset,
                                        &fresh_media.formats,
                                        &fresh_media.title,
                                        &fresh_media.id,
                                        fresh_media.uploader.as_deref(),
                                        options.audio_quality.unwrap_or_default(),
                                    ) {
                                        if let Some(stem) = options
                                            .custom_filename_stem
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                        {
                                            fresh_plan.filename_stem = stem.to_string();
                                        }
                                        match run_fast_download(
                                            task_id,
                                            &fresh_plan,
                                            &options.output_dir,
                                            options.ffmpeg_location.as_deref(),
                                            options.proxy_url.as_deref(),
                                            options.rate_limit.as_deref(),
                                            sink,
                                            cancel_token.clone(),
                                        )
                                        .await
                                        {
                                            Ok(fast_outcome) => return Ok(fast_outcome),
                                            Err(FastDownloadError::Cancelled) => {
                                                return Ok(cancelled_outcome(task_id, sink));
                                            }
                                            Err(FastDownloadError::FallbackToYtDlp(r2)) => {
                                                reason = r2;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                #[cfg(target_os = "android")]
                {
                    let err_msg = format!(
                        "Gagal mengunduh stream langsung di Android ({reason}). Coba ulang atau pilih format lain."
                    );
                    sink.on_status(DownloadStatusEvent {
                        task_id: task_id.to_string(),
                        status: DownloadStatus::Failed,
                        output_path: None,
                        error_message: Some(err_msg.clone()),
                        postprocessor: None,
                    });
                    return Ok(DownloadExecutionOutcome {
                        task_id: task_id.to_string(),
                        status: DownloadStatus::Failed,
                        output_path: None,
                        error_message: Some(err_msg),
                    });
                }
                #[cfg(not(target_os = "android"))]
                {
                    let _ = reason;
                }
                // Lanjut mulus ke jalur `yt-dlp` tanpa memunculkan error ke pengguna.
            }
        }
    }

    #[cfg(target_os = "android")]
    {
        let _ = binary;
        let err_msg = "Media ini belum memiliki stream langsung publik untuk Android. Coba pilih kualitas MP4/M4A lain.".to_string();
        sink.on_status(DownloadStatusEvent {
            task_id: task_id.to_string(),
            status: DownloadStatus::Failed,
            output_path: None,
            error_message: Some(err_msg.clone()),
            postprocessor: None,
        });
        return Ok(DownloadExecutionOutcome {
            task_id: task_id.to_string(),
            status: DownloadStatus::Failed,
            output_path: None,
            error_message: Some(err_msg),
        });
    }

    #[cfg(not(target_os = "android"))]
    {
        // Gunakan folder staging terisolasi di dalam `output_dir` (jika direktori nyata ada di disk)
        // agar `yt-dlp` tidak pernah melewati file duplikat ("has already been downloaded") maupun
        // menimpa file lama — setiap unduhan ulang otomatis disimpan sebagai `(1)`, `(2)`, dst.!
        let final_output_dir = PathBuf::from(options.output_dir.trim());
        let mut effective_options = options.clone();
        let mut _staging_guard: Option<YtDlpStagingGuard> = None;
        let mut staging_dir_opt: Option<PathBuf> = None;

        if final_output_dir.is_dir() {
            let safe_tag: String = task_id
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            let stage_dir = final_output_dir.join(format!(
                ".simpan-stage-{}-{}",
                std::process::id(),
                if safe_tag.is_empty() { "dl" } else { &safe_tag }
            ));
            if std::fs::create_dir_all(&stage_dir).is_ok() {
                effective_options.output_dir = stage_dir.to_string_lossy().into_owned();
                staging_dir_opt = Some(stage_dir.clone());
                _staging_guard = Some(YtDlpStagingGuard { dir: stage_dir });
            }
        }

        let ytdlp_args = if staging_dir_opt.is_some() {
            build_download_args(&effective_options)?
        } else {
            args
        };
        let staging_pair = staging_dir_opt
            .as_deref()
            .map(|s| (s, final_output_dir.as_path()));

        let mut outcome = run_download_args_once(
            task_id,
            binary,
            &ytdlp_args,
            staging_pair,
            &monotonic_sink,
            cancel_token.clone(),
        )
        .await;

        // Pemulihan otomatis HTTP 403 pada YouTube: beri jeda singkat 2,5 dtk lalu ulangi 1x
        // tanpa `youtube:skip=hls` agar `yt-dlp` dapat beralih ke rute stream alternatif bertanda tangan.
        if is_youtube_url && outcome.as_ref().is_err_and(is_http_403_engine_error) {
            invalidate_visitor_data_cache();
            if sleep_cancellable(Duration::from_millis(2500), &mut cancel_token).await {
                return Ok(cancelled_outcome(task_id, sink));
            }
            let alt_args = strip_youtube_skip_hls_args(&ytdlp_args);
            outcome = run_download_args_once(
                task_id,
                binary,
                &alt_args,
                staging_pair,
                &monotonic_sink,
                cancel_token.clone(),
            )
            .await;
        }

        // Fallback publik Threads: bila yt-dlp gagal dengan Unsupported URL, resolusikan stream
        // MP4 publik dari halaman Threads lalu jalankan yt-dlp pada stream tersebut.
        if is_threads_url {
            if let Err(EngineError::InvalidOrUnsupportedUrl { .. }) = &outcome {
                if !cancel_token.as_ref().is_some_and(CancelToken::is_cancelled) {
                    if let Some((_, urls)) = fetch_public_threads_metadata_fallback(
                        &options.url,
                        options.proxy_url.as_deref(),
                        DEFAULT_METADATA_TIMEOUT,
                    )
                    .await
                    {
                        if let Some(direct_url) = urls.first() {
                            if let Ok(direct_args) = build_download_args_for_direct_stream(
                                &effective_options,
                                direct_url,
                            ) {
                                outcome = run_download_args_once(
                                    task_id,
                                    binary,
                                    &direct_args,
                                    staging_pair,
                                    &monotonic_sink,
                                    cancel_token,
                                )
                                .await;
                            }
                        }
                    }
                }
            }
        }

        match outcome {
            Ok(ok_outcome) => Ok(ok_outcome),
            Err(engine_err) => {
                let engine_err = if is_youtube_url && is_http_403_engine_error(&engine_err) {
                    EngineError::ProcessFailed {
                        stderr: "YouTube sementara menolak akses unduhan (HTTP 403) karena batas sesi beruntun. Klik coba ulang beberapa saat lagi atau aktifkan Cookies Browser di Pengaturan.".to_string(),
                    }
                } else {
                    engine_err
                };
                let message = engine_err.user_message();
                sink.on_status(DownloadStatusEvent {
                    task_id: task_id.to_string(),
                    status: DownloadStatus::Failed,
                    output_path: None,
                    error_message: Some(message),
                    postprocessor: None,
                });
                Err(engine_err)
            }
        }
    }
}

#[cfg(not(target_os = "android"))]
/// Penjaga RAII folder staging sementara `.simpan-stage-<task_id>` agar `yt-dlp` tidak pernah
/// melewati/menimpa berkas lama di folder tujuan dan selalu membersihkan sisa `.part` bila gagal/batal.
struct YtDlpStagingGuard {
    dir: PathBuf,
}

#[cfg(not(target_os = "android"))]
impl Drop for YtDlpStagingGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Memindahkan seluruh berkas jadi dari folder staging `yt-dlp` ke `final_dir` dengan penomoran
/// otomatis `(1)`, `(2)`, dst. bila file bernama sama sudah ada di folder tujuan.
#[cfg(not(target_os = "android"))]
fn promote_staged_files_with_unique_names(
    staging_dir: &Path,
    final_dir: &Path,
    reported_path: Option<&str>,
) -> Option<String> {
    let entries = std::fs::read_dir(staging_dir).ok()?;
    let mut staged_files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && !p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    e.eq_ignore_ascii_case("part") || e.eq_ignore_ascii_case("ytdl")
                })
        })
        .collect();
    staged_files.sort();

    if staged_files.is_empty() {
        return reported_path.map(ToString::to_string);
    }

    let reported_name = reported_path
        .and_then(|p| Path::new(p).file_name())
        .map(|n| n.to_os_string());
    let mut primary_final: Option<PathBuf> = None;

    for src in staged_files {
        let stem = src
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("video")
            .to_string();
        let ext = src
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_string();
        let is_reported = reported_name
            .as_ref()
            .is_some_and(|rn| src.file_name() == Some(rn.as_os_str()));

        if let Ok(dest) = finalize_unique_temp_file(&src, final_dir, &stem, &ext) {
            if is_reported || primary_final.is_none() {
                primary_final = Some(dest);
            }
        }
    }

    primary_final
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| reported_path.map(ToString::to_string))
}

#[cfg(not(target_os = "android"))]
async fn run_download_args_once(
    task_id: &str,
    binary: &Path,
    args: &[String],
    staging_target: Option<(&Path, &Path)>,
    sink: &MonotonicProgressSink<'_>,
    mut cancel_token: Option<CancelToken>,
) -> Result<DownloadExecutionOutcome, EngineError> {
    let mut child = match spawn_download_process(binary, args).await {
        Ok(child) => child,
        Err(err) => {
            if cancel_token.as_ref().is_some_and(CancelToken::is_cancelled) {
                return Ok(cancelled_outcome(task_id, sink));
            }
            return Err(err);
        }
    };

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| EngineError::ProcessFailed {
            stderr: "Gagal membuka stream stdout proses yt-dlp.".to_string(),
        })?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| EngineError::ProcessFailed {
            stderr: "Gagal membuka stream stderr proses yt-dlp.".to_string(),
        })?;

    // Baca stderr secara paralel agar buffer pipa OS tidak pernah deadlock.
    let stderr_handle = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf).into_owned()
    });

    let mut lines = BufReader::new(stdout).lines();
    let mut final_output_path: Option<String> = None;
    let mut last_emitted_status = DownloadStatus::Downloading;
    let mut cancelled = false;

    loop {
        let next_line = match cancel_token.as_mut() {
            Some(token) => {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        cancelled = true;
                        break;
                    }
                    line_res = lines.next_line() => line_res,
                }
            }
            None => lines.next_line().await,
        };

        let Ok(Some(line)) = next_line else {
            break;
        };

        let Some(parsed) = parse_engine_output_line(task_id, &line) else {
            continue;
        };

        match parsed {
            ParsedEngineLine::Progress { status, progress } => {
                if status != last_emitted_status && status == DownloadStatus::Downloading {
                    last_emitted_status = status;
                    sink.on_status(DownloadStatusEvent {
                        task_id: task_id.to_string(),
                        status,
                        output_path: None,
                        error_message: None,
                        postprocessor: None,
                    });
                }
                sink.on_progress(progress);
            }
            ParsedEngineLine::PostProcessing {
                status,
                postprocessor,
            } => {
                let mapped = ParsedEngineLine::PostProcessing {
                    status,
                    postprocessor: postprocessor.clone(),
                }
                .mapped_status();

                if mapped == Some(DownloadStatus::Muxing)
                    && last_emitted_status != DownloadStatus::Muxing
                {
                    last_emitted_status = DownloadStatus::Muxing;
                    sink.on_status(DownloadStatusEvent {
                        task_id: task_id.to_string(),
                        status: DownloadStatus::Muxing,
                        output_path: None,
                        error_message: None,
                        postprocessor,
                    });
                }
            }
            ParsedEngineLine::FinalFilepath(path) => {
                final_output_path = Some(path);
            }
        }
    }

    drop(lines);

    if cancelled || cancel_token.as_ref().is_some_and(CancelToken::is_cancelled) {
        terminate_child_process(&mut child, stderr_handle).await;
        return Ok(cancelled_outcome(task_id, sink));
    }

    let exit_status = match cancel_token.as_mut() {
        Some(token) => {
            tokio::select! {
                biased;
                _ = token.cancelled() => {
                    terminate_child_process(&mut child, stderr_handle).await;
                    return Ok(cancelled_outcome(task_id, sink));
                }
                status_res = child.wait() => status_res.map_err(|err| EngineError::ProcessFailed {
                    stderr: err.to_string(),
                })?,
            }
        }
        None => child
            .wait()
            .await
            .map_err(|err| EngineError::ProcessFailed {
                stderr: err.to_string(),
            })?,
    };

    if cancel_token.as_ref().is_some_and(CancelToken::is_cancelled) {
        stderr_handle.abort();
        return Ok(cancelled_outcome(task_id, sink));
    }

    let stderr_text = stderr_handle.await.unwrap_or_default();

    if exit_status.success() {
        let resolved_output_path = match staging_target {
            Some((stage_dir, final_dir)) => promote_staged_files_with_unique_names(
                stage_dir,
                final_dir,
                final_output_path.as_deref(),
            ),
            None => final_output_path,
        };

        if let Some(disk_size) = resolved_output_path
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .filter(|&b| b > 0)
        {
            sink.emit_final_disk_size(task_id, disk_size);
        }

        sink.on_status(DownloadStatusEvent {
            task_id: task_id.to_string(),
            status: DownloadStatus::Completed,
            output_path: resolved_output_path.clone(),
            error_message: None,
            postprocessor: None,
        });

        Ok(DownloadExecutionOutcome {
            task_id: task_id.to_string(),
            status: DownloadStatus::Completed,
            output_path: resolved_output_path,
            error_message: None,
        })
    } else {
        let engine_err = classify_ytdlp_stderr(&stderr_text);
        Err(engine_err)
    }
}

#[cfg(not(target_os = "android"))]
async fn spawn_download_process(
    binary: &Path,
    args: &[String],
) -> Result<tokio::process::Child, EngineError> {
    for attempt in 0..5 {
        let mut command = Command::new(binary);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if let Some(path_env) = crate::core::dependencies::augmented_process_path() {
            command.env("PATH", path_env);
        }

        #[cfg(windows)]
        {
            command.creation_flags(CREATE_NO_WINDOW);
        }

        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(EngineError::YtDlpNotFound);
            }
            Err(err) if err.raw_os_error() == Some(26) && attempt < 4 => {
                tokio::time::sleep(Duration::from_millis(15 * (attempt + 1) as u64)).await;
            }
            Err(err) => {
                return Err(EngineError::ProcessFailed {
                    stderr: err.to_string(),
                });
            }
        }
    }

    Err(EngineError::ProcessFailed {
        stderr: "Gagal memulai proses yt-dlp.".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::DownloadQualityPreset;
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "simpan_runner_test_{prefix}_{}_{}",
                std::process::id(),
                id
            ));
            fs::create_dir_all(&dir).expect("create temp runner dir");
            Self { path: dir }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        progress_events: Mutex<Vec<DownloadProgress>>,
        status_events: Mutex<Vec<DownloadStatusEvent>>,
        on_progress_notify: Option<Arc<Notify>>,
    }

    impl DownloadEventSink for RecordingSink {
        fn on_progress(&self, progress: DownloadProgress) {
            self.progress_events.lock().unwrap().push(progress);
            if let Some(notify) = &self.on_progress_notify {
                notify.notify_waiters();
            }
        }

        fn on_status(&self, event: DownloadStatusEvent) {
            self.status_events.lock().unwrap().push(event);
        }
    }

    fn write_mock_script(dir: &Path, name: &str, unix_body: &str, win_body: &str) -> PathBuf {
        #[cfg(unix)]
        {
            let _ = win_body;
            use std::os::unix::fs::PermissionsExt;

            let file_path = dir.join(name);
            {
                let mut file = fs::File::create(&file_path).expect("create unix mock");
                writeln!(file, "#!/bin/sh").expect("write shebang");
                writeln!(file, "{unix_body}").expect("write unix body");
                file.sync_all().expect("sync unix mock");
            }
            let mut perms = fs::metadata(&file_path).expect("metadata").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&file_path, perms).expect("chmod +x");
            file_path
        }

        #[cfg(windows)]
        {
            let _ = unix_body;
            let file_path = dir.join(format!("{name}.cmd"));
            {
                let mut file = fs::File::create(&file_path).expect("create win mock");
                writeln!(file, "@echo off").expect("write header");
                writeln!(file, "{win_body}").expect("write body");
                file.sync_all().expect("sync win mock");
            }
            file_path
        }
    }

    fn sample_options() -> DownloadCommandOptions {
        DownloadCommandOptions {
            url: "https://youtu.be/dQw4w9WgXcQ".to_string(),
            output_dir: "C:/Users/demo/Downloads".to_string(),
            preset: DownloadQualityPreset::P1080,
            audio_quality: None,
            custom_filename_stem: None,
            ffmpeg_location: None,
            embed_subtitles: false,
            subtitle_mode: crate::core::models::SubtitleDownloadMode::None,
            subtitle_lang: None,
            include_auto_subtitles: false,
            embed_metadata: false,
            embed_thumbnail: false,
            allow_playlist: false,
            playlist_items: None,
            rate_limit: None,
            proxy_url: None,
            cookies_from_browser: None,
            cookies_file: None,
            direct_plan: None,
            pending_hydration: None,
        }
    }

    #[tokio::test]
    async fn run_download_streams_progress_muxing_and_completed_filepath() {
        let dir = TempDirGuard::new("stream_ok");
        let lines_file = dir.path.join("stdout_stream.txt");
        fs::write(
            &lines_file,
            concat!(
                "SIMPAN_PROGRESS|downloading|500|1000|NA|250|2\n",
                "SIMPAN_PROGRESS|finished|1000|1000|NA|500|0\n",
                "SIMPAN_POSTPROCESS|started|Merger\n",
                "SIMPAN_FILEPATH|C:\\Downloads\\Simpan Demo.mp4\n"
            ),
        )
        .expect("write stream fixture");

        let lines_path_str = lines_file.to_string_lossy().into_owned();
        let mock_bin = write_mock_script(
            &dir.path,
            "mock-ytdlp-stream",
            &format!("cat '{lines_path_str}'"),
            &format!("type \"{lines_path_str}\""),
        );

        let sink = RecordingSink::default();
        let outcome = run_download_with_binary("dl-test-1", &mock_bin, &sample_options(), &sink)
            .await
            .expect("download should succeed");

        assert_eq!(outcome.task_id, "dl-test-1");
        assert_eq!(outcome.status, DownloadStatus::Completed);
        assert_eq!(
            outcome.output_path.as_deref(),
            Some("C:\\Downloads\\Simpan Demo.mp4")
        );

        let progress_events = sink.progress_events.lock().unwrap();
        assert_eq!(progress_events.len(), 2);
        assert!((progress_events[0].percent - 50.0).abs() < 0.01);
        assert!((progress_events[1].percent - 100.0).abs() < 0.01);

        let status_events = sink.status_events.lock().unwrap();
        let statuses: Vec<DownloadStatus> = status_events.iter().map(|e| e.status).collect();
        assert_eq!(
            statuses,
            vec![
                DownloadStatus::Downloading,
                DownloadStatus::Muxing,
                DownloadStatus::Completed,
            ]
        );
        assert_eq!(status_events[1].postprocessor.as_deref(), Some("Merger"));
    }

    #[tokio::test]
    async fn run_download_emits_failed_status_on_drm_error() {
        let dir = TempDirGuard::new("stream_drm");
        let mock_bin = write_mock_script(
            &dir.path,
            "mock-ytdlp-drm",
            "echo 'ERROR: This video is DRM protected' >&2\nexit 1",
            "echo ERROR: This video is DRM protected 1>&2\r\nexit /b 1",
        );

        let sink = RecordingSink::default();
        let err = run_download_with_binary("dl-test-2", &mock_bin, &sample_options(), &sink)
            .await
            .expect_err("DRM download must fail");

        assert_eq!(err, EngineError::DrmProtected);

        let status_events = sink.status_events.lock().unwrap();
        assert_eq!(status_events.last().unwrap().status, DownloadStatus::Failed);
        assert!(status_events
            .last()
            .unwrap()
            .error_message
            .as_deref()
            .unwrap_or_default()
            .contains("DRM"));
    }

    #[tokio::test]
    async fn run_download_emits_failed_status_when_ytdlp_binary_is_missing() {
        let sink = RecordingSink::default();
        let err = run_download_with_binary(
            "dl-test-missing",
            Path::new("simpan-nonexistent-ytdlp-binary-99999"),
            &sample_options(),
            &sink,
        )
        .await
        .expect_err("missing binary must return YtDlpNotFound");

        assert_eq!(err, EngineError::YtDlpNotFound);
        assert!(sink.progress_events.lock().unwrap().is_empty());

        let status_events = sink.status_events.lock().unwrap();
        let statuses: Vec<DownloadStatus> = status_events.iter().map(|e| e.status).collect();
        assert_eq!(
            statuses,
            vec![DownloadStatus::Downloading, DownloadStatus::Failed]
        );
        assert!(status_events
            .last()
            .unwrap()
            .error_message
            .as_deref()
            .unwrap_or_default()
            .contains("yt-dlp"));
    }

    #[tokio::test]
    async fn run_download_cancellable_kills_running_child_and_emits_cancelled() {
        let dir = TempDirGuard::new("cancel_running");
        let mock_bin = write_mock_script(
            &dir.path,
            "mock-ytdlp-slow",
            "echo 'SIMPAN_PROGRESS|downloading|250|1000|NA|100|7'\nexec sleep 30",
            "echo SIMPAN_PROGRESS^|downloading^|250^|1000^|NA^|100^|7\r\nping -n 30 127.0.0.1 >nul",
        );

        let (cancel_handle, cancel_token) = CancelToken::new_pair();
        let progress_notify = Arc::new(Notify::new());
        let sink = Arc::new(RecordingSink {
            progress_events: Mutex::new(Vec::new()),
            status_events: Mutex::new(Vec::new()),
            on_progress_notify: Some(Arc::clone(&progress_notify)),
        });

        let sink_for_task = Arc::clone(&sink);
        let bin_for_task = mock_bin.clone();
        let run_handle = tokio::spawn(async move {
            run_download_with_binary_cancellable(
                "dl-test-cancel",
                &bin_for_task,
                &sample_options(),
                sink_for_task.as_ref(),
                Some(cancel_token),
            )
            .await
        });

        // Tunggu sampai proses benar-benar berjalan dan mengirim progress pertama.
        tokio::time::timeout(Duration::from_secs(3), progress_notify.notified())
            .await
            .expect("child process should emit initial progress before cancellation");

        let started_cancel = tokio::time::Instant::now();
        cancel_handle.cancel();

        let outcome = tokio::time::timeout(Duration::from_secs(3), run_handle)
            .await
            .expect("cancellation must terminate child promptly without waiting 30s")
            .expect("task join ok")
            .expect("cancelled execution returns Ok outcome");

        assert!(
            started_cancel.elapsed() < Duration::from_secs(3),
            "child process must be killed swiftly"
        );
        assert_eq!(outcome.task_id, "dl-test-cancel");
        assert_eq!(outcome.status, DownloadStatus::Cancelled);
        assert!(outcome.output_path.is_none());
        assert!(outcome.error_message.is_none());

        let statuses: Vec<DownloadStatus> = sink
            .status_events
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.status)
            .collect();
        assert_eq!(
            statuses,
            vec![DownloadStatus::Downloading, DownloadStatus::Cancelled]
        );
    }

    #[tokio::test]
    async fn run_download_cancellable_skips_spawning_when_already_cancelled() {
        let (cancel_handle, cancel_token) = CancelToken::new_pair();
        cancel_handle.cancel();

        let sink = RecordingSink::default();
        let outcome = run_download_with_binary_cancellable(
            "dl-pre-cancelled",
            Path::new("simpan-nonexistent-binary-should-not-spawn"),
            &sample_options(),
            &sink,
            Some(cancel_token),
        )
        .await
        .expect("pre-cancelled token should exit cleanly without spawning");

        assert_eq!(outcome.status, DownloadStatus::Cancelled);
        let statuses: Vec<DownloadStatus> = sink
            .status_events
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.status)
            .collect();
        assert_eq!(statuses, vec![DownloadStatus::Cancelled]);
    }

    #[test]
    fn generate_task_id_returns_unique_ids() {
        let id1 = generate_task_id();
        let id2 = generate_task_id();
        assert_ne!(id1, id2);
        assert!(id1.starts_with("dl-"));
    }

    #[test]
    fn promote_staged_files_numbers_duplicate_ytdlp_outputs_as_1_and_2() {
        let final_dir = TempDirGuard::new("promote_final");
        let stage1 = TempDirGuard::new("promote_stage1");
        let stage2 = TempDirGuard::new("promote_stage2");

        // File asli sudah ada di folder tujuan
        let existing = final_dir.path.join("KAKAK ANGKAT [wrgdbAxqA9k].mp4");
        fs::write(&existing, b"original-video").unwrap();

        // Unduhan ke-2 masuk staging lalu dipromosikan -> harus menjadi `(1).mp4`
        let staged_second = stage1.path.join("KAKAK ANGKAT [wrgdbAxqA9k].mp4");
        fs::write(&staged_second, b"second-copy").unwrap();
        let out2 = promote_staged_files_with_unique_names(
            &stage1.path,
            &final_dir.path,
            Some(&staged_second.to_string_lossy()),
        )
        .expect("should return promoted path");
        assert!(out2.ends_with("KAKAK ANGKAT [wrgdbAxqA9k] (1).mp4"));
        assert_eq!(fs::read(&out2).unwrap(), b"second-copy");
        assert_eq!(fs::read(&existing).unwrap(), b"original-video");

        // Unduhan ke-3 -> harus menjadi `(2).mp4`
        let staged_third = stage2.path.join("KAKAK ANGKAT [wrgdbAxqA9k].mp4");
        fs::write(&staged_third, b"third-copy").unwrap();
        let out3 = promote_staged_files_with_unique_names(
            &stage2.path,
            &final_dir.path,
            Some(&staged_third.to_string_lossy()),
        )
        .expect("should return promoted path");
        assert!(out3.ends_with("KAKAK ANGKAT [wrgdbAxqA9k] (2).mp4"));
        assert_eq!(fs::read(&out3).unwrap(), b"third-copy");
    }

    #[tokio::test]
    async fn run_download_keeps_progress_monotonic_when_estimates_fluctuate_or_streams_switch() {
        let dir = TempDirGuard::new("monotonic_progress");
        let lines_file = dir.path.join("stdout_fluctuate.txt");
        // Simulasikan total_bytes_estimate HLS melonjak naik (membuat persentase mentah turun)
        // lalu transisi stream video (100%) -> stream audio (mulai dari 10%)
        fs::write(
            &lines_file,
            concat!(
                "SIMPAN_PROGRESS|downloading|300|NA|800|100|5\n",
                "SIMPAN_PROGRESS|downloading|320|NA|1000|100|6\n",
                "SIMPAN_PROGRESS|downloading|500|NA|1000|120|4\n",
                "SIMPAN_PROGRESS|finished|1000|1000|NA|150|0\n",
                "SIMPAN_PROGRESS|downloading|10|100|NA|50|2\n",
                "SIMPAN_PROGRESS|finished|100|100|NA|100|0\n",
                "SIMPAN_POSTPROCESS|started|Merger\n",
                "SIMPAN_FILEPATH|C:\\Downloads\\Monotonic.mp4\n"
            ),
        )
        .expect("write monotonic fixture");

        let lines_path_str = lines_file.to_string_lossy().into_owned();
        let mock_bin = write_mock_script(
            &dir.path,
            "mock-ytdlp-monotonic",
            &format!("cat '{lines_path_str}'"),
            &format!("type \"{lines_path_str}\""),
        );

        let sink = RecordingSink::default();
        let outcome = run_download_with_binary("dl-mono-1", &mock_bin, &sample_options(), &sink)
            .await
            .expect("download should succeed");
        assert_eq!(outcome.status, DownloadStatus::Completed);

        let events = sink.progress_events.lock().unwrap();
        assert!(events.len() >= 5);
        for window in events.windows(2) {
            assert!(
                window[1].percent + 1e-6 >= window[0].percent,
                "progres tidak boleh mundur: {:.2}% -> {:.2}%",
                window[0].percent,
                window[1].percent
            );
            assert!(
                window[1].downloaded_bytes >= window[0].downloaded_bytes,
                "byte terunduh tidak boleh mundur: {} -> {}",
                window[0].downloaded_bytes,
                window[1].downloaded_bytes
            );
        }
        assert!((events.last().unwrap().percent - 100.0).abs() < 0.01);
        // Stream audio kecil (100 byte) yang selesai belakangan tidak boleh menimpa ukuran video (1000 byte)
        assert_eq!(events.last().unwrap().total_bytes, Some(1000));
    }

    #[test]
    fn strip_youtube_skip_hls_args_removes_only_skip_hls_pair_and_detects_403() {
        let args = vec![
            "--newline".to_string(),
            "--extractor-args".to_string(),
            "youtube:skip=hls".to_string(),
            "-f".to_string(),
            "bv*+ba/b".to_string(),
        ];
        assert_eq!(
            strip_youtube_skip_hls_args(&args),
            vec![
                "--newline".to_string(),
                "-f".to_string(),
                "bv*+ba/b".to_string()
            ]
        );
        assert!(is_http_403_engine_error(&EngineError::ProcessFailed {
            stderr: "ERROR: unable to download video data: HTTP Error 403: Forbidden".to_string(),
        }));
        assert!(!is_http_403_engine_error(&EngineError::DrmProtected));
    }
}
