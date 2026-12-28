<div align="center">

<img src="./assets/icon.png" alt="Logo Aplikasi Simpan" width="96" height="96" />

# Simpan

**Pengunduh video dan audio publik (non-DRM) lintas 7 platform media sosial yang super cepat, sangat ringan, dan 100% lokal.**

Dibangun secara penuh menggunakan **Full Rust** + antarmuka grafis native **`egui`** (Win32 GDI murni di Windows, `ANativeWindow` native di Android, `eframe` OpenGL di macOS & Linux), **Tokio**, dan mesin ekstraksi/unduhan kilat murni Rust (plus fallback **`yt-dlp`** di desktop untuk pembaruan rutin), tanpa WebView, tanpa Chromium, tanpa Node.js, tanpa akun, dan tanpa telemetri.

<p>
  <a href="https://github.com/doaibu0000000/Simpan/releases/latest">
    <img src="https://img.shields.io/github/v/release/doaibu0000000/Simpan?style=flat-square&color=00c1cd&label=rilis" alt="Rilis Terbaru" />
  </a>
  <a href="https://github.com/doaibu0000000/Simpan/actions/workflows/ci.yml">
    <img src="https://img.shields.io/github/actions/workflow/status/doaibu0000000/Simpan/ci.yml?branch=main&style=flat-square&label=status%20CI" alt="Status CI" />
  </a>
  <img src="https://img.shields.io/badge/sistem-Windows%20%7C%20Android%20%7C%20macOS%20%7C%20Linux-334155?style=flat-square" alt="Sistem Operasi" />
  <img src="https://img.shields.io/badge/100%25%20Rust-egui%200.33-DEA584?style=flat-square&logo=rust&logoColor=111" alt="Full Rust dan egui" />
  <a href="./LICENSE">
    <img src="https://img.shields.io/badge/lisensi-MIT-10b981?style=flat-square" alt="Lisensi MIT" />
  </a>
</p>

<p>
  <a href="#kenapa-full-rust--egui">Keunggulan</a> &middot;
  <a href="#platform-yang-didukung">Platform</a> &middot;
  <a href="#fitur-utama">Fitur</a> &middot;
  <a href="#cara-pasang">Cara Pasang</a> &middot;
  <a href="#pengembangan-lokal">Pengembangan</a> &middot;
  <a href="./docs/PANDUAN_PENGGUNA.md">Panduan Pengguna</a> &middot;
  <a href="./docs/ARSITEKTUR.md">Arsitektur</a>
</p>

<br />

<img src="./docs/assets/simpan-preview.png" alt="Tampilan Gelap Modern Simpan" width="640" />

</div>

---

## Kenapa Full Rust + egui?

Mulai versi **2.0.0**, seluruh bagian Simpan ditulis ulang secara total menggunakan **100% Rust** dengan antarmuka grafis native **`egui`**:

- **Super Cepat & Sangat Ringan:** Tanpa WebView2, WebKitGTK, Electron, Chromium, Node.js, maupun beban driver OpenGL 3D di Windows & Android (renderer CPU murni Rust `Win32 GDI` & `ANativeWindow`). Di desktop terbuka dalam ~150 ms, hanya memakan **~1-5 MB RAM** saat diam maupun setelah selesai mengunduh banyak video, berukuran **~2,9 MB** terpasang (**~1,4 MB** installer `Setup.exe`). Di Android, berkas **`.apk` ultra-ringan (~1,7 MB)** berjalan 100% murni Rust + `MediaCodec`/`MediaMuxer` bawaan OS tanpa membundel Python/FFmpeg puluhan MB.
- **Mesin Unduhan Paralel Stabil Hingga 100%:** Didukung ekstraktor kilat murni Rust di semua 7 platform, worker HTTP Range adaptif, **dynamic tail bisection ala IDM** hingga `128 KiB`, eviksi soket lambat otomatis, dan hedging straggler ekor agar kecepatan tetap kencang dari 0% sampai 100% tanpa melambat di bagian akhir.
- **Tetap Memakai `yt-dlp` di Desktop:** Platform media sosial sangat sering mengubah protokol dan struktur halamannya. Dengan dukungan fallback binary `yt-dlp` eksternal yang terpasang otomatis dan bisa diperbarui satu klik langsung dari aplikasi (`yt-dlp -U`), Simpan selalu sigap mengikuti pembaruan terbaru dari komunitas `yt-dlp`.

---

## Platform yang Didukung

Simpan mendeteksi, memvalidasi, dan menormalisasi tautan publik secara otomatis (termasuk tautan pendek dan tautan berbagi) sekaligus membuang parameter pelacakan (`si`, `igsh`, `mibextid`, `s`, `is_from_webapp`, dan sejenisnya):

| Platform | Konten yang Didukung | Tautan Pendek & Fitur Khusus |
| --- | --- | --- |
| **TikTok** | Video vertikal 9:16 (MP4 H.264), slideshow foto HD, suara publik (MP3/M4A) | `vm.tiktok.com`, `vt.tiktok.com`, ekstraktor 3 lapis & album foto |
| **YouTube** | Video hingga 4K, Shorts, postingan foto komunitas, Audio MP3/M4A, subtitle, playlist | `youtu.be`, `/post/`, `/show/VL...`, subtitle `.SRT` & CC, **Pemilih Playlist** |
| **Instagram** | Reels, foto HD & postingan Carousel banyak klip/foto | Tautan `/share/`, **Pemilih Multi-Media** & unduh album 1 kartu |
| **Facebook** | Watch, Reels, video halaman publik, foto & album publik | `fb.watch`, `/share/v/`, pembersihan judul otomatis |
| **X (Twitter)** | Video publik, foto HD multi-gambar & GIF animasi | `x.com` & `twitter.com`, sanitasi nama berkas aman |
| **Pinterest** | Video Pin publik, foto HD, idea carousel & GIF animasi | `pin.it`, konversi HEIC otomatis & domain regional |
| **Threads** | Video tunggal, foto HD & postingan multi-media | `threads.com`, `threads.net` & `/share/`, ekstraktor publik murni Rust |

---

## Fitur Utama

### Inspeksi Media & Kendali Kualitas
- **Deteksi Tautan Langsung:** Lencana platform otomatis saat mengetik, penanda jenis konten (`Playlist`, `Carousel`, `Tautan pendek`), serta penolakan otomatis terhadap domain tiruan atau halaman bukan media.
- **Pratinjau & Pilihan Kualitas Lengkap:** Lihat thumbnail, kreator, dan durasi sebelum mengunduh; pilih `Terbaik`, `1080p Full HD`, `720p HD`, `480p SD`, `Audio MP3`, `Audio M4A`, atau pilih langsung **ID format spesifik `yt-dlp`**.
- **Audio & Subtitle via FFmpeg:** Ekstrak MP3/M4A dengan pilihan bitrate (`VBR 0`, `320`, `192`, `128 kbps`), penyematan metadata dan sampul gambar otomatis, serta unduh subtitle publik `.SRT` atau tanamkan langsung ke dalam video.

### Unduh Massal, Playlist & Antrean Paralel
- **Beragam Mode Input:** Tautan tunggal, **Unduh Massal** multi-baris (mendukung komentar `#` dan deduplikasi otomatis, otomatis terbuka saat menempel 2+ baris tautan), **Pemilih Playlist YouTube**, dan **Pemilih Carousel** untuk Instagram & Threads.
- **Antrean Paralel Asinkron:** Digerakkan oleh `tokio::sync::Semaphore` (`1–6` unduhan bersamaan, bawaan `2`) dengan bilah progres langsung (persentase, kecepatan, ukuran unduhan, estimasi waktu selesai, dan tahap pemrosesan FFmpeg).
- **Kendali Tugas Bersih:** Batalkan tugas menunggu maupun berjalan (menghentikan seluruh pohon proses `yt-dlp`/`FFmpeg` dengan bersih), Coba Ulang, Buka Berkas, Tampilkan di Folder, dan notifikasi Toast melayang.

### Penyimpanan Lokal, Jaringan & Produktivitas
- **100% Lokal Tanpa Cloud:** Pengaturan (`settings.json`) dan riwayat unduhan hingga 500 entri (`history.json`) disimpan secara atomik langsung di perangkat Anda, lengkap dengan pencarian instan, filter 7 platform, dan unduh ulang satu klik.
- **Dokter Dependensi & Pembaruan `yt-dlp`:** Mendeteksi keberadaan `yt-dlp` dan `FFmpeg`, memeriksa usia rilis CalVer `yt-dlp`, menyediakan panduan pemasangan per sistem operasi, dan memperbarui `yt-dlp` langsung dari aplikasi.
- **Pengaturan Jaringan & Cookies Opsional:** Atur batas kecepatan (`--limit-rate`, mis. `500K`, `2M`, `10M`), proxy (`http://`, `https://`, `socks4://`, `socks5://`, `socks5h://`), serta cookies browser atau berkas `cookies.txt` (mati secara bawaan) dengan penyamaran kredensial otomatis di laporan diagnostik.
- **Penampil Foto HD & Pemutar Video Bawaan:** Pratinjau foto layar penuh dengan pinch-to-zoom hingga `5x`, geser realtime, dan ceklis pilihan sinkron; pemutar video layar penuh bawaan di Android tanpa popup pilih aplikasi.
- **Navigasi Modern & Pintasan Papan Ketik:** Antarmuka gelap terpadu dengan gulir seret **klik kiri tahan + geser** berinersia halus di desktop, pemantau clipboard opt-in (mati secara bawaan demi privasi), serta pintasan cepat (`Ctrl+L`/`Ctrl+K`, `Ctrl+H`, `Ctrl+B`, `Ctrl+,`, `F1`, `Esc`).

---

## Cara Pasang

### 1. Unduh & Pasang Aplikasi Simpan

Unduh berkas siap pasang terbaru melalui halaman [**Rilis GitHub**](https://github.com/doaibu0000000/simpan/releases/latest) tanpa perlu ekstrak `.zip`:

| Sistem Operasi | Berkas Rilis | Cara Pakai |
| --- | --- | --- |
| **Windows (x64)** | **`Simpan-*-windows-x64-Setup.exe`** | Klik dua kali lalu **Instal** (otomatis buat pintasan Desktop & Start Menu, tanpa perlu hak Admin/WebView2) |
| **Android (ARM64)** | **`Simpan-*-android-arm64.apk`** | Buka berkas `.apk` lalu **Pasang** (100% Full Rust ~1,7 MB, simpan otomatis ke `Download/Simpan`) |
| **macOS (Apple Silicon)** | `Simpan-*-macos-arm64.dmg` | Buka `.dmg` lalu tarik **Simpan** ke folder **Applications** |
| **Linux (Ubuntu / Debian x64)** | `Simpan-*-linux-x64.deb` | Klik dua kali atau jalankan `sudo apt install ./Simpan-*-linux-x64.deb` |

### 2. Dependensi `yt-dlp` & `FFmpeg` (Terpasang Otomatis di Desktop)

Anda **tidak perlu memasang `yt-dlp`, `FFmpeg`, maupun Visual C++ Redistributable secara manual**. Mulai versi **2.4.0**:
- Saat memasang lewat **`Simpan-*-windows-x64-Setup.exe`** (maupun saat pertama kali membuka aplikasi Simpan di Windows, macOS, atau Linux), Simpan otomatis memeriksa apakah `yt-dlp` dan `FFmpeg` sudah tersedia di komputer.
- Jika belum ada, Simpan otomatis mengunduh dan memasangnya di latar belakang tanpa hak Admin dan tanpa perlu restart, cukup pasang dan langsung pakai.
- Jika ingin memasang secara manual (misalnya untuk lingkungan offline), perintah per sistem operasi tetap tersedia di bawah:

<details open>
<summary><strong>Windows (winget)</strong></summary>

```powershell
winget install yt-dlp.yt-dlp
winget install Gyan.FFmpeg
```

</details>

<details>
<summary><strong>macOS (Homebrew)</strong></summary>

```bash
brew install yt-dlp ffmpeg
```

</details>

<details>
<summary><strong>Linux (Debian / Ubuntu)</strong></summary>

```bash
sudo apt update && sudo apt install -y ffmpeg
pipx install yt-dlp
```

</details>

---

## Pengembangan Lokal

### Prasyarat

- **Rust & Cargo** (versi stabil `1.95+`)
- **`yt-dlp`** dan **`FFmpeg`** di `PATH`
- **Khusus Linux (pustaka sistem ringan untuk `egui` OpenGL & TLS):**
  ```bash
  sudo apt update && sudo apt install -y pkg-config libssl-dev libfontconfig1-dev libxkbcommon-dev libwayland-dev libxcb-shape0-dev libxcb-xfixes0-dev libgl1-mesa-dev
  ```

### Menjalankan dari Kode Sumber

```bash
# 1. Klon repositori
git clone https://github.com/doaibu0000000/Simpan.git
cd Simpan

# 2. Jalankan aplikasi desktop Simpan (mode pengembangan)
cargo run

# 3. Bangun biner rilis yang super cepat dan sangat ringan
cargo build --release
```

### Pengujian & Pemeriksaan Kualitas

```bash
# Periksa lint ketat (Clippy tanpa peringatan)
cargo clippy --all-targets -- -D warnings

# Jalankan seluruh pengujian unit & integrasi Rust
cargo test
```

---

## Struktur Proyek

```text
Simpan/
├── Cargo.toml                   # Konfigurasi proyek 100% Rust + profil rilis ramping (LTO + strip)
├── build.rs                     # Penyematan ikon & metadata biner Windows
├── assets/                      # Ikon vektor & ikon aplikasi native (SVG, PNG, ICO)
├── docs/
│   ├── ARSITEKTUR.md            # Penjelasan arsitektur Full Rust + egui + Tokio
│   └── PANDUAN_PENGGUNA.md      # Buku panduan lengkap pemakaian, pintasan & pemecahan masalah
├── src/
│   ├── main.rs                  # Titik masuk eframe OpenGL (`glow`) + ikon jendela
│   ├── lib.rs                   # Ekspor pustaka inti & modul UI
│   ├── core/                    # Logika domain murni Rust (terpisah penuh dari UI)
│   │   ├── platform/            # Parser & normalizer 7 platform publik
│   │   ├── engine/              # Inspeksi yt-dlp, argumen aman, progress parser, runner & updater
│   │   ├── storage/             # Penyimpanan atomik settings.json & history.json
│   │   ├── http.rs              # Klien HTTP murni Rust (`ureq`) tanpa `curl`
│   │   ├── queue.rs             # Antrean paralel Tokio Semaphore (1–6)
│   │   ├── service.rs           # Layanan inspeksi, antrean, validasi folder & aksi berkas OS
│   │   ├── formatters.rs        # Pemformatan ukuran, kecepatan, ETA & waktu Bahasa Indonesia
│   │   └── diagnostics.rs       # Generator diagnostik ramah privasi
│   └── ui/                      # Antarmuka native 100% Rust menggunakan egui
│       ├── app.rs               # State utama SimpanApp & jembatan event Tokio -> egui
│       ├── theme.rs             # Tema Gelap AlurStudio Cyan & Terang
│       ├── icons.rs             # Ikon vektor tajam langsung via egui::Painter
│       ├── thumbnails.rs        # Pemuat & cache thumbnail asinkron berbatas memori
│       └── components/          # Toolbar, pil status, kartu unduhan, save bar, toast & 6 modal
└── tests/                       # Pengujian integrasi (matriks 7 platform, antrean, penyimpanan, edge-case)
```

Untuk penjelasan teknis lebih mendalam, silakan baca [**docs/ARSITEKTUR.md**](./docs/ARSITEKTUR.md).

---

## Privasi & Batasan Penggunaan

> [!IMPORTANT]
> Simpan hanya ditujukan untuk mengunduh konten **publik dan non-DRM** (atau media milik Anda sendiri / yang Anda miliki izinnya). Simpan **tidak** membobol proteksi DRM (Widevine/PlayReady/FairPlay), konten berbayar (*paywall*), akun privat tanpa izin, maupun perlindungan anti-bot/CAPTCHA.
>
> Seluruh pengaturan, riwayat unduhan, dan proses pengolahan berjalan **100% lokal** di perangkat Anda tanpa akun, tanpa sinkronisasi cloud, dan tanpa telemetri. Pengguna bertanggung jawab penuh atas kepatuhan terhadap hukum hak cipta dan ketentuan masing-masing platform.

---

## Dokumentasi & Kontribusi

- [**Panduan Pengguna**](./docs/PANDUAN_PENGGUNA.md): Panduan lengkap fitur, pintasan papan ketik, pengaturan jaringan, dan solusi kendala.
- [**Arsitektur**](./docs/ARSITEKTUR.md): Gambaran arsitektur Full Rust + `egui`, alur data asinkron, dan struktur modul.
- [**Catatan Perubahan**](./CHANGELOG.md): Riwayat versi dan pembaruan rilis.
- [**Panduan Kontribusi**](./CONTRIBUTING.md): Cara menyiapkan lingkungan lokal, menjalankan tes, dan mengirim *Pull Request*.

### Ucapan Terima Kasih

Dibangun di atas karya sumber terbuka [**Rust**](https://www.rust-lang.org/), [**egui / eframe**](https://github.com/emilk/egui), [**Tokio**](https://tokio.rs/), [**yt-dlp**](https://github.com/yt-dlp/yt-dlp), dan [**FFmpeg**](https://ffmpeg.org/). Dibuat oleh [@doaibu0000000](https://github.com/doaibu0000000) dan [@devviscode](https://github.com/devviscode).

### Lisensi

Didistribusikan di bawah [**Lisensi MIT**](./LICENSE).
