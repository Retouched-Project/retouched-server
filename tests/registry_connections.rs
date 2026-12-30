// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 ddavef/KinteLiX retouched-server

use std::net::SocketAddr;
use std::time::Duration;

use bronze_monkey::codec::externals::bm_registry_info::BMRegistryInfo;
use bronze_monkey::codec::messages::bm_encoding::Value;
use bronze_monkey::devices::bm_address::BMAddress;
use bronze_monkey::devices::device_core::DeviceCore;
use bronze_monkey::engine::{Arrival, Command, DeviceRecord, Engine, Event};
use bronze_monkey::link::{Framer, HandshakeOutcome, Handshaker, LinkRole, frame};
use bronze_monkey::types::device_type::DeviceType;
use retouched_server::config::Config;
use retouched_server::server::Server;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio::time::timeout;

const REGISTRY: &str = "registry";
const PATIENCE: Duration = Duration::from_secs(5);

async fn start_server() -> SocketAddr {
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = free.local_addr().unwrap();
    drop(free);
    let config = Config {
        server_host: "127.0.0.1".into(),
        serves_original_apps: false,
        custom_registry_port: addr.port(),
        ..Config::default()
    };
    tokio::spawn(async move { Server::new(config).run().await });
    for _ in 0..200 {
        if TcpStream::connect(addr).await.is_ok() {
            return addr;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the server never started listening");
}

struct Device {
    engine: Engine,
    info: BMRegistryInfo,
    stream: TcpStream,
    framer: Framer,
    handshaker: Handshaker,
}

impl Device {
    /// Connects and registers, the way a game or a controller does.
    async fn join(server: SocketAddr, id: &str, device_type: DeviceType) -> Self {
        let socket = TcpSocket::new_v4().unwrap();
        // Small, so that a device that stops reading is noticed early.
        socket.set_recv_buffer_size(8 * 1024).unwrap();
        let stream = socket.connect(server).await.unwrap();

        let core = DeviceCore::new(id.into(), id.into(), device_type);
        let mut engine = Engine::new(core.clone()).unwrap();
        engine.registry_mut().upsert(DeviceRecord::new(
            DeviceCore::new(REGISTRY.into(), REGISTRY.into(), DeviceType::Server),
            None,
        ));
        let info = BMRegistryInfo {
            slot_id: 0,
            app_id: "app".into(),
            current_players: None,
            max_players: None,
            device: core,
            device_address: BMAddress {
                address: "127.0.0.1".into(),
                unreliable_port: 0,
                reliable_port: 1,
            },
        };
        let mut device = Self {
            engine,
            info,
            stream,
            framer: Framer::new(),
            handshaker: Handshaker::new(LinkRole::Responder),
        };
        let info = device.info.clone();
        device
            .send(Command::Register {
                target: REGISTRY.into(),
                info,
                domain: None,
                return_method: Some("registered".into()),
            })
            .await;
        device
            .wait_for(|event| matches!(event, Event::RegistrationResult { success: true }))
            .await;
        device
    }

    async fn send(&mut self, command: Command) {
        let output = self.engine.emit(command, None).unwrap();
        assert!(!output.outgoings.is_empty(), "nothing to send");
        for outgoing in output.outgoings {
            self.stream.write_all(&outgoing.payload).await.unwrap();
        }
    }

    async fn wait_for(&mut self, wanted: impl Fn(&Event) -> bool) {
        let mut buf = [0u8; 4096];
        loop {
            let n = self.stream.read(&mut buf).await.unwrap();
            assert_ne!(n, 0, "the server hung up on {}", self.info.device.device_id);
            for message in self.framer.feed(&buf[..n]).unwrap() {
                match self.handshaker.on_message(&message) {
                    HandshakeOutcome::Received { reply, .. } => {
                        if let Some(reply) = reply {
                            self.stream.write_all(&frame(&reply)).await.unwrap();
                        }
                    }
                    HandshakeOutcome::Passthrough => {
                        let output = self.engine.process_incoming(&message, &Arrival::default());
                        if output.events.iter().any(&wanted) {
                            return;
                        }
                    }
                }
            }
        }
    }

    /// Asks the registry something, which only a device it still serves hears
    /// back about.
    async fn is_served(&mut self) {
        self.send(Command::RequestHostList {
            target: REGISTRY.into(),
            return_method: Some("listed".into()),
        })
        .await;
        self.wait_for(|event| matches!(event, Event::HostList { .. }))
            .await;
    }

    async fn is_hung_up_on(&mut self) {
        let mut buf = [0u8; 4096];
        while matches!(self.stream.read(&mut buf).await, Ok(n) if n > 0) {}
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_stops_reading_holds_up_no_one() {
    let server = start_server().await;
    let mut asleep = Device::join(server, "asleep", DeviceType::Android).await;
    let mut game = Device::join(server, "game", DeviceType::Flash).await;

    let to_the_sleeper = Command::Relay {
        target: REGISTRY.into(),
        destination: asleep.info.clone(),
        method: "wakeUp".into(),
        return_method: None,
        params: vec![Value::String("z".repeat(30_000))],
    };
    let flood = tokio::spawn(async move {
        for _ in 0..700 {
            game.send(to_the_sleeper.clone()).await;
        }
        game
    });

    let mut game = timeout(Duration::from_secs(20), flood)
        .await
        .expect("the game was held up")
        .unwrap();
    let mut late = timeout(PATIENCE, Device::join(server, "late", DeviceType::Android))
        .await
        .expect("a new controller could not register");
    timeout(PATIENCE, late.is_served())
        .await
        .expect("the new controller got no answer");
    timeout(PATIENCE, game.is_served())
        .await
        .expect("the game got no answer");
    timeout(PATIENCE, asleep.is_hung_up_on())
        .await
        .expect("the sleeping controller was kept");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_connection_cannot_take_its_place_back() {
    let server = start_server().await;
    let mut old = Device::join(server, "pad", DeviceType::Android).await;
    let mut new = timeout(PATIENCE, Device::join(server, "pad", DeviceType::Android))
        .await
        .expect("the second connection could not register");

    let list = Command::RequestHostList {
        target: REGISTRY.into(),
        return_method: Some("listed".into()),
    };
    for outgoing in old.engine.emit(list, None).unwrap().outgoings {
        let _ = old.stream.write_all(&outgoing.payload).await;
    }
    timeout(PATIENCE, old.is_hung_up_on())
        .await
        .expect("the replaced connection was kept");
    timeout(PATIENCE, new.is_served())
        .await
        .expect("the device lost its new connection");
}
