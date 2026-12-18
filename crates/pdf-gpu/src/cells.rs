//! Multi-level 2D cell index over flattened closed-path edges (adapted from
//! HEPR's `vectorCellIndex.ts`, simplified for linear [`CoverageSegment`]s).
//!
//! Used when horizontal banding exceeds `MAX_BAND_SEGMENTS` (for example a
//! comb of vertical teeth or a dense clip polygon). Each level is a grid of
//! power-of-two square cells. Segments are split at column boundaries so each
//! piece lies inside one column; all geometry strictly right of a column
//! telescopes into signed vertical endpoint closures `(y, weight)` where a
//! piece start contributes `-1` and a piece end contributes `+1`. Closures
//! below a cell's rows fold into a single entry at [`CELL_CLOSURE_BELOW`], and
//! closures above are omitted (because a closed path's weights sum to zero).
//!
//! Layout inside the packed `[u32; 4]` storage buffer:
//! - Header at `header`: `[first_level, level_count, cell_size.to_bits(), level_step]`
//! - Level at `first_level + l` (finest first): `[first_cell, columns, rows, 0]`
//! - Cell at `first_cell + row * columns + col`:
//!   `[first_piece, piece_count, first_closure_pair, closure_pair_count]`
//! - Closure pair at `first_closure_pair + i`:
//!   `[y0.to_bits(), w0.to_bits(), y1.to_bits(), w1.to_bits()]`

use glyphst_pdf::vector::PageRect;

use crate::prepare::CoverageSegment;

/// Where closures below a cell's row range fold into a single summed weight.
pub const CELL_CLOSURE_BELOW: f32 = -1e30;
/// Refinement stops once occupied cells average at most this many pieces.
const TARGET_PIECES_PER_CELL: f64 = 12.0;
/// 4× cell-size ratio between levels (`2^2`), matching HEPR's store default.
const LEVEL_STEP: u32 = 2;
/// Maximum `[u32; 4]` records (16 bytes each) one path's cell index may use.
pub const MAX_PATH_CELL_RECORDS: usize = 262_144;
/// Reject an index whose finest level still packs more than this many records
/// into a single cell (e.g. thousands of degenerate edges on one point).
const MAX_FINEST_CELL_WORK: usize = 256;

struct CellLevel {
    columns: u32,
    rows: u32,
    /// Per cell: `[first_piece, piece_count, first_closure_pair, closure_pair_count]`.
    cells: Vec<[u32; 4]>,
    pieces: Vec<CoverageSegment>,
    /// Packed pairs `[y0, w0, y1, w1]`.
    closures: Vec<[u32; 4]>,
    max_cell_work: usize,
}

/// A built multi-level 2D cell index ready to append to level storage buffers.
pub struct BuiltCellIndex {
    cell_size: f32,
    level_step: u32,
    levels: Vec<CellLevel>,
}

impl BuiltCellIndex {
    /// Appends pieces to `out_segments` and packed records to `out_data`,
    /// returning the header index inside `out_data`.
    pub fn write_into(
        self,
        out_segments: &mut Vec<CoverageSegment>,
        out_data: &mut Vec<[u32; 4]>,
    ) -> u32 {
        let header = out_data.len() as u32;
        let first_level = header + 1;
        let level_count = self.levels.len() as u32;
        out_data.push([
            first_level,
            level_count,
            self.cell_size.to_bits(),
            self.level_step,
        ]);
        // Reserve level descriptors contiguously right after the header.
        out_data.resize(out_data.len() + self.levels.len(), [0; 4]);
        for (idx, level) in self.levels.into_iter().enumerate() {
            let piece_base = out_segments.len() as u32;
            out_segments.extend_from_slice(&level.pieces);
            let first_cell = out_data.len() as u32;
            let closure_base = first_cell + level.cells.len() as u32;
            out_data[first_level as usize + idx] = [first_cell, level.columns, level.rows, 0];
            for [fp, pc, fc, cc] in level.cells {
                out_data.push([piece_base + fp, pc, closure_base + fc, cc]);
            }
            out_data.extend_from_slice(&level.closures);
        }
        header
    }
}

/// Builds a multi-level 2D cell index for closed non-horizontal `segments`
/// bounded by `bounds`, fitting within `max_records` 16-byte slots across
/// headers, levels, cells, pieces, and closure pairs.
pub fn build_cell_index(
    segments: &[CoverageSegment],
    bounds: PageRect,
    max_records: usize,
) -> Option<BuiltCellIndex> {
    let budget = max_records.min(MAX_PATH_CELL_RECORDS);
    if segments.is_empty() || budget < 4 {
        return None;
    }
    let [min_x, min_y, max_x, max_y] = bounds;
    let width = max_x - min_x;
    let height = max_y - min_y;
    let extent = width.max(height);
    if !extent.is_finite() || extent <= 0.0 || !min_x.is_finite() || !min_y.is_finite() {
        return None;
    }
    let top = 2.0f64.powi(f64::from(extent).log2().ceil() as i32);
    if !top.is_finite() || top <= 0.0 {
        return None;
    }
    let min_cell = f64::from(min_x.abs().max(min_y.abs()).max(extent)) * 2.0f64.powi(-20);

    let mut levels: Vec<CellLevel> = Vec::new();
    let mut used_records = 1usize; // header
    let mut finest_size = top as f32;
    let mut prev_work = f64::INFINITY;
    let mut prev_pieces = 0usize;

    let mut depth = LEVEL_STEP;
    loop {
        let size_f64 = top / 2.0f64.powi(depth as i32);
        let size = size_f64 as f32;
        if !size.is_finite() || f64::from(size) != size_f64 || size_f64 < min_cell {
            break;
        }
        let columns = (f64::from(width) / size_f64).ceil().max(1.0) as usize;
        let rows = (f64::from(height) / size_f64).ceil().max(1.0) as usize;
        let Some(cell_count) = columns.checked_mul(rows) else {
            break;
        };
        let remaining = budget.saturating_sub(used_records + 1);
        if cell_count == 0 || cell_count > remaining {
            break;
        }
        let Some(level) = build_level(segments, min_x, min_y, size, columns, rows, remaining)
        else {
            break;
        };
        let level_pieces = level.pieces.len();
        let level_records = 1 + cell_count + level_pieces + level.closures.len();
        let mut occupied = 0usize;
        let mut work_sum = 0usize;
        for cell in &level.cells {
            let w = cell[1] as usize + 2 * cell[3] as usize;
            if w > 0 {
                occupied += 1;
                work_sum += w;
            }
        }
        let avg_work = if occupied > 0 {
            work_sum as f64 / occupied as f64
        } else {
            0.0
        };
        if !levels.is_empty()
            && avg_work >= prev_work
            && level_pieces >= prev_pieces * (1usize << LEVEL_STEP)
        {
            break;
        }
        used_records += level_records;
        finest_size = size;
        prev_work = avg_work;
        prev_pieces = level_pieces;
        levels.insert(0, level);
        if occupied == 0 || (level_pieces as f64 / occupied as f64) <= TARGET_PIECES_PER_CELL {
            break;
        }
        depth += LEVEL_STEP;
    }

    let finest = levels.first()?;
    if finest.max_cell_work > MAX_FINEST_CELL_WORK {
        return None;
    }
    Some(BuiltCellIndex {
        cell_size: finest_size,
        level_step: LEVEL_STEP,
        levels,
    })
}

#[inline]
fn canonical_f32(value: f32) -> f32 {
    if value == 0.0 { 0.0 } else { value }
}

fn build_level(
    segments: &[CoverageSegment],
    origin_x: f32,
    origin_y: f32,
    size: f32,
    columns: usize,
    rows: usize,
    max_records: usize,
) -> Option<CellLevel> {
    let cell_count = columns * rows;
    let max_pieces = max_records.checked_sub(cell_count)?;
    let origin_x64 = f64::from(origin_x);
    let size64 = f64::from(size);
    let edge_x = |col: usize| origin_x + col as f32 * size;
    let edge_y = |row: usize| origin_y + row as f32 * size;
    let col_of = |x: f64| {
        ((x - origin_x64) / size64)
            .floor()
            .clamp(0.0, (columns - 1) as f64) as usize
    };
    let row_of = |y: f32| {
        ((y - origin_y) / size)
            .floor()
            .clamp(0.0, (rows - 1) as f32) as usize
    };

    let mut raw_pieces: Vec<(CoverageSegment, usize)> = Vec::with_capacity(segments.len());
    let mut splits: Vec<(f64, f32)> = Vec::new();
    for seg in segments {
        let [x0, y0] = seg.p0;
        let [x1, y1] = seg.p1;
        if y0 == y1 {
            continue;
        }
        let low = x0.min(x1);
        let high = x0.max(x1);
        if columns == 1
            || ((f64::from(low) - origin_x64) / size64).floor()
                == ((f64::from(high) - origin_x64) / size64).floor()
        {
            if raw_pieces.len() >= max_pieces {
                return None;
            }
            let col = col_of(0.5 * (f64::from(x0) + f64::from(x1)));
            raw_pieces.push((*seg, col));
            continue;
        }
        splits.clear();
        let first = (((f64::from(low) - origin_x64) / size64).ceil() as isize - 1).max(1) as usize;
        let last = (((f64::from(high) - origin_x64) / size64).floor() as isize + 1)
            .min(columns as isize - 1) as usize;
        let dx = f64::from(x1) - f64::from(x0);
        for col in first..=last {
            let x = edge_x(col);
            if x > low && x < high {
                let t = (f64::from(x) - f64::from(x0)) / dx;
                if t > 1e-9 && t < 1.0 - 1e-9 {
                    splits.push((t, x));
                }
            }
        }
        if splits.is_empty() {
            if raw_pieces.len() >= max_pieces {
                return None;
            }
            let col = col_of(0.5 * (f64::from(x0) + f64::from(x1)));
            raw_pieces.push((*seg, col));
            continue;
        }
        splits.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut prev_t = 0.0;
        let mut prev_x = x0;
        let mut prev_y = y0;
        let dy = f64::from(y1) - f64::from(y0);
        for &(t, x) in &splits {
            if t - prev_t < 1e-9 {
                continue;
            }
            let y = canonical_f32((f64::from(y0) + t * dy) as f32);
            if prev_y != y {
                if raw_pieces.len() >= max_pieces {
                    return None;
                }
                let col = col_of(0.5 * (f64::from(prev_x) + f64::from(x)));
                raw_pieces.push((
                    CoverageSegment {
                        p0: [prev_x, prev_y],
                        p1: [x, y],
                    },
                    col,
                ));
            }
            prev_t = t;
            prev_x = x;
            prev_y = y;
        }
        if prev_y != y1 {
            if raw_pieces.len() >= max_pieces {
                return None;
            }
            let col = col_of(0.5 * (f64::from(prev_x) + f64::from(x1)));
            raw_pieces.push((
                CoverageSegment {
                    p0: [prev_x, prev_y],
                    p1: [x1, y1],
                },
                col,
            ));
        }
    }

    // Counting-sort pieces by column.
    let piece_count = raw_pieces.len();
    let mut col_start = vec![0usize; columns + 1];
    for &(_, col) in &raw_pieces {
        col_start[col + 1] += 1;
    }
    for col in 0..columns {
        col_start[col + 1] += col_start[col];
    }
    let mut by_col = vec![0usize; piece_count];
    let mut cursor = col_start[..columns].to_vec();
    for (idx, &(_, col)) in raw_pieces.iter().enumerate() {
        by_col[cursor[col]] = idx;
        cursor[col] += 1;
    }

    // Accumulate net endpoint weights right-to-left across columns.
    // Using an index into `weight_lists` shares identical lists across empty columns.
    let mut weight_lists: Vec<Vec<(f32, i32)>> = vec![Vec::new()];
    let mut right_list = vec![0usize; columns];
    let mut retained = 0usize;
    let mut starts: Vec<f32> = Vec::new();
    let mut ends: Vec<f32> = Vec::new();
    for col in (1..columns).rev() {
        let slice = &by_col[col_start[col]..col_start[col + 1]];
        starts.clear();
        ends.clear();
        starts.reserve(slice.len());
        ends.reserve(slice.len());
        for &idx in slice {
            let seg = raw_pieces[idx].0;
            starts.push(canonical_f32(seg.p0[1]));
            ends.push(canonical_f32(seg.p1[1]));
        }
        starts.sort_by(f32::total_cmp);
        ends.sort_by(f32::total_cmp);
        let residue = net_weights(&starts, &ends);
        let prev_id = right_list[col];
        if residue.is_empty() {
            right_list[col - 1] = prev_id;
        } else {
            let merged = merge_weights(&weight_lists[prev_id], &residue);
            retained += merged.len();
            if retained > 2 * max_records {
                return None;
            }
            let new_id = weight_lists.len();
            weight_lists.push(merged);
            right_list[col - 1] = new_id;
        }
    }

    // Bin pieces into (row, column) cells with rounding margin.
    let margin = (origin_y.abs() + rows as f32 * size) * 2.0f32.powi(-18);
    let mut piece_rows = Vec::with_capacity(piece_count);
    let mut cell_start = vec![0usize; cell_count + 1];
    let mut duplicated = 0usize;
    for &(seg, col) in &raw_pieces {
        let lo = seg.p0[1].min(seg.p1[1]);
        let hi = seg.p0[1].max(seg.p1[1]);
        let first = row_of(lo - margin);
        let last = row_of(hi + margin);
        duplicated += last - first + 1;
        if duplicated > max_pieces {
            return None;
        }
        piece_rows.push((first, last));
        for row in first..=last {
            cell_start[row * columns + col + 1] += 1;
        }
    }
    for cell in 0..cell_count {
        cell_start[cell + 1] += cell_start[cell];
    }
    let mut pieces = vec![
        CoverageSegment {
            p0: [0.0; 2],
            p1: [0.0; 2],
        };
        cell_start[cell_count]
    ];
    let mut fill = cell_start[..cell_count].to_vec();
    for &idx in &by_col {
        let (seg, col) = raw_pieces[idx];
        let (first, last) = piece_rows[idx];
        for row in first..=last {
            let c = row * columns + col;
            pieces[fill[c]] = seg;
            fill[c] += 1;
        }
    }

    let max_closure_pairs = max_records.saturating_sub(cell_count + duplicated);
    let mut closures: Vec<[u32; 4]> = Vec::new();
    let mut cells = vec![[0u32; 4]; cell_count];
    let mut max_cell_work = 0usize;
    let mut cell_closures: Vec<(f32, f32)> = Vec::new();

    for row in 0..rows {
        let low = if row == 0 {
            f32::NEG_INFINITY
        } else {
            edge_y(row) - margin
        };
        let high = if row == rows - 1 {
            f32::INFINITY
        } else {
            edge_y(row + 1) + margin
        };
        for col in 0..columns {
            let cell = row * columns + col;
            let fp = cell_start[cell] as u32;
            let pc = (cell_start[cell + 1] - cell_start[cell]) as u32;
            let list = &weight_lists[right_list[col]];
            let first = list.partition_point(|&(y, _)| y < low);
            let last = list.partition_point(|&(y, _)| y < high);
            let below: i32 = list[..first].iter().map(|&(_, w)| w).sum();
            cell_closures.clear();
            if below != 0 {
                cell_closures.push((CELL_CLOSURE_BELOW, below as f32));
            }
            for &(y, w) in &list[first..last] {
                cell_closures.push((y, w as f32));
            }
            let fc = closures.len() as u32;
            let cc = cell_closures.len().div_ceil(2);
            if closures.len() + cc > max_closure_pairs {
                return None;
            }
            for pair in cell_closures.chunks(2) {
                let (y0, w0) = pair[0];
                let (y1, w1) = pair.get(1).copied().unwrap_or((0.0, 0.0));
                closures.push([y0.to_bits(), w0.to_bits(), y1.to_bits(), w1.to_bits()]);
            }
            cells[cell] = [fp, pc, fc, cc as u32];
            max_cell_work = max_cell_work.max(pc as usize + cc * 2);
        }
    }

    Some(CellLevel {
        columns: columns as u32,
        rows: rows as u32,
        cells,
        pieces,
        closures,
        max_cell_work,
    })
}

fn net_weights(starts: &[f32], ends: &[f32]) -> Vec<(f32, i32)> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < starts.len() || j < ends.len() {
        let y = if j >= ends.len() || (i < starts.len() && starts[i] < ends[j]) {
            starts[i]
        } else {
            ends[j]
        };
        let mut weight = 0i32;
        while i < starts.len() && starts[i] == y {
            weight -= 1;
            i += 1;
        }
        while j < ends.len() && ends[j] == y {
            weight += 1;
            j += 1;
        }
        if weight != 0 {
            out.push((y, weight));
        }
    }
    out
}

fn merge_weights(a: &[(f32, i32)], b: &[(f32, i32)]) -> Vec<(f32, i32)> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        let (y, weight) = if j >= b.len() || (i < a.len() && a[i].0 < b[j].0) {
            let v = a[i];
            i += 1;
            v
        } else if i >= a.len() || b[j].0 < a[i].0 {
            let v = b[j];
            j += 1;
            v
        } else {
            let v = (a[i].0, a[i].1 + b[j].1);
            i += 1;
            j += 1;
            v
        };
        if weight != 0 {
            out.push((y, weight));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brute_winding(segments: &[CoverageSegment], px: f32, py: f32) -> i32 {
        let mut w = 0;
        for s in segments {
            if (s.p0[1] > py) != (s.p1[1] > py) {
                let x = s.p0[0] + (py - s.p0[1]) / (s.p1[1] - s.p0[1]) * (s.p1[0] - s.p0[0]);
                if x > px {
                    w += if s.p1[1] > s.p0[1] { 1 } else { -1 };
                }
            }
        }
        w
    }

    fn cell_winding(
        header: u32,
        bounds: PageRect,
        segments: &[CoverageSegment],
        data: &[[u32; 4]],
        px: f32,
        py: f32,
    ) -> i32 {
        let [first_level, _count, size_bits, _step] = data[header as usize];
        let size = f32::from_bits(size_bits);
        let [first_cell, cols, rows, _] = data[first_level as usize];
        let col = ((px - bounds[0]) / size)
            .floor()
            .clamp(0.0, (cols - 1) as f32) as u32;
        let row = ((py - bounds[1]) / size)
            .floor()
            .clamp(0.0, (rows - 1) as f32) as u32;
        let [fp, pc, fc, cc] = data[(first_cell + row * cols + col) as usize];
        let mut w = 0i32;
        for s in &segments[fp as usize..(fp + pc) as usize] {
            if (s.p0[1] > py) != (s.p1[1] > py) {
                let x = s.p0[0] + (py - s.p0[1]) / (s.p1[1] - s.p0[1]) * (s.p1[0] - s.p0[0]);
                if x > px {
                    w += if s.p1[1] > s.p0[1] { 1 } else { -1 };
                }
            }
        }
        for pair in &data[fc as usize..(fc + cc) as usize] {
            let y0 = f32::from_bits(pair[0]);
            let w0 = f32::from_bits(pair[1]) as i32;
            let y1 = f32::from_bits(pair[2]);
            let w1 = f32::from_bits(pair[3]) as i32;
            if y0 <= py {
                w -= w0;
            }
            if y1 <= py {
                w -= w1;
            }
        }
        w
    }

    #[test]
    fn cell_index_matches_brute_force_winding_on_comb_and_diagonal() {
        let mut pts = Vec::new();
        for tooth in 0..80 {
            let x = tooth as f32 * 2.0;
            pts.extend([[x, 0.0], [x, 12.0], [x + 1.0, 12.0], [x + 1.0, 0.0]]);
        }
        let mut segs = Vec::new();
        for i in 0..pts.len() {
            let p0 = pts[i];
            let p1 = pts[(i + 1) % pts.len()];
            if p0[1] != p1[1] {
                segs.push(CoverageSegment { p0, p1 });
            }
        }
        let bounds = [0.0, 0.0, 159.0, 12.0];
        let built = build_cell_index(&segs, bounds, MAX_PATH_CELL_RECORDS).expect("cell index");
        let mut out_segs = Vec::new();
        let mut out_data = Vec::new();
        let header = built.write_into(&mut out_segs, &mut out_data);
        for iy in -2..15 {
            let py = iy as f32 + 0.37;
            for ix in -2..162 {
                let px = ix as f32 + 0.5;
                assert_eq!(
                    cell_winding(header, bounds, &out_segs, &out_data, px, py),
                    brute_winding(&segs, px, py),
                    "mismatch at ({px}, {py})"
                );
            }
        }
    }
}
