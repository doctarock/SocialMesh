//! Communities, threads, and what a fediverse bridge publishes (SPEC.md §13).
//!
//! Every body here is a few header lines, a blank line, then free text. Only
//! the exact encoding is accepted, as for site manifests.

use crate::{Content, Object, MAX_BODY_LEN};
use mesh_crypto::Digest;

pub const KIND_COMMUNITY: &str = "community";
pub const KIND_HIDDEN: &str = "community.hidden";
pub const KIND_THREAD: &str = "thread";
pub const KIND_MIRROR: &str = "mirror";
pub const KIND_REMOVED: &str = "mirror.removed";
pub const KIND_PERMIT: &str = "bridge.permit";
pub const FORUM_BODY_TYPE: &str = "application/vnd.socialmesh.forum";

pub const MAX_NAME_CHARS: usize = 100;
pub const MAX_TITLE_CHARS: usize = 300;
/// The name a person asks to be shown under outside the mesh.
pub const MAX_PERSON_CHARS: usize = 30;
pub const MAX_URL_LEN: usize = 2048;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("invalid: {0}")]
pub struct ForumError(pub String);

type Result<T> = std::result::Result<T, ForumError>;

fn err<T>(msg: impl Into<String>) -> Result<T> {
    Err(ForumError(msg.into()))
}

/// Where a copied community comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Copied {
    /// Posting identity of the bridge: only its mirrors belong here.
    pub bridge: Digest,
    /// The community's own URL.
    pub origin: String,
    /// The bridge sends replies back.
    pub replies_out: bool,
}

/// A community. Signed by a key of its own, whose ID is its address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Community {
    pub version: u64,
    pub name: String,
    pub copied: Option<Copied>,
    pub about: String,
}

/// Threads the holder of a community's key suggests hiding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hidden {
    pub version: u64,
    /// Sorted.
    pub items: Vec<Digest>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thread {
    pub community: Digest,
    pub title: String,
    pub text: String,
}

/// A copy of a post or comment from elsewhere, vouched for by a bridge only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mirror {
    pub source: String,
    pub author: String,
    pub published: u64,
    pub updated: u64,
    pub community: Digest,
    /// Posts have one; comments don't.
    pub title: Option<String>,
    pub text: String,
}

/// The original at `source` is gone: earlier copies by the same bridge go too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Removed {
    pub source: String,
}

/// An author's request that one bridge publish the parent object elsewhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Permit {
    pub bridge: Digest,
    pub community: Digest,
    pub name: Option<String>,
    pub withdraw: bool,
}

/// One line of visible text, trimmed, `1..=max` characters.
pub fn valid_line(s: &str, max: usize) -> bool {
    (1..=max).contains(&s.chars().count()) && s.trim() == s && !s.chars().any(hostile)
}

/// Control characters, line separators, and the marks that reorder or hide text.
fn hostile(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

/// Any text as one valid line of at most `max` characters, or `None` if
/// nothing visible is left.
pub fn clean_line(s: &str, max: usize) -> Option<String> {
    let spaced: String = s.chars().map(|c| if c.is_whitespace() { ' ' } else { c }).filter(|c| !hostile(*c)).collect();
    let words = spaced.split(' ').filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
    let cut: String = words.chars().take(max).collect();
    let cut = cut.trim().to_string();
    (!cut.is_empty()).then_some(cut)
}

pub fn valid_url(u: &str) -> bool {
    let rest = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://"));
    u.len() <= MAX_URL_LEN
        && rest.is_some_and(|r| !r.is_empty() && !r.starts_with('/'))
        && u.bytes().all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'<' | b'>' | b'\\' | b'`'))
}

/// The host of a valid URL (no user info, no port).
pub fn url_host(u: &str) -> &str {
    let rest = u.split_once("://").map_or(u, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or("");
    if host.starts_with('[') {
        return host.split_inclusive(']').next().unwrap_or(host);
    }
    host.split(':').next().unwrap_or("")
}

/// `https://piefed.social/u/sam` as `@sam@piefed.social`.
pub fn handle(actor: &str) -> String {
    let path = actor.split(['?', '#']).next().unwrap_or(actor).trim_end_matches('/');
    let name = path.rsplit('/').next().unwrap_or("").trim_start_matches('@');
    format!("@{name}@{}", url_host(actor))
}

/// Header lines being read, then the text after the blank line.
struct Head<'a> {
    lines: std::iter::Peekable<std::str::Split<'a, char>>,
    text: &'a str,
}

impl<'a> Head<'a> {
    fn open(body: &'a str, magic: &str) -> Result<Self> {
        let Some((head, text)) = body.split_once("\n\n") else { return err("no blank line after the header") };
        let mut lines = head.split('\n').peekable();
        if lines.next() != Some(magic) {
            return err(format!("doesn't start with `{magic}`"));
        }
        Ok(Head { lines, text })
    }
    fn maybe(&mut self, name: &str) -> Option<&'a str> {
        let v = self.lines.peek()?.strip_prefix(name)?.strip_prefix(' ')?;
        self.lines.next();
        Some(v)
    }
    fn field(&mut self, name: &str) -> Result<&'a str> {
        self.maybe(name).ok_or_else(|| ForumError(format!("expected a `{name}` line")))
    }
    fn number(&mut self, name: &str) -> Result<u64> {
        match self.field(name)?.parse() {
            Ok(n) => Ok(n),
            Err(_) => err(format!("bad {name}")),
        }
    }
    fn id(&mut self, name: &str) -> Result<Digest> {
        Digest::from_hex(self.field(name)?).map_err(|_| ForumError(format!("bad {name}")))
    }
}

/// A body format: text form, checks, and reading it back.
pub trait Body: Sized {
    const KIND: &'static str;
    const MAGIC: &'static str;
    /// Whether the object replies to (or is about) another.
    const PARENT: Option<bool>;
    fn check(&self) -> Result<()>;
    fn encode(&self) -> String;
    #[doc(hidden)]
    fn read(head: &mut Lines<'_>) -> Result<Self>;

    fn parse(body: &str) -> Result<Self> {
        let mut h = Lines(Head::open(body, Self::MAGIC)?);
        let v = Self::read(&mut h)?;
        v.check()?;
        // Catches leftover lines, odd numbers, upper-case IDs: anything not canonical.
        if v.encode() != body {
            return err("not in canonical form");
        }
        Ok(v)
    }

    /// The body of `obj`, if it's a valid object of this kind.
    fn of(obj: &Object) -> Option<Self> {
        (obj.kind == Self::KIND
            && obj.body_type == FORUM_BODY_TYPE
            && Self::PARENT.map_or(true, |p| p == obj.parent.is_some())
            && (obj.attachments.is_empty() || obj.kind == KIND_THREAD)
            && (obj.author.is_some() || obj.kind == KIND_THREAD))
            .then(|| Self::parse(&obj.body).ok())?
    }

    fn content(&self) -> Result<Content> {
        self.check()?;
        let body = self.encode();
        if body.len() > MAX_BODY_LEN {
            return err(format!("{} bytes; the limit is {MAX_BODY_LEN}", body.len()));
        }
        let mut c = Content::post(body);
        c.kind = Self::KIND.into();
        c.body_type = FORUM_BODY_TYPE.into();
        Ok(c)
    }
}

#[doc(hidden)]
pub struct Lines<'a>(Head<'a>);

fn need(ok: bool, msg: &str) -> Result<()> {
    if ok { Ok(()) } else { err(msg) }
}

impl Body for Community {
    const KIND: &'static str = KIND_COMMUNITY;
    const MAGIC: &'static str = "socialmesh-community 1";
    const PARENT: Option<bool> = Some(false);

    fn check(&self) -> Result<()> {
        need(valid_line(&self.name, MAX_NAME_CHARS), "a community's name is 1–100 characters on one line")?;
        need(self.copied.as_ref().map_or(true, |c| valid_url(&c.origin)), "bad origin URL")
    }
    fn encode(&self) -> String {
        let mut s = format!("{}\nversion {}\nname {}\n", Self::MAGIC, self.version, self.name);
        if let Some(c) = &self.copied {
            s += &format!("bridge {}\norigin {}\n", c.bridge.to_hex(), c.origin);
            if c.replies_out {
                s += "replies out\n";
            }
        }
        s + "\n" + &self.about
    }
    fn read(h: &mut Lines<'_>) -> Result<Self> {
        let h = &mut h.0;
        let (version, name) = (h.number("version")?, h.field("name")?.to_string());
        let copied = match h.maybe("bridge") {
            None => None,
            Some(b) => Some(Copied {
                bridge: Digest::from_hex(b).map_err(|_| ForumError("bad bridge".into()))?,
                origin: h.field("origin")?.to_string(),
                replies_out: h.maybe("replies") == Some("out"),
            }),
        };
        Ok(Community { version, name, copied, about: h.text.to_string() })
    }
}

impl Body for Hidden {
    const KIND: &'static str = KIND_HIDDEN;
    const MAGIC: &'static str = "socialmesh-hidden 1";
    const PARENT: Option<bool> = Some(false);

    fn check(&self) -> Result<()> {
        need(self.items.windows(2).all(|w| w[0].to_hex() < w[1].to_hex()), "IDs out of order or repeated")
    }
    fn encode(&self) -> String {
        let mut s = format!("{}\nversion {}\n", Self::MAGIC, self.version);
        for i in &self.items {
            s += &format!("hide {}\n", i.to_hex());
        }
        s + "\n"
    }
    fn read(h: &mut Lines<'_>) -> Result<Self> {
        let h = &mut h.0;
        let version = h.number("version")?;
        let mut items = Vec::new();
        while let Some(i) = h.maybe("hide") {
            items.push(Digest::from_hex(i).map_err(|_| ForumError("bad ID".into()))?);
        }
        Ok(Hidden { version, items })
    }
}

impl Body for Thread {
    const KIND: &'static str = KIND_THREAD;
    const MAGIC: &'static str = "socialmesh-thread 1";
    const PARENT: Option<bool> = Some(false);

    fn check(&self) -> Result<()> {
        need(valid_line(&self.title, MAX_TITLE_CHARS), "a title is 1–300 characters on one line")
    }
    fn encode(&self) -> String {
        format!("{}\ncommunity {}\ntitle {}\n\n{}", Self::MAGIC, self.community.to_hex(), self.title, self.text)
    }
    fn read(h: &mut Lines<'_>) -> Result<Self> {
        let h = &mut h.0;
        Ok(Thread { community: h.id("community")?, title: h.field("title")?.to_string(), text: h.text.to_string() })
    }
}

impl Body for Mirror {
    const KIND: &'static str = KIND_MIRROR;
    const MAGIC: &'static str = "socialmesh-mirror 1";
    const PARENT: Option<bool> = None;

    fn check(&self) -> Result<()> {
        need(valid_url(&self.source), "bad source URL")?;
        need(valid_url(&self.author), "bad author URL")?;
        need(self.title.as_ref().map_or(true, |t| valid_line(t, MAX_TITLE_CHARS)), "bad title")
    }
    fn encode(&self) -> String {
        let mut s = format!(
            "{}\nsource {}\nauthor {}\npublished {}\nupdated {}\ncommunity {}\n",
            Self::MAGIC,
            self.source,
            self.author,
            self.published,
            self.updated,
            self.community.to_hex()
        );
        if let Some(t) = &self.title {
            s += &format!("title {t}\n");
        }
        s + "\n" + &self.text
    }
    fn read(h: &mut Lines<'_>) -> Result<Self> {
        let h = &mut h.0;
        Ok(Mirror {
            source: h.field("source")?.to_string(),
            author: h.field("author")?.to_string(),
            published: h.number("published")?,
            updated: h.number("updated")?,
            community: h.id("community")?,
            title: h.maybe("title").map(str::to_string),
            text: h.text.to_string(),
        })
    }
}

impl Mirror {
    /// Cut the text so the whole body fits, saying so.
    pub fn fit(&mut self) {
        const CUT: &str = "\n\n[cut: the original is longer]";
        let over = self.encode().len().saturating_sub(MAX_BODY_LEN);
        if over > 0 {
            let mut end = self.text.len().saturating_sub(over + CUT.len());
            while !self.text.is_char_boundary(end) {
                end -= 1;
            }
            self.text.truncate(end);
            self.text.push_str(CUT);
        }
    }
}

impl Body for Removed {
    const KIND: &'static str = KIND_REMOVED;
    const MAGIC: &'static str = "socialmesh-removed 1";
    const PARENT: Option<bool> = Some(false);

    fn check(&self) -> Result<()> {
        need(valid_url(&self.source), "bad source URL")
    }
    fn encode(&self) -> String {
        format!("{}\nsource {}\n\n", Self::MAGIC, self.source)
    }
    fn read(h: &mut Lines<'_>) -> Result<Self> {
        Ok(Removed { source: h.0.field("source")?.to_string() })
    }
}

impl Body for Permit {
    const KIND: &'static str = KIND_PERMIT;
    const MAGIC: &'static str = "socialmesh-permit 1";
    const PARENT: Option<bool> = Some(true);

    fn check(&self) -> Result<()> {
        need(self.name.as_ref().map_or(true, |n| valid_line(n, MAX_PERSON_CHARS)), "a name is 1–30 characters on one line")
    }
    fn encode(&self) -> String {
        let mut s = format!("{}\nbridge {}\ncommunity {}\n", Self::MAGIC, self.bridge.to_hex(), self.community.to_hex());
        if let Some(n) = &self.name {
            s += &format!("name {n}\n");
        }
        if self.withdraw {
            s += "withdraw yes\n";
        }
        s + "\n"
    }
    fn read(h: &mut Lines<'_>) -> Result<Self> {
        let h = &mut h.0;
        Ok(Permit {
            bridge: h.id("bridge")?,
            community: h.id("community")?,
            name: h.maybe("name").map(str::to_string),
            withdraw: h.maybe("withdraw") == Some("yes"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{create, Author};
    use mesh_crypto::Keypair;

    fn d(s: &str) -> Digest {
        Digest::of(s.as_bytes())
    }

    fn mirror() -> Mirror {
        Mirror {
            source: "https://piefed.social/post/1".into(),
            author: "https://piefed.social/u/sam".into(),
            published: 5,
            updated: 7,
            community: d("c"),
            title: Some("Hello".into()),
            text: "One\n\ntwo\n".into(),
        }
    }

    #[test]
    fn everything_reads_back() {
        let c = Community {
            version: 2,
            name: "Water plan".into(),
            copied: Some(Copied { bridge: d("b"), origin: "https://piefed.social/c/water".into(), replies_out: true }),
            about: "Rules:\n\nBe kind.".into(),
        };
        assert_eq!(Community::parse(&c.encode()).unwrap(), c);
        let plain = Community { copied: None, about: String::new(), ..c };
        assert_eq!(plain.encode(), "socialmesh-community 1\nversion 2\nname Water plan\n\n");
        assert_eq!(Community::parse(&plain.encode()).unwrap(), plain);
        let t = Thread { community: d("c"), title: "Vote".into(), text: "a\n\nb".into() };
        assert_eq!(Thread::parse(&t.encode()).unwrap(), t);
        for m in [mirror(), Mirror { title: None, text: String::new(), ..mirror() }] {
            assert_eq!(Mirror::parse(&m.encode()).unwrap(), m);
        }
        for (name, withdraw) in [(None, false), (Some("Sam".to_string()), true)] {
            let p = Permit { bridge: d("b"), community: d("c"), name, withdraw };
            assert_eq!(Permit::parse(&p.encode()).unwrap(), p);
        }
        let mut items = vec![d("1"), d("2"), d("3")];
        items.sort_by_key(|i| i.to_hex());
        let h = Hidden { version: 1, items };
        assert_eq!(Hidden::parse(&h.encode()).unwrap(), h);
        let r = Removed { source: mirror().source };
        assert_eq!(Removed::parse(&r.encode()).unwrap(), r);
    }

    #[test]
    fn a_title_cannot_forge_header_lines() {
        let t = Thread { community: d("c"), title: "x\ncommunity y".into(), text: String::new() };
        assert!(t.content().is_err());
        assert!(Mirror { title: Some("a\u{202e}b".into()), ..mirror() }.content().is_err(), "reordering marks");
        assert!(Mirror { source: "javascript:alert(1)".into(), ..mirror() }.content().is_err());
        assert!(Mirror { author: "https://a b".into(), ..mirror() }.content().is_err());
    }

    #[test]
    fn only_the_exact_form_is_accepted() {
        let ok = mirror().encode();
        for bad in [
            ok.replace("published 5", "published 05"),
            ok.replace("title Hello", "title Hello\nextra line"),
            ok.replace("mirror 1", "mirror 2"),
            ok.replace("title Hello", "title  Hello"),
            ok.replacen("\n\n", "\n", 1).replace("\n\n", "\n"),
        ] {
            assert!(Mirror::parse(&bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn objects_must_have_the_right_shape() {
        let k = Keypair::generate();
        let good = create(mirror().content().unwrap(), Author::Signed(&k)).unwrap();
        assert_eq!(Mirror::of(good.object()), Some(mirror()));
        let unsigned = create(mirror().content().unwrap(), Author::Ownerless).unwrap();
        assert!(Mirror::of(unsigned.object()).is_none(), "a copy nobody vouches for");
        let r = Removed { source: mirror().source }.content().unwrap().reply_to(d("x"));
        assert!(Removed::of(create(r, Author::Signed(&k)).unwrap().object()).is_none());
        let t = Thread { community: d("c"), title: "t".into(), text: "x".into() }.content().unwrap();
        assert!(Thread::of(create(t, Author::Ownerless).unwrap().object()).is_some(), "threads may be anonymous");
    }

    #[test]
    fn long_text_is_cut_to_fit() {
        let mut m = Mirror { text: "é".repeat(60_000), ..mirror() };
        m.fit();
        assert!(m.content().is_ok());
        assert!(m.text.ends_with("the original is longer]"));
    }

    #[test]
    fn hosts_and_handles() {
        assert_eq!(url_host("https://a.example:8443/x?y"), "a.example");
        assert_eq!(url_host("https://evil@good.example/"), "good.example");
        assert_eq!(handle("https://piefed.social/u/sam"), "@sam@piefed.social");
        assert_eq!(handle("https://mastodon.example/@kim/"), "@kim@mastodon.example");
        assert_eq!(clean_line("  a\n\tb\u{202e}c ", 10).unwrap(), "a bc");
        assert_eq!(clean_line("\u{200b} \n", 10), None);
    }
}
