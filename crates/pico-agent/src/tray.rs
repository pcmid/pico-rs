use std::fmt;

use ksni::menu::StandardItem;
use ksni::{Handle, MenuItem, OfflineReason, ToolTip, Tray, TrayMethods};
use pico_ipc::control::{ConnectionStateView, DaemonStateView, UiLocale};
use tokio::sync::mpsc;

/// User action triggered from system tray menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    OpenGui,
    Disconnect,
    Quit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayMenuItem {
    pub id: &'static str,
    pub label: String,
    pub enabled: bool,
    pub action: Option<TrayAction>,
}

/// Static localized labels for the system tray menu (compile-time exhaustive across locales).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrayStrings {
    pub app_title: &'static str,
    pub status_waiting: &'static str,
    pub status_handshaking: &'static str,
    pub status_ch1_idle: &'static str,
    pub endpoint_initializing: &'static str,
    pub open_gui: &'static str,
    pub reject_wireless: &'static str,
    pub disconnect: &'static str,
    pub quit: &'static str,
}

impl TrayStrings {
    pub const fn for_locale(locale: UiLocale) -> Self {
        match locale {
            UiLocale::ZhCn => Self {
                app_title: "PICO 互联",
                status_waiting: "状态：等待头显接入",
                status_handshaking: "状态：正在建立控制通道",
                status_ch1_idle: "状态：TCP 空闲保活（未串流）",
                endpoint_initializing: "本机直连地址：监听初始化中",
                open_gui: "打开 PICO 互联",
                reject_wireless: "拒绝无线连接",
                disconnect: "断开连接",
                quit: "退出 PICO 互联",
            },
            UiLocale::En => Self {
                app_title: "PICO Connect",
                status_waiting: "Status: Waiting for headset",
                status_handshaking: "Status: Establishing control channel",
                status_ch1_idle: "Status: TCP keep-alive idle (not streaming)",
                endpoint_initializing: "Local direct endpoint: Initializing listener",
                open_gui: "Open PICO Connect",
                reject_wireless: "Reject Wireless Connection",
                disconnect: "Disconnect",
                quit: "Quit PICO Connect",
            },
        }
    }

    pub fn format_awaiting_wireless(
        locale: UiLocale,
        hmd_name: &str,
        remaining_secs: u64,
    ) -> String {
        match locale {
            UiLocale::ZhCn => {
                format!("状态：等待无线确认（{hmd_name} / 剩余 {remaining_secs}s）")
            }
            UiLocale::En => {
                format!(
                    "Status: Awaiting wireless confirmation ({hmd_name} / {remaining_secs}s left)"
                )
            }
        }
    }

    pub fn format_connected(locale: UiLocale, hmd_name: &str, peer_ip: &str) -> String {
        match locale {
            UiLocale::ZhCn => format!("状态：已连接 {hmd_name}（{peer_ip}）"),
            UiLocale::En => format!("Status: Connected to {hmd_name} ({peer_ip})"),
        }
    }

    pub fn format_endpoint(locale: UiLocale, endpoint: &str) -> String {
        match locale {
            UiLocale::ZhCn => format!("本机直连地址：{endpoint}"),
            UiLocale::En => format!("Local direct endpoint: {endpoint}"),
        }
    }
}

/// Rendered tray menu snapshot (`disconnect` item `enabled` strictly mirrors `DaemonStateView.disconnect_enabled`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayMenuSnapshot {
    pub locale: UiLocale,
    pub title: String,
    pub tooltip: String,
    pub status_label: String,
    pub endpoint_label: String,
    pub disconnect_enabled: bool,
    pub items: Vec<TrayMenuItem>,
}

impl TrayMenuSnapshot {
    pub fn from_state(state: &DaemonStateView) -> Self {
        Self::from_state_with_locale(state, state.ui_language.resolve_system())
    }

    pub fn from_state_with_locale(state: &DaemonStateView, locale: UiLocale) -> Self {
        let s = TrayStrings::for_locale(locale);
        let status_label = match &state.connection_state {
            ConnectionStateView::Disconnected => s.status_waiting.to_owned(),
            ConnectionStateView::HandshakingCh0 => s.status_handshaking.to_owned(),
            ConnectionStateView::Ch1Idle => s.status_ch1_idle.to_owned(),
            ConnectionStateView::AwaitingWirelessConfirm(pending) => {
                TrayStrings::format_awaiting_wireless(
                    locale,
                    &pending.hmd_name,
                    pending.remaining_ms.div_ceil(1_000),
                )
            }
            ConnectionStateView::Authorized(session) => {
                TrayStrings::format_connected(locale, &session.hmd_name, &session.peer_ip)
            }
        };

        let endpoint_label = match &state.manual_detect_endpoint {
            Some(ep) => TrayStrings::format_endpoint(locale, ep),
            None => s.endpoint_initializing.to_owned(),
        };

        let disconnect_enabled = state.disconnect_enabled;

        let items = vec![
            TrayMenuItem {
                id: "status",
                label: status_label.clone(),
                enabled: false,
                action: None,
            },
            TrayMenuItem {
                id: "endpoint",
                label: endpoint_label.clone(),
                enabled: false,
                action: None,
            },
            TrayMenuItem {
                id: "open_gui",
                label: s.open_gui.to_owned(),
                enabled: true,
                action: Some(TrayAction::OpenGui),
            },
            TrayMenuItem {
                id: "disconnect",
                label: if matches!(
                    state.connection_state,
                    ConnectionStateView::AwaitingWirelessConfirm(_)
                ) {
                    s.reject_wireless.to_owned()
                } else {
                    s.disconnect.to_owned()
                },
                enabled: disconnect_enabled,
                action: Some(TrayAction::Disconnect),
            },
            TrayMenuItem {
                id: "quit",
                label: s.quit.to_owned(),
                enabled: true,
                action: Some(TrayAction::Quit),
            },
        ];

        let tooltip = format!("{} | {status_label} | {endpoint_label}", s.app_title);

        Self {
            locale,
            title: s.app_title.to_owned(),
            tooltip,
            status_label,
            endpoint_label,
            disconnect_enabled,
            items,
        }
    }

    pub fn disconnect_item(&self) -> Option<&TrayMenuItem> {
        self.items.iter().find(|item| item.id == "disconnect")
    }
}

/// Real `ksni::Tray` implementation mapping `TrayMenuSnapshot` to StatusNotifierItem.
#[derive(Clone, Debug)]
pub struct PicoAgentKsniTray {
    snapshot: TrayMenuSnapshot,
    action_tx: Option<mpsc::Sender<TrayAction>>,
}

impl PicoAgentKsniTray {
    pub fn new(snapshot: TrayMenuSnapshot, action_tx: Option<mpsc::Sender<TrayAction>>) -> Self {
        Self {
            snapshot,
            action_tx,
        }
    }

    pub fn set_snapshot(&mut self, snapshot: TrayMenuSnapshot) {
        self.snapshot = snapshot;
    }

    pub fn snapshot(&self) -> &TrayMenuSnapshot {
        &self.snapshot
    }

    fn emit_action(&self, action: TrayAction) {
        if let Some(tx) = &self.action_tx {
            let _ = tx.try_send(action);
        }
    }

    pub fn build_ksni_menu(&self) -> Vec<MenuItem<Self>> {
        let mut out = Vec::with_capacity(self.snapshot.items.len() + 1);
        for item in &self.snapshot.items {
            if item.id == "open_gui" {
                out.push(MenuItem::Separator);
            }
            let action = item.action;
            out.push(MenuItem::Standard(StandardItem {
                label: item.label.clone(),
                enabled: item.enabled,
                activate: Box::new(move |tray: &mut Self| {
                    if let Some(act) = action {
                        tray.emit_action(act);
                    }
                }),
                ..Default::default()
            }));
        }
        out
    }
}

impl Tray for PicoAgentKsniTray {
    fn id(&self) -> String {
        "pico-agent".to_owned()
    }

    fn title(&self) -> String {
        self.snapshot.title.clone()
    }

    fn icon_name(&self) -> String {
        "network-wireless".to_owned()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            icon_name: "network-wireless".to_owned(),
            icon_pixmap: Vec::new(),
            title: self.snapshot.title.clone(),
            description: self.snapshot.tooltip.clone(),
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.emit_action(TrayAction::OpenGui);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        self.build_ksni_menu()
    }

    fn watcher_offline(&self, reason: OfflineReason) -> bool {
        tracing::info!(
            ?reason,
            "D-Bus StatusNotifierWatcher offline; tray continues in degraded mode"
        );
        false
    }
}

/// Tray backend abstraction (`ksni` in production; in-memory mock in tests).
pub trait TrayBackend: Send + fmt::Debug {
    fn is_host_registered(&self) -> bool;
    fn update_menu(&mut self, snapshot: &TrayMenuSnapshot);
}

/// `ksni` runtime backend with graceful degradation when no D-Bus tray host exists.
pub struct KsniTrayBackend {
    handle: Option<Handle<PicoAgentKsniTray>>,
    last_snapshot: TrayMenuSnapshot,
}

impl fmt::Debug for KsniTrayBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KsniTrayBackend")
            .field("host_registered", &self.handle.is_some())
            .field("last_snapshot", &self.last_snapshot)
            .finish()
    }
}

impl KsniTrayBackend {
    pub fn degraded(initial_snapshot: TrayMenuSnapshot) -> Self {
        Self {
            handle: None,
            last_snapshot: initial_snapshot,
        }
    }

    pub async fn spawn_or_degrade(
        initial_snapshot: TrayMenuSnapshot,
        action_tx: mpsc::Sender<TrayAction>,
    ) -> Self {
        let tray = PicoAgentKsniTray::new(initial_snapshot.clone(), Some(action_tx));
        match tray.spawn().await {
            Ok(handle) => {
                tracing::info!("ksni system tray registered with StatusNotifierWatcher");
                Self {
                    handle: Some(handle),
                    last_snapshot: initial_snapshot,
                }
            }
            Err(err) => {
                tracing::info!(
                    ?err,
                    "no usable D-Bus tray host detected; ksni system tray degraded gracefully"
                );
                Self {
                    handle: None,
                    last_snapshot: initial_snapshot,
                }
            }
        }
    }

    pub fn last_snapshot(&self) -> &TrayMenuSnapshot {
        &self.last_snapshot
    }
}

impl Drop for KsniTrayBackend {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            drop(handle.shutdown());
        }
    }
}

impl TrayBackend for KsniTrayBackend {
    fn is_host_registered(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| !h.is_closed())
    }

    fn update_menu(&mut self, snapshot: &TrayMenuSnapshot) {
        self.last_snapshot = snapshot.clone();
        if let Some(handle) = self.handle.clone() {
            let snap = snapshot.clone();
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    let _ = handle
                        .update(move |tray| {
                            tray.set_snapshot(snap);
                        })
                        .await;
                });
            }
        }
    }
}

/// System tray controller syncing `DaemonStateView` changes to the active tray menu snapshot.
#[derive(Debug)]
pub struct TrayController {
    backend: Box<dyn TrayBackend>,
    current: TrayMenuSnapshot,
}

impl TrayController {
    pub fn new(backend: Box<dyn TrayBackend>, initial_state: &DaemonStateView) -> Self {
        let mut backend = backend;
        let current = TrayMenuSnapshot::from_state(initial_state);
        backend.update_menu(&current);
        Self { backend, current }
    }

    pub fn sync_state(&mut self, state: &DaemonStateView) -> &TrayMenuSnapshot {
        let next = TrayMenuSnapshot::from_state(state);
        if next != self.current {
            self.current = next;
            self.backend.update_menu(&self.current);
        }
        &self.current
    }

    pub fn current_snapshot(&self) -> &TrayMenuSnapshot {
        &self.current
    }

    pub fn is_host_registered(&self) -> bool {
        self.backend.is_host_registered()
    }
}
