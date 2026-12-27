# Transfer — Fast Offline USB Media & File Sync Engine

A fast, offline-first, zero-cloud USB file transfer, smart sorting, and desktop file-browser engine written in Rust and Tauri 2. Supports **Windows + Android** (ADB & WPD/MTP/PTP) and **iPhone (WPD/PTP)** with `.HEIC`/`.HEIF` decoding via Windows Imaging Component (WIC).

## Download for Windows x64

Download **Transfer-Portable-Windows-x64.zip** from [Releases](https://github.com/Likhith464/Transfer./releases/latest). Extract the ZIP and run Transfer.exe. The app requires the WebView2 Runtime. To upgrade, quit Transfer from the system tray before replacing the previous files. Test Copy with disposable files before using Cut.

## Features

- **Unified Device Transports (`usb-sync-core`)**
  - **ADB (preferred / fastest):** Connects directly over `127.0.0.1:5037` (`track-devices`, `LIS2`/`STA2`/`RECV` with `adb pull` fallback), supporting exact-offset resume and > 4 GiB files.
  - **Windows WPD (MTP & PTP):** Uses `winmtp` + `windows` COM on a dedicated MTA worker thread with persistent session reuse, global serialization lock, explicit `IStream` release, and retry-on-busy (`HRESULT 0x800700AA`).
  - **iPhone (WPD/PTP):** Detects Apple devices (`vid_05ac` / `"Apple"` / `"iPhone"` / `"iPad"`), handles locked/untrusted prompts cleanly, restricts scope to Photos & Videos, and locks mode to safe **Copy** (disabling **Cut**).
- **1 MB Streaming & Inline BLAKE3 Verification**
  - Streams straight to disk via `1 MiB` chunk buffers + `BufWriter` (`.part` staging + atomic rename) while hashing incrementally with BLAKE3 so multi-GB videos use near-zero RAM and avoid redundant disk re-reads.
  - SQLite WAL state database (`%LOCALAPPDATA%\usb-sync\state.db`, kept outside OneDrive) tracks resumable checkpoints, deduplication digests, and verified Cut audit records.
  - Safe **Copy** mode by default; **Cut** mode requires explicit confirmation plus PC-disk and independent source BLAKE3 verification before deletion.
  - Pre-flight disk space check (keeps a 2 GiB safety buffer), `--limit <N>`, and `--max-size <MB>` flags for low-storage testing.
- **Smart Sorting (`usb-sync-sorter`)**
  - Date extraction priority: embedded metadata (`nom-exif` for JPG/HEIC/MP4/MOV) → filename regex → modified timestamp → `_Unsorted/`.
  - Organizes into `Media/YYYY/MM - Month/{Photos,Videos,Screenshots}/`, `Apps/<AppName>/YYYY/MM - Month/`, and `Documents/`.
  - Classifies `.heic`/`.heif` as Photos, `.mov` as Videos, and ignores iOS `.aae` edit sidecars.
- **Background USB Watcher (`usb-sync-watcher`)**
  - Listens for ADB authorization transitions and WPD storage readiness, scans new items read-only against SQLite, and fires native Windows Toast notifications (`tauri-winrt-notification`).
  - Automatically pauses polling and event emissions while a transfer is active.
- **Tauri 2 Desktop App (`apps/desktop/`)**
  - Interactive 2-pane file explorer with cached scan index (selected transfers never re-scan the phone), live MB/s progress, and exact error/HRESULT reporting.
  - Lazy HQ thumbnails (`480px`, `Lanczos3` / Windows WIC for `.heic`/`.heif` with WPD JPEG fallback and *HEIF Image Extensions* notice), 350ms hover-to-preview (photos, looping muted videos `≤ 40 MB`, PDFs `≤ 25 MB`), and click-to-preview modal (images, videos, native WebView2 PDF viewer + **Open Externally**).
  - Preempts background thumbnail/preview I/O immediately when a transfer starts, keeps running in the System Tray, supports optional launch-on-boot (`tauri-plugin-autostart`), and provides **Open Folder in Explorer** / **Reveal File** (`tauri-plugin-opener`).
  - Styled with the bundled **Google Sans** variable font family and Organic Liquid Glass theme (`apps/desktop/DESIGN.md`).

## Workspace Layout

| Path | Description |
| --- | --- |
| `crates/sorter/` | `nom-exif` metadata extraction, classification, BLAKE3 dedup, dry-run tree planner |
| `crates/core/` | `DeviceTransport` trait, ADB & WPD backends, SQLite WAL store, resumable & verified transfer engine |
| `crates/watcher/` | Background USB authorization daemon & native Windows Toast notifier |
| `crates/cli/` | `usb-sync` CLI (`devices`, `sync`, `watch`, `status`, `verify`) |
| `apps/desktop/` | React + Vite frontend (`src/`) and Tauri 2 Rust backend (`src-tauri/`) |
| `test_fixtures/` | Synthetic test corpus covering EXIF/QuickTime metadata, apps, duplicates, collisions, and exclusions |
| `spec.md` | Original project specification |

## Prerequisites (Windows)

- **Rust** (`stable-x86_64-pc-windows-gnu` or `msvc`; GNU toolchain uses MinGW-w64 `gcc` and Rustup's `self-contained` library directory)
- **Node.js & npm** (use `npm.cmd` in PowerShell if script execution policy blocks `npm.ps1`)
- **ADB** (optional, recommended for fastest Android transfers; auto-detected on `PATH` or `%LOCALAPPDATA%\Android\Sdk\platform-tools\adb.exe`)
- **HEIF Image Extensions** from Microsoft Store (optional, enables full-res `.HEIC`/`.HEIF` previews via Windows WIC; falls back to embedded JPEG thumbnails if absent)

## Backup locations and verification

Each destination has its own file index. Opening an older state database adds a location table in a transaction. Back up the database with the app closed before using this build on a real library. A normal scan uses size and last modification time to recognize an unchanged local file. Use the following command for a full content check of indexed copies.

~~~powershell
cargo run -p usb-sync-cli -- verify --dest D:\PhoneSync --rehash
~~~

## Build, Test & Run

### Tests (Core Engine, Sorter, Watcher, CLI)

```powershell
cargo test --workspace --exclude usb-sync-desktop
```

### CLI Usage

```powershell
cargo run -p usb-sync-cli -- devices
cargo run -p usb-sync-cli -- sync --dest D:\PhoneSync --mode copy --dry-run
cargo run -p usb-sync-cli -- sync --dest D:\PhoneSync --limit 10 --max-size 20
cargo run -p usb-sync-cli -- watch --background
```

### Desktop App (Tauri 2)

Clone into a Windows-safe folder such as Transfer-fixed. The upstream name ends in a period. Open apps/desktop/README.md for browser preview and native build instructions.

```powershell
cd apps/desktop
npm.cmd ci
npm.cmd run build     # production frontend bundle -> apps/desktop/dist/
npm.cmd run tauri dev # launch interactive desktop app
```

To type-check the Tauri backend without launching the UI:

```powershell
cargo check -p usb-sync-desktop
```

> **Note for GNU toolchain on Windows:** Ensure MinGW `gcc` (e.g. `C:\gcc\bin`) is on `PATH` and `LIBRARY_PATH` points to `%USERPROFILE%\.rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\lib\self-contained`.

## Storage & Safety Notes

- The SQLite state database (`state.db`), `.part` staging files, and `watcher.log` live in `%LOCALAPPDATA%\usb-sync\` so they stay out of OneDrive sync folders.
- Preview files are cached temporarily in `$CACHE/usb-sync-preview/` and deleted on exit/quit; resized thumbnails persist in `$CACHE/usb-sync-thumbs/` keyed by `blake3(file_id:mtime)`.
- Always test on **Copy** mode first when trying a new device cable or OEM USB driver.

## License

Licensed under the [MIT License](LICENSE).
