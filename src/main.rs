//! Redirects visitors of a retired site to the best matching URL on the
//! sites that replace it. See README.md.

mod config;
mod feed;
mod resolver;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, UNIX_EPOCH};

use axum::extract::{Path, Query, State};
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, HOST, LOCATION};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use to_segments::{ToSegments, ToSegmentsFromChars};

use config::{Config, Site};
use feed::FeedIndex;
use resolver::Snapshot;

struct App {
    config_path: PathBuf,
    client: reqwest::Client,
    snapshot: RwLock<Arc<Snapshot>>,
    /// When set (ADMIN_TOKEN), refresh-feeds requires it.
    admin_token: Option<String>,
    /// Held for the length of a refresh, so two never overlap.
    refreshing: tokio::sync::Mutex<()>,
}

/// What happened to one site's feed during a refresh.
#[derive(Debug, Serialize)]
struct FeedReport {
    site: String,
    /// `refreshed`, `cached` (still fresh), `failed` or `no_feed`.
    outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    paths: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Which feeds a refresh must fetch even when their cached copy is fresh.
enum Force<'a> {
    None,
    All,
    Sites(&'a [String]),
}

impl Force<'_> {
    fn includes(&self, site: &str) -> bool {
        match self {
            Force::None => false,
            Force::All => true,
            Force::Sites(names) => names.iter().any(|n| n == site),
        }
    }
}

fn is_fresh(index: &FeedIndex, config: &Config, site: &Site) -> bool {
    match config.cache_time(site) {
        // Kept until refreshed on demand.
        None => true,
        Some(limit) => index.loaded_at.elapsed().is_ok_and(|age| age < limit),
    }
}

impl App {
    /// With an admin token set, is this request carrying it (as a Bearer
    /// header or `token=` parameter)? Without one, everything is allowed.
    fn allows(&self, headers: &HeaderMap, token_param: Option<&str>) -> bool {
        let Some(expected) = &self.admin_token else {
            return true;
        };
        let bearer = headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        bearer.or(token_param) == Some(expected.as_str())
    }

    fn snapshot(&self) -> Arc<Snapshot> {
        self.snapshot.read().expect("snapshot lock").clone()
    }

    /// Re-read the config, fetch the feeds that are stale or forced, and swap
    /// the snapshot. Anything that fails keeps what was in service before.
    async fn refresh(&self, force: Force<'_>) -> Vec<FeedReport> {
        let _guard = self.refreshing.lock().await;
        let current = self.snapshot();
        let config = match Config::load(&self.config_path) {
            Ok(config) => config,
            Err(e) => {
                tracing::error!("keeping the previous config: {e}");
                current.config.clone()
            }
        };
        let (feeds, reports) = load_feeds(&self.client, &config, Some(&current), &force).await;
        *self.snapshot.write().expect("snapshot lock") = Arc::new(Snapshot::new(config, feeds));
        reports
    }
}

/// Build the feed index of every site. A feed is fetched when forced, or when
/// neither the index in service nor the copy on disk is within the site's
/// cache time. A failed fetch falls back to whichever old copy exists.
async fn load_feeds(
    client: &reqwest::Client,
    config: &Config,
    current: Option<&Snapshot>,
    force: &Force<'_>,
) -> (HashMap<String, Arc<FeedIndex>>, Vec<FeedReport>) {
    let mut feeds = HashMap::new();
    let mut reports = Vec::new();
    for site in &config.sites {
        let mut report = FeedReport {
            site: site.name.clone(),
            outcome: "no_feed",
            paths: None,
            error: None,
        };
        if site.feed_url.is_none() {
            reports.push(report);
            continue;
        }
        // The index in service is only reusable if it was read the same way.
        let mut old = current.and_then(|snap| {
            let was = snap.config.site(&site.name)?;
            let same = was.feed_url == site.feed_url && was.feed_format() == site.feed_format();
            same.then(|| snap.feeds.get(&site.name).cloned()).flatten()
        });
        if old.is_none() {
            old = feed::load_cached(&config.cache_dir, site)
                .await
                .map(Arc::new);
        }
        let fresh = old
            .as_ref()
            .is_some_and(|index| is_fresh(index, config, site));

        let index = if fresh && !force.includes(&site.name) {
            report.outcome = "cached";
            old
        } else {
            match feed::fetch(client, &config.cache_dir, site).await {
                Ok(index) => {
                    tracing::info!(site = %site.name, paths = index.len(), "feed fetched");
                    report.outcome = "refreshed";
                    Some(Arc::new(index))
                }
                Err(e) => {
                    tracing::warn!(site = %site.name, "feed fetch failed: {e}");
                    report.outcome = "failed";
                    report.error = Some(e);
                    old
                }
            }
        };
        match index {
            Some(index) => {
                report.paths = Some(index.len());
                feeds.insert(site.name.clone(), index);
            }
            None => {
                tracing::error!(site = %site.name, "no feed available; site matches only by rules")
            }
        }
        reports.push(report);
    }
    (feeds, reports)
}

fn request_host(headers: &HeaderMap, uri: &Uri) -> String {
    headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(HOST))
        .and_then(|v| v.to_str().ok())
        // A proxy chain may list several hosts; the first is the visitor's.
        .map(|v| v.to_head(",").trim().to_string())
        .or_else(|| uri.host().map(str::to_string))
        .unwrap_or_default()
}

async fn redirect(State(app): State<Arc<App>>, headers: HeaderMap, uri: Uri) -> Response {
    let snapshot = app.snapshot();
    // The admin folder is the service's own: a mistyped admin address gets a
    // 404, not a redirect.
    let admin = snapshot.config.admin_path.as_str();
    if let Some(rest) = uri.path().strip_prefix(admin)
        && (rest.is_empty() || rest.starts_with('/'))
    {
        let body = json!({ "error": "no such admin endpoint" });
        return (StatusCode::NOT_FOUND, Json(body)).into_response();
    }
    let host = request_host(&headers, &uri);
    let host = host.as_str();
    let found = snapshot.resolve(host, uri.path(), uri.query());
    tracing::info!(host, path = uri.path(), to = %found.url, matched = %found.matched, "redirect");

    let Ok(location) = HeaderValue::from_str(&found.url) else {
        tracing::error!(url = %found.url, "destination is not a valid header value");
        return StatusCode::NOT_FOUND.into_response();
    };
    let status = StatusCode::from_u16(found.status).unwrap_or(StatusCode::FOUND);
    let mut response = (status, [(LOCATION, location)]).into_response();
    let headers = response.headers_mut();
    if let Ok(matched) = HeaderValue::from_str(&found.matched) {
        headers.insert("x-redirect-match", matched);
    }
    if let Some(age) = snapshot.config.cache_max_age
        && let Ok(v) = HeaderValue::from_str(&format!("max-age={age}"))
    {
        headers.insert(CACHE_CONTROL, v);
    }
    response
}

async fn health(State(app): State<Arc<App>>) -> Json<serde_json::Value> {
    let snapshot = app.snapshot();
    let sites: Vec<_> = snapshot
        .config
        .sites
        .iter()
        .map(|site| {
            let feed = snapshot.feeds.get(&site.name);
            json!({
                "name": site.name,
                "base_url": site.base_url,
                "feed_url": site.feed_url,
                "paths": feed.map(|f| f.len()),
                "source": feed.map(|f| f.source),
                "cache_minutes": snapshot.config.cache_time(site).map_or(0, |t| t.as_secs() / 60),
                "age_minutes": feed.and_then(|f| f.loaded_at.elapsed().ok())
                    .map(|age| age.as_secs() / 60),
                "loaded_at": feed.and_then(|f| f.loaded_at.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs()),
            })
        })
        .collect();
    Json(json!({
        "status": "ok",
        "sites": sites,
        "aliases": snapshot.config.aliases.len(),
        "sections": snapshot.config.sections.len(),
    }))
}

#[derive(Deserialize)]
struct ResolveParams {
    /// An old URL (`https://fr.ircwash.org/news/x?y=1`) or just a path.
    url: String,
    /// Host to assume when `url` is only a path.
    #[serde(default)]
    host: Option<String>,
}

/// Shows where an old URL would be sent, without redirecting.
async fn resolve(State(app): State<Arc<App>>, Query(params): Query<ResolveParams>) -> Response {
    let (host, path, query) = if config::is_absolute(&params.url) {
        match reqwest::Url::parse(&params.url) {
            Ok(url) => (
                url.host_str().unwrap_or_default().to_string(),
                url.path().to_string(),
                url.query().map(str::to_string),
            ),
            Err(e) => return (StatusCode::BAD_REQUEST, format!("bad url: {e}")).into_response(),
        }
    } else {
        let (path, query) = params.url.to_head_tail("?");
        (
            params.host.unwrap_or_default(),
            path.unwrap_or_default().to_string(),
            query.map(str::to_string),
        )
    };
    Json(app.snapshot().resolve(&host, &path, query.as_deref())).into_response()
}

/// Characters that may separate site names in `sites=`.
const SITE_SEPARATORS: [char; 3] = [',', ';', ' '];

#[derive(Deserialize)]
struct RefreshParams {
    /// `all`, or a comma-separated list of site names: `live,archive`.
    #[serde(default)]
    sites: Option<String>,
    #[serde(default)]
    token: Option<String>,
}

/// Fetch feeds now, whatever their age, and re-read the config file.
async fn refresh_feeds(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Query(params): Query<RefreshParams>,
) -> Response {
    if !app.allows(&headers, params.token.as_deref()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let wanted = params.sites.unwrap_or_else(|| "all".into());
    // Commas are the documented separator; semicolons and spaces (which is
    // how a `+` in a query string arrives) are accepted too.
    let names = wanted.to_segments_at_any_char(&SITE_SEPARATORS);
    let all = names.is_empty() || names.iter().any(|n| n == "all");

    if !all {
        let snapshot = app.snapshot();
        let known = |n: &String| snapshot.config.site(n).is_some();
        let unknown: Vec<&String> = names.iter().filter(|n| !known(n)).collect();
        if !unknown.is_empty() {
            let sites: Vec<&str> = snapshot
                .config
                .sites
                .iter()
                .map(|s| s.name.as_str())
                .collect();
            let body = json!({ "error": "unknown site", "unknown": unknown, "sites": sites });
            return (StatusCode::BAD_REQUEST, Json(body)).into_response();
        }
    }
    let force = if all {
        Force::All
    } else {
        Force::Sites(&names)
    };
    let reports = app.refresh(force).await;
    let requested: Vec<&FeedReport> = reports
        .iter()
        .filter(|r| all || names.contains(&r.site))
        .collect();
    let ok = requested.iter().all(|r| r.outcome != "failed");
    let status = if ok {
        StatusCode::OK
    } else {
        StatusCode::BAD_GATEWAY
    };
    (status, Json(json!({ "ok": ok, "feeds": requested }))).into_response()
}

#[derive(Deserialize)]
struct TokenParam {
    #[serde(default)]
    token: Option<String>,
}

/// The configuration in service, with defaults filled in.
async fn show_config(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Query(params): Query<TokenParam>,
) -> Response {
    if !app.allows(&headers, params.token.as_deref()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(&app.snapshot().config).into_response()
}

#[derive(Deserialize)]
struct PagesParams {
    /// Only pages whose path contains this text, ignoring case.
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    offset: usize,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    token: Option<String>,
}

/// Every page a site's feed lists: the path kept, plus the source's fields.
async fn site_pages(
    State(app): State<Arc<App>>,
    Path(site_key): Path<String>,
    headers: HeaderMap,
    Query(params): Query<PagesParams>,
) -> Response {
    if !app.allows(&headers, params.token.as_deref()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let snapshot = app.snapshot();
    let error = |status: StatusCode, message: String| {
        (status, Json(json!({ "error": message }))).into_response()
    };
    let Some(site) = snapshot.config.site(&site_key) else {
        let sites: Vec<&str> = snapshot
            .config
            .sites
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        let body = json!({ "error": format!("unknown site '{site_key}'"), "sites": sites });
        return (StatusCode::NOT_FOUND, Json(body)).into_response();
    };
    if site.feed_url.is_none() {
        return error(
            StatusCode::NOT_FOUND,
            format!("site '{site_key}' has no feed"),
        );
    }
    // Feeds are kept in memory as normalised items; nothing is re-read.
    let Some(feed) = snapshot.feeds.get(&site.name) else {
        let hint = format!("the feed of '{site_key}' is not loaded yet; call refresh-feeds");
        return error(StatusCode::SERVICE_UNAVAILABLE, hint);
    };
    let mut pages: Vec<serde_json::Value> = feed.items.iter().map(|item| json!(item)).collect();
    // Show each page where the config says it really is.
    for page in &mut pages {
        let Some(listed) = page["uri"].as_str() else {
            continue;
        };
        if let Some(to) = snapshot.replaced(&site.name, listed)
            && to != listed
        {
            page["replaced_from"] = json!(listed);
            page["uri"] = json!(to);
        }
    }
    if let Some(q) = params.q.as_deref().map(str::to_lowercase) {
        pages.retain(|page| {
            page["uri"]
                .as_str()
                .is_some_and(|uri| uri.to_lowercase().contains(&q))
        });
    }
    let total = pages.len();
    let pages: Vec<_> = pages
        .into_iter()
        .skip(params.offset)
        .take(params.limit.unwrap_or(usize::MAX))
        .collect();
    Json(json!({
        "site": site.name,
        "base_url": site.base_url,
        "total": total,
        "count": pages.len(),
        "pages": pages,
    }))
    .into_response()
}

fn router(app: Arc<App>) -> Router {
    let admin = app.snapshot().config.admin_path.clone();
    Router::new()
        .route(&format!("{admin}/health"), get(health))
        .route(&format!("{admin}/resolve"), get(resolve))
        .route(&format!("{admin}/refresh-feeds"), get(refresh_feeds))
        .route(&format!("{admin}/config"), get(show_config))
        // Fixed names above win over this; site names cannot use them.
        .route(
            &format!("{admin}/source-paths/{{site_key}}"),
            get(site_pages),
        )
        .fallback(redirect)
        .with_state(app)
}

async fn shutdown() {
    let ctrl_c = async { tokio::signal::ctrl_c().await.ok() };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! { _ = ctrl_c => {}, _ = term.recv() => {} }
    }
    #[cfg(not(unix))]
    ctrl_c.await;
}

/// What the environment (or a `.env` file) decides, read once at start-up.
#[derive(Debug, PartialEq)]
struct Settings {
    host: String,
    port: u16,
    config_path: PathBuf,
    admin_token: Option<String>,
}

impl Settings {
    /// `HOST`, `PORT`, `CONFIG_PATH` and `ADMIN_TOKEN`, with a config path
    /// given on the command line taking precedence. An empty value counts as
    /// unset. A relative config path is taken from the working directory.
    fn read(
        argument: Option<String>,
        var: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let var = |name: &str| {
            var(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let port = match var("PORT") {
            Some(text) => text
                .parse()
                .map_err(|_| format!("PORT '{text}' is not a port number (1-65535)"))?,
            None => DEFAULT_PORT,
        };
        if port == 0 {
            return Err("PORT '0' is not a port number (1-65535)".into());
        }
        let path = argument
            .or_else(|| var("CONFIG_PATH"))
            .unwrap_or_else(|| DEFAULT_CONFIG.into());
        let config_path = std::path::absolute(&path)
            .map_err(|e| format!("CONFIG_PATH '{path}' cannot be resolved: {e}"))?;
        Ok(Self {
            host: var("HOST").unwrap_or_else(|| DEFAULT_HOST.into()),
            port,
            config_path,
            admin_token: var("ADMIN_TOKEN"),
        })
    }
}

const DEFAULT_HOST: &str = "0.0.0.0";
const DEFAULT_PORT: u16 = 8888;
const DEFAULT_CONFIG: &str = "config.json";

#[tokio::main(flavor = "current_thread")]
async fn main() {
    // A `.env` file in the working directory (or above it) supplies
    // variables the real environment has not already set.
    let dotenv = dotenvy::dotenv();
    // RUST_LOG sets the level; without it, log at info.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
    match dotenv {
        Ok(path) => tracing::info!("environment: {}", path.display()),
        Err(e) if e.not_found() => {}
        Err(e) => {
            eprintln!("cannot read .env: {e}");
            std::process::exit(1);
        }
    }

    let settings = match Settings::read(std::env::args().nth(1), |name| std::env::var(name).ok()) {
        Ok(settings) => settings,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    let config_path = settings.config_path;
    tracing::info!("config: {}", config_path.display());
    let config = match Config::load(&config_path) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    let listen = (settings.host, settings.port);

    // Claim the port before loading any feed: if it is taken, a service
    // manager restarting us should not cost a full feed load each time.
    let listener = match tokio::net::TcpListener::bind((listen.0.as_str(), listen.1)).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("cannot listen on {}:{}: {e}", listen.0, listen.1);
            std::process::exit(1);
        }
    };

    let client = feed::client();
    let (feeds, _) = load_feeds(&client, &config, None, &Force::None).await;
    let app = Arc::new(App {
        config_path,
        client,
        snapshot: RwLock::new(Arc::new(Snapshot::new(config, feeds))),
        admin_token: settings.admin_token,
        refreshing: tokio::sync::Mutex::new(()),
    });

    // Once a minute, pick up config edits and fetch any feed past its cache time.
    let refresher = app.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(60));
        ticker.tick().await; // the first tick is immediate; feeds were just loaded
        loop {
            ticker.tick().await;
            refresher.refresh(Force::None).await;
        }
    });

    tracing::info!("listening on {}:{}", listen.0, listen.1);
    axum::serve(listener, router(app))
        .with_graceful_shutdown(shutdown())
        .await
        .expect("server");
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    #[test]
    fn settings_come_from_the_environment() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                let found = pairs.iter().find(|(key, _)| *key == name);
                found.map(|(_, value)| value.to_string())
            }
        };
        let here = std::env::current_dir().unwrap();
        // Nothing set: every default, config.json in the working directory.
        let defaults = Settings::read(None, env(&[])).unwrap();
        assert_eq!(defaults.host, "0.0.0.0");
        assert_eq!(defaults.port, 8888);
        assert_eq!(defaults.config_path, here.join("config.json"));
        assert_eq!(defaults.admin_token, None);
        // Set: a relative path is taken from the working directory.
        let vars: &[(&str, &str)] = &[
            ("HOST", "127.0.0.1"),
            ("PORT", " 9001 "),
            ("CONFIG_PATH", "conf/redirects.json"),
            ("ADMIN_TOKEN", "t"),
        ];
        let set = Settings::read(None, env(vars)).unwrap();
        assert_eq!((set.host.as_str(), set.port), ("127.0.0.1", 9001));
        assert_eq!(set.config_path, here.join("conf/redirects.json"));
        assert_eq!(set.admin_token.as_deref(), Some("t"));
        // The command line wins over CONFIG_PATH; absolute paths are kept.
        let argued = Settings::read(Some("/etc/r.json".into()), env(vars)).unwrap();
        assert_eq!(argued.config_path, PathBuf::from("/etc/r.json"));
        // Empty values count as unset; a bad port is an error.
        let empty = Settings::read(None, env(&[("PORT", ""), ("ADMIN_TOKEN", "")])).unwrap();
        assert_eq!((empty.port, empty.admin_token), (8888, None));
        for bad in [
            &[("PORT", "http")][..],
            &[("PORT", "0")],
            &[("PORT", "70000")],
        ] {
            assert!(Settings::read(None, env(bad)).unwrap_err().contains("PORT"));
        }
    }

    fn app_with_token(token: Option<&str>) -> Router {
        let config = Config::parse(
            r#"{
            "languages": { "fr": ["fr"] },
            "cache_max_age": 600,
            "sites": [{ "name": "live", "base_url": "https://www.new.org", "lang_style": "path_prefix" }],
            "fallback": { "site": "live", "to": "/" }
        }"#,
        )
        .unwrap();
        let format = config::FeedFormat::default();
        let feed = feed::parse(br#"[{"uri":"/fr/a"},{"uri":"/a"}]"#, "feed", &format).unwrap();
        let feeds = HashMap::from([("live".to_string(), Arc::new(feed))]);
        router(Arc::new(App {
            config_path: PathBuf::new(),
            client: feed::client(),
            snapshot: RwLock::new(Arc::new(Snapshot::new(config, feeds))),
            admin_token: token.map(str::to_string),
            refreshing: tokio::sync::Mutex::new(()),
        }))
    }

    fn app() -> Router {
        app_with_token(None)
    }

    #[tokio::test]
    async fn refresh_needs_the_token_when_one_is_set() {
        let get = |uri: &str, bearer: Option<&str>| {
            let mut request = Request::builder().uri(uri);
            if let Some(token) = bearer {
                request = request.header("authorization", format!("Bearer {token}"));
            }
            app_with_token(Some("s3cret")).oneshot(request.body(Body::empty()).unwrap())
        };
        // A wrong or missing token is refused before anything else happens.
        let denied = get("/__admin/refresh-feeds?sites=nope", None)
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        let denied = get("/__admin/refresh-feeds?sites=nope", Some("wrong"))
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        // With it, the request gets as far as checking the site names.
        let allowed = get("/__admin/refresh-feeds?sites=nope", Some("s3cret"))
            .await
            .unwrap();
        assert_eq!(allowed.status(), StatusCode::BAD_REQUEST);
        let allowed = get("/__admin/refresh-feeds?sites=nope&token=s3cret", None)
            .await
            .unwrap();
        assert_eq!(allowed.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn redirects_with_headers() {
        let request = Request::builder()
            .uri("/a?x=1")
            .header("host", "new.new.org")
            .header("x-forwarded-host", "fr.old.org")
            .body(Body::empty())
            .unwrap();
        let response = app().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[LOCATION], "https://www.new.org/fr/a?x=1");
        assert_eq!(response.headers()["x-redirect-match"], "feed:live");
        assert_eq!(response.headers()[CACHE_CONTROL], "max-age=600");
    }

    #[tokio::test]
    async fn resolve_endpoint_reports_the_match() {
        let request = Request::builder()
            .uri("/__admin/resolve?url=https%3A%2F%2Fold.org%2Fmissing")
            .body(Body::empty())
            .unwrap();
        let response = app().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 10_000)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["url"], "https://www.new.org/");
        assert_eq!(json["matched"], "fallback");
    }

    #[tokio::test]
    async fn refresh_rejects_unknown_sites() {
        let request = Request::builder()
            .uri("/__admin/refresh-feeds?sites=live,nope,%20other;more+last,,")
            .body(Body::empty())
            .unwrap();
        let response = app().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), 10_000)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["unknown"], json!(["nope", "other", "more", "last"]));
        // A dot is not a separator: "live.nope" is one (unknown) name.
        let (status, json) = get_json(app(), "/__admin/refresh-feeds?sites=live.nope").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json["unknown"], json!(["live.nope"]));
        assert_eq!(json["sites"], json!(["live"]));
    }

    async fn get_json(router: Router, uri: &str) -> (StatusCode, serde_json::Value) {
        let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let response = router.oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 100_000)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    #[tokio::test]
    async fn config_endpoint_shows_the_effective_config() {
        let (status, config) = get_json(app(), "/__admin/config").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(config["cache_max_age"], 600);
        // Defaults are filled in.
        assert_eq!(config["admin_path"], "/__admin");
        assert_eq!(config["sites"][0]["uri_path"], "uri");
        assert_eq!(config["fallback"]["to"], "/");
        // It is covered by the admin token when one is set.
        let (status, _) = get_json(app_with_token(Some("s3cret")), "/__admin/config").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = get_json(
            app_with_token(Some("s3cret")),
            "/__admin/config?token=s3cret",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn site_listing_shows_the_stored_items() {
        let config = Config::parse(
            r#"{ "sites": [{ "name": "live", "base_url": "https://www.new.org", "feed_url": "https://x.invalid/f" },
                           { "name": "late", "base_url": "https://l.org", "feed_url": "https://x.invalid/l" },
                           { "name": "bare", "base_url": "https://b.org" }],
                 "replacements": [{ "site": "live", "from": "/a", "to": "/fr/a" }],
                 "fallback": { "site": "live" } }"#,
        )
        .unwrap();
        let body =
            br#"[{"uri":"/a","type":"page"},{"uri":"/News/b","type":"news"},{"uri":"/news/c"}]"#;
        let live = feed::parse(body, "feed", &config.sites[0].feed_format()).unwrap();
        let feeds = HashMap::from([("live".to_string(), Arc::new(live))]);
        let router = || {
            super::router(Arc::new(App {
                config_path: PathBuf::new(),
                client: feed::client(),
                snapshot: RwLock::new(Arc::new(Snapshot::new(config.clone(), feeds.clone()))),
                admin_token: None,
                refreshing: tokio::sync::Mutex::new(()),
            }))
        };
        let (status, listing) = get_json(router(), "/__admin/source-paths/live").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listing["total"], 3);
        // A replaced page shows its corrected path and where it came from.
        assert_eq!(
            listing["pages"][0],
            json!({ "uri": "/fr/a", "type": "page", "replaced_from": "/a" })
        );
        // A feed that has not loaded yet.
        let late = get_json(router(), "/__admin/source-paths/late").await;
        assert_eq!(late.0, StatusCode::SERVICE_UNAVAILABLE);
        // Filter and page through the list.
        let (_, news) = get_json(
            router(),
            "/__admin/source-paths/live?q=NEWS&offset=1&limit=5",
        )
        .await;
        assert_eq!(news["total"], 2);
        assert_eq!(news["pages"], json!([{ "uri": "/news/c" }]));
        // Unknown sites and sites without a feed.
        let (status, unknown) = get_json(router(), "/__admin/source-paths/nope").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(unknown["sites"], json!(["live", "late", "bare"]));
        assert_eq!(
            get_json(router(), "/__admin/source-paths/bare").await.0,
            StatusCode::NOT_FOUND
        );
        // Anything else under the admin folder is a 404, never a redirect.
        for stray in ["/__admin", "/__admin/live", "/__admin/source-paths"] {
            assert_eq!(get_json(router(), stray).await.0, StatusCode::NOT_FOUND);
        }
        // The fixed admin endpoints still answer.
        assert_eq!(
            get_json(router(), "/__admin/health").await.1["status"],
            "ok"
        );
    }
}
