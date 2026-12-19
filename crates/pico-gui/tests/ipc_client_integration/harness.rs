use std::time::Duration;

use bytes::BytesMut;
use pico_gui::ipc_client::ControlLinkStatus;
use pico_ipc::control::{
    ControlClientMessage, ControlServerMessage, encode_control_frame, try_decode_control_frame,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

pub(crate) async fn recv_client_msg(
    stream: &mut UnixStream,
    buf: &mut BytesMut,
) -> ControlClientMessage {
    loop {
        if let Some(msg) = try_decode_control_frame::<ControlClientMessage>(buf).unwrap() {
            return msg;
        }
        let n = stream.read_buf(buf).await.unwrap();
        assert!(n > 0, "模拟服务端读取客户端消息时意外遇到 EOF");
    }
}

pub(crate) async fn send_server_msg(stream: &mut UnixStream, msg: &ControlServerMessage) {
    let bytes = encode_control_frame(msg).unwrap();
    stream.write_all(&bytes).await.unwrap();
    stream.flush().await.unwrap();
}

pub(crate) async fn wait_until_connected(
    link_rx: &mut tokio::sync::watch::Receiver<ControlLinkStatus>,
) -> ControlLinkStatus {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let current = link_rx.borrow().clone();
            if current.is_connected() {
                return current;
            }
            link_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("等待连接建立超时")
}

pub(crate) async fn wait_until_offline(
    link_rx: &mut tokio::sync::watch::Receiver<ControlLinkStatus>,
) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let current = link_rx.borrow().clone();
            if matches!(current, ControlLinkStatus::OfflineReconnecting { .. }) {
                return;
            }
            link_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("等待断线进入重连状态超时")
}
