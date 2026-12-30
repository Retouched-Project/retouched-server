// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 ddavef/KinteLiX retouched-server

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::sync::oneshot;

use bronze_monkey::codec::externals::bm_registry_info::BMRegistryInfo;
use bronze_monkey::engine::methods::DEVICE_CONNECT_REQUESTED;
use bronze_monkey::engine::{Arrival, DeviceRecord, Engine, Event, Outgoing};

use crate::shared_state::{ConnectedClient, SharedState};

const OUTBOX_CAPACITY: usize = 256;

struct Client {
    device_id: Option<String>,
    device_name: Option<String>,
    device_type_code: Option<i32>,
    outbox: mpsc::Sender<Vec<u8>>,
    _connected: oneshot::Sender<Infallible>,
    addr: SocketAddr,
    connected_at: Instant,
    app_id: Option<String>,
    domain: Option<String>,
    slot_id: Option<i16>,
    current_players: Option<i16>,
    max_players: Option<i16>,
    announced_address: Option<String>,
    reliable_port: Option<i32>,
    unreliable_port: Option<i32>,
}

/// The connection's side of a client.
pub struct Connection {
    pub client_id: u64,
    pub outbox: mpsc::Receiver<Vec<u8>>,
    pub removed: oneshot::Receiver<Infallible>,
}

pub struct Clients {
    engine: Engine,
    by_id: HashMap<u64, Client>,
    by_device: HashMap<String, u64>,
    next_client_id: u64,
    gui_shared: Option<Arc<SharedState>>,
}

impl Clients {
    pub fn new(engine: Engine, gui_shared: Option<Arc<SharedState>>) -> Self {
        Self {
            engine,
            by_id: HashMap::new(),
            by_device: HashMap::new(),
            next_client_id: 1,
            gui_shared,
        }
    }

    pub fn client_count(&self) -> usize {
        self.by_id.len()
    }

    pub fn connect(&mut self, addr: SocketAddr) -> Connection {
        let client_id = self.next_client_id;
        self.next_client_id += 1;
        let (outbox, outbox_rx) = mpsc::channel(OUTBOX_CAPACITY);
        let (connected, removed) = oneshot::channel();
        self.by_id.insert(
            client_id,
            Client {
                device_id: None,
                device_name: None,
                device_type_code: None,
                outbox,
                _connected: connected,
                addr,
                connected_at: Instant::now(),
                app_id: None,
                domain: None,
                slot_id: None,
                current_players: None,
                max_players: None,
                announced_address: None,
                reliable_port: None,
                unreliable_port: None,
            },
        );
        self.sync_clients_to_gui();
        Connection {
            client_id,
            outbox: outbox_rx,
            removed,
        }
    }

    pub fn disconnect(&mut self, client_id: u64) {
        if !self.by_id.contains_key(&client_id) {
            return;
        }
        let farewells = self.remove_client(client_id);
        self.route(farewells);
        self.sync_clients_to_gui();
    }

    /// Queues something that did not come from the engine.
    pub fn send(&self, client_id: u64, payload: Vec<u8>) {
        if let Some(client) = self.by_id.get(&client_id) {
            let _ = client.outbox.try_send(payload);
        }
    }

    pub fn receive(&mut self, client_id: u64, message: &[u8], arrival: &Arrival) {
        if !self.by_id.contains_key(&client_id) {
            return;
        }
        let output = self.engine.process_incoming(message, arrival);

        let mut changed = false;
        for ev in &output.events {
            match ev {
                Event::PeerSeen { record } | Event::PeerConnected { record, .. } => {
                    changed |= self.bind_device(client_id, record);
                }
                Event::PeerRegistered { info, domain, .. } => {
                    log::info!(
                        "Registered: {} appId={} slot={}",
                        info.device.device_name,
                        info.app_id,
                        info.slot_id
                    );
                    changed |= self.update_client(info, domain.as_deref());
                }
                Event::HostUpdated { info } => {
                    changed |= self.update_client(info, None);
                }
                Event::Relayed {
                    destination,
                    method,
                    ..
                } if method.as_str() == DEVICE_CONNECT_REQUESTED => {
                    self.record_pending_connection(client_id, destination);
                }
                Event::Invoke { method, .. } => {
                    log::debug!("Unhandled invoke from client {}: {}", client_id, method);
                }
                _ => {}
            }
        }

        changed |= self.route(output.outgoings);
        if changed {
            self.sync_clients_to_gui();
        }
    }

    fn route(&mut self, outgoings: Vec<Outgoing>) -> bool {
        let mut hung_up = false;
        let mut pending = VecDeque::from(outgoings);
        while let Some(outgoing) = pending.pop_front() {
            let Some(&client_id) = self.by_device.get(&outgoing.target_device_id) else {
                continue;
            };
            let Some(client) = self.by_id.get(&client_id) else {
                continue;
            };
            if let Err(TrySendError::Full(_)) = client.outbox.try_send(outgoing.payload) {
                log::warn!("Client {} stopped reading, hanging up on it", client.addr);
                pending.extend(self.remove_client(client_id));
                hung_up = true;
            }
        }
        hung_up
    }

    fn remove_client(&mut self, client_id: u64) -> Vec<Outgoing> {
        let Some(client) = self.by_id.remove(&client_id) else {
            return Vec::new();
        };
        let devices: Vec<String> = self
            .by_device
            .extract_if(|_, holder| *holder == client_id)
            .map(|(device_id, _)| device_id)
            .collect();

        let mut farewells = Vec::new();
        for device_id in devices {
            farewells.extend(self.engine.peer_gone(&device_id));
            if let Some(shared) = &self.gui_shared {
                shared
                    .pending_connections
                    .lock()
                    .unwrap()
                    .remove(&device_id);
                shared
                    .metrics_connections
                    .lock()
                    .unwrap()
                    .retain(|controller, game| *controller != device_id && *game != device_id);
            }
            log::info!("Client {} (device={}) cleaned up", client.addr, device_id);
        }
        farewells
    }

    fn bind_device(&mut self, client_id: u64, record: &DeviceRecord) -> bool {
        let core = &record.core;
        let Some(client) = self.by_id.get_mut(&client_id) else {
            return false;
        };
        if core.device_id.is_empty() || client.device_id.as_ref() == Some(&core.device_id) {
            return false;
        }
        client.device_id = Some(core.device_id.clone());
        client.device_name = Some(core.device_name.clone());
        client.device_type_code = Some(core.device_type.code());

        let previous = self
            .by_device
            .insert(core.device_id.clone(), client_id)
            .filter(|&previous| previous != client_id);
        if let Some(previous) = previous {
            // The device is still here, so we don't say it left.
            self.by_id.remove(&previous);
            log::info!(
                "Device {} re-registered: evicting stale client {} in favour of {}",
                core.device_id,
                previous,
                client_id
            );
        }
        log::info!(
            "Device connected: {} ({}) type={}",
            core.device_name,
            core.device_id,
            core.device_type.code()
        );
        true
    }

    fn update_client(&mut self, info: &BMRegistryInfo, domain: Option<&str>) -> bool {
        let Some(client) = self
            .by_device
            .get(&info.device.device_id)
            .and_then(|client_id| self.by_id.get_mut(client_id))
        else {
            return false;
        };
        client.app_id = Some(info.app_id.clone());
        client.slot_id = Some(info.slot_id);
        client.current_players = info.current_players;
        client.max_players = info.max_players;
        client.announced_address = Some(info.device_address.address.clone());
        client.reliable_port = Some(info.device_address.reliable_port);
        client.unreliable_port = Some(info.device_address.unreliable_port);
        if let Some(domain) = domain {
            client.domain = Some(domain.to_string());
        }
        true
    }

    fn record_pending_connection(&self, client_id: u64, game_device_id: &str) {
        let Some(client) = self.by_id.get(&client_id) else {
            return;
        };
        log::info!(
            "Device connect requested: {} -> {}",
            client.device_name.as_deref().unwrap_or_default(),
            game_device_id
        );
        if let (Some(controller), Some(shared)) = (&client.device_id, &self.gui_shared) {
            shared
                .pending_connections
                .lock()
                .unwrap()
                .insert(controller.clone(), game_device_id.to_string());
        }
    }

    fn sync_clients_to_gui(&self) {
        let Some(shared) = &self.gui_shared else {
            return;
        };
        let snapshot = self
            .by_id
            .values()
            .map(|c| ConnectedClient {
                device_id: c.device_id.clone(),
                device_name: c.device_name.clone(),
                device_type_code: c.device_type_code,
                addr: c.addr.to_string(),
                connected_at: c.connected_at,
                domain: c.domain.clone(),
                app_id: c.app_id.clone(),
                slot_id: c.slot_id,
                current_players: c.current_players,
                max_players: c.max_players,
                announced_address: c.announced_address.clone(),
                reliable_port: c.reliable_port,
                unreliable_port: c.unreliable_port,
            })
            .collect();
        shared.set_clients(snapshot);
    }
}
