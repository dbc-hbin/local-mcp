use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use regex::bytes::{Regex, RegexBuilder};
use serde::Deserialize;
use tokio::{net::TcpStream, sync::oneshot, time::sleep};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Ready {
    log: Option<String>,
    port: Option<u16>,
    host: Option<String>,
    timeout: Option<u64>,
}

pub(super) struct Probe {
    addresses: Vec<SocketAddr>,
    matched: Option<oneshot::Receiver<()>>,
    pub(super) timeout: Duration,
}

pub(super) struct Log {
    pattern: Regex,
    window: Vec<u8>,
    matched: oneshot::Sender<()>,
}

impl Ready {
    pub(super) fn prepare(self) -> Result<(Probe, Option<Log>)> {
        ensure!(
            self.log.is_some() || self.port.is_some(),
            "ready requires log or port"
        );
        let seconds = self.timeout.unwrap_or(30);
        ensure!(
            (1..=3600).contains(&seconds),
            "ready.timeout must be 1..3600 seconds"
        );
        let mut addresses = Vec::new();
        if let Some(port) = self.port {
            ensure!(port != 0, "ready.port must be nonzero");
            match self.host.as_deref() {
                None | Some("localhost") => {
                    addresses.push(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
                    addresses.push(SocketAddr::from((Ipv6Addr::LOCALHOST, port)));
                }
                Some(host) => {
                    let ip: IpAddr = host.parse().context("expected loopback IP or localhost")?;
                    ensure!(ip.is_loopback(), "ready.host must be loopback");
                    addresses.push(SocketAddr::new(ip, port));
                }
            }
        } else {
            ensure!(self.host.is_none(), "ready.host requires ready.port");
        }
        let mut probe = Probe {
            addresses,
            matched: None,
            timeout: Duration::from_secs(seconds),
        };
        let log = if let Some(pattern) = self.log {
            ensure!(
                !pattern.is_empty() && pattern.len() <= 4096,
                "ready.log must be 1..4096 bytes"
            );
            let pattern = RegexBuilder::new(&pattern)
                .size_limit(1 << 20)
                .multi_line(true)
                .crlf(true)
                .build()
                .context("invalid ready.log regex")?;
            let (matched, rx) = oneshot::channel();
            probe.matched = Some(rx);
            Some(Log {
                pattern,
                window: Vec::new(),
                matched,
            })
        } else {
            None
        };
        Ok((probe, log))
    }
}

impl Probe {
    pub(super) async fn wait(self) -> Result<(), &'static str> {
        // Probe only after the log match, so a transient earlier listener cannot
        // satisfy the combined condition. Never resolve a user-supplied DNS name.
        if let Some(rx) = self.matched {
            rx.await
                .map_err(|_| "service output closed before ready.log matched")?;
        }
        if !self.addresses.is_empty() {
            while TcpStream::connect(self.addresses.as_slice()).await.is_err() {
                sleep(Duration::from_millis(100)).await;
            }
        }
        Ok(())
    }
}

impl Log {
    pub(super) async fn observe(mut self, bytes: &[u8]) -> std::io::Result<Option<Self>> {
        // Preserve matches across reads without retaining or consuming job logs.
        const OVERLAP: usize = 16 * 1024;
        if self.window.len() > 2 * OVERLAP {
            self.window.drain(..self.window.len() - OVERLAP);
        }
        self.window.extend_from_slice(bytes);
        // A costly user pattern must not occupy the daemon's async executor.
        tokio::task::spawn_blocking(move || {
            if self.pattern.is_match(&self.window) {
                let _ = self.matched.send(());
                None
            } else {
                Some(self)
            }
        })
        .await
        .map_err(std::io::Error::other)
    }
}
