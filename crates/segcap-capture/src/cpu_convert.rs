//! CPU fallback for BGRA -> NV12 (BT.709, limited range) with scaling.
//!
//! The normal path uses the D3D11 video processor on the GPU. Some adapters
//! (notably the WARP "Microsoft Basic Render Driver" on GPU-less VMs such as
//! CI runners) may not expose `ID3D11VideoDevice`; there the frame is read
//! back to system memory and converted here, feeding the software encoder.

use crate::geometry::{fit_rect, Rect};

/// Limited-range black.
const Y_BLACK: u8 = 16;
const UV_NEUTRAL: u8 = 128;

#[inline]
fn luma(r: i32, g: i32, b: i32) -> u8 {
    // BT.709 limited: Y = 16 + 219 * (0.2126 R + 0.7152 G + 0.0722 B) / 255, 8.8 fixed point.
    (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16) as u8
}

#[inline]
fn chroma(r: i32, g: i32, b: i32) -> (u8, u8) {
    // Coefficient rows sum to zero so grey maps exactly to 128.
    let u = ((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128;
    let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
    (u.clamp(16, 240) as u8, v.clamp(16, 240) as u8)
}

/// Size in bytes of a tightly packed NV12 frame.
pub fn nv12_len(width: u32, height: u32) -> usize {
    width as usize * height as usize * 3 / 2
}

/// A tightly packed NV12 frame of video black (limited range: luma 16,
/// chroma 128), which is what a black screen converts to.
pub fn black_nv12(width: u32, height: u32) -> Vec<u8> {
    let luma = width as usize * height as usize;
    let mut out = vec![128u8; nv12_len(width, height)];
    out[..luma].fill(16);
    out
}

/// Convert a BGRA image (`src_pitch` bytes per row) into a tightly packed
/// NV12 buffer of `dst_w` x `dst_h` (both even). The source is scaled with
/// nearest-neighbour sampling into the aspect-preserving fit rectangle and
/// the borders are filled with black.
pub fn bgra_to_nv12(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_pitch: usize,
    dst_w: u32,
    dst_h: u32,
    dst: &mut [u8],
) {
    assert!(
        dst_w.is_multiple_of(2) && dst_h.is_multiple_of(2),
        "NV12 needs even dimensions"
    );
    assert!(dst.len() >= nv12_len(dst_w, dst_h), "NV12 buffer too small");
    assert!(
        src_h == 0 || src.len() >= src_pitch * (src_h as usize - 1) + src_w as usize * 4,
        "BGRA buffer too small"
    );
    let (dw, dh) = (dst_w as usize, dst_h as usize);
    let (y_plane, uv_plane) = dst.split_at_mut(dw * dh);
    let r = fit_rect(src_w, src_h, dst_w, dst_h);
    let full = r
        == Rect {
            left: 0,
            top: 0,
            width: dst_w,
            height: dst_h,
        };
    if !full {
        y_plane[..dw * dh].fill(Y_BLACK);
        uv_plane[..dw * dh / 2].fill(UV_NEUTRAL);
    }
    if src_w == 0 || src_h == 0 {
        return;
    }
    // Source column for each destination column inside the fit rect.
    let xmap: Vec<usize> = (0..r.width as usize)
        .map(|x| (x * src_w as usize / r.width as usize) * 4)
        .collect();
    let px = |sx4: usize, sy: usize| -> (i32, i32, i32) {
        let o = sy * src_pitch + sx4;
        (src[o + 2] as i32, src[o + 1] as i32, src[o] as i32)
    };
    let (rl, rt) = (r.left as usize, r.top as usize);
    // Process 2x2 blocks: four lumas and one averaged chroma pair.
    for by in (0..r.height as usize).step_by(2) {
        let sy0 = by * src_h as usize / r.height as usize;
        let sy1 = ((by + 1) * src_h as usize / r.height as usize).min(src_h as usize - 1);
        let yrow0 = (rt + by) * dw + rl;
        let yrow1 = yrow0 + dw;
        let uvrow = ((rt + by) / 2) * dw + rl;
        for bx in (0..r.width as usize).step_by(2) {
            let (sx0, sx1) = (xmap[bx], xmap[(bx + 1).min(xmap.len() - 1)]);
            let p00 = px(sx0, sy0);
            let p01 = px(sx1, sy0);
            let p10 = px(sx0, sy1);
            let p11 = px(sx1, sy1);
            y_plane[yrow0 + bx] = luma(p00.0, p00.1, p00.2);
            y_plane[yrow0 + bx + 1] = luma(p01.0, p01.1, p01.2);
            y_plane[yrow1 + bx] = luma(p10.0, p10.1, p10.2);
            y_plane[yrow1 + bx + 1] = luma(p11.0, p11.1, p11.2);
            let ar = (p00.0 + p01.0 + p10.0 + p11.0 + 2) >> 2;
            let ag = (p00.1 + p01.1 + p10.1 + p11.1 + 2) >> 2;
            let ab = (p00.2 + p01.2 + p10.2 + p11.2 + 2) >> 2;
            let (u, v) = chroma(ar, ag, ab);
            uv_plane[uvrow + bx] = u;
            uv_plane[uvrow + bx + 1] = v;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, bgra: [u8; 4]) -> Vec<u8> {
        bgra.repeat((w * h) as usize)
    }

    #[test]
    fn reference_colours() {
        assert_eq!(luma(0, 0, 0), 16);
        assert_eq!(luma(255, 255, 255), 235);
        assert_eq!(chroma(255, 255, 255), (128, 128));
        assert_eq!(chroma(0, 0, 0), (128, 128));
        // BT.709 limited red is about (63, 102, 240).
        let y = luma(255, 0, 0);
        let (u, v) = chroma(255, 0, 0);
        assert!((62..=64).contains(&y), "{y}");
        assert!((101..=103).contains(&u), "{u}");
        assert!((239..=240).contains(&v), "{v}");
    }

    #[test]
    fn black_is_what_a_black_screen_converts_to() {
        let (w, h) = (8, 6);
        let mut converted = vec![0u8; nv12_len(w, h)];
        let src = solid(w, h, [0, 0, 0, 255]);
        bgra_to_nv12(&src, w, h, w as usize * 4, w, h, &mut converted);
        assert_eq!(black_nv12(w, h), converted);
        assert_eq!(black_nv12(w, h).len(), nv12_len(w, h));
    }

    #[test]
    fn same_size_white_frame() {
        let src = solid(4, 2, [255, 255, 255, 255]);
        let mut dst = vec![0u8; nv12_len(4, 2)];
        bgra_to_nv12(&src, 4, 2, 16, 4, 2, &mut dst);
        assert_eq!(&dst[..8], &[235; 8]);
        assert_eq!(&dst[8..], &[128; 4]);
    }

    #[test]
    fn honours_row_pitch() {
        // 2x2 image with 4 bytes of padding per row; padding is red and must be ignored.
        let mut src = Vec::new();
        for _ in 0..2 {
            src.extend_from_slice(&[255, 255, 255, 255, 255, 255, 255, 255]);
            src.extend_from_slice(&[0, 0, 255, 255]);
        }
        let mut dst = vec![0u8; nv12_len(2, 2)];
        bgra_to_nv12(&src, 2, 2, 12, 2, 2, &mut dst);
        assert_eq!(dst, vec![235, 235, 235, 235, 128, 128]);
    }

    #[test]
    fn letterboxes_and_downscales() {
        // 8x2 white into 4x4: fit rect is 4x(1 -> 2 after even rounding... clamp) centred.
        let src = solid(8, 2, [255, 255, 255, 255]);
        let mut dst = vec![0u8; nv12_len(4, 4)];
        bgra_to_nv12(&src, 8, 2, 32, 4, 4, &mut dst);
        let r = fit_rect(8, 2, 4, 4);
        let y = &dst[..16];
        for row in 0..4 {
            for col in 0..4 {
                let inside = (row as u32) >= r.top && (row as u32) < r.bottom();
                let expect = if inside { 235 } else { 16 };
                assert_eq!(y[row * 4 + col], expect, "row {row} col {col}");
            }
        }
        assert!(dst[16..].iter().all(|&c| c == 128));
    }
}
