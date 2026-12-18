use pico_protocol::ch0::{SWITCH_NAME_PDC, SWITCH_NAME_PICO_CONNECT};
use pico_protocol::frame::{CHANNEL_CH0, CHANNEL_PREAMBLE};

/// 阶段 1 实测头显侧默认保留给 `"PDC"` 的通道号（若头显通过 `AllocateSwitchChannelEvent` 宣告了其他通道号，
/// 也会同步登记进 `reserved_channels`；动态分配媒体通道时永不与 `"PDC"` 冲突）。
pub const DEFAULT_PDC_RESERVED_CHANNEL: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MediaChannelRole {
    /// 阶段 2 头显麦克风上行入站通道（`AudioTrack[1], dir=Recv`，标准握手为 PC 本地 `ch=3`）。
    /// 承载头显以 100 Hz 发送的 `1,920 B` 48kHz s16le 立体声 PCM 麦克风上行帧，
    /// 严禁路由至宿主机扬声器播放后端。
    HeadsetMicInbound,
    VideoStream,
    /// 阶段 2 视频轨逆向反馈通道（接收头显发来的 2 字节 `0xbd 0x01` 按需 IDR 请求），
    /// 参数为视频轨索引（`0` = 主屏 / VR 左眼，`1` = 第 1 虚拟屏 / VR 右眼，`2..` = 其余扩展虚拟屏）。
    VideoFeedback(u8),
    TrackingStream,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelRoute {
    DropUnregistered,
    Preamble,
    Ch0Control,
    PicoConnectControl,
    ReservedPeerOwned,
    AuthorizedMedia(MediaChannelRole),
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ChannelBindError {
    #[error(
        "channel 0x{0:02X} is reserved by low-level transport and cannot be bound as media channel"
    )]
    FixedControlChannel(u8),

    #[error("channel 0x{0:02X} is already bound to PICOConnect control channel")]
    ConflictsWithPicoConnect(u8),

    #[error("channel 0x{0:02X} is reserved by headset (e.g. PDC) and cannot be rebound")]
    ConflictsWithReservedPeerChannel(u8),

    #[error("channel 0x{0:02X} is already occupied by another media role")]
    ConflictsWithExistingMediaChannel(u8),

    #[error("no available dynamic media channel ID left to allocate")]
    NoAvailableChannel,
}

/// 传输层两级动态通道门禁表。
///
/// - 建表初期（Ch0 握手完成前）仅放行 `0xFE`（`PRC1`）与 `0x00`（`Ch0`），严格丢弃其余一切通道；
/// - 建表即登记 `"PDC"` 为保留服务名（默认预留 ch=2，并在收到头显 `AllocateSwitchChannelEvent("PDC", ch)` 时登记实际通道号）；
/// - 仅在进入 `Authorized` 态后允许动态分配或绑定媒体通道，绝不硬编码音频通道号与 `"PDC"` 冲突。
#[derive(Clone, Debug)]
pub struct ChannelTable {
    pico_connect_channel: Option<u8>,
    pdc_channel: Option<u8>,
    reserved_channels: [bool; 256],
    media_channels: [Option<MediaChannelRole>; 256],
    ch0_handshake_complete: bool,
}

impl Default for ChannelTable {
    fn default() -> Self {
        Self::new_tcp_initial()
    }
}

impl ChannelTable {
    /// TCP 刚建连时的初始状态：仅放行 `0xFE`（`PRC1`）与 `0x00`（`Ch0`）。
    ///
    /// 内建 `"PDC"` 为保留服务名，在 Ch0 握手完成登记控制通道前，除 `0x00` / `0xFE` 外全部丢弃。
    pub const fn new_tcp_initial() -> Self {
        Self {
            pico_connect_channel: None,
            pdc_channel: None,
            reserved_channels: [false; 256],
            media_channels: [None; 256],
            ch0_handshake_complete: false,
        }
    }

    /// 建表即内置 `"PDC"` 为保留服务名，便于调用方核验保留策略。
    pub fn is_reserved_service_name(service_name: &str) -> bool {
        service_name == SWITCH_NAME_PDC
    }

    pub const fn is_ch0_handshake_complete(&self) -> bool {
        self.ch0_handshake_complete
    }

    pub const fn pico_connect_channel(&self) -> Option<u8> {
        self.pico_connect_channel
    }

    pub const fn pdc_channel(&self) -> Option<u8> {
        self.pdc_channel
    }

    pub fn is_reserved_channel(&self, channel: u8) -> bool {
        self.reserved_channels[channel as usize]
    }

    pub fn channel_for_role(&self, role: MediaChannelRole) -> Option<u8> {
        self.media_channels
            .iter()
            .position(|entry| *entry == Some(role))
            .map(|idx| idx as u8)
    }

    /// 登记头显或本端通过 Ch0 `AllocateSwitchChannelEvent` 协商出的命名通道。
    pub fn register_named_switch_channel(
        &mut self,
        service_name: &str,
        channel: u8,
    ) -> Result<(), ChannelBindError> {
        if channel == CHANNEL_CH0 || channel == CHANNEL_PREAMBLE {
            return Err(ChannelBindError::FixedControlChannel(channel));
        }
        if service_name == SWITCH_NAME_PICO_CONNECT {
            self.pico_connect_channel = Some(channel);
            self.ch0_handshake_complete = true;
            // 若尚未显式收到头显的 PDC 分配，默认将 ch=2 预留给 PDC（除非 PICOConnect 自身就占了 2）
            if self.pdc_channel.is_none() && channel != DEFAULT_PDC_RESERVED_CHANNEL {
                self.reserved_channels[DEFAULT_PDC_RESERVED_CHANNEL as usize] = true;
            }
            return Ok(());
        }
        if self.pico_connect_channel == Some(channel) {
            return Err(ChannelBindError::ConflictsWithPicoConnect(channel));
        }
        if service_name == SWITCH_NAME_PDC {
            // 如果之前预留了默认 ch=2 且头显实际分配了其他通道，保持新旧不冲突：登记实际通道
            self.pdc_channel = Some(channel);
        }
        self.reserved_channels[channel as usize] = true;
        // 若此前误把该通道分配给了媒体流，立刻清除，确保 PDC 优先保留
        self.media_channels[channel as usize] = None;
        Ok(())
    }

    pub fn register_switch_control(
        &mut self,
        pico_connect_channel: u8,
        peer_reserved_channels: &[u8],
    ) -> Result<(), ChannelBindError> {
        if pico_connect_channel == CHANNEL_CH0 || pico_connect_channel == CHANNEL_PREAMBLE {
            return Err(ChannelBindError::FixedControlChannel(pico_connect_channel));
        }
        self.pico_connect_channel = Some(pico_connect_channel);
        self.ch0_handshake_complete = true;
        for &ch in peer_reserved_channels {
            if ch != CHANNEL_CH0 && ch != CHANNEL_PREAMBLE && ch != pico_connect_channel {
                self.reserved_channels[ch as usize] = true;
                if self.pdc_channel.is_none() {
                    self.pdc_channel = Some(ch);
                }
            }
        }
        // 即使调用方传空切片，也默认把 PDC 的默认通道号纳入保留集合避免与音频冲突
        if peer_reserved_channels.is_empty()
            && self.pdc_channel.is_none()
            && pico_connect_channel != DEFAULT_PDC_RESERVED_CHANNEL
        {
            self.reserved_channels[DEFAULT_PDC_RESERVED_CHANNEL as usize] = true;
        }
        Ok(())
    }

    pub fn bind_authorized_media_channel(
        &mut self,
        channel: u8,
        role: MediaChannelRole,
    ) -> Result<(), ChannelBindError> {
        if channel == CHANNEL_CH0 || channel == CHANNEL_PREAMBLE {
            return Err(ChannelBindError::FixedControlChannel(channel));
        }
        if self.pico_connect_channel == Some(channel) {
            return Err(ChannelBindError::ConflictsWithPicoConnect(channel));
        }
        if self.reserved_channels[channel as usize] {
            return Err(ChannelBindError::ConflictsWithReservedPeerChannel(channel));
        }
        if let Some(existing) = self.media_channels[channel as usize]
            && existing != role
        {
            return Err(ChannelBindError::ConflictsWithExistingMediaChannel(channel));
        }
        self.media_channels[channel as usize] = Some(role);
        Ok(())
    }

    /// 动态为指定媒体角色分配不冲突的通道号（严格避开 Ch0、0xFE、PICOConnect、`"PDC"` 及所有已保留/已占用通道）。
    pub fn allocate_authorized_media_channel(
        &mut self,
        role: MediaChannelRole,
    ) -> Result<u8, ChannelBindError> {
        if let Some(existing) = self.channel_for_role(role) {
            return Ok(existing);
        }
        for ch in 1u8..=253u8 {
            if ch == CHANNEL_CH0 || ch == CHANNEL_PREAMBLE {
                continue;
            }
            if self.pico_connect_channel == Some(ch) {
                continue;
            }
            if self.reserved_channels[ch as usize] {
                continue;
            }
            if self.pdc_channel.is_none() && ch == DEFAULT_PDC_RESERVED_CHANNEL {
                continue;
            }
            if self.media_channels[ch as usize].is_some() {
                continue;
            }
            self.media_channels[ch as usize] = Some(role);
            return Ok(ch);
        }
        Err(ChannelBindError::NoAvailableChannel)
    }

    /// 为仅出站单向通道（如阶段 2 `AudioTrack[0], dir=Send`）挑选 PC 本地槽位号：
    /// - 不写入入站 `media_channels`，保持入站 `"PDC"` 门禁分类不被破坏；
    /// - 在标准握手（`PICOConnect=1, PDC=2`）下优先返回与实机一致的 `preferred`（`2`），
    ///   前提是该槽位既非 `0`/`0xFE`/`PICOConnect`，也未被已分配的入站媒体通道占用；
    /// - 若首选槽位冲突，则按低通道号优先避开 `0`、`0xFE`、`PICOConnect`、对端保留通道与入站媒体通道。
    pub fn suggest_outbound_only_channel(&self, preferred: u8) -> Result<u8, ChannelBindError> {
        let is_usable = |ch: u8, allow_reserved_preferred: bool| -> bool {
            if ch == CHANNEL_CH0 || ch == CHANNEL_PREAMBLE || ch == u8::MAX {
                return false;
            }
            if self.pico_connect_channel == Some(ch) {
                return false;
            }
            if self.media_channels[ch as usize].is_some() {
                return false;
            }
            if !allow_reserved_preferred && self.reserved_channels[ch as usize] {
                return false;
            }
            true
        };
        if is_usable(preferred, true) {
            return Ok(preferred);
        }
        for ch in 1u8..=253u8 {
            if is_usable(ch, false) {
                return Ok(ch);
            }
        }
        Err(ChannelBindError::NoAvailableChannel)
    }

    pub fn unbind_all_media_channels(&mut self) {
        self.media_channels = [None; 256];
    }

    /// 将 `other` 中已分配的入站媒体通道并入当前表（保留现有旧入站通道直到对端 `SetStreamingSessionParamResponse` 确认切轨）。
    pub fn merge_media_channels_from(&mut self, other: &Self) {
        for ch in 0..256 {
            if let Some(role) = other.media_channels[ch]
                && ch != usize::from(CHANNEL_CH0)
                && ch != usize::from(CHANNEL_PREAMBLE)
                && self.pico_connect_channel.map(usize::from) != Some(ch)
                && !self.reserved_channels[ch]
            {
                self.media_channels[ch] = Some(role);
            }
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new_tcp_initial();
    }

    pub fn classify(&self, channel: u8) -> ChannelRoute {
        if channel == CHANNEL_PREAMBLE {
            return ChannelRoute::Preamble;
        }
        if channel == CHANNEL_CH0 {
            return ChannelRoute::Ch0Control;
        }
        if !self.ch0_handshake_complete {
            return ChannelRoute::DropUnregistered;
        }
        if self.pico_connect_channel == Some(channel) {
            return ChannelRoute::PicoConnectControl;
        }
        if self.reserved_channels[channel as usize] {
            return ChannelRoute::ReservedPeerOwned;
        }
        if let Some(role) = self.media_channels[channel as usize] {
            return ChannelRoute::AuthorizedMedia(role);
        }
        ChannelRoute::DropUnregistered
    }
}
