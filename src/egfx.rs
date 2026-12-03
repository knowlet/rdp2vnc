//! Experimental framebuffer-to-EGFX adapter. No listener or transport is enabled by this module.
use crate::framebuffer::{Frame, MAX_DIMENSION, MAX_PIXELS};
use anyhow::{Result, ensure};
use ironrdp_egfx::server::GraphicsPipelineServer;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Publish {
    /// Channel negotiation is incomplete. Do not treat this as a delivered frame.
    NotReady,
    /// Keep only the latest complete snapshot and retry when the peer acknowledges.
    Backpressured,
    /// The frame is in the EGFX output queue, not necessarily delivered.
    Queued(u32),
}

/// Own one publisher per negotiated, admitted client; do not share it across sessions.
/// This experiment uses one mapped XRGB surface at (0, 0).
#[derive(Default)]
pub struct SnapshotSurface {
    surface: Option<u16>,
}

impl SnapshotSurface {
    /// Queue a complete bounded BGRX snapshot. The caller drains output on the same server.
    /// The timestamp is milliseconds from a monotonic session-local clock.
    pub fn publish(
        &mut self,
        server: &mut GraphicsPipelineServer,
        frame: &Frame,
        timestamp_ms: u32,
    ) -> Result<Publish> {
        let (width, height) = (frame.width, frame.height);
        let pixels = usize::from(width) * usize::from(height);
        ensure!(
            width > 0
                && height > 0
                && width <= MAX_DIMENSION
                && height <= MAX_DIMENSION
                && pixels <= MAX_PIXELS
                && frame.pixels.len() == pixels * 4,
            "invalid BGRX snapshot"
        );
        if !server.is_ready() {
            return Ok(Publish::NotReady);
        }
        if server.should_backpressure() {
            return Ok(Publish::Backpressured);
        }

        let size = (width, height);
        let surface = match self.surface.filter(|&id| {
            server.get_surface(id).is_some_and(|s| {
                (s.width, s.height) == size && s.is_mapped && server.output_dimensions() == size
            })
        }) {
            Some(id) => id,
            None => {
                // resize drops stale surfaces and emits ResetGraphics. On first creation the
                // pinned server automatically emits the initial ResetGraphics before CreateSurface.
                if self.surface.is_some() && server.output_dimensions() != size {
                    server.resize(width, height);
                } else {
                    server.set_output_dimensions(width, height);
                }
                let id = server
                    .create_surface(width, height)
                    .ok_or_else(|| anyhow::anyhow!("EGFX surface not created"))?;
                ensure!(
                    server.map_surface_to_output(id, 0, 0),
                    "EGFX surface not mapped"
                );
                self.surface = Some(id);
                id
            }
        };
        let frame_id = server
            .send_uncompressed_frame(surface, &frame.pixels, width, height, timestamp_ms)
            .ok_or_else(|| anyhow::anyhow!("ready EGFX surface refused the snapshot"))?;
        Ok(Publish::Queued(frame_id))
    }
}
