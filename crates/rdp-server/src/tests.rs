use std::borrow::Cow;
use std::num::{NonZeroU16, NonZeroUsize};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use ironrdp_core::{decode, encode_vec, impl_as_any};
use ironrdp_dvc::{DvcEncode, DvcMessage, DvcProcessor, DvcServerProcessor};
use ironrdp_pdu::fast_path::{FastPathHeader, FastPathUpdatePdu, Fragmentation, UpdateCode};
use ironrdp_pdu::gcc::{
    ChannelDef, ChannelName, ChannelOptions, ClientCoreData, ClientCoreOptionalData,
    ClientEarlyCapabilityFlags, ClientGccBlocks, ClientNetworkData, ClientSecurityData,
    ColorDepth, ConnectionType, EncryptionMethod, HighColorDepth, KeyboardType, RdpVersion,
    SecureAccessSequence, SupportedColorDepths,
};
use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent, KeyboardFlags};
use ironrdp_pdu::mcs::{
    AttachUserConfirm, AttachUserRequest, ChannelJoinConfirm, ChannelJoinRequest, ConnectInitial,
    ConnectResponse, ErectDomainPdu, McsMessage, SendDataIndication, SendDataRequest,
};
use ironrdp_pdu::nego::{ConnectionConfirm, ConnectionRequest, FailureCode, RequestFlags, SecurityProtocol};
use ironrdp_pdu::rdp::ClientInfoPdu;
use ironrdp_pdu::rdp::capability_sets::{
    Bitmap, BitmapDrawingFlags, CapabilitySet, ClientConfirmActive, CmdFlags, DemandActive,
    General, GeneralExtraFlags, InputFlags,
};
use ironrdp_pdu::rdp::client_info::{
    AddressFamily, ClientInfo, ClientInfoFlags, CompressionType, Credentials, ExtendedClientInfo,
    ExtendedClientOptionalInfo,
};
use ironrdp_pdu::rdp::finalization_messages::{ControlAction, ControlPdu, FontPdu, SynchronizePdu};
use ironrdp_pdu::rdp::headers::{
    BasicSecurityHeader, BasicSecurityHeaderFlags, CompressionFlags, ShareControlHeader,
    ShareControlPdu, ShareDataHeader, ShareDataPdu, StreamPriority,
};
use ironrdp_pdu::x224::{X224, X224Data};
use ironrdp_pdu::PduResult;
use ironrdp_svc::{StaticChannelSet, SvcEncode, SvcMessage, SvcProcessor, SvcServerProcessor};

use crate::acceptor::{Acceptor, AcceptedSession, DesktopSize, StepOutcome};
use crate::capabilities::DEFAULT_MAX_REQUEST_SIZE;
use crate::display::{BitmapUpdate, DisplayUpdate, PixelFormat};
use crate::encoder::{UpdateEncoder, UpdateFragmenter};
use crate::server::{ChannelRegistry, ChannelSender};

#[derive(Debug)]
struct EchoSvc {
    name: ChannelName,
    seen: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl_as_any!(EchoSvc);

impl SvcProcessor for EchoSvc {
    fn channel_name(&self) -> ChannelName {
        self.name.clone()
    }

    fn start(&mut self) -> PduResult<Vec<SvcMessage>> {
        Ok(Vec::new())
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        self.seen.lock().unwrap().push(payload.to_vec());
        Ok(vec![SvcMessage::from(RawBytes(payload.to_vec()))])
    }
}

impl SvcServerProcessor for EchoSvc {}

#[derive(Debug)]
struct RawBytes(Vec<u8>);

impl ironrdp_core::Encode for RawBytes {
    fn encode(&self, dst: &mut ironrdp_core::WriteCursor<'_>) -> ironrdp_core::EncodeResult<()> {
        ironrdp_core::ensure_size!(in: dst, size: self.0.len());
        dst.write_slice(&self.0);
        Ok(())
    }
    fn name(&self) -> &'static str {
        "RawBytes"
    }
    fn size(&self) -> usize {
        self.0.len()
    }
}

impl SvcEncode for RawBytes {}
impl DvcEncode for RawBytes {}

struct DummyDvc {
    name: &'static str,
    started: Arc<Mutex<Option<u32>>>,
}

impl_as_any!(DummyDvc);

impl DvcProcessor for DummyDvc {
    fn channel_name(&self) -> &str {
        self.name
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        *self.started.lock().unwrap() = Some(channel_id);
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, _payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        Ok(Vec::new())
    }
}

impl DvcServerProcessor for DummyDvc {}

fn sample_client_gcc(width: u16, height: u16, skip_channel_join: bool, channels: Vec<&'static [u8; 8]>) -> ClientGccBlocks {
    let mut early = ClientEarlyCapabilityFlags::SUPPORT_ERR_INFO_PDU
        | ClientEarlyCapabilityFlags::SUPPORT_MONITOR_LAYOUT_PDU;
    if skip_channel_join {
        early |= ClientEarlyCapabilityFlags::SUPPORT_SKIP_CHANNELJOIN;
    }
    ClientGccBlocks {
        core: ClientCoreData {
            version: RdpVersion::V5_PLUS,
            desktop_width: width,
            desktop_height: height,
            color_depth: ColorDepth::Bpp24,
            sec_access_sequence: SecureAccessSequence::Del,
            keyboard_layout: 0x0409,
            client_build: 2600,
            client_name: "test-client".into(),
            keyboard_type: KeyboardType::IBM_ENHANCED,
            keyboard_subtype: 0,
            keyboard_functional_keys_count: 12,
            ime_file_name: String::new(),
            optional_data: ClientCoreOptionalData {
                post_beta2_color_depth: Some(ColorDepth::Bpp24),
                client_product_id: Some(1),
                serial_number: Some(0),
                high_color_depth: Some(HighColorDepth::Bpp24),
                supported_color_depths: Some(SupportedColorDepths::BPP24),
                early_capability_flags: Some(early),
                dig_product_id: Some(String::new()),
                connection_type: Some(ConnectionType::Lan),
                server_selected_protocol: Some(SecurityProtocol::SSL),
                desktop_physical_width: None,
                desktop_physical_height: None,
                desktop_orientation: None,
                desktop_scale_factor: None,
                device_scale_factor: None,
            },
        },
        security: ClientSecurityData {
            encryption_methods: EncryptionMethod::empty(),
            ext_encryption_methods: 0,
        },
        network: Some(ClientNetworkData {
            channels: channels
                .into_iter()
                .map(|name| ChannelDef {
                    name: ChannelName::from_static(name),
                    options: ChannelOptions::INITIALIZED,
                })
                .collect(),
        }),
        cluster: None,
        monitor: None,
        message_channel: None,
        multi_transport_channel: None,
        monitor_extended: None,
    }
}

fn drive_write(acceptor: &mut Acceptor, mut input: Option<&[u8]>) -> (Vec<Vec<u8>>, StepOutcome) {
    let mut writes = Vec::new();
    loop {
        match acceptor.step(input.take()).expect("acceptor step") {
            StepOutcome::Write(bytes) => writes.push(bytes),
            other => return (writes, other),
        }
    }
}

fn send_data_req<T: ironrdp_core::Encode>(initiator_id: u16, channel_id: u16, msg: &T) -> Vec<u8> {
    let user_data = encode_vec(msg).unwrap();
    let req = SendDataRequest {
        initiator_id,
        channel_id,
        user_data: Cow::Owned(user_data),
    };
    encode_vec(&X224(req)).unwrap()
}

fn wrap_share_data_pdu(io_channel: u16, pdu: ShareDataPdu) -> ShareControlHeader {
    ShareControlHeader {
        share_id: 0,
        pdu_source: io_channel,
        share_control_pdu: ShareControlPdu::Data(ShareDataHeader {
            share_data_pdu: pdu,
            stream_priority: StreamPriority::Medium,
            compression_flags: CompressionFlags::empty(),
            compression_type: CompressionType::K8,
        }),
    }
}

fn client_confirm_active(io_channel: u16) -> Vec<u8> {
    let confirm = ShareControlHeader {
        share_id: 0,
        pdu_source: io_channel,
        share_control_pdu: ShareControlPdu::ClientConfirmActive(ClientConfirmActive {
            originator_id: 1002,
            pdu: DemandActive {
                source_descriptor: String::new(),
                capability_sets: vec![
                    CapabilitySet::General(General {
                        extra_flags: GeneralExtraFlags::FASTPATH_OUTPUT_SUPPORTED,
                        ..Default::default()
                    }),
                    CapabilitySet::Bitmap(Bitmap {
                        pref_bits_per_pix: 32,
                        desktop_width: 1024,
                        desktop_height: 768,
                        desktop_resize_flag: true,
                        drawing_flags: BitmapDrawingFlags::empty(),
                    }),
                ],
            },
        }),
    };
    send_data_req(1002, io_channel, &confirm)
}

fn complete_handshake(
    desktop_size: DesktopSize,
    honor_max: Option<DesktopSize>,
    client_size: (u16, u16),
    skip_channel_join: bool,
    channels: StaticChannelSet,
    channel_names: Vec<&'static [u8; 8]>,
) -> (Acceptor, AcceptedSession, Vec<Vec<u8>>) {
    let mut all_writes = Vec::new();
    let mut acceptor = Acceptor::new(desktop_size, DEFAULT_MAX_REQUEST_SIZE, honor_max, channels);

    let req = encode_vec(&X224(ConnectionRequest {
        nego_data: None,
        flags: RequestFlags::empty(),
        protocol: SecurityProtocol::SSL | SecurityProtocol::HYBRID,
        correlation_info: None,
    }))
    .unwrap();
    let (w, outcome) = drive_write(&mut acceptor, Some(&req));
    all_writes.extend(w);
    assert!(matches!(outcome, StepOutcome::UpgradeTls));

    let gcc = sample_client_gcc(client_size.0, client_size.1, skip_channel_join, channel_names);
    let init = ConnectInitial::with_gcc_blocks(gcc).unwrap();
    let init_bytes = encode_vec(&X224(X224Data {
        data: Cow::Owned(encode_vec(&init).unwrap()),
    }))
    .unwrap();
    let (w, outcome) = drive_write(&mut acceptor, Some(&init_bytes));
    assert!(matches!(outcome, StepOutcome::NeedInput));
    let conn_resp_x224 = decode::<X224<X224Data<'_>>>(&w[0]).unwrap().0;
    let conn_resp = decode::<ConnectResponse>(conn_resp_x224.data.as_ref()).unwrap();
    let gcc_resp = conn_resp.conference_create_response.into_gcc_blocks();
    all_writes.extend(w);

    let erect = encode_vec(&X224(ErectDomainPdu {
        sub_height: 0,
        sub_interval: 0,
    }))
    .unwrap();
    assert!(matches!(acceptor.step(Some(&erect)).unwrap(), StepOutcome::NeedInput));

    let attach = encode_vec(&X224(AttachUserRequest)).unwrap();
    let (w, outcome) = drive_write(&mut acceptor, Some(&attach));
    assert!(matches!(outcome, StepOutcome::NeedInput));
    let attach_confirm = decode::<X224<AttachUserConfirm>>(&w[0]).unwrap().0;
    let user_id = attach_confirm.initiator_id;
    all_writes.extend(w);

    if !skip_channel_join {
        let mut to_join = vec![user_id, gcc_resp.network.io_channel];
        to_join.extend(gcc_resp.network.channel_ids);
        for ch in to_join {
            let join = encode_vec(&X224(ChannelJoinRequest {
                initiator_id: user_id,
                channel_id: ch,
            }))
            .unwrap();
            let (w, outcome) = drive_write(&mut acceptor, Some(&join));
            assert!(matches!(outcome, StepOutcome::NeedInput));
            let confirm = decode::<X224<ChannelJoinConfirm>>(&w[0]).unwrap().0;
            assert_eq!(confirm.channel_id, ch);
            all_writes.extend(w);
        }
    }

    let info_pdu = ClientInfoPdu {
        security_header: BasicSecurityHeader {
            flags: BasicSecurityHeaderFlags::INFO_PKT,
        },
        client_info: ClientInfo {
            credentials: Credentials {
                username: String::new(),
                password: String::new(),
                domain: None,
            },
            code_page: 0,
            flags: ClientInfoFlags::UNICODE,
            compression_type: CompressionType::K8,
            alternate_shell: String::new(),
            work_dir: String::new(),
            extra_info: ExtendedClientInfo {
                address_family: AddressFamily::INET,
                address: "127.0.0.1".into(),
                dir: String::new(),
                optional_data: ExtendedClientOptionalInfo::default(),
            },
        },
    };
    let (w, outcome) = drive_write(
        &mut acceptor,
        Some(&send_data_req(user_id, gcc_resp.network.io_channel, &info_pdu)),
    );
    assert!(matches!(outcome, StepOutcome::NeedInput));
    assert_eq!(w.len(), 3);
    all_writes.extend(w);

    let confirm_bytes = client_confirm_active(gcc_resp.network.io_channel);
    assert!(matches!(
        acceptor.step(Some(&confirm_bytes)).unwrap(),
        StepOutcome::NeedInput
    ));

    let sync = send_data_req(
        user_id,
        gcc_resp.network.io_channel,
        &wrap_share_data_pdu(
            gcc_resp.network.io_channel,
            ShareDataPdu::Synchronize(SynchronizePdu { target_user_id: user_id }),
        ),
    );
    assert!(matches!(acceptor.step(Some(&sync)).unwrap(), StepOutcome::NeedInput));

    let coop = send_data_req(
        user_id,
        gcc_resp.network.io_channel,
        &wrap_share_data_pdu(
            gcc_resp.network.io_channel,
            ShareDataPdu::Control(ControlPdu {
                action: ControlAction::Cooperate,
                grant_id: 0,
                control_id: 0,
            }),
        ),
    );
    assert!(matches!(acceptor.step(Some(&coop)).unwrap(), StepOutcome::NeedInput));

    let req_ctrl = send_data_req(
        user_id,
        gcc_resp.network.io_channel,
        &wrap_share_data_pdu(
            gcc_resp.network.io_channel,
            ShareDataPdu::Control(ControlPdu {
                action: ControlAction::RequestControl,
                grant_id: 0,
                control_id: 0,
            }),
        ),
    );
    assert!(matches!(acceptor.step(Some(&req_ctrl)).unwrap(), StepOutcome::NeedInput));

    let fp_key = encode_vec(&FastPathInput::new(vec![FastPathInputEvent::KeyboardEvent(
        KeyboardFlags::empty(),
        0x1e,
    )])
    .unwrap())
    .unwrap();
    assert!(matches!(acceptor.step(Some(&fp_key)).unwrap(), StepOutcome::NeedInput));

    let font_list = send_data_req(
        user_id,
        gcc_resp.network.io_channel,
        &wrap_share_data_pdu(
            gcc_resp.network.io_channel,
            ShareDataPdu::FontList(FontPdu::default()),
        ),
    );
    let (w, outcome) = drive_write(&mut acceptor, Some(&font_list));
    all_writes.extend(w);
    let StepOutcome::Accepted(session) = outcome else {
        panic!("expected Accepted outcome");
    };
    assert_eq!(session.backlog.len(), 1);
    (acceptor, session, all_writes)
}

#[test]
fn non_ssl_client_gets_rejection_pdu() {
    let mut acceptor = Acceptor::new(
        DesktopSize {
            width: 1280,
            height: 720,
        },
        DEFAULT_MAX_REQUEST_SIZE,
        None,
        StaticChannelSet::new(),
    );
    let req = encode_vec(&X224(ConnectionRequest {
        nego_data: None,
        flags: RequestFlags::empty(),
        protocol: SecurityProtocol::empty(),
        correlation_info: None,
    }))
    .unwrap();
    let StepOutcome::Reject { write, reason } = acceptor.step(Some(&req)).unwrap() else {
        panic!("expected Reject outcome");
    };
    assert!(reason.contains("PROTOCOL_SSL"));
    let confirm = decode::<X224<ConnectionConfirm>>(&write).unwrap().0;
    assert_eq!(
        confirm,
        ConnectionConfirm::Failure {
            code: FailureCode::SSL_REQUIRED_BY_SERVER
        }
    );
}

#[test]
fn server_disconnect_only_sends_error_info_when_negotiated() {
    use ironrdp_pdu::mcs::{DisconnectProviderUltimatum, DisconnectReason};
    use ironrdp_pdu::rdp::server_error_info::{
        ErrorInfo, ProtocolIndependentCode, ServerSetErrorInfoPdu,
    };

    let (_, mut session, _) = complete_handshake(
        DesktopSize {
            width: 1280,
            height: 720,
        },
        None,
        (1280, 720),
        true,
        StaticChannelSet::new(),
        vec![],
    );
    let wire = crate::acceptor::encode_disconnect(&session, false).unwrap();
    let len = ironrdp_pdu::find_size(&wire).unwrap().unwrap().length;
    let packet = decode::<X224<SendDataIndication<'_>>>(&wire[..len])
        .unwrap()
        .0;
    assert_eq!(packet.channel_id, session.io_channel_id);
    let header = decode::<ShareControlHeader>(&packet.user_data).unwrap();
    assert_eq!(header.pdu_source, 0);
    let ShareControlPdu::Data(data) = header.share_control_pdu else {
        panic!("expected data")
    };
    assert_eq!(
        data.share_data_pdu,
        ShareDataPdu::ServerSetErrorInfo(ServerSetErrorInfoPdu(
            ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::RpcInitiatedDisconnect)
        ))
    );
    let end = decode::<X224<DisconnectProviderUltimatum>>(&wire[len..])
        .unwrap()
        .0;
    assert_eq!(end.reason, DisconnectReason::ProviderInitiated);
    session
        .info
        .client_early_capability_flags
        .remove(ClientEarlyCapabilityFlags::SUPPORT_ERR_INFO_PDU);
    assert_eq!(
        crate::acceptor::encode_disconnect(&session, false).unwrap(),
        &wire[len..]
    );
}

#[test]
fn full_tls_handshake_skip_join_clamp_and_reactivation() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut channels = StaticChannelSet::new();
    channels.insert(EchoSvc {
        name: ChannelName::from_static(b"echosvc\0"),
        seen: seen.clone(),
    });

    let (mut acceptor, mut session, writes) = complete_handshake(
        DesktopSize {
            width: 1280,
            height: 720,
        },
        Some(DesktopSize {
            width: 1920,
            height: 1080,
        }),
        (4096, 2160),
        true,
        channels,
        vec![b"echosvc\0", b"cliprdr\0"],
    );
    assert_eq!(
        session.desktop_size,
        DesktopSize {
            width: 1920,
            height: 1080
        }
    );
    assert!(!session.reactivation);
    let echo_id = session
        .static_channels
        .get_channel_id_by_channel_name(&ChannelName::from_static(b"echosvc\0"))
        .unwrap();
    assert!(
        session
            .static_channels
            .get_channel_id_by_channel_name(&ChannelName::from_static(b"cliprdr\0"))
            .is_none()
    );

    let demand_ind = decode::<X224<McsMessage<'_>>>(writes.iter().find(|w| {
        decode::<X224<SendDataIndication<'_>>>(w)
            .ok()
            .and_then(|s| decode::<ShareControlHeader>(s.0.user_data.as_ref()).ok())
            .is_some_and(|h| matches!(h.share_control_pdu, ShareControlPdu::ServerDemandActive(_)))
    }).unwrap())
    .unwrap()
    .0;
    let McsMessage::SendDataIndication(ind) = demand_ind else {
        unreachable!()
    };
    let ShareControlPdu::ServerDemandActive(da) =
        decode::<ShareControlHeader>(ind.user_data.as_ref())
            .unwrap()
            .share_control_pdu
    else {
        unreachable!()
    };
    assert!(da.pdu.capability_sets.iter().any(|c| matches!(
        c,
        CapabilitySet::Bitmap(b) if b.desktop_width == 1920 && b.desktop_height == 1080
    )));
    assert!(da.pdu.capability_sets.iter().any(|c| matches!(
        c,
        CapabilitySet::Input(input) if input.input_flags.contains(InputFlags::TS_MOUSE_HWHEEL)
    )));

    acceptor.start_reactivation(
        session.static_channels,
        DesktopSize {
            width: 864,
            height: 1024,
        },
    );
    let (w, outcome) = drive_write(&mut acceptor, None);
    assert!(matches!(outcome, StepOutcome::NeedInput));
    assert_eq!(w.len(), 2);

    let fp_input = encode_vec(&FastPathInput::new(vec![FastPathInputEvent::KeyboardEvent(
        KeyboardFlags::RELEASE,
        0x1e,
    )])
    .unwrap())
    .unwrap();
    assert!(matches!(acceptor.step(Some(&fp_input)).unwrap(), StepOutcome::NeedInput));

    let confirm_bytes = client_confirm_active(session.io_channel_id);
    assert!(matches!(acceptor.step(Some(&confirm_bytes)).unwrap(), StepOutcome::NeedInput));

    for pdu in [
        ShareDataPdu::Synchronize(SynchronizePdu { target_user_id: session.user_channel_id }),
        ShareDataPdu::Control(ControlPdu {
            action: ControlAction::Cooperate,
            grant_id: 0,
            control_id: 0,
        }),
        ShareDataPdu::Control(ControlPdu {
            action: ControlAction::RequestControl,
            grant_id: 0,
            control_id: 0,
        }),
    ] {
        let req = send_data_req(
            session.user_channel_id,
            session.io_channel_id,
            &wrap_share_data_pdu(session.io_channel_id, pdu),
        );
        assert!(matches!(acceptor.step(Some(&req)).unwrap(), StepOutcome::NeedInput));
    }

    let font_list = send_data_req(
        session.user_channel_id,
        session.io_channel_id,
        &wrap_share_data_pdu(
            session.io_channel_id,
            ShareDataPdu::FontList(FontPdu::default()),
        ),
    );
    let (_w, outcome) = drive_write(&mut acceptor, Some(&font_list));
    let StepOutcome::Accepted(reactivated) = outcome else {
        panic!("expected reactivated session");
    };
    session = reactivated;
    assert!(session.reactivation);
    assert_eq!(
        session.desktop_size,
        DesktopSize {
            width: 864,
            height: 1024
        }
    );
    assert_eq!(
        session
            .static_channels
            .get_channel_id_by_channel_name(&ChannelName::from_static(b"echosvc\0")),
        Some(echo_id)
    );
}

#[test]
fn fastpath_fragmenter_roundtrips_large_payload() {
    let payload = vec![0x5a; 40_000];
    let mut frag = UpdateFragmenter::new(UpdateCode::SurfaceCommands, payload.clone());
    let mut buf = vec![0u8; frag.size_hint()];
    let mut reassembled = Vec::new();
    let mut frags = Vec::new();
    while let Some(n) = frag.next(&mut buf) {
        let mut cursor = ironrdp_core::ReadCursor::new(&buf[..n]);
        let hdr: FastPathHeader = ironrdp_core::Decode::decode(&mut cursor).unwrap();
        let _ = hdr;
        let upd: FastPathUpdatePdu<'_> = ironrdp_core::Decode::decode(&mut cursor).unwrap();
        assert_eq!(upd.update_code, UpdateCode::SurfaceCommands);
        frags.push(upd.fragmentation);
        reassembled.extend_from_slice(upd.data);
    }
    assert_eq!(
        frags,
        vec![Fragmentation::First, Fragmentation::Next, Fragmentation::Last]
    );
    assert_eq!(reassembled, payload);
}

#[test]
fn channel_registry_attaches_static_and_dynamic_channels_and_senders() {
    let started = Arc::new(Mutex::new(None));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut reg = ChannelRegistry::new();
    reg.add_static_channel(EchoSvc {
        name: ChannelName::from_static(b"custom0\0"),
        seen: seen.clone(),
    });
    reg.add_dynamic_channel(DummyDvc {
        name: "custom:dvc",
        started: started.clone(),
    });

    let (_acc, mut session, _w) = complete_handshake(
        DesktopSize {
            width: 800,
            height: 600,
        },
        None,
        (800, 600),
        false,
        reg.into_static_channels(),
        vec![b"custom0\0", b"drdynvc\0"],
    );

    let custom_id = session
        .static_channels
        .get_channel_id_by_channel_name(&ChannelName::from_static(b"custom0\0"))
        .unwrap();
    assert!(
        session
            .static_channels
            .get_channel_id_by_channel_name(&ChannelName::from_static(b"drdynvc\0"))
            .is_some()
    );

    let svc = session
        .static_channels
        .get_by_channel_id_mut(custom_id)
        .unwrap();
    let mut chunk = Vec::from([9, 0, 0, 0, 3, 0, 0, 0]);
    chunk.extend_from_slice(b"hello-svc");
    let out = svc.process(&chunk).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(seen.lock().unwrap().as_slice(), &[b"hello-svc".to_vec()]);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let sender = ChannelSender { tx };
    sender
        .send_svc(
            ChannelName::from_static(b"custom0\0"),
            vec![SvcMessage::from(RawBytes(b"push".to_vec()))],
        )
        .unwrap();
    sender
        .send_dvc_with_callback(1, vec![Box::new(RawBytes(b"dvc-push".to_vec()))], || {})
        .unwrap();
    assert!(rx.try_recv().is_ok());
    assert!(rx.try_recv().is_ok());
}

#[test]
fn horizontal_wheel_preserves_direction_and_fine_deltas() {
    use ironrdp_pdu::input::{MousePdu, mouse::PointerFlags};
    use crate::input::MouseEvent;

    for value in [-120, -1, 1, 120] {
        let bytes = encode_vec(&MousePdu {
            flags: PointerFlags::HORIZONTAL_WHEEL,
            number_of_wheel_rotation_units: value,
            x_position: 0,
            y_position: 0,
        })
        .unwrap();
        assert_eq!(
            MouseEvent::from(decode::<MousePdu>(&bytes).unwrap()),
            MouseEvent::HorizontalScroll { value }
        );
    }
}

#[test]
fn interleaved_pdus_during_finalization_are_backlogged() {
    let (_acc, mut session, _w) = complete_handshake(
        DesktopSize {
            width: 800,
            height: 600,
        },
        None,
        (800, 600),
        true,
        StaticChannelSet::new(),
        Vec::new(),
    );

    let mut acceptor = Acceptor::new(
        DesktopSize {
            width: 800,
            height: 600,
        },
        DEFAULT_MAX_REQUEST_SIZE,
        None,
        StaticChannelSet::new(),
    );
    acceptor.start_reactivation(
        session.static_channels,
        DesktopSize {
            width: 1024,
            height: 768,
        },
    );
    let (_w, outcome) = drive_write(&mut acceptor, None);
    assert!(matches!(outcome, StepOutcome::NeedInput));

    let confirm = client_confirm_active(session.io_channel_id);
    assert!(matches!(acceptor.step(Some(&confirm)).unwrap(), StepOutcome::NeedInput));

    let fp_between_confirm_and_sync = encode_vec(&FastPathInput::new(vec![
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1e),
    ])
    .unwrap())
    .unwrap();
    assert!(matches!(
        acceptor.step(Some(&fp_between_confirm_and_sync)).unwrap(),
        StepOutcome::NeedInput
    ));

    let sync = send_data_req(
        session.user_channel_id,
        session.io_channel_id,
        &wrap_share_data_pdu(
            session.io_channel_id,
            ShareDataPdu::Synchronize(SynchronizePdu {
                target_user_id: session.user_channel_id,
            }),
        ),
    );
    assert!(matches!(acceptor.step(Some(&sync)).unwrap(), StepOutcome::NeedInput));

    let coop = send_data_req(
        session.user_channel_id,
        session.io_channel_id,
        &wrap_share_data_pdu(
            session.io_channel_id,
            ShareDataPdu::Control(ControlPdu {
                action: ControlAction::Cooperate,
                grant_id: 0,
                control_id: 0,
            }),
        ),
    );
    assert!(matches!(acceptor.step(Some(&coop)).unwrap(), StepOutcome::NeedInput));

    let fp_between_coop_and_req = encode_vec(&FastPathInput::new(vec![
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x1e),
    ])
    .unwrap())
    .unwrap();
    assert!(matches!(
        acceptor.step(Some(&fp_between_coop_and_req)).unwrap(),
        StepOutcome::NeedInput
    ));

    let req_ctrl = send_data_req(
        session.user_channel_id,
        session.io_channel_id,
        &wrap_share_data_pdu(
            session.io_channel_id,
            ShareDataPdu::Control(ControlPdu {
                action: ControlAction::RequestControl,
                grant_id: 0,
                control_id: 0,
            }),
        ),
    );
    assert!(matches!(acceptor.step(Some(&req_ctrl)).unwrap(), StepOutcome::NeedInput));

    let font_list = send_data_req(
        session.user_channel_id,
        session.io_channel_id,
        &wrap_share_data_pdu(
            session.io_channel_id,
            ShareDataPdu::FontList(FontPdu::default()),
        ),
    );
    let (_w, outcome) = drive_write(&mut acceptor, Some(&font_list));
    let StepOutcome::Accepted(reactivated) = outcome else {
        panic!("expected Accepted outcome");
    };
    session = reactivated;
    assert_eq!(
        session.backlog,
        vec![fp_between_confirm_and_sync, fp_between_coop_and_req]
    );
}

#[test]
fn encoder_handles_subrect_for_surface_bits_and_rle() {
    let full = BitmapUpdate {
        x: 0,
        y: 0,
        width: NonZeroU16::new(32).unwrap(),
        height: NonZeroU16::new(16).unwrap(),
        format: PixelFormat::BgrX32,
        data: Bytes::from(vec![0x7fu8; 32 * 16 * 4]),
        stride: NonZeroUsize::new(32 * 4).unwrap(),
    };
    let sub_single = full
        .sub(4, 3, NonZeroU16::new(8).unwrap(), NonZeroU16::new(1).unwrap())
        .unwrap();
    let sub_multi = full
        .sub(8, 2, NonZeroU16::new(8).unwrap(), NonZeroU16::new(5).unwrap())
        .unwrap();
    assert!(sub_single.data.len() < sub_single.stride.get());
    assert!(sub_multi.data.len() < 5 * sub_multi.stride.get());

    for flags in [CmdFlags::SET_SURFACE_BITS, CmdFlags::empty()] {
        let mut encoder = UpdateEncoder::new(
            DesktopSize {
                width: 32,
                height: 16,
            },
            flags,
            DEFAULT_MAX_REQUEST_SIZE,
            0,
            0,
        );
        let frags_single = encoder
            .encode_update(DisplayUpdate::Bitmap(sub_single.clone()))
            .unwrap();
        assert!(!frags_single.is_empty());
        let frags_multi = encoder
            .encode_update(DisplayUpdate::Bitmap(sub_multi.clone()))
            .unwrap();
        assert!(!frags_multi.is_empty());
    }
}
