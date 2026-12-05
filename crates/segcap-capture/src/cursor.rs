//! Mouse cursor compositing for the DXGI Desktop Duplication path.
//!
//! Duplication delivers the desktop without the cursor and reports the
//! pointer shape separately, in one of three formats. They are decoded here
//! into one per-pixel representation ([`Px`]) that can be turned to match an
//! unrotated desktop surface and blended into a BGRA buffer. Everything in
//! this module is plain arithmetic on byte buffers.

use crate::geometry::Rotation;

/// Pointer shape formats (`DXGI_OUTDUPL_POINTER_SHAPE_TYPE`).
pub const SHAPE_MONOCHROME: u32 = 1;
pub const SHAPE_COLOR: u32 = 2;
pub const SHAPE_MASKED_COLOR: u32 = 4;

/// Largest cursor accepted, per side. Real cursors are at most 256 pixels
/// (accessibility sizes); anything larger is a corrupt shape.
pub const MAX_CURSOR_SIDE: u32 = 512;

/// What one cursor pixel does to the screen pixel under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Px {
    /// Transparent.
    Skip,
    /// Opaque colour (B, G, R).
    Replace([u8; 3]),
    /// XOR with the screen (B, G, R); `[255; 3]` inverts it.
    Xor([u8; 3]),
    /// Straight-alpha colour (B, G, R, A).
    Alpha([u8; 4]),
}

/// A decoded cursor image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sprite {
    pub width: u32,
    pub height: u32,
    pub px: Vec<Px>,
}

/// A rectangle inside a surface: where a sprite touches it after clipping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clip {
    /// Top-left on the surface.
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// Top-left of the visible part inside the sprite.
    pub sprite_x: u32,
    pub sprite_y: u32,
}

impl Sprite {
    /// Decode a pointer shape as `IDXGIOutputDuplication::GetFramePointerShape`
    /// returns it. `height` is the reported height, which for monochrome
    /// shapes covers the AND mask and the XOR mask stacked. `None` for an
    /// unknown type, an implausible size or a buffer that is too short.
    pub fn decode(kind: u32, width: u32, height: u32, pitch: u32, data: &[u8]) -> Option<Self> {
        let (w, pitch) = (width as usize, pitch as usize);
        if width == 0 || height == 0 || width > MAX_CURSOR_SIDE || height > 2 * MAX_CURSOR_SIDE {
            return None;
        }
        match kind {
            SHAPE_MONOCHROME => {
                let h = (height / 2) as usize;
                if h == 0 || pitch < w.div_ceil(8) || data.len() < pitch * h * 2 {
                    return None;
                }
                let bit = |row: usize, x: usize| data[row * pitch + x / 8] & (0x80 >> (x % 8)) != 0;
                let mut px = Vec::with_capacity(w * h);
                for y in 0..h {
                    for x in 0..w {
                        px.push(match (bit(y, x), bit(h + y, x)) {
                            (true, false) => Px::Skip,
                            (true, true) => Px::Xor([255; 3]),
                            (false, false) => Px::Replace([0; 3]),
                            (false, true) => Px::Replace([255; 3]),
                        });
                    }
                }
                Some(Self {
                    width,
                    height: h as u32,
                    px,
                })
            }
            SHAPE_COLOR | SHAPE_MASKED_COLOR => {
                let h = height as usize;
                if height > MAX_CURSOR_SIDE || pitch < w * 4 || data.len() < pitch * (h - 1) + w * 4
                {
                    return None;
                }
                let mut px = Vec::with_capacity(w * h);
                for y in 0..h {
                    for x in 0..w {
                        let o = y * pitch + x * 4;
                        let (b, g, r, a) = (data[o], data[o + 1], data[o + 2], data[o + 3]);
                        px.push(if kind == SHAPE_COLOR {
                            match a {
                                0 => Px::Skip,
                                255 => Px::Replace([b, g, r]),
                                _ => Px::Alpha([b, g, r, a]),
                            }
                        } else if a == 0 {
                            // Masked colour: mask 0 replaces the screen
                            // pixel, any other mask value XORs with it.
                            Px::Replace([b, g, r])
                        } else if (b, g, r) == (0, 0, 0) {
                            Px::Skip
                        } else {
                            Px::Xor([b, g, r])
                        });
                    }
                }
                Some(Self { width, height, px })
            }
            _ => None,
        }
    }

    /// The sprite as it must be drawn on an unrotated surface so that it
    /// appears upright once the surface is turned by `rotation`.
    pub fn for_surface(&self, rotation: Rotation) -> Self {
        if rotation == Rotation::None {
            return self.clone();
        }
        // The surface form of an upright `w` x `h` image.
        let (sw, sh) = rotation.upright_size(self.width, self.height);
        let mut px = vec![Px::Skip; self.px.len()];
        for y in 0..self.height {
            for x in 0..self.width {
                let (sx, sy) = rotation.to_surface(x, y, sw, sh);
                px[(sy * sw + sx) as usize] = self.px[(y * self.width + x) as usize];
            }
        }
        Self {
            width: sw,
            height: sh,
            px,
        }
    }

    /// Blend the part of the sprite selected by `clip` over a BGRA buffer
    /// that holds exactly the clip rectangle (`clip.width` x `clip.height`
    /// pixels, `pitch` bytes per row). Alpha bytes of the buffer are kept.
    pub fn blend_clip(&self, clip: &Clip, dst: &mut [u8], pitch: usize) {
        for row in 0..clip.height {
            for col in 0..clip.width {
                let p =
                    self.px[((clip.sprite_y + row) * self.width + clip.sprite_x + col) as usize];
                let o = row as usize * pitch + col as usize * 4;
                let d = &mut dst[o..o + 3];
                match p {
                    Px::Skip => {}
                    Px::Replace(c) => d.copy_from_slice(&c),
                    Px::Xor(c) => {
                        for k in 0..3 {
                            d[k] ^= c[k];
                        }
                    }
                    Px::Alpha([b, g, r, a]) => {
                        let a = a as u32;
                        for (k, c) in [b, g, r].into_iter().enumerate() {
                            d[k] = ((c as u32 * a + d[k] as u32 * (255 - a) + 127) / 255) as u8;
                        }
                    }
                }
            }
        }
    }
}

/// Where a sprite of `sprite_w` x `sprite_h` placed with its top-left at
/// `(x, y)` overlaps a `surf_w` x `surf_h` surface. `None` when it lies
/// completely outside.
pub fn clip_to_surface(
    x: i32,
    y: i32,
    sprite_w: u32,
    sprite_h: u32,
    surf_w: u32,
    surf_h: u32,
) -> Option<Clip> {
    let (x, y) = (x as i64, y as i64);
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + sprite_w as i64).min(surf_w as i64);
    let y1 = (y + sprite_h as i64).min(surf_h as i64);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(Clip {
        x: x0 as u32,
        y: y0 as u32,
        width: (x1 - x0) as u32,
        height: (y1 - y0) as u32,
        sprite_x: (x0 - x) as u32,
        sprite_y: (y0 - y) as u32,
    })
}

/// Top-left, on the unrotated surface, of an upright `w` x `h` sprite whose
/// upright top-left is at `(x, y)` on a desktop made by turning a
/// `surf_w` x `surf_h` surface by `rotation`. The matching pixels come from
/// [`Sprite::for_surface`].
pub fn surface_position(
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    surf_w: u32,
    surf_h: u32,
    rotation: Rotation,
) -> (i32, i32) {
    let (w, h, sw, sh) = (w as i32, h as i32, surf_w as i32, surf_h as i32);
    match rotation {
        Rotation::None => (x, y),
        // Upright (x, y) shows surface (y, surf_h - 1 - x): the sprite's
        // right edge has the smallest surface row.
        Rotation::Cw90 => (y, sh - x - w),
        Rotation::Cw180 => (sw - x - w, sh - y - h),
        Rotation::Cw270 => (sw - y - h, x),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: [u8; 3] = [0, 0, 255];

    fn surface(w: usize, h: usize, bgra: [u8; 4]) -> Vec<u8> {
        bgra.iter().copied().cycle().take(w * h * 4).collect()
    }

    fn px_at(buf: &[u8], pitch: usize, x: usize, y: usize) -> [u8; 4] {
        let o = y * pitch + x * 4;
        [buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]
    }

    fn draw(sprite: &Sprite, x: i32, y: i32, buf: &mut [u8], w: u32, h: u32) {
        let Some(clip) = clip_to_surface(x, y, sprite.width, sprite.height, w, h) else {
            return;
        };
        // Blend through a region copy, like the capture path does.
        let pitch = clip.width as usize * 4;
        let mut region = vec![0u8; pitch * clip.height as usize];
        for r in 0..clip.height as usize {
            let s = ((clip.y as usize + r) * w as usize + clip.x as usize) * 4;
            region[r * pitch..(r + 1) * pitch].copy_from_slice(&buf[s..s + pitch]);
        }
        sprite.blend_clip(&clip, &mut region, pitch);
        for r in 0..clip.height as usize {
            let s = ((clip.y as usize + r) * w as usize + clip.x as usize) * 4;
            buf[s..s + pitch].copy_from_slice(&region[r * pitch..(r + 1) * pitch]);
        }
    }

    #[test]
    fn monochrome_shape_has_four_pixel_kinds() {
        // 8x2 cursor, pitch 2 (one padding byte). AND rows then XOR rows.
        // Row 0: AND 1111_0000, XOR 1100_1100
        //   -> x0..1 invert, x2..3 transparent, x4..5 white, x6..7 black.
        let data = [
            0b1111_0000,
            0xAA, // AND row 0
            0b1111_1111,
            0xAA, // AND row 1: all transparent or invert
            0b1100_1100,
            0xAA, // XOR row 0
            0b0000_0000,
            0xAA, // XOR row 1: all transparent
        ];
        let s = Sprite::decode(SHAPE_MONOCHROME, 8, 4, 2, &data).unwrap();
        assert_eq!((s.width, s.height), (8, 2));
        assert_eq!(s.px[0], Px::Xor([255; 3]));
        assert_eq!(s.px[2], Px::Skip);
        assert_eq!(s.px[4], Px::Replace([255; 3]));
        assert_eq!(s.px[6], Px::Replace([0; 3]));
        assert!(s.px[8..16].iter().all(|p| *p == Px::Skip));

        let mut buf = surface(8, 2, [10, 20, 30, 255]);
        draw(&s, 0, 0, &mut buf, 8, 2);
        assert_eq!(px_at(&buf, 32, 0, 0), [245, 235, 225, 255]);
        assert_eq!(px_at(&buf, 32, 2, 0), [10, 20, 30, 255]);
        assert_eq!(px_at(&buf, 32, 4, 0), [255, 255, 255, 255]);
        assert_eq!(px_at(&buf, 32, 6, 0), [0, 0, 0, 255]);
        assert_eq!(px_at(&buf, 32, 5, 1), [10, 20, 30, 255]);
    }

    #[test]
    fn colour_shape_alpha_blends() {
        // 2x2, pitch 12: opaque red, half-transparent white, transparent,
        // opaque blue.
        let data = [
            0, 0, 255, 255, 255, 255, 255, 128, 7, 7, 7, 7, // row 0 + padding
            9, 9, 9, 0, 255, 0, 0, 255, // row 1 (no trailing padding)
        ];
        let s = Sprite::decode(SHAPE_COLOR, 2, 2, 12, &data).unwrap();
        assert_eq!(
            s.px,
            vec![
                Px::Replace(RED),
                Px::Alpha([255, 255, 255, 128]),
                Px::Skip,
                Px::Replace([255, 0, 0])
            ]
        );
        let mut buf = surface(4, 4, [0, 100, 200, 255]);
        draw(&s, 1, 1, &mut buf, 4, 4);
        assert_eq!(px_at(&buf, 16, 1, 1), [0, 0, 255, 255]);
        // 128/255 white over (0, 100, 200).
        assert_eq!(px_at(&buf, 16, 2, 1), [128, 178, 228, 255]);
        assert_eq!(px_at(&buf, 16, 1, 2), [0, 100, 200, 255]);
        assert_eq!(px_at(&buf, 16, 2, 2), [255, 0, 0, 255]);
        // Untouched outside the sprite.
        assert_eq!(px_at(&buf, 16, 0, 0), [0, 100, 200, 255]);
        assert_eq!(px_at(&buf, 16, 3, 3), [0, 100, 200, 255]);
    }

    #[test]
    fn masked_colour_shape_replaces_or_xors() {
        // mask 0: replace with the colour; mask 0xFF: XOR with the screen
        // (black XOR is transparent).
        let data = [
            0, 0, 255, 0, // replace with red
            255, 255, 255, 255, // invert
            0, 0, 0, 255, // transparent
            0, 255, 0, 255, // XOR green
        ];
        let s = Sprite::decode(SHAPE_MASKED_COLOR, 4, 1, 16, &data).unwrap();
        assert_eq!(
            s.px,
            vec![
                Px::Replace(RED),
                Px::Xor([255; 3]),
                Px::Skip,
                Px::Xor([0, 255, 0])
            ]
        );
        let mut buf = surface(4, 1, [1, 2, 3, 9]);
        draw(&s, 0, 0, &mut buf, 4, 1);
        assert_eq!(px_at(&buf, 16, 0, 0), [0, 0, 255, 9]);
        assert_eq!(px_at(&buf, 16, 1, 0), [254, 253, 252, 9]);
        assert_eq!(px_at(&buf, 16, 2, 0), [1, 2, 3, 9]);
        assert_eq!(px_at(&buf, 16, 3, 0), [1, 253, 3, 9]);
    }

    #[test]
    fn bad_shapes_are_rejected() {
        assert!(Sprite::decode(3, 2, 2, 8, &[0; 16]).is_none());
        assert!(Sprite::decode(SHAPE_COLOR, 0, 2, 8, &[0; 16]).is_none());
        assert!(Sprite::decode(SHAPE_COLOR, 2, 2, 8, &[0; 15]).is_none());
        assert!(Sprite::decode(SHAPE_COLOR, 2, 2, 4, &[0; 16]).is_none());
        assert!(Sprite::decode(SHAPE_COLOR, 4096, 4096, 16384, &[]).is_none());
        assert!(Sprite::decode(SHAPE_MONOCHROME, 8, 1, 1, &[0; 4]).is_none());
        assert!(Sprite::decode(SHAPE_MONOCHROME, 8, 4, 1, &[0; 3]).is_none());
        assert!(Sprite::decode(SHAPE_MONOCHROME, 9, 2, 1, &[0; 4]).is_none());
    }

    #[test]
    fn clipping_at_every_edge() {
        let c = clip_to_surface(-3, -1, 8, 8, 100, 50).unwrap();
        assert_eq!((c.x, c.y, c.width, c.height), (0, 0, 5, 7));
        assert_eq!((c.sprite_x, c.sprite_y), (3, 1));
        let c = clip_to_surface(96, 47, 8, 8, 100, 50).unwrap();
        assert_eq!((c.x, c.y, c.width, c.height), (96, 47, 4, 3));
        assert_eq!((c.sprite_x, c.sprite_y), (0, 0));
        assert!(clip_to_surface(100, 0, 8, 8, 100, 50).is_none());
        assert!(clip_to_surface(-8, 0, 8, 8, 100, 50).is_none());
        assert!(clip_to_surface(0, 50, 8, 8, 100, 50).is_none());
        assert!(clip_to_surface(i32::MIN, i32::MAX, 8, 8, 100, 50).is_none());

        // Drawing a sprite that hangs over the corner touches only the
        // overlapping pixels.
        let s = Sprite {
            width: 2,
            height: 2,
            px: vec![
                Px::Replace([1; 3]),
                Px::Replace([2; 3]),
                Px::Replace([3; 3]),
                Px::Replace([4; 3]),
            ],
        };
        let mut buf = surface(3, 3, [0, 0, 0, 255]);
        draw(&s, -1, -1, &mut buf, 3, 3);
        assert_eq!(px_at(&buf, 12, 0, 0), [4, 4, 4, 255]);
        assert_eq!(px_at(&buf, 12, 1, 0), [0, 0, 0, 255]);
        draw(&s, 2, 2, &mut buf, 3, 3);
        assert_eq!(px_at(&buf, 12, 2, 2), [1, 1, 1, 255]);
    }

    /// Compositing on the unrotated surface and then turning it upright must
    /// equal turning the surface upright first and compositing the upright
    /// cursor: that is what makes the cursor right on a rotated monitor.
    #[test]
    fn rotated_compositing_matches_upright_compositing() {
        use crate::geometry::rotate_bgra;
        // An asymmetric 3x2 sprite.
        let s = Sprite {
            width: 3,
            height: 2,
            px: vec![
                Px::Replace([10; 3]),
                Px::Replace([20; 3]),
                Px::Skip,
                Px::Replace([40; 3]),
                Px::Xor([255; 3]),
                Px::Replace([60; 3]),
            ],
        };
        let (surf_w, surf_h) = (7u32, 5u32);
        // A surface whose pixels are all different.
        let mut base = Vec::new();
        for i in 0..(surf_w * surf_h) {
            base.extend_from_slice(&[i as u8, (i * 3) as u8, (i * 7) as u8, 255]);
        }
        for rot in [
            Rotation::None,
            Rotation::Cw90,
            Rotation::Cw180,
            Rotation::Cw270,
        ] {
            let (up_w, up_h) = rot.upright_size(surf_w, surf_h);
            for (x, y) in [(0, 0), (1, 2), (-1, 1), (up_w as i32 - 2, up_h as i32 - 1)] {
                // Reference: rotate, then draw upright.
                let (mut want, _, _) = rotate_bgra(&base, surf_w, surf_h, surf_w as usize * 4, rot);
                draw(&s, x, y, &mut want, up_w, up_h);
                // Capture path: draw the turned sprite on the surface, then rotate.
                let mut surf = base.clone();
                let turned = s.for_surface(rot);
                let (sx, sy) = surface_position(x, y, s.width, s.height, surf_w, surf_h, rot);
                draw(&turned, sx, sy, &mut surf, surf_w, surf_h);
                let (got, _, _) = rotate_bgra(&surf, surf_w, surf_h, surf_w as usize * 4, rot);
                assert_eq!(got, want, "rotation {rot:?} at ({x}, {y})");
            }
        }
    }
}
