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
    use crate::{audio, convert, d3d, encoder, sysinfo, wgc};
    use anyhow::Result;
    use serde_json::{json, Value};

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
                            Ok(_) => json!({ "adapter": m.adapter_info.name, "available": true }),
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
