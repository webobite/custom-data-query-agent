//! Phase 5: a small web UI at `/ui/` that lists repair incidents and shows
//! each fix's evidence chain. The files are built into the binary, so there
//! is nothing to deploy beside the gateway. The page only reads; it calls
//! the same `/v1/incidents` routes as everyone else, with the caller's own
//! sign-in token or API key, so it can see no more than they can.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde_json::json;

use crate::AppState;
use crate::error::ApiError;

const INDEX: &str = include_str!("../ui/index.html");
const APP_JS: &str = include_str!("../ui/app.js");
const APP_CSS: &str = include_str!("../ui/app.css");

/// Scripts and styles from this origin only, no inline code, no frames.
/// `connect-src` adds the sign-in provider's origin, because the page swaps
/// the sign-in code for a token there.
fn csp(provider_origin: Option<&str>) -> String {
    let connect = match provider_origin {
        Some(o) => format!("'self' {o}"),
        None => "'self'".to_string(),
    };
    format!(
        "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
         connect-src {connect}; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
    )
}

fn provider_origin(state: &AppState) -> Option<String> {
    let issuer = &state.auth.oidc.as_ref()?.settings.issuer;
    let after = issuer.find("://")? + 3;
    Some(match issuer[after..].find('/') {
        Some(i) => issuer[..after + i].to_string(),
        None => issuer.clone(),
    })
}

fn file(state: &AppState, body: &'static str, content_type: &'static str) -> Response {
    let mut response = body.into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Ok(v) = HeaderValue::from_str(&csp(provider_origin(state).as_deref())) {
        headers.insert(header::CONTENT_SECURITY_POLICY, v);
    }
    response
}

pub async fn redirect() -> Redirect {
    Redirect::permanent("/ui/")
}

pub async fn index(State(state): State<Arc<AppState>>) -> Response {
    file(&state, INDEX, "text/html; charset=utf-8")
}

pub async fn app_js(State(state): State<Arc<AppState>>) -> Response {
    file(&state, APP_JS, "text/javascript; charset=utf-8")
}

pub async fn app_css(State(state): State<Arc<AppState>>) -> Response {
    file(&state, APP_CSS, "text/css; charset=utf-8")
}

/// `GET /ui/config.json`: how the page signs people in. With no provider
/// set, `oidc` is null and the page offers API-key sign-in only.
pub async fn config(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    let oidc = match &state.auth.oidc {
        Some(o) => o.ui_config().await?,
        None => serde_json::Value::Null,
    };
    Ok(Json(json!({ "oidc": oidc })).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_allows_only_this_origin_and_the_provider() {
        let p = csp(Some("https://sso.example.com"));
        assert!(p.contains("script-src 'self';"));
        assert!(p.contains("connect-src 'self' https://sso.example.com;"));
        assert!(!p.contains("unsafe"));
        assert_eq!(csp(None).matches("connect-src 'self';").count(), 1);
    }

    #[test]
    fn page_puts_server_text_in_as_text_only() {
        // The page must never turn server text into HTML.
        assert!(!APP_JS.contains("innerHTML"));
        assert!(!APP_JS.contains("insertAdjacentHTML"));
        assert!(!APP_JS.contains("eval("));
        assert!(!INDEX.contains("<script>"));
        assert!(!INDEX.contains("style="));
    }
}
