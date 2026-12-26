//! The bridge against a stand-in forum server on this machine: real HTTP,
//! real signatures, made-up people.

use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::response::IntoResponse;
use axum::Router;
use mesh_bridge::bridge::{init, server_of, Bridge, Limits, PUBLIC};
use mesh_bridge::sig::{self, Key};
use mesh_bridge::server;
use mesh_crypto::{Digest, Keypair};
use mesh_forum::{Held, Item, Outlet};
use mesh_object::forum::{Body, Mirror, Thread};
use mesh_object::{create, Author, Content, VerifiedObject};
use mesh_store::Origin;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::IntoFuture;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// A forum server: documents to serve, and what arrived in its inbox.
#[derive(Clone)]
struct Forum {
    base: String,
    docs: Arc<Mutex<HashMap<String, Value>>>,
    inbox: Arc<Mutex<Vec<(String, Value)>>>,
    refusing: Arc<AtomicBool>,
    key: Arc<Vec<u8>>,
}

async fn serve_forum(State(f): State<Forum>, req: Request) -> impl IntoResponse {
    let path = req.uri().path().to_string();
    let kind = [("content-type", "application/activity+json")];
    if req.method() == "POST" {
        if f.refusing.load(Ordering::SeqCst) {
            return (axum::http::StatusCode::BAD_REQUEST, kind, "can't read your actor".into());
        }
        let headers: HashMap<String, String> =
            req.headers().iter().map(|(k, v)| (k.to_string(), v.to_str().unwrap().to_string())).collect();
        let body = to_bytes(req.into_body(), 1 << 20).await.unwrap();
        // As strict as we are: everything the bridge sends must check out.
        let signed = sig::read(&headers, server_of(&f.base), &path, &body, SystemTime::now()).unwrap();
        let actor: Value = reqwest::get(signed.key_id.split('#').next().unwrap()).await.unwrap().bytes().await.map(|b| serde_json::from_slice(&b).unwrap()).unwrap();
        signed.verify(actor["publicKey"]["publicKeyPem"].as_str().unwrap()).unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["actor"], actor["id"]);
        f.inbox.lock().unwrap().push((actor["id"].as_str().unwrap().into(), v));
        return (axum::http::StatusCode::ACCEPTED, kind, String::new());
    }
    match f.docs.lock().unwrap().get(&path) {
        Some(d) => (axum::http::StatusCode::OK, kind, d.to_string()),
        None => (axum::http::StatusCode::NOT_FOUND, kind, String::new()),
    }
}

impl Forum {
    async fn start() -> Forum {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let f = Forum {
            base: format!("http://{}", l.local_addr().unwrap()),
            docs: Arc::default(),
            inbox: Arc::default(),
            refusing: Arc::default(),
            key: Arc::new(Key::generate().unwrap()),
        };
        f.actor("/c/water", "Group", "The water plan. <b>Be kind.</b>");
        f.actor("/u/sam", "Person", "gardener");
        f.actor("/u/shy", "Person", "<p>please <a href='x'>#<span>nobridge</span></a></p>");
        tokio::spawn(axum::serve(l, Router::new().fallback(serve_forum).with_state(f.clone())).into_future());
        f
    }
    fn url(&self, p: &str) -> String {
        format!("{}{p}", self.base)
    }
    fn put(&self, path: &str, doc: Value) {
        self.docs.lock().unwrap().insert(path.into(), doc);
    }
    fn actor(&self, path: &str, kind: &str, summary: &str) {
        let id = self.url(path);
        let pem = Key::public_pem(&self.key).unwrap();
        self.put(path, json!({
            "id": id, "type": kind, "name": "Water plan", "preferredUsername": path.rsplit('/').next(), "summary": summary,
            "inbox": self.url("/inbox"),
            "publicKey": {"id": format!("{id}#main-key"), "owner": id, "publicKeyPem": pem},
        }));
    }
    fn post(&self, n: &str, by: &str, body: &str, updated: Option<&str>) -> Value {
        json!({
            "id": self.url(n), "type": "Page", "attributedTo": self.url(by), "name": format!("Title {n}"),
            "to": [self.url("/c/water"), PUBLIC], "content": format!("<p>{body}</p>"), "mediaType": "text/html",
            "published": "2026-01-02T03:04:05Z", "updated": updated,
        })
    }
    fn comment(&self, n: &str, by: &str, on: &str, body: &str) -> Value {
        json!({
            "id": self.url(n), "type": "Note", "attributedTo": self.url(by), "inReplyTo": on, "to": [PUBLIC],
            "cc": [self.url("/c/water")], "content": body, "source": {"content": body, "mediaType": "text/markdown"},
            "published": "2026-01-02T03:05:05Z",
        })
    }
    /// POST to the bridge as one of our actors; the status it answers.
    async fn send(&self, to: &World, actor: &str, v: &Value) -> u16 {
        let id = self.url(actor);
        let body = v.to_string();
        let key = Key::load(&self.key).unwrap();
        let mut r = reqwest::Client::new().post(to.b.url("/inbox")).body(body.clone());
        for (k, v) in key.headers(&format!("{id}#main-key"), "POST", &to.b.domain, "/inbox", Some(body.as_bytes())).unwrap() {
            r = r.header(k, v);
        }
        r.send().await.unwrap().status().as_u16()
    }
    async fn announce(&self, to: &World, kind: &str, by: &str, object: Value) {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let a = json!({
            "id": self.url(&format!("/a/{n}")), "type": "Announce", "actor": self.url("/c/water"), "to": [PUBLIC],
            "object": {"id": self.url(&format!("/i/{n}")), "type": kind, "actor": self.url(by), "object": object},
        });
        assert_eq!(self.send(to, "/c/water", &a).await, 202);
        to.b.process_incoming().await.unwrap();
    }
    fn received(&self, kind: &str) -> Vec<(String, Value)> {
        self.inbox.lock().unwrap().iter().filter(|(_, v)| v["type"] == kind).cloned().collect()
    }
}

struct World {
    b: Arc<Bridge>,
    _home: tempfile::TempDir,
}

impl World {
    async fn start(limits: Limits) -> World {
        let home = tempfile::tempdir().unwrap();
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        init(home.path(), &l.local_addr().unwrap().to_string(), "Kim, kim@bridge.example").unwrap();
        let b = Arc::new(Bridge::open_with(home.path(), true, limits).unwrap());
        tokio::spawn(axum::serve(l, server::router(b.clone())).into_future());
        World { b, _home: home }
    }
    /// Follow the forum's community and have it say yes.
    async fn joined(f: &Forum, limits: Limits) -> World {
        let w = World::start(limits).await;
        w.b.follow(&f.url("/c/water"), true).await.unwrap();
        w.b.deliver().await.unwrap();
        let ask = f.received("Follow").pop().unwrap().1;
        assert_eq!(ask["object"], f.url("/c/water"));
        let yes = json!({"id": f.url("/yes"), "type": "Accept", "actor": f.url("/c/water"), "object": ask});
        assert_eq!(f.send(&w, "/c/water", &yes).await, 202);
        w.b.process_incoming().await.unwrap();
        assert_eq!(w.b.db(|d| d.communities()).unwrap()[0].state, "accepted");
        w
    }
    fn community(&self) -> Held {
        self.b.store(mesh_forum::communities).unwrap().remove(0)
    }
    fn threads(&self) -> Vec<VerifiedObject> {
        let c = self.community();
        self.b.store(|s| mesh_forum::threads(s, &c, 100, false)).unwrap()
    }
    fn replies(&self, id: &Digest) -> Vec<VerifiedObject> {
        let items = self.b.store(|s| mesh_forum::replies(s, id)).unwrap();
        items.into_iter().filter_map(|i| if let Item::Post(o) = i { Some(*o) } else { None }).collect()
    }
    /// Something arriving over the mesh.
    fn arrive(&self, c: Content, k: Option<&Keypair>) -> VerifiedObject {
        let o = create(c, k.map_or(Author::Ownerless, Author::Signed)).unwrap();
        self.b.store(|s| s.put(&o, &Origin::Import)).unwrap();
        o
    }
    /// A reply with a permit, as a client publishes them.
    fn reply(&self, to: &Digest, text: &str, k: &Keypair) -> VerifiedObject {
        let out = self.outlet(to).expect("the reply can go out");
        let o = self.arrive(Content::post(text).reply_to(*to), Some(k));
        self.arrive(mesh_forum::permit_content(&o.id(), &out, Some("Alex P"), false).unwrap(), Some(k));
        o
    }
    fn outlet(&self, to: &Digest) -> Option<Outlet> {
        self.b.store(|s| mesh_forum::reply_outlet(s, to)).unwrap()
    }
    async fn go(&self) {
        self.b.process_mesh(true).unwrap();
        self.b.deliver().await.unwrap();
    }
}

fn text(o: &VerifiedObject) -> String {
    Mirror::of(o.object()).unwrap().text
}

#[tokio::test(flavor = "multi_thread")]
async fn copies_edits_and_removals_reach_the_mesh() {
    let f = Forum::start().await;
    let w = World::joined(&f, Limits::default()).await;
    let c = w.community();
    assert!(c.community.name.starts_with("Water plan · 127.0.0.1"));
    assert!(c.community.about.contains("Kim") && c.community.about.contains("The water plan. Be kind."));

    let p = f.post("/post/1", "/u/sam", "Meet <b>Thursday</b>", None);
    f.announce(&w, "Create", "/u/sam", p.clone()).await;
    f.announce(&w, "Create", "/u/sam", p).await; // sent twice
    let t = w.threads();
    assert_eq!(t.len(), 1);
    let m = Mirror::of(t[0].object()).unwrap();
    assert_eq!((m.title.as_deref(), m.text.as_str()), (Some("Title /post/1"), "Meet Thursday"));
    assert_eq!(m.author, f.url("/u/sam"));
    assert_eq!(m.published, 1_767_323_045_000);
    assert_eq!(t[0].object().author.unwrap().id(), w.b.identity(), "signed by the bridge, not as its author");

    // A comment two levels down, whose parent we haven't seen: both are copied.
    f.put("/comment/1", f.comment("/comment/1", "/u/sam", &f.url("/post/1"), "first"));
    f.announce(&w, "Create", "/u/sam", f.comment("/comment/2", "/u/sam", &f.url("/comment/1"), "second")).await;
    let first = w.replies(&t[0].id());
    assert_eq!(first.iter().map(text).collect::<Vec<_>>(), ["first"]);
    assert_eq!(w.replies(&first[0].id()).iter().map(text).collect::<Vec<_>>(), ["second"]);

    // An edit replaces, keeping the comments; an older one arriving late doesn't.
    f.announce(&w, "Update", "/u/sam", f.post("/post/1", "/u/sam", "Meet Friday", Some("2026-01-03T00:00:00Z"))).await;
    f.announce(&w, "Update", "/u/sam", f.post("/post/1", "/u/sam", "Meet Monday", Some("2026-01-02T12:00:00Z"))).await;
    let t = w.threads();
    assert_eq!(t.iter().map(text).collect::<Vec<_>>(), ["Meet Friday"]);
    assert_eq!(w.replies(&t[0].id()).len(), 1);

    // Removed, sent again (stays removed), then restored by a moderator.
    f.announce(&w, "Delete", "/u/mod", json!(f.url("/post/1"))).await;
    assert!(w.threads().is_empty());
    let p = f.post("/post/1", "/u/sam", "Meet Friday", Some("2026-01-03T00:00:00Z"));
    f.announce(&w, "Create", "/u/sam", p.clone()).await;
    assert!(w.threads().is_empty());
    f.put("/post/1", p);
    f.announce(&w, "Undo", "/u/mod", json!({"type": "Delete", "object": f.url("/post/1")})).await;
    assert_eq!(w.threads().len(), 1);

    // The account goes, and everything it wrote.
    let gone = json!({"id": f.url("/gone"), "type": "Delete", "actor": f.url("/u/sam"), "object": f.url("/u/sam")});
    assert_eq!(f.send(&w, "/u/sam", &gone).await, 202);
    w.b.process_incoming().await.unwrap();
    assert!(w.threads().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn joining_survives_a_refusal_and_a_lost_yes() {
    let f = Forum::start().await;
    let w = World::start(Limits::default()).await;
    let state = || w.b.db(|d| d.communities()).unwrap()[0].state.clone();
    f.refusing.store(true, Ordering::SeqCst);
    w.b.follow(&f.url("/c/water"), true).await.unwrap();
    w.b.deliver().await.unwrap();
    f.refusing.store(false, Ordering::SeqCst);
    let later = mesh_object::now_ms() + 2 * 60_000;
    assert_eq!(w.b.db(|d| d.due_deliveries(later, 9)).unwrap().len(), 1, "asked again later");
    assert_eq!(state(), "pending");
    // Posts start arriving without the Accept ever having come, as from Lemmy.
    f.announce(&w, "Create", "/u/sam", f.post("/post/1", "/u/sam", "hello", None)).await;
    assert_eq!((state().as_str(), w.threads().len()), ("accepted", 1));
    // But not after we've left.
    w.b.leave(&f.url("/c/water"), false).unwrap();
    f.announce(&w, "Create", "/u/sam", f.post("/post/2", "/u/sam", "late", None)).await;
    assert_eq!((state().as_str(), w.threads().len()), ("left", 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_account_takes_its_key_with_it() {
    let f = Forum::start().await;
    let w = World::joined(&f, Limits::default()).await;
    f.announce(&w, "Create", "/u/sam", f.post("/post/1", "/u/sam", "hello", None)).await;
    let gone = json!({"id": f.url("/gone"), "type": "Delete", "actor": f.url("/u/sam"), "object": f.url("/u/sam")});
    let body = gone.to_string();
    // Signed by someone else, while the account is still there.
    let forged = || async {
        let key = Key::load(&Key::generate().unwrap()).unwrap();
        let mut r = reqwest::Client::new().post(w.b.url("/inbox")).body(body.clone());
        for (k, v) in key.headers(&f.url("/u/sam#main-key"), "POST", &w.b.domain, "/inbox", Some(body.as_bytes())).unwrap() {
            r = r.header(k, v);
        }
        r.send().await.unwrap().status().as_u16()
    };
    assert_eq!(forged().await, 401);
    // Days later: we no longer remember the key, and the account is gone.
    w.b.db(|d| d.cache_actor(&f.url("/u/sam"), "{}", 0)).unwrap();
    f.docs.lock().unwrap().remove("/u/sam");
    assert_eq!(f.send(&w, "/u/sam", &gone).await, 202);
    w.b.process_incoming().await.unwrap();
    assert!(w.threads().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn bans_that_remove_posts_remove_the_copies() {
    let f = Forum::start().await;
    let w = World::joined(&f, Limits::default()).await;
    f.actor("/u/lee", "Person", "");
    for (n, by) in [("/post/1", "/u/sam"), ("/post/2", "/u/lee")] {
        f.announce(&w, "Create", by, f.post(n, by, "hello", None)).await;
    }
    let ban = |who: &str, target: String, remove: bool| {
        json!({"id": f.url(&format!("/ban{who}{remove}")), "type": "Block", "actor": f.url("/u/mod"), "object": f.url(who), "target": target, "removeData": remove})
    };
    let community = |b: Value| json!({"id": format!("{}/a", b["id"].as_str().unwrap()), "type": "Announce", "actor": f.url("/c/water"), "object": b});
    let go = |by: &'static str, v: Value| {
        let (f, w) = (&f, &w);
        async move {
            assert_eq!(f.send(w, by, &v).await, 202);
            w.b.process_incoming().await.unwrap();
            w.threads().len()
        }
    };
    assert_eq!(go("/c/water", community(ban("/u/sam", f.url("/c/water"), false))).await, 2, "banned, posts kept");
    assert_eq!(go("/c/water", community(ban("/u/sam", f.url("/c/water"), true))).await, 1);
    // The whole server: only its own people, and only when it says so itself.
    f.actor("/u/mod", "Person", "");
    let other = Forum::start().await;
    other.actor("/u/mod", "Person", "");
    let mut foreign = ban("/u/lee", other.url("/"), true);
    foreign["actor"] = json!(other.url("/u/mod"));
    assert_eq!(other.send(&w, "/u/mod", &foreign).await, 202);
    w.b.process_incoming().await.unwrap();
    assert_eq!(w.threads().len(), 1, "another server has no say");
    assert_eq!(go("/u/mod", ban("/u/lee", f.url("/"), true)).await, 0);
    // Servers ask who we are at our front page.
    let me = reqwest::Client::new().get(w.b.url("/")).header("accept", "application/activity+json").send().await.unwrap();
    let me: Value = serde_json::from_slice(&me.bytes().await.unwrap()).unwrap();
    assert_eq!((&me["type"], &me["id"]), (&json!("Application"), &json!(w.b.url("/"))));
}

#[tokio::test(flavor = "multi_thread")]
async fn what_should_not_be_copied_is_not() {
    let f = Forum::start().await;
    let w = World::joined(&f, Limits { copies: 3, ..Limits::default() }).await;
    f.announce(&w, "Create", "/u/shy", f.post("/post/1", "/u/shy", "opted out", None)).await;
    let mut private = f.post("/post/2", "/u/sam", "private", None);
    private["to"] = json!([f.url("/c/water")]);
    f.announce(&w, "Create", "/u/sam", private).await;
    let mut sensitive = f.post("/post/3", "/u/sam", "sensitive", None);
    sensitive["sensitive"] = json!(true);
    f.announce(&w, "Create", "/u/sam", sensitive).await;
    // Words put in the mouth of someone on another server.
    let other = Forum::start().await;
    let mut forged = other.post("/post/9", "/u/sam", "forged", None);
    forged["to"] = json!([f.url("/c/water"), PUBLIC]);
    f.announce(&w, "Create", "/u/sam", forged.clone()).await;
    let mut lent = f.post("/post/4", "/u/sam", "lent name", None);
    lent["attributedTo"] = json!(other.url("/u/sam"));
    f.announce(&w, "Create", "/u/sam", lent).await;
    assert!(w.threads().is_empty());

    // The real thing, where that server does have it.
    forged["content"] = json!("genuine");
    other.put("/post/9", forged);
    f.announce(&w, "Create", "/u/sam", json!(other.url("/post/9"))).await;
    assert_eq!(w.threads().iter().map(text).collect::<Vec<_>>(), ["genuine"]);

    // Only so many a day.
    for n in 10..15 {
        f.announce(&w, "Create", "/u/sam", f.post(&format!("/post/{n}"), "/u/sam", "busy", None)).await;
    }
    assert_eq!(w.threads().len(), 3);

    // Someone asks the operator: old copies go, no new ones come.
    w.b.exclude(&f.url("/u/sam")).unwrap();
    assert_eq!(w.threads().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_followed_community_with_a_good_signature_is_heard() {
    let f = Forum::start().await;
    let w = World::joined(&f, Limits::default()).await;
    let page = f.post("/post/1", "/u/sam", "x", None);
    let announce = |id: &str, actor: String| json!({"id": f.url(id), "type": "Announce", "actor": actor, "object": {"type": "Create", "object": page}});

    // Signed by a person, claiming to be the community.
    assert_eq!(f.send(&w, "/u/sam", &announce("/a", f.url("/c/water"))).await, 400);
    // Not signed at all.
    let r = reqwest::Client::new().post(w.b.url("/inbox")).body(announce("/b", f.url("/c/water")).to_string()).send().await.unwrap();
    assert_eq!(r.status(), 401);
    // Properly signed by a community nobody asked for.
    f.actor("/c/other", "Group", "");
    assert_eq!(f.send(&w, "/c/other", &announce("/c", f.url("/c/other"))).await, 202);
    w.b.process_incoming().await.unwrap();
    assert!(w.threads().is_empty());
    // One person deleting another's post.
    f.announce(&w, "Create", "/u/sam", page.clone()).await;
    let theft = json!({"id": f.url("/d"), "type": "Delete", "actor": f.url("/u/shy"), "object": f.url("/post/1")});
    assert_eq!(f.send(&w, "/u/shy", &theft).await, 202);
    w.b.process_incoming().await.unwrap();
    assert_eq!(w.threads().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_goes_out_and_the_answer_comes_back() {
    let f = Forum::start().await;
    let w = World::joined(&f, Limits::default()).await;
    f.announce(&w, "Create", "/u/sam", f.post("/post/1", "/u/sam", "Meet Thursday?", None)).await;
    let root = w.threads()[0].id();
    let alex = Keypair::generate();
    let mine = w.reply(&root, "Yes, <7pm>", &alex);
    w.go().await;
    w.go().await; // nothing twice

    let sent = f.received("Create");
    assert_eq!(sent.len(), 1);
    let (actor, note) = (&sent[0].0, &sent[0].1["object"]);
    assert_eq!(note["type"], "Note");
    assert_eq!(note["inReplyTo"], f.url("/post/1"));
    assert_eq!(note["content"], "<p>Yes, &lt;7pm&gt;</p>\n");
    assert_eq!(note["attributedTo"], *actor);
    assert!(note["cc"].as_array().unwrap().contains(&json!(f.url("/u/sam"))), "its author hears of it");
    let who: Value = serde_json::from_slice(&reqwest::get(actor).await.unwrap().bytes().await.unwrap()).unwrap();
    assert_eq!(who["name"], "Alex P (via SocialMesh)");
    assert!(who["summary"].as_str().unwrap().contains(&alex.public().id().to_hex()));
    assert!(who["summary"].as_str().unwrap().contains("#nobridge"), "other bridges leave it alone");
    let name = who["preferredUsername"].as_str().unwrap();
    let finger = w.b.webfinger_doc(&format!("acct:{name}@{}", w.b.domain)).unwrap().unwrap();
    assert_eq!(finger["links"][0]["href"], *actor);

    // The community sends our own reply back to us: not copied.
    f.announce(&w, "Create", "/u/x", note.clone()).await;
    assert_eq!(w.replies(&root).len(), 1);
    // Sam's answer lands under the original on the mesh, and can be answered in turn.
    let url = note["id"].as_str().unwrap();
    f.announce(&w, "Create", "/u/sam", f.comment("/comment/5", "/u/sam", url, "See you there")).await;
    let back = w.replies(&mine.id());
    assert_eq!(back.iter().map(text).collect::<Vec<_>>(), ["See you there"]);
    let next = w.reply(&back[0].id(), "Bring a map", &alex);
    w.go().await;
    let sent = f.received("Create");
    assert_eq!(sent[1].1["object"]["inReplyTo"], f.url("/comment/5"));
    assert_eq!(sent[1].0, sent[0].0, "the same account");

    // Taken back.
    let c = w.b.store(|s| mesh_forum::withdraw_content(s, &next)).unwrap();
    w.arrive(c, Some(&alex));
    w.go().await;
    let gone = f.received("Delete");
    assert_eq!(gone[0].1["object"], sent[1].1["object"]["id"]);
    assert_eq!(reqwest::get(gone[0].1["object"].as_str().unwrap()).await.unwrap().status(), 410);
    assert_eq!(w.outlet(&next.id()), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_leaves_without_its_authors_say() {
    let f = Forum::start().await;
    let w = World::joined(&f, Limits { new_person: 2, ..Limits::default() }).await;
    f.announce(&w, "Create", "/u/sam", f.post("/post/1", "/u/sam", "Hi", None)).await;
    let root = w.threads()[0].id();
    let (alex, eve) = (Keypair::generate(), Keypair::generate());
    let out = w.outlet(&root).unwrap();
    let permit = |id: &Digest| mesh_forum::permit_content(id, &out, None, false).unwrap();

    // No permit; an ownerless post; someone else's permit; another bridge's.
    let quiet = w.arrive(Content::post("just us").reply_to(root), Some(&alex));
    let nameless = w.arrive(Content::post("nobody").reply_to(root), None);
    w.arrive(permit(&nameless.id()), Some(&eve));
    w.arrive(permit(&quiet.id()), Some(&eve));
    let other = Outlet { bridge: eve.public().id(), ..out.clone() };
    w.arrive(mesh_forum::permit_content(&quiet.id(), &other, None, false).unwrap(), Some(&alex));
    // A permit for a reply whose parent never went out.
    let under = w.arrive(Content::post("under it").reply_to(quiet.id()), Some(&alex));
    w.arrive(permit(&under.id()), Some(&alex));
    w.go().await;
    assert!(f.received("Create").is_empty());

    // The parent goes, so the reply waiting on it can.
    w.arrive(permit(&quiet.id()), Some(&alex));
    w.go().await;
    w.go().await;
    assert_eq!(f.received("Create").len(), 2);

    // A third is over the limit for someone new; approval lets it through.
    w.reply(&root, "third", &alex);
    w.go().await;
    assert_eq!(f.received("Create").len(), 2);
    w.b.db(|d| d.set_account_state(&alex.public().id(), "approved")).unwrap();
    w.go().await;
    assert_eq!(f.received("Create").len(), 3);

    // Banned there, then blocked here.
    let me = f.received("Create")[0].0.clone();
    f.announce(&w, "Block", "/u/mod", json!(me)).await;
    w.reply(&root, "banned", &alex);
    w.go().await;
    assert_eq!(f.received("Create").len(), 3);
    f.announce(&w, "Undo", "/u/mod", json!({"type": "Block", "object": me})).await;
    w.reply(&root, "back", &alex);
    w.go().await;
    assert_eq!(f.received("Create").len(), 4);
    w.b.block(&alex.public().id()).unwrap();
    w.reply(&root, "blocked", &alex);
    w.go().await;
    assert_eq!(f.received("Create").len(), 4);
    assert_eq!(reqwest::get(&me).await.unwrap().status(), 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_thread_goes_out_with_its_title() {
    let f = Forum::start().await;
    let w = World::joined(&f, Limits::default()).await;
    let c = w.community();
    let alex = Keypair::generate();
    let t = Thread { community: c.address, title: "Pipes".into(), text: "**Old** ones <script>".into() };
    let o = w.arrive(t.content().unwrap(), Some(&alex));
    let out = mesh_forum::thread_outlet(&c).unwrap();
    w.arrive(mesh_forum::permit_content(&o.id(), &out, None, false).unwrap(), Some(&alex));
    w.go().await;
    let page = f.received("Create").pop().unwrap().1["object"].clone();
    assert_eq!((page["type"].as_str(), page["name"].as_str()), (Some("Page"), Some("Pipes")));
    let html = page["content"].as_str().unwrap();
    assert!(html.contains("<strong>Old</strong>") && !html.contains("<script>"), "{html}");

    // Leaving: replies stop going out, and copies can be taken back.
    f.announce(&w, "Create", "/u/sam", f.post("/post/1", "/u/sam", "Hi", None)).await;
    assert_eq!(w.threads().len(), 2);
    assert_eq!(w.b.leave(&f.url("/c/water"), true).unwrap(), 1);
    assert_eq!(w.threads().len(), 1, "the mesh's own thread stays");
    assert_eq!(mesh_forum::thread_outlet(&w.community()), None);
    w.b.deliver().await.unwrap();
    assert_eq!(f.received("Undo")[0].1["object"]["type"], "Follow");
}

#[test]
fn a_bridge_never_uses_your_identity() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("identity.key"), "x").unwrap();
    let e = init(home.path(), "bridge.example", "Kim").unwrap_err();
    assert!(e.to_string().contains("never yours"));
}
