//! Posts on the phone: replies and threads, anonymous posts, photos, and
//! the person's own filters (muted authors, hiding ownerless posts).
//!
//! Anonymous works as in the CLI: a top-level post is **ownerless** (no
//! key at all); a reply is signed with the person's **thread-scoped key**
//! for that thread (README §8, SPEC.md §1.4), the same key for every reply
//! in one thread and unrelated to any other. Both take the private route
//! with a coarse time, and their photos are stored like relayed cache.

use crate::{push_json_str, Mobile};
use anyhow::{bail, Context, Result};
use mesh_crypto::{Digest, Keypair};
use mesh_forum::Item;
use mesh_object::forum::{valid_url, Body, Mirror, Thread};
use mesh_object::strip::{strip_metadata, Strip};
use mesh_object::{create, Attachment, Author, Content, VerifiedObject};
use mesh_store::{AttachmentState, BlobSource, Store, WantedAttachment};
use std::collections::HashSet;
use std::fmt::Write as _;

/// Photos per post.
pub const MAX_PHOTOS: usize = 4;

/// Replies shown in one thread, and how deep they nest.
const MAX_THREAD: usize = 500;
const MAX_DEPTH: usize = 32;

/// The person's filters, kept in `filters` in the home folder: one
/// `mute <author id hex>` per line, and `hide-ownerless`.
#[derive(Default)]
pub(crate) struct Filters {
    /// Author IDs, and profile addresses of people copied from elsewhere.
    muted: HashSet<String>,
    hide_ownerless: bool,
}

impl Filters {
    fn hides(&self, o: &VerifiedObject) -> bool {
        if Mirror::of(o.object()).is_some_and(|m| self.muted.contains(&m.author)) {
            return true;
        }
        match &o.object().author {
            None => self.hide_ownerless,
            Some(a) => self.muted.contains(&a.id().to_hex()),
        }
    }
}

fn media_type_of(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else {
        None
    }
}

fn parse_id(store: &Store, id: &str) -> Result<Digest> {
    Ok(store.resolve(id)?)
}

/// Whether every piece of the attachment is in the store.
fn have(store: &Store, a: &Attachment) -> bool {
    if matches!(store.attachment_state(&a.object), Ok(Some(AttachmentState::Complete))) {
        return true;
    }
    match store.manifest(&a.object, &a.key) {
        Ok(Some(m)) => store.missing_chunks(&m).is_ok_and(|c| c.is_empty()),
        _ => false,
    }
}

impl Mobile {
    fn filters_path(&self) -> std::path::PathBuf {
        self.home.join("filters")
    }

    pub(crate) fn filters(&self) -> Filters {
        let mut f = Filters::default();
        if let Ok(text) = std::fs::read_to_string(self.filters_path()) {
            for line in text.lines() {
                match line.trim().split_once(' ') {
                    Some(("mute", id)) => {
                        f.muted.insert(id.to_string());
                    }
                    _ if line.trim() == "hide-ownerless" => f.hide_ownerless = true,
                    _ => {}
                }
            }
        }
        f
    }

    fn save_filters(&self, f: &Filters) -> Result<()> {
        let mut out = String::new();
        if f.hide_ownerless {
            out.push_str("hide-ownerless\n");
        }
        let mut muted: Vec<_> = f.muted.iter().collect();
        muted.sort();
        for m in muted {
            let _ = writeln!(out, "mute {m}");
        }
        let tmp = self.filters_path().with_extension("tmp");
        std::fs::write(&tmp, out)?;
        std::fs::rename(&tmp, self.filters_path())?;
        Ok(())
    }

    /// Mute (or unmute) an author, by the full ID hex the feed gives.
    pub fn mute(&self, author: &str, on: bool) -> Result<()> {
        let author = match Digest::from_hex(author) {
            Ok(id) => id.to_hex(),
            // Someone copied from elsewhere goes by their address there.
            Err(_) if valid_url(author) => author.to_string(),
            Err(_) => bail!("not an author ID"),
        };
        let mut f = self.filters();
        if on {
            f.muted.insert(author);
        } else {
            f.muted.remove(&author);
        }
        self.save_filters(&f)
    }

    pub fn set_hide_ownerless(&self, on: bool) -> Result<()> {
        let mut f = self.filters();
        f.hide_ownerless = on;
        self.save_filters(&f)
    }

    /// `{"hide_ownerless":bool,"muted":["<hex>",…]}`.
    pub fn filters_json(&self) -> String {
        let f = self.filters();
        let mut muted: Vec<_> = f.muted.iter().map(|m| format!("\"{m}\"")).collect();
        muted.sort();
        format!("{{\"hide_ownerless\":{},\"muted\":[{}]}}", f.hide_ownerless, muted.join(","))
    }

    /// Publish a post, or a reply to `parent` (an ID or prefix), with up to
    /// [`MAX_PHOTOS`] JPEG or PNG photos. Hidden details in the photos
    /// (location, device) are removed; a photo that can't be cleaned is
    /// refused. `anonymous`: ownerless if top-level, the thread-scoped key
    /// if a reply, sent by the private route. Returns the new post's ID.
    pub fn post(&self, text: &str, parent: Option<&str>, anonymous: bool, photos: &[Vec<u8>]) -> Result<String> {
        self.post_with(text, parent, anonymous, photos, None).map(|o| o.id().to_hex())
    }

    /// As [`Mobile::post`]; with `thread`, the start of a thread in that community.
    pub(crate) fn post_with(
        &self,
        text: &str,
        parent: Option<&str>,
        anonymous: bool,
        photos: &[Vec<u8>],
        thread: Option<(Digest, &str)>,
    ) -> Result<VerifiedObject> {
        if thread.is_none() && text.trim().is_empty() && photos.is_empty() {
            bail!("nothing to post");
        }
        if photos.len() > MAX_PHOTOS {
            bail!("at most {MAX_PHOTOS} photos in a post");
        }
        let limit = if anonymous { self.config_anonymous_limit() } else { mesh_object::blob::MAX_ATTACHMENT_SIZE };
        if photos.iter().map(|p| p.len() as u64).sum::<u64>() > limit {
            bail!("the photos are too large to send anonymously (every relay on the route carries them all)");
        }
        let (parent, root) = match parent {
            Some(p) => self.node.with_store(|s| -> Result<_> {
                let id = mesh_forum::current(s, &parse_id(s, p)?)?;
                s.get(&id)?.context("that post isn't here")?;
                Ok((Some(id), Some(mesh_forum::thread_scope(s, &id)?)))
            })?,
            None => (None, None),
        };
        let mut content = match thread {
            Some((community, title)) => Thread { community, title: title.trim().into(), text: text.trim().into() }.content()?,
            None => Content::post(text.trim()),
        };
        if let Some(p) = parent {
            content = content.reply_to(p);
        }
        let source = if anonymous { BlobSource::Cache } else { BlobSource::Own };
        for (i, photo) in photos.iter().enumerate() {
            let media_type = media_type_of(photo).with_context(|| format!("photo {} isn't a JPEG or PNG", i + 1))?;
            let clean = match strip_metadata(media_type, photo) {
                Ok(Strip::Cleaned { data, .. }) => data,
                Ok(Strip::NothingToStrip) => photo.clone(),
                Ok(Strip::Unsupported) => bail!("can't remove hidden details from photo {}", i + 1),
                Err(e) => bail!("photo {} couldn't be read to remove hidden details ({e})", i + 1),
            };
            let w = self.node.with_store(|s| s.add_file(&clean, source))?;
            content = content.attach(Attachment { object: w.manifest, key: w.key, media_type: media_type.into(), size: w.size });
        }
        let obj = if anonymous {
            content.created_ms -= content.created_ms % 60_000; // coarse, like the CLI
            let obj = match root {
                Some(root) => create(content, Author::Signed(&self.thread_key(&root)?))?,
                None => create(content, Author::Ownerless)?,
            };
            self.node.publish_anonymous(&obj)?;
            obj
        } else {
            let obj = create(content, Author::Signed(&self.me))?;
            self.node.publish(&obj)?;
            obj
        };
        Ok(obj)
    }

    fn config_anonymous_limit(&self) -> u64 {
        mesh_node::Config::default().max_anonymous_attachments
    }

    /// This person's key for anonymous replies in a thread, by its scope
    /// ([`mesh_forum::thread_scope`]).
    fn thread_key(&self, root: &Digest) -> Result<Keypair> {
        Ok(Keypair::derive_thread_key(&crate::site::anonymous_secret(self)?, root))
    }

    /// The short ID this person's anonymous replies in `id`'s thread show.
    pub fn anonymous_in_thread(&self, id: &str) -> Result<String> {
        let root = self.node.with_store(|s| mesh_forum::thread_scope(s, &parse_id(s, id)?))?;
        Ok(self.thread_key(&root)?.public().id().short())
    }

    /// Newest top-level posts, and threads in communities followed here,
    /// without the muted, as a JSON array of posts
    /// (see [`Mobile::push_entry`]).
    pub fn feed(&self, limit: usize) -> Result<String> {
        let f = self.filters();
        self.node.with_store(|s| -> Result<String> {
            let roots = mesh_forum::feed(s, &mesh_forum::followed(&self.home), limit + f.muted.len().min(200) + 50)?;
            self.push_list(&f, s, &roots, limit)
        })
    }

    /// `roots` as a JSON array of posts, without the muted.
    pub(crate) fn push_list(&self, f: &Filters, s: &Store, roots: &[VerifiedObject], limit: usize) -> Result<String> {
        let me = self.me.public().id();
        {
            let mut out = String::from("[");
            for (n, o) in roots.iter().filter(|o| !f.hides(o)).take(limit).enumerate() {
                if n > 0 {
                    out.push(',');
                }
                push_entry(&mut out, s, o, &[me], 0)?;
            }
            out.push(']');
            Ok(out)
        }
    }

    /// A post and every reply under it, depth first, as
    /// `{"anonymous_as":"<short id>","posts":[post with "depth"…]}`. A muted
    /// author's replies keep their place but show `"muted":true` and no body.
    pub fn thread(&self, id: &str) -> Result<String> {
        let f = self.filters();
        let me = self.me.public().id();
        let (root, top) = self.node.with_store(|s| -> Result<_> {
            let id = mesh_forum::current(s, &parse_id(s, id)?)?;
            Ok((mesh_forum::thread_scope(s, &id)?, s.get(&id)?.context("that post isn't here")?))
        })?;
        let mine_anon = self.thread_key(&root)?.public().id();
        self.node.with_store(|s| -> Result<String> {
            let mut out = String::new();
            let _ = write!(out, "{{\"anonymous_as\":\"{}\",\"posts\":[", mine_anon.short());
            let mut stack = vec![(Item::Post(Box::new(top)), 0usize)];
            let mut n = 0;
            while let Some((item, depth)) = stack.pop() {
                if n == MAX_THREAD {
                    break;
                }
                if n > 0 {
                    out.push(',');
                }
                n += 1;
                let (id, o) = match &item {
                    Item::Post(o) => (o.id(), Some(o)),
                    Item::Removed(id) => (*id, None),
                };
                let Some(o) = o else {
                    let _ = write!(out, "{{\"id\":\"{}\",\"depth\":{depth},\"removed\":true}}", id.to_hex());
                    push_kids(s, &mut stack, &id, depth)?;
                    continue;
                };
                if f.hides(o) {
                    let _ = write!(out, "{{\"id\":\"{}\",\"depth\":{depth},\"muted\":true}}", o.id().to_hex());
                } else {
                    push_entry(&mut out, s, o, &[me, mine_anon], depth)?;
                }
                push_kids(s, &mut stack, &id, depth)?;
            }
            out.push_str("]}");
            Ok(out)
        })
    }

    /// The bytes of a post's photo (`index` from 0), or `None` if it hasn't
    /// all arrived yet, in which case it's queued to download.
    pub fn photo(&self, id: &str, index: usize) -> Result<Option<Vec<u8>>> {
        let o = self.node.with_store(|s| -> Result<_> { s.get(&parse_id(s, id)?)?.context("that post isn't here") })?;
        let a = o.object().attachments.get(index).context("no such photo")?;
        if !a.media_type.starts_with("image/") {
            bail!("that attachment isn't a photo");
        }
        let complete = self.node.with_store(|s| have(s, a));
        if !complete {
            self.node.fetch_attachments(&o)?;
            return Ok(None);
        }
        let mut out = Vec::with_capacity(a.size as usize);
        self.node.with_store(|s| s.write_attachment(&WantedAttachment::from(a), &mut out))?;
        Ok(Some(out))
    }
}

fn push_kids(s: &Store, stack: &mut Vec<(Item, usize)>, id: &Digest, depth: usize) -> Result<()> {
    if depth < MAX_DEPTH {
        // Oldest first, so it goes on last.
        stack.extend(mesh_forum::replies(s, id)?.into_iter().rev().map(|k| (k, depth + 1)));
    }
    Ok(())
}

/// One post as JSON: `{"id","author","author_id","mine","created_ms","title",
/// "body","replies","depth","community","source","outlet","sent",
/// "photos":[{"type","size","have"}]}`. `author` and `author_id` are null for
/// ownerless posts; `mine` if signed by one of `me`. A copy from elsewhere has
/// its author there (`@sam@piefed.social`) and its `source` address; else
/// that's null. `outlet`: the server a signed reply to this can go to, or
/// null. `sent`: its author has sent it out.
fn push_entry(out: &mut String, s: &Store, o: &VerifiedObject, me: &[Digest], depth: usize) -> Result<()> {
    let obj = o.object();
    let author = obj.author.as_ref().map(|a| a.id());
    let shown = mesh_forum::shown(o);
    let _ = write!(out, "{{\"id\":\"{}\",", o.id().to_hex());
    match author {
        Some(_) if shown.copied.is_some() => {
            let m = Mirror::of(obj).context("checked above")?;
            out.push_str("\"author\":");
            push_json_str(out, &mesh_object::forum::handle(&m.author));
            out.push_str(",\"author_id\":");
            push_json_str(out, &m.author);
            out.push(',');
        }
        Some(a) => {
            let _ = write!(out, "\"author\":\"{}\",\"author_id\":\"{}\",", a.short(), a.to_hex());
        }
        None => out.push_str("\"author\":null,\"author_id\":null,"),
    }
    let mine = author.is_some_and(|a| me.contains(&a));
    let _ = write!(
        out,
        "\"mine\":{mine},\"created_ms\":{},\"replies\":{},\"depth\":{depth},\"body\":",
        shown.copied.as_ref().map_or(obj.created_ms, |c| c.published),
        mesh_forum::replies(s, &o.id())?.len()
    );
    push_json_str(out, &shown.text);
    let mut maybe = |name: &str, v: Option<&str>| {
        let _ = write!(out, ",\"{name}\":");
        match v {
            Some(v) => push_json_str(out, v),
            None => out.push_str("null"),
        }
    };
    maybe("title", shown.title.as_deref());
    maybe("source", shown.copied.as_ref().map(|c| c.source.as_str()));
    maybe("outlet", mesh_forum::reply_outlet(s, &o.id())?.as_ref().map(|t| t.host.as_str()));
    let place = if shown.title.is_some() { mesh_forum::community_of(s, &o.id())? } else { None };
    maybe("community", place.as_ref().map(|c| c.community.name.as_str()));
    let _ = write!(out, ",\"sent\":{}", mesh_forum::permit(s, o)?.is_some());
    out.push_str(",\"photos\":[");
    for (i, a) in obj.attachments.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"type\":");
        push_json_str(out, &a.media_type);
        let _ = write!(out, ",\"size\":{},\"have\":{}}}", a.size, have(s, a));
    }
    out.push_str("]}");
    Ok(())
}
