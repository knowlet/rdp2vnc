//! RFB Cursor (-239) pixel/mask conversion for the RDP New Pointer update.
//! The RDP encoder expects bottom-up BGRA XOR scanlines despite its type name.

pub const MAX_WIRE_CURSOR: u16 = 384;
const COMPATIBLE_POINTER_SIDE: usize = 32;

#[derive(Debug, PartialEq, Eq)]
pub enum Cursor {
    Hidden,
    Shape {
        width: u16,
        height: u16,
        hot_x: u16,
        hot_y: u16,
        bgra: Vec<u8>,
    },
}

pub(crate) fn convert(
    width: u16,
    height: u16,
    hot_x: u16,
    hot_y: u16,
    bgrx: &[u8],
    mask: &[u8],
) -> Cursor {
    let (sw, sh) = (usize::from(width), usize::from(height));
    let mask_stride = sw.div_ceil(8);
    debug_assert!(width != 0 && height != 0);
    debug_assert!(hot_x < width && hot_y < height);
    debug_assert_eq!(bgrx.len(), sw * sh * 4);
    debug_assert_eq!(mask.len(), mask_stride * sh);

    // Legacy RDP clients can only accept 32x32. Fit larger shapes without
    // cropping the hot spot, even when the server uses a high-DPI cursor.
    let largest = sw.max(sh).max(COMPATIBLE_POINTER_SIDE);
    let dw = (sw * COMPATIBLE_POINTER_SIDE / largest).max(1);
    let dh = (sh * COMPATIBLE_POINTER_SIDE / largest).max(1);
    let mut bgra = Vec::with_capacity(dw * dh * 4);
    let mut visible = false;
    for y in (0..dh).rev() {
        let y_first = y * sh / dh;
        let y_end = (y + 1) * sh / dh;
        for x in 0..dw {
            let x_first = x * sw / dw;
            let x_end = (x + 1) * sw / dw;
            // Prefer the first visible source pixel in this cell. Point sampling
            // alone can erase a thin stroke, e.g. an I-beam on an odd column.
            let sample = (y_first..y_end).find_map(|sy| {
                (x_first..x_end).find_map(|sx| {
                    (mask[sy * mask_stride + sx / 8] & (0x80 >> (sx % 8)) != 0)
                        .then_some((sy * sw + sx) * 4)
                })
            });
            if let Some(at) = sample {
                bgra.extend_from_slice(&[bgrx[at], bgrx[at + 1], bgrx[at + 2], 255]);
                visible = true;
            } else {
                bgra.extend_from_slice(&[0; 4]);
            }
        }
    }

    if !visible {
        return Cursor::Hidden;
    }
    Cursor::Shape {
        width: dw as u16,
        height: dh as u16,
        // Invert the floor-partitioned source cell edges used above.
        hot_x: (((usize::from(hot_x) + 1) * dw - 1) / sw) as u16,
        hot_y: (((usize::from(hot_y) + 1) * dh - 1) / sh) as u16,
        bgra,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_is_row_padded_msb_first_and_xor_bytes_are_bottom_up_bgra() {
        let mut pixels = vec![0; 9 * 2 * 4];
        pixels[..4].copy_from_slice(&[11, 22, 33, 77]);
        pixels[(9 + 8) * 4..(9 + 9) * 4].copy_from_slice(&[44, 55, 66, 99]);
        let Cursor::Shape {
            width,
            height,
            hot_x,
            hot_y,
            bgra,
        } = convert(9, 2, 8, 1, &pixels, &[0x80, 0x00, 0x00, 0x80])
        else {
            panic!("expected visible cursor");
        };
        assert_eq!((width, height, hot_x, hot_y), (9, 2, 8, 1));
        assert_eq!(&bgra[8 * 4..9 * 4], &[44, 55, 66, 255]);
        assert_eq!(&bgra[9 * 4..10 * 4], &[11, 22, 33, 255]);
        assert_eq!(
            bgra.as_chunks::<4>().0.iter().filter(|p| p[3] != 0).count(),
            2
        );
    }

    #[test]
    fn scales_large_pointers_and_hot_spots_to_baseline_rdp_size() {
        let Cursor::Shape {
            width,
            height,
            hot_x,
            hot_y,
            bgra,
        } = convert(64, 40, 63, 39, &vec![0; 64 * 40 * 4], &vec![255; 8 * 40])
        else {
            panic!("expected visible cursor");
        };
        assert_eq!((width, height, hot_x, hot_y), (32, 20, 31, 19));
        assert_eq!(bgra.len(), 32 * 20 * 4);
    }

    #[test]
    fn downscaling_preserves_a_single_visible_column() {
        let mut mask = vec![0; 8 * 64];
        for row in mask.as_chunks_mut::<8>().0 {
            row[0] = 0x40; // x=1 would be lost by even-column sampling.
        }
        let Cursor::Shape { bgra, .. } = convert(64, 64, 1, 0, &vec![255; 64 * 64 * 4], &mask)
        else {
            panic!("a thin cursor must not turn into a hidden cursor");
        };
        assert_eq!(
            bgra.as_chunks::<4>().0.iter().filter(|p| p[3] != 0).count(),
            32
        );
    }

    #[test]
    fn hotspot_matches_visible_downscale_cell_at_nonintegral_boundaries() {
        let mut mask = vec![0; 9 * 33];
        mask[2 * 9] = 0x20;
        let Cursor::Shape {
            width,
            height,
            hot_x,
            hot_y,
            bgra,
        } = convert(65, 33, 2, 2, &vec![255; 65 * 33 * 4], &mask)
        else {
            panic!("expected visible cursor");
        };
        assert_eq!((width, height, hot_x, hot_y), (32, 16, 1, 1));
        assert_eq!(bgra[((16 - 1 - 1) * 32 + 1) * 4 + 3], 255);
    }

    #[test]
    fn completely_transparent_shape_hides_the_pointer() {
        assert_eq!(convert(2, 2, 0, 0, &[255; 16], &[0, 0]), Cursor::Hidden);
    }
}
