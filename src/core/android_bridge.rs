//! Jembatan native Android murni Rust berbasis JNI (nol berkas Java/Kotlin).
//!
//! Menyediakan akses langsung ke API bawaan sistem Android melalui `JavaVM` & `NativeActivity`:
//! - **MediaStore.Downloads (API 29+):** Menyimpan video/audio langsung ke folder publik
//!   `Download/Simpan` agar langsung muncul di Galeri & pengelola berkas tanpa izin penyimpanan.
//! - **ClipboardManager:** Membaca & menulis papan klip (dengan penjaga `Looper.prepare()`).
//! - **Share Intent (`ACTION_SEND` / `ACTION_VIEW`):** Menangkap tautan yang dibagikan dari
//!   YouTube, TikTok, Instagram, X, Facebook, Pinterest, dan Threads langsung ke Simpan.
//! - **Intent `ACTION_VIEW`:** Membuka berkas unduhan, folder Unduhan, dan tautan browser.

/// Mengekstrak URL `http://` atau `https://` pertama dari teks bagikan (Share Intent) Android,
/// misalnya `"Cek video keren ini! https://youtu.be/abc123XYZ"`.
pub fn extract_first_http_url(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let cleaned = token.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';' | '!'
            )
        });
        if cleaned.starts_with("https://") || cleaned.starts_with("http://") {
            let trimmed = cleaned.trim_end_matches('.');
            if trimmed.len() > 10 {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Inset layar Android dalam piksel fisik beserta status visibilitas keyboard (IME) asli OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AndroidWindowInsets {
    pub top: i32,
    pub bottom: i32,
    pub left: i32,
    pub right: i32,
    pub ime_bottom: i32,
    pub ime_visible: bool,
}

/// Menentukan tipe MIME standar untuk pendaftaran MediaStore & Intent Android.
pub fn mime_type_for_extension(ext: &str) -> &'static str {
    match ext
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase()
        .as_str()
    {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "m4a" => "audio/mp4",
        "mp3" => "audio/mpeg",
        "opus" | "ogg" => "audio/ogg",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "srt" => "application/x-subrip",
        "vtt" => "text/vtt",
        _ => "application/octet-stream",
    }
}

#[cfg(target_os = "android")]
mod imp {
    use std::ffi::c_void;
    use std::fs::{self, File};
    use std::io;
    use std::mem::ManuallyDrop;
    use std::os::fd::{FromRawFd, IntoRawFd};
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    use jni::objects::{GlobalRef, JByteArray, JObject, JString, JValue};
    use jni::{AttachGuard, JNIEnv, JavaVM};

    use super::{extract_first_http_url, mime_type_for_extension, AndroidWindowInsets};
    use crate::core::filesystem::finalize_unique_temp_file;

    struct AndroidRuntime {
        vm: JavaVM,
        activity: GlobalRef,
        config_dir: PathBuf,
        staging_dir: PathBuf,
        external_downloads_dir: Option<PathBuf>,
        api_level: i32,
        sys_cutout_mask: i32,
        ime_mask: i32,
    }

    // SAFETY: `JavaVM` dan `GlobalRef` memang dirancang JNI untuk aman diakses lintas thread.
    unsafe impl Send for AndroidRuntime {}
    unsafe impl Sync for AndroidRuntime {}

    static ANDROID_RUNTIME: OnceLock<AndroidRuntime> = OnceLock::new();

    /// Menjaga thread worker tetap terhubung ke JVM selama pemutaran berlangsung agar
    /// pemanggilan JNI `AudioTrack` berjalan instan tanpa alokasi `java.lang.Thread`
    /// berulang pada setiap chunk PCM.
    pub struct JniThreadAttachGuard(#[allow(dead_code)] AttachGuard<'static>);

    /// Menghubungkan thread worker saat ini ke JVM sekali untuk seluruh masa hidup scope.
    pub fn attach_jni_thread_for_scope() -> Option<JniThreadAttachGuard> {
        let rt = ANDROID_RUNTIME.get()?;
        rt.vm.attach_current_thread().ok().map(JniThreadAttachGuard)
    }

    /// Mendaftarkan konteks `JavaVM`, `Activity`, dan direktori data internal saat `android_main` mulai.
    pub fn init_android_runtime(
        vm_ptr: *mut c_void,
        activity_ptr: *mut c_void,
        internal_data_path: Option<PathBuf>,
        external_data_path: Option<PathBuf>,
    ) {
        if ANDROID_RUNTIME.get().is_some() || vm_ptr.is_null() || activity_ptr.is_null() {
            return;
        }
        // SAFETY: `vm_ptr` dan `activity_ptr` valid selama proses `NativeActivity` hidup.
        let Ok(vm) = (unsafe { JavaVM::from_raw(vm_ptr.cast()) }) else {
            return;
        };
        let (activity_global, api_level, sys_cutout_mask, ime_mask, cache_dir_opt) = {
            let Ok(mut env) = vm.attach_current_thread() else {
                return;
            };
            let activity_local = unsafe { JObject::from_raw(activity_ptr.cast()) };
            let Ok(activity_global) = env.new_global_ref(&activity_local) else {
                return;
            };

            let api_level = env
                .get_static_field("android/os/Build$VERSION", "SDK_INT", "I")
                .and_then(|v| v.i())
                .unwrap_or(29);
            clear_exc(&mut env);

            // Ambil direktori cache resmi Android (`getCacheDir()`) agar berkas `.part`
            // sementara tidak pernah menumpuk di `Data pengguna` permanen.
            let cache_dir_opt = env
                .call_method(&activity_local, "getCacheDir", "()Ljava/io/File;", &[])
                .and_then(|v| v.l())
                .ok()
                .filter(|obj| !obj.is_null())
                .and_then(|file_obj| {
                    env.call_method(&file_obj, "getAbsolutePath", "()Ljava/lang/String;", &[])
                        .and_then(|v| v.l())
                        .ok()
                        .filter(|s| !s.is_null())
                        .and_then(|s| {
                            let jstr = JString::from(s);
                            env.get_string(&jstr)
                                .ok()
                                .map(|js| PathBuf::from(String::from(js)))
                        })
                });
            clear_exc(&mut env);

            // Cache konstanta bitmask WindowInsets.Type sekali saat start (nol lookup berulang per frame)
            let (sys_cutout_mask, ime_mask) = if api_level >= 30 {
                let sys_bars = env
                    .call_static_method("android/view/WindowInsets$Type", "systemBars", "()I", &[])
                    .and_then(|v| v.i())
                    .unwrap_or(7);
                clear_exc(&mut env);
                let cutout = env
                    .call_static_method(
                        "android/view/WindowInsets$Type",
                        "displayCutout",
                        "()I",
                        &[],
                    )
                    .and_then(|v| v.i())
                    .unwrap_or(128);
                clear_exc(&mut env);
                let ime = env
                    .call_static_method("android/view/WindowInsets$Type", "ime", "()I", &[])
                    .and_then(|v| v.i())
                    .unwrap_or(8);
                clear_exc(&mut env);
                (sys_bars | cutout, ime)
            } else {
                (7 | 128, 8)
            };

            (
                activity_global,
                api_level,
                sys_cutout_mask,
                ime_mask,
                cache_dir_opt,
            )
        };

        let base_internal = internal_data_path.unwrap_or_else(|| PathBuf::from("/data/local/tmp"));
        let config_dir = base_internal.join("Simpan");
        let legacy_staging_dir = base_internal.join("staging");
        let staging_dir = cache_dir_opt
            .as_ref()
            .map(|c| c.join("staging"))
            .unwrap_or_else(|| legacy_staging_dir.clone());

        let _ = fs::create_dir_all(&config_dir);
        // Bersihkan seluruh berkas sementara `.part` yatim dari sesi sebelumnya (termasuk folder
        // `files/staging` lama) agar Data pengguna & Cache selalu kembali ke hitungan KB.
        if legacy_staging_dir != staging_dir && legacy_staging_dir.exists() {
            let _ = fs::remove_dir_all(&legacy_staging_dir);
        }
        purge_directory_contents(&staging_dir);
        purge_stale_tmp_files(&config_dir);

        let external_downloads_dir = external_data_path.map(|p| p.join("Download"));

        let _ = ANDROID_RUNTIME.set(AndroidRuntime {
            vm,
            activity: activity_global,
            config_dir,
            staging_dir,
            external_downloads_dir,
            api_level,
            sys_cutout_mask,
            ime_mask,
        });
    }

    fn purge_directory_contents(dir: &Path) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                let _ = fs::remove_dir_all(&p);
            } else {
                let _ = fs::remove_file(&p);
            }
        }
        let _ = fs::remove_dir(dir);
    }

    fn purge_stale_tmp_files(dir: &Path) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("tmp"))
            {
                let _ = fs::remove_file(&p);
            }
        }
    }

    /// Menghapus seluruh berkas sementara di folder staging Android saat tidak ada unduhan aktif.
    pub fn android_cleanup_staging_dir() {
        if let Some(rt) = ANDROID_RUNTIME.get() {
            purge_directory_contents(&rt.staging_dir);
        }
    }

    fn clear_exc(env: &mut JNIEnv<'_>) {
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
    }

    fn ensure_thread_looper(env: &mut JNIEnv<'_>) {
        let my_looper = env
            .call_static_method(
                "android/os/Looper",
                "myLooper",
                "()Landroid/os/Looper;",
                &[],
            )
            .and_then(|v| v.l());
        clear_exc(env);
        let is_null = match my_looper {
            Ok(obj) => obj.is_null(),
            Err(_) => true,
        };
        if is_null {
            let _ = env.call_static_method("android/os/Looper", "prepare", "()V", &[]);
            clear_exc(env);
        }
    }

    /// Direktori penyimpanan `settings.json` & `history.json` di penyimpanan internal Android.
    pub fn android_config_dir() -> PathBuf {
        ANDROID_RUNTIME
            .get()
            .map(|r| r.config_dir.clone())
            .unwrap_or_else(|| PathBuf::from("/data/local/tmp/Simpan"))
    }

    /// Direktori kerja sementara super cepat di penyimpanan internal untuk chunk paralel & remux.
    pub fn android_staging_dir() -> PathBuf {
        let dir = ANDROID_RUNTIME
            .get()
            .map(|r| r.staging_dir.clone())
            .unwrap_or_else(|| std::env::temp_dir().join("simpan-staging"));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    /// Label lokasi simpan publik ramah pengguna di bilah bawah Android.
    pub fn android_display_download_dir() -> String {
        "Download/Simpan".to_string()
    }

    /// Membaca timestamp perubahan teks clipboard Android lewat `getPrimaryClipDescription()`
    /// tanpa memanggil `getPrimaryClip()`, sehingga tidak memicu notifikasi privasi sistem
    /// Android 12+ selama isi papan klip belum berubah.
    pub fn android_clipboard_timestamp() -> Option<i64> {
        let rt = ANDROID_RUNTIME.get()?;
        if rt.api_level < 26 {
            return None;
        }
        let mut env = rt.vm.attach_current_thread().ok()?;
        ensure_thread_looper(&mut env);

        let svc_name = env.new_string("clipboard").ok()?;
        let cm = env
            .call_method(
                rt.activity.as_obj(),
                "getSystemService",
                "(Ljava/lang/String;)Ljava/lang/Object;",
                &[JValue::Object(&svc_name)],
            )
            .and_then(|v| v.l())
            .ok()?;
        if cm.is_null() {
            clear_exc(&mut env);
            return None;
        }

        let desc = env
            .call_method(
                &cm,
                "getPrimaryClipDescription",
                "()Landroid/content/ClipDescription;",
                &[],
            )
            .and_then(|v| v.l())
            .ok()?;
        if desc.is_null() {
            clear_exc(&mut env);
            return None;
        }

        let mime_plain = env.new_string("text/plain").ok()?;
        let has_plain = env
            .call_method(
                &desc,
                "hasMimeType",
                "(Ljava/lang/String;)Z",
                &[JValue::Object(&mime_plain)],
            )
            .and_then(|v| v.z())
            .unwrap_or(false);
        clear_exc(&mut env);

        let has_text = if has_plain {
            true
        } else {
            let mime_html = env.new_string("text/html").ok()?;
            let ok = env
                .call_method(
                    &desc,
                    "hasMimeType",
                    "(Ljava/lang/String;)Z",
                    &[JValue::Object(&mime_html)],
                )
                .and_then(|v| v.z())
                .unwrap_or(false);
            clear_exc(&mut env);
            ok
        };
        if !has_text {
            return None;
        }

        let ts = env
            .call_method(&desc, "getTimestamp", "()J", &[])
            .and_then(|v| v.j())
            .ok();
        clear_exc(&mut env);
        ts.filter(|&v| v > 0)
    }

    /// Membaca teks tautan dari papan klip Android melalui `ClipboardManager`.
    pub fn android_clipboard_get() -> Option<String> {
        let rt = ANDROID_RUNTIME.get()?;
        let mut env = rt.vm.attach_current_thread().ok()?;
        ensure_thread_looper(&mut env);

        let svc_name = env.new_string("clipboard").ok()?;
        let cm = env
            .call_method(
                rt.activity.as_obj(),
                "getSystemService",
                "(Ljava/lang/String;)Ljava/lang/Object;",
                &[JValue::Object(&svc_name)],
            )
            .and_then(|v| v.l())
            .ok()?;
        if cm.is_null() {
            clear_exc(&mut env);
            return None;
        }

        let clip = env
            .call_method(&cm, "getPrimaryClip", "()Landroid/content/ClipData;", &[])
            .and_then(|v| v.l())
            .ok()?;
        if clip.is_null() {
            clear_exc(&mut env);
            return None;
        }

        let count = env
            .call_method(&clip, "getItemCount", "()I", &[])
            .and_then(|v| v.i())
            .unwrap_or(0);
        if count <= 0 {
            clear_exc(&mut env);
            return None;
        }

        let item = env
            .call_method(
                &clip,
                "getItemAt",
                "(I)Landroid/content/ClipData$Item;",
                &[JValue::Int(0)],
            )
            .and_then(|v| v.l())
            .ok()?;
        if item.is_null() {
            clear_exc(&mut env);
            return None;
        }

        let char_seq = env
            .call_method(
                &item,
                "coerceToText",
                "(Landroid/content/Context;)Ljava/lang/CharSequence;",
                &[JValue::Object(rt.activity.as_obj())],
            )
            .and_then(|v| v.l())
            .ok()?;
        if char_seq.is_null() {
            clear_exc(&mut env);
            return None;
        }

        let jstr_obj = env
            .call_method(&char_seq, "toString", "()Ljava/lang/String;", &[])
            .and_then(|v| v.l())
            .ok()?;
        let jstr: JString<'_> = jstr_obj.into();
        let text = env.get_string(&jstr).ok().map(|s| s.into());
        clear_exc(&mut env);
        text
    }

    /// Menyalin teks ke papan klip Android melalui `ClipboardManager`.
    pub fn android_clipboard_set(text: &str) -> Result<(), String> {
        let rt = ANDROID_RUNTIME
            .get()
            .ok_or_else(|| "Runtime Android belum siap.".to_string())?;
        let mut env = rt
            .vm
            .attach_current_thread()
            .map_err(|e| format!("Gagal mengaitkan thread JNI: {e}"))?;
        ensure_thread_looper(&mut env);

        let svc_name = env
            .new_string("clipboard")
            .map_err(|e| format!("JNI string gagal: {e}"))?;
        let cm = env
            .call_method(
                rt.activity.as_obj(),
                "getSystemService",
                "(Ljava/lang/String;)Ljava/lang/Object;",
                &[JValue::Object(&svc_name)],
            )
            .and_then(|v| v.l())
            .map_err(|e| {
                clear_exc(&mut env);
                format!("ClipboardManager tidak tersedia: {e}")
            })?;
        if cm.is_null() {
            return Err("ClipboardManager null.".to_string());
        }

        let label = env
            .new_string("Simpan")
            .map_err(|e| format!("JNI string gagal: {e}"))?;
        let body = env
            .new_string(text)
            .map_err(|e| format!("JNI string gagal: {e}"))?;
        let clip = env
            .call_static_method(
                "android/content/ClipData",
                "newPlainText",
                "(Ljava/lang/CharSequence;Ljava/lang/CharSequence;)Landroid/content/ClipData;",
                &[JValue::Object(&label), JValue::Object(&body)],
            )
            .and_then(|v| v.l())
            .map_err(|e| {
                clear_exc(&mut env);
                format!("Gagal membuat ClipData: {e}")
            })?;

        env.call_method(
            &cm,
            "setPrimaryClip",
            "(Landroid/content/ClipData;)V",
            &[JValue::Object(&clip)],
        )
        .map_err(|e| {
            clear_exc(&mut env);
            format!("Gagal menyalin ke clipboard Android: {e}")
        })?;
        clear_exc(&mut env);
        Ok(())
    }

    /// Membaca & mengonsumsi tautan bagikan (`ACTION_SEND` / `ACTION_VIEW`) yang dikirim ke Simpan.
    pub fn android_take_shared_url() -> Option<String> {
        let rt = ANDROID_RUNTIME.get()?;
        let mut env = rt.vm.attach_current_thread().ok()?;

        let intent = env
            .call_method(
                rt.activity.as_obj(),
                "getIntent",
                "()Landroid/content/Intent;",
                &[],
            )
            .and_then(|v| v.l())
            .ok()?;
        if intent.is_null() {
            clear_exc(&mut env);
            return None;
        }

        let action_obj = env
            .call_method(&intent, "getAction", "()Ljava/lang/String;", &[])
            .and_then(|v| v.l())
            .ok()?;
        if action_obj.is_null() {
            clear_exc(&mut env);
            return None;
        }
        let action_jstr: JString<'_> = action_obj.into();
        let action: String = env.get_string(&action_jstr).ok()?.into();

        let extracted = if action == "android.intent.action.SEND" {
            let key = env.new_string("android.intent.extra.TEXT").ok()?;
            let extra = env
                .call_method(
                    &intent,
                    "getStringExtra",
                    "(Ljava/lang/String;)Ljava/lang/String;",
                    &[JValue::Object(&key)],
                )
                .and_then(|v| v.l())
                .ok()?;
            if extra.is_null() {
                None
            } else {
                let s: String = env.get_string(&JString::from(extra)).ok()?.into();
                let _ = env.call_method(
                    &intent,
                    "removeExtra",
                    "(Ljava/lang/String;)V",
                    &[JValue::Object(&key)],
                );
                clear_exc(&mut env);
                extract_first_http_url(&s).or_else(|| {
                    let t = s.trim();
                    (!t.is_empty()).then(|| t.to_string())
                })
            }
        } else if action == "android.intent.action.VIEW" {
            let data = env
                .call_method(&intent, "getDataString", "()Ljava/lang/String;", &[])
                .and_then(|v| v.l())
                .ok()?;
            if data.is_null() {
                None
            } else {
                let s: String = env.get_string(&JString::from(data)).ok()?.into();
                let _ = env.call_method(
                    &intent,
                    "setAction",
                    "(Ljava/lang/String;)Landroid/content/Intent;",
                    &[JValue::Object(&JObject::null())],
                );
                clear_exc(&mut env);
                extract_first_http_url(&s)
            }
        } else {
            None
        };

        clear_exc(&mut env);
        extracted
    }

    /// Memublikasikan berkas hasil unduhan dari staging internal langsung ke folder publik
    /// `Download/Simpan` via `MediaStore.Downloads` (API 29+, nol popup izin penyimpanan)
    /// agar langsung muncul di Galeri & aplikasi File Android.
    pub fn android_publish_to_downloads(
        temp_path: &Path,
        clean_stem: &str,
        ext: &str,
    ) -> Result<String, String> {
        let rt = ANDROID_RUNTIME
            .get()
            .ok_or_else(|| "Runtime Android belum siap.".to_string())?;
        let clean_ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        let display_name = format!("{clean_stem}.{clean_ext}");
        let mime = mime_type_for_extension(&clean_ext);

        if rt.api_level >= 29 {
            if let Ok(content_uri) = publish_via_mediastore(rt, temp_path, &display_name, mime) {
                let _ = fs::remove_file(temp_path);
                return Ok(content_uri);
            }
        }

        // Fallback Android 7–9 atau apabila MediaStore menolak
        let fallback_dir = PathBuf::from("/storage/emulated/0/Download/Simpan");
        let target_dir = if fs::create_dir_all(&fallback_dir).is_ok() {
            fallback_dir
        } else if let Some(ext_dir) = rt.external_downloads_dir.clone() {
            ext_dir
        } else {
            rt.config_dir.join("Downloads")
        };
        let _ = fs::create_dir_all(&target_dir);
        let final_path = finalize_unique_temp_file(temp_path, &target_dir, clean_stem, &clean_ext)
            .map_err(|e| format!("Gagal menyimpan hasil unduhan di Android: {e}"))?;
        Ok(final_path.to_string_lossy().into_owned())
    }

    fn publish_via_mediastore(
        rt: &AndroidRuntime,
        temp_path: &Path,
        display_name: &str,
        mime: &str,
    ) -> Result<String, String> {
        let mut env = rt
            .vm
            .attach_current_thread()
            .map_err(|e| format!("JNI attach gagal: {e}"))?;

        let resolver = env
            .call_method(
                rt.activity.as_obj(),
                "getContentResolver",
                "()Landroid/content/ContentResolver;",
                &[],
            )
            .and_then(|v| v.l())
            .map_err(|e| {
                clear_exc(&mut env);
                format!("getContentResolver gagal: {e}")
            })?;

        let collection = env
            .get_static_field(
                "android/provider/MediaStore$Downloads",
                "EXTERNAL_CONTENT_URI",
                "Landroid/net/Uri;",
            )
            .and_then(|v| v.l())
            .map_err(|e| {
                clear_exc(&mut env);
                format!("MediaStore.Downloads.EXTERNAL_CONTENT_URI gagal: {e}")
            })?;

        let values = env
            .new_object("android/content/ContentValues", "()V", &[])
            .map_err(|e| {
                clear_exc(&mut env);
                format!("new ContentValues gagal: {e}")
            })?;

        put_cv_string(&mut env, &values, "_display_name", display_name)?;
        put_cv_string(&mut env, &values, "mime_type", mime)?;
        put_cv_string(&mut env, &values, "relative_path", "Download/Simpan")?;
        put_cv_int(&mut env, &values, "is_pending", 1)?;

        let item_uri = env
            .call_method(
                &resolver,
                "insert",
                "(Landroid/net/Uri;Landroid/content/ContentValues;)Landroid/net/Uri;",
                &[JValue::Object(&collection), JValue::Object(&values)],
            )
            .and_then(|v| v.l())
            .map_err(|e| {
                clear_exc(&mut env);
                format!("ContentResolver.insert gagal: {e}")
            })?;
        if item_uri.is_null() {
            clear_exc(&mut env);
            return Err("ContentResolver.insert mengembalikan null.".to_string());
        }

        let mode = env.new_string("w").map_err(|e| format!("JNI: {e}"))?;
        let pfd = env
            .call_method(
                &resolver,
                "openFileDescriptor",
                "(Landroid/net/Uri;Ljava/lang/String;)Landroid/os/ParcelFileDescriptor;",
                &[JValue::Object(&item_uri), JValue::Object(&mode)],
            )
            .and_then(|v| v.l())
            .map_err(|e| {
                clear_exc(&mut env);
                let _ = delete_mediastore_uri(&mut env, &resolver, &item_uri);
                format!("openFileDescriptor gagal: {e}")
            })?;
        if pfd.is_null() {
            let _ = delete_mediastore_uri(&mut env, &resolver, &item_uri);
            return Err("ParcelFileDescriptor null.".to_string());
        }

        let raw_fd = env
            .call_method(&pfd, "detachFd", "()I", &[])
            .and_then(|v| v.i())
            .map_err(|e| {
                clear_exc(&mut env);
                let _ = delete_mediastore_uri(&mut env, &resolver, &item_uri);
                format!("detachFd gagal: {e}")
            })?;

        // SAFETY: `detachFd()` menyerahkan kepemilikan file descriptor secara eksklusif ke Rust.
        let copy_res = (|| -> io::Result<()> {
            let mut dst = unsafe { File::from_raw_fd(raw_fd) };
            let mut src = File::open(temp_path)?;
            io::copy(&mut src, &mut dst)?;
            dst.sync_data()?;
            Ok(())
        })();

        if let Err(err) = copy_res {
            let _ = delete_mediastore_uri(&mut env, &resolver, &item_uri);
            return Err(format!("Gagal menyalin media ke MediaStore: {err}"));
        }

        let finish_values = env
            .new_object("android/content/ContentValues", "()V", &[])
            .map_err(|e| {
                clear_exc(&mut env);
                format!("new ContentValues akhir gagal: {e}")
            })?;
        put_cv_int(&mut env, &finish_values, "is_pending", 0)?;
        let _ = env.call_method(
            &resolver,
            "update",
            "(Landroid/net/Uri;Landroid/content/ContentValues;Ljava/lang/String;[Ljava/lang/String;)I",
            &[
                JValue::Object(&item_uri),
                JValue::Object(&finish_values),
                JValue::Object(&JObject::null()),
                JValue::Object(&JObject::null()),
            ],
        );
        clear_exc(&mut env);

        let uri_str_obj = env
            .call_method(&item_uri, "toString", "()Ljava/lang/String;", &[])
            .and_then(|v| v.l())
            .map_err(|e| {
                clear_exc(&mut env);
                format!("Uri.toString gagal: {e}")
            })?;
        let uri_string: String = env
            .get_string(&JString::from(uri_str_obj))
            .map_err(|e| format!("JNI get_string gagal: {e}"))?
            .into();
        clear_exc(&mut env);
        Ok(uri_string)
    }

    fn delete_mediastore_uri(
        env: &mut JNIEnv<'_>,
        resolver: &JObject<'_>,
        uri: &JObject<'_>,
    ) -> Result<(), ()> {
        let _ = env.call_method(
            resolver,
            "delete",
            "(Landroid/net/Uri;Ljava/lang/String;[Ljava/lang/String;)I",
            &[
                JValue::Object(uri),
                JValue::Object(&JObject::null()),
                JValue::Object(&JObject::null()),
            ],
        );
        clear_exc(env);
        Ok(())
    }

    fn put_cv_string(
        env: &mut JNIEnv<'_>,
        cv: &JObject<'_>,
        key: &str,
        val: &str,
    ) -> Result<(), String> {
        let jk = env.new_string(key).map_err(|e| format!("JNI: {e}"))?;
        let jv = env.new_string(val).map_err(|e| format!("JNI: {e}"))?;
        env.call_method(
            cv,
            "put",
            "(Ljava/lang/String;Ljava/lang/String;)V",
            &[JValue::Object(&jk), JValue::Object(&jv)],
        )
        .map_err(|e| {
            clear_exc(env);
            format!("ContentValues.put({key}) gagal: {e}")
        })?;
        Ok(())
    }

    fn put_cv_int(
        env: &mut JNIEnv<'_>,
        cv: &JObject<'_>,
        key: &str,
        val: i32,
    ) -> Result<(), String> {
        let jk = env.new_string(key).map_err(|e| format!("JNI: {e}"))?;
        let boxed = env
            .call_static_method(
                "java/lang/Integer",
                "valueOf",
                "(I)Ljava/lang/Integer;",
                &[JValue::Int(val)],
            )
            .and_then(|v| v.l())
            .map_err(|e| {
                clear_exc(env);
                format!("Integer.valueOf gagal: {e}")
            })?;
        env.call_method(
            cv,
            "put",
            "(Ljava/lang/String;Ljava/lang/Integer;)V",
            &[JValue::Object(&jk), JValue::Object(&boxed)],
        )
        .map_err(|e| {
            clear_exc(env);
            format!("ContentValues.put({key}) gagal: {e}")
        })?;
        Ok(())
    }

    /// Membuka URI `content://` atau tautan `https://` menggunakan aplikasi bawaan Android.
    pub fn android_open_uri(uri_str: &str, mime_hint: Option<&str>) -> Result<String, String> {
        let rt = ANDROID_RUNTIME
            .get()
            .ok_or_else(|| "Runtime Android belum siap.".to_string())?;
        let mut env = rt
            .vm
            .attach_current_thread()
            .map_err(|e| format!("JNI attach gagal: {e}"))?;

        let j_action = env
            .new_string("android.intent.action.VIEW")
            .map_err(|e| format!("JNI: {e}"))?;
        let intent = env
            .new_object(
                "android/content/Intent",
                "(Ljava/lang/String;)V",
                &[JValue::Object(&j_action)],
            )
            .map_err(|e| {
                clear_exc(&mut env);
                format!("new Intent gagal: {e}")
            })?;

        let j_uri_str = env.new_string(uri_str).map_err(|e| format!("JNI: {e}"))?;
        let uri = env
            .call_static_method(
                "android/net/Uri",
                "parse",
                "(Ljava/lang/String;)Landroid/net/Uri;",
                &[JValue::Object(&j_uri_str)],
            )
            .and_then(|v| v.l())
            .map_err(|e| {
                clear_exc(&mut env);
                format!("Uri.parse gagal: {e}")
            })?;

        if let Some(mime) = mime_hint.filter(|_| uri_str.starts_with("content://")) {
            let j_mime = env.new_string(mime).map_err(|e| format!("JNI: {e}"))?;
            let _ = env.call_method(
                &intent,
                "setDataAndType",
                "(Landroid/net/Uri;Ljava/lang/String;)Landroid/content/Intent;",
                &[JValue::Object(&uri), JValue::Object(&j_mime)],
            );
        } else {
            let _ = env.call_method(
                &intent,
                "setData",
                "(Landroid/net/Uri;)Landroid/content/Intent;",
                &[JValue::Object(&uri)],
            );
        }

        // FLAG_GRANT_READ_URI_PERMISSION (0x1) | FLAG_ACTIVITY_NEW_TASK (0x10000000)
        let _ = env.call_method(
            &intent,
            "addFlags",
            "(I)Landroid/content/Intent;",
            &[JValue::Int(0x1000_0001)],
        );

        env.call_method(
            rt.activity.as_obj(),
            "startActivity",
            "(Landroid/content/Intent;)V",
            &[JValue::Object(&intent)],
        )
        .map_err(|e| {
            clear_exc(&mut env);
            format!("Tidak ada aplikasi Android yang dapat membuka item ini: {e}")
        })?;
        clear_exc(&mut env);
        Ok(uri_str.to_string())
    }

    /// Membuka aplikasi pengelola Unduhan bawaan Android.
    pub fn android_open_downloads_folder() -> Result<String, String> {
        let rt = ANDROID_RUNTIME
            .get()
            .ok_or_else(|| "Runtime Android belum siap.".to_string())?;
        let mut env = rt
            .vm
            .attach_current_thread()
            .map_err(|e| format!("JNI attach gagal: {e}"))?;

        let j_action = env
            .new_string("android.intent.action.VIEW_DOWNLOADS")
            .map_err(|e| format!("JNI: {e}"))?;
        let intent = env
            .new_object(
                "android/content/Intent",
                "(Ljava/lang/String;)V",
                &[JValue::Object(&j_action)],
            )
            .map_err(|e| {
                clear_exc(&mut env);
                format!("new Intent gagal: {e}")
            })?;
        let _ = env.call_method(
            &intent,
            "addFlags",
            "(I)Landroid/content/Intent;",
            &[JValue::Int(0x1000_0000)],
        );
        env.call_method(
            rt.activity.as_obj(),
            "startActivity",
            "(Landroid/content/Intent;)V",
            &[JValue::Object(&intent)],
        )
        .map_err(|e| {
            clear_exc(&mut env);
            format!("Gagal membuka folder Unduhan Android: {e}")
        })?;
        clear_exc(&mut env);
        Ok("Download/Simpan".to_string())
    }

    /// Membaca inset layar Android riil dalam piksel fisik (status bar, cutout, bilah navigasi,
    /// serta tinggi & status visibilitas keyboard IME asli OS) dengan bitmask yang sudah di-cache.
    pub fn android_window_insets() -> Option<AndroidWindowInsets> {
        let rt = ANDROID_RUNTIME.get()?;
        let mut env = rt.vm.attach_current_thread().ok()?;

        let window = env
            .call_method(
                rt.activity.as_obj(),
                "getWindow",
                "()Landroid/view/Window;",
                &[],
            )
            .and_then(|v| v.l())
            .ok()?;
        if window.is_null() {
            clear_exc(&mut env);
            return None;
        }

        let decor = env
            .call_method(&window, "getDecorView", "()Landroid/view/View;", &[])
            .and_then(|v| v.l())
            .ok()?;
        if decor.is_null() {
            clear_exc(&mut env);
            return None;
        }

        let root_insets = env
            .call_method(
                &decor,
                "getRootWindowInsets",
                "()Landroid/view/WindowInsets;",
                &[],
            )
            .and_then(|v| v.l())
            .ok()?;
        if root_insets.is_null() {
            clear_exc(&mut env);
            return None;
        }

        let result = if rt.api_level >= 30 {
            let sys_insets = env
                .call_method(
                    &root_insets,
                    "getInsets",
                    "(I)Landroid/graphics/Insets;",
                    &[JValue::Int(rt.sys_cutout_mask)],
                )
                .and_then(|v| v.l())
                .ok();
            clear_exc(&mut env);

            let ime_insets = env
                .call_method(
                    &root_insets,
                    "getInsets",
                    "(I)Landroid/graphics/Insets;",
                    &[JValue::Int(rt.ime_mask)],
                )
                .and_then(|v| v.l())
                .ok();
            clear_exc(&mut env);

            let ime_bottom = ime_insets
                .filter(|o| !o.is_null())
                .and_then(|ins| env.get_field(&ins, "bottom", "I").and_then(|v| v.i()).ok())
                .unwrap_or(0)
                .max(0);
            clear_exc(&mut env);

            let ime_visible = env
                .call_method(
                    &root_insets,
                    "isVisible",
                    "(I)Z",
                    &[JValue::Int(rt.ime_mask)],
                )
                .and_then(|v| v.z())
                .unwrap_or(ime_bottom > 100);
            clear_exc(&mut env);

            if let Some(ins) = sys_insets.filter(|o| !o.is_null()) {
                let top = env
                    .get_field(&ins, "top", "I")
                    .and_then(|v| v.i())
                    .unwrap_or(0)
                    .max(0);
                let sys_bottom = env
                    .get_field(&ins, "bottom", "I")
                    .and_then(|v| v.i())
                    .unwrap_or(0)
                    .max(0);
                let left = env
                    .get_field(&ins, "left", "I")
                    .and_then(|v| v.i())
                    .unwrap_or(0)
                    .max(0);
                let right = env
                    .get_field(&ins, "right", "I")
                    .and_then(|v| v.i())
                    .unwrap_or(0)
                    .max(0);
                Some(AndroidWindowInsets {
                    top,
                    bottom: sys_bottom.max(ime_bottom),
                    left,
                    right,
                    ime_bottom,
                    ime_visible: ime_visible || ime_bottom > 100,
                })
            } else {
                None
            }
        } else {
            let top = env
                .call_method(&root_insets, "getSystemWindowInsetTop", "()I", &[])
                .and_then(|v| v.i())
                .unwrap_or(0)
                .max(0);
            let bottom = env
                .call_method(&root_insets, "getSystemWindowInsetBottom", "()I", &[])
                .and_then(|v| v.i())
                .unwrap_or(0)
                .max(0);
            let left = env
                .call_method(&root_insets, "getSystemWindowInsetLeft", "()I", &[])
                .and_then(|v| v.i())
                .unwrap_or(0)
                .max(0);
            let right = env
                .call_method(&root_insets, "getSystemWindowInsetRight", "()I", &[])
                .and_then(|v| v.i())
                .unwrap_or(0)
                .max(0);
            let ime_visible = bottom > 240;
            Some(AndroidWindowInsets {
                top,
                bottom,
                left,
                right,
                ime_bottom: if ime_visible { bottom } else { 0 },
                ime_visible,
            })
        };

        clear_exc(&mut env);
        result
    }

    /// Membaca byte berkas gambar/media secara langsung dari URI `content://` MediaStore
    /// menggunakan `ContentResolver.openInputStream` agar penampil galeri dalam aplikasi
    /// membuka foto hasil unduhan secara instan 100% offline.
    pub fn android_read_uri_bytes(uri_str: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        let rt = ANDROID_RUNTIME
            .get()
            .ok_or_else(|| "Runtime Android belum siap.".to_string())?;
        let mut env = rt
            .vm
            .attach_current_thread()
            .map_err(|e| format!("JNI attach gagal: {e}"))?;

        let resolver = env
            .call_method(
                rt.activity.as_obj(),
                "getContentResolver",
                "()Landroid/content/ContentResolver;",
                &[],
            )
            .and_then(|v| v.l())
            .map_err(|e| {
                clear_exc(&mut env);
                format!("getContentResolver gagal: {e}")
            })?;
        if resolver.is_null() {
            return Err("ContentResolver kosong.".to_string());
        }

        let j_uri_str = env.new_string(uri_str).map_err(|e| format!("JNI: {e}"))?;
        let uri = env
            .call_static_method(
                "android/net/Uri",
                "parse",
                "(Ljava/lang/String;)Landroid/net/Uri;",
                &[JValue::Object(&j_uri_str)],
            )
            .and_then(|v| v.l())
            .map_err(|e| {
                clear_exc(&mut env);
                format!("Uri.parse gagal: {e}")
            })?;
        if uri.is_null() {
            return Err("URI tidak valid.".to_string());
        }

        let input = env
            .call_method(
                &resolver,
                "openInputStream",
                "(Landroid/net/Uri;)Ljava/io/InputStream;",
                &[JValue::Object(&uri)],
            )
            .and_then(|v| v.l())
            .map_err(|e| {
                clear_exc(&mut env);
                format!("openInputStream gagal: {e}")
            })?;
        if input.is_null() {
            return Err("Berkas lokal tidak dapat dibuka.".to_string());
        }

        let chunk_len = 65_536usize;
        let jbuf = env
            .new_byte_array(chunk_len as i32)
            .map_err(|e| format!("new_byte_array gagal: {e}"))?;
        let mut i8_buf = vec![0i8; chunk_len];
        let mut out = Vec::new();
        let mut read_err: Option<String> = None;

        loop {
            let n = match env
                .call_method(&input, "read", "([B)I", &[JValue::Object(&jbuf)])
                .and_then(|v| v.i())
            {
                Ok(n) => n,
                Err(e) => {
                    clear_exc(&mut env);
                    read_err = Some(format!("InputStream.read gagal: {e}"));
                    break;
                }
            };
            if n <= 0 {
                break;
            }
            let count = (n as usize).min(chunk_len);
            if out.len().saturating_add(count) > max_bytes {
                read_err = Some("Ukuran berkas gambar melebihi batas aman.".to_string());
                break;
            }
            if let Err(e) = env.get_byte_array_region(&jbuf, 0, &mut i8_buf[..count]) {
                clear_exc(&mut env);
                read_err = Some(format!("get_byte_array_region gagal: {e}"));
                break;
            }
            out.extend(i8_buf[..count].iter().map(|&b| b as u8));
        }

        let _ = env.call_method(&input, "close", "()V", &[]);
        clear_exc(&mut env);

        if let Some(err) = read_err {
            return Err(err);
        }
        if out.is_empty() {
            return Err("Berkas gambar kosong.".to_string());
        }
        Ok(out)
    }

    /// Memindahkan aplikasi ke latar belakang secara aman saat tombol Back ditekan di layar depan
    /// yang sudah bersih (unduhan aktif tetap berjalan tanpa menutup paksa atau crash).
    pub fn android_move_task_to_back() -> bool {
        let Some(rt) = ANDROID_RUNTIME.get() else {
            return false;
        };
        let Ok(mut env) = rt.vm.attach_current_thread() else {
            return false;
        };
        let moved = env
            .call_method(
                rt.activity.as_obj(),
                "moveTaskToBack",
                "(Z)Z",
                &[JValue::Bool(1)],
            )
            .and_then(|v| v.z())
            .unwrap_or(false);
        clear_exc(&mut env);
        moved
    }

    /// Membuka berkas media (`content://` MediaStore atau path lokal) menjadi file descriptor
    /// baca-saja `(raw_fd, offset, length)` untuk `AMediaExtractor_setDataSourceFd`.
    pub fn android_open_readonly_fd(uri_or_path: &str) -> Result<(i32, i64, i64), String> {
        let trimmed = uri_or_path.trim();
        if trimmed.is_empty() {
            return Err("Path media kosong.".to_string());
        }

        if !trimmed.starts_with("content://") {
            let file = File::open(trimmed)
                .map_err(|e| format!("Berkas media lokal tidak ditemukan: {e}"))?;
            let len = file
                .metadata()
                .map(|m| m.len() as i64)
                .map_err(|e| format!("Gagal membaca ukuran berkas media: {e}"))?;
            if len <= 0 {
                return Err("Berkas media kosong.".to_string());
            }
            return Ok((file.into_raw_fd(), 0, len));
        }

        let rt = ANDROID_RUNTIME
            .get()
            .ok_or_else(|| "Runtime Android belum siap.".to_string())?;
        let mut env = rt
            .vm
            .attach_current_thread()
            .map_err(|e| format!("JNI attach gagal: {e}"))?;

        let resolver = env
            .call_method(
                rt.activity.as_obj(),
                "getContentResolver",
                "()Landroid/content/ContentResolver;",
                &[],
            )
            .and_then(|v| v.l())
            .map_err(|e| {
                clear_exc(&mut env);
                format!("getContentResolver gagal: {e}")
            })?;
        if resolver.is_null() {
            return Err("ContentResolver kosong.".to_string());
        }

        let j_uri_str = env.new_string(trimmed).map_err(|e| format!("JNI: {e}"))?;
        let uri = env
            .call_static_method(
                "android/net/Uri",
                "parse",
                "(Ljava/lang/String;)Landroid/net/Uri;",
                &[JValue::Object(&j_uri_str)],
            )
            .and_then(|v| v.l())
            .map_err(|e| {
                clear_exc(&mut env);
                format!("Uri.parse gagal: {e}")
            })?;
        if uri.is_null() {
            return Err("URI media tidak valid.".to_string());
        }

        let mode = env.new_string("r").map_err(|e| format!("JNI: {e}"))?;
        let pfd = env
            .call_method(
                &resolver,
                "openFileDescriptor",
                "(Landroid/net/Uri;Ljava/lang/String;)Landroid/os/ParcelFileDescriptor;",
                &[JValue::Object(&uri), JValue::Object(&mode)],
            )
            .and_then(|v| v.l())
            .map_err(|e| {
                clear_exc(&mut env);
                format!("Berkas media tidak dapat dibuka atau sudah dipindahkan: {e}")
            })?;
        if pfd.is_null() {
            clear_exc(&mut env);
            return Err("Berkas media tidak tersedia di penyimpanan.".to_string());
        }

        let stat_size = env
            .call_method(&pfd, "getStatSize", "()J", &[])
            .and_then(|v| v.j())
            .unwrap_or(-1);
        clear_exc(&mut env);

        let raw_fd = env
            .call_method(&pfd, "detachFd", "()I", &[])
            .and_then(|v| v.i())
            .map_err(|e| {
                clear_exc(&mut env);
                format!("detachFd gagal: {e}")
            })?;
        clear_exc(&mut env);

        let final_len = if stat_size > 0 {
            stat_size
        } else {
            let borrowed = ManuallyDrop::new(unsafe { File::from_raw_fd(raw_fd) });
            borrowed.metadata().map(|m| m.len() as i64).unwrap_or(0)
        };
        if final_len <= 0 {
            unsafe {
                let _ = File::from_raw_fd(raw_fd);
            }
            return Err("Ukuran berkas media tidak valid.".to_string());
        }
        Ok((raw_fd, 0, final_len))
    }

    /// Pembungkus JNI super ringan untuk `android.media.AudioTrack` (API 28+) guna pemutaran
    /// audio PCM 16-bit native dengan pengaturan kecepatan `PlaybackParams` tanpa distorsi nada.
    pub struct AndroidAudioTrack {
        track: GlobalRef,
        byte_buf: GlobalRef,
        byte_buf_cap: usize,
    }

    impl AndroidAudioTrack {
        pub fn new(sample_rate: u32, channels: u16) -> Result<Self, String> {
            let rt = ANDROID_RUNTIME
                .get()
                .ok_or_else(|| "Runtime Android belum siap.".to_string())?;
            let mut env = rt
                .vm
                .attach_current_thread()
                .map_err(|e| format!("JNI attach gagal: {e}"))?;

            let sr = sample_rate.clamp(8000, 192000) as i32;
            let ch_mask: i32 = if channels <= 1 { 4 } else { 12 }; // CHANNEL_OUT_MONO / STEREO
            let encoding_pcm_16: i32 = 2; // ENCODING_PCM_16BIT

            let min_buf = env
                .call_static_method(
                    "android/media/AudioTrack",
                    "getMinBufferSize",
                    "(III)I",
                    &[
                        JValue::Int(sr),
                        JValue::Int(ch_mask),
                        JValue::Int(encoding_pcm_16),
                    ],
                )
                .and_then(|v| v.i())
                .unwrap_or(8192)
                .max(4096);
            clear_exc(&mut env);
            let buf_bytes = (min_buf * 3).max(16_384);

            // AudioAttributes: USAGE_MEDIA (1) + CONTENT_TYPE_MOVIE (3)
            let attr_builder = env
                .new_object("android/media/AudioAttributes$Builder", "()V", &[])
                .map_err(|e| {
                    clear_exc(&mut env);
                    format!("AudioAttributes.Builder gagal: {e}")
                })?;
            let _ = env.call_method(
                &attr_builder,
                "setUsage",
                "(I)Landroid/media/AudioAttributes$Builder;",
                &[JValue::Int(1)],
            );
            let _ = env.call_method(
                &attr_builder,
                "setContentType",
                "(I)Landroid/media/AudioAttributes$Builder;",
                &[JValue::Int(3)],
            );
            let attrs = env
                .call_method(
                    &attr_builder,
                    "build",
                    "()Landroid/media/AudioAttributes;",
                    &[],
                )
                .and_then(|v| v.l())
                .map_err(|e| {
                    clear_exc(&mut env);
                    format!("AudioAttributes.build gagal: {e}")
                })?;

            // AudioFormat
            let fmt_builder = env
                .new_object("android/media/AudioFormat$Builder", "()V", &[])
                .map_err(|e| {
                    clear_exc(&mut env);
                    format!("AudioFormat.Builder gagal: {e}")
                })?;
            let _ = env.call_method(
                &fmt_builder,
                "setEncoding",
                "(I)Landroid/media/AudioFormat$Builder;",
                &[JValue::Int(encoding_pcm_16)],
            );
            let _ = env.call_method(
                &fmt_builder,
                "setSampleRate",
                "(I)Landroid/media/AudioFormat$Builder;",
                &[JValue::Int(sr)],
            );
            let _ = env.call_method(
                &fmt_builder,
                "setChannelMask",
                "(I)Landroid/media/AudioFormat$Builder;",
                &[JValue::Int(ch_mask)],
            );
            let audio_fmt = env
                .call_method(&fmt_builder, "build", "()Landroid/media/AudioFormat;", &[])
                .and_then(|v| v.l())
                .map_err(|e| {
                    clear_exc(&mut env);
                    format!("AudioFormat.build gagal: {e}")
                })?;

            // AudioTrack.Builder (MODE_STREAM = 1)
            let tr_builder = env
                .new_object("android/media/AudioTrack$Builder", "()V", &[])
                .map_err(|e| {
                    clear_exc(&mut env);
                    format!("AudioTrack.Builder gagal: {e}")
                })?;
            let _ = env.call_method(
                &tr_builder,
                "setAudioAttributes",
                "(Landroid/media/AudioAttributes;)Landroid/media/AudioTrack$Builder;",
                &[JValue::Object(&attrs)],
            );
            let _ = env.call_method(
                &tr_builder,
                "setAudioFormat",
                "(Landroid/media/AudioFormat;)Landroid/media/AudioTrack$Builder;",
                &[JValue::Object(&audio_fmt)],
            );
            let _ = env.call_method(
                &tr_builder,
                "setBufferSizeInBytes",
                "(I)Landroid/media/AudioTrack$Builder;",
                &[JValue::Int(buf_bytes)],
            );
            let _ = env.call_method(
                &tr_builder,
                "setTransferMode",
                "(I)Landroid/media/AudioTrack$Builder;",
                &[JValue::Int(1)],
            );
            let track_obj = env
                .call_method(&tr_builder, "build", "()Landroid/media/AudioTrack;", &[])
                .and_then(|v| v.l())
                .map_err(|e| {
                    clear_exc(&mut env);
                    format!("AudioTrack.build gagal: {e}")
                })?;
            if track_obj.is_null() {
                clear_exc(&mut env);
                return Err("AudioTrack null.".to_string());
            }

            let track = env
                .new_global_ref(&track_obj)
                .map_err(|e| format!("GlobalRef AudioTrack gagal: {e}"))?;
            let byte_buf_cap = 16_384usize;
            let jarr = env
                .new_byte_array(byte_buf_cap as i32)
                .map_err(|e| format!("new_byte_array AudioTrack gagal: {e}"))?;
            let byte_buf = env
                .new_global_ref(&jarr)
                .map_err(|e| format!("GlobalRef byte_buf gagal: {e}"))?;
            clear_exc(&mut env);

            Ok(Self {
                track,
                byte_buf,
                byte_buf_cap,
            })
        }

        pub fn play(&self) {
            let Some(rt) = ANDROID_RUNTIME.get() else {
                return;
            };
            let Ok(mut env) = rt.vm.attach_current_thread() else {
                return;
            };
            let _ = env.call_method(self.track.as_obj(), "play", "()V", &[]);
            clear_exc(&mut env);
        }

        pub fn pause(&self) {
            let Some(rt) = ANDROID_RUNTIME.get() else {
                return;
            };
            let Ok(mut env) = rt.vm.attach_current_thread() else {
                return;
            };
            let _ = env.call_method(self.track.as_obj(), "pause", "()V", &[]);
            clear_exc(&mut env);
        }

        pub fn flush(&self) {
            let Some(rt) = ANDROID_RUNTIME.get() else {
                return;
            };
            let Ok(mut env) = rt.vm.attach_current_thread() else {
                return;
            };
            let _ = env.call_method(self.track.as_obj(), "flush", "()V", &[]);
            clear_exc(&mut env);
        }

        pub fn set_volume(&self, gain: f32) {
            let Some(rt) = ANDROID_RUNTIME.get() else {
                return;
            };
            let Ok(mut env) = rt.vm.attach_current_thread() else {
                return;
            };
            let _ = env.call_method(
                self.track.as_obj(),
                "setVolume",
                "(F)I",
                &[JValue::Float(gain.clamp(0.0, 1.0))],
            );
            clear_exc(&mut env);
        }

        pub fn set_speed(&self, speed: f32) {
            let Some(rt) = ANDROID_RUNTIME.get() else {
                return;
            };
            let Ok(mut env) = rt.vm.attach_current_thread() else {
                return;
            };
            let Ok(params) = env.new_object("android/media/PlaybackParams", "()V", &[]) else {
                clear_exc(&mut env);
                return;
            };
            let _ = env.call_method(
                &params,
                "setSpeed",
                "(F)Landroid/media/PlaybackParams;",
                &[JValue::Float(speed.clamp(0.5, 2.0))],
            );
            let _ = env.call_method(
                &params,
                "setPitch",
                "(F)Landroid/media/PlaybackParams;",
                &[JValue::Float(1.0)],
            );
            let _ = env.call_method(
                self.track.as_obj(),
                "setPlaybackParams",
                "(Landroid/media/PlaybackParams;)V",
                &[JValue::Object(&params)],
            );
            clear_exc(&mut env);
        }

        pub fn playback_head_frames(&self) -> u32 {
            let Some(rt) = ANDROID_RUNTIME.get() else {
                return 0;
            };
            let Ok(mut env) = rt.vm.attach_current_thread() else {
                return 0;
            };
            let pos = env
                .call_method(self.track.as_obj(), "getPlaybackHeadPosition", "()I", &[])
                .and_then(|v| v.i())
                .unwrap_or(0);
            clear_exc(&mut env);
            pos as u32
        }

        /// Menulis PCM 16-bit secara non-blocking (`WRITE_NON_BLOCKING = 1`) agar thread audio
        /// tidak pernah terblokir saat jeda, seek, scrub, atau penutupan pemutar.
        pub fn write_pcm16_nonblocking(&self, pcm_bytes: &[u8]) -> i32 {
            if pcm_bytes.is_empty() {
                return 0;
            }
            let Some(rt) = ANDROID_RUNTIME.get() else {
                return -1;
            };
            let Ok(mut env) = rt.vm.attach_current_thread() else {
                return -1;
            };
            let take = pcm_bytes.len().min(self.byte_buf_cap);
            let chunk = &pcm_bytes[..take];
            let jarr: &JByteArray<'_> = self.byte_buf.as_obj().into();
            let i8_slice =
                unsafe { std::slice::from_raw_parts(chunk.as_ptr().cast::<i8>(), chunk.len()) };
            if env.set_byte_array_region(jarr, 0, i8_slice).is_err() {
                clear_exc(&mut env);
                return -1;
            }
            let written = env
                .call_method(
                    self.track.as_obj(),
                    "write",
                    "([BIII)I",
                    &[
                        JValue::Object(self.byte_buf.as_obj()),
                        JValue::Int(0),
                        JValue::Int(chunk.len() as i32),
                        JValue::Int(1), // WRITE_NON_BLOCKING
                    ],
                )
                .and_then(|v| v.i())
                .unwrap_or(-1);
            clear_exc(&mut env);
            written
        }
    }

    impl Drop for AndroidAudioTrack {
        fn drop(&mut self) {
            let Some(rt) = ANDROID_RUNTIME.get() else {
                return;
            };
            let Ok(mut env) = rt.vm.attach_current_thread() else {
                return;
            };
            let _ = env.call_method(self.track.as_obj(), "pause", "()V", &[]);
            clear_exc(&mut env);
            let _ = env.call_method(self.track.as_obj(), "flush", "()V", &[]);
            clear_exc(&mut env);
            let _ = env.call_method(self.track.as_obj(), "stop", "()V", &[]);
            clear_exc(&mut env);
            let _ = env.call_method(self.track.as_obj(), "release", "()V", &[]);
            clear_exc(&mut env);
        }
    }

    // -----------------------------------------------------------------------
    // Dekoder Gambar Native Android (`BitmapFactory` + `libjnigraphics.so`)
    // Menggantikan crate `image`/`zune-jpeg`/`png`/`image-webp` di Android
    // agar ukuran binary jauh lebih ramping sekaligus berakselerasi NEON & HEIC.
    // -----------------------------------------------------------------------

    #[repr(C)]
    #[derive(Default)]
    struct AndroidBitmapInfo {
        width: u32,
        height: u32,
        stride: u32,
        format: i32,
        flags: u32,
    }

    const ANDROID_BITMAP_FORMAT_RGBA_8888: i32 = 1;

    #[link(name = "jnigraphics")]
    extern "C" {
        fn AndroidBitmap_getInfo(
            env: *mut c_void,
            jbitmap: *mut c_void,
            info: *mut AndroidBitmapInfo,
        ) -> i32;
        fn AndroidBitmap_lockPixels(
            env: *mut c_void,
            jbitmap: *mut c_void,
            addr_ptr: *mut *mut c_void,
        ) -> i32;
        fn AndroidBitmap_unlockPixels(env: *mut c_void, jbitmap: *mut c_void) -> i32;
    }

    fn recycle_bitmap(env: &mut JNIEnv<'_>, bmp: &JObject<'_>) {
        if !bmp.is_null() {
            let _ = env.call_method(bmp, "recycle", "()V", &[]);
            clear_exc(env);
        }
    }

    /// Mendekode payload JPEG/PNG/WebP/GIF/HEIC memakai `BitmapFactory` bawaan Android
    /// lalu menyalin piksel RGBA8 langsung lewat `AndroidBitmap_lockPixels`.
    pub fn android_decode_rgba_image(
        bytes: &[u8],
        max_edge: Option<u32>,
    ) -> Result<(u32, u32, Vec<u8>), String> {
        let rt = ANDROID_RUNTIME
            .get()
            .ok_or_else(|| "Runtime Android belum siap.".to_string())?;
        let mut env = rt
            .vm
            .attach_current_thread()
            .map_err(|e| format!("Gagal attach JNI untuk dekode gambar: {e}"))?;

        let outer = env.with_local_frame(
            24,
            |env| -> jni::errors::Result<Result<(u32, u32, Vec<u8>), String>> {
                let Ok(jbytes) = env.byte_array_from_slice(bytes) else {
                    clear_exc(env);
                    return Ok(Err("Gagal menyalin buffer gambar ke JNI.".to_string()));
                };
                let byte_len = bytes.len().min(i32::MAX as usize) as i32;

                let Ok(opts) = env.new_object("android/graphics/BitmapFactory$Options", "()V", &[])
                else {
                    clear_exc(env);
                    return Ok(Err("Gagal membuat BitmapFactory.Options.".to_string()));
                };
                let Ok(argb8888) = env
                    .get_static_field(
                        "android/graphics/Bitmap$Config",
                        "ARGB_8888",
                        "Landroid/graphics/Bitmap$Config;",
                    )
                    .and_then(|v| v.l())
                else {
                    clear_exc(env);
                    return Ok(Err("Gagal membaca Bitmap.Config.ARGB_8888.".to_string()));
                };
                let _ = env.set_field(
                    &opts,
                    "inPreferredConfig",
                    "Landroid/graphics/Bitmap$Config;",
                    JValue::Object(&argb8888),
                );
                clear_exc(env);

                let mut target_dims: Option<(u32, u32)> = None;
                let mut in_sample_size: i32 = 1;

                if let Some(limit) = max_edge.filter(|&l| l > 0) {
                    let _ = env.set_field(&opts, "inJustDecodeBounds", "Z", JValue::Bool(1));
                    let _ = env.call_static_method(
                        "android/graphics/BitmapFactory",
                        "decodeByteArray",
                        "([BIILandroid/graphics/BitmapFactory$Options;)Landroid/graphics/Bitmap;",
                        &[
                            JValue::Object(&jbytes),
                            JValue::Int(0),
                            JValue::Int(byte_len),
                            JValue::Object(&opts),
                        ],
                    );
                    clear_exc(env);
                    let out_w = env
                        .get_field(&opts, "outWidth", "I")
                        .and_then(|v| v.i())
                        .unwrap_or(0);
                    let out_h = env
                        .get_field(&opts, "outHeight", "I")
                        .and_then(|v| v.i())
                        .unwrap_or(0);
                    clear_exc(env);

                    if out_w > 0 && out_h > 0 {
                        let (sw, sh) = (out_w as u32, out_h as u32);
                        if sw > limit || sh > limit {
                            let (dw, dh) = crate::ui::image_decode::compute_thumbnail_dimensions(
                                sw, sh, limit,
                            );
                            target_dims = Some((dw, dh));
                            while (sw / ((in_sample_size * 2) as u32)) >= dw
                                && (sh / ((in_sample_size * 2) as u32)) >= dh
                            {
                                in_sample_size *= 2;
                            }
                        }
                    }
                }

                // Saat tidak ada penskalaan `createScaledBitmap`, nonaktifkan premultiplied agar
                // piksel PNG transparan (mis. logo platform) langsung lurus RGBA tanpa konversi.
                let will_scale = target_dims.is_some();
                let _ = env.set_field(&opts, "inJustDecodeBounds", "Z", JValue::Bool(0));
                let _ = env.set_field(&opts, "inSampleSize", "I", JValue::Int(in_sample_size));
                let _ = env.set_field(
                    &opts,
                    "inPremultiplied",
                    "Z",
                    JValue::Bool(if will_scale { 1 } else { 0 }),
                );
                clear_exc(env);

                let mut bmp = match env
                    .call_static_method(
                        "android/graphics/BitmapFactory",
                        "decodeByteArray",
                        "([BIILandroid/graphics/BitmapFactory$Options;)Landroid/graphics/Bitmap;",
                        &[
                            JValue::Object(&jbytes),
                            JValue::Int(0),
                            JValue::Int(byte_len),
                            JValue::Object(&opts),
                        ],
                    )
                    .and_then(|v| v.l())
                {
                    Ok(obj) if !obj.is_null() => obj,
                    _ => {
                        clear_exc(env);
                        return Ok(Err(
                            "Gagal mendekode gambar melalui BitmapFactory.".to_string()
                        ));
                    }
                };

                let mut info = AndroidBitmapInfo::default();
                let rc_info = unsafe {
                    AndroidBitmap_getInfo(
                        env.get_raw().cast::<c_void>(),
                        bmp.as_raw().cast::<c_void>(),
                        &mut info,
                    )
                };
                if rc_info != 0 || info.width == 0 || info.height == 0 {
                    recycle_bitmap(env, &bmp);
                    return Ok(Err("Gagal membaca dimensi Bitmap Android.".to_string()));
                }

                if let Some((dw, dh)) = target_dims {
                    if info.width != dw || info.height != dh {
                        match env
                            .call_static_method(
                                "android/graphics/Bitmap",
                                "createScaledBitmap",
                                "(Landroid/graphics/Bitmap;IIZ)Landroid/graphics/Bitmap;",
                                &[
                                    JValue::Object(&bmp),
                                    JValue::Int(dw as i32),
                                    JValue::Int(dh as i32),
                                    JValue::Bool(1),
                                ],
                            )
                            .and_then(|v| v.l())
                        {
                            Ok(scaled) if !scaled.is_null() => {
                                let same = env.is_same_object(&scaled, &bmp).unwrap_or(false);
                                if !same {
                                    recycle_bitmap(env, &bmp);
                                    bmp = scaled;
                                }
                                let _ = unsafe {
                                    AndroidBitmap_getInfo(
                                        env.get_raw().cast::<c_void>(),
                                        bmp.as_raw().cast::<c_void>(),
                                        &mut info,
                                    )
                                };
                            }
                            _ => {
                                clear_exc(env);
                            }
                        }
                    }
                }

                // Pastikan format memori tepat RGBA_8888 (bukan RGB_565 atau RGBA_F16).
                if info.format != ANDROID_BITMAP_FORMAT_RGBA_8888 {
                    match env
                        .call_method(
                            &bmp,
                            "copy",
                            "(Landroid/graphics/Bitmap$Config;Z)Landroid/graphics/Bitmap;",
                            &[JValue::Object(&argb8888), JValue::Bool(0)],
                        )
                        .and_then(|v| v.l())
                    {
                        Ok(converted) if !converted.is_null() => {
                            recycle_bitmap(env, &bmp);
                            bmp = converted;
                            let rc2 = unsafe {
                                AndroidBitmap_getInfo(
                                    env.get_raw().cast::<c_void>(),
                                    bmp.as_raw().cast::<c_void>(),
                                    &mut info,
                                )
                            };
                            if rc2 != 0 || info.format != ANDROID_BITMAP_FORMAT_RGBA_8888 {
                                recycle_bitmap(env, &bmp);
                                return Ok(Err(
                                    "Konversi format Bitmap ke RGBA_8888 gagal.".to_string()
                                ));
                            }
                        }
                        _ => {
                            clear_exc(env);
                            recycle_bitmap(env, &bmp);
                            return Ok(Err(
                                "Format piksel Bitmap Android tidak didukung.".to_string()
                            ));
                        }
                    }
                }

                let mut pixels_ptr: *mut c_void = std::ptr::null_mut();
                let rc_lock = unsafe {
                    AndroidBitmap_lockPixels(
                        env.get_raw().cast::<c_void>(),
                        bmp.as_raw().cast::<c_void>(),
                        &mut pixels_ptr,
                    )
                };
                if rc_lock != 0 || pixels_ptr.is_null() {
                    recycle_bitmap(env, &bmp);
                    return Ok(Err("Gagal mengunci piksel Bitmap Android.".to_string()));
                }

                let w = info.width as usize;
                let h = info.height as usize;
                let row_bytes = w * 4;
                let stride = info.stride as usize;
                let mut rgba = vec![0u8; row_bytes * h];
                unsafe {
                    let src_base = pixels_ptr.cast::<u8>();
                    if stride == row_bytes {
                        std::ptr::copy_nonoverlapping(src_base, rgba.as_mut_ptr(), row_bytes * h);
                    } else {
                        for y in 0..h {
                            std::ptr::copy_nonoverlapping(
                                src_base.add(y * stride),
                                rgba.as_mut_ptr().add(y * row_bytes),
                                row_bytes,
                            );
                        }
                    }
                    let _ = AndroidBitmap_unlockPixels(
                        env.get_raw().cast::<c_void>(),
                        bmp.as_raw().cast::<c_void>(),
                    );
                }
                recycle_bitmap(env, &bmp);

                // Jika `inPremultiplied` aktif karena penskalaan, kembalikan piksel semi-transparan
                // ke RGBA lurus; piksel buram (a == 255, 100% foto JPEG) dilewati tanpa aritmetika.
                if will_scale {
                    for px in rgba.chunks_exact_mut(4) {
                        let a = px[3];
                        if a != 0 && a != 255 {
                            let a32 = a as u32;
                            px[0] = ((px[0] as u32 * 255 + (a32 >> 1)) / a32).min(255) as u8;
                            px[1] = ((px[1] as u32 * 255 + (a32 >> 1)) / a32).min(255) as u8;
                            px[2] = ((px[2] as u32 * 255 + (a32 >> 1)) / a32).min(255) as u8;
                        }
                    }
                }

                Ok(Ok((info.width, info.height, rgba)))
            },
        );

        match outer {
            Ok(res) => res,
            Err(e) => Err(format!("Kesalahan frame lokal JNI dekode gambar: {e}")),
        }
    }

    // -----------------------------------------------------------------------
    // Transport TLS Native Android (`javax.net.ssl.SSLSocketFactory` / Conscrypt)
    // Memakai BoringSSL berakselerasi ARMv8 + sertifikat sistem Android tanpa
    // menanamkan crate `rustls`, `ring`, `webpki`, dan `webpki-roots` (~700 KB).
    // -----------------------------------------------------------------------

    use std::fmt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use ureq::unversioned::transport::{
        Buffers, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout, ShutdownHandle,
        Transport,
    };

    const ANDROID_SSL_IO_BUF_BYTES: usize = 64 * 1024;

    static ANDROID_SSL_FACTORY: OnceLock<GlobalRef> = OnceLock::new();

    fn get_ssl_socket_factory(env: &mut JNIEnv<'_>) -> Result<&'static GlobalRef, ureq::Error> {
        if let Some(factory) = ANDROID_SSL_FACTORY.get() {
            return Ok(factory);
        }
        let local = env
            .call_static_method(
                "javax/net/ssl/SSLSocketFactory",
                "getDefault",
                "()Ljavax/net/SocketFactory;",
                &[],
            )
            .and_then(|v| v.l())
            .map_err(|_| {
                clear_exc(env);
                ureq::Error::Io(io::Error::other(
                    "Gagal memperoleh SSLSocketFactory bawaan Android",
                ))
            })?;
        if local.is_null() {
            return Err(ureq::Error::Io(io::Error::other(
                "SSLSocketFactory bawaan Android bernilai null",
            )));
        }
        let global = env.new_global_ref(&local).map_err(|_| {
            clear_exc(env);
            ureq::Error::Io(io::Error::other(
                "Gagal menyimpan GlobalRef SSLSocketFactory",
            ))
        })?;
        let _ = ANDROID_SSL_FACTORY.set(global);
        ANDROID_SSL_FACTORY
            .get()
            .ok_or_else(|| ureq::Error::Io(io::Error::other("Cache SSLSocketFactory kosong")))
    }

    fn timeout_to_ms(timeout: NextTimeout) -> Result<i32, ureq::Error> {
        match timeout.after {
            ureq::unversioned::transport::time::Duration::NotHappening => Ok(0),
            ureq::unversioned::transport::time::Duration::Exact(d) => {
                if d.is_zero() {
                    Err(ureq::Error::Timeout(timeout.reason))
                } else {
                    Ok(d.as_millis().clamp(1, i32::MAX as u128) as i32)
                }
            }
        }
    }

    fn take_jni_io_error(
        env: &mut JNIEnv<'_>,
        timeout: NextTimeout,
        fallback: &str,
    ) -> ureq::Error {
        if env.exception_check().unwrap_or(false) {
            if let Ok(exc) = env.exception_occurred() {
                let _ = env.exception_clear();
                if env
                    .is_instance_of(&exc, "java/net/SocketTimeoutException")
                    .unwrap_or(false)
                {
                    return ureq::Error::Timeout(timeout.reason);
                }
            } else {
                let _ = env.exception_clear();
            }
        }
        ureq::Error::Io(io::Error::new(io::ErrorKind::ConnectionReset, fallback))
    }

    struct AndroidSslInner {
        socket: GlobalRef,
        input: GlobalRef,
        output: GlobalRef,
        closed: AtomicBool,
    }

    impl AndroidSslInner {
        fn close_now(&self) {
            if self.closed.swap(true, Ordering::AcqRel) {
                return;
            }
            let Some(rt) = ANDROID_RUNTIME.get() else {
                return;
            };
            let Ok(mut env) = rt.vm.attach_current_thread() else {
                return;
            };
            let _ = env.call_method(self.socket.as_obj(), "close", "()V", &[]);
            clear_exc(&mut env);
        }
    }

    impl ShutdownHandle for AndroidSslInner {
        fn shutdown(&self) {
            self.close_now();
        }
    }

    impl Drop for AndroidSslInner {
        fn drop(&mut self) {
            self.close_now();
        }
    }

    /// Konektor TLS `ureq` khusus Android yang memakai `SSLSocketFactory` bawaan OS (Conscrypt).
    #[derive(Debug, Default)]
    pub struct AndroidConscryptConnector;

    pub struct AndroidConscryptTransport {
        inner: Arc<AndroidSslInner>,
        io_buf: GlobalRef,
        buffers: LazyBuffers,
        last_so_timeout_ms: i32,
    }

    impl fmt::Debug for AndroidConscryptTransport {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("AndroidConscryptTransport").finish()
        }
    }

    impl<In: Transport> Connector<In> for AndroidConscryptConnector {
        type Out = Either<In, AndroidConscryptTransport>;

        fn connect(
            &self,
            details: &ConnectionDetails,
            chained: Option<In>,
        ) -> Result<Option<Self::Out>, ureq::Error> {
            if !details.needs_tls() || chained.is_some() {
                return Ok(chained.map(Either::A));
            }

            let Some(authority) = details.uri.authority() else {
                return Err(ureq::Error::BadUri("URI HTTPS tanpa authority".into()));
            };
            let host = authority
                .host()
                .trim_start_matches('[')
                .trim_end_matches(']');
            let port = authority.port_u16().unwrap_or(443) as i32;

            let connect_ms = match timeout_to_ms(details.timeout)? {
                0 => 15_000,
                ms => ms.min(60_000),
            };

            let rt = ANDROID_RUNTIME.get().ok_or_else(|| {
                ureq::Error::Io(io::Error::other("Runtime Android belum diinisialisasi"))
            })?;
            let mut env = rt.vm.attach_current_thread().map_err(|_| {
                ureq::Error::Io(io::Error::other("Gagal attach JNI untuk koneksi TLS"))
            })?;

            let connect_res =
                env.with_local_frame(
                    24,
                    |env| -> jni::errors::Result<
                        Result<(Arc<AndroidSslInner>, GlobalRef), ureq::Error>,
                    > {
                        let factory = match get_ssl_socket_factory(env) {
                            Ok(f) => f,
                            Err(e) => return Ok(Err(e)),
                        };

                        // Buka soket TCP mentah ke alamat IP hasil resolusi agar tidak menduplikasi DNS
                        // sekaligus menghormati batas waktu koneksi per alamat.
                        let mut connected_raw: Option<JObject<'_>> = None;
                        let mut last_err: Option<ureq::Error> = None;
                        let addr_count = details.addrs.len();
                        let per_addr_ms = if addr_count > 1 {
                            (connect_ms / 2).max(1500)
                        } else {
                            connect_ms
                        };

                        if addr_count > 0 {
                            for addr in details.addrs.iter() {
                                let Ok(raw) = env.new_object("java/net/Socket", "()V", &[]) else {
                                    clear_exc(env);
                                    continue;
                                };
                                let _ = env.call_method(
                                    &raw,
                                    "setTcpNoDelay",
                                    "(Z)V",
                                    &[JValue::Bool(1)],
                                );
                                clear_exc(env);
                                let _ = env.call_method(
                                    &raw,
                                    "setReceiveBufferSize",
                                    "(I)V",
                                    &[JValue::Int(256 * 1024)],
                                );
                                clear_exc(env);

                                let ip_str = addr.ip().to_string();
                                let Ok(jip) = env.new_string(&ip_str) else {
                                    clear_exc(env);
                                    let _ = env.call_method(&raw, "close", "()V", &[]);
                                    clear_exc(env);
                                    continue;
                                };
                                let Ok(inet) = env
                                    .call_static_method(
                                        "java/net/InetAddress",
                                        "getByName",
                                        "(Ljava/lang/String;)Ljava/net/InetAddress;",
                                        &[JValue::Object(&jip)],
                                    )
                                    .and_then(|v| v.l())
                                else {
                                    clear_exc(env);
                                    let _ = env.call_method(&raw, "close", "()V", &[]);
                                    clear_exc(env);
                                    continue;
                                };
                                let Ok(sock_addr) = env.new_object(
                                    "java/net/InetSocketAddress",
                                    "(Ljava/net/InetAddress;I)V",
                                    &[JValue::Object(&inet), JValue::Int(addr.port() as i32)],
                                ) else {
                                    clear_exc(env);
                                    let _ = env.call_method(&raw, "close", "()V", &[]);
                                    clear_exc(env);
                                    continue;
                                };

                                if env
                                    .call_method(
                                        &raw,
                                        "connect",
                                        "(Ljava/net/SocketAddress;I)V",
                                        &[JValue::Object(&sock_addr), JValue::Int(per_addr_ms)],
                                    )
                                    .is_ok()
                                {
                                    connected_raw = Some(raw);
                                    break;
                                }
                                last_err = Some(take_jni_io_error(
                                    env,
                                    details.timeout,
                                    "Gagal menghubungkan soket TCP Android",
                                ));
                                let _ = env.call_method(&raw, "close", "()V", &[]);
                                clear_exc(env);
                            }
                        } else if let Ok(raw) = env.new_object("java/net/Socket", "()V", &[]) {
                            let _ =
                                env.call_method(&raw, "setTcpNoDelay", "(Z)V", &[JValue::Bool(1)]);
                            clear_exc(env);
                            if let Ok(jhost_direct) = env.new_string(host) {
                                if let Ok(sock_addr) = env.new_object(
                                    "java/net/InetSocketAddress",
                                    "(Ljava/lang/String;I)V",
                                    &[JValue::Object(&jhost_direct), JValue::Int(port)],
                                ) {
                                    if env
                                        .call_method(
                                            &raw,
                                            "connect",
                                            "(Ljava/net/SocketAddress;I)V",
                                            &[JValue::Object(&sock_addr), JValue::Int(connect_ms)],
                                        )
                                        .is_ok()
                                    {
                                        connected_raw = Some(raw);
                                    } else {
                                        last_err = Some(take_jni_io_error(
                                            env,
                                            details.timeout,
                                            "Gagal menghubungkan soket TCP Android",
                                        ));
                                        let _ = env.call_method(&raw, "close", "()V", &[]);
                                        clear_exc(env);
                                    }
                                }
                            }
                        }

                        let Some(raw) = connected_raw else {
                            return Ok(Err(last_err.unwrap_or(ureq::Error::ConnectionFailed)));
                        };

                        let Ok(jhost) = env.new_string(host) else {
                            clear_exc(env);
                            let _ = env.call_method(&raw, "close", "()V", &[]);
                            clear_exc(env);
                            return Ok(Err(ureq::Error::ConnectionFailed));
                        };

                        let ssl = match env
                            .call_method(
                                factory.as_obj(),
                                "createSocket",
                                "(Ljava/net/Socket;Ljava/lang/String;IZ)Ljava/net/Socket;",
                                &[
                                    JValue::Object(&raw),
                                    JValue::Object(&jhost),
                                    JValue::Int(port),
                                    JValue::Bool(1), // autoClose underlying raw socket
                                ],
                            )
                            .and_then(|v| v.l())
                        {
                            Ok(s) if !s.is_null() => s,
                            _ => {
                                let err = take_jni_io_error(
                                    env,
                                    details.timeout,
                                    "Gagal membungkus soket dengan SSLSocketFactory Android",
                                );
                                let _ = env.call_method(&raw, "close", "()V", &[]);
                                clear_exc(env);
                                return Ok(Err(err));
                            }
                        };

                        // Aktifkan verifikasi hostname HTTPS penuh (RFC 2818 / SNI) lewat Conscrypt.
                        if let Ok(params) = env
                            .call_method(
                                &ssl,
                                "getSSLParameters",
                                "()Ljavax/net/ssl/SSLParameters;",
                                &[],
                            )
                            .and_then(|v| v.l())
                        {
                            if !params.is_null() {
                                if let Ok(jhttps) = env.new_string("HTTPS") {
                                    let _ = env.call_method(
                                        &params,
                                        "setEndpointIdentificationAlgorithm",
                                        "(Ljava/lang/String;)V",
                                        &[JValue::Object(&jhttps)],
                                    );
                                    clear_exc(env);
                                    let _ = env.call_method(
                                        &ssl,
                                        "setSSLParameters",
                                        "(Ljavax/net/ssl/SSLParameters;)V",
                                        &[JValue::Object(&params)],
                                    );
                                    clear_exc(env);
                                }
                            }
                        } else {
                            clear_exc(env);
                        }

                        let _ = env.call_method(
                            &ssl,
                            "setSoTimeout",
                            "(I)V",
                            &[JValue::Int(connect_ms)],
                        );
                        clear_exc(env);

                        if env.call_method(&ssl, "startHandshake", "()V", &[]).is_err() {
                            let err = take_jni_io_error(
                                env,
                                details.timeout,
                                "Handshake TLS Android gagal",
                            );
                            let _ = env.call_method(&ssl, "close", "()V", &[]);
                            clear_exc(env);
                            return Ok(Err(err));
                        }

                        let Ok(input) = env
                            .call_method(&ssl, "getInputStream", "()Ljava/io/InputStream;", &[])
                            .and_then(|v| v.l())
                        else {
                            clear_exc(env);
                            let _ = env.call_method(&ssl, "close", "()V", &[]);
                            clear_exc(env);
                            return Ok(Err(ureq::Error::ConnectionFailed));
                        };
                        let Ok(output) = env
                            .call_method(&ssl, "getOutputStream", "()Ljava/io/OutputStream;", &[])
                            .and_then(|v| v.l())
                        else {
                            clear_exc(env);
                            let _ = env.call_method(&ssl, "close", "()V", &[]);
                            clear_exc(env);
                            return Ok(Err(ureq::Error::ConnectionFailed));
                        };

                        let Ok(ssl_g) = env.new_global_ref(&ssl) else {
                            clear_exc(env);
                            let _ = env.call_method(&ssl, "close", "()V", &[]);
                            clear_exc(env);
                            return Ok(Err(ureq::Error::ConnectionFailed));
                        };
                        let Ok(in_g) = env.new_global_ref(&input) else {
                            clear_exc(env);
                            return Ok(Err(ureq::Error::ConnectionFailed));
                        };
                        let Ok(out_g) = env.new_global_ref(&output) else {
                            clear_exc(env);
                            return Ok(Err(ureq::Error::ConnectionFailed));
                        };
                        let Ok(jbuf) = env.new_byte_array(ANDROID_SSL_IO_BUF_BYTES as i32) else {
                            clear_exc(env);
                            return Ok(Err(ureq::Error::ConnectionFailed));
                        };
                        let Ok(buf_g) = env.new_global_ref(&jbuf) else {
                            clear_exc(env);
                            return Ok(Err(ureq::Error::ConnectionFailed));
                        };

                        let inner = Arc::new(AndroidSslInner {
                            socket: ssl_g,
                            input: in_g,
                            output: out_g,
                            closed: AtomicBool::new(false),
                        });
                        Ok(Ok((inner, buf_g)))
                    },
                );

            let (inner, io_buf) = match connect_res {
                Ok(Ok(pair)) => pair,
                Ok(Err(e)) => return Err(e),
                Err(_) => return Err(ureq::Error::ConnectionFailed),
            };

            let shutdown_arc: Arc<dyn ShutdownHandle> =
                Arc::clone(&inner) as Arc<dyn ShutdownHandle>;
            (details.register_shutdown)(Arc::downgrade(&shutdown_arc))?;

            let buffers = LazyBuffers::new(
                details.config.input_buffer_size(),
                details.config.output_buffer_size(),
            );
            let transport = AndroidConscryptTransport {
                inner,
                io_buf,
                buffers,
                last_so_timeout_ms: connect_ms,
            };
            Ok(Some(Either::B(transport)))
        }
    }

    impl Transport for AndroidConscryptTransport {
        fn buffers(&mut self) -> &mut dyn Buffers {
            &mut self.buffers
        }

        fn transmit_output(
            &mut self,
            amount: usize,
            timeout: NextTimeout,
        ) -> Result<(), ureq::Error> {
            if amount == 0 {
                return Ok(());
            }
            let eff = timeout.for_write();
            let timeout_ms = timeout_to_ms(eff)?;

            let rt = ANDROID_RUNTIME.get().ok_or_else(|| {
                ureq::Error::Io(io::Error::other("Runtime Android tidak tersedia"))
            })?;
            let mut env = rt.vm.attach_current_thread().map_err(|_| {
                ureq::Error::Io(io::Error::other("Gagal attach JNI untuk tulis TLS"))
            })?;

            let data = &self.buffers.output()[..amount];
            let res =
                env.with_local_frame(8, |env| -> jni::errors::Result<Result<(), ureq::Error>> {
                    if timeout_ms != self.last_so_timeout_ms {
                        let _ = env.call_method(
                            self.inner.socket.as_obj(),
                            "setSoTimeout",
                            "(I)V",
                            &[JValue::Int(timeout_ms)],
                        );
                        clear_exc(env);
                        self.last_so_timeout_ms = timeout_ms;
                    }

                    let jarr: &JByteArray<'_> = self.io_buf.as_obj().into();
                    let mut offset = 0usize;
                    while offset < data.len() {
                        let take = (data.len() - offset).min(ANDROID_SSL_IO_BUF_BYTES);
                        let chunk = &data[offset..offset + take];
                        let i8_slice = unsafe {
                            std::slice::from_raw_parts(chunk.as_ptr().cast::<i8>(), chunk.len())
                        };
                        if env.set_byte_array_region(jarr, 0, i8_slice).is_err() {
                            let err =
                                take_jni_io_error(env, eff, "Gagal menyalin buffer tulis TLS");
                            self.inner.close_now();
                            return Ok(Err(err));
                        }
                        if env
                            .call_method(
                                self.inner.output.as_obj(),
                                "write",
                                "([BII)V",
                                &[
                                    JValue::Object(self.io_buf.as_obj()),
                                    JValue::Int(0),
                                    JValue::Int(take as i32),
                                ],
                            )
                            .is_err()
                        {
                            let err =
                                take_jni_io_error(env, eff, "Gagal menulis ke stream TLS Android");
                            self.inner.close_now();
                            return Ok(Err(err));
                        }
                        offset += take;
                    }
                    if env
                        .call_method(self.inner.output.as_obj(), "flush", "()V", &[])
                        .is_err()
                    {
                        let err = take_jni_io_error(env, eff, "Gagal flush stream TLS Android");
                        self.inner.close_now();
                        return Ok(Err(err));
                    }
                    Ok(Ok(()))
                });

            match res {
                Ok(inner_res) => inner_res,
                Err(_) => {
                    self.inner.close_now();
                    Err(ureq::Error::Io(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "Kesalahan frame JNI saat tulis TLS",
                    )))
                }
            }
        }

        fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
            let eff = timeout.for_read();
            let timeout_ms = timeout_to_ms(eff)?;

            let rt = ANDROID_RUNTIME.get().ok_or_else(|| {
                ureq::Error::Io(io::Error::other("Runtime Android tidak tersedia"))
            })?;
            let mut env = rt.vm.attach_current_thread().map_err(|_| {
                ureq::Error::Io(io::Error::other("Gagal attach JNI untuk baca TLS"))
            })?;

            let dst = self.buffers.input_append_buf();
            let want = dst.len().min(ANDROID_SSL_IO_BUF_BYTES);
            if want == 0 {
                return Ok(false);
            }

            let res = env.with_local_frame(
                8,
                |env| -> jni::errors::Result<Result<usize, ureq::Error>> {
                    if timeout_ms != self.last_so_timeout_ms {
                        let _ = env.call_method(
                            self.inner.socket.as_obj(),
                            "setSoTimeout",
                            "(I)V",
                            &[JValue::Int(timeout_ms)],
                        );
                        clear_exc(env);
                        self.last_so_timeout_ms = timeout_ms;
                    }

                    let read_n = match env
                        .call_method(
                            self.inner.input.as_obj(),
                            "read",
                            "([BII)I",
                            &[
                                JValue::Object(self.io_buf.as_obj()),
                                JValue::Int(0),
                                JValue::Int(want as i32),
                            ],
                        )
                        .and_then(|v| v.i())
                    {
                        Ok(n) => n,
                        Err(_) => {
                            let err =
                                take_jni_io_error(env, eff, "Gagal membaca stream TLS Android");
                            if !matches!(err, ureq::Error::Timeout(_)) {
                                self.inner.close_now();
                            }
                            return Ok(Err(err));
                        }
                    };

                    if read_n <= 0 {
                        if read_n < 0 {
                            self.inner.close_now();
                        }
                        return Ok(Ok(0));
                    }

                    let n = read_n as usize;
                    let jarr: &JByteArray<'_> = self.io_buf.as_obj().into();
                    let dst_i8 =
                        unsafe { std::slice::from_raw_parts_mut(dst.as_mut_ptr().cast::<i8>(), n) };
                    if env.get_byte_array_region(jarr, 0, dst_i8).is_err() {
                        let err = take_jni_io_error(env, eff, "Gagal menyalin hasil baca TLS");
                        self.inner.close_now();
                        return Ok(Err(err));
                    }
                    Ok(Ok(n))
                },
            );

            match res {
                Ok(Ok(n)) => {
                    self.buffers.input_appended(n);
                    Ok(n > 0)
                }
                Ok(Err(e)) => Err(e),
                Err(_) => {
                    self.inner.close_now();
                    Err(ureq::Error::Io(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        "Kesalahan frame JNI saat baca TLS",
                    )))
                }
            }
        }

        fn is_open(&mut self) -> bool {
            if self.inner.closed.load(Ordering::Acquire) {
                return false;
            }
            let Some(rt) = ANDROID_RUNTIME.get() else {
                return false;
            };
            let Ok(mut env) = rt.vm.attach_current_thread() else {
                return false;
            };
            let sock = self.inner.socket.as_obj();
            let is_closed = env
                .call_method(sock, "isClosed", "()Z", &[])
                .and_then(|v| v.z())
                .unwrap_or(true);
            clear_exc(&mut env);
            if is_closed {
                self.inner.closed.store(true, Ordering::Release);
                return false;
            }
            let is_connected = env
                .call_method(sock, "isConnected", "()Z", &[])
                .and_then(|v| v.z())
                .unwrap_or(false);
            clear_exc(&mut env);
            let in_shut = env
                .call_method(sock, "isInputShutdown", "()Z", &[])
                .and_then(|v| v.z())
                .unwrap_or(true);
            clear_exc(&mut env);
            let out_shut = env
                .call_method(sock, "isOutputShutdown", "()Z", &[])
                .and_then(|v| v.z())
                .unwrap_or(true);
            clear_exc(&mut env);
            is_connected && !in_shut && !out_shut
        }

        fn is_tls(&self) -> bool {
            true
        }
    }
}

#[cfg(target_os = "android")]
pub use imp::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_first_http_url_from_android_share_text() {
        assert_eq!(
            extract_first_http_url("Lihat video keren ini! https://youtu.be/kOsElFkZy1w."),
            Some("https://youtu.be/kOsElFkZy1w".to_string())
        );
        assert_eq!(
            extract_first_http_url("https://www.tiktok.com/@user/video/1234567890"),
            Some("https://www.tiktok.com/@user/video/1234567890".to_string())
        );
        assert_eq!(extract_first_http_url("teks biasa tanpa tautan"), None);
    }

    #[test]
    fn maps_common_media_extensions_to_android_mime_types() {
        assert_eq!(mime_type_for_extension("mp4"), "video/mp4");
        assert_eq!(mime_type_for_extension(".m4a"), "audio/mp4");
        assert_eq!(mime_type_for_extension("MP3"), "audio/mpeg");
        assert_eq!(mime_type_for_extension("srt"), "application/x-subrip");
    }
}
