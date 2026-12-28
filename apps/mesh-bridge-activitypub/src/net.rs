//! Talking to other servers. Addresses come from strangers, so requests go
//! only to public HTTPS hosts, with small limits on time and size.

use crate::sig::Key;
use anyhow::{bail, Context, Result};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{redirect, Client, StatusCode, Url};
use serde_json::Value;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

const MAX_REPLY: usize = 1024 * 1024;
const ACCEPT: &str = "application/activity+json, application/ld+json; profile=\"https://www.w3.org/ns/activitystreams\"";

pub struct Net {
    http: Client,
    /// Allow plain HTTP and local addresses: for tests only.
    insecure: bool,
}

pub enum Fetched {
    Doc(Value),
    /// It isn't there, or not any more.
    Gone,
    /// Its server won't show it to us: don't try again.
    Refused,
}

pub enum Posted {
    Ok,
    Refused(String),
    TryLater(String),
}

fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            let o = a.octets();
            !(a.is_private()
                || a.is_loopback()
                || a.is_link_local()
                || a.is_multicast()
                || a.is_unspecified()
                || a.is_documentation()
                || o[0] == 0
                || o[0] >= 240
                || (o[0] == 100 && (64..128).contains(&o[1])) // carrier NAT
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19)))
        }
        IpAddr::V6(a) => {
            if let Some(v4) = a.to_ipv4_mapped() {
                return public(IpAddr::V4(v4));
            }
            let s = a.segments();
            // Global unicast only (2000::/3), less tunnels that embed an IPv4 address and documentation.
            (s[0] & 0xe000) == 0x2000 && s[0] != 0x2002 && !(s[0] == 0x2001 && (s[1] == 0 || s[1] == 0xdb8))
        }
    }
}

struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found: Vec<SocketAddr> =
                tokio::net::lookup_host((name.as_str(), 0)).await?.filter(|a| public(a.ip())).collect();
            if found.is_empty() {
                return Err(format!("{} has no public address", name.as_str()).into());
            }
            Ok(Box::new(found.into_iter()) as Addrs)
        })
    }
}

/// HTTPS to a named host. Addresses given as numbers never reach the
/// resolver above, so they're refused here.
fn acceptable(u: &Url) -> bool {
    u.scheme() == "https" && u.username().is_empty() && u.password().is_none() && matches!(u.host(), Some(url_host) if is_name(&url_host.to_string()))
}

fn is_name(host: &str) -> bool {
    host.contains('.') && !host.starts_with('[') && host.parse::<IpAddr>().is_err()
}

impl Net {
    pub fn new(insecure: bool) -> Result<Net> {
        let mut b = Client::builder()
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(8))
            .user_agent(concat!("socialmesh-bridge/", env!("CARGO_PKG_VERSION")))
            .redirect(redirect::Policy::none())
            .no_proxy();
        if !insecure {
            b = b.https_only(true).dns_resolver(Arc::new(PublicOnly));
        }
        Ok(Net { http: b.build()?, insecure })
    }

    fn url(&self, u: &str) -> Result<Url> {
        let u: Url = u.parse().with_context(|| format!("bad address {u:?}"))?;
        if !self.insecure && !acceptable(&u) {
            bail!("won't connect to {u}: only https to a public name");
        }
        Ok(u)
    }

    async fn body(mut r: reqwest::Response) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(c) = r.chunk().await? {
            if out.len() + c.len() > MAX_REPLY {
                bail!("reply too large");
            }
            out.extend_from_slice(&c);
        }
        Ok(out)
    }

    /// GET a JSON document, signed as `key` if given. `kinds`: acceptable
    /// content types (so a file someone uploaded isn't taken for a document).
    async fn get(&self, url: &str, accept: &str, kinds: &[&str], key: Option<(&Key, &str)>) -> Result<Fetched> {
        let mut u = self.url(url)?;
        for _ in 0..4 {
            let mut req = self.http.get(u.clone()).header("accept", accept);
            if let Some((k, id)) = key {
                let (host, path) = target(&u);
                for (n, v) in k.headers(id, "GET", &host, &path, None)? {
                    req = req.header(n, v);
                }
            }
            let r = req.send().await?;
            if r.status().is_redirection() {
                let to = r.headers().get("location").and_then(|l| l.to_str().ok()).context("redirect to nowhere")?;
                u = self.url(u.join(to)?.as_str())?;
                continue;
            }
            match r.status() {
                StatusCode::NOT_FOUND | StatusCode::GONE => return Ok(Fetched::Gone),
                StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED => return Ok(Fetched::Refused),
                s if !s.is_success() => bail!("{u} answered {s}"),
                _ => {}
            }
            let kind = r.headers().get("content-type").and_then(|c| c.to_str().ok()).unwrap_or("").to_ascii_lowercase();
            if !kinds.contains(&kind.split(';').next().unwrap_or("").trim()) {
                bail!("{u} isn't the kind of document expected ({kind})");
            }
            return Ok(Fetched::Doc(serde_json::from_slice(&Self::body(r).await?)?));
        }
        bail!("too many redirects from {url}")
    }

    /// Fetch an ActivityPub document. Its `id` must be the address asked for,
    /// so nobody can answer for someone else.
    pub async fn fetch(&self, id: &str, key: (&Key, &str)) -> Result<Fetched> {
        let kinds = ["application/activity+json", "application/ld+json"];
        let doc = match self.get(id, ACCEPT, &kinds, Some(key)).await? {
            Fetched::Doc(d) => d,
            other => return Ok(other),
        };
        if doc["type"] == "Tombstone" {
            return Ok(Fetched::Gone);
        }
        if doc["id"].as_str() != Some(id) {
            bail!("{id} calls itself {}", doc["id"]);
        }
        Ok(Fetched::Doc(doc))
    }

    /// `name@host` to the actor's address.
    pub async fn webfinger(&self, name: &str, host: &str) -> Result<String> {
        let scheme = if self.insecure { "http" } else { "https" };
        let mut u = Url::parse(&format!("{scheme}://{host}/.well-known/webfinger"))?;
        u.query_pairs_mut().append_pair("resource", &format!("acct:{name}@{host}"));
        let kinds = ["application/jrd+json", "application/json", "application/activity+json"];
        let Fetched::Doc(d) = self.get(u.as_str(), "application/jrd+json, application/json", &kinds, None).await? else {
            bail!("{host} doesn't know {name}");
        };
        d["links"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|l| l["rel"] == "self")
            // One name can be a person and a community: prefer the community if they say.
            .max_by_key(|l| l["properties"]["https://www.w3.org/ns/activitystreams#type"] == "Group")
            .and_then(|l| l["href"].as_str())
            .map(str::to_string)
            .with_context(|| format!("{host} gives no address for {name}"))
    }

    pub async fn post(&self, inbox: &str, body: &str, key: &Key, key_id: &str) -> Result<Posted> {
        let u = self.url(inbox)?;
        let (host, path) = target(&u);
        let mut req = self.http.post(u).header("content-type", "application/activity+json").body(body.to_string());
        for (n, v) in key.headers(key_id, "POST", &host, &path, Some(body.as_bytes()))? {
            req = req.header(n, v);
        }
        let r = match req.send().await {
            Ok(r) => r,
            Err(e) => return Ok(Posted::TryLater(e.to_string())),
        };
        let s = r.status();
        if s.is_success() {
            return Ok(Posted::Ok);
        }
        let said: String = String::from_utf8_lossy(&Self::body(r).await.unwrap_or_default()).chars().filter(|c| !c.is_control()).take(300).collect();
        let why = format!("{s} {said}");
        Ok(if s.is_client_error() && s != StatusCode::REQUEST_TIMEOUT && s != StatusCode::TOO_MANY_REQUESTS {
            Posted::Refused(why)
        } else {
            Posted::TryLater(why)
        })
    }
}

/// The host (with any unusual port) and path as signed.
fn target(u: &Url) -> (String, String) {
    let host = match u.port() {
        Some(p) => format!("{}:{p}", u.host_str().unwrap_or("")),
        None => u.host_str().unwrap_or("").to_string(),
    };
    let path = match u.query() {
        Some(q) => format!("{}?{q}", u.path()),
        None => u.path().to_string(),
    };
    (host, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_named_https_hosts() {
        let n = Net::new(false).unwrap();
        for bad in [
            "http://a.example/",
            "https://127.0.0.1/",
            "https://2130706433/",
            "https://0x7f.1/",
            "https://[::1]/",
            "https://localhost/",
            "https://u:p@a.example/",
            "file:///etc/passwd",
        ] {
            assert!(n.url(bad).is_err(), "{bad}");
        }
        assert!(n.url("https://a.example/x").is_ok());
        for bad in ["10.0.0.1", "192.168.1.1", "169.254.169.254", "100.64.0.1", "::1", "fd00::1", "::ffff:10.0.0.1", "2002:0a00:1::", "0.0.0.0"] {
            assert!(!public(bad.parse().unwrap()), "{bad}");
        }
        for good in ["1.1.1.1", "2606:4700::1111"] {
            assert!(public(good.parse().unwrap()), "{good}");
        }
    }
}
