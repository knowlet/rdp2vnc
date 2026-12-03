# VNC pointer shape for the RDP bridge

2026-12-03: implement RFC 6143 section 7.8.1 Cursor decoding, not a desktop overlay.
The VNC pseudo-rectangle gives a top-left hot spot, BGRX pixels in our requested pixel
format, and a row-padded, MSB-first visibility mask. Source:
https://www.rfc-editor.org/rfc/rfc6143.html#section-7.8.1

IronRDP already encodes New Pointer updates on our pinned source
https://github.com/Devolutions/IronRDP/blob/8e76c3168da578826d8fd707503655ea16bd3392/crates/ironrdp-server/src/encoder/mod.rs
(MIT/Apache-2.0). Its RGBAPointer data is passed unchanged as the XOR mask.
FreeRDP 3.33.1's receiver in libfreerdp/codec/color.c (Apache-2.0) confirms that
the native pointer expects BGRA and bottom-up rows. Reference only; no code copied.
IronVNC currently discards RichCursor payloads rather than forwarding them.

Use a separate latest-value channel. Send initial framebuffer before cursor, replay
shape on a new RDP display, and leave clients which send no Cursor updates on their
normal default. Fit large shapes inside 32×32 for clients without Large Pointer.
Test mask orientation, transparency, color channels, limits, cursor-only updates,
and replay. Actual macOS Screen Sharing and iPad Windows App remain manual gates.
RFB Cursor does not report pointer position. This change does not negotiate a
server-specific position extension or change input-coordinate mapping.
