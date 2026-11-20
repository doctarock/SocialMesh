//! Wi-Fi Direct through the phone API: the app reports the group, the node
//! links over it and keeps those links apart from LAN ones. Loopback stands
//! in for the group's network.

use socialmesh::{Mobile, Options};
use std::time::{Duration, Instant};

fn phone() -> (tempfile::TempDir, Mobile) {
    let d = tempfile::tempdir().unwrap();
    // No LAN: Wi-Fi Direct must work with nothing else listening.
    let m = Mobile::start(d.path(), Options { beacon: false, lan: false }).unwrap();
    (d, m)
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn phones_in_a_group_link_over_wifi_and_sync() {
    let (_a, owner) = phone();
    let (_b, client) = phone();
    let post = owner.publish("Meet at the oval at 6").unwrap();

    // Nothing is listening until a group exists.
    let addr = owner.wifi_listen("127.0.0.1:0").unwrap();
    assert_eq!(owner.wifi_listen("127.0.0.1:0").unwrap(), addr, "same group: same listener");
    client.wifi_peer(&addr).unwrap();
    owner.wifi_peer(&addr).unwrap(); // its own address: ignored

    wait_for("a wifi link", || client.links().contains(" wifi") && owner.links().contains(" wifi"));
    wait_for("the post", || client.feed_json(10).unwrap().contains(&post));

    // The group goes: no more links accepted there.
    owner.wifi_stop();
    let port: u16 = addr.rsplit_once(':').unwrap().1.parse().unwrap();
    let refused = (0..50).any(|_| {
        std::thread::sleep(Duration::from_millis(50));
        std::net::TcpStream::connect(("127.0.0.1", port)).is_err()
    });
    assert!(refused, "still listening after the group went");
}

#[test]
fn only_literal_addresses() {
    let (_d, m) = phone();
    assert!(m.wifi_peer("relay.example.org").is_err());
    assert!(m.wifi_listen("not an address").is_err());
    m.wifi_peer("192.168.49.1").unwrap();
}
