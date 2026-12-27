use std::path::Path;

#[derive(Debug)]
pub enum WicError {
    /// Windows HEIF Image Extensions (or matching WIC codec) is not installed.
    CodecMissing(String),
    Other(String),
}

impl std::fmt::Display for WicError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CodecMissing(m) | Self::Other(m) => f.write_str(m),
        }
    }
}

#[cfg(windows)]
pub fn decode_to_jpeg_wic(
    src_path: &Path,
    dst_path: &Path,
    max_px: u32,
    quality: f32,
) -> Result<(u32, u32), WicError> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR,
        IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapEncoderNoCache,
        WICBitmapInterpolationModeHighQualityCubic, WICBitmapPaletteTypeCustom,
        WICDecodeMetadataCacheOnLoad,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::core::PCWSTR;

    const WINCODEC_ERR_COMPONENTNOTFOUND: u32 = 0x8898_2F50;
    const WINCODEC_ERR_UNKNOWNIMAGEFORMAT: u32 = 0x8898_2F07;
    const WINCODEC_ERR_COMPONENTINITIALIZEFAILURE: u32 = 0x8898_2F61;
    const REGDB_E_CLASSNOTREG: u32 = 0x8004_0154;

    fn map_wic_err(ctx: &str, e: windows::core::Error) -> WicError {
        let code = e.code().0 as u32;
        let msg = format!("{ctx} (HRESULT 0x{code:08X}): {}", e.message());
        if matches!(
            code,
            WINCODEC_ERR_COMPONENTNOTFOUND
                | WINCODEC_ERR_UNKNOWNIMAGEFORMAT
                | WINCODEC_ERR_COMPONENTINITIALIZEFAILURE
                | REGDB_E_CLASSNOTREG
        ) {
            WicError::CodecMissing(msg)
        } else {
            WicError::Other(msg)
        }
    }

    struct ComGuard;
    impl Drop for ComGuard {
        fn drop(&mut self) {
            unsafe {
                CoUninitialize();
            }
        }
    }

    fn to_wide_null(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    let _ = quality;
    let wide_src = to_wide_null(src_path.as_os_str());
    let tmp_path = dst_path.with_extension("jpg.tmp");
    let wide_tmp = to_wide_null(tmp_path.as_os_str());

    let result = unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _com = hr.is_ok().then_some(ComGuard);

        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| map_wic_err("WICImagingFactory", e))?;

        let decoder = factory
            .CreateDecoderFromFilename(
                PCWSTR(wide_src.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnLoad,
            )
            .map_err(|e| map_wic_err("CreateDecoderFromFilename", e))?;

        let frame = decoder
            .GetFrame(0)
            .map_err(|e| map_wic_err("GetFrame(0)", e))?;

        let mut orig_w = 0u32;
        let mut orig_h = 0u32;
        frame
            .GetSize(&mut orig_w, &mut orig_h)
            .map_err(|e| map_wic_err("GetSize", e))?;

        let (dst_w, dst_h) = compute_fit_size(orig_w, orig_h, max_px);

        let scaler = factory
            .CreateBitmapScaler()
            .map_err(|e| map_wic_err("CreateBitmapScaler", e))?;
        scaler
            .Initialize(
                &frame,
                dst_w,
                dst_h,
                WICBitmapInterpolationModeHighQualityCubic,
            )
            .map_err(|e| map_wic_err("BitmapScaler::Initialize", e))?;

        let converter = factory
            .CreateFormatConverter()
            .map_err(|e| map_wic_err("CreateFormatConverter", e))?;
        converter
            .Initialize(
                &scaler,
                &GUID_WICPixelFormat24bppBGR,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .map_err(|e| map_wic_err("FormatConverter::Initialize", e))?;

        let stream = factory
            .CreateStream()
            .map_err(|e| map_wic_err("CreateStream", e))?;
        stream
            .InitializeFromFilename(PCWSTR(wide_tmp.as_ptr()), GENERIC_WRITE.0)
            .map_err(|e| map_wic_err("Stream::InitializeFromFilename", e))?;

        let encoder = factory
            .CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())
            .map_err(|e| map_wic_err("CreateEncoder(JPEG)", e))?;
        encoder
            .Initialize(&stream, WICBitmapEncoderNoCache)
            .map_err(|e| map_wic_err("Encoder::Initialize", e))?;

        let mut enc_frame_opt = None;
        let mut props_opt = None;
        encoder
            .CreateNewFrame(&mut enc_frame_opt, &mut props_opt)
            .map_err(|e| map_wic_err("CreateNewFrame", e))?;
        let enc_frame = enc_frame_opt
            .ok_or_else(|| WicError::Other("CreateNewFrame returned null".to_string()))?;

        if let Some(props) = props_opt {
            enc_frame
                .Initialize(&props)
                .map_err(|e| map_wic_err("FrameEncode::Initialize", e))?;
        } else {
            enc_frame
                .Initialize(None)
                .map_err(|e| map_wic_err("FrameEncode::Initialize", e))?;
        }

        enc_frame
            .SetSize(dst_w, dst_h)
            .map_err(|e| map_wic_err("SetSize", e))?;
        let mut fmt = GUID_WICPixelFormat24bppBGR;
        let _ = enc_frame.SetPixelFormat(&mut fmt);
        enc_frame
            .WriteSource(&converter, std::ptr::null())
            .map_err(|e| map_wic_err("WriteSource", e))?;
        enc_frame
            .Commit()
            .map_err(|e| map_wic_err("FrameEncode::Commit", e))?;
        encoder
            .Commit()
            .map_err(|e| map_wic_err("Encoder::Commit", e))?;

        drop(enc_frame);
        drop(encoder);
        drop(stream);
        Ok((orig_w, orig_h))
    };

    match result {
        Ok(dims) => {
            std::fs::rename(&tmp_path, dst_path).map_err(|e| {
                let _ = std::fs::remove_file(&tmp_path);
                WicError::Other(e.to_string())
            })?;
            Ok(dims)
        }
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(err)
        }
    }
}

#[cfg(not(windows))]
pub fn decode_to_jpeg_wic(
    _src_path: &Path,
    _dst_path: &Path,
    _max_px: u32,
    _quality: f32,
) -> Result<(u32, u32), WicError> {
    Err(WicError::CodecMissing(
        "Windows WIC decoder is only available on Windows".to_string(),
    ))
}

fn compute_fit_size(orig_w: u32, orig_h: u32, max_px: u32) -> (u32, u32) {
    if orig_w == 0 || orig_h == 0 {
        return (1, 1);
    }
    let max_dim = orig_w.max(orig_h);
    if max_dim <= max_px {
        return (orig_w, orig_h);
    }
    let scale = max_px as f64 / max_dim as f64;
    let w = ((orig_w as f64 * scale).round() as u32).max(1);
    let h = ((orig_h as f64 * scale).round() as u32).max(1);
    (w, h)
}
