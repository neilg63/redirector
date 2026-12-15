//! Site path feeds: fetching, parsing, caching and indexing.
//!
//! A feed is a JSON array of objects, one per page. Which key holds the
//! path, whether it is a full URL, and which key (if any) holds the page's
//! id on the old site are all set per site.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use percent_encoding::percent_decode_str;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use serde_json::Value;

use crate::config::{FeedFormat, FeedType, Site, is_absolute};
use string_patterns::PatternMatch;
use to_segments::ToSegments;

/// One page of a site, as kept after a feed is read: where it is, and
/// whatever else the source said about it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct LinkItem {
    /// The page's path on its site, as the feed spelt it but with any
    /// scheme, host, query and fragment removed.
    pub uri: String,
    /// The source's other fields (`type`, `nid`, ...), untouched and in the
    /// source's order. The field the address came from is not repeated.
    #[serde(flatten)]
    pub attrs: serde_json::Map<String, Value>,
}

#[derive(Debug)]
pub struct FeedIndex {
    /// Every usable entry of the feed, in feed order.
    pub items: Vec<LinkItem>,
    /// Normalised path → position in `items`.
    by_path: HashMap<String, usize>,
    /// Old-site page id → position in `items`.
    by_id: HashMap<String, usize>,
    /// Normalised path → index of the site rule its entry satisfies.
    pub rules: HashMap<String, usize>,
    pub loaded_at: SystemTime,
    /// "feed" when fetched live, "cache" when read from the cache directory.
    pub source: &'static str,
}

impl FeedIndex {
    /// The page at a normalised path.
    pub fn get(&self, key: &str) -> Option<&LinkItem> {
        self.by_path.get(key).map(|i| &self.items[*i])
    }

    /// The page with an old-site id (lower case).
    pub fn get_by_id(&self, id: &str) -> Option<&LinkItem> {
        self.by_id.get(id).map(|i| &self.items[*i])
    }

    /// How many distinct paths the feed lists.
    pub fn len(&self) -> usize {
        self.by_path.len()
    }
}

/// The segments of a path, each as written and as compared (percent-decoded
/// and lower-cased). Leading, trailing and repeated slashes yield nothing.
pub fn segments(path: &str) -> Vec<(String, String)> {
    path.to_trimmed_segments("/")
        .into_iter()
        .map(|raw| {
            let decoded = percent_decode_str(&raw).decode_utf8_lossy().to_lowercase();
            (raw, decoded)
        })
        .collect()
}

/// Comparison key for a path: decoded, lower-cased, no trailing slash.
pub fn normalise(path: &str) -> String {
    let mut key = String::with_capacity(path.len());
    for (_, seg) in segments(path) {
        key.push('/');
        key.push_str(&seg);
    }
    if key.is_empty() {
        key.push('/');
    }
    key
}

/// The path part of a feed value, which may be a full URL or a bare path.
fn path_of(value: &str) -> Option<String> {
    let value = value.trim();
    let path = if is_absolute(value) {
        reqwest::Url::parse(value).ok()?.path().to_string()
    } else {
        let end = value.find(['?', '#']).unwrap_or(value.len());
        value[..end].to_string()
    };
    match path.as_str() {
        "" => Some("/".into()),
        p if p.starts_with('/') => Some(path),
        _ => Some(format!("/{path}")),
    }
}

/// Follow a dotted key path (`path.alias`, `.pages`) into a JSON value.
/// A lone `.` is the value itself.
fn field<'a>(value: &'a Value, key_path: &str) -> Option<&'a Value> {
    key_path
        .to_trimmed_segments(".")
        .iter()
        .try_fold(value, |value, key| value.get(key))
}

/// The raw path or URL of every page in a JSON feed, with its id if wanted.
fn json_entries(body: &[u8], format: &FeedFormat) -> Result<Vec<Page>, String> {
    let document: Value =
        serde_json::from_slice(body).map_err(|e| format!("not valid JSON: {e}"))?;
    let entries = field(&document, &format.root)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("no list of pages at root '{}'", format.root))?;
    // The source field holding the address (`.url` and `url` are the same).
    let source_field = format.uri_path.trim_start_matches('.');
    let mut pages = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(raw) = field(entry, &format.uri_path).and_then(Value::as_str) else {
            continue;
        };
        // Everything else the source says about the page. `uri` is ours.
        let attrs = match entry {
            Value::Object(fields) => fields
                .iter()
                .filter(|(key, _)| *key != source_field && *key != "uri")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            _ => serde_json::Map::new(),
        };
        let id = match format.id_path.as_deref().and_then(|key| field(entry, key)) {
            Some(Value::String(s)) => Some(s.trim().to_lowercase()),
            Some(Value::Number(n)) => Some(n.to_string()),
            _ => None,
        };
        // Which rules this entry's fields allow; the path is tested later.
        let fields_fit = format
            .rules
            .iter()
            .map(|rule| match &rule.field {
                Some((key, wanted)) => {
                    field(entry, key).is_some_and(|value| has_value(value, wanted))
                }
                None => true,
            })
            .collect();
        pages.push(Page {
            raw: raw.to_string(),
            id: id.filter(|id| !id.is_empty()),
            fields_fit,
            attrs,
        });
    }
    Ok(pages)
}

/// One feed entry: its address, its id, and for each of the site's rules
/// whether the entry's fields satisfy it.
struct Page {
    raw: String,
    id: Option<String>,
    fields_fit: Vec<bool>,
    attrs: serde_json::Map<String, Value>,
}

/// The form of a feed path that a rule's `path_pattern` matches: without
/// its leading slash (`fr/news/x`) or, failing that, with it. People write
/// patterns both ways and mean the same thing.
pub fn rule_subject<'a>(path: &'a str, pattern: &str) -> Option<&'a str> {
    let bare = path.trim_start_matches('/');
    [bare, path]
        .into_iter()
        .find(|subject| subject.pattern_match_ci(pattern))
}

/// Does a feed value equal `wanted` (already lower-cased)? A list matches
/// when any of its values does.
fn has_value(value: &Value, wanted: &str) -> bool {
    match value {
        Value::String(s) => s.trim().to_lowercase() == wanted,
        Value::Number(n) => n.to_string() == wanted,
        Value::Bool(b) => b.to_string() == wanted,
        Value::Array(items) => items.iter().any(|item| has_value(item, wanted)),
        _ => false,
    }
}

/// The address of every page in an XML feed: the `link` of each RSS `item`
/// or Atom `entry`, the `loc` of each sitemap `url`, or for plain XML the
/// `uri_path` element of each `item_name` element. Namespace prefixes are ignored.
fn xml_entries(body: &[u8], format: &FeedFormat) -> Result<Vec<String>, String> {
    let (items, link): (Vec<&str>, &str) = match format.feed_type {
        FeedType::Sitemap => (vec!["url"], "loc"),
        FeedType::Xml => (
            vec![format.item_name.as_deref().unwrap_or_default()],
            format.uri_path.trim_matches('.'),
        ),
        _ => (vec!["item", "entry"], "link"),
    };
    let text = String::from_utf8_lossy(body);
    let mut reader = Reader::from_str(&text);
    let mut links = Vec::new();
    let mut in_item = false;
    let mut capturing = false;
    let mut current = String::new();
    let mut found: Option<String> = None;
    let mut is_index = false;

    // Atom gives the address as <link href="..."/>; only the page itself
    // (rel="alternate", the default) counts, not rel="self", "edit" etc.
    let atom_href = |e: &BytesStart| -> Option<String> {
        let href = e.try_get_attribute("href").ok()??;
        let rel = e.try_get_attribute("rel").ok()?;
        let is_page = match rel {
            Some(rel) => {
                rel.normalized_value(XmlVersion::Implicit1_0).ok()?.as_ref() == "alternate"
            }
            None => true,
        };
        is_page.then(|| {
            href.normalized_value(XmlVersion::Implicit1_0)
                .ok()
                .map(|v| v.into_owned())
        })?
    };

    loop {
        match reader
            .read_event()
            .map_err(|e| format!("not valid XML: {e}"))?
        {
            Event::Start(e) => {
                let name = e.local_name();
                if items.contains(&name.as_ref()) {
                    in_item = true;
                    found = None;
                } else if in_item && name.as_ref() == link && found.is_none() {
                    match atom_href(&e) {
                        Some(href) => found = Some(href),
                        None => {
                            capturing = true;
                            current.clear();
                        }
                    }
                } else if name.as_ref() == "sitemapindex" {
                    is_index = true;
                }
            }
            Event::Empty(e) if in_item && e.local_name().as_ref() == link && found.is_none() => {
                found = atom_href(&e);
            }
            Event::Text(t) if capturing => current.push_str(&t.into_inner()),
            Event::CData(t) if capturing => current.push_str(&t.into_inner()),
            // Entities arrive on their own: &amp; in a URL's query, &#38; ...
            Event::GeneralRef(r) if capturing => {
                if let Ok(Some(c)) = r.resolve_char_ref() {
                    current.push(c);
                } else {
                    match r.into_inner().as_ref() {
                        "amp" => current.push('&'),
                        "lt" => current.push('<'),
                        "gt" => current.push('>'),
                        "quot" => current.push('"'),
                        "apos" => current.push('\''),
                        _ => {}
                    }
                }
            }
            Event::End(e) => {
                let name = e.local_name();
                if capturing && name.as_ref() == link {
                    capturing = false;
                    let url = current.trim();
                    if !url.is_empty() {
                        found = Some(url.to_string());
                    }
                } else if items.contains(&name.as_ref()) {
                    in_item = false;
                    links.extend(found.take());
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if links.is_empty() && is_index {
        return Err("this is a sitemap index; use one of the sitemaps it lists as feed_url".into());
    }
    Ok(links)
}

pub fn parse(body: &[u8], source: &'static str, format: &FeedFormat) -> Result<FeedIndex, String> {
    let pages = match format.feed_type {
        FeedType::Json => json_entries(body, format)?,
        _ => xml_entries(body, format)?
            .into_iter()
            .map(|raw| Page {
                raw,
                id: None,
                // XML entries have no fields, so only path rules can fit.
                fields_fit: format.rules.iter().map(|r| r.field.is_none()).collect(),
                attrs: serde_json::Map::new(),
            })
            .collect(),
    };
    let mut items = Vec::with_capacity(pages.len());
    let mut by_path = HashMap::with_capacity(pages.len());
    let mut by_id = HashMap::new();
    let mut full_urls = 0usize;
    let mut rules = HashMap::new();
    for page in pages {
        if is_absolute(page.raw.trim()) && !format.strip_base_url {
            full_urls += 1;
            continue;
        }
        let Some(path) = path_of(&page.raw) else {
            continue;
        };
        let key = normalise(&path);
        // Paths and ids are normalised here, once, so a request only looks up.
        let position = items.len();
        if let Some(id) = page.id {
            by_id.insert(id, position);
        }
        // The first rule whose field and path tests both pass.
        let rule = format
            .rules
            .iter()
            .zip(&page.fields_fit)
            .position(|(rule, fits)| {
                *fits
                    && rule
                        .path_pattern
                        .as_ref()
                        .is_none_or(|pattern| rule_subject(&path, pattern).is_some())
            });
        if let Some(rule) = rule {
            rules.insert(key.clone(), rule);
        }
        by_path.insert(key, position);
        items.push(LinkItem {
            uri: path,
            attrs: page.attrs,
        });
    }
    if full_urls > 0 {
        tracing::warn!(
            "{full_urls} feed entries skipped: '{}' holds full URLs; set strip_base_url to true",
            format.uri_path
        );
    }
    // An empty feed is far more likely a broken endpoint or a wrong setting
    // than an empty site; refusing it keeps the previous index in service.
    if by_path.is_empty() {
        return Err(match format.feed_type {
            FeedType::Json if full_urls > 0 => format!(
                "'{}' holds full URLs; set strip_base_url to true for this site",
                format.uri_path
            ),
            FeedType::Json => format!("no entry has a path at '{}'", format.uri_path),
            FeedType::Rss => "no <item> or <entry> with a link was found".into(),
            FeedType::Sitemap => "no <url> with a <loc> was found".into(),
            FeedType::Xml => format!(
                "no <{}> element with a <{}> was found",
                format.item_name.as_deref().unwrap_or_default(),
                format.uri_path.trim_matches('.')
            ),
        });
    }
    Ok(FeedIndex {
        items,
        by_path,
        by_id,
        rules,
        loaded_at: SystemTime::now(),
        source,
    })
}

fn cache_file(cache_dir: &str, site: &Site) -> PathBuf {
    let safe: String = site
        .name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Path::new(cache_dir).join(format!("{safe}.json"))
}

pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("redirector/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(10))
        .build()
        .expect("HTTP client")
}

/// `parse` on a separate thread, so that reading a large feed does not hold
/// up redirects when the service runs on a single thread.
async fn parse_aside(
    body: impl AsRef<[u8]> + Send + 'static,
    source: &'static str,
    site: &Site,
) -> Result<FeedIndex, String> {
    let format = site.feed_format();
    tokio::task::spawn_blocking(move || parse(body.as_ref(), source, &format))
        .await
        .map_err(|e| format!("parsing stopped: {e}"))?
}

/// Fetch a site's feed and, when it parses, save it as the cached copy.
pub async fn fetch(
    client: &reqwest::Client,
    cache_dir: &str,
    site: &Site,
) -> Result<FeedIndex, String> {
    let url = site.feed_url.as_deref().ok_or("site has no feed_url")?;
    let response = client
        .get(url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("{url}: {e}"))?;
    let body = response.bytes().await.map_err(|e| format!("{url}: {e}"))?;
    let index = parse_aside(body.clone(), "feed", site)
        .await
        .map_err(|e| format!("{url}: {e}"))?;

    let file = cache_file(cache_dir, site);
    let saved = async {
        tokio::fs::create_dir_all(cache_dir).await?;
        // Write then rename so a crash never leaves a half-written cache.
        let tmp = file.with_extension("json.tmp");
        tokio::fs::write(&tmp, &body).await?;
        tokio::fs::rename(&tmp, &file).await
    }
    .await;
    if let Err(e) = saved {
        tracing::warn!(site = %site.name, "could not cache feed at {}: {e}", file.display());
    }
    Ok(index)
}

/// The last good copy of a site's feed, if one was saved. Its age is that
/// of the file, so a restart does not make an old copy look fresh.
pub async fn load_cached(cache_dir: &str, site: &Site) -> Option<FeedIndex> {
    let file = cache_file(cache_dir, site);
    let body = tokio::fs::read(&file).await.ok()?;
    let saved_at = tokio::fs::metadata(&file).await.ok()?.modified().ok()?;
    match parse_aside(body, "cache", site).await {
        Ok(mut index) => {
            index.loaded_at = saved_at;
            Some(index)
        }
        Err(e) => {
            tracing::warn!(site = %site.name, "ignoring cache {}: {e}", file.display());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalises_paths() {
        assert_eq!(normalise(""), "/");
        assert_eq!(normalise("/News/Some-Page/"), "/news/some-page");
        assert_eq!(normalise("//a//b"), "/a/b");
        assert_eq!(normalise("/s%C3%A9rie"), "/série");
    }

    fn format(uri_path: &str, strip_base_url: bool) -> FeedFormat {
        FeedFormat {
            uri_path: uri_path.into(),
            id_path: Some("nid".into()),
            strip_base_url,
            ..FeedFormat::default()
        }
    }

    #[test]
    fn reads_the_configured_keys() {
        let body = br#"[
            {"nid":"26","type":"base","url":"https:\/\/old.example.org\/news"},
            {"nid":1024,"type":"resource","uri":"\/fr\/Journal\/x?utm=1"},
            {"id":7,"path":{"alias":"/deep/page"}},
            {"type":"junk"}
        ]"#;
        // By default only the `uri` key is read, and no ids.
        let index = parse(body, "feed", &FeedFormat::default()).unwrap();
        assert_eq!(index.len(), 1);
        assert_eq!(index.get("/fr/journal/x").unwrap().uri, "/fr/Journal/x");
        assert!(index.by_id.is_empty());
        let index = parse(body, "feed", &format("uri", false)).unwrap();
        assert_eq!(index.get_by_id("1024").unwrap().uri, "/fr/Journal/x");

        let index = parse(body, "feed", &format("url", true)).unwrap();
        assert_eq!(index.len(), 1);
        assert_eq!(index.get("/news").unwrap().uri, "/news");
        assert_eq!(index.get_by_id("26").unwrap().uri, "/news");

        let nested = FeedFormat {
            uri_path: "path.alias".into(),
            id_path: Some("id".into()),
            ..FeedFormat::default()
        };
        let index = parse(body, "feed", &nested).unwrap();
        assert_eq!(index.get("/deep/page").unwrap().uri, "/deep/page");
        assert_eq!(index.get_by_id("7").unwrap().uri, "/deep/page");
    }

    #[test]
    fn rejects_unusable_feeds() {
        let default = FeedFormat::default();
        assert!(parse(b"[]", "feed", &default).is_err());
        assert!(parse(b"<html>", "feed", &default).is_err());
        let full = br#"[{"url":"https://old.example.org/news"}]"#;
        // Full URLs need strip_base_url, and the error says so.
        let err = parse(full, "feed", &format("url", false)).unwrap_err();
        assert!(err.contains("strip_base_url"), "{err}");
        // The wrong key finds nothing.
        let err = parse(full, "feed", &default).unwrap_err();
        assert!(err.contains("'uri'"), "{err}");
    }

    fn by_field(field: &str, value: &str) -> crate::config::RuleTest {
        crate::config::RuleTest {
            field: Some((field.into(), value.into())),
            path_pattern: None,
        }
    }

    #[test]
    fn path_rules_test_the_feed_path() {
        use crate::config::RuleTest;
        let body = br#"[
            {"type":"news","uri":"/FR/news/a"},
            {"type":"page","uri":"/fr/about"},
            {"type":"news","uri":"/news/b"},
            {"type":"news","uri":"/french/news"}
        ]"#;
        let format = FeedFormat {
            rules: vec![
                // Field and path together: both must hold.
                RuleTest {
                    field: Some(("type".into(), "news".into())),
                    path_pattern: Some("^(fr|es)/".into()),
                },
                // Written with the leading slash this time: same meaning.
                RuleTest {
                    field: None,
                    path_pattern: Some("^/(fr|es)/".into()),
                },
            ],
            ..FeedFormat::default()
        };
        let index = parse(body, "feed", &format).unwrap();
        assert_eq!(index.rules["/fr/news/a"], 0);
        assert_eq!(index.rules["/fr/about"], 1);
        assert!(!index.rules.contains_key("/news/b"));
        assert!(!index.rules.contains_key("/french/news"));

        // A sitemap has no fields but its paths can still be tested.
        let sitemap = br#"<urlset><url><loc>https://x.org/es/a</loc></url>
                          <url><loc>https://x.org/b</loc></url></urlset>"#;
        let format = FeedFormat {
            feed_type: FeedType::Sitemap,
            strip_base_url: true,
            rules: format.rules.clone(),
            ..FeedFormat::default()
        };
        let index = parse(sitemap, "feed", &format).unwrap();
        assert_eq!(index.rules["/es/a"], 1);
        assert_eq!(index.rules.len(), 1);
    }

    #[test]
    fn records_the_rule_each_entry_satisfies() {
        let body = br#"[
            {"type":"Biblio","uri":"/resources/Doc-1"},
            {"type":"news","tags":["wash","Finance"],"uri":"/news/a"},
            {"type":"news","meta":{"promoted":true},"uri":"/news/b"},
            {"type":"page","uri":"/about"}
        ]"#;
        let format = FeedFormat {
            rules: vec![
                by_field("type", "biblio"),
                by_field("tags", "finance"),
                by_field(".meta.promoted", "true"),
                by_field("type", "news"),
            ],
            ..FeedFormat::default()
        };
        let index = parse(body, "feed", &format).unwrap();
        assert_eq!(index.rules["/resources/doc-1"], 0);
        // The first rule that fits wins, even when a later one also would.
        assert_eq!(index.rules["/news/a"], 1);
        assert_eq!(index.rules["/news/b"], 2);
        assert!(!index.rules.contains_key("/about"));
    }

    #[test]
    fn json_root_and_string_entries() {
        let nested = br#"{"data":{"pages":[{"uri":"/a"},{"uri":"/b"}]},"count":2}"#;
        for root in ["data.pages", ".data.pages"] {
            let format = FeedFormat {
                root: root.into(),
                ..FeedFormat::default()
            };
            assert_eq!(parse(nested, "feed", &format).unwrap().len(), 2);
        }
        // The default root expects the document itself to be the list.
        let err = parse(nested, "feed", &FeedFormat::default()).unwrap_err();
        assert!(err.contains("root '.'"), "{err}");

        // A list of plain strings, here full URLs under a key.
        let strings = br#"{"pages":["https://old.example.org/A/b?x=1","/c",17]}"#;
        let format = FeedFormat {
            root: "pages".into(),
            uri_path: ".".into(),
            strip_base_url: true,
            ..FeedFormat::default()
        };
        let index = parse(strings, "feed", &format).unwrap();
        assert_eq!(index.len(), 2);
        assert_eq!(index.get("/a/b").unwrap().uri, "/A/b");
        // `.uri` and `uri` are the same key.
        let format = FeedFormat {
            uri_path: ".uri".into(),
            ..FeedFormat::default()
        };
        assert_eq!(
            parse(br#"[{"uri":"/a"}]"#, "feed", &format)
                .unwrap()
                .by_path
                .len(),
            1
        );
    }

    fn xml(feed_type: FeedType) -> FeedFormat {
        FeedFormat {
            feed_type,
            strip_base_url: true,
            ..FeedFormat::default()
        }
    }

    #[test]
    fn reads_rss_and_atom() {
        let rss = br#"<?xml version="1.0"?>
            <rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom"><channel>
              <title>News</title><link>https://old.example.org/</link>
              <atom:link href="https://old.example.org/rss.xml" rel="self"/>
              <item><title>One</title><link>https://old.example.org/news/One?a=1&amp;b=2</link>
                <guid>1 at https://old.example.org</guid></item>
              <item><link><![CDATA[ https://old.example.org/news/two ]]></link></item>
              <item><title>No link</title></item>
            </channel></rss>"#;
        let index = parse(rss, "feed", &xml(FeedType::Rss)).unwrap();
        // The channel's own link is not a page.
        assert_eq!(index.len(), 2);
        assert_eq!(index.get("/news/one").unwrap().uri, "/news/One");
        assert_eq!(index.get("/news/two").unwrap().uri, "/news/two");

        let atom = br#"<feed xmlns="http://www.w3.org/2005/Atom">
              <link href="https://old.example.org/"/>
              <entry><link rel="edit" href="https://old.example.org/edit/1"/>
                     <link rel="alternate" href="https://old.example.org/blog/first"/></entry>
              <entry><link href="https://old.example.org/blog/second"/></entry>
            </feed>"#;
        let index = parse(atom, "feed", &xml(FeedType::Rss)).unwrap();
        assert_eq!(index.len(), 2);
        assert!(index.by_path.contains_key("/blog/first"));
        assert!(index.by_path.contains_key("/blog/second"));
        assert!(parse(b"<rss><channel/></rss>", "feed", &xml(FeedType::Rss)).is_err());
    }

    #[test]
    fn reads_arbitrary_xml() {
        let body = br#"<site><meta><address>https://x.org/ignored</address></meta>
            <pages><page id="1"><title>A</title><address>https://x.org/docs/a</address></page>
                   <page id="2"><address>/docs/b</address></page></pages></site>"#;
        let format = FeedFormat {
            item_name: Some("page".into()),
            uri_path: "address".into(),
            ..xml(FeedType::Xml)
        };
        let index = parse(body, "feed", &format).unwrap();
        assert_eq!(index.len(), 2);
        assert!(index.by_path.contains_key("/docs/a"));
        assert!(index.by_path.contains_key("/docs/b"));
        // A sitemap read the long way round.
        let sitemap = br#"<urlset><url><loc>https://x.org/a</loc></url></urlset>"#;
        let format = FeedFormat {
            item_name: Some("url".into()),
            uri_path: "loc".into(),
            ..xml(FeedType::Xml)
        };
        assert!(
            parse(sitemap, "feed", &format)
                .unwrap()
                .by_path
                .contains_key("/a")
        );
        let err = parse(body, "feed", &format).unwrap_err();
        assert!(err.contains("<url>") && err.contains("<loc>"), "{err}");
    }

    #[test]
    fn items_keep_the_path_and_the_other_source_fields() {
        let body = br#"[
            {"nid":"26","type":"base","url":"https://old.example.org/News?x=1"},
            {"nid":"27","type":"page"},
            {"nid":"28","type":"page","url":"/about"}
        ]"#;
        let listed = parse(body, "feed", &format("url", true)).unwrap().items;
        assert_eq!(listed.len(), 2);
        // The path without its site, then the other fields; `url` is not repeated.
        assert_eq!(listed[0].uri, "/News");
        assert_eq!(
            serde_json::to_string(&listed[0]).unwrap(),
            r#"{"uri":"/News","nid":"26","type":"base"}"#
        );
        // A source field called `uri` is replaced by the path.
        let own = parse(
            br#"[{"uri":"https://x.org/a/","n":1}]"#,
            "feed",
            &format("uri", true),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&own.items[0]).unwrap(),
            serde_json::json!({ "uri": "/a/", "n": 1 })
        );
        // Lookups return the whole item.
        assert_eq!(own.get("/a").unwrap().attrs["n"], 1);
        // Plain strings and XML have nothing but the path.
        let strings = FeedFormat {
            uri_path: ".".into(),
            ..FeedFormat::default()
        };
        let plain = parse(br#"["/a","/b"]"#, "feed", &strings).unwrap();
        assert_eq!(plain.items[1].uri, "/b");
        assert!(plain.items[1].attrs.is_empty());
        let sitemap = br#"<urlset><url><loc>http://localhost:3000/x</loc></url></urlset>"#;
        let mapped = parse(sitemap, "feed", &xml(FeedType::Sitemap)).unwrap();
        assert_eq!(
            serde_json::to_string(&mapped.items).unwrap(),
            r#"[{"uri":"/x"}]"#
        );
    }

    #[test]
    fn reads_sitemaps() {
        let sitemap = br#"<?xml version="1.0" encoding="UTF-8"?>
            <urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"
                    xmlns:xhtml="http://www.w3.org/1999/xhtml">
              <url><loc>https://www.example.org/</loc><priority>1</priority></url>
              <url><loc>
                 https://www.example.org/Journal/x</loc>
                 <xhtml:link rel="alternate" hreflang="fr" href="https://www.example.org/fr/journal/x"/>
              </url>
            </urlset>"#;
        let index = parse(sitemap, "feed", &xml(FeedType::Sitemap)).unwrap();
        assert_eq!(index.len(), 2);
        assert_eq!(index.get("/").unwrap().uri, "/");
        assert_eq!(index.get("/journal/x").unwrap().uri, "/Journal/x");

        let index_file = br#"<sitemapindex><sitemap><loc>https://www.example.org/s1.xml</loc></sitemap></sitemapindex>"#;
        let err = parse(index_file, "feed", &xml(FeedType::Sitemap)).unwrap_err();
        assert!(err.contains("sitemap index"), "{err}");
        assert!(parse(b"<urlset><url>", "feed", &xml(FeedType::Sitemap)).is_err());
    }
}
