//! Per-page mipmapped `R8Unorm` glyph raster atlas (adapted from HEPR's
//! `textRasterAtlas.ts`).
//!
//! Each unique [`GlyphOutline`] on a page is rasterized once with exact
//! box-filtered analytic edge coverage into a padded tile aligned to 8 texels,
//! shelf-packed into a power-of-two atlas (at most [`ATLAS_MAX_SIZE`] per side),
//! and box-filtered down through [`MAX_MIP_LEVEL`] mip levels. Because every
//! tile's origin and outer dimensions are multiples of 8 texels, with its
//! inner glyph rectangle inset by 8 texels from `(x, y)` and at least 8
//! trailing transparent texels on the right and bottom, mip levels `0..=3`
//! have at least one full zero texel separating adjacent glyphs with no
//! cross-tile bleed.

use bytemuck::{Pod, Zeroable};
use glyphst_pdf::vector::GlyphOutline;

use crate::prepare::{Polylines, flatten};

/// Largest atlas side in texels.
pub const ATLAS_MAX_SIZE: u32 = 4096;
/// Highest mip level generated (4 levels total: `0..=3`, up to 8× reduction).
pub const MAX_MIP_LEVEL: u32 = 3;
/// Alignment and transparent border width in mip-0 texels (`1 << MAX_MIP_LEVEL`).
const PADDING_PX: u32 = 1 << MAX_MIP_LEVEL;
const TARGET_MAX_DIM_PX: u32 = 96;
const QUALITY_SCALES: [f32; 6] = [1.0, 0.85, 0.7, 0.55, 0.4, 0.3];
const MIN_DIM_PX: u32 = PADDING_PX;
const MAX_DIM_PX: u32 = 256;

/// GPU-side metadata for one packed glyph tile in the page's atlas.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct GlyphEntry {
    /// Normalized UV origin of the glyph's inner (unpadded) rectangle.
    pub uv_min: [f32; 2],
    /// Normalized UV extent of the glyph's inner rectangle.
    pub uv_size: [f32; 2],
    /// Lower UV clamp bound at the center of the leading mip-[`MAX_MIP_LEVEL`]
    /// transparent border block (`(pos + 4.0) / atlas_size`).
    pub uv_clamp_min: [f32; 2],
    /// Upper UV clamp bound at the center of the trailing mip-[`MAX_MIP_LEVEL`]
    /// transparent border block (`(pos + tile - 4.0) / atlas_size`).
    pub uv_clamp_max: [f32; 2],
}

/// CPU-prepared `R8Unorm` glyph atlas and its mip chain.
#[derive(Clone, Debug)]
pub struct PreparedAtlas {
    /// Mip level 0 alpha coverage bytes (`size[0] * size[1]`).
    pub alpha: Vec<u8>,
    pub size: [u32; 2],
    /// Mip levels `1..=MAX_MIP_LEVEL`, 2×2 box-filtered from `alpha`.
    pub mips: Vec<(Vec<u8>, [u32; 2])>,
}

impl PreparedAtlas {
    /// Pixels and dimensions of `mip` (`0` is full resolution).
    pub fn mip(&self, mip: u32) -> (&[u8], [u32; 2]) {
        match mip.checked_sub(1) {
            None => (&self.alpha, self.size),
            Some(index) => {
                let (pixels, size) = &self.mips[index as usize];
                (pixels, *size)
            }
        }
    }

    pub fn mip_level_count(&self) -> u32 {
        self.mips.len() as u32 + 1
    }

    pub fn total_bytes(&self) -> u64 {
        self.alpha.len() as u64
            + self
                .mips
                .iter()
                .map(|(pixels, _)| pixels.len() as u64)
                .sum::<u64>()
    }
}

struct Placement {
    glyph: usize,
    bounds: [f32; 4],
    inner_w: u32,
    inner_h: u32,
    tile_w: u32,
    tile_h: u32,
    x: u32,
    y: u32,
}

/// Builds a packed, mipmapped `R8Unorm` atlas for `glyphs`.
///
/// Returns `(atlas, entries, map)` where `map[i]` is `Some(entry_index)` when
/// `glyphs[i]` is present in the atlas, or `None` when it was degenerate or the
/// page's glyph set did not fit within [`ATLAS_MAX_SIZE`].
pub fn build_glyph_atlas(
    glyphs: &[GlyphOutline],
) -> (Option<PreparedAtlas>, Vec<GlyphEntry>, Vec<Option<u32>>) {
    let mut map = vec![None; glyphs.len()];
    if glyphs.is_empty() {
        return (None, Vec::new(), map);
    }

    let mut selected = None;
    for scale in QUALITY_SCALES {
        let target = ((TARGET_MAX_DIM_PX as f32 * scale).round() as u32).max(MIN_DIM_PX);
        let placements = build_placements(glyphs, target);
        if placements.is_empty() {
            return (None, Vec::new(), map);
        }
        if let Some(packed) = pack_placements(placements, ATLAS_MAX_SIZE) {
            selected = Some(packed);
            break;
        }
    }
    let Some((placements, width, height)) = selected else {
        return (None, Vec::new(), map);
    };

    let mut alpha = vec![0u8; width as usize * height as usize];
    let mut entries = Vec::with_capacity(placements.len());
    let mut polylines = Polylines::default();
    let mut cover = Vec::new();
    let mut tail = Vec::new();
    let inv_w = 1.0 / width as f32;
    let inv_h = 1.0 / height as f32;
    let half_pad = PADDING_PX as f32 * 0.5;

    for placement in placements {
        rasterize_glyph(
            &glyphs[placement.glyph],
            &placement,
            width as usize,
            &mut alpha,
            &mut polylines,
            &mut cover,
            &mut tail,
        );
        let entry_index = entries.len() as u32;
        map[placement.glyph] = Some(entry_index);
        entries.push(GlyphEntry {
            uv_min: [
                (placement.x + PADDING_PX) as f32 * inv_w,
                (placement.y + PADDING_PX) as f32 * inv_h,
            ],
            uv_size: [
                placement.inner_w as f32 * inv_w,
                placement.inner_h as f32 * inv_h,
            ],
            uv_clamp_min: [
                (placement.x as f32 + half_pad) * inv_w,
                (placement.y as f32 + half_pad) * inv_h,
            ],
            uv_clamp_max: [
                ((placement.x + placement.tile_w) as f32 - half_pad) * inv_w,
                ((placement.y + placement.tile_h) as f32 - half_pad) * inv_h,
            ],
        });
    }

    let mip_count = width.min(height).ilog2().min(MAX_MIP_LEVEL);
    let mut mips: Vec<(Vec<u8>, [u32; 2])> = Vec::with_capacity(mip_count as usize);
    for _ in 0..mip_count {
        let (src, [sw, sh]) = match mips.last() {
            Some((pixels, size)) => (pixels.as_slice(), *size),
            None => (alpha.as_slice(), [width, height]),
        };
        let (half, hw, hh) = downsample_r8(src, sw, sh);
        mips.push((half, [hw, hh]));
    }

    (
        Some(PreparedAtlas {
            alpha,
            size: [width, height],
            mips,
        }),
        entries,
        map,
    )
}

fn build_placements(glyphs: &[GlyphOutline], target_max_dim: u32) -> Vec<Placement> {
    let mut placements = Vec::with_capacity(glyphs.len());
    for (glyph, outline) in glyphs.iter().enumerate() {
        let [min_x, min_y, max_x, max_y] = outline.bounds;
        let width = max_x - min_x;
        let height = max_y - min_y;
        if outline.path.points.is_empty()
            || !width.is_finite()
            || !height.is_finite()
            || width <= 1e-6
            || height <= 1e-6
        {
            continue;
        }
        let scale = target_max_dim as f32 / width.max(height);
        let size_px = |v: f32| (v.ceil() as u32).clamp(MIN_DIM_PX, MAX_DIM_PX);
        let inner_w = size_px(width * scale);
        let inner_h = size_px(height * scale);
        let tile_w = (inner_w + PADDING_PX * 2).next_multiple_of(PADDING_PX);
        let tile_h = (inner_h + PADDING_PX * 2).next_multiple_of(PADDING_PX);
        placements.push(Placement {
            glyph,
            bounds: outline.bounds,
            inner_w,
            inner_h,
            tile_w,
            tile_h,
            x: 0,
            y: 0,
        });
    }
    placements
}

fn pack_placements(
    mut placements: Vec<Placement>,
    max_size: u32,
) -> Option<(Vec<Placement>, u32, u32)> {
    placements.sort_by(|a, b| {
        b.tile_h
            .cmp(&a.tile_h)
            .then_with(|| b.tile_w.cmp(&a.tile_w))
    });
    let total_area: u64 = placements
        .iter()
        .map(|p| u64::from(p.tile_w) * u64::from(p.tile_h))
        .sum();
    let max_tile_w = placements.iter().map(|p| p.tile_w).max().unwrap_or(0);
    if max_tile_w > max_size {
        return None;
    }
    let min_width = max_tile_w.next_power_of_two().min(max_size);
    let mut atlas_w = (((total_area as f64).sqrt() * 1.15).ceil() as u32)
        .max(1)
        .next_power_of_two()
        .clamp(min_width, max_size);

    while atlas_w <= max_size {
        let mut x = 0u32;
        let mut y = 0u32;
        let mut row_h = 0u32;
        let mut fits = true;
        for p in &mut placements {
            if p.tile_w > atlas_w {
                fits = false;
                break;
            }
            if x + p.tile_w > atlas_w {
                x = 0;
                y += row_h;
                row_h = 0;
            }
            p.x = x;
            p.y = y;
            x += p.tile_w;
            row_h = row_h.max(p.tile_h);
            if y + row_h > max_size {
                fits = false;
                break;
            }
        }
        if fits {
            let atlas_h = (y + row_h).max(1).next_power_of_two();
            if atlas_h <= max_size {
                return Some((placements, atlas_w, atlas_h));
            }
        }
        if atlas_w == max_size {
            break;
        }
        atlas_w = (atlas_w * 2).min(max_size);
    }
    None
}

#[inline]
fn ramp(u: f32) -> f32 {
    let c = u.clamp(0.0, 1.0);
    0.5 * c * c + (u - 1.0).max(0.0)
}

/// Exact box-filtered nonzero winding rasterization matching `edge_coverage`
/// in `shaders.wgsl`, using a right-to-left suffix sum per row.
fn rasterize_glyph(
    outline: &GlyphOutline,
    placement: &Placement,
    atlas_stride: usize,
    atlas: &mut [u8],
    polylines: &mut Polylines,
    cover: &mut Vec<f32>,
    tail: &mut Vec<f32>,
) {
    let [min_x, min_y, max_x, max_y] = placement.bounds;
    let w = placement.inner_w as usize;
    let h = placement.inner_h as usize;
    let sx = placement.inner_w as f32 / (max_x - min_x);
    let sy = placement.inner_h as f32 / (max_y - min_y);
    let tolerance = (0.25 / sx.max(sy)).max(1e-4);
    flatten(&outline.path, tolerance, polylines);

    let cells = w * h;
    cover.clear();
    cover.resize(cells, 0.0);
    tail.clear();
    tail.resize(cells, 0.0);

    let h_f = h as f32;
    let w_f = w as f32;
    for contour in polylines.iter() {
        let points = &contour.points;
        if points.len() < 2 {
            continue;
        }
        for i in 0..points.len() {
            let p0 = points[i];
            let p1 = points[(i + 1) % points.len()];
            let ay = (p0[1] - min_y) * sy;
            let by = (p1[1] - min_y) * sy;
            let edge_dy = by - ay;
            if edge_dy == 0.0 {
                continue;
            }
            let ey_min = ay.min(by);
            let ey_max = ay.max(by);
            if ey_max <= 0.0 || ey_min >= h_f {
                continue;
            }
            let ax = (p0[0] - min_x) * sx;
            let bx = (p1[0] - min_x) * sx;
            let slope = (bx - ax) / edge_dy;
            let y_lo = ey_min.floor().max(0.0) as usize;
            let y_hi = (ey_max.ceil().min(h_f) as usize).min(h);
            for iy in y_lo..y_hi {
                let low = iy as f32;
                let high = low + 1.0;
                let y0 = ay.clamp(low, high);
                let y1 = by.clamp(low, high);
                let dy = y1 - y0;
                if dy == 0.0 {
                    continue;
                }
                let xa = ax + (y0 - ay) * slope;
                let xb = ax + (y1 - ay) * slope;
                let x_min = xa.min(xb);
                let x_max = xa.max(xb);
                if x_max <= 0.0 {
                    continue;
                }
                let row = iy * w;
                if x_min >= w_f {
                    tail[row + w - 1] += dy;
                    continue;
                }
                let x_start = x_min.floor().max(0.0) as usize;
                let x_end = (x_max.floor().min(w_f - 1.0) as usize).min(w - 1);
                if x_start > 0 {
                    tail[row + x_start - 1] += dy;
                }
                let du = xb - xa;
                let use_ramp = du.abs() > 1e-4;
                for ix in x_start..=x_end {
                    let left = ix as f32;
                    let mean = if x_max <= left {
                        0.0
                    } else if use_ramp {
                        (ramp(xb - left) - ramp(xa - left)) / du
                    } else {
                        (0.5 * (xa + xb) - left).clamp(0.0, 1.0)
                    };
                    cover[row + ix] += dy * mean;
                }
            }
        }
    }

    let dst_x = (placement.x + PADDING_PX) as usize;
    let dst_y = (placement.y + PADDING_PX) as usize;
    for iy in 0..h {
        let row = iy * w;
        let dst_row = (dst_y + iy) * atlas_stride + dst_x;
        let mut acc = 0.0f32;
        for ix in (0..w).rev() {
            acc += tail[row + ix];
            let winding = (cover[row + ix] + acc).abs().min(1.0);
            atlas[dst_row + ix] = (winding * 255.0 + 0.5) as u8;
        }
    }
}

fn downsample_r8(src: &[u8], width: u32, height: u32) -> (Vec<u8>, u32, u32) {
    let hw = (width / 2).max(1);
    let hh = (height / 2).max(1);
    let mut out = Vec::with_capacity(hw as usize * hh as usize);
    let w = width as usize;
    let h = height as usize;
    let sample = |x: usize, y: usize| u32::from(src[y.min(h - 1) * w + x.min(w - 1)]);
    for y in 0..hh as usize {
        for x in 0..hw as usize {
            let sum = sample(2 * x, 2 * y)
                + sample(2 * x + 1, 2 * y)
                + sample(2 * x, 2 * y + 1)
                + sample(2 * x + 1, 2 * y + 1);
            out.push(((sum + 2) / 4) as u8);
        }
    }
    (out, hw, hh)
}

#[cfg(test)]
mod tests {
    use glyphst_pdf::vector::{PagePath, PathVerb};

    use super::*;

    #[test]
    fn atlas_rasterizes_square_with_zero_padding_across_mips() {
        let square = GlyphOutline {
            path: PagePath {
                verbs: vec![
                    PathVerb::MoveTo,
                    PathVerb::LineTo,
                    PathVerb::LineTo,
                    PathVerb::LineTo,
                    PathVerb::Close,
                ],
                points: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            },
            bounds: [0.0, 0.0, 1.0, 1.0],
        };
        let (atlas, entries, map) = build_glyph_atlas(&[square]);
        let atlas = atlas.expect("non-empty atlas");
        assert_eq!(map, [Some(0)]);
        assert_eq!(entries.len(), 1);
        let atlas_w = atlas.size[0] as f32;
        let atlas_h = atlas.size[1] as f32;
        assert_eq!(entries[0].uv_size[0] * atlas_w, 96.0);
        assert_eq!(entries[0].uv_size[1] * atlas_h, 96.0);
        assert_eq!(entries[0].uv_clamp_min, [4.0 / atlas_w, 4.0 / atlas_h]);
        assert_eq!(entries[0].uv_clamp_max, [108.0 / atlas_w, 108.0 / atlas_h]);
        assert_eq!(atlas.mips.len(), MAX_MIP_LEVEL as usize);

        // Tile starts at (0, 0) with size 112x112; inner at (8, 8)..(104, 104).
        let w = atlas.size[0] as usize;
        for y in 0..112 {
            for x in 0..112 {
                let inside = (8..104).contains(&x) && (8..104).contains(&y);
                assert_eq!(
                    atlas.alpha[y * w + x],
                    if inside { 255 } else { 0 },
                    "mip 0 texel ({x}, {y})"
                );
            }
        }
        // At mip 3 (8x down, 14x14 tile), border ring (0, y), (13, y), (x, 0), (x, 13) is 0.
        let (mip3, [mw, _]) = atlas.mip(3);
        let mw = mw as usize;
        for i in 0..14 {
            assert_eq!(mip3[i], 0);
            assert_eq!(mip3[13 * mw + i], 0);
            assert_eq!(mip3[i * mw], 0);
            assert_eq!(mip3[i * mw + 13], 0);
        }
        assert_eq!(mip3[mw + 1], 255);
        assert_eq!(mip3[12 * mw + 12], 255);
    }

    #[test]
    fn narrow_glyph_preserves_unaligned_inner_size_and_zero_mip3_border() {
        let narrow = GlyphOutline {
            path: PagePath {
                verbs: vec![
                    PathVerb::MoveTo,
                    PathVerb::LineTo,
                    PathVerb::LineTo,
                    PathVerb::LineTo,
                    PathVerb::Close,
                ],
                points: vec![[0.0, 0.0], [0.1, 0.0], [0.1, 1.0], [0.0, 1.0]],
            },
            bounds: [0.0, 0.0, 0.1, 1.0],
        };
        let (atlas, entries, map) = build_glyph_atlas(&[narrow]);
        let atlas = atlas.expect("non-empty atlas");
        assert_eq!(map, [Some(0)]);
        let atlas_w = atlas.size[0] as f32;
        let atlas_h = atlas.size[1] as f32;
        // 0.1 * 96 = 9.6 -> ceil = 10 (unaligned); tile_w = (10 + 16).next_multiple_of(8) = 32.
        assert_eq!(entries[0].uv_size[0] * atlas_w, 10.0);
        assert_eq!(entries[0].uv_size[1] * atlas_h, 96.0);
        assert_eq!(entries[0].uv_clamp_min, [4.0 / atlas_w, 4.0 / atlas_h]);
        assert_eq!(entries[0].uv_clamp_max, [28.0 / atlas_w, 108.0 / atlas_h]);

        // At mip 3 (4x14 tile), columns 0 and 3 and rows 0 and 13 are completely transparent.
        let (mip3, [mw, _]) = atlas.mip(3);
        let mw = mw as usize;
        for y in 0..14 {
            assert_eq!(mip3[y * mw], 0, "left mip3 border y={y}");
            assert_eq!(mip3[y * mw + 3], 0, "right mip3 border y={y}");
        }
        for x in 0..4 {
            assert_eq!(mip3[x], 0, "top mip3 border x={x}");
            assert_eq!(mip3[13 * mw + x], 0, "bottom mip3 border x={x}");
        }
        assert_eq!(mip3[mw + 1], 255);
    }

    #[test]
    fn empty_and_degenerate_glyphs_return_none() {
        let (atlas, entries, map) = build_glyph_atlas(&[]);
        assert!(atlas.is_none() && entries.is_empty() && map.is_empty());

        let flat = GlyphOutline {
            path: PagePath {
                verbs: vec![PathVerb::MoveTo, PathVerb::LineTo],
                points: vec![[0.0, 0.0], [1.0, 0.0]],
            },
            bounds: [0.0, 0.0, 1.0, 0.0],
        };
        let (atlas, entries, map) = build_glyph_atlas(&[flat]);
        assert!(atlas.is_none() && entries.is_empty() && map == [None]);
    }
}
