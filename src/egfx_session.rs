//! Session-local EGFX producer. Not reachable from the CLI until socket-level tests pass.
use crate::{
    egfx::{Publish, SnapshotSurface},
    framebuffer::Frame,
};
use ironrdp_dvc::encode_dvc_messages;
use ironrdp_egfx::{
    pdu::{CapabilitiesAdvertisePdu, CapabilitySet},
    server::{GraphicsPipelineHandler, GraphicsPipelineServer},
};
use ironrdp_server::{
    EgfxServerMessage, GfxDvcBridge, GfxServerFactory, GfxServerHandle, ServerError,
    ServerErrorExt, ServerEvent, ServerEventSender, ServerResult,
};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::sync::{Notify, mpsc, watch};

#[derive(Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Legacy,
    Graphics {
        fresh: bool,
        pending: Option<u32>,
    },
    Ended,
}

#[derive(Default)]
struct Signals {
    phase: Mutex<Phase>,
    wake: Notify,
}

struct Callbacks(Arc<Signals>);
impl GraphicsPipelineHandler for Callbacks {
    fn capabilities_advertise(&mut self, _: &CapabilitiesAdvertisePdu) {}
    fn on_ready(&mut self, _: &CapabilitySet) {
        let mut phase = self.0.phase.lock().expect("EGFX phase");
        *phase = match *phase {
            // IronRDP drops its ACK tracker on renegotiation. Do not use this
            // to enqueue a second batch before the previous one was consumed.
            Phase::Graphics {
                pending: Some(_), ..
            }
            | Phase::Ended => Phase::Ended,
            _ => Phase::Graphics {
                fresh: true,
                pending: None,
            },
        };
        self.0.wake.notify_one();
    }
    fn on_frame_ack(&mut self, id: u32, queue_depth: u32, _: u32) {
        let mut phase = self.0.phase.lock().expect("EGFX phase");
        if queue_depth == u32::MAX {
            // IronRDP's sender channel has no completion or queue watermark.
            // Do not keep sending after the client suspends ACKs.
            *phase = Phase::Ended;
        } else if let Phase::Graphics { pending, .. } = &mut *phase
            && *pending == Some(id)
        {
            *pending = None;
        }
        self.0.wake.notify_one();
    }
    fn on_close(&mut self) {
        let mut phase = self.0.phase.lock().expect("EGFX phase");
        if *phase != Phase::Legacy {
            *phase = Phase::Ended;
            self.0.wake.notify_one();
        }
    }
}

pub(crate) struct Factory {
    signals: Arc<Signals>,
    server: GfxServerHandle,
}
impl ServerEventSender for Factory {
    fn set_sender(&mut self, _: mpsc::UnboundedSender<ServerEvent>) {}
}
impl GfxServerFactory for Factory {
    fn build_gfx_handler(&self) -> Box<dyn GraphicsPipelineHandler> {
        Box::new(Callbacks(self.signals.clone()))
    }
    fn build_server_with_handle(&self) -> Option<(GfxDvcBridge, GfxServerHandle)> {
        Some((GfxDvcBridge::new(self.server.clone()), self.server.clone()))
    }
}

pub(crate) struct Output {
    sender: mpsc::UnboundedSender<ServerEvent>,
    surface: SnapshotSurface,
    sent: Option<Arc<Frame>>,
    started: Instant,
}

#[derive(Clone)]
pub(crate) struct Graphics {
    signals: Arc<Signals>,
    server: GfxServerHandle,
}

pub(crate) enum Next {
    Legacy,
    End,
}

impl Graphics {
    pub(crate) fn new() -> (Self, Factory) {
        let signals = Arc::new(Signals::default());
        let server = Arc::new(Mutex::new(GraphicsPipelineServer::new(Box::new(
            Callbacks(signals.clone()),
        ))));
        let factory = Factory {
            signals: signals.clone(),
            server: server.clone(),
        };
        (Self { signals, server }, factory)
    }
    pub(crate) fn output(sender: mpsc::UnboundedSender<ServerEvent>) -> Output {
        Output {
            sender,
            surface: SnapshotSurface::default(),
            sent: None,
            started: Instant::now(),
        }
    }
    pub(crate) async fn ready(&self) {
        self.signals.wake.notified().await;
    }
    pub(crate) async fn drive(
        &self,
        frames: &mut watch::Receiver<Arc<Frame>>,
        output: &mut Output,
    ) -> ServerResult<Next> {
        loop {
            {
                // Same lock order as the incoming graphics callbacks.
                let mut server = self.server.lock().expect("EGFX server");
                let mut phase = self.signals.phase.lock().expect("EGFX phase");
                match &mut *phase {
                    Phase::Legacy => return Ok(Next::Legacy),
                    Phase::Ended => return Ok(Next::End),
                    Phase::Graphics {
                        fresh,
                        pending: pending @ None,
                    } => {
                        let frame = frames.borrow_and_update().clone();
                        if *fresh
                            || output
                                .sent
                                .as_ref()
                                .is_none_or(|sent| !Arc::ptr_eq(sent, &frame))
                        {
                            let channel = server.channel_id().ok_or_else(|| {
                                ServerError::reason("EGFX output", "channel not open")
                            })?;
                            let ms = u32::try_from(
                                output.started.elapsed().as_millis() % (u128::from(u32::MAX) + 1),
                            )
                            .expect("bounded timestamp");
                            let result =
                                output
                                    .surface
                                    .publish(&mut server, &frame, ms)
                                    .map_err(|_| {
                                        ServerError::reason("EGFX output", "snapshot refused")
                                    })?;
                            if let Publish::Queued(id) = result {
                                let messages = encode_dvc_messages(
                                    channel,
                                    server.drain_output(),
                                    ironrdp_svc::ChannelFlags::empty(),
                                )
                                .map_err(ServerError::encode)?;
                                output
                                    .sender
                                    .send(ServerEvent::Egfx(EgfxServerMessage::SendMessages {
                                        messages,
                                    }))
                                    .map_err(|_| {
                                        ServerError::reason("EGFX output", "connection ended")
                                    })?;
                                output.sent = Some(frame);
                                *fresh = false;
                                *pending = Some(id);
                            }
                        }
                    }
                    Phase::Graphics { .. } => {}
                }
            }
            tokio::select! {
                _ = self.signals.wake.notified() => {},
                changed = frames.changed() => {
                    if changed.is_err() { return Ok(Next::End); }
                    // Keep one outstanding frame and coalesce snapshots; wait
                    // for its ACK without letting a changed watch busy-loop.
                    frames.borrow_and_update();
                }
            }
        }
    }
}
