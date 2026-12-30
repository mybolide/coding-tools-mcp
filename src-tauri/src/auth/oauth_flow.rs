use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::{
    header::{AUTHORIZATION, CACHE_CONTROL, PRAGMA, WWW_AUTHENTICATE},
    HeaderMap, HeaderValue, StatusCode,
};
use axum::response::{Html, IntoResponse, Redirect, Response};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::bearer::constant_time_eq_str;
use super::oauth::OAuthTokenAuthMode;

pub const OAUTH_CODE_TTL_SECONDS: u64 = 300;
pub const OAUTH_TOKEN_TTL_SECONDS: i64 = 60 * 60 * 24 * 30;
#[allow(dead_code)]
pub const OAUTH_MAX_BODY_BYTES: usize = 8_192;

#[derive(Clone)]
pub struct OAuthRuntime {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub token_auth_mode: OAuthTokenAuthMode,
    pub password: String,
    pub token_secret: String,
    pending: Arc<Mutex<HashMap<String, PendingCode>>>,
}

#[derive(Clone)]
#[allow(dead_code)]
struct PendingCode {
    code_challenge: String,
    client_id: String,
    redirect_uri: String,
    state: String,
    expires_at: u64,
    server_url: String,
}

#[derive(Serialize, Deserialize)]
struct TokenClaims {
    iss: String,
    aud: String,
    iat: i64,
    exp: i64,
    scope: String,
}

impl OAuthRuntime {
    pub fn new(
        _base_url: String,
        client_id: String,
        client_secret: Option<String>,
        password: String,
        token_secret: String,
    ) -> Self {
        let token_auth_mode = if client_secret.as_deref().is_some_and(|s| !s.is_empty()) {
            OAuthTokenAuthMode::ClientSecret
        } else {
            OAuthTokenAuthMode::None
        };
        Self {
            client_id,
            client_secret,
            token_auth_mode,
            password,
            token_secret,
            pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_token_auth_mode(mut self, mode: OAuthTokenAuthMode) -> Self {
        self.token_auth_mode = mode;
        self
    }

    pub fn client_id_allowed(&self, client_id: &str) -> bool {
        if client_id.is_empty() {
            return false;
        }
        if self.client_id.is_empty() {
            return true;
        }
        constant_time_eq_str(client_id, &self.client_id)
    }

    pub fn verify_access_token(&self, token: &str, server_url: &str) -> bool {
        let server_url = server_url.trim_end_matches('/');
        let mut validation = Validation::new(Algorithm::HS256);
        validation.set_audience(&[server_url]);
        validation.set_issuer(&[server_url]);
        decode::<TokenClaims>(
            token,
            &DecodingKey::from_secret(self.token_secret.as_bytes()),
            &validation,
        )
        .is_ok()
    }
}

fn oauth_unauthorized(server_url: &str, message: &'static str) -> Response {
    let base = server_url.trim_end_matches('/');
    let challenge = format!(
        "Bearer realm=\"coding-tools-mcp\", resource_metadata=\"{base}/.well-known/oauth-protected-resource\""
    );
    let mut response = (StatusCode::UNAUTHORIZED, message).into_response();
    if let Ok(value) = HeaderValue::from_str(&challenge) {
        response.headers_mut().insert(WWW_AUTHENTICATE, value);
    }
    response
}

pub fn verify_oauth_bearer_header(
    headers: &HeaderMap,
    oauth: &OAuthRuntime,
    server_url: &str,
) -> Option<Response> {
    let Some(header_value) = headers.get(AUTHORIZATION) else {
        return Some(oauth_unauthorized(
            server_url,
            "Missing Authorization header",
        ));
    };
    let Ok(header_str) = header_value.to_str() else {
        return Some(oauth_unauthorized(
            server_url,
            "Invalid Authorization header",
        ));
    };
    let Some(token) = header_str.strip_prefix("Bearer ").map(str::trim) else {
        return Some(oauth_unauthorized(server_url, "Invalid bearer token"));
    };
    if oauth.verify_access_token(token, server_url) {
        None
    } else {
        Some(oauth_unauthorized(server_url, "Invalid bearer token"))
    }
}

#[derive(Debug, Deserialize)]
pub struct AuthorizeParams {
    pub response_type: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub code_challenge_method: String,
    #[serde(default)]
    pub state: String,
}

#[derive(Debug, Deserialize)]
pub struct AuthorizeForm {
    pub client_id: String,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub code_challenge_method: String,
    #[serde(default)]
    pub state: String,
    pub password: String,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct TokenForm {
    pub grant_type: String,
    pub code: String,
    pub redirect_uri: String,
    pub code_verifier: String,
    pub client_id: String,
    pub client_secret: String,
}

pub fn authorize_get(
    oauth: &OAuthRuntime,
    params: AuthorizeParams,
    workspace_path: Option<&str>,
) -> Response {
    if params.response_type != "code" {
        return html_error("response_type must be 'code'", StatusCode::BAD_REQUEST);
    }
    if !oauth.client_id_allowed(&params.client_id) {
        return html_error("Unknown client_id", StatusCode::BAD_REQUEST);
    }
    if params.code_challenge_method != "S256" || params.code_challenge.is_empty() {
        return html_error(
            "code_challenge_method must be S256 and code_challenge is required",
            StatusCode::BAD_REQUEST,
        );
    }
    Html(login_page(
        &params.client_id,
        &params.redirect_uri,
        &params.code_challenge,
        &params.code_challenge_method,
        &params.state,
        "",
        workspace_path,
    ))
    .into_response()
}

pub fn authorize_post(oauth: &OAuthRuntime, form: AuthorizeForm, server_url: &str) -> Response {
    if !oauth.client_id_allowed(&form.client_id) {
        return Html(login_page(
            &form.client_id,
            &form.redirect_uri,
            &form.code_challenge,
            &form.code_challenge_method,
            &form.state,
            "Invalid client",
            None,
        ))
        .into_response();
    }
    if form.code_challenge_method != "S256" || form.code_challenge.is_empty() {
        return Html(login_page(
            &form.client_id,
            &form.redirect_uri,
            &form.code_challenge,
            &form.code_challenge_method,
            &form.state,
            "Invalid PKCE parameters",
            None,
        ))
        .into_response();
    }
    if !constant_time_eq_str(&form.password, &oauth.password) {
        return (
            StatusCode::UNAUTHORIZED,
            Html(login_page(
                &form.client_id,
                &form.redirect_uri,
                &form.code_challenge,
                &form.code_challenge_method,
                &form.state,
                "Invalid password",
                None,
            )),
        )
            .into_response();
    }

    let server_url = server_url.trim_end_matches('/').to_string();
    let code = uuid::Uuid::new_v4().to_string().replace('-', "");
    let now = unix_now();
    {
        let mut pending = oauth.pending.lock().expect("oauth pending lock");
        pending.retain(|_, v| v.expires_at >= now);
        pending.insert(
            code.clone(),
            PendingCode {
                code_challenge: form.code_challenge.clone(),
                client_id: form.client_id.clone(),
                redirect_uri: form.redirect_uri.clone(),
                state: form.state.clone(),
                expires_at: now + OAUTH_CODE_TTL_SECONDS,
                server_url: server_url.clone(),
            },
        );
    }

    let mut qs = format!("code={}", urlencoding_encode(&code));
    if !form.state.is_empty() {
        qs.push_str(&format!("&state={}", urlencoding_encode(&form.state)));
    }
    let sep = if form.redirect_uri.contains('?') {
        '&'
    } else {
        '?'
    };
    // 授权页面通过 POST 表单提交，但客户端回调必须使用 GET。
    // 307 会保留 POST 并把表单体转发到 ChatGPT connector，导致 Bad Request。
    Redirect::to(&format!("{}{}{}", form.redirect_uri, sep, qs)).into_response()
}

pub fn token_exchange(
    oauth: &OAuthRuntime,
    headers: &HeaderMap,
    mut form: TokenForm,
    server_url: &str,
) -> Response {
    if form.grant_type != "authorization_code" {
        return token_error(
            "unsupported_grant_type",
            "Only authorization_code is supported",
        );
    }

    let mut used_basic = false;
    let mut basic_raw_id: Option<String> = None;
    let mut basic_raw_secret: Option<String> = None;

    match parse_basic_auth_header(headers) {
        BasicAuthHeader::Absent => {}
        BasicAuthHeader::Malformed => {
            return invalid_client_response(true, "Malformed Basic Authorization header");
        }
        BasicAuthHeader::Parsed {
            decoded_id,
            decoded_secret,
            raw_id,
            raw_secret,
        } => {
            used_basic = true;
            if !form.client_id.is_empty()
                && !constant_time_eq_str(&form.client_id, &decoded_id)
                && !constant_time_eq_str(&form.client_id, &raw_id)
            {
                return invalid_client_response(
                    true,
                    "Conflicting client_id in Basic header and form body",
                );
            }
            if !form.client_secret.is_empty()
                && !constant_time_eq_str(&form.client_secret, &decoded_secret)
                && !constant_time_eq_str(&form.client_secret, &raw_secret)
            {
                return invalid_client_response(
                    true,
                    "Conflicting client_secret in Basic header and form body",
                );
            }
            if form.client_id.is_empty() {
                form.client_id = decoded_id;
            }
            if form.client_secret.is_empty() {
                form.client_secret = decoded_secret;
            }
            basic_raw_id = Some(raw_id);
            basic_raw_secret = Some(raw_secret);
        }
    }

    let resolved_client_id = if oauth.client_id_allowed(&form.client_id) {
        form.client_id.clone()
    } else if let Some(ref raw_id) = basic_raw_id {
        if oauth.client_id_allowed(raw_id) {
            raw_id.clone()
        } else {
            return invalid_client_response(used_basic, "Unknown client_id");
        }
    } else {
        return invalid_client_response(used_basic, "Unknown client_id");
    };

    let expected_secret = oauth.client_secret.as_deref().filter(|s| !s.is_empty());
    let secret_supplied = used_basic || !form.client_secret.is_empty();
    let secret_matches = |expected: &str| -> bool {
        (!form.client_secret.is_empty() && constant_time_eq_str(&form.client_secret, expected))
            || basic_raw_secret
                .as_deref()
                .is_some_and(|raw| !raw.is_empty() && constant_time_eq_str(raw, expected))
    };

    match oauth.token_auth_mode {
        OAuthTokenAuthMode::ClientSecret => {
            let Some(expected) = expected_secret else {
                return invalid_client_response(used_basic, "Client secret is not configured");
            };
            if !secret_supplied || !secret_matches(expected) {
                return invalid_client_response(used_basic, "Invalid client_secret");
            }
        }
        OAuthTokenAuthMode::Auto => {
            if secret_supplied {
                let Some(expected) = expected_secret else {
                    return invalid_client_response(used_basic, "Client secret is not supported");
                };
                if !secret_matches(expected) {
                    return invalid_client_response(used_basic, "Invalid client_secret");
                }
            }
        }
        OAuthTokenAuthMode::None => {}
    }

    if form.code.is_empty() {
        return token_error("invalid_grant", "code is required");
    }
    if !valid_code_verifier(&form.code_verifier) {
        return token_error("invalid_grant", "Invalid code_verifier");
    }

    let code_data = {
        let mut pending = oauth.pending.lock().expect("oauth pending lock");
        pending.remove(&form.code)
    };
    let Some(code_data) = code_data else {
        return token_error(
            "invalid_grant",
            "Unknown or already-used authorization code",
        );
    };
    if unix_now() > code_data.expires_at {
        return token_error("invalid_grant", "Authorization code expired");
    }
    if !constant_time_eq_str(&code_data.client_id, &resolved_client_id) {
        return token_error("invalid_grant", "client_id mismatch");
    }
    if !constant_time_eq_str(&code_data.redirect_uri, &form.redirect_uri) {
        return token_error("invalid_grant", "redirect_uri mismatch");
    }
    if !verify_pkce(&form.code_verifier, &code_data.code_challenge) {
        return token_error("invalid_grant", "PKCE verification failed");
    }

    let issuer = if code_data.server_url.trim().is_empty() {
        server_url.trim_end_matches('/').to_string()
    } else {
        code_data.server_url.trim_end_matches('/').to_string()
    };
    match create_access_token(&issuer, &oauth.token_secret, OAUTH_TOKEN_TTL_SECONDS) {
        Ok(access_token) => (
            StatusCode::OK,
            [(CACHE_CONTROL, "no-store"), (PRAGMA, "no-cache")],
            axum::Json(json!({
                "access_token": access_token,
                "token_type": "Bearer",
                "expires_in": OAUTH_TOKEN_TTL_SECONDS
            })),
        )
            .into_response(),
        Err(_) => token_error("server_error", "Failed to issue access token"),
    }
}

fn create_access_token(server_url: &str, token_secret: &str, ttl: i64) -> Result<String, ()> {
    let now = unix_now() as i64;
    let claims = TokenClaims {
        iss: server_url.to_string(),
        aud: server_url.to_string(),
        iat: now,
        exp: now + ttl,
        scope: "mcp".into(),
    };
    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(token_secret.as_bytes()),
    )
    .map_err(|_| ())
}

fn verify_pkce(code_verifier: &str, code_challenge: &str) -> bool {
    let digest = Sha256::digest(code_verifier.as_bytes());
    let expected = URL_SAFE_NO_PAD.encode(digest);
    constant_time_eq_str(&expected, code_challenge)
}

fn valid_code_verifier(verifier: &str) -> bool {
    (43..=128).contains(&verifier.len())
        && verifier
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '.' | '_' | '~'))
}

enum BasicAuthHeader {
    Absent,
    Malformed,
    Parsed {
        decoded_id: String,
        decoded_secret: String,
        raw_id: String,
        raw_secret: String,
    },
}

fn parse_basic_auth_header(headers: &HeaderMap) -> BasicAuthHeader {
    let Some(header_value) = headers.get(AUTHORIZATION) else {
        return BasicAuthHeader::Absent;
    };
    let Ok(header) = header_value.to_str() else {
        return BasicAuthHeader::Malformed;
    };
    let trimmed = header.trim();
    if trimmed.is_empty() {
        return BasicAuthHeader::Absent;
    }
    if trimmed.len() < 6 || !trimmed[..6].eq_ignore_ascii_case("basic ") {
        return BasicAuthHeader::Malformed;
    }
    let encoded = trimmed[6..].trim();
    let Ok(decoded) = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(encoded))
    else {
        return BasicAuthHeader::Malformed;
    };
    let Ok(text) = String::from_utf8(decoded) else {
        return BasicAuthHeader::Malformed;
    };
    let Some((raw_id, raw_secret)) = text.split_once(':') else {
        return BasicAuthHeader::Malformed;
    };
    BasicAuthHeader::Parsed {
        decoded_id: form_url_decode(raw_id),
        decoded_secret: form_url_decode(raw_secret),
        raw_id: raw_id.to_string(),
        raw_secret: raw_secret.to_string(),
    }
}

fn form_url_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn invalid_client_response(used_basic: bool, description: &str) -> Response {
    if used_basic {
        (
            StatusCode::UNAUTHORIZED,
            [
                (WWW_AUTHENTICATE, "Basic realm=\"coding-tools-mcp\""),
                (CACHE_CONTROL, "no-store"),
                (PRAGMA, "no-cache"),
            ],
            axum::Json(json!({
                "error": "invalid_client",
                "error_description": description
            })),
        )
            .into_response()
    } else {
        token_error("invalid_client", description)
    }
}

fn token_error(error: &str, description: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        [(CACHE_CONTROL, "no-store"), (PRAGMA, "no-cache")],
        axum::Json(json!({
            "error": error,
            "error_description": description
        })),
    )
        .into_response()
}

fn html_error(message: &str, status: StatusCode) -> Response {
    (status, Html(format!("<h2>Error</h2><p>{message}</p>"))).into_response()
}

fn login_page(
    client_id: &str,
    redirect_uri: &str,
    code_challenge: &str,
    code_challenge_method: &str,
    state: &str,
    error: &str,
    workspace_path: Option<&str>,
) -> String {
    let error_block = if error.is_empty() {
        String::new()
    } else {
        format!("<p style=\"color:red\">{}</p>", html_escape(error))
    };
    let workspace_block = workspace_path
        .filter(|path| !path.is_empty())
        .map(|path| format!("<p>Workspace: <code>{}</code></p>", html_escape(path)))
        .unwrap_or_default();
    format!(
        "<!DOCTYPE html><html lang='en'><head><meta charset='utf-8'>\
        <title>Authorize MCP Server</title>\
        <style>body{{font-family:sans-serif;max-width:380px;margin:4rem auto;padding:1rem}}\
        input{{width:100%;padding:.5rem;margin:.4rem 0;box-sizing:border-box}}\
        button{{width:100%;padding:.7rem;background:#0066cc;color:#fff;border:none;cursor:pointer}}</style>\
        </head><body>\
        <h2>Authorize Coding Tools MCP</h2>\
        {workspace_block}\
        <p>Client: <strong>{}</strong></p>\
        <p>Redirect URI: <code>{}</code></p>\
        {error_block}\
        <form method='POST' action='/oauth/authorize'>\
        <input type='hidden' name='client_id' value='{}'>\
        <input type='hidden' name='redirect_uri' value='{}'>\
        <input type='hidden' name='code_challenge' value='{}'>\
        <input type='hidden' name='code_challenge_method' value='{}'>\
        <input type='hidden' name='state' value='{}'>\
        <label>Password<input type='password' name='password' autocomplete='current-password' required></label>\
        <button type='submit'>Authorize</button>\
        </form></body></html>",
        html_escape(client_id),
        html_escape(redirect_uri),
        html_escape(client_id),
        html_escape(redirect_uri),
        html_escape(code_challenge),
        html_escape(code_challenge_method),
        html_escape(state),
    )
}

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\"', "&quot;")
        .replace('\'', "&#39;")
}

fn urlencoding_encode(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue_auth_code(
        oauth: &OAuthRuntime,
        client_id: &str,
        verifier: &str,
        redirect_uri: &str,
    ) -> String {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let redirect = authorize_post(
            oauth,
            AuthorizeForm {
                client_id: client_id.into(),
                redirect_uri: redirect_uri.into(),
                code_challenge: challenge,
                code_challenge_method: "S256".into(),
                state: "state".into(),
                password: "test-password".into(),
            },
            "https://lb.example.com",
        );
        assert_eq!(redirect.status(), StatusCode::SEE_OTHER);
        let location = redirect
            .headers()
            .get(axum::http::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .expect("redirect location");
        location
            .split(['?', '&'])
            .find_map(|part| part.strip_prefix("code="))
            .expect("code param")
            .to_string()
    }

    #[test]
    fn token_exchange_without_client_secret() {
        use axum::http::HeaderMap;

        let oauth = OAuthRuntime::new(
            "https://lb.example.com".into(),
            "chatgpt-client-test".into(),
            None,
            "test-password".into(),
            "token-signing-secret".into(),
        );
        let verifier = "dBjftJeZ4CVP-mB92Kpru-AEJvkQlLgi3ThpmQ45N_Xyo";
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let redirect_uri = "https://chatgpt.com/connector/oauth/test";
        let redirect = authorize_post(
            &oauth,
            AuthorizeForm {
                client_id: "chatgpt-client-test".into(),
                redirect_uri: redirect_uri.into(),
                code_challenge: challenge,
                code_challenge_method: "S256".into(),
                state: "state".into(),
                password: "test-password".into(),
            },
            "https://lb.example.com",
        );
        assert_eq!(redirect.status(), StatusCode::SEE_OTHER);
        let code = {
            let pending = oauth.pending.lock().expect("lock");
            pending.keys().next().cloned().unwrap()
        };

        let response = token_exchange(
            &oauth,
            &HeaderMap::new(),
            TokenForm {
                grant_type: "authorization_code".into(),
                code,
                redirect_uri: redirect_uri.into(),
                code_verifier: verifier.into(),
                client_id: "chatgpt-client-test".into(),
                client_secret: String::new(),
            },
            "https://lb.example.com",
        );
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn auto_mode_accepts_basic_post_and_none_while_rejecting_wrong_secret() {
        use axum::body::Body;
        use axum::extract::{Form, FromRequest};
        use axum::http::header::CONTENT_TYPE;
        use axum::http::Request;
        let verifier = "dBjftJeZ4CVP-mB92Kpru-AEJvkQlLgi3ThpmQ45N_Xyo";
        let redirect_uri = "https://chatgpt.com/connector_platform_oauth_redirect";
        let oauth = OAuthRuntime::new(
            "https://lb.example.com".into(),
            "chatgpt-client-test".into(),
            Some("s3cr3t+value%20!".into()),
            "test-password".into(),
            "token-signing-secret".into(),
        )
        .with_token_auth_mode(OAuthTokenAuthMode::Auto);

        // 1. client_secret_basic with RFC 6749 form-urlencoded Basic header & empty form client_id
        let code_basic = issue_auth_code(&oauth, "chatgpt-client-test", verifier, redirect_uri);
        let mut basic_headers = HeaderMap::new();
        let basic_creds = base64::engine::general_purpose::STANDARD
            .encode("chatgpt-client-test:s3cr3t%2Bvalue%2520%21");
        basic_headers.insert(
            AUTHORIZATION,
            format!("Basic {basic_creds}").parse().unwrap(),
        );
        let form_body = format!(
            "grant_type=authorization_code&code={code_basic}&redirect_uri={redirect_uri}&code_verifier={verifier}"
        );
        let req = Request::builder()
            .method("POST")
            .uri("/oauth/token")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form_body))
            .unwrap();
        let Form(basic_form) = Form::<TokenForm>::from_request(req, &())
            .await
            .expect("Axum Form<TokenForm> must deserialize without client_id in body");
        let resp_basic =
            token_exchange(&oauth, &basic_headers, basic_form, "https://lb.example.com");
        assert_eq!(resp_basic.status(), StatusCode::OK);

        // 2. client_secret_post
        let code_post = issue_auth_code(&oauth, "chatgpt-client-test", verifier, redirect_uri);
        let resp_post = token_exchange(
            &oauth,
            &HeaderMap::new(),
            TokenForm {
                grant_type: "authorization_code".into(),
                code: code_post,
                redirect_uri: redirect_uri.into(),
                code_verifier: verifier.into(),
                client_id: "chatgpt-client-test".into(),
                client_secret: "s3cr3t+value%20!".into(),
            },
            "https://lb.example.com",
        );
        assert_eq!(resp_post.status(), StatusCode::OK);

        // 3. PKCE public client (none) without client_secret
        let code_none = issue_auth_code(&oauth, "chatgpt-client-test", verifier, redirect_uri);
        let resp_none = token_exchange(
            &oauth,
            &HeaderMap::new(),
            TokenForm {
                grant_type: "authorization_code".into(),
                code: code_none,
                redirect_uri: redirect_uri.into(),
                code_verifier: verifier.into(),
                client_id: "chatgpt-client-test".into(),
                client_secret: String::new(),
            },
            "https://lb.example.com",
        );
        assert_eq!(resp_none.status(), StatusCode::OK);

        // 4. Wrong client_secret in Auto mode MUST be rejected
        let code_wrong = issue_auth_code(&oauth, "chatgpt-client-test", verifier, redirect_uri);
        let mut wrong_basic = HeaderMap::new();
        let wrong_creds =
            base64::engine::general_purpose::STANDARD.encode("chatgpt-client-test:wrong-secret");
        wrong_basic.insert(
            AUTHORIZATION,
            format!("Basic {wrong_creds}").parse().unwrap(),
        );
        let resp_wrong = token_exchange(
            &oauth,
            &wrong_basic,
            TokenForm {
                grant_type: "authorization_code".into(),
                code: code_wrong,
                redirect_uri: redirect_uri.into(),
                code_verifier: verifier.into(),
                client_id: String::new(),
                client_secret: String::new(),
            },
            "https://lb.example.com",
        );
        assert_eq!(resp_wrong.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn strict_client_secret_mode_rejects_missing_secret() {
        let verifier = "dBjftJeZ4CVP-mB92Kpru-AEJvkQlLgi3ThpmQ45N_Xyo";
        let redirect_uri = "https://chatgpt.com/connector_platform_oauth_redirect";
        let oauth = OAuthRuntime::new(
            "https://lb.example.com".into(),
            "chatgpt-client-test".into(),
            Some("strict-secret".into()),
            "test-password".into(),
            "token-signing-secret".into(),
        )
        .with_token_auth_mode(OAuthTokenAuthMode::ClientSecret);

        let code = issue_auth_code(&oauth, "chatgpt-client-test", verifier, redirect_uri);
        let resp = token_exchange(
            &oauth,
            &HeaderMap::new(),
            TokenForm {
                grant_type: "authorization_code".into(),
                code,
                redirect_uri: redirect_uri.into(),
                code_verifier: verifier.into(),
                client_id: "chatgpt-client-test".into(),
                client_secret: String::new(),
            },
            "https://lb.example.com",
        );
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn pkce_round_trip() {
        let verifier = "dBjftJeZ4CVP-mB92Kpru-AEJvkQlLgi3ThpmQ45N_Xyo";
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        assert!(verify_pkce(verifier, &challenge));
    }

    #[test]
    fn unauthorized_oauth_response_advertises_protected_resource_metadata() {
        let origin = format!("{}://127.0.0.1:28766", "http");
        let oauth = OAuthRuntime::new(
            origin.clone(),
            "chatgpt-client-test".into(),
            None,
            "test-password".into(),
            "token-signing-secret".into(),
        );
        let trailing = format!("{origin}/");
        let response = verify_oauth_bearer_header(&HeaderMap::new(), &oauth, &trailing)
            .expect("unauthorized response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let expected = format!(
            "Bearer realm=\"coding-tools-mcp\", resource_metadata=\"{origin}/.well-known/oauth-protected-resource\""
        );
        assert_eq!(response.headers()[WWW_AUTHENTICATE], expected);
    }
}
