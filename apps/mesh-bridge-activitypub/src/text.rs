//! Turning their HTML into plain text, and our posts into safe HTML.

use pulldown_cmark::{html, CowStr, Event, Options, Parser, Tag, TagEnd};

pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

fn entity(e: &str) -> Option<char> {
    Some(match e {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "hellip" => '…',
        "mdash" => '—',
        "ndash" => '–',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        _ => {
            let n = e.strip_prefix('#')?;
            let code = match n.strip_prefix(['x', 'X']) {
                Some(h) => u32::from_str_radix(h, 16).ok()?,
                None => n.parse().ok()?,
            };
            char::from_u32(code).filter(|c| !c.is_control() || *c == '\n')?
        }
    })
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest.bytes().take(12).position(|b| b == b';');
        match end.and_then(|e| entity(&rest[1..e]).map(|c| (e, c))) {
            Some((e, c)) => {
                out.push(c);
                rest = &rest[e + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out + rest
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let at = lower.find(&format!(" {name}="))? + name.len() + 2;
    let v = &tag[at..];
    let q = v.chars().next()?;
    let v = if q == '"' || q == '\'' { v[1..].split(q).next()? } else { v.split_whitespace().next()? };
    Some(unescape(v))
}

/// HTML as plain text: tags dropped, paragraphs and line breaks kept, links
/// written out after their text, scripts and styles left out.
pub fn html_to_text(html: &str) -> String {
    let mut out = String::new();
    let mut link: Option<(String, usize)> = None;
    let mut skip: Option<&str> = None;
    let mut rest = html;
    let newlines = |out: &mut String, n: usize| {
        let have = out.len() - out.trim_end_matches('\n').len();
        if !out.is_empty() {
            out.extend(std::iter::repeat('\n').take(n.saturating_sub(have)));
        }
    };
    while !rest.is_empty() {
        let Some(i) = rest.find('<') else {
            if skip.is_none() {
                out.push_str(&unescape(rest));
            }
            break;
        };
        if skip.is_none() {
            // Line breaks in the source are only spaces.
            out.push_str(&unescape(&rest[..i].replace(['\n', '\r'], " ")));
        }
        let Some(end) = rest[i..].find('>') else { break };
        let tag = &rest[i + 1..i + end];
        rest = &rest[i + end + 1..];
        let closing = tag.starts_with('/');
        let name: String =
            tag.trim_start_matches('/').chars().take_while(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_lowercase();
        if let Some(s) = skip {
            if closing && name == s {
                skip = None;
            }
            continue;
        }
        match (name.as_str(), closing) {
            ("script", false) => skip = Some("script"),
            ("style", false) => skip = Some("style"),
            ("br", _) => out.push('\n'),
            ("li", false) => {
                newlines(&mut out, 1);
                out.push_str("- ");
            }
            ("p" | "div" | "blockquote" | "pre" | "ul" | "ol" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "hr", _) => {
                newlines(&mut out, 2)
            }
            ("a", false) => link = attribute(tag, "href").map(|h| (h, out.len())),
            ("a", true) => {
                if let Some((href, from)) = link.take() {
                    let shown = out.get(from..).unwrap_or("").trim().to_string();
                    // Mentions and tags read fine without their address.
                    let plain = shown.starts_with(['@', '#', '!']) || href.contains(&shown) && shown.len() > 8;
                    if href.starts_with("http") && !plain {
                        out.push_str(&format!(" <{href}>"));
                    } else if href.starts_with("http") && !shown.starts_with(['@', '#', '!']) && shown != href {
                        out.truncate(from);
                        out.push_str(&href);
                    }
                }
            }
            _ => {}
        }
    }
    let mut lines: Vec<&str> = out.lines().map(str::trim_end).collect();
    lines.dedup_by(|a, b| a.is_empty() && b.is_empty());
    lines.join("\n").trim().to_string()
}

fn web(url: &str) -> bool {
    let u = url.trim().to_ascii_lowercase();
    u.starts_with("https://") || u.starts_with("http://") || u.starts_with("mailto:")
}

/// Markdown as HTML with nothing live in it: raw HTML shows as text, links
/// go to the web only, and images become links (nothing loads by itself).
pub fn markdown_to_html(md: &str) -> String {
    let mut dead_link = false;
    let events = Parser::new_ext(md, Options::ENABLE_STRIKETHROUGH).map(|e| match e {
        Event::Html(t) | Event::InlineHtml(t) => Event::Text(t),
        Event::Start(Tag::Image { dest_url, title, id, .. } | Tag::Link { dest_url, title, id, .. }) => {
            dead_link = !web(&dest_url);
            if dead_link {
                return Event::Text(CowStr::Borrowed(""));
            }
            Event::Start(Tag::Link { link_type: pulldown_cmark::LinkType::Inline, dest_url, title, id })
        }
        Event::End(TagEnd::Image | TagEnd::Link) => {
            if std::mem::take(&mut dead_link) {
                Event::Text(CowStr::Borrowed(""))
            } else {
                Event::End(TagEnd::Link)
            }
        }
        e => e,
    });
    let mut out = String::new();
    html::push_html(&mut out, events);
    out
}

pub fn plain_to_html(text: &str) -> String {
    text.split("\n\n")
        .filter(|p| !p.trim().is_empty())
        .map(|p| format!("<p>{}</p>\n", escape(p.trim()).replace('\n', "<br>")))
        .collect()
}

/// At most `max` characters, saying so if cut.
pub fn cut(s: &str, max: usize) -> String {
    const NOTE: &str = "\n\n[cut: the rest is on SocialMesh]";
    if s.chars().count() <= max {
        return s.to_string();
    }
    s.chars().take(max - NOTE.chars().count()).collect::<String>() + NOTE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_becomes_readable_text() {
        let t = html_to_text(
            "<p>Hi <a href=\"https://a.example/@sam\">@sam</a> &amp; all</p>\n<p>one<br/>two</p><ul><li>x</li><li>y</li></ul>\
             <script>alert('<p>no</p>')</script><p>see <a href='https://b.example/x?a=1&amp;b=2'>this page</a></p>",
        );
        assert_eq!(t, "Hi @sam & all\n\none\ntwo\n\n- x\n- y\n\nsee this page <https://b.example/x?a=1&b=2>");
        assert_eq!(html_to_text("a < b"), "a");
        assert_eq!(html_to_text("&bogus; &#x41;&#0; &"), "&bogus; A&#0; &");
        assert_eq!(html_to_text("<p>é&hellip;<p"), "é…");
    }

    #[test]
    fn our_html_has_nothing_live_in_it() {
        let h = markdown_to_html("<img src=x onerror=alert(1)> **b** [x](javascript:alert(1)) ![pic](https://a.example/p.png)");
        assert!(!h.contains("<img") && !h.contains("javascript"), "{h}");
        assert!(h.contains("<strong>b</strong>") && h.contains("<a href=\"https://a.example/p.png\">pic</a>"), "{h}");
        assert_eq!(plain_to_html("a <b>\nc\n\nd"), "<p>a &lt;b&gt;<br>c</p>\n<p>d</p>\n");
        assert_eq!(cut("abc", 3), "abc");
        assert_eq!(cut(&"é".repeat(200), 100).chars().count(), 100);
    }
}
