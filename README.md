[![mirror](https://img.shields.io/badge/mirror-github-blue)](https://github.com/neilg63/redirector)
[![crates.io](https://img.shields.io/crates/v/redirector.svg)](https://crates.io/crates/redirector)
[![docs.rs](https://img.shields.io/badge/docs.rs-readme-blue)](https://docs.rs/crate/redirector/latest)

# redirector

A small axum service for site and domain migrations. Its only job is to send
visitors of a retired site to the best matching URL on the site, or sites,
that replace it: a rebuilt site, an archive copy, or both.

It works from lists of the pages that really exist on the new sites (JSON
feeds, sitemaps or RSS), so most old addresses find their new home without
anyone writing a rule, and a config file of aliases, patterns and sections
covers the rest.

## Where it sits

Old addresses have to reach the service somehow. Either way works:

- **Directly.** Point the old domain's DNS at the server running the
  redirector (behind nginx or another proxy for TLS). It then answers for
  the old host names themselves and sees the original `Host` header, so
  language subdomains need no extra setup.
- **Through a forwarding redirect.** Where the old domain cannot be pointed
  at your server, have whatever controls it (a CDN or DNS provider's
  redirect rule, or the old web server) redirect every request, path
  intact, to a host you run the redirector on, such as
  `go.newsite.example`. [docs/cloudflare.md](docs/cloudflare.md) shows this
  with Cloudflare.

## How a destination is chosen

Every request is answered with a redirect chosen from:

1. **override rules** – aliases and sections marked `"override": true`
2. **site feeds** – an exact match in the list of paths that exist on each
   target site, tried in the order the sites are configured. A **feed rule**
   of that site may then send the page elsewhere, by the value of one of
   its feed fields. **Replacements** in the config correct single feed
   entries and come before what the feed says
3. **aliases** – exact old paths, then regular expressions, each with a
   hand-picked destination
4. **best prefix** – either the nearest parent of the path that a feed lists
   (`/resources/unmatched-title-slug` → `/resources`) or a configured
   **section**. The longest prefix wins; a section wins a tie.
5. **fallback** – everything else

So by default the feeds decide, and the config file only fills the gaps. Mark
a rule `override` to make it win over the feeds.

Paths are compared without regard to case, leading, trailing or doubled
slashes, or percent encoding: `/News/2024/Title/` and `news/2024/title` are
the same path. That holds for the config too – `from`, `prefix`, `to` and
patterns may be written with or without the leading slash. The destination uses the path exactly as the feed spells it.

## Running

Install the binary from crates.io, or build it from a checkout:

```bash
cargo install redirector
```

Copy `config.example.json` to `config.json`, edit it for your sites, and
start the service in the same directory:

```bash
redirector
```

From a checkout, `cargo run --release` does the same.

Where the service listens and which config it reads come from environment
variables, which may be kept in a `.env` file in the directory the service
is started in (copy `.env.example`):

| Variable | Default | Meaning |
|---|---|---|
| `HOST` | `0.0.0.0` | address to listen on (`127.0.0.1` behind a proxy on the same machine) |
| `PORT` | `8888` | port to listen on |
| `CONFIG_PATH` | `config.json` | the JSON config; a relative path is taken from the directory the service is started in |
| `ADMIN_TOKEN` | – | optional token for the admin endpoints, see below |

Variables set in the real environment win over `.env`, and a config path
given on the command line wins over `CONFIG_PATH`. The resolved config path
is logged at start-up. Set `RUST_LOG=warn` to silence the per-redirect log
line.

## Feed caching and refreshing

Each feed is kept in memory and on disk (`cache_dir`) for `cache_minutes`,
set globally and optionally per site. Once a minute the service checks for
feeds past their cache time and fetches only those. A restart reuses the copy
on disk if it is still within its cache time, so restarting does not hammer
the source sites. `"cache_minutes": 0` keeps a feed until it is refreshed on
demand.

A feed that cannot be fetched, or comes back unusable, leaves the previous
copy in service and is tried again a minute later.

To fetch feeds immediately, whatever their age:

```bash
curl 'http://localhost:8888/__admin/refresh-feeds?sites=all'
```

```bash
curl 'http://localhost:8888/__admin/refresh-feeds?sites=live,archive'
```

`sites` is `all` or a comma-separated list of site names (semicolons and
spaces also separate). The
response lists each requested feed with `outcome` (`refreshed`, `failed` or
`no_feed`), its number of paths and any error. It is 200 when every requested
feed was fetched, 502 when one failed and 400 for an unknown site name. This
is what a CMS should call after publishing or moving content – from a save
hook, an admin button or cron.

The config file is also re-read every minute and on every refresh call, so
aliases and sections can be edited without a restart (`admin_path` and the
environment variables need one).

### Restricting the admin endpoints

All admin endpoints live under `admin_path` (default `/__admin`), so a proxy can
limit them in one place:

```nginx
location /__admin/ {
    allow 203.0.113.10;   # the CMS server
    deny all;
    proxy_pass http://127.0.0.1:8888;
}
```

For a caller without a fixed address, set the `ADMIN_TOKEN` environment
variable. `refresh-feeds`, `config` and `source-paths` then
require the same value as an `Authorization: Bearer <token>` header or a
`token=` query parameter.

## Checking a redirect

```bash
curl -sI 'http://localhost:8888/news/some-story' -H 'Host: fr.oldsite.example'
```

Each redirect carries an `x-redirect-match` header naming what matched
(`alias:/x`, `feed:live`, `rule:archive:type=biblio`, `parent:live`, `section:/news`, `fallback`).

- `GET /__admin/resolve?url=https://fr.oldsite.example/news/x` – JSON showing
  where an old URL would go, without redirecting. `url` may be a bare path,
  with an optional `host=` parameter.
- `GET /__admin/health` – feed sizes, ages and cache times.
- `GET /__admin/config` – the configuration in service, with every default
  filled in and paths normalised.
- `GET /__admin/source-paths/<site>` – every page that site's feed lists,
  e.g. `/__admin/source-paths/archive`:

  ```json
  {
    "site": "archive",
    "base_url": "https://archive.example.org",
    "total": 30172,
    "count": 30172,
    "pages": [
      { "uri": "/news", "nid": "26", "type": "base" }
    ]
  }
  ```

  `uri` is the path the redirector keeps and passes on, with the site's
  address stripped; add it to `base_url` for the full address. The other
  fields are the source feed's own, untouched, except that the field the
  address came from (`uri_path`) is not repeated. An XML feed has only
  `uri`. Use it to see what a feed offers before writing rules. `q=` keeps
  pages whose path contains the text, and `offset=` and `limit=` page
  through the list; `total` counts the matches, `count` the pages returned.
  The list is the store the redirector itself works from: each feed is
  normalised once, when it is loaded, into items of a `uri` (the path
  without its site) and the source's other fields.

Any other address under `admin_path` answers 404 rather than redirecting.

A site cannot be named `all`.

## Language subdomains

An old site often keeps each language on its own host name
(`fr.oldsite.example`). The service learns the original host from, in order:

1. a path prefix: `/_h/<host>/<old path>` (`host_prefix`, default `/_h`)
2. the `X-Forwarded-Host` header
3. the `Host` header

Which of these arrives depends on how old addresses reach the service:

| Set-up | What the service sees |
| --- | --- |
| The old domain's DNS points at the service | `Host: fr.oldsite.example` (or `X-Forwarded-Host` behind a proxy) |
| A forwarding redirect to `https://go.newsite.example/_h/<subdomain>/<path>` | prefix `/_h/fr/...` |
| A forwarding redirect to `https://<subdomain>.go.newsite.example/<path>` (needs wildcard DNS and TLS) | `Host: fr.go.newsite.example` |
| A forwarding redirect to `https://go.newsite.example/<path>` for every host | nothing – the language is lost |

A forwarding redirect makes the browser ask a different host, so the
original host name survives only if the redirect writes it into the new
address; that is what the `/_h/` prefix is for. Behind a proxy, make sure it
passes the host on (`proxy_set_header Host $host;` in nginx).

`languages` maps a language code to host patterns. A pattern matches a host
that equals it or starts with it followed by a dot, so `"fr"` covers
`fr.oldsite.example`, `fr.go.newsite.example` and the bare `fr` of a `/_h/fr/`
prefix.
`default_language` names the language served at a site's unprefixed URLs.

How a language changes the destination is set per site:

- `"lang_style": "path_prefix"` – `https://site/fr/path`. The feed is expected
  to list translated pages as `/fr/...`. When there is no translation, the
  untranslated page is used.
- `"lang_style": "subdomain"` – `https://fr.site/path`.
- `"lang_style": "none"` (default) – one set of URLs for all languages.
- `"lang_base_urls": { "fr": "https://fr.archive.example.org" }` – an explicit
  base per language, taking precedence over `lang_style`.

## Config

See [config.json](config.json). Unknown keys are rejected, so a typo stops the
service at start-up (or keeps the previous config on a reload).

| Key | Default | Meaning |
| --- | --- | --- |
| `default_status` | `302` | redirect status when the rule and site set none |
| `cache_minutes` | `60` | how long feeds are kept; `0` = until refreshed on demand |
| `admin_path` | `/__admin` | prefix of the admin endpoints |
| `cache_dir` | `cache` | where the last good feeds are kept |
| `keep_query` | `true` | carry the query string over when the old path is kept |
| `cache_max_age` | – | adds `Cache-Control: max-age=<n>` to redirects |
| `host_prefix` | `/_h` | original-host path prefix; `""` disables it |
| `default_language`, `languages` | – | see above |
| `sites` | required | target sites, in feed-matching order |
| `replacements` | `[]` | corrections to a site's feed, see [Feed replacements](#feed-replacements) |
| `aliases`, `sections` | `[]` | hand-written rules |
| `fallback` | required | target for everything unmatched |

**Site**: `name` (letters, digits, `-` and `_`), `base_url`, optional
`feed_url`, `format`, `item_name`, `root`, `uri_path`, `strip_base_url`, `cache_minutes` (see
[Feeds](#feeds)), `id_path`, `id_pattern` (see
[Old URLs that use ids](#old-urls-that-use-ids)), `rules` (see
[Feed rules](#feed-rules)), `lang_style`,
`lang_base_urls`, `status` and `match_parents` (default `true`; set `false` to
stop unmatched paths going to their nearest parent on this site).

**Alias**: `from` (exact old path) or `pattern` (regular expression), `to`,
optional `site`, `lang`, `status` and `override` (apply even when a feed lists
the path).

**Section**: `prefix`, `to`, optional `site`, `lang`, `status`,
`append_rest` (append what follows the prefix to `to`) and `override` (apply
before the feeds, so the whole section moves even where a feed still lists
the old path).

**Fallback**: `to`, optional `site`, `status`, `append_rest` (append the whole
old path, so files and other unlisted URLs still reach the archive).

`to` is either a path on `site` or an absolute URL, which is used as written.
A path target is localised for the visitor's language according to the site's
`lang_style`. A rule with `lang` applies only to that language and beats an
otherwise equal rule without one. Status must be 301, 302, 303, 307 or 308.

Prefer 302 for destinations that will change as content migrates: browsers
cache 301s indefinitely.

### Regular expressions

An alias may give a `pattern` instead of `from`:

```json
{ "pattern": "^/blog/(\\d{4})/([^/]+)$", "site": "live", "to": "/journal/$1-$2" },
{ "pattern": "^/(taxonomy|tags)/", "site": "live", "to": "/resources", "override": true },
{ "pattern": "/print$", "to": "https://www.example.org/printing" }
```

- The pattern uses the syntax of the [regex](https://docs.rs/regex) crate, by
  way of [string-patterns](https://crates.io/crates/string-patterns), which
  compiles each pattern once and reuses it for every request.
- It is matched, ignoring case, against the old path after decoding and
  lower-casing, without its trailing slash, host prefix or query string –
  `/Blog/2015/Mon-Titre/` is seen as `/blog/2015/mon-titre`.
- The leading slash is optional: `^/blog/` and `^blog/` both match
  `/blog/...`.
- It matches anywhere in the path unless anchored with `^` and `$`.
- `to` may use capture groups: `$1`, `$2`, or `${name}` for `(?<name>...)`.
  Write `${1}` when a letter, digit or underscore follows, and `$$` for a
  literal dollar sign.
- An exact `from` alias beats a pattern. Patterns are tried in the order they
  appear in the file and the first match wins, so put specific ones first.
- With `"override": true` a pattern is applied before the feeds, which makes
  it the regular-expression form of an override section. Without it, the
  pattern only catches paths that no feed lists.
- An invalid pattern is reported when the config is loaded.
- Remember JSON needs backslashes doubled: `\\d` for the regex `\d`.

### Feeds

A feed is whatever list of pages the target site can provide. The service
adapts to the feed, not the other way round: `format` says what kind of
document it is, and for JSON and plain XML the names of its fields are set
per site.

| `format` | Reads |
| --- | --- |
| `json` (default) | a JSON list, located and read with the keys below |
| `sitemap` | a sitemaps.org file: the `<loc>` of every `<url>` |
| `rss` | RSS 2.0 (`<item><link>`) or Atom (`<entry><link href>`) |
| `xml` | any other XML, with element names you give |

A sitemap is usually the best choice when a site cannot produce a custom
feed, because it lists the whole site. RSS and Atom feeds normally hold only
the most recent items, so most old URLs will not be found in them.

#### JSON

| Key | Default | Meaning |
| --- | --- | --- |
| `root` | `.` | where the list is: `.` for the document itself, `pages` for a list under that key |
| `uri_path` | `uri` | key of each entry holding the page's address; `.` when the entries are plain strings |
| `strip_base_url` | `false` | the address is a full URL: keep only its path |
| `id_path` | – | key holding the page's id on the old site; see below |

A leading dot is optional (`.pages` is `pages`) and further dots go deeper:
`"root": "data.pages"`, `"uri_path": "path.alias"`. Other keys are ignored, as
is any query string on an address.

| Feed | Settings |
| --- | --- |
| `[{ "uri": "/people/x" }]` | the defaults |
| `[{ "url": "https://old.example.org/news" }]` | `"uri_path": "url", "strip_base_url": true` |
| `{ "pages": [{ "link": "/a" }] }` | `"root": "pages", "uri_path": "link"` |
| `{ "data": { "urls": ["https://x.org/a"] } }` | `"root": "data.urls", "uri_path": ".", "strip_base_url": true` |

Any host is stripped, not just the site's `base_url`, so a feed can keep its
original host after the site moves. A feed of full URLs without
`strip_base_url` is refused, with a message saying so.

#### XML

`sitemap` and `rss` need no further settings. For `xml`, `item_name` names
the element that wraps each page and `uri_path` the element inside it that
holds the address. A sitemap spelt out this way would be:

```json
{ "format": "xml", "item_name": "url", "uri_path": "loc" }
```

and a home-grown feed might need:

```json
{ "format": "xml", "item_name": "page", "uri_path": "address" }
```

which reads every `<page>…<address>https://x.org/docs/a</address>…</page>`, wherever
it sits in the document. Namespace prefixes are ignored. Hosts are always
stripped from XML feeds. A sitemap *index* is refused: use one of the sitemaps
it lists. XML feeds carry no page ids, so `id_path` needs a JSON feed.

### Feed rules

A site's `rules` redirect pages found in its feed by the value of any other
field of the entry, or by the shape of their path. Given archive entries such as

```json
{ "nid": "21454", "type": "biblio", "url": "https://archive.example.org/resources/some-document" }
```

this sends every archived document record to the new site's document search:

```json
{
  "name": "archive",
  "rules": [
    { "field": "type", "value": "biblio", "site": "live", "to": "/resources" }
  ]
}
```

- `field` is any key of the feed entry (dots reach into nested objects);
  `value` is compared ignoring case. Numbers and booleans are compared as
  text, and a list matches if any of its values does.
- `to` is a path on `site` or an absolute URL, as for aliases; `status` is
  optional.
- Rules are tried in order and the first that fits applies. Entries that fit
  none go to their own page as usual.
- A rule acts only on old URLs that this site's feed lists (by path or by
  id). A page that an earlier site also lists goes there instead, so content
  already migrated keeps its exact match.

#### Rewriting the path

A rule can instead (or also) test the page's path with a regular expression
and build the destination from what it captures:

```json
{
  "name": "archive",
  "rules": [
    { "path_pattern": "^(fr|es|pt)/(.*)$", "site": "live", "to": "$2?lang=$1" }
  ]
}
```

An archive page `/fr/actualites/titre` then goes to
`https://www.newsite.example/actualites/titre?lang=fr`.

- `path_pattern` is tested, ignoring case, against the path as the feed
  spells it, without its leading slash (`fr/actualites/titre`) and, if that
  does not match, with it. So `^fr/` and `^/fr/` both work.
- The part of the path the pattern matches is replaced by `to`, where `$1`,
  `$2` are its capture groups; anything it does not match is kept. So
  `"^docs/"` with `"to": "library/"` only swaps the first segment, while a
  pattern anchored with `^` and `$` replaces the whole path.
- Beware a lazy group at the end of a pattern: `(.*?)` with nothing after it
  matches nothing, so `"^(fr|es)/(.*?)"` leaves the rest of the path behind
  the replacement. Write `(.*)$`.
- The result is a path (and optional query string) on `site`, or an absolute
  URL if `to` begins with one: `"to": "https://docs.example.org/$1"`.
- With `field` and `value` as well, both tests must pass.
- Path rules work with any feed format. Rules that test a `field` need a
  JSON feed, since XML feeds carry no other fields.

### Feed replacements

A feed is not always right. A CMS may list a translated page by an internal
address such as `/node/21493` when the page really lives at a readable
path, or the site may have been reorganised since the feed was designed.
`replacements` corrects single entries of one site's feed without touching
the feed itself:

```json
"replacements": [
  { "site": "archive", "from": "/node/21493", "to": "/fr/journal/un-outil-pour-chiffrer" }
]
```

This says: the page the `archive` feed lists at `/node/21493` is really at
`/fr/journal/un-outil-pour-chiffrer` on that site. From then on

- a request for `/node/21493` goes to the corrected path;
- so does a request for the corrected path itself, including
  `fr.old.org/journal/un-outil-pour-chiffrer` when the site's `lang_style`
  is `path_prefix`;
- so does a request that finds the page by its id (see below);
- the site's feed rules no longer apply to that page.

A replacement takes precedence over what the feed says, and works even when
the feed does not list `from` at all, so it can also add a page the feed
misses. `to` is always a path on the same site; to send an old path to a
different site, use an alias with `"override": true`. Sites are still tried
in config order, so an earlier site whose feed lists the same path wins.

Replacements are read with the rest of the config, so an edit takes effect
within a minute without fetching the feed again. In
`/__admin/source-paths/<site>` a corrected page shows its new `uri` and the
feed's own path as `replaced_from`.

### Old URLs that use ids

Many systems also answer at an address built from a page's id – `/node/12`,
`/?p=12`, `/page.aspx?id=12`. If the target site kept those ids and its feed
lists them, such URLs can be sent to the page's real path:

```json
{
  "name": "archive",
  "id_path": "ref",
  "id_pattern": "^/(?:item/|page\\.aspx\\?id=)(\\d+)$"
}
```

- `id_path` is the feed key holding each page's id (dots reach into nested
  objects, as for `uri_path`).
- `id_pattern` is a regular expression whose first capture group is the id. It
  is tried against the old path and, when the request has a query string,
  against `path?query`. Matching ignores case.
- The two go together. They only make sense for a site whose ids are those of
  the old site – normally a mirror of it, not a rebuilt site.

For a Drupal site whose feed gives each node id as `nid`:

```json
{ "id_path": "nid", "id_pattern": "^/node/(\\d+)$" }
```

Nothing in the service is specific to a CMS: feeds, ids, languages, aliases
and sections are all described by the config.

## Licence

Licensed under either of

- Apache License, Version 2.0 ([LICENCE-APACHE](LICENCE-APACHE) or <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT licence ([LICENCE-MIT](LICENCE-MIT) or <https://opensource.org/licenses/MIT>)

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion
in this work, as defined in the Apache-2.0 licence, shall be dual licensed as above, without
any additional terms or conditions.
