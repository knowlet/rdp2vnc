//! Damage-aware presentation of a complete immutable VNC snapshot.
use crate::{
    framebuffer::{Snapshot, TILE_SIZE},
    viewport::{Rect, Viewport},
};
use ironrdp_server::{BitmapUpdate, PixelFormat};
use std::{
    collections::BTreeMap,
    num::{NonZeroU16, NonZeroUsize},
    sync::Arc,
};

/// State is per RDP session. Comparing complete snapshots, rather than trusting
/// the last RFB message's damage list, also handles skipped watch publications.
#[derive(Default)]
pub struct Renderer {
    previous: Option<Arc<Snapshot>>,
    viewport: Option<Viewport>,
}

impl Renderer {
    pub fn new() -> Self {
        Self::default()
    }

    /// The caller must drain this bounded batch before rendering another frame.
    /// Reset the renderer after discarding a batch (for example on RDP resize).
    pub fn render(&mut self, frame: Arc<Snapshot>, viewport: Viewport) -> Vec<BitmapUpdate> {
        assert_eq!(
            (frame.width, frame.height),
            (viewport.source_width, viewport.source_height)
        );
        let full = self.viewport != Some(viewport) || self.previous.is_none();
        let regions = if full {
            // Paint the complete canvas, including black bars left by the old
            // layout. The aligned regions below also support odd canvas widths.
            vec![Rect {
                x: 0,
                y: 0,
                width: viewport.canvas_width,
                height: viewport.canvas_height,
            }]
        } else {
            let previous = self.previous.as_ref().expect("previous frame");
            damage_regions(&frame, previous)
                .into_iter()
                .filter_map(|rect| viewport.source_rect_to_output(rect))
                .collect()
        };
        let updates: Vec<_> = regions
            .into_iter()
            .flat_map(|rect| split_complete_canvas(rect, viewport).into_iter().flatten())
            .flat_map(|rect| {
                align_width(rect, viewport.canvas_width)
                    .into_iter()
                    .flatten()
            })
            // Horizontal padding can itself turn a narrow picture occupying
            // the whole height into a complete-canvas rectangle.
            .flat_map(|rect| split_complete_canvas(rect, viewport).into_iter().flatten())
            .map(|rect| bitmap(&frame, viewport, rect))
            .collect();
        tracing::debug!(
            rectangles = updates.len(),
            pixels = updates
                .iter()
                .map(|b| usize::from(b.width.get()) * usize::from(b.height.get()))
                .sum::<usize>(),
            canvas_width = viewport.canvas_width,
            canvas_height = viewport.canvas_height,
            full,
            "RDP presentation batch"
        );
        self.previous = Some(frame);
        self.viewport = Some(viewport);
        updates
    }
}

/// Renderer already retains complete snapshots and supplies damage. Avoid
/// activating the pinned IronRDP encoder's redundant full-desktop diff cache:
/// it initializes only when it receives one bitmap covering the whole canvas.
/// Besides saving that scan/copy, this avoids its legacy RDP6 path dropping the
/// final row of internally generated, minimally sized strided sub-bitmaps.
/// Horizontal bands preserve packed, zero-copy slices of native full frames.
fn split_complete_canvas(rect: Rect, viewport: Viewport) -> [Option<Rect>; 2] {
    if (rect.x, rect.y, rect.width, rect.height)
        != (0, 0, viewport.canvas_width, viewport.canvas_height)
    {
        return [Some(rect), None];
    }
    if rect.height > 1 {
        let height = rect.height / 2;
        [
            Some(Rect { height, ..rect }),
            Some(Rect {
                y: height,
                height: rect.height - height,
                ..rect
            }),
        ]
    } else if rect.width >= 8 {
        let width = (rect.width / 2 / 4 * 4).max(4);
        [
            Some(Rect { width, ..rect }),
            Some(Rect {
                x: width,
                width: rect.width - width,
                ..rect
            }),
        ]
    } else {
        // Tiny one-row fixtures cannot contain a meaningful 64-pixel diff
        // subregion. Real RDP canvases are at least 200 pixels tall.
        [Some(rect), None]
    }
}

/// The pinned legacy RDP6 encoder requires each bitmap width to be divisible
/// by four. Expand within the canvas, repainting authoritative neighboring
/// pixels. When the canvas itself has a remainder, an overlapping four-pixel
/// tail covers its right edge without changing the negotiated resolution.
fn align_width(rect: Rect, canvas_width: u16) -> [Option<Rect>; 2] {
    if canvas_width < 4 {
        // Retain support for generic tiny images used in geometry tests; an
        // actual RDP client canvas is at least 200 pixels wide.
        return [Some(rect), None];
    }
    let width = rect.width.div_ceil(4) * 4;
    if width <= canvas_width {
        [
            Some(Rect {
                x: rect.x.min(canvas_width - width),
                width,
                ..rect
            }),
            None,
        ]
    } else {
        [
            Some(Rect {
                width: rect.width / 4 * 4,
                ..rect
            }),
            Some(Rect {
                x: rect.x + rect.width - 4,
                width: 4,
                ..rect
            }),
        ]
    }
}

fn damage_regions(frame: &Snapshot, previous: &Snapshot) -> Vec<Rect> {
    if Arc::ptr_eq(&frame.tiles, &previous.tiles) {
        return Vec::new();
    }
    if (frame.width, frame.height) != (previous.width, previous.height) {
        return vec![Rect {
            x: 0,
            y: 0,
            width: frame.width,
            height: frame.height,
        }];
    }
    let columns = usize::from(frame.width.div_ceil(TILE_SIZE));
    let mut regions: Vec<Rect> = Vec::new();
    let mut prior_row = BTreeMap::<(u16, u16), usize>::new();
    let mut changed_pixels = 0usize;
    for (row, tiles) in frame.tiles.chunks(columns).enumerate() {
        let mut column = 0;
        let mut current_row = BTreeMap::new();
        while column < tiles.len() {
            if Arc::ptr_eq(&tiles[column], &previous.tiles[row * columns + column]) {
                column += 1;
                continue;
            }
            let first = &tiles[column];
            let mut width = first.width;
            column += 1;
            while column < tiles.len()
                && !Arc::ptr_eq(&tiles[column], &previous.tiles[row * columns + column])
            {
                width += tiles[column].width;
                column += 1;
            }
            changed_pixels += usize::from(width) * usize::from(first.height);
            let key = (first.x, width);
            let index = if let Some(&index) = prior_row.get(&key) {
                regions[index].height += first.height;
                index
            } else {
                regions.push(Rect {
                    x: first.x,
                    y: first.y,
                    width,
                    height: first.height,
                });
                regions.len() - 1
            };
            current_row.insert(key, index);
        }
        prior_row = current_row;
    }
    let full = Rect {
        x: 0,
        y: 0,
        width: frame.width,
        height: frame.height,
    };
    if changed_pixels * 2 > usize::from(full.width) * usize::from(full.height) {
        // The framebuffer already publishes dense motion in a contiguous buffer.
        return vec![full];
    }
    if regions.len() > MAX_DAMAGE_REGIONS {
        compact_regions(&mut regions);
        // Adjacent bounding boxes may overlap. Compare the total pixels we'd
        // actually submit, including any overlap, not their geometric union.
        if regions.iter().copied().map(area).sum::<i64>() >= area(full) {
            return vec![full];
        }
    }
    regions
}

const MAX_DAMAGE_REGIONS: usize = 128;

fn area(rect: Rect) -> i64 {
    i64::from(rect.width) * i64::from(rect.height)
}

fn enclosing(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    Rect {
        x,
        y,
        width: (a.x + a.width).max(b.x + b.width) - x,
        height: (a.y + a.height).max(b.y + b.height) - y,
    }
}

/// Bound encoder submissions without turning the 129th isolated tile into a
/// full redraw. Regions start in scan order; prefer neighboring pairs that add
/// the fewest pixels. Merging disjoint pairs per pass avoids an all-pairs search.
fn compact_regions(regions: &mut Vec<Rect>) {
    while regions.len() > MAX_DAMAGE_REGIONS {
        let excess = regions.len() - MAX_DAMAGE_REGIONS;
        let mut pairs: Vec<_> = regions
            .windows(2)
            .enumerate()
            .map(|(i, pair)| {
                (
                    area(enclosing(pair[0], pair[1])) - area(pair[0]) - area(pair[1]),
                    i,
                )
            })
            .collect();
        pairs.sort_unstable();
        let mut merge = vec![false; regions.len()];
        let mut count = 0;
        for (_, i) in pairs {
            if (i == 0 || !merge[i - 1]) && !merge[i + 1] {
                merge[i] = true;
                count += 1;
                if count == excess {
                    break;
                }
            }
        }
        let mut out = 0;
        let mut i = 0;
        while i < regions.len() {
            regions[out] = if merge[i] {
                enclosing(regions[i], regions[i + 1])
            } else {
                regions[i]
            };
            i += if merge[i] { 2 } else { 1 };
            out += 1;
        }
        regions.truncate(out);
    }
}

fn bitmap(frame: &Snapshot, viewport: Viewport, rect: Rect) -> BitmapUpdate {
    let native = viewport.source_width == viewport.canvas_width
        && viewport.source_height == viewport.canvas_height;
    let tile = native.then(|| {
        let columns = usize::from(frame.width.div_ceil(TILE_SIZE));
        &frame.tiles[usize::from(rect.y / TILE_SIZE) * columns + usize::from(rect.x / TILE_SIZE)]
    });
    let contiguous = if native && rect.x == 0 && rect.width == frame.width {
        frame.contiguous.as_ref().map(|pixels| {
            let stride = usize::from(frame.width) * 4;
            let start = usize::from(rect.y) * stride;
            pixels.slice(start..start + usize::from(rect.height) * stride)
        })
    } else {
        None
    };
    let data = if let Some(pixels) = contiguous {
        pixels
    } else if let Some(tile) = tile.filter(|t| {
        (t.x, t.y, t.width, t.height) == (rect.x, rect.y, rect.width, rect.height)
            && t.stride == usize::from(t.width) * 4
    }) {
        tile.pixels.clone()
    } else if native {
        let mut pixels = vec![0; usize::from(rect.width) * usize::from(rect.height) * 4];
        // Copy rows from intersecting tiles, rather than doing a per-pixel
        // division/index calculation for the common unscaled desktop.
        for tile in frame.tiles.iter() {
            let left = rect.x.max(tile.x);
            let top = rect.y.max(tile.y);
            let right = (rect.x + rect.width).min(tile.x + tile.width);
            let bottom = (rect.y + rect.height).min(tile.y + tile.height);
            if left >= right || top >= bottom {
                continue;
            }
            let count = usize::from(right - left) * 4;
            for y in top..bottom {
                let src = usize::from(y - tile.y) * tile.stride + usize::from(left - tile.x) * 4;
                let dst = (usize::from(y - rect.y) * usize::from(rect.width)
                    + usize::from(left - rect.x))
                    * 4;
                pixels[dst..dst + count].copy_from_slice(&tile.pixels[src..src + count]);
            }
        }
        pixels.into()
    } else {
        let mut pixels = vec![0; usize::from(rect.width) * usize::from(rect.height) * 4];
        // Compute horizontal sampling once per region and vertical sampling
        // once per row. Full-screen scaling must not divide twice per pixel.
        let columns = usize::from(frame.width.div_ceil(TILE_SIZE));
        let horizontal: Vec<_> = (rect.x..rect.x + rect.width)
            .map(|x| {
                viewport
                    .sample_source(x, viewport.content.y)
                    .map(|(sx, _)| (usize::from(sx / TILE_SIZE), usize::from(sx % TILE_SIZE)))
            })
            .collect();
        for y in rect.y..rect.y + rect.height {
            let Some((_, sy)) = viewport.sample_source(viewport.content.x, y) else {
                continue;
            };
            let tile_row = usize::from(sy / TILE_SIZE) * columns;
            let local_y = usize::from(sy % TILE_SIZE);
            let start = usize::from(y - rect.y) * usize::from(rect.width) * 4;
            let row = &mut pixels[start..start + usize::from(rect.width) * 4];
            for (pixel, sample) in row.as_chunks_mut::<4>().0.iter_mut().zip(&horizontal) {
                let Some((column, local_x)) = sample else {
                    continue;
                };
                let tile = &frame.tiles[tile_row + column];
                let offset = local_y * tile.stride + local_x * 4;
                pixel.copy_from_slice(&tile.pixels[offset..offset + 4]);
            }
        }
        pixels.into()
    };
    BitmapUpdate {
        x: rect.x,
        y: rect.y,
        width: NonZeroU16::new(rect.width).expect("nonempty presentation region"),
        height: NonZeroU16::new(rect.height).expect("nonempty presentation region"),
        format: PixelFormat::BgrX32,
        data,
        stride: NonZeroUsize::new(usize::from(rect.width) * 4).expect("nonempty row"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framebuffer::Frame;

    fn apply(pixels: &mut [u8], width: u16, updates: Vec<BitmapUpdate>) {
        for update in updates {
            for y in 0..usize::from(update.height.get()) {
                let start =
                    ((usize::from(update.y) + y) * usize::from(width) + usize::from(update.x)) * 4;
                let bytes = usize::from(update.width.get()) * 4;
                pixels[start..start + bytes].copy_from_slice(
                    &update.data[y * update.stride.get()..y * update.stride.get() + bytes],
                );
            }
        }
    }

    #[test]
    fn aligned_rectangles_cover_damage_without_leaving_the_canvas() {
        for canvas_width in 4..=35 {
            for x in 0..canvas_width {
                for width in 1..=canvas_width - x {
                    let rect = Rect {
                        x,
                        y: 2,
                        width,
                        height: 5,
                    };
                    let aligned: Vec<_> = align_width(rect, canvas_width)
                        .into_iter()
                        .flatten()
                        .collect();
                    for part in &aligned {
                        assert!(part.width >= 4 && part.width.is_multiple_of(4));
                        assert!(part.x + part.width <= canvas_width);
                        assert_eq!((part.y, part.height), (rect.y, rect.height));
                    }
                    for changed_x in rect.x..rect.x + rect.width {
                        assert!(
                            aligned
                                .iter()
                                .any(|part| changed_x >= part.x && changed_x < part.x + part.width)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn alignment_cannot_enable_the_upstream_full_canvas_diff_cache() {
        for (source, canvas) in [((127, 200), (128, 200)), ((11, 1), (12, 1))] {
            let mut frame = Frame::new(source.0, source.1).unwrap();
            let viewport = Viewport::new(source, canvas).unwrap();
            let mut renderer = Renderer::new();
            let mut screen = vec![0; usize::from(canvas.0) * usize::from(canvas.1) * 4];
            apply(
                &mut screen,
                canvas.0,
                renderer.render(Arc::new(frame.snapshot()), viewport),
            );
            frame
                .fill(0, 0, source.0, source.1, [11, 22, 33, 0])
                .unwrap();
            let updates = renderer.render(Arc::new(frame.snapshot()), viewport);
            for update in &updates {
                assert!(update.width.get().is_multiple_of(4));
                assert_ne!(
                    (update.x, update.y, update.width.get(), update.height.get()),
                    (0, 0, canvas.0, canvas.1)
                );
            }
            apply(&mut screen, canvas.0, updates);
            for y in 0..canvas.1 {
                for x in 0..canvas.0 {
                    let expected = if viewport.sample_source(x, y).is_some() {
                        [11, 22, 33, 0]
                    } else {
                        [0; 4]
                    };
                    let start = (usize::from(y) * usize::from(canvas.0) + usize::from(x)) * 4;
                    assert_eq!(&screen[start..start + 4], &expected);
                }
            }
        }
    }

    #[test]
    fn odd_canvas_and_scaled_edge_damage_reconstruct_every_pixel() {
        for canvas in [(201, 399), (202, 300), (257, 193), (3, 7), (8, 1)] {
            let mut frame = Frame::new(257, 193).unwrap();
            frame.fill(0, 0, 257, 193, [11, 22, 33, 0]).unwrap();
            let viewport = Viewport::new((257, 193), canvas).unwrap();
            let mut renderer = Renderer::new();
            let mut screen = vec![99; usize::from(canvas.0) * usize::from(canvas.1) * 4];
            for change in [
                None,
                Some((256, 192, 1, 1)),
                Some((63, 60, 4, 7)),
                Some((249, 180, 8, 13)),
            ] {
                if let Some((x, y, width, height)) = change {
                    frame.fill(x, y, width, height, [44, 55, 66, 0]).unwrap();
                }
                let snapshot = Arc::new(frame.snapshot());
                let updates = renderer.render(snapshot.clone(), viewport);
                if change.is_none() && canvas.0 >= 4 && canvas.1 > 1 {
                    assert_eq!(
                        updates.len(),
                        4,
                        "two bands, each with an overlapping right-edge strip"
                    );
                }
                for update in &updates {
                    if canvas.0 >= 4 {
                        assert!(update.width.get().is_multiple_of(4));
                    }
                    assert!(update.x + update.width.get() <= canvas.0);
                    assert!(update.y + update.height.get() <= canvas.1);
                    assert_eq!(update.stride.get(), usize::from(update.width.get()) * 4);
                    assert_eq!(
                        update.data.len(),
                        update.stride.get() * usize::from(update.height.get())
                    );
                    assert_ne!(
                        (update.x, update.y, update.width.get(), update.height.get()),
                        (0, 0, canvas.0, canvas.1),
                        "a full-canvas bitmap would enable upstream strided diffs"
                    );
                }
                apply(&mut screen, canvas.0, updates);
                for y in 0..canvas.1 {
                    for x in 0..canvas.0 {
                        let expected = viewport
                            .sample_source(x, y)
                            .map_or([0; 4], |(sx, sy)| snapshot.pixel(sx, sy));
                        let start = (usize::from(y) * usize::from(canvas.0) + usize::from(x)) * 4;
                        assert_eq!(
                            &screen[start..start + 4],
                            &expected,
                            "canvas={canvas:?} change={change:?} at {x},{y}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn sparse_update_shares_storage_and_skipped_frames_reconstruct_exactly() {
        let mut frame = Frame::new(3024, 1964).unwrap();
        let viewport = Viewport::new((3024, 1964), (3024, 1964)).unwrap();
        let mut renderer = Renderer::new();
        let mut screen = vec![0; frame.pixels.len()];
        apply(
            &mut screen,
            frame.width,
            renderer.render(Arc::new(frame.snapshot()), viewport),
        );
        frame.fill(64, 64, 64, 64, [12, 34, 56, 0]).unwrap();
        let next = Arc::new(frame.snapshot());
        let updates = renderer.render(next.clone(), viewport);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].data.len(), 64 * 64 * 4);
        assert_eq!(updates[0].data.as_ptr(), next.tiles[49].pixels.as_ptr());
        apply(&mut screen, frame.width, updates);
        frame.fill(1900, 1700, 10, 10, [1, 2, 3, 0]).unwrap();
        let _skipped = frame.snapshot();
        frame.copy_rect(64, 64, 128, 128, 64, 64).unwrap();
        apply(
            &mut screen,
            frame.width,
            renderer.render(Arc::new(frame.snapshot()), viewport),
        );
        assert_eq!(screen, frame.pixels);
        assert!(
            renderer
                .render(Arc::new(frame.snapshot()), viewport)
                .is_empty()
        );
    }

    #[test]
    fn fragmented_damage_stays_bounded_without_a_129th_tile_full_redraw() {
        let (width, height) = (2048, 1152);
        let mut frame = Frame::new(width, height).unwrap();
        let viewport = Viewport::new((width, height), (width, height)).unwrap();
        let mut renderer = Renderer::new();
        let mut screen = vec![0; frame.pixels.len()];
        apply(
            &mut screen,
            width,
            renderer.render(Arc::new(frame.snapshot()), viewport),
        );

        let checkerboard: Vec<_> = (0..height / TILE_SIZE)
            .flat_map(|y| (0..width / TILE_SIZE).map(move |x| (x, y)))
            .filter(|(x, y)| (x + y) % 2 == 0)
            .collect();
        let tile_bytes = usize::from(TILE_SIZE).pow(2) * 4;
        for (count, color) in [(128, 1), (129, 2), (checkerboard.len(), 3)] {
            // Change all selected tiles again (not just the newly added one).
            for &(x, y) in &checkerboard[..count] {
                frame
                    .fill(
                        x * TILE_SIZE,
                        y * TILE_SIZE,
                        TILE_SIZE,
                        TILE_SIZE,
                        [color; 4],
                    )
                    .unwrap();
            }
            let updates = renderer.render(Arc::new(frame.snapshot()), viewport);
            let bytes: usize = updates.iter().map(|update| update.data.len()).sum();
            assert!(updates.len() <= MAX_DAMAGE_REGIONS);
            if count == 128 {
                assert_eq!(bytes, 128 * tile_bytes);
            } else if count == 129 {
                // One pair needs one unchanged tile between its two neighbors.
                assert_eq!(bytes, 130 * tile_bytes);
            } else {
                // Multiple compaction passes at exactly 50% dirty coverage.
                assert!(bytes < frame.pixels.len());
            }
            apply(&mut screen, width, updates);
            assert_eq!(screen, frame.pixels);
        }

        // Exceed 50%: the dense two-band path remains intact and reconstructs
        // the complete picture, including the interleaved unchanged squares.
        for &(x, y) in &checkerboard {
            frame
                .fill(x * TILE_SIZE, y * TILE_SIZE, TILE_SIZE, TILE_SIZE, [4; 4])
                .unwrap();
        }
        frame
            .fill(TILE_SIZE, 0, TILE_SIZE, TILE_SIZE, [5; 4])
            .unwrap();
        let updates = renderer.render(Arc::new(frame.snapshot()), viewport);
        assert_eq!(updates.len(), 2);
        assert_eq!(
            updates
                .iter()
                .map(|update| update.data.len())
                .sum::<usize>(),
            frame.pixels.len()
        );
        apply(&mut screen, width, updates);
        assert_eq!(screen, frame.pixels);
    }

    #[test]
    fn scaled_damage_matches_full_render_for_every_canvas_shape() {
        let mut renderer = Renderer::new();
        for size in [(400, 300), (201, 399), (612, 202), (257, 193)] {
            // Start each size with a fresh image so every patch changes pixels.
            // Reusing identical colors from the prior size would only exercise
            // no-op updates for the portrait and downscaled cases.
            let mut frame = Frame::new(257, 193).unwrap();
            let viewport = Viewport::new((257, 193), size).unwrap();
            let mut screen = vec![99; usize::from(size.0) * usize::from(size.1) * 4];
            apply(
                &mut screen,
                size.0,
                renderer.render(Arc::new(frame.snapshot()), viewport),
            );
            for (x, y, w, h, color) in [
                (63, 60, 4, 7, [11, 22, 33, 0]),
                (249, 180, 8, 13, [44, 55, 66, 0]),
                (0, 0, 1, 1, [77, 88, 99, 0]),
            ] {
                frame.fill(x, y, w, h, color).unwrap();
                let snapshot = Arc::new(frame.snapshot());
                apply(
                    &mut screen,
                    size.0,
                    renderer.render(snapshot.clone(), viewport),
                );
                let mut expected = vec![0; screen.len()];
                apply(
                    &mut expected,
                    size.0,
                    Renderer::new().render(snapshot, viewport),
                );
                assert_eq!(screen, expected, "size={size:?} patch={x},{y}");
            }
        }
    }

    #[test]
    fn source_aspect_change_clears_old_picture_on_the_same_canvas() {
        let canvas = (400, 300);
        let mut renderer = Renderer::new();
        let mut screen = vec![99; usize::from(canvas.0) * usize::from(canvas.1) * 4];
        for (source, color) in [
            ((320, 100), [11, 22, 33, 0]),
            ((100, 320), [44, 55, 66, 0]),
            ((400, 300), [77, 88, 99, 0]),
        ] {
            let mut frame = Frame::new(source.0, source.1).unwrap();
            frame.fill(0, 0, source.0, source.1, color).unwrap();
            let viewport = Viewport::new(source, canvas).unwrap();
            let updates = renderer.render(Arc::new(frame.snapshot()), viewport);
            assert_eq!(
                updates.len(),
                2,
                "source aspect changes require a full repaint in two bands"
            );
            assert_eq!(
                (
                    updates[0].x,
                    updates[0].y,
                    updates[0].width.get(),
                    updates[0].height.get()
                ),
                (0, 0, canvas.0, canvas.1 / 2)
            );
            assert_eq!(
                (
                    updates[1].x,
                    updates[1].y,
                    updates[1].width.get(),
                    updates[1].height.get()
                ),
                (0, canvas.1 / 2, canvas.0, canvas.1 - canvas.1 / 2)
            );
            // Retain the previous screen, so former picture pixels must really
            // be erased when they become black bars (and vice versa).
            apply(&mut screen, canvas.0, updates);
            let content = viewport.content;
            for y in 0..canvas.1 {
                for x in 0..canvas.0 {
                    let in_picture = x >= content.x
                        && x < content.x + content.width
                        && y >= content.y
                        && y < content.y + content.height;
                    let expected = if in_picture { color } else { [0; 4] };
                    let start = (usize::from(y) * usize::from(canvas.0) + usize::from(x)) * 4;
                    assert_eq!(
                        &screen[start..start + 4],
                        &expected,
                        "source={source:?} at {x},{y}"
                    );
                }
            }
        }
    }

    #[test]
    fn full_motion_uses_two_zero_copy_bands_and_old_pixels_are_immutable() {
        let mut frame = Frame::new(640, 480).unwrap();
        let viewport = Viewport::new((640, 480), (640, 480)).unwrap();
        let mut renderer = Renderer::new();
        let first = renderer.render(Arc::new(frame.snapshot()), viewport);
        frame.fill(0, 0, 640, 480, [1, 2, 3, 0]).unwrap();
        let snapshot = Arc::new(frame.snapshot());
        let next = renderer.render(snapshot.clone(), viewport);
        assert_eq!(next.len(), 2);
        assert_eq!((next[0].width.get(), next[0].height.get()), (640, 240));
        assert_eq!((next[1].y, next[1].height.get()), (240, 240));
        let pixels = snapshot.contiguous.as_ref().unwrap();
        assert_eq!(next[0].data.as_ptr(), pixels.as_ptr());
        assert_eq!(next[1].data.as_ptr(), pixels[640 * 240 * 4..].as_ptr());
        assert!(
            first
                .iter()
                .all(|bitmap| bitmap.data.iter().all(|&byte| byte == 0))
        );
    }
}
