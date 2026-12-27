# Repo 1 — Organic Liquid Glass UI

A standalone React/Vite/Tauri 2 UI starter, not a working USB transfer engine. Import the extracted folder into Antigravity or VS Code. Keep existing SPEC.md and Rust workspace unchanged. Transfer, device, popup and history are explicitly simulated; no source files are accessed or deleted.

## Windows setup
Install Node.js, Rust stable, Microsoft C++ Build Tools and WebView2 per https://v2.tauri.app/start/prerequisites/. Copy your two original Google Sans TTF uploads into `public/fonts/` using their original filenames (see that folder's README). Then from the extracted folder run:

```
npm install
npm run dev
```

Open the local URL for a browser preview. For the actual native window with Windows Acrylic:

```
npm run tauri dev
```

Initial dependency installation needs internet; the built UI uses local assets. Native window effects are OS-dependent; transparency settings and Windows versions may affect appearance. Use Settings → Opaque fallback for readability. No fake background gradient. CSS glass edges are approximations, not true optical refraction of external windows.

## Integration
Use src/main.jsx and src/style.css as the starting frontend. Merge the window configuration and permissions into the real Tauri shell rather than replacing the existing Rust workspace. Replace simulated state with engine IPC commands/events; use SPEC.md for exact command signatures and capabilities. Implement authorization-aware device discovery, scope filtering, dry-run plans, verified transfer, resumability and explicit source deletion confirmation. Never ship simulated success as real success. Add tray watcher and native popup integration separately. The demo popup is in-window only. No production installer is configured; enable bundling and supply icons when integrating.

## Verification
Source syntax and JSON configuration can be checked independently; Windows-native behavior and dependency builds must be tested on Windows. See DESIGN.md for visual requirements.
