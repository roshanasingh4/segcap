//! DXGI Desktop Duplication fallback source.
//!
//! Used when WGC is unavailable (older Windows, some remote/virtual
//! sessions) or when forced by config. Differences from WGC that this
//! module makes up for:
//! - duplication delivers the desktop without the mouse cursor and reports
//!   the pointer position and shape separately. The cursor is composited
//!   here (`crate::cursor` decodes the three shape formats): the desktop
//!   image is kept pristine in one texture, and each output frame is that
//!   image plus the cursor, so a moving cursor never leaves a trail and a
//!   pointer-only update still yields a new frame. If compositing ever
//!   fails it is switched off (and `cursor_in_video` in the display
//!   geometry turns false) rather than failing the recording;
//! - a rotated monitor is delivered as its unrotated surface. The frame is
//!   tagged with the rotation and the converter turns it upright.
//!
//! Access is lost on desktop switches (UAC secure desktop, lock screen,
//! mode changes). The duplication is re-created and the last frame is
//! repeated meanwhile.
//!
//! The acquired desktop image is copied into a texture we own and released
//! at once, so the OS can keep composing.

use crate::clock::SessionClock;
use crate::cursor::{clip_to_surface, surface_position, Sprite};
use crate::d3d::{Monitor, D3D};
use crate::geometry::Rotation;
use crate::source::{CapturedFrame, FrameSource};
use crate::winerr::HrExt;
use anyhow::{bail, Context, Result};
use std::ffi::c_void;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
};

/// The pointer as last reported by the duplication.
#[derive(Default)]
struct Pointer {
    /// Shape, already turned to match the unrotated surface.
    sprite: Option<Sprite>,
    /// Size of the upright shape.
    upright: (u32, u32),
    /// Top-left of the shape on the (upright) output.
    position: (i32, i32),
    visible: bool,
}

pub struct DuplicationSource {
    output: IDXGIOutput1,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dup: Option<IDXGIOutputDuplication>,
    /// The desktop image without the cursor.
    desktop: Option<(ID3D11Texture2D, D3D11_TEXTURE2D_DESC)>,
    /// What is handed out: the desktop image with the cursor drawn in.
    composed: Option<ID3D11Texture2D>,
    /// CPU-readable scratch for the pixels under the cursor.
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    pointer: Pointer,
    shape_buf: Vec<u8>,
    /// False once compositing failed; frames then carry no cursor.
    cursor_ok: bool,
    rotation: Rotation,
    device_name: String,
    lost_logged: bool,
    /// The first frame after (re)creating the duplication always carries
    /// the full desktop image, even when `LastPresentTime` is 0 (static
    /// desktop); without this a static screen would never yield a frame.
    need_first: bool,
}

fn duplicate(
    output: &IDXGIOutput1,
    device: &ID3D11Device,
    name: &str,
) -> Result<IDXGIOutputDuplication> {
    // SAFETY: valid output and device on the same adapter.
    unsafe { output.DuplicateOutput(device) }.with_ctx(|| {
        format!(
            "IDXGIOutput1::DuplicateOutput({name}) (E_ACCESSDENIED: secure desktop or session 0; \
             DXGI_ERROR_UNSUPPORTED: hybrid GPU adapter mismatch or old driver; \
             DXGI_ERROR_NOT_CURRENTLY_AVAILABLE: too many duplication clients)"
        )
    })
}

fn create_texture(
    device: &ID3D11Device,
    desc: &D3D11_TEXTURE2D_DESC,
    what: &str,
) -> Result<ID3D11Texture2D> {
    let mut tex = None;
    // SAFETY: valid descriptor and out pointer.
    unsafe { device.CreateTexture2D(desc, None, Some(&mut tex)) }.with_ctx(|| {
        format!(
            "ID3D11Device::CreateTexture2D({what} {}x{} format {})",
            desc.Width, desc.Height, desc.Format.0
        )
    })?;
    tex.context("CreateTexture2D returned no texture")
}

impl DuplicationSource {
    pub fn new(monitor: &Monitor, d3d: &D3D) -> Result<Self> {
        let output: IDXGIOutput1 = monitor
            .output
            .cast()
            .ctx("IDXGIOutput::QueryInterface(IDXGIOutput1)")?;
        let dup = duplicate(&output, &d3d.device, &monitor.info.device_name)?;
        // SAFETY: valid duplication object.
        let desc = unsafe { dup.GetDesc() };
        let rotation = Rotation::from_dxgi(desc.Rotation.0);
        tracing::info!(
            capture_method = "dxgi_duplication",
            monitor = %monitor.info.device_name,
            width = desc.ModeDesc.Width,
            height = desc.ModeDesc.Height,
            rotation_degrees = rotation.degrees(),
            system_memory = desc.DesktopImageInSystemMemory.as_bool(),
            "DXGI Desktop Duplication started (the cursor is composited by the recorder)"
        );
        Ok(Self {
            output,
            device: d3d.device.clone(),
            context: d3d.context.clone(),
            dup: Some(dup),
            desktop: None,
            composed: None,
            staging: None,
            pointer: Pointer::default(),
            shape_buf: Vec::new(),
            cursor_ok: true,
            rotation,
            device_name: monitor.info.device_name.clone(),
            lost_logged: false,
            need_first: true,
        })
    }

    /// The two textures we own, (re)created to match the desktop image.
    fn ensure_targets(
        &mut self,
        src: &D3D11_TEXTURE2D_DESC,
    ) -> Result<(ID3D11Texture2D, ID3D11Texture2D)> {
        if let (Some((t, d)), Some(c)) = (&self.desktop, &self.composed) {
            if d.Width == src.Width && d.Height == src.Height && d.Format == src.Format {
                return Ok((t.clone(), c.clone()));
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: src.Width,
            Height: src.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: src.Format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            // The video processor input view requires a render-target (or
            // decoder) bindable texture; shader resource alone is rejected.
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let desktop = create_texture(&self.device, &desc, "duplication copy")?;
        let composed = create_texture(&self.device, &desc, "duplication output")?;
        self.desktop = Some((desktop.clone(), desc));
        self.composed = Some(composed.clone());
        Ok((desktop, composed))
    }

    fn ensure_staging(&mut self, w: u32, h: u32) -> Result<ID3D11Texture2D> {
        if let Some((t, sw, sh)) = &self.staging {
            if *sw >= w && *sh >= h {
                return Ok(t.clone());
            }
        }
        let (w, h) = (w.max(64), h.max(64));
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let tex = create_texture(&self.device, &desc, "cursor staging")?;
        self.staging = Some((tex.clone(), w, h));
        Ok(tex)
    }

    /// Take the pointer position and, when it changed, the pointer shape
    /// from an acquired frame. Must run before `ReleaseFrame`.
    fn update_pointer(
        &mut self,
        dup: &IDXGIOutputDuplication,
        info: &DXGI_OUTDUPL_FRAME_INFO,
    ) -> Result<()> {
        if info.LastMouseUpdateTime == 0 {
            return Ok(());
        }
        self.pointer.visible = info.PointerPosition.Visible.as_bool();
        if self.pointer.visible {
            let p = info.PointerPosition.Position;
            self.pointer.position = (p.x, p.y);
        }
        if info.PointerShapeBufferSize == 0 {
            return Ok(());
        }
        self.shape_buf
            .resize(info.PointerShapeBufferSize as usize, 0);
        let mut required = 0u32;
        let mut shape = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        // SAFETY: the buffer has the size the frame info asked for; out
        // pointers are valid; a frame is currently acquired.
        unsafe {
            dup.GetFramePointerShape(
                self.shape_buf.len() as u32,
                self.shape_buf.as_mut_ptr() as *mut c_void,
                &mut required,
                &mut shape,
            )
        }
        .ctx("IDXGIOutputDuplication::GetFramePointerShape")?;
        let Some(sprite) = Sprite::decode(
            shape.Type,
            shape.Width,
            shape.Height,
            shape.Pitch,
            &self.shape_buf,
        ) else {
            bail!(
                "unusable pointer shape (type {}, {}x{}, pitch {}, {} bytes)",
                shape.Type,
                shape.Width,
                shape.Height,
                shape.Pitch,
                self.shape_buf.len()
            );
        };
        self.pointer.upright = (sprite.width, sprite.height);
        self.pointer.sprite = Some(sprite.for_surface(self.rotation));
        Ok(())
    }

    /// Draw the cursor into `composed`, which already holds a copy of
    /// `desktop`. The pixels under the cursor are read back from the
    /// pristine image, blended on the CPU and written into the output; the
    /// region is at most a cursor in size.
    fn draw_cursor(
        &mut self,
        desktop: &ID3D11Texture2D,
        composed: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<()> {
        if !self.pointer.visible {
            return Ok(());
        }
        let Some(sprite) = self.pointer.sprite.clone() else {
            return Ok(());
        };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            bail!(
                "desktop image format {} is not B8G8R8A8_UNORM",
                desc.Format.0
            );
        }
        let (sx, sy) = surface_position(
            self.pointer.position.0,
            self.pointer.position.1,
            self.pointer.upright.0,
            self.pointer.upright.1,
            desc.Width,
            desc.Height,
            self.rotation,
        );
        let Some(clip) =
            clip_to_surface(sx, sy, sprite.width, sprite.height, desc.Width, desc.Height)
        else {
            return Ok(());
        };
        let staging = self.ensure_staging(clip.width, clip.height)?;
        let region = D3D11_BOX {
            left: clip.x,
            top: clip.y,
            front: 0,
            right: clip.x + clip.width,
            bottom: clip.y + clip.height,
            back: 1,
        };
        let row = clip.width as usize * 4;
        let mut pixels = vec![0u8; row * clip.height as usize];
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: both textures are BGRA on this device, the box lies inside
        // the desktop image and fits the staging texture, which is CPU
        // readable. After a successful Map, pData points at rows of RowPitch
        // bytes, each at least `row` bytes long for the copied region.
        unsafe {
            self.context
                .CopySubresourceRegion(&staging, 0, 0, 0, 0, desktop, 0, Some(&region));
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .ctx("ID3D11DeviceContext::Map(cursor staging, READ)")?;
            let base = mapped.pData as *const u8;
            for y in 0..clip.height as usize {
                std::ptr::copy_nonoverlapping(
                    base.add(y * mapped.RowPitch as usize),
                    pixels.as_mut_ptr().add(y * row),
                    row,
                );
            }
            self.context.Unmap(&staging, 0);
        }
        sprite.blend_clip(&clip, &mut pixels, row);
        // SAFETY: `pixels` holds exactly the box, `row` bytes per line, and
        // the box lies inside `composed`.
        unsafe {
            self.context.UpdateSubresource(
                composed,
                0,
                Some(&region),
                pixels.as_ptr() as *const c_void,
                row as u32,
                0,
            );
        }
        Ok(())
    }

    fn cursor_failed(&mut self, e: &anyhow::Error) {
        if self.cursor_ok {
            tracing::warn!(error = %format!("{e:#}"), "compositing the mouse cursor failed; recording continues without the cursor in the video");
            self.cursor_ok = false;
        }
    }
}

impl FrameSource for DuplicationSource {
    fn name(&self) -> &'static str {
        "dxgi_duplication"
    }

    fn cursor_in_video(&self) -> bool {
        self.cursor_ok
    }

    fn poll(&mut self, clock: &SessionClock) -> Result<(Option<CapturedFrame>, u32)> {
        let dup = match &self.dup {
            Some(d) => d.clone(),
            None => match duplicate(&self.output, &self.device, &self.device_name) {
                Ok(d) => {
                    tracing::info!("DXGI duplication re-established");
                    self.lost_logged = false;
                    self.need_first = true;
                    // SAFETY: valid duplication object.
                    self.rotation = Rotation::from_dxgi(unsafe { d.GetDesc() }.Rotation.0);
                    // The shape is only reported when it changes, and it was
                    // stored for the previous rotation.
                    self.pointer = Pointer::default();
                    self.dup = Some(d.clone());
                    d
                }
                // Typically E_ACCESSDENIED while the secure desktop is up.
                Err(e) => {
                    if !self.lost_logged {
                        tracing::warn!(error = %format!("{e:#}"), "DXGI duplication unavailable; repeating last frame until it returns");
                        self.lost_logged = true;
                    }
                    return Ok((None, 0));
                }
            },
        };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: out pointers are valid; timeout 0 makes this non-blocking.
        match unsafe { dup.AcquireNextFrame(0, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok((None, 0)),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                tracing::info!(
                    "DXGI duplication access lost (desktop switch or mode change); re-creating"
                );
                self.dup = None;
                return Ok((None, 0));
            }
            Err(e) => return Err(e).ctx("IDXGIOutputDuplication::AcquireNextFrame(timeout 0)"),
        }
        let result = (|| -> Result<Option<CapturedFrame>> {
            let pointer_moved = self.cursor_ok && info.LastMouseUpdateTime != 0;
            if self.cursor_ok {
                if let Err(e) = self.update_pointer(&dup, &info) {
                    self.cursor_failed(&e);
                }
            }
            // LastPresentTime == 0: only the pointer moved, no new image.
            let new_image = info.LastPresentTime != 0 || self.need_first;
            if new_image {
                let res = resource.context("AcquireNextFrame returned no desktop resource")?;
                let src: ID3D11Texture2D = res
                    .cast()
                    .ctx("IDXGIResource::QueryInterface(ID3D11Texture2D)")?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                // SAFETY: valid texture and out pointer.
                unsafe { src.GetDesc(&mut desc) };
                let (desktop, _) = self.ensure_targets(&desc)?;
                // SAFETY: same size and format, both on this device.
                unsafe { self.context.CopyResource(&desktop, &src) };
            } else if !pointer_moved {
                return Ok(None);
            }
            let (Some((desktop, desc)), Some(composed)) =
                (self.desktop.clone(), self.composed.clone())
            else {
                // A pointer update before the first image.
                return Ok(None);
            };
            let texture = if self.cursor_ok {
                // SAFETY: same size and format, both on this device.
                unsafe { self.context.CopyResource(&composed, &desktop) };
                if let Err(e) = self.draw_cursor(&desktop, &composed, &desc) {
                    self.cursor_failed(&e);
                }
                composed
            } else {
                desktop
            };
            Ok(Some(CapturedFrame {
                texture,
                timestamp: if info.LastPresentTime != 0 {
                    clock.ticks_to_session(info.LastPresentTime)
                } else {
                    clock.now()
                },
                content_width: desc.Width,
                content_height: desc.Height,
                rotation: self.rotation,
                _hold: None,
            }))
        })();
        // SAFETY: a frame was acquired above and must be released exactly once.
        let _ = unsafe { dup.ReleaseFrame() };
        let frame = result?;
        if frame.is_some() {
            self.need_first = false;
        }
        let n = if frame.is_some() {
            info.AccumulatedFrames.max(1)
        } else {
            0
        };
        Ok((frame, n))
    }
}
