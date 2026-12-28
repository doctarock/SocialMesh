//! Communities, threads and mirrors as people see them (SPEC.md §13): the
//! rules every client shares for what belongs where, and for when a reply can
//! go out through a bridge.

use anyhow::{bail, Context, Result};
use mesh_crypto::{Digest, Keypair};
use mesh_object::forum::{
    clean_line, handle, url_host, Body, Community, Hidden, Mirror, Permit, Thread, KIND_COMMUNITY, KIND_HIDDEN, KIND_MIRROR,
    KIND_PERMIT, KIND_THREAD, MAX_PERSON_CHARS,
};
use mesh_object::{Content, VerifiedObject, KIND_POST};
use mesh_store::Store;
use std::collections::{HashMap, HashSet};
use std::path::Path;

pub const ADDRESS_PREFIX: &str = "community:";
const MAX_WALK: usize = 256;

/// The newest version of a community held here.
#[derive(Clone, Debug)]
pub struct Held {
    pub address: Digest,
    pub community: Community,
}

impl Held {
    /// The server a copied community lives on.
    pub fn origin_host(&self) -> Option<&str> {
        self.community.copied.as_ref().map(|c| url_host(&c.origin))
    }
}

pub fn address_text(a: &Digest) -> String {
    format!("{ADDRESS_PREFIX}{}", a.to_hex())
}

fn newest<T: Body>(store: &Store, kind: &str, version: impl Fn(&T) -> u64) -> Result<HashMap<Digest, T>> {
    let mut best: HashMap<Digest, (u64, Digest, T)> = HashMap::new();
    for o in store.by_kind(kind)? {
        let (Some(author), Some(v)) = (o.object().author, T::of(o.object())) else { continue };
        let (address, n, id) = (author.id(), version(&v), o.id());
        // Highest version; on a tie the smallest object ID, as for sites.
        if best.get(&address).map_or(true, |(bn, bid, _)| n > *bn || (n == *bn && id.to_hex() < bid.to_hex())) {
            best.insert(address, (n, id, v));
        }
    }
    Ok(best.into_iter().map(|(a, (_, _, v))| (a, v)).collect())
}

/// Every community held here, by name.
pub fn communities(store: &Store) -> Result<Vec<Held>> {
    let mut out: Vec<Held> = newest(store, KIND_COMMUNITY, |c: &Community| c.version)?
        .into_iter()
        .map(|(address, community)| Held { address, community })
        .collect();
    out.sort_by_key(|h| (h.community.name.to_lowercase(), h.address.to_hex()));
    Ok(out)
}

pub fn community(store: &Store, address: &Digest) -> Result<Option<Held>> {
    Ok(communities(store)?.into_iter().find(|h| h.address == *address))
}

/// Find a community by address, a prefix of it, or its exact name.
pub fn find(store: &Store, text: &str) -> Result<Held> {
    let t = text.trim();
    let t = t.strip_prefix(ADDRESS_PREFIX).unwrap_or(t);
    let hex = t.to_ascii_lowercase();
    let is_hex = hex.len() >= 4 && hex.bytes().all(|b| b.is_ascii_hexdigit());
    let mut hits: Vec<Held> = communities(store)?
        .into_iter()
        .filter(|h| {
            let a = h.address.to_hex();
            h.community.name.eq_ignore_ascii_case(t) || (is_hex && (a.starts_with(&hex) || a[2..].starts_with(&hex)))
        })
        .collect();
    match hits.len() {
        0 => bail!("no community `{text}` here"),
        1 => Ok(hits.remove(0)),
        _ => bail!("`{text}` matches several communities; use more of the address"),
    }
}

/// Threads the community's own key suggests hiding.
pub fn hidden(store: &Store, address: &Digest) -> Result<HashSet<Digest>> {
    Ok(newest(store, KIND_HIDDEN, |h: &Hidden| h.version)?
        .remove(address)
        .map(|h| h.items.into_iter().collect())
        .unwrap_or_default())
}

pub fn hidden_version(store: &Store, address: &Digest) -> Result<u64> {
    Ok(newest(store, KIND_HIDDEN, |h: &Hidden| h.version)?.get(address).map_or(0, |h| h.version))
}

/// Whether a thread or mirror belongs in `c`: a mirror only if `c`'s own key
/// names the bridge that signed it, so nobody else can plant copies there.
fn belongs(c: &Held, o: &VerifiedObject) -> bool {
    match o.object().kind.as_str() {
        KIND_THREAD => Thread::of(o.object()).is_some_and(|t| t.community == c.address),
        KIND_MIRROR => {
            Mirror::of(o.object()).is_some_and(|m| m.community == c.address)
                && c.community.copied.as_ref().map(|k| k.bridge) == o.object().author.map(|a| a.id())
        }
        _ => false,
    }
}

/// Threads of a community, newest first; those its key hides left out unless asked for.
pub fn threads(store: &Store, c: &Held, limit: usize, show_hidden: bool) -> Result<Vec<VerifiedObject>> {
    let hide = if show_hidden { HashSet::new() } else { hidden(store, &c.address)? };
    Ok(store
        .forum_threads(&c.address, limit.saturating_mul(4).max(200))?
        .into_iter()
        .filter(|o| belongs(c, o) && !hide.contains(&o.id()))
        .take(limit)
        .collect())
}

/// One place in a thread.
#[derive(Clone, Debug)]
pub enum Item {
    Post(Box<VerifiedObject>),
    /// A copy that was removed, but has replies.
    Removed(Digest),
}

/// The permits an object's own author has given it, newest first.
pub fn permits(store: &Store, o: &VerifiedObject) -> Result<Vec<Permit>> {
    let Some(author) = o.object().author else { return Ok(vec![]) };
    let mut ps: Vec<VerifiedObject> = store
        .children(&o.id())?
        .into_iter()
        .filter(|k| k.object().kind == KIND_PERMIT && k.object().author == Some(author))
        .collect();
    ps.sort_by_key(|p| std::cmp::Reverse((p.object().created_ms, p.id().to_hex())));
    Ok(ps.iter().filter_map(|p| Permit::of(p.object())).collect())
}

/// The permit in force for `o`: the newest, unless that one withdraws it.
pub fn permit(store: &Store, o: &VerifiedObject) -> Result<Option<Permit>> {
    Ok(permits(store, o)?.into_iter().next().filter(|p| !p.withdraw))
}

/// What's directly under `id`, oldest first. Replies to any version of a
/// mirror (an earlier edit, another bridge's copy) gather under all of them.
///
/// Mirrors are taken only from a bridge with a say in the parent: the one
/// that copied it, or one its author gave a permit.
pub fn replies(store: &Store, id: &Digest) -> Result<Vec<Item>> {
    let versions = store.mirror_versions(id)?;
    let bridges: HashSet<Digest> = match versions.iter().find(|v| v.0 == *id) {
        Some((_, bridge, _)) => HashSet::from([*bridge]),
        None => match store.get(id)? {
            Some(o) => permits(store, &o)?.into_iter().map(|p| p.bridge).collect(),
            None => HashSet::new(),
        },
    };
    let mut parents: Vec<Digest> = versions.iter().map(|v| v.0).collect();
    if parents.is_empty() {
        parents.push(*id);
    }
    let mut out = Vec::new();
    let mut gone: HashMap<String, Digest> = HashMap::new();
    let mut live = HashSet::new();
    for p in &parents {
        for k in store.children(p)? {
            let ok = match k.object().kind.as_str() {
                KIND_POST => true,
                KIND_MIRROR => k.object().author.is_some_and(|a| bridges.contains(&a.id())),
                _ => false,
            };
            if !ok {
                continue;
            }
            if let Some(m) = Mirror::of(k.object()) {
                live.insert(m.source);
            } else if k.object().kind == KIND_MIRROR {
                continue;
            }
            out.push((k.object().created_ms, Item::Post(Box::new(k))));
        }
        for d in store.dropped_mirrors(p)? {
            if let Some((source, _)) = store.mirror_source(&d)? {
                gone.entry(source).or_insert(d);
            }
        }
    }
    for (source, d) in gone {
        if live.contains(&source) {
            continue; // only an old version is gone
        }
        let mut answered = false;
        for (v, _, _) in store.mirror_versions(&d)? {
            answered |= store.children(&v)?.iter().any(|k| matches!(k.object().kind.as_str(), KIND_POST | KIND_MIRROR));
        }
        if answered {
            out.push((u64::MAX, Item::Removed(d)));
        }
    }
    out.sort_by_key(|(at, _)| *at);
    Ok(out.into_iter().map(|(_, i)| i).collect())
}

/// The newest held version of `id` if it's an outdated mirror; else `id`.
pub fn current(store: &Store, id: &Digest) -> Result<Digest> {
    let versions = store.mirror_versions(id)?;
    let Some((_, bridge, dropped)) = versions.iter().find(|v| v.0 == *id) else { return Ok(*id) };
    if !dropped {
        return Ok(*id);
    }
    Ok(versions.iter().find(|v| v.1 == *bridge && !v.2).map_or(*id, |v| v.0))
}

/// Follow parents to the top of the thread, through dropped mirrors.
pub fn root(store: &Store, id: &Digest) -> Result<Digest> {
    let mut id = *id;
    for _ in 0..MAX_WALK {
        let parent = match store.get(&id)? {
            Some(o) => o.object().parent,
            None => store.mirror_source(&id)?.and_then(|(_, p)| p),
        };
        match parent {
            Some(p) => id = p,
            None => break,
        }
    }
    current(store, &id)
}

/// The community whose thread `id` is in, if any.
pub fn community_of(store: &Store, id: &Digest) -> Result<Option<Held>> {
    let Some(o) = store.get(&root(store, id)?)? else { return Ok(None) };
    let address = match (Mirror::of(o.object()), Thread::of(o.object())) {
        (Some(m), _) => m.community,
        (_, Some(t)) => t.community,
        _ => return Ok(None),
    };
    Ok(community(store, &address)?.filter(|c| belongs(c, &o)))
}

/// What a person's per-thread anonymous key is derived from (SPEC.md §1.4,
/// §13.6): the root's ID, or for a copied thread its source, which is the
/// same whichever version or bridge the copy came from.
pub fn thread_scope(store: &Store, id: &Digest) -> Result<Digest> {
    let top = root(store, id)?;
    Ok(match store.mirror_source(&top)? {
        Some((source, _)) => Digest::of(source.as_bytes()),
        None => top,
    })
}

/// Where a reply can go besides the mesh.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outlet {
    pub bridge: Digest,
    pub community: Digest,
    /// Shown to people: `piefed.social`.
    pub host: String,
}

fn outlet_of(c: &Held) -> Option<Outlet> {
    let k = c.community.copied.as_ref().filter(|k| k.replies_out)?;
    Some(Outlet { bridge: k.bridge, community: c.address, host: url_host(&k.origin).to_string() })
}

/// Where a signed reply to `parent` can go: `parent` has to be there too,
/// as a copy from there or as a post its author sent there, and the bridge
/// has to send replies.
pub fn reply_outlet(store: &Store, parent: &Digest) -> Result<Option<Outlet>> {
    let Some(o) = store.get(&current(store, parent)?)? else { return Ok(None) };
    if let Some(m) = Mirror::of(o.object()) {
        return Ok(community(store, &m.community)?.filter(|c| belongs(c, &o)).as_ref().and_then(outlet_of));
    }
    let Some(p) = permit(store, &o)? else { return Ok(None) };
    Ok(community(store, &p.community)?.as_ref().and_then(outlet_of).filter(|out| out.bridge == p.bridge))
}

/// Where a new thread in `c` can go.
pub fn thread_outlet(c: &Held) -> Option<Outlet> {
    outlet_of(c)
}

/// A permit for `post` to go out by `outlet`, or (`withdraw`) to be taken back.
pub fn permit_content(post: &Digest, outlet: &Outlet, name: Option<&str>, withdraw: bool) -> Result<Content> {
    let name = name.and_then(|n| clean_line(n, MAX_PERSON_CHARS));
    Ok(Permit { bridge: outlet.bridge, community: outlet.community, name, withdraw }.content()?.reply_to(*post))
}

/// Take back a post sent out earlier: the same bridge and community as its permit.
pub fn withdraw_content(store: &Store, post: &VerifiedObject) -> Result<Content> {
    let p = permit(store, post)?.context("that post hasn't been sent out")?;
    let mut c = Permit { withdraw: true, ..p }.content()?.reply_to(post.id());
    // Always newer than the permit it cancels, whatever the clock did.
    let latest = store.children(&post.id())?.iter().filter(|k| k.object().kind == KIND_PERMIT).map(|k| k.object().created_ms).max();
    c.created_ms = c.created_ms.max(latest.unwrap_or(0) + 1);
    Ok(c)
}

/// A new version of a community (or its first), ready to sign with its key.
pub fn community_content(store: &Store, key: &Keypair, name: &str, about: &str) -> Result<Content> {
    let held = community(store, &key.public().id())?;
    let version = held.as_ref().map_or(1, |h| h.community.version + 1);
    let copied = held.and_then(|h| h.community.copied);
    Ok(Community { version, name: name.trim().into(), copied, about: about.trim().into() }.content()?)
}

/// The key's hidden list with `ids` added or taken out.
pub fn hide_content(store: &Store, key: &Keypair, ids: &[Digest], hide: bool) -> Result<Content> {
    let address = key.public().id();
    let mut set = hidden(store, &address)?;
    for i in ids {
        if hide { set.insert(*i) } else { set.remove(i) };
    }
    let mut items: Vec<Digest> = set.into_iter().collect();
    items.sort_by_key(|i| i.to_hex());
    Ok(Hidden { version: hidden_version(store, &address)? + 1, items }.content()?)
}

/// How an object reads to people, whatever its kind.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Shown {
    pub title: Option<String>,
    pub text: String,
    /// For a copy: who wrote the original, and where it is.
    pub copied: Option<ShownCopy>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShownCopy {
    pub author: String,
    pub source: String,
    pub published: u64,
}

pub fn shown(o: &VerifiedObject) -> Shown {
    if let Some(m) = Mirror::of(o.object()) {
        let copied = ShownCopy { author: handle(&m.author), source: m.source, published: m.published };
        return Shown { title: m.title, text: m.text, copied: Some(copied) };
    }
    if let Some(t) = Thread::of(o.object()) {
        return Shown { title: Some(t.title), text: t.text, copied: None };
    }
    Shown { text: o.object().body.clone(), ..Shown::default() }
}

// ---- what this person follows (local only) ---------------------------------------

fn followed_path(home: &Path) -> std::path::PathBuf {
    home.join("communities")
}

pub fn followed(home: &Path) -> Vec<Digest> {
    let text = std::fs::read_to_string(followed_path(home)).unwrap_or_default();
    text.lines().filter_map(|l| Digest::from_hex(l.trim()).ok()).collect()
}

pub fn follow(home: &Path, address: &Digest, on: bool) -> Result<()> {
    let mut all = followed(home);
    all.retain(|a| a != address);
    if on {
        all.push(*address);
    }
    let tmp = followed_path(home).with_extension("tmp");
    std::fs::write(&tmp, all.iter().map(|a| a.to_hex() + "\n").collect::<String>())?;
    std::fs::rename(&tmp, followed_path(home))?;
    Ok(())
}

/// What this person decided about their replies leaving the mesh. Nothing
/// goes out until they've `agreed`, having been told what it means.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outside {
    pub agreed: bool,
    /// Replies to copies go out unless turned off for that reply.
    pub by_default: bool,
    /// The name to be shown under there.
    pub name: Option<String>,
}

/// What people are told before agreeing.
pub const OUTSIDE_NOTICE: &str = "Replies to posts copied from other networks can go back to them. \
A bridge makes an account there for you, showing your SocialMesh ID, and keeps its key: whoever runs the \
bridge could post as that account (never as you on SocialMesh). What goes out is public, searchable and \
linked to your ID for good. You can ask for it to be deleted, but other servers may keep it. \
Anonymous replies never go out.";

impl Default for Outside {
    fn default() -> Self {
        Outside { agreed: false, by_default: true, name: None }
    }
}

impl Outside {
    pub fn load(home: &Path) -> Outside {
        let mut o = Outside::default();
        for l in std::fs::read_to_string(home.join("outside")).unwrap_or_default().lines() {
            match l.split_once(' ') {
                Some(("agreed", v)) => o.agreed = v == "yes",
                Some(("default", v)) => o.by_default = v == "on",
                Some(("name", v)) => o.name = clean_line(v, MAX_PERSON_CHARS),
                _ => {}
            }
        }
        o
    }

    pub fn save(&self, home: &Path) -> Result<()> {
        let mut s = format!(
            "agreed {}\ndefault {}\n",
            if self.agreed { "yes" } else { "no" },
            if self.by_default { "on" } else { "off" }
        );
        if let Some(n) = self.name.as_deref().and_then(|n| clean_line(n, MAX_PERSON_CHARS)) {
            s += &format!("name {n}\n");
        }
        let tmp = home.join("outside.tmp");
        std::fs::write(&tmp, s)?;
        std::fs::rename(&tmp, home.join("outside"))?;
        Ok(())
    }
}

/// Newest posts and threads for the main feed: ordinary posts, and the
/// threads of communities followed here.
pub fn feed(store: &Store, followed: &[Digest], limit: usize) -> Result<Vec<VerifiedObject>> {
    let mut out = store.roots(limit)?;
    for h in communities(store)?.iter().filter(|h| followed.contains(&h.address)) {
        out.extend(threads(store, h, limit, false)?);
    }
    out.sort_by_key(|o| std::cmp::Reverse(o.object().created_ms));
    out.truncate(limit);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesh_object::forum::{Copied, Removed};
    use mesh_object::{create, Author};
    use mesh_store::Origin;

    struct World {
        _dir: tempfile::TempDir,
        s: Store,
        bridge: Keypair,
        place: Keypair,
        me: Keypair,
        clock: std::cell::Cell<u64>,
    }

    impl World {
        fn new(replies_out: bool) -> World {
            let dir = tempfile::tempdir().unwrap();
            let w = World {
                s: Store::open(dir.path()).unwrap(),
                _dir: dir,
                bridge: Keypair::generate(),
                place: Keypair::generate(),
                me: Keypair::generate(),
                clock: 1000.into(),
            };
            let copied = Some(Copied { bridge: w.bridge.public().id(), origin: "https://pie.example/c/water".into(), replies_out });
            w.put(Community { version: 1, name: "Water".into(), copied, about: String::new() }.content().unwrap(), &w.place);
            w
        }
        fn put(&self, mut c: Content, k: &Keypair) -> Digest {
            self.clock.set(self.clock.get() + 1);
            c.created_ms = self.clock.get();
            let o = create(c, Author::Signed(k)).unwrap();
            self.s.put(&o, &Origin::Import).unwrap();
            o.id()
        }
        fn mirror(&self, k: &Keypair, n: u32, updated: u64, parent: Option<Digest>) -> Digest {
            let m = Mirror {
                source: format!("https://pie.example/{n}"),
                author: "https://pie.example/u/sam".into(),
                published: 1,
                updated,
                community: self.place.public().id(),
                title: parent.is_none().then(|| format!("Post {n}")),
                text: "hi".into(),
            };
            let mut c = m.content().unwrap();
            c.parent = parent;
            self.put(c, k)
        }
        fn ids(&self, id: &Digest) -> Vec<Digest> {
            replies(&self.s, id)
                .unwrap()
                .into_iter()
                .map(|i| match i {
                    Item::Post(o) => o.id(),
                    Item::Removed(d) => d,
                })
                .collect()
        }
    }

    #[test]
    fn only_the_named_bridge_can_put_copies_in_a_community() {
        let w = World::new(true);
        let good = w.mirror(&w.bridge, 1, 1, None);
        let evil = Keypair::generate();
        let fake = w.mirror(&evil, 2, 1, None);
        let c = find(&w.s, "water").unwrap();
        let t = threads(&w.s, &c, 10, false).unwrap();
        assert_eq!(t.iter().map(|o| o.id()).collect::<Vec<_>>(), [good]);
        assert_eq!(reply_outlet(&w.s, &fake).unwrap(), None);
        w.mirror(&evil, 3, 1, Some(good));
        assert!(w.ids(&good).is_empty(), "nor comments under its copies");
    }

    #[test]
    fn replies_survive_an_edit_and_a_removal() {
        let w = World::new(true);
        let v1 = w.mirror(&w.bridge, 1, 1, None);
        let r1 = w.put(Content::post("to the first version").reply_to(v1), &w.me);
        let scope = thread_scope(&w.s, &r1).unwrap();
        let v2 = w.mirror(&w.bridge, 1, 2, None);
        let r2 = w.put(Content::post("to the second").reply_to(v2), &w.me);
        assert_eq!(w.ids(&v2), [r1, r2]);
        assert_eq!(w.ids(&v1), [r1, r2]);
        assert_eq!(root(&w.s, &r1).unwrap(), v2);
        assert_eq!(thread_scope(&w.s, &r2).unwrap(), scope, "one anonymous name across versions");
        assert!(reply_outlet(&w.s, &v1).unwrap().is_some(), "replying from an old view still works");

        let comment = w.mirror(&w.bridge, 7, 1, Some(v2));
        let under = w.put(Content::post("under the comment").reply_to(comment), &w.me);
        w.put(Removed { source: "https://pie.example/7".into() }.content().unwrap(), &w.bridge);
        assert_eq!(w.ids(&v2), [r1, r2, comment]);
        assert!(matches!(replies(&w.s, &v2).unwrap()[2], Item::Removed(_)));
        assert_eq!(w.ids(&comment), [under]);
        assert_eq!(root(&w.s, &under).unwrap(), v2, "found through the removed comment");
        assert_eq!(reply_outlet(&w.s, &comment).unwrap(), None);
    }

    #[test]
    fn a_reply_goes_out_only_where_its_parent_is() {
        let w = World::new(true);
        let post = w.mirror(&w.bridge, 1, 1, None);
        let out = reply_outlet(&w.s, &post).unwrap().unwrap();
        assert_eq!((out.host.as_str(), out.bridge), ("pie.example", w.bridge.public().id()));
        let stays = w.put(Content::post("mesh only").reply_to(post), &w.me);
        assert_eq!(reply_outlet(&w.s, &stays).unwrap(), None);
        // Someone else can't send it out for its author.
        let other = Keypair::generate();
        w.put(permit_content(&stays, &out, None, false).unwrap(), &other);
        assert_eq!(reply_outlet(&w.s, &stays).unwrap(), None);
        // An answer from outside counts only once the author let the bridge in.
        let back = w.mirror(&w.bridge, 9, 1, Some(stays));
        assert!(w.ids(&stays).is_empty());
        w.put(permit_content(&stays, &out, Some("Sam"), false).unwrap(), &w.me);
        assert_eq!(reply_outlet(&w.s, &stays).unwrap(), Some(out));
        assert_eq!(w.ids(&stays), [back]);
        // Taken back.
        let o = w.s.get(&stays).unwrap().unwrap();
        w.clock.set(w.clock.get() + 10);
        w.put(withdraw_content(&w.s, &o).unwrap(), &w.me);
        assert_eq!(reply_outlet(&w.s, &stays).unwrap(), None);

        let quiet = World::new(false);
        let p = quiet.mirror(&quiet.bridge, 1, 1, None);
        assert_eq!(reply_outlet(&quiet.s, &p).unwrap(), None, "a read-only bridge");
    }

    #[test]
    fn a_communitys_key_suggests_what_to_hide() {
        let w = World::new(true);
        let c = find(&w.s, &address_text(&w.place.public().id())).unwrap();
        let t = Thread { community: c.address, title: "Spam".into(), text: String::new() };
        let spam = w.put(t.content().unwrap(), &w.me);
        assert_eq!(threads(&w.s, &c, 10, false).unwrap().len(), 1);
        w.put(hide_content(&w.s, &w.me, &[spam], true).unwrap(), &w.me);
        assert_eq!(threads(&w.s, &c, 10, false).unwrap().len(), 1, "someone else's list means nothing");
        w.put(hide_content(&w.s, &w.place, &[spam], true).unwrap(), &w.place);
        assert!(threads(&w.s, &c, 10, false).unwrap().is_empty());
        assert_eq!(threads(&w.s, &c, 10, true).unwrap().len(), 1);
        w.put(hide_content(&w.s, &w.place, &[spam], false).unwrap(), &w.place);
        assert_eq!(threads(&w.s, &c, 10, false).unwrap().len(), 1);
    }

    #[test]
    fn nothing_goes_out_before_agreeing() {
        let home = tempfile::tempdir().unwrap();
        let mut o = Outside::load(home.path());
        assert!(!o.agreed && o.by_default);
        o = Outside { agreed: true, by_default: false, name: Some("Sam W".into()) };
        o.save(home.path()).unwrap();
        assert_eq!(Outside::load(home.path()), o);
    }

    #[test]
    fn the_feed_has_followed_communities_only() {
        let w = World::new(true);
        let home = tempfile::tempdir().unwrap();
        w.put(Content::post("plain"), &w.me);
        w.mirror(&w.bridge, 1, 1, None);
        let a = w.place.public().id();
        assert_eq!(feed(&w.s, &followed(home.path()), 10).unwrap().len(), 1);
        follow(home.path(), &a, true).unwrap();
        follow(home.path(), &a, true).unwrap();
        assert_eq!(feed(&w.s, &followed(home.path()), 10).unwrap().len(), 2);
        follow(home.path(), &a, false).unwrap();
        assert!(followed(home.path()).is_empty());
    }
}
