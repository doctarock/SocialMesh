//! Communities on the phone, and what goes out through a bridge (SPEC.md §13).

use crate::{push_json_str, Mobile};
use anyhow::{bail, Context, Result};
use mesh_crypto::{Digest, Keypair};
use mesh_forum::{Outlet, Outside, OUTSIDE_NOTICE};
use mesh_object::forum::{clean_line, MAX_PERSON_CHARS};
use mesh_object::{create, Author, VerifiedObject};
use mesh_store::Origin;
use std::fmt::Write as _;

impl Mobile {
    /// Communities held here, as a JSON array of `{"address","short","name",
    /// "about","threads","hidden","followed","mine","host","outlet"}`. `hidden`:
    /// how many more threads its key holder suggests hiding; `host`: where
    /// it's copied from, or null; `outlet`: that server, if posts can go there.
    pub fn communities_json(&self) -> Result<String> {
        let followed = mesh_forum::followed(&self.home);
        let mine = self.community_keys();
        self.node.with_store(|s| -> Result<String> {
            let mut out = String::from("[");
            for (i, h) in mesh_forum::communities(s)?.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                let _ = write!(out, "{{\"address\":\"{}\",\"short\":\"{}\",\"name\":", h.address.to_hex(), h.address.short());
                push_json_str(&mut out, &h.community.name);
                out.push_str(",\"about\":");
                push_json_str(&mut out, &h.community.about);
                for (name, v) in [("host", h.origin_host().map(str::to_string)), ("outlet", mesh_forum::thread_outlet(h).map(|o| o.host))] {
                    let _ = write!(out, ",\"{name}\":");
                    match v {
                        Some(v) => push_json_str(&mut out, &v),
                        None => out.push_str("null"),
                    }
                }
                let shown = mesh_forum::threads(s, h, 200, false)?.len();
                let _ = write!(
                    out,
                    ",\"threads\":{shown},\"hidden\":{},\"followed\":{},\"mine\":{}}}",
                    mesh_forum::threads(s, h, 200, true)?.len().saturating_sub(shown),
                    followed.contains(&h.address),
                    mine.contains(&h.address)
                );
            }
            out.push(']');
            Ok(out)
        })
    }

    /// A community's newest threads, as the feed gives posts. `all`: with
    /// those its key holder suggests hiding.
    pub fn community_threads(&self, address: &str, limit: usize, all: bool) -> Result<String> {
        let f = self.filters();
        self.node.with_store(|s| {
            let h = mesh_forum::find(s, address)?;
            let threads = mesh_forum::threads(s, &h, limit, all)?;
            self.push_list(&f, s, &threads, limit)
        })
    }

    pub fn follow_community(&self, address: &str, on: bool) -> Result<()> {
        let h = self.node.with_store(|s| mesh_forum::find(s, address))?;
        mesh_forum::follow(&self.home, &h.address, on)
    }

    fn community_keys(&self) -> Vec<Digest> {
        let Ok(dir) = std::fs::read_dir(self.home.join("community-keys")) else { return vec![] };
        dir.flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "key"))
            .filter_map(|e| Some(Keypair::from_seed(&self.read_secret(&e.path()).ok()?).public().id()))
            .collect()
    }

    /// Start a community. Returns its address.
    pub fn new_community(&self, name: &str, about: &str) -> Result<String> {
        let k = Keypair::generate();
        let address = k.public().id();
        // Check the name before leaving a key behind.
        let obj = create(self.node.with_store(|s| mesh_forum::community_content(s, &k, name, about))?, Author::Signed(&k))?;
        let dir = self.home.join("community-keys");
        std::fs::create_dir_all(&dir)?;
        self.write_secret(&dir.join(format!("{}.key", address.short().to_ascii_lowercase())), &k.seed())?;
        self.node.publish(&obj)?;
        mesh_forum::follow(&self.home, &address, true)?;
        Ok(address.to_hex())
    }

    /// Start a thread in a community. `outside`: also send it where the
    /// community is copied from. Returns its ID.
    pub fn start_thread(
        &self,
        address: &str,
        title: &str,
        text: &str,
        anonymous: bool,
        photos: &[Vec<u8>],
        outside: bool,
    ) -> Result<String> {
        let h = self.node.with_store(|s| mesh_forum::find(s, address))?;
        let outlet = if outside { Some(self.may_go(anonymous, mesh_forum::thread_outlet(&h))?) } else { None };
        let obj = self.post_with(text, None, anonymous, photos, Some((h.address, title)))?;
        if let Some(o) = outlet {
            self.send_out(&obj, &o)?;
        }
        Ok(obj.id().to_hex())
    }

    /// Reply, and (`outside`) send the reply back where the post it answers
    /// came from. Returns its ID.
    pub fn reply(&self, text: &str, parent: &str, anonymous: bool, photos: &[Vec<u8>], outside: bool) -> Result<String> {
        let outlet = if outside {
            let to = self.node.with_store(|s| -> Result<_> { mesh_forum::reply_outlet(s, &s.resolve(parent)?) })?;
            Some(self.may_go(anonymous, to)?)
        } else {
            None
        };
        let obj = self.post_with(text, Some(parent), anonymous, photos, None)?;
        if let Some(o) = outlet {
            self.send_out(&obj, &o)?;
        }
        Ok(obj.id().to_hex())
    }

    fn may_go(&self, anonymous: bool, outlet: Option<Outlet>) -> Result<Outlet> {
        if anonymous {
            bail!("anonymous posts never leave SocialMesh");
        }
        if !Outside::load(&self.home).agreed {
            bail!("NOT_AGREED: {OUTSIDE_NOTICE}");
        }
        outlet.context("it can't be sent there")
    }

    fn send_out(&self, obj: &VerifiedObject, outlet: &Outlet) -> Result<()> {
        let name = Outside::load(&self.home).name;
        let c = mesh_forum::permit_content(&obj.id(), outlet, name.as_deref(), false)?;
        self.node.publish(&create(c, Author::Signed(&self.me))?)?;
        Ok(())
    }

    /// Ask for one of this person's posts to be deleted outside. It stays here.
    pub fn withdraw(&self, id: &str) -> Result<()> {
        let (content, private) = self.node.with_store(|s| -> Result<_> {
            let o = s.get(&s.resolve(id)?)?.context("that post isn't here")?;
            if o.object().author != Some(self.me.public()) {
                bail!("only your own posts can be taken back");
            }
            Ok((mesh_forum::withdraw_content(s, &o)?, s.origin(&o.id())? != Some(Origin::Local)))
        })?;
        let obj = create(content, Author::Signed(&self.me))?;
        if private { self.node.publish_private(&obj)? } else { self.node.publish(&obj)? };
        Ok(())
    }

    /// `{"agreed","by_default","name","notice"}`.
    pub fn outside_json(&self) -> String {
        let o = Outside::load(&self.home);
        let mut out = format!("{{\"agreed\":{},\"by_default\":{},\"name\":", o.agreed, o.by_default);
        push_json_str(&mut out, o.name.as_deref().unwrap_or(""));
        out.push_str(",\"notice\":");
        push_json_str(&mut out, OUTSIDE_NOTICE);
        out.push('}');
        out
    }

    pub fn set_outside(&self, agreed: bool, by_default: bool, name: &str) -> Result<()> {
        Outside { agreed, by_default, name: clean_line(name, MAX_PERSON_CHARS) }.save(&self.home)
    }
}
