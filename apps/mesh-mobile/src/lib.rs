//! A SocialMesh node inside a phone app.
//!
//! The app does two things: it runs the Bluetooth driver (moving bytes
//! between this library and the platform's Bluetooth API, see
//! `mesh_transport_ble::codec`), and it shows posts. Everything else, from
//! syncing to encryption to address rotation, happens in here.
//!
//! [`Mobile`] is the plain Rust API; [`jni`](mod@jni) wraps it for Android
//! (`org.socialmesh.android.Native`). Every call is blocking and safe from
//! any thread.

use anyhow::{bail, Context, Result};
use mesh_crypto::vault::{Vault, VaultError};
use mesh_crypto::Keypair;
use mesh_discovery::LanDiscovery;
use mesh_object::forum::{self, Body};
use mesh_node::{Config, Event as NodeEvent, Node, Running};
use mesh_store::Store;
use mesh_transport_ble::{codec, BleDiscovery, BleRadio, BleTransport, Command, Event as BleEvent};
use mesh_transport_tcp::{TcpTransport, DEFAULT_PORT};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};

mod communities;
pub mod jni;
mod hosts;
mod posts;
mod site;
mod site_publish;
mod sound;
mod wifi;

pub use posts::MAX_PHOTOS;
pub use site::ViewFile;
pub use site_publish::SiteTarget;
pub use wifi::WIFI_PORT;

#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Advertise over Bluetooth (and the LAN). Off: listen only, invisible
    /// until we connect to someone.
    pub beacon: bool,
    /// Also use Wi-Fi / LAN (TCP plus LAN discovery).
    pub lan: bool,
}

pub struct Mobile {
    // Field order matters: the node and radio go before the runtime.
    node: Node,
    running: Mutex<Option<Running>>,
    commands: Mutex<mpsc::Receiver<Command>>,
    radio_events: mpsc::Sender<BleEvent>,
    node_events: Mutex<broadcast::Receiver<NodeEvent>>,
    me: Keypair,
    home: std::path::PathBuf,
    /// The home's keys (encrypted under a passphrase, or not).
    vault: Mutex<Vault>,
    ears: Mutex<sound::Ears>,
    wifi: wifi::Wifi,
    rt: tokio::runtime::Runtime,
}

impl Mobile {
    /// Open (or create) the node in `home` and start it. Fails if the
    /// home's keys are encrypted (see [`Mobile::start_unlocked`]).
    pub fn start(home: &Path, opts: Options) -> Result<Mobile> {
        Self::start_unlocked(home, opts, None)
    }

    /// Whether `home`'s keys are encrypted under a passphrase.
    pub fn is_locked(home: &Path) -> bool {
        Vault::is_locked(home)
    }

    /// Start, with the passphrase if the keys are encrypted. Errors begin
    /// `LOCKED` (none given) or `WRONG_PASSPHRASE`, so the app can ask.
    pub fn start_unlocked(home: &Path, opts: Options, passphrase: Option<&str>) -> Result<Mobile> {
        std::fs::create_dir_all(home).with_context(|| format!("creating {}", home.display()))?;
        let vault = match Vault::open(home, passphrase) {
            Ok(v) => v,
            Err(VaultError::NeedsPassphrase) => bail!("LOCKED: SocialMesh's keys are encrypted; enter the passphrase"),
            Err(VaultError::WrongPassphrase) => bail!("WRONG_PASSPHRASE: that passphrase doesn't unlock SocialMesh"),
            Err(e) => return Err(e.into()),
        };
        // Same file as the CLI (`identity.key`), so a home works with both.
        let me = Keypair::from_seed(&vault.read_or_create(&home.join("identity.key"))?);
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let _enter = rt.enter();

        let (radio, host) = BleRadio::new();
        let config = Config {
            listen: opts.lan.then(|| format!("0.0.0.0:{DEFAULT_PORT}")),
            beacon: opts.beacon,
            // A phone: new link key (and Bluetooth address) every run and daily.
            link_key_rotation: Some(Duration::from_secs(24 * 3600)),
            // Phones are on batteries and slow radios: less decoy traffic.
            cover_bytes_per_hour: 2 * 1024 * 1024,
            cache_budget: 512 * 1024 * 1024,
            ..Config::default()
        };
        let store = Store::open(home)?;
        let node = Node::new(Keypair::generate(), store, Arc::new(TcpTransport), config);
        node.add_transport(Arc::new(BleTransport(radio.clone())), Some("radio".into()));
        node.add_discovery(Arc::new(BleDiscovery(radio)));
        // Wi-Fi Direct: listens only once the app reports a group (see wifi.rs).
        let (wifi, wifi_transport, wifi_discovery) = wifi::Wifi::new();
        node.add_transport(Arc::new(wifi_transport), Some("group".into()));
        node.add_discovery(Arc::new(wifi_discovery));
        if opts.lan {
            node.add_discovery(Arc::new(LanDiscovery::default()));
        }
        let node_events = node.subscribe();
        let running = rt.block_on(node.start())?;
        Ok(Mobile {
            node,
            running: Mutex::new(Some(running)),
            commands: Mutex::new(host.commands),
            radio_events: host.events,
            node_events: Mutex::new(node_events),
            me,
            home: home.to_path_buf(),
            vault: Mutex::new(vault),
            ears: Mutex::new(sound::Ears::default()),
            wifi,
            rt,
        })
    }

    /// Stop the node. Further calls do nothing useful.
    pub fn stop(&self) {
        if let Some(r) = self.running.lock().unwrap().take() {
            self.rt.block_on(r.shutdown());
        }
    }

    /// The next command for the Bluetooth driver, encoded
    /// (`mesh_transport_ble::codec`), or `None` after `timeout`. The driver
    /// calls this in a loop on its own thread.
    pub fn next_radio_command(&self, timeout: Duration) -> Option<Vec<u8>> {
        let mut rx = self.commands.lock().unwrap();
        self.rt
            .block_on(async { tokio::time::timeout(timeout, rx.recv()).await.ok().flatten() })
            .map(|c| codec::encode_command(&c))
    }

    /// An encoded event from the Bluetooth driver. Blocks while the node is
    /// catching up (that is the flow control). `false` if it couldn't be
    /// decoded or the node has stopped.
    pub fn radio_event(&self, encoded: &[u8]) -> bool {
        match codec::decode_event(encoded) {
            Some(ev) => self.radio_events.blocking_send(ev).is_ok(),
            None => false,
        }
    }

    /// Publish a signed text post, announced from this device. Returns its id.
    pub fn publish(&self, text: &str) -> Result<String> {
        self.post(text, None, false, &[])
    }

    /// Newest top-level posts as JSON (see [`Mobile::feed`]).
    pub fn feed_json(&self, limit: usize) -> Result<String> {
        self.feed(limit)
    }

    /// The next thing worth telling the user, as a line of text, or `None`
    /// after `timeout`.
    pub fn next_event(&self, timeout: Duration) -> Option<String> {
        let mut rx = self.node_events.lock().unwrap();
        self.rt.block_on(async {
            let deadline = tokio::time::Instant::now() + timeout;
            loop {
                match tokio::time::timeout_at(deadline, rx.recv()).await {
                    Err(_) => return None,
                    Ok(Err(broadcast::error::RecvError::Lagged(n))) => return Some(format!("({n} events skipped)")),
                    Ok(Err(broadcast::error::RecvError::Closed)) => return None,
                    Ok(Ok(ev)) => {
                        if let Some(line) = describe(&ev) {
                            return Some(line);
                        }
                    }
                }
            }
        })
    }

    /// Live links, one `peer medium` pair per line.
    pub fn links(&self) -> String {
        self.node.links().iter().map(|(p, m)| format!("{} {m}\n", p.short())).collect()
    }

    /// The posting identity (stable) and current link key (rotates).
    pub fn ids(&self) -> (String, String) {
        (self.me.public().id().short(), self.node.identity().id().short())
    }
}

impl Drop for Mobile {
    fn drop(&mut self) {
        self.stop();
    }
}

fn describe(ev: &NodeEvent) -> Option<String> {
    Some(match ev {
        NodeEvent::PeerConnected { peer, medium, .. } => format!("Connected {} over {medium}", peer.short()),
        NodeEvent::PeerDisconnected { peer, medium, .. } => format!("Disconnected {} over {medium}", peer.short()),
        NodeEvent::ObjectReceived { object, .. } => match mesh_object::site::SiteManifest::of(object.object()) {
            Some(Ok(m)) => format!("New site \"{}\"", m.title),
            Some(Err(_)) => return None,
            None if object.object().kind == forum::KIND_COMMUNITY => {
                format!("New community \"{}\"", forum::Community::of(object.object())?.name)
            }
            None if object.object().kind == forum::KIND_REMOVED => "New removal of a copied post".into(),
            None if matches!(object.object().kind.as_str(), forum::KIND_PERMIT | forum::KIND_HIDDEN) => return None,
            None if object.object().parent.is_some() => format!("New reply {}", object.id().short()),
            None => format!("New post {}", object.id().short()),
        },
        NodeEvent::AttachmentComplete { manifest } => format!("Downloaded file {}", manifest.short()),
        NodeEvent::Discovered { medium: mesh_discovery::Medium::WifiDirect, .. } => "Found a node via Wi-Fi Direct".into(),
        NodeEvent::Discovered { medium, .. } => format!("Found a node via {medium}"),
        NodeEvent::LinkKeyRotated { id } => format!("New link key {}", id.short()),
        NodeEvent::Listening(a) => format!("Listening on {a}"),
        _ => return None,
    })
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{2028}' || c == '\u{2029}' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

impl Mobile {
    /// Read a secret file of this home (plain or encrypted).
    pub(crate) fn read_secret(&self, path: &Path) -> Result<[u8; 32]> {
        Ok(self.vault.lock().unwrap().read(path)?)
    }

    pub(crate) fn read_or_create_secret(&self, path: &Path) -> Result<[u8; 32]> {
        Ok(self.vault.lock().unwrap().read_or_create(path)?)
    }

    pub(crate) fn write_secret(&self, path: &Path, secret: &[u8; 32]) -> Result<()> {
        Ok(self.vault.lock().unwrap().write(path, secret)?)
    }

    /// Whether this node's keys are encrypted.
    pub fn locked(&self) -> bool {
        self.vault.lock().unwrap().locked()
    }

    /// Set, change (`new`) or remove (`None`) the passphrase. If there is
    /// one, `current` must match it: someone with the phone unlocked
    /// shouldn't be able to change it. Errors as [`Mobile::start_unlocked`].
    pub fn set_passphrase(&self, current: Option<&str>, new: Option<&str>) -> Result<()> {
        let mut vault = self.vault.lock().unwrap();
        if vault.locked() {
            match Vault::open(&self.home, current) {
                Ok(_) => {}
                Err(VaultError::NeedsPassphrase | VaultError::WrongPassphrase) => {
                    bail!("WRONG_PASSPHRASE: that isn't the current passphrase")
                }
                Err(e) => return Err(e.into()),
            }
        }
        *vault = match new {
            Some(p) => vault.set_passphrase(p)?,
            None => vault.remove_passphrase()?,
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_strings_are_escaped() {
        let mut s = String::new();
        push_json_str(&mut s, "a\"b\\c\nd\u{1}e\u{2028}é");
        assert_eq!(s, concat!(r#""a\"b\\c\nd\u0001e"#, r"\u2028", "\u{e9}\""));
    }
}
