//! Turns an old URL into the best new one.
//!
//! Order of precedence:
//! 1. aliases (exact or regular expression) and sections marked `override`
//! 2. an exact match in a site feed, in the order the sites are configured;
//!    a rule of that site may then redirect the entry by one of its fields
//! 3. aliases (exact old path, then regular expressions in config order)
//! 4. the best prefix: the nearest parent a feed lists, or a section. The
//!    longest prefix wins, and a section wins a tie.
//! 5. the fallback

use std::collections::HashMap;
use std::sync::Arc;

use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use serde::Serialize;
use string_patterns::{PatternCapture, PatternReplace};
use to_segments::ToSegments;

use crate::config::{Config, FeedRule, LangStyle, Site, Target, is_absolute};
use crate::feed::{FeedIndex, normalise, rule_subject, segments};

/// Characters to encode in a destination built from captured path text.
const UNSAFE: &AsciiSet = &CONTROLS.add(b' ').add(b'"').add(b'<').add(b'>').add(b'`');

/// An immutable view of the config and feeds, swapped whole on refresh.
pub struct Snapshot {
    pub config: Config,
    pub feeds: HashMap<String, Arc<FeedIndex>>,
    /// Normalised `from` → aliases (several when they differ by language).
    aliases: HashMap<String, Vec<Rule>>,
    /// Regular-expression aliases, in config order.
    patterns: Vec<(String, Rule)>,
    sections: Vec<SectionRule>,
    /// Site → normalised path → the path that page really has on the site.
    /// Both the feed's path and the corrected one are keys.
    replacements: HashMap<String, HashMap<String, String>>,
}

struct Rule {
    lang: Option<String>,
    override_feeds: bool,
    target: Target,
}

struct SectionRule {
    prefix: Vec<String>,
    label: String,
    rule: Rule,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Resolution {
    pub url: String,
    pub status: u16,
    /// What produced the match, e.g. `feed:live` or `section:/news`.
    pub matched: String,
    pub lang: Option<String>,
}

fn lang_applies(rule_lang: &Option<String>, lang: Option<&str>) -> bool {
    rule_lang.as_deref().is_none_or(|l| Some(l) == lang)
}

impl Snapshot {
    pub fn new(config: Config, feeds: HashMap<String, Arc<FeedIndex>>) -> Self {
        let mut aliases: HashMap<String, Vec<Rule>> = HashMap::new();
        let mut patterns = Vec::new();
        for alias in &config.aliases {
            let rule = Rule {
                lang: alias.lang.clone(),
                override_feeds: alias.override_feeds,
                target: alias.target(),
            };
            match (&alias.from, &alias.pattern) {
                (Some(from), _) => aliases.entry(normalise(from)).or_default().push(rule),
                (None, Some(pattern)) => patterns.push((pattern.clone(), rule)),
                (None, None) => {}
            }
        }
        let sections = config
            .sections
            .iter()
            .map(|s| SectionRule {
                prefix: segments(&s.prefix)
                    .into_iter()
                    .map(|(_, seg)| seg)
                    .collect(),
                label: s.prefix.clone(),
                rule: Rule {
                    lang: s.lang.clone(),
                    override_feeds: s.override_feeds,
                    target: s.target(),
                },
            })
            .collect();
        let mut replacements: HashMap<String, HashMap<String, String>> = HashMap::new();
        for r in &config.replacements {
            let site = replacements.entry(r.site.clone()).or_default();
            site.insert(normalise(&r.from), r.to.clone());
            site.insert(normalise(&r.to), r.to.clone());
        }
        Snapshot {
            config,
            feeds,
            aliases,
            patterns,
            sections,
            replacements,
        }
    }

    /// Resolve a request. `host` is the Host header; a `/_h/<host>/` path
    /// prefix, when present, replaces it with the original host.
    pub fn resolve(&self, host: &str, path: &str, query: Option<&str>) -> Resolution {
        let (host, path) = self.split_host_prefix(host, path);
        // Lower-cased and without any port.
        let host = host.to_lowercase().to_head(":");
        let host = host.as_str();
        // The default language needs no special treatment anywhere.
        let lang = self
            .config
            .language_for(host)
            .filter(|l| Some(*l) != self.config.default_language.as_deref());

        let segs = segments(path);
        let key = normalise(path);
        let id_query = query.filter(|q| !q.is_empty());
        let query = id_query.filter(|_| self.config.keep_query);

        let (url, status, matched) = self.find(lang, path, &segs, &key, query, id_query);
        Resolution {
            url,
            status,
            matched,
            lang: lang.map(str::to_string),
        }
    }

    fn find(
        &self,
        lang: Option<&str>,
        path: &str,
        segs: &[(String, String)],
        key: &str,
        query: Option<&str>,
        id_query: Option<&str>,
    ) -> (String, u16, String) {
        // An exact alias beats a pattern, and among exact aliases one written
        // for this language beats a general one. Patterns apply in config order.
        let alias = |override_feeds: bool| {
            let applies =
                |r: &&Rule| r.override_feeds == override_feeds && lang_applies(&r.lang, lang);
            let exact = self.aliases.get(key).and_then(|rules| {
                rules
                    .iter()
                    .filter(applies)
                    .max_by_key(|r| r.lang.is_some())
            });
            if let Some(rule) = exact {
                let (url, status) = self.target_url(&rule.target, lang, "", None);
                return Some((url, status, format!("alias:{key}")));
            }
            self.patterns
                .iter()
                .filter(|(_, rule)| applies(&rule))
                .find_map(|(pattern, rule)| {
                    // string-patterns compiles each pattern once per process.
                    // The path is tried with its leading slash, then without.
                    let bare = key.trim_start_matches('/');
                    let captures = key
                        .pattern_captures(pattern, true)
                        .or_else(|| bare.pattern_captures(pattern, true))?;
                    let mut target = rule.target.clone();
                    if target.to.contains('$') {
                        let mut to = String::new();
                        captures.expand(&rule.target.to, &mut to);
                        // Captures come from the decoded path: re-encode them.
                        target.to = utf8_percent_encode(&to, UNSAFE).to_string();
                    }
                    let (url, status) = self.target_url(&target, lang, "", None);
                    Some((url, status, format!("alias:{pattern}")))
                })
        };

        // 1. Rules that take precedence over the feeds.
        if let Some(found) = alias(true) {
            return found;
        }
        if let Some((_, found)) = self.section(lang, segs, query, true) {
            return found;
        }

        // 2. Exact feed matches.
        for site in &self.config.sites {
            let Some(feed) = self.feeds.get(&site.name) else {
                continue;
            };
            // An id in the query string (`/page?id=12`) is the most specific.
            let by_query_id = id_query.and_then(|q| {
                let page = id_lookup(site, feed, &format!("{key}?{q}"))?;
                Some((join(&self.plain_base(site, lang), page), page, None))
            });
            let found = by_query_id.or_else(|| {
                let (url, page) = self.feed_match(site, feed, lang, key)?;
                Some((url, page, query))
            });
            if let Some((url, page, query)) = found {
                // A site rule may send this kind of entry somewhere else.
                let rule = feed
                    .rules
                    .get(&normalise(page))
                    .and_then(|i| site.rules.get(*i));
                if let Some(rule) = rule {
                    let label = format!("rule:{}:{}", site.name, rule.label());
                    let (url, status) = self.rule_url(rule, page, lang);
                    return (url, status, label);
                }
                let status = site.status.unwrap_or(self.config.default_status);
                return (
                    with_query(url, query),
                    status,
                    format!("feed:{}", site.name),
                );
            }
        }

        // 3. Aliases.
        if let Some(found) = alias(false) {
            return found;
        }

        // 4. Best prefix: a section or the nearest parent in a feed.
        let section = self.section(lang, segs, query, false);
        let parent = self.parent(lang, segs);
        match (section, parent) {
            (Some((s_len, s)), Some((p_len, p))) => return if p_len > s_len { p } else { s },
            (Some((_, found)), None) | (None, Some((_, found))) => return found,
            (None, None) => {}
        }

        // 5. Fallback.
        let rest = raw_path(segs.iter().map(|(raw, _)| raw.as_str()), path);
        let (url, status) = self.target_url(&self.config.fallback, lang, &rest, query);
        (url, status, "fallback".into())
    }

    /// The nearest parent of the path that a feed lists, with its depth.
    /// The site root does not count: it is a parent of everything.
    fn parent(
        &self,
        lang: Option<&str>,
        segs: &[(String, String)],
    ) -> Option<(usize, (String, u16, String))> {
        for depth in (1..segs.len()).rev() {
            let key: String = segs[..depth]
                .iter()
                .flat_map(|(_, seg)| ["/", seg.as_str()])
                .collect();
            for site in self.config.sites.iter().filter(|s| s.match_parents) {
                let Some(feed) = self.feeds.get(&site.name) else {
                    continue;
                };
                if let Some((url, _)) = self.feed_match(site, feed, lang, &key) {
                    let status = site.status.unwrap_or(self.config.default_status);
                    return Some((depth, (url, status, format!("parent:{}", site.name))));
                }
            }
        }
        None
    }

    fn split_host_prefix<'a>(&self, host: &'a str, path: &'a str) -> (&'a str, &'a str) {
        let prefix = self.config.host_prefix.as_str();
        if prefix.is_empty() {
            return (host, path);
        }
        match path.strip_prefix(prefix).and_then(|r| r.strip_prefix('/')) {
            Some(rest) if !rest.is_empty() => match rest.find('/') {
                Some(slash) => (&rest[..slash], &rest[slash..]),
                None => (rest, "/"),
            },
            _ => (host, path),
        }
    }

    /// Base URL for a feed path that already carries any language prefix.
    fn plain_base(&self, site: &Site, lang: Option<&str>) -> String {
        match lang {
            Some(lang) => match (site.lang_base_urls.get(lang), site.lang_style) {
                (Some(base), _) => base.clone(),
                (None, LangStyle::Subdomain) => subdomain_base(&site.base_url, lang),
                (None, _) => site.base_url.clone(),
            },
            None => site.base_url.clone(),
        }
    }

    /// Where a feed rule sends a page. A plain rule has a fixed destination;
    /// one with a `path_pattern` rewrites the page's own path.
    fn rule_url(&self, rule: &FeedRule, page: &str, lang: Option<&str>) -> (String, u16) {
        let mut target = rule.target();
        if let Some(pattern) = &rule.path_pattern {
            // string-patterns: the matched part of the path becomes `to`,
            // with $1, $2 standing for the pattern's capture groups.
            let rewritten = rule_subject(page, pattern)
                .unwrap_or(page)
                .to_string()
                .pattern_replace_ci(pattern, &rule.to);
            if is_absolute(&rewritten) {
                let status = rule.status.unwrap_or(self.config.default_status);
                return (rewritten, status);
            }
            // to_segments: split off any query the replacement added, so
            // the path part can be made to start with exactly one slash.
            let (path, query) = rewritten.to_head_tail("?");
            let path = path.unwrap_or_default().trim_start_matches('/');
            target.to = match query {
                Some(query) => format!("/{path}?{query}"),
                None => format!("/{path}"),
            };
        }
        self.target_url(&target, lang, "", None)
    }

    /// The destination for `key` if this site's feed lists it, along with
    /// the path as the feed spells it.
    /// The corrected path of a page of `site`, if the config replaces it.
    /// `path` may be the feed's path or the corrected one, in any spelling.
    pub fn replaced(&self, site: &str, path: &str) -> Option<&String> {
        self.replacements.get(site)?.get(&normalise(path))
    }

    fn feed_match<'a>(
        &'a self,
        site: &Site,
        feed: &'a FeedIndex,
        lang: Option<&str>,
        key: &str,
    ) -> Option<(String, &'a String)> {
        // Replacements from the config come before what the feed says.
        let fixes = self.replacements.get(&site.name);
        let fixed = |k: &str| fixes.and_then(|f| f.get(k));
        let by_path = |k: &str| fixed(k).or_else(|| feed.get(k).map(|item| &item.uri));
        let by_id = |k: &str| {
            let page = id_lookup(site, feed, k)?;
            Some(fixed(&normalise(page)).unwrap_or(page))
        };
        let lookup = |k: &str| by_path(k).or_else(|| by_id(k));
        if let Some(lang) = lang {
            if let Some(base) = site.lang_base_urls.get(lang) {
                return lookup(key).map(|p| (join(base, p), p));
            }
            match site.lang_style {
                LangStyle::PathPrefix => {
                    // The feed lists translated pages under /<lang>/...
                    let lang_key = if key == "/" {
                        format!("/{lang}")
                    } else {
                        format!("/{lang}{key}")
                    };
                    if let Some(p) = by_path(&lang_key) {
                        return Some((join(&site.base_url, p), p));
                    }
                    // No translation: the untranslated page beats a miss.
                }
                LangStyle::Subdomain => {
                    let base = subdomain_base(&site.base_url, lang);
                    return lookup(key).map(|p| (join(&base, p), p));
                }
                LangStyle::None => {}
            }
        }
        lookup(key).map(|p| (join(&site.base_url, p), p))
    }

    fn section(
        &self,
        lang: Option<&str>,
        segs: &[(String, String)],
        query: Option<&str>,
        override_feeds: bool,
    ) -> Option<(usize, (String, u16, String))> {
        let best = self
            .sections
            .iter()
            .filter(|s| s.rule.override_feeds == override_feeds)
            .filter(|s| lang_applies(&s.rule.lang, lang))
            .filter(|s| {
                s.prefix.len() <= segs.len()
                    && s.prefix
                        .iter()
                        .zip(segs)
                        .all(|(want, (_, got))| want == got)
            })
            .max_by_key(|s| (s.prefix.len(), s.rule.lang.is_some()))?;
        let rest = if best.rule.target.append_rest {
            raw_path(
                segs[best.prefix.len()..]
                    .iter()
                    .map(|(raw, _)| raw.as_str()),
                "",
            )
        } else {
            String::new()
        };
        let (url, status) = self.target_url(&best.rule.target, lang, &rest, query);
        Some((
            best.prefix.len(),
            (url, status, format!("section:{}", best.label)),
        ))
    }

    /// Build the URL for an alias, section or fallback target. `rest` is the
    /// part of the old path to append when the target asks for it.
    fn target_url(
        &self,
        target: &Target,
        lang: Option<&str>,
        rest: &str,
        query: Option<&str>,
    ) -> (String, u16) {
        let rest = if target.append_rest { rest } else { "" };
        // The query only makes sense where the old path was carried over.
        let query = query.filter(|_| target.append_rest);
        let to = target.to.trim_end_matches('/');

        let site = target.site.as_deref().and_then(|n| self.config.site(n));
        let status = target
            .status
            .or(site.and_then(|s| s.status))
            .unwrap_or(self.config.default_status);

        let url = if is_absolute(&target.to) {
            // Used as written unless part of the old path is appended.
            if rest.is_empty() {
                target.to.clone()
            } else {
                format!("{to}{rest}")
            }
        } else {
            // Config validation guarantees a path target names a known site.
            let site = site.expect("validated site");
            let base = match lang {
                None => site.base_url.clone(),
                Some(lang) => match (site.lang_base_urls.get(lang), site.lang_style) {
                    (Some(base), _) => base.clone(),
                    (None, LangStyle::PathPrefix) => format!("{}/{lang}", site.base_url),
                    (None, LangStyle::Subdomain) => subdomain_base(&site.base_url, lang),
                    (None, LangStyle::None) => site.base_url.clone(),
                },
            };
            let path = format!("{to}{rest}");
            if path.is_empty() {
                format!("{base}/")
            } else {
                format!("{base}{path}")
            }
        };
        (with_query(url, query), status)
    }
}

/// Find a page by the id an old URL carries, e.g. the 12 of `/node/12`.
fn id_lookup<'a>(site: &Site, feed: &'a FeedIndex, subject: &str) -> Option<&'a String> {
    // string-patterns compiles the pattern once per process.
    let captures = subject.pattern_captures(site.id_pattern()?, true)?;
    // Ids are indexed in lower case.
    let item = feed.get_by_id(&captures.get(1)?.as_str().to_lowercase())?;
    Some(&item.uri)
}

fn join(base: &str, path: &str) -> String {
    format!("{base}{path}")
}

fn with_query(mut url: String, query: Option<&str>) -> String {
    if let Some(q) = query {
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str(q);
    }
    url
}

/// Rebuild a path from raw (still encoded) segments. `original` only decides
/// whether a trailing slash is restored.
fn raw_path<'a>(segs: impl Iterator<Item = &'a str>, original: &str) -> String {
    let mut out = String::new();
    for seg in segs {
        out.push('/');
        out.push_str(seg);
    }
    if !out.is_empty() && original.ends_with('/') {
        out.push('/');
    }
    out
}

/// `https://www.site.org` + `fr` → `https://fr.site.org`.
fn subdomain_base(base: &str, lang: &str) -> String {
    let (scheme, host) = match base.to_head_tail("://") {
        (Some(scheme), Some(host)) => (scheme, host),
        _ => ("https", base),
    };
    let host = host.strip_prefix("www.").unwrap_or(host);
    format!("{scheme}://{lang}.{host}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FeedFormat;
    use crate::feed;

    fn snapshot() -> Snapshot {
        let config = Config::parse(
            r#"{
            "default_language": "en",
            "languages": { "fr": ["fr"], "es": ["es.old.org"], "en": ["www"] },
            "sites": [
                { "name": "live", "base_url": "https://www.new.org",
                  "lang_style": "path_prefix", "status": 301 },
                { "name": "archive", "base_url": "https://archive.new.org/",
                  "lang_style": "subdomain",
                  "id_path": "nid", "id_pattern": "^/node/(\\d+)$",
                  "rules": [
                    { "field": "type", "value": "biblio", "site": "live", "to": "/resources" },
                    { "field": "type", "value": "quote", "to": "https://quotes.example.org/", "status": 307 },
                    { "path_pattern": "^(fr|es|pt)/(.*)$", "site": "live", "to": "$2?lang=$1" },
                    { "path_pattern": "^/docs/(\\d{4})/", "to": "https://docs.example.org/y$1/", "status": 308 },
                    { "field": "type", "value": "tool", "path_pattern": "^tools/", "site": "legacy", "to": "apps/" }
                  ] },
                { "name": "legacy", "base_url": "https://legacy.new.org",
                  "id_path": "ref", "id_pattern": "^/(?:item/|page\\.aspx\\?id=)([a-z0-9]+)$",
                  "match_parents": false }
            ],
            "aliases": [
                { "from": "/about-us", "site": "live", "to": "/who-we-are" },
                { "from": "/about-us", "lang": "fr", "to": "https://www.new.org/fr/qui-sommes-nous" },
                { "from": "/donate", "to": "https://give.example.org/x", "status": 307 },
                { "from": "/journal/only-english", "site": "live", "to": "/ignored" },
                { "from": "/press/item", "site": "live", "to": "/media", "override": true },
                { "pattern": "^/blog/(\\d{4})/(?<slug>[^/]+)$", "site": "live", "to": "/journal/$1-${slug}" },
                { "pattern": "^/blog/2015/", "site": "archive", "to": "/never-reached" },
                { "pattern": "^/blog/", "site": "live", "to": "/journal" },
                { "pattern": "/print$", "to": "https://print.example.org/doc", "status": 307 },
                { "pattern": "^/tools/(widget|gadget)$", "site": "archive", "to": "/library/$1", "override": true },
                { "pattern": "^/themes/", "lang": "fr", "site": "live", "to": "/sujets" },
                { "from": "/blog/2015/exact", "site": "live", "to": "/exact" },
                { "from": "no/slash/", "site": "live", "to": "who-we-are" },
                { "pattern": "^slashless/(\\d+)$", "site": "live", "to": "item/$1" }
            ],
            "sections": [
                { "prefix": "/news", "site": "live", "to": "/journal" },
                { "prefix": "/news/archive", "site": "archive", "to": "/past", "append_rest": true },
                { "prefix": "/events", "site": "live", "to": "/whats-on", "override": true },
                { "prefix": "shop/items", "site": "live", "to": "store", "append_rest": true }
            ],
            "fallback": { "site": "archive", "to": "/", "append_rest": true }
        }"#,
        )
        .unwrap();
        let live = feed::parse(
            br#"[{"nid":"1","uri":"/resources/Guide"},{"nid":"4","uri":"/resources"},{"nid":"2","uri":"/fr/resources/guide"},
                 {"nid":"3","uri":"/journal/only-english"}]"#,
            "feed",
            &FeedFormat::default(),
        )
        .unwrap();
        let archive = feed::parse(
            br#"[{"nid":"26","url":"https://d7.example/news/old-story"},
                 {"nid":"27","url":"https://d7.example/resources/guide"},
                 {"nid":"28","url":"https://d7.example/events/meeting"},
                 {"nid":"30","url":"https://d7.example/press"},
                 {"nid":"40","type":"Biblio","url":"https://d7.example/library/doc-40"},
                 {"nid":"41","type":"quote","url":"https://d7.example/quotes/q1"},
                 {"nid":"50","type":"news","url":"https://d7.example/ES/Noticias/Una-Historia"},
                 {"nid":"51","type":"page","url":"https://d7.example/docs/2019/annual/report"},
                 {"nid":"52","type":"tool","url":"https://d7.example/tools/calc"},
                 {"nid":"53","type":"page","url":"https://d7.example/tools/about"},
                 {"nid":"42","type":"biblio","url":"https://d7.example/journal/only-english"},
                 {"nid":"34","url":"https://d7.example/tools/widget"},
                 {"nid":"31","url":"https://d7.example/press/item"},
                 {"nid":"32","url":"https://d7.example/news"},
                 {"nid":"33","url":"https://d7.example/news/archive/2019"},
                 {"nid":"29","url":"https://d7.example/resources/s%C3%A9rie"}]"#,
            "feed",
            &FeedFormat {
                uri_path: "url".into(),
                id_path: Some("nid".into()),
                strip_base_url: true,
                rules: config.site("archive").unwrap().feed_format().rules,
                ..FeedFormat::default()
            },
        )
        .unwrap();
        let legacy = feed::parse(
            br#"[{"ref":"AB12","uri":"/library/annual-report"}]"#,
            "feed",
            &FeedFormat {
                id_path: Some("ref".into()),
                ..FeedFormat::default()
            },
        )
        .unwrap();
        Snapshot::new(
            config,
            HashMap::from([
                ("live".to_string(), Arc::new(live)),
                ("archive".to_string(), Arc::new(archive)),
                ("legacy".to_string(), Arc::new(legacy)),
            ]),
        )
    }

    fn go(host: &str, path: &str, query: Option<&str>) -> (String, u16, String) {
        let r = snapshot().resolve(host, path, query);
        (r.url, r.status, r.matched)
    }

    fn url(host: &str, path: &str) -> String {
        go(host, path, None).0
    }

    #[test]
    fn live_feed_beats_archive_feed() {
        let (url, status, matched) = go("www.old.org", "/resources/guide/", Some("a=1"));
        assert_eq!(url, "https://www.new.org/resources/Guide?a=1");
        assert_eq!(status, 301);
        assert_eq!(matched, "feed:live");
    }

    #[test]
    fn archive_feed_and_node_ids() {
        let (url, status, matched) = go("www.old.org", "/NEWS/old-story", None);
        assert_eq!(url, "https://archive.new.org/news/old-story");
        assert_eq!(status, 302);
        assert_eq!(matched, "feed:archive");
        assert_eq!(url_for_node(), "https://archive.new.org/news/old-story");
        // Encoded and decoded spellings are the same page.
        assert_eq!(
            super::tests::url("old.org", "/resources/série"),
            "https://archive.new.org/resources/s%C3%A9rie"
        );
    }

    fn url_for_node() -> String {
        url("www.old.org", "/node/26")
    }

    #[test]
    fn aliases_respect_language() {
        assert_eq!(
            url("www.old.org", "/about-us"),
            "https://www.new.org/who-we-are"
        );
        assert_eq!(
            url("fr.old.org", "/About-Us/"),
            "https://www.new.org/fr/qui-sommes-nous"
        );
        // A general alias is localised for a site with language prefixes.
        assert_eq!(
            url("es.old.org", "/about-us"),
            "https://www.new.org/es/who-we-are"
        );
        assert_eq!(
            go("old.org", "/donate", Some("x=1")).0,
            "https://give.example.org/x"
        );
        assert_eq!(go("old.org", "/donate", None).1, 307);
    }

    #[test]
    fn sections_longest_prefix_and_override() {
        assert_eq!(
            url("old.org", "/news/unknown"),
            "https://www.new.org/journal"
        );
        // /news itself is in the archive feed, and an exact match comes first.
        assert_eq!(url("old.org", "/news"), "https://archive.new.org/news");
        assert_eq!(
            url("old.org", "/news/archive/2020/Item"),
            "https://archive.new.org/past/2020/Item"
        );
        // Not a segment boundary, so not the /news section.
        assert_eq!(
            url("old.org", "/newsletter"),
            "https://archive.new.org/newsletter"
        );
        // An override section wins even though the archive feed has the path.
        assert_eq!(go("old.org", "/events/meeting", None).2, "section:/events");
        // A feed match beats an ordinary section.
        assert_eq!(go("old.org", "/news/old-story", None).2, "feed:archive");
    }

    #[test]
    fn unmatched_paths_go_to_the_nearest_parent() {
        let (url, status, matched) = go("old.org", "/resources/unmatched-title-slug", Some("p=2"));
        assert_eq!(url, "https://www.new.org/resources");
        assert_eq!(status, 301);
        assert_eq!(matched, "parent:live");
        assert_eq!(
            super::tests::url("old.org", "/resources/a/b/c/"),
            "https://www.new.org/resources"
        );
        // Only the archive knows this parent.
        assert_eq!(
            go("old.org", "/press/gone", None).0,
            "https://archive.new.org/press"
        );
        assert_eq!(go("old.org", "/press/gone", None).2, "parent:archive");
        // A section wins a tie with a parent of the same depth...
        assert_eq!(go("old.org", "/news/unknown", None).2, "section:/news");
        // ...but a deeper parent beats a shallower section, and vice versa.
        assert_eq!(
            go("old.org", "/news/archive/2019/item", None).0,
            "https://archive.new.org/news/archive/2019"
        );
        assert_eq!(
            go("old.org", "/news/archive/2020/item", None).2,
            "section:/news/archive"
        );
        // The root is never a parent.
        assert_eq!(go("old.org", "/unknown", None).2, "fallback");
    }

    #[test]
    fn feeds_beat_aliases_unless_overridden() {
        assert_eq!(go("old.org", "/journal/only-english", None).2, "feed:live");
        assert_eq!(
            super::tests::url("old.org", "/press/item"),
            "https://www.new.org/media"
        );
        assert_eq!(
            super::tests::url("old.org", "/press"),
            "https://archive.new.org/press"
        );
    }

    #[test]
    fn pages_found_by_id() {
        // Drupal-style /node/<nid>, spelt out in the site config.
        assert_eq!(
            super::tests::url("old.org", "/node/26"),
            "https://archive.new.org/news/old-story"
        );
        assert_eq!(go("old.org", "/node/999", None).2, "fallback");
        // A custom pattern, with the id in the path...
        assert_eq!(
            super::tests::url("old.org", "/item/ab12"),
            "https://legacy.new.org/library/annual-report"
        );
        // ...or in the query string, which is then not carried over.
        let (url, _, matched) = go("old.org", "/Page.aspx", Some("id=AB12"));
        assert_eq!(url, "https://legacy.new.org/library/annual-report");
        assert_eq!(matched, "feed:legacy");
        assert_eq!(go("old.org", "/page.aspx", Some("id=zz")).2, "fallback");
        // On a site without an id_pattern, /node/<n> means nothing special.
        assert_eq!(go("old.org", "/node/1", None).2, "fallback");
    }

    #[test]
    fn feed_rules_redirect_by_field_value() {
        // An archived document record goes to the new document search.
        let (url, status, matched) = go("old.org", "/Library/Doc-40/", Some("q=1"));
        assert_eq!(url, "https://www.new.org/resources");
        assert_eq!(status, 301);
        assert_eq!(matched, "rule:archive:type=biblio");
        // Also when the page is reached by its id, and localised as usual.
        assert_eq!(
            super::tests::url("old.org", "/node/40"),
            "https://www.new.org/resources"
        );
        assert_eq!(
            super::tests::url("fr.old.org", "/library/doc-40"),
            "https://www.new.org/fr/resources"
        );
        // Absolute destination with its own status.
        let (url, status, _) = go("old.org", "/quotes/q1", None);
        assert_eq!((url.as_str(), status), ("https://quotes.example.org/", 307));
        // Entries of other types are untouched.
        assert_eq!(go("old.org", "/press", None).2, "feed:archive");
        // A page that also exists on an earlier site goes there: the rule
        // belongs to the archive's entry, which is never reached.
        assert_eq!(go("old.org", "/journal/only-english", None).2, "feed:live");
        // Rules act on pages the feed lists, not on their unknown children.
        assert_eq!(
            go("old.org", "/library/doc-40/missing", None).2,
            "parent:archive"
        );
    }

    #[test]
    fn feed_rules_rewrite_paths_with_captures() {
        // "$2?lang=$1": the language segment becomes a query parameter.
        let (url, status, matched) = go("old.org", "/es/noticias/una-historia", Some("x=1"));
        assert_eq!(url, "https://www.new.org/Noticias/Una-Historia?lang=ES");
        assert_eq!(status, 301);
        assert_eq!(matched, "rule:archive:^(fr|es|pt)/(.*)$");
        assert_eq!(
            super::tests::url("old.org", "/node/50"),
            "https://www.new.org/Noticias/Una-Historia?lang=ES"
        );
        // Only the matched part is replaced; the rest of the path stays.
        let (url, status, _) = go("old.org", "/docs/2019/annual/report", None);
        assert_eq!(url, "https://docs.example.org/y2019/annual/report");
        assert_eq!(status, 308);
        // Field and pattern together: both must hold.
        assert_eq!(
            super::tests::url("old.org", "/tools/calc"),
            "https://legacy.new.org/apps/calc"
        );
        assert_eq!(go("old.org", "/tools/about", None).2, "feed:archive");
    }

    #[test]
    fn replacements_correct_a_feed() {
        let config = Config::parse(
            r#"{
            "languages": { "fr": ["fr"] },
            "sites": [
              { "name": "live", "base_url": "https://www.new.org", "feed_url": "https://x.invalid/l" },
              { "name": "archive", "base_url": "https://archive.new.org",
                "feed_url": "https://x.invalid/a", "uri_path": "url", "strip_base_url": true,
                "id_path": "nid", "id_pattern": "^/node/(\\d+)$", "lang_style": "path_prefix",
                "rules": [{ "field": "type", "value": "biblio", "site": "live", "to": "/resources" }] }
            ],
            "replacements": [
              { "site": "archive", "from": "node/21493", "to": "fr/journal/Un-Outil" },
              { "site": "archive", "from": "/old/moved", "to": "/new/home" },
              { "site": "archive", "from": "/not/in/feed", "to": "/added/by/hand" }
            ],
            "fallback": { "site": "live", "to": "/" }
        }"#,
        )
        .unwrap();
        let body = br#"[
            {"nid":"21493","type":"biblio","url":"https://old.org/node/21493"},
            {"nid":"7","type":"biblio","url":"https://old.org/node/7"},
            {"nid":"8","type":"page","url":"https://old.org/old/moved"}
        ]"#;
        let archive = feed::parse(body, "feed", &config.sites[1].feed_format()).unwrap();
        let live = feed::parse(
            br#"[{"uri":"/about"}]"#,
            "feed",
            &config.sites[0].feed_format(),
        )
        .unwrap();
        let feeds = HashMap::from([
            ("archive".to_string(), Arc::new(archive)),
            ("live".to_string(), Arc::new(live)),
        ]);
        let snapshot = Snapshot::new(config, feeds);
        let go = |host: &str, path: &str| {
            let found = snapshot.resolve(host, path, None);
            (found.url, found.matched)
        };
        let page = "https://archive.new.org/fr/journal/Un-Outil";
        // The feed's path, the page id and the corrected path all lead to
        // the corrected path; the type rule no longer applies to that page.
        for path in ["/node/21493", "/NODE/21493/", "/fr/journal/un-outil"] {
            assert_eq!(go("old.org", path), (page.into(), "feed:archive".into()));
        }
        // The old French subdomain finds it under the language prefix.
        assert_eq!(go("fr.old.org", "/journal/un-outil").0, page);
        // An untouched page of the same type still follows the rule.
        assert_eq!(go("old.org", "/node/7").1, "rule:archive:type=biblio");
        // A plain path, and a page the feed does not list at all.
        assert_eq!(
            go("old.org", "/old/moved").0,
            "https://archive.new.org/new/home"
        );
        assert_eq!(
            go("old.org", "/node/8").0,
            "https://archive.new.org/new/home"
        );
        assert_eq!(
            go("old.org", "/not/in/feed").0,
            "https://archive.new.org/added/by/hand"
        );
        // Corrected paths count as parents too.
        assert_eq!(
            go("old.org", "/new/home/child"),
            (
                "https://archive.new.org/new/home".into(),
                "parent:archive".into()
            )
        );
    }

    #[test]
    fn replacements_are_checked() {
        let config = |replacement: &str| {
            Config::parse(&format!(
                r#"{{ "sites": [{{ "name": "a", "base_url": "https://a.org", "feed_url": "https://a.org/f" }},
                               {{ "name": "bare", "base_url": "https://b.org" }}],
                     "replacements": [{replacement}],
                     "fallback": {{ "site": "a" }} }}"#
            ))
        };
        assert!(config(r#"{"site":"a","from":"/x","to":"/y"}"#).is_ok());
        for (bad, why) in [
            (r#"{"site":"nope","from":"/x","to":"/y"}"#, "unknown site"),
            (r#"{"site":"bare","from":"/x","to":"/y"}"#, "no feed"),
            (
                r#"{"site":"a","from":"/","to":"/y"}"#,
                "must both name a path",
            ),
            (
                r#"{"site":"a","from":"/x","to":"https://z.org/y"}"#,
                "same site",
            ),
            (
                r#"{"site":"a","from":"/x","to":"/y"},{"site":"a","from":"X/","to":"/z"}"#,
                "more than once",
            ),
        ] {
            let err = config(bad).unwrap_err();
            assert!(err.contains(why), "{err}");
        }
    }

    #[test]
    fn leading_slashes_are_optional_in_the_config() {
        // from, prefix and to written without a leading slash.
        assert_eq!(
            super::tests::url("old.org", "/no/slash"),
            "https://www.new.org/who-we-are"
        );
        assert_eq!(
            super::tests::url("old.org", "/Shop/Items/42/Blue"),
            "https://www.new.org/store/42/Blue"
        );
        // An alias pattern written without it.
        assert_eq!(
            super::tests::url("old.org", "/slashless/7"),
            "https://www.new.org/item/7"
        );
        // host_prefix and admin_path too.
        let config = Config::parse(
            r#"{ "host_prefix": "_h", "admin_path": "__admin/",
                 "sites": [{ "name": "a", "base_url": "https://a.org" }],
                 "fallback": { "site": "a", "to": "" } }"#,
        )
        .unwrap();
        assert_eq!(config.host_prefix, "/_h");
        assert_eq!(config.admin_path, "/__admin");
        assert_eq!(config.fallback.to, "/");
    }

    #[test]
    fn regex_aliases() {
        // Capture groups, numbered and named, are substituted into `to`.
        let (url, status, matched) = go("old.org", "/Blog/2015/Mon-Titre/", Some("a=1"));
        assert_eq!(url, "https://www.new.org/journal/2015-mon-titre");
        assert_eq!(status, 301);
        assert_eq!(matched, "alias:^/blog/(\\d{4})/(?<slug>[^/]+)$");
        // Captured text is re-encoded.
        assert_eq!(
            super::tests::url("old.org", "/blog/2015/s%C3%A9rie%20a"),
            "https://www.new.org/journal/2015-s%C3%A9rie%20a"
        );
        // An exact alias beats a pattern; patterns apply in config order.
        assert_eq!(
            super::tests::url("old.org", "/blog/2015/exact"),
            "https://www.new.org/exact"
        );
        assert_eq!(
            super::tests::url("old.org", "/blog/misc/a/b"),
            "https://www.new.org/journal"
        );
        // Unanchored at the start, absolute destination, own status.
        let (url, status, _) = go("old.org", "/anything/at/all/print", None);
        assert_eq!(
            (url.as_str(), status),
            ("https://print.example.org/doc", 307)
        );
        // Localised like any other path target.
        assert_eq!(
            super::tests::url("fr.old.org", "/blog/misc"),
            "https://www.new.org/fr/journal"
        );
        // An override pattern beats an exact feed match.
        assert_eq!(
            super::tests::url("old.org", "/tools/widget"),
            "https://archive.new.org/library/widget"
        );
        // Language-restricted pattern.
        assert_eq!(
            super::tests::url("fr.old.org", "/themes/eau"),
            "https://www.new.org/fr/sujets"
        );
        assert_eq!(go("old.org", "/themes/eau", None).2, "fallback");
    }

    #[test]
    fn feed_format_settings_are_checked() {
        let config = |site: &str| {
            Config::parse(&format!(
                r#"{{ "sites": [{{ "name": "a", "base_url": "https://a.org", {site} }}],
                     "fallback": {{ "site": "a" }} }}"#
            ))
        };
        assert!(config(r#""format": "json""#).is_ok());
        assert!(config(r#""format": "sitemap""#).is_ok());
        assert!(config(r#""format": "xml", "item_name": "url", "uri_path": "loc""#).is_ok());
        // xml needs both names; item_name belongs to xml alone.
        assert!(config(r#""format": "xml", "uri_path": "loc""#).is_err());
        assert!(config(r#""format": "xml", "item_name": "url", "uri_path": ".""#).is_err());
        assert!(config(r#""format": "json", "item_name": "url""#).is_err());
        assert!(config(r#""format": "drupal""#).is_err());
        // Page ids need a JSON feed.
        let ids = r#""id_path": "nid", "id_pattern": "^/node/(\\d+)$""#;
        assert!(config(&format!(r#""format": "sitemap", {ids}"#)).is_err());
        assert!(config(&format!(r#""format": "json", {ids}"#)).is_ok());
        // The two id settings go together, and there are no presets.
        assert!(config(r#""id_path": "nid""#).is_err());
        assert!(config(r#""preset": "drupal""#).is_err());
        // Feed rules.
        let rules = |rule: &str, format: &str| {
            config(&format!(r#""format": "{format}", "rules": [{rule}]"#))
        };
        let by_field = r#"{ "field": "type", "value": "x", "site": "a", "to": "/x" }"#;
        assert!(rules(by_field, "json").is_ok());
        let by_path = r#"{ "path_pattern": "^fr/(.*)$", "site": "a", "to": "$1?lang=fr" }"#;
        assert!(rules(by_path, "json").is_ok());
        assert!(rules(by_path, "sitemap").is_ok());
        assert!(
            rules(
                r#"{ "path_pattern": "^docs/", "to": "https://d.org/" }"#,
                "json"
            )
            .is_ok()
        );
        // Needs a test, a valid regex, a destination site, and JSON for fields.
        assert!(rules(r#"{ "site": "a", "to": "/x" }"#, "json").is_err());
        assert!(rules(r#"{ "field": "type", "site": "a", "to": "/x" }"#, "json").is_err());
        assert!(
            rules(
                r#"{ "path_pattern": "^fr/(", "site": "a", "to": "$1" }"#,
                "json"
            )
            .is_err()
        );
        assert!(rules(r#"{ "path_pattern": "^fr/", "to": "$1" }"#, "json").is_err());
        assert!(
            rules(
                r#"{ "path_pattern": "^fr/", "site": "nope", "to": "$1" }"#,
                "json"
            )
            .is_err()
        );
        assert!(rules(by_field, "sitemap").is_err());
    }

    #[test]
    fn bad_alias_definitions_are_rejected() {
        let config = |alias: &str| {
            Config::parse(&format!(
                r#"{{ "sites": [{{ "name": "a", "base_url": "https://a.org" }}],
                     "aliases": [{alias}], "fallback": {{ "site": "a" }} }}"#
            ))
        };
        assert!(config(r#"{ "pattern": "^/ok/(x|y)$", "site": "a", "to": "/$1" }"#).is_ok());
        let err = config(r#"{ "pattern": "^/bad/(", "site": "a", "to": "/" }"#).unwrap_err();
        assert!(err.contains("not a valid regex"), "{err}");
        assert!(config(r#"{ "site": "a", "to": "/" }"#).is_err());
        assert!(config(r#"{ "from": "/a", "pattern": "^/a", "site": "a", "to": "/" }"#).is_err());
    }

    #[test]
    fn languages_from_host_and_host_prefix() {
        assert_eq!(
            url("fr.old.org", "/resources/guide"),
            "https://www.new.org/fr/resources/guide"
        );
        assert_eq!(
            url("new.new.org", "/_h/fr.old.org/resources/guide"),
            "https://www.new.org/fr/resources/guide"
        );
        assert_eq!(
            url("new.new.org", "/_h/fr/resources/guide"),
            "https://www.new.org/fr/resources/guide"
        );
        // No French version on the live site: fall back to the English page.
        assert_eq!(
            url("fr.old.org", "/journal/only-english"),
            "https://www.new.org/journal/only-english"
        );
        // Archive uses language subdomains.
        assert_eq!(
            url("fr.old.org:8080", "/news/old-story"),
            "https://fr.archive.new.org/news/old-story"
        );
        // The default language and unknown hosts get plain URLs.
        assert_eq!(
            url("www.old.org", "/_h/www.old.org/news/old-story"),
            "https://archive.new.org/news/old-story"
        );
        assert_eq!(url("new.new.org", "/_h/fr"), "https://fr.archive.new.org/");
    }

    #[test]
    fn fallback_keeps_path_and_query() {
        let (url, status, matched) = go("old.org", "/sites/default/files/A%20b.pdf", Some("dl=1"));
        assert_eq!(
            url,
            "https://archive.new.org/sites/default/files/A%20b.pdf?dl=1"
        );
        assert_eq!(status, 302);
        assert_eq!(matched, "fallback");
        assert_eq!(
            super::tests::url("old.org", "/"),
            "https://archive.new.org/"
        );
        assert_eq!(
            super::tests::url("old.org", "/x/"),
            "https://archive.new.org/x/"
        );
        // A path can never change the destination host.
        assert_eq!(
            super::tests::url("old.org", "//evil.example/x"),
            "https://archive.new.org/evil.example/x"
        );
    }
}
