//! Small Media Foundation helpers: startup, MFT enumeration, attribute and
//! VARIANT plumbing, and a uniform ProcessOutput wrapper.

use crate::winerr::{hr_error, HrExt};
use anyhow::{anyhow, Result};
use serde::Serialize;
use std::mem::ManuallyDrop;
use std::sync::OnceLock;
use windows::core::{GUID, PWSTR};
use windows::Win32::Foundation::VARIANT_BOOL;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4,
};

/// Start Media Foundation once per process. It is never shut down: MF is
/// reference counted internally and process exit cleans up.
pub fn startup() -> Result<()> {
    static STARTED: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    STARTED
        .get_or_init(|| {
            // SAFETY: no preconditions; MFSTARTUP_FULL initialises sockets too.
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }
                .map_err(|e| format!("MFStartup(MF_VERSION={MF_VERSION:#x}, MFSTARTUP_FULL) failed: HRESULT {:#010X} ({})", e.code().0 as u32, e.message()))
        })
        .clone()
        .map_err(|e| anyhow!(e))
}

/// One enumerated MFT.
pub struct MftEntry {
    pub activate: IMFActivate,
    pub info: MftInfo,
}

#[derive(Debug, Clone, Serialize)]
pub struct MftInfo {
    pub name: String,
    pub hardware: bool,
    pub asynchronous: bool,
    /// `MFT_ENUM_HARDWARE_VENDOR_ID_Attribute`, e.g. "VEN_10DE" (NVIDIA).
    pub vendor: Option<String>,
}

pub fn get_string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut p = PWSTR::null();
    let mut len = 0u32;
    // SAFETY: out pointers valid; string freed with CoTaskMemFree below.
    unsafe { attrs.GetAllocatedString(key, &mut p, &mut len) }.ok()?;
    // SAFETY: MF returned a NUL-terminated string of `len` characters.
    let s = unsafe { p.to_string() }.ok();
    // SAFETY: allocated by MF with CoTaskMemAlloc.
    unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
    s
}

pub fn get_blob(attrs: &IMFAttributes, key: &GUID) -> Option<Vec<u8>> {
    // SAFETY: plain attribute queries with a correctly sized buffer.
    unsafe {
        let n = attrs.GetBlobSize(key).ok()?;
        let mut buf = vec![0u8; n as usize];
        attrs.GetBlob(key, &mut buf, None).ok()?;
        Some(buf)
    }
}

/// Enumerate MFTs of `category` converting `input` -> `output` subtypes.
pub fn enumerate(
    category: GUID,
    flags: MFT_ENUM_FLAG,
    major: GUID,
    input: GUID,
    output: GUID,
) -> Result<Vec<MftEntry>> {
    let tin = MFT_REGISTER_TYPE_INFO {
        guidMajorType: major,
        guidSubtype: input,
    };
    let tout = MFT_REGISTER_TYPE_INFO {
        guidMajorType: major,
        guidSubtype: output,
    };
    let mut array: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: valid type infos and out pointers; the returned array is freed
    // below after moving every element out.
    unsafe {
        MFTEnumEx(
            category,
            flags,
            Some(&tin),
            Some(&tout),
            &mut array,
            &mut count,
        )
    }
    .with_ctx(|| format!("MFTEnumEx(category {category:?}, flags {:#x})", flags.0))?;
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count as usize {
        // SAFETY: `array` holds `count` initialised entries; each is read
        // exactly once, transferring ownership of the reference.
        let entry = unsafe { std::ptr::read(array.add(i)) };
        let Some(activate) = entry else { continue };
        let name = get_string(&activate, &MFT_FRIENDLY_NAME_Attribute)
            .unwrap_or_else(|| "<unnamed MFT>".into());
        // SAFETY: plain attribute query.
        let mft_flags = unsafe { activate.GetUINT32(&MF_TRANSFORM_FLAGS_Attribute) }.unwrap_or(0);
        out.push(MftEntry {
            info: MftInfo {
                name,
                hardware: mft_flags & MFT_ENUM_FLAG_HARDWARE.0 as u32 != 0,
                asynchronous: mft_flags & MFT_ENUM_FLAG_ASYNCMFT.0 as u32 != 0,
                vendor: get_string(&activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute),
            },
            activate,
        });
    }
    if !array.is_null() {
        // SAFETY: allocated by MFTEnumEx with CoTaskMemAlloc.
        unsafe { CoTaskMemFree(Some(array as *const _)) };
    }
    Ok(out)
}

pub fn variant_u32(v: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: v },
            }),
        },
    }
}

pub fn variant_bool(v: bool) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    boolVal: VARIANT_BOOL(if v { -1 } else { 0 }),
                },
            }),
        },
    }
}

/// Set an ICodecAPI property, returning a descriptive error.
pub fn codec_set(
    api: &ICodecAPI,
    key: &GUID,
    name: &str,
    value: VARIANT,
    shown: &str,
) -> Result<()> {
    // SAFETY: valid GUID and VARIANT pointers for the duration of the call.
    unsafe { api.SetValue(key, &value) }
        .with_ctx(|| format!("ICodecAPI::SetValue({name} = {shown})"))
}

/// Pack two u32 into the UINT64 layout MF uses for sizes and ratios
/// (`MFSetAttributeSize`/`MFSetAttributeRatio` are inline C helpers).
pub fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

pub fn unpack(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

/// Human-readable dump of a media type for logs.
pub fn describe_type(t: &IMFMediaType) -> String {
    let mut parts = Vec::new();
    // SAFETY: plain attribute queries.
    unsafe {
        if let Ok(g) = t.GetGUID(&MF_MT_SUBTYPE) {
            parts.push(format!("subtype={}", subtype_name(&g)));
        }
        if let Ok(v) = t.GetUINT64(&MF_MT_FRAME_SIZE) {
            let (w, h) = unpack(v);
            parts.push(format!("size={w}x{h}"));
        }
        if let Ok(v) = t.GetUINT64(&MF_MT_FRAME_RATE) {
            let (n, d) = unpack(v);
            parts.push(format!("rate={n}/{d}"));
        }
        if let Ok(v) = t.GetUINT32(&MF_MT_AVG_BITRATE) {
            parts.push(format!("bitrate={v}"));
        }
        if let Ok(v) = t.GetUINT32(&MF_MT_MPEG2_PROFILE) {
            parts.push(format!("profile={v}"));
        }
        if let Ok(v) = t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND) {
            parts.push(format!("rate={v}Hz"));
        }
        if let Ok(v) = t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS) {
            parts.push(format!("channels={v}"));
        }
        if let Ok(v) = t.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE) {
            parts.push(format!("bits={v}"));
        }
        if let Ok(v) = t.GetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND) {
            parts.push(format!("bytes_per_sec={v}"));
        }
    }
    parts.join(" ")
}

pub fn subtype_name(g: &GUID) -> String {
    let known = [
        (MFVideoFormat_NV12, "NV12"),
        (MFVideoFormat_H264, "H264"),
        (MFVideoFormat_HEVC, "HEVC"),
        (MFVideoFormat_AV1, "AV1"),
        (MFAudioFormat_AAC, "AAC"),
        (MFAudioFormat_PCM, "PCM"),
        (MFAudioFormat_Float, "Float"),
    ];
    known
        .iter()
        .find(|(k, _)| k == g)
        .map(|(_, n)| n.to_string())
        .unwrap_or_else(|| format!("{g:?}"))
}

/// Outcome of one `ProcessOutput` call.
pub enum Output {
    Sample(IMFSample),
    NeedMoreInput,
    /// The MFT changed its output type; the caller must renegotiate.
    StreamChange,
}

/// Output samples for MFTs that do not allocate their own. One sample and
/// buffer are kept and reused across `ProcessOutput` calls: callers copy the
/// payload out (`sample_bytes`) before the next call, so reuse is safe and
/// saves an allocation per encoded frame.
pub struct OutputAlloc {
    size: u32,
    cached: Option<IMFSample>,
}

impl OutputAlloc {
    /// `size` 0 means the MFT provides its own samples.
    pub fn new(size: u32) -> Self {
        Self { size, cached: None }
    }

    /// Ask the MFT how output samples are allocated (after the output type
    /// is set or renegotiated). `min_size` is a floor for the buffer size.
    pub fn for_stream(mft: &IMFTransform, stream: u32, min_size: u32) -> Result<Self> {
        // SAFETY: plain COM call.
        let info =
            unsafe { mft.GetOutputStreamInfo(stream) }.ctx("IMFTransform::GetOutputStreamInfo")?;
        let provides = info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32)
            != 0;
        Ok(Self::new(if provides {
            0
        } else {
            info.cbSize.max(min_size)
        }))
    }

    pub fn mft_provides(&self) -> bool {
        self.size == 0
    }

    fn take(&mut self) -> Result<Option<IMFSample>> {
        if self.size == 0 {
            return Ok(None);
        }
        if let Some(s) = self.cached.take() {
            // SAFETY: plain MF calls on a sample we own; resetting the
            // length and attributes makes it look freshly allocated.
            unsafe {
                let _ = s.DeleteAllItems();
                if let Ok(b) = s.GetBufferByIndex(0) {
                    let _ = b.SetCurrentLength(0);
                }
            }
            return Ok(Some(s));
        }
        let size = self.size;
        // SAFETY: plain MF allocations.
        unsafe {
            let sample = MFCreateSample().ctx("MFCreateSample")?;
            let buf =
                MFCreateMemoryBuffer(size).with_ctx(|| format!("MFCreateMemoryBuffer({size})"))?;
            sample.AddBuffer(&buf).ctx("IMFSample::AddBuffer")?;
            Ok(Some(sample))
        }
    }
}

/// Call `ProcessOutput` on `stream`, supplying the output sample from
/// `alloc` when the MFT does not provide its own.
pub fn process_output(mft: &IMFTransform, stream: u32, alloc: &mut OutputAlloc) -> Result<Output> {
    let provided = alloc.take()?;
    let ours = provided.is_some();
    let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
        dwStreamID: stream,
        pSample: ManuallyDrop::new(provided),
        dwStatus: 0,
        pEvents: ManuallyDrop::new(None),
    }];
    let mut status = 0u32;
    // SAFETY: one valid output buffer descriptor.
    let r = unsafe { mft.ProcessOutput(0, &mut buffers, &mut status) };
    let [mut b] = buffers;
    // SAFETY: each ManuallyDrop field is taken exactly once; this releases
    // the sample/event references the MFT returned (or our own allocation).
    let sample = unsafe { ManuallyDrop::take(&mut b.pSample) };
    // SAFETY: as above.
    drop(unsafe { ManuallyDrop::take(&mut b.pEvents) });
    if ours {
        alloc.cached = sample.clone();
    }
    match r {
        Ok(()) => sample
            .map(Output::Sample)
            .ok_or_else(|| anyhow!("IMFTransform::ProcessOutput succeeded but returned no sample")),
        Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(Output::NeedMoreInput),
        Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => Ok(Output::StreamChange),
        Err(e) => Err(hr_error(
            format!("IMFTransform::ProcessOutput(stream {stream})"),
            &e,
        )),
    }
}

/// Release an MFT's internal resources and worker threads. Async MFTs
/// implement `IMFShutdown`; dropping the last reference without it can leave
/// their worker threads holding the D3D device. Errors are ignored: this is
/// best-effort cleanup.
pub fn shutdown_mft(mft: &IMFTransform) {
    // SAFETY: plain COM call; MFShutdownObject fails harmlessly
    // (E_NOINTERFACE) for objects that do not implement IMFShutdown.
    let _ = unsafe { MFShutdownObject(mft) };
}

/// Copy the payload of a sample into a Vec.
pub fn sample_bytes(sample: &IMFSample) -> Result<Vec<u8>> {
    // SAFETY: Lock/Unlock are balanced; the slice is used only while locked.
    unsafe {
        let buf = sample
            .ConvertToContiguousBuffer()
            .ctx("IMFSample::ConvertToContiguousBuffer")?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        buf.Lock(&mut ptr, None, Some(&mut len))
            .ctx("IMFMediaBuffer::Lock")?;
        let v = std::slice::from_raw_parts(ptr, len as usize).to_vec();
        let _ = buf.Unlock();
        Ok(v)
    }
}

/// Build a sample holding a copy of `data` in system memory.
pub fn sample_from_bytes(data: &[u8], time: i64, duration: i64) -> Result<IMFSample> {
    // SAFETY: Lock/Unlock balanced; the copy stays within the buffer's
    // max length because it was allocated with `data.len()`.
    unsafe {
        let buf = MFCreateMemoryBuffer(data.len() as u32)
            .with_ctx(|| format!("MFCreateMemoryBuffer({})", data.len()))?;
        let mut ptr = std::ptr::null_mut();
        buf.Lock(&mut ptr, None, None).ctx("IMFMediaBuffer::Lock")?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        let _ = buf.Unlock();
        buf.SetCurrentLength(data.len() as u32)
            .ctx("IMFMediaBuffer::SetCurrentLength")?;
        let s = MFCreateSample().ctx("MFCreateSample")?;
        s.AddBuffer(&buf).ctx("IMFSample::AddBuffer")?;
        s.SetSampleTime(time).ctx("IMFSample::SetSampleTime")?;
        s.SetSampleDuration(duration)
            .ctx("IMFSample::SetSampleDuration")?;
        Ok(s)
    }
}

/// Input and output stream ids (most MFTs use 0/0 and return E_NOTIMPL).
pub fn stream_ids(mft: &IMFTransform) -> (u32, u32) {
    let mut i = [0u32];
    let mut o = [0u32];
    // SAFETY: arrays of length 1 for 1-in/1-out transforms.
    match unsafe { mft.GetStreamIDs(&mut i, &mut o) } {
        Ok(()) => (i[0], o[0]),
        Err(_) => (0, 0),
    }
}
