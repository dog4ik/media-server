use std::str::FromStr;

use axum::{
    extract::FromRequestParts,
    http::{self, request::Parts},
    response::IntoResponse,
};
use reqwest::StatusCode;

use crate::eventing::http_messages::Sid;

use super::EventParseError;

// UNSUBSCRIBE publisher path HTTP/1.1
// HOST: publisher host:publisher port
// SID: uuid:subscription UUID
#[derive(Debug)]
pub struct UnsubscribeMessage {
    pub path: String,
    pub host: String,
    pub sid: uuid::Uuid,
}

impl<S: Sync> FromRequestParts<S> for UnsubscribeMessage {
    type Rejection = EventParseError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Self::from_parts(parts)
    }
}

impl UnsubscribeMessage {
    pub fn from_request(r: http::Request<axum::body::Body>) -> Result<Self, EventParseError> {
        let (parts, _) = r.into_parts();
        Self::from_parts(&parts)
    }

    pub fn from_parts(parts: &Parts) -> Result<Self, EventParseError> {
        if parts.method.as_str() != "UNSUBSCRIBE" {
            return Err(EventParseError::InvalidHttpMethod);
        }
        let path = parts.uri.to_string();
        let headers = &parts.headers;
        let sid = headers
            .get("sid")
            .and_then(|v| v.to_str().ok())
            .ok_or(EventParseError::MalformedData)
            .and_then(Sid::from_str)?
            .into();

        let host = headers
            .get("host")
            .ok_or(EventParseError::MalformedData)?
            .to_str()?
            .to_string();

        Ok(Self { path, host, sid })
    }
}

/// An SID header field and one of NT or CALLBACK header fields are present
pub(super) fn incompatible_header_response() -> http::Response<axum::body::Body> {
    (StatusCode::BAD_REQUEST).into_response()
}

/// An SID does not correspond to a known, un-expired subscription or the SID header field is missing or empty.
pub(super) fn precondition_failed_response() -> http::Response<axum::body::Body> {
    (StatusCode::PRECONDITION_FAILED).into_response()
}
