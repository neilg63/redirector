//! JSON configuration: target sites, languages, aliases, sections and fallback.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use string_patterns::PatternMatch;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// HTTP status used when neither the matched rule nor its site sets one.
    #[serde(default = "default_status")]
    pub default_status: u16,
    /// Minutes a fetched feed is kept before it is fetched again; 0 keeps it
    /// until the refresh endpoint is called. A site may set its own.
    #[serde(default = "default_cache_minutes")]
    pub cache_minutes: u64,
    /// Path prefix of the admin endpoints (`<admin_path>/refresh-feeds`,
    /// `/health`, `/resolve`), so a proxy can restrict access to them.
    #[serde(default = "default_admin_path")]
    pub admin_path: String,
    /// Directory holding the last good copy of each feed.
    #[serde(default = "default_cache_dir")]
    pub cache_dir: String,
    /// Carry the query string over when the original path is preserved.
    #[serde(default = "default_true")]
    pub keep_query: bool,
    /// Optional `Cache-Control: max-age` (seconds) sent with every redirect.
    #[serde(default)]
    pub cache_max_age: Option<u64>,
    /// Path prefix that carries the original host: `/_h/<host>/<old path>`.
    #[serde(default = "default_host_prefix")]
    pub host_prefix: String,
    /// Language whose content lives at the unprefixed URLs of each site.
    #[serde(default)]
    pub default_language: Option<String>,
    /// Language code → host patterns. A pattern matches a host that equals
    /// it or starts with it followed by a dot, so `fr` matches both
    /// `fr.ircwash.org` and a bare `fr` passed through the host prefix.
    #[serde(default)]
    pub languages: BTreeMap<String, Vec<String>>,
    /// Target sites, tried in this order when matching feeds.
    pub sites: Vec<Site>,
    /// Corrections to a site's feed: the page the feed lists at `from` is
    /// really at `to` on that site. They take precedence over the feed.
    #[serde(default)]
    pub replacements: Vec<Replacement>,
    /// Exact old paths with a hand-picked destination, used when no feed
    /// lists the path (or always, with `override`).
    #[serde(default)]
    pub aliases: Vec<Alias>,
    /// Best-match path prefixes ("section URLs"). They compete with the
    /// parents found in the feeds: the longest prefix wins, a section on a tie.
    #[serde(default)]
    pub sections: Vec<Section>,
    /// Where to send anything that matched nothing else.
    pub fallback: Target,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Site {
    pub name: String,
    /// Where visitors are sent, e.g. `https://www.riva.org`.
    pub base_url: String,
    /// JSON feed of paths that exist on this site. Optional: a site without
    /// a feed can still be the target of aliases, sections and the fallback.
    #[serde(default)]
    pub feed_url: Option<String>,
    /// What the feed is: a JSON list, an RSS or Atom feed, or an XML sitemap.
    #[serde(default, rename = "format")]
    pub feed_type: FeedType,
    /// XML only: name of the element that wraps each page, e.g. `url`.
    #[serde(default)]
    pub item_name: Option<String>,
    /// JSON only: where the list of pages is. `.` is the document itself,
    /// `pages` (or `.pages`) a list under that key; dots go deeper.
    #[serde(default = "default_root")]
    pub root: String,
    /// JSON: key of each entry that holds the page's path, e.g. `uri` or
    /// `.url`; dots reach into nested objects (`path.alias`). `.` means the
    /// entries are themselves strings.
    /// XML: name of the element inside each item that holds it, e.g. `loc`.
    #[serde(default = "default_uri_path")]
    pub uri_path: String,
    /// The feed gives full URLs (`https://host/path`): keep only the path.
    /// Always the case for RSS, Atom and sitemaps.
    #[serde(default)]
    pub strip_base_url: bool,
    /// Key of each feed entry that holds the page's id on the old site.
    #[serde(default)]
    pub id_path: Option<String>,
    /// Regular expression for old URLs that address a page by id. Its first
    /// capture group is the id, looked up among the feed's `id_path` values.
    /// It is tried against the old path, and against `path?query` when the
    /// request has a query string.
    #[serde(default)]
    pub id_pattern: Option<String>,
    /// Minutes this site's feed is kept; defaults to the global value.
    #[serde(default)]
    pub cache_minutes: Option<u64>,
    #[serde(default)]
    pub lang_style: LangStyle,
    /// Explicit base URL per language; takes precedence over `lang_style`.
    #[serde(default)]
    pub lang_base_urls: BTreeMap<String, String>,
    /// Redirect pages found in this site's feed somewhere else, chosen by the
    /// value of one of the entry's fields. The first rule that fits applies.
    #[serde(default)]
    pub rules: Vec<FeedRule>,
    /// When a path is not in any feed, redirect to its nearest parent that
    /// this site's feed does list (`/resources/gone` → `/resources`).
    #[serde(default = "default_true")]
    pub match_parents: bool,
    #[serde(default)]
    pub status: Option<u16>,
}

/// Sends pages found in a site's feed somewhere else: those whose `field`
/// has `value`, those whose path fits `path_pattern`, or (given both) those
/// that satisfy both.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FeedRule {
    /// Key of the feed entry to test; dots reach into nested objects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// Value it must have, ignoring case. A list in the feed matches if any
    /// of its values does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Regular expression tested, ignoring case, against the page's path
    /// as the feed spells it, without its leading slash (`fr/news/x`) and
    /// then with it. The part it matches is replaced by `to`, which may use
    /// `$1`, `$2`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_pattern: Option<String>,
    /// Site the destination is on. Not needed for an absolute URL.
    #[serde(default)]
    pub site: Option<String>,
    /// Without `path_pattern`: a path on `site`, or an absolute URL.
    /// With it: the replacement for the matched part of the path.
    pub to: String,
    #[serde(default)]
    pub status: Option<u16>,
}

impl FeedRule {
    pub fn target(&self) -> Target {
        Target {
            site: self.site.clone(),
            to: self.to.clone(),
            append_rest: false,
            status: self.status,
        }
    }

    /// Short description for logs, messages and the match header.
    pub fn label(&self) -> String {
        match (&self.field, &self.value, &self.path_pattern) {
            (Some(field), Some(value), None) => format!("{field}={value}"),
            (Some(field), Some(value), Some(pattern)) => format!("{field}={value},{pattern}"),
            (_, _, Some(pattern)) => pattern.clone(),
            _ => String::new(),
        }
    }

    fn test(&self) -> RuleTest {
        RuleTest {
            field: self
                .field
                .clone()
                .zip(self.value.as_ref().map(|v| v.trim().to_lowercase())),
            path_pattern: self.path_pattern.clone(),
        }
    }
}

/// What a feed entry must satisfy for a rule to apply to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleTest {
    /// `(field, lower-cased value)`.
    pub field: Option<(String, String)>,
    pub path_pattern: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedType {
    #[default]
    Json,
    /// RSS 2.0 `<item><link>` or Atom `<entry><link href>`.
    Rss,
    /// sitemaps.org `<url><loc>`.
    Sitemap,
    /// Any other XML: `item_name` names the element that wraps each page and
    /// `uri_path` the element inside it that holds the address.
    Xml,
}

/// How to read a site's feed entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedFormat {
    pub feed_type: FeedType,
    pub item_name: Option<String>,
    pub root: String,
    pub uri_path: String,
    pub id_path: Option<String>,
    pub strip_base_url: bool,
    /// The test of each of the site's rules, in order.
    pub rules: Vec<RuleTest>,
}

impl Default for FeedFormat {
    fn default() -> Self {
        FeedFormat {
            feed_type: FeedType::Json,
            item_name: None,
            root: default_root(),
            uri_path: default_uri_path(),
            id_path: None,
            strip_base_url: false,
            rules: Vec::new(),
        }
    }
}

impl Site {
    /// Feed key of the page id.
    pub fn id_path(&self) -> Option<&str> {
        self.id_path.as_deref()
    }

    /// Pattern for old URLs that carry a page id.
    pub fn id_pattern(&self) -> Option<&str> {
        self.id_pattern.as_deref()
    }

    pub fn feed_format(&self) -> FeedFormat {
        FeedFormat {
            feed_type: self.feed_type,
            item_name: self.item_name.clone(),
            root: self.root.clone(),
            uri_path: self.uri_path.clone(),
            id_path: self.id_path().map(str::to_string),
            strip_base_url: self.strip_base_url || self.feed_type != FeedType::Json,
            rules: self.rules.iter().map(FeedRule::test).collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LangStyle {
    /// The site has one set of URLs whatever the visitor's language.
    #[default]
    None,
    /// `https://site/fr/path`; the feed lists such paths with the prefix.
    PathPrefix,
    /// `https://fr.site/path` (a leading `www.` is replaced).
    Subdomain,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// Name of a configured site. Not needed when `to` is an absolute URL.
    #[serde(default)]
    pub site: Option<String>,
    /// A path on `site`, or an absolute URL used as it is.
    #[serde(default = "default_to")]
    pub to: String,
    /// Append the whole old path to `to`.
    #[serde(default)]
    pub append_rest: bool,
    #[serde(default)]
    pub status: Option<u16>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Replacement {
    /// The site whose feed is corrected.
    pub site: String,
    /// The path as the feed lists it.
    pub from: String,
    /// The path the page really has on that site.
    pub to: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Alias {
    /// Exact old path. Give either this or `pattern`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Regular expression matched, ignoring case, against the old path
    /// (decoded, lower-cased, no trailing slash), with its leading slash and
    /// then without it, so `^/blog/` and `^blog/` both work. Unanchored
    /// unless it uses `^` and `$`. `to` may use `$1` or `${name}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// Apply only to visitors in this language.
    #[serde(default)]
    pub lang: Option<String>,
    /// Apply even when a feed lists this exact path.
    #[serde(default, rename = "override")]
    pub override_feeds: bool,
    #[serde(default)]
    pub site: Option<String>,
    pub to: String,
    #[serde(default)]
    pub status: Option<u16>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Section {
    pub prefix: String,
    #[serde(default)]
    pub lang: Option<String>,
    /// Apply before the feeds are consulted, so the whole section moves even
    /// where a feed still lists the old path. Without it a section only
    /// catches paths that no feed lists.
    #[serde(default, rename = "override")]
    pub override_feeds: bool,
    #[serde(default)]
    pub site: Option<String>,
    pub to: String,
    /// Append the part of the old path that follows the prefix to `to`.
    #[serde(default)]
    pub append_rest: bool,
    #[serde(default)]
    pub status: Option<u16>,
}

impl Alias {
    /// The `from` path or the pattern, for messages.
    pub fn label(&self) -> &str {
        self.from
            .as_deref()
            .or(self.pattern.as_deref())
            .unwrap_or_default()
    }

    pub fn target(&self) -> Target {
        Target {
            site: self.site.clone(),
            to: self.to.clone(),
            append_rest: false,
            status: self.status,
        }
    }
}

impl Section {
    pub fn target(&self) -> Target {
        Target {
            site: self.site.clone(),
            to: self.to.clone(),
            append_rest: self.append_rest,
            status: self.status,
        }
    }
}

fn default_status() -> u16 {
    302
}
fn default_cache_minutes() -> u64 {
    60
}
fn default_admin_path() -> String {
    "/__admin".into()
}
fn default_root() -> String {
    ".".into()
}
fn default_uri_path() -> String {
    "uri".into()
}

fn default_cache_dir() -> String {
    "cache".into()
}
fn default_true() -> bool {
    true
}
fn default_host_prefix() -> String {
    "/_h".into()
}
fn default_to() -> String {
    "/".into()
}

pub fn is_absolute(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        Self::parse(&text).map_err(|e| format!("invalid config {}: {e}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let mut config: Config = serde_json::from_str(text).map_err(|e| e.to_string())?;
        config.validate()?;
        Ok(config)
    }

    /// How long a site's feed stays fresh. `None` (a cache time of 0) means
    /// it is kept until refreshed through the admin endpoint.
    pub fn cache_time(&self, site: &Site) -> Option<std::time::Duration> {
        match site.cache_minutes.unwrap_or(self.cache_minutes) {
            0 => None,
            minutes => Some(std::time::Duration::from_secs(minutes * 60)),
        }
    }

    pub fn site(&self, name: &str) -> Option<&Site> {
        self.sites.iter().find(|s| s.name == name)
    }

    /// Language for a (lower-cased, port-less) host, if any pattern matches.
    pub fn language_for(&self, host: &str) -> Option<&str> {
        self.languages
            .iter()
            .flat_map(|(lang, patterns)| patterns.iter().map(move |p| (lang, p)))
            .filter(|(_, p)| {
                host == p.as_str()
                    || host
                        .strip_prefix(p.as_str())
                        .is_some_and(|rest| rest.starts_with('.'))
            })
            // The most specific (longest) pattern wins.
            .max_by_key(|(_, p)| p.len())
            .map(|(lang, _)| lang.as_str())
    }

    fn validate(&mut self) -> Result<(), String> {
        if self.sites.is_empty() {
            return Err("config needs at least one site".into());
        }
        let mut names = HashSet::new();
        for site in &mut self.sites {
            let name_ok = !site.name.is_empty()
                && site
                    .name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            // `all` would clash with `sites=all`.
            if !name_ok || site.name == "all" {
                return Err(format!(
                    "site name '{}' must use only letters, digits, '-' and '_', and not be 'all'",
                    site.name
                ));
            }
            let item_name = site.item_name.as_deref().unwrap_or_default();
            if site.feed_type == FeedType::Xml && (item_name.is_empty() || site.uri_path == ".") {
                return Err(format!(
                    "site '{}': an xml feed needs item_name (the element wrapping each page) \
                     and uri_path (the element holding its address)",
                    site.name
                ));
            }
            if site.feed_type != FeedType::Xml && site.item_name.is_some() {
                return Err(format!(
                    "site '{}': item_name only applies to \"format\": \"xml\"",
                    site.name
                ));
            }
            if site.uri_path.is_empty() || site.root.is_empty() {
                return Err(format!(
                    "site '{}': uri_path and root cannot be empty (use \".\")",
                    site.name
                ));
            }
            for rule in &site.rules {
                let at = format!("site '{}' rule '{}'", site.name, rule.label());
                let field = rule.field.as_deref().map(|f| f.trim_matches('.'));
                match (field, &rule.value) {
                    (None, None) if rule.path_pattern.is_some() => {}
                    (Some(f), Some(_)) if !f.is_empty() => {}
                    _ => {
                        return Err(format!(
                            "site '{}': a rule needs field and value, a path_pattern, or both",
                            site.name
                        ));
                    }
                }
                if rule.field.is_some() && site.feed_type != FeedType::Json {
                    return Err(format!("{at}: testing a field needs a JSON feed"));
                }
                if let Some(pattern) = &rule.path_pattern {
                    "".pattern_match_result(pattern, true)
                        .map_err(|e| format!("{at}: path_pattern is not a valid regex: {e}"))?;
                    // `to` is a replacement here, so the usual path check
                    // does not apply; it still needs somewhere to point.
                    if rule.site.is_none() && !is_absolute(&rule.to) {
                        return Err(format!("{at}: 'site' is required unless 'to' is a URL"));
                    }
                }
            }
            if site.feed_type != FeedType::Json && site.id_path().is_some() {
                return Err(format!(
                    "site '{}': id_path and id_pattern need a JSON feed",
                    site.name
                ));
            }
            match (site.id_path(), site.id_pattern()) {
                (None, None) => {}
                (Some(_), Some(pattern)) => {
                    "".pattern_match_result(pattern, true).map_err(|e| {
                        format!("site '{}': id_pattern is not a valid regex: {e}", site.name)
                    })?;
                }
                _ => {
                    return Err(format!(
                        "site '{}': id_path and id_pattern must be given together",
                        site.name
                    ));
                }
            }
            if !names.insert(site.name.clone()) {
                return Err(format!("duplicate site name '{}'", site.name));
            }
            check_base(&site.base_url, &site.name)?;
            site.base_url = site.base_url.trim_end_matches('/').to_string();
            for url in site.lang_base_urls.values_mut() {
                check_base(url, &site.name)?;
                *url = url.trim_end_matches('/').to_string();
            }
            check_status(site.status)?;
        }
        check_status(Some(self.default_status))?;
        // People write paths with and without the leading slash and mean the
        // same thing, so every path in the config is accepted either way.
        self.admin_path = self.admin_path.trim_end_matches('/').to_string();
        if self.admin_path.trim_matches('/').is_empty() {
            return Err("admin_path must name a folder, e.g. '/__admin'".into());
        }
        with_slash(&mut self.admin_path);
        self.host_prefix = self.host_prefix.trim_end_matches('/').to_string();
        if !self.host_prefix.is_empty() {
            with_slash(&mut self.host_prefix);
        }
        for alias in &mut self.aliases {
            with_slash(&mut alias.to);
        }
        let mut replaced = std::collections::HashSet::new();
        for r in &mut self.replacements {
            let label = format!("replacement '{}' on site '{}'", r.from, r.site);
            match self.sites.iter().find(|s| s.name == r.site) {
                None => return Err(format!("{label}: unknown site")),
                Some(site) if site.feed_url.is_none() => {
                    return Err(format!("{label}: the site has no feed to correct"));
                }
                Some(_) => {}
            }
            if r.from.trim_matches('/').is_empty() || r.to.trim().is_empty() {
                return Err(format!("{label}: 'from' and 'to' must both name a path"));
            }
            if r.to.contains("://") {
                return Err(format!("{label}: 'to' must be a path on the same site"));
            }
            with_slash(&mut r.from);
            with_slash(&mut r.to);
            if !replaced.insert((r.site.clone(), crate::feed::normalise(&r.from))) {
                return Err(format!("{label}: listed more than once"));
            }
        }
        for section in &mut self.sections {
            with_slash(&mut section.to);
        }
        with_slash(&mut self.fallback.to);
        for site in &mut self.sites {
            // With a path_pattern, `to` is a replacement, not a path.
            for rule in site.rules.iter_mut().filter(|r| r.path_pattern.is_none()) {
                with_slash(&mut rule.to);
            }
        }
        for patterns in self.languages.values_mut() {
            for p in patterns {
                *p = p.to_lowercase();
            }
        }

        let targets = self
            .aliases
            .iter()
            .map(|a| (format!("alias '{}'", a.label()), a.target()))
            .chain(
                self.sections
                    .iter()
                    .map(|s| (format!("section '{}'", s.prefix), s.target())),
            )
            .chain(self.sites.iter().flat_map(|site| {
                let plain = site.rules.iter().filter(|r| r.path_pattern.is_none());
                plain.map(move |r| {
                    let label = format!("site '{}' rule '{}'", site.name, r.label());
                    (label, r.target())
                })
            }))
            .chain(std::iter::once((
                "fallback".to_string(),
                self.fallback.clone(),
            )));
        for site in &self.sites {
            for rule in site.rules.iter().filter(|r| r.path_pattern.is_some()) {
                if let Some(name) = rule.site.as_ref().filter(|n| !names.contains(*n)) {
                    return Err(format!(
                        "site '{}' rule '{}': unknown site '{name}'",
                        site.name,
                        rule.label()
                    ));
                }
                check_status(rule.status)?;
            }
        }
        for (label, target) in targets {
            check_status(target.status)?;
            if is_absolute(&target.to) {
                continue;
            }
            match &target.site {
                Some(name) if names.contains(name) => {}
                Some(name) => return Err(format!("{label}: unknown site '{name}'")),
                None => return Err(format!("{label}: 'site' is required when 'to' is a path")),
            }
        }
        for alias in &self.aliases {
            match (&alias.from, &alias.pattern) {
                (Some(_), None) => {}
                // Compiling here also primes string-patterns' regex cache.
                (None, Some(pattern)) => {
                    "".pattern_match_result(pattern, true).map_err(|e| {
                        format!("alias pattern '{pattern}' is not a valid regex: {e}")
                    })?;
                }
                _ => {
                    return Err(format!(
                        "alias to '{}': give exactly one of 'from' or 'pattern'",
                        alias.to
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Give a path its leading slash; absolute URLs are left alone.
fn with_slash(path: &mut String) {
    if !is_absolute(path) && !path.starts_with('/') {
        path.insert(0, '/');
    }
}

fn check_base(url: &str, site: &str) -> Result<(), String> {
    if is_absolute(url) {
        Ok(())
    } else {
        Err(format!(
            "site '{site}': '{url}' must start with http:// or https://"
        ))
    }
}

fn check_status(status: Option<u16>) -> Result<(), String> {
    match status {
        None | Some(301 | 302 | 303 | 307 | 308) => Ok(()),
        Some(other) => Err(format!(
            "status {other} is not a redirect (use 301, 302, 303, 307 or 308)"
        )),
    }
}
