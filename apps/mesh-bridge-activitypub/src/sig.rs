//! HTTP signatures as the fediverse uses them (draft-cavage, RSA-SHA256).

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use ring::signature::{self, RsaKeyPair, UnparsedPublicKey};
use rsa::pkcs1::EncodeRsaPublicKey;
use rsa::pkcs8::{DecodePublicKey, EncodePrivateKey, EncodePublicKey, LineEnding};
use std::collections::HashMap;
use std::time::{Duration, SystemTime};

/// How far a request's date may be from ours.
const MAX_SKEW: Duration = Duration::from_secs(3600);

/// An actor's signing key.
pub struct Key {
    pair: RsaKeyPair,
}

impl Key {
    /// A new key, as PKCS#8 DER to store. Slow (up to a second or so).
    pub fn generate() -> Result<Vec<u8>> {
        let k = rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048)?;
        Ok(k.to_pkcs8_der()?.as_bytes().to_vec())
    }

    pub fn load(der: &[u8]) -> Result<Key> {
        Ok(Key { pair: RsaKeyPair::from_pkcs8(der).map_err(|e| anyhow::anyhow!("bad signing key: {e}"))? })
    }

    pub fn public_pem(der: &[u8]) -> Result<String> {
        use rsa::pkcs8::DecodePrivateKey;
        let k = rsa::RsaPrivateKey::from_pkcs8_der(der)?;
        Ok(k.to_public_key().to_public_key_pem(LineEnding::LF)?)
    }

    fn sign(&self, text: &str) -> Result<String> {
        let mut out = vec![0; self.pair.public().modulus_len()];
        self.pair
            .sign(&signature::RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), text.as_bytes(), &mut out)
            .map_err(|_| anyhow::anyhow!("signing failed"))?;
        Ok(B64.encode(out))
    }

    /// Headers for a request: `Date`, `Digest` (with a body) and `Signature`.
    pub fn headers(&self, key_id: &str, method: &str, host: &str, path: &str, body: Option<&[u8]>) -> Result<Vec<(&'static str, String)>> {
        let date = httpdate::fmt_http_date(SystemTime::now());
        let mut names = vec!["(request-target)", "host", "date"];
        let mut text = format!("(request-target): {} {path}\nhost: {host}\ndate: {date}", method.to_ascii_lowercase());
        let mut out = vec![("date", date)];
        if let Some(b) = body {
            let d = digest(b);
            text += &format!("\ndigest: {d}");
            names.push("digest");
            out.push(("digest", d));
        }
        let sig = self.sign(&text)?;
        out.push((
            "signature",
            format!("keyId=\"{key_id}\",algorithm=\"rsa-sha256\",headers=\"{}\",signature=\"{sig}\"", names.join(" ")),
        ));
        Ok(out)
    }
}

pub fn digest(body: &[u8]) -> String {
    format!("SHA-256={}", B64.encode(ring::digest::digest(&ring::digest::SHA256, body)))
}

/// A signed POST, checked except for the signature itself (that needs the
/// sender's key: [`Signed::verify`]).
#[derive(Debug)]
pub struct Signed {
    pub key_id: String,
    text: String,
    signature: Vec<u8>,
}

/// Read a POST's signature. It must cover the target, host, date and digest;
/// the date must be recent and the digest must match `body`. `host` is our
/// own domain, whatever a proxy in front of us did to the header.
pub fn read(headers: &HashMap<String, String>, host: &str, path: &str, body: &[u8], now: SystemTime) -> Result<Signed> {
    let h = headers.get("signature").context("not signed")?;
    let mut f = HashMap::new();
    for part in h.split(',') {
        let (k, v) = part.trim().split_once('=').context("bad signature header")?;
        let v = v.trim();
        f.insert(k.trim(), v.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(v));
    }
    if !matches!(f.get("algorithm").copied(), None | Some("rsa-sha256" | "hs2019")) {
        bail!("unsupported signature algorithm");
    }
    let names: Vec<String> = f.get("headers").context("no headers list")?.split(' ').map(str::to_ascii_lowercase).collect();
    for need in ["(request-target)", "host", "date", "digest"] {
        if !names.iter().any(|n| n == need) {
            bail!("the signature doesn't cover {need}");
        }
    }
    let date = httpdate::parse_http_date(headers.get("date").context("no date")?)?;
    let skew = now.duration_since(date).or_else(|_| date.duration_since(now)).unwrap_or(Duration::MAX);
    if skew > MAX_SKEW {
        bail!("the request's date is too far off");
    }
    let ours = digest(body);
    let theirs = headers.get("digest").context("no digest")?;
    if !theirs.split(',').any(|d| d.trim().split_once('=').is_some_and(|(a, v)| a.eq_ignore_ascii_case("sha-256") && ours[8..] == *v)) {
        bail!("the body doesn't match its digest");
    }
    let mut lines = Vec::new();
    for n in &names {
        lines.push(match n.as_str() {
            "(request-target)" => format!("(request-target): post {path}"),
            "host" => format!("host: {host}"),
            n if n.starts_with('(') => bail!("unsupported signature field {n}"),
            n => format!("{n}: {}", headers.get(n).with_context(|| format!("signed header {n} is missing"))?),
        });
    }
    Ok(Signed {
        key_id: f.get("keyId").context("no keyId")?.to_string(),
        text: lines.join("\n"),
        signature: B64.decode(f.get("signature").context("no signature")?)?,
    })
}

impl Signed {
    pub fn verify(&self, public_pem: &str) -> Result<()> {
        let key = rsa::RsaPublicKey::from_public_key_pem(public_pem.trim())?;
        let der = key.to_pkcs1_der()?;
        UnparsedPublicKey::new(&signature::RSA_PKCS1_2048_8192_SHA256, der.as_bytes())
            .verify(self.text.as_bytes(), &self.signature)
            .map_err(|_| anyhow::anyhow!("the signature doesn't match"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_and_checks() {
        let der = Key::generate().unwrap();
        let key = Key::load(&der).unwrap();
        let pem = Key::public_pem(&der).unwrap();
        let body = b"{}";
        let signed = |body: &[u8]| -> HashMap<String, String> {
            key.headers("https://a.example/u/x#main-key", "POST", "b.example", "/inbox", Some(body))
                .unwrap()
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect()
        };
        let now = SystemTime::now();
        let h = signed(body);
        let s = read(&h, "b.example", "/inbox", body, now).unwrap();
        assert_eq!(s.key_id, "https://a.example/u/x#main-key");
        s.verify(&pem).unwrap();
        let other = Key::public_pem(&Key::generate().unwrap()).unwrap();
        assert!(s.verify(&other).is_err(), "someone else's key");
        assert!(read(&h, "b.example", "/inbox", b"{ }", now).is_err(), "changed body");
        assert!(read(&h, "b.example", "/inbox", body, now + Duration::from_secs(7200)).is_err(), "replayed later");
        assert!(read(&h, "c.example", "/inbox", body, now).unwrap().verify(&pem).is_err(), "meant for another server");
        assert!(read(&h, "b.example", "/other", body, now).unwrap().verify(&pem).is_err(), "another path");
        let mut weak = h.clone();
        let sig = weak["signature"].replace(" digest", "");
        weak.insert("signature".into(), sig);
        assert!(read(&weak, "b.example", "/inbox", body, now).is_err(), "body not covered");
    }
}
