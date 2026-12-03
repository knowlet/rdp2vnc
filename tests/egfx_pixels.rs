#![cfg(feature = "experimental-egfx")]

use ironrdp_core::encode_vec;
use ironrdp_dvc::{DvcMessage, DvcProcessor};
use ironrdp_egfx::{client, pdu, server};
use rdp2vnc::{
    egfx::{Publish, SnapshotSurface},
    framebuffer::Frame,
};

struct Peer;
impl client::GraphicsPipelineHandler for Peer {}
impl server::GraphicsPipelineHandler for Peer {
    fn capabilities_advertise(&mut self, _: &pdu::CapabilitiesAdvertisePdu) {}
    fn on_ready(&mut self, _: &pdu::CapabilitySet) {}
}

const CHANNEL: u32 = 7;

// Serialize and parse the real DVC payloads. No socket, TLS, UDP or iPad is simulated.
fn deliver(to: &mut impl DvcProcessor, messages: Vec<DvcMessage>) -> Vec<DvcMessage> {
    messages
        .into_iter()
        .flat_map(|pdu| {
            to.process(CHANNEL, &encode_vec(&*pdu).expect("encode"))
                .expect("decode")
        })
        .collect()
}

fn pair() -> (
    server::GraphicsPipelineServer,
    client::GraphicsPipelineClient,
) {
    let mut server = server::GraphicsPipelineServer::new(Box::new(Peer));
    let mut client = client::GraphicsPipelineClient::new(Box::new(Peer), None);
    assert!(server.start(CHANNEL).unwrap().is_empty());
    let advertise = client.start(CHANNEL).unwrap();
    let confirm = deliver(&mut server, advertise);
    assert!(deliver(&mut client, confirm).is_empty());
    assert!(server.is_ready() && client.is_active());
    (server, client)
}

fn verify_pixels(client: &mut client::GraphicsPipelineClient, frame: &Frame) {
    let output = client.drain_output();
    assert_eq!(output.len(), 1);
    let update = &output[0];
    assert_eq!(
        (
            update.region.left,
            update.region.top,
            update.region.right,
            update.region.bottom
        ),
        (0, 0, frame.width, frame.height)
    );
    let expected: Vec<u8> = frame
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [p[2], p[1], p[0], 255])
        .collect();
    assert_eq!(update.data, expected);
}

fn pattern(width: u16, height: u16, seed: u8) -> Frame {
    let mut frame = Frame::new(width, height).unwrap();
    // Different B, G, R, X and row/column values catch byte-order, alpha, stride and size errors.
    for (offset, pixel) in frame.pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let n = u8::try_from(offset).unwrap().wrapping_add(seed);
        pixel.copy_from_slice(&[3 ^ n, 53 ^ n, 198 ^ n, n]);
    }
    frame
}

#[test]
fn actual_snapshots_decode_after_negotiation_update_and_resize() {
    let (mut server, mut client) = pair();
    let mut surface = SnapshotSurface::default();
    for (i, (w, h)) in [(3, 2), (3, 2), (2, 4)].into_iter().enumerate() {
        let frame = pattern(w, h, u8::try_from(i).unwrap());
        assert!(matches!(
            surface.publish(&mut server, &frame, 1).unwrap(),
            Publish::Queued(_)
        ));
        let replies = deliver(&mut client, server.drain_output());
        verify_pixels(&mut client, &frame);
        assert!(deliver(&mut server, replies).is_empty());
        assert_eq!(server.frames_in_flight(), 0);
    }
    assert_eq!(client.total_frames_decoded(), 3);
}

#[test]
fn no_pixels_before_negotiation_or_when_ack_is_pending() {
    let mut unready = server::GraphicsPipelineServer::new(Box::new(Peer));
    let mut surface = SnapshotSurface::default();
    let frame = pattern(2, 2, 1);
    assert_eq!(
        surface.publish(&mut unready, &frame, 0).unwrap(),
        Publish::NotReady
    );
    assert!(!unready.has_pending_output());

    let (mut server, mut client) = pair();
    server.set_max_frames_in_flight(1);
    assert!(matches!(
        surface.publish(&mut server, &frame, 1).unwrap(),
        Publish::Queued(_)
    ));
    let ack = deliver(&mut client, server.drain_output());
    let latest = pattern(2, 2, 2);
    assert_eq!(
        surface.publish(&mut server, &latest, 2).unwrap(),
        Publish::Backpressured
    );
    assert!(!server.has_pending_output());
    verify_pixels(&mut client, &frame);
    assert!(deliver(&mut server, ack).is_empty());
    assert!(matches!(
        surface.publish(&mut server, &latest, 3).unwrap(),
        Publish::Queued(_)
    ));
    let _ack = deliver(&mut client, server.drain_output());
    verify_pixels(&mut client, &latest);
}

#[test]
fn inconsistent_public_frame_is_rejected_before_surface_creation() {
    let (mut server, _client) = pair();
    let mut frame = pattern(3, 2, 1);
    frame.pixels.pop();
    assert!(
        SnapshotSurface::default()
            .publish(&mut server, &frame, 0)
            .is_err()
    );
    assert_eq!(server.surface_ids().count(), 0);
    assert!(!server.has_pending_output());
}

#[test]
fn mid_session_capability_readvertisement_recreates_the_surface() {
    let (mut server, mut client) = pair();
    let mut publisher = SnapshotSurface::default();
    let first = pattern(3, 2, 7);
    assert!(matches!(
        publisher.publish(&mut server, &first, 1).unwrap(),
        Publish::Queued(_)
    ));
    let reply = deliver(&mut client, server.drain_output());
    verify_pixels(&mut client, &first);
    assert!(deliver(&mut server, reply).is_empty());

    // A fresh advertise on the same open channel invalidates the server's old surfaces.
    let advertise = client.start(CHANNEL).unwrap();
    let confirm = deliver(&mut server, advertise);
    assert_eq!(server.surface_ids().count(), 0);
    assert!(deliver(&mut client, confirm).is_empty());
    let latest = pattern(3, 2, 19);
    assert!(matches!(
        publisher.publish(&mut server, &latest, 2).unwrap(),
        Publish::Queued(_)
    ));
    let _ack = deliver(&mut client, server.drain_output());
    verify_pixels(&mut client, &latest);
}
