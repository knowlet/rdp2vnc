# Architecture and deliberate boundaries

## Two independent security endpoints

`mstsc -> RDP/TLS/NLA listener -> framebuffer/input adapter -> RFB client -> VNC desktop`.

RDP client credentials authenticate the gateway. VNC/ARD credentials authenticate the backend. A successful VNC login never grants unauthenticated RDP access. TLS-only and legacy RDP are not exposed by the CLI. A 30-second deadline covers RDP connection setup; subsequent sessions can remain open. Up to eight unauthenticated connections can negotiate concurrently; only a successfully authenticated connection can claim the single desktop slot. New connections are closed while that slot is occupied or the handshake limit is reached. Input and display access are gated on admission, and failed contenders cannot reset the active client. These bounds do not replace firewall/rate-limit protection against distributed connection floods.

The backend is connected before the RDP listener is opened. The whole initial VNC/SSH handshake has a 30-second deadline. DNS/TCP setup has an additional 10-second limit. Authentication failures terminate without downgrade retries. An explicit CA file requires X509 VeNCrypt, even on loopback or an SSH connection; it cannot be silently bypassed.

System OpenSSH is launched without a shell, with validated arguments, `BatchMode=yes`, `StrictHostKeyChecking=yes`, keepalives, and `-W`. It must terminate on the VNC host and forward only to loopback, avoiding an unencrypted final network hop. The child is owned by the transport and terminated on drop. New host-key enrollment remains an explicit user task.

Classic DES VNC authentication and ARD's DH/MD5/AES credential exchange are compatibility mechanisms, not modern transport encryption or server authentication. ARD group sizes and public values are bounded/checked, but this is not a new cryptographic protocol or a claim of constant-time BigUint arithmetic. Sensitive buffers use zeroization where supported; upstream credential strings and big integers are not guaranteed to be wiped from every allocation.

## Frame ownership

`rfb.rs` owns the authoritative BGRX framebuffer. Raw/Hextile/ZRLE updates and overlapping CopyRect operations are applied there. A Tokio watch channel retains the latest complete snapshot, not an unbounded backlog of deltas. Slow RDP clients may skip obsolete snapshots without corrupting CopyRect dependencies. Every new RDP client receives a complete snapshot, even if the VNC desktop is static.

Snapshots share unchanged 64×64 tiles through `Arc`. Publication compares only touched tiles and suppresses redundant images. Sparse changes allocate tightly packed pixel buffers only for changed tiles. When more than half the tile area changes, a single contiguous pixel clone backs all new strided tile views; the renderer can hand off its packed row bands without gathering another complete copy. Dense publications replace all tile identities so a current snapshot cannot accumulate old full-frame backing allocations across dense updates.

Each RDP session compares the newest complete snapshot against its last presented snapshot. Changed tile runs are merged into bounded rectangles; full/fragmented motion falls back to painting the content region. Scaling and pointer input use the same global, endpoint-preserving nearest-neighbor transform. A canvas or source geometry change repaints the whole canvas, including black bars. Pending rectangles are drained before consuming a newer snapshot; resizing clears the old batch and forces a complete repaint after reactivation.

The adapter sends packed bitmap rectangles, with native sparse tiles and contiguous full-motion row bands sharing `Bytes` storage. Complete canvases are emitted as two bands so the pinned IronRDP encoder does not initialize its redundant whole-desktop comparison cache. Damage correctness already belongs to this adapter. This also avoids an upstream legacy RDP6 path that mishandles minimal-span strided subrectangles. Rectangle widths are expanded to multiples of four inside the canvas; an unaligned right edge uses an overlapping four-pixel strip sampled from the same authoritative image.

The default `auto` canvas adopts the client's initial negotiated dimensions and single-monitor Display Control requests. Fixed and native modes ignore client canvas requests. Native source DesktopSize changes emit RDP Resize before new pixels; auto/fixed modes preserve their canvas and refit the source. A newer pending layout survives acknowledgement of an earlier resize. Client window size does not reconfigure the Mac's physical monitors. No unimplemented RFB encoding is advertised. Unknown payload types fail closed rather than attempting an unsafe guessed skip.

RDP capabilities include the existing RemoteFX codecs plus the compiled NSCodec encoder for clients that offer only that legacy codec. The latter negotiates the client's color-loss level without advertising unsupported chroma subsampling or dynamic fidelity. Codec support is a negotiation result, not proof of a particular iPad's negotiated codec.

## Limits and cancellation

Frame: at most 8192 per dimension and 16,777,216 pixels. Text: bounded per message, at most 1 MiB clipboard discard. Compressed rectangle: 32 MiB; decompressed ZRLE has a rectangle-derived ceiling and a 128 MiB absolute cap. Rectangle count: 4096, including LastRect streams. Input queue: 256 events. Held keys: 256. Consecutive pointer motion is coalesced, and stale motion may be dropped under pressure. A full queue for key/button edges terminates the bridge rather than silently dropping a key-release.

RFB parsing has a dedicated reader so asynchronous input events cannot cancel a partially read packet and desynchronize the stream. Writes have a 10-second operation timeout. No generic receive-idle timeout is imposed on static desktops. A peer that stalls midway through an update remains a resource-exhaustion consideration; this initial gateway is not intended for hostile public service deployment.

Key releases use the keysym recorded at key-down, even when Shift/lock state changes. Disconnect/Ctrl+C sends a best-effort reset with a deadline before closing the transport. The VNC worker's JoinHandle is consumed only once. Backend EOF is an error, not a stale-display reconnect loop.

## Dependencies and reproducibility

IronRDP is pinned to `8e76c3168da578826d8fd707503655ea16bd3392`. Its published `ironrdp-server 0.13.0` API predates the button-coordinate and post-authentication lifecycle hooks used here, despite the development crate retaining that version number. This explicit Git pin avoids silently building against either an incompatible crates.io API or a moving branch. `Cargo.lock` covers transitive dependencies; builds/tests use `--locked`.

Application code forbids unsafe Rust. This does not imply that every transitive dependency is Rust-only, free of unsafe code, audited, or vulnerability-free. Dependency advisories and native platform tests remain necessary before a production release.
