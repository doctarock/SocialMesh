//! The bridge's state, identity and published documents. What it does with
//! messages from other servers is in `inbound`; with mesh posts, `outbound`.

use crate::db::{Account, Community, Db, Item, ItemBy, Sent};
use crate::net::{Fetched, Net};
use crate::sig::{Key, Signed};
use crate::text::{escape, html_to_text};
use anyhow::{bail, Context, Result};
use mesh_crypto::vault::Vault;
use mesh_crypto::{Digest, Keypair};
use mesh_object::forum::{self, clean_line, Body, Copied, Removed, MAX_NAME_CHARS};
use mesh_object::{create, Author, Content, VerifiedObject};
use mesh_store::{Origin, Store};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub const PUBLIC: &str = "https://www.w3.org/ns/activitystreams#Public";
/// In the profile of someone who doesn't want to be copied. Our own accounts
/// carry the first, so bridges never copy each other's.
pub const OPT_OUT: [&str; 2] = ["#nobridge", "#nobot"];
pub const DAY_MS: u64 = 86_400_000;
/// The bridge's own actor.
pub const SELF: &str = "";

#[derive(Clone, Debug)]
pub struct Limits {
    /// Copied in, per community per day.
    pub copies: u64,
    pub copy_bytes: u64,
    /// Sent out per day: by someone new, by someone approved, by all the new together.
    pub new_person: u64,
    pub approved_person: u64,
    pub all_new: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { copies: 200, copy_bytes: 2 * 1024 * 1024, new_person: 5, approved_person: 20, all_new: 100 }
    }
}

pub struct Bridge {
    pub home: PathBuf,
    pub domain: String,
    scheme: &'static str,
    pub operator: String,
    pub limits: Limits,
    pub(crate) me: Keypair,
    pub(crate) db: Mutex<Db>,
    pub(crate) store: Mutex<Store>,
    pub(crate) net: Net,
    keys: Mutex<HashMap<String, Arc<Key>>>,
    clock: AtomicU64,
}

/// The server part of an address, port included: who can speak for it.
pub fn server_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or("", |(_, r)| r);
    let a = rest.split(['/', '?', '#']).next().unwrap_or("");
    if a.contains('@') { "" } else { a }
}

/// An ID given as a string or as an object with one.
pub fn id_of(v: &Value) -> Option<&str> {
    v.as_str().or_else(|| v["id"].as_str())
}

/// One or many IDs.
pub fn ids(v: &Value) -> Vec<&str> {
    match v {
        Value::Array(a) => a.iter().filter_map(id_of).collect(),
        v => id_of(v).into_iter().collect(),
    }
}

fn open_vault(home: &Path) -> Result<Vault> {
    Ok(Vault::open(home, std::env::var("MESH_PASSPHRASE").ok().as_deref())?)
}

/// Set up a bridge in an empty home.
pub fn init(home: &Path, domain: &str, operator: &str) -> Result<()> {
    if home.join("identity.key").exists() {
        bail!(
            "{} already holds an identity. A bridge signs with a key of its own, never yours: give it a home of its own with --home",
            home.display()
        );
    }
    let domain = domain.trim().to_ascii_lowercase();
    if domain.is_empty() || domain.contains(['/', '@', ' ']) {
        bail!("give the bare domain, like bridge.example");
    }
    let operator = clean_line(operator, 300).context("say who runs this bridge and how to reach them")?;
    std::fs::create_dir_all(home)?;
    let key = Key::generate()?;
    open_vault(home)?.read_or_create(&home.join("identity.key"))?;
    let db = Db::open(home)?;
    Store::open(home)?;
    db.set("domain", &domain)?;
    db.set("operator", &operator)?;
    db.set("key", &hex::encode(key))?;
    Ok(())
}

impl Bridge {
    pub fn open(home: &Path) -> Result<Bridge> {
        Self::open_with(home, false, Limits::default())
    }

    /// `insecure`: plain HTTP and local addresses, for tests.
    pub fn open_with(home: &Path, insecure: bool, limits: Limits) -> Result<Bridge> {
        if !home.join("bridge.db").exists() {
            bail!("no bridge in {}: run `mesh-bridge init` first", home.display());
        }
        let db = Db::open(home)?;
        let me = Keypair::from_seed(&open_vault(home)?.read(&home.join("identity.key"))?);
        Ok(Bridge {
            domain: db.setting("domain")?,
            operator: db.setting("operator")?,
            scheme: if insecure { "http" } else { "https" },
            home: home.to_path_buf(),
            limits,
            me,
            store: Mutex::new(Store::open(home)?),
            db: Mutex::new(db),
            net: Net::new(insecure)?,
            keys: Mutex::default(),
            clock: AtomicU64::new(0),
        })
    }

    pub fn db<T>(&self, f: impl FnOnce(&Db) -> T) -> T {
        f(&self.db.lock().expect("bridge database"))
    }

    pub fn store<T>(&self, f: impl FnOnce(&Store) -> T) -> T {
        f(&self.store.lock().expect("mesh store"))
    }

    pub fn identity(&self) -> Digest {
        self.me.public().id()
    }

    /// The time, but later than any given before: a removal always comes
    /// after what it removes.
    pub(crate) fn now(&self) -> u64 {
        let t = mesh_object::now_ms();
        let last = self.clock.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |l| Some(t.max(l + 1))).unwrap_or(0);
        t.max(last + 1)
    }

    // ---- addresses ----

    pub fn url(&self, path: &str) -> String {
        format!("{}://{}{path}", self.scheme, self.domain)
    }
    pub fn actor_url(&self, username: &str) -> String {
        if username == SELF { self.url("/bridge") } else { self.url(&format!("/u/{username}")) }
    }
    pub(crate) fn ours(&self, url: &str) -> bool {
        server_of(url) == self.domain
    }
    /// The account an address of ours belongs to.
    pub(crate) fn username_in(&self, url: &str) -> Option<String> {
        url.strip_prefix(&self.url("/u/")).filter(|u| !u.contains(['/', '?', '#'])).map(str::to_string)
    }

    // ---- keys ----

    fn key_der(&self, username: &str) -> Result<Vec<u8>> {
        self.db(|d| match username {
            SELF => Ok(hex::decode(d.setting("key")?)?),
            u => Ok(d.account_named(u)?.context("no such account")?.key),
        })
    }

    pub(crate) fn key(&self, username: &str) -> Result<(Arc<Key>, String)> {
        let id = format!("{}#main-key", self.actor_url(username));
        if let Some(k) = self.keys.lock().unwrap().get(username) {
            return Ok((k.clone(), id));
        }
        let k = Arc::new(Key::load(&self.key_der(username)?)?);
        let mut cache = self.keys.lock().unwrap();
        if cache.len() > 1000 {
            cache.clear();
        }
        cache.insert(username.into(), k.clone());
        Ok((k, id))
    }

    pub(crate) async fn fetch(&self, id: &str) -> Result<Fetched> {
        let (key, key_id) = self.key(SELF)?;
        self.net.fetch(id, (&key, &key_id)).await
    }

    /// An actor's profile, from cache if younger than `max_age_ms`. `None`: gone.
    pub(crate) async fn actor(&self, id: &str, max_age_ms: u64) -> Result<Option<Value>> {
        let now = mesh_object::now_ms();
        if let Some((doc, at)) = self.db(|d| d.cached_actor(id))? {
            if now.saturating_sub(at) < max_age_ms {
                return Ok(Some(serde_json::from_str(&doc)?));
            }
        }
        match self.fetch(id).await? {
            Fetched::Gone | Fetched::Refused => Ok(None),
            Fetched::Doc(d) => {
                self.db(|b| b.cache_actor(id, &d.to_string(), now))?;
                Ok(Some(d))
            }
        }
    }

    /// Someone whose posts we hold announces their account is deleted, but its
    /// key went with it, so the signature can't be checked. Their own server
    /// saying they're gone will do instead. Returns their ID.
    pub async fn farewell(&self, signed: &Signed, body: &[u8]) -> Result<Option<String>> {
        let owner = signed.key_id.split('#').next().unwrap_or("");
        let v: Value = serde_json::from_slice(body)?;
        if v["type"] != "Delete" || id_of(&v["object"]) != Some(owner) || self.db(|d| d.items_of(ItemBy::Actor, owner))?.is_empty() {
            return Ok(None);
        }
        Ok(matches!(self.fetch(owner).await?, Fetched::Gone).then(|| owner.to_string()))
    }

    /// Who signed a request: the ID of the actor whose key it is.
    pub async fn signer(&self, signed: &Signed) -> Result<String> {
        let owner = signed.key_id.split('#').next().unwrap_or("").to_string();
        if self.ours(&owner) {
            bail!("signed as ourselves");
        }
        // Another key may have replaced the one we remember.
        for max_age in [DAY_MS, 5 * 60_000] {
            let doc = self.actor(&owner, max_age).await?.context("the signer doesn't exist")?;
            let k = &doc["publicKey"];
            if k["id"].as_str() != Some(signed.key_id.as_str()) || k["owner"].as_str() != Some(owner.as_str()) {
                continue;
            }
            if signed.verify(k["publicKeyPem"].as_str().unwrap_or("")).is_ok() {
                return Ok(owner);
            }
        }
        bail!("the signature doesn't match {owner}'s key")
    }

    // ---- publishing on the mesh ----

    pub(crate) fn publish(&self, mut c: Content, key: &Keypair, parent: Option<Digest>) -> Result<VerifiedObject> {
        c.created_ms = self.now();
        c.parent = parent;
        let o = create(c, Author::Signed(key))?;
        self.store(|s| s.put(&o, &Origin::Local))?;
        Ok(o)
    }

    /// Tell the mesh a copy's original is gone.
    pub(crate) fn remove(&self, item: &Item) -> Result<()> {
        self.publish(Removed { source: item.source.clone() }.content()?, &self.me, None)?;
        self.db(|d| d.set_removed(&item.source))
    }

    // ---- communities ----

    fn community_key(&self, actor: &str) -> Result<Keypair> {
        let name = Digest::of(actor.as_bytes()).to_hex()[2..34].to_string();
        let dir = self.home.join("community-keys");
        std::fs::create_dir_all(&dir)?;
        Ok(Keypair::from_seed(&open_vault(&self.home)?.read_or_create(&dir.join(format!("{name}.key")))?))
    }

    /// Start copying a community: ask its server to send us its activity.
    pub async fn follow(&self, what: &str, replies_out: bool) -> Result<Community> {
        let what = what.trim();
        let id = if what.starts_with("http") {
            what.to_string()
        } else {
            let (name, host) = what.trim_start_matches(['!', '@']).split_once('@').context("give a community as !name@server or its address")?;
            self.net.webfinger(name, host).await?
        };
        let doc = match self.fetch(&id).await? {
            Fetched::Doc(d) => d,
            Fetched::Gone | Fetched::Refused => bail!("{id} doesn't exist, or won't talk to this bridge"),
        };
        if doc["type"] != "Group" {
            bail!("{id} is a {}, not a community", doc["type"]);
        }
        let inbox = doc["inbox"].as_str().context("it has no inbox")?.to_string();
        if server_of(&inbox) != server_of(&id) {
            bail!("its inbox is on another server");
        }
        let host = server_of(&id);
        let title = doc["name"].as_str().or(doc["preferredUsername"].as_str()).unwrap_or("Community");
        let room = MAX_NAME_CHARS.saturating_sub(host.chars().count() + 3).max(20);
        let name = clean_line(&format!("{} · {host}", clean_line(title, room).unwrap_or_else(|| "Community".into())), MAX_NAME_CHARS)
            .context("it has no name")?;
        let about: String = doc["summary"].as_str().map(html_to_text).unwrap_or_default().chars().take(8000).collect();
        let about = format!("Copied from {id} by a bridge run by {}.\n\n{about}", self.operator);

        let key = self.community_key(&id)?;
        let address = key.public().id();
        let version = self.store(|s| mesh_forum::community(s, &address))?.map_or(1, |h| h.community.version + 1);
        let copied = Some(Copied { bridge: self.identity(), origin: id.clone(), replies_out });
        self.publish(forum::Community { version, name: name.clone(), copied, about }.content()?, &key, None)?;

        let follow_id = self.url(&format!("/follow/{}", self.now()));
        let known = self.db(|d| d.community(&id))?;
        let state = if known.as_ref().is_some_and(|c| c.state == "accepted") { "accepted" } else { "pending" };
        let c = Community { actor: id.clone(), inbox, address, name, state: state.into(), replies_out, follow_id: follow_id.clone() };
        let ask = json!({
            "@context": "https://www.w3.org/ns/activitystreams",
            "id": follow_id, "type": "Follow", "actor": self.actor_url(SELF), "object": id, "to": [id],
        });
        self.db(|d| {
            d.atomically(|| {
                d.save_community(&c)?;
                d.queue_delivery(&c.inbox, SELF, &ask.to_string())
            })
        })?;
        Ok(c)
    }

    /// Stop copying a community; with `remove`, take back what was copied.
    pub fn leave(&self, actor: &str, remove: bool) -> Result<usize> {
        let c = self.db(|d| d.community(actor))?.with_context(|| format!("not copying {actor}"))?;
        let undo = json!({
            "@context": "https://www.w3.org/ns/activitystreams",
            "id": format!("{}/undo", c.follow_id), "type": "Undo", "actor": self.actor_url(SELF), "to": [c.actor],
            "object": { "id": c.follow_id, "type": "Follow", "actor": self.actor_url(SELF), "object": c.actor },
        });
        self.db(|d| {
            d.queue_delivery(&c.inbox, SELF, &undo.to_string())?;
            d.set_community_state(&c.actor, "left")
        })?;
        // Say on the mesh that replies no longer go anywhere.
        let key = self.community_key(&c.actor)?;
        if let Some(mut held) = self.store(|s| mesh_forum::community(s, &c.address))?.map(|h| h.community) {
            held.version += 1;
            if let Some(k) = &mut held.copied {
                k.replies_out = false;
            }
            self.publish(held.content()?, &key, None)?;
        }
        if remove { self.remove_all(ItemBy::Community, &c.actor) } else { Ok(0) }
    }

    pub(crate) fn remove_all(&self, by: ItemBy, value: &str) -> Result<usize> {
        let items = self.db(|d| d.items_of(by, value))?;
        for i in &items {
            self.remove(i)?;
        }
        Ok(items.len())
    }

    /// Never copy this person again, and take back what was copied.
    pub fn exclude(&self, actor: &str) -> Result<usize> {
        if !forum::valid_url(actor) {
            bail!("give the person's address, like https://piefed.example/u/sam");
        }
        self.db(|d| d.exclude(actor, true))?;
        self.remove_all(ItemBy::Actor, actor)
    }

    // ---- documents we serve ----

    pub fn actor_doc(&self, username: &str) -> Result<Option<Value>> {
        let id = self.actor_url(username);
        let account = if username == SELF {
            None
        } else {
            match self.db(|d| d.account_named(username))? {
                Some(a) if a.state != "blocked" => Some(a),
                _ => return Ok(None),
            }
        };
        let pem = Key::public_pem(&self.key_der(username)?)?;
        let (kind, handle, name, summary) = match &account {
            None => ("Service", "bridge".to_string(), "SocialMesh bridge".to_string(), self.about_html()),
            Some(a) => ("Person", a.username.clone(), format!("{} (via SocialMesh)", a.name), self.account_html(a)),
        };
        Ok(Some(json!({
            "@context": ["https://www.w3.org/ns/activitystreams", "https://w3id.org/security/v1"],
            "id": id, "type": kind, "preferredUsername": handle, "name": name,
            "summary": summary, "url": id,
            "inbox": format!("{id}/inbox"), "outbox": format!("{id}/outbox"), "followers": format!("{id}/followers"),
            "endpoints": { "sharedInbox": self.url("/inbox") },
            "manuallyApprovesFollowers": true, "discoverable": false, "indexable": false,
            "published": rfc3339(account.map_or(1_700_000_000_000, |a| a.created_ms)),
            "publicKey": { "id": format!("{id}#main-key"), "owner": id, "publicKeyPem": pem },
        })))
    }

    /// The server itself, at its front page. Lemmy tells only servers that
    /// have one about deleted accounts and server-wide bans.
    pub fn instance_doc(&self) -> Result<Option<Value>> {
        let id = self.url("/");
        let pem = Key::public_pem(&self.key_der(SELF)?)?;
        Ok(Some(json!({
            "@context": ["https://www.w3.org/ns/activitystreams", "https://w3id.org/security/v1"],
            "id": id, "type": "Application", "preferredUsername": self.domain, "name": "SocialMesh bridge",
            "content": self.about_html(), "mediaType": "text/html", "url": id,
            "inbox": self.url("/inbox"), "outbox": self.url("/bridge/outbox"),
            "published": rfc3339(1_700_000_000_000),
            "publicKey": { "id": format!("{id}#main-key"), "owner": id, "publicKeyPem": pem },
        })))
    }

    fn account_html(&self, a: &Account) -> String {
        format!(
            "<p>Someone writing from SocialMesh, a network of phones. Their posts come here through <a href=\"{}\">a bridge</a>.</p>\
             <p>SocialMesh ID: {}</p><p>{}</p>",
            self.url("/"),
            a.identity.to_hex(),
            OPT_OUT[0]
        )
    }

    fn about_html(&self) -> String {
        format!(
            "<p>Copies posts from communities whose moderators agreed into SocialMesh, a network of phones that works without \
             the Internet, and carries replies back. Run by {}. <a href=\"{}\">What it copies, and how to stay out of it</a>.</p>",
            escape(&self.operator),
            self.url("/")
        )
    }

    pub fn about_page(&self) -> Result<String> {
        let list: String = self
            .db(|d| d.communities())?
            .iter()
            .filter(|c| c.state == "accepted")
            .map(|c| format!("<li><a href=\"{0}\">{0}</a>{1}</li>", escape(&c.actor), if c.replies_out { ", replies sent back" } else { "" }))
            .collect();
        Ok(format!(
            "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">\
             <title>SocialMesh bridge</title><style>body{{font:16px/1.5 system-ui;max-width:42rem;margin:2rem auto;padding:0 1rem}}</style>\
             <h1>SocialMesh bridge</h1>\
             <p>This server copies posts and comments from the communities below into SocialMesh, a network of phones that pass \
             posts to each other directly. Each copy names its author and links to the original. Text and links only; votes, \
             private messages and posts marked sensitive aren't copied.</p>\
             <p><b>Run by:</b> {}</p><h2>Communities copied</h2><ul>{}</ul>\
             <h2>If you'd rather not be copied</h2>\
             <p>Put <code>#nobridge</code> (or <code>#nobot</code>) in your profile and nothing new of yours is copied. To have \
             existing copies removed too, contact the operator.</p>\
             <h2>Deleting</h2><p>When a post is edited, deleted or removed where it came from, the bridge tells the mesh. Phones \
             drop their copies when that reaches them, which can take a while for one that's offline, and can't be guaranteed.</p>\
             <p>Bridge ID on SocialMesh: <code>{}</code></p></html>",
            escape(&self.operator),
            if list.is_empty() { "<li>None at the moment.</li>".into() } else { list },
            self.identity().to_hex()
        ))
    }

    /// A post we sent out: `None` if never, `Err(())` inside if deleted.
    pub fn sent_doc(&self, mesh_id: &str) -> Result<Option<std::result::Result<Value, ()>>> {
        let Ok(id) = Digest::from_hex(mesh_id) else { return Ok(None) };
        Ok(match self.db(|d| d.sent(&id))? {
            None => None,
            Some(Sent { deleted: true, .. }) => Some(Err(())),
            Some(s) => Some(Ok(with_context(serde_json::from_str(&s.object)?))),
        })
    }

    pub fn webfinger_doc(&self, resource: &str) -> Result<Option<Value>> {
        let name = match resource.strip_prefix("acct:") {
            Some(a) => match a.trim_start_matches('@').split_once('@') {
                Some((n, h)) if h.eq_ignore_ascii_case(&self.domain) => n.to_ascii_lowercase(),
                _ => return Ok(None),
            },
            None if resource == self.actor_url(SELF) => "bridge".into(),
            None => match self.username_in(resource) {
                Some(n) => n,
                None => return Ok(None),
            },
        };
        let username = if name == "bridge" { SELF } else { name.as_str() };
        if username != SELF && self.db(|d| d.account_named(username))?.map_or(true, |a| a.state == "blocked") {
            return Ok(None);
        }
        let id = self.actor_url(username);
        Ok(Some(json!({
            "subject": format!("acct:{name}@{}", self.domain), "aliases": [id],
            "links": [{ "rel": "self", "type": "application/activity+json", "href": id }],
        })))
    }
}

pub fn with_context(mut v: Value) -> Value {
    v["@context"] = json!("https://www.w3.org/ns/activitystreams");
    v
}

pub fn rfc3339(ms: u64) -> String {
    time::OffsetDateTime::from_unix_timestamp((ms / 1000) as i64)
        .ok()
        .and_then(|t| t.format(&time::format_description::well_known::Rfc3339).ok())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".into())
}

pub fn parse_time(v: &Value) -> Option<u64> {
    let t = time::OffsetDateTime::parse(v.as_str()?, &time::format_description::well_known::Rfc3339).ok()?;
    u64::try_from(t.unix_timestamp_nanos() / 1_000_000).ok()
}
