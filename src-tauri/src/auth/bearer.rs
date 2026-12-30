use axum::http::{
    header::{AUTHORIZATION, WWW_AUTHENTICATE},
    HeaderMap, StatusCode,
};
use axum::response::{IntoResponse, Response};

fn bearer_unauthorized(message: &'static str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(WWW_AUTHENTICATE, "Bearer realm=\"coding-tools-mcp\"")],
        message,
    )
        .into_response()
}

pub fn verify_bearer_header(headers: &HeaderMap, expected: &str) -> Option<Response> {
    let Some(header_value) = headers.get(AUTHORIZATION) else {
        return Some(bearer_unauthorized("Missing Authorization header"));
    };

    let Ok(header_str) = header_value.to_str() else {
        return Some(bearer_unauthorized("Invalid Authorization header"));
    };

    let Some(token) = header_str.strip_prefix("Bearer ").map(str::trim) else {
        return Some(bearer_unauthorized("Invalid bearer token"));
    };

    if !constant_time_eq_str(token, expected) {
        return Some(bearer_unauthorized("Invalid bearer token"));
    }

    None
}

pub(crate) fn constant_time_eq_str(left: &str, right: &str) -> bool {
    constant_time_eq(left.as_bytes(), right.as_bytes())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right.iter())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_bearer_token() {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, "Bearer secret-token".parse().unwrap());
        assert!(verify_bearer_header(&headers, "secret-token").is_none());
    }

    #[test]
    fn rejects_missing_or_invalid_bearer_token() {
        let headers = HeaderMap::new();
        let missing = verify_bearer_header(&headers, "secret-token").expect("missing header");
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            missing.headers()[WWW_AUTHENTICATE],
            "Bearer realm=\"coding-tools-mcp\""
        );

        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, "Basic secret-token".parse().unwrap());
        assert!(verify_bearer_header(&headers, "secret-token").is_some());

        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, "Bearer wrong".parse().unwrap());
        assert!(verify_bearer_header(&headers, "secret-token").is_some());
    }
}
