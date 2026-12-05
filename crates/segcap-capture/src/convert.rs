//! BGRA -> NV12 conversion and scaling into the fixed encoder size.
//!
//! Primary path: the D3D11 video processor (fixed-function hardware on real
//! GPUs), writing into a small ring of NV12 textures that are handed to the
//! encoder zero-copy. Fallback when the device has no video processor (WARP
//! on GPU-less VMs): read back BGRA and convert on the CPU
//! (`crate::cpu_convert`), producing a system-memory NV12 frame.
//!
//! Colour: input is full-range sRGB-ish (BT.709 primaries, gamma 2.2);
//! output is BT.709 limited range ("studio"), which is what the encoder
//! signals in the VUI and what every player assumes for HD content.

use crate::cpu_convert::{bgra_to_nv12, black_nv12, nv12_len};
use crate::d3d::D3D;
use crate::geometry::{fit_rect, rotate_bgra, Rotation};
use crate::source::CapturedFrame;
use crate::winerr::HrExt;
use anyhow::{bail, Context, Result};
use std::sync::Arc;
use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};

/// A converted frame ready for the encoder.
#[derive(Clone)]
pub enum VideoFrame {
    /// NV12 texture on the capture device.
    Gpu(ID3D11Texture2D),
    /// Tightly packed NV12 in system memory.
    Cpu(Arc<Vec<u8>>),
}

pub enum Converter {
    Gpu(Box<GpuConverter>),
    Cpu(CpuConverter),
}

impl Converter {
    /// Prefer the GPU video processor; fall back to the CPU path with a log
    /// line saying why.
    pub fn new(d3d: &D3D, out_w: u32, out_h: u32, fps: u32, allow_gpu: bool) -> Result<Self> {
        if allow_gpu {
            match GpuConverter::new(d3d, out_w, out_h, fps) {
                Ok(c) => {
                    tracing::info!(
                        output = format_args!("{out_w}x{out_h}"),
                        "colour conversion: D3D11 video processor BGRA -> NV12 (BT.709 limited)"
                    );
                    return Ok(Self::Gpu(Box::new(c)));
                }
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "D3D11 video processor unavailable; using CPU BGRA -> NV12 conversion")
                }
            }
        }
        tracing::info!(
            output = format_args!("{out_w}x{out_h}"),
            "colour conversion: CPU BGRA -> NV12 (BT.709 limited)"
        );
        Ok(Self::Cpu(CpuConverter::new(d3d, out_w, out_h)))
    }

    pub fn is_gpu(&self) -> bool {
        matches!(self, Self::Gpu(_))
    }

    pub fn convert(&mut self, frame: &CapturedFrame) -> Result<VideoFrame> {
        match self {
            Self::Gpu(c) => c.convert(frame).map(VideoFrame::Gpu),
            Self::Cpu(c) => c.convert(frame).map(VideoFrame::Cpu),
        }
    }

    /// A black frame of the output size, for the slots in which the screen
    /// may not be recorded. `like`: the size and rotation of the capture
    /// frames it stands in for, so the video processor is not rebuilt
    /// when black and captured frames alternate.
    pub fn black(&mut self, d3d: &D3D, like: Option<(u32, u32, Rotation)>) -> Result<VideoFrame> {
        match self {
            Self::Gpu(c) => c.black(d3d, like).map(VideoFrame::Gpu),
            Self::Cpu(c) => Ok(VideoFrame::Cpu(c.black())),
        }
    }
}

const NV12_RING: usize = 8;

pub struct GpuConverter {
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    out_w: u32,
    out_h: u32,
    fps: u32,
    in_size: (u32, u32),
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    outputs: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next: usize,
    /// Input views keyed by texture pointer; WGC recycles its few pool textures.
    input_views: Vec<(ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
    /// Stream rotation is currently enabled on the processor.
    rotating: bool,
    /// A black BGRA texture and its size (see [`GpuConverter::black`]).
    black_input: Option<(ID3D11Texture2D, u32, u32)>,
}

fn create_nv12_texture(device: &ID3D11Device, w: u32, h: u32) -> Result<ID3D11Texture2D> {
    let mut desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    // SAFETY: valid descriptor and out pointer.
    let first = unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) };
    if first.is_err() {
        // Not every driver accepts VIDEO_ENCODER binding; render target alone
        // is what most MF encoders sample from anyway.
        desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
        // SAFETY: as above.
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }.with_ctx(|| {
            format!("ID3D11Device::CreateTexture2D(NV12 {w}x{h}, bind=RENDER_TARGET)")
        })?;
    }
    tex.context("CreateTexture2D returned no NV12 texture")
}

impl GpuConverter {
    pub fn new(d3d: &D3D, out_w: u32, out_h: u32, fps: u32) -> Result<Self> {
        let Some(vdev) = d3d.video.clone() else {
            bail!("device has no ID3D11VideoDevice (created without VIDEO_SUPPORT or the driver does not expose one)");
        };
        let vctx: ID3D11VideoContext = d3d
            .context
            .cast()
            .ctx("ID3D11DeviceContext::QueryInterface(ID3D11VideoContext)")?;
        let (enumerator, processor) =
            Self::make_processor(&vdev, (out_w, out_h), out_w, out_h, fps)?;
        let mut outputs = Vec::with_capacity(NV12_RING);
        for _ in 0..NV12_RING {
            let tex = create_nv12_texture(&d3d.device, out_w, out_h)?;
            let view = Self::output_view(&vdev, &enumerator, &tex)?;
            outputs.push((tex, view));
        }
        let mut c = Self {
            vdev,
            vctx,
            out_w,
            out_h,
            fps,
            in_size: (out_w, out_h),
            enumerator,
            processor,
            outputs,
            next: 0,
            input_views: Vec::new(),
            rotating: false,
            black_input: None,
        };
        c.configure_processor();
        Ok(c)
    }

    fn can_rotate(&self) -> bool {
        let mut caps = D3D11_VIDEO_PROCESSOR_CAPS::default();
        // SAFETY: valid enumerator and out pointer.
        unsafe { self.enumerator.GetVideoProcessorCaps(&mut caps) }.is_ok()
            && caps.FeatureCaps & D3D11_VIDEO_PROCESSOR_FEATURE_CAPS_ROTATION.0 as u32 != 0
    }

    fn make_processor(
        vdev: &ID3D11VideoDevice,
        input: (u32, u32),
        out_w: u32,
        out_h: u32,
        fps: u32,
    ) -> Result<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)> {
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: fps,
                Denominator: 1,
            },
            InputWidth: input.0,
            InputHeight: input.1,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: fps,
                Denominator: 1,
            },
            OutputWidth: out_w,
            OutputHeight: out_h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        // SAFETY: valid descriptor.
        let en = unsafe { vdev.CreateVideoProcessorEnumerator(&desc) }.with_ctx(|| {
            format!(
                "ID3D11VideoDevice::CreateVideoProcessorEnumerator(in {}x{}, out {out_w}x{out_h}, {fps} fps)",
                input.0, input.1
            )
        })?;
        // SAFETY: plain queries on a valid enumerator.
        let bgra = unsafe { en.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM) }
            .ctx("ID3D11VideoProcessorEnumerator::CheckVideoProcessorFormat(B8G8R8A8_UNORM)")?;
        // SAFETY: as above.
        let nv12 = unsafe { en.CheckVideoProcessorFormat(DXGI_FORMAT_NV12) }
            .ctx("ID3D11VideoProcessorEnumerator::CheckVideoProcessorFormat(NV12)")?;
        if bgra & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 == 0 {
            bail!("video processor cannot read B8G8R8A8_UNORM (support flags {bgra:#x})");
        }
        if nv12 & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 == 0 {
            bail!("video processor cannot write NV12 (support flags {nv12:#x})");
        }
        // SAFETY: valid enumerator; rate conversion index 0 always exists.
        let vp = unsafe { vdev.CreateVideoProcessor(&en, 0) }
            .ctx("ID3D11VideoDevice::CreateVideoProcessor(rate conversion 0)")?;
        Ok((en, vp))
    }

    fn output_view(
        vdev: &ID3D11VideoDevice,
        en: &ID3D11VideoProcessorEnumerator,
        tex: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorOutputView> {
        let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut view = None;
        // SAFETY: valid resource, enumerator and descriptor.
        unsafe { vdev.CreateVideoProcessorOutputView(tex, en, &desc, Some(&mut view)) }
            .ctx("ID3D11VideoDevice::CreateVideoProcessorOutputView(NV12)")?;
        view.context("CreateVideoProcessorOutputView returned no view")
    }

    fn configure_processor(&mut self) {
        let vp = &self.processor;
        // SAFETY: all calls are state setters on a valid processor.
        unsafe {
            self.vctx.VideoProcessorSetStreamFrameFormat(
                vp,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            self.vctx
                .VideoProcessorSetStreamAutoProcessingMode(vp, 0, false);
            let full = RECT {
                left: 0,
                top: 0,
                right: self.out_w as i32,
                bottom: self.out_h as i32,
            };
            self.vctx
                .VideoProcessorSetOutputTargetRect(vp, true, Some(&full));
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA {
                        R: 0.0,
                        G: 0.0,
                        B: 0.0,
                        A: 1.0,
                    },
                },
            };
            self.vctx
                .VideoProcessorSetOutputBackgroundColor(vp, false, &black);
            if let Ok(v1) = self.vctx.cast::<ID3D11VideoContext1>() {
                v1.VideoProcessorSetStreamColorSpace1(
                    vp,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                v1.VideoProcessorSetOutputColorSpace1(
                    vp,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                );
            } else {
                // Legacy bitfield: Usage(1) RGB_Range(1) YCbCr_Matrix(1)
                // YCbCr_xvYCC(1) Nominal_Range(2). Input: RGB full range = 0.
                // Output: BT.709 matrix (bit 2), nominal range 16-235 (1 << 4).
                let input = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
                let output = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (1 << 2) | (1 << 4),
                };
                self.vctx.VideoProcessorSetStreamColorSpace(vp, 0, &input);
                self.vctx.VideoProcessorSetOutputColorSpace(vp, &output);
            }
        }
    }

    fn input_view(&mut self, tex: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorInputView> {
        if let Some((_, v)) = self
            .input_views
            .iter()
            .find(|(t, _)| t.as_raw() == tex.as_raw())
        {
            return Ok(v.clone());
        }
        if self.input_views.len() >= 8 {
            self.input_views.clear();
        }
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut view = None;
        // SAFETY: valid resource, enumerator and descriptor.
        unsafe {
            self.vdev
                .CreateVideoProcessorInputView(tex, &self.enumerator, &desc, Some(&mut view))
        }
        .ctx("ID3D11VideoDevice::CreateVideoProcessorInputView(BGRA capture texture)")?;
        let view = view.context("CreateVideoProcessorInputView returned no view")?;
        self.input_views.push((tex.clone(), view.clone()));
        Ok(view)
    }

    pub fn convert(&mut self, frame: &CapturedFrame) -> Result<ID3D11Texture2D> {
        let size = (frame.content_width, frame.content_height);
        if size != self.in_size {
            tracing::info!(
                input = format_args!("{}x{}", size.0, size.1),
                output = format_args!("{}x{}", self.out_w, self.out_h),
                "capture size changed; rebuilding video processor (scaling with letterbox)"
            );
            let (en, vp) =
                Self::make_processor(&self.vdev, size, self.out_w, self.out_h, self.fps)?;
            self.enumerator = en;
            self.processor = vp;
            self.input_views.clear();
            let mut outputs = Vec::with_capacity(NV12_RING);
            for (tex, _) in &self.outputs {
                outputs.push((
                    tex.clone(),
                    Self::output_view(&self.vdev, &self.enumerator, tex)?,
                ));
            }
            self.outputs = outputs;
            self.in_size = size;
            self.rotating = false;
            self.configure_processor();
        }
        // A rotated monitor arrives as its unrotated surface (DXGI
        // duplication only). The processor turns it; where it cannot, this
        // fails and the caller falls back to the CPU converter.
        let rotation = match frame.rotation {
            Rotation::None => D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY,
            Rotation::Cw90 => D3D11_VIDEO_PROCESSOR_ROTATION_90,
            Rotation::Cw180 => D3D11_VIDEO_PROCESSOR_ROTATION_180,
            Rotation::Cw270 => D3D11_VIDEO_PROCESSOR_ROTATION_270,
        };
        if frame.rotation != Rotation::None && !self.can_rotate() {
            bail!(
                "the D3D11 video processor cannot rotate (monitor rotated by {} degrees)",
                frame.rotation.degrees()
            );
        }
        let input = self.input_view(&frame.texture)?;
        let (out_tex, out_view) = self.outputs[self.next].clone();
        self.next = (self.next + 1) % self.outputs.len();
        let (upright_w, upright_h) = frame.rotation.upright_size(size.0, size.1);
        let fit = fit_rect(upright_w, upright_h, self.out_w, self.out_h);
        let src = RECT {
            left: 0,
            top: 0,
            right: size.0 as i32,
            bottom: size.1 as i32,
        };
        let dst = RECT {
            left: fit.left as i32,
            top: fit.top as i32,
            right: fit.right() as i32,
            bottom: fit.bottom() as i32,
        };
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(input)),
            ..Default::default()
        };
        let streams = [stream];
        // SAFETY: processor, views and rects are valid for this device.
        let r = unsafe {
            self.vctx
                .VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&src));
            self.vctx
                .VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&dst));
            if frame.rotation != Rotation::None || self.rotating {
                self.vctx.VideoProcessorSetStreamRotation(
                    &self.processor,
                    0,
                    frame.rotation != Rotation::None,
                    rotation,
                );
                self.rotating = frame.rotation != Rotation::None;
            }
            self.vctx
                .VideoProcessorBlt(&self.processor, &out_view, 0, &streams)
        };
        // Release the input view reference held by the stream struct.
        let [mut stream] = streams;
        // SAFETY: taken exactly once; the field is not used afterwards.
        drop(unsafe { std::mem::ManuallyDrop::take(&mut stream.pInputSurface) });
        r.with_ctx(|| {
            format!(
                "ID3D11VideoContext::VideoProcessorBlt(BGRA {}x{} -> NV12 {}x{}, dest rect {:?})",
                size.0, size.1, self.out_w, self.out_h, fit
            )
        })?;
        Ok(out_tex)
    }
}

impl GpuConverter {
    /// Convert a black image the way a captured one is converted. The
    /// result goes through the same output ring as every other frame, so
    /// the encoder sees nothing special.
    pub fn black(
        &mut self,
        d3d: &D3D,
        like: Option<(u32, u32, Rotation)>,
    ) -> Result<ID3D11Texture2D> {
        let (w, h, rotation) = like.unwrap_or((self.in_size.0, self.in_size.1, Rotation::None));
        let texture = match &self.black_input {
            Some((t, bw, bh)) if (*bw, *bh) == (w, h) => t.clone(),
            _ => {
                let t = create_black_bgra(d3d, w, h)?;
                self.black_input = Some((t.clone(), w, h));
                t
            }
        };
        self.convert(&CapturedFrame {
            texture,
            timestamp: 0,
            content_width: w,
            content_height: h,
            rotation,
            _hold: None,
        })
    }
}

/// An opaque black BGRA texture the video processor can read.
fn create_black_bgra(d3d: &D3D, w: u32, h: u32) -> Result<ID3D11Texture2D> {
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
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    // SAFETY: valid descriptor and out pointer.
    unsafe { d3d.device.CreateTexture2D(&desc, None, Some(&mut tex)) }
        .with_ctx(|| format!("ID3D11Device::CreateTexture2D(black BGRA {w}x{h})"))?;
    let tex = tex.context("CreateTexture2D returned no black texture")?;
    let mut view = None;
    // SAFETY: valid resource and out pointer; the default view covers the
    // whole texture.
    unsafe {
        d3d.device
            .CreateRenderTargetView(&tex, None, Some(&mut view))
    }
    .ctx("ID3D11Device::CreateRenderTargetView(black BGRA)")?;
    let view = view.context("CreateRenderTargetView returned no view")?;
    // A new texture has no defined content: clear it.
    // SAFETY: valid view; four colour components.
    unsafe {
        d3d.context
            .ClearRenderTargetView(&view, &[0.0, 0.0, 0.0, 1.0])
    };
    Ok(tex)
}

/// CPU readback converter.
pub struct CpuConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    out_w: u32,
    out_h: u32,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    black: Option<Arc<Vec<u8>>>,
}

impl CpuConverter {
    pub fn new(d3d: &D3D, out_w: u32, out_h: u32) -> Self {
        Self {
            device: d3d.device.clone(),
            context: d3d.context.clone(),
            out_w,
            out_h,
            staging: None,
            black: None,
        }
    }

    /// A black NV12 frame of the output size.
    pub fn black(&mut self) -> Arc<Vec<u8>> {
        let (w, h) = (self.out_w, self.out_h);
        self.black
            .get_or_insert_with(|| Arc::new(black_nv12(w, h)))
            .clone()
    }

    fn staging(&mut self, w: u32, h: u32) -> Result<ID3D11Texture2D> {
        if let Some((t, sw, sh)) = &self.staging {
            if *sw == w && *sh == h {
                return Ok(t.clone());
            }
        }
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
        let mut tex = None;
        // SAFETY: valid descriptor and out pointer.
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }
            .with_ctx(|| format!("ID3D11Device::CreateTexture2D(BGRA staging {w}x{h})"))?;
        let tex = tex.context("CreateTexture2D returned no staging texture")?;
        self.staging = Some((tex.clone(), w, h));
        Ok(tex)
    }

    pub fn convert(&mut self, frame: &CapturedFrame) -> Result<Arc<Vec<u8>>> {
        let (w, h) = (frame.content_width, frame.content_height);
        let staging = self.staging(w, h)?;
        let region = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: w,
            bottom: h,
            back: 1,
        };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: both textures are BGRA on this device; the box lies inside
        // the source; the staging texture is CPU readable.
        unsafe {
            self.context.CopySubresourceRegion(
                &staging,
                0,
                0,
                0,
                0,
                &frame.texture,
                0,
                Some(&region),
            );
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .with_ctx(|| format!("ID3D11DeviceContext::Map(BGRA staging {w}x{h}, READ)"))?;
        let pitch = mapped.RowPitch as usize;
        // SAFETY: Map succeeded, so pData points at `h` rows of `pitch` bytes,
        // of which the last is only guaranteed to hold `w * 4` bytes.
        let src = unsafe {
            std::slice::from_raw_parts(mapped.pData as *const u8, bgra_mapped_len(pitch, w, h))
        };
        let mut out = vec![0u8; nv12_len(self.out_w, self.out_h)];
        if frame.rotation == Rotation::None {
            bgra_to_nv12(src, w, h, pitch, self.out_w, self.out_h, &mut out);
        } else {
            // A rotated monitor captured through DXGI duplication: turn the
            // surface upright first.
            let (upright, uw, uh) = rotate_bgra(src, w, h, pitch, frame.rotation);
            bgra_to_nv12(
                &upright,
                uw,
                uh,
                uw as usize * 4,
                self.out_w,
                self.out_h,
                &mut out,
            );
        }
        // SAFETY: balances the Map above.
        unsafe { self.context.Unmap(&staging, 0) };
        Ok(Arc::new(out))
    }
}

/// Bytes that may be read from a mapped BGRA surface: the last row is only
/// guaranteed to be `w * 4` bytes long, not a full pitch.
pub fn bgra_mapped_len(pitch: usize, w: u32, h: u32) -> usize {
    if h == 0 {
        0
    } else {
        pitch * (h as usize - 1) + w as usize * 4
    }
}

/// Read an NV12 texture back into a tightly packed buffer. `staging` caches
/// the CPU-readable copy target between calls.
pub fn readback_nv12(
    d3d: &D3D,
    tex: &ID3D11Texture2D,
    w: u32,
    h: u32,
    staging: &mut Option<ID3D11Texture2D>,
) -> Result<Vec<u8>> {
    let (wu, hu) = (w as usize, h as usize);
    if staging.is_none() {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut t = None;
        // SAFETY: valid descriptor and out pointer.
        unsafe { d3d.device.CreateTexture2D(&desc, None, Some(&mut t)) }
            .with_ctx(|| format!("ID3D11Device::CreateTexture2D(NV12 staging {w}x{h})"))?;
        *staging = t;
    }
    let st = staging.clone().context("no NV12 staging texture")?;
    let ctx = &d3d.context;
    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: same format and size on the same device; staging is CPU readable.
    unsafe {
        ctx.CopyResource(&st, tex);
        ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m))
    }
    .with_ctx(|| format!("ID3D11DeviceContext::Map(NV12 staging {w}x{h}, READ)"))?;
    let pitch = m.RowPitch as usize;
    let mut out = vec![0u8; wu * hu * 3 / 2];
    // SAFETY: Map succeeded; an NV12 staging texture is laid out as `h` luma
    // rows of `pitch` bytes followed by `h / 2` interleaved chroma rows of
    // `pitch` bytes. Each copy reads `w` bytes from the start of a row.
    unsafe {
        let base = m.pData as *const u8;
        for y in 0..hu {
            std::ptr::copy_nonoverlapping(base.add(y * pitch), out.as_mut_ptr().add(y * wu), wu);
        }
        let uv = base.add(pitch * hu);
        for y in 0..hu / 2 {
            std::ptr::copy_nonoverlapping(
                uv.add(y * pitch),
                out.as_mut_ptr().add(wu * hu + y * wu),
                wu,
            );
        }
        ctx.Unmap(&st, 0);
    }
    Ok(out)
}
