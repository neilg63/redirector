# Setting up the Cloudflare redirect

This is for whoever manages the Cloudflare account of the **old** domain
(`ircwash.org` in the examples). The aim is to send every request for the old
site to the redirector at `new.riva.org`, keeping the path, the query string
and the subdomain, so the redirector can choose the best new address.

```
https://fr.ircwash.org/news/some-story?page=2
        │
        ▼  Cloudflare (this guide)
https://new.riva.org/_h/fr/news/some-story?page=2
        │
        ▼  redirector
https://www.riva.org/fr/journal/some-story        (or the archive)
```

## Before you start

- `new.riva.org` must already point at the redirector and answer over HTTPS.
  Check with `https://new.riva.org/__admin/health` (or ask the developer if
  that address is restricted).
- Every old hostname that should redirect (`ircwash.org`, `www`, `fr`, …)
  needs a DNS record in Cloudflare that is **Proxied** (orange cloud). A
  "DNS only" record bypasses Cloudflare, so no redirect happens. A wildcard
  record (`*`) covers all subdomains at once.

## The two rules

In the Cloudflare dashboard open the old domain, then
**Rules → Redirect Rules → Create rule** (a "Single Redirect"). Create two
rules, both using the **Wildcard pattern** option.

### 1. Subdomains

| Setting | Value |
|---|---|
| Rule name | Old site subdomains to redirector |
| Request URL | `https://*.ircwash.org/*` |
| Target URL | `https://new.riva.org/_h/${1}/${2}` |
| Status code | `302` while testing, `301` once it is right |
| Preserve query string | ticked |

`${1}` is the subdomain and `${2}` the path. The `/_h/` marker tells the
redirector that the next part is the original subdomain; without it the
language of `fr.ircwash.org` would be lost.

### 2. The bare domain

| Setting | Value |
|---|---|
| Rule name | Old site bare domain to redirector |
| Request URL | `https://ircwash.org/*` |
| Target URL | `https://new.riva.org/${1}` |
| Status code | same as rule 1 |
| Preserve query string | ticked |

The first rule does not match `ircwash.org` itself, because there is no
subdomain for the `*.` to match, so it needs this rule of its own.

### Plain `http://` requests

The patterns above match `https://` only. Either turn on
**SSL/TLS → Edge Certificates → Always Use HTTPS** for the old domain, so
`http://` requests are upgraded first, or add two more rules with
`http://` in the Request URL and the same targets.

## Checking it

Use `curl -I`, which shows the redirect without following it:

```bash
curl -I 'https://fr.ircwash.org/news/some-story?page=2'
```

The `location:` line should read
`https://new.riva.org/_h/fr/news/some-story?page=2`. Then check the whole
chain:

```bash
curl -IL 'https://fr.ircwash.org/news/some-story?page=2'
```

This should show two redirects and end on a page of the new site or the
archive. The redirector's own reply carries an `x-redirect-match` header
saying which rule chose the destination.

Also try the bare domain, `www`, the home page (`https://fr.ircwash.org/`)
and an address with a query string.

## Notes

- Start with status `302`. Browsers and search engines remember a `301`
  for a long time, so switch only when the redirects are known to be right.
- If the redirect does not happen, check that the DNS record is proxied,
  that no Page Rule or other redirect for the domain runs first, and that
  the rule is enabled.
- Addresses under `/_h/` and `/__admin/` on `new.riva.org` are reserved for
  the redirector. Everything else is treated as a path of the old site.
- Cloudflare's menu names change from time to time. If the labels differ,
  look for "Redirect Rules" or "Single Redirects" under Rules.
