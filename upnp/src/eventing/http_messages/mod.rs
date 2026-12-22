use std::{collections::HashMap, fmt::Display, str::FromStr, time::Duration};

use axum::response::IntoResponse;
use reqwest::StatusCode;
use uuid::Uuid;

use crate::templates::UpnpAgent;

pub(super) mod notify;
pub(super) mod resubscribe;
pub(super) mod subscribe;
pub(super) mod unsubscribe;

/// Wrapper around duration header value e.g. `TIMEOUT: Second-_requested_subscription_duration`
struct HttpDuration(Duration);

impl HttpDuration {
    const PREFIX: &str = "Second-";
}
impl Display for HttpDuration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}", Self::PREFIX, self.0.as_secs())
    }
}

impl FromStr for HttpDuration {
    type Err = EventParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.strip_prefix(Self::PREFIX)
            .and_then(|v| v.parse().ok())
            .ok_or(EventParseError::MalformedData)
            .map(Duration::from_secs)
            .map(Self)
    }
}

/// Wrapper around uuid to handle `uuid:` prefix during parsing and serialization
#[derive(Debug)]
pub struct Sid(uuid::Uuid);
impl Sid {
    const PREFIX: &str = "uuid:";
}

impl Display for Sid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}", Self::PREFIX, self.0)
    }
}

impl FromStr for Sid {
    type Err = EventParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.strip_prefix(Self::PREFIX)
            .and_then(|v| Uuid::parse_str(v).ok())
            .ok_or(EventParseError::MalformedData)
            .map(Sid)
    }
}

impl From<Sid> for uuid::Uuid {
    fn from(value: Sid) -> Self {
        value.0
    }
}

#[derive(Debug)]
pub enum EventParseError {
    MalformedData,
    MaxCallbackListExceeded,
    InvalidHttpMethod,
}

impl IntoResponse for EventParseError {
    fn into_response(self) -> axum::response::Response {
        match self {
            Self::MaxCallbackListExceeded | Self::MalformedData => StatusCode::PRECONDITION_FAILED,
            Self::InvalidHttpMethod => StatusCode::METHOD_NOT_ALLOWED,
        }
        .into_response()
    }
}

impl From<reqwest::header::ToStrError> for EventParseError {
    fn from(_: reqwest::header::ToStrError) -> Self {
        Self::MalformedData
    }
}

impl From<uuid::Error> for EventParseError {
    fn from(_: uuid::Error) -> Self {
        Self::MalformedData
    }
}

impl std::error::Error for EventParseError {}

impl Display for EventParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EventParseError::MalformedData => write!(f, "Unexpected data format"),
            EventParseError::MaxCallbackListExceeded => write!(f, "Callback list size exceeded"),
            EventParseError::InvalidHttpMethod => write!(f, "Unexpected http method"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::{
        body::Body,
        http::{Request, StatusCode, request::Builder},
        response::IntoResponse,
    };
    use url::Url;
    use uuid::{Uuid, uuid};

    use super::{
        resubscribe::ResubscribeMessage,
        subscribe::{SubscribeResponse, SubscriptionMessage},
        unsubscribe::UnsubscribeMessage,
    };
    use crate::{
        ssdp::NotificationType,
        templates::{SpecVersion, UpnpAgent},
    };

    const PUBLISHER_PATH: &str = "/upnp/content_directory/event.xml";
    const PUBLISHER_HOST: &str = "192.0.2.10:8080";
    const SUBSCRIPTION_ID: Uuid = uuid!("c2a1cfae-429c-4aa5-9b9b-e85477bbf6ef");
    const SID_HEADER: &str = "uuid:c2a1cfae-429c-4aa5-9b9b-e85477bbf6ef";

    fn event_request(method: &str) -> Builder {
        Request::builder()
            .method(method)
            .uri(PUBLISHER_PATH)
            .header("Host", PUBLISHER_HOST)
    }

    #[test]
    fn parse_subscribe_request() {
        let request = event_request("SUBSCRIBE")
            .header("CALLBACK", "<http://192.168.2.20:8081/events>")
            .header("NT", "upnp:event")
            .header("TIMEOUT", "Second-3600")
            .header("STATEVAR", "SystemUpdateID,ContainerUpdateIDs")
            .body(Body::empty())
            .unwrap();

        let message = SubscriptionMessage::from_request(request).unwrap();
        assert_eq!(message.path, PUBLISHER_PATH);
        assert_eq!(message.host, PUBLISHER_HOST);
        assert_eq!(
            message.callback.into_inner(),
            [Url::parse("http://192.168.2.20:8081/events").unwrap()]
        );
        assert!(matches!(message.nt, NotificationType::Event));
        assert_eq!(message.timeout, Some(Duration::from_secs(3600)));
        assert_eq!(
            message.statevar.as_deref(),
            Some("SystemUpdateID,ContainerUpdateIDs")
        );
    }

    #[test]
    fn parse_renewal_request() {
        let request = event_request("SUBSCRIBE")
            .header("SID", SID_HEADER)
            .header("TIMEOUT", "Second-2700")
            .body(Body::empty())
            .unwrap();

        let message = ResubscribeMessage::from_request(request).unwrap();
        assert_eq!(message.path, PUBLISHER_PATH);
        assert_eq!(message.host, PUBLISHER_HOST);
        assert_eq!(message.sid, SUBSCRIPTION_ID);
        assert_eq!(message.timeout, Some(Duration::from_secs(2700)));
    }

    #[test]
    fn parse_unsubscribe_request() {
        let request = event_request("UNSUBSCRIBE")
            .header("SID", SID_HEADER)
            .body(Body::empty())
            .unwrap();

        let message = UnsubscribeMessage::from_request(request).unwrap();
        assert_eq!(message.path, PUBLISHER_PATH);
        assert_eq!(message.host, PUBLISHER_HOST);
        assert_eq!(message.sid, SUBSCRIPTION_ID);
    }

    #[test]
    fn serialize_subscribe_response() {
        let agent = UpnpAgent {
            os: "Linux".into(),
            os_version: "1".into(),
            upnp_version: SpecVersion::upnp_v2(),
            product: "MediaServer".into(),
            product_version: "1".into(),
        };
        let response = SubscribeResponse {
            user_agent: &agent,
            timeout: Duration::from_secs(3600),
            accepted_statevar: Some("SystemUpdateID".into()),
            sid: SUBSCRIPTION_ID,
            date: time::OffsetDateTime::UNIX_EPOCH,
        }
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["sid"], SID_HEADER);
        assert_eq!(response.headers()["timeout"], "Second-3600");
        assert_eq!(response.headers()["accepted-statevar"], "SystemUpdateID");
        assert_eq!(response.headers()["content-length"], "0");
    }
}
