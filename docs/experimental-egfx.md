# Reliable UDP: first graphics milestone

**Status:** the CLI still uses TCP. The opt-in `experimental-egfx` Cargo feature builds a framebuffer producer for a negotiated graphics channel; it does not bind a socket, change authentication or select a network transport.

## Run the pixel test

```sh
cargo test --locked --features experimental-egfx --test egfx_pixels
```

The test negotiates the pinned IronRDP graphics server and client in memory, encodes the bridge's BGRX `Frame` into an XRGB surface and compares the client's composited RGBA output against the source. It covers an update, resize, renegotiation, unacknowledged-frame backpressure and malformed buffer lengths. The raw codec is a correctness reference, **not** a bandwidth optimization. No H.264 codec, private desktop or network capture is required.

## Why a UDP port alone does not deliver pixels

At [the audited develop revision](https://github.com/knowlet/rdp2vnc/blob/703824a223c7cbf4c50751287bcf3f965d53ef61/src/bridge.rs), the active bridge emits legacy bitmap and resize updates. IronRDP [moves EGFX dynamic-channel messages](https://github.com/Devolutions/IronRDP/blob/8e76c3168da578826d8fd707503655ea16bd3392/crates/ironrdp-server/src/server.rs#L3503-L3596), not those bitmap updates. Its [Soft-Sync transport test](https://github.com/Devolutions/IronRDP/blob/8e76c3168da578826d8fd707503655ea16bd3392/crates/ironrdp-testsuite-extra/tests/e2e.rs#L1297-L1310) routes a marker payload, not a desktop image. Neither that test nor the pixel test above establishes end-to-end UDP delivery by this app.

## Gate for exposing an experimental runtime option

1. Build a per-connection [EGFX factory with a shared server handle](https://github.com/Devolutions/IronRDP/blob/8e76c3168da578826d8fd707503655ea16bd3392/crates/ironrdp-server/src/gfx.rs#L20-L45). Start its producer **only** for the authenticated desktop-slot winner. Until graphics negotiation succeeds, retain the existing bitmap path; never send two pixel streams for a frame. On readiness, send the latest complete snapshot even for an idle desktop. Coalesce while waiting for an ACK; cap queued bytes and frames. Tie producer lifetime to the connection and graphics channel.
2. Only when explicitly requested, use [the upstream UDP builder](https://github.com/Devolutions/IronRDP/blob/8e76c3168da578826d8fd707503655ea16bd3392/crates/ironrdp-server/src/builder.rs#L483-L512) on the same address/port as the accepted TCP listener. For the custom accept loop pass `stream.local_addr()` to `set_connection_local_addr` where necessary. Preserve loopback by default, the remote-bind guard, the same TLS identity and mandatory NLA. No UDP listener on the VNC leg.
3. In an isolated, certificate-verified client/server test, record the actual socket address, Soft-Sync routing of the EGFX channel and decoded, uniquely marked pixels *after* migration. Compare no option, a client declining UDP, a blocked UDP port, and negotiated UDP. An early failure stays on TCP; a tunnel lost **after** channel migration must end that connection. Verify clean reauthentication, no stale pixels/input, and competing handshakes without unbounded sockets.
4. Test the iPad Windows App with UDP off and on, using the same private endpoint, synthetic content, dimensions and motion. Record client version, negotiated transport, observed frame delivery and input latency. A client checkbox, a bound socket, Tailscale's own UDP packets, or a successful login is not evidence of graphics over reliable RDP UDP.

Keep TCP as the default. Do not advertise iPad interoperability or better frame rate until measured.
