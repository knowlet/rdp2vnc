//! Aspect-preserving RDP presentation of a VNC desktop.
//!
//! These dimensions affect the RDP canvas only. They do not change a physical
//! monitor or request a new desktop size from the VNC server.
use crate::framebuffer::{MAX_DIMENSION, MAX_PIXELS};
use anyhow::{Context, Result, ensure};
use std::{fmt, str::FromStr};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Resolution {
    /// Follow the RDP client's initial and subsequent display-size requests.
    #[default]
    Auto,
    /// Present the original VNC dimensions without scaling.
    Native,
    /// Fit the desktop into a fixed RDP canvas, retaining its aspect ratio.
    Fixed(u16, u16),
}

impl FromStr for Resolution {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        if value.eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        if value.eq_ignore_ascii_case("native") {
            return Ok(Self::Native);
        }
        let (width, height) = value
            .split_once(['x', 'X'])
            .context("resolution must be auto, native, or WIDTHxHEIGHT")?;
        let width: u16 = width.parse().context("invalid resolution width")?;
        let height: u16 = height.parse().context("invalid resolution height")?;
        validate_dimensions(width, height)?;
        ensure!(
            width >= 200 && height >= 200 && width.is_multiple_of(2),
            "RDP resolution must be at least 200x200 with an even width"
        );
        Ok(Self::Fixed(width, height))
    }
}

impl fmt::Display for Resolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Native => f.write_str("native"),
            Self::Fixed(width, height) => write!(f, "{width}x{height}"),
        }
    }
}

fn validate_dimensions(width: u16, height: u16) -> Result<()> {
    ensure!(
        width > 0
            && height > 0
            && width <= MAX_DIMENSION
            && height <= MAX_DIMENSION
            && usize::from(width) * usize::from(height) <= MAX_PIXELS,
        "display exceeds limit (8192 per side, 16 megapixels)"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Viewport {
    pub source_width: u16,
    pub source_height: u16,
    pub canvas_width: u16,
    pub canvas_height: u16,
    /// Centered picture bounds. Pixels outside these bounds are black.
    pub content: Rect,
}

impl Viewport {
    pub fn new(source: (u16, u16), canvas: (u16, u16)) -> Result<Self> {
        let (source_width, source_height) = source;
        let (canvas_width, canvas_height) = canvas;
        validate_dimensions(source_width, source_height)?;
        validate_dimensions(canvas_width, canvas_height)?;
        let (width, height) = if u32::from(canvas_width) * u32::from(source_height)
            <= u32::from(canvas_height) * u32::from(source_width)
        {
            (
                canvas_width,
                (u32::from(source_height) * u32::from(canvas_width) / u32::from(source_width))
                    .max(1) as u16,
            )
        } else {
            (
                (u32::from(source_width) * u32::from(canvas_height) / u32::from(source_height))
                    .max(1) as u16,
                canvas_height,
            )
        };
        Ok(Self {
            source_width,
            source_height,
            canvas_width,
            canvas_height,
            content: Rect {
                x: (canvas_width - width) / 2,
                y: (canvas_height - height) / 2,
                width,
                height,
            },
        })
    }

    /// Convert a client pointer into source coordinates. Black-bar positions
    /// clamp to the nearest picture edge, including button releases, so a drag
    /// leaving the picture cannot leave a remote button held down.
    pub fn map_input(&self, x: u16, y: u16) -> (u16, u16) {
        let x = x.saturating_sub(self.content.x).min(self.content.width - 1);
        let y = y
            .saturating_sub(self.content.y)
            .min(self.content.height - 1);
        (
            sample_axis(x, self.source_width, self.content.width),
            sample_axis(y, self.source_height, self.content.height),
        )
    }

    /// Global nearest-neighbor lookup for an output pixel. The endpoints map
    /// exactly to the source endpoints; a one-pixel axis samples its center.
    /// Use this same mapping for dirty-region rendering, avoiding seams when a
    /// small source tile is scaled separately from the rest of the desktop.
    pub fn sample_source(&self, x: u16, y: u16) -> Option<(u16, u16)> {
        let local_x = x.checked_sub(self.content.x)?;
        let local_y = y.checked_sub(self.content.y)?;
        if local_x >= self.content.width || local_y >= self.content.height {
            return None;
        }
        Some((
            sample_axis(local_x, self.source_width, self.content.width),
            sample_axis(local_y, self.source_height, self.content.height),
        ))
    }

    /// Output pixels whose global samples touch the changed source rectangle.
    /// A downscaled source pixel can have no output samples; in that case no
    /// update is needed. Overflowing/out-of-bounds rectangles are clipped.
    pub fn source_rect_to_output(&self, rect: Rect) -> Option<Rect> {
        if rect.width == 0 || rect.height == 0 {
            return None;
        }
        let right =
            (u32::from(rect.x) + u32::from(rect.width)).min(u32::from(self.source_width)) as u16;
        let bottom =
            (u32::from(rect.y) + u32::from(rect.height)).min(u32::from(self.source_height)) as u16;
        if rect.x >= right || rect.y >= bottom {
            return None;
        }
        let left = lower_sample(rect.x, self.source_width, self.content.width);
        let right = lower_sample(right, self.source_width, self.content.width);
        let top = lower_sample(rect.y, self.source_height, self.content.height);
        let bottom = lower_sample(bottom, self.source_height, self.content.height);
        (left < right && top < bottom).then_some(Rect {
            x: self.content.x + left,
            y: self.content.y + top,
            width: right - left,
            height: bottom - top,
        })
    }
}

fn sample_axis(position: u16, source: u16, output: u16) -> u16 {
    if output == 1 {
        return source / 2;
    }
    // Both dimensions have already been bounded to 8192, so u32 is enough.
    let denominator = u32::from(output - 1);
    ((u32::from(position) * u32::from(source - 1) + denominator / 2) / denominator) as u16
}

/// First output index whose sampled source coordinate is >= `source_position`.
fn lower_sample(source_position: u16, source: u16, output: u16) -> u16 {
    let (mut low, mut high) = (0, output);
    while low < high {
        let middle = low + (high - low) / 2;
        if sample_axis(middle, source, output) < source_position {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    low
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macbook_fits_ipad_without_stretching_or_cropping() {
        let viewport = Viewport::new((3024, 1964), (2048, 1536)).unwrap();
        assert_eq!(
            viewport.content,
            Rect {
                x: 0,
                y: 103,
                width: 2048,
                height: 1330,
            }
        );
        assert_eq!(viewport.sample_source(0, 102), None);
        assert_eq!(viewport.sample_source(0, 103), Some((0, 0)));
        assert_eq!(viewport.sample_source(2047, 1432), Some((3023, 1963)));
        assert_eq!(viewport.sample_source(2047, 1433), None);
        assert_eq!(viewport.map_input(0, 0), (0, 0));
        assert_eq!(viewport.map_input(2047, 1535), (3023, 1963));
    }

    #[test]
    fn portrait_and_landscape_have_centered_letterboxing() {
        let landscape = Viewport::new((1200, 1600), (1920, 1080)).unwrap();
        assert_eq!(
            landscape.content,
            Rect {
                x: 555,
                y: 0,
                width: 810,
                height: 1080,
            }
        );
        assert_eq!(landscape.map_input(0, 0), (0, 0));
        assert_eq!(landscape.map_input(u16::MAX, u16::MAX), (1199, 1599));
        let portrait = Viewport::new((1920, 1080), (1080, 1920)).unwrap();
        assert_eq!(portrait.content.width, 1080);
        assert_eq!(portrait.content.height, 607);
        assert_eq!(portrait.content.y, 656);
    }

    #[test]
    fn identity_and_reconfiguration_preserve_corners() {
        let mut viewport = Viewport::new((800, 600), (800, 600)).unwrap();
        for (x, y) in [(0, 0), (799, 599), (123, 456)] {
            assert_eq!(viewport.map_input(x, y), (x, y));
        }
        viewport = Viewport::new((1600, 1200), (800, 600)).unwrap();
        assert_eq!(viewport.map_input(799, 599), (1599, 1199));
        assert_eq!(viewport.sample_source(799, 599), Some((1599, 1199)));
    }

    #[test]
    fn dimensions_and_cli_resolutions_are_bounded_before_allocation() {
        for value in [
            "",
            "0x0",
            "199x200",
            "201x200",
            "200x199",
            "8192x8192",
            "65536x200",
            "200x200x200",
            "200.0x200",
            "200x",
            "garbage",
        ] {
            assert!(value.parse::<Resolution>().is_err(), "accepted {value:?}");
        }
        for (value, expected) in [
            ("auto", Resolution::Auto),
            ("native", Resolution::Native),
            ("2048x1536", Resolution::Fixed(2048, 1536)),
            ("8192X2048", Resolution::Fixed(8192, 2048)),
        ] {
            assert_eq!(value.parse::<Resolution>().unwrap(), expected);
            assert_eq!(
                expected.to_string().parse::<Resolution>().unwrap(),
                expected
            );
        }
        for invalid in [(0, 1), (1, 0), (8193, 1), (8192, 8192)] {
            assert!(Viewport::new(invalid, (200, 200)).is_err());
            assert!(Viewport::new((200, 200), invalid).is_err());
        }
    }

    #[test]
    fn dirty_bounds_match_global_sampling_even_for_fractional_scales() {
        // Exhaustively compare dirty extents with independent per-pixel lookup
        // for small upscales, downscales, noninteger ratios, and letterboxes.
        for source in [(7, 5), (3, 9), (11, 2), (1, 1), (8192, 1)] {
            for canvas in [(13, 11), (4, 3), (1, 1), (2, 13)] {
                let viewport = Viewport::new(source, canvas).unwrap();
                for rect in [
                    Rect {
                        x: 0,
                        y: 0,
                        width: 1,
                        height: 1,
                    },
                    Rect {
                        x: 1,
                        y: 1,
                        width: 3,
                        height: 2,
                    },
                    Rect {
                        x: source.0 - 1,
                        y: source.1 - 1,
                        width: 2,
                        height: 2,
                    },
                    Rect {
                        x: 0,
                        y: 0,
                        width: source.0,
                        height: source.1,
                    },
                    Rect {
                        x: u16::MAX,
                        y: 0,
                        width: 2,
                        height: 2,
                    },
                    Rect {
                        x: 0,
                        y: 0,
                        width: 0,
                        height: 1,
                    },
                ] {
                    let output = viewport.source_rect_to_output(rect);
                    for y in 0..canvas.1 {
                        for x in 0..canvas.0 {
                            let changed = viewport.sample_source(x, y).is_some_and(|(sx, sy)| {
                                sx >= rect.x
                                    && sy >= rect.y
                                    && u32::from(sx) < u32::from(rect.x) + u32::from(rect.width)
                                    && u32::from(sy) < u32::from(rect.y) + u32::from(rect.height)
                            });
                            let included = output.is_some_and(|r| {
                                x >= r.x && y >= r.y && x < r.x + r.width && y < r.y + r.height
                            });
                            assert_eq!(
                                changed, included,
                                "{source:?} {canvas:?} {rect:?} at {x},{y}"
                            );
                        }
                    }
                }
            }
        }
    }
}
