//! Output geometry helpers: output size limits, letterboxing, display
//! rotation, and the monitor list logic (which monitor to record, and what
//! a topology change means for the one being recorded). All pure.

use segcap_core::model::{MonitorDesc, PixelRect};

/// Round down to an even number (NV12 and H.264 4:2:0 need even sizes).
pub fn even_down(v: u32) -> u32 {
    v & !1
}

/// Default output size for a monitor: native resolution rounded down to even.
pub fn default_output_size(width: u32, height: u32) -> (u32, u32) {
    (even_down(width).max(2), even_down(height).max(2))
}

/// A rectangle in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn right(&self) -> u32 {
        self.left + self.width
    }
    pub fn bottom(&self) -> u32 {
        self.top + self.height
    }
}

/// Largest rectangle with the aspect ratio of `src` that fits in `dst`,
/// centred (letterbox or pillarbox). Coordinates are even so chroma planes
/// line up. Used when the captured content changes size mid-session while
/// the encoder stays at its original size.
pub fn fit_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Rect {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return Rect {
            left: 0,
            top: 0,
            width: dst_w,
            height: dst_h,
        };
    }
    // Compare aspect ratios with integer math: src_w/src_h vs dst_w/dst_h.
    let (w, h) = if src_w as u64 * dst_h as u64 >= dst_w as u64 * src_h as u64 {
        // Source is wider: full width, reduced height.
        let h = (dst_w as u64 * src_h as u64 / src_w as u64) as u32;
        (dst_w, h)
    } else {
        let w = (dst_h as u64 * src_w as u64 / src_h as u64) as u32;
        (w, dst_h)
    };
    let w = even_down(w).clamp(2.min(dst_w), dst_w);
    let h = even_down(h).clamp(2.min(dst_h), dst_h);
    Rect {
        left: even_down((dst_w - w) / 2),
        top: even_down((dst_h - h) / 2),
        width: w,
        height: h,
    }
}

/// Default H.264 bitrate: about 0.07 bits per pixel per frame, clamped to a
/// sane range. 1920x1080 at 60 fps gives ~8.7 Mbit/s, 2560x1440 at 60 ~15.5.
pub fn default_bitrate(width: u32, height: u32, fps: u32) -> u32 {
    let bits = width as u64 * height as u64 * fps as u64 * 7 / 100;
    bits.clamp(1_000_000, 50_000_000) as u32
}

/// Widest and tallest video the default output size will ask of an encoder.
/// Hardware H.264 encoders commonly stop at 4096x2304 (level 5.1/5.2 frame
/// size); larger monitors are scaled down to fit.
pub const MAX_OUTPUT_WIDTH: u32 = 4096;
pub const MAX_OUTPUT_HEIGHT: u32 = 2304;
/// H.264 level 5.2 macroblock processing rate (MaxMBPS).
pub const MAX_MACROBLOCKS_PER_SEC: u64 = 2_073_600;

fn macroblocks(w: u32, h: u32) -> u64 {
    w.div_ceil(16) as u64 * h.div_ceil(16) as u64
}

/// Default output size for a monitor of `width` x `height` at `fps`: the
/// native size, reduced (aspect preserved, even dimensions) until it is at
/// most 4096 wide and 2304 high and within the H.264 level 5.2 macroblock
/// rate. Anything already inside the limits is returned as
/// [`default_output_size`] would.
pub fn clamp_output_size(width: u32, height: u32, fps: u32) -> (u32, u32) {
    let (w0, h0) = default_output_size(width, height);
    let fit_w = |w: u32| -> (u32, u32) {
        let h = (w as u64 * h0 as u64 / w0 as u64) as u32;
        (even_down(w).max(2), even_down(h).max(2))
    };
    let (mut w, mut h) = (w0, h0);
    if w > MAX_OUTPUT_WIDTH {
        (w, h) = fit_w(MAX_OUTPUT_WIDTH);
    }
    if h > MAX_OUTPUT_HEIGHT {
        w = even_down((MAX_OUTPUT_HEIGHT as u64 * w0 as u64 / h0 as u64) as u32).max(2);
        h = MAX_OUTPUT_HEIGHT;
    }
    let fps = fps.max(1) as u64;
    while macroblocks(w, h) * fps > MAX_MACROBLOCKS_PER_SEC && w > 2 {
        let over = MAX_MACROBLOCKS_PER_SEC as f64 / (macroblocks(w, h) * fps) as f64;
        // Always make progress, even when rounding eats the scale step.
        let target = ((w as f64 * over.sqrt()) as u32).min(w - 2);
        (w, h) = fit_w(target);
    }
    (w, h)
}

/// What a software encoder is asked to do by default: at most 1920x1080
/// (either orientation) and 30 fps.
pub const SOFTWARE_MAX_LONG_SIDE: u32 = 1920;
pub const SOFTWARE_MAX_SHORT_SIDE: u32 = 1080;
pub const SOFTWARE_MAX_FPS: u32 = 30;

/// The reduced `(width, height, fps)` a software encoder should use instead
/// of the requested one, or `None` when the request is already within the
/// software limits. Software H.264 above 1080p30 costs more CPU than a
/// background recorder may take.
pub fn software_limit(width: u32, height: u32, fps: u32) -> Option<(u32, u32, u32)> {
    let (long, short) = (width.max(height), width.min(height));
    let too_big = long > SOFTWARE_MAX_LONG_SIDE || short > SOFTWARE_MAX_SHORT_SIDE;
    if !too_big && fps <= SOFTWARE_MAX_FPS {
        return None;
    }
    let (w, h) = if too_big {
        let (box_w, box_h) = if width >= height {
            (SOFTWARE_MAX_LONG_SIDE, SOFTWARE_MAX_SHORT_SIDE)
        } else {
            (SOFTWARE_MAX_SHORT_SIDE, SOFTWARE_MAX_LONG_SIDE)
        };
        let r = fit_rect(width, height, box_w, box_h);
        (r.width, r.height)
    } else {
        (width, height)
    };
    Some((w, h, fps.min(SOFTWARE_MAX_FPS)))
}

/// The notice for a software limit that was applied: names the limit that
/// changed something (size, frame rate or both), not the whole rule.
pub fn software_limit_notice(requested: (u32, u32, u32), applied: (u32, u32, u32)) -> String {
    let (rw, rh, rfps) = requested;
    let (aw, ah, afps) = applied;
    let size = (aw, ah) != (rw, rh);
    let rate = afps != rfps;
    let limit = match (size, rate) {
        (true, true) => {
            format!("{SOFTWARE_MAX_LONG_SIDE}x{SOFTWARE_MAX_SHORT_SIDE} at {SOFTWARE_MAX_FPS} fps")
        }
        (true, false) => format!("{SOFTWARE_MAX_LONG_SIDE}x{SOFTWARE_MAX_SHORT_SIDE}"),
        _ => format!("{SOFTWARE_MAX_FPS} fps"),
    };
    format!(
        "software encoding is limited to {limit}: recording {aw}x{ah} at {afps} fps instead of {rw}x{rh} at {rfps} fps (allow_heavy_software_encode overrides this)"
    )
}

/// Where a captured image of `native` size lands inside the output frame.
pub fn content_rect(native_w: u32, native_h: u32, out_w: u32, out_h: u32) -> PixelRect {
    let r = fit_rect(native_w, native_h, out_w, out_h);
    PixelRect {
        left: r.left as i32,
        top: r.top as i32,
        width: r.width,
        height: r.height,
    }
}

/// Display rotation: how far the stored desktop surface must be turned
/// clockwise to appear upright. Windows.Graphics.Capture delivers upright
/// images; DXGI Desktop Duplication delivers the unrotated surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rotation {
    #[default]
    None,
    Cw90,
    Cw180,
    Cw270,
}

impl Rotation {
    /// From a `DXGI_MODE_ROTATION` value (1 identity, 2 = 90, 3 = 180, 4 = 270).
    pub fn from_dxgi(v: i32) -> Self {
        match v {
            2 => Self::Cw90,
            3 => Self::Cw180,
            4 => Self::Cw270,
            _ => Self::None,
        }
    }

    pub fn degrees(self) -> u32 {
        match self {
            Self::None => 0,
            Self::Cw90 => 90,
            Self::Cw180 => 180,
            Self::Cw270 => 270,
        }
    }

    pub fn swaps_axes(self) -> bool {
        matches!(self, Self::Cw90 | Self::Cw270)
    }

    /// Size of the upright image made from a `w` x `h` surface.
    pub fn upright_size(self, w: u32, h: u32) -> (u32, u32) {
        if self.swaps_axes() {
            (h, w)
        } else {
            (w, h)
        }
    }

    /// The surface pixel shown at upright pixel `(x, y)`, for a surface of
    /// `surf_w` x `surf_h`. The caller keeps `(x, y)` inside the upright
    /// image.
    pub fn to_surface(self, x: u32, y: u32, surf_w: u32, surf_h: u32) -> (u32, u32) {
        match self {
            Self::None => (x, y),
            Self::Cw90 => (y, surf_h - 1 - x),
            Self::Cw180 => (surf_w - 1 - x, surf_h - 1 - y),
            Self::Cw270 => (surf_w - 1 - y, x),
        }
    }
}

/// Turn a BGRA surface upright. Returns a tightly packed image and its size.
pub fn rotate_bgra(
    src: &[u8],
    surf_w: u32,
    surf_h: u32,
    pitch: usize,
    rotation: Rotation,
) -> (Vec<u8>, u32, u32) {
    let (w, h) = rotation.upright_size(surf_w, surf_h);
    let mut out = vec![0u8; w as usize * h as usize * 4];
    for y in 0..h {
        for x in 0..w {
            let (sx, sy) = rotation.to_surface(x, y, surf_w, surf_h);
            let s = sy as usize * pitch + sx as usize * 4;
            let d = (y as usize * w as usize + x as usize) * 4;
            out[d..d + 4].copy_from_slice(&src[s..s + 4]);
        }
    }
    (out, w, h)
}

/// How the monitor to record is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorPick<'a> {
    /// The monitor with this stable id. At session start the GDI device
    /// name is accepted as well.
    Id(&'a str),
    Primary,
    Index(usize),
}

/// Index into `monitors` of the monitor `pick` names. An id that is not
/// attached is an error, never a silent switch to some other screen.
pub fn pick_monitor(monitors: &[MonitorDesc], pick: MonitorPick<'_>) -> Result<usize, String> {
    if monitors.is_empty() {
        return Err("no monitor is attached to the desktop".into());
    }
    let n = monitors.len();
    match pick {
        MonitorPick::Id(id) => monitors
            .iter()
            .position(|m| m.id.eq_ignore_ascii_case(id))
            .or_else(|| {
                monitors
                    .iter()
                    .position(|m| m.name.eq_ignore_ascii_case(id))
            })
            .ok_or_else(|| {
                format!(
                    "monitor {id:?} is not attached ({n} attached: {})",
                    monitors
                        .iter()
                        .map(|m| m.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }),
        MonitorPick::Primary => Ok(monitors.iter().position(|m| m.primary).unwrap_or(0)),
        MonitorPick::Index(i) if i < n => Ok(i),
        MonitorPick::Index(i) => Err(format!(
            "monitor index {i} does not exist ({n} monitors attached)"
        )),
    }
}

/// Re-select the recorded monitor after the capture stack is rebuilt: by
/// stable id only.
pub fn reselect_monitor(monitors: &[MonitorDesc], id: &str) -> Option<usize> {
    monitors.iter().position(|m| m.id.eq_ignore_ascii_case(id))
}

/// What a new monitor list means for a session recording `captured_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopologyChange {
    Unchanged,
    /// Monitors were added, removed, moved or resized; the recorded one is
    /// still there (possibly with a new rectangle).
    Changed {
        captured: MonitorDesc,
    },
    /// The recorded monitor is no longer attached.
    CapturedLost,
}

pub fn topology_change(
    prev: &[MonitorDesc],
    now: &[MonitorDesc],
    captured_id: &str,
) -> TopologyChange {
    let Some(i) = reselect_monitor(now, captured_id) else {
        return TopologyChange::CapturedLost;
    };
    let key = |list: &[MonitorDesc]| {
        let mut v: Vec<MonitorDesc> = list.to_vec();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        v
    };
    if key(prev) == key(now) {
        TopologyChange::Unchanged
    } else {
        TopologyChange::Changed {
            captured: now[i].clone(),
        }
    }
}

/// The stable id of the monitor called `name` (GDI device name), if listed.
pub fn monitor_id_for_name<'a>(topology: &'a [MonitorDesc], name: &str) -> Option<&'a str> {
    topology
        .iter()
        .find(|m| m.name.eq_ignore_ascii_case(name))
        .map(|m| m.id.as_str())
}

/// Local time minus UTC in minutes, from the fields of a Windows
/// `TIME_ZONE_INFORMATION` (`UTC = local + bias`) and the id
/// `GetTimeZoneInformation` returned (1 standard, 2 daylight, 0 no DST).
pub fn utc_offset_minutes(bias: i32, standard_bias: i32, daylight_bias: i32, zone_id: u32) -> i32 {
    let extra = match zone_id {
        1 => standard_bias,
        2 => daylight_bias,
        _ => 0,
    };
    -(bias + extra)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(id: &str, name: &str, left: i32, primary: bool) -> MonitorDesc {
        MonitorDesc {
            id: id.into(),
            name: name.into(),
            rect: PixelRect {
                left,
                top: 0,
                width: 1920,
                height: 1080,
            },
            primary,
        }
    }

    fn aspect_close(w: u32, h: u32, w0: u32, h0: u32) -> bool {
        // Within one output row/column of the exact aspect.
        (w as i64 * h0 as i64 - h as i64 * w0 as i64).abs() <= 2 * w0.max(h0) as i64
    }

    #[test]
    fn output_clamp_for_large_monitors() {
        // Inside the limits: untouched (rounded to even).
        assert_eq!(clamp_output_size(1920, 1080, 60), (1920, 1080));
        assert_eq!(clamp_output_size(1921, 1081, 60), (1920, 1080));
        assert_eq!(clamp_output_size(3840, 2160, 60), (3840, 2160));
        assert_eq!(clamp_output_size(1024, 768, 30), (1024, 768));
        // Super ultrawide: width limit.
        assert_eq!(clamp_output_size(5120, 1440, 60), (4096, 1152));
        // 5K: both limits at 30 fps.
        assert_eq!(clamp_output_size(5120, 2880, 30), (4096, 2304));
        // 5K at 60 fps also exceeds the level 5.2 macroblock rate.
        let (w, h) = clamp_output_size(5120, 2880, 60);
        assert!(w < 4096 && h < 2304, "{w}x{h}");
        assert!(w > 3900, "{w}x{h}");
        assert!(macroblocks(w, h) * 60 <= MAX_MACROBLOCKS_PER_SEC);
        assert!(aspect_close(w, h, 5120, 2880), "{w}x{h}");
        // Portrait 4K: height limit.
        assert_eq!(clamp_output_size(2160, 3840, 60), (1296, 2304));
        for (w0, h0, fps) in [
            (5120, 1440, 60),
            (5120, 2880, 60),
            (2160, 3840, 60),
            (7680, 4320, 120),
            (3840, 2160, 240),
            (10240, 1, 30),
        ] {
            let (w, h) = clamp_output_size(w0, h0, fps);
            assert!(w % 2 == 0 && h % 2 == 0 && w >= 2 && h >= 2, "{w}x{h}");
            assert!(w <= MAX_OUTPUT_WIDTH && h <= MAX_OUTPUT_HEIGHT, "{w}x{h}");
            assert!(
                macroblocks(w, h) * fps as u64 <= MAX_MACROBLOCKS_PER_SEC || w == 2,
                "{w}x{h}@{fps}"
            );
            if h0 > 16 {
                assert!(aspect_close(w, h, w0, h0), "{w0}x{h0} -> {w}x{h}");
            }
        }
    }

    #[test]
    fn software_limits() {
        assert_eq!(software_limit(1024, 768, 30), None);
        assert_eq!(software_limit(1920, 1080, 30), None);
        assert_eq!(software_limit(1080, 1920, 24), None);
        assert_eq!(software_limit(1920, 1080, 60), Some((1920, 1080, 30)));
        // The notice names what was limited, nothing else.
        let n = software_limit_notice((1920, 1080, 60), (1920, 1080, 30));
        assert!(n.starts_with("software encoding is limited to 30 fps: recording 1920x1080 at 30 fps instead of 1920x1080 at 60 fps"), "{n}");
        let n = software_limit_notice((2560, 1440, 30), (1920, 1080, 30));
        assert!(
            n.starts_with("software encoding is limited to 1920x1080: recording"),
            "{n}"
        );
        let n = software_limit_notice((3840, 2160, 60), (1920, 1080, 30));
        assert!(
            n.starts_with("software encoding is limited to 1920x1080 at 30 fps: recording"),
            "{n}"
        );
        // An explicit 4K output size keeps its size; only the rate drops.
        let n = software_limit_notice((3840, 2160, 60), (3840, 2160, 30));
        assert!(
            n.starts_with("software encoding is limited to 30 fps: recording 3840x2160 at 30 fps"),
            "{n}"
        );
        assert_eq!(software_limit(3840, 2160, 60), Some((1920, 1080, 30)));
        assert_eq!(software_limit(2560, 1440, 30), Some((1920, 1080, 30)));
        assert_eq!(software_limit(1920, 1200, 30), Some((1728, 1080, 30)));
        assert_eq!(software_limit(2160, 3840, 30), Some((1080, 1920, 30)));
        let (w, h, _) = software_limit(3440, 1440, 60).unwrap();
        assert_eq!(w, 1920);
        assert!(h <= 1080 && h % 2 == 0);
    }

    #[test]
    fn rotation_maps_points_like_dxgi() {
        // A 4x2 surface (landscape panel) mounted so the desktop is 2x4.
        let (sw, sh) = (4, 2);
        assert_eq!(Rotation::Cw90.upright_size(sw, sh), (2, 4));
        // Rotating clockwise by 90 puts the surface's bottom-left pixel at
        // the upright top-left, and its top-left at the upright top-right.
        assert_eq!(Rotation::Cw90.to_surface(0, 0, sw, sh), (0, 1));
        assert_eq!(Rotation::Cw90.to_surface(1, 0, sw, sh), (0, 0));
        assert_eq!(Rotation::Cw90.to_surface(1, 3, sw, sh), (3, 0));
        assert_eq!(Rotation::Cw180.to_surface(0, 0, sw, sh), (3, 1));
        assert_eq!(Rotation::Cw270.to_surface(0, 0, sw, sh), (3, 0));
        assert_eq!(Rotation::Cw270.to_surface(1, 3, sw, sh), (0, 1));
        assert_eq!(Rotation::None.to_surface(2, 1, sw, sh), (2, 1));
        assert_eq!(Rotation::from_dxgi(1), Rotation::None);
        assert_eq!(Rotation::from_dxgi(2).degrees(), 90);
        assert_eq!(Rotation::from_dxgi(3).degrees(), 180);
        assert_eq!(Rotation::from_dxgi(4).degrees(), 270);
        assert_eq!(Rotation::from_dxgi(0), Rotation::None);
        // Every rotation is a bijection between upright and surface pixels.
        for rot in [
            Rotation::None,
            Rotation::Cw90,
            Rotation::Cw180,
            Rotation::Cw270,
        ] {
            let (w, h) = rot.upright_size(sw, sh);
            let mut seen = std::collections::HashSet::new();
            for y in 0..h {
                for x in 0..w {
                    let (sx, sy) = rot.to_surface(x, y, sw, sh);
                    assert!(sx < sw && sy < sh);
                    assert!(seen.insert((sx, sy)));
                }
            }
            assert_eq!(seen.len(), 8);
        }
    }

    #[test]
    fn rotates_pixels_with_pitch() {
        // 2x1 surface, pitch 12 (padding after the two pixels).
        let src = [1, 1, 1, 1, 2, 2, 2, 2, 9, 9, 9, 9];
        let (out, w, h) = rotate_bgra(&src, 2, 1, 12, Rotation::Cw90);
        assert_eq!((w, h), (1, 2));
        assert_eq!(out, [1, 1, 1, 1, 2, 2, 2, 2]);
        let (out, w, h) = rotate_bgra(&src, 2, 1, 12, Rotation::Cw180);
        assert_eq!((w, h), (2, 1));
        assert_eq!(out, [2, 2, 2, 2, 1, 1, 1, 1]);
        let (out, _, _) = rotate_bgra(&src, 2, 1, 12, Rotation::Cw270);
        assert_eq!(out, [2, 2, 2, 2, 1, 1, 1, 1]);
        let (out, _, _) = rotate_bgra(&src, 2, 1, 12, Rotation::None);
        assert_eq!(out, [1, 1, 1, 1, 2, 2, 2, 2]);
    }

    #[test]
    fn monitor_is_picked_by_stable_id_not_position() {
        let a = mon("ID-A", r"\\.\DISPLAY1", 0, true);
        let b = mon("ID-B", r"\\.\DISPLAY2", 1920, false);
        let list = vec![a.clone(), b.clone()];
        assert_eq!(pick_monitor(&list, MonitorPick::Primary), Ok(0));
        assert_eq!(pick_monitor(&list, MonitorPick::Index(1)), Ok(1));
        assert!(pick_monitor(&list, MonitorPick::Index(2)).is_err());
        assert_eq!(pick_monitor(&list, MonitorPick::Id("id-b")), Ok(1));
        // The GDI name works as an id at session start.
        assert_eq!(pick_monitor(&list, MonitorPick::Id(r"\\.\DISPLAY2")), Ok(1));
        let err = pick_monitor(&list, MonitorPick::Id("ID-C")).unwrap_err();
        assert!(
            err.contains("not attached") && err.contains("ID-A"),
            "{err}"
        );
        assert!(pick_monitor(&[], MonitorPick::Primary).is_err());
        // No monitor flagged primary: the first one.
        assert_eq!(
            pick_monitor(std::slice::from_ref(&b), MonitorPick::Primary),
            Ok(0)
        );

        // After a topology change the enumeration order flipped: the same
        // screen is found by id, wherever it now sits.
        let flipped = vec![b.clone(), a.clone()];
        assert_eq!(reselect_monitor(&flipped, "ID-A"), Some(1));
        // The recorded monitor was unplugged: never fall back to another
        // screen, and never match by the reusable GDI name.
        let only_b = vec![mon("ID-B", r"\\.\DISPLAY1", 0, true)];
        assert_eq!(reselect_monitor(&only_b, "ID-A"), None);
        assert_eq!(reselect_monitor(&only_b, r"\\.\DISPLAY1"), None);
    }

    #[test]
    fn topology_changes_are_classified() {
        let a = mon("ID-A", "D1", 0, true);
        let b = mon("ID-B", "D2", 1920, false);
        let prev = vec![a.clone(), b.clone()];
        assert_eq!(
            topology_change(&prev, &prev, "ID-A"),
            TopologyChange::Unchanged
        );
        // Order alone is not a change.
        assert_eq!(
            topology_change(&prev, &[b.clone(), a.clone()], "ID-A"),
            TopologyChange::Unchanged
        );
        // The other monitor was removed: changed, recorded one intact.
        assert_eq!(
            topology_change(&prev, std::slice::from_ref(&a), "ID-A"),
            TopologyChange::Changed {
                captured: a.clone()
            }
        );
        // The recorded monitor moved in the virtual desktop.
        let moved = mon("ID-B", "D2", -1920, false);
        assert_eq!(
            topology_change(&prev, &[a.clone(), moved.clone()], "ID-B"),
            TopologyChange::Changed { captured: moved }
        );
        assert_eq!(
            topology_change(&prev, std::slice::from_ref(&a), "ID-B"),
            TopologyChange::CapturedLost
        );
        assert_eq!(
            topology_change(&prev, &[], "ID-A"),
            TopologyChange::CapturedLost
        );
        assert_eq!(monitor_id_for_name(&prev, "d2"), Some("ID-B"));
        assert_eq!(monitor_id_for_name(&prev, "D3"), None);
    }

    #[test]
    fn content_rect_and_utc_offset() {
        assert_eq!(
            content_rect(1024, 768, 1024, 768),
            PixelRect {
                left: 0,
                top: 0,
                width: 1024,
                height: 768
            }
        );
        let r = content_rect(1024, 768, 1920, 1080);
        assert_eq!((r.left, r.top, r.width, r.height), (240, 0, 1440, 1080));
        // UTC+1 with DST active (Bias -60, DaylightBias -60): +120.
        assert_eq!(utc_offset_minutes(-60, 0, -60, 2), 120);
        assert_eq!(utc_offset_minutes(-60, 0, -60, 1), 60);
        // US Pacific standard time: Bias 480.
        assert_eq!(utc_offset_minutes(480, 0, -60, 1), -480);
        // India, no DST, unknown id.
        assert_eq!(utc_offset_minutes(-330, 0, 0, 0), 330);
    }

    #[test]
    fn even_sizes() {
        assert_eq!(default_output_size(1921, 1081), (1920, 1080));
        assert_eq!(default_output_size(1366, 768), (1366, 768));
    }

    #[test]
    fn fit_same_aspect_fills() {
        let r = fit_rect(3840, 2160, 1920, 1080);
        assert_eq!(
            r,
            Rect {
                left: 0,
                top: 0,
                width: 1920,
                height: 1080
            }
        );
    }

    #[test]
    fn fit_letterbox_and_pillarbox() {
        // 4:3 content into 16:9 output: pillarbox.
        let r = fit_rect(1024, 768, 1920, 1080);
        assert_eq!((r.width, r.height), (1440, 1080));
        assert_eq!(r.left, 240);
        assert_eq!(r.top, 0);
        // Portrait monitor (rotated) into landscape output.
        let r = fit_rect(1080, 1920, 1920, 1080);
        assert_eq!(r.height, 1080);
        assert_eq!(r.width, 606);
        assert_eq!(r.left % 2, 0);
        assert!(r.right() <= 1920);
        // Ultra-wide into 16:9: letterbox.
        let r = fit_rect(3440, 1440, 1920, 1080);
        assert_eq!(r.width, 1920);
        assert!(r.height < 1080 && r.top > 0 && r.bottom() <= 1080);
    }

    #[test]
    fn fit_degenerate() {
        let r = fit_rect(0, 0, 640, 480);
        assert_eq!(
            r,
            Rect {
                left: 0,
                top: 0,
                width: 640,
                height: 480
            }
        );
    }

    #[test]
    fn bitrate_defaults() {
        assert_eq!(default_bitrate(1920, 1080, 60), 8_709_120);
        assert_eq!(default_bitrate(320, 240, 5), 1_000_000);
        assert_eq!(default_bitrate(7680, 4320, 120), 50_000_000);
    }
}
