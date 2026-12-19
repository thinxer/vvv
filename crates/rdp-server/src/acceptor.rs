use std::borrow::Cow;
use std::collections::HashSet;

use ironrdp_core::{Encode, decode, encode_vec};
use ironrdp_pdu::nego::{self, SecurityProtocol};
use ironrdp_pdu::rdp::capability_sets::{
    CapabilitySet, DemandActive, GeneralExtraFlags, SERVER_CHANNEL_ID, ServerDemandActive,
};
use ironrdp_pdu::rdp::client_info::ClientAutoReconnect;
use ironrdp_pdu::rdp::finalization_messages::{ControlAction, ControlPdu, FontPdu, SynchronizePdu};
use ironrdp_pdu::rdp::headers::{CompressionFlags, ShareControlHeader, ShareControlPdu, ShareDataHeader, ShareDataPdu, StreamPriority};
use ironrdp_pdu::rdp::server_error_info::{
    ErrorInfo, ProtocolIndependentCode, ServerSetErrorInfoPdu,
};
use ironrdp_pdu::rdp::server_license::{LicensePdu, LicensingErrorMessage};
use ironrdp_pdu::rdp::session_info::{
    InfoData, InfoType, LogonExFlags, LogonInfoExtended, SaveSessionInfoPdu, ServerAutoReconnect,
};
use ironrdp_pdu::x224::{X224, X224Data};
use ironrdp_pdu::{Action, gcc, mcs, rdp};
use ironrdp_svc::StaticChannelSet;
use tracing::{debug, warn};

use crate::capabilities::server_capabilities;
use crate::error::{Error, Result};

const USER_CHANNEL_ID: u16 = 1002;
const IO_CHANNEL_ID: u16 = 1003;
const MIN_DESKTOP_DIM: u16 = 200;
const MAX_DESKTOP_DIM: u16 = 8192;
const MAX_BACKLOG_PDUS: usize = 256;

/// Per-connection policy for automatic reconnection over TLS (MS-RDPBCGR 5.5).
pub trait AutoReconnect: Send {
    /// A successful claim authenticates this connection in place of credentials.
    fn try_resume(&mut self, packet: &ClientAutoReconnect) -> bool;
    fn new_cookie(&self) -> ServerAutoReconnect;
    /// Only replace the current cookie after the new one was written.
    fn issued(&mut self, cookie: ServerAutoReconnect);
    /// Invalidate the session on an intentional disconnect.
    fn logoff(&mut self);
}

/// Negotiated desktop geometry in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopSize {
    pub width: u16,
    pub height: u16,
}

/// Client metadata negotiated in GCC Client Core Data.
#[derive(Debug, Clone)]
pub struct ConnectionInfo {
    pub keyboard_layout: u32,
    pub keyboard_type: gcc::KeyboardType,
    pub ime_file_name: String,
    pub client_early_capability_flags: gcc::ClientEarlyCapabilityFlags,
}

/// Completed connection/reactivation output returned by [`Acceptor`].
pub struct AcceptedSession {
    pub desktop_size: DesktopSize,
    pub user_channel_id: u16,
    pub io_channel_id: u16,
    pub message_channel_id: Option<u16>,
    pub static_channels: StaticChannelSet,
    pub client_capabilities: Vec<CapabilitySet>,
    pub backlog: Vec<Vec<u8>>,
    pub reactivation: bool,
    pub info: ConnectionInfo,
}

/// Action requested by [`Acceptor::step`].
pub enum StepOutcome {
    /// Wait for the next PDU from the peer and pass it to `step(Some(&bytes))`.
    NeedInput,
    /// Write these bytes to the peer, then advance via `step(None)`.
    Write(Vec<u8>),
    /// Write the rejection PDU to the peer and terminate with an error.
    Reject { write: Vec<u8>, reason: String },
    /// Upgrade the TCP socket to TLS, then continue reading over TLS via `step(Some(&bytes))`.
    UpgradeTls,
    /// Handshake (or reactivation) finished cleanly.
    Accepted(AcceptedSession),
}

enum State {
    WaitConnectionRequest,
    UpgradeTls,
    WaitConnectInitial,
    WaitErectDomain,
    WaitAttachUser,
    WaitChannelJoin { remaining: HashSet<u16> },
    WaitClientInfo,
    SendDemandActive,
    SendMonitorLayout,
    WaitConfirmActive,
    WaitSynchronize {
        client_capabilities: Vec<CapabilitySet>,
        backlog: Vec<Vec<u8>>,
    },
    WaitControlCooperate {
        client_capabilities: Vec<CapabilitySet>,
        backlog: Vec<Vec<u8>>,
    },
    WaitRequestControl {
        client_capabilities: Vec<CapabilitySet>,
        backlog: Vec<Vec<u8>>,
    },
    WaitFontList {
        client_capabilities: Vec<CapabilitySet>,
        backlog: Vec<Vec<u8>>,
    },
    Done(Box<AcceptedSession>),
}

/// Sans-IO TLS-only RDP server acceptance and reactivation state machine.
pub struct Acceptor {
    pub(crate) check_login: Option<fn(&str, &str) -> bool>,
    pub(crate) reconnect: Option<Box<dyn AutoReconnect>>,
    state: State,
    desktop_size: DesktopSize,
    honor_client_desktop_size: Option<DesktopSize>,
    server_capabilities: Vec<CapabilitySet>,
    static_channels: Option<StaticChannelSet>,
    message_channel_id: Option<u16>,
    info: ConnectionInfo,
    requested_protocol: SecurityProtocol,
    skip_channel_join: bool,
    join_channel_ids: Vec<u16>,
    reactivation: bool,
}

impl Acceptor {
    /// Create a new TLS-only acceptor for an incoming TCP connection.
    pub fn new(
        desktop_size: DesktopSize,
        max_request_size: u32,
        honor_client_desktop_size: Option<DesktopSize>,
        static_channels: StaticChannelSet,
    ) -> Self {
        Self {
            state: State::WaitConnectionRequest,
            check_login: None,
            reconnect: None,
            desktop_size,
            honor_client_desktop_size,
            server_capabilities: server_capabilities(desktop_size, max_request_size),
            static_channels: Some(static_channels),
            message_channel_id: None,
            info: ConnectionInfo {
                keyboard_layout: 0,
                keyboard_type: gcc::KeyboardType(0),
                ime_file_name: String::new(),
                client_early_capability_flags: gcc::ClientEarlyCapabilityFlags::empty(),
            },
            requested_protocol: SecurityProtocol::empty(),
            skip_channel_join: false,
            join_channel_ids: Vec::new(),
            reactivation: false,
        }
    }

    pub(crate) fn enable_reconnect(&mut self, handler: Box<dyn AutoReconnect>) {
        self.reconnect = Some(handler);
        for cap in &mut self.server_capabilities {
            if let CapabilitySet::General(general) = cap {
                general.extra_flags |= GeneralExtraFlags::AUTORECONNECT_SUPPORTED;
            }
        }
    }

    /// Re-enter the Demand Active / Confirm Active / Finalization sequence for a desktop resize.
    pub fn start_reactivation(
        &mut self,
        static_channels: StaticChannelSet,
        desktop_size: DesktopSize,
    ) {
        self.desktop_size = desktop_size;
        set_bitmap_desktop_size(&mut self.server_capabilities, desktop_size);
        self.static_channels = Some(static_channels);
        self.reactivation = true;
        self.state = State::SendDemandActive;
    }

    /// Advance the state machine, consuming `Some(pdu)` when waiting for input or `None` after writes/TLS.
    pub fn step(&mut self, input: Option<&[u8]>) -> Result<StepOutcome> {
        match &self.state {
            State::Done(_) => {
                let State::Done(accepted) = std::mem::replace(&mut self.state, State::WaitConnectionRequest)
                else {
                    unreachable!()
                };
                return Ok(StepOutcome::Accepted(*accepted));
            }
            State::UpgradeTls => {
                if input.is_some() {
                    return Err(Error::protocol("received PDU before TLS upgrade completed"));
                }
                self.state = State::WaitConnectInitial;
                return Ok(StepOutcome::UpgradeTls);
            }
            State::SendDemandActive => {
                let demand_active = ShareControlHeader {
                    share_id: 0,
                    pdu_source: IO_CHANNEL_ID,
                    share_control_pdu: ShareControlPdu::ServerDemandActive(ServerDemandActive {
                        pdu: DemandActive {
                            source_descriptor: String::new(),
                            capability_sets: self.server_capabilities.clone(),
                        },
                    }),
                };
                let bytes = encode_send_data_indication(USER_CHANNEL_ID, IO_CHANNEL_ID, &demand_active)?;
                let supports_layout = self
                    .info
                    .client_early_capability_flags
                    .contains(gcc::ClientEarlyCapabilityFlags::SUPPORT_MONITOR_LAYOUT_PDU);
                self.state = if supports_layout {
                    State::SendMonitorLayout
                } else {
                    State::WaitConfirmActive
                };
                return Ok(StepOutcome::Write(bytes));
            }
            State::SendMonitorLayout => {
                let layout = ShareDataPdu::MonitorLayout(rdp::finalization_messages::MonitorLayoutPdu {
                    monitors: vec![gcc::Monitor {
                        left: 0,
                        top: 0,
                        right: i32::from(self.desktop_size.width) - 1,
                        bottom: i32::from(self.desktop_size.height) - 1,
                        flags: gcc::MonitorFlags::PRIMARY,
                    }],
                });
                let bytes = encode_send_data_indication(
                    USER_CHANNEL_ID,
                    IO_CHANNEL_ID,
                    &wrap_share_data(layout, IO_CHANNEL_ID),
                )?;
                self.state = State::WaitConfirmActive;
                return Ok(StepOutcome::Write(bytes));
            }
            _ => {}
        }

        let Some(bytes) = input else {
            return Ok(StepOutcome::NeedInput);
        };

        let state = std::mem::replace(&mut self.state, State::WaitConnectionRequest);
        match state {
            State::WaitConnectionRequest => {
                let req = decode::<X224<nego::ConnectionRequest>>(bytes)?.0;
                debug!(?req, "Received X.224 Connection Request");
                if !req.protocol.intersects(SecurityProtocol::SSL) {
                    let failure = nego::ConnectionConfirm::Failure {
                        code: nego::FailureCode::SSL_REQUIRED_BY_SERVER,
                    };
                    let write = encode_vec(&X224(failure))?;
                    return Ok(StepOutcome::Reject {
                        write,
                        reason: format!(
                            "server requires TLS (PROTOCOL_SSL), client offered {:?}",
                            req.protocol
                        ),
                    });
                }
                let confirm = nego::ConnectionConfirm::Response {
                    flags: nego::ResponseFlags::EXTENDED_CLIENT_DATA_SUPPORTED,
                    protocol: SecurityProtocol::SSL,
                };
                let write = encode_vec(&X224(confirm))?;
                self.requested_protocol = req.protocol;
                self.state = State::UpgradeTls;
                Ok(StepOutcome::Write(write))
            }
            State::WaitConnectInitial => self.handle_connect_initial(bytes),
            State::WaitErectDomain => {
                let erect = decode::<X224<mcs::ErectDomainPdu>>(bytes)?.0;
                debug!(?erect, "Received MCS Erect Domain Request");
                self.state = State::WaitAttachUser;
                Ok(StepOutcome::NeedInput)
            }
            State::WaitAttachUser => {
                let attach = decode::<X224<mcs::AttachUserRequest>>(bytes)?.0;
                debug!(?attach, "Received MCS Attach User Request");
                let confirm = mcs::AttachUserConfirm {
                    result: 0,
                    initiator_id: USER_CHANNEL_ID,
                };
                let write = encode_vec(&X224(confirm))?;
                if self.skip_channel_join {
                    self.state = State::WaitClientInfo;
                } else {
                    let mut remaining: HashSet<u16> = self.join_channel_ids.iter().copied().collect();
                    remaining.insert(USER_CHANNEL_ID);
                    remaining.insert(IO_CHANNEL_ID);
                    self.state = State::WaitChannelJoin { remaining };
                }
                Ok(StepOutcome::Write(write))
            }
            State::WaitChannelJoin { mut remaining } => {
                let req = decode::<X224<mcs::ChannelJoinRequest>>(bytes)?.0;
                debug!(?req, "Received MCS Channel Join Request");
                if !remaining.remove(&req.channel_id) {
                    return Err(Error::protocol(format!(
                        "unexpected MCS Channel Join Request for channel {}, expected {:?}",
                        req.channel_id, remaining
                    )));
                }
                let confirm = mcs::ChannelJoinConfirm {
                    result: 0,
                    initiator_id: USER_CHANNEL_ID,
                    requested_channel_id: req.channel_id,
                    channel_id: req.channel_id,
                };
                let write = encode_vec(&X224(confirm))?;
                self.state = if remaining.is_empty() {
                    State::WaitClientInfo
                } else {
                    State::WaitChannelJoin { remaining }
                };
                Ok(StepOutcome::Write(write))
            }
            State::WaitClientInfo => {
                let data = decode::<X224<mcs::SendDataRequest<'_>>>(bytes)?.0;
                let info = decode::<rdp::ClientInfoPdu>(data.user_data.as_ref())?;
                let credentials = &info.client_info.credentials;
                let packet = info.client_info.extra_info.optional_data.auto_reconnect();
                let resumed = packet
                    .zip(self.reconnect.as_mut())
                    .is_some_and(|(packet, handler)| handler.try_resume(packet));
                if !resumed
                    && let Some(check) = self.check_login
                    && !check(&credentials.username, &credentials.password)
                {
                    return Err(Error::protocol("RDP login rejected"));
                }
                debug!(resumed, "Accepted TLS Client Info PDU");
                let license: LicensePdu = LicensingErrorMessage::new_valid_client()?.into();
                let write = encode_send_data_indication(USER_CHANNEL_ID, IO_CHANNEL_ID, &license)?;
                self.state = State::SendDemandActive;
                Ok(StepOutcome::Write(write))
            }
            State::WaitConfirmActive => self.handle_confirm_active(bytes),
            State::WaitSynchronize {
                client_capabilities,
                mut backlog,
            } => {
                self.check_disconnect_ultimatum(bytes)?;
                if matches!(decode_io_share_data(bytes), Some(ShareDataPdu::Synchronize(_))) {
                    self.state = State::WaitControlCooperate {
                        client_capabilities,
                        backlog,
                    };
                } else {
                    push_backlog(&mut backlog, bytes)?;
                    self.state = State::WaitSynchronize {
                        client_capabilities,
                        backlog,
                    };
                }
                Ok(StepOutcome::NeedInput)
            }
            State::WaitControlCooperate {
                client_capabilities,
                mut backlog,
            } => {
                self.check_disconnect_ultimatum(bytes)?;
                if matches!(
                    decode_io_share_data(bytes),
                    Some(ShareDataPdu::Control(c)) if c.action == ControlAction::Cooperate
                ) {
                    self.state = State::WaitRequestControl {
                        client_capabilities,
                        backlog,
                    };
                } else {
                    push_backlog(&mut backlog, bytes)?;
                    self.state = State::WaitControlCooperate {
                        client_capabilities,
                        backlog,
                    };
                }
                Ok(StepOutcome::NeedInput)
            }
            State::WaitRequestControl {
                client_capabilities,
                mut backlog,
            } => {
                self.check_disconnect_ultimatum(bytes)?;
                if matches!(
                    decode_io_share_data(bytes),
                    Some(ShareDataPdu::Control(c)) if c.action == ControlAction::RequestControl
                ) {
                    self.state = State::WaitFontList {
                        client_capabilities,
                        backlog,
                    };
                } else {
                    push_backlog(&mut backlog, bytes)?;
                    self.state = State::WaitRequestControl {
                        client_capabilities,
                        backlog,
                    };
                }
                Ok(StepOutcome::NeedInput)
            }
            State::WaitFontList {
                client_capabilities,
                mut backlog,
            } => {
                self.check_disconnect_ultimatum(bytes)?;
                if matches!(decode_io_share_data(bytes), Some(ShareDataPdu::FontList(_))) {
                    let mut write = Vec::new();
                    for pdu in [
                        ShareDataPdu::Synchronize(SynchronizePdu { target_user_id: 0 }),
                        ShareDataPdu::Control(ControlPdu {
                            action: ControlAction::Cooperate,
                            grant_id: 0,
                            control_id: 0,
                        }),
                        ShareDataPdu::Control(ControlPdu {
                            action: ControlAction::GrantedControl,
                            grant_id: USER_CHANNEL_ID,
                            control_id: u32::from(SERVER_CHANNEL_ID),
                        }),
                        ShareDataPdu::FontMap(FontPdu::default()),
                    ] {
                        write.extend_from_slice(&encode_send_data_indication(
                            USER_CHANNEL_ID,
                            IO_CHANNEL_ID,
                            &wrap_share_data(pdu, IO_CHANNEL_ID),
                        )?);
                    }
                    let static_channels = self
                        .static_channels
                        .take()
                        .ok_or_else(|| Error::protocol("static channels already consumed"))?;
                    self.state = State::Done(Box::new(AcceptedSession {
                        desktop_size: self.desktop_size,
                        user_channel_id: USER_CHANNEL_ID,
                        io_channel_id: IO_CHANNEL_ID,
                        message_channel_id: self.message_channel_id,
                        static_channels,
                        client_capabilities,
                        backlog,
                        reactivation: self.reactivation,
                        info: self.info.clone(),
                    }));
                    Ok(StepOutcome::Write(write))
                } else {
                    push_backlog(&mut backlog, bytes)?;
                    self.state = State::WaitFontList {
                        client_capabilities,
                        backlog,
                    };
                    Ok(StepOutcome::NeedInput)
                }
            }
            State::UpgradeTls | State::SendDemandActive | State::SendMonitorLayout | State::Done(_) => {
                unreachable!()
            }
        }
    }

    fn handle_connect_initial(&mut self, bytes: &[u8]) -> Result<StepOutcome> {
        let x224 = decode::<X224<X224Data<'_>>>(bytes)?.0;
        let initial = decode::<mcs::ConnectInitial>(x224.data.as_ref())?;
        let gcc_blocks = initial.conference_create_request.into_gcc_blocks();
        let early_capability = gcc_blocks.core.optional_data.early_capability_flags;
        self.info = ConnectionInfo {
            keyboard_layout: gcc_blocks.core.keyboard_layout,
            keyboard_type: gcc_blocks.core.keyboard_type,
            ime_file_name: gcc_blocks.core.ime_file_name,
            client_early_capability_flags: early_capability
                .unwrap_or_else(gcc::ClientEarlyCapabilityFlags::empty),
        };
        let client_wants_message_channel = gcc_blocks.message_channel.is_some();

        if let Some(max) = self.honor_client_desktop_size {
            let clamped_w = gcc_blocks.core.desktop_width.min(max.width);
            let clamped_h = gcc_blocks.core.desktop_height.min(max.height);
            if let Some(size) = validate_desktop_size(clamped_w, clamped_h) {
                self.desktop_size = size;
                set_bitmap_desktop_size(&mut self.server_capabilities, size);
            }
        }

        let channels = self
            .static_channels
            .as_mut()
            .ok_or_else(|| Error::protocol("static channels missing"))?;
        let mut channel_ids = Vec::new();
        if let Some(network) = gcc_blocks.network {
            for (i, ch) in network.channels.iter().enumerate() {
                let channel_id = u16::try_from(i)
                    .map_err(|_| Error::protocol("too many static channels"))?
                    + IO_CHANNEL_ID
                    + 1;
                if let Some((key, _)) = channels.get_by_channel_name_key(&ch.name) {
                    channels.attach_channel_id_by_key(key, channel_id);
                }
                channel_ids.push(channel_id);
            }
        }

        if client_wants_message_channel {
            let id = u16::try_from(channel_ids.len())
                .map_err(|_| Error::protocol("too many channels"))?
                + IO_CHANNEL_ID
                + 1;
            self.message_channel_id = Some(id);
        }

        self.skip_channel_join = early_capability
            .is_some_and(|c| c.contains(gcc::ClientEarlyCapabilityFlags::SUPPORT_SKIP_CHANNELJOIN));
        self.join_channel_ids = channel_ids.clone();
        self.join_channel_ids.extend(self.message_channel_id);

        let server_blocks = gcc::ServerGccBlocks {
            core: gcc::ServerCoreData {
                version: gcc::RdpVersion::V5_PLUS,
                optional_data: gcc::ServerCoreOptionalData {
                    client_requested_protocols: Some(self.requested_protocol),
                    early_capability_flags: self
                        .skip_channel_join
                        .then_some(gcc::ServerEarlyCapabilityFlags::SKIP_CHANNELJOIN_SUPPORTED),
                },
            },
            security: gcc::ServerSecurityData::no_security(),
            network: gcc::ServerNetworkData {
                channel_ids,
                io_channel: IO_CHANNEL_ID,
            },
            message_channel: self.message_channel_id.map(|id| gcc::ServerMessageChannelData {
                mcs_message_channel_id: id,
            }),
            multi_transport_channel: None,
        };
        let connect_response = mcs::ConnectResponse {
            conference_create_response: gcc::ConferenceCreateResponse::new(
                USER_CHANNEL_ID,
                server_blocks,
            )?,
            called_connect_id: 1,
            domain_parameters: mcs::DomainParameters::target(),
        };
        let write = encode_x224_packet(&connect_response)?;
        self.state = State::WaitErectDomain;
        Ok(StepOutcome::Write(write))
    }

    fn handle_confirm_active(&mut self, bytes: &[u8]) -> Result<StepOutcome> {
        let mcs_msg = match decode::<X224<mcs::McsMessage<'_>>>(bytes) {
            Ok(msg) => msg.0,
            Err(err) if self.reactivation => {
                debug!(%err, "Dropping unexpected PDU while awaiting reactivation ConfirmActive");
                self.state = State::WaitConfirmActive;
                return Ok(StepOutcome::NeedInput);
            }
            Err(err) => return Err(err.into()),
        };

        match mcs_msg {
            mcs::McsMessage::SendDataRequest(data) => {
                if data.channel_id != IO_CHANNEL_ID {
                    if self.reactivation {
                        self.state = State::WaitConfirmActive;
                        return Ok(StepOutcome::NeedInput);
                    }
                    return Err(Error::protocol("expected ClientConfirmActive on IO channel"));
                }
                let hdr = match decode::<ShareControlHeader>(data.user_data.as_ref()) {
                    Ok(hdr) => hdr,
                    Err(err) if self.reactivation => {
                        debug!(%err, "Dropping unexpected ShareControl PDU during reactivation");
                        self.state = State::WaitConfirmActive;
                        return Ok(StepOutcome::NeedInput);
                    }
                    Err(err) => return Err(err.into()),
                };
                if let ShareControlPdu::ClientConfirmActive(confirm) = hdr.share_control_pdu {
                    self.state = State::WaitSynchronize {
                        client_capabilities: confirm.pdu.capability_sets,
                        backlog: Vec::new(),
                    };
                    Ok(StepOutcome::NeedInput)
                } else if self.reactivation {
                    self.state = State::WaitConfirmActive;
                    Ok(StepOutcome::NeedInput)
                } else {
                    Err(Error::protocol("expected ClientConfirmActive PDU"))
                }
            }
            mcs::McsMessage::DisconnectProviderUltimatum(ultimatum) => Err(Error::protocol(
                format!("client disconnected: {:?}", ultimatum.reason),
            )),
            other => {
                warn!(?other, "Unexpected MCS message before ConfirmActive");
                self.state = State::WaitConfirmActive;
                Ok(StepOutcome::NeedInput)
            }
        }
    }

    fn check_disconnect_ultimatum(&self, bytes: &[u8]) -> Result<()> {
        if bytes.first().copied().and_then(|b| Action::from_fp_output_header(b).ok())
            == Some(Action::X224)
            && let Ok(X224(mcs::McsMessage::DisconnectProviderUltimatum(u))) =
                decode::<X224<mcs::McsMessage<'_>>>(bytes)
        {
            return Err(Error::protocol(format!(
                "client disconnected: {:?}",
                u.reason
            )));
        }
        Ok(())
    }
}

pub(crate) fn encode_cookie(
    session: &AcceptedSession,
    cookie: ServerAutoReconnect,
) -> Result<Vec<u8>> {
    let info = SaveSessionInfoPdu {
        info_type: InfoType::LogonExtended,
        info_data: InfoData::LogonExtended(LogonInfoExtended {
            present_fields_flags: LogonExFlags::AUTO_RECONNECT_COOKIE,
            auto_reconnect: Some(cookie),
            errors_info: None,
        }),
    };
    encode_send_data_indication(
        session.user_channel_id,
        session.io_channel_id,
        &wrap_share_data(ShareDataPdu::SaveSessionInfo(info), session.user_channel_id),
    )
}

/// MS-RDPBCGR 1.3.1.4.2 and 3.3.5.7.1. Only clients advertising support
/// in GCC may receive the reason. Set Error Info requires a zero pduSource.
pub(crate) fn encode_disconnect(
    session: &AcceptedSession,
    user_requested: bool,
) -> Result<Vec<u8>> {
    let mut wire = Vec::new();
    if session
        .info
        .client_early_capability_flags
        .contains(gcc::ClientEarlyCapabilityFlags::SUPPORT_ERR_INFO_PDU)
    {
        let code = if user_requested {
            ProtocolIndependentCode::RpcInitiatedDisconnectByuser
        } else {
            ProtocolIndependentCode::RpcInitiatedDisconnect
        };
        let info = ServerSetErrorInfoPdu(ErrorInfo::ProtocolIndependentCode(code));
        wire = encode_send_data_indication(
            session.user_channel_id,
            session.io_channel_id,
            &wrap_share_data(ShareDataPdu::ServerSetErrorInfo(info), 0),
        )?;
    }
    let reason = if user_requested {
        mcs::DisconnectReason::UserRequested
    } else {
        mcs::DisconnectReason::ProviderInitiated
    };
    wire.extend(encode_vec(&X224(mcs::DisconnectProviderUltimatum {
        reason,
    }))?);
    Ok(wire)
}

/// Encode `ServerDeactivateAll` wrapped in an MCS SendDataIndication for desktop resize reactivation.
pub(crate) fn encode_deactivate_all(user_channel_id: u16, io_channel_id: u16) -> Result<Vec<u8>> {
    let pdu = ShareControlHeader {
        share_id: 0,
        pdu_source: io_channel_id,
        share_control_pdu: ShareControlPdu::ServerDeactivateAll(rdp::headers::ServerDeactivateAll),
    };
    encode_send_data_indication(user_channel_id, io_channel_id, &pdu)
}

fn validate_desktop_size(width: u16, height: u16) -> Option<DesktopSize> {
    ((MIN_DESKTOP_DIM..=MAX_DESKTOP_DIM).contains(&width)
        && (MIN_DESKTOP_DIM..=MAX_DESKTOP_DIM).contains(&height))
    .then_some(DesktopSize { width, height })
}

fn set_bitmap_desktop_size(capabilities: &mut [CapabilitySet], size: DesktopSize) {
    for cap in capabilities {
        if let CapabilitySet::Bitmap(bitmap) = cap {
            bitmap.desktop_width = size.width;
            bitmap.desktop_height = size.height;
        }
    }
}

fn encode_x224_packet<T: Encode>(msg: &T) -> Result<Vec<u8>> {
    let payload = encode_vec(msg)?;
    let pdu = X224Data {
        data: Cow::Owned(payload),
    };
    Ok(encode_vec(&X224(pdu))?)
}

fn encode_send_data_indication<T: Encode>(
    initiator_id: u16,
    channel_id: u16,
    msg: &T,
) -> Result<Vec<u8>> {
    let user_data = encode_vec(msg)?;
    let indication = mcs::SendDataIndication {
        initiator_id,
        channel_id,
        user_data: Cow::Owned(user_data),
    };
    Ok(encode_vec(&X224(indication))?)
}

fn wrap_share_data(pdu: ShareDataPdu, io_channel_id: u16) -> ShareControlHeader {
    ShareControlHeader {
        share_id: 0,
        pdu_source: io_channel_id,
        share_control_pdu: ShareControlPdu::Data(ShareDataHeader {
            share_data_pdu: pdu,
            stream_priority: StreamPriority::Undefined,
            compression_flags: CompressionFlags::empty(),
            compression_type: rdp::client_info::CompressionType::K8,
        }),
    }
}

fn push_backlog(backlog: &mut Vec<Vec<u8>>, bytes: &[u8]) -> Result<()> {
    if backlog.len() >= MAX_BACKLOG_PDUS {
        return Err(Error::protocol("finalization backlog limit exceeded"));
    }
    backlog.push(bytes.to_vec());
    Ok(())
}

fn decode_io_share_data(bytes: &[u8]) -> Option<ShareDataPdu> {
    if bytes.first().copied().and_then(|b| Action::from_fp_output_header(b).ok()) != Some(Action::X224) {
        return None;
    }
    let req = decode::<X224<mcs::SendDataRequest<'_>>>(bytes).ok()?.0;
    if req.channel_id != IO_CHANNEL_ID {
        return None;
    }
    let hdr = decode::<ShareControlHeader>(req.user_data.as_ref()).ok()?;
    match hdr.share_control_pdu {
        ShareControlPdu::Data(data) => Some(data.share_data_pdu),
        _ => None,
    }
}
