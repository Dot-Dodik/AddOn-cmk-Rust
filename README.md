# Checkmk Add-on Suite — Rust Edition (`cmk-noc` & `cmk-exporter`)

Implementasi **Full-Rust berkinerja tinggi dan super hemat memori (~15 MB RAM)** yang menggabungkan **2 project produksi** untuk ekosistem **Checkmk Monitoring (Raw / Community & Enterprise v2.2–v2.5+)**:

1. **`crates/cmk-noc` — Checkmk NOC Command Center (`Axum` Single-Binary Server, Port `3010`)**
   Web server operasional *real-time* yang dikemas dalam **1 binary Rust tunggal** (antarmuka web sudah di-*embed* langsung di dalam binary tanpa butuh Node.js):
   - **Banner `Kesehatan Global Seluruh Device` Cerdas (`INFRA` vs `ENDPOINT`):** Membedakan otomatis perangkat **Jaringan / Infrastruktur 24x7** (**MikroTik, Router Ruijie/Reyee, AP UniFi/Ruijie/Omada, Switch Manage, Switch PoE, Firewall, Server**) dengan perangkat **Client Endpoint** (**PC, Laptop, PDA**). PC/Laptop/PDA yang dimatikan tidak memicu status Kritis Global kecuali pada service perangkat keras permanen **`Health_Battery`** dan **`Storage_Health`** (`Health_Storage`), sedangkan perangkat Jaringan 24x7 yang `DOWN` atau `CRITICAL` langsung memicu alarm merah **`KRITIS — JARINGAN DOWN`**.
   - **Koneksi Hybrid Super Cepat (`~15–39ms`):** Memadukan *HTTP Keep-Alive Connection Pool* (`TCP_NODELAY`) dengan jalur cepat **Rust Livestatus C++ Socket Bridge** untuk penarikan ribuan *service* secara instan, sambil tetap menggunakan **Checkmk REST API v1.0** untuk **One-Click Acknowledge**.
   - **Kartu Host 5 Kolom Ringkas & Panel Kontak User/PIC (`Cardbook`):** Menampilkan **Device UP** di urutan teratas (`Critical` -> `Warning` -> `Normal`), lengkap dengan editor **Email & No. WhatsApp tiap User/PIC, IT Ops, & Atasan** langsung di popup detail kartu host beserta tombol aksi cepat **Kirim via Server**, **Email via Laptop (`mailto:`)**, dan **WA via Laptop (`wa.me`)**.
   - **Pilihan Tema `Standar` (Terang) & `Dark` (Calm Slate) + `Wallboard Mode`:** Nyaman untuk pemantauan NOC 24/7.
   - **Penjadwalan Jam Harian per Peran & Eskalasi Multi-Kanal:** *Background worker* asinkron (`Tokio` + `DashMap`) mendukung **Jadwal Jam Harian terpisah** untuk **NOC / IT Ops**, **User / PIC**, dan **Atasan** (akurat zona waktu `WIB/WITA/WIT` dengan *Smart Digest* anti-spam & opsi hari kerja Senin–Jumat), maupun mode *Real-Time Cooldown*, melalui **SMTP Email (`lettre`)**, **WhatsApp Webhook**, dan **Telegram Bot**.

2. **`crates/cmk-exporter` — Checkmk Historical Excel (`.xlsx`) & RRD Exporter (`musl` Static Binary CGI)**
   Mesin CGI berkecepatan tinggi yang ditulis **100% menggunakan Rust Standard Library murni (*zero external crate*)** dan dikompilasi menjadi *static binary* (`x86_64-unknown-linux-musl` < 1 MB):
   - Berjalan langsung di dalam Apache CGI OMD Checkmk (`/<site>/cmk_excel`) **tanpa instalasi paket apa pun** dan kebal terhadap perubahan versi Python bawaan Checkmk.
   - Membaca **Unix Socket Livestatus** (`fixed16`) dan arsip **`rrdtool`**, lalu merakit **7 cakupan laporan** ke dalam workbook **`.xlsx` OOXML hingga 9 sheet detail** (*Ringkasan Eksekutif, Status Service Live, Detail Metrik & PerfData, SLA Availability, Log Historis Alert, Statistik Metrik RRD, Data Grafik Time-Series, Matriks Perbandingan Loss/Latency, & hingga 8 Grafik Garis Native Microsoft Excel `LineChart`*), dengan sel metrik otomatis dikosongkan saat perangkat sedang *offline*.
   - **14 Preset Rentang Waktu (`5 Menit` s/d `4 Tahun`)** dengan efek tombol aktif menyala, ditambah tab **Perbandingan Loss & Latency Jaringan Multi-Target**.
   - Dilengkapi *hook* tipis menu Checkmk (`checkmk-addon/cmk_addon_menu.py`) untuk menampilkan menu **`Export > Data`** serta **2 ikon Sidebar Kiri Checkmk (`Excel Exporter` & `NOC Command Center`)** dengan deteksi IP server otomatis.

---

## Arsitektur Sistem

```mermaid
flowchart TB
    subgraph Client["Browser Operator / Layar TV NOC"]
        CMK_UI["Checkmk Web GUI (:8081)<br/>Sidebar Kiri & Export > Data"]
        NOC_UI["Embedded NOC UI (:3010)<br/>Tema Standar / Dark & Wallboard"]
        EXP_UI["Portal Exporter (/:site/cmk_excel)<br/>Preset 5 Menit - 4 Tahun & Grafik Loss"]
    end

    subgraph NOC_Container["Container: checkmk-noc-rust (Debian Slim Non-Root, ~15MB RAM)"]
        AXUM["cmk-noc Binary (Rust + Axum + Tokio)<br/>Embedded UI + REST Proxy + Rate Limiter"]
        PERF["Rust Perfdata & SMART Parser<br/>CPU, RAM, NVMe/SSD/HDD %, RTT"]
        WORKER["Tokio Alert Escalation Worker<br/>DashMap Cooldown & Supervisor Escalation"]
        DATA[("Volume /app/data<br/>cmk-connection.json & noc-settings.json")]
    end

    subgraph CMK_Container["Server / Container Checkmk (OMD Site)"]
        CGI_BIN["index.cgi (Rust Static musl Binary)<br/>cmk_excel_exporter — Zero External Crate"]
        MENU_PY["Menu Hook Tipis (~120 baris)<br/>cmk_addon_menu.py"]
        REST["Checkmk REST API v1.0"]
        SOCK[("Livestatus Unix Socket<br/>tmp/run/live")]
        RRD[("RRDtool Perfdata Archives<br/>var/pnp4nagios/perfdata")]
    end

    subgraph Notify["Kanal Notifikasi"]
        SMTP["SMTP Email (lettre TLS)"]
        TG["Telegram Bot API"]
        WA["WhatsApp Webhook"]
    end

    CMK_UI -->|"Klik Ikon Sidebar / Iframe"| NOC_UI
    CMK_UI -->|"Klik Export Excel / Sidebar"| EXP_UI
    NOC_UI <-->|"JSON & One-Click Ack"| AXUM
    AXUM --> PERF
    AXUM <--> DATA
    AXUM -->|"Fast-Path (~15-39ms): ?action=api_noc_live"| CGI_BIN
    AXUM -->|"Acknowledge & Fallback: REST API v1.0"| REST
    EXP_UI <-->|"Download .xlsx / Grafik Loss"| CGI_BIN
    MENU_PY -.->|"Registrasi Menu"| CMK_UI
    CGI_BIN -->|"Binary LQL fixed16"| SOCK
    CGI_BIN -->|"rrdtool fetch AVERAGE/MAX"| RRD
    WORKER --> AXUM
    WORKER --> SMTP
    WORKER --> TG
    WORKER --> WA
```

---

## Bahasa Pemrograman & Tech Stack Detail

| Komponen | Bahasa & Target | Crate / Pustaka Utama | Keunggulan Teknis |
| :--- | :--- | :--- | :--- |
| **`cmk-noc` Server** | **Rust 2021** (`x86_64-unknown-linux-gnu` / Windows) | `axum 0.7`, `tokio 1`, `reqwest 0.12` (`rustls`), `lettre 0.11`, `dashmap 6`, `serde`, `tracing` | Server HTTP asinkron konkurensi tinggi, TLS murni Rust (`rustls`), penggunaan RAM sangat rendah (~15 MB), *rate-limiting* per IP, dan *graceful shutdown* (`SIGTERM`/`SIGINT`). |
| **`cmk-noc` Web UI** | **HTML5 + CSS Variables + Vanilla ES2022** (Tersemat via `include_str!`) | Tanpa Node.js / Tanpa Runtime Eksternal | Disajikan langsung dari memori binary Rust dengan waktu muat sub-milidetik, mendukung mode `Standar` & `Dark`. |
| **`cmk-exporter` CGI** | **Rust 2021** (`x86_64-unknown-linux-musl` *100% Static*) | **100% Rust `std` (Zero External Dependencies)** | Binary tunggal < 1 MB dengan kalkulator IEEE CRC-32, pembungkus PKZIP, perakit XML OOXML `.xlsx` & `LineChart`, klien socket `AF_UNIX` Livestatus, serta parser `rrdtool`. |
| **Checkmk Menu Hook** | **Python 3** & **Bash** | `cmk.gui.main_menu`, `cmk.gui.view_renderer` | Jembatan tipis pendaftaran ikon ke GUI internal Checkmk beserta skrip otomasi pemasangan Apache CGI OMD. |

---

## Struktur Direktori Cargo Workspace

```text
checkmk-addon-rust/
├── Cargo.toml                        # Konfigurasi Cargo Workspace & profil rilis ukuran mikro (LTO + strip)
├── crates/
│   ├── cmk-noc/                      # [PROJECT 1] Server NOC Command Center (Rust Axum)
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── main.rs               # Router HTTP Axum, Rate Limiter, Security Headers, /api/healthz
│   │       ├── types.rs              # Kontrak data Host, Service, Telemetry, Alert, & Pengaturan
│   │       ├── perfdata.rs           # Parser perf_data & pengaya CPU, RAM, SSD/HDD Health, RTT (+ Unit Test)
│   │       ├── cmk_client.rs         # Klien REST API v1.0 Checkmk, Livestatus Bridge, & Cache RwLock
│   │       ├── store.rs              # Penyimpanan JSON atomik (.tmp + rename) di /app/data
│   │       ├── notifier.rs           # Pengirim SMTP (lettre), Telegram HTML, & WhatsApp Webhook
│   │       ├── alert_worker.rs       # Background worker eskalasi berjenjang & auto-reset pemulihan
│   │       ├── mock_data.rs          # Generator simulasi NOC realistis
│   │       └── ui.html               # Antarmuka Web NOC tersemat (Mode Standar/Dark, Global Health, Cards)
│   └── cmk-exporter/                 # [PROJECT 2] Checkmk CGI Excel (.xlsx) & RRD Exporter (Pure Rust std)
│       ├── Cargo.toml
│       └── src/
│           ├── main.rs               # Router Apache CGI (Portal, Catalog, Compare JSON, .xlsx/.csv Download)
│           ├── livestatus.rs         # Klien Unix Socket Livestatus fixed16 & parser tabel JSON 2D (+ Unit Test)
│           ├── rrd.rs                # Pembaca metadata XML PNP4Nagios, rrdtool fetch, & detektor Packet Loss
│           ├── xlsx.rs               # Generator PKZIP CRC-32, OOXML Workbook, & Native Excel LineChart (+ Unit Test)
│           └── portal.html           # Portal Web Interaktif (14 Preset Waktu 5m-4y & Kanvas Grafik Loss)
├── checkmk-addon/
│   ├── cmk_addon_menu.py             # Hook pendaftaran menu Export > Data & 2 Ikon Sidebar Kiri Checkmk
│   └── install_cmk_rust.sh           # Installer binary statis Rust CGI ke dalam OMD Site Checkmk
├── Dockerfile                        # Multi-stage builder (membangun cmk-noc + bundel statis musl /opt/cmk-addon)
├── docker-compose.yml                # Orkestrasi container checkmk-noc-rust
└── .env.example                      # Contoh variabel lingkungan
```

---

## Cara Instalasi & Penggunaan Lengkap

### Tahap 1: Jalankan NOC Command Center (Rust) di Docker
Server **tidak perlu** menginstal Rust/`cargo` karena seluruh proses kompilasi dilakukan otomatis di dalam *multi-stage* `Dockerfile`:

```bash
git clone https://github.com/Dot-Dodik/AddOn-cmk-Rust.git
cd AddOn-cmk-Rust
docker compose up -d --build
```

Buka **`http://<IP-SERVER-DOCKER>:3010`** di browser, lalu klik tombol **`Koneksi Checkmk`** di pojok kanan atas untuk memasukkan URL Checkmk, Site ID, dan Automation Secret Anda.

---

### Tahap 2: Pasang Binary Statis Rust Exporter & Menu Sidebar ke Container Checkmk
Saat `docker compose up -d --build` selesai, container `checkmk-noc-rust` sudah menyiapkan bundel binary statis Linux (`musl`) siap pakai di dalam `/opt/cmk-addon`.

Jalankan **3 perintah ini** di host Linux tempat container `checkmk` berada (ganti `checkmk` dengan nama container Checkmk Anda dan `cmk` dengan Site ID Anda):

```bash
rm -rf /tmp/cmk-rust-addon
docker cp checkmk-noc-rust:/opt/cmk-addon /tmp/cmk-rust-addon
docker exec -u root checkmk rm -rf /tmp/cmk-rust-addon
docker cp /tmp/cmk-rust-addon checkmk:/tmp/cmk-rust-addon
docker exec -u root checkmk bash /tmp/cmk-rust-addon/install_cmk_rust.sh cmk
```

*(Opsional: Jika container NOC berjalan di IP berbeda dari Checkmk, tambahkan URL-nya di akhir perintah, misal: `... install_cmk_rust.sh cmk http://10.10.1.50:3010`).*

Tekan **`Ctrl + F5`** di browser Checkmk Anda—ikon **Excel Exporter** dan **NOC Command Center** langsung aktif di bilah kiri Checkmk!

---

### Menjalankan & Menguji Secara Lokal dengan Cargo (Development)

```bash
cargo test --workspace
cargo run -p cmk-noc
```

Endpoint *healthcheck* dapat diperiksa kapan saja di:
```bash
curl http://127.0.0.1:3010/api/healthz
```
