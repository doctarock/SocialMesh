//! Two phone nodes whose "Bluetooth driver" is a pair of threads moving
//! encoded commands and events between the library and the simulated air,
//! the way the Android driver does with the real radio.

use mesh_transport_ble::codec::{decode_command, encode_event};
use mesh_transport_ble::sim::{SimAir, SimConfig, SimDevice};
use mesh_transport_ble::Host;
use socialmesh::{Mobile, Options};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// What the app's driver does: pull commands, push events, nothing else.
fn driver(m: Arc<Mobile>, air: &SimAir, rt: &tokio::runtime::Runtime, x: f64) -> SimDevice {
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    let device = {
        let _g = rt.enter();
        air.attach(Host { commands: cmd_rx, events: ev_tx }, x, 0.0)
    };
    let m2 = m.clone();
    std::thread::spawn(move || {
        while let Some(bytes) = m2.next_radio_command(Duration::from_millis(100)).or(Some(vec![])) {
            if bytes.is_empty() {
                continue;
            }
            let c = decode_command(&bytes).expect("library sends valid commands");
            if cmd_tx.blocking_send(c).is_err() {
                return;
            }
        }
    });
    std::thread::spawn(move || {
        while let Some(ev) = ev_rx.blocking_recv() {
            assert!(m.radio_event(&encode_event(&ev)), "library refused a valid event");
        }
    });
    device
}

fn wait_for(what: &str, f: impl FnMut() -> bool) {
    wait_up_to(Duration::from_secs(20), what, f)
}

fn wait_up_to(limit: Duration, what: &str, mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn two_phones_sync_over_the_encoded_driver_interface() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let air = {
        let _g = rt.enter();
        SimAir::new(SimConfig::default())
    };
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let opts = Options { beacon: true, lan: false };
    let a = Arc::new(Mobile::start(da.path(), opts).unwrap());
    let b = Arc::new(Mobile::start(db.path(), opts).unwrap());
    let _da = driver(a.clone(), &air, &rt, 0.0);
    let _db = driver(b.clone(), &air, &rt, 10.0);

    wait_for("a Bluetooth link", || a.links().contains(" ble") && b.links().contains(" ble"));
    let id = a.publish("hello from a phone \"quoted\"\nsecond line").unwrap();
    wait_for("the post", || b.feed_json(10).unwrap().contains(&id));

    let feed = b.feed_json(10).unwrap();
    assert!(feed.contains(r#""mine":false"#), "{feed}");
    assert!(feed.contains(r#""body":"hello from a phone \"quoted\"\nsecond line""#), "{feed}");
    assert!(a.feed_json(10).unwrap().contains(r#""mine":true"#));

    // The UI's event stream says what happened.
    let mut lines = Vec::new();
    while let Some(l) = b.next_event(Duration::from_millis(100)) {
        lines.push(l);
    }
    assert!(lines.iter().any(|l| l.starts_with("Connected") && l.ends_with("over ble")), "{lines:?}");
    assert!(lines.iter().any(|l| l.starts_with("New post")), "{lines:?}");
}

#[test]
fn identity_survives_a_restart_and_matches_the_cli_format() {
    let dir = tempfile::tempdir().unwrap();
    let opts = Options { beacon: false, lan: false };
    let first = Mobile::start(dir.path(), opts).unwrap();
    let (me, link1) = first.ids();
    drop(first);
    let second = Mobile::start(dir.path(), opts).unwrap();
    let (me2, link2) = second.ids();
    assert_eq!(me, me2, "posting identity is stable");
    assert_ne!(link1, link2, "link key is fresh every run");
    let key = std::fs::read_to_string(dir.path().join("identity.key")).unwrap();
    assert_eq!(key.trim().len(), 64, "hex seed, like `mesh init`");
}

#[test]
fn a_passphrase_locks_the_keys_and_the_same_identity_comes_back() {
    let dir = tempfile::tempdir().unwrap();
    let opts = Options { beacon: false, lan: false };
    let m = Mobile::start(dir.path(), opts).unwrap();
    let (me, _) = m.ids();
    m.publish_site(socialmesh::SiteTarget::New, "Flyer", "index.html", vec![("index.html".into(), b"<p>hi".to_vec())], false)
        .unwrap();
    assert!(!m.locked());
    assert!(m.set_passphrase(None, Some("short")).is_err(), "too short");
    m.set_passphrase(None, Some("correct horse")).unwrap();
    assert!(m.locked());
    // Changing it needs the current one.
    assert!(m.set_passphrase(Some("wrong horse"), Some("x y z w v u")).unwrap_err().to_string().starts_with("WRONG_PASSPHRASE"));
    drop(m);

    assert!(Mobile::is_locked(dir.path()));
    let key = std::fs::read_to_string(dir.path().join("identity.key")).unwrap();
    assert!(key.starts_with("locked1:"), "{key}");
    let err = Mobile::start(dir.path(), opts).err().unwrap().to_string();
    assert!(err.starts_with("LOCKED"), "{err}");
    let err = Mobile::start_unlocked(dir.path(), opts, Some("nope nope")).err().unwrap().to_string();
    assert!(err.starts_with("WRONG_PASSPHRASE"), "{err}");

    let m = Mobile::start_unlocked(dir.path(), opts, Some("correct horse")).unwrap();
    assert_eq!(m.ids().0, me, "same identity after unlocking");
    assert!(m.my_sites_json().unwrap().contains(r#""key":"flyer""#), "site keys readable");
    m.set_passphrase(Some("correct horse"), None).unwrap();
    drop(m);
    assert!(!Mobile::is_locked(dir.path()));
    assert_eq!(Mobile::start(dir.path(), opts).unwrap().ids().0, me);
}

#[test]
fn a_photo_and_an_anonymous_reply_reach_the_other_phone() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let air = {
        let _g = rt.enter();
        SimAir::new(SimConfig::default())
    };
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let opts = Options { beacon: true, lan: false };
    let a = Arc::new(Mobile::start(da.path(), opts).unwrap());
    let b = Arc::new(Mobile::start(db.path(), opts).unwrap());
    let _da = driver(a.clone(), &air, &rt, 0.0);
    let _db = driver(b.clone(), &air, &rt, 10.0);
    wait_for("a Bluetooth link", || a.links().contains(" ble") && b.links().contains(" ble"));

    // A JPEG of ~150 KB: several pieces over Bluetooth.
    let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x43];
    jpeg.extend(std::iter::repeat_n(7u8, 65));
    jpeg.extend([0xFF, 0xDA, 0x00, 0x08, 1, 1, 0, 0, 63, 0]);
    jpeg.extend((0..150_000u32).map(|i| (i % 251) as u8 & 0x7f));
    jpeg.extend([0xFF, 0xD9]);
    let id = a.post("Flood level at the bridge", None, false, &[jpeg.clone()]).unwrap();
    wait_for("the post", || b.feed_json(10).unwrap().contains(&id));
    wait_for("the photo", || b.photo(&id, 0).unwrap().is_some());
    assert_eq!(b.photo(&id, 0).unwrap().unwrap(), jpeg);

    // B replies anonymously: it reaches A by the private route, signed by
    // B's key for this thread only. With no third phone to pass it on to, A
    // holds it until the stem embargo ends (20-50 s) and then publishes it.
    let reply = b.post("Higher than 2011", Some(&id), true, &[]).unwrap();
    let anon = b.anonymous_in_thread(&id).unwrap();
    wait_up_to(Duration::from_secs(70), "the anonymous reply", || a.thread(&id).unwrap().contains(&reply));
    let t = a.thread(&id).unwrap();
    assert!(t.contains(&format!("\"author\":\"{anon}\"")), "{t}");
    assert!(!t.contains(&b.ids().0), "B's identity shows: {t}");
}
