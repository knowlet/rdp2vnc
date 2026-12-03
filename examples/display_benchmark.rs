//! Reproducible, synthetic publication -> production renderer -> IronRDP encoder measurement.
//!
//! Run with `cargo run --release --locked --features benchmark --example display_benchmark`.
//! The immutable baseline is develop commit 703824a: publish one full pixel clone
//! and hand off the complete bitmap. Both paths call the same unmodified pinned
//! IronRDP encoder. The baseline activates its full-frame comparison; the new
//! renderer already knows damage and sends packed bands/regions, avoiding that
//! redundant comparison and the pinned legacy encoder's strided-region bug.
//! No network, TLS, RFB decompression, client rendering, or physical Mac is timed.
use anyhow::{Context, Result};
use bytes::Bytes;
use ironrdp_pdu::rdp::capability_sets::{CmdFlags, EntropyBits, LargePointerSupportFlags};
use ironrdp_server::{
    BitmapUpdate, DesktopSize, DisplayUpdate, PixelFormat,
    bench::encoder::{RemoteFxCodec, UpdateEncoder, UpdateEncoderCodecs},
};
use rdp2vnc::{bridge::Renderer, framebuffer::Frame, viewport::Viewport};
use std::{
    hint::black_box,
    num::{NonZeroU16, NonZeroUsize},
    sync::Arc,
    time::{Duration, Instant},
};

const WIDTH: u16 = 3024;
const HEIGHT: u16 = 1964;

#[derive(Clone, Copy)]
enum Codec {
    Raw,
    Rdp6,
    Rfx,
    Nsc,
}

impl Codec {
    fn name(self) -> &'static str {
        match self {
            Self::Raw => "raw-surface",
            Self::Rdp6 => "rdp6",
            Self::Rfx => "remotefx",
            Self::Nsc => "nscodec-cll3",
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Workload {
    Local64,
    Local128,
    Coalesced64,
    Unchanged64,
    FullMotion,
}

impl Workload {
    fn name(self) -> &'static str {
        match self {
            Self::Local64 => "local-64x64",
            Self::Local128 => "local-128x128",
            Self::Coalesced64 => "coalesced-4x64x64",
            Self::Unchanged64 => "unchanged-64x64",
            Self::FullMotion => "full-screen-motion",
        }
    }

    fn mutate(self, frame: &mut Frame, step: usize) -> Result<()> {
        // Workload generation/RFB-decoder writes occur before timing. The two
        // paths use identical final pixels and the same number of input events.
        let color = if step.is_multiple_of(2) {
            [233, 139, 43, 0]
        } else {
            [31, 107, 223, 0]
        };
        match self {
            Self::Local64 | Self::Coalesced64 => frame.fill(128, 128, 64, 64, color),
            Self::Local128 => frame.fill(128, 128, 128, 128, color),
            Self::Unchanged64 => frame.fill(128, 128, 64, 64, [31, 107, 223, 0]),
            Self::FullMotion => {
                // Preserve the textured scene while changing every pixel, so
                // the negative control is not a trivially compressible fill.
                for pixel in frame.pixels.as_chunks_mut::<4>().0 {
                    pixel[0] ^= 0x3f;
                    pixel[1] ^= 0x1f;
                    pixel[2] ^= 0x2f;
                }
                frame.invalidate_all();
                Ok(())
            }
        }
    }
}

#[derive(Clone, Default)]
struct Measurement {
    publish_render: Duration,
    encode: Duration,
    pixels: usize,
    payload: usize,
    bitmaps: usize,
}

impl Measurement {
    fn total(&self) -> Duration {
        self.publish_render + self.encode
    }

    fn add(&mut self, other: &Self) {
        self.publish_render += other.publish_render;
        self.encode += other.encode;
        self.pixels += other.pixels;
        self.payload += other.payload;
        self.bitmaps += other.bitmaps;
    }
}

fn fixture() -> Result<Frame> {
    let mut frame = Frame::new(WIDTH, HEIGHT)?;
    // Synthetic desktop: mostly structured gradients, deterministic texture.
    // This is intentionally not a captured/private desktop or a single color.
    for y in 0..usize::from(HEIGHT) {
        for x in 0..usize::from(WIDTH) {
            let offset = (y * usize::from(WIDTH) + x) * 4;
            frame.pixels[offset..offset + 4].copy_from_slice(&[
                ((x / 8 + y / 16) % 256) as u8,
                ((x / 32 * 11 + y / 8) % 256) as u8,
                ((x / 16 + y / 32 * 7) % 256) as u8,
                0,
            ]);
        }
    }
    frame.fill(128, 128, 64, 64, [31, 107, 223, 0])?;
    Ok(frame)
}

struct BaselinePixels(Arc<Vec<u8>>);

impl AsRef<[u8]> for BaselinePixels {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

fn baseline_bitmap(frame: &Frame, published: &mut Option<Arc<Vec<u8>>>) -> BitmapUpdate {
    // Exact data movement of baseline 703824a: one Vec clone during publication;
    // the later Bytes ownership handoff adds no second pixel copy. Constructing
    // a new Vec here avoids accidentally cloning new snapshot metadata as well.
    // Keep the simulated watch publication alive; Bytes::from(Vec) would let
    // IronRDP reuse the owned Vec through BytesMut, which the actual baseline's
    // Bytes::from_owner(FramePixels(Arc<Frame>)) cannot do.
    let pixels = Arc::new(frame.pixels.clone());
    *published = Some(pixels.clone());
    BitmapUpdate {
        x: 0,
        y: 0,
        width: NonZeroU16::new(frame.width).unwrap(),
        height: NonZeroU16::new(frame.height).unwrap(),
        format: PixelFormat::BgrX32,
        data: Bytes::from_owner(BaselinePixels(pixels)),
        stride: NonZeroUsize::new(usize::from(frame.width) * 4).unwrap(),
    }
}

fn encoder(codec: Codec, canvas: (u16, u16)) -> Result<UpdateEncoder> {
    // Do not substitute a toy codec or bypass the upstream framebuffer diff.
    let mut codecs = UpdateEncoderCodecs::new();
    if matches!(codec, Codec::Rfx) {
        codecs.set_remotefx_codec(Some((EntropyBits::Rlgr3, 3, RemoteFxCodec::RemoteFx)));
    } else if matches!(codec, Codec::Nsc) {
        codecs.set_nscodec(Some((1, 3)));
    }
    let flags = if matches!(codec, Codec::Rdp6) {
        CmdFlags::empty()
    } else {
        CmdFlags::SET_SURFACE_BITS
    };
    Ok(UpdateEncoder::new(
        DesktopSize {
            width: canvas.0,
            height: canvas.1,
        },
        flags,
        codecs,
        0x3f_ffff,
        0,
        LargePointerSupportFlags::empty(),
    )?)
}

async fn encode(encoder: &mut UpdateEncoder, bitmaps: Vec<BitmapUpdate>) -> Result<Measurement> {
    let mut measurement = Measurement {
        pixels: bitmaps
            .iter()
            .map(|b| usize::from(b.width.get()) * usize::from(b.height.get()))
            .sum(),
        bitmaps: bitmaps.len(),
        ..Measurement::default()
    };
    let start = Instant::now();
    for bitmap in bitmaps {
        let mut encoded = encoder.update(DisplayUpdate::Bitmap(bitmap));
        while let Some(fragment) = encoded.next().await {
            // Exact encoded update payload, before fast-path fragmentation,
            // TCP/TLS framing, retransmissions, and transport encryption.
            measurement.payload += black_box(fragment?.data.len());
        }
    }
    measurement.encode = start.elapsed();
    Ok(measurement)
}

async fn run(
    workload: Workload,
    optimized: bool,
    count: usize,
    codec: Codec,
    canvas: (u16, u16),
) -> Result<(Measurement, Measurement)> {
    let mut frame = fixture()?;
    let viewport = Viewport::new((WIDTH, HEIGHT), canvas)?;
    let mut renderer = Renderer::new();
    // The old bridge was built without NSCodec. An NS-only client's actual
    // fallback was raw SurfaceBits, so this case intentionally includes the
    // codec change and must not be called a same-codec comparison.
    let selected_codec = if matches!(codec, Codec::Nsc) && !optimized {
        Codec::Raw
    } else {
        codec
    };
    let mut encoder = encoder(selected_codec, canvas)?;
    let mut published = None;
    let first_start = Instant::now();
    let bitmaps = if optimized {
        renderer.render(Arc::new(frame.snapshot()), viewport)
    } else {
        vec![baseline_bitmap(&frame, &mut published)]
    };
    let first_publish = first_start.elapsed();
    let mut first = encode(&mut encoder, bitmaps).await?;
    first.publish_render = first_publish;
    let mut total = Measurement::default();
    for step in 0..count {
        if matches!(workload, Workload::Coalesced64) {
            // Three snapshots arrive while the consumer is busy. Keep the last
            // update for each distinct region; skipping must not lose deltas.
            for burst in 0..3 {
                let color = if step.is_multiple_of(2) { 19 } else { 229 };
                frame.fill(512 + burst * 128, 512, 64, 64, [color, 79, 171, 0])?;
                let start = Instant::now();
                if optimized {
                    black_box(frame.snapshot());
                } else {
                    published = Some(Arc::new(frame.pixels.clone()));
                    black_box(&published);
                }
                total.publish_render += start.elapsed();
            }
        }
        workload.mutate(&mut frame, step)?;
        let start = Instant::now();
        let bitmaps = if optimized {
            renderer.render(Arc::new(frame.snapshot()), viewport)
        } else {
            vec![baseline_bitmap(&frame, &mut published)]
        };
        let publish_render = start.elapsed();
        let mut sample = encode(&mut encoder, bitmaps).await?;
        sample.publish_render = publish_render;
        total.add(&sample);
    }
    // Avoid a compiler removing workload generation or frame mutations.
    black_box(&frame.pixels);
    black_box(&published);
    Ok((first, total))
}

fn print_row(
    codec: Codec,
    workload: &str,
    path: &str,
    phase: &str,
    count: usize,
    sample: &Measurement,
) {
    let n = count as f64;
    println!(
        "{},{workload},{path},{phase},{count},{:.3},{:.3},{:.3},{:.1},{:.1},{:.2}",
        if matches!(codec, Codec::Nsc) && path == "baseline" {
            "raw-surface-nsc-client"
        } else {
            codec.name()
        },
        sample.publish_render.as_secs_f64() * 1_000_000.0 / n,
        sample.encode.as_secs_f64() * 1_000_000.0 / n,
        sample.total().as_secs_f64() * 1_000_000.0 / n,
        sample.pixels as f64 / n,
        sample.payload as f64 / n,
        sample.bitmaps as f64 / n,
    );
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let count: usize = std::env::args()
        .nth(1)
        .map(|s| s.parse().context("iteration count must be an integer"))
        .transpose()?
        .unwrap_or(60);
    anyhow::ensure!((1..=10_000).contains(&count), "use 1..10000 iterations");
    let codec = match std::env::args().nth(2).as_deref().unwrap_or("raw") {
        "raw" => Codec::Raw,
        "rdp6" => Codec::Rdp6,
        "rfx" => Codec::Rfx,
        "nsc" => Codec::Nsc,
        _ => anyhow::bail!("codec must be raw, rdp6, rfx, or nsc"),
    };
    eprintln!(
        "3024x1964 synthetic desktop; {}; unmodified pinned encoder; baseline full diff versus application damage.",
        codec.name()
    );
    if matches!(codec, Codec::Nsc) {
        eprintln!(
            "NS-only client case: baseline raw SurfaceBits versus new NSCodec color-loss-level3 (lossy)."
        );
    }
    eprintln!(
        "Times are wall time including async encoder scheduling, not client FPS or network latency."
    );
    println!(
        "codec,workload,path,phase,iterations,publish_render_us,encode_diff_us,total_us,input_pixels,encoded_payload_bytes,bitmaps"
    );
    for workload in [
        Workload::Local64,
        Workload::Local128,
        Workload::Coalesced64,
        Workload::Unchanged64,
        Workload::FullMotion,
    ] {
        let mut baseline = Vec::new();
        let mut optimized = Vec::new();
        for repeat in 0_usize..3 {
            let order = if repeat.is_multiple_of(2) {
                [false, true]
            } else {
                [true, false]
            };
            for new in order {
                let (first, total) = run(workload, new, count, codec, (WIDTH, HEIGHT)).await?;
                if repeat == 0 {
                    print_row(
                        codec,
                        workload.name(),
                        if new { "tiled" } else { "baseline" },
                        "first",
                        1,
                        &first,
                    );
                }
                if new {
                    optimized.push(total);
                } else {
                    baseline.push(total);
                }
            }
        }
        // Select the run with median combined duration; columns remain from
        // one coherent run instead of independently mixing best-case phases.
        baseline.sort_by_key(Measurement::total);
        optimized.sort_by_key(Measurement::total);
        print_row(
            codec,
            workload.name(),
            "baseline",
            "steady-median-of-3",
            count,
            &baseline[1],
        );
        print_row(
            codec,
            workload.name(),
            "tiled",
            "steady-median-of-3",
            count,
            &optimized[1],
        );
        let pixel_reduction = if optimized[1].pixels == 0 {
            "0 pixels presented (ratio undefined)".to_owned()
        } else {
            format!(
                "{:.2}x fewer pixels presented",
                baseline[1].pixels as f64 / optimized[1].pixels as f64
            )
        };
        eprintln!(
            "{}: {:.2}x publication+renderer+encoder; {:.2}x publication+renderer; {}",
            workload.name(),
            baseline[1].total().as_secs_f64() / optimized[1].total().as_secs_f64(),
            baseline[1].publish_render.as_secs_f64() / optimized[1].publish_render.as_secs_f64(),
            pixel_reduction,
        );
    }
    // The old bridge cannot scale its desktop. Report the new 2048x1536
    // presentation separately, without comparing different resolutions or
    // inventing a baseline implementation that never existed.
    for workload in [Workload::Local64, Workload::Local128, Workload::FullMotion] {
        let mut samples = Vec::new();
        for repeat in 0..3 {
            let (first, total) = run(workload, true, count, codec, (2048, 1536)).await?;
            if repeat == 0 {
                print_row(
                    codec,
                    workload.name(),
                    "tiled-2048x1536",
                    "first",
                    1,
                    &first,
                );
            }
            samples.push(total);
        }
        samples.sort_by_key(Measurement::total);
        print_row(
            codec,
            workload.name(),
            "tiled-2048x1536",
            "steady-median-of-3",
            count,
            &samples[1],
        );
    }
    // An actual idle RFB update has zero rectangles: the baseline already
    // publishes nothing. It therefore offers no 300x speedup opportunity.
    eprintln!(
        "Idle (no RFB rectangles): baseline=0 bitmaps, tiled=0 bitmaps; no FPS/speedup ratio claimed."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_pdu::bitmap::BitmapUpdateData;

    fn mark_coverage(
        covered: &mut [bool],
        stride: usize,
        left: usize,
        top: usize,
        width: usize,
        height: usize,
    ) {
        for y in top..top + height {
            let start = y * stride + left;
            covered[start..start + width].fill(true);
        }
    }

    async fn validate_legacy_coverage(encoder: &mut UpdateEncoder, bitmaps: Vec<BitmapUpdate>) {
        for bitmap in bitmaps {
            let stride = usize::from(bitmap.width.get());
            let height = usize::from(bitmap.height.get());
            let (left, top, right, bottom) = (
                bitmap.x,
                bitmap.y,
                bitmap.x + bitmap.width.get(),
                bitmap.y + bitmap.height.get(),
            );
            let mut covered = vec![false; stride * height];
            let mut updates = encoder.update(DisplayUpdate::Bitmap(bitmap));
            while let Some(fragment) = updates.next().await {
                let fragment = fragment.unwrap();
                let pdu: BitmapUpdateData<'_> = ironrdp_pdu::decode(&fragment.data).unwrap();
                for rectangle in pdu.rectangles {
                    assert!(rectangle.width > 0 && rectangle.height > 0);
                    assert!(rectangle.rectangle.left >= left && rectangle.rectangle.right < right);
                    assert!(rectangle.rectangle.top >= top && rectangle.rectangle.bottom < bottom);
                    assert_eq!(
                        rectangle.rectangle.right - rectangle.rectangle.left + 1,
                        rectangle.width
                    );
                    assert_eq!(
                        rectangle.rectangle.bottom - rectangle.rectangle.top + 1,
                        rectangle.height
                    );
                    mark_coverage(
                        &mut covered,
                        stride,
                        usize::from(rectangle.rectangle.left - left),
                        usize::from(rectangle.rectangle.top - top),
                        usize::from(rectangle.width),
                        usize::from(rectangle.height),
                    );
                }
            }
            if let Some(i) = covered.iter().position(|&pixel| !pixel) {
                panic!(
                    "legacy encoder missed pixel ({}, {})",
                    usize::from(left) + i % stride,
                    usize::from(top) + i / stride,
                );
            }
        }
    }

    #[test]
    fn duplicate_rectangle_cannot_mask_missing_pixels() {
        let mut covered = [false; 6];
        mark_coverage(&mut covered, 3, 0, 0, 3, 1);
        mark_coverage(&mut covered, 3, 0, 0, 3, 1);
        // Two full rows were reported, but both were the same row.
        assert_eq!(covered, [true, true, true, false, false, false]);
        mark_coverage(&mut covered, 3, 1, 1, 2, 1);
        assert_eq!(covered, [true, true, true, false, true, true]);
        mark_coverage(&mut covered, 3, 0, 1, 1, 1);
        assert!(covered.into_iter().all(|pixel| pixel));
    }

    #[tokio::test]
    async fn legacy_rdp6_encodes_odd_canvases_and_scaled_edge_damage() {
        for canvas in [(201, 399), (202, 300), (641, 481)] {
            let mut frame = Frame::new(640, 400).unwrap();
            frame.fill(0, 0, 640, 400, [211, 149, 73, 0]).unwrap();
            let viewport = Viewport::new((640, 400), canvas).unwrap();
            let mut renderer = Renderer::new();
            let mut encoder = encoder(Codec::Rdp6, canvas).unwrap();
            let first = renderer.render(Arc::new(frame.snapshot()), viewport);
            assert!(first.iter().all(|b| b.width.get().is_multiple_of(4)));
            validate_legacy_coverage(&mut encoder, first).await;
            frame.fill(576, 336, 64, 64, [47, 79, 213, 0]).unwrap();
            let changed = renderer.render(Arc::new(frame.snapshot()), viewport);
            assert!(!changed.is_empty(), "right/bottom source edge disappeared");
            assert!(changed.iter().all(|b| b.width.get().is_multiple_of(4)));
            assert!(changed.iter().all(|b| b.x + b.width.get() <= canvas.0));
            validate_legacy_coverage(&mut encoder, changed).await;
            frame.fill(0, 399, 640, 1, [147, 17, 19, 0]).unwrap();
            let bottom_row = renderer.render(Arc::new(frame.snapshot()), viewport);
            assert!(!bottom_row.is_empty());
            validate_legacy_coverage(&mut encoder, bottom_row).await;
        }
    }
}
