use std::net::SocketAddr;
use std::time::Duration;

use bytes::BytesMut;
use pico_ipc::control::StreamingSettings;
use pico_ipc::time::{MonotonicNs, WallUnixMs};
use pico_protocol::ch0::{
    CMD_CLOCK_SYNC, CMD_CONNECT_PEER_SERVICE, CMD_KEEP_ALIVE, CMD_PROCESS_SERVICE_REQUEST,
    Ch0Packet, SWITCH_NAME_PICO_CONNECT, build_allocate_switch_channel_request,
    build_allocate_switch_channel_response, build_clock_sync_response,
    build_connect_peer_service_response, build_keep_alive_response, decode_allocate_switch_channel,
};
use pico_protocol::ch1::{
    Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event, encode_ch1_mux_frame,
};
use pico_protocol::config::{
    HostConnectPolicy, VerificationMode, encode_full_wire_config_for_mode,
};
use pico_protocol::device::friendly_headset_name;
use pico_protocol::frame::{
    CHANNEL_CH0, CHANNEL_DEFAULT_PICO_CONNECT, CHANNEL_PREAMBLE, MuxFrame, Prc1Preamble,
    try_decode_mux_frame,
};
use pico_protocol::messages::{
    ApplyConnectPermissionResponse, ClockSyncRequest, ClockSyncResponse, ConnectPeerServiceRequest,
    ConnectPeerServiceResponse, ConnectToExternalDeviceResponse, ConnectionType,
    DEFAULT_SERVICE_VERSION, KeepAliveMessage, PicoConnectState,
    RESULT_CODE_INIT_CONNECT_PERMISSION, RESULT_CODE_INVALID_PEER_CONNECT_STATE,
    ResetConnectPermissionEvent, RpcResult,
};
use prost::Message as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::{build_host_app_info_with_gpu, build_host_device_info, build_host_service_info};

/// 当前受保护主会话的只读身份快照（`Authorized` 或 `AwaitingWirelessConfirm` 且未静默超时）。
#[derive(Clone, Debug)]
pub struct GuardedSessionInfo {
    /// 当前会话状态码：`PicoConnectState::Connected (2)` 或 `PicoConnectState::Connecting (1)`。
    pub state_type: i32,
    pub peer_service_id: Option<String>,
    pub peer_device_id: Option<String>,
    pub last_prc1_token: Option<[u8; 8]>,
}

/// 传递给独立入站预检任务的主机配置与受保护会话快照（只读拷贝，预检任务全程不触碰主状态机）。
#[derive(Clone, Debug)]
pub struct InboundProbeContext {
    pub host_service_id: String,
    pub host_gpu_name: Option<String>,
    pub connect_policy: HostConnectPolicy,
    pub streaming_settings: StreamingSettings,
    pub guarded_session: Option<GuardedSessionInfo>,
}

/// 在受保护态下由独立预检任务代为完成 Ch0 握手后移交给主状态机的状态载体。
#[derive(Clone, Debug)]
pub struct PreHandshakedInboundState {
    pub connection_id: Option<String>,
    pub peer_service_id: Option<String>,
    pub peer_device_id: Option<String>,
    pub peer_hmd_name: Option<String>,
    pub ch0_seq: u32,
    pub named_switch_channels: Vec<(String, u8)>,
}

/// 通过独立握手预检后的合法入站 TCP 连接载体（尚未接管主状态机）。
#[derive(Debug)]
pub struct ProbedInboundTcp {
    pub stream: TcpStream,
    pub peer_addr: SocketAddr,
    pub prefetched_frames: Vec<MuxFrame>,
    pub leftover_buf: BytesMut,
    pub prc1_token: Option<[u8; 8]>,
    pub peer_service_id: Option<String>,
    pub peer_device_id: Option<String>,
    /// 独立预检任务内是否已通过 Ch1 `ApplyConnectPermissionRequest` 权限校验（受保护态下必须为真才允许抢占）。
    pub ch1_permission_verified: bool,
    /// 非空表示独立预检任务内已完成 Ch0 握手并已发送 `ResetConnectPermissionEvent`，移交后主状态机恢复至 `Ch1Idle` 并重放后续帧。
    pub pre_handshaked: Option<PreHandshakedInboundState>,
}

fn matches_guarded_peer_identity(
    guarded: &GuardedSessionInfo,
    peer_service_id: Option<&str>,
    peer_device_id: Option<&str>,
    prc1_token: Option<[u8; 8]>,
) -> bool {
    let sid_match = matches!(
        (peer_service_id, guarded.peer_service_id.as_deref()),
        (Some(a), Some(b)) if !a.is_empty() && a == b
    );
    let did_match = matches!(
        (peer_device_id, guarded.peer_device_id.as_deref()),
        (Some(a), Some(b)) if !a.is_empty() && a == b
    );
    let prc1_match = matches!(
        (prc1_token, guarded.last_prc1_token),
        (Some(a), Some(b)) if a == b
    );
    sid_match || did_match || prc1_match
}

async fn write_probe_chunk(stream: &mut TcpStream, bytes: &[u8]) -> Result<(), String> {
    stream
        .write_all(bytes)
        .await
        .map_err(|err| format!("TCP write error during inbound probe: {err}"))
}

async fn reply_probe_ch0_keepalive(
    stream: &mut TcpStream,
    host_service_id: &str,
    connection_id: &str,
    seq: u32,
) -> Result<(), String> {
    let resp = KeepAliveMessage {
        timestamp_ms: WallUnixMs::now().as_ms(),
        service_id: host_service_id.to_owned(),
        connection_id: connection_id.to_owned(),
        service_version: DEFAULT_SERVICE_VERSION.to_owned(),
    };
    let mux = build_keep_alive_response(seq, &resp)
        .encode_mux_frame()
        .map_err(|err| format!("failed to encode probe KeepAliveResponse: {err}"))?;
    write_probe_chunk(stream, &mux).await
}

async fn reply_probe_ch0_clock_sync(
    stream: &mut TcpStream,
    seq: u32,
    payload: &[u8],
) -> Result<(), String> {
    let req = ClockSyncRequest::decode(payload)
        .map_err(|err| format!("invalid ClockSyncRequest during probe: {err}"))?;
    let t2 = MonotonicNs::now_non_negative_us();
    let t3 = MonotonicNs::now_non_negative_us().max(t2);
    let resp = ClockSyncResponse {
        seq: req.seq,
        client_send_us: req.client_send_us,
        server_recv_us: t2,
        server_send_us: t3,
    };
    let mux = build_clock_sync_response(seq, &resp)
        .encode_mux_frame()
        .map_err(|err| format!("failed to encode probe ClockSyncResponse: {err}"))?;
    write_probe_chunk(stream, &mux).await
}

/// 在独立临时任务中预检新入站 TCP 连接：
/// - 放行并正常回复握手前到达的 Ch0 `CMD_KEEP_ALIVE` 与 `CMD_CLOCK_SYNC`（对齐真头显 `S01_r01` 先保活再握手的真实包序）；
/// - 拒绝任何端口扫描、空连、HTTP/SSH/乱码、非法前置通道或超时连接，绝不打断主状态机；
/// - 当主状态机处于受保护态（`Authorized` / `AwaitingWirelessConfirm` 且未静默超时）时，
///   在独立任务内完整跑完轻量 Ch0 握手直至读到 Ch1 `ApplyConnectPermissionRequest`：
///   - `SameAccount` `token` 不匹配：直接回 `ApplyConnectPermissionResponse(err=-1, state_type=current)` 并关闭；
///   - 合法但非同一台头显：直接回 `ApplyConnectPermissionResponse(ok, state_type=Connected/Connecting)`（若再发 `ConnectRequest` 回 `RESULT_CODE_INVALID_PEER_CONNECT_STATE`）并关闭，零触碰当前会话；
///   - 已通过 Ch1 鉴权且确认为同一台头显重连：保留已完成的 Ch0 状态并将 `ApplyConnectPermissionRequest` 作为预读帧移交主状态机接管。
pub async fn probe_inbound_tcp_handshake(
    mut stream: TcpStream,
    peer_addr: SocketAddr,
    ctx: InboundProbeContext,
    timeout: Duration,
) -> Result<ProbedInboundTcp, String> {
    const MAX_PROBE_BUF_BYTES: usize = 64 * 1024;
    let probe_fut = async {
        let mut buf = BytesMut::with_capacity(4096);
        let mut tmp = [0u8; 4096];
        let mut prefetched_frames = Vec::with_capacity(2);
        let mut prc1_token = None;
        let mut saw_prc1 = false;
        let mut peer_service_id: Option<String> = None;
        let mut peer_device_id: Option<String> = None;
        let mut peer_hmd_name: Option<String> = None;
        let mut connection_id: Option<String> = None;
        let mut ch0_seq: u32 = 0;
        let mut pending_alloc_seq: Option<u32> = None;
        let mut named_switch_channels: Vec<(String, u8)> = Vec::new();
        let mut pico_connect_channel: Option<u8> = None;
        let mut reset_perm_sent = false;
        let mut rejected_busy_after_perm = false;

        let is_guarded = ctx.guarded_session.is_some();

        loop {
            while let Some(frame) = try_decode_mux_frame(&mut buf)
                .map_err(|err| format!("invalid mux frame during inbound probe: {err}"))?
            {
                match frame.channel {
                    CHANNEL_PREAMBLE => {
                        if saw_prc1 {
                            return Err("duplicate PRC1 preamble during inbound probe".to_owned());
                        }
                        let prc1 = Prc1Preamble::decode_from_mux(&frame)
                            .map_err(|err| format!("invalid PRC1 preamble: {err}"))?;
                        saw_prc1 = true;
                        prc1_token = Some(prc1.token);
                        if !is_guarded {
                            prefetched_frames.push(frame);
                        }
                    }
                    CHANNEL_CH0 => {
                        let pkt = Ch0Packet::decode(&frame.payload)
                            .map_err(|err| format!("invalid Ch0 packet during probe: {err}"))?;
                        match pkt {
                            Ch0Packet::Request {
                                cmd: CMD_KEEP_ALIVE,
                                seq,
                                ..
                            } => {
                                reply_probe_ch0_keepalive(
                                    &mut stream,
                                    &ctx.host_service_id,
                                    connection_id.as_deref().unwrap_or(""),
                                    seq,
                                )
                                .await?;
                            }
                            Ch0Packet::Request {
                                cmd: CMD_CLOCK_SYNC,
                                seq,
                                payload,
                            } => {
                                reply_probe_ch0_clock_sync(&mut stream, seq, payload.as_ref())
                                    .await?;
                            }
                            Ch0Packet::Request {
                                cmd: CMD_CONNECT_PEER_SERVICE,
                                seq,
                                payload,
                            } => {
                                let req = ConnectPeerServiceRequest::decode(payload.as_ref())
                                    .map_err(|err| {
                                        format!("invalid ConnectPeerServiceRequest: {err}")
                                    })?;
                                let req_sid = req
                                    .service_info
                                    .as_ref()
                                    .map(|s| s.service_id.trim())
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned);
                                let req_did = req
                                    .device_info
                                    .as_ref()
                                    .map(|d| d.device_id.trim())
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned);
                                let req_name = req
                                    .device_info
                                    .as_ref()
                                    .map(|d| d.device_name.trim())
                                    .filter(|s| !s.is_empty())
                                    .map(friendly_headset_name);
                                if req_sid.is_some() {
                                    peer_service_id = req_sid;
                                }
                                if req_did.is_some() {
                                    peer_device_id = req_did;
                                }
                                if req_name.is_some() {
                                    peer_hmd_name = req_name;
                                }
                                connection_id = Some(req.connection_id.clone());

                                if !is_guarded {
                                    prefetched_frames.push(frame);
                                    return Ok(ProbedInboundTcp {
                                        stream,
                                        peer_addr,
                                        prefetched_frames,
                                        leftover_buf: buf,
                                        prc1_token,
                                        peer_service_id,
                                        peer_device_id,
                                        ch1_permission_verified: false,
                                        pre_handshaked: None,
                                    });
                                }

                                // 受保护态：在独立预检任务内完成轻量 Ch0 握手，待 Ch1 鉴权后再决定是否移交主状态机
                                let resp = ConnectPeerServiceResponse {
                                    result: Some(RpcResult::success()),
                                    device_info: Some(build_host_device_info(&ctx.host_service_id)),
                                    service_info: Some(build_host_service_info(
                                        &ctx.host_service_id,
                                    )),
                                    connection_id: req.connection_id,
                                    session_token: req.session_token,
                                };
                                let resp_mux = build_connect_peer_service_response(seq, &resp)
                                    .encode_mux_frame()
                                    .map_err(|err| {
                                        format!("failed to encode probe ConnectPeerServiceResponse: {err}")
                                    })?;
                                write_probe_chunk(&mut stream, &resp_mux).await?;

                                ch0_seq = ch0_seq.wrapping_add(1).max(1);
                                let alloc_seq = ch0_seq;
                                pending_alloc_seq = Some(alloc_seq);
                                let alloc_mux = build_allocate_switch_channel_request(
                                    alloc_seq,
                                    SWITCH_NAME_PICO_CONNECT,
                                    u32::from(CHANNEL_DEFAULT_PICO_CONNECT),
                                )
                                .encode_mux_frame()
                                .map_err(|err| {
                                    format!(
                                        "failed to encode probe AllocateSwitchChannelRequest: {err}"
                                    )
                                })?;
                                write_probe_chunk(&mut stream, &alloc_mux).await?;
                            }
                            Ch0Packet::Request {
                                cmd: CMD_PROCESS_SERVICE_REQUEST,
                                seq,
                                payload,
                            } => {
                                let alloc = decode_allocate_switch_channel(payload.as_ref())
                                    .map_err(|err| {
                                        format!("invalid AllocateSwitchChannel: {err}")
                                    })?;
                                if !is_guarded {
                                    prefetched_frames.push(frame);
                                    return Ok(ProbedInboundTcp {
                                        stream,
                                        peer_addr,
                                        prefetched_frames,
                                        leftover_buf: buf,
                                        prc1_token,
                                        peer_service_id,
                                        peer_device_id,
                                        ch1_permission_verified: false,
                                        pre_handshaked: None,
                                    });
                                }
                                if let Ok(ch_u8) = u8::try_from(alloc.channel_id) {
                                    if alloc.service_name == SWITCH_NAME_PICO_CONNECT {
                                        pico_connect_channel = Some(ch_u8);
                                    }
                                    if !named_switch_channels
                                        .iter()
                                        .any(|(n, c)| n == &alloc.service_name && *c == ch_u8)
                                    {
                                        named_switch_channels
                                            .push((alloc.service_name.clone(), ch_u8));
                                    }
                                }
                                let alloc_resp = build_allocate_switch_channel_response(seq)
                                    .encode_mux_frame()
                                    .map_err(|err| {
                                        format!("failed to encode probe AllocateSwitchChannelResponse: {err}")
                                    })?;
                                write_probe_chunk(&mut stream, &alloc_resp).await?;

                                if let Some(ch1) = pico_connect_channel
                                    && !reset_perm_sent
                                {
                                    let reset = Ch1EventEnvelope::PreAuth(
                                        PreAuthCh1Event::ResetConnectPermission(
                                            ResetConnectPermissionEvent {
                                                reason: Some(RpcResult::new(
                                                    RESULT_CODE_INIT_CONNECT_PERMISSION,
                                                    "Init Connect Permission",
                                                )),
                                                state_type: PicoConnectState::Idle.as_i32(),
                                            },
                                        ),
                                    );
                                    let reset_mux = encode_ch1_mux_frame(ch1, &reset)
                                        .map_err(|err| {
                                            format!("failed to encode probe ResetConnectPermission: {err}")
                                        })?;
                                    write_probe_chunk(&mut stream, &reset_mux).await?;
                                    reset_perm_sent = true;
                                }
                            }
                            Ch0Packet::Response {
                                seq, error_code, ..
                            } if is_guarded => {
                                if error_code == 0 && pending_alloc_seq == Some(seq) {
                                    pending_alloc_seq = None;
                                    if pico_connect_channel.is_none() {
                                        pico_connect_channel = Some(CHANNEL_DEFAULT_PICO_CONNECT);
                                    }
                                    if !named_switch_channels
                                        .iter()
                                        .any(|(n, _)| n == SWITCH_NAME_PICO_CONNECT)
                                    {
                                        named_switch_channels.push((
                                            SWITCH_NAME_PICO_CONNECT.to_owned(),
                                            CHANNEL_DEFAULT_PICO_CONNECT,
                                        ));
                                    }
                                    if let Some(ch1) = pico_connect_channel
                                        && !reset_perm_sent
                                    {
                                        let reset = Ch1EventEnvelope::PreAuth(
                                            PreAuthCh1Event::ResetConnectPermission(
                                                ResetConnectPermissionEvent {
                                                    reason: Some(RpcResult::new(
                                                        RESULT_CODE_INIT_CONNECT_PERMISSION,
                                                        "Init Connect Permission",
                                                    )),
                                                    state_type: PicoConnectState::Idle.as_i32(),
                                                },
                                            ),
                                        );
                                        let reset_mux = encode_ch1_mux_frame(ch1, &reset)
                                            .map_err(|err| {
                                                format!("failed to encode probe ResetConnectPermission: {err}")
                                            })?;
                                        write_probe_chunk(&mut stream, &reset_mux).await?;
                                        reset_perm_sent = true;
                                    }
                                }
                            }
                            Ch0Packet::Notify { .. } if is_guarded => {}
                            other => {
                                return Err(format!(
                                    "unexpected Ch0 packet before handshake: {other:?}"
                                ));
                            }
                        }
                    }
                    ch if is_guarded && pico_connect_channel == Some(ch) => {
                        let guarded = ctx
                            .guarded_session
                            .as_ref()
                            .expect("guarded_session present");
                        let envelope = decode_ch1_event(&frame.payload)
                            .map_err(|err| format!("invalid Ch1 packet during probe: {err}"))?;
                        match envelope {
                            Ch1EventEnvelope::PreAuth(
                                PreAuthCh1Event::ApplyConnectPermissionRequest(req),
                            ) => {
                                if let Some(ref d) = req.device_info {
                                    let did = d.device_id.trim();
                                    if !did.is_empty() {
                                        peer_device_id = Some(did.to_owned());
                                    }
                                    let dname = d.device_name.trim();
                                    if !dname.is_empty() {
                                        peer_hmd_name = Some(friendly_headset_name(dname));
                                    }
                                }
                                let permitted = match ctx.connect_policy.verification_mode {
                                    VerificationMode::Guest => true,
                                    VerificationMode::SameAccount => ctx
                                        .connect_policy
                                        .account_user_id
                                        .as_deref()
                                        .is_some_and(|uid| !uid.is_empty() && req.token == uid),
                                };
                                let full_cfg = encode_full_wire_config_for_mode(
                                    &ctx.streaming_settings,
                                    &ctx.connect_policy,
                                    &[],
                                    false,
                                )
                                .unwrap_or_default();

                                if !permitted {
                                    let resp = Ch1EventEnvelope::PreAuth(
                                        PreAuthCh1Event::ApplyConnectPermissionResponse(Box::new(
                                            ApplyConnectPermissionResponse {
                                                result: Some(RpcResult::new(
                                                    -1,
                                                    "Account verification failed",
                                                )),
                                                external_device_info: Some(build_host_device_info(
                                                    &ctx.host_service_id,
                                                )),
                                                connection_type: ConnectionType::Tcp.as_i32(),
                                                state_type: guarded.state_type,
                                                app_info: Some(build_host_app_info_with_gpu(
                                                    ctx.host_gpu_name.as_deref(),
                                                )),
                                                config_json_string: full_cfg,
                                            },
                                        )),
                                    );
                                    if let Ok(mux) = encode_ch1_mux_frame(ch, &resp) {
                                        let _ = stream.write_all(&mux).await;
                                        let _ = stream.flush().await;
                                    }
                                    return Err(
                                        "inbound SameAccount token verification failed while session guarded"
                                            .to_owned(),
                                    );
                                }

                                let same_device = matches_guarded_peer_identity(
                                    guarded,
                                    peer_service_id.as_deref(),
                                    peer_device_id.as_deref(),
                                    prc1_token,
                                );
                                if same_device {
                                    // 同一台已通过 Ch1 鉴权的头显重连：移交主状态机恢复 Ch0 并重放本帧触发接管与清理
                                    prefetched_frames.push(frame);
                                    return Ok(ProbedInboundTcp {
                                        stream,
                                        peer_addr,
                                        prefetched_frames,
                                        leftover_buf: buf,
                                        prc1_token,
                                        peer_service_id: peer_service_id.clone(),
                                        peer_device_id: peer_device_id.clone(),
                                        ch1_permission_verified: true,
                                        pre_handshaked: Some(PreHandshakedInboundState {
                                            connection_id,
                                            peer_service_id,
                                            peer_device_id,
                                            peer_hmd_name,
                                            ch0_seq,
                                            named_switch_channels,
                                        }),
                                    });
                                }

                                // 其他来访头显：如实回报 Connected / Connecting 状态，绝不触碰主状态机
                                let resp = Ch1EventEnvelope::PreAuth(
                                    PreAuthCh1Event::ApplyConnectPermissionResponse(Box::new(
                                        ApplyConnectPermissionResponse {
                                            result: Some(RpcResult::success()),
                                            external_device_info: Some(build_host_device_info(
                                                &ctx.host_service_id,
                                            )),
                                            connection_type: ConnectionType::Tcp.as_i32(),
                                            state_type: guarded.state_type,
                                            app_info: Some(build_host_app_info_with_gpu(
                                                ctx.host_gpu_name.as_deref(),
                                            )),
                                            config_json_string: full_cfg,
                                        },
                                    )),
                                );
                                let mux = encode_ch1_mux_frame(ch, &resp).map_err(|err| {
                                    format!(
                                        "failed to encode busy ApplyConnectPermissionResponse: {err}"
                                    )
                                })?;
                                write_probe_chunk(&mut stream, &mux).await?;
                                let _ = stream.flush().await;
                                rejected_busy_after_perm = true;
                            }
                            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectRequest(req))
                                if rejected_busy_after_perm =>
                            {
                                let busy_resp =
                                    Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(
                                        Box::new(ConnectToExternalDeviceResponse {
                                            result: Some(RpcResult::new(
                                                RESULT_CODE_INVALID_PEER_CONNECT_STATE,
                                                "Invalid Peer PICO Connect State",
                                            )),
                                            hmd_device_info: req.hmd_device_info,
                                            external_device_info: Some(build_host_device_info(
                                                &ctx.host_service_id,
                                            )),
                                            connection_type: ConnectionType::Tcp.as_i32(),
                                            state_type: guarded.state_type,
                                            config_json_str: String::new(),
                                        }),
                                    ));
                                if let Ok(mux) = encode_ch1_mux_frame(ch, &busy_resp) {
                                    let _ = stream.write_all(&mux).await;
                                    let _ = stream.flush().await;
                                }
                                return Err(
                                    "rejected ConnectRequest from other peer while session is active/connecting"
                                        .to_owned(),
                                );
                            }
                            other => {
                                return Err(format!(
                                    "unexpected Ch1 event during guarded inbound probe: {other:?}"
                                ));
                            }
                        }
                    }
                    other => {
                        return Err(format!(
                            "unexpected channel 0x{other:02X} before Ch0 handshake"
                        ));
                    }
                }
            }

            if buf.len() >= MAX_PROBE_BUF_BYTES {
                return Err("inbound handshake probe buffer exceeded limit".to_owned());
            }
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|err| format!("TCP read error during inbound probe: {err}"))?;
            if n == 0 {
                return Err("TCP EOF before Ch0 handshake completed".to_owned());
            }
            buf.extend_from_slice(&tmp[..n]);
        }
    };

    tokio::time::timeout(timeout, probe_fut)
        .await
        .map_err(|_| format!("inbound handshake probe timed out after {timeout:?}"))?
}
