// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 ddavef/KinteLiX retouched-server

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use retouched_server::webrtc_bridge::{RegistryWatch, WebRTCBridge};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;
use webrtc::api::APIBuilder;
use webrtc::data_channel::RTCDataChannel;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;

const PATIENCE: Duration = Duration::from_secs(10);
const AT_ONCE: Duration = Duration::from_secs(1);

struct Browser {
    pc: RTCPeerConnection,
    registry: Arc<RTCDataChannel>,
    _game: Arc<RTCDataChannel>,
    from_game: mpsc::UnboundedReceiver<Vec<u8>>,
    game_port: u16,
}

impl Browser {
    /// Opens the same channels as Retouched Web and waits for its game port.
    async fn open(bridge_port: u16) -> Self {
        let pc = APIBuilder::new()
            .build()
            .new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap();
        let registry = pc.create_data_channel("registry", None).await.unwrap();
        let game = pc.create_data_channel("game", None).await.unwrap();
        let (assigned_tx, mut assigned) = mpsc::unbounded_channel();
        registry.on_message(Box::new(move |msg| {
            if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&msg.data)
                && let Some(port) = json["port"].as_u64()
            {
                let _ = assigned_tx.send(port as u16);
            }
            Box::pin(async {})
        }));

        let (from_game_tx, from_game) = mpsc::unbounded_channel();
        game.on_message(Box::new(move |msg| {
            let _ = from_game_tx.send(msg.data.to_vec());
            Box::pin(async {})
        }));

        let offer = pc.create_offer(None).await.unwrap();
        let mut gathered = pc.gathering_complete_promise().await;
        pc.set_local_description(offer).await.unwrap();
        let _ = gathered.recv().await;
        let offer = pc.local_description().await.unwrap();

        let answer: serde_json::Value = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap()
            .post(format!("https://127.0.0.1:{bridge_port}/offer"))
            .json(&serde_json::json!({ "sdp": offer.sdp, "type": "offer" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let answer = RTCSessionDescription::answer(answer["sdp"].as_str().unwrap().into()).unwrap();
        pc.set_remote_description(answer).await.unwrap();

        let game_port = timeout(PATIENCE, assigned.recv())
            .await
            .expect("no game port was assigned")
            .unwrap();
        Self {
            pc,
            registry,
            _game: game,
            from_game,
            game_port,
        }
    }
}

async fn start_bridge(registry: &TcpListener, cert_dir: &Path) -> u16 {
    let _ = rustls::crypto::ring::default_provider().install_default();
    retouched_server::cert_gen::ensure_cert(cert_dir, "127.0.0.1").unwrap();
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    WebRTCBridge::start(
        port,
        registry.local_addr().unwrap().to_string(),
        0,
        "127.0.0.1".into(),
        cert_dir,
        RegistryWatch::Elsewhere,
        Duration::from_secs(1),
    )
    .await
    .unwrap();
    for _ in 0..200 {
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return port;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the bridge never started listening");
}

async fn hangs_up(stream: &mut TcpStream) {
    let mut buf = [0u8; 4096];
    while matches!(stream.read(&mut buf).await, Ok(n) if n > 0) {}
}

async fn stops_listening(port: u16) {
    while TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_game_that_breaks_off_is_reported_like_one_that_closes() {
    let certs = std::env::temp_dir().join(format!("retouched-breaks-{}", std::process::id()));
    let registry = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bridge = start_bridge(&registry, &certs).await;
    let mut browser = Browser::open(bridge).await;

    for abruptly in [false, true] {
        let mut game = TcpStream::connect(("127.0.0.1", browser.game_port))
            .await
            .unwrap();
        game.write_all(b"hi").await.unwrap();
        let heard = timeout(PATIENCE, browser.from_game.recv()).await.unwrap();
        assert_eq!(heard.unwrap(), b"hi");
        if abruptly {
            game.set_zero_linger().unwrap();
        }
        drop(game);
        let heard = timeout(AT_ONCE, browser.from_game.recv())
            .await
            .expect("the browser was not told");
        assert_eq!(heard.unwrap(), br#"{"type":"game_closed"}"#);
    }

    let _ = std::fs::remove_dir_all(certs);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_that_leaves_is_let_go_at_once() {
    let certs = std::env::temp_dir().join(format!("retouched-leaves-{}", std::process::id()));
    let registry = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bridge = start_bridge(&registry, &certs).await;

    let browser = Browser::open(bridge).await;
    let (mut link, _) = registry.accept().await.unwrap();
    browser.registry.close().await.unwrap();
    timeout(AT_ONCE, hangs_up(&mut link))
        .await
        .expect("closing the channel went unnoticed");
    timeout(AT_ONCE, stops_listening(browser.game_port))
        .await
        .expect("the game port was left open");

    let browser = Browser::open(bridge).await;
    let (mut link, _) = registry.accept().await.unwrap();
    let mut game = TcpStream::connect(("127.0.0.1", browser.game_port))
        .await
        .unwrap();
    // Long enough for the bridge to have taken the game in.
    tokio::time::sleep(Duration::from_millis(200)).await;
    browser.pc.close().await.unwrap();
    timeout(AT_ONCE, hangs_up(&mut link))
        .await
        .expect("closing the page went unnoticed");
    timeout(AT_ONCE, hangs_up(&mut game))
        .await
        .expect("the game was not told");
    timeout(AT_ONCE, stops_listening(browser.game_port))
        .await
        .expect("the game port was left open");

    let _ = std::fs::remove_dir_all(certs);
}
