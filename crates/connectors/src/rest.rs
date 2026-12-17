//! The REST connector: JSON records from an HTTPS API, following its pages.
//!
//! Source settings (no secrets; a bearer token lives in the ingest service's
//! environment, in the variable `token_env` names):
//!
//! ```json
//! {
//!   "url": "https://api.example.com/v1/orders",
//!   "records_path": "/data",
//!   "query": {"status": "open"},
//!   "token_env": "CDQ_SECRET_SHOP_API",
//!   "pagination": {"type": "page", "param": "page", "start": 1,
//!                  "size_param": "per_page", "size": 100},
//!   "cursor_param": "updated_since"
//! }
//! ```
//!
//! - `records_path` is a JSON pointer to the array of records in each
//!   response (default: the response itself is the array).
//! - `pagination` is `{"type": "none"}` (default), `{"type": "page", ...}`
//!   (a page-number parameter, stopping at an empty or short page) or
//!   `{"type": "next_link", "pointer": "/links/next"}` (a link to the next
//!   page in the body, which must stay on the same host).
//! - When the pipeline names a `cursor_column`, it is the record field that
//!   only grows. A run keeps only records whose cursor is greater than the
//!   last run's, and when `cursor_param` is set, sends the last cursor in that
//!   query parameter so the API can skip old records itself.
//!
//! Each record must be a JSON object. Its top-level fields become columns
//! (text, like every connector); nested objects and arrays are kept as JSON
//! text. Columns are the union of the fields seen, in name order (the order
//! APIs send fields in is not reliable; the pipeline picks columns by name).
//!
//! Safety: only `https` URLs, unless the ingest service sets
//! `REST_ALLOW_HTTP=true` (for local testing). The host must resolve to a
//! public address unless `REST_ALLOW_PRIVATE_HOSTS=true`, so a source cannot
//! be pointed at the service's own network (cloud metadata, databases).
//! Redirects and next links must stay on the same host. Each response is
//! limited in size and time, and a read in pages (`REST_SOURCE_MAX_PAGES`).

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{Connector, ConnectorError, CursorRange, ReadOutput, frames, secret_from_env};

/// The ingest service's settings for REST sources.
#[derive(Debug, Clone)]
pub struct RestEnv {
    /// `REST_ALLOW_HTTP`, default false.
    pub allow_http: bool,
    /// `REST_ALLOW_PRIVATE_HOSTS`, default false.
    pub allow_private_hosts: bool,
    /// `REST_SOURCE_MAX_PAGES`, default 1000.
    pub max_pages: u32,
    /// `SOURCE_MAX_BYTES` (shared with files), default 512 MiB, over all pages.
    pub max_bytes: u64,
    /// `REST_SOURCE_TIMEOUT_SECS`, default 30, per request.
    pub timeout: Duration,
    /// `REST_USE_PROXY`, default false. Through a proxy the host check runs
    /// on the proxy's side, so it is off unless asked for.
    pub use_proxy: bool,
}

impl Default for RestEnv {
    fn default() -> Self {
        Self {
            allow_http: false,
            allow_private_hosts: false,
            max_pages: 1000,
            max_bytes: crate::files::DEFAULT_MAX_BYTES,
            timeout: Duration::from_secs(30),
            use_proxy: false,
        }
    }
}

impl RestEnv {
    pub fn from_env() -> anyhow::Result<Self> {
        use cdq_common::config::{env_flag, env_parse};
        Ok(Self {
            allow_http: env_flag("REST_ALLOW_HTTP", false),
            allow_private_hosts: env_flag("REST_ALLOW_PRIVATE_HOSTS", false),
            max_pages: env_parse("REST_SOURCE_MAX_PAGES", 1000)?,
            max_bytes: env_parse("SOURCE_MAX_BYTES", crate::files::DEFAULT_MAX_BYTES)?,
            timeout: Duration::from_secs(env_parse("REST_SOURCE_TIMEOUT_SECS", 30)?),
            use_proxy: env_flag("REST_USE_PROXY", false),
        })
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Pagination {
    #[default]
    None,
    Page {
        #[serde(default = "default_page_param")]
        param: String,
        #[serde(default = "default_start")]
        start: u64,
        #[serde(default)]
        size_param: Option<String>,
        #[serde(default)]
        size: Option<u64>,
    },
    NextLink {
        pointer: String,
    },
}

fn default_page_param() -> String {
    "page".into()
}
fn default_start() -> u64 {
    1
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSettings {
    url: String,
    #[serde(default)]
    records_path: String,
    #[serde(default)]
    query: Map<String, Value>,
    #[serde(default)]
    token_env: Option<String>,
    #[serde(default)]
    pagination: Pagination,
    #[serde(default)]
    cursor_param: Option<String>,
}

/// Reads records from one API endpoint.
#[derive(Clone)]
pub struct RestConnector {
    url: Url,
    records_path: String,
    query: Vec<(String, String)>,
    token: Option<String>,
    pagination: Pagination,
    cursor_field: Option<String>,
    cursor_param: Option<String>,
    env: RestEnv,
    client: reqwest::Client,
}

impl std::fmt::Debug for RestConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the token.
        f.debug_struct("RestConnector")
            .field("url", &self.url.as_str())
            .field("records_path", &self.records_path)
            .field("pagination", &self.pagination)
            .field("cursor_field", &self.cursor_field)
            .finish_non_exhaustive()
    }
}

impl RestConnector {
    /// Checks the settings and builds the HTTP client. Nothing is fetched yet.
    pub fn from_settings(
        settings_json: &str,
        cursor_column: Option<&str>,
        env: &RestEnv,
    ) -> Result<Self, ConnectorError> {
        let raw: RawSettings = serde_json::from_str(crate::settings_or_empty(settings_json))
            .map_err(|e| ConnectorError::Config(e.to_string()))?;
        let token = match &raw.token_env {
            Some(name) => Some(secret_from_env(name, "token_env")?),
            None => None,
        };
        Self::new(raw, cursor_column.map(str::to_owned), token, env)
    }

    fn new(
        raw: RawSettings,
        cursor_field: Option<String>,
        token: Option<String>,
        env: &RestEnv,
    ) -> Result<Self, ConnectorError> {
        let url = Url::parse(&raw.url)
            .map_err(|e| ConnectorError::Config(format!("url is not valid: {e}")))?;
        check_url(&url, env)?;
        if !raw.records_path.is_empty() && !raw.records_path.starts_with('/') {
            return Err(ConnectorError::Config(
                "records_path must be a JSON pointer such as /data".into(),
            ));
        }
        if let Pagination::NextLink { pointer } = &raw.pagination
            && !pointer.starts_with('/')
        {
            return Err(ConnectorError::Config(
                "pagination.pointer must be a JSON pointer such as /links/next".into(),
            ));
        }
        if let Pagination::Page { size: Some(0), .. } = &raw.pagination {
            return Err(ConnectorError::Config(
                "pagination.size must be above 0".into(),
            ));
        }
        if raw.cursor_param.is_some() && cursor_field.is_none() {
            return Err(ConnectorError::Config(
                "cursor_param needs a pipeline with a cursor_column, the record field it comes from"
                    .into(),
            ));
        }
        let mut query = Vec::new();
        for (k, v) in raw.query {
            let v = match v {
                Value::String(s) => s,
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => {
                    return Err(ConnectorError::Config(format!(
                        "query value for {k:?} must be text, a number or true/false"
                    )));
                }
            };
            query.push((k, v));
        }

        let origin = url.origin();
        let max_redirects = 5;
        let redirect = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= max_redirects {
                attempt.error("too many redirects")
            } else if attempt.url().origin() != origin {
                attempt.error("the API redirected to another host")
            } else {
                attempt.follow()
            }
        });
        let mut builder = reqwest::Client::builder()
            .user_agent(concat!("cdq-ingest/", env!("CARGO_PKG_VERSION")))
            .timeout(env.timeout)
            .connect_timeout(env.timeout.min(Duration::from_secs(10)))
            .redirect(redirect)
            .https_only(!env.allow_http)
            .dns_resolver(Arc::new(GuardedResolver {
                allow_private: env.allow_private_hosts,
            }));
        if !env.use_proxy {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|e| ConnectorError::Config(format!("HTTP client: {e}")))?;
        Ok(Self {
            url,
            records_path: raw.records_path,
            query,
            token,
            pagination: raw.pagination,
            cursor_field,
            cursor_param: raw.cursor_param,
            env: env.clone(),
            client,
        })
    }

    async fn fetch(&self, url: Url) -> Result<(Value, u64), ConnectorError> {
        check_url(&url, &self.env)?;
        let mut request = self.client.get(url).header("Accept", "application/json");
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let mut response = request.send().await.map_err(http_error)?;
        let status = response.status();
        if !status.is_success() {
            return Err(status_error(status));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(http_error)? {
            body.extend_from_slice(&chunk);
            if body.len() as u64 > self.env.max_bytes {
                return Err(ConnectorError::Invalid(format!(
                    "the response is larger than {} bytes",
                    self.env.max_bytes
                )));
            }
        }
        let size = body.len() as u64;
        let value: Value = serde_json::from_slice(&body)
            .map_err(|e| ConnectorError::Invalid(format!("the response is not JSON: {e}")))?;
        Ok((value, size))
    }

    fn records<'a>(&self, body: &'a Value) -> Result<&'a Vec<Value>, ConnectorError> {
        let at = if self.records_path.is_empty() {
            Some(body)
        } else {
            body.pointer(&self.records_path)
        };
        match at {
            Some(Value::Array(items)) => Ok(items),
            Some(Value::Null) | None => Err(ConnectorError::Invalid(format!(
                "the response has no records at {:?}",
                if self.records_path.is_empty() {
                    "/"
                } else {
                    &self.records_path
                }
            ))),
            Some(_) => Err(ConnectorError::Invalid(format!(
                "the value at {:?} is not a list of records",
                self.records_path
            ))),
        }
    }

    /// Reads every page and keeps the records `keep` accepts.
    async fn read_pages(
        &self,
        server_cursor: Option<&str>,
        keep: impl Fn(Option<&str>) -> bool,
    ) -> Result<ReadOutput, ConnectorError> {
        let mut base = self.url.clone();
        {
            let mut pairs = base.query_pairs_mut();
            for (k, v) in &self.query {
                pairs.append_pair(k, v);
            }
            if let (Some(param), Some(cursor)) = (&self.cursor_param, server_cursor) {
                pairs.append_pair(param, cursor);
            }
        }
        if base.query() == Some("") {
            base.set_query(None);
        }

        let mut columns: Vec<String> = Vec::new();
        let mut records: Vec<Map<String, Value>> = Vec::new();
        let mut cursors: Vec<Option<String>> = Vec::new();
        let mut total_bytes = 0u64;
        let mut page_number = match &self.pagination {
            Pagination::Page { start, .. } => *start,
            _ => 0,
        };
        let mut next = Some(base.clone());
        let mut pages = 0u32;
        while let Some(page_url) = next.take() {
            pages += 1;
            if pages > self.env.max_pages {
                return Err(ConnectorError::Invalid(format!(
                    "the API returned more than {} pages; raise REST_SOURCE_MAX_PAGES",
                    self.env.max_pages
                )));
            }
            let mut url = page_url;
            if let Pagination::Page {
                param,
                size_param,
                size,
                ..
            } = &self.pagination
            {
                let mut pairs = url.query_pairs_mut();
                pairs.append_pair(param, &page_number.to_string());
                if let (Some(sp), Some(sz)) = (size_param, size) {
                    pairs.append_pair(sp, &sz.to_string());
                }
            }
            let (body, size) = self.fetch(url.clone()).await?;
            total_bytes += size;
            if total_bytes > self.env.max_bytes {
                return Err(ConnectorError::Invalid(format!(
                    "the API returned more than {} bytes in all",
                    self.env.max_bytes
                )));
            }
            let items = self.records(&body)?;
            for item in items {
                let Value::Object(map) = item else {
                    return Err(ConnectorError::Invalid(
                        "every record must be a JSON object".into(),
                    ));
                };
                let cursor = match &self.cursor_field {
                    Some(field) => match map.get(field) {
                        Some(Value::Null) | None => None,
                        Some(v) => Some(text_of(v)),
                    },
                    None => None,
                };
                if self.cursor_field.is_some() && !keep(cursor.as_deref()) {
                    continue;
                }
                for key in map.keys() {
                    if let Err(at) = columns.binary_search(key) {
                        columns.insert(at, key.clone());
                    }
                }
                records.push(map.clone());
                cursors.push(cursor);
            }
            next = match &self.pagination {
                Pagination::None => None,
                Pagination::Page { size, .. } => {
                    let short = size.is_some_and(|s| (items.len() as u64) < s);
                    if items.is_empty() || short {
                        None
                    } else {
                        page_number += 1;
                        Some(base.clone())
                    }
                }
                Pagination::NextLink { pointer } => match body.pointer(pointer) {
                    Some(Value::String(link)) if !link.is_empty() => {
                        let link = url.join(link).map_err(|e| {
                            ConnectorError::Invalid(format!("the next link is not valid: {e}"))
                        })?;
                        if link.origin() != self.url.origin() {
                            return Err(ConnectorError::Invalid(
                                "the next link points to another host".into(),
                            ));
                        }
                        if link == url {
                            return Err(ConnectorError::Invalid(
                                "the next link points to the same page".into(),
                            ));
                        }
                        Some(link)
                    }
                    _ => None,
                },
            };
        }

        let rows: Vec<Vec<Option<String>>> = records
            .iter()
            .map(|map| {
                columns
                    .iter()
                    .map(|c| match map.get(c) {
                        None | Some(Value::Null) => None,
                        Some(v) => Some(text_of(v)),
                    })
                    .collect()
            })
            .collect();
        let (fingerprint, _) = frames::fingerprint_rows(&columns, &rows);
        let frame = frames::text_frame(&columns, &rows)
            .map_err(|e| ConnectorError::Invalid(e.to_string()))?;
        let mut largest: Option<String> = None;
        for c in cursors.into_iter().flatten() {
            if largest.as_deref().is_none_or(|l| cursor_cmp(&c, l).is_gt()) {
                largest = Some(c);
            }
        }
        let cursor = if self.cursor_field.is_some() {
            match (largest, server_cursor) {
                (Some(l), Some(s)) if cursor_cmp(&l, s).is_le() => Some(s.to_owned()),
                (Some(l), _) => Some(l),
                (None, s) => s.map(str::to_owned),
            }
        } else {
            None
        };
        Ok(ReadOutput {
            frame,
            cursor,
            fingerprint,
            bytes_read: total_bytes,
        })
    }
}

#[async_trait]
impl Connector for RestConnector {
    fn kind(&self) -> &'static str {
        "rest"
    }

    fn has_cursor(&self) -> bool {
        self.cursor_field.is_some()
    }

    async fn schema(&self) -> Result<Vec<String>, ConnectorError> {
        let out = self.read(None).await?;
        Ok(out
            .frame
            .get_column_names()
            .iter()
            .map(|c| c.to_string())
            .collect())
    }

    async fn read(&self, cursor: Option<&str>) -> Result<ReadOutput, ConnectorError> {
        let cursor = if self.cursor_field.is_some() {
            cursor
        } else {
            None
        };
        self.read_pages(cursor, |value| match (value, cursor) {
            (None, _) => false,
            (Some(_), None) => true,
            (Some(v), Some(after)) => cursor_cmp(v, after).is_gt(),
        })
        .await
    }

    async fn read_range(&self, range: &CursorRange) -> Result<ReadOutput, ConnectorError> {
        if self.cursor_field.is_none() {
            if range.from.is_none() && range.to.is_none() {
                return self.read_pages(None, |_| true).await;
            }
            return Err(ConnectorError::Config(
                "this REST pipeline has no cursor_column, so a backfill cannot pick a range".into(),
            ));
        }
        let mut out = self
            .read_pages(None, |value| {
                let Some(v) = value else { return false };
                range
                    .from
                    .as_deref()
                    .is_none_or(|f| cursor_cmp(v, f).is_ge())
                    && range.to.as_deref().is_none_or(|t| cursor_cmp(v, t).is_le())
            })
            .await?;
        // A backfill does not move the stored cursor, but report what it saw.
        if out.frame.height() == 0 {
            out.cursor = None;
        }
        Ok(out)
    }
}

/// Text form of a JSON value: strings as they are, everything else as JSON.
fn text_of(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Compares cursor values: as numbers when both are numbers, otherwise as
/// text, which orders ISO 8601 timestamps correctly.
fn cursor_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    match (a.parse::<f64>(), b.parse::<f64>()) {
        (Ok(x), Ok(y)) if x.is_finite() && y.is_finite() => {
            x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal)
        }
        _ => a.cmp(b),
    }
}

/// Checks a URL before any request: the scheme, no user name or password in
/// it, and no private address written as the host.
fn check_url(url: &Url, env: &RestEnv) -> Result<(), ConnectorError> {
    match url.scheme() {
        "https" => {}
        "http" if env.allow_http => {}
        _ => {
            return Err(ConnectorError::Config(
                "url must start with https:// (set REST_ALLOW_HTTP=true on ingest for local tests)"
                    .into(),
            ));
        }
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ConnectorError::Config(
            "put credentials in token_env, not in the URL".into(),
        ));
    }
    match url.host() {
        None => return Err(ConnectorError::Config("url has no host".into())),
        Some(url::Host::Ipv4(ip)) if !env.allow_private_hosts && !is_public(IpAddr::V4(ip)) => {
            return Err(ConnectorError::Config(
                "url points to a private address".into(),
            ));
        }
        Some(url::Host::Ipv6(ip)) if !env.allow_private_hosts && !is_public(IpAddr::V6(ip)) => {
            return Err(ConnectorError::Config(
                "url points to a private address".into(),
            ));
        }
        Some(url::Host::Domain(d))
            if !env.allow_private_hosts
                && (d.eq_ignore_ascii_case("localhost") || d.ends_with(".localhost")) =>
        {
            return Err(ConnectorError::Config(
                "url points to a private address".into(),
            ));
        }
        _ => {}
    }
    Ok(())
}

/// True for addresses on the public internet.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || o[0] == 0
                // Carrier-grade NAT 100.64.0.0/10
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
                // 192.0.0.0/24 protocol assignments, 198.18.0.0/15 benchmarking
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 198 && (o[1] & 0xfe) == 18)
                // 240.0.0.0/4 reserved
                || o[0] >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let s = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // Unique local fc00::/7 and link-local fe80::/10
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                // Documentation 2001:db8::/32
                || (s[0] == 0x2001 && s[1] == 0x0db8))
        }
    }
}

/// Resolves host names and drops private addresses, so a public name that
/// resolves to an internal address (or changes to one) is refused.
struct GuardedResolver {
    allow_private: bool,
}

impl Resolve for GuardedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let allow_private = self.allow_private;
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let found: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|a| allow_private || is_public(a.ip()))
                .collect();
            if found.is_empty() {
                return Err(format!("{host} has no public address").into());
            }
            let addrs: Addrs = Box::new(found.into_iter());
            Ok(addrs)
        })
    }
}

fn http_error(e: reqwest::Error) -> ConnectorError {
    if e.is_redirect() {
        return ConnectorError::Config(format!("the API redirected badly: {e}"));
    }
    if e.is_builder() {
        return ConnectorError::Config(format!("the request is not valid: {e}"));
    }
    if e.is_connect() && format!("{e:?}").contains("no public address") {
        return ConnectorError::Config("the API host has no public address".into());
    }
    if e.is_decode() || e.is_body() && !e.is_timeout() {
        return ConnectorError::Invalid(e.to_string());
    }
    ConnectorError::Unavailable(e.to_string())
}

fn status_error(status: StatusCode) -> ConnectorError {
    match status {
        StatusCode::NOT_FOUND | StatusCode::GONE => ConnectorError::NotFound,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ConnectorError::Config(format!(
            "the API refused the request ({status}); check the token"
        )),
        StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT => {
            ConnectorError::Unavailable(format!("the API answered {status}"))
        }
        s if s.is_server_error() => ConnectorError::Unavailable(format!("the API answered {s}")),
        s => ConnectorError::Config(format!("the API answered {s}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit;
    use axum::extract::{Query, State};
    use axum::http::HeaderMap;
    use axum::routing::get;
    use axum::{Json, Router};
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Api {
        orders: Arc<Mutex<Vec<Value>>>,
    }

    async fn orders(
        State(api): State<Api>,
        Query(q): Query<HashMap<String, String>>,
        headers: HeaderMap,
    ) -> Result<Json<Value>, StatusCode> {
        if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer t0ken") {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let all = api.orders.lock().unwrap().clone();
        let since: Option<u64> = q.get("since").and_then(|s| s.parse().ok());
        let page: usize = q.get("page").and_then(|s| s.parse().ok()).unwrap_or(1);
        let size: usize = q.get("per_page").and_then(|s| s.parse().ok()).unwrap_or(2);
        let filtered: Vec<Value> = all
            .into_iter()
            .filter(|o| since.is_none_or(|s| o["seq"].as_u64().unwrap() > s))
            .collect();
        let items: Vec<Value> = filtered
            .into_iter()
            .skip((page - 1) * size)
            .take(size)
            .collect();
        Ok(Json(serde_json::json!({ "data": items })))
    }

    async fn linked(Query(q): Query<HashMap<String, String>>) -> Json<Value> {
        let page: u32 = q.get("p").and_then(|s| s.parse().ok()).unwrap_or(1);
        let next = if page < 3 {
            Value::String(format!("/linked?p={}", page + 1))
        } else {
            Value::Null
        };
        Json(serde_json::json!({
            "items": [{"id": page, "tags": ["a", "b"], "meta": {"x": 1}}],
            "links": {"next": next}
        }))
    }

    async fn serve(api: Api) -> String {
        let app = Router::new()
            .route("/orders", get(orders))
            .route("/linked", get(linked))
            .route("/broken", get(|| async { "this is not json" }))
            .route(
                "/flaky",
                get(|| async { (StatusCode::SERVICE_UNAVAILABLE, "later") }),
            )
            .route(
                "/away",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [("location", "http://169.254.169.254/latest/meta-data")],
                    )
                }),
            )
            .with_state(api);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    fn local_env() -> RestEnv {
        RestEnv {
            allow_http: true,
            allow_private_hosts: true,
            timeout: Duration::from_secs(5),
            ..RestEnv::default()
        }
    }

    fn connector(settings: Value, token: Option<&str>) -> RestConnector {
        cursor_connector(settings, None, token)
    }

    fn cursor_connector(
        settings: Value,
        cursor: Option<&str>,
        token: Option<&str>,
    ) -> RestConnector {
        let raw: RawSettings = serde_json::from_value(settings).unwrap();
        RestConnector::new(
            raw,
            cursor.map(str::to_owned),
            token.map(str::to_owned),
            &local_env(),
        )
        .unwrap()
    }

    fn order(seq: u64) -> Value {
        serde_json::json!({"seq": seq, "customer": format!("c{seq}"), "total": seq as f64 * 1.5, "note": null})
    }

    fn api_with(n: u64) -> Api {
        let api = Api::default();
        *api.orders.lock().unwrap() = (1..=n).map(order).collect();
        api
    }

    fn orders_settings(base: &str) -> Value {
        serde_json::json!({
            "url": format!("{base}/orders"),
            "records_path": "/data",
            "pagination": {"type": "page", "param": "page", "size_param": "per_page", "size": 2},
        })
    }

    #[tokio::test]
    async fn passes_the_shared_suite() {
        let base = serve(api_with(5)).await;
        let good = connector(orders_settings(&base), Some("t0ken"));
        let missing = connector(
            serde_json::json!({"url": format!("{base}/nowhere")}),
            Some("t0ken"),
        );
        let broken = connector(
            serde_json::json!({"url": format!("{base}/broken")}),
            Some("t0ken"),
        );
        testkit::run_suite(&good, &missing, &broken, 5).await;

        let out = good.read(None).await.unwrap();
        let names: Vec<_> = out
            .frame
            .get_column_names()
            .iter()
            .map(|c| c.to_string())
            .collect();
        assert_eq!(names, ["customer", "note", "seq", "total"]);
        let total = out.frame.column("total").unwrap().str().unwrap().clone();
        assert_eq!(total.get(0), Some("1.5"), "numbers come back as text");
        let note = out.frame.column("note").unwrap().str().unwrap().clone();
        assert_eq!(note.get(0), None, "JSON null is a null");
    }

    #[tokio::test]
    async fn passes_the_cursor_suite() {
        let api = api_with(4);
        let base = serve(api.clone()).await;
        let mut settings = orders_settings(&base);
        settings["cursor_param"] = "since".into();
        let c = cursor_connector(settings, Some("seq"), Some("t0ken"));
        let adder = api.clone();
        testkit::run_cursor_suite(
            &c,
            4,
            async move {
                let mut orders = adder.orders.lock().unwrap();
                orders.push(order(10));
                orders.push(order(11));
                orders.push(order(12));
            },
            3,
            CursorRange {
                from: Some("2".into()),
                to: Some("3".into()),
            },
            2,
        )
        .await;
        // Numbers compare as numbers: 10 is past 4.
        let out = c.read(Some("4")).await.unwrap();
        assert_eq!(out.frame.height(), 3);
        assert_eq!(out.cursor.as_deref(), Some("12"));
    }

    #[tokio::test]
    async fn follows_next_links_and_keeps_nested_values_as_json() {
        let base = serve(Api::default()).await;
        let c = connector(
            serde_json::json!({
                "url": format!("{base}/linked"),
                "records_path": "/items",
                "pagination": {"type": "next_link", "pointer": "/links/next"},
            }),
            None,
        );
        let out = c.read(None).await.unwrap();
        assert_eq!(out.frame.height(), 3);
        let tags = out.frame.column("tags").unwrap().str().unwrap().clone();
        assert_eq!(tags.get(0), Some(r#"["a","b"]"#));
        let meta = out.frame.column("meta").unwrap().str().unwrap().clone();
        assert_eq!(meta.get(0), Some(r#"{"x":1}"#));
    }

    #[tokio::test]
    async fn sorts_errors_by_what_to_do_about_them() {
        let base = serve(api_with(1)).await;
        let no_token = connector(orders_settings(&base), None);
        assert!(matches!(
            no_token.read(None).await.unwrap_err(),
            ConnectorError::Config(_)
        ));
        let flaky = connector(serde_json::json!({"url": format!("{base}/flaky")}), None);
        assert!(flaky.read(None).await.unwrap_err().is_retryable());
        let away = connector(serde_json::json!({"url": format!("{base}/away")}), None);
        let err = away.read(None).await.unwrap_err();
        assert!(
            !err.is_retryable(),
            "a redirect to another host is refused: {err}"
        );
    }

    #[test]
    fn private_and_plain_http_urls_are_refused() {
        let env = RestEnv::default();
        for url in [
            "http://example.com/x",
            "https://127.0.0.1/x",
            "https://10.1.2.3/x",
            "https://169.254.169.254/latest",
            "https://[::1]/x",
            "https://localhost/x",
            "https://user:pass@example.com/x",
            "ftp://example.com/x",
        ] {
            let err = RestConnector::from_settings(
                &serde_json::json!({"url": url}).to_string(),
                None,
                &env,
            )
            .unwrap_err();
            assert!(matches!(err, ConnectorError::Config(_)), "{url}: {err}");
        }
        assert!(
            RestConnector::from_settings(r#"{"url":"https://api.example.com/v1"}"#, None, &env)
                .is_ok()
        );
        assert!(!is_public("100.64.1.1".parse().unwrap()));
        assert!(!is_public("::ffff:10.0.0.1".parse().unwrap()));
        assert!(!is_public("fd00::1".parse().unwrap()));
        assert!(is_public("8.8.8.8".parse().unwrap()));
    }

    #[tokio::test]
    async fn names_that_resolve_to_private_addresses_are_refused() {
        let guarded = GuardedResolver {
            allow_private: false,
        };
        let name: Name = "localhost".parse().unwrap();
        assert!(
            guarded.resolve(name).await.is_err(),
            "localhost resolves privately"
        );
        let open = GuardedResolver {
            allow_private: true,
        };
        let name: Name = "localhost".parse().unwrap();
        assert!(open.resolve(name).await.is_ok());
    }

    #[test]
    fn tokens_come_only_from_secret_variables() {
        let err = RestConnector::from_settings(
            r#"{"url":"https://api.example.com","token_env":"HOME"}"#,
            None,
            &RestEnv::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("CDQ_SECRET_"), "{err}");
    }
}
