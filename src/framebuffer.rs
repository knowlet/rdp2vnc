use anyhow::{Result, ensure};
use bytes::Bytes;
use std::sync::Arc;

/// Bounded, mutable BGRX framebuffer used by the RFB decoder.
/// Keeping CopyRect here, rather than forwarding raw RDP orders, preserves
/// correctness when a slow client skips intermediate snapshots.
#[derive(Clone, Debug)]
pub struct Frame {
    pub width: u16,
    pub height: u16,
    /// Direct mutations after publication must be followed by `invalidate_all`.
    /// The RFB decoder uses `put`, `fill`, and `copy_rect` instead.
    pub pixels: Vec<u8>,
    dirty: Vec<bool>,
    published: Option<Snapshot>,
}

pub const MAX_PIXELS: usize = 16_777_216;
pub const MAX_DIMENSION: u16 = 8192;
pub const TILE_SIZE: u16 = 64;

/// An immutable, complete desktop, sharing all unchanged tiles with the
/// previous publication. It remains complete if a slow reader skips frames.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub width: u16,
    pub height: u16,
    /// Row-major 64-pixel tiles, with smaller tiles at the right/bottom edges.
    /// Sharing the immutable table makes cloning a complete snapshot O(1).
    pub tiles: Arc<[Arc<Tile>]>,
    /// Initial/dense updates retain one complete allocation so an unscaled
    /// full-screen presentation can pass it directly to the encoder.
    pub contiguous: Option<Bytes>,
}

#[derive(Debug)]
pub struct Tile {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    /// Distance between row starts. Dense snapshots share the full image's
    /// stride; independently replaced sparse tiles are tightly packed.
    pub stride: usize,
    /// BGRX rows, ending after the final row's visible pixels. There need not
    /// be a complete trailing stride after the final row.
    pub pixels: Bytes,
}

impl Snapshot {
    /// Matching identities guarantee matching bytes. Sparse publication keeps
    /// unchanged Arcs; dense publication replaces all tiles to release older
    /// full-image allocations, so a false result can include unchanged tiles.
    pub fn same_pixels(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && (Arc::ptr_eq(&self.tiles, &other.tiles)
                || (self.tiles.len() == other.tiles.len()
                    && self
                        .tiles
                        .iter()
                        .zip(other.tiles.iter())
                        .all(|(left, right)| Arc::ptr_eq(left, right))))
    }

    /// Read a source pixel at a validated framebuffer coordinate.
    pub fn pixel(&self, x: u16, y: u16) -> [u8; 4] {
        assert!(
            x < self.width && y < self.height,
            "pixel outside framebuffer"
        );
        let columns = usize::from(self.width.div_ceil(TILE_SIZE));
        let index = usize::from(y / TILE_SIZE) * columns + usize::from(x / TILE_SIZE);
        let tile = &self.tiles[index];
        let offset = usize::from(y - tile.y) * tile.stride + usize::from(x - tile.x) * 4;
        tile.pixels[offset..offset + 4]
            .try_into()
            .expect("complete tile pixel")
    }

    /// Gather a full contiguous image only when the consumer really needs it
    /// (initial presentation, resize, or an explicitly requested full refresh).
    pub fn to_pixels(&self) -> Vec<u8> {
        if let Some(pixels) = &self.contiguous {
            return pixels.to_vec();
        }
        let stride = usize::from(self.width) * 4;
        let mut pixels = vec![0; stride * usize::from(self.height)];
        for tile in self.tiles.iter() {
            let row_bytes = usize::from(tile.width) * 4;
            for row in 0..usize::from(tile.height) {
                let target = (usize::from(tile.y) + row) * stride + usize::from(tile.x) * 4;
                let source = row * tile.stride;
                pixels[target..target + row_bytes]
                    .copy_from_slice(&tile.pixels[source..source + row_bytes]);
            }
        }
        pixels
    }
}

impl Frame {
    pub fn new(width: u16, height: u16) -> Result<Self> {
        let pixels = usize::from(width) * usize::from(height);
        ensure!(
            width > 0
                && height > 0
                && width <= MAX_DIMENSION
                && height <= MAX_DIMENSION
                && pixels <= MAX_PIXELS,
            "framebuffer exceeds limit (8192 per side, 16 megapixels)"
        );
        Ok(Self {
            width,
            height,
            pixels: vec![0; pixels * 4],
            dirty: vec![
                true;
                usize::from(width.div_ceil(TILE_SIZE))
                    * usize::from(height.div_ceil(TILE_SIZE))
            ],
            published: None,
        })
    }

    /// Invalidate the complete image after a caller directly edits `pixels`.
    pub fn invalidate_all(&mut self) {
        self.dirty.fill(true);
    }

    fn damage(&mut self, x: u16, y: u16, width: u16, height: u16) {
        let columns = usize::from(self.width.div_ceil(TILE_SIZE));
        // Callers validated the nonzero rectangle before computing its end.
        let last_x = (x + width - 1) / TILE_SIZE;
        let last_y = (y + height - 1) / TILE_SIZE;
        for tile_y in y / TILE_SIZE..=last_y {
            for tile_x in x / TILE_SIZE..=last_x {
                self.dirty[usize::from(tile_y) * columns + usize::from(tile_x)] = true;
            }
        }
    }

    /// Publish a complete immutable image without copying the complete desktop
    /// for a small update. Dirty tiles are compared before allocating. When
    /// changed tiles cover most of the desktop, one contiguous copy avoids a
    /// tile-by-tile copy followed by another full-image assembly for encoding.
    pub fn snapshot(&mut self) -> Snapshot {
        let columns = usize::from(self.width.div_ceil(TILE_SIZE));
        let stride = usize::from(self.width) * 4;
        let previous = self.published.as_ref();
        let mut changed_pixels = 0usize;
        if let Some(previous) = previous {
            for (dirty, tile) in self.dirty.iter_mut().zip(previous.tiles.iter()) {
                if !*dirty {
                    continue;
                }
                let row_bytes = usize::from(tile.width) * 4;
                *dirty = !(0..usize::from(tile.height)).all(|row| {
                    let source = (usize::from(tile.y) + row) * stride + usize::from(tile.x) * 4;
                    let old = row * tile.stride;
                    self.pixels[source..source + row_bytes] == tile.pixels[old..old + row_bytes]
                });
                if *dirty {
                    changed_pixels += usize::from(tile.width) * usize::from(tile.height);
                }
            }
            if changed_pixels == 0 {
                return previous.clone();
            }
        }
        let dense = previous.is_none()
            || changed_pixels * 2 > usize::from(self.width) * usize::from(self.height);
        let contiguous = dense.then(|| Bytes::copy_from_slice(&self.pixels));
        let mut tiles = Vec::with_capacity(self.dirty.len());
        for (index, dirty) in self.dirty.iter().enumerate() {
            if !dense && !*dirty {
                tiles.push(previous.expect("sparse publication has a base").tiles[index].clone());
                continue;
            }
            let x = (index % columns) as u16 * TILE_SIZE;
            let y = (index / columns) as u16 * TILE_SIZE;
            let width = (self.width - x).min(TILE_SIZE);
            let height = (self.height - y).min(TILE_SIZE);
            let row_bytes = usize::from(width) * 4;
            let (pixels, tile_stride) = if let Some(pixels) = &contiguous {
                let start = usize::from(y) * stride + usize::from(x) * 4;
                let end = start + usize::from(height - 1) * stride + row_bytes;
                (pixels.slice(start..end), stride)
            } else {
                let mut pixels = Vec::with_capacity(row_bytes * usize::from(height));
                for row in 0..usize::from(height) {
                    let source = (usize::from(y) + row) * stride + usize::from(x) * 4;
                    pixels.extend_from_slice(&self.pixels[source..source + row_bytes]);
                }
                (Bytes::from(pixels), row_bytes)
            };
            tiles.push(Arc::new(Tile {
                x,
                y,
                width,
                height,
                stride: tile_stride,
                pixels,
            }));
        }
        let snapshot = Snapshot {
            width: self.width,
            height: self.height,
            tiles: tiles.into(),
            contiguous,
        };
        self.dirty.fill(false);
        self.published = Some(snapshot.clone());
        snapshot
    }
    pub fn check_rect(&self, x: u16, y: u16, w: u16, h: u16) -> Result<()> {
        ensure!(
            w > 0
                && h > 0
                && u32::from(x) + u32::from(w) <= u32::from(self.width)
                && u32::from(y) + u32::from(h) <= u32::from(self.height),
            "rectangle outside framebuffer"
        );
        Ok(())
    }
    pub fn put(&mut self, x: u16, y: u16, w: u16, h: u16, data: &[u8]) -> Result<()> {
        self.check_rect(x, y, w, h)?;
        let row = usize::from(w) * 4;
        ensure!(
            data.len() == row * usize::from(h),
            "pixel payload length mismatch"
        );
        for dy in 0..usize::from(h) {
            let start = ((usize::from(y) + dy) * usize::from(self.width) + usize::from(x)) * 4;
            self.pixels[start..start + row].copy_from_slice(&data[dy * row..(dy + 1) * row]);
        }
        self.damage(x, y, w, h);
        Ok(())
    }
    pub fn copy_rect(&mut self, sx: u16, sy: u16, x: u16, y: u16, w: u16, h: u16) -> Result<()> {
        self.check_rect(sx, sy, w, h)?;
        self.check_rect(x, y, w, h)?;
        // memmove per row, reversing rows for downward overlapping copies.
        for n in 0..usize::from(h) {
            let row = if y > sy { usize::from(h) - 1 - n } else { n };
            let src = ((usize::from(sy) + row) * usize::from(self.width) + usize::from(sx)) * 4;
            let dst = ((usize::from(y) + row) * usize::from(self.width) + usize::from(x)) * 4;
            self.pixels.copy_within(src..src + usize::from(w) * 4, dst);
        }
        self.damage(x, y, w, h);
        Ok(())
    }
    pub fn fill(&mut self, x: u16, y: u16, w: u16, h: u16, pixel: [u8; 4]) -> Result<()> {
        self.check_rect(x, y, w, h)?;
        for row in y..y + h {
            let start = (usize::from(row) * usize::from(self.width) + usize::from(x)) * 4;
            for p in self.pixels[start..start + usize::from(w) * 4]
                .as_chunks_mut::<4>()
                .0
            {
                p.copy_from_slice(&pixel);
            }
        }
        self.damage(x, y, w, h);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_zero_and_oversized_frames() {
        assert!(Frame::new(0, 1).is_err());
        assert!(Frame::new(65535, 65535).is_err());
        assert!(Frame::new(8192, 8192).is_err());
    }
    #[test]
    fn full_width_4k_has_no_8192_byte_row_limit() {
        let mut f = Frame::new(3840, 2160).unwrap();
        f.put(0, 0, 3840, 1, &vec![7; 3840 * 4]).unwrap();
        assert_eq!(f.pixels[3840 * 4 - 1], 7);
    }
    #[test]
    fn overlapping_copy_preserves_original_pixels() {
        let mut f = Frame::new(4, 4).unwrap();
        for (i, p) in f.pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            p.fill(i as u8);
        }
        let old = f.clone();
        f.copy_rect(0, 0, 1, 1, 3, 3).unwrap();
        for y in 0..3 {
            for x in 0..3 {
                assert_eq!(
                    f.pixels[((y + 1) * 4 + x + 1) * 4],
                    old.pixels[(y * 4 + x) * 4]
                );
            }
        }
    }
    #[test]
    fn rejects_out_of_bounds_rectangles_and_bad_lengths() {
        let mut f = Frame::new(4, 4).unwrap();
        assert!(f.put(65535, 0, 2, 2, &[0; 16]).is_err());
        assert!(f.put(0, 0, 1, 1, &[0; 3]).is_err());
        assert!(f.copy_rect(0, 0, 3, 3, 2, 2).is_err());
    }

    #[test]
    fn one_pixel_replaces_only_its_tile_and_keeps_old_snapshot_immutable() {
        let mut frame = Frame::new(3024, 1964).unwrap();
        let before = frame.snapshot();
        frame.put(67, 68, 1, 1, &[1, 2, 3, 0]).unwrap();
        let after = frame.snapshot();
        let changed: Vec<_> = before
            .tiles
            .iter()
            .zip(after.tiles.iter())
            .filter(|(a, b)| !Arc::ptr_eq(a, b))
            .collect();
        assert_eq!(changed.len(), 1);
        assert_eq!((changed[0].1.x, changed[0].1.y), (64, 64));
        assert_eq!(changed[0].1.pixels.len(), 64 * 64 * 4);
        assert_eq!(before.pixel(67, 68), [0; 4]);
        assert_eq!(after.pixel(67, 68), [1, 2, 3, 0]);
        assert_eq!(after.to_pixels(), frame.pixels);
    }

    #[test]
    fn skipped_snapshots_preserve_every_intervening_change() {
        let mut frame = Frame::new(192, 64).unwrap();
        let client_last = frame.snapshot();
        frame.fill(0, 0, 2, 2, [3, 2, 1, 0]).unwrap();
        let skipped = frame.snapshot();
        frame.fill(128, 0, 2, 2, [6, 5, 4, 0]).unwrap();
        let latest = frame.snapshot();
        assert!(!Arc::ptr_eq(&client_last.tiles[0], &latest.tiles[0]));
        assert!(Arc::ptr_eq(&skipped.tiles[0], &latest.tiles[0]));
        assert!(Arc::ptr_eq(&client_last.tiles[1], &latest.tiles[1]));
        assert!(!Arc::ptr_eq(&client_last.tiles[2], &latest.tiles[2]));
        assert_eq!(latest.pixel(0, 0), [3, 2, 1, 0]);
        assert_eq!(latest.pixel(128, 0), [6, 5, 4, 0]);
    }

    #[test]
    fn no_op_and_reverted_updates_reuse_tile_allocations() {
        let mut frame = Frame::new(129, 67).unwrap();
        frame.fill(0, 0, 129, 67, [1, 2, 3, 0]).unwrap();
        let before = frame.snapshot();
        assert!(before.same_pixels(&frame.snapshot()));
        frame.put(0, 0, 129, 67, &before.to_pixels()).unwrap();
        assert!(before.same_pixels(&frame.snapshot()));
        frame.fill(63, 63, 3, 3, [8, 8, 8, 0]).unwrap();
        frame.fill(63, 63, 3, 3, [1, 2, 3, 0]).unwrap();
        frame.copy_rect(0, 0, 1, 1, 128, 66).unwrap();
        assert!(before.same_pixels(&frame.snapshot()));
    }

    #[test]
    fn partial_edge_tiles_reconstruct_every_pixel() {
        let mut frame = Frame::new(65, 67).unwrap();
        for (index, pixel) in frame.pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel.copy_from_slice(&[(index % 251) as u8, (index % 173) as u8, 89, 0]);
        }
        let snapshot = frame.snapshot();
        assert_eq!(snapshot.tiles.len(), 4);
        assert_eq!(snapshot.tiles[3].stride, 65 * 4);
        assert_eq!(snapshot.tiles[3].pixels.len(), 2 * 65 * 4 + 4);
        assert_eq!((snapshot.tiles[3].width, snapshot.tiles[3].height), (1, 3));
        assert_eq!(snapshot.to_pixels(), frame.pixels);
        for y in 0..67 {
            for x in 0..65 {
                let start = (usize::from(y) * 65 + usize::from(x)) * 4;
                assert_eq!(snapshot.pixel(x, y), frame.pixels[start..start + 4]);
            }
        }
    }

    #[test]
    fn overlapping_copy_marks_destination_tiles_without_mutating_source_snapshot() {
        let mut frame = Frame::new(130, 130).unwrap();
        for (index, pixel) in frame.pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel.copy_from_slice(&[(index % 251) as u8, (index % 173) as u8, 89, 0]);
        }
        let before = frame.snapshot();
        frame.copy_rect(0, 0, 1, 1, 129, 129).unwrap();
        let after = frame.snapshot();
        assert_eq!(after.to_pixels(), frame.pixels);
        for y in 1..130 {
            for x in 1..130 {
                assert_eq!(after.pixel(x, y), before.pixel(x - 1, y - 1));
            }
        }
    }

    #[test]
    fn invalid_rectangle_does_not_damage_the_published_frame() {
        let mut frame = Frame::new(65, 67).unwrap();
        let before = frame.snapshot();
        assert!(frame.fill(64, 66, 2, 2, [1; 4]).is_err());
        assert!(frame.put(0, 0, 1, 1, &[1; 3]).is_err());
        assert!(frame.copy_rect(0, 0, 65, 67, 1, 1).is_err());
        assert!(before.same_pixels(&frame.snapshot()));
    }

    #[test]
    fn explicit_invalidation_detects_direct_pixel_edits() {
        let mut frame = Frame::new(129, 67).unwrap();
        let before = frame.snapshot();
        frame.pixels[0] = 42;
        frame.invalidate_all();
        let after = frame.snapshot();
        assert_eq!(after.pixel(0, 0), [42, 0, 0, 0]);
        assert!(!Arc::ptr_eq(&before.tiles[0], &after.tiles[0]));
        assert!(Arc::ptr_eq(&before.tiles[1], &after.tiles[1]));
    }

    #[test]
    fn fresh_dimensions_do_not_reuse_stale_tiles() {
        let old = Frame::new(65, 67).unwrap().snapshot();
        let new = Frame::new(67, 65).unwrap().snapshot();
        assert!(!old.same_pixels(&new));
        assert_eq!(new.pixel(66, 64), [0; 4]);
        assert_eq!(new.to_pixels().len(), 67 * 65 * 4);
    }

    #[test]
    fn dense_snapshots_share_one_allocation_and_sparse_updates_keep_correct_strides() {
        let mut frame = Frame::new(320, 192).unwrap();
        for (index, pixel) in frame.pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel.copy_from_slice(&[(index % 251) as u8, (index % 173) as u8, 89, 0]);
        }
        let initial = frame.snapshot();
        let contiguous = initial.contiguous.as_ref().unwrap();
        for tile in initial.tiles.iter() {
            assert_eq!(tile.stride, 320 * 4);
            let start = (usize::from(tile.y) * 320 + usize::from(tile.x)) * 4;
            assert_eq!(tile.pixels.as_ptr(), contiguous[start..].as_ptr());
        }
        let old_owners: Vec<_> = initial.tiles.iter().map(Arc::downgrade).collect();
        let held_pixels = initial.tiles[0].pixels.clone();
        let original_first_pixel = initial.pixel(0, 0);

        frame.fill(64, 64, 10, 10, [11, 22, 33, 0]).unwrap();
        let sparse = frame.snapshot();
        assert!(sparse.contiguous.is_none());
        assert_eq!(sparse.tiles[6].stride, 64 * 4);
        assert_eq!(sparse.tiles[6].pixels.len(), 64 * 64 * 4);
        assert!(Arc::ptr_eq(&initial.tiles[0], &sparse.tiles[0]));
        assert_eq!(sparse.to_pixels(), frame.pixels);
        assert_eq!(sparse.pixel(64, 64), [11, 22, 33, 0]);

        frame.copy_rect(64, 64, 128, 128, 64, 64).unwrap();
        let copied = frame.snapshot();
        assert!(copied.contiguous.is_none());
        assert_eq!(copied.pixel(128, 128), [11, 22, 33, 0]);
        assert_eq!(copied.to_pixels(), frame.pixels);

        // Updating most of the picture replaces *all* tiles, even the right
        // edge that did not change. No unchanged tile keeps an older full
        // allocation pinned indefinitely across successive dense updates.
        frame.fill(0, 0, 256, 192, [44, 55, 66, 0]).unwrap();
        let dense = frame.snapshot();
        let contiguous = dense.contiguous.as_ref().unwrap();
        assert_eq!(&contiguous[..], &frame.pixels);
        for (tile, old) in dense.tiles.iter().zip(copied.tiles.iter()) {
            assert!(!Arc::ptr_eq(tile, old));
            let start = (usize::from(tile.y) * 320 + usize::from(tile.x)) * 4;
            assert_eq!(tile.pixels.as_ptr(), contiguous[start..].as_ptr());
        }
        assert_eq!(dense.to_pixels(), frame.pixels);
        assert_eq!(initial.pixel(0, 0), original_first_pixel);
        drop(initial);
        drop(sparse);
        drop(copied);
        assert!(old_owners.iter().all(|owner| owner.upgrade().is_none()));
        // A consumer's Bytes slice remains valid without retaining tile or
        // snapshot metadata; its allocation is released with its last slice.
        assert_eq!(&held_pixels[..4], &original_first_pixel);
    }

    #[test]
    fn large_redundant_update_does_not_force_a_dense_copy() {
        let mut frame = Frame::new(320, 192).unwrap();
        let initial = frame.snapshot();
        frame.fill(64, 64, 1, 1, [11, 22, 33, 0]).unwrap();
        let sparse = frame.snapshot();
        assert!(sparse.contiguous.is_none());
        frame.put(0, 0, 320, 192, &sparse.to_pixels()).unwrap();
        let unchanged = frame.snapshot();
        assert!(sparse.same_pixels(&unchanged));
        assert!(unchanged.contiguous.is_none());
        assert!(Arc::ptr_eq(&initial.tiles[0], &unchanged.tiles[0]));
    }

    #[test]
    fn snapshot_clones_and_unchanged_publications_share_the_tile_table() {
        let mut frame = Frame::new(3024, 1964).unwrap();
        let initial = frame.snapshot();
        let tile_owners = Arc::strong_count(&initial.tiles[0]);
        let clone = initial.clone();
        assert!(Arc::ptr_eq(&initial.tiles, &clone.tiles));
        assert_eq!(Arc::strong_count(&initial.tiles[0]), tile_owners);
        let unchanged = frame.snapshot();
        assert!(Arc::ptr_eq(&initial.tiles, &unchanged.tiles));
        assert_eq!(Arc::strong_count(&initial.tiles[0]), tile_owners);
        assert!(initial.same_pixels(&clone));
        assert!(initial.same_pixels(&unchanged));

        frame.fill(64, 64, 1, 1, [11, 22, 33, 0]).unwrap();
        let changed = frame.snapshot();
        assert!(!Arc::ptr_eq(&initial.tiles, &changed.tiles));
        assert!(Arc::ptr_eq(&initial.tiles[0], &changed.tiles[0]));
        assert!(!initial.same_pixels(&changed));
        assert_eq!(initial.pixel(64, 64), [0; 4]);
        assert_eq!(changed.pixel(64, 64), [11, 22, 33, 0]);
        let clone = changed.clone();
        assert!(Arc::ptr_eq(&changed.tiles, &clone.tiles));
        assert!(Arc::ptr_eq(&changed.tiles, &frame.snapshot().tiles));
    }
}
