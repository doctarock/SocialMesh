//! What the bridge remembers, apart from the mesh objects themselves
//! (`bridge.db` in its home). Holds the signing keys of the accounts it
//! makes, so the file is as private as the keys.

use anyhow::{Context, Result};
use mesh_crypto::Digest;
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::path::Path;
use std::time::Duration;

pub struct Db(Connection);

#[derive(Clone, Debug)]
pub struct Community {
    /// The group's ActivityPub ID.
    pub actor: String,
    pub inbox: String,
    pub address: Digest,
    pub name: String,
    pub state: String,
    pub replies_out: bool,
    pub follow_id: String,
}

/// A copy we published.
#[derive(Clone, Debug)]
pub struct Item {
    pub source: String,
    pub mesh_id: Digest,
    pub actor: String,
    pub community: String,
    pub updated: u64,
    pub removed: bool,
}

/// A mesh post we sent out.
#[derive(Clone, Debug)]
pub struct Sent {
    pub url: String,
    pub username: String,
    pub community: String,
    pub object: String,
    pub deleted: bool,
}

#[derive(Clone, Debug)]
pub struct Account {
    pub identity: Digest,
    pub username: String,
    pub name: String,
    pub key: Vec<u8>,
    /// `new`, `approved` or `blocked`.
    pub state: String,
    pub created_ms: u64,
}

pub struct Delivery {
    pub id: i64,
    pub inbox: String,
    /// Empty: the bridge's own actor.
    pub username: String,
    pub body: String,
    pub attempts: u32,
}

pub struct Incoming {
    pub id: i64,
    pub signer: String,
    pub body: String,
    pub attempts: u32,
}

/// Unprocessed messages kept; more are refused until some are done.
const MAX_INCOMING: i64 = 10_000;

fn digest(h: String) -> rusqlite::Result<Digest> {
    Digest::from_hex(&h).map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e)))
}

fn community(r: &Row<'_>) -> rusqlite::Result<Community> {
    Ok(Community {
        actor: r.get(0)?,
        inbox: r.get(1)?,
        address: digest(r.get(2)?)?,
        name: r.get(3)?,
        state: r.get(4)?,
        replies_out: r.get(5)?,
        follow_id: r.get(6)?,
    })
}
const COMMUNITY: &str = "SELECT actor, inbox, address, name, state, replies_out, follow_id FROM communities";

fn item(r: &Row<'_>) -> rusqlite::Result<Item> {
    Ok(Item {
        source: r.get(0)?,
        mesh_id: digest(r.get(1)?)?,
        actor: r.get(2)?,
        community: r.get(3)?,
        updated: r.get::<_, i64>(4)? as u64,
        removed: r.get(5)?,
    })
}
const ITEM: &str = "SELECT source, mesh_id, actor, community, updated, removed FROM items";

fn account(r: &Row<'_>) -> rusqlite::Result<Account> {
    Ok(Account {
        identity: digest(r.get(0)?)?,
        username: r.get(1)?,
        name: r.get(2)?,
        key: r.get(3)?,
        state: r.get(4)?,
        created_ms: r.get::<_, i64>(5)? as u64,
    })
}
const ACCOUNT: &str = "SELECT identity, username, name, key, state, created_ms FROM accounts";

fn sent(r: &Row<'_>) -> rusqlite::Result<Sent> {
    Ok(Sent { url: r.get(0)?, username: r.get(1)?, community: r.get(2)?, object: r.get(3)?, deleted: r.get(4)? })
}
const SENT: &str = "SELECT url, username, community, object, deleted FROM sent";

impl Db {
    pub fn open(home: &Path) -> Result<Db> {
        let db = Connection::open(home.join("bridge.db"))?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS communities (
                 actor TEXT PRIMARY KEY, inbox TEXT NOT NULL, address TEXT NOT NULL UNIQUE, name TEXT NOT NULL,
                 state TEXT NOT NULL, replies_out INTEGER NOT NULL, follow_id TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS items (
                 source TEXT PRIMARY KEY, mesh_id TEXT NOT NULL, actor TEXT NOT NULL, community TEXT NOT NULL,
                 updated INTEGER NOT NULL, removed INTEGER NOT NULL DEFAULT 0);
             CREATE INDEX IF NOT EXISTS items_actor ON items(actor);
             -- Every version published, for the daily cap.
             CREATE TABLE IF NOT EXISTS published (community TEXT NOT NULL, at_ms INTEGER NOT NULL, bytes INTEGER NOT NULL);
             CREATE INDEX IF NOT EXISTS published_at ON published(community, at_ms);
             CREATE TABLE IF NOT EXISTS accounts (
                 identity TEXT PRIMARY KEY, username TEXT NOT NULL UNIQUE, name TEXT NOT NULL, key BLOB NOT NULL,
                 state TEXT NOT NULL, created_ms INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS blocked (identity TEXT PRIMARY KEY);
             CREATE TABLE IF NOT EXISTS sent (
                 mesh_id TEXT PRIMARY KEY, url TEXT NOT NULL UNIQUE, username TEXT NOT NULL, community TEXT NOT NULL,
                 object TEXT NOT NULL, at_ms INTEGER NOT NULL, deleted INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS bans (
                 username TEXT NOT NULL, community TEXT NOT NULL, until_ms INTEGER NOT NULL,
                 PRIMARY KEY (username, community));
             CREATE TABLE IF NOT EXISTS excluded (actor TEXT PRIMARY KEY);
             CREATE TABLE IF NOT EXISTS actors (id TEXT PRIMARY KEY, doc TEXT NOT NULL, fetched_ms INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS deliveries (
                 id INTEGER PRIMARY KEY AUTOINCREMENT, inbox TEXT NOT NULL, username TEXT NOT NULL, body TEXT NOT NULL,
                 attempts INTEGER NOT NULL DEFAULT 0, next_ms INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS incoming (
                 id INTEGER PRIMARY KEY AUTOINCREMENT, signer TEXT NOT NULL, body TEXT NOT NULL,
                 attempts INTEGER NOT NULL DEFAULT 0, next_ms INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS seen (id TEXT PRIMARY KEY, at_ms INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS waiting (permit TEXT PRIMARY KEY, first_ms INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS reports (at_ms INTEGER NOT NULL, signer TEXT NOT NULL, about TEXT NOT NULL, text TEXT NOT NULL);",
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(home.join("bridge.db"), std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(Db(db))
    }

    /// Run `f` in one transaction.
    pub fn atomically<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let tx = self.0.unchecked_transaction()?;
        let v = f()?;
        tx.commit()?;
        Ok(v)
    }

    // ---- settings ----
    pub fn get(&self, k: &str) -> Result<Option<String>> {
        Ok(self.0.query_row("SELECT v FROM meta WHERE k = ?1", [k], |r| r.get(0)).optional()?)
    }
    pub fn set(&self, k: &str, v: &str) -> Result<()> {
        self.0.execute("INSERT INTO meta (k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v", [k, v])?;
        Ok(())
    }

    // ---- communities ----
    pub fn save_community(&self, c: &Community) -> Result<()> {
        self.0.execute(
            "INSERT INTO communities (actor, inbox, address, name, state, replies_out, follow_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(actor) DO UPDATE SET inbox = excluded.inbox, name = excluded.name, state = excluded.state,
                 replies_out = excluded.replies_out, follow_id = excluded.follow_id",
            params![c.actor, c.inbox, c.address.to_hex(), c.name, c.state, c.replies_out, c.follow_id],
        )?;
        Ok(())
    }
    pub fn communities(&self) -> Result<Vec<Community>> {
        let mut st = self.0.prepare(&format!("{COMMUNITY} ORDER BY name"))?;
        let v = st.query_map([], community)?.collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }
    pub fn community(&self, actor: &str) -> Result<Option<Community>> {
        Ok(self.0.query_row(&format!("{COMMUNITY} WHERE actor = ?1"), [actor], community).optional()?)
    }
    pub fn community_at(&self, address: &Digest) -> Result<Option<Community>> {
        Ok(self.0.query_row(&format!("{COMMUNITY} WHERE address = ?1"), [address.to_hex()], community).optional()?)
    }
    pub fn set_community_state(&self, actor: &str, state: &str) -> Result<()> {
        self.0.execute("UPDATE communities SET state = ?2 WHERE actor = ?1", [actor, state])?;
        Ok(())
    }

    // ---- copies in ----
    pub fn save_item(&self, i: &Item, at_ms: u64, bytes: usize) -> Result<()> {
        self.0.execute(
            "INSERT INTO items (source, mesh_id, actor, community, updated, removed) VALUES (?1, ?2, ?3, ?4, ?5, 0)
             ON CONFLICT(source) DO UPDATE SET mesh_id = excluded.mesh_id, updated = excluded.updated, removed = 0",
            params![i.source, i.mesh_id.to_hex(), i.actor, i.community, i.updated as i64],
        )?;
        self.0.execute("INSERT INTO published VALUES (?1, ?2, ?3)", params![i.community, at_ms as i64, bytes as i64])?;
        Ok(())
    }
    pub fn item(&self, source: &str) -> Result<Option<Item>> {
        Ok(self.0.query_row(&format!("{ITEM} WHERE source = ?1"), [source], item).optional()?)
    }
    pub fn items_of(&self, column: ItemBy, value: &str) -> Result<Vec<Item>> {
        let c = match column {
            ItemBy::Actor => "actor",
            ItemBy::Community => "community",
        };
        let mut st = self.0.prepare(&format!("{ITEM} WHERE {c} = ?1 AND removed = 0"))?;
        let v = st.query_map([value], item)?.collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }
    pub fn set_removed(&self, source: &str) -> Result<()> {
        self.0.execute("UPDATE items SET removed = 1 WHERE source = ?1", [source])?;
        Ok(())
    }
    /// Objects and bytes published for a community since `since_ms`.
    pub fn published_since(&self, community: &str, since_ms: u64) -> Result<(u64, u64)> {
        Ok(self.0.query_row(
            "SELECT COUNT(*), COALESCE(SUM(bytes), 0) FROM published WHERE community = ?1 AND at_ms > ?2",
            params![community, since_ms as i64],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
        )?)
    }

    // ---- people who asked not to be copied ----
    pub fn exclude(&self, actor: &str, on: bool) -> Result<()> {
        let sql = if on { "INSERT OR IGNORE INTO excluded VALUES (?1)" } else { "DELETE FROM excluded WHERE actor = ?1" };
        self.0.execute(sql, [actor])?;
        Ok(())
    }
    pub fn excluded(&self, actor: &str) -> Result<bool> {
        Ok(self.0.query_row("SELECT 1 FROM excluded WHERE actor = ?1", [actor], |_| Ok(())).optional()?.is_some())
    }

    // ---- accounts for mesh people ----
    pub fn account(&self, identity: &Digest) -> Result<Option<Account>> {
        Ok(self.0.query_row(&format!("{ACCOUNT} WHERE identity = ?1"), [identity.to_hex()], account).optional()?)
    }
    pub fn account_named(&self, username: &str) -> Result<Option<Account>> {
        Ok(self.0.query_row(&format!("{ACCOUNT} WHERE username = ?1"), [username], account).optional()?)
    }
    pub fn accounts(&self) -> Result<Vec<Account>> {
        let mut st = self.0.prepare(&format!("{ACCOUNT} ORDER BY created_ms"))?;
        let v = st.query_map([], account)?.collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }
    pub fn add_account(&self, a: &Account) -> Result<()> {
        self.0.execute(
            "INSERT INTO accounts (identity, username, name, key, state, created_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![a.identity.to_hex(), a.username, a.name, a.key, a.state, a.created_ms as i64],
        )?;
        Ok(())
    }
    pub fn set_account_state(&self, identity: &Digest, state: &str) -> Result<bool> {
        Ok(self.0.execute("UPDATE accounts SET state = ?2 WHERE identity = ?1", params![identity.to_hex(), state])? > 0)
    }
    /// Blocking works on people who have no account yet, too.
    pub fn block(&self, identity: &Digest, on: bool) -> Result<()> {
        let sql = if on { "INSERT OR IGNORE INTO blocked VALUES (?1)" } else { "DELETE FROM blocked WHERE identity = ?1" };
        self.0.execute(sql, [identity.to_hex()])?;
        Ok(())
    }
    pub fn blocked(&self, identity: &Digest) -> Result<bool> {
        Ok(self.0.query_row("SELECT 1 FROM blocked WHERE identity = ?1", [identity.to_hex()], |_| Ok(())).optional()?.is_some())
    }
    pub fn ban(&self, username: &str, community: &str, until_ms: u64) -> Result<()> {
        self.0.execute(
            "INSERT INTO bans VALUES (?1, ?2, ?3) ON CONFLICT(username, community) DO UPDATE SET until_ms = excluded.until_ms",
            params![username, community, until_ms.min(i64::MAX as u64) as i64],
        )?;
        Ok(())
    }
    pub fn unban(&self, username: &str, community: &str) -> Result<()> {
        self.0.execute("DELETE FROM bans WHERE username = ?1 AND community = ?2", [username, community])?;
        Ok(())
    }
    pub fn banned(&self, username: &str, community: &str, now_ms: u64) -> Result<bool> {
        Ok(self
            .0
            .query_row(
                "SELECT 1 FROM bans WHERE username = ?1 AND community = ?2 AND until_ms > ?3",
                params![username, community, now_ms as i64],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    // ---- posts out ----
    pub fn add_sent(&self, mesh_id: &Digest, s: &Sent, at_ms: u64) -> Result<()> {
        self.0.execute(
            "INSERT INTO sent (mesh_id, url, username, community, object, at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![mesh_id.to_hex(), s.url, s.username, s.community, s.object, at_ms as i64],
        )?;
        Ok(())
    }
    pub fn sent(&self, mesh_id: &Digest) -> Result<Option<Sent>> {
        Ok(self.0.query_row(&format!("{SENT} WHERE mesh_id = ?1"), [mesh_id.to_hex()], sent).optional()?)
    }
    /// The mesh ID and record of what we sent out as `url`.
    pub fn sent_as(&self, url: &str) -> Result<Option<(Digest, Sent)>> {
        let id: Option<String> = self.0.query_row("SELECT mesh_id FROM sent WHERE url = ?1", [url], |r| r.get(0)).optional()?;
        let Some(id) = id else { return Ok(None) };
        let id = Digest::from_hex(&id)?;
        Ok(self.sent(&id)?.map(|s| (id, s)))
    }
    pub fn set_sent_deleted(&self, mesh_id: &Digest) -> Result<()> {
        self.0.execute("UPDATE sent SET deleted = 1, object = '' WHERE mesh_id = ?1", [mesh_id.to_hex()])?;
        Ok(())
    }
    pub fn sent_since(&self, username: &str, since_ms: u64) -> Result<u64> {
        Ok(self.0.query_row(
            "SELECT COUNT(*) FROM sent WHERE username = ?1 AND at_ms > ?2",
            params![username, since_ms as i64],
            |r| r.get::<_, i64>(0),
        )? as u64)
    }
    /// Posts by everyone the operator hasn't approved, together.
    pub fn sent_by_new_since(&self, since_ms: u64) -> Result<u64> {
        Ok(self.0.query_row(
            "SELECT COUNT(*) FROM sent JOIN accounts USING (username) WHERE state = 'new' AND at_ms > ?1",
            [since_ms as i64],
            |r| r.get::<_, i64>(0),
        )? as u64)
    }

    // ---- actors we've looked up ----
    pub fn cached_actor(&self, id: &str) -> Result<Option<(String, u64)>> {
        Ok(self
            .0
            .query_row("SELECT doc, fetched_ms FROM actors WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)))
            .optional()?)
    }
    pub fn cache_actor(&self, id: &str, doc: &str, now_ms: u64) -> Result<()> {
        self.0.execute(
            "INSERT INTO actors VALUES (?1, ?2, ?3) ON CONFLICT(id) DO UPDATE SET doc = excluded.doc, fetched_ms = excluded.fetched_ms",
            params![id, doc, now_ms as i64],
        )?;
        Ok(())
    }

    // ---- queues ----
    pub fn queue_delivery(&self, inbox: &str, username: &str, body: &str) -> Result<()> {
        self.0.execute("INSERT INTO deliveries (inbox, username, body, next_ms) VALUES (?1, ?2, ?3, 0)", [inbox, username, body])?;
        Ok(())
    }
    pub fn due_deliveries(&self, now_ms: u64, limit: usize) -> Result<Vec<Delivery>> {
        let mut st = self.0.prepare("SELECT id, inbox, username, body, attempts FROM deliveries WHERE next_ms <= ?1 ORDER BY id LIMIT ?2")?;
        let v = st
            .query_map(params![now_ms as i64, limit as i64], |r| {
                Ok(Delivery { id: r.get(0)?, inbox: r.get(1)?, username: r.get(2)?, body: r.get(3)?, attempts: r.get(4)? })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }
    pub fn delivered(&self, id: i64) -> Result<()> {
        self.0.execute("DELETE FROM deliveries WHERE id = ?1", [id])?;
        Ok(())
    }
    pub fn retry_delivery(&self, id: i64, next_ms: u64) -> Result<()> {
        self.0.execute("UPDATE deliveries SET attempts = attempts + 1, next_ms = ?2 WHERE id = ?1", params![id, next_ms as i64])?;
        Ok(())
    }

    /// Queue a checked message. `false` if it's a repeat; an error if we're swamped.
    pub fn queue_incoming(&self, unique: &str, signer: &str, body: &str, now_ms: u64) -> Result<bool> {
        let n: i64 = self.0.query_row("SELECT COUNT(*) FROM incoming", [], |r| r.get(0))?;
        if n >= MAX_INCOMING {
            anyhow::bail!("too much waiting to be processed");
        }
        self.atomically(|| {
            if self.0.execute("INSERT OR IGNORE INTO seen VALUES (?1, ?2)", params![unique, now_ms as i64])? == 0 {
                return Ok(false);
            }
            self.0.execute("INSERT INTO incoming (signer, body, next_ms) VALUES (?1, ?2, 0)", [signer, body])?;
            Ok(true)
        })
    }
    pub fn next_incoming(&self, now_ms: u64) -> Result<Option<Incoming>> {
        Ok(self
            .0
            .query_row(
                "SELECT id, signer, body, attempts FROM incoming WHERE next_ms <= ?1 ORDER BY id LIMIT 1",
                [now_ms as i64],
                |r| Ok(Incoming { id: r.get(0)?, signer: r.get(1)?, body: r.get(2)?, attempts: r.get(3)? }),
            )
            .optional()?)
    }
    pub fn processed(&self, id: i64) -> Result<()> {
        self.0.execute("DELETE FROM incoming WHERE id = ?1", [id])?;
        Ok(())
    }
    pub fn retry_incoming(&self, id: i64, next_ms: u64) -> Result<()> {
        self.0.execute("UPDATE incoming SET attempts = attempts + 1, next_ms = ?2 WHERE id = ?1", params![id, next_ms as i64])?;
        Ok(())
    }

    pub fn wait_for(&self, permit: &Digest, now_ms: u64) -> Result<()> {
        self.0.execute("INSERT OR IGNORE INTO waiting VALUES (?1, ?2)", params![permit.to_hex(), now_ms as i64])?;
        Ok(())
    }
    pub fn waiting(&self) -> Result<Vec<(Digest, u64)>> {
        let mut st = self.0.prepare("SELECT permit, first_ms FROM waiting ORDER BY first_ms, rowid LIMIT 5000")?;
        let v = st.query_map([], |r| Ok((digest(r.get(0)?)?, r.get::<_, i64>(1)? as u64)))?.collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }
    pub fn stop_waiting(&self, permit: &Digest) -> Result<()> {
        self.0.execute("DELETE FROM waiting WHERE permit = ?1", [permit.to_hex()])?;
        Ok(())
    }

    // ---- reports from other servers, for the operator ----
    pub fn report(&self, signer: &str, about: &str, text: &str, now_ms: u64) -> Result<()> {
        self.0.execute("INSERT INTO reports VALUES (?1, ?2, ?3, ?4)", params![now_ms as i64, signer, about, text])?;
        self.0.execute("DELETE FROM reports WHERE rowid NOT IN (SELECT rowid FROM reports ORDER BY rowid DESC LIMIT 1000)", [])?;
        Ok(())
    }
    pub fn reports(&self) -> Result<Vec<(u64, String, String, String)>> {
        let mut st = self.0.prepare("SELECT at_ms, signer, about, text FROM reports ORDER BY at_ms DESC LIMIT 100")?;
        let v = st
            .query_map([], |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    /// Forget what's no longer needed.
    pub fn tidy(&self, now_ms: u64) -> Result<()> {
        let ago = |days: u64| now_ms.saturating_sub(days * 86_400_000) as i64;
        self.0.execute("DELETE FROM seen WHERE at_ms < ?1", [ago(7)])?;
        self.0.execute("DELETE FROM published WHERE at_ms < ?1", [ago(2)])?;
        self.0.execute("DELETE FROM actors WHERE fetched_ms < ?1", [ago(7)])?;
        Ok(())
    }

    pub fn setting(&self, k: &str) -> Result<String> {
        self.get(k)?.with_context(|| "this bridge isn't set up: run `mesh-bridge init` first".to_string())
    }
}

#[derive(Clone, Copy)]
pub enum ItemBy {
    Actor,
    Community,
}
