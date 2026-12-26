//! Communities, copies from elsewhere and replies going out, through the phone API.

use mesh_crypto::Keypair;
use mesh_object::forum::{Body, Community, Copied, Mirror, Permit, Removed, KIND_PERMIT};
use mesh_object::{create, Author, Content};
use mesh_store::{Origin, Store};
use socialmesh::{Mobile, Options};

fn phone() -> (tempfile::TempDir, Mobile) {
    let d = tempfile::tempdir().unwrap();
    let m = Mobile::start(d.path(), Options { beacon: false, lan: false }).unwrap();
    (d, m)
}

#[test]
fn start_a_community_and_a_thread() {
    let (_d, m) = phone();
    assert!(m.new_community(" ", "").is_err());
    let c = m.new_community("Water plan", "Be kind").unwrap();
    let all = m.communities_json().unwrap();
    assert!(all.contains("\"name\":\"Water plan\"") && all.contains("\"followed\":true,\"mine\":true") && all.contains("\"host\":null"), "{all}");
    assert!(m.start_thread(&c, "two\nlines", "", false, &[], false).is_err());
    let t = m.start_thread(&c, "Meeting?", "Thursday", false, &[], false).unwrap();
    let anon = m.start_thread(&c, "Leak", "", true, &[], false).unwrap();
    m.reply("Yes", &t, false, &[], false).unwrap();
    let list = m.community_threads(&c, 10, false).unwrap();
    assert!(list.contains(&t) && list.contains(&anon) && list.contains("\"title\":\"Meeting?\",\"source\":null"), "{list}");
    assert!(m.feed_json(10).unwrap().contains(&t));
    m.follow_community(&c, false).unwrap();
    assert!(!m.feed_json(10).unwrap().contains(&t));
    assert!(m.start_thread(&c, "Out", "", false, &[], true).is_err(), "nowhere to send it");
}

#[test]
fn replies_to_copies_go_out_once_agreed() {
    let (d, m) = phone();
    let s = Store::open(d.path()).unwrap();
    let (bridge, place) = (Keypair::generate(), Keypair::generate());
    let put = |c: Content, k: &Keypair| {
        let o = create(c, Author::Signed(k)).unwrap();
        s.put(&o, &Origin::Import).unwrap();
        o.id().to_hex()
    };
    let copied = Some(Copied { bridge: bridge.public().id(), origin: "https://pie.example/c/w".into(), replies_out: true });
    put(Community { version: 1, name: "W".into(), copied, about: String::new() }.content().unwrap(), &place);
    let mirror = Mirror {
        source: "https://pie.example/post/1".into(),
        author: "https://pie.example/u/sam".into(),
        published: 1,
        updated: 1,
        community: place.public().id(),
        title: Some("Pipes".into()),
        text: "Old".into(),
    };
    let post = put(mirror.content().unwrap(), &bridge);
    let t = m.thread(&post).unwrap();
    assert!(t.contains("\"author\":\"@sam@pie.example\"") && t.contains("\"outlet\":\"pie.example\""), "{t}");

    let permits = || s.by_kind(KIND_PERMIT).unwrap();
    let e = m.reply("Hi", &post, false, &[], true).unwrap_err().to_string();
    assert!(e.starts_with("NOT_AGREED"), "{e}");
    assert_eq!(m.thread(&post).unwrap(), t, "refused before posting anything");
    m.set_outside(true, true, " Alex  P ").unwrap();
    assert!(m.reply("Hi", &post, true, &[], true).is_err(), "never anonymously");
    let r = m.reply("Hi", &post, false, &[], true).unwrap();
    let p = Permit::of(permits()[0].object()).unwrap();
    assert_eq!((p.name.as_deref(), p.bridge, p.withdraw), (Some("Alex P"), bridge.public().id(), false));
    let t = m.thread(&post).unwrap();
    assert!(t.contains("\"sent\":true"), "{t}");
    let here = m.reply("Just here", &post, false, &[], false).unwrap();
    assert_eq!(permits().len(), 1);
    assert!(m.withdraw(&here).is_err());
    m.withdraw(&r).unwrap();
    assert!(!m.thread(&post).unwrap().contains("\"sent\":true"));

    // Threads the community suggests hiding are left out, counted, and there on request.
    let address = place.public().id().to_hex();
    let hide = |on| {
        let c = mesh_forum::hide_content(&s, &place, &[mesh_crypto::Digest::from_hex(&post).unwrap()], on).unwrap();
        put(c, &place)
    };
    hide(true);
    assert!(!m.community_threads(&address, 10, false).unwrap().contains(&post));
    assert!(m.community_threads(&address, 10, true).unwrap().contains(&post));
    assert!(m.communities_json().unwrap().contains("\"threads\":0,\"hidden\":1"));
    hide(false);
    assert!(m.communities_json().unwrap().contains("\"threads\":1,\"hidden\":0"));

    // Muting someone there mutes them, not everything their bridge copies.
    m.mute("https://pie.example/u/sam", true).unwrap();
    assert!(!m.community_threads(&place.public().id().to_hex(), 10, false).unwrap().contains(&post));
    m.mute("https://pie.example/u/sam", false).unwrap();
    // A copied comment that's removed keeps its place while it has replies.
    let c = Mirror { source: "https://pie.example/c/2".into(), title: None, ..mirror };
    let mut content = c.content().unwrap();
    content.parent = Some(mesh_crypto::Digest::from_hex(&post).unwrap());
    let comment = put(content, &bridge);
    m.reply("Answer", &comment, false, &[], false).unwrap();
    put(Removed { source: c.source }.content().unwrap(), &bridge);
    let t = m.thread(&post).unwrap();
    assert!(t.contains("\"removed\":true") && t.contains("Answer"), "{t}");
}
