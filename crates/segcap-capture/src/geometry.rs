//! Output geometry helpers.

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

#[cfg(test)]
mod tests {
    use super::*;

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
