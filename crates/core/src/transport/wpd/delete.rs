use crate::error::TransportError;
use widestring::U16CString;
use windows::Win32::Devices::PortableDevices::{
    IPortableDevice, IPortableDevicePropVariantCollection, PORTABLE_DEVICE_DELETE_NO_RECURSION,
    PortableDevicePropVariantCollection,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Variant::VT_LPWSTR;

/// Bridges `IPortableDeviceContent::Delete` (not exposed by `winmtp 0.3.2`) via `windows 0.52`.
pub fn delete_wpd_object(device: &IPortableDevice, object_id: &str) -> Result<(), TransportError> {
    unsafe {
        let content = device.Content().map_err(|e| TransportError::Protocol {
            backend: "wpd",
            message: format!(
                "device.Content() (HRESULT 0x{:08X}): {}",
                e.code().0 as u32,
                e.message()
            ),
        })?;
        let ids: IPortableDevicePropVariantCollection = CoCreateInstance(
            &PortableDevicePropVariantCollection,
            None,
            CLSCTX_INPROC_SERVER,
        )
        .map_err(|e| TransportError::Protocol {
            backend: "wpd",
            message: format!(
                "PortableDevicePropVariantCollection (HRESULT 0x{:08X}): {}",
                e.code().0 as u32,
                e.message()
            ),
        })?;

        let wide = U16CString::from_str(object_id).map_err(|e| TransportError::Protocol {
            backend: "wpd",
            message: format!("invalid object id UTF-16: {e}"),
        })?;
        let mut pv = PROPVARIANT::default();
        let inner = &mut *pv.Anonymous.Anonymous;
        inner.vt = VT_LPWSTR;
        inner.Anonymous.pwszVal = windows::core::PWSTR(wide.as_ptr() as *mut u16);

        ids.Add(&pv).map_err(|e| TransportError::Protocol {
            backend: "wpd",
            message: format!(
                "prop variant collection Add (HRESULT 0x{:08X}): {}",
                e.code().0 as u32,
                e.message()
            ),
        })?;

        let mut results: Option<IPortableDevicePropVariantCollection> = None;
        content
            .Delete(
                PORTABLE_DEVICE_DELETE_NO_RECURSION.0 as u32,
                &ids,
                &mut results,
            )
            .map_err(|e| {
                TransportError::PermissionDenied(format!(
                    "WPD Delete failed (HRESULT 0x{:08X}): {}",
                    e.code().0 as u32,
                    e.message()
                ))
            })?;

        // Check per-object HRESULT if returned in `results`.
        if let Some(res_col) = results {
            let mut count = 0u32;
            if res_col.GetCount(&mut count).is_ok() && count > 0 {
                let mut item = PROPVARIANT::default();
                if res_col.GetAt(0, &mut item).is_ok() {
                    let hr_code = item.Anonymous.Anonymous.Anonymous.scode;
                    if hr_code < 0 {
                        return Err(TransportError::PermissionDenied(format!(
                            "WPD rejected deleting '{object_id}' (HRESULT 0x{hr_code:08x})"
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}
