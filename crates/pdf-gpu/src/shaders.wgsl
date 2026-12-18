// Page-space vector rendering. Geometry never changes with zoom; the camera
// maps page points to device pixels: pixel = (axes * page - origin) * scale,
// where axes turns the page by quarter turns.

struct Camera {
    origin: vec2<f32>,
    scale: f32,
    // The whole drawing's opacity.
    opacity: f32,
    viewport: vec2<f32>,
    min_stroke_width: f32,
    _padding2: f32,
    // Row-major 2x2 rotation.
    axes: vec4<f32>,
}

@group(0) @binding(0) var<uniform> camera: Camera;

fn to_pixels(page: vec2<f32>) -> vec2<f32> {
    let view = vec2<f32>(
        camera.axes.x * page.x + camera.axes.y * page.y,
        camera.axes.z * page.x + camera.axes.w * page.y,
    );
    return (view - camera.origin) * camera.scale;
}

fn to_page(pixels: vec2<f32>) -> vec2<f32> {
    let view = camera.origin + pixels / camera.scale;
    // `camera.axes` is an orthogonal quarter-turn rotation; its inverse is its transpose.
    return vec2<f32>(
        camera.axes.x * view.x + camera.axes.z * view.y,
        camera.axes.y * view.x + camera.axes.w * view.y,
    );
}

fn to_clip(pixels: vec2<f32>) -> vec4<f32> {
    return vec4<f32>(
        pixels.x / camera.viewport.x * 2.0 - 1.0,
        1.0 - pixels.y / camera.viewport.y * 2.0,
        0.0,
        1.0,
    );
}

fn premultiply(color: vec4<f32>) -> vec4<f32> {
    return vec4<f32>(color.rgb * color.a, color.a);
}

// Fills: fallback tessellated triangles (rare; used only when a path cannot
// be indexed analytically). `instance_index` carries `clip_node + 1` (0 = none).

struct FillOut {
    @builtin(position) position: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) @interpolate(flat) clip_node: u32,
}

@vertex
fn vs_fill(
    @builtin(instance_index) instance: u32,
    @location(0) position: vec2<f32>,
    @location(1) color: vec4<f32>,
) -> FillOut {
    var out: FillOut;
    out.position = to_clip(to_pixels(position));
    out.color = premultiply(color);
    out.clip_node = instance;
    return out;
}

@fragment
fn fs_fill(in: FillOut) -> @location(0) vec4<f32> {
    var color = in.color;
    if in.clip_node != 0u {
        color *= clip_coverage(in.clip_node - 1u, to_page(in.position.xy), 1.0 / camera.scale);
    }
    return color * camera.opacity;
}

// Fallback stencil clip passes (only when a clip path cannot be indexed).

@vertex
fn vs_clip(@location(0) position: vec2<f32>) -> @builtin(position) vec4<f32> {
    return to_clip(to_pixels(position));
}

@fragment
fn fs_clip() -> @location(0) vec4<f32> {
    return vec4<f32>(0.0);
}

// Coverage fills: one quad per path whose pixels average the path's winding
// over their footprint, integrated from its edges (HEPR's analytic fills),
// so their edges are as smooth as MuPDF's without relying on MSAA.

struct CoveragePath {
    bounds: vec4<f32>,
    segments: vec2<u32>,
    bands: vec2<u32>,
    color: u32,
    even_odd: u32,
    area: f32,
    _padding: u32,
}

struct Edge {
    p0: vec2<f32>,
    p1: vec2<f32>,
}

struct GlyphEntry {
    uv_min: vec2<f32>,
    uv_size: vec2<f32>,
    uv_clamp_min: vec2<f32>,
    uv_clamp_max: vec2<f32>,
}

struct ClipNode {
    parent: u32,
    path: u32,
    flags: u32,
    _padding: u32,
}

const PATH_EVEN_ODD: u32 = 1u;
const PATH_CELLS: u32 = 2u;
const NO_CLIP: u32 = 0x0FFFFFFFu;
const CLIP_SHIFT: u32 = 4u;
const CLIP_RECT: u32 = 1u;

@group(1) @binding(0) var<storage, read> paths: array<CoveragePath>;
@group(1) @binding(1) var<storage, read> edges: array<Edge>;
@group(1) @binding(2) var<storage, read> bands: array<vec2<u32>>;
@group(1) @binding(3) var<storage, read> band_entries: array<u32>;
@group(1) @binding(4) var<storage, read> glyph_entries: array<GlyphEntry>;
@group(1) @binding(5) var glyph_atlas: texture_2d<f32>;
@group(1) @binding(6) var glyph_sampler: sampler;
@group(1) @binding(7) var<storage, read> clip_nodes: array<ClipNode>;
@group(1) @binding(8) var<storage, read> cell_data: array<vec4<u32>>;

// The integral of clamp(u, 0, 1).
fn ramp(u: f32) -> f32 {
    let c = clamp(u, 0.0, 1.0);
    return 0.5 * c * c + max(u - 1.0, 0.0);
}

// An edge's part of a box's winding over rows [low, high]: the integral over
// those rows of the share of the box's width (from `left` to `right`,
// `inv_width` its reciprocal) lying left of the edge, signed by the edge's
// direction. Most edges a pixel sums lie wholly left or right of it.
fn edge_coverage(edge: Edge, left: f32, right: f32, inv_width: f32, low: f32, high: f32) -> f32 {
    let a = edge.p0;
    let b = edge.p1;
    let y0 = clamp(a.y, low, high);
    let y1 = clamp(b.y, low, high);
    let dy = y1 - y0;
    if dy == 0.0 || max(a.x, b.x) <= left {
        return 0.0;
    }
    if min(a.x, b.x) >= right {
        return dy;
    }
    let slope = (b.x - a.x) / (b.y - a.y);
    let u0 = (a.x + (y0 - a.y) * slope - left) * inv_width;
    let u1 = (a.x + (y1 - a.y) * slope - left) * inv_width;
    let du = u1 - u0;
    var mean = clamp(0.5 * (u0 + u1), 0.0, 1.0);
    if abs(du) > 1e-4 {
        mean = (ramp(u1) - ramp(u0)) / du;
    }
    return dy * mean;
}

// Finest 2D cell-index level whose cells are at least `reach` wide.
fn cell_level(level_count: u32, cell_size: f32, level_step: u32, reach: f32) -> u32 {
    let max_level = f32(level_count - 1u);
    let step = f32(level_step);
    var level = clamp(ceil(log2(max(reach / cell_size, 1.0)) / step), 0.0, max_level);
    if cell_size * exp2(level * step) < reach && level < max_level {
        level += 1.0;
    }
    return u32(level);
}

// Exact box-filtered winding of a 2D cell-indexed closed path over `[low, high]`.
fn cell_winding(path: CoveragePath, low: vec2<f32>, high: vec2<f32>, inv: vec2<f32>) -> f32 {
    let header = cell_data[path.bands.x];
    let cell_size = bitcast<f32>(header.z);
    let reach = max(high.x - low.x, high.y - low.y);
    let level = cell_level(header.y, cell_size, header.w, reach);
    let size = cell_size * exp2(f32(level * header.w));
    let grid = cell_data[header.x + level];
    let cols = grid.y;
    let rows = grid.z;
    let col_lo = u32(clamp(floor((low.x - path.bounds.x) / size), 0.0, f32(cols - 1u)));
    let col_hi = u32(clamp(floor((high.x - path.bounds.x) / size), 0.0, f32(cols - 1u)));
    let row_lo = u32(clamp(floor((low.y - path.bounds.y) / size), 0.0, f32(rows - 1u)));
    let row_hi = u32(clamp(floor((high.y - path.bounds.y) / size), 0.0, f32(rows - 1u)));
    var winding = 0.0;
    for (var row = row_lo; row <= row_hi; row++) {
        let cy0 = select(max(low.y, path.bounds.y + f32(row) * size), low.y, row == 0u);
        let cy1 = select(min(high.y, path.bounds.y + f32(row + 1u) * size), high.y, row == rows - 1u);
        if cy1 <= cy0 {
            continue;
        }
        for (var col = col_lo; col <= col_hi; col++) {
            let cx0 = select(max(low.x, path.bounds.x + f32(col) * size), low.x, col == 0u);
            let cx1 = select(min(high.x, path.bounds.x + f32(col + 1u) * size), high.x, col == cols - 1u);
            let dx = cx1 - cx0;
            if dx <= 0.0 {
                continue;
            }
            let inv_dx = 1.0 / dx;
            let cell = cell_data[grid.x + row * cols + col];
            var sub = 0.0;
            for (var i = 0u; i < cell.y; i++) {
                sub += edge_coverage(edges[cell.x + i], cx0, cx1, inv_dx, cy0, cy1);
            }
            for (var i = 0u; i < cell.w; i++) {
                let pair = bitcast<vec4<f32>>(cell_data[cell.z + i]);
                sub += pair.y * (clamp(pair.x, cy0, cy1) - cy1);
                sub += pair.w * (clamp(pair.z, cy0, cy1) - cy1);
            }
            winding += sub * (dx * inv.x);
        }
    }
    return winding * inv.y;
}

// Per-pixel 4x4 antialiased analytic clip chain (adapted from HEPR's
// `vectorClipShaders.ts`). Each ancestor clears samples outside it; ANDing the
// 16-bit mask keeps coincident ancestors from double-fading.

fn clip_sample_bits(inside: vec4<bool>) -> u32 {
    return select(0u, 1u, inside.x)
        | select(0u, 2u, inside.y)
        | select(0u, 4u, inside.z)
        | select(0u, 8u, inside.w);
}

fn clip_rect_samples(bounds: vec4<f32>, sample_x: vec4<f32>, sample_y: vec4<f32>) -> u32 {
    let cols = clip_sample_bits((sample_x >= vec4<f32>(bounds.x)) & (sample_x < vec4<f32>(bounds.z)));
    let rows = (sample_y >= vec4<f32>(bounds.y)) & (sample_y < vec4<f32>(bounds.w));
    return select(0u, cols, rows.x)
        | (select(0u, cols, rows.y) << 4u)
        | (select(0u, cols, rows.z) << 8u)
        | (select(0u, cols, rows.w) << 12u);
}

fn clip_mask(cond: vec4<bool>) -> vec4<f32> {
    return select(vec4<f32>(0.0), vec4<f32>(1.0), cond);
}

fn clip_sample_crossings(
    edge: Edge,
    sample_x: vec4<f32>,
    sample_y: vec4<f32>,
    rows: vec4<f32>,
    cols: vec4<f32>,
    w0: ptr<function, vec4<f32>>,
    w1: ptr<function, vec4<f32>>,
    w2: ptr<function, vec4<f32>>,
    w3: ptr<function, vec4<f32>>,
) {
    let ay = edge.p0.y;
    let by = edge.p1.y;
    var crossing = abs(clip_mask(vec4<f32>(ay) > sample_y) - clip_mask(vec4<f32>(by) > sample_y)) * rows;
    if any(crossing > vec4<f32>(0.0)) {
        let x = edge.p0.x + (sample_y - ay) / (by - ay) * (edge.p1.x - edge.p0.x);
        crossing *= select(-1.0, 1.0, by > ay);
        *w0 += crossing.x * cols * clip_mask(vec4<f32>(x.x) > sample_x);
        *w1 += crossing.y * cols * clip_mask(vec4<f32>(x.y) > sample_x);
        *w2 += crossing.z * cols * clip_mask(vec4<f32>(x.z) > sample_x);
        *w3 += crossing.w * cols * clip_mask(vec4<f32>(x.w) > sample_x);
    }
}

fn clip_sample_inside(winding: vec4<f32>, even_odd: bool) -> u32 {
    var value = abs(winding);
    if even_odd {
        value -= 2.0 * floor(0.5 * value);
    }
    return clip_sample_bits(value > vec4<f32>(0.5));
}

fn clip_polygon_samples(path: CoveragePath, sample_x: vec4<f32>, sample_y: vec4<f32>, span: f32) -> u32 {
    var w0 = vec4<f32>(0.0);
    var w1 = vec4<f32>(0.0);
    var w2 = vec4<f32>(0.0);
    var w3 = vec4<f32>(0.0);
    if (path.even_odd & PATH_CELLS) != 0u {
        let header = cell_data[path.bands.x];
        let cell_size = bitcast<f32>(header.z);
        let level = cell_level(header.y, cell_size, header.w, span);
        let size = cell_size * exp2(f32(level * header.w));
        let grid = cell_data[header.x + level];
        let col_of = clamp(floor((sample_x - path.bounds.x) / size), vec4<f32>(0.0), vec4<f32>(f32(grid.y - 1u)));
        let row_of = clamp(floor((sample_y - path.bounds.y) / size), vec4<f32>(0.0), vec4<f32>(f32(grid.z - 1u)));
        for (var row = u32(row_of.x); row <= u32(row_of.w); row++) {
            let rows = clip_mask(row_of == vec4<f32>(f32(row)));
            for (var col = u32(col_of.x); col <= u32(col_of.w); col++) {
                let cols = clip_mask(col_of == vec4<f32>(f32(col)));
                let cell = cell_data[grid.x + row * grid.y + col];
                for (var i = 0u; i < cell.y; i++) {
                    clip_sample_crossings(edges[cell.x + i], sample_x, sample_y, rows, cols, &w0, &w1, &w2, &w3);
                }
                for (var i = 0u; i < cell.w; i++) {
                    let pair = bitcast<vec4<f32>>(cell_data[cell.z + i]);
                    let below = (pair.y * step(vec4<f32>(pair.x), sample_y)
                        + pair.w * step(vec4<f32>(pair.z), sample_y)) * rows;
                    w0 -= below.x * cols;
                    w1 -= below.y * cols;
                    w2 -= below.z * cols;
                    w3 -= below.w * cols;
                }
            }
        }
    } else if path.bands.y == 0u {
        let all = vec4<f32>(1.0);
        for (var i = 0u; i < path.segments.y; i++) {
            clip_sample_crossings(edges[path.segments.x + i], sample_x, sample_y, all, all, &w0, &w1, &w2, &w3);
        }
    } else {
        let count = path.bands.y;
        let height = (path.bounds.w - path.bounds.y) / f32(count);
        let last = f32(count - 1u);
        let band_of = clamp(floor((sample_y - path.bounds.y) / height), vec4<f32>(0.0), vec4<f32>(last));
        let all_cols = vec4<f32>(1.0);
        for (var b = u32(band_of.x); b <= u32(band_of.w); b++) {
            let rows = clip_mask(band_of == vec4<f32>(f32(b)));
            let band = bands[path.bands.x + b];
            for (var i = 0u; i < band.y; i++) {
                let edge = edges[band_entries[band.x + i]];
                clip_sample_crossings(edge, sample_x, sample_y, rows, all_cols, &w0, &w1, &w2, &w3);
            }
        }
    }
    let even_odd = (path.even_odd & PATH_EVEN_ODD) != 0u;
    return clip_sample_inside(w0, even_odd)
        | (clip_sample_inside(w1, even_odd) << 4u)
        | (clip_sample_inside(w2, even_odd) << 8u)
        | (clip_sample_inside(w3, even_odd) << 12u);
}

fn clip_coverage(start: u32, page: vec2<f32>, pixel_size: f32) -> f32 {
    let offsets = vec4<f32>(-0.375, -0.125, 0.125, 0.375);
    let sample_x = page.x + offsets * pixel_size;
    let sample_y = page.y + offsets * pixel_size;
    let span = 0.75 * pixel_size;
    var samples = 0xFFFFu;
    var index = start;
    while index != NO_CLIP {
        let node = clip_nodes[index];
        let path = paths[node.path];
        samples &= clip_rect_samples(path.bounds, sample_x, sample_y);
        if samples == 0u {
            return 0.0;
        }
        if (node.flags & CLIP_RECT) == 0u {
            samples &= clip_polygon_samples(path, sample_x, sample_y, span);
            if samples == 0u {
                return 0.0;
            }
        }
        index = node.parent;
    }
    return f32(countOneBits(samples)) * 0.0625;
}

// The coverage of fill `index` over the pixel at page point `page` whose
// footprint is `footprint` page units, times its color.
fn fill_color(index: u32, page: vec2<f32>, footprint: vec2<f32>) -> vec4<f32> {
    let path = paths[index];
    let low = page - 0.5 * footprint;
    let high = page + 0.5 * footprint;
    let inv = 1.0 / footprint;
    let hull = path.bounds.zw - path.bounds.xy;
    var winding = 0.0;
    if all(hull <= footprint) {
        // A path no larger than the pixel: its area, by its overlap.
        let overlap = max(min(high, path.bounds.zw) - max(low, path.bounds.xy), vec2<f32>(0.0));
        let share = overlap / max(hull, vec2<f32>(1e-12));
        winding = path.area * inv.x * inv.y * share.x * share.y;
    } else if (path.even_odd & PATH_CELLS) != 0u {
        winding = cell_winding(path, low, high, inv);
    } else if path.bands.y == 0u {
        for (var i = 0u; i < path.segments.y; i++) {
            winding += edge_coverage(
                edges[path.segments.x + i],
                low.x,
                high.x,
                inv.x,
                low.y,
                high.y,
            );
        }
        winding *= inv.y;
    } else {
        // Each band sums its edges over its own rows only.
        let count = path.bands.y;
        let height = hull.y / f32(count);
        let last = f32(count - 1u);
        let first_band = u32(clamp(floor((low.y - path.bounds.y) / height), 0.0, last));
        let last_band = u32(clamp(floor((high.y - path.bounds.y) / height), 0.0, last));
        for (var b = first_band; b <= last_band; b++) {
            let band_low = path.bounds.y + f32(b) * height;
            var rows_low = max(low.y, band_low);
            var rows_high = min(high.y, band_low + height);
            if b == 0u {
                rows_low = low.y;
            }
            if b == count - 1u {
                rows_high = high.y;
            }
            let band = bands[path.bands.x + b];
            for (var i = 0u; i < band.y; i++) {
                let edge = edges[band_entries[band.x + i]];
                winding += edge_coverage(edge, low.x, high.x, inv.x, rows_low, rows_high);
            }
        }
        winding *= inv.y;
    }
    var coverage = min(abs(winding), 1.0);
    if (path.even_odd & PATH_EVEN_ODD) != 0u {
        let m = abs(winding);
        coverage = abs(m - 2.0 * floor(0.5 * m + 0.5));
    }
    return premultiply(unpack4x8unorm(path.color)) * coverage;
}

// Vectors: one instanced quad per record, in paint order. A stroke segment
// gets analytic capsule coverage (round joins come from overlapping
// capsules; butt ends are cut flat); a coverage fill gets its path's quad.

const BUTT_START: u32 = 1u;
const BUTT_END: u32 = 2u;
const FILL: u32 = 4u;
const GLYPH: u32 = 8u;
const HALF_PI: f32 = 1.5707963267948966;
// Half-diagonal of a unit 1x1 pixel square (sqrt(2) / 2).
const PIXEL_RADIUS: f32 = 0.70710678;

struct VectorOut {
    @builtin(position) position: vec4<f32>,
    // Strokes: distance along and signed distance across the segment, in
    // pixels. Fills: the page point. Glyphs: normalized tile coordinates.
    @location(0) local: vec2<f32>,
    // Strokes: the segment's length and half width in pixels. Fills: a
    // pixel's size in page units (the camera only scales and turns by
    // quarter turns, so pixels are page-aligned squares). Glyphs: atlas UV
    // step per device pixel.
    @location(1) @interpolate(flat) length_half_width: vec2<f32>,
    @location(2) @interpolate(flat) flags: u32,
    @location(3) color: vec4<f32>,
    @location(4) @interpolate(flat) path: u32,
    // Strokes: unit segment direction in pixel space (used to rotate the
    // 1x1 pixel footprint into stroke-local space).
    @location(5) @interpolate(flat) direction: vec2<f32>,
}

fn fill_vertex(vertex: u32, flags: u32, path: u32) -> VectorOut {
    let bounds = paths[path].bounds;
    // Every pixel whose box meets the path has its center within half a
    // pixel of it; a little more for rounding.
    let margin = 0.75 / camera.scale;
    var corner = bounds.xy - vec2<f32>(margin);
    if (vertex & 1u) == 1u {
        corner.x = bounds.z + margin;
    }
    if (vertex & 2u) == 2u {
        corner.y = bounds.w + margin;
    }
    var out: VectorOut;
    out.position = to_clip(to_pixels(corner));
    out.local = corner;
    out.length_half_width = vec2<f32>(1.0 / camera.scale);
    out.flags = flags;
    out.path = path;
    return out;
}

fn glyph_vertex(
    vertex: u32,
    p0: vec2<f32>,
    p1: vec2<f32>,
    color: vec4<f32>,
    flags: u32,
    entry_index: u32,
) -> VectorOut {
    let span = p1 - p0;
    let abs_span = abs(span);
    // Match `fill_vertex` so outer pixels' ±0.33 px diagonal taps stay covered.
    let margin = 0.75 / camera.scale;
    let pad_t = vec2<f32>(margin) / abs_span;
    let tx = select(-pad_t.x, 1.0 + pad_t.x, (vertex & 1u) == 1u);
    let ty = select(-pad_t.y, 1.0 + pad_t.y, (vertex & 2u) == 2u);
    let page = p0 + vec2<f32>(tx, ty) * span;
    let entry = glyph_entries[entry_index];
    let duv = entry.uv_size / (abs_span * camera.scale);
    var out: VectorOut;
    out.position = to_clip(to_pixels(page));
    out.local = vec2<f32>(tx, ty);
    out.length_half_width = duv;
    out.flags = flags;
    out.color = premultiply(color);
    out.path = entry_index;
    return out;
}

@vertex
fn vs_vector(
    @builtin(vertex_index) vertex: u32,
    @location(0) p0: vec2<f32>,
    @location(1) p1: vec2<f32>,
    @location(2) half_width: f32,
    @location(3) color: vec4<f32>,
    @location(4) flags: u32,
    @location(5) path: u32,
) -> VectorOut {
    if (flags & FILL) != 0u {
        return fill_vertex(vertex, flags, path);
    }
    if (flags & GLYPH) != 0u {
        return glyph_vertex(vertex, p0, p1, color, flags, path);
    }
    let s0 = to_pixels(p0);
    let s1 = to_pixels(p1);
    let delta = s1 - s0;
    let segment_length = length(delta);
    var direction = vec2<f32>(1.0, 0.0);
    if segment_length > 1e-6 {
        direction = delta / segment_length;
    }
    let normal = vec2<f32>(-direction.y, direction.x);
    // MuPDF's rule: lines under 0.1 px (including zero-width hairlines) draw
    // one pixel wide. Other sub-pixel lines keep their true width and are
    // integrated against the exact 1x1 pixel square in `stroke_color`.
    let raw_width = 2.0 * half_width * camera.scale;
    var true_width = raw_width;
    if raw_width < 0.1 {
        true_width = 1.0;
    }
    true_width = max(true_width, camera.min_stroke_width);
    let half_width_px = 0.5 * true_width;
    let pixel_extent = 0.5 * (abs(direction.x) + abs(direction.y));
    let extent = half_width_px + pixel_extent + 0.01;

    var along = -extent;
    if (vertex & 1u) == 1u {
        along = segment_length + extent;
    }
    var across = -extent;
    if (vertex & 2u) == 2u {
        across = extent;
    }

    var out: VectorOut;
    out.position = to_clip(s0 + direction * along + normal * across);
    out.local = vec2<f32>(along, across);
    out.length_half_width = vec2<f32>(segment_length, half_width_px);
    out.flags = flags;
    out.color = premultiply(color);
    out.direction = direction;
    return out;
}

// Exact box-filtered coverage of a straight stroke over a unit 1x1 pixel
// square (adapted from HEPR `strokeAreaCoverageShaders.ts`, specialized for
// an orthogonal pixel basis `dx = (dir.x, -dir.y)`, `dy = (dir.y, dir.x)`
// with unit determinant, plus independent `BUTT_START` / `BUTT_END` caps).

fn stroke_cross(a: vec2<f32>, b: vec2<f32>) -> f32 {
    return a.x * b.y - a.y * b.x;
}

fn stroke_cdf(t: f32, a: f32, b: f32) -> f32 {
    let wide = max(abs(a), abs(b));
    let narrow = min(abs(a), abs(b));
    let support = 0.5 * (wide + narrow);
    if t <= -support {
        return 0.0;
    }
    if t >= support {
        return 1.0;
    }
    if abs(t) <= 0.5 * (wide - narrow) {
        return 0.5 + t / wide;
    }
    let tail = support - abs(t);
    let area = tail * tail / (2.0 * wide * narrow);
    if t < 0.0 {
        return area;
    }
    return 1.0 - area;
}

fn stroke_line_area(a: vec2<f32>, b: vec2<f32>) -> f32 {
    let ya = clamp(a.y, 0.0, 1.0);
    let yb = clamp(b.y, 0.0, 1.0);
    if ya == yb || max(a.x, b.x) <= 0.0 {
        return 0.0;
    }
    if min(a.x, b.x) >= 1.0 {
        return yb - ya;
    }
    let inv_dy = 1.0 / (b.y - a.y);
    let xa = a.x + (b.x - a.x) * ((ya - a.y) * inv_dy);
    let xb = a.x + (b.x - a.x) * ((yb - a.y) * inv_dy);
    let lo = min(xa, xb);
    let hi = max(xa, xb);
    let span = hi - lo;
    if span == 0.0 {
        return (yb - ya) * clamp(xa, 0.0, 1.0);
    }
    let start = clamp(lo, 0.0, 1.0);
    let end = clamp(hi, 0.0, 1.0);
    let ramp_area = 0.5 * (start + end) * (end - start);
    return (yb - ya) * (ramp_area + max(hi - max(lo, 1.0), 0.0)) / span;
}

fn stroke_pixel_point(p: vec2<f32>, dx: vec2<f32>, dy: vec2<f32>) -> vec2<f32> {
    return vec2<f32>(0.5 + dot(p, dx), 0.5 + dot(p, dy));
}

fn stroke_circle_edge(a: vec2<f32>, b: vec2<f32>, radius: f32) -> f32 {
    let cross_value = stroke_cross(a, b);
    if cross_value == 0.0 {
        return 0.0;
    }
    let radius2 = radius * radius;
    let aa = dot(a, a);
    let bb = dot(b, b);
    if max(aa, bb) <= radius2 {
        return 0.5 * cross_value;
    }
    let delta = b - a;
    let length2 = dot(delta, delta);
    let projection = -dot(a, delta) / length2;
    let height2 = radius2 - cross_value * cross_value / length2;
    let sector = 0.5 * radius2 * atan2(cross_value, dot(a, b));
    if height2 <= 0.0 {
        return sector;
    }
    let reach = sqrt(height2 / length2);
    let t0 = clamp(projection - reach, 0.0, 1.0);
    let t1 = clamp(projection + reach, 0.0, 1.0);
    if t1 <= t0 {
        return sector;
    }
    let entry = a + delta * t0;
    let exit_point = a + delta * t1;
    let inside_cross = stroke_cross(entry, exit_point);
    if inside_cross == 0.0 {
        return sector;
    }
    let inside_angle = atan2(inside_cross, dot(entry, exit_point));
    return sector + 0.5 * (inside_cross - radius2 * inside_angle);
}

fn stroke_cap_edge(a: vec2<f32>, b: vec2<f32>, radius: f32, side: f32) -> f32 {
    if side * a.x < 0.0 && side * b.x < 0.0 {
        return 0.0;
    }
    var start = a;
    var end = b;
    if side * a.x < 0.0 {
        start = vec2<f32>(0.0, a.y + (b.y - a.y) * (-a.x / (b.x - a.x)));
    } else if side * b.x < 0.0 {
        end = vec2<f32>(0.0, a.y + (b.y - a.y) * (-a.x / (b.x - a.x)));
    }
    return stroke_circle_edge(start, end, radius);
}

fn stroke_cap_area(
    center: vec2<f32>,
    radius: f32,
    side: f32,
    dx: vec2<f32>,
    dy: vec2<f32>,
    extent_x: f32,
) -> f32 {
    if side * center.x >= extent_x {
        return 0.0;
    }
    let reach = radius + PIXEL_RADIUS;
    if dot(center, center) >= reach * reach {
        return 0.0;
    }
    let pixel_center = stroke_pixel_point(center, dx, dy);
    if abs(pixel_center.x - 0.5) >= 0.5 + radius || abs(pixel_center.y - 0.5) >= 0.5 + radius {
        return 0.0;
    }
    if abs(pixel_center.x - 0.5) + radius <= 0.5 && abs(pixel_center.y - 0.5) + radius <= 0.5 {
        return HALF_PI * radius * radius;
    }
    let a = -0.5 * (dx + dy) - center;
    let b = 0.5 * (dx - dy) - center;
    let c = 0.5 * (dx + dy) - center;
    let d = 0.5 * (dy - dx) - center;
    let area = stroke_cap_edge(a, b, radius, side)
        + stroke_cap_edge(b, c, radius, side)
        + stroke_cap_edge(c, d, radius, side)
        + stroke_cap_edge(d, a, radius, side);
    return abs(area);
}

fn stroke_flat_coverage(
    x: f32,
    y: f32,
    seg_len: f32,
    radius: f32,
    dx: vec2<f32>,
    dy: vec2<f32>,
    round_start: bool,
    round_end: bool,
) -> f32 {
    var nx = 0.0;
    var ny = select(1.0, -1.0, y < 0.0);
    var edge = abs(y) - radius;
    if x < 0.0 {
        if round_start {
            let dist = length(vec2<f32>(x, y));
            if dist == 0.0 {
                return 1.0;
            }
            nx = x / dist;
            ny = y / dist;
            edge = dist - radius;
        } else if -x > edge {
            edge = -x;
            nx = -1.0;
            ny = 0.0;
        }
    } else if x > seg_len {
        if round_end {
            let along = x - seg_len;
            let dist = length(vec2<f32>(along, y));
            if dist == 0.0 {
                return 1.0;
            }
            nx = along / dist;
            ny = y / dist;
            edge = dist - radius;
        } else if x - seg_len > edge {
            edge = x - seg_len;
            nx = 1.0;
            ny = 0.0;
        }
    }
    return stroke_cdf(-edge, nx * dx.x + ny * dx.y, nx * dy.x + ny * dy.y);
}

fn stroke_coverage(
    x: f32,
    y: f32,
    seg_len: f32,
    radius: f32,
    direction: vec2<f32>,
    round_start: bool,
    round_end: bool,
) -> f32 {
    if radius <= 0.0 || (seg_len <= 0.0 && !round_start && !round_end) {
        return 0.0;
    }
    let dx = vec2<f32>(direction.x, -direction.y);
    let dy = vec2<f32>(direction.y, direction.x);
    let extent = 0.5 * (abs(direction.x) + abs(direction.y));
    if abs(y) >= radius + extent {
        return 0.0;
    }
    if !round_start && x <= -extent {
        return 0.0;
    }
    if !round_end && x >= seg_len + extent {
        return 0.0;
    }
    // Whole pixel lies between the segment ends: integrate an infinite strip.
    if x >= extent && x <= seg_len - extent {
        return clamp(
            stroke_cdf(radius - y, dx.y, dy.y) - stroke_cdf(-radius - y, dx.y, dy.y),
            0.0,
            1.0,
        );
    }
    let near_round_start = round_start && x < extent;
    let near_round_end = round_end && x > seg_len - extent;
    if near_round_start || near_round_end {
        let closest_x = clamp(x, 0.0, seg_len);
        let dist = length(vec2<f32>(x - closest_x, y));
        if dist >= radius + PIXEL_RADIUS {
            return 0.0;
        }
        if dist + PIXEL_RADIUS <= radius && (round_start || x >= extent) && (round_end || x <= seg_len - extent) {
            return 1.0;
        }
        // At huge radii the boundary is locally flat; avoid f32 sector cancellation.
        if radius > 128.0 * PIXEL_RADIUS {
            return stroke_flat_coverage(x, y, seg_len, radius, dx, dy, round_start, round_end);
        }
    }
    let left = clamp(-x, -extent, extent);
    let right = clamp(seg_len - x, -extent, extent);
    let bottom = clamp(-radius - y, -extent, extent);
    let top = clamp(radius - y, -extent, extent);
    var area = 0.0;
    if right > left && top > bottom {
        let a = stroke_pixel_point(vec2<f32>(left, bottom), dx, dy);
        let b = stroke_pixel_point(vec2<f32>(right, bottom), dx, dy);
        let c = stroke_pixel_point(vec2<f32>(right, top), dx, dy);
        let d = stroke_pixel_point(vec2<f32>(left, top), dx, dy);
        area = abs(
            stroke_line_area(a, b)
                + stroke_line_area(b, c)
                + stroke_line_area(c, d)
                + stroke_line_area(d, a),
        );
    }
    if round_start {
        area += stroke_cap_area(vec2<f32>(-x, -y), radius, -1.0, dx, dy, extent);
    }
    if round_end {
        area += stroke_cap_area(vec2<f32>(seg_len - x, -y), radius, 1.0, dx, dy, extent);
    }
    return clamp(area, 0.0, 1.0);
}

fn stroke_color(in: VectorOut) -> vec4<f32> {
    let coverage = stroke_coverage(
        in.local.x,
        in.local.y,
        in.length_half_width.x,
        in.length_half_width.y,
        in.direction,
        (in.flags & BUTT_START) == 0u,
        (in.flags & BUTT_END) == 0u,
    );
    return in.color * coverage;
}

fn glyph_color(entry_index: u32, local: vec2<f32>, duv: vec2<f32>, color: vec4<f32>) -> vec4<f32> {
    let entry = glyph_entries[entry_index];
    let uv = entry.uv_min + local * entry.uv_size;
    let uv_min = entry.uv_clamp_min;
    let uv_max = entry.uv_clamp_max;
    let atlas_size = vec2<f32>(textureDimensions(glyph_atlas, 0));
    let dtex = duv * atlas_size;
    let bias = 0.4204482; // exp2(-1.25)
    let mip_cap = min(1.0, 8.0 / max(max(dtex.x, dtex.y) * bias, 1e-6));
    let grad_scale = bias * mip_cap;
    let grad_x = vec2<f32>(duv.x * grad_scale, 0.0);
    let grad_y = vec2<f32>(0.0, duv.y * grad_scale);
    let tap_x = vec2<f32>(duv.x * 0.33, 0.0);
    let tap_y = vec2<f32>(0.0, duv.y * 0.33);
    let coverage = (1.0 / 3.0)
        * textureSampleGrad(glyph_atlas, glyph_sampler, clamp(uv, uv_min, uv_max), grad_x, grad_y).r
        + (1.0 / 6.0) * (
            textureSampleGrad(glyph_atlas, glyph_sampler, clamp(uv - tap_x - tap_y, uv_min, uv_max), grad_x, grad_y).r
            + textureSampleGrad(glyph_atlas, glyph_sampler, clamp(uv - tap_x + tap_y, uv_min, uv_max), grad_x, grad_y).r
            + textureSampleGrad(glyph_atlas, glyph_sampler, clamp(uv + tap_x - tap_y, uv_min, uv_max), grad_x, grad_y).r
            + textureSampleGrad(glyph_atlas, glyph_sampler, clamp(uv + tap_x + tap_y, uv_min, uv_max), grad_x, grad_y).r
        );
    return color * coverage;
}

@fragment
fn fs_vector(in: VectorOut) -> @location(0) vec4<f32> {
    let clip_node = in.flags >> CLIP_SHIFT;
    var clip = 1.0;
    if clip_node != NO_CLIP {
        clip = clip_coverage(clip_node, to_page(in.position.xy), 1.0 / camera.scale);
        if clip <= 0.0 {
            return vec4<f32>(0.0);
        }
    }
    var color: vec4<f32>;
    if (in.flags & FILL) != 0u {
        color = fill_color(in.path, in.local, in.length_half_width);
    } else if (in.flags & GLYPH) != 0u {
        color = glyph_color(in.path, in.local, in.length_half_width, in.color);
    } else {
        color = stroke_color(in);
    }
    // No discard: a shader that may discard runs before the stencil test
    // on many GPUs; a transparent premultiplied color blends to nothing.
    return color * (clip * camera.opacity);
}

// Raster layers: premultiplied MuPDF pixmaps on a page-space quad.
// `instance_index` carries `clip_node + 1` (0 = unclipped).

@group(2) @binding(0) var layer_texture: texture_2d<f32>;
@group(2) @binding(1) var layer_sampler: sampler;

struct LayerOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) clip_node: u32,
}

@vertex
fn vs_layer(
    @builtin(instance_index) instance: u32,
    @location(0) position: vec2<f32>,
    @location(1) uv: vec2<f32>,
) -> LayerOut {
    var out: LayerOut;
    out.position = to_clip(to_pixels(position));
    out.uv = uv;
    out.clip_node = instance;
    return out;
}

@fragment
fn fs_layer(in: LayerOut) -> @location(0) vec4<f32> {
    var color = textureSample(layer_texture, layer_sampler, in.uv);
    if in.clip_node != 0u {
        color *= clip_coverage(in.clip_node - 1u, to_page(in.position.xy), 1.0 / camera.scale);
    }
    return color * camera.opacity;
}

// Reveal marks: clip-space triangles that only write the stencil.

@vertex
fn vs_mark(@location(0) position: vec2<f32>) -> @builtin(position) vec4<f32> {
    return vec4<f32>(position, 0.0, 1.0);
}

@fragment
fn fs_mark() -> @location(0) vec4<f32> {
    return vec4<f32>(0.0);
}
