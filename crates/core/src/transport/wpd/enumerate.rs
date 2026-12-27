use crate::error::TransportError;
use crate::transport::{
    AuthState, DeviceDescriptor, DeviceId, RemoteEntry, ScanScope, ScanStats, StorageRoot,
    TransportKind, UsbMode,
};
use std::collections::{HashMap, VecDeque};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use usb_sync_sorter::should_prune_dir;
use widestring::U16CString;
use windows::Win32::Devices::PortableDevices::{
    IPortableDevice, IPortableDeviceContent, IPortableDeviceKeyCollection,
    IPortableDeviceProperties, IPortableDeviceValues, PortableDeviceFTM,
    PortableDeviceKeyCollection, PortableDeviceValues, WPD_CLIENT_MAJOR_VERSION,
    WPD_CLIENT_MINOR_VERSION, WPD_CLIENT_NAME, WPD_CLIENT_REVISION, WPD_CONTENT_TYPE_FOLDER,
    WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT, WPD_DEVICE_FRIENDLY_NAME, WPD_DEVICE_MANUFACTURER,
    WPD_DEVICE_MODEL, WPD_DEVICE_OBJECT_ID, WPD_DEVICE_PROTOCOL, WPD_DEVICE_SERIAL_NUMBER,
    WPD_FUNCTIONAL_CATEGORY_STORAGE, WPD_FUNCTIONAL_OBJECT_CATEGORY, WPD_OBJECT_CONTENT_TYPE,
    WPD_OBJECT_DATE_MODIFIED, WPD_OBJECT_NAME, WPD_OBJECT_ORIGINAL_FILE_NAME, WPD_OBJECT_SIZE,
    WPD_STORAGE_CAPACITY, WPD_STORAGE_FREE_SPACE_IN_BYTES,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
use windows::core::{PCWSTR, PWSTR};

/// Extracts the USB serial segment from a Windows WPD device interface path
/// (e.g. `\\?\usb#vid_18d1&pid_4ee2#R5CR123456X#{6ac27878-...}` -> `Some("R5CR123456X")`).
pub fn parse_usb_serial_from_wpd_id(raw_id: &str) -> Option<String> {
    let lower = raw_id.to_ascii_lowercase();
    let usb_pos = lower.find("usb#")?;
    let parts: Vec<&str> = raw_id[usb_pos..].split('#').collect();
    if parts.len() >= 3 {
        let candidate = parts[2].trim();
        // Skip Windows composite/generated instance IDs containing '&' (not real USB serials).
        if !candidate.is_empty() && !candidate.contains('&') {
            return Some(candidate.to_string());
        }
    }
    None
}

const IPHONE_UNLOCK_MSG: &str = "Unlock your iPhone and tap 'Trust This Computer'";

/// Detects Apple/iPhone/iPad WPD devices by USB vendor ID (`vid_05ac`) or device strings.
pub fn is_apple_iphone(
    raw_id: &str,
    friendly: &str,
    manufacturer: Option<&str>,
    model: Option<&str>,
) -> bool {
    let raw_l = raw_id.to_ascii_lowercase();
    if raw_l.contains("vid_05ac") {
        return true;
    }
    let matches_apple = |s: &str| {
        let l = s.to_ascii_lowercase();
        l.contains("apple") || l.contains("iphone") || l.contains("ipad")
    };
    matches_apple(friendly)
        || manufacturer.map(matches_apple).unwrap_or(false)
        || model.map(matches_apple).unwrap_or(false)
}

/// Discovers WPD devices via `winmtp::Provider` (matching directly by `basic.device_id()`)
/// and enriches mode/serial/storage readiness via `windows 0.52`.
/// Already-open sessions in `open_devices` reuse their cached descriptor without re-opening.
pub fn enumerate_wpd_devices(
    open_devices: &HashMap<
        String,
        (
            windows::Win32::Devices::PortableDevices::IPortableDevice,
            DeviceDescriptor,
        ),
    >,
) -> Result<Vec<DeviceDescriptor>, TransportError> {
    let provider = winmtp::Provider::new().map_err(|e| TransportError::Protocol {
        backend: "wpd",
        message: format!("winmtp Provider init failed: {e}"),
    })?;
    let basic_devices = provider
        .enumerate_devices()
        .map_err(|e| TransportError::Protocol {
            backend: "wpd",
            message: format!("winmtp enumerate_devices failed: {e}"),
        })?;

    let mut out = Vec::with_capacity(basic_devices.len());
    for basic in &basic_devices {
        let friendly = basic.friendly_name().to_string();
        let raw_id = basic.device_id();
        let key = format!("wpd:{raw_id}");

        if let Some((_, cached_desc)) = open_devices.get(&key) {
            out.push(cached_desc.clone());
            continue;
        }

        match open_com_device(&raw_id) {
            Ok((device, desc)) => {
                unsafe {
                    let _ = device.Close();
                }
                out.push(desc);
            }
            Err(err) => {
                let is_iphone = is_apple_iphone(&raw_id, &friendly, None, None);
                let status_message = if is_iphone {
                    Some(IPHONE_UNLOCK_MSG.to_string())
                } else if err.to_string().contains("0x80070005") {
                    Some("Unlock your device and allow USB access".to_string())
                } else {
                    None
                };
                out.push(DeviceDescriptor {
                    id: DeviceId(key),
                    serial_or_hw_id: parse_usb_serial_from_wpd_id(&raw_id).unwrap_or_default(),
                    display_name: friendly,
                    manufacturer: None,
                    model: None,
                    transport: if is_iphone {
                        TransportKind::WpdPtp
                    } else {
                        TransportKind::WpdMtp
                    },
                    mode: if is_iphone {
                        UsbMode::PhotoTransferPtp
                    } else {
                        UsbMode::FileTransferMtp
                    },
                    auth_state: AuthState::Unauthorized,
                    device_kind: is_iphone.then(|| "iphone_ptp".to_string()),
                    status_message,
                });
            }
        }
    }

    Ok(out)
}

pub fn open_com_device(
    raw_id: &str,
) -> Result<(IPortableDevice, DeviceDescriptor), TransportError> {
    unsafe {
        let client_info: IPortableDeviceValues =
            CoCreateInstance(&PortableDeviceValues, None, CLSCTX_INPROC_SERVER).map_err(|e| {
                TransportError::Protocol {
                    backend: "wpd",
                    message: format!("PortableDeviceValues: {e}"),
                }
            })?;
        let app_name = U16CString::from_str("usb-sync").unwrap();
        let _ = client_info.SetStringValue(&WPD_CLIENT_NAME, PCWSTR(app_name.as_ptr()));
        let _ = client_info.SetUnsignedIntegerValue(&WPD_CLIENT_MAJOR_VERSION, 0);
        let _ = client_info.SetUnsignedIntegerValue(&WPD_CLIENT_MINOR_VERSION, 1);
        let _ = client_info.SetUnsignedIntegerValue(&WPD_CLIENT_REVISION, 0);

        let device: IPortableDevice =
            CoCreateInstance(&PortableDeviceFTM, None, CLSCTX_INPROC_SERVER).map_err(|e| {
                TransportError::Protocol {
                    backend: "wpd",
                    message: format!("PortableDeviceFTM: {e}"),
                }
            })?;
        let wide_id = U16CString::from_str(raw_id).map_err(|e| TransportError::Protocol {
            backend: "wpd",
            message: format!("invalid device id UTF-16: {e}"),
        })?;
        device
            .Open(PCWSTR(wide_id.as_ptr()), &client_info)
            .map_err(|e| TransportError::Unauthorized(format!("{raw_id}: {e}")))?;

        let content = device.Content().map_err(|e| TransportError::Protocol {
            backend: "wpd",
            message: format!("device.Content(): {e}"),
        })?;
        let props = content.Properties().map_err(|e| TransportError::Protocol {
            backend: "wpd",
            message: format!("content.Properties(): {e}"),
        })?;

        let dev_obj_id = WPD_DEVICE_OBJECT_ID;
        let vals = get_values_batch(
            &props,
            dev_obj_id,
            &[
                WPD_DEVICE_FRIENDLY_NAME,
                WPD_DEVICE_MANUFACTURER,
                WPD_DEVICE_MODEL,
                WPD_DEVICE_SERIAL_NUMBER,
                WPD_DEVICE_PROTOCOL,
            ],
        );
        let friendly = vals
            .as_ref()
            .and_then(|v| read_string(v, &WPD_DEVICE_FRIENDLY_NAME))
            .unwrap_or_else(|| raw_id.to_string());
        let manufacturer = vals
            .as_ref()
            .and_then(|v| read_string(v, &WPD_DEVICE_MANUFACTURER));
        let model = vals
            .as_ref()
            .and_then(|v| read_string(v, &WPD_DEVICE_MODEL));
        let serial = vals
            .as_ref()
            .and_then(|v| read_string(v, &WPD_DEVICE_SERIAL_NUMBER))
            .filter(|s| !s.trim().is_empty())
            .or_else(|| parse_usb_serial_from_wpd_id(raw_id))
            .unwrap_or_default();
        let protocol = vals
            .as_ref()
            .and_then(|v| read_string(v, &WPD_DEVICE_PROTOCOL))
            .unwrap_or_default();

        let storages = match list_storage_roots(&device) {
            Ok(s) => s,
            Err(e) => {
                tracing::debug!(device = %friendly, error = %e, "list_storage_roots failed");
                Vec::new()
            }
        };
        let is_iphone =
            is_apple_iphone(raw_id, &friendly, manufacturer.as_deref(), model.as_deref());
        let (mode, transport) = if is_iphone {
            (UsbMode::PhotoTransferPtp, TransportKind::WpdPtp)
        } else {
            detect_usb_mode(&device, &protocol, &storages)
        };
        let auth_state = if storages.is_empty() {
            AuthState::Unauthorized
        } else {
            AuthState::Ready
        };
        let status_message = if is_iphone && storages.is_empty() {
            Some(IPHONE_UNLOCK_MSG.to_string())
        } else {
            None
        };

        Ok((
            device,
            DeviceDescriptor {
                id: DeviceId(format!("wpd:{raw_id}")),
                serial_or_hw_id: serial,
                display_name: friendly,
                manufacturer,
                model,
                transport,
                mode,
                auth_state,
                device_kind: is_iphone.then(|| "iphone_ptp".to_string()),
                status_message,
            },
        ))
    }
}

fn detect_usb_mode(
    device: &IPortableDevice,
    protocol: &str,
    storages: &[StorageRoot],
) -> (UsbMode, TransportKind) {
    let proto_lower = protocol.to_ascii_lowercase();
    if proto_lower.contains("ptp") || proto_lower.contains("picture") {
        return (UsbMode::PhotoTransferPtp, TransportKind::WpdPtp);
    }

    // Heuristic fallback for Android OEM drivers reporting generic "MTP:" while in Photo Transfer mode:
    // PTP mode typically exposes only DCIM/Pictures (no Download/Documents/Android directories).
    if let Some(first) = storages.first() {
        let top_dirs = list_child_names(device, &first.root_handle).unwrap_or_default();
        let has_full_storage_dirs = top_dirs.iter().any(|n| {
            matches!(
                n.to_ascii_lowercase().as_str(),
                "download" | "documents" | "android" | "music" | "whatsapp" | "telegram"
            )
        });
        if !top_dirs.is_empty() && !has_full_storage_dirs {
            return (UsbMode::PhotoTransferPtp, TransportKind::WpdPtp);
        }
    }

    (UsbMode::FileTransferMtp, TransportKind::WpdMtp)
}

pub fn list_storage_roots(device: &IPortableDevice) -> Result<Vec<StorageRoot>, TransportError> {
    unsafe {
        let content = device.Content().map_err(com_err)?;
        let props = content.Properties().map_err(com_err)?;
        let mut out = Vec::new();
        for obj_id in enum_child_ids(&content, "DEVICE")? {
            let Ok(wide) = U16CString::from_str(&obj_id) else {
                continue;
            };
            let p_id = PCWSTR(wide.as_ptr());
            let Some(vals) = get_values_batch(
                &props,
                p_id,
                &[
                    WPD_OBJECT_CONTENT_TYPE,
                    WPD_FUNCTIONAL_OBJECT_CATEGORY,
                    WPD_OBJECT_NAME,
                    WPD_STORAGE_CAPACITY,
                    WPD_STORAGE_FREE_SPACE_IN_BYTES,
                ],
            ) else {
                continue;
            };
            if read_guid(&vals, &WPD_OBJECT_CONTENT_TYPE)
                != Some(WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT)
            {
                continue;
            }
            let total_bytes = read_u64(&vals, &WPD_STORAGE_CAPACITY);
            let category = read_guid(&vals, &WPD_FUNCTIONAL_OBJECT_CATEGORY);
            let is_storage = category == Some(WPD_FUNCTIONAL_CATEGORY_STORAGE)
                || (category.is_none() && total_bytes.is_some());
            if !is_storage {
                continue;
            }
            let label = read_string(&vals, &WPD_OBJECT_NAME).unwrap_or_else(|| obj_id.clone());
            let free_bytes = read_u64(&vals, &WPD_STORAGE_FREE_SPACE_IN_BYTES);
            out.push(StorageRoot {
                storage_id: obj_id.clone(),
                label,
                root_handle: obj_id,
                total_bytes,
                free_bytes,
            });
        }
        Ok(out)
    }
}

fn should_prune_for_mode(rel_dir: &str, scope: &ScanScope) -> bool {
    if should_prune_dir(rel_dir, scope.include_whatsapp_sent) {
        return true;
    }
    if scope.mode == UsbMode::PhotoTransferPtp {
        let top = rel_dir
            .replace('\\', "/")
            .to_ascii_lowercase()
            .trim_start_matches('/')
            .split('/')
            .next()
            .unwrap_or("")
            .to_string();
        if matches!(
            top.as_str(),
            "download"
                | "documents"
                | "android"
                | "music"
                | "alarms"
                | "notifications"
                | "ringtones"
        ) {
            return true;
        }
    }
    false
}

pub fn scan_device_files(
    device: &IPortableDevice,
    scope: &ScanScope,
    entry_tx: &mpsc::Sender<RemoteEntry>,
    cancel: &CancellationToken,
) -> Result<ScanStats, TransportError> {
    unsafe {
        let content = device.Content().map_err(com_err)?;
        let props = content.Properties().map_err(com_err)?;
        let roots = list_storage_roots(device)?;
        let mut stats = ScanStats::default();

        for root in roots {
            if !scope.storage_ids.is_empty() && !scope.storage_ids.contains(&root.storage_id) {
                continue;
            }
            let mut queue = VecDeque::new();
            queue.push_back((root.root_handle.clone(), String::new()));

            while let Some((obj_id, rel_dir)) = queue.pop_front() {
                if cancel.is_cancelled() {
                    return Err(TransportError::Cancelled);
                }
                if should_prune_for_mode(&rel_dir, scope) {
                    continue;
                }
                stats.dirs_visited += 1;
                let children = match enum_child_ids(&content, &obj_id) {
                    Ok(c) => c,
                    Err(_) => {
                        stats.skipped_unreadable += 1;
                        continue;
                    }
                };
                for child_id in children {
                    if cancel.is_cancelled() {
                        return Err(TransportError::Cancelled);
                    }
                    let Ok(wide_child) = U16CString::from_str(&child_id) else {
                        continue;
                    };
                    let p_id = PCWSTR(wide_child.as_ptr());
                    let vals = get_values_batch(
                        &props,
                        p_id,
                        &[
                            WPD_OBJECT_CONTENT_TYPE,
                            WPD_OBJECT_ORIGINAL_FILE_NAME,
                            WPD_OBJECT_NAME,
                            WPD_OBJECT_SIZE,
                            WPD_OBJECT_DATE_MODIFIED,
                        ],
                    );
                    let Some(vals) = vals else {
                        stats.skipped_unreadable += 1;
                        continue;
                    };
                    let ctype = read_guid(&vals, &WPD_OBJECT_CONTENT_TYPE);
                    let name = read_string(&vals, &WPD_OBJECT_ORIGINAL_FILE_NAME)
                        .or_else(|| read_string(&vals, &WPD_OBJECT_NAME))
                        .unwrap_or_else(|| child_id.clone());
                    let rel_path = if rel_dir.is_empty() {
                        name.clone()
                    } else {
                        format!("{rel_dir}/{name}")
                    };

                    if ctype == Some(WPD_CONTENT_TYPE_FOLDER)
                        || ctype == Some(WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT)
                    {
                        if !should_prune_for_mode(&rel_path, scope) {
                            queue.push_back((child_id, rel_path));
                        }
                    } else {
                        let size = read_u64(&vals, &WPD_OBJECT_SIZE).unwrap_or(0);
                        let mtime = read_date_epoch(&vals, &WPD_OBJECT_DATE_MODIFIED);
                        stats.files_discovered += 1;
                        stats.total_bytes += size;
                        let entry = RemoteEntry {
                            storage_id: root.storage_id.clone(),
                            logical_rel_path: rel_path,
                            backend_handle: child_id,
                            file_name: name,
                            size_bytes: size,
                            modified_at_epoch: mtime,
                            mime_hint: None,
                        };
                        if entry_tx.blocking_send(entry).is_err() {
                            return Ok(stats);
                        }
                    }
                }
            }
        }
        Ok(stats)
    }
}

fn list_child_names(
    device: &IPortableDevice,
    parent_id: &str,
) -> Result<Vec<String>, TransportError> {
    unsafe {
        let content = device.Content().map_err(com_err)?;
        let props = content.Properties().map_err(com_err)?;
        let mut names = Vec::new();
        for cid in enum_child_ids(&content, parent_id)? {
            if let Ok(wide) = U16CString::from_str(&cid) {
                if let Some(vals) =
                    get_values_batch(&props, PCWSTR(wide.as_ptr()), &[WPD_OBJECT_NAME])
                {
                    if let Some(name) = read_string(&vals, &WPD_OBJECT_NAME) {
                        names.push(name);
                    }
                }
            }
        }
        Ok(names)
    }
}

unsafe fn enum_child_ids(
    content: &IPortableDeviceContent,
    parent_id: &str,
) -> Result<Vec<String>, TransportError> {
    let wide_parent = U16CString::from_str(parent_id).map_err(|e| TransportError::Protocol {
        backend: "wpd",
        message: format!("invalid parent id: {e}"),
    })?;
    unsafe {
        let enumerator = content
            .EnumObjects(0, PCWSTR(wide_parent.as_ptr()), None)
            .map_err(com_err)?;
        let mut ids = Vec::new();
        let mut batch = [PWSTR::null(); 32];
        loop {
            let mut fetched = 0u32;
            let hr = enumerator.Next(&mut batch, &mut fetched);
            if fetched == 0 {
                break;
            }
            for p in batch.iter().take(fetched as usize) {
                if !p.is_null() {
                    ids.push(p.to_string().unwrap_or_default());
                    windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
                }
            }
            if hr.is_err() || fetched < 32 {
                break;
            }
        }
        Ok(ids)
    }
}

unsafe fn get_values_batch(
    props: &IPortableDeviceProperties,
    obj_id: PCWSTR,
    key_list: &[PROPERTYKEY],
) -> Option<IPortableDeviceValues> {
    unsafe {
        let keys: IPortableDeviceKeyCollection =
            CoCreateInstance(&PortableDeviceKeyCollection, None, CLSCTX_INPROC_SERVER).ok()?;
        for k in key_list {
            keys.Add(k).ok()?;
        }
        props.GetValues(obj_id, &keys).ok()
    }
}

unsafe fn read_string(vals: &IPortableDeviceValues, key: &PROPERTYKEY) -> Option<String> {
    unsafe {
        let pw = vals.GetStringValue(key).ok()?;
        let s = pw.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(pw.0 as *const _));
        s
    }
}

unsafe fn read_u64(vals: &IPortableDeviceValues, key: &PROPERTYKEY) -> Option<u64> {
    unsafe { vals.GetUnsignedLargeIntegerValue(key).ok() }
}

unsafe fn read_guid(
    vals: &IPortableDeviceValues,
    key: &PROPERTYKEY,
) -> Option<windows::core::GUID> {
    unsafe { vals.GetGuidValue(key).ok() }
}

unsafe fn read_date_epoch(vals: &IPortableDeviceValues, key: &PROPERTYKEY) -> Option<i64> {
    unsafe {
        let pv = vals.GetValue(key).ok()?;
        let vt = pv.Anonymous.Anonymous.vt.0;
        if vt == 7 {
            // VT_DATE: OLE automation days since 1899-12-30 (25569 days before Unix epoch).
            let ole_days = pv.Anonymous.Anonymous.Anonymous.date;
            if ole_days > 25569.0 {
                return Some(((ole_days - 25569.0) * 86_400.0) as i64);
            }
        } else if vt == 64 {
            // VT_FILETIME: 100-ns intervals since 1601-01-01 (11644473600 s before Unix epoch).
            let ft = pv.Anonymous.Anonymous.Anonymous.filetime;
            let ticks = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
            let secs = (ticks / 10_000_000) as i64 - 11_644_473_600;
            if secs > 0 {
                return Some(secs);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{is_apple_iphone, parse_usb_serial_from_wpd_id};

    #[test]
    fn detects_apple_iphone_by_vid_or_strings() {
        assert!(is_apple_iphone(
            r"\\?\usb#vid_05ac&pid_12a8#00008101#{6ac27878-a6fa-4155-ba85-f98f491d4f33}",
            "Portable Device",
            None,
            None
        ));
        assert!(is_apple_iphone(
            r"\\?\usb#vid_1234&pid_5678#abc",
            "Alice's iPhone",
            Some("Apple Inc."),
            None
        ));
        assert!(!is_apple_iphone(
            r"\\?\usb#vid_18d1&pid_4ee2#R5CR123456X",
            "Pixel 8",
            Some("Google"),
            Some("Pixel 8")
        ));
    }

    #[test]
    fn extracts_serial_from_wpd_interface_path() {
        assert_eq!(
            parse_usb_serial_from_wpd_id(
                r"\\?\usb#vid_18d1&pid_4ee2#R5CR123456X#{6ac27878-a6fa-4155-ba85-f98f491d4f33}"
            ),
            Some("R5CR123456X".to_string())
        );
        assert_eq!(
            parse_usb_serial_from_wpd_id(
                r"\\?\usb#vid_04e8&pid_6860&ms_comp_mtp#6&12345&0&0000#{6ac27878-a6fa-4155-ba85-f98f491d4f33}"
            ),
            None
        );
    }
}

fn com_err(e: windows::core::Error) -> TransportError {
    let code = e.code().0 as u32;
    TransportError::Protocol {
        backend: "wpd",
        message: format!("HRESULT 0x{code:08X}: {}", e.message()),
    }
}
