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
        let (activity_global, api_level, sys_cutout_mask, ime_mask) = {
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

            (activity_global, api_level, sys_cutout_mask, ime_mask)
        };

        let base_internal = internal_data_path.unwrap_or_else(|| PathBuf::from("/data/local/tmp"));
        let config_dir = base_internal.join("Simpan");
        let staging_dir = base_internal.join("staging");
        let _ = fs::create_dir_all(&config_dir);
        let _ = fs::create_dir_all(&staging_dir);

        let external_downloads_dir = external_data_path.map(|p| {
            let d = p.join("Download");
            let _ = fs::create_dir_all(&d);
            d
        });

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
