# Transfer desktop

The Windows desktop app connects to real phones through the Rust transfer engine. **Cut can delete originals from the phone.** Use Copy and disposable samples for the first device test. A browser preview uses synthetic files and has no native USB connection.

## Desktop behavior in 1.0.1

- Changes in either destination field are stored in the local state database. The same folder is used for the next browse and device notification count, even after restarting. Clear the field to restore the default on restart.
- The in-app device notification slides away after 30 seconds. A new notification starts a new timer.
- Closing the window offers Minimize to tray, Quit and Cancel. Minimizing keeps transfers running. Quitting requests cancellation before closing. The tray menu also has a direct Quit command.
- A second launch in the same Windows session restores the running window. Silent startup leaves an existing instance alone. Before upgrading, quit every older copy from the tray.

## Local development

Use a Windows-compatible folder name such as Transfer.

With the prerequisites in the root README and the locked frontend dependencies available, run these commands from apps/desktop.

~~~powershell
npm.cmd run dev
npm.cmd run build
npm.cmd run tauri dev
~~~

Run each separately. The first command starts the browser preview. Stop it before starting native development so port 1420 is free. The second builds the frontend. The third starts the native app and USB watcher.

After building the frontend, the following commands run from the repository root.

~~~powershell
cargo check --workspace --all-targets --locked
cargo test --workspace --exclude usb-sync-desktop --locked
cargo build --locked -p usb-sync-desktop --features custom-protocol
~~~

The last command embeds the built interface into a debug executable. Installer bundling is disabled. Use a fresh dry run after changing the selection, device, transfer mode, limits or destination. The review directory contains simulated browser and CLI tests. Use disposable files when checking physical devices.

The interface uses the two Google Sans files in public/fonts. See OFL.txt there. Acrylic and HEIF decoding depend on the Windows environment.
