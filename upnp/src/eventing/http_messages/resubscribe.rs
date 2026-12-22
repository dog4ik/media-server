use std::{str::FromStr, time::Duration};

use axum::{
    extract::FromRequestParts,
    http::{self, HeaderValue, request::Parts},
};

use crate::eventing::http_messages::Sid;

use super::{EventParseError, HttpDuration};

#[derive(Debug)]
pub struct ResubscribeMessage {
    pub sid: uuid::Uuid,
    pub host: String,
    pub path: String,
    pub timeout: Option<Duration>,
}

impl<S: Sync> FromRequestParts<S> for ResubscribeMessage {
    type Rejection = EventParseError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Self::from_parts(parts)
    }
}

impl ResubscribeMessage {
    pub fn from_request<T>(request: http::Request<T>) -> Result<Self, EventParseError> {
        let (parts, _) = request.into_parts();
        Self::from_parts(&parts)
    }

    pub fn from_parts(parts: &Parts) -> Result<Self, EventParseError> {
        if parts.method.as_str() != "SUBSCRIBE" {
            return Err(EventParseError::InvalidHttpMethod);
        }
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

        let timeout = headers
            .get("timeout")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| HttpDuration::from_str(v).ok())
            .map(|HttpDuration(duration)| duration);

        Ok(Self {
            host,
            path: parts.uri.to_string(),
            timeout,
            sid,
        })
    }
}
