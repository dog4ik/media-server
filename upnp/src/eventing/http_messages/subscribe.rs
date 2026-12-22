use std::{
    collections::HashMap,
    fmt::Display,
    str::FromStr,
    time::{Duration, SystemTime},
};

use axum::{
    extract::FromRequestParts,
    http::{self, HeaderMap, HeaderName, HeaderValue, request::Parts},
    response::IntoResponse,
};
use axum_extra::headers::{ContentLength, Date, HeaderMapExt, Server};
use quick_xml::events::Event;
use reqwest::{StatusCode, Url};

use super::{EventParseError, HttpDuration};

use crate::{ssdp::NotificationType, templates::UpnpAgent};

// SUBSCRIBE <publisher path> HTTP/1.1
// HOST: publisher host:publisher port
// USER-AGENT: OS/version UPnP/2.0 product/version
// CALLBACK: <delivery URL>
// NT: upnp:event
// TIMEOUT: Second-requested subscription duration
// STATEVAR: CSV of Statevariables
#[derive(Debug)]
pub struct SubscriptionMessage {
    pub path: String,
    pub user_agent: Option<UpnpAgent>,
    pub host: String,
    pub callback: CallbackList,
    pub nt: NotificationType,
    /// Timeout of the subscription in seconds
    pub timeout: Option<Duration>,
    pub statevar: Option<String>,
}

impl<S: Sync> FromRequestParts<S> for SubscriptionMessage {
    type Rejection = EventParseError;

    async fn from_request_parts(
        parts: &mut http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        Self::from_parts(parts)
    }
}

impl SubscriptionMessage {
    pub fn from_request(r: http::Request<axum::body::Body>) -> Result<Self, EventParseError> {
        let (parts, _) = r.into_parts();
        Self::from_parts(&parts)
    }

    pub fn from_parts(parts: &Parts) -> Result<Self, EventParseError> {
        if parts.method.as_str() != "SUBSCRIBE" {
            return Err(EventParseError::InvalidHttpMethod);
        }
        let headers = &parts.headers;

        Ok(Self {
            path: parts.uri.to_string(),
            user_agent: headers
                .get("user-agent")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| UpnpAgent::from_str(v).ok()),
            host: headers
                .get("host")
                .ok_or(EventParseError::MalformedData)?
                .to_str()?
                .to_string(),
            callback: headers
                .get("callback")
                .ok_or(EventParseError::MalformedData)?
                .to_str()?
                .parse()?,
            nt: headers
                .get("nt")
                .ok_or(EventParseError::MalformedData)?
                .to_str()?
                .parse()
                .map_err(|_| EventParseError::MalformedData)?,
            timeout: headers
                .get("timeout")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| HttpDuration::from_str(v).ok())
                .map(|HttpDuration(duration)| duration),
            statevar: headers
                .get("statevar")
                .and_then(|v| v.to_str().ok())
                .map(|v| v.to_string()),
        })
    }
}

/// Field value contains location to send event messages to.
///
/// If there is more than one URL, when the service sends events, it will try these URLs in order until one succeeds. One or more
/// URLs each enclosed by angle brackets ("<" and ">"). Each URL shall be an HTTP over TCP URL (prefixed by
/// "http://"). The device shall not truncate this URL in any way; if insufficient memory is available to store the
/// entire CALLBACK URL, the device shall reject the subscription. At least one of the delivery URLs shall be
/// reachable by the device.
#[derive(Debug, Clone)]
pub struct CallbackList(Vec<Url>);

impl CallbackList {
    pub fn into_inner(self) -> Vec<Url> {
        self.0
    }
}

const MAX_CALLBACK_COUNT: usize = 10;

impl Display for CallbackList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.len() == 1 {
            return write!(f, "{}", self.0[0]);
        }

        for val in &self.0 {
            write!(f, "<{val}>")?;
        }
        Ok(())
    }
}

impl FromStr for CallbackList {
    type Err = EventParseError;

    fn from_str(mut s: &str) -> Result<Self, Self::Err> {
        fn parse_url(s: &str) -> Result<Url, EventParseError> {
            let url = Url::parse(s).map_err(|e| {
                tracing::debug!("Callback url parse error: {e}");
                EventParseError::MalformedData
            })?;
            // The subscription request containing a delivery URL not on the same network segment as the
            // fully qualified event subscription URL shall not be accepted. For private networks this means
            // that the delivery URL provided will adhere to the following IP ranges
            // 10.0.0.0 - 10.255.255.255 (10/8 prefix)
            // 172.16.0.0 - 172.31.255.255 (172.16/12 prefix)
            // 192.168.0.0 - 192.168.255.255 (192.168/16 prefix)
            match url.scheme() {
                "http" | "https" => {}
                _ => {
                    tracing::debug!(%url, "Non https schemas are not supported");
                    return Err(EventParseError::MalformedData);
                }
            }

            match url.host() {
                Some(url::Host::Ipv4(ipv4)) if ipv4.is_private() => Ok(url),
                Some(_) => {
                    tracing::debug!(%url, "Non private ipv4 host");
                    Err(EventParseError::MalformedData)
                }
                None => {
                    tracing::debug!("Callback url is missing host");
                    Err(EventParseError::MalformedData)
                }
            }
        }

        if !s.starts_with('<') {
            return Ok(Self(vec![parse_url(s)?]));
        }

        let mut url_list = Vec::new();
        while !s.is_empty() {
            if url_list.len() + 1 > MAX_CALLBACK_COUNT {
                return Err(EventParseError::MaxCallbackListExceeded);
            }
            s = s.strip_prefix("<").ok_or(EventParseError::MalformedData)?;
            let (url, rest) = s.split_once(">").ok_or(EventParseError::MalformedData)?;
            s = rest;
            url_list.push(parse_url(url)?);
        }
        Ok(Self(url_list))
    }
}

impl Display for SubscriptionMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "SUBSCRIBE {publisher_path} HTTP/1.1\r\n\
HOST: {host}\r\n\
CALLBACK: {callback}\r\n\
NT: {nt}\r\n",
            publisher_path = self.path,
            host = self.host,
            callback = self.callback,
            nt = self.nt,
        )?;

        if let Some(timeout) = self.timeout {
            write!(f, "TIMEOUT: Second-{}\r\n", timeout.as_secs())?;
        }

        if let Some(user_agent) = &self.user_agent {
            write!(f, "USER-AGENT: {user_agent}\r\n")?;
        }

        if let Some(statevar) = &self.statevar {
            write!(f, "STATEVAR: {statevar}\r\n")?;
        }

        write!(f, "\r\n")
    }
}

#[derive(Debug)]
pub struct SubscribeResponse<'a> {
    pub user_agent: &'a UpnpAgent,
    pub timeout: Duration,
    pub accepted_statevar: Option<String>,
    /// Field value contains Subscription Identifier.
    ///
    /// Shall be universally unique. Shall begin with `uuid:`.
    /// Defined by UPnP vendor. See clause 1.1.4, “UUID format and recommended generation algorithms” for the
    /// mandatory UUID format
    pub sid: uuid::Uuid,
    pub date: time::OffsetDateTime,
}

impl SubscribeResponse<'_> {
    pub fn date_fmt(&self) -> String {
        let format = time::format_description::parse_borrowed::<3>(
            "[weekday repr:short], [day padding:zero] [month repr:short] [year] [hour]:[minute]:[second] GMT"
        )
        .expect("date format definition parsing is infallible");
        self.date
            .format(&format)
            .expect("date formatting is infallible")
    }

    pub fn headers(&self) -> HeaderMap {
        let mut map = HeaderMap::new();

        map.typed_insert(ContentLength(0));
        map.typed_insert(
            Server::from_str(&self.user_agent.to_string())
                .expect("user agent is valid server format"),
        );
        map.typed_insert(Date::from(SystemTime::now()));

        map.insert(
            HeaderName::from_static("sid"),
            format!("uuid:{}", self.sid).parse().expect("uuid is ascii"),
        );

        map.insert(
            HeaderName::from_static("timeout"),
            HttpDuration(self.timeout)
                .to_string()
                .parse()
                .expect("duration is ascii"),
        );

        if let Some(accepted_statevar) = &self.accepted_statevar {
            map.insert(
                HeaderName::from_static("accepted-statevar"),
                accepted_statevar.parse().expect("statevar is ascii"),
            );
        }

        map
    }
}

impl IntoResponse for SubscribeResponse<'_> {
    fn into_response(self) -> axum::response::Response {
        self.headers().into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url1() -> Url {
        Url::parse("http://192.168.1.69/path?key=value&value=key").unwrap()
    }
    fn url2() -> Url {
        Url::parse("http://192.168.0.0").unwrap()
    }

    #[test]
    fn parse_callback_list() {
        assert_eq!(
            CallbackList::from_str(&url1().to_string()).unwrap().0,
            vec![url1()]
        );
        assert_eq!(
            CallbackList::from_str(&format!("<{}><{}>", url1(), url2()))
                .unwrap()
                .0,
            vec![url1(), url2()]
        );

        CallbackList::from_str("<>").unwrap_err();

        CallbackList::from_str("<https://192.168.1.69<.com>").unwrap_err();
        CallbackList::from_str("<https://192.168.1.69>>").unwrap_err();
        CallbackList::from_str("<https://192.168.1.69>extra>").unwrap_err();
        CallbackList::from_str("<https://192.168.1.69>extra").unwrap_err();
    }

    #[test]
    fn format_callback_list() {
        assert_eq!(CallbackList(vec![url1()]).to_string(), url1().to_string());
        assert_eq!(
            CallbackList(vec![url1(), url2()]).to_string(),
            format!("<{}><{}>", url1(), url2())
        );
    }

    #[test]
    fn callback_list_size_limit() {
        let mut list = String::from("");
        let formatted = format!("<{}>", url1());
        for i in 0..MAX_CALLBACK_COUNT {
            list.push_str(&formatted);
        }

        CallbackList::from_str(&list).unwrap();
        list.push_str(&formatted);
        CallbackList::from_str(&list).unwrap_err();
    }
}
