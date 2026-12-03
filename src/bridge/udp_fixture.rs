// All I/O is confined to a synthetic, authenticated localhost desktop.
use super::*;
use ironrdp_async::{FramedWrite, NetworkClient};
use ironrdp_connector::{self as connector, ConnectorResult};
use ironrdp_dvc::{DrdynvcClient, pdu::SoftSyncTunnelType};
use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
use ironrdp_pdu::{
    gcc,
    rdp::capability_sets::{MajorPlatformType, RailSupportLevel},
};
use ironrdp_rdpeudp_tokio::{MultitransportBootstrap, UdpTlsConfig};
use ironrdp_session::{ActiveStageBuilder, ActiveStageOutput, image::DecodedImage};
use ironrdp_tls::CertificateValidation;
use tokio_rustls::rustls::{
    ServerConfig,
    pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer},
};

const SIZE: u16 = 32;
const LOGIN: &str = "fixture";
const PASSWORD: &str = "Only-for-an-isolated-test-001!";

struct NoNetwork;
impl NetworkClient for NoNetwork {
    async fn send(
        &mut self,
        _: &connector::sspi::generator::NetworkRequest,
    ) -> ConnectorResult<Vec<u8>> {
        Err(connector::ConnectorError::new(
            "localhost fixture cannot make SSPI network requests",
            connector::ConnectorErrorKind::General,
        ))
    }
}
struct GraphicsHandler;
impl GraphicsPipelineHandler for GraphicsHandler {}

fn config(udp: bool, password: &str) -> connector::Config {
    connector::Config {
        desktop_size: connector::DesktopSize {
            width: SIZE,
            height: SIZE,
        },
        monitor_layout: None,
        desktop_scale_factor: 0,
        enable_tls: false,
        enable_credssp: true,
        enable_standard_rdp_security: false,
        credentials: connector::Credentials::UsernamePassword {
            username: LOGIN.into(),
            password: password.into(),
        },
        domain: None,
        client_build: 0,
        client_name: "rdp2vnc loopback test".into(),
        keyboard_type: gcc::KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_layout: 0,
        keyboard_functional_keys_count: 12,
        connection_type: gcc::ConnectionType::Lan,
        ime_file_name: String::new(),
        bitmap: None,
        dig_product_id: String::new(),
        client_dir: String::new(),
        platform: MajorPlatformType::UNIX,
        hardware_id: None,
        request_data: None,
        autologon: false,
        enable_audio_playback: false,
        enable_audio_capture: false,
        license_cache: None,
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: true,
        multitransport_flags: udp.then_some(
            gcc::MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR
                | gcc::MultiTransportFlags::SOFT_SYNC_TCP_TO_UDP,
        ),
        support_dyn_vc_gfx_protocol: udp,
        performance_flags: Default::default(),
        timezone_info: Default::default(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: RailSupportLevel::empty(),
    }
}

fn fixture(addr: SocketAddr, udp: bool) -> (Settings, Vec<u8>) {
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    let identity = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let cert = identity.cert.der().clone();
    let public_key = identity.signing_key.public_key_raw().to_vec();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        identity.signing_key.serialize_der(),
    ));
    let tls = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key)
        .unwrap();
    (
        Settings {
            listen: addr,
            tls: TlsAcceptor::from(Arc::new(tls)),
            public_key,
            credentials: Credentials {
                username: LOGIN.into(),
                password: PASSWORD.into(),
                domain: None,
            },
            read_only: true,
            mac: false,
            loopback_udp_fixture: udp,
        },
        cert.to_vec(),
    )
}

fn marker() -> Arc<Frame> {
    let mut frame = Frame::new(SIZE, SIZE).unwrap();
    frame.fill(0, 0, SIZE, SIZE, [17, 53, 199, 0]).unwrap();
    Arc::new(frame)
}

struct ClientTransport {
    advertise: bool,
    expect_udp: bool,
    decline_udp: bool,
}

async fn drive_client(
    addr: SocketAddr,
    der: Vec<u8>,
    transport: ClientTransport,
    public_key: Vec<u8>,
    password: &str,
    publish: watch::Sender<Arc<Frame>>,
) {
    let ClientTransport {
        advertise: udp,
        expect_udp,
        decline_udp,
    } = transport;
    let socket = TcpStream::connect(addr).await.unwrap();
    let mut connector =
        connector::ClientConnector::new(config(udp, password), socket.local_addr().unwrap());
    if udp {
        connector = connector
            .with_static_channel(DrdynvcClient::new().with_dynamic_channel(
                GraphicsPipelineClient::new(Box::new(GraphicsHandler), None),
            ));
    }
    let mut stream = ironrdp_tokio::TokioFramed::new(socket);
    let upgrade = ironrdp_async::connect_begin(&mut stream, &mut connector)
        .await
        .unwrap();
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    roots.add(der.clone().into()).unwrap();
    let tls = tokio_rustls::rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let stream = tokio_rustls::TlsConnector::from(Arc::new(tls))
        .connect(
            "localhost".try_into().unwrap(),
            stream.into_inner_no_leftover(),
        )
        .await
        .unwrap();
    let pin: ironrdp_tls::CertificateValidationCallback =
        Arc::new(move |cert_der, endpoint, _error| endpoint == "localhost" && cert_der == der);
    let upgrade = ironrdp_tokio::mark_as_upgraded(upgrade, &mut connector);
    let mut stream = ironrdp_tokio::TokioFramed::new(stream);
    let mut tunnel = None;
    let mut offers = 0;
    let connected = ironrdp_async::connect_finalize_with_multitransport(
        upgrade,
        connector,
        &mut stream,
        &mut NoNetwork,
        "localhost".into(),
        public_key,
        None,
        async |request, soft_sync| {
            offers += 1;
            assert!(expect_udp || decline_udp, "unsolicited UDP offer");
            assert!(soft_sync);
            if decline_udp {
                return Ok(connector::MultitransportResult::Failure(
                    ironrdp_pdu::rdp::multitransport::MultitransportResponsePdu::E_ABORT,
                ));
            }
            let mut bootstrap = MultitransportBootstrap::new(request);
            bootstrap
                .connect(
                    addr,
                    "localhost".into(),
                    Default::default(),
                    UdpTlsConfig {
                        certificate_validation: CertificateValidation::Strict,
                        certificate_validation_callback: Some(pin.clone()),
                        certificate_validation_endpoint: "localhost".into(),
                    },
                )
                .await
                .unwrap();
            tunnel = bootstrap.take_transport();
            Ok(connector::MultitransportResult::Success)
        },
    )
    .await;

    assert_eq!(
        offers,
        usize::from(expect_udp || decline_udp),
        "expected exactly one offer before UDP success or refusal, and none otherwise"
    );
    if password != PASSWORD {
        let Err(error) = connected else {
            panic!("wrong credentials admitted");
        };
        // SSPI encodes LogonDenied (0x8009_030c) as a CredSSP TSRequest
        // status: NT error severity, NTWIN32 facility and the low error code.
        const CREDSSP_LOGON_DENIED: u32 = 0xc007_030c;
        assert!(
            matches!(error.kind(), connector::ConnectorErrorKind::AccessDenied)
                || matches!(error.kind(), connector::ConnectorErrorKind::Credssp(sspi)
                    if sspi.nstatus.is_some_and(|status| status.0 == CREDSSP_LOGON_DENIED)),
            "expected a protocol-level CredSSP logon rejection, not a generic handshake failure: {error:?}"
        );
        return;
    }
    let connected = connected.unwrap();
    assert_eq!(tunnel.is_some(), expect_udp);
    let mut stage = ActiveStageBuilder {
        static_channels: connected.static_channels,
        user_channel_id: connected.user_channel_id,
        io_channel_id: connected.io_channel_id,
        message_channel_id: connected.message_channel_id,
        share_id: connected.share_id,
        compression_type: connected.compression_type,
        enable_server_pointer: connected.enable_server_pointer,
        pointer_software_rendering: connected.pointer_software_rendering,
    }
    .build();
    if expect_udp {
        stage.enable_reliable_udp_dvc_tunnel().unwrap();
    }
    let mut image = DecodedImage::new(
        ironrdp_graphics::image_processing::PixelFormat::RgbA32,
        SIZE,
        SIZE,
    );
    // Once Soft-Sync moves graphics, require the marker update to come from a
    // decoded UDP result. A legacy TCP image painted during setup cannot pass.
    let mut sent_marker = false;
    // The first graphics batch can go over TCP before the asynchronous
    // sideband accept completes. Offer different, non-marker frames until
    // the first UDP graphics update, bounded by the enclosing deadline.
    let interval = Duration::from_millis(75);
    let mut refresh = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut blue = 0u8;
    loop {
        tokio::select! {
            _ = refresh.tick(), if expect_udp && !sent_marker => {
                blue = blue.wrapping_add(1);
                let mut neutral = Frame::new(SIZE, SIZE).unwrap();
                neutral.fill(0, 0, SIZE, SIZE, [blue, 0, 0, 0]).unwrap();
                publish.send_replace(Arc::new(neutral));
            },
            pdu = stream.read_pdu() => {
                let (action, frame) = pdu.unwrap();
                for output in stage.process(&mut image, action, &frame).unwrap() {
                    match output {
                        ActiveStageOutput::ResponseFrame(frame) => stream.write_all(&frame).await.unwrap(),
                        ActiveStageOutput::GraphicsUpdate(_) if !expect_udp => {
                            assert_eq!(&image.data()[..3], &[199, 53, 17]);
                            return;
                        }
                        ActiveStageOutput::GraphicsUpdate(_) => assert_ne!(&image.data()[..3], &[199, 53, 17], "marker received over TCP"),
                        _ => {}
                    }
                }
            },
            payload = async { tunnel.as_mut().expect("negotiated sideband").recv().await }, if stage.reliable_udp_dvc_tunnel_in_use() => {
                let (batch, output) = stage.process_dvc_tunnel(&mut image, SoftSyncTunnelType::RELIABLE_UDP, &payload.unwrap()).unwrap();
                for msg in batch.messages() {
                    tunnel.as_ref().unwrap().send(msg.encode_unframed_pdu().unwrap()).await.unwrap();
                }
                if output.iter().any(|out| matches!(out, ActiveStageOutput::GraphicsUpdate(_))) {
                    let pixel = &image.data()[..4];
                    if !sent_marker {
                        assert_eq!([pixel[0], pixel[1], pixel[3]], [0, 0, 255]);
                        sent_marker = true;
                        publish.send_replace(marker());
                    } else {
                        assert!(image.data().as_chunks::<4>().0.iter().all(|p| *p == [199, 53, 17, 255]));
                        return;
                    }
                }
            }
        }
    }
}

async fn exercise(offer: bool, capable: bool, password: &str, decline: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (settings, cert) = fixture(addr, offer);
    let use_udp = offer && capable && password == PASSWORD && !decline;
    let first = if use_udp {
        Arc::new(Frame::new(SIZE, SIZE).unwrap())
    } else {
        marker()
    };
    let (source, frames) = watch::channel(first);
    let (input, _input_read) = mpsc::channel(16);
    let public_key = settings.public_key.clone();
    let server = run(listener, settings, frames, input, Arc::new(Notify::new()));
    let client = drive_client(
        addr,
        cert,
        ClientTransport {
            advertise: capable,
            expect_udp: use_udp,
            decline_udp: decline,
        },
        public_key,
        password,
        source.clone(),
    );
    tokio::select! {
        result = server => panic!("test server ended: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(8), client) => result.expect("no authenticated graphics before deadline"),
    }
    drop(source);
}

#[tokio::test]
async fn test_marker_decodes_over_reliable_udp() {
    exercise(true, true, PASSWORD, false).await;
}

#[tokio::test]
async fn test_legacy_client_uses_tcp_when_sideband_available() {
    exercise(true, false, PASSWORD, false).await;
}

#[tokio::test]
async fn test_udp_request_does_not_bypass_nla() {
    exercise(true, true, "incorrect password", false).await;
}

#[tokio::test]
async fn test_udp_decline_keeps_graphics_on_tcp() {
    exercise(true, true, PASSWORD, true).await;
}

#[tokio::test]
async fn test_default_server_does_not_offer_udp_to_capable_client() {
    exercise(false, true, PASSWORD, false).await;
}
