pub use crate::render::Renderer;
use crate::{
    framebuffer::{MAX_DIMENSION, MAX_PIXELS, Snapshot},
    input::Handler,
    rfb::Input,
    viewport::{Resolution, Viewport},
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout;
use ironrdp_pdu::rdp::capability_sets::{
    BitmapCodecs, Codec, CodecProperty, NsCodec, server_codecs_capabilities,
};
use ironrdp_server::{
    BitmapUpdate, ConnectionHandler, ConnectionInfo, Credentials, DesktopSize, DisplayContext,
    DisplayUpdate, KeyboardEvent, MouseButton, MouseEvent, RdpServer, RdpServerDisplay,
    RdpServerDisplayUpdates, RdpServerInputHandler, ServerError, ServerErrorExt, ServerResult,
};
use std::{
    collections::VecDeque,
    future::{Future, poll_fn},
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Notify, mpsc, watch},
};
use tokio_rustls::TlsAcceptor;

const MAX_INITIAL_CANVAS_SIDE: u16 = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Activation {
    Initial,
    Confirmed,
    Running,
    Rejected,
}

struct Display {
    frames: watch::Receiver<Arc<Snapshot>>,
    resolution: Resolution,
    negotiated_size: Arc<Mutex<Option<(u16, u16)>>>,
    requested: watch::Sender<Option<(u16, u16)>>,
    viewport: Arc<Mutex<Viewport>>,
    admission: Option<Arc<Admission>>,
    activation: Activation,
}
impl Display {
    fn new(frames: watch::Receiver<Arc<Snapshot>>, resolution: Resolution) -> Self {
        let source = {
            let frame = frames.borrow();
            (frame.width, frame.height)
        };
        let canvas = match resolution {
            Resolution::Fixed(width, height) => (width, height),
            _ => source,
        };
        let (requested, _) = watch::channel(None);
        Self {
            frames,
            resolution,
            negotiated_size: Arc::new(Mutex::new(None)),
            requested,
            viewport: Arc::new(Mutex::new(
                Viewport::new(source, canvas).expect("validated display size"),
            )),
            admission: None,
            activation: Activation::Initial,
        }
    }
    fn dimensions(&self) -> (u16, u16) {
        let mut size = self.negotiated_size.lock().expect("display size lock");
        *size.get_or_insert_with(|| match self.resolution {
            Resolution::Fixed(width, height) => (width, height),
            _ => {
                let frame = self.frames.borrow();
                (frame.width, frame.height)
            }
        })
    }

    fn prepare_input(&self, canvas: (u16, u16)) {
        let source = {
            let frame = self.frames.borrow();
            (frame.width, frame.height)
        };
        let viewport = Viewport::new(source, canvas).expect("validated display size");
        if let Some(admission) = &self.admission {
            let mut pointer = admission.pointer.lock().expect("pointer presentation lock");
            *self.viewport.lock().expect("viewport lock") = viewport;
            pointer.reactivating = false;
            admission.presentation_ready.store(true, Ordering::Release);
        } else {
            *self.viewport.lock().expect("viewport lock") = viewport;
        }
    }

    fn start_updates(&mut self) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        if self
            .admission
            .as_ref()
            .is_some_and(|a| !a.admitted.load(Ordering::Acquire))
        {
            return Err(ServerError::reason("session admission", "desktop is busy"));
        }
        let size = self.dimensions();
        // The acceptor may already have advertised a client-selected canvas.
        // Do not send guessed geometry if a client omits the Bitmap capability
        // (or a future upstream change skips the callback). Require a fresh
        // confirmation on each activation, not merely once per connection.
        if self.resolution == Resolution::Auto {
            if self.activation != Activation::Confirmed {
                return Err(ServerError::reason(
                    "RDP canvas",
                    "missing or inconsistent Bitmap dimensions",
                ));
            }
            self.activation = Activation::Running;
        }
        // Updates start after the server drains input buffered during activation.
        // Do not unlock input earlier, even when the canvas is already known.
        self.prepare_input(size);
        Ok(Box::new(Updates {
            frames: self.frames.clone(),
            requested: self.requested.subscribe(),
            resolution: self.resolution,
            first: true,
            size,
            negotiated_size: self.negotiated_size.clone(),
            admission: self.admission.clone(),
            viewport: self.viewport.clone(),
            renderer: Renderer::new(),
            pending: VecDeque::new(),
        }))
    }
}

fn valid_canvas(width: u16, height: u16) -> bool {
    (200..=MAX_DIMENSION).contains(&width)
        && (200..=MAX_DIMENSION).contains(&height)
        && usize::from(width) * usize::from(height) <= MAX_PIXELS
}

struct Updates {
    frames: watch::Receiver<Arc<Snapshot>>,
    requested: watch::Receiver<Option<(u16, u16)>>,
    resolution: Resolution,
    first: bool,
    size: (u16, u16),
    negotiated_size: Arc<Mutex<Option<(u16, u16)>>>,
    admission: Option<Arc<Admission>>,
    viewport: Arc<Mutex<Viewport>>,
    renderer: Renderer,
    pending: VecDeque<BitmapUpdate>,
}
#[async_trait]
impl RdpServerDisplay for Display {
    async fn size(&mut self) -> DesktopSize {
        // Negotiation and encoder setup must see one committed canvas size.
        let (width, height) = self.dimensions();
        DesktopSize { width, height }
    }
    async fn request_initial_size(&mut self, client: DesktopSize) -> DesktopSize {
        if self.resolution == Resolution::Auto {
            let size = (client.width, client.height);
            let matches_offer = match self.activation {
                // A non-resizing client may echo its original dimensions even
                // when the acceptor has clamped its GCC request. It has not
                // agreed to the smaller desktop; do not draw into either guess.
                Activation::Initial => {
                    client.width <= MAX_INITIAL_CANVAS_SIDE
                        && client.height <= MAX_INITIAL_CANVAS_SIDE
                }
                // A later activation acknowledges OUR previously emitted Resize,
                // which can exceed the initial ceiling but not the pixel budget.
                Activation::Running | Activation::Confirmed => size == self.dimensions(),
                Activation::Rejected => false,
            };
            if !matches_offer || !valid_canvas(client.width, client.height) {
                self.activation = Activation::Rejected;
                return self.size().await;
            }
            self.activation = Activation::Confirmed;
            *self.negotiated_size.lock().expect("display size lock") = Some(size);
            // Reactivation acknowledges a size already emitted by Updates.
            // A newer layout may have arrived in the meantime; preserve it.
            if self.requested.borrow().is_none() {
                self.requested.send_replace(Some(size));
            }
            tracing::info!(
                width = client.width,
                height = client.height,
                "RDP canvas negotiated; aspect ratio preserved"
            );
        }
        self.size().await
    }
    fn request_layout(&mut self, layout: DisplayControlMonitorLayout) {
        if self.resolution != Resolution::Auto
            || self
                .admission
                .as_ref()
                .is_some_and(|a| !a.admitted.load(Ordering::Acquire))
            || layout.monitors().len() != 1
        {
            return;
        }
        let (width, height) = layout.monitors()[0].dimensions();
        let (Ok(width), Ok(height)) = (u16::try_from(width), u16::try_from(height)) else {
            return;
        };
        if !valid_canvas(width, height) || width % 2 != 0 {
            tracing::warn!(
                width,
                height,
                "Ignoring oversized or invalid RDP canvas request"
            );
            return;
        }
        if *self.requested.borrow() != Some((width, height)) {
            self.requested.send_replace(Some((width, height)));
            tracing::info!(width, height, "RDP canvas resize requested");
        }
    }
    async fn updates(
        &mut self,
        _ctx: DisplayContext,
    ) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        self.start_updates()
    }
}
#[async_trait]
impl RdpServerDisplayUpdates for Updates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        loop {
            let requested = *self.requested.borrow_and_update();
            let frame = self.frames.borrow().clone();
            let desired = match self.resolution {
                Resolution::Native => (frame.width, frame.height),
                Resolution::Fixed(width, height) => (width, height),
                Resolution::Auto => requested.unwrap_or(self.size),
            };
            if desired != self.size {
                self.size = desired;
                *self.negotiated_size.lock().expect("display size lock") = Some(desired);
                // Resize requests a new canvas, but it is not yet active.
                // IronRDP delivers its queued pointer events before updates() on
                // reactivation. Keep the last active viewport through that drain.
                if let Some(admission) = &self.admission {
                    admission
                        .pointer
                        .lock()
                        .expect("pointer presentation lock")
                        .reactivating = true;
                }
                // A resize interrupts the old batch. A full image after
                // reactivation restores every pixel, including all letterbox bars.
                self.pending.clear();
                self.renderer = Renderer::new();
                self.first = true;
                return Ok(Some(DisplayUpdate::Resize(DesktopSize {
                    width: desired.0,
                    height: desired.1,
                })));
            }
            if let Some(update) = self.pending.pop_front() {
                return Ok(Some(DisplayUpdate::Bitmap(update)));
            }
            if self.first || self.frames.has_changed().unwrap_or(false) {
                self.first = false;
                let frame = self.frames.borrow_and_update().clone();
                let viewport = Viewport::new((frame.width, frame.height), self.size)
                    .expect("validated display size");
                {
                    let _pointer = self
                        .admission
                        .as_ref()
                        .map(|a| a.pointer.lock().expect("pointer presentation lock"));
                    *self.viewport.lock().expect("viewport lock") = viewport;
                }
                self.pending = self.renderer.render(frame, viewport).into();
                continue;
            }
            tokio::select! {
                result = self.frames.changed() => {
                    if result.is_err() { return Ok(None); }
                    // changed() marks the watch version seen. Keep an explicit
                    // refresh flag so the next loop consumes that snapshot.
                    self.first = true;
                },
                result = self.requested.changed() => if result.is_err() { return Ok(None); },
            }
        }
    }
}
#[derive(Default)]
struct PointerPresentation {
    reactivating: bool,
    held: u8,
}

fn pointer_button_mask(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Middle => 2,
        MouseButton::Right => 4,
        _ => 0,
    }
}

// The pinned IronRDP callback runs after credential validation and before
// buffered input is dispatched. Claim the desktop synchronously in that hook:
// cancelling a losing future later is too late to prevent input leakage.
struct Admission {
    active: Arc<AtomicBool>,
    admitted: AtomicBool,
    presentation_ready: AtomicBool,
    pointer: Mutex<PointerPresentation>,
    resolved: Notify,
}
impl Admission {
    fn new(active: Arc<AtomicBool>) -> Self {
        Self {
            active,
            admitted: AtomicBool::new(false),
            presentation_ready: AtomicBool::new(false),
            pointer: Mutex::new(PointerPresentation::default()),
            resolved: Notify::new(),
        }
    }
    fn authenticate(&self) {
        let admitted = self
            .active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        self.admitted.store(admitted, Ordering::Release);
        self.resolved.notify_one();
    }
    fn accepts_input(&self) -> bool {
        self.admitted.load(Ordering::Acquire) && self.presentation_ready.load(Ordering::Acquire)
    }
    async fn finish(&self, inputs: &mpsc::Sender<Input>) -> Result<()> {
        if self.admitted.load(Ordering::Acquire) {
            inputs
                .send(Input::Reset)
                .await
                .context("VNC input writer stopped")?;
            self.admitted.store(false, Ordering::Release);
            self.active.store(false, Ordering::Release);
        }
        Ok(())
    }
}
struct Lifecycle(Arc<Admission>);
impl ConnectionHandler for Lifecycle {
    fn on_connection_info(&mut self, _info: &ConnectionInfo) {
        self.0.authenticate();
    }
}
struct AdmittedInput {
    admission: Arc<Admission>,
    handler: Handler,
}
impl RdpServerInputHandler for AdmittedInput {
    fn keyboard(&mut self, event: KeyboardEvent) {
        // IronRDP dispatches buffered handshake input after sizing but before
        // the first display update stream. Discard early input edges; preserve
        // only authenticated lock-state metadata, which emits no VNC event.
        // Otherwise pointer coordinates and held-key state would be wrong.
        if self.admission.accepts_input()
            || (self.admission.admitted.load(Ordering::Acquire)
                && matches!(event, KeyboardEvent::Synchronize(_)))
        {
            self.handler.keyboard(event);
        }
    }
    fn mouse(&mut self, event: MouseEvent) {
        let mut pointer = self
            .admission
            .pointer
            .lock()
            .expect("pointer presentation lock");
        if !self.admission.accepts_input() {
            return;
        }
        let (button, pressed) = match &event {
            MouseEvent::Button {
                button, pressed, ..
            }
            | MouseEvent::ButtonRel {
                button, pressed, ..
            } => (*button, *pressed),
            _ => {
                if !pointer.reactivating {
                    self.handler.mouse(event);
                }
                return;
            }
        };
        let bit = pointer_button_mask(button);
        if bit == 0 {
            return;
        }
        if pressed {
            if !pointer.reactivating {
                pointer.held |= bit;
                self.handler.mouse(event);
            }
            return;
        }
        // A discarded press cannot create a release (and an implicit pointer
        // move) after the new canvas becomes active. A button that is already
        // held must still be released, even through the reactivation backlog.
        if pointer.held & bit == 0 {
            return;
        }
        pointer.held &= !bit;
        if pointer.reactivating {
            // The writer has the exact last source position. Even a zero
            // delta could move it by quantizing through a changed viewport.
            self.handler.release_pointer_in_place(bit);
        } else {
            self.handler.mouse(event);
        }
    }
}

pub struct Settings {
    pub listen: SocketAddr,
    pub tls: TlsAcceptor,
    pub public_key: Vec<u8>,
    pub credentials: Credentials,
    pub read_only: bool,
    pub mac: bool,
    pub resolution: Resolution,
    pub nscodec: bool,
}

fn bitmap_codecs(nscodec: bool) -> BitmapCodecs {
    // The upstream defaults already advertise RemoteFX. Some Microsoft clients
    // advertise only NSCodec; include its compiled encoder instead of falling
    // back to uncompressed SurfaceBits. Negotiation still chooses the codec.
    let mut codecs = server_codecs_capabilities(&[]).expect("static codec configuration");
    if nscodec {
        codecs.0.push(Codec {
            id: 0,
            property: CodecProperty::NsCodec(NsCodec {
                is_dynamic_fidelity_allowed: false,
                is_subsampling_allowed: false,
                color_loss_level: 7,
            }),
        });
    }
    codecs
}

async fn serve(
    stream: TcpStream,
    settings: &Settings,
    frames: watch::Receiver<Arc<Snapshot>>,
    inputs: mpsc::Sender<Input>,
    fatal: Arc<Notify>,
    admission: Arc<Admission>,
) -> Result<()> {
    let mut display = Display::new(frames, settings.resolution);
    let viewport = display.viewport.clone();
    display.admission = Some(admission.clone());
    let mut server = RdpServer::builder()
        .with_addr(settings.listen)
        .with_hybrid(settings.tls.clone(), settings.public_key.clone())
        .with_input_handler(AdmittedInput {
            admission: admission.clone(),
            handler: Handler::new(inputs, fatal, settings.read_only, settings.mac)
                .with_viewport(viewport),
        })
        .with_display_handler(display)
        .with_bitmap_codecs(bitmap_codecs(settings.nscodec))
        .with_honor_client_desktop_size((settings.resolution == Resolution::Auto).then_some(
            DesktopSize {
                width: MAX_INITIAL_CANVAS_SIDE,
                height: MAX_INITIAL_CANVAS_SIDE,
            },
        ))
        .with_connection_handler(Some(Box::new(Lifecycle(admission.clone()))))
        .build();
    server.set_credentials(Some(settings.credentials.clone()));
    // No legacy security, no TLS-only fallback, and no automatic-reconnect
    // cookie that could bypass credential validation.
    let deadline = async {
        tokio::select! {
            _=admission.resolved.notified()=> {
                if admission.admitted.load(Ordering::Acquire) {
                    std::future::pending::<()>().await;
                }
                "RDP desktop already has an authenticated client"
            },
            _=tokio::time::sleep(Duration::from_secs(30))=>"RDP authentication timed out",
        }
    };
    tokio::select! {
        result=server.run_connection(stream)=>result.context("RDP connection ended"),
        reason=deadline=>Err(anyhow::anyhow!(reason)),
    }
}

const MAX_PENDING_AUTHENTICATIONS: usize = 8;
type Connection<'a> = Pin<Box<dyn Future<Output = (SocketAddr, Result<()>, Arc<Admission>)> + 'a>>;

// Poll in this task: the pinned IronRDP session future is deliberately !Send.
// Keeping the collection bounded also bounds socket and handshake state.
async fn completed(
    connections: &mut Vec<Connection<'_>>,
) -> (SocketAddr, Result<()>, Arc<Admission>) {
    poll_fn(|cx| {
        for index in 0..connections.len() {
            if let Poll::Ready(result) = connections[index].as_mut().poll(cx) {
                drop(connections.swap_remove(index));
                return Poll::Ready(result);
            }
        }
        Poll::Pending
    })
    .await
}

/// Single desktop, one authenticated RDP client, bounded parallel handshakes.
/// An idle unauthenticated peer must not reserve the active desktop slot.
pub async fn run(
    listener: TcpListener,
    settings: Settings,
    frames: watch::Receiver<Arc<Snapshot>>,
    inputs: mpsc::Sender<Input>,
    fatal: Arc<Notify>,
) -> Result<()> {
    let active = Arc::new(AtomicBool::new(false));
    let mut connections: Vec<Connection<'_>> = Vec::new();
    loop {
        tokio::select! {
            (peer, outcome, admission) = completed(&mut connections), if !connections.is_empty() => {
                // Only the winner can have sent input. Queue its reset before
                // releasing admission so a new client's input cannot overtake it.
                admission.finish(&inputs).await?;
                if let Err(error) = outcome {
                    tracing::warn!(%peer,%error,"RDP session closed");
                } else {
                    tracing::info!(%peer,"RDP client disconnected");
                }
            }
            incoming = listener.accept() => {
                let (stream, peer) = incoming?;
                if active.load(Ordering::Acquire) || connections.len() >= MAX_PENDING_AUTHENTICATIONS {
                    drop(stream);
                    continue;
                }
                stream.set_nodelay(true)?;
                tracing::info!(%peer,"RDP client connected; authenticating");
                let admission = Arc::new(Admission::new(active.clone()));
                let connection = serve(stream, &settings, frames.clone(), inputs.clone(), fatal.clone(), admission.clone());
                connections.push(Box::pin(async move {
                    (peer, connection.await, admission)
                }));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framebuffer::Frame;

    #[test]
    fn standard_codec_capabilities_include_the_nscodec_fallback() {
        let codecs = bitmap_codecs(true);
        assert!(
            bitmap_codecs(false)
                .0
                .iter()
                .all(|codec| !matches!(codec.property, CodecProperty::NsCodec(_)))
        );
        assert!(
            codecs
                .0
                .iter()
                .any(|codec| matches!(codec.property, CodecProperty::RemoteFx(_)))
        );
        assert!(
            codecs
                .0
                .iter()
                .any(|codec| matches!(codec.property, CodecProperty::ImageRemoteFx(_)))
        );
        let nscodec: Vec<_> = codecs
            .0
            .iter()
            .filter_map(|codec| match &codec.property {
                CodecProperty::NsCodec(properties) => Some((codec.id, properties)),
                _ => None,
            })
            .collect();
        assert_eq!(
            nscodec.len(),
            1,
            "NSCodec-only clients need one usable offer"
        );
        let (id, properties) = nscodec[0];
        assert_eq!(id, 0, "server capability codec IDs must be zero");
        assert!((1..=7).contains(&properties.color_loss_level));
        // The pinned encoder keeps full-resolution chroma and a fixed,
        // negotiated color-loss level; those extra modes are unimplemented.
        assert!(!properties.is_subsampling_allowed);
        assert!(!properties.is_dynamic_fidelity_allowed);
    }

    fn snapshot(width: u16, height: u16) -> Arc<Snapshot> {
        Arc::new(Frame::new(width, height).unwrap().snapshot())
    }

    fn layout(width: u32, height: u32) -> DisplayControlMonitorLayout {
        DisplayControlMonitorLayout::new_single_primary_monitor(width, height, None, None).unwrap()
    }

    async fn next_bitmap(updates: &mut dyn RdpServerDisplayUpdates) -> BitmapUpdate {
        let update = tokio::time::timeout(Duration::from_secs(2), updates.next_update())
            .await
            .expect("timed out waiting for pixels")
            .unwrap();
        let Some(DisplayUpdate::Bitmap(bitmap)) = update else {
            panic!("expected pixels");
        };
        bitmap
    }

    fn apply(screen: &mut [u8], width: u16, update: &BitmapUpdate) {
        for y in 0..usize::from(update.height.get()) {
            let offset =
                ((usize::from(update.y) + y) * usize::from(width) + usize::from(update.x)) * 4;
            let length = usize::from(update.width.get()) * 4;
            let source = y * update.stride.get();
            screen[offset..offset + length].copy_from_slice(&update.data[source..source + length]);
        }
    }

    pub(super) async fn next_canvas(
        updates: &mut dyn RdpServerDisplayUpdates,
        width: u16,
        height: u16,
    ) -> Vec<u8> {
        let total = usize::from(width) * usize::from(height);
        let mut screen = vec![0; total * 4];
        let mut covered = vec![false; total];
        let mut count = 0;
        let mut rectangles = 0;
        while count < total {
            let update = next_bitmap(updates).await;
            assert!(u32::from(update.x) + u32::from(update.width.get()) <= u32::from(width));
            assert!(u32::from(update.y) + u32::from(update.height.get()) <= u32::from(height));
            apply(&mut screen, width, &update);
            for y in update.y..update.y + update.height.get() {
                let start = usize::from(y) * usize::from(width) + usize::from(update.x);
                for pixel in &mut covered[start..start + usize::from(update.width.get())] {
                    if !*pixel {
                        *pixel = true;
                        count += 1;
                    }
                }
            }
            rectangles += 1;
            assert!(
                rectangles <= 512,
                "full refresh exceeded bounded rectangle budget"
            );
        }
        screen
    }

    #[tokio::test]
    async fn a_late_rdp_client_receives_a_complete_snapshot() {
        let mut frame = Frame::new(3840, 2160).unwrap();
        frame.pixels[0] = 42;
        let (_tx, rx) = watch::channel(Arc::new(frame.snapshot()));
        let mut display = Display::new(rx, Resolution::Native);
        let mut updates = display.start_updates().unwrap();
        let screen = next_canvas(&mut *updates, 3840, 2160).await;
        assert_eq!(screen, frame.pixels);
    }
    #[tokio::test]
    async fn resize_precedes_pixels() {
        let (tx, rx) = watch::channel(snapshot(640, 480));
        let mut display = Display::new(rx, Resolution::Native);
        let mut updates = display.start_updates().unwrap();
        updates.next_update().await.unwrap();
        tx.send_replace(snapshot(800, 600));
        assert!(matches!(
            updates.next_update().await.unwrap(),
            Some(DisplayUpdate::Resize(_))
        ));
        assert!(matches!(
            updates.next_update().await.unwrap(),
            Some(DisplayUpdate::Bitmap(_))
        ));
    }
    #[tokio::test]
    async fn resize_during_negotiation_precedes_first_pixels() {
        let (tx, rx) = watch::channel(snapshot(640, 480));
        let mut display = Display::new(rx, Resolution::Native);
        assert_eq!(display.size().await.width, 640);
        tx.send_replace(snapshot(800, 600));
        // Encoder setup must use the same dimensions as initial negotiation.
        assert_eq!(display.size().await.width, 640);
        let mut updates = display.start_updates().unwrap();
        let Some(DisplayUpdate::Resize(size)) = updates.next_update().await.unwrap() else {
            panic!("resize must precede the new framebuffer")
        };
        assert_eq!((size.width, size.height), (800, 600));
        assert_eq!(display.size().await.width, 800);
        // IronRDP recreates the update stream after resize reactivation.
        let mut reactivated = display.start_updates().unwrap();
        let screen = next_canvas(&mut *reactivated, 800, 600).await;
        assert_eq!(screen, vec![0; 800 * 600 * 4]);
    }

    #[tokio::test]
    async fn auto_adopts_client_canvas_and_retains_source_aspect_ratio() {
        let mut frame = Frame::new(800, 400).unwrap();
        frame.fill(0, 0, 800, 400, [11, 22, 33, 0]).unwrap();
        let (_tx, rx) = watch::channel(Arc::new(frame.snapshot()));
        let mut display = Display::new(rx, Resolution::Auto);
        let size = display
            .request_initial_size(DesktopSize {
                width: 640,
                height: 480,
            })
            .await;
        assert_eq!((size.width, size.height), (640, 480));
        assert_eq!(display.size().await.width, 640);
        let mut updates = display.start_updates().unwrap();
        let viewport = *display.viewport.lock().unwrap();
        assert_eq!(
            (viewport.content.width, viewport.content.height),
            (640, 320)
        );
        assert_eq!((viewport.content.x, viewport.content.y), (0, 80));
        let screen = next_canvas(&mut *updates, 640, 480).await;
        assert_eq!(&screen[..4], &[0; 4]);
        assert_eq!(&screen[80 * 640 * 4..80 * 640 * 4 + 4], &[11, 22, 33, 0]);
    }

    #[tokio::test]
    async fn dynamic_layout_interrupts_pending_damage_then_reactivates_with_full_canvas() {
        let mut frame = Frame::new(640, 480).unwrap();
        let (tx, rx) = watch::channel(Arc::new(frame.snapshot()));
        let mut display = Display::new(rx, Resolution::Auto);
        display
            .request_initial_size(DesktopSize {
                width: 640,
                height: 480,
            })
            .await;
        let mut updates = display.start_updates().unwrap();
        next_canvas(&mut *updates, 640, 480).await;
        frame.fill(0, 0, 64, 64, [11, 22, 33, 0]).unwrap();
        frame.fill(320, 320, 64, 64, [44, 55, 66, 0]).unwrap();
        tx.send_replace(Arc::new(frame.snapshot()));
        let first_region = next_bitmap(&mut *updates).await;
        assert_eq!((first_region.x, first_region.y), (0, 0));

        display.request_layout(layout(800, 800));
        let Some(DisplayUpdate::Resize(size)) = updates.next_update().await.unwrap() else {
            panic!("layout must precede the remaining old-canvas pixels");
        };
        assert_eq!((size.width, size.height), (800, 800));
        assert_eq!(display.size().await.height, 800);
        drop(updates);
        // IronRDP creates a new stream after deactivation/reactivation.
        display.request_initial_size(size).await;
        let mut reactivated = display.start_updates().unwrap();
        let screen = next_canvas(&mut *reactivated, 800, 800).await;
        assert_eq!(&screen[..4], &[0; 4]);
        assert_eq!(&screen[100 * 800 * 4..100 * 800 * 4 + 4], &[11, 22, 33, 0]);
        assert_eq!(&screen[799 * 800 * 4..799 * 800 * 4 + 4], &[0; 4]);
    }

    #[tokio::test]
    async fn reactivation_preserves_a_newer_pending_layout() {
        let (_tx, rx) = watch::channel(snapshot(640, 480));
        let mut display = Display::new(rx, Resolution::Auto);
        display
            .request_initial_size(DesktopSize {
                width: 640,
                height: 480,
            })
            .await;
        let mut updates = display.start_updates().unwrap();
        next_canvas(&mut *updates, 640, 480).await;
        display.request_layout(layout(800, 600));
        let Some(DisplayUpdate::Resize(first_size)) = updates.next_update().await.unwrap() else {
            panic!("first resize missing");
        };
        drop(updates);
        // A second rotation/window-size change can arrive before the first
        // resize finishes its RDP deactivation/reactivation sequence.
        display.request_layout(layout(1200, 800));
        let acknowledged = display.request_initial_size(first_size).await;
        assert_eq!((acknowledged.width, acknowledged.height), (800, 600));
        assert_eq!(*display.requested.borrow(), Some((1200, 800)));
        let mut reactivated = display.start_updates().unwrap();
        let Some(DisplayUpdate::Resize(latest_size)) = reactivated.next_update().await.unwrap()
        else {
            panic!("newer requested layout was lost during reactivation");
        };
        assert_eq!((latest_size.width, latest_size.height), (1200, 800));
    }

    #[tokio::test]
    async fn fixed_canvas_redraws_source_resize_without_resizing_rdp() {
        let mut frame = Frame::new(640, 480).unwrap();
        frame.fill(0, 0, 640, 480, [11, 22, 33, 0]).unwrap();
        let (tx, rx) = watch::channel(Arc::new(frame.snapshot()));
        let mut display = Display::new(rx, Resolution::Fixed(800, 600));
        let size = display
            .request_initial_size(DesktopSize {
                width: 1024,
                height: 768,
            })
            .await;
        assert_eq!((size.width, size.height), (800, 600));
        display.request_layout(layout(1200, 800));
        assert_eq!(*display.requested.borrow(), None);
        let mut updates = display.start_updates().unwrap();
        let first = next_canvas(&mut *updates, 800, 600).await;
        assert!(
            first
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| *pixel == [11, 22, 33, 0])
        );

        let mut frame = Frame::new(1280, 720).unwrap();
        frame.fill(0, 0, 1280, 720, [44, 55, 66, 0]).unwrap();
        tx.send_replace(Arc::new(frame.snapshot()));
        let screen = next_canvas(&mut *updates, 800, 600).await;
        assert_eq!(&screen[..4], &[0; 4]);
        assert_eq!(&screen[75 * 800 * 4..75 * 800 * 4 + 4], &[44, 55, 66, 0]);
        let viewport = *display.viewport.lock().unwrap();
        assert_eq!((viewport.source_width, viewport.source_height), (1280, 720));
        assert_eq!((viewport.content.y, viewport.content.height), (75, 450));
    }

    #[tokio::test]
    async fn redundant_snapshot_and_cancelled_wait_do_not_lose_later_damage() {
        let mut frame = Frame::new(640, 480).unwrap();
        let (tx, rx) = watch::channel(Arc::new(frame.snapshot()));
        let mut display = Display::new(rx, Resolution::Native);
        let mut updates = display.start_updates().unwrap();
        next_canvas(&mut *updates, 640, 480).await;
        tx.send_replace(Arc::new(frame.snapshot()));
        assert!(
            tokio::time::timeout(Duration::from_millis(10), updates.next_update())
                .await
                .is_err()
        );
        frame.fill(64, 64, 1, 1, [11, 22, 33, 0]).unwrap();
        tx.send_replace(Arc::new(frame.snapshot()));
        let bitmap = next_bitmap(&mut *updates).await;
        assert_eq!((bitmap.x, bitmap.y), (64, 64));
        assert_eq!(&bitmap.data[..4], &[11, 22, 33, 0]);
    }

    #[tokio::test]
    async fn draining_pending_batch_and_coalescing_frames_preserve_all_pixels() {
        let mut frame = Frame::new(640, 480).unwrap();
        let (tx, rx) = watch::channel(Arc::new(frame.snapshot()));
        let mut display = Display::new(rx, Resolution::Native);
        let mut updates = display.start_updates().unwrap();
        let mut screen = next_canvas(&mut *updates, 640, 480).await;
        frame.fill(0, 0, 64, 64, [11, 22, 33, 0]).unwrap();
        frame.fill(320, 320, 64, 64, [44, 55, 66, 0]).unwrap();
        tx.send_replace(Arc::new(frame.snapshot()));
        apply(&mut screen, 640, &next_bitmap(&mut *updates).await);

        // Publish twice while one rectangle from the older batch is pending.
        frame.fill(0, 0, 64, 64, [77, 88, 99, 0]).unwrap();
        tx.send_replace(Arc::new(frame.snapshot()));
        frame.fill(128, 128, 64, 64, [101, 102, 103, 0]).unwrap();
        tx.send_replace(Arc::new(frame.snapshot()));
        for _ in 0..3 {
            apply(&mut screen, 640, &next_bitmap(&mut *updates).await);
        }
        assert_eq!(screen, frame.pixels);
    }

    #[tokio::test]
    async fn layout_rejects_unadmitted_oversized_and_multi_monitor_requests() {
        use ironrdp_displaycontrol::pdu::MonitorLayoutEntry;
        let (_tx, rx) = watch::channel(snapshot(640, 480));
        let mut display = Display::new(rx, Resolution::Auto);
        let admission = Arc::new(Admission::new(Arc::new(AtomicBool::new(false))));
        display.admission = Some(admission.clone());
        display.request_layout(layout(800, 600));
        assert_eq!(*display.requested.borrow(), None);
        admission.authenticate();
        display.request_layout(layout(8192, 8192));
        assert_eq!(*display.requested.borrow(), None);
        display.request_layout(
            DisplayControlMonitorLayout::new(&[
                MonitorLayoutEntry::new_primary(800, 600).unwrap(),
                MonitorLayoutEntry::new_secondary(800, 600)
                    .unwrap()
                    .with_position(800, 0)
                    .unwrap(),
            ])
            .unwrap(),
        );
        assert_eq!(*display.requested.borrow(), None);
        display.request_layout(layout(800, 600));
        assert_eq!(*display.requested.borrow(), Some((800, 600)));
    }

    #[tokio::test]
    async fn only_authenticated_winner_can_send_input_or_reset() {
        let active = Arc::new(AtomicBool::new(false));
        let idle = Arc::new(Admission::new(active.clone()));
        let winner = Arc::new(Admission::new(active.clone()));
        let loser = Arc::new(Admission::new(active.clone()));
        let (tx, mut rx) = mpsc::channel(8);
        let fatal = Arc::new(Notify::new());
        let mut handlers: Vec<_> = [&idle, &winner, &loser]
            .into_iter()
            .map(|admission| AdmittedInput {
                admission: admission.clone(),
                handler: Handler::new(tx.clone(), fatal.clone(), false, false),
            })
            .collect();
        handlers[0].keyboard(KeyboardEvent::UnicodePressed(65));
        assert!(!active.load(Ordering::Acquire));
        winner.authenticate();
        loser.authenticate();
        assert!(winner.admitted.load(Ordering::Acquire));
        assert!(!loser.admitted.load(Ordering::Acquire));
        // Authentication and presentation readiness are separate gates.
        winner.presentation_ready.store(true, Ordering::Release);
        loser.presentation_ready.store(true, Ordering::Release);
        handlers[2].keyboard(KeyboardEvent::UnicodePressed(66));
        handlers[2].mouse(MouseEvent::Move { x: 2, y: 3 });
        idle.finish(&tx).await.unwrap();
        loser.finish(&tx).await.unwrap();
        assert!(rx.try_recv().is_err());
        assert!(active.load(Ordering::Acquire));
        handlers[1].keyboard(KeyboardEvent::UnicodePressed(67));
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Key {
                down: true,
                keysym: 67
            })
        ));
        winner.finish(&tx).await.unwrap();
        assert!(matches!(rx.try_recv(), Ok(Input::Reset)));
        assert!(!active.load(Ordering::Acquire));
        assert!(rx.try_recv().is_err());
        let next = Admission::new(active);
        next.authenticate();
        assert!(next.admitted.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn handshake_input_waits_for_geometry_and_resize_keeps_releases_enabled() {
        use ironrdp_server::MouseButton;
        let (_frames, receiver) = watch::channel(snapshot(800, 600));
        let mut display = Display::new(receiver, Resolution::Auto);
        let admission = Arc::new(Admission::new(Arc::new(AtomicBool::new(false))));
        display.admission = Some(admission.clone());
        let (inputs, mut events) = mpsc::channel(16);
        let mut handler = AdmittedInput {
            admission: admission.clone(),
            handler: Handler::new(inputs, Arc::new(Notify::new()), false, false)
                .with_viewport(display.viewport.clone()),
        };
        admission.authenticate();
        assert!(admission.admitted.load(Ordering::Acquire));
        assert!(!admission.presentation_ready.load(Ordering::Acquire));
        // The server sizes the display, drains buffered handshake input, then
        // starts the update stream. Sizing must not unlock the input gate.
        display
            .request_initial_size(DesktopSize {
                width: 400,
                height: 300,
            })
            .await;
        assert!(!admission.presentation_ready.load(Ordering::Acquire));
        handler.keyboard(KeyboardEvent::Pressed {
            code: 0x1e,
            extended: false,
        });
        handler.keyboard(KeyboardEvent::UnicodePressed(65));
        handler.keyboard(KeyboardEvent::UnicodeReleased(65));
        handler.mouse(MouseEvent::Move { x: 399, y: 299 });
        handler.mouse(MouseEvent::Button {
            x: 399,
            y: 299,
            button: MouseButton::Left,
            pressed: true,
        });
        handler.mouse(MouseEvent::VerticalScroll { value: 120 });
        assert!(
            events.try_recv().is_err(),
            "handshake input must not reach VNC"
        );
        let mut updates = display.start_updates().unwrap();
        assert!(admission.presentation_ready.load(Ordering::Acquire));
        // The ignored early key press did not create a held-key owner.
        handler.keyboard(KeyboardEvent::Released {
            code: 0x1e,
            extended: false,
        });
        assert!(events.try_recv().is_err());
        handler.mouse(MouseEvent::Move { x: 399, y: 299 });
        let Input::PointerMove { mask, position } = events.try_recv().unwrap() else {
            panic!("expected mapped motion after initial negotiation");
        };
        assert_eq!(
            mask, 0,
            "the ignored early button press must not be retained"
        );
        assert_eq!(*position.lock().unwrap(), (799, 599));
        drop(position);

        handler.keyboard(KeyboardEvent::Pressed {
            code: 0x1e,
            extended: false,
        });
        assert!(matches!(
            events.try_recv(),
            Ok(Input::Key {
                down: true,
                keysym: 97
            })
        ));
        display.request_layout(layout(600, 450));
        assert!(matches!(
            updates.next_update().await.unwrap(),
            Some(DisplayUpdate::Resize(_))
        ));
        assert!(admission.presentation_ready.load(Ordering::Acquire));
        handler.keyboard(KeyboardEvent::Released {
            code: 0x1e,
            extended: false,
        });
        assert!(matches!(
            events.try_recv(),
            Ok(Input::Key {
                down: false,
                keysym: 97
            })
        ));
    }

    #[tokio::test]
    async fn stale_reactivation_mouse_edges_cannot_move_or_leave_held_buttons() {
        use ironrdp_server::MouseButton;
        let (_frames, receiver) = watch::channel(snapshot(800, 600));
        let mut display = Display::new(receiver, Resolution::Auto);
        let admission = Arc::new(Admission::new(Arc::new(AtomicBool::new(false))));
        display.admission = Some(admission.clone());
        let (inputs, mut events) = mpsc::channel(16);
        let mut handler = AdmittedInput {
            admission: admission.clone(),
            handler: Handler::new(inputs, Arc::new(Notify::new()), false, false)
                .with_viewport(display.viewport.clone()),
        };
        admission.authenticate();
        display
            .request_initial_size(DesktopSize {
                width: 400,
                height: 300,
            })
            .await;
        let mut updates = display.start_updates().unwrap();
        let active = *display.viewport.lock().unwrap();
        let point = active.map_input(123, 87);
        let rdp_button = |button, pressed, x, y| MouseEvent::Button {
            x,
            y,
            button,
            pressed,
        };
        let check = |events: &mut mpsc::Receiver<Input>, expected_mask, expected_point| {
            let Input::Pointer { mask, x, y } = events.try_recv().unwrap() else {
                panic!("expected button edge")
            };
            assert_eq!((mask, (x, y)), (expected_mask, expected_point));
        };
        handler.mouse(rdp_button(MouseButton::Left, true, 123, 87));
        check(&mut events, 1, point);
        handler.mouse(rdp_button(MouseButton::Right, true, 123, 87));
        check(&mut events, 5, point);

        display.request_layout(layout(600, 450));
        assert!(matches!(
            updates.next_update().await.unwrap(),
            Some(DisplayUpdate::Resize(DesktopSize {
                width: 600,
                height: 450
            }))
        ));
        assert_eq!(
            *display.viewport.lock().unwrap(),
            active,
            "Resize is a request, not accepted pointer geometry"
        );

        handler.mouse(MouseEvent::Move { x: 555, y: 444 });
        handler.mouse(MouseEvent::RelMove { x: 1234, y: -80 });
        handler.mouse(MouseEvent::VerticalScroll { value: 120 });
        handler.mouse(rdp_button(MouseButton::Middle, true, 555, 444));
        assert!(events.try_recv().is_err());
        // IronRDP confirms new dimensions before replaying input buffered
        // during activation, but it starts updates only *after* that replay.
        display
            .request_initial_size(DesktopSize {
                width: 600,
                height: 450,
            })
            .await;
        handler.mouse(rdp_button(MouseButton::Left, false, 555, 444));
        assert!(matches!(
            events.try_recv().unwrap(),
            Input::PointerButtons { mask: 4 }
        ));
        handler.mouse(MouseEvent::ButtonRel {
            x: 31,
            y: 56,
            button: MouseButton::Right,
            pressed: false,
        });
        assert!(matches!(
            events.try_recv().unwrap(),
            Input::PointerButtons { mask: 0 }
        ));
        assert!(events.try_recv().is_err());

        let mut active_updates = display.start_updates().unwrap();
        // An up for the skipped middle-button down must not warp the mouse.
        handler.mouse(rdp_button(MouseButton::Middle, false, 555, 444));
        assert!(events.try_recv().is_err());
        let active = *display.viewport.lock().unwrap();
        assert_eq!((active.canvas_width, active.canvas_height), (600, 450));
        let point = active.map_input(599, 449);
        handler.mouse(rdp_button(MouseButton::Left, true, 599, 449));
        check(&mut events, 1, point);
        handler.mouse(rdp_button(MouseButton::Left, false, 599, 449));
        check(&mut events, 0, point);
        assert!(matches!(
            active_updates.next_update().await.unwrap(),
            Some(DisplayUpdate::Bitmap(_))
        ));
    }

    #[tokio::test]
    async fn source_growth_then_reactivation_does_not_remap_a_held_button_release() {
        let (frames, receiver) = watch::channel(snapshot(400, 300));
        let mut display = Display::new(receiver, Resolution::Auto);
        let admission = Arc::new(Admission::new(Arc::new(AtomicBool::new(false))));
        display.admission = Some(admission.clone());
        let (inputs, mut events) = mpsc::channel(16);
        let mut handler = AdmittedInput {
            admission: admission.clone(),
            handler: Handler::new(inputs, Arc::new(Notify::new()), false, false)
                .with_viewport(display.viewport.clone()),
        };
        admission.authenticate();
        display
            .request_initial_size(DesktopSize {
                width: 400,
                height: 300,
            })
            .await;
        let mut updates = display.start_updates().unwrap();
        // Drain the initial full refresh, which is intentionally split into bands.
        next_canvas(&mut *updates, 400, 300).await;
        for (button, mask) in [(MouseButton::Left, 1), (MouseButton::Right, 5)] {
            handler.mouse(MouseEvent::Button {
                x: 4,
                y: 90,
                button,
                pressed: true,
            });
            assert!(matches!(
                events.try_recv().unwrap(),
                Input::Pointer { mask: actual, x: 4, y: 90 } if actual == mask
            ));
        }

        // New source geometry fits the same active RDP canvas. The old x=4
        // cannot be represented in that viewport; no pointer event has used it.
        frames.send_replace(snapshot(4000, 300));
        // A source geometry change forces another full refresh in the same canvas.
        next_canvas(&mut *updates, 400, 300).await;
        assert_eq!(display.viewport.lock().unwrap().source_width, 4000);
        display.request_layout(layout(600, 450));
        assert!(matches!(
            updates.next_update().await.unwrap(),
            Some(DisplayUpdate::Resize(_))
        ));

        handler.mouse(MouseEvent::Button {
            x: 555,
            y: 444,
            button: MouseButton::Left,
            pressed: false,
        });
        assert!(matches!(
            events.try_recv().unwrap(),
            Input::PointerButtons { mask: 4 }
        ));
        assert!(events.try_recv().is_err());

        display
            .request_initial_size(DesktopSize {
                width: 600,
                height: 450,
            })
            .await;
        let _updates = display.start_updates().unwrap();
        handler.mouse(MouseEvent::Button {
            x: 599,
            y: 449,
            button: MouseButton::Right,
            pressed: false,
        });
        // Outside reactivation a genuine release uses its own coordinates.
        assert!(matches!(
            events.try_recv().unwrap(),
            Input::Pointer {
                mask: 0,
                x: 3999,
                y: 299,
            }
        ));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn auto_never_sends_guessed_pixels_when_an_activation_lacks_confirmation() {
        let (_frames, rx) = watch::channel(snapshot(1280, 720));
        let mut display = Display::new(rx, Resolution::Auto);
        let admission = Arc::new(Admission::new(Arc::new(AtomicBool::new(false))));
        display.admission = Some(admission.clone());
        admission.authenticate();
        // Simulate the old dependency omitting the size callback. Display.size
        // can still say 1280x720 even when the wire advertises 640x480.
        assert_eq!(display.size().await.width, 1280);
        assert!(display.start_updates().is_err());
        assert!(!admission.accepts_input());

        display
            .request_initial_size(DesktopSize {
                width: 640,
                height: 480,
            })
            .await;
        let mut stream = display.start_updates().unwrap();
        next_canvas(&mut *stream, 640, 480).await;
        display.request_layout(layout(400, 300));
        let Some(DisplayUpdate::Resize(size)) = stream.next_update().await.unwrap() else {
            panic!("client layout did not trigger resize");
        };
        drop(stream);
        // A stale confirmation from the first activation cannot authorize this one.
        assert!(display.start_updates().is_err());
        display.request_initial_size(size).await;
        let mut stream = display.start_updates().unwrap();
        next_canvas(&mut *stream, 400, 300).await;
    }

    #[tokio::test]
    async fn initial_ceiling_does_not_limit_a_confirmed_dynamic_canvas() {
        let (_frames, rx) = watch::channel(snapshot(640, 480));
        let wide = DesktopSize {
            width: 5000,
            height: 300,
        };
        let mut declined = Display::new(rx.clone(), Resolution::Auto);
        declined.request_initial_size(wide).await;
        assert!(declined.start_updates().is_err());

        let mut display = Display::new(rx, Resolution::Auto);
        display
            .request_initial_size(DesktopSize {
                width: 640,
                height: 480,
            })
            .await;
        let mut stream = display.start_updates().unwrap();
        display.request_layout(layout(5000, 300));
        let Some(DisplayUpdate::Resize(offer)) = stream.next_update().await.unwrap() else {
            panic!("wide dynamic layout was not offered");
        };
        assert_eq!(offer, wide);
        drop(stream);
        display.request_initial_size(offer).await;
        let mut stream = display.start_updates().unwrap();
        next_canvas(&mut *stream, 5000, 300).await;
        display.request_layout(layout(800, 600));
        assert!(matches!(
            stream.next_update().await.unwrap(),
            Some(DisplayUpdate::Resize(_))
        ));
        drop(stream);
        display.request_initial_size(wide).await;
        assert!(
            display.start_updates().is_err(),
            "stale echo must not replace the latest offer"
        );
    }

    #[tokio::test]
    async fn fixed_and_native_display_start_enable_input_without_initial_size_callback() {
        for resolution in [Resolution::Native, Resolution::Fixed(400, 400)] {
            let (_frames, receiver) = watch::channel(snapshot(800, 600));
            let mut display = Display::new(receiver, resolution);
            let admission = Arc::new(Admission::new(Arc::new(AtomicBool::new(false))));
            display.admission = Some(admission.clone());
            let (inputs, mut events) = mpsc::channel(8);
            let mut handler = AdmittedInput {
                admission: admission.clone(),
                handler: Handler::new(inputs, Arc::new(Notify::new()), false, false)
                    .with_viewport(display.viewport.clone()),
            };
            admission.authenticate();
            handler.mouse(MouseEvent::Move { x: 1, y: 2 });
            assert!(events.try_recv().is_err());
            // These policies advertise server-owned dimensions, so there is no
            // client-selected canvas to lose when the Bitmap capability is absent.
            let _updates = display.start_updates().unwrap();
            assert!(admission.presentation_ready.load(Ordering::Acquire));
            let (width, height) = display.dimensions();
            handler.mouse(MouseEvent::Move {
                x: width - 1,
                y: height - 1,
            });
            let Input::PointerMove { position, .. } = events.try_recv().unwrap() else {
                panic!("expected mapped fallback input for {resolution:?}");
            };
            assert_eq!(*position.lock().unwrap(), (799, 599));
        }
    }

    #[tokio::test]
    async fn authenticated_handshake_synchronization_preserves_lock_state_without_sending_input() {
        use ironrdp_pdu::input::fast_path::SynchronizeFlags;
        for authenticated in [false, true] {
            let (_frames, receiver) = watch::channel(snapshot(800, 600));
            let mut display = Display::new(receiver, Resolution::Native);
            let admission = Arc::new(Admission::new(Arc::new(AtomicBool::new(false))));
            display.admission = Some(admission.clone());
            let (inputs, mut events) = mpsc::channel(8);
            let mut handler = AdmittedInput {
                admission: admission.clone(),
                handler: Handler::new(inputs, Arc::new(Notify::new()), false, false),
            };
            if authenticated {
                admission.authenticate();
            }
            handler.keyboard(KeyboardEvent::Synchronize(
                SynchronizeFlags::CAPS_LOCK | SynchronizeFlags::NUM_LOCK,
            ));
            assert!(events.try_recv().is_err());
            assert!(!admission.presentation_ready.load(Ordering::Acquire));
            if !authenticated {
                admission.authenticate();
            }
            let _updates = display.start_updates().unwrap();
            for (code, expected) in [
                (0x1e, if authenticated { 65 } else { 97 }),
                (0x4f, if authenticated { 0xffb1 } else { 0xff57 }),
            ] {
                handler.keyboard(KeyboardEvent::Pressed {
                    code,
                    extended: false,
                });
                assert!(
                    matches!(events.try_recv(), Ok(Input::Key { down: true, keysym }) if keysym == expected)
                );
                handler.keyboard(KeyboardEvent::Released {
                    code,
                    extended: false,
                });
                assert!(
                    matches!(events.try_recv(), Ok(Input::Key { down: false, keysym }) if keysym == expected)
                );
            }
        }
    }

    #[tokio::test]
    async fn unsuccessful_contender_cannot_receive_framebuffer() {
        let (_tx, rx) = watch::channel(snapshot(640, 480));
        let mut display = Display::new(rx, Resolution::Native);
        let admission = Arc::new(Admission::new(Arc::new(AtomicBool::new(true))));
        display.admission = Some(admission.clone());
        assert!(display.start_updates().is_err());
        admission.authenticate();
        display
            .request_initial_size(DesktopSize {
                width: 640,
                height: 480,
            })
            .await;
        assert!(!admission.presentation_ready.load(Ordering::Acquire));
        assert!(display.start_updates().is_err());
    }

    #[tokio::test]
    async fn pending_connection_does_not_block_ready_connection() {
        let peer = "127.0.0.1:1".parse().unwrap();
        let admission = Arc::new(Admission::new(Arc::new(AtomicBool::new(false))));
        let mut connections: Vec<Connection<'_>> = vec![
            Box::pin(std::future::pending()),
            Box::pin(async move { (peer, Ok(()), admission) }),
        ];
        let (completed_peer, outcome, _) = completed(&mut connections).await;
        assert_eq!(completed_peer, peer);
        assert!(outcome.is_ok());
        assert_eq!(connections.len(), 1);
    }
}

#[cfg(test)]
mod resource_tests {
    use super::*;
    use crate::framebuffer::Frame;

    #[test]
    fn bitmap_shares_tile_bytes_and_slices_outlive_snapshot() {
        let mut frame = Frame::new(4, 4).unwrap();
        frame.pixels.fill(73);
        let snapshot = Arc::new(frame.snapshot());
        let owner = Arc::downgrade(&snapshot);
        let mut renderer = Renderer::new();
        let mut updates = renderer.render(snapshot.clone(), Viewport::new((4, 4), (4, 4)).unwrap());
        assert_eq!(
            updates
                .iter()
                .map(|update| usize::from(update.width.get()) * usize::from(update.height.get()))
                .sum::<usize>(),
            16
        );
        let update = updates.remove(0);
        assert_eq!(update.data.as_ptr(), snapshot.tiles[0].pixels.as_ptr());
        let slice = update.data.clone().slice(4..8);
        drop(frame);
        drop(snapshot);
        drop(renderer);
        drop(update);
        drop(updates);
        // Pixel allocation ownership is independent of snapshot/tile metadata.
        // A shared slice stays valid until its final owner releases it.
        assert!(owner.upgrade().is_none());
        assert_eq!(&slice[..], &[73; 4]);
    }

    #[tokio::test]
    async fn repeated_sessions_release_admission_and_snapshot_owners() {
        let active = Arc::new(AtomicBool::new(false));
        let (inputs, mut input_rx) = mpsc::channel(256);
        let (frames, receiver) = watch::channel(Arc::new(Frame::new(64, 64).unwrap().snapshot()));
        for n in 0..1000 {
            let admission = Admission::new(active.clone());
            admission.authenticate();
            assert!(admission.admitted.load(Ordering::Acquire));
            let mut display = Display::new(receiver.clone(), Resolution::Native);
            let mut updates = display.start_updates().unwrap();
            let old = Arc::downgrade(&frames.borrow());
            let expected_pixel = frames.borrow().pixel(0, 0)[0];
            let snapshot = super::tests::next_canvas(&mut *updates, 64, 64).await;
            let mut frame = Frame::new(64, 64).unwrap();
            frame.pixels.fill((n % 256) as u8);
            frames.send_replace(Arc::new(frame.snapshot()));
            assert_eq!(snapshot.len(), 64 * 64 * 4);
            assert!(snapshot.iter().all(|&byte| byte == expected_pixel));
            drop(snapshot);
            drop(updates);
            drop(display);
            assert!(
                old.upgrade().is_none(),
                "previous snapshot retained after disconnect"
            );
            admission.finish(&inputs).await.unwrap();
            assert!(matches!(input_rx.try_recv(), Ok(Input::Reset)));
            assert!(!active.load(Ordering::Acquire));
        }
        assert_eq!(Arc::strong_count(&active), 1);
        assert_eq!(frames.receiver_count(), 1);
        assert_eq!(inputs.capacity(), 256);
    }
}
