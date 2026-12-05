//! Environment probe for `segcap-rec probe`: what can this machine capture
//! and encode? Designed for CI logs and bug reports, so every sub-check
//! reports its own error instead of failing the whole probe.

use anyhow::Result;

/// Probe the environment and return a JSON document.
pub fn probe() -> Result<serde_json::Value> {
    #[cfg(windows)]
    {
        win::probe()
    }
    #[cfg(not(windows))]
    {
        Err(crate::UnsupportedPlatform.into())
    }
}

#[cfg(windows)]
mod win {
    use crate::source::CapturedFrame;
    use crate::winerr::HrExt;
    use crate::{audio, convert, d3d, encoder, sysinfo, wgc};
    use anyhow::{Context, Result};
    use serde_json::{json, Value};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

    /// Run one real conversion: a solid white BGRA texture through the
    /// D3D11 video processor, read back as NV12, checked against the BT.709
    /// limited-range values (Y 235, Cb = Cr = 128). Catches drivers that
    /// create the processor fine but produce garbage or fail on Blt.
    fn gpu_conversion_self_test(dev: &d3d::D3D) -> Result<Value> {
        const W: u32 = 64;
        const H: u32 = 64;
        let pixels = vec![0xFFu8; (W * H * 4) as usize];
        let desc = D3D11_TEXTURE2D_DESC {
            Width: W,
            Height: H,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: W * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex = None;
        // SAFETY: valid descriptor, initial data covering the whole texture
        // (`pixels` outlives the call), and out pointer.
        unsafe {
            dev.device
                .CreateTexture2D(&desc, Some(&init), Some(&mut tex))
        }
        .ctx("ID3D11Device::CreateTexture2D(BGRA 64x64 test pattern)")?;
        let frame = CapturedFrame {
            texture: tex.context("CreateTexture2D returned no texture")?,
            timestamp: 0,
            content_width: W,
            content_height: H,
            rotation: crate::geometry::Rotation::None,
            _hold: None,
        };
        let mut conv = convert::GpuConverter::new(dev, W, H, 30)?;
        let nv12 = conv.convert(&frame).context("VideoProcessorBlt")?;
        let mut staging = None;
        let data = convert::readback_nv12(dev, &nv12, W, H, &mut staging)?;
        let (w, h) = (W as usize, H as usize);
        let y = data[(h / 2) * w + w / 2];
        let uv = w * h + (h / 4) * w + ((w / 2) & !1);
        let (cb, cr) = (data[uv], data[uv + 1]);
        let ok = y.abs_diff(235) <= 3 && cb.abs_diff(128) <= 3 && cr.abs_diff(128) <= 3;
        Ok(json!({
            "ok": ok,
            "white_yuv": [y, cb, cr],
            "expected_yuv": [235, 128, 128],
        }))
    }

    fn err(e: anyhow::Error) -> Value {
        json!({ "error": format!("{e:#}") })
    }

    pub fn probe() -> Result<Value> {
        sysinfo::set_dpi_awareness();
        let _com = crate::winerr::ComGuard::mta()?;
        let monitors = d3d::monitors();
        let (monitor_json, vp_json) = match &monitors {
            Ok(ms) => {
                let list: Vec<Value> = ms
                    .iter()
                    .map(|m| serde_json::to_value(&m.info).unwrap_or(Value::Null))
                    .collect();
                // Try the full GPU conversion path on the primary monitor's adapter.
                let vp = match ms.iter().find(|m| m.info.primary).or(ms.first()) {
                    Some(m) => match d3d::create_device(&m.adapter, &m.adapter_info) {
                        Ok(dev) => match convert::GpuConverter::new(&dev, 640, 360, 30) {
                            Ok(_) => json!({
                                "adapter": m.adapter_info.name,
                                "available": true,
                                "self_test": gpu_conversion_self_test(&dev).unwrap_or_else(err),
                            }),
                            Err(e) => {
                                json!({ "adapter": m.adapter_info.name, "available": false, "error": format!("{e:#}") })
                            }
                        },
                        Err(e) => err(e),
                    },
                    None => json!({ "available": false, "error": "no monitor" }),
                };
                (Value::Array(list), vp)
            }
            Err(e) => (json!({ "error": format!("{e:#}") }), Value::Null),
        };
        let adapters = match d3d::adapters() {
            Ok(a) => Value::Array(
                a.into_iter()
                    .map(|(i, _)| serde_json::to_value(i).unwrap_or(Value::Null))
                    .collect(),
            ),
            Err(e) => err(e),
        };
        let encoders = match encoder::list_h264_encoders() {
            Ok(list) => serde_json::to_value(list)?,
            Err(e) => err(e),
        };
        let aac = match audio::AacEncoder::new() {
            Ok(a) => json!({ "available": true, "name": a.name }),
            Err(e) => json!({ "available": false, "error": format!("{e:#}") }),
        };
        let endpoint = audio::probe_endpoint();
        Ok(json!({
            "os_version": sysinfo::os_version(),
            "device_name": sysinfo::computer_name(),
            "wgc": {
                "supported": wgc::is_supported(),
                "cursor_capture_property": wgc::has_session_property("IsCursorCaptureEnabled"),
                "border_property": wgc::has_session_property("IsBorderRequired"),
                "min_update_interval_property": wgc::has_session_property("MinUpdateInterval"),
            },
            "monitors": monitor_json,
            "adapters": adapters,
            "video_processor": vp_json,
            "h264_encoders": encoders,
            "aac_encoder": aac,
            "audio_render_endpoint": endpoint,
        }))
    }
}
