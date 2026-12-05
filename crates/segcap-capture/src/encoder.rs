//! Media Foundation H.264 encoder: hardware (async MFT fed with D3D11
//! textures, zero copy) or the Microsoft software MFT (sync, system memory).
//!
//! Contract with the segmenter: Annex B output with SPS/PPS on the first
//! keyframe, no B-frames (pts == dts, verified on every output), an IDR at
//! least once per second (the capture loop forces one whenever the frame
//! slot crosses a whole second; the GOP size is also set to `fps`), sample
//! times equal to the session-clock times we put in.

use crate::config::EncoderPreference;
use crate::convert::VideoFrame;
use crate::d3d::D3D;
use crate::mf::{self, codec_set, pack, variant_bool, variant_u32, MftEntry, Output};
use crate::winerr::HrExt;
use crate::EncoderInfo;
use anyhow::{anyhow, bail, Context, Result};
use segcap_core::model::Hns;
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

#[derive(Debug, Clone)]
pub struct EncoderSettings {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    pub pref: EncoderPreference,
}

/// One encoded access unit, still in Annex B.
#[derive(Debug)]
pub struct EncodedFrame {
    pub pts: Hns,
    pub duration: Hns,
    pub keyframe: bool,
    pub annexb: Vec<u8>,
}

struct PendingInput {
    sample: IMFSample,
    force_key: bool,
}

pub struct VideoEncoder {
    mft: IMFTransform,
    codec: Option<ICodecAPI>,
    events: Option<IMFMediaEventGenerator>,
    info: EncoderInfo,
    gpu_input: bool,
    in_stream: u32,
    out_stream: u32,
    /// Output samples, when the MFT does not provide its own.
    out_alloc: mf::OutputAlloc,
    /// Async only: outstanding METransformNeedInput credits.
    need_input: u32,
    pending: VecDeque<PendingInput>,
    /// (pts, duration) of submitted frames, for mapping outputs back.
    in_flight: VecDeque<(Hns, Hns)>,
    drained: bool,
    staging: Option<ID3D11Texture2D>,
    d3d: D3D,
    settings: EncoderSettings,
    _manager: Option<IMFDXGIDeviceManager>,
    frames_in: u64,
    /// Inputs dropped because the async MFT did not ask for them fast enough.
    pub dropped_inputs: u64,
}

/// Max frames queued while waiting for METransformNeedInput.
const MAX_PENDING: usize = 3;

/// List the H.264 encoder MFTs on this system (for `probe`).
pub fn list_h264_encoders() -> Result<Vec<mf::MftInfo>> {
    mf::startup()?;
    let flags = MFT_ENUM_FLAG_HARDWARE
        | MFT_ENUM_FLAG_SYNCMFT
        | MFT_ENUM_FLAG_ASYNCMFT
        | MFT_ENUM_FLAG_LOCALMFT
        | MFT_ENUM_FLAG_SORTANDFILTER;
    Ok(mf::enumerate(
        MFT_CATEGORY_VIDEO_ENCODER,
        flags,
        MFMediaType_Video,
        MFVideoFormat_NV12,
        MFVideoFormat_H264,
    )?
    .into_iter()
    .map(|e| e.info)
    .collect())
}

impl VideoEncoder {
    /// Create the best encoder allowed by `settings.pref`. `gpu_frames` says
    /// whether frames will arrive as D3D11 textures (hardware MFTs need that).
    pub fn create(d3d: &D3D, settings: &EncoderSettings, gpu_frames: bool) -> Result<Self> {
        mf::startup()?;
        let mut failures: Vec<String> = Vec::new();
        if settings.pref != EncoderPreference::Software {
            if !gpu_frames {
                failures.push("hardware encoders skipped: frames are in system memory (no D3D11 video processor)".into());
            } else {
                let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
                let mut hw = mf::enumerate(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    flags,
                    MFMediaType_Video,
                    MFVideoFormat_NV12,
                    MFVideoFormat_H264,
                )
                .unwrap_or_else(|e| {
                    failures.push(format!("{e:#}"));
                    Vec::new()
                });
                // Prefer the MFT from the capture adapter's vendor: frames live
                // on that adapter's device.
                let want = format!("VEN_{:04X}", d3d.adapter.vendor_id);
                hw.sort_by_key(|e| {
                    e.info
                        .vendor
                        .as_deref()
                        .map(|v| !v.eq_ignore_ascii_case(&want))
                        .unwrap_or(true)
                });
                tracing::info!(
                    candidates = ?hw.iter().map(|e| format!("{} ({})", e.info.name, e.info.vendor.as_deref().unwrap_or("?"))).collect::<Vec<_>>(),
                    adapter_vendor = %want,
                    "hardware H.264 encoder candidates"
                );
                for entry in hw {
                    let name = entry.info.name.clone();
                    match Self::configure(d3d, settings, entry, true) {
                        Ok(e) => return Ok(e),
                        Err(err) => {
                            tracing::warn!(encoder = %name, error = %format!("{err:#}"), "hardware encoder rejected");
                            failures.push(format!("{name}: {err:#}"));
                        }
                    }
                }
            }
            if settings.pref == EncoderPreference::Hardware {
                bail!(
                    "no hardware H.264 encoder could be configured: {}",
                    if failures.is_empty() {
                        "none installed".to_string()
                    } else {
                        failures.join("; ")
                    }
                );
            }
        }
        match Self::software_entry().and_then(|entry| Self::configure(d3d, settings, entry, false))
        {
            Ok(e) => Ok(e),
            Err(err) => {
                failures.push(format!("software: {err:#}"));
                bail!(
                    "no H.264 encoder could be configured: {}",
                    failures.join("; ")
                )
            }
        }
    }

    fn software_entry() -> Result<MftEntry> {
        let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER;
        let list = mf::enumerate(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            MFMediaType_Video,
            MFVideoFormat_NV12,
            MFVideoFormat_H264,
        )?;
        // The in-box Microsoft encoder registers as "H264 Encoder MFT".
        let mut list: Vec<MftEntry> = list.into_iter().filter(|e| !e.info.hardware).collect();
        list.sort_by_key(|e| !e.info.name.contains("H264 Encoder MFT"));
        list.into_iter()
            .next()
            .ok_or_else(|| anyhow!("MFTEnumEx found no software H.264 encoder (is the Media Feature Pack installed on this N edition?)"))
    }

    fn configure(d3d: &D3D, s: &EncoderSettings, entry: MftEntry, hardware: bool) -> Result<Self> {
        let name = entry.info.name.clone();
        // SAFETY: plain COM activation.
        let mft: IMFTransform = match unsafe { entry.activate.ActivateObject::<IMFTransform>() } {
            Ok(m) => m,
            Err(e) if !hardware => {
                tracing::warn!(error = %e, "IMFActivate::ActivateObject failed for the software encoder; trying CoCreateInstance(CLSID_MSH264EncoderMFT)");
                // SAFETY: plain COM activation.
                unsafe { CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER) }
                    .ctx("CoCreateInstance(CLSID_MSH264EncoderMFT)")?
            }
            Err(e) => return Err(e).with_ctx(|| format!("IMFActivate::ActivateObject({name})")),
        };
        // SAFETY: all calls below are plain COM calls on objects we own.
        unsafe {
            let attrs = mft.GetAttributes().ok();
            let is_async = attrs
                .as_ref()
                .and_then(|a| a.GetUINT32(&MF_TRANSFORM_ASYNC).ok())
                .unwrap_or(0)
                != 0;
            if is_async {
                let a = attrs.as_ref().context("async MFT without attributes")?;
                a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).with_ctx(|| {
                    format!("{name}: IMFAttributes::SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK, 1)")
                })?;
            }
            if let Some(a) = &attrs {
                let _ = a.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            let mut manager = None;
            if hardware {
                let d3d11_aware = attrs
                    .as_ref()
                    .and_then(|a| a.GetUINT32(&MF_SA_D3D11_AWARE).ok())
                    .unwrap_or(0)
                    != 0;
                if !d3d11_aware {
                    bail!("{name} is not D3D11 aware (MF_SA_D3D11_AWARE not set)");
                }
                let mut token = 0u32;
                let mut m: Option<IMFDXGIDeviceManager> = None;
                MFCreateDXGIDeviceManager(&mut token, &mut m).ctx("MFCreateDXGIDeviceManager")?;
                let m = m.context("MFCreateDXGIDeviceManager returned no manager")?;
                m.ResetDevice(&d3d.device, token)
                    .ctx("IMFDXGIDeviceManager::ResetDevice")?;
                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, m.as_raw() as usize)
                    .with_ctx(|| {
                        format!("{name}: IMFTransform::ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER)")
                    })?;
                manager = Some(m);
            }
            let (in_stream, out_stream) = mf::stream_ids(&mft);
            let codec = mft.cast::<ICodecAPI>().ok();

            let applied = match &codec {
                Some(api) => apply_codec_settings(api, s, &name, hardware),
                None => {
                    tracing::warn!(encoder = %name, "encoder exposes no ICodecAPI; GOP and rate control left at defaults");
                    CodecApplied::default()
                }
            };
            // B-frames break pts == dts. If the encoder accepted neither
            // "zero B-frames" nor low-latency mode, only a Baseline profile
            // (which has no B-slices) guarantees their absence.
            let b_frames_ruled_out = applied.b_frames_zero || applied.low_latency;
            let profiles: &[(eAVEncH264VProfile, &str)] = if b_frames_ruled_out {
                &[
                    (eAVEncH264VProfile_High, "High"),
                    (eAVEncH264VProfile_Main, "Main"),
                ]
            } else {
                tracing::warn!(encoder = %name, "encoder did not accept B-frame count 0 or low-latency mode; restricting to Baseline profiles");
                if let Some(api) = &codec {
                    // Baseline has no CABAC; undo the earlier request.
                    let _ = codec_set(
                        api,
                        &CODECAPI_AVEncH264CABACEnable,
                        "CODECAPI_AVEncH264CABACEnable",
                        variant_bool(false),
                        "false",
                    );
                }
                &[
                    (eAVEncH264VProfile_ConstrainedBase, "Constrained Baseline"),
                    (eAVEncH264VProfile_Base, "Baseline"),
                ]
            };

            // Output type first (encoders require it), then input. Each
            // profile is tried with colour metadata, then as a minimal type
            // without it (some encoders reject attributes they do not know).
            let mut last_err = None;
            let mut chosen = None;
            'types: for colour in [true, false] {
                for &(profile, label) in profiles {
                    let out = h264_output_type(s, profile, colour)?;
                    match mft.SetOutputType(out_stream, &out, 0) {
                        Ok(()) => {
                            chosen = Some((label, colour));
                            break 'types;
                        }
                        Err(e) => {
                            tracing::debug!(encoder = %name, profile = label, colour, error = %e, "SetOutputType rejected");
                            last_err = Some(e);
                        }
                    }
                }
            }
            let Some((profile_label, with_colour)) = chosen else {
                let tried = profiles.iter().map(|p| p.1).collect::<Vec<_>>().join("/");
                let err = last_err.unwrap_or_else(|| windows::core::Error::from(E_FAIL));
                return Err(err).with_ctx(|| {
                    if b_frames_ruled_out {
                        format!(
                            "{name}: IMFTransform::SetOutputType(H264 {}x{} @ {} fps, {} bit/s, {tried}, with and without colour attributes)",
                            s.width, s.height, s.fps, s.bitrate
                        )
                    } else {
                        format!(
                            "{name}: B-frames could not be disabled and no Baseline profile was accepted ({tried}); refusing an encoder that may emit dts != pts"
                        )
                    }
                });
            };
            if !with_colour {
                tracing::warn!(encoder = %name, "encoder accepted only a minimal output type; BT.709 colour metadata not signalled through the media type");
            }
            tracing::debug!(encoder = %name, profile = profile_label, "H.264 output type set");

            let inp = MFCreateMediaType().ctx("MFCreateMediaType")?;
            inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .ctx("IMFMediaType::SetGUID(MF_MT_MAJOR_TYPE)")?;
            inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                .ctx("IMFMediaType::SetGUID(MF_MT_SUBTYPE)")?;
            inp.SetUINT64(&MF_MT_FRAME_SIZE, pack(s.width, s.height))
                .ctx("IMFMediaType::SetUINT64(MF_MT_FRAME_SIZE)")?;
            inp.SetUINT64(&MF_MT_FRAME_RATE, pack(s.fps, 1))
                .ctx("IMFMediaType::SetUINT64(MF_MT_FRAME_RATE)")?;
            inp.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))
                .ctx("IMFMediaType::SetUINT64(MF_MT_PIXEL_ASPECT_RATIO)")?;
            inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .ctx("IMFMediaType::SetUINT32(MF_MT_INTERLACE_MODE)")?;
            set_color_attrs(&inp);
            if let Err(first) = mft.SetInputType(in_stream, &inp, 0) {
                // Fall back to the MFT's own NV12 type with our size and rate.
                let mut set = false;
                for i in 0..32 {
                    let Ok(t) = mft.GetInputAvailableType(in_stream, i) else {
                        break;
                    };
                    if t.GetGUID(&MF_MT_SUBTYPE).ok() != Some(MFVideoFormat_NV12) {
                        continue;
                    }
                    t.SetUINT64(&MF_MT_FRAME_SIZE, pack(s.width, s.height))
                        .ctx("IMFMediaType::SetUINT64(MF_MT_FRAME_SIZE)")?;
                    t.SetUINT64(&MF_MT_FRAME_RATE, pack(s.fps, 1))
                        .ctx("IMFMediaType::SetUINT64(MF_MT_FRAME_RATE)")?;
                    if mft.SetInputType(in_stream, &t, 0).is_ok() {
                        set = true;
                        break;
                    }
                }
                if !set {
                    return Err(first).with_ctx(|| {
                        format!(
                            "{name}: IMFTransform::SetInputType(NV12 {}x{} @ {} fps)",
                            s.width, s.height, s.fps
                        )
                    });
                }
            }

            let out_alloc =
                mf::OutputAlloc::for_stream(&mft, out_stream, s.width * s.height * 3 / 2)?;
            let provides = out_alloc.mft_provides();

            let events = if is_async {
                Some(
                    mft.cast::<IMFMediaEventGenerator>()
                        .ctx("IMFTransform::QueryInterface(IMFMediaEventGenerator)")?,
                )
            } else {
                None
            };
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .ctx("ProcessMessage(NOTIFY_BEGIN_STREAMING)")?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .ctx("ProcessMessage(NOTIFY_START_OF_STREAM)")?;

            let in_type = mft
                .GetInputCurrentType(in_stream)
                .map(|t| mf::describe_type(&t))
                .unwrap_or_default();
            let out_type = mft
                .GetOutputCurrentType(out_stream)
                .map(|t| mf::describe_type(&t))
                .unwrap_or_default();
            tracing::info!(
                encoder = %name,
                hardware,
                asynchronous = is_async,
                input_type = %in_type,
                output_type = %out_type,
                mft_provides_samples = provides,
                "video encoder configured"
            );
            Ok(Self {
                mft,
                codec,
                events,
                info: EncoderInfo { name, hardware },
                gpu_input: hardware,
                in_stream,
                out_stream,
                out_alloc,
                need_input: 0,
                pending: VecDeque::new(),
                in_flight: VecDeque::new(),
                drained: false,
                staging: None,
                d3d: d3d.clone(),
                settings: s.clone(),
                _manager: manager,
                frames_in: 0,
                dropped_inputs: 0,
            })
        }
    }

    pub fn info(&self) -> &EncoderInfo {
        &self.info
    }

    /// `MF_MT_MPEG_SEQUENCE_HEADER` (Annex B SPS+PPS) if the MFT publishes it.
    pub fn sequence_header(&self) -> Option<Vec<u8>> {
        // SAFETY: plain COM call.
        let t = unsafe { self.mft.GetOutputCurrentType(self.out_stream) }.ok()?;
        mf::get_blob(&t, &MF_MT_MPEG_SEQUENCE_HEADER)
    }

    fn make_sample(&mut self, frame: &VideoFrame, pts: Hns, duration: Hns) -> Result<IMFSample> {
        let s = &self.settings;
        match (frame, self.gpu_input) {
            (VideoFrame::Gpu(tex), true) => {
                // SAFETY: plain MF calls; the texture stays alive through the
                // sample's buffer reference.
                unsafe {
                    let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false)
                        .ctx("MFCreateDXGISurfaceBuffer(ID3D11Texture2D NV12, subresource 0)")?;
                    if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
                        if let Ok(len) = b2.GetContiguousLength() {
                            let _ = buf.SetCurrentLength(len);
                        }
                    }
                    let sample = MFCreateSample().ctx("MFCreateSample")?;
                    sample.AddBuffer(&buf).ctx("IMFSample::AddBuffer")?;
                    sample.SetSampleTime(pts).ctx("IMFSample::SetSampleTime")?;
                    sample
                        .SetSampleDuration(duration)
                        .ctx("IMFSample::SetSampleDuration")?;
                    Ok(sample)
                }
            }
            (VideoFrame::Gpu(tex), false) => {
                let data = crate::convert::readback_nv12(
                    &self.d3d,
                    tex,
                    s.width,
                    s.height,
                    &mut self.staging,
                )?;
                mf::sample_from_bytes(&data, pts, duration)
            }
            (VideoFrame::Cpu(data), false) => mf::sample_from_bytes(data, pts, duration),
            (VideoFrame::Cpu(_), true) => bail!(
                "hardware encoder {} needs D3D11 frames but got a system-memory frame ({}x{})",
                self.info.name,
                s.width,
                s.height
            ),
        }
    }

    /// Submit one frame. Returns whatever output became available.
    pub fn encode(
        &mut self,
        frame: &VideoFrame,
        pts: Hns,
        duration: Hns,
        force_key: bool,
    ) -> Result<Vec<EncodedFrame>> {
        let sample = self.make_sample(frame, pts, duration)?;
        self.frames_in += 1;
        let mut out = Vec::new();
        if self.events.is_some() {
            if self.pending.len() >= MAX_PENDING {
                // The MFT is not keeping up. Dropping the oldest queued frame
                // keeps latency bounded; never drop one that carries a
                // forced keyframe, move the request to the next frame instead.
                if let Some(old) = self.pending.pop_front() {
                    self.dropped_inputs += 1;
                    if old.force_key {
                        if let Some(next) = self.pending.front_mut() {
                            next.force_key = true;
                        }
                    }
                }
            }
            self.pending.push_back(PendingInput { sample, force_key });
            self.in_flight.push_back((pts, duration));
            self.pump(&mut out)?;
        } else {
            self.in_flight.push_back((pts, duration));
            self.submit_sync(sample, force_key, &mut out)?;
        }
        Ok(out)
    }

    fn force_keyframe(&self) {
        if let Some(api) = &self.codec {
            if let Err(e) = codec_set(
                api,
                &CODECAPI_AVEncVideoForceKeyFrame,
                "CODECAPI_AVEncVideoForceKeyFrame",
                variant_u32(1),
                "1",
            ) {
                tracing::warn!(error = %format!("{e:#}"), "keyframe request failed");
            }
        }
    }

    fn submit_sync(
        &mut self,
        sample: IMFSample,
        force_key: bool,
        out: &mut Vec<EncodedFrame>,
    ) -> Result<()> {
        if force_key {
            self.force_keyframe();
        }
        // SAFETY: plain COM call.
        match unsafe { self.mft.ProcessInput(self.in_stream, &sample, 0) } {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                self.collect_sync(out)?;
                // SAFETY: as above.
                unsafe { self.mft.ProcessInput(self.in_stream, &sample, 0) }
                    .ctx("IMFTransform::ProcessInput (retry after draining output)")?;
            }
            Err(e) => return Err(e).ctx("IMFTransform::ProcessInput"),
        }
        self.collect_sync(out)
    }

    fn collect_sync(&mut self, out: &mut Vec<EncodedFrame>) -> Result<()> {
        loop {
            match mf::process_output(&self.mft, self.out_stream, &mut self.out_alloc)? {
                Output::Sample(s) => out.push(self.finish_output(&s)?),
                Output::NeedMoreInput => return Ok(()),
                Output::StreamChange => self.renegotiate_output()?,
            }
        }
    }

    fn renegotiate_output(&mut self) -> Result<()> {
        // SAFETY: plain COM calls.
        unsafe {
            let t = self
                .mft
                .GetOutputAvailableType(self.out_stream, 0)
                .ctx("IMFTransform::GetOutputAvailableType after MF_E_TRANSFORM_STREAM_CHANGE")?;
            tracing::info!(output_type = %mf::describe_type(&t), "encoder output type renegotiated");
            self.mft
                .SetOutputType(self.out_stream, &t, 0)
                .ctx("IMFTransform::SetOutputType after MF_E_TRANSFORM_STREAM_CHANGE")?;
        }
        self.out_alloc = mf::OutputAlloc::for_stream(
            &self.mft,
            self.out_stream,
            self.settings.width * self.settings.height * 3 / 2,
        )?;
        Ok(())
    }

    /// Async MFT: process all queued events without blocking, feeding
    /// pending input whenever the MFT has asked for it.
    fn pump(&mut self, out: &mut Vec<EncodedFrame>) -> Result<()> {
        let events = self.events.clone().context("pump on a sync MFT")?;
        loop {
            self.feed_async()?;
            // SAFETY: plain COM call.
            let ev = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(ev) => ev,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => {
                    return Err(e).ctx("IMFMediaEventGenerator::GetEvent(MF_EVENT_FLAG_NO_WAIT)")
                }
            };
            // SAFETY: plain COM calls.
            let (ty, status) = unsafe {
                (
                    ev.GetType().unwrap_or(0),
                    ev.GetStatus().unwrap_or_default(),
                )
            };
            if status.is_err() {
                bail!(
                    "encoder {} reported event {ty} with failure HRESULT {:#010X}",
                    self.info.name,
                    status.0 as u32
                );
            }
            let ty = MF_EVENT_TYPE(ty as i32);
            if ty == METransformNeedInput {
                self.need_input += 1;
            } else if ty == METransformHaveOutput {
                // One METransformHaveOutput entitles exactly one
                // ProcessOutput call. After a format change the MFT sends a
                // fresh METransformHaveOutput for the first sample in the
                // new type, so renegotiate and wait for that event instead
                // of calling ProcessOutput again here.
                match mf::process_output(&self.mft, self.out_stream, &mut self.out_alloc)? {
                    Output::Sample(s) => out.push(self.finish_output(&s)?),
                    Output::NeedMoreInput => {}
                    Output::StreamChange => self.renegotiate_output()?,
                }
            } else if ty == METransformDrainComplete {
                self.drained = true;
            } else {
                tracing::debug!(event = ty.0, "ignoring encoder event");
            }
        }
    }

    fn feed_async(&mut self) -> Result<()> {
        while self.need_input > 0 {
            let Some(p) = self.pending.pop_front() else {
                break;
            };
            if p.force_key {
                self.force_keyframe();
            }
            // SAFETY: plain COM call.
            unsafe { self.mft.ProcessInput(self.in_stream, &p.sample, 0) }
                .with_ctx(|| format!("{}: IMFTransform::ProcessInput", self.info.name))?;
            self.need_input -= 1;
        }
        Ok(())
    }

    fn finish_output(&mut self, sample: &IMFSample) -> Result<EncodedFrame> {
        let annexb = mf::sample_bytes(sample)?;
        // SAFETY: plain attribute queries.
        let (time, clean, dts) = unsafe {
            (
                sample.GetSampleTime().ok(),
                sample.GetUINT32(&MFSampleExtension_CleanPoint).ok(),
                sample.GetUINT64(&MFSampleExtension_DecodeTimestamp).ok(),
            )
        };
        if let (Some(t), Some(d)) = (time, dts) {
            if d as i64 != t {
                bail!(
                    "encoder {} emitted a frame with decode time {} != presentation time {t} (100 ns units): it is producing B-frames or reordering despite the configuration; this encoder cannot be used (try --encoder software)",
                    self.info.name,
                    d as i64
                );
            }
        }
        // Map back to the submitted (pts, duration). Without B-frames output
        // order equals input order; the MFT's own time is authoritative when
        // present (it skips frames under rate control pressure).
        let (pts, duration) = match time {
            Some(t) => {
                let mut matched = None;
                while let Some(&(p, d)) = self.in_flight.front() {
                    if p > t {
                        break;
                    }
                    self.in_flight.pop_front();
                    if p == t {
                        matched = Some((p, d));
                    }
                }
                matched.unwrap_or((t, 0))
            }
            None => self
                .in_flight
                .pop_front()
                .context("encoder produced more outputs than inputs")?,
        };
        let idr = segcap_core::media::split_annexb(&annexb)
            .map(|nals| nals.iter().any(|n| n[0] & 0x1f == 5))
            .unwrap_or(false);
        if clean == Some(1) && !idr {
            tracing::debug!(
                pts,
                "encoder flagged a clean point without an IDR NAL; treating as non-key"
            );
        }
        // Only an IDR starts a decodable GOP for the segmenter.
        Ok(EncodedFrame {
            pts,
            duration,
            keyframe: idr,
            annexb,
        })
    }

    /// Flush the encoder at end of stream: feed what is still queued, then
    /// NOTIFY_END_OF_STREAM, then COMMAND_DRAIN, then collect the rest.
    pub fn drain(&mut self) -> Result<Vec<EncodedFrame>> {
        let mut out = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        if self.events.is_some() {
            while !self.pending.is_empty() && Instant::now() < deadline {
                self.pump(&mut out)?;
                std::thread::sleep(Duration::from_millis(1));
            }
            if !self.pending.is_empty() {
                tracing::warn!(encoder = %self.info.name, frames = self.pending.len(), "encoder did not request the last queued frames within 3 s; dropping them");
                self.dropped_inputs += self.pending.len() as u64;
                self.pending.clear();
            }
        }
        // SAFETY: plain COM calls.
        unsafe {
            self.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, self.in_stream as usize)
                .ctx("ProcessMessage(NOTIFY_END_OF_STREAM)")?;
            self.mft
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                .ctx("ProcessMessage(COMMAND_DRAIN)")?;
        }
        if self.events.is_some() {
            while !self.drained && Instant::now() < deadline {
                self.pump(&mut out)?;
                std::thread::sleep(Duration::from_millis(1));
            }
            if !self.drained {
                tracing::warn!(encoder = %self.info.name, "encoder did not signal METransformDrainComplete within 3 s");
            }
        } else {
            self.collect_sync(&mut out)?;
        }
        // SAFETY: plain COM call.
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
        Ok(out)
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        // Async hardware MFTs own worker threads and a reference to the
        // D3D device manager; shut them down explicitly so a rebuild after
        // device loss or a converter fallback does not leak them.
        mf::shutdown_mft(&self.mft);
    }
}

fn h264_output_type(
    s: &EncoderSettings,
    profile: eAVEncH264VProfile,
    colour: bool,
) -> Result<IMFMediaType> {
    // SAFETY: plain media type construction.
    unsafe {
        let out = MFCreateMediaType().ctx("MFCreateMediaType")?;
        out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .ctx("IMFMediaType::SetGUID(MF_MT_MAJOR_TYPE)")?;
        out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
            .ctx("IMFMediaType::SetGUID(MF_MT_SUBTYPE)")?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, s.bitrate)
            .ctx("IMFMediaType::SetUINT32(MF_MT_AVG_BITRATE)")?;
        out.SetUINT64(&MF_MT_FRAME_SIZE, pack(s.width, s.height))
            .ctx("IMFMediaType::SetUINT64(MF_MT_FRAME_SIZE)")?;
        out.SetUINT64(&MF_MT_FRAME_RATE, pack(s.fps, 1))
            .ctx("IMFMediaType::SetUINT64(MF_MT_FRAME_RATE)")?;
        out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))
            .ctx("IMFMediaType::SetUINT64(MF_MT_PIXEL_ASPECT_RATIO)")?;
        out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .ctx("IMFMediaType::SetUINT32(MF_MT_INTERLACE_MODE)")?;
        out.SetUINT32(&MF_MT_MPEG2_PROFILE, profile.0 as u32)
            .ctx("IMFMediaType::SetUINT32(MF_MT_MPEG2_PROFILE)")?;
        if colour {
            set_color_attrs(&out);
        }
        Ok(out)
    }
}

fn set_color_attrs(t: &IMFMediaType) {
    // SAFETY: plain attribute setters; failures only lose colour metadata.
    unsafe {
        let _ = t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
        let _ = t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
        let _ = t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
        let _ = t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
    }
}

/// Which B-frame related settings the encoder accepted.
#[derive(Debug, Default, Clone, Copy)]
struct CodecApplied {
    b_frames_zero: bool,
    low_latency: bool,
}

/// Peak bitrate allowed over the mean when the encoder supports
/// peak-constrained VBR: bursts (a window opening, a scroll) may take half
/// again the mean rate, no more, so segment sizes stay predictable.
fn peak_bitrate(mean: u32) -> u32 {
    mean.saturating_add(mean / 2)
}

/// Screen content is mostly static, where encoder effort buys nothing;
/// lean towards speed (0 = fastest, 100 = best quality).
const HARDWARE_QUALITY_VS_SPEED: u32 = 33;

/// Hardware encoders only: rate control with a peak cap, and a
/// speed-leaning quality preset. Every property is optional (support varies
/// by vendor and driver); whatever is refused is left at the encoder's
/// default and logged. Returns true when peak-constrained VBR is active.
fn apply_hardware_tuning(api: &ICodecAPI, s: &EncoderSettings, name: &str) -> bool {
    // SAFETY: plain queries with valid GUID pointers.
    let supported = |key: &windows::core::GUID| unsafe { api.IsSupported(key) }.is_ok();
    let mut peak_vbr = false;
    if supported(&CODECAPI_AVEncCommonMaxBitRate) {
        let mode = codec_set(
            api,
            &CODECAPI_AVEncCommonRateControlMode,
            "CODECAPI_AVEncCommonRateControlMode",
            variant_u32(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32),
            "PeakConstrainedVBR",
        );
        let peak = peak_bitrate(s.bitrate);
        let max = mode.and_then(|()| {
            codec_set(
                api,
                &CODECAPI_AVEncCommonMaxBitRate,
                "CODECAPI_AVEncCommonMaxBitRate",
                variant_u32(peak),
                &peak.to_string(),
            )
        });
        match max {
            Ok(()) => peak_vbr = true,
            Err(e) => {
                tracing::debug!(encoder = %name, error = %format!("{e:#}"), "peak-constrained VBR not accepted; using unconstrained VBR")
            }
        }
    }
    if supported(&CODECAPI_AVEncCommonQualityVsSpeed) {
        if let Err(e) = codec_set(
            api,
            &CODECAPI_AVEncCommonQualityVsSpeed,
            "CODECAPI_AVEncCommonQualityVsSpeed",
            variant_u32(HARDWARE_QUALITY_VS_SPEED),
            &HARDWARE_QUALITY_VS_SPEED.to_string(),
        ) {
            tracing::debug!(encoder = %name, error = %format!("{e:#}"), "quality/speed preset not accepted");
        }
    }
    tracing::info!(encoder = %name, peak_constrained_vbr = peak_vbr, "hardware encoder tuning applied");
    peak_vbr
}

fn apply_codec_settings(
    api: &ICodecAPI,
    s: &EncoderSettings,
    name: &str,
    hardware: bool,
) -> CodecApplied {
    let gop = s.fps;
    // The software encoder keeps the settings it has always had.
    let peak_vbr = hardware && apply_hardware_tuning(api, s, name);
    let (rate_mode, rate_mode_name) = if peak_vbr {
        (
            eAVEncCommonRateControlMode_PeakConstrainedVBR,
            "PeakConstrainedVBR",
        )
    } else {
        (
            eAVEncCommonRateControlMode_UnconstrainedVBR,
            "UnconstrainedVBR",
        )
    };
    let settings: [(
        &windows::core::GUID,
        &str,
        windows::Win32::System::Variant::VARIANT,
        String,
    ); 6] = [
        (
            &CODECAPI_AVEncCommonRateControlMode,
            "CODECAPI_AVEncCommonRateControlMode",
            variant_u32(rate_mode.0 as u32),
            rate_mode_name.into(),
        ),
        (
            &CODECAPI_AVEncCommonMeanBitRate,
            "CODECAPI_AVEncCommonMeanBitRate",
            variant_u32(s.bitrate),
            s.bitrate.to_string(),
        ),
        (
            &CODECAPI_AVEncMPVGOPSize,
            "CODECAPI_AVEncMPVGOPSize",
            variant_u32(gop),
            gop.to_string(),
        ),
        (
            &CODECAPI_AVEncMPVDefaultBPictureCount,
            "CODECAPI_AVEncMPVDefaultBPictureCount",
            variant_u32(0),
            "0".into(),
        ),
        (
            &CODECAPI_AVLowLatencyMode,
            "CODECAPI_AVLowLatencyMode",
            variant_bool(true),
            "true".into(),
        ),
        (
            &CODECAPI_AVEncH264CABACEnable,
            "CODECAPI_AVEncH264CABACEnable",
            variant_bool(true),
            "true".into(),
        ),
    ];
    let mut applied = CodecApplied::default();
    for (key, label, value, shown) in settings {
        match codec_set(api, key, label, value, &shown) {
            Ok(()) => {
                if *key == CODECAPI_AVEncMPVDefaultBPictureCount {
                    applied.b_frames_zero = true;
                } else if *key == CODECAPI_AVLowLatencyMode {
                    applied.low_latency = true;
                }
            }
            Err(e) => {
                // Not fatal: keyframes are also forced once per second by
                // the capture loop, and B-frames are handled by the caller
                // (Baseline fallback) and verified on every output.
                tracing::warn!(encoder = %name, error = %format!("{e:#}"), "encoder setting not applied");
            }
        }
    }
    applied
}
