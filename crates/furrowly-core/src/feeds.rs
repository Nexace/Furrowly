//! Parsers for feeds, sitemaps and OPML. All inputs are untrusted.

use quick_xml::{Reader, events::Event};
use std::io::Read;
use url::Url;

pub const MAX_FEED_ENTRIES: usize = 1_000;
pub const MAX_SITEMAP_DECOMPRESSED: usize = 50 * 1024 * 1024;
pub const MAX_SITEMAP_URLS: usize = 50_000;
const MAX_OPML_ATTRIBUTES: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum FeedError {
    #[error("parse error: {0}")]
    Parse(String),
    #[error("input too large")]
    TooLarge,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FeedEntry {
    pub url: Url,
    pub title: String,
    pub published: Option<i64>,
    pub updated: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SitemapUrl {
    pub url: Url,
    pub lastmod: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Sitemap {
    UrlSet(Vec<SitemapUrl>),
    Index(Vec<Url>),
}

pub fn parse_feed(bytes: &[u8], base: &Url) -> Result<Vec<FeedEntry>, FeedError> {
    let feed = feed_rs::parser::Builder::new()
        .base_uri(Some(base.as_str()))
        .build()
        .parse(bytes)
        .map_err(|e| FeedError::Parse(e.to_string()))?;
    Ok(feed
        .entries
        .into_iter()
        .filter_map(|e| {
            let url = e.links.iter().find_map(|l| http_url(&l.href, Some(base)))?;
            Some(FeedEntry {
                url,
                title: e.title.map(|t| t.content).unwrap_or_default(),
                published: e.published.map(|d| d.timestamp().as_second()),
                updated: e.updated.map(|d| d.timestamp().as_second()),
            })
        })
        .take(MAX_FEED_ENTRIES)
        .collect())
}

/// Streams the sitemap with quick-xml (no DOM). Gzip input is decompressed under a hard cap.
pub fn parse_sitemap(bytes: &[u8]) -> Result<Sitemap, FeedError> {
    let plain;
    let xml = if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        // Read one byte past the cap so an over-cap stream is detected without inflating the rest.
        flate2::read::GzDecoder::new(bytes)
            .take(MAX_SITEMAP_DECOMPRESSED as u64 + 1)
            .read_to_end(&mut out)
            .map_err(|e| FeedError::Parse(e.to_string()))?;
        if out.len() > MAX_SITEMAP_DECOMPRESSED {
            return Err(FeedError::TooLarge);
        }
        plain = out;
        &plain[..]
    } else {
        bytes
    };

    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let (mut is_index, mut seen_root) = (false, false);
    let (mut urls, mut children) = (Vec::new(), Vec::new());
    let (mut field, mut text) = (Field::None, String::new());
    let (mut loc, mut lastmod): (Option<Url>, Option<i64>) = (None, None);
    // `loc`/`lastmod` count only as direct children of `url`/`sitemap`: `image:loc` and
    // `video:thumbnail_loc`-style extension elements nest deeper and must not override them.
    let (mut depth, mut entry_depth) = (0usize, usize::MAX);
    loop {
        match reader
            .read_event_into(&mut buf)
            .map_err(|e| FeedError::Parse(e.to_string()))?
        {
            Event::Start(e) => {
                depth += 1;
                match e.local_name().as_ref() {
                    "urlset" => seen_root = true,
                    "sitemapindex" => (seen_root, is_index) = (true, true),
                    "url" | "sitemap" => entry_depth = depth,
                    "loc" if depth == entry_depth.saturating_add(1) => {
                        (field, text) = (Field::Loc, String::new());
                    }
                    "lastmod" if depth == entry_depth.saturating_add(1) => {
                        (field, text) = (Field::Lastmod, String::new());
                    }
                    _ => {}
                }
            }
            Event::Text(t) if field != Field::None => text.push_str(&t.xml10_content()),
            Event::CData(t) if field != Field::None => text.push_str(&t.xml10_content()),
            // Only char refs and the five predefined entities; DTD-declared entities are ignored.
            Event::GeneralRef(r) if field != Field::None => {
                if let Ok(Some(c)) = r.resolve_char_ref() {
                    text.push(c);
                } else if let Some(s) =
                    quick_xml::escape::resolve_predefined_entity(&r.xml10_content())
                {
                    text.push_str(s);
                }
            }
            Event::End(e) => {
                depth = depth.saturating_sub(1);
                match e.local_name().as_ref() {
                    "loc" if field == Field::Loc => {
                        loc = http_url(text.trim(), None);
                        field = Field::None;
                    }
                    "lastmod" if field == Field::Lastmod => {
                        lastmod = parse_timestamp(text.trim());
                        field = Field::None;
                    }
                    "url" | "sitemap" => {
                        entry_depth = usize::MAX;
                        let (l, m) = (loc.take(), lastmod.take());
                        if let Some(url) = l {
                            if is_index {
                                children.push(url);
                            } else {
                                urls.push(SitemapUrl { url, lastmod: m });
                            }
                        }
                        if urls.len() >= MAX_SITEMAP_URLS || children.len() >= MAX_SITEMAP_URLS {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    if !seen_root {
        return Err(FeedError::Parse("not a sitemap".into()));
    }
    Ok(if is_index {
        Sitemap::Index(children)
    } else {
        Sitemap::UrlSet(urls)
    })
}

pub fn parse_opml(bytes: &[u8]) -> Result<Vec<Url>, FeedError> {
    let mut reader = Reader::from_reader(bytes);
    let mut buf = Vec::new();
    let (mut seen_root, mut out) = (false, Vec::new());
    loop {
        match reader
            .read_event_into(&mut buf)
            .map_err(|e| FeedError::Parse(e.to_string()))?
        {
            Event::Start(e) | Event::Empty(e) => match e.local_name().as_ref() {
                "opml" => seen_root = true,
                "outline" => {
                    for a in e.attributes().flatten().take(MAX_OPML_ATTRIBUTES) {
                        if a.key.as_ref() == "xmlUrl"
                            && let Some(u) = a
                                .normalized_value_with(
                                    quick_xml::XmlVersion::Implicit1_0,
                                    1,
                                    quick_xml::escape::resolve_predefined_entity,
                                )
                                .ok()
                                .and_then(|v| http_url(v.trim(), None))
                        {
                            out.push(u);
                        }
                    }
                }
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    if !seen_root {
        return Err(FeedError::Parse("not OPML".into()));
    }
    Ok(out)
}

#[derive(PartialEq, Clone, Copy)]
enum Field {
    None,
    Loc,
    Lastmod,
}

fn http_url(s: &str, base: Option<&Url>) -> Option<Url> {
    let u = match base {
        Some(b) => b.join(s),
        None => Url::parse(s),
    }
    .ok()?;
    matches!(u.scheme(), "http" | "https").then_some(u)
}

/// `YYYY-MM-DD` or RFC 3339 (`...THH:MM:SS[.f](Z|+HH:MM)`) to unix seconds.
pub(crate) fn parse_timestamp(s: &str) -> Option<i64> {
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    if s.as_bytes().get(4) != Some(&b'-') || s.as_bytes().get(7) != Some(&b'-') {
        return None;
    }
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // days-from-civil (Howard Hinnant)
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let mut secs = (era * 146_097 + doe - 719_468) * 86_400;
    if s.len() > 10 {
        if !matches!(s.as_bytes().get(10), Some(b'T' | b't')) {
            return None;
        }
        secs += num(11..13)? * 3600 + num(14..16)? * 60 + num(17..19)?;
        let tz = s.get(19..)?;
        let tz = tz.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
        if let Some(sign) = tz.chars().next().filter(|c| matches!(c, '+' | '-')) {
            let off =
                tz.get(1..3)?.parse::<i64>().ok()? * 3600 + tz.get(4..6)?.parse::<i64>().ok()? * 60;
            secs -= if sign == '+' { off } else { -off };
        }
    }
    Some(secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn fx(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/tests/fixtures/feeds/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }
    fn base() -> Url {
        Url::parse("https://example.com/feed").unwrap()
    }
    fn gz(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn parses_rss_atom_and_json_feed() {
        for f in ["rss2.xml", "atom.xml", "feed.json"] {
            let e = parse_feed(&fx(f), &base()).unwrap();
            assert!(e.len() >= 2, "{f}");
            assert!(
                e.iter()
                    .all(|x| x.url.scheme() == "https" && !x.title.is_empty()),
                "{f}"
            );
            assert!(e[0].published.is_some() || e[0].updated.is_some(), "{f}");
        }
    }

    #[test]
    fn relative_entry_links_resolved() {
        let xml = br#"<rss version="2.0"><channel><title>t</title>
        <item><title>x</title><link>/p/1</link></item>
        <item><title>y</title><link>javascript:alert(1)</link></item></channel></rss>"#;
        let e = parse_feed(xml, &base()).unwrap();
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].url.as_str(), "https://example.com/p/1");
    }

    #[test]
    fn feed_entries_capped() {
        let mut x = String::from(r#"<rss version="2.0"><channel><title>t</title>"#);
        for i in 0..1_200 {
            x.push_str(&format!(
                "<item><title>t</title><link>https://e.com/{i}</link></item>"
            ));
        }
        x.push_str("</channel></rss>");
        assert_eq!(
            parse_feed(x.as_bytes(), &base()).unwrap().len(),
            MAX_FEED_ENTRIES
        );
    }

    #[test]
    fn sitemap_urlset_with_lastmod() {
        let Sitemap::UrlSet(u) = parse_sitemap(&fx("sitemap.xml")).unwrap() else {
            panic!("not urlset")
        };
        assert_eq!(u.len(), 3, "ftp dropped");
        assert_eq!(u[0].lastmod, Some(1740787200));
        assert_eq!(u[1].lastmod, Some(1740787200));
        assert_eq!(u[1].url.as_str(), "https://example.com/b?x=1&y=2");
        assert_eq!(u[2].lastmod, None);
    }

    #[test]
    fn sitemap_index() {
        let Sitemap::Index(u) = parse_sitemap(&fx("sitemap-index.xml")).unwrap() else {
            panic!("not index")
        };
        assert_eq!(u.len(), 2);
    }

    #[test]
    fn gzip_sitemap() {
        let plain = parse_sitemap(&fx("sitemap.xml")).unwrap();
        assert_eq!(parse_sitemap(&gz(&fx("sitemap.xml"))).unwrap(), plain);
    }

    #[test]
    fn gzip_bomb_is_capped() {
        let bomb = gz(&vec![0u8; 60 * 1024 * 1024]);
        let t = std::time::Instant::now();
        assert!(matches!(parse_sitemap(&bomb), Err(FeedError::TooLarge)));
        assert!(t.elapsed().as_secs() < 5);
    }

    #[test]
    fn url_count_capped() {
        let mut x = String::from("<urlset>");
        for i in 0..60_000 {
            x.push_str(&format!("<url><loc>https://e.com/{i}</loc></url>"));
        }
        x.push_str("</urlset>");
        let Sitemap::UrlSet(u) = parse_sitemap(x.as_bytes()).unwrap() else {
            panic!()
        };
        assert_eq!(u.len(), MAX_SITEMAP_URLS);
    }

    #[test]
    fn image_loc_does_not_override_page_loc() {
        let xml = br#"<urlset xmlns:image="http://www.google.com/schemas/sitemap-image/1.1"><url><loc>https://a.com/page</loc><image:image><image:loc>https://a.com/pic.jpg</image:loc></image:image><lastmod>2025-03-01</lastmod></url></urlset>"#;
        let Sitemap::UrlSet(urls) = parse_sitemap(xml).unwrap() else {
            panic!("expected urlset");
        };
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].url.as_str(), "https://a.com/page");
        assert_eq!(urls[0].lastmod, Some(1_740_787_200));
    }

    #[test]
    fn opml_nested_outlines() {
        assert_eq!(parse_opml(&fx("subs.opml")).unwrap().len(), 3);
    }

    #[test]
    fn opml_outline_attributes_are_capped() {
        let outline = |n: usize, url: &str| {
            let mut x = String::from("<opml><body><outline");
            for i in 0..n {
                x.push_str(&format!(" extra{i}=\"x\""));
            }
            x.push_str(&format!(" xmlUrl=\"{url}\"/></body></opml>"));
            x
        };
        let early = outline(40, "https://early.example/feed");
        assert_eq!(parse_opml(early.as_bytes()).unwrap().len(), 1);
        let late = outline(200, "https://late.example/feed");
        assert!(parse_opml(late.as_bytes()).unwrap().is_empty());
    }

    #[test]
    fn doctype_entities_not_expanded() {
        let mut x =
            String::from("<?xml version=\"1.0\"?><!DOCTYPE urlset [<!ENTITY a \"aaaaaaaaaa\">");
        for i in 1..10u8 {
            let prev = (b'a' + i - 1) as char;
            x.push_str(&format!(
                "<!ENTITY {} \"{}\">",
                (b'a' + i) as char,
                format!("&{prev};").repeat(10)
            ));
        }
        x.push_str("]><urlset><url><loc>https://e.com/&j;</loc></url><url><loc>https://e.com/ok</loc></url></urlset>");
        let t = std::time::Instant::now();
        let r = parse_sitemap(x.as_bytes());
        assert!(t.elapsed().as_secs() < 2);
        let Ok(Sitemap::UrlSet(u)) = r else {
            panic!("expected urlset")
        };
        assert!(u.iter().all(|s| s.url.as_str().len() < 100));
        assert!(u.iter().any(|s| s.url.as_str() == "https://e.com/ok"));
    }

    #[test]
    fn garbage_is_parse_error() {
        assert!(matches!(
            parse_feed(b"\x00\x01nope", &base()),
            Err(FeedError::Parse(_))
        ));
        assert!(matches!(
            parse_sitemap(b"not xml at all"),
            Err(FeedError::Parse(_))
        ));
        assert!(matches!(parse_opml(b"not xml"), Err(FeedError::Parse(_))));
    }
}
