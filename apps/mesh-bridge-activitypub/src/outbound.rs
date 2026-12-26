//! From the mesh to other servers: only posts whose own author gave a permit
//! naming this bridge (SPEC.md §13.5).

use crate::bridge::{rfc3339, with_context, Bridge, DAY_MS, PUBLIC, SELF};
use crate::db::{Account, Community, Sent};
use crate::net::Posted;
use crate::sig::Key;
use crate::text::{cut, markdown_to_html, plain_to_html};
use anyhow::{Context, Result};
use mesh_crypto::Digest;
use mesh_object::forum::{Body, Permit, Thread, KIND_PERMIT};
use mesh_object::{VerifiedObject, KIND_POST, TEXT_MARKDOWN};
use serde_json::{json, Value};

/// A permit that can't be acted on yet (its post hasn't arrived, a limit is
/// reached) is kept this long.
const PATIENCE_MS: u64 = 7 * DAY_MS;
/// What other servers accept.
const MAX_COMMENT: usize = 10_000;
const MAX_POST: usize = 50_000;
const MAX_TITLE: usize = 200;
const MAX_DELIVERY_TRIES: u32 = 12;

enum Verdict {
    Done(Option<String>),
    Wait,
}

impl Bridge {
    /// Look at what's new on the mesh and send out what we've been asked to.
    /// `all`: also look again at permits we couldn't act on yet.
    pub fn process_mesh(&self, all: bool) -> Result<()> {
        let now = mesh_object::now_ms();
        let since: i64 = self.db(|d| d.get("seq"))?.and_then(|s| s.parse().ok()).unwrap_or(0);
        let (entries, permits) = self.store(|s| -> Result<_> {
            let entries = s.entries_since(since)?;
            let mut permits = Vec::new();
            for e in &entries {
                if let Some(o) = s.get(&e.id)? {
                    if o.object().kind == KIND_PERMIT && Permit::of(o.object()).is_some_and(|p| p.bridge == self.identity()) {
                        permits.push(e.id);
                    }
                }
            }
            Ok((entries, permits))
        })?;
        if let Some(last) = entries.last() {
            self.db(|d| {
                d.atomically(|| {
                    for p in &permits {
                        d.wait_for(p, now)?;
                    }
                    d.set("seq", &last.seq.to_string())
                })
            })?;
        }
        if entries.is_empty() && !all {
            return Ok(());
        }
        for (permit, first) in self.db(|d| d.waiting())? {
            match self.act_on(&permit)? {
                Verdict::Done(note) => {
                    if let Some(n) = note {
                        println!("{n}");
                    }
                    self.db(|d| d.stop_waiting(&permit))?;
                }
                Verdict::Wait if now.saturating_sub(first) > PATIENCE_MS => self.db(|d| d.stop_waiting(&permit))?,
                Verdict::Wait => {}
            }
        }
        Ok(())
    }

    fn act_on(&self, permit_id: &Digest) -> Result<Verdict> {
        use Verdict::*;
        let refuse = |why: &str| Ok(Done(Some(format!("Not sending what {} permits: {why}", permit_id.short()))));
        // Still on its private route: acting now would show it came past here.
        let ready = |id: &Digest| -> Result<Option<VerifiedObject>> {
            self.store(|s| if s.is_embargoed(id)? { Ok(None) } else { Ok(s.get(id)?) })
        };
        let Some(p) = ready(permit_id)? else { return Ok(Wait) };
        let (Some(author), Some(post_id)) = (p.object().author, p.object().parent) else { return Ok(Done(None)) };
        let Some(post) = ready(&post_id)? else { return Ok(Wait) };
        if post.object().author != Some(author) {
            return refuse("it isn't by the post's author");
        }
        // The author's last word to us.
        let Some(permit) = self.store(|s| mesh_forum::permits(s, &post))?.into_iter().find(|p| p.bridge == self.identity()) else {
            return Ok(Done(None));
        };
        if let Some(sent) = self.db(|d| d.sent(&post_id))? {
            if permit.withdraw && !sent.deleted {
                return self.withdraw(&post_id, &sent).map(|n| Done(Some(n)));
            }
            return Ok(Done(None));
        }
        if permit.withdraw {
            return Ok(Done(None));
        }
        let Some(c) = self.db(|d| d.community_at(&permit.community))? else { return refuse("it names a community we don't copy") };
        if c.state != "accepted" || !c.replies_out {
            return refuse("we don't send posts there");
        }
        let reply_to = match (post.object().kind.as_str(), post.object().parent, Thread::of(post.object())) {
            (KIND_POST, Some(parent), _) => match self.url_of(&parent, &c)? {
                Some(u) => Some(u),
                None => return Ok(Wait), // what it answers may still be on its way out
            },
            (_, None, Some(t)) if t.community == c.address => None,
            _ => return refuse("it isn't a reply or a thread there"),
        };

        let identity = author.id();
        let now = mesh_object::now_ms();
        let today = now.saturating_sub(DAY_MS);
        if self.db(|d| d.blocked(&identity))? {
            return refuse("its author is blocked here");
        }
        let account = self.db(|d| d.account(&identity))?;
        if let Some(a) = &account {
            if a.state == "blocked" || self.db(|d| d.banned(&a.username, &c.actor, now))? {
                return refuse("its author is banned there");
            }
        }
        let approved = account.as_ref().is_some_and(|a| a.state == "approved");
        let so_far = match &account {
            Some(a) => self.db(|d| d.sent_since(&a.username, today))?,
            None => 0,
        };
        let limit = if approved { self.limits.approved_person } else { self.limits.new_person };
        if so_far >= limit || (!approved && self.db(|d| d.sent_by_new_since(today))? >= self.limits.all_new) {
            return Ok(Wait); // goes tomorrow
        }
        let account = match account {
            Some(a) => a,
            None => self.make_account(&identity, permit.name.as_deref())?,
        };
        let object = self.document(&post, &account, &c, reply_to.as_deref());
        let url = object["id"].as_str().context("documents have an id")?.to_string();
        let actor = self.actor_url(&account.username);
        let act = with_context(json!({
            "id": format!("{url}/create"), "type": "Create", "actor": actor,
            "to": object["to"], "cc": object["cc"], "audience": c.actor, "object": object,
        }));
        let sent = Sent { url: url.clone(), username: account.username.clone(), community: c.actor.clone(), object: object.to_string(), deleted: false };
        self.db(|d| {
            d.atomically(|| {
                d.add_sent(&post_id, &sent, now)?;
                d.queue_delivery(&c.inbox, &account.username, &act.to_string())
            })
        })?;
        Ok(Done(Some(format!("Sending {} to {} as {url}", post_id.short(), c.name))))
    }

    /// Where a mesh object is on the other side, if it is there.
    fn url_of(&self, id: &Digest, c: &Community) -> Result<Option<String>> {
        if let Some(s) = self.db(|d| d.sent(id))? {
            return Ok((!s.deleted && s.community == c.actor).then_some(s.url));
        }
        // Any version of a copy, by any bridge: what counts is that we copied it too.
        let source = match self.store(|s| s.mirror_source(id))? {
            Some((source, _)) => source,
            None => return Ok(None),
        };
        Ok(self.db(|d| d.item(&source))?.filter(|i| !i.removed && i.community == c.actor).map(|i| i.source))
    }

    fn make_account(&self, identity: &Digest, name: Option<&str>) -> Result<Account> {
        let hex = identity.to_hex();
        let slug: String = name.unwrap_or("").chars().filter(char::is_ascii_alphanumeric).take(16).collect::<String>().to_ascii_lowercase();
        let slug = if slug.is_empty() { "mesh".into() } else { slug };
        let taken = |u: &str| self.db(|d| d.account_named(u)).map(|a| a.is_some());
        // Part of the ID in the name: two Sams stay apart, and nobody can pick someone's exact name.
        let mut username = format!("{slug}_{}", &hex[2..10]);
        if taken(&username)? {
            username = format!("{slug}_{}", &hex[2..34]);
        }
        let a = Account {
            identity: *identity,
            username,
            name: name.map_or_else(|| identity.short(), str::to_string),
            key: Key::generate()?,
            state: "new".into(),
            created_ms: mesh_object::now_ms(),
        };
        self.db(|d| d.add_account(&a))?;
        Ok(a)
    }

    fn document(&self, post: &VerifiedObject, a: &Account, c: &Community, reply_to: Option<&str>) -> Value {
        let o = post.object();
        let thread = Thread::of(o);
        let max = if reply_to.is_some() { MAX_COMMENT } else { MAX_POST };
        let mut text = cut(thread.as_ref().map_or(o.body.as_str(), |t| t.text.as_str()), max);
        if !o.attachments.is_empty() {
            let n = o.attachments.len();
            text += &format!("\n\n[{n} attachment{} on SocialMesh only]", if n == 1 { "" } else { "s" });
        }
        let markdown = thread.is_some() || o.body_type == TEXT_MARKDOWN;
        let mut d = json!({
            "id": self.url(&format!("/o/{}", post.id().to_hex())),
            "attributedTo": self.actor_url(&a.username),
            "to": [c.actor, PUBLIC], "cc": [], "audience": c.actor,
            "content": if markdown { markdown_to_html(&text) } else { plain_to_html(&text) },
            "mediaType": "text/html",
            // When it was sent, not when they say they wrote it: that's theirs to claim.
            "published": rfc3339(mesh_object::now_ms()),
            "sensitive": false, "attachment": [], "tag": [],
        });
        if markdown {
            d["source"] = json!({ "content": text, "mediaType": "text/markdown" });
        }
        match (reply_to, thread) {
            (Some(p), _) => {
                d["type"] = json!("Note");
                d["inReplyTo"] = json!(p);
                // Lets their server tell the person they've been answered.
                if let Ok(Some(i)) = self.db(|b| b.item(p)) {
                    d["cc"] = json!([i.actor]);
                    d["tag"] = json!([{ "type": "Mention", "href": i.actor, "name": mesh_object::forum::handle(&i.actor) }]);
                }
            }
            (None, t) => {
                d["type"] = json!("Page");
                d["name"] = json!(t.map(|t| t.title).unwrap_or_default().chars().take(MAX_TITLE).collect::<String>());
                d["commentsEnabled"] = json!(true);
            }
        }
        d
    }

    fn withdraw(&self, post_id: &Digest, s: &Sent) -> Result<String> {
        let c = self.db(|d| d.community(&s.community))?.context("community forgotten")?;
        let act = with_context(json!({
            "id": format!("{}/delete", s.url), "type": "Delete", "actor": self.actor_url(&s.username),
            "to": [PUBLIC], "cc": [c.actor], "audience": c.actor, "object": s.url,
        }));
        self.db(|d| {
            d.atomically(|| {
                d.set_sent_deleted(post_id)?;
                d.queue_delivery(&c.inbox, &s.username, &act.to_string())
            })
        })?;
        Ok(format!("Asked {} to delete {}", c.name, s.url))
    }

    /// Ask for one post we sent out to be deleted, whatever its author wants.
    pub fn take_down(&self, url: &str) -> Result<String> {
        let (id, sent) = self.db(|d| d.sent_as(url))?.context("we never sent out a post with that address")?;
        anyhow::ensure!(!sent.deleted, "already deleted");
        self.withdraw(&id, &sent)
    }

    /// Stop carrying someone's posts.
    pub fn block(&self, identity: &Digest) -> Result<()> {
        self.db(|d| {
            d.block(identity, true)?;
            d.set_account_state(identity, "blocked").map(|_| ())
        })
    }

    /// Send what's queued for other servers. Returns how many went.
    pub async fn deliver(&self) -> Result<usize> {
        let mut n = 0;
        for q in self.db(|d| d.due_deliveries(mesh_object::now_ms(), 50))? {
            let (key, key_id) = self.key(&q.username)?;
            let why = match self.net.post(&q.inbox, &q.body, &key, &key_id).await {
                Ok(Posted::Ok) => {
                    self.db(|d| d.delivered(q.id))?;
                    n += 1;
                    continue;
                }
                // What the bridge itself asks for is tried again even if refused:
                // most often its own web server wasn't reachable yet.
                Ok(Posted::Refused(w)) if q.username == SELF && q.attempts + 1 < MAX_DELIVERY_TRIES => {
                    println!("{} refused our request; will try again. Can it reach https://{}/ ? It said: {w}", q.inbox, self.domain);
                    self.db(|d| d.retry_delivery(q.id, mesh_object::now_ms() + (60_000u64 << q.attempts)))?;
                    continue;
                }
                Ok(Posted::TryLater(_)) if q.attempts + 1 < MAX_DELIVERY_TRIES => {
                    // 1, 2, 4 … minutes: about a day and a half in all.
                    let wait = 60_000u64 << q.attempts;
                    self.db(|d| d.retry_delivery(q.id, mesh_object::now_ms() + wait))?;
                    continue;
                }
                Ok(Posted::TryLater(w) | Posted::Refused(w)) => w,
                Err(e) => format!("{e:#}"),
            };
            println!("{} refused a message{}: {}", q.inbox, if q.username == SELF { "" } else { " from a mesh person" }, why);
            self.db(|d| d.delivered(q.id))?;
        }
        Ok(n)
    }
}
