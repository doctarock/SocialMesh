//! From other servers into the mesh.
//!
//! Who can say what: a community speaks for what's in it (its server signs
//! an Announce of each activity), and a server speaks for its own people. A
//! post from a third server isn't taken on the community's word: it's
//! fetched from where it lives.

use crate::bridge::{id_of, ids, parse_time, server_of, Bridge, DAY_MS, OPT_OUT, PUBLIC};
use crate::db::{Community, Item, ItemBy};
use crate::net::Fetched;
use crate::text::html_to_text;
use anyhow::{Context, Result};
use mesh_crypto::Digest;
use mesh_object::forum::{clean_line, valid_url, Body, Mirror, MAX_TITLE_CHARS};
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;

/// How far up a thread to go looking for a comment's ancestors.
const MAX_CLIMB: usize = 20;
const MAX_TRIES: u32 = 6;

impl Bridge {
    /// Take in a request already checked to be from `signer`. Processing
    /// happens later, in order (see [`Bridge::process_incoming`]).
    pub fn accept(&self, signer: &str, body: &[u8]) -> Result<()> {
        let v: Value = serde_json::from_slice(body)?;
        anyhow::ensure!(v["actor"].as_str().or(v["actor"]["id"].as_str()) == Some(signer), "signed by someone other than its actor");
        let id = v["id"].as_str().context("no id")?;
        self.db(|d| d.queue_incoming(&format!("{signer} {id}"), signer, &v.to_string(), mesh_object::now_ms()))?;
        Ok(())
    }

    /// Work through what's come in. Returns how many were handled.
    pub async fn process_incoming(&self) -> Result<usize> {
        let mut n = 0;
        while let Some(m) = self.db(|d| d.next_incoming(mesh_object::now_ms()))? {
            n += 1;
            let v: Value = serde_json::from_str(&m.body)?;
            match self.handle(&m.signer, &v).await {
                Ok(note) => {
                    if let Some(note) = note {
                        println!("{note}");
                    }
                    self.db(|d| d.processed(m.id))?;
                }
                Err(e) if m.attempts + 1 >= MAX_TRIES => {
                    println!("Gave up on {} from {}: {e:#}", v["type"], m.signer);
                    self.db(|d| d.processed(m.id))?;
                }
                Err(_) => {
                    let wait = 30_000u64 << (2 * m.attempts);
                    self.db(|d| d.retry_incoming(m.id, mesh_object::now_ms() + wait))?;
                }
            }
        }
        Ok(n)
    }

    async fn handle(&self, signer: &str, v: &Value) -> Result<Option<String>> {
        match v["type"].as_str().unwrap_or("") {
            answer @ ("Accept" | "Reject") => {
                let Some(c) = self.db(|d| d.community(signer))? else { return Ok(None) };
                if id_of(&v["object"]) != Some(c.follow_id.as_str()) || c.state == "left" {
                    return Ok(None);
                }
                let state = if answer == "Accept" { "accepted" } else { "rejected" };
                self.db(|d| d.set_community_state(signer, state))?;
                Ok(Some(format!("{} {state} our request to copy it", c.name)))
            }
            "Announce" => {
                let Some(c) = self.db(|d| d.community(signer))? else { return Ok(None) };
                match c.state.as_str() {
                    "accepted" => {}
                    // Only followers are sent these, so it has said yes. Lemmy
                    // can lose its Accept to a server it has just met.
                    "pending" => {
                        self.db(|d| d.set_community_state(signer, "accepted"))?;
                        println!("{} accepted our request to copy it", c.name);
                    }
                    _ => return Ok(None),
                }
                self.announced(&c, &v["object"]).await
            }
            // Someone deletes their own post, or their account.
            "Delete" => {
                let Some(what) = id_of(&v["object"]) else { return Ok(None) };
                if what == signer {
                    let n = self.remove_all(ItemBy::Actor, signer)?;
                    return Ok((n > 0).then(|| format!("Removed {n} copies: {signer} is gone")));
                }
                match self.db(|d| d.item(what))? {
                    Some(i) if i.actor == signer && !i.removed => {
                        self.remove(&i)?;
                        Ok(Some(format!("Removed the copy of {what}: deleted by its author")))
                    }
                    _ => Ok(None),
                }
            }
            // A server bans someone everywhere on it: one of its own people, or one of ours.
            "Block" | "Undo" => {
                let undo = v["type"] == "Undo";
                let b = if undo { &v["object"] } else { v };
                let server = server_of(signer);
                let whole = b["target"].as_str().is_some_and(|t| server_of(t) == server && t.ends_with(&format!("//{server}/")));
                let Some(who) = id_of(&b["object"]).filter(|_| b["type"] == "Block" && whole) else { return Ok(None) };
                if let Some(u) = self.username_in(who) {
                    for c in self.db(|d| d.communities())?.iter().filter(|c| server_of(&c.actor) == server) {
                        self.db(|d| if undo { d.unban(&u, &c.actor) } else { d.ban(&u, &c.actor, ban_end(b)) })?;
                    }
                    return Ok(Some(format!("{server} {} {u}", if undo { "lifted its ban on" } else { "banned" })));
                }
                if undo || b["removeData"] != true || server_of(who) != server {
                    return Ok(None);
                }
                let n = self.remove_all(ItemBy::Actor, who)?;
                Ok((n > 0).then(|| format!("Removed {n} copies: {server} banned {who}")))
            }
            "Flag" => {
                let about = ids(&v["object"]).join(" ");
                let clip = |s: &str| s.chars().take(1000).collect::<String>();
                let why = clip(v["content"].as_str().or(v["summary"].as_str()).unwrap_or(""));
                self.db(|d| d.report(signer, &clip(&about), &why, mesh_object::now_ms()))?;
                Ok(Some(format!("Report from {signer} (see `mesh-bridge reports`)")))
            }
            _ => Ok(None),
        }
    }

    /// Something a community passed on to its followers.
    async fn announced(&self, c: &Community, inner: &Value) -> Result<Option<String>> {
        let object = &inner["object"];
        match inner["type"].as_str().unwrap_or("") {
            "Create" | "Update" => self.import(c, object, 0, false).await,
            // The object itself, or only its address.
            "Page" | "Note" | "Article" | "Question" => self.import(c, inner, 0, false).await,
            "" if inner.is_string() => self.import(c, inner, 0, false).await,
            // By its author or by a moderator: the community vouches for either.
            "Delete" | "Remove" => {
                // "Remove" also takes things out of lists (pinned posts, moderators).
                if inner["target"].as_str().is_some_and(|t| t != c.actor) {
                    return Ok(None);
                }
                let Some(what) = id_of(object) else { return Ok(None) };
                if let Some((mesh_id, sent)) = self.db(|d| d.sent_as(what))? {
                    if sent.community == c.actor && !sent.deleted {
                        self.db(|d| d.set_sent_deleted(&mesh_id))?;
                        return Ok(Some(format!("{} removed {what} there", c.name)));
                    }
                    return Ok(None);
                }
                match self.db(|d| d.item(what))? {
                    Some(i) if i.community == c.actor && !i.removed => {
                        self.remove(&i)?;
                        Ok(Some(format!("Removed the copy of {what}")))
                    }
                    _ => Ok(None),
                }
            }
            "Undo" => match object["type"].as_str().unwrap_or("") {
                "Delete" | "Remove" => match id_of(&object["object"]) {
                    Some(what) if self.db(|d| d.item(what))?.is_some_and(|i| i.community == c.actor && i.removed) => {
                        // Fetched afresh: it may have changed while it was gone.
                        self.import(c, &Value::String(what.into()), 0, true).await
                    }
                    _ => Ok(None),
                },
                "Block" => {
                    if let Some(u) = id_of(&object["object"]).and_then(|a| self.username_in(a)) {
                        self.db(|d| d.unban(&u, &c.actor))?;
                        return Ok(Some(format!("{} lifted its ban on {u}", c.name)));
                    }
                    Ok(None)
                }
                _ => Ok(None),
            },
            "Block" => {
                let Some(who) = id_of(object) else { return Ok(None) };
                let Some(u) = self.username_in(who) else {
                    // Someone from elsewhere, perhaps along with all they posted there.
                    if inner["removeData"] != true {
                        return Ok(None);
                    }
                    let theirs = self.db(|d| d.items_of(ItemBy::Actor, who))?;
                    let theirs: Vec<_> = theirs.iter().filter(|i| i.community == c.actor).collect();
                    for i in &theirs {
                        self.remove(i)?;
                    }
                    return Ok(Some(format!("Removed {} copies: {} banned {who}", theirs.len(), c.name)));
                };
                self.db(|d| d.ban(&u, &c.actor, ban_end(inner)))?;
                Ok(Some(format!("{} banned {u}: nothing more of theirs goes there", c.name)))
            }
            _ => Ok(None), // votes, pins, locks
        }
    }

    /// Copy a post or comment, and the comments above it if we lack them.
    /// `again`: even if it was removed before.
    fn import<'a>(&'a self, c: &'a Community, given: &'a Value, climbed: usize, again: bool) -> Pin<Box<dyn Future<Output = Result<Option<String>>> + Send + 'a>> {
        Box::pin(async move {
            let Some(id) = id_of(given).filter(|i| valid_url(i)) else { return Ok(None) };
            if self.ours(id) {
                return Ok(None);
            }
            let known = self.db(|d| d.item(id))?;
            if known.as_ref().is_some_and(|k| (k.removed && !again) || k.community != c.actor) {
                return Ok(None);
            }
            let fetched;
            let o = if given.is_object() && server_of(id) == server_of(&c.actor) {
                given
            } else {
                match self.fetch(id).await? {
                    Fetched::Doc(d) => fetched = d,
                    Fetched::Gone | Fetched::Refused => return Ok(None),
                }
                &fetched
            };
            let Some(author) = author_of(o).filter(|a| valid_url(a) && server_of(a) == server_of(id)) else { return Ok(None) };
            if !matches!(o["type"].as_str(), Some("Page" | "Note" | "Article" | "Question" | "Event" | "Video")) {
                return Ok(None);
            }
            let audience: Vec<&str> = [&o["to"], &o["cc"], &o["audience"]].into_iter().flat_map(ids).collect();
            if !audience.iter().any(|a| [PUBLIC, "as:Public", "Public"].contains(a)) || o["sensitive"] == true {
                return Ok(None);
            }

            let reply_to = id_of(&o["inReplyTo"]);
            let parent: Option<Digest> = match reply_to {
                None if !audience.contains(&c.actor.as_str()) => return Ok(None),
                None => None,
                Some(p) => match self.mesh_id_of(p, c)? {
                    Some(m) => Some(m),
                    None if climbed < MAX_CLIMB => {
                        self.import(c, &Value::String(p.into()), climbed + 1, false).await?;
                        match self.mesh_id_of(p, c)? {
                            Some(m) => Some(m),
                            None => return Ok(None), // its parent isn't copied, so neither is it
                        }
                    }
                    None => return Ok(None),
                },
            };
            if self.db(|d| d.excluded(author))? {
                return Ok(None);
            }
            match self.actor(author, DAY_MS).await? {
                Some(a) if !opted_out(&a) => {}
                _ => return Ok(None),
            }

            let text = body_text(o);
            let title = match reply_to {
                Some(_) => None,
                None => match o["name"].as_str().and_then(|n| clean_line(n, MAX_TITLE_CHARS)) {
                    Some(t) => Some(t),
                    // Posts from apps without titles: their first words.
                    None => match clean_line(&text, 80) {
                        Some(t) => Some(t),
                        None => return Ok(None),
                    },
                },
            };
            let now = mesh_object::now_ms();
            let published = parse_time(&o["published"]).unwrap_or(now).min(now);
            let mut updated = parse_time(&o["updated"]).unwrap_or(published).min(now).max(published);
            if let Some(k) = known.as_ref().filter(|k| !k.removed) {
                let held = self.store(|s| s.get(&k.mesh_id))?.and_then(|h| Mirror::of(h.object()));
                if held.as_ref().is_some_and(|h| h.text == text && h.title == title) {
                    return Ok(None);
                }
                if updated < k.updated {
                    return Ok(None); // an older edit, arriving late
                }
                // Changed without saying when.
                if updated == k.updated {
                    updated = now.max(k.updated + 1);
                }
            }
            let (count, bytes) = self.db(|d| d.published_since(&c.actor, now.saturating_sub(DAY_MS)))?;
            if count >= self.limits.copies || bytes >= self.limits.copy_bytes {
                return Ok(Some(format!("Skipped {id}: {} is over its daily limit", c.name)));
            }
            let mut m = Mirror { source: id.into(), author: author.into(), published, updated, community: c.address, title, text };
            m.fit();
            let obj = self.publish(m.content()?, &self.me, parent)?;
            let item = Item { source: id.into(), mesh_id: obj.id(), actor: author.into(), community: c.actor.clone(), updated, removed: false };
            self.db(|d| d.save_item(&item, now, obj.bytes().len()))?;
            Ok(Some(format!("Copied {id} as {}", obj.id().short())))
        })
    }

    /// The mesh object for something in this community: a live copy, or a
    /// mesh post we sent there.
    pub(crate) fn mesh_id_of(&self, url: &str, c: &Community) -> Result<Option<Digest>> {
        self.db(|d| {
            if let Some(i) = d.item(url)? {
                return Ok((!i.removed && i.community == c.actor).then_some(i.mesh_id));
            }
            Ok(d.sent_as(url)?.filter(|(_, s)| !s.deleted && s.community == c.actor).map(|(id, _)| id))
        })
    }
}

fn ban_end(block: &Value) -> u64 {
    parse_time(&block["endTime"]).or(parse_time(&block["expires"])).unwrap_or(u64::MAX)
}

fn author_of(o: &Value) -> Option<&str> {
    match &o["attributedTo"] {
        // Some servers list the channel too; the person is marked as one.
        Value::Array(a) => a.iter().find(|p| p["type"] == "Person").or(a.first()).and_then(id_of),
        v => id_of(v),
    }
}

fn opted_out(actor: &Value) -> bool {
    let mut text = String::new();
    for f in [&actor["name"], &actor["summary"], &actor["source"]["content"]] {
        // Tags are often links with the # and the word marked up apart.
        text += &f.as_str().map(strip_tags).unwrap_or_default().to_lowercase();
        text.push(' ');
    }
    OPT_OUT.iter().any(|t| text.contains(t))
}

fn strip_tags(s: &str) -> String {
    let mut inside = false;
    s.chars()
        .filter(|c| {
            match c {
                '<' => inside = true,
                '>' if inside => {
                    inside = false;
                    return false;
                }
                _ => {}
            }
            !inside
        })
        .collect()
}

/// The text people wrote, with the addresses of links and media after it.
fn body_text(o: &Value) -> String {
    let source = &o["source"];
    let mut text = match (source["mediaType"].as_str(), source["content"].as_str(), o["content"].as_str()) {
        (Some("text/markdown"), Some(s), _) => s.trim().to_string(),
        (_, _, Some(html)) => html_to_text(html),
        _ => String::new(),
    };
    let id = o["id"].as_str().unwrap_or("");
    let attached = match &o["attachment"] {
        Value::Array(a) => a.iter().collect(),
        Value::Null => vec![],
        v => vec![v],
    };
    for a in attached.into_iter().take(10) {
        let Some(link) = a["href"].as_str().or(a["url"].as_str()).filter(|l| valid_url(l)) else { continue };
        if link != id && !text.contains(link) {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(link);
        }
    }
    text.replace('\r', "")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn opting_out_is_seen_through_markup() {
        assert!(opted_out(&json!({"summary": "<p>hi <a href=\"x\">#<span>NoBridge</span></a></p>"})));
        assert!(opted_out(&json!({"source": {"content": "gardener #nobot"}})));
        assert!(!opted_out(&json!({"summary": "I build bridges", "name": "Bo"})));
    }

    #[test]
    fn text_prefers_markdown_and_keeps_links() {
        let o = json!({
            "id": "https://a.example/1", "content": "<p>x</p>", "source": {"content": "**x**", "mediaType": "text/markdown"},
            "attachment": [{"type": "Link", "href": "https://news.example/story"}, {"type": "Link", "href": "https://a.example/1"}, {"href": "javascript:x"}],
        });
        assert_eq!(body_text(&o), "**x**\n\nhttps://news.example/story");
    }
}
