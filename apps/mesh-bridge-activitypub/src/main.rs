//! `mesh-bridge`: copies fediverse communities into SocialMesh, and replies
//! back. See docs/FEDIVERSE-BRIDGE.md.

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use mesh_bridge::bridge::{init, Bridge};
use mesh_bridge::server;
use mesh_crypto::vault::Vault;
use mesh_crypto::{Digest, Keypair};
use mesh_node::{Config, Node};
use mesh_store::Store;
use mesh_transport_tcp::{TcpTransport, DEFAULT_PORT};
use std::future::IntoFuture;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[derive(Parser)]
#[command(name = "mesh-bridge", version, about = "Copies fediverse communities into SocialMesh, and replies back")]
struct Cli {
    /// The bridge's own folder: never the one you post from.
    #[arg(long, global = true, env = "MESH_BRIDGE_HOME", default_value = "mesh-bridge")]
    home: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Set up a bridge.
    Init {
        /// The public domain it will answer at, over HTTPS.
        #[arg(long)]
        domain: String,
        /// Who runs it and how to reach them. Shown publicly.
        #[arg(long)]
        operator: String,
    },
    /// Run it.
    Run {
        /// Where to listen for the web server in front of it (which does HTTPS).
        #[arg(long, default_value = "127.0.0.1:8787")]
        web: String,
        /// Where to listen for mesh nodes.
        #[arg(long, default_value_t = format!("0.0.0.0:{DEFAULT_PORT}"))]
        listen: String,
    },
    /// Start copying a community (!name@server, or its address). `mesh-bridge
    /// run` sends the request.
    Follow {
        community: String,
        /// You've asked its moderators and they agreed, knowing that copies
        /// can't always be deleted.
        #[arg(long)]
        moderators_agreed: bool,
        /// Send mesh people's replies back too.
        #[arg(long)]
        replies_out: bool,
    },
    /// Stop copying a community.
    Leave {
        community: String,
        /// Also take back everything copied from it.
        #[arg(long)]
        remove_copies: bool,
    },
    /// What's copied, and who has an account here.
    Status,
    /// Never copy this person (by profile address), and take back what was.
    Exclude { profile: String },
    /// Let someone from the mesh send more a day (by SocialMesh ID).
    Approve { id: String },
    /// Stop carrying someone's posts (by SocialMesh ID).
    Block { id: String },
    Unblock { id: String },
    /// Ask for a post sent from here to be deleted (by its address).
    TakeDown { url: String },
    /// Reports other servers have sent.
    Reports,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    let home = cli.home;
    let id = |s: &str| Digest::from_hex(s.trim()).context("give the full SocialMesh ID (66 characters; `mesh-bridge status` lists them)");
    if let Cmd::Init { domain, operator } = &cli.cmd {
        init(&home, domain, operator)?;
        println!("Bridge set up in {} for {domain}.", home.display());
        println!("Next: point a web server doing HTTPS for {domain} at 127.0.0.1:8787, then `mesh-bridge run`.");
        eprintln!("note: this folder holds the bridge's keys and those of every account it makes. Keep it private and backed up.");
        return Ok(());
    }
    let b = Bridge::open(&home)?;
    match cli.cmd {
        Cmd::Init { .. } => unreachable!("handled above"),
        Cmd::Run { web, listen } => run(b, &web, listen).await?,
        Cmd::Follow { community, moderators_agreed, replies_out } => {
            if !moderators_agreed {
                bail!(
                    "ask the community's moderators first. Tell them what's copied (posts and comments, as text and links), that \
                     copies on phones can't always be deleted, and whether replies will come back. If they agree, add --moderators-agreed"
                );
            }
            let c = b.follow(&community, replies_out).await?;
            println!("Asking {} to send us its posts. On the mesh: {}", c.actor, mesh_forum::address_text(&c.address));
            println!("(a running `mesh-bridge run` sends the request)");
        }
        Cmd::Leave { community, remove_copies } => {
            let all = b.db(|d| d.communities())?;
            let c = all.iter().find(|c| c.actor == community || c.name == community).context("not copying that; see `mesh-bridge status`")?;
            let n = b.leave(&c.actor, remove_copies)?;
            println!("No longer copying {}{}", c.name, if remove_copies { format!("; removed {n} copies") } else { String::new() });
        }
        Cmd::Status => {
            println!("Bridge {} at {}, run by {}", b.identity().short(), b.domain, b.operator);
            println!("\nCommunities:");
            for c in b.db(|d| d.communities())? {
                println!("  {}  [{}{}]  {}", c.name, c.state, if c.replies_out { ", replies out" } else { "" }, c.actor);
            }
            println!("\nPeople from the mesh:");
            for a in b.db(|d| d.accounts())? {
                println!("  @{}@{}  [{}]  {}", a.username, b.domain, a.state, a.identity.to_hex());
            }
            let n = b.db(|d| d.waiting())?.len();
            if n > 0 {
                println!("\n{n} waiting to go out: over someone's daily limit (`approve` raises it), or what they answer hasn't arrived.");
            }
        }
        Cmd::Exclude { profile } => println!("Won't copy {profile} again; removed {} copies.", b.exclude(profile.trim())?),
        Cmd::Approve { id: i } => {
            let known = b.db(|d| d.set_account_state(&id(&i)?, "approved"))?;
            println!("{}", if known { "Approved." } else { "No account here has that ID yet." });
        }
        Cmd::Block { id: i } => {
            b.block(&id(&i)?)?;
            println!("Blocked. Posts already sent stay up; `mesh-bridge take-down` removes one.");
        }
        Cmd::Unblock { id: i } => {
            let i = id(&i)?;
            b.db(|d| d.block(&i, false))?;
            b.db(|d| d.set_account_state(&i, "new"))?;
            println!("Unblocked.");
        }
        Cmd::TakeDown { url } => println!("{}", b.take_down(url.trim())?),
        Cmd::Reports => {
            for (at, signer, about, text) in b.db(|d| d.reports())? {
                println!("{}  from {signer}\n  about {about}\n  {text}\n", mesh_bridge::bridge::rfc3339(at));
            }
        }
    }
    Ok(())
}

async fn run(b: Bridge, web: &str, listen: String) -> Result<()> {
    let b = Arc::new(b);
    // A mesh node on the same home: what the bridge stores, it announces.
    let vault = Vault::open(&b.home, std::env::var("MESH_PASSPHRASE").ok().as_deref())?;
    let link = Keypair::from_seed(&vault.read_or_create(&b.home.join("link.key"))?);
    let config = Config { listen: Some(listen), ..Config::default() };
    let node = Node::new(link, Store::open(&b.home)?, Arc::new(TcpTransport), config);
    let running = node.start().await?;
    let socket = tokio::net::TcpListener::bind(web).await.with_context(|| format!("listening on {web}"))?;
    println!("Bridge {} for {}", b.identity().short(), b.domain);
    println!("Mesh: {}", running.listening.join(", "));
    println!("Web:  http://{web} (needs HTTPS in front of it)");

    let site = tokio::spawn(axum::serve(socket, server::router(b.clone())).into_future());
    let work = |name: &'static str, every: u64, b: Arc<Bridge>| {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(every));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut n = 0u64;
            loop {
                tick.tick().await;
                let r = match name {
                    "incoming" => b.process_incoming().await.map(|_| ()),
                    "deliveries" => b.deliver().await.map(|_| ()),
                    "mesh" => b.process_mesh(n % 15 == 0),
                    _ => b.db(|d| d.tidy(mesh_object::now_ms())),
                };
                if let Err(e) = r {
                    eprintln!("{name}: {e:#}");
                }
                n += 1;
            }
        })
    };
    let jobs = [
        work("incoming", 1, b.clone()),
        work("deliveries", 2, b.clone()),
        work("mesh", 2, b.clone()),
        work("tidying", 3600, b.clone()),
    ];
    tokio::select! {
        r = site => r??,
        _ = tokio::signal::ctrl_c() => println!("Shutting down..."),
    }
    for j in jobs {
        j.abort();
    }
    running.shutdown().await;
    Ok(())
}
