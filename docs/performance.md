# Display performance and resolution measurements

These are **historical measurements** from the original display candidate
[`45d1a066`](https://github.com/knowlet/rdp2vnc/tree/45d1a0667b4de04a8e0e0d3aab0b1094cf4bf0a1)
using a synthetic **3024×1964** VNC desktop on **2026-12-03**. The CSV and timing
ratios describe that commit, not later changes to the renderer or the IronRDP
pin. See [performance-results.csv](performance-results.csv) for the raw observations.

The measured changing-screen pipeline improved by **212.26× for a 64×64 change**
and **171.83× for a 128×128 change** in the raw SurfaceBits case. These results do
**not** establish 300× end-to-end FPS. A 128×128 uniform update presented 362.50×
fewer pixels to the encoder; when an NSCodec-only client previously fell back to
raw SurfaceBits, its encoded update payload fell from 65,558 to 86 bytes
(**762.30×**, with NSCodec color loss). Those are distinct measurements.

## What was measured

Baseline: [`703824a223c7cbf4c50751287bcf3f965d53ef61`](https://github.com/knowlet/rdp2vnc/tree/703824a223c7cbf4c50751287bcf3f965d53ef61).
The benchmark faithfully models its framebuffer publication and bitmap handoff:
clone the complete pixel Vec, retain an Arc as the watch publication, and pass
`Bytes::from_owner` to the encoder. It does not substitute `Bytes::from(Vec)`,
which would permit a buffer-reuse optimization unavailable to the actual old
adapter. This is an in-process reference path, not a separately rebuilt old
executable.

Both paths use the actual encoder from pinned
[IronRDP `8e76c316`](https://github.com/Devolutions/IronRDP/blob/8e76c3168da578826d8fd707503655ea16bd3392/crates/ironrdp-server/src/encoder/mod.rs).
The old encoder **already detected changed rectangles** before compression.
Passing it a complete desktop therefore incurred full publication, comparison,
and framebuffer-copy costs; it did not necessarily send the whole desktop over
the network on every update.

The new path publishes immutable snapshots with shared tile storage and a shared
tile table. Only changed tiles are replaced. Dense changes retain a contiguous
pixel allocation. The session renderer compares complete snapshots, so skipped
publications do not lose earlier changes. It sends packed damage rectangles and
splits a complete canvas into two horizontal bands. This avoids initializing a
redundant full-frame cache in the pinned encoder, and avoids that encoder's
legacy RDP6 strided-subrectangle bug. Native dense bands share the contiguous
allocation without another image assembly.

The measured interval starts after synthetic source pixels have been updated.
It includes snapshot publication, the production renderer, actual IronRDP
encoding and its async scheduling. It excludes RFB reading/decompression, source
pixel generation, watch-channel scheduling, TLS/TCP, network delay, display
refresh and client rendering. **Encoded payload bytes** are the encoder's real
PDU payload before Fast-Path framing and TLS; they are not captured network bytes.

Every steady row uses 60 iterations, repeated three times. Baseline/new order
alternates between repeats; the reported row is the complete run with median
combined duration. Phase columns all come from that same run. Workloads and
codec configurations are identical except the explicitly labeled NSCodec
fallback comparison. Timings are observations, never pass/fail thresholds.

Environment: Debian 13, Linux 6.18.64 x86-64, AMD EPYC 9V74, nine CPUs in the
process affinity mask, Rust 1.100.1, `--release` with thin LTO. This is a shared
cloud machine; short timings and scheduler delays vary. Source digest for `Cargo.toml`, `Cargo.lock`, the benchmark, and
`src/framebuffer.rs`, `src/render.rs`, `src/viewport.rs` (in that order):
`cf6c886f5472f408f2ec1bf89a1e91d2c15a80b1d5e5afd0718ed403e0b46964`.

The digest includes each relative UTF-8 path, a NUL byte, the exact file bytes,
and another NUL byte. Reproduce it from the repository root:

```python
import hashlib
from pathlib import Path

paths = [
    "Cargo.toml", "Cargo.lock", "examples/display_benchmark.rs",
    "src/framebuffer.rs", "src/render.rs", "src/viewport.rs",
]
digest = hashlib.sha256()
for path in paths:
    digest.update(path.encode("utf-8") + b"\0" + Path(path).read_bytes() + b"\0")
print(digest.hexdigest())
```

This identifies the benchmark-relevant source snapshot. Later authentication /
presentation-readiness gating in `bridge.rs` and CLI options are outside the
measured path and outside this digest. The benchmark calls the renderer directly;
its timing does not exercise those connection-handling changes.

## Raw SurfaceBits: same codec before and after

Times are milliseconds per consumed update. The burst row includes publication
of all four source updates, with only the final complete snapshot consumed.

| Workload | Baseline ms | New ms | Combined speedup | Encoded payload bytes, old → new |
| --- | ---: | ---: | ---: | ---: |
| 64×64 changed block | 8.085 | 0.038092 | 212.26× | 16,406 → 16,406 |
| 128×128 changed block | 8.960 | 0.052143 | 171.83× | 65,558 → 65,558 |
| Four 64×64 changes, three skipped publications | 17.115 | 0.123416 | 138.68× | 65,624 → 65,624 |
| Repeated identical 64×64 update | 8.082 | 0.001431 | 5648.10× | 0 → 0 |
| Textured full-screen motion | 10.506 | 7.791989 | 1.35× | 23,756,676 → 23,756,676 |

The 64×64 and 128×128 changes present exactly 4,096 and 16,384 pixels instead of
5,939,136 pixels: **1,449.98×** and **362.50×** reductions. Raw encoded bytes remain
unchanged because the old encoder already found the same damage. The improvement
in these rows is the work performed before and around encoding.

The repeated-identical case removes avoidable processing; both versions send
zero bytes. Its tiny new processing time produces a large ratio that must not
be generalized to movement or video. A genuinely idle RFB response has zero
rectangles: the old bridge already publishes nothing, so no idle speedup is
claimed. Full-screen motion changes every source pixel while preserving the
synthetic texture; its modest improvement is the negative control against
claiming a uniform 300× gain.

## NSCodec-only client: bandwidth and CPU tradeoff

The old build did not enable NSCodec. This controlled scenario compares its raw
SurfaceBits fallback with the new NSCodec path at **color-loss level 3**. It is a
codec and pipeline comparison, with a lossy quality tradeoff. The actual iPad's
advertised codec set was not captured, so these rows are not a claim about that
specific client's negotiation.

| Workload | Old raw payload bytes | New NSCodec payload bytes | Payload reduction | Pipeline ms, old → new |
| --- | ---: | ---: | ---: | ---: |
| 64×64 changed block | 16,406 | 86 | 190.77× | 10.862 → 0.087 |
| 128×128 changed block | 65,558 | 86 | 762.30× | 8.716 → 0.157 |
| Textured full-screen motion | 23,756,676 | 1,964,818 | 12.09× | 12.545 → 44.862 |

The small blocks are uniform-color changes and compress especially well. The
textured full-screen row is more demanding: NSCodec reduces bytes but needs more
CPU time than copying raw pixels. A constrained network can benefit from that
tradeoff; a universal CPU or FPS improvement is not implied. The bridge selects
NSCodec only when the client advertises it; RemoteFX and existing fallback paths
remain available. On a fast network where CPU is the limit, `--no-nscodec`
disables NSCodec advertisement and retains the negotiated RemoteFX/raw fallback.

The CSV also includes the legacy RDP6 codec. Its old sparse PDU payload can be
slightly smaller because the pinned encoder loses a final row from strided
subrectangles; the new packed-band path preserves that row. Treat that byte
increase as a correctness fix, not a bandwidth regression. The dedicated RDP6
regression test decodes PDU geometry and verifies complete rectangle coverage.

## 2048×1536 client canvas

A 3024×1964 source fits into **2048×1330** picture pixels with centered black bars
inside the requested 2048×1536 canvas. Sampling and pointer coordinates use the
same aspect-preserving transform. These are new-path measurements only: the old
bridge did not implement this presentation mode, so no cross-resolution speedup
ratio is manufactured.

| Workload | Raw pipeline ms | Raw payload bytes | NSCodec pipeline ms | NSCodec payload bytes |
| --- | ---: | ---: | ---: | ---: |
| 64×64 source change | 0.040 | 7,590 | 0.066 | 578 |
| 128×128 source change | 0.059 | 30,294 | 0.134 | 1,094 |
| Textured full-screen motion | 11.598 | 10,895,426 | 30.558 | 1,327,833 |

The first complete image is excluded from steady-state rows. Across the recorded
identical first-image observations, the median native first-presentation cost is
13.903 ms for the reference raw path and 10.939 ms
for the new raw path. The new 2048×1536 first presentation is 9.945 ms raw
or 32.344 ms NSCodec. These medians summarize five native or
three scaled first-image observations in the CSV; allocations and process caches
may already be warm. They exclude RDP connection/authentication time.

## Reproduce the historical timing set

From a clean checkout of `45d1a0667b4de04a8e0e0d3aab0b1094cf4bf0a1`:

```sh
cargo build --release --locked --features benchmark --example display_benchmark
cargo run --release --locked --features benchmark --example display_benchmark -- 60 raw
cargo run --release --locked --features benchmark --example display_benchmark -- 60 rdp6
cargo run --release --locked --features benchmark --example display_benchmark -- 60 nsc
```

`rfx` is also supported for additional RemoteFX observations, but was not part of
the recorded timing set. The opt-in `benchmark` feature exposes the pinned
encoder's benchmark API; normal executable builds do not need that feature.

```sh
cargo test --locked --features benchmark --example display_benchmark
cargo build --locked
xvfb-run -a -s '-screen 0 1280x1024x24' /usr/bin/python3 tests/e2e_freerdp.py
xvfb-run -a -s '-screen 0 1280x1024x24' /usr/bin/python3 tests/display_e2e.py
xvfb-run -a -s '-screen 0 1280x1024x24' /usr/bin/python3 tests/display_e2e.py --codec nsc
```

## Interoperability evidence for the original candidate

At `45d1a066`, the real FreeRDP 3.15 fixture passed initial client-size negotiation, automatic
800×600 → 640×800 portrait resizing, aspect-preserving black bars, partial
updates and their restoration, scaled right/bottom edge changes, transformed
mouse clicks, source desktop resizing, reconnect snapshots, fixed 1024×768 and
native resolution. It also passes when the client is configured to advertise
NSCodec without RemoteFX. These checks inspect a rendered synthetic desktop,
not just a successful handshake.

That run also passed NLA rejection, valid credentials,
keyboard/mouse input, idle-peer admission, unsuccessful-peer input isolation,
concurrent-client rejection, late-client snapshots and clean backend EOF. The
actual pinned RDP6 encoder test covers odd 201×399 and 641×481 canvases,
non-four-aligned 202×300, scaled edge changes and a one-pixel bottom source row;
it parses emitted bitmap PDUs and verifies every presented pixel is covered.

No physical macOS Screen Sharing + iPad Windows App session was tested here.
These changes adjust the RDP presentation canvas; they do not change the Mac's
physical display mode or implement the separate RFB SetDesktopSize extension.
