//! System audio: WASAPI loopback on the default render endpoint, converted
//! to 16-bit stereo 48 kHz, made continuous with silence, encoded to AAC-LC
//! with the Media Foundation AAC encoder.
//!
//! Loopback is polled every 10 ms (event-driven loopback is not supported on
//! older Windows 10 builds). The default device is re-checked every second;
//! when it changes or the current one is invalidated (unplugged), the
//! capture is reopened and the gap is filled with silence, so the audio
//! track stays aligned with the session clock.
//!
//! The audio track exists whenever the AAC encoder does, even when no output
//! device is present at session start: the track then carries silence and
//! real audio is attached as soon as a device appears. Every change of the
//! endpoint is recorded as an `audio_endpoint` event, so silence in the
//! track can be told apart from a missing device.
//!
//! Endpoint events carry a short hash of the device id, never the device's
//! name: names are personal text, and these events are recorded even while
//! input logging is paused.
//!
//! The audio thread never ends a session because it fell behind. Opening an
//! endpoint can take many seconds (a Bluetooth device that is slow to
//! answer), and so can any other call into the audio stack. Afterwards the
//! timeline is behind the session clock; it catches up with silence in
//! bounded steps (one second at a time, each encoded before the next is
//! produced, so memory stays bounded however long the pause was), and
//! packets stamped beyond the reach of one step are dropped until it has.
//! Whether the machine slept is the video loop's call (see `stall`): it
//! ends the session then, and this thread stops with it.

use crate::aac::{aac_lc_asc, asc_from_mf_user_data, priming_frames, AAC_FRAME_SAMPLES};
use crate::clock::SessionClock;
use crate::mf::{self, Output};
use crate::pcm::{downmix_to_stereo, f32_to_i16_bytes, to_f32, SampleFormat, StereoResampler};
use crate::redact_win::RedactionShared;
use crate::stall::{audio_reopen_delay, endpoint_tag, AUDIO_CATCH_UP_STEP, AUDIO_CATCH_UP_STEPS};
use crate::stop::{reason_of, LogThrottle, StopReason, DISCONTINUITY_THRESHOLD};
use crate::timeline::{frames_to_hns, hns_to_frames, AudioTimeline, Discontinuity};
use crate::winerr::{hr_error, HrExt};
use anyhow::{anyhow, bail, Context, Result};
use segcap_core::media::{AudioTrackConfig, EncodedSample, TrackKind};
use segcap_core::model::{AudioEndpointState, Hns, InputEvent, InputEventKind, HNS_PER_MS};
use serde::Serialize;
use std::sync::Arc;
use windows::core::GUID;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{
    CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, CLSCTX_INPROC_SERVER, STGM_READ,
};

pub const OUT_RATE: u32 = 48_000;
pub const OUT_CHANNELS: u16 = 2;
const AAC_BITRATE_BYTES: u32 = 16_000; // 128 kbit/s
/// Silence is only inserted for time older than this, so a packet that is
/// merely late is not overwritten by speculative silence.
pub const SILENCE_LAG: Hns = 150 * HNS_PER_MS;

/// Description of the default render endpoint (for `probe`).
#[derive(Debug, Clone, Serialize)]
pub struct EndpointInfo {
    pub id: String,
    pub name: Option<String>,
    pub mix_rate: u32,
    pub mix_channels: u16,
    pub mix_format: String,
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    // SAFETY: plain COM activation (COM initialised by the caller).
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .ctx("CoCreateInstance(MMDeviceEnumerator)")
}

fn default_render() -> Result<IMMDevice> {
    // SAFETY: plain COM call.
    unsafe { enumerator()?.GetDefaultAudioEndpoint(eRender, eConsole) }
        .ctx("IMMDeviceEnumerator::GetDefaultAudioEndpoint(eRender, eConsole) (E_NOTFOUND: no audio output device)")
}

fn device_id(d: &IMMDevice) -> Result<String> {
    // SAFETY: GetId returns a CoTaskMemAlloc'd string we free.
    unsafe {
        let p = d.GetId().ctx("IMMDevice::GetId")?;
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        Ok(s)
    }
}

fn device_name(d: &IMMDevice) -> Option<String> {
    // SAFETY: property store read; the PROPVARIANT and string are freed.
    unsafe {
        let store = d.OpenPropertyStore(STGM_READ).ok()?;
        let mut v = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
        let s = PropVariantToStringAlloc(&v).ok().map(|p| {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as *const _));
            s
        });
        let _ = PropVariantClear(&mut v);
        s
    }
}

#[derive(Debug, Clone, Copy)]
struct MixFormat {
    rate: u32,
    channels: u16,
    block_align: usize,
    sample: SampleFormat,
}

/// Parse the endpoint mix format. Caller owns `p` (CoTaskMemFree).
///
/// # Safety
/// `p` must point at a valid WAVEFORMATEX (or WAVEFORMATEXTENSIBLE when
/// `wFormatTag` says so).
unsafe fn parse_mix_format(p: *const WAVEFORMATEX) -> Result<MixFormat> {
    // SAFETY: guaranteed by the caller. Fields are read unaligned because
    // WAVEFORMATEX is packed.
    let wf = unsafe { std::ptr::read_unaligned(p) };
    let tag = wf.wFormatTag as u32;
    let bits = wf.wBitsPerSample;
    let (float, pcm) = if tag == WAVE_FORMAT_EXTENSIBLE {
        // SAFETY: tag says the struct is a WAVEFORMATEXTENSIBLE.
        let ext = unsafe { std::ptr::read_unaligned(p as *const WAVEFORMATEXTENSIBLE) };
        let sub: GUID = ext.SubFormat;
        (
            sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
            sub == KSDATAFORMAT_SUBTYPE_PCM,
        )
    } else {
        (tag == WAVE_FORMAT_IEEE_FLOAT, tag == WAVE_FORMAT_PCM)
    };
    let sample = match (float, pcm, bits) {
        (true, _, 32) => SampleFormat::F32,
        (_, true, 16) => SampleFormat::I16,
        (_, true, 24) => SampleFormat::I24,
        (_, true, 32) => SampleFormat::I32,
        _ => bail!(
            "unsupported loopback mix format: tag {tag:#x}, {bits} bits, float={float} pcm={pcm}"
        ),
    };
    let channels = wf.nChannels;
    let block_align = wf.nBlockAlign as usize;
    if channels == 0 || block_align != channels as usize * sample.bytes() {
        bail!(
            "inconsistent mix format: {channels} channels, block align {block_align}, {bits} bits"
        );
    }
    Ok(MixFormat {
        rate: wf.nSamplesPerSec,
        channels,
        block_align,
        sample,
    })
}

/// Default render endpoint facts, or `None` if there is no output device.
pub fn probe_endpoint() -> Option<EndpointInfo> {
    let dev = default_render().ok()?;
    // SAFETY: Activate/GetMixFormat on a valid device; format freed.
    unsafe {
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).ok()?;
        let p = client.GetMixFormat().ok()?;
        let f = parse_mix_format(p);
        CoTaskMemFree(Some(p as *const _));
        let f = f.ok();
        Some(EndpointInfo {
            id: device_id(&dev).unwrap_or_default(),
            name: device_name(&dev),
            mix_rate: f.map(|f| f.rate).unwrap_or(0),
            mix_channels: f.map(|f| f.channels).unwrap_or(0),
            mix_format: f
                .map(|f| format!("{:?}", f.sample))
                .unwrap_or_else(|| "unsupported".into()),
        })
    }
}

/// An open loopback stream on one endpoint.
pub struct Loopback {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    format: MixFormat,
    pub id: String,
    pub name: String,
    resampler: StereoResampler,
    scratch_f32: Vec<f32>,
    scratch_stereo: Vec<f32>,
    scratch_rs: Vec<f32>,
}

/// One converted packet: 48 kHz stereo f32 plus its capture time.
pub struct Packet<'a> {
    pub samples: &'a [f32],
    pub start: Option<Hns>,
    pub discontinuity: bool,
}

impl Loopback {
    pub fn open() -> Result<Self> {
        let dev = default_render()?;
        let id = device_id(&dev)?;
        let name = device_name(&dev).unwrap_or_else(|| id.clone());
        // Logs and errors name the endpoint by its tag: the device's name
        // usually contains its owner's name.
        let tag = endpoint_tag(&id);
        // SAFETY: plain COM calls; the mix format is freed after Initialize.
        unsafe {
            let client: IAudioClient = dev
                .Activate(CLSCTX_ALL, None)
                .with_ctx(|| format!("IMMDevice::Activate(IAudioClient) on {tag}"))?;
            let p = client.GetMixFormat().ctx("IAudioClient::GetMixFormat")?;
            let parsed = parse_mix_format(p);
            let init = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                2_000_000,
                0,
                p,
                None,
            );
            CoTaskMemFree(Some(p as *const _));
            let format = parsed?;
            init.with_ctx(|| {
                format!(
                    "IAudioClient::Initialize(shared, LOOPBACK, 200 ms, {} Hz {} ch {:?}) on {tag}",
                    format.rate, format.channels, format.sample
                )
            })?;
            let capture: IAudioCaptureClient = client
                .GetService()
                .ctx("IAudioClient::GetService(IAudioCaptureClient)")?;
            tracing::info!(
                endpoint = %tag,
                rate = format.rate,
                channels = format.channels,
                sample = ?format.sample,
                "WASAPI loopback opened"
            );
            Ok(Self {
                client,
                capture,
                format,
                id,
                name,
                resampler: StereoResampler::new(format.rate, OUT_RATE),
                scratch_f32: Vec::new(),
                scratch_stereo: Vec::new(),
                scratch_rs: Vec::new(),
            })
        }
    }

    pub fn start(&self) -> Result<()> {
        // SAFETY: plain COM call.
        unsafe { self.client.Start() }.ctx("IAudioClient::Start(loopback)")
    }

    /// The endpoint mix format, e.g. `48000 Hz 2 ch F32`.
    pub fn format_desc(&self) -> String {
        format!(
            "{} Hz {} ch {:?}",
            self.format.rate, self.format.channels, self.format.sample
        )
    }

    /// Read all available packets, converted, into `f`. Returns the number of
    /// packets read.
    pub fn read(
        &mut self,
        clock: &SessionClock,
        mut f: impl FnMut(Packet<'_>),
    ) -> windows_core::Result<usize> {
        let mut n = 0;
        loop {
            // SAFETY: plain COM call.
            if unsafe { self.capture.GetNextPacketSize() }? == 0 {
                return Ok(n);
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut qpc = 0u64;
            // SAFETY: out pointers valid; buffer released below.
            unsafe {
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))
            }?;
            let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
            let disc = flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0;
            let ts_err = flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0;
            let bytes = frames as usize * self.format.block_align;
            self.scratch_f32.clear();
            if silent || data.is_null() {
                self.scratch_f32
                    .resize(frames as usize * self.format.channels as usize, 0.0);
            } else {
                // SAFETY: GetBuffer returned `frames` frames of `block_align` bytes.
                let raw = unsafe { std::slice::from_raw_parts(data, bytes) };
                to_f32(raw, self.format.sample, &mut self.scratch_f32);
            }
            // SAFETY: releases exactly what GetBuffer handed out.
            unsafe { self.capture.ReleaseBuffer(frames) }?;
            self.scratch_stereo.clear();
            downmix_to_stereo(
                &self.scratch_f32,
                self.format.channels,
                &mut self.scratch_stereo,
            );
            self.scratch_rs.clear();
            self.resampler
                .process(&self.scratch_stereo, &mut self.scratch_rs);
            // qpcPosition is QPC converted to 100 ns units, same as our clock.
            let start = (!ts_err && qpc != 0).then(|| clock.qpc_hns_to_session(qpc as i64));
            f(Packet {
                samples: &self.scratch_rs,
                start,
                discontinuity: disc,
            });
            n += 1;
        }
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        // SAFETY: plain COM call.
        let _ = unsafe { self.client.Stop() };
    }
}

/// Media Foundation AAC-LC encoder, 48 kHz stereo 16-bit in, 128 kbit/s raw
/// AAC out. Output timestamps are derived from the frame count.
///
/// Encoder delay: Media Foundation has no standard way to report AAC
/// priming. If the MFT stamps its first output with a negative time we
/// treat that as the priming length and drop that many whole frames, so
/// audio stays aligned with video. The in-box Microsoft encoder reports
/// nothing, in which case its delay (about one frame, 21 ms at 48 kHz) is
/// left in the stream: audio then plays that much late, well below the
/// lip-sync detection threshold.
pub struct AacEncoder {
    mft: IMFTransform,
    in_stream: u32,
    out_stream: u32,
    out_alloc: mf::OutputAlloc,
    /// Priming frames still to drop; `None` until the first output arrives.
    priming_left: Option<u64>,
    asc: Vec<u8>,
    pub name: String,
    frames_in: u64,
    frames_out: u64,
}

impl AacEncoder {
    pub fn new() -> Result<Self> {
        mf::startup()?;
        let list = mf::enumerate(
            MFT_CATEGORY_AUDIO_ENCODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            MFMediaType_Audio,
            MFAudioFormat_PCM,
            MFAudioFormat_AAC,
        )
        .unwrap_or_default();
        let (mft, name): (IMFTransform, String) = match list.into_iter().next() {
            // SAFETY: plain COM activation.
            Some(e) => (
                unsafe { e.activate.ActivateObject() }
                    .with_ctx(|| format!("IMFActivate::ActivateObject({})", e.info.name))?,
                e.info.name,
            ),
            None => {
                // CLSID_AACMFTEncoder {93AF0C51-2275-45d2-A35B-F2BA21CAED00}
                let clsid = GUID::from_u128(0x93af0c51_2275_45d2_a35b_f2ba21caed00);
                // SAFETY: plain COM activation.
                let m = unsafe { CoCreateInstance(&clsid, None, CLSCTX_INPROC_SERVER) }
                    .ctx("CoCreateInstance(CLSID_AACMFTEncoder) (no AAC encoder MFT enumerated; N edition without Media Feature Pack?)")?;
                (m, "Microsoft AAC Audio Encoder MFT".to_string())
            }
        };
        let (in_stream, out_stream) = mf::stream_ids(&mft);
        // SAFETY: plain media type construction and MFT configuration.
        unsafe {
            let inp = MFCreateMediaType().ctx("MFCreateMediaType")?;
            inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .ctx("IMFMediaType::SetGUID(MF_MT_MAJOR_TYPE)")?;
            inp.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                .ctx("IMFMediaType::SetGUID(MF_MT_SUBTYPE)")?;
            inp.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .ctx("IMFMediaType::SetUINT32(MF_MT_AUDIO_BITS_PER_SAMPLE)")?;
            inp.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, OUT_RATE)
                .ctx("IMFMediaType::SetUINT32(MF_MT_AUDIO_SAMPLES_PER_SECOND)")?;
            inp.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, OUT_CHANNELS as u32)
                .ctx("IMFMediaType::SetUINT32(MF_MT_AUDIO_NUM_CHANNELS)")?;
            inp.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, OUT_CHANNELS as u32 * 2)
                .ctx("IMFMediaType::SetUINT32(MF_MT_AUDIO_BLOCK_ALIGNMENT)")?;
            inp.SetUINT32(
                &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                OUT_RATE * OUT_CHANNELS as u32 * 2,
            )
            .ctx("IMFMediaType::SetUINT32(MF_MT_AUDIO_AVG_BYTES_PER_SECOND)")?;

            let out = MFCreateMediaType().ctx("MFCreateMediaType")?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .ctx("IMFMediaType::SetGUID(MF_MT_MAJOR_TYPE)")?;
            out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
                .ctx("IMFMediaType::SetGUID(MF_MT_SUBTYPE)")?;
            out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .ctx("IMFMediaType::SetUINT32(MF_MT_AUDIO_BITS_PER_SAMPLE)")?;
            out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, OUT_RATE)
                .ctx("IMFMediaType::SetUINT32(MF_MT_AUDIO_SAMPLES_PER_SECOND)")?;
            out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, OUT_CHANNELS as u32)
                .ctx("IMFMediaType::SetUINT32(MF_MT_AUDIO_NUM_CHANNELS)")?;
            out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AAC_BITRATE_BYTES)
                .ctx("IMFMediaType::SetUINT32(MF_MT_AUDIO_AVG_BYTES_PER_SECOND)")?;
            out.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)
                .ctx("IMFMediaType::SetUINT32(MF_MT_AAC_PAYLOAD_TYPE)")?;
            // 0x29: AAC Profile L2 (AAC-LC, up to 48 kHz stereo).
            out.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)
                .ctx("IMFMediaType::SetUINT32(MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION)")?;

            // The Microsoft AAC encoder documents input type first, then
            // output; some builds accept either order. Try input first and
            // fall back to output first.
            let first = mft
                .SetInputType(in_stream, &inp, 0)
                .and_then(|_| mft.SetOutputType(out_stream, &out, 0));
            if let Err(e1) = first {
                tracing::warn!(error = %e1, "AAC encoder rejected input-then-output; retrying output-then-input");
                mft.SetOutputType(out_stream, &out, 0).ctx(
                    "AAC encoder IMFTransform::SetOutputType(AAC 48000 Hz 2 ch 128 kbit/s raw)",
                )?;
                mft.SetInputType(in_stream, &inp, 0)
                    .ctx("AAC encoder IMFTransform::SetInputType(PCM 48000 Hz 2 ch 16 bit)")?;
            }
            let cur = mft
                .GetOutputCurrentType(out_stream)
                .ctx("AAC IMFTransform::GetOutputCurrentType")?;
            let asc = match mf::get_blob(&cur, &MF_MT_USER_DATA)
                .and_then(|b| asc_from_mf_user_data(&b, OUT_RATE, OUT_CHANNELS))
            {
                Some(a) => a,
                None => {
                    tracing::info!("AAC MF_MT_USER_DATA missing or unexpected; constructing AudioSpecificConfig");
                    aac_lc_asc(OUT_RATE, OUT_CHANNELS)?
                }
            };
            let out_alloc = mf::OutputAlloc::for_stream(&mft, out_stream, 8192)
                .context("AAC encoder output stream info")?;
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            tracing::info!(
                encoder = %name,
                input_type = %mf::describe_type(&inp),
                output_type = %mf::describe_type(&cur),
                asc = %asc.iter().map(|b| format!("{b:02x}")).collect::<String>(),
                "audio encoder configured"
            );
            Ok(Self {
                mft,
                in_stream,
                out_stream,
                out_alloc,
                priming_left: None,
                asc,
                name,
                frames_in: 0,
                frames_out: 0,
            })
        }
    }

    pub fn track_config(&self) -> AudioTrackConfig {
        AudioTrackConfig {
            sample_rate: OUT_RATE,
            channels: OUT_CHANNELS,
            audio_specific_config: self.asc.clone(),
        }
    }

    /// Encode interleaved s16le stereo PCM. Returns finished AAC samples.
    pub fn encode(&mut self, pcm: &[u8]) -> Result<Vec<EncodedSample>> {
        let frames = (pcm.len() / 4) as u64;
        let t = frames_to_hns(self.frames_in, OUT_RATE);
        let d = frames_to_hns(self.frames_in + frames, OUT_RATE) - t;
        self.frames_in += frames;
        let sample = mf::sample_from_bytes(pcm, t, d)?;
        let mut out = Vec::new();
        // SAFETY: plain COM call.
        match unsafe { self.mft.ProcessInput(self.in_stream, &sample, 0) } {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                self.collect(&mut out)?;
                // SAFETY: plain COM call.
                unsafe { self.mft.ProcessInput(self.in_stream, &sample, 0) }
                    .ctx("AAC IMFTransform::ProcessInput (retry)")?;
            }
            Err(e) => return Err(hr_error("AAC IMFTransform::ProcessInput", &e)),
        }
        self.collect(&mut out)?;
        Ok(out)
    }

    fn collect(&mut self, out: &mut Vec<EncodedSample>) -> Result<()> {
        loop {
            match mf::process_output(&self.mft, self.out_stream, &mut self.out_alloc)? {
                Output::Sample(s) => {
                    let data = mf::sample_bytes(&s)?;
                    if data.is_empty() {
                        continue;
                    }
                    let left = match self.priming_left {
                        Some(n) => n,
                        None => {
                            // SAFETY: plain attribute query.
                            let t0 = unsafe { s.GetSampleTime() }.ok();
                            let n = priming_frames(t0, OUT_RATE);
                            tracing::info!(
                                first_output_time_hns = ?t0,
                                priming_frames_dropped = n,
                                "AAC encoder first output"
                            );
                            n
                        }
                    };
                    if left > 0 {
                        self.priming_left = Some(left - 1);
                        continue;
                    }
                    self.priming_left = Some(0);
                    let start = self.frames_out * AAC_FRAME_SAMPLES;
                    let pts = frames_to_hns(start, OUT_RATE);
                    let duration = frames_to_hns(start + AAC_FRAME_SAMPLES, OUT_RATE) - pts;
                    self.frames_out += 1;
                    out.push(EncodedSample {
                        track: TrackKind::Audio,
                        pts,
                        dts: pts,
                        duration,
                        keyframe: true,
                        data,
                    });
                }
                Output::NeedMoreInput => return Ok(()),
                Output::StreamChange => {
                    return Err(anyhow!(
                        "AAC encoder signalled an unexpected output format change"
                    ))
                }
            }
        }
    }

    pub fn drain(&mut self) -> Result<Vec<EncodedSample>> {
        let mut out = Vec::new();
        // SAFETY: plain COM calls.
        unsafe {
            let _ = self
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, self.in_stream as usize);
            self.mft
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                .ctx("AAC ProcessMessage(COMMAND_DRAIN)")?;
        }
        self.collect(&mut out)?;
        Ok(out)
    }
}

/// Accumulates s16le PCM and hands it to the encoder in 1024-frame chunks.
pub struct AudioWriter {
    pub encoder: AacEncoder,
    pub timeline: AudioTimeline,
    pcm: Vec<u8>,
    silence_frames: u64,
}

impl AudioWriter {
    pub fn new(encoder: AacEncoder) -> Self {
        Self {
            encoder,
            timeline: AudioTimeline::new(OUT_RATE, AudioTimeline::DEFAULT_TOLERANCE),
            pcm: Vec::new(),
            silence_frames: 0,
        }
    }

    pub fn take_silence_count(&mut self) -> u64 {
        std::mem::take(&mut self.silence_frames)
    }

    fn push_silence(&mut self, frames: u64) {
        self.silence_frames += frames;
        self.pcm.resize(self.pcm.len() + frames as usize * 4, 0);
    }

    /// Place a converted packet on the timeline. A packet that starts more
    /// than one catch-up step ahead of the timeline is refused: the
    /// timeline is behind (the loop was blocked), the caller drops the
    /// packet and lets [`AudioWriter::catch_up_step`] close the distance.
    /// With `mute` the packet takes its place on the timeline as silence:
    /// what played is not recorded (see `crate::redaction`).
    pub fn packet(&mut self, p: &Packet<'_>, mute: bool) -> Result<(), Discontinuity> {
        let frames = (p.samples.len() / 2) as u64;
        let place = self
            .timeline
            .try_place(p.start, frames, AUDIO_CATCH_UP_STEP)?;
        if place.silence_before > 0 {
            tracing::debug!(
                frames = place.silence_before,
                discontinuity = p.discontinuity,
                "inserting silence before loopback packet"
            );
            self.push_silence(place.silence_before);
        }
        let skip = (place.skip as usize * 2).min(p.samples.len());
        if mute {
            // Two bytes per sample; not counted as inserted silence, which
            // means "nothing was captured".
            let bytes = (p.samples.len() - skip) * 2;
            self.pcm.resize(self.pcm.len() + bytes, 0);
        } else {
            f32_to_i16_bytes(&p.samples[skip..], &mut self.pcm);
        }
        Ok(())
    }

    /// No audio is flowing, or the timeline fell behind: extend it with
    /// silence towards `t`, by one bounded step at most. Returns how many
    /// whole frames the timeline still lacks to reach `t` afterwards (zero:
    /// there). Counted in frames, not as a time: a timeline that holds
    /// every frame up to `t` sits up to a fraction of a frame before it,
    /// and that is not behind.
    pub fn catch_up_step(&mut self, t: Hns) -> u64 {
        let step = hns_to_frames(AUDIO_CATCH_UP_STEP, OUT_RATE);
        let n = self.timeline.fill_toward(t, step);
        if n > 0 {
            self.push_silence(n);
        }
        self.timeline.frames_short_of(t)
    }

    /// Pad to the stop instant, unless that is further away than a final
    /// flush should synthesise.
    pub fn silence_to(&mut self, t: Hns) -> Result<(), Discontinuity> {
        let n = self.timeline.try_fill_to(t, DISCONTINUITY_THRESHOLD)?;
        if n > 0 {
            self.push_silence(n);
        }
        Ok(())
    }

    /// Encode every complete 1024-frame block.
    pub fn flush(&mut self, final_flush: bool) -> Result<Vec<EncodedSample>> {
        let block = AAC_FRAME_SAMPLES as usize * 4;
        let whole = if final_flush {
            self.pcm.len() / 4 * 4
        } else {
            self.pcm.len() / block * block
        };
        if whole == 0 {
            return Ok(Vec::new());
        }
        let chunk: Vec<u8> = self.pcm.drain(..whole).collect();
        let mut out = Vec::new();
        for c in chunk.chunks(block) {
            out.extend(self.encoder.encode(c)?);
        }
        Ok(out)
    }
}

/// Whether the error means the endpoint went away and should be reopened.
pub fn is_device_gone(e: &windows_core::Error) -> bool {
    e.code() == AUDCLNT_E_DEVICE_INVALIDATED
}

pub fn current_default_id() -> Option<String> {
    default_render().ok().and_then(|d| device_id(&d).ok())
}

/// How often a failing reopen of the default endpoint is logged.
const REOPEN_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Everything the audio thread needs.
pub struct AudioThread {
    pub tx: crossbeam_channel::Sender<crate::gate::SinkMsg>,
    pub stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub counters: std::sync::Arc<crate::stats::Counters>,
}

impl AudioThread {
    /// Initialise; report availability through `ready`; wait for the session
    /// clock on `go`; then capture until `stop`. Never panics. Only a
    /// missing AAC encoder means "no audio track"; a missing output device
    /// does not. Encoder failures after start end the audio track early with
    /// a warning (video continues). Falling behind never ends anything.
    pub fn run(
        self,
        ready: crossbeam_channel::Sender<Result<String>>,
        go: crossbeam_channel::Receiver<(SessionClock, Arc<RedactionShared>)>,
    ) {
        let _com = match crate::winerr::ComGuard::mta() {
            Ok(c) => c,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        let encoder = match AacEncoder::new() {
            Ok(e) => e,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        let loopback = match Loopback::open() {
            Ok(l) => Some(l),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "no usable audio output device; the audio track carries silence until one appears");
                None
            }
        };
        let source = loopback.as_ref().map_or_else(
            || "silence (no output device)".to_string(),
            |l| format!("loopback of {}", endpoint_tag(&l.id)),
        );
        let _ = ready.send(Ok(format!("{source} via {}", encoder.name)));
        let Ok((clock, redaction)) = go.recv() else {
            return;
        };
        if let Err(e) = crate::gate::send(
            &self.tx,
            crate::gate::SinkMsg::AudioConfig(Some(encoder.track_config())),
        ) {
            tracing::error!(error = %format!("{e:#}"), "could not announce the audio track");
            return;
        }
        if let Err(e) = self.capture_loop(clock, &redaction, encoder, loopback) {
            let reason = reason_of(&e);
            let msg = format!("{e:#}");
            if reason == StopReason::Error {
                tracing::error!(error = %msg, "audio capture stopped; the audio track ends here");
                self.counters
                    .add_notice("audio capture failed; the audio track ends early".into());
            } else {
                // A classified stop (the segmenter is gone or stalled)
                // concerns the whole session.
                tracing::warn!(reason = %reason, error = %msg, "recording interrupted (audio)");
                self.counters.set_stop(reason, msg.clone());
                self.stop.store(true, std::sync::atomic::Ordering::Release);
                crate::gate::send_fatal(&self.tx, reason, "audio", msg);
            }
        }
    }

    /// Queue encoded audio without ever blocking: audio must not stall
    /// behind a slow disk any more than video does. What cannot be queued is
    /// dropped and counted.
    fn send_all(&self, samples: Vec<EncodedSample>) -> Result<()> {
        use crossbeam_channel::TrySendError;
        use std::sync::atomic::Ordering::Relaxed;
        for s in samples {
            self.counters.audio_frames_encoded.fetch_add(1, Relaxed);
            match self.tx.try_send(crate::gate::SinkMsg::Sample(s)) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    self.counters.audio_frames_dropped.fetch_add(1, Relaxed);
                }
                Err(TrySendError::Disconnected(_)) => bail!("segmenter thread is gone"),
            }
        }
        Ok(())
    }

    /// Record an endpoint change in the event stream. These are context,
    /// not user input, so they do not depend on input logging; for the same
    /// reason they carry a hash of the device id instead of its name.
    fn endpoint_event(
        &self,
        clock: &SessionClock,
        state: AudioEndpointState,
        lb: Option<&Loopback>,
    ) {
        let event = InputEvent {
            t_hns: clock.now(),
            kind: InputEventKind::AudioEndpoint {
                state,
                device: lb.map(|l| endpoint_tag(&l.id)),
                format: lb.map(Loopback::format_desc),
            },
        };
        if !crate::gate::offer(&self.tx, crate::gate::SinkMsg::Event(event)) {
            self.counters
                .input_events_dropped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn capture_loop(
        &self,
        clock: SessionClock,
        redaction: &RedactionShared,
        encoder: AacEncoder,
        loopback: Option<Loopback>,
    ) -> Result<()> {
        use std::sync::atomic::Ordering::{Acquire, Relaxed};
        use std::time::{Duration, Instant};
        let mut writer = AudioWriter::new(encoder);
        let mut lb = loopback;
        if let Some(l) = &lb {
            if let Err(e) = l.start() {
                tracing::warn!(endpoint = %endpoint_tag(&l.id), error = %format!("{e:#}"), "could not start loopback capture; filling silence");
                lb = None;
            }
        }
        match &lb {
            Some(l) => self.endpoint_event(&clock, AudioEndpointState::Opened, Some(l)),
            None => self.endpoint_event(&clock, AudioEndpointState::Unavailable, None),
        }
        let started = Instant::now();
        let mut reopen_log = LogThrottle::new(REOPEN_LOG_INTERVAL);
        let mut was_behind = false;
        let mut last_check = Instant::now();
        let mut reopen_failures = 0u32;
        while !self.stop.load(Acquire) {
            std::thread::sleep(Duration::from_millis(10));
            let mut got = 0;
            let mut lost = None;
            // A packet the timeline cannot reach in one step was dropped.
            let mut behind = false;
            if let Some(l) = lb.as_mut() {
                // Looked at here as well as by the video thread, so the
                // audio follows the foreground window even while video is
                // held up. Each packet is then judged by when it was
                // captured, not by when it is read: what was captured
                // inside a redaction is silent even if this loop was held
                // up and reads it after the redaction ended.
                let gate = redaction.audio_gate();
                let read = l.read(&clock, |p| {
                    if writer.packet(&p, gate.mutes(p.start)).is_err() {
                        behind = true;
                    }
                });
                match read {
                    Ok(n) => got = n,
                    Err(e) => {
                        if is_device_gone(&e) {
                            tracing::warn!(endpoint = %endpoint_tag(&l.id), "audio endpoint invalidated (unplugged or disabled); filling silence until an endpoint is available");
                        } else {
                            tracing::warn!(endpoint = %endpoint_tag(&l.id), error = %hr_error("IAudioCaptureClient read", &e), "loopback read failed; reopening");
                        }
                        lost = Some(l.name.clone());
                    }
                }
            }
            if lost.is_some() {
                if let Some(l) = lb.take() {
                    self.endpoint_event(&clock, AudioEndpointState::Lost, Some(&l));
                }
            }
            if last_check.elapsed() >= audio_reopen_delay(reopen_failures) {
                let current = current_default_id();
                let switched = match (&lb, &current) {
                    (Some(l), Some(id)) => &l.id != id,
                    (None, Some(_)) => true,
                    _ => false,
                };
                if switched {
                    // Can take seconds (a Bluetooth endpoint). The timeline
                    // falls behind meanwhile and catches up below.
                    let opening = Instant::now();
                    match Loopback::open().and_then(|l| l.start().map(|_| l)) {
                        Ok(l) => {
                            tracing::info!(endpoint = %endpoint_tag(&l.id), took_ms = opening.elapsed().as_millis() as u64, "audio endpoint attached; loopback capture (re)started");
                            self.endpoint_event(&clock, AudioEndpointState::Restored, Some(&l));
                            reopen_log.reset();
                            reopen_failures = 0;
                            lb = Some(l);
                        }
                        Err(e) => {
                            // Retried with a growing delay; say so once a minute.
                            reopen_failures = reopen_failures.saturating_add(1);
                            if let Some(suppressed) = reopen_log.check(started.elapsed()) {
                                tracing::warn!(error = %format!("{e:#}"), suppressed, "could not open the default audio endpoint; filling silence and retrying");
                            }
                            if let Some(l) = lb.take() {
                                self.endpoint_event(&clock, AudioEndpointState::Lost, Some(&l));
                            }
                        }
                    }
                } else {
                    reopen_failures = 0;
                }
                last_check = Instant::now();
            }
            // Keep the timeline at the session clock: silence while nothing
            // plays, and silence in bounded steps after the loop was held
            // up, each step encoded and sent before the next is produced.
            let mut steps = 0;
            loop {
                if got == 0 || behind {
                    let left = writer.catch_up_step(clock.now() - SILENCE_LAG);
                    behind = left > 0;
                }
                self.counters
                    .audio_silence_frames
                    .fetch_add(writer.take_silence_count(), Relaxed);
                let out = writer.flush(false)?;
                self.send_all(out)?;
                steps += 1;
                if !behind || steps >= AUDIO_CATCH_UP_STEPS || self.stop.load(Acquire) {
                    break;
                }
            }
            if behind && !was_behind {
                // Once per episode: the steps above did not close the
                // distance in this iteration.
                self.counters.loop_stalls.fetch_add(1, Relaxed);
                tracing::warn!(
                    behind_ms = writer.timeline.gap_to(clock.now()) / HNS_PER_MS,
                    "the audio timeline is behind the session clock (a slow audio device call); catching up with silence"
                );
            }
            was_behind = behind;
        }
        // Close the timeline at the stop instant so audio covers the video,
        // unless that instant is on the far side of a clock jump.
        if writer.silence_to(clock.now()).is_err() {
            tracing::warn!(
                "not padding the audio track to the stop time: it is more than five seconds behind"
            );
        }
        self.counters
            .audio_silence_frames
            .fetch_add(writer.take_silence_count(), Relaxed);
        let mut out = writer.flush(true)?;
        out.extend(writer.encoder.drain()?);
        self.send_all(out)
    }
}
