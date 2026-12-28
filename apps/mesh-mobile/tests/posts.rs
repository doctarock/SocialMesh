//! Replies, anonymous posts, photos and filters through the phone API.

use socialmesh::{Mobile, Options};

fn seg(m: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = vec![0xFF, m];
    v.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    v.extend_from_slice(payload);
    v
}

/// A small JPEG carrying EXIF with a location in it.
fn photo_with_gps() -> Vec<u8> {
    let mut f = vec![0xFF, 0xD8];
    f.extend(seg(0xE0, b"JFIF\0\x01\x02\0\0\x01\0\x01\0\0"));
    f.extend(seg(0xE1, b"Exif\0\0GPS -12.3456 123.4567 Phone 7"));
    f.extend(seg(0xDB, &[0u8; 65]));
    f.extend(seg(0xDA, &[1, 1, 0, 0, 63, 0]));
    f.extend([0x12, 0x34, 0x56]);
    f.extend([0xFF, 0xD9]);
    f
}

fn field<'a>(json: &'a str, key: &str) -> Vec<&'a str> {
    let pat = format!("\"{key}\":");
    json.match_indices(&pat)
        .map(|(i, _)| {
            let rest = &json[i + pat.len()..];
            let end = rest.find([',', '}']).unwrap();
            rest[..end].trim_matches('"')
        })
        .collect()
}

fn phone() -> (tempfile::TempDir, Mobile) {
    let d = tempfile::tempdir().unwrap();
    let m = Mobile::start(d.path(), Options { beacon: false, lan: false }).unwrap();
    (d, m)
}

#[test]
fn a_thread_holds_replies_as_you_and_anonymously() {
    let (_d, m) = phone();
    let root = m.post("Water plan meeting Thursday?", None, false, &[]).unwrap();
    let r1 = m.post("I'll be there", Some(&root), false, &[]).unwrap();
    let r2 = m.post("Who's organising?", Some(&root[..12]), true, &[]).unwrap();
    let r3 = m.post("Me", Some(&r2), false, &[]).unwrap();

    let anon = m.anonymous_in_thread(&r3).unwrap();
    assert_eq!(anon, m.anonymous_in_thread(&root).unwrap(), "one anonymous key per thread");
    let t = m.thread(&root).unwrap();
    assert!(t.contains(&format!("\"anonymous_as\":\"{anon}\"")), "{t}");
    // Depth first, oldest reply first. The anonymous reply's time is
    // rounded down to the minute, so it sorts before the first one.
    let ids = field(&t, "id");
    assert_eq!(ids, [root.as_str(), r2.as_str(), r3.as_str(), r1.as_str()], "{t}");
    assert_eq!(field(&t, "depth"), ["0", "1", "2", "1"]);
    // The anonymous reply is signed by the thread key, not the identity,
    // and still shows as this person's own here.
    assert_eq!(field(&t, "mine"), ["true", "true", "true", "true"]);
    let authors = field(&t, "author");
    assert_eq!(authors[1], anon);
    assert_ne!(authors[1], authors[0]);
    // Another thread gets another anonymous key.
    let other = m.post("Another topic", None, false, &[]).unwrap();
    assert_ne!(m.anonymous_in_thread(&other).unwrap(), anon);

    // The feed lists only the threads, with their reply counts.
    let feed = m.feed_json(10).unwrap();
    assert!(!feed.contains(&r1), "{feed}");
    assert!(feed.contains("\"replies\":2"), "{feed}");
}

#[test]
fn an_anonymous_post_is_ownerless_and_not_announced_from_here() {
    let (_d, m) = phone();
    let id = m.post("No name on this one", None, true, &[]).unwrap();
    // It goes by the private route: not in this phone's feed of its own
    // posts, and stored as if relayed.
    let feed = m.feed_json(10).unwrap();
    assert!(!feed.contains(&id) || feed.contains("\"author\":null"), "{feed}");
    assert!(!feed.contains("\"mine\":true"), "{feed}");
}

#[test]
fn photos_lose_their_location_and_can_be_read_back() {
    let (_d, m) = phone();
    let jpeg = photo_with_gps();
    let id = m.post("The creek after the rain", None, false, std::slice::from_ref(&jpeg)).unwrap();
    let feed = m.feed_json(10).unwrap();
    assert!(feed.contains("\"photos\":[{\"type\":\"image/jpeg\""), "{feed}");
    assert!(feed.contains("\"have\":true"), "{feed}");
    let back = m.photo(&id, 0).unwrap().expect("own photo is here");
    assert!(back.starts_with(&[0xFF, 0xD8]));
    assert!(!back.windows(3).any(|w| w == b"GPS"), "location survived");
    assert!(m.photo(&id, 1).is_err());

    // Photo only, no text, is fine; nothing at all, or a non-image, isn't.
    m.post("", None, false, std::slice::from_ref(&jpeg)).unwrap();
    assert!(m.post("  ", None, false, &[]).is_err());
    assert!(m.post("x", None, false, &[b"GIF89a....".to_vec()]).is_err());
    assert!(m.post("x", None, false, &vec![jpeg; socialmesh::MAX_PHOTOS + 1]).is_err());
}

#[test]
fn muted_authors_and_ownerless_posts_can_be_hidden() {
    let (_d, a) = phone();
    let mine = a.post("Hello", None, false, &[]).unwrap();
    let reply = a.post("Replying to myself", Some(&mine), false, &[]).unwrap();
    let feed = a.feed_json(10).unwrap();
    let author = field(&feed, "author_id")[0].to_string();
    assert!(author.len() > 60 && author != "null", "{feed}");

    // Muting hides their posts from the feed, and their replies' text in threads.
    a.mute(&author, true).unwrap();
    assert!(a.filters_json().contains(&author));
    assert!(!a.feed_json(10).unwrap().contains(&mine));
    let t = a.thread(&mine).unwrap();
    assert!(t.contains(&format!("{{\"id\":\"{reply}\",\"depth\":1,\"muted\":true}}")), "{t}");
    assert!(!t.contains("Replying to myself"), "{t}");
    a.mute(&author, false).unwrap();
    assert!(a.feed_json(10).unwrap().contains(&mine));
    assert!(a.mute("not an id", true).is_err());

    a.set_hide_ownerless(true).unwrap();
    assert!(a.filters_json().contains("\"hide_ownerless\":true"));
    a.set_hide_ownerless(false).unwrap();
    assert!(a.filters_json().starts_with("{\"hide_ownerless\":false"));
}
