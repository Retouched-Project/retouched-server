// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 ddavef/KinteLiX retouched-server

use std::time::Duration;

use socket2::{SockRef, TcpKeepalive};
use tokio::net::TcpStream;

/// The max duration we wait until we declare a client as gone.
pub const SILENCE_LIMIT: Duration = Duration::from_secs(30);

const PROBE_AFTER: Duration = Duration::from_secs(15);
const PROBE_INTERVAL: Duration = Duration::from_secs(5);
const PROBES: u32 = 3;

/// Checks whether the client is on but is quiet.
/// Kicking an idle but connected client would be a terrible idea!
pub fn probe_when_idle(stream: &TcpStream) {
    let probes = TcpKeepalive::new()
        .with_time(PROBE_AFTER)
        .with_interval(PROBE_INTERVAL)
        .with_retries(PROBES);
    if let Err(e) = SockRef::from(stream).set_tcp_keepalive(&probes) {
        log::debug!("Could not enable TCP keepalive: {}", e);
    }
}

/// Ends the connection once something sent has gone unanswered for
/// the limit. Only Linux can be configured. Elsewhere the OS defaults are used.
pub fn limit_unanswered(stream: &TcpStream) {
    #[cfg(target_os = "linux")]
    if let Err(e) = SockRef::from(stream).set_tcp_user_timeout(Some(SILENCE_LIMIT)) {
        log::debug!("Could not limit unanswered data: {}", e);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = stream;
}
