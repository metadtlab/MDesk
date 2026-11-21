use bytes::BytesMut;
use futures::{SinkExt, StreamExt};
use hbb_common::{sodiumoxide::crypto::secretbox::Key, tcp::Encrypt, websocket::WsFramedStream};
use std::{io::ErrorKind, time::Duration};
use tokio::{net::TcpListener, net::TcpStream, time::timeout};
use tokio_tungstenite::{
    tungstenite::protocol::{Message, Role},
    WebSocketStream,
};

const DEADLINE: Duration = Duration::from_secs(5);

async fn pair() -> (WsFramedStream, WebSocketStream<TcpStream>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (client, server) = timeout(DEADLINE, async {
        tokio::join!(TcpStream::connect(addr), listener.accept())
    })
    .await
    .expect("loopback connection timed out");
    (
        WsFramedStream::from_tcp_stream(client.unwrap(), addr)
            .await
            .unwrap(),
        WebSocketStream::from_raw_socket(server.unwrap().0, Role::Server, None).await,
    )
}

fn key() -> Key {
    Key([0x42; 32])
}

async fn receive(client: &mut WsFramedStream) -> std::io::Result<BytesMut> {
    timeout(DEADLINE, client.next())
        .await
        .expect("receive timed out")
        .expect("unexpected connection close")
}

async fn send(server: &mut WebSocketStream<TcpStream>, frame: Message) {
    timeout(DEADLINE, server.send(frame))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn secured_stream_rejects_text_without_consuming_binary_nonce() {
    let (mut client, mut server) = pair().await;
    client.set_key(key());
    let mut cipher = Encrypt::new(key());
    for text in ["plaintext", ""] {
        send(&mut server, Message::Text(text.into())).await;
        let error = receive(&mut client).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }
    // A rejected Text frame must never enter the secretbox nonce sequence.
    send(
        &mut server,
        Message::Binary(cipher.enc(b"encrypted").into()),
    )
    .await;
    assert_eq!(receive(&mut client).await.unwrap().as_ref(), b"encrypted");
}

#[tokio::test]
async fn unsecured_handshake_frames_still_work_before_key_installation() {
    let (mut client, mut server) = pair().await;
    send(&mut server, Message::Text("handshake-text".into())).await;
    assert_eq!(
        receive(&mut client).await.unwrap().as_ref(),
        b"handshake-text"
    );
    send(
        &mut server,
        Message::Binary(b"handshake-binary".to_vec().into()),
    )
    .await;
    assert_eq!(
        receive(&mut client).await.unwrap().as_ref(),
        b"handshake-binary"
    );

    client.set_key(key());
    let mut cipher = Encrypt::new(key());
    send(
        &mut server,
        Message::Binary(cipher.enc(b"first-secured").into()),
    )
    .await;
    assert_eq!(
        receive(&mut client).await.unwrap().as_ref(),
        b"first-secured"
    );
    send(&mut server, Message::Text("no-downgrade".into())).await;
    assert_eq!(
        receive(&mut client).await.unwrap_err().kind(),
        ErrorKind::InvalidData
    );
}

#[tokio::test]
async fn secured_binary_round_trip_preserves_both_nonce_sequences() {
    let (mut client, mut server) = pair().await;
    client.set_key(key());
    let mut cipher = Encrypt::new(key());
    for payload in [
        b"login".to_vec(),
        vec![0xa5; 64 * 1024],
        b"reconnect".to_vec(),
    ] {
        timeout(DEADLINE, client.send_raw(payload.clone()))
            .await
            .unwrap()
            .unwrap();
        let frame = timeout(DEADLINE, server.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let Message::Binary(encrypted) = frame else {
            panic!("application data must use Binary frames");
        };
        let mut decoded = BytesMut::from(encrypted.as_ref());
        cipher.dec(&mut decoded).unwrap();
        assert_eq!(decoded.as_ref(), payload.as_slice());
        send(&mut server, Message::Binary(cipher.enc(&payload).into())).await;
        assert_eq!(
            receive(&mut client).await.unwrap().as_ref(),
            payload.as_slice()
        );
    }
}

#[tokio::test]
async fn secured_stream_rejects_tampered_binary() {
    let (mut client, mut server) = pair().await;
    client.set_key(key());
    let mut encrypted = Encrypt::new(key()).enc(b"authenticated payload");
    encrypted[0] ^= 1;
    send(&mut server, Message::Binary(encrypted.into())).await;
    assert!(receive(&mut client).await.is_err());
}

#[tokio::test]
async fn secured_control_frames_do_not_break_application_traffic() {
    let (mut client, mut server) = pair().await;
    client.set_key(key());
    let mut cipher = Encrypt::new(key());
    send(&mut server, Message::Ping(b"keepalive".to_vec().into())).await;
    send(&mut server, Message::Pong(b"keepalive".to_vec().into())).await;
    send(
        &mut server,
        Message::Binary(cipher.enc(b"after-ping").into()),
    )
    .await;
    assert_eq!(receive(&mut client).await.unwrap().as_ref(), b"after-ping");
    send(&mut server, Message::Close(None)).await;
    assert!(timeout(DEADLINE, client.next()).await.unwrap().is_none());
}

#[tokio::test]
async fn explicit_raw_mode_preserves_existing_port_forward_behavior() {
    let (mut client, mut server) = pair().await;
    client.set_key(key());
    client.set_raw();
    assert!(!client.is_secured());
    send(&mut server, Message::Text("raw-text".into())).await;
    assert_eq!(receive(&mut client).await.unwrap().as_ref(), b"raw-text");
    send(&mut server, Message::Binary(b"raw-binary".to_vec().into())).await;
    assert_eq!(receive(&mut client).await.unwrap().as_ref(), b"raw-binary");
}
