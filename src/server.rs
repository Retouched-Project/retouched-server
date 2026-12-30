// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 ddavef/KinteLiX retouched-server

use std::net::SocketAddr;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;

use bronze_monkey::devices::bm_address::BMAddress;
use bronze_monkey::devices::device_core::DeviceCore;
use bronze_monkey::engine::{Arrival, Engine};
use bronze_monkey::link::crossdomain;
use bronze_monkey::link::{Framer, HandshakeOutcome, Handshaker, LinkRole, VersionCheck, frame};
use bronze_monkey::types::device_type::DeviceType;

use crate::clients::{Clients, Connection};
use crate::config::Config;
use crate::shared_state::SharedState;
use crate::tcp;

pub const CONTROLLER_POLICY_PORT: u16 = 9010;

// set by the redirect probe so its own loopback policy fetch is not logged
static POLICY_PROBE_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn set_policy_probe_active(active: bool) {
    POLICY_PROBE_ACTIVE.store(active, Ordering::Relaxed);
}

fn lock(clients: &Mutex<Clients>) -> MutexGuard<'_, Clients> {
    // one client's message panicking should not take the others down with it, duh!
    clients.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct Server {
    config: Config,
    clients: Arc<Mutex<Clients>>,
    shutdown_tx: broadcast::Sender<()>,
}

impl Server {
    pub fn new(config: Config) -> Self {
        Self::with_shared(config, None)
    }

    pub fn with_shared(config: Config, gui_shared: Option<Arc<SharedState>>) -> Self {
        let (shutdown_tx, _) = broadcast::channel(1);
        let server_device_id = bronze_monkey::identity::generate_device_id();

        let core = DeviceCore {
            device_id: server_device_id,
            device_name: "RetouchedServer".into(),
            device_type: DeviceType::Server,
            address: Some(BMAddress {
                address: config.server_host.clone(),
                unreliable_port: config.registry_port() as i32,
                reliable_port: config.registry_port() as i32,
            }),
        };
        let engine = Engine::new(core).expect("a server device has a type");

        Self {
            config,
            clients: Arc::new(Mutex::new(Clients::new(engine, gui_shared))),
            shutdown_tx,
        }
    }

    pub fn shutdown_handle(&self) -> broadcast::Sender<()> {
        self.shutdown_tx.clone()
    }

    fn spawn_controller_policy_listener(&self) -> tokio::task::JoinHandle<()> {
        let host = self.config.server_host.clone();
        let mut shutdown_rx = self.shutdown_tx.subscribe();
        tokio::spawn(async move {
            let addr = format!("{}:{}", host, CONTROLLER_POLICY_PORT);
            let listener = match TcpListener::bind(&addr).await {
                Ok(l) => {
                    log::info!("Controller policy server listening on {}", addr);
                    l
                }
                Err(e) => {
                    log::warn!("Could not bind controller policy port {}: {}", addr, e);
                    return;
                }
            };
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        if let Ok((stream, peer)) = accepted {
                            tokio::spawn(serve_policy(stream, peer));
                        }
                    }
                    _ = shutdown_rx.recv() => break,
                }
            }
        })
    }

    pub async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let addr = format!(
            "{}:{}",
            self.config.server_host,
            self.config.registry_port()
        );
        let listener = TcpListener::bind(&addr).await?;
        log::info!("Server listening on {}", addr);

        let mut shutdown_rx = self.shutdown_tx.subscribe();

        let policy_task = self.spawn_controller_policy_listener();

        loop {
            tokio::select! {
                result = listener.accept() => {
                    match result {
                        Ok((stream, addr)) => {
                            let _ = stream.set_nodelay(true);
                            tcp::probe_when_idle(&stream);
                            tcp::limit_unanswered(&stream);
                            // Zero means no limit rather than no one
                            let cap = self.config.max_connections;
                            if cap > 0 && lock(&self.clients).client_count() >= cap {
                                log::warn!("Refused {}: already holding {} connections", addr, cap);
                            } else {
                                if !(POLICY_PROBE_ACTIVE.load(Ordering::Relaxed) && addr.ip().is_loopback()) {
                                    log::info!("New connection from {}", addr);
                                }
                                let clients = self.clients.clone();
                                let max_packet = self.config.max_packet_size;
                                let mut shutdown_rx2 = self.shutdown_tx.subscribe();
                                tokio::spawn(async move {
                                    if let Err(e) = handle_client(
                                        stream, addr, clients, max_packet, &mut shutdown_rx2,
                                    ).await {
                                        log::error!("Client {} error: {}", addr, e);
                                    }
                                });
                            }
                        }
                        Err(e) => {
                            log::error!("Accept error: {}", e);
                        }
                    }
                }
                _ = shutdown_rx.recv() => {
                    log::info!("Shutdown signal received");
                    break;
                }
            }
        }

        let _ = policy_task.await;

        Ok(())
    }
}

async fn serve_policy(mut stream: TcpStream, peer: SocketAddr) {
    let mut buf = [0u8; 64];
    let _ = timeout(Duration::from_millis(500), stream.read(&mut buf)).await;
    log::info!("Serving socket policy file to {}", peer);
    let _ = stream.write_all(crossdomain::RESPONSE).await;
    let _ = stream.flush().await;
}

async fn handle_client(
    mut stream: TcpStream,
    addr: SocketAddr,
    clients: Arc<Mutex<Clients>>,
    max_packet_size: usize,
    shutdown_rx: &mut broadcast::Receiver<()>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut peek_buf = [0u8; crossdomain::PREFIX_LEN];
    if let Ok(Ok(n)) = timeout(Duration::from_millis(200), stream.peek(&mut peek_buf)).await
        && crossdomain::is_policy_request(&peek_buf[..n])
    {
        if !(POLICY_PROBE_ACTIVE.load(Ordering::Relaxed) && addr.ip().is_loopback()) {
            log::info!("Serving socket policy file to {}", addr);
        }
        let _ = stream.write_all(crossdomain::RESPONSE).await;
        return Ok(());
    }

    // The server speaks first: a controller waits rather than opening.
    let mut handshaker = Handshaker::new(LinkRole::Initiator);
    if let Some(opening) = handshaker.on_connect() {
        stream.write_all(&frame(&opening)).await?;
        log::debug!("Sent handshake to {}", addr);
    }

    let Connection {
        client_id,
        outbox,
        removed,
    } = lock(&clients).connect(addr);
    let (reader, writer) = stream.into_split();
    let framer = Framer::with_max_len(max_packet_size);
    let mut writing = pin!(write_messages(writer, outbox, addr));

    let can_write = tokio::select! {
        _ = read_messages(reader, framer, handshaker, addr, client_id, &clients) => true,
        _ = &mut writing => false,
        _ = shutdown_rx.recv() => { log::info!("Client {} shutting down", addr); true }
        _ = removed => { log::info!("Client {} hung up on", addr); return Ok(()); }
    };

    lock(&clients).disconnect(client_id);
    if can_write {
        // the outbox is closed now, so this ends once the leftovers are gone.
        let _ = timeout(tcp::SILENCE_LIMIT, writing).await;
    }
    Ok(())
}

async fn read_messages(
    mut reader: OwnedReadHalf,
    mut framer: Framer,
    mut handshaker: Handshaker,
    addr: SocketAddr,
    client_id: u64,
    clients: &Mutex<Clients>,
) {
    let mut read_buf = [0u8; 4096];
    // every message on this socket comes from the same place.
    let arrival = Arrival {
        source: Some(addr.ip().to_string()),
        ..Default::default()
    };

    loop {
        let n = match reader.read(&mut read_buf).await {
            Ok(0) => {
                log::info!("Client {} disconnected", addr);
                return;
            }
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                log::info!("Client {} stopped answering", addr);
                return;
            }
            Err(e) => {
                log::error!("Read error from {}: {}", addr, e);
                return;
            }
        };
        // a framing error means the stream is out of step, and there is no way
        // to find the next boundary again.
        let messages = match framer.feed(&read_buf[..n]) {
            Ok(messages) => messages,
            Err(e) => {
                log::error!("Framing error from {}: {}", addr, e);
                return;
            }
        };
        for message in messages {
            match handshaker.on_message(&message) {
                HandshakeOutcome::Passthrough => {
                    lock(clients).receive(client_id, &message, &arrival);
                }
                HandshakeOutcome::Received {
                    current,
                    minimum,
                    check,
                    reply,
                } => {
                    log::debug!(
                        "Handshake from {}: current {:?} minimum {:?}",
                        addr,
                        current,
                        minimum
                    );
                    if let Some(reply) = reply {
                        lock(clients).send(client_id, frame(&reply));
                    }
                    if check != VersionCheck::Compatible {
                        log::warn!("Refusing {}: {:?}", addr, check);
                        return;
                    }
                }
            }
        }
    }
}

/// Writes until the outbox closes or the client stops taking it in.
async fn write_messages(
    mut writer: OwnedWriteHalf,
    mut outbox: mpsc::Receiver<Vec<u8>>,
    addr: SocketAddr,
) {
    while let Some(message) = outbox.recv().await {
        match timeout(tcp::SILENCE_LIMIT, writer.write_all(&message)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                log::debug!("Write error to {}: {}", addr, e);
                return;
            }
            Err(_) => {
                log::warn!("Client {} takes nothing in, hanging up on it", addr);
                return;
            }
        }
    }
}
