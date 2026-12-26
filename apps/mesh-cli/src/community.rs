//! `mesh community …` and `mesh outside …`: communities, their threads, and
//! what goes out through a bridge (SPEC.md §13).

use super::{ago, attach_files, coarsen, load_identity, print_object, read_secret, save_direct, save_private, write_secret};
use anyhow::{bail, Context, Result};
use clap::Subcommand;
use mesh_crypto::{Digest, Keypair};
use mesh_forum::{address_text, Outside, Outlet, OUTSIDE_NOTICE};
use mesh_object::forum::{Body, Thread};
use mesh_object::{create, Author, VerifiedObject, KIND_POST};
use mesh_store::{Origin, Store};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub enum CommunityCmd {
    /// Start a community. Its key, kept here, is its address: it lets you
    /// change the description and suggest threads to hide, nothing more.
    New {
        /// A local name for the key (letters, digits, -).
        key: String,
        /// The name people see.
        #[arg(long)]
        name: String,
        /// Description and rules.
        #[arg(long, default_value = "")]
        about: String,
    },
    /// Change a community's name or description.
    Edit {
        key: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        about: Option<String>,
    },
    /// Communities held here.
    List,
    /// A community's threads, newest first.
    Show {
        community: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Include threads its key holder suggests hiding.
        #[arg(long)]
        all: bool,
    },
    /// Show a community's threads in `mesh feed`.
    Follow { community: String },
    Unfollow { community: String },
    /// Start a thread.
    Post {
        community: String,
        #[arg(long)]
        title: String,
        text: String,
        /// No author; takes the private route.
        #[arg(long, conflicts_with = "send_out")]
        anonymous: bool,
        /// Attach a file (repeatable), as for `mesh publish`.
        #[arg(long = "attach", value_name = "FILE")]
        attach: Vec<PathBuf>,
        #[arg(long)]
        keep_metadata: bool,
        /// Also send it to the network this community is copied from.
        #[arg(long)]
        send_out: bool,
    },
    /// Suggest hiding threads. Each reader's client decides.
    Hide { key: String, ids: Vec<String> },
    Unhide { key: String, ids: Vec<String> },
}

#[derive(Subcommand)]
pub enum OutsideCmd {
    /// Whether your replies leave the mesh, and under what name.
    Status,
    /// Agree to replies going back to the networks they answer.
    On {
        /// The name to be shown under there.
        #[arg(long)]
        name: Option<String>,
    },
    /// Keep replies on the mesh unless you send one with `mesh outside send`.
    Off,
    /// Send one of your posts out now.
    Send { id: String },
    /// Ask for one of your posts to be deleted outside. It stays on the mesh.
    Withdraw { id: String },
}

fn key_path(home: &Path, name: &str) -> Result<PathBuf> {
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        bail!("key names use letters, digits and - only");
    }
    Ok(home.join("community-keys").join(format!("{name}.key")))
}

fn load_key(home: &Path, name: &str) -> Result<Keypair> {
    let seed = read_secret(&key_path(home, name)?)
        .with_context(|| format!("no community key `{name}`: make one with `mesh community new {name} --name \"…\"`"))?;
    Ok(Keypair::from_seed(&seed))
}

pub fn run(home: &Path, cmd: CommunityCmd) -> Result<()> {
    fs::create_dir_all(home)?;
    let store = Store::open(home)?;
    match cmd {
        CommunityCmd::New { key, name, about } => {
            let path = key_path(home, &key)?;
            if path.exists() {
                bail!("a community key called `{key}` already exists");
            }
            let k = Keypair::generate();
            // Check the name before leaving a key behind.
            let obj = create(mesh_forum::community_content(&store, &k, &name, &about)?, Author::Signed(&k))?;
            fs::create_dir_all(path.parent().expect("key path has a parent"))?;
            write_secret(&path, &k.seed())?;
            store.put(&obj, &Origin::Local)?;
            mesh_forum::follow(home, &k.public().id(), true)?;
            println!("Community \"{}\": {}", name.trim(), address_text(&k.public().id()));
            println!("Start a thread with: mesh community post {} --title \"…\" \"…\"", k.public().id().short());
            Ok(())
        }
        CommunityCmd::Edit { key, name, about } => {
            let k = load_key(home, &key)?;
            let now = mesh_forum::community(&store, &k.public().id())?.context("that community isn't held here")?.community;
            let name = name.unwrap_or(now.name);
            let about = about.unwrap_or(now.about);
            save_direct(&store, &create(mesh_forum::community_content(&store, &k, &name, &about)?, Author::Signed(&k))?)
        }
        CommunityCmd::List => {
            let followed = mesh_forum::followed(home);
            let all = mesh_forum::communities(&store)?;
            if all.is_empty() {
                println!("(none yet: they arrive like posts, or start one with `mesh community new`)");
            }
            for h in all {
                let n = mesh_forum::threads(&store, &h, 1000, false)?.len();
                let from = h.origin_host().map(|o| format!("  ·  copied from {o} by a bridge")).unwrap_or_default();
                let mark = if followed.contains(&h.address) { "  ·  followed" } else { "" };
                println!("{}  {}  ·  {n} threads{from}{mark}", h.address.short(), h.community.name);
            }
            Ok(())
        }
        CommunityCmd::Show { community, limit, all } => {
            let h = mesh_forum::find(&store, &community)?;
            println!("{}  ({})", h.community.name, address_text(&h.address));
            if let Some(c) = &h.community.copied {
                println!("Copied from {} by bridge {}", c.origin, c.bridge.short());
            }
            for line in h.community.about.lines() {
                println!("  {line}");
            }
            println!();
            let me = load_identity(home).map(|k| k.public().id()).unwrap_or_else(|_| Digest::of(b"no identity"));
            for o in mesh_forum::threads(&store, &h, limit, all)? {
                print_object(&o, me, None, Some(&store));
                println!("  ↳ {} replies  (mesh object show {})\n", mesh_forum::replies(&store, &o.id())?.len(), o.id().short());
            }
            Ok(())
        }
        CommunityCmd::Follow { community } => set_follow(home, &store, &community, true),
        CommunityCmd::Unfollow { community } => set_follow(home, &store, &community, false),
        CommunityCmd::Post { community, title, text, anonymous, attach, keep_metadata, send_out } => {
            let h = mesh_forum::find(&store, &community)?;
            let outlet = if send_out {
                agreed(home)?;
                let host = h.origin_host().unwrap_or("anywhere else");
                Some(mesh_forum::thread_outlet(&h).with_context(|| format!("this community's bridge doesn't send posts to {host}"))?)
            } else {
                None
            };
            let c = Thread { community: h.address, title: title.trim().into(), text }.content()?;
            let c = attach_files(&store, c, &attach, anonymous, keep_metadata)?;
            if anonymous {
                eprintln!("note: ownerless threads cannot be edited or withdrawn; copies may persist indefinitely.");
                return save_private(&store, &create(coarsen(c), Author::Ownerless)?);
            }
            let me = load_identity(home)?;
            let obj = create(c, Author::Signed(&me))?;
            save_direct(&store, &obj)?;
            match outlet {
                Some(o) => send(home, &store, &me, &obj, &o, false),
                None => Ok(()),
            }
        }
        CommunityCmd::Hide { key, ids } => hide(home, &store, &key, &ids, true),
        CommunityCmd::Unhide { key, ids } => hide(home, &store, &key, &ids, false),
    }
}

fn set_follow(home: &Path, store: &Store, community: &str, on: bool) -> Result<()> {
    let h = mesh_forum::find(store, community)?;
    mesh_forum::follow(home, &h.address, on)?;
    println!("{} {}", if on { "Following" } else { "No longer following" }, h.community.name);
    Ok(())
}

fn hide(home: &Path, store: &Store, key: &str, ids: &[String], on: bool) -> Result<()> {
    let k = load_key(home, key)?;
    let ids = ids.iter().map(|i| store.resolve(i)).collect::<Result<Vec<_>, _>>()?;
    if ids.is_empty() {
        bail!("name at least one thread");
    }
    save_direct(store, &create(mesh_forum::hide_content(store, &k, &ids, on)?, Author::Signed(&k))?)
}

fn agreed(home: &Path) -> Result<Outside> {
    let o = Outside::load(home);
    if !o.agreed {
        bail!("{OUTSIDE_NOTICE}\n\nTo agree: mesh outside on --name \"…\"");
    }
    Ok(o)
}

/// Publish the permit that sends `obj` out, by the route `obj` took.
fn send(home: &Path, store: &Store, me: &Keypair, obj: &VerifiedObject, outlet: &Outlet, private: bool) -> Result<()> {
    let name = Outside::load(home).name;
    let c = mesh_forum::permit_content(&obj.id(), outlet, name.as_deref(), false)?;
    if private {
        store.put_stem(&create(coarsen(c), Author::Signed(me))?, true)?;
    } else {
        store.put(&create(c, Author::Signed(me))?, &Origin::Local)?;
    }
    println!("Also going to {}, under your name, when it reaches the bridge.", outlet.host);
    println!("(take it back with `mesh outside withdraw {}`)", obj.id().short());
    Ok(())
}

/// After a signed reply: send it back where the post it answers came from,
/// if that's possible and the person has agreed.
pub fn reply_out(home: &Path, store: &Store, me: &Keypair, obj: &VerifiedObject, private: bool, mesh_only: bool) -> Result<()> {
    let parent = obj.object().parent.context("a reply has a parent")?;
    let Some(outlet) = mesh_forum::reply_outlet(store, &parent)? else {
        let copied = mesh_forum::community_of(store, &parent)?.and_then(|c| c.origin_host().map(str::to_string));
        if let Some(host) = copied {
            println!("Only on the mesh: what it answers isn't on {host}, or its bridge doesn't send replies.");
        }
        return Ok(());
    };
    let o = Outside::load(home);
    if mesh_only || (o.agreed && !o.by_default) {
        println!("Only on the mesh, not on {}.", outlet.host);
        return Ok(());
    }
    if !o.agreed {
        println!("Only on the mesh for now. It could also go to {}:", outlet.host);
        println!("{OUTSIDE_NOTICE}");
        println!("To agree: mesh outside on --name \"…\"   then: mesh outside send {}", obj.id().short());
        return Ok(());
    }
    send(home, store, me, obj, &outlet, private)
}

pub fn outside(home: &Path, cmd: OutsideCmd) -> Result<()> {
    let mut o = Outside::load(home);
    match cmd {
        OutsideCmd::Status => {
            match (o.agreed, o.by_default) {
                (false, _) => println!("Nothing leaves the mesh: you haven't agreed to it.\n\n{OUTSIDE_NOTICE}"),
                (true, true) => println!("Replies to copied posts also go back where they came from."),
                (true, false) => println!("Replies stay on the mesh unless you send them out."),
            }
            println!("Name there: {}", o.name.as_deref().unwrap_or("(none: your short ID)"));
            Ok(())
        }
        OutsideCmd::On { name } => {
            println!("{OUTSIDE_NOTICE}\n");
            o.agreed = true;
            o.by_default = true;
            if let Some(n) = name {
                let max = mesh_object::forum::MAX_PERSON_CHARS;
                o.name = Some(mesh_object::forum::clean_line(&n, max).context("that name has nothing visible in it")?);
            }
            o.save(home)?;
            println!("Agreed. Replies to copied posts now go out too; `--mesh-only` keeps one here.");
            Ok(())
        }
        OutsideCmd::Off => {
            o.by_default = false;
            o.save(home)?;
            println!("Replies stay on the mesh.");
            Ok(())
        }
        OutsideCmd::Send { id } => {
            agreed(home)?;
            let (store, me, obj) = mine(home, &id)?;
            if mesh_forum::permit(&store, &obj)?.is_some() {
                bail!("{} has already been sent out", obj.id().short());
            }
            let outlet = if let Some(t) = Thread::of(obj.object()) {
                mesh_forum::community(&store, &t.community)?.as_ref().and_then(mesh_forum::thread_outlet)
            } else {
                match (obj.object().kind.as_str(), obj.object().parent) {
                    (KIND_POST, Some(p)) => mesh_forum::reply_outlet(&store, &p)?,
                    _ => None,
                }
            };
            let outlet = outlet.context("there's nowhere for it to go: it isn't in a community whose bridge sends posts, or what it answers is only on the mesh")?;
            send(home, &store, &me, &obj, &outlet, store.origin(&obj.id())? != Some(Origin::Local))
        }
        OutsideCmd::Withdraw { id } => {
            let (store, me, obj) = mine(home, &id)?;
            let c = mesh_forum::withdraw_content(&store, &obj)?;
            if store.origin(&obj.id())? == Some(Origin::Local) {
                store.put(&create(c, Author::Signed(&me))?, &Origin::Local)?;
            } else {
                // It left by the private route, so this does too. Its time still
                // has to be later than the permit's, so that isn't rounded.
                store.put_stem(&create(c, Author::Signed(&me))?, true)?;
            }
            println!("The bridge will ask for it to be deleted there. Other servers may keep copies.");
            println!("It's still on the mesh ({}).", ago(obj.object().created_ms));
            Ok(())
        }
    }
}

fn mine(home: &Path, id: &str) -> Result<(Store, Keypair, VerifiedObject)> {
    let store = Store::open(home)?;
    let me = load_identity(home)?;
    let obj = store.get(&store.resolve(id)?)?.context("object not stored locally")?;
    if obj.object().author != Some(me.public()) {
        bail!("only posts signed with your name can go out (anonymous ones never do)");
    }
    Ok((store, me, obj))
}
