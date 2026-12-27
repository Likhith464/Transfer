\# Project Specification: Fast Offline USB Media \& File Sync Engine



\## 1. Goal

Build a fast, offline-first, zero-cloud USB file transfer and smart sorting engine in Rust.

\- \*\*Phase 1 (Current):\*\* Windows + Android (Core Engine, CLI, Background USB Watcher + Native Popup).

\- \*\*Phase 2 (Future):\*\* macOS + iOS (`libimobiledevice` / `usbmuxd`) and Tauri 2 Desktop UI.



\## 2. Workspace Architecture (Rust Cargo Workspace)

Keep the engine 100% UI-agnostic so a Tauri 2 UI can wrap it later without rewriting logic.

\- `crates/core/` — `DeviceTransport` trait, ADB transport, Windows WPD (MTP/PTP) transport, resumable transfer manager, SQLite state DB.

\- `crates/sorter/` — Metadata parser (`nom-exif` for images + videos), filename date regex fallback, smart categorization, BLAKE3 deduplication, dry-run planner.

\- `crates/watcher/` — Background daemon that listens for device authorization events and fires a native Windows popup notification.

\- `crates/cli/` — Command-line interface (`sync`, `watch`, `devices`, `--dry-run`).



\## 3. Transport \& Protocol Rules (Windows + Android)

Implement a unified `DeviceTransport` trait with two Android backends:

1\. \*\*ADB Transport (Preferred / Fastest):\*\* Auto-selected when USB Debugging is enabled. Uses `adb track-devices` for instant authorization detection and `adb pull` / USB-tunneled TCP streaming for maximum cable speed.

2\. \*\*Windows WPD Transport (Fallback):\*\* Uses Windows Portable Devices COM API (`winmtp` / `windows-rs`) for standard \*\*MTP (File Transfer)\*\* and \*\*PTP (Photo Transfer)\*\* modes without requiring Developer Options.



\## 4. Permission-Aware Scope

Detect the phone's active USB mode automatically:

\- \*\*Photo Transfer (PTP) Mode:\*\* Scan and sort \*\*Photos \& Videos only\*\*.

\- \*\*File Transfer (MTP) or ADB Mode:\*\* Scan everything and separate into:

&#x20; - `Media/` (Camera Photos, Videos, Screenshots, Screen Recordings)

&#x20; - `Apps/<AppName>/` (WhatsApp, Telegram, Instagram, etc.)

&#x20; - `Documents/` (Downloads, PDFs, Office files, Audio)



\## 5. Smart Sorting \& Folder Structure (Simple \& Human-Readable)

\- \*\*Date Extraction Priority:\*\*

&#x20; 1. Embedded metadata (`DateTimeOriginal` / QuickTime creation date via `nom-exif`).

&#x20; 2. Filename date pattern (e.g., `IMG\_20261227\_...`, `VID-20261227-WA...`).

&#x20; 3. File modified timestamp.

&#x20; 4. `\_Unsorted/` if no valid date exists.

\- \*\*Default Output Tree:\*\*

&#x20; - `Media/YYYY/MM - Month/Photos/`

&#x20; - `Media/YYYY/MM - Month/Videos/`

&#x20; - `Media/YYYY/MM - Month/Screenshots/`

&#x20; - `Apps/<AppName>/YYYY/MM - Month/`

&#x20; - `Documents/`

\- \*\*Deduplication:\*\* Hash files with `blake3`. Store completed hashes in a local SQLite database so subsequent syncs are incremental and resumable if the USB cable disconnects.



\## 6. Transfer Modes (Copy vs. Cut)

\- \*\*Copy (Default):\*\* Read-only on the phone.

\- \*\*Cut / Move (`--mode cut`):\*\* Strictly transfer the file, compute and verify the `blake3` hash on the PC against the source, commit to SQLite, and \*\*only then\*\* delete the original file from the phone. Never delete on hash mismatch or interrupted transfer.



\## 7. Auto-Detect Background Watcher \& Popup

\- `watch` command runs silently in the background.

\- Waits until the user grants permission on the phone (`adb track-devices` flips from `unauthorized` -> `device`, or WPD reports accessible storage).

\- Immediately triggers a native Windows Toast notification showing device name, detected mode (Photo vs. File Transfer), and new item count, with a quick action to launch the sync.



\## 8. Non-Negotiables

\- Every destructive or file-moving operation MUST support `--dry-run`.

\- Unit tests required for `sorter/` using a `test\_fixtures/` directory (camera JPGs, MP4s, stripped-EXIF WhatsApp files, screenshots, duplicates).

\- No UI code in Phase 1.

