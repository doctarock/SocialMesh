//! Wi-Fi Direct: phones nearby link over Wi-Fi with no router. The app
//! forms the Wi-Fi Direct group (Android's API is only reachable from
//! Kotlin); once it's up the link is plain IP, so this side is TCP with two
//! twists:
//!
//! - The listener binds only to the group's own address, and only while the
//!   group exists. Nothing listens on other networks because Wi-Fi Direct is
//!   on, so turning on Wi-Fi Direct doesn't make the phone reachable on the
//!   café's Wi-Fi.
//! - Links are named `wifi`, separate from LAN links, so a phone linked to
//!   another over both the café's Wi-Fi and Wi-Fi Direct keeps both.
//!
//! The group owner's address reaches the node as a sighting, like a LAN
//! beacon; the node dials it and keeps redialling while sightings keep coming.

use crate::Mobile;
use anyhow::{bail, Context, Result};
use mesh_discovery::{Beacon, Discovery, Medium, Sighting};
use mesh_transport::{Accepted, BoxFuture, Listener, Stream, Transport};
use mesh_transport_tcp::TcpTransport;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Port the node listens on over Wi-Fi Direct (7842 is TCP on the LAN, 7843 the LAN beacon).
pub const WIFI_PORT: u16 = 7844;

/// The `wifi` transport: dials TCP; accepts whatever [`Wifi::listen`] binds.
pub(crate) struct WifiTransport {
    accepted: Mutex<Option<mpsc::Receiver<Accepted>>>,
}

struct WifiListener(mpsc::Receiver<Accepted>);

impl Listener for WifiListener {
    fn local_addr(&self) -> String {
        format!("(group address):{WIFI_PORT}")
    }

    fn accept(&mut self) -> BoxFuture<'_, io::Result<Accepted>> {
        Box::pin(async move { self.0.recv().await.ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "stopped")) })
    }
}

impl Transport for WifiTransport {
    fn name(&self) -> &'static str {
        "wifi"
    }

    fn dial<'a>(&'a self, addr: &'a str) -> BoxFuture<'a, io::Result<Stream>> {
        TcpTransport.dial(addr)
    }

    fn listen<'a>(&'a self, _: &'a str) -> BoxFuture<'a, io::Result<Box<dyn Listener>>> {
        Box::pin(async move {
            let rx = self.accepted.lock().unwrap().take().ok_or_else(|| io::Error::other("already listening"))?;
            Ok(Box::new(WifiListener(rx)) as Box<dyn Listener>)
        })
    }
}

/// Sightings of group owners, passed in by the app.
pub(crate) struct WifiDiscovery {
    sightings: Mutex<Option<mpsc::Receiver<String>>>,
}

impl Discovery for WifiDiscovery {
    fn medium(&self) -> Medium {
        Medium::WifiDirect
    }

    fn run(self: std::sync::Arc<Self>, _: Option<Beacon>, out: mpsc::Sender<Sighting>) -> BoxFuture<'static, io::Result<()>> {
        Box::pin(async move {
            let Some(mut rx) = self.sightings.lock().unwrap().take() else { return Ok(()) };
            while let Some(addr) = rx.recv().await {
                if out.send(Sighting { medium: Medium::WifiDirect, addr, identity: None }).await.is_err() {
                    break;
                }
            }
            Ok(())
        })
    }
}

/// The phone's side of Wi-Fi Direct, held by [`Mobile`].
pub(crate) struct Wifi {
    accepted: mpsc::Sender<Accepted>,
    sightings: mpsc::Sender<String>,
    /// The accept loop for the current group, and the address it's bound to.
    listening: Mutex<Option<(SocketAddr, JoinHandle<()>)>>,
}

impl Wifi {
    pub(crate) fn new() -> (Wifi, WifiTransport, WifiDiscovery) {
        let (accepted, accepted_rx) = mpsc::channel(16);
        let (sightings, sightings_rx) = mpsc::channel(16);
        (
            Wifi { accepted, sightings, listening: Mutex::new(None) },
            WifiTransport { accepted: Mutex::new(Some(accepted_rx)) },
            WifiDiscovery { sightings: Mutex::new(Some(sightings_rx)) },
        )
    }
}

/// `ip` (port [`WIFI_PORT`]) or `ip:port`, as a socket address. Only
/// literal addresses: Wi-Fi Direct has no names.
fn socket_addr(s: &str) -> Result<SocketAddr> {
    let s = s.trim();
    if let Ok(a) = s.parse::<SocketAddr>() {
        return Ok(a);
    }
    match s.parse::<IpAddr>() {
        Ok(ip) => Ok(SocketAddr::new(ip, WIFI_PORT)),
        Err(_) => bail!("not an IP address: {s:?}"),
    }
}

impl Mobile {
    /// The phone joined or formed a Wi-Fi Direct group and has `local` (an
    /// IP address, or `ip:port`) on it: accept links there. Replaces any
    /// earlier group's listener. Returns the address bound.
    pub fn wifi_listen(&self, local: &str) -> Result<String> {
        let want = socket_addr(local)?;
        let mut cur = self.wifi.listening.lock().unwrap();
        if let Some((bound, task)) = cur.as_ref() {
            if bound.ip() == want.ip() && (want.port() == 0 || bound.port() == want.port()) && !task.is_finished() {
                return Ok(bound.to_string());
            }
        }
        if let Some((_, task)) = cur.take() {
            task.abort();
        }
        let listener = self.rt.block_on(TcpListener::bind(want)).with_context(|| format!("listening on {want}"))?;
        let bound = listener.local_addr()?;
        let tx = self.wifi.accepted.clone();
        let task = self.rt.spawn(async move {
            loop {
                let Ok((s, remote)) = listener.accept().await else { continue };
                let _ = s.set_nodelay(true);
                if tx.send(Accepted { stream: Box::new(s), remote: remote.to_string() }).await.is_err() {
                    return;
                }
            }
        });
        *cur = Some((bound, task));
        Ok(bound.to_string())
    }

    /// The group is gone: stop listening. Links over it end by themselves.
    pub fn wifi_stop(&self) {
        if let Some((_, task)) = self.wifi.listening.lock().unwrap().take() {
            task.abort();
        }
    }

    /// A node may be listening at `addr` (the group owner's IP, or
    /// `ip:port`) over Wi-Fi Direct. The node dials it, and keeps trying
    /// for as long as sightings keep coming (report it every minute or so).
    pub fn wifi_peer(&self, addr: &str) -> Result<()> {
        let a = socket_addr(addr)?;
        if let Some((bound, _)) = self.wifi.listening.lock().unwrap().as_ref() {
            if *bound == a {
                return Ok(()); // ourselves: we're the group owner
            }
        }
        self.wifi.sightings.try_send(format!("wifi:{a}")).ok();
        Ok(())
    }
}
