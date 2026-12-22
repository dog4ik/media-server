use std::{fmt::Debug, str::FromStr, time::Duration};

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use axum_extra::headers::{ContentType, Header, HeaderMapExt};
use quick_xml::events::{BytesDecl, BytesText, Event};
use reqwest::{IntoUrl, Method, Response};

use crate::{
    IntoXml,
    service_variables::IntoUpnpValue,
    ssdp::{NotificationSubType, NotificationType},
};

/// To acknowledge receipt of this event message, a subscriber shall respond within 30 seconds
const NOTIFY_ACK_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub(crate) struct UpnpProperty {
    pub key: String,
    pub value: String,
}

impl IntoXml for UpnpProperty {
    fn write_xml(&self, w: &mut crate::XmlWriter) -> std::io::Result<()> {
        w.create_element("e:property").write_inner_content(|w| {
            w.create_element(&self.key)
                .write_text_content(BytesText::new(&self.value))?;
            Ok(())
        })?;
        Ok(())
    }
}

#[derive(Debug)]
pub struct NotifyPayload {
    properties: Vec<UpnpProperty>,
}

impl IntoXml for NotifyPayload {
    fn write_xml(&self, w: &mut crate::XmlWriter) -> std::io::Result<()> {
        w.write_event(Event::Decl(BytesDecl::new("1.0", Some("UTF-8"), None)))?;
        w.create_element("e:propertyset")
            .with_attribute(("xmlns:e", "urn:schemas-upnp-org:event-1-0"))
            .write_inner_content(|w| {
                for element in &self.properties {
                    element.write_xml(w)?;
                }
                Ok(())
            })?;
        Ok(())
    }
}

#[tracing::instrument(skip_all, fields(sid, seq))]
pub(crate) async fn send_notify_request(
    client: &reqwest::Client,
    urls: &[impl AsRef<str> + Debug],
    sid: uuid::Uuid,
    seq: u32,
    properties: Vec<UpnpProperty>,
) -> reqwest::Result<()> {
    let mut headers = HeaderMap::new();

    headers.insert(
        ContentType::name(),
        HeaderValue::from_static("text/xml; charset=\"utf-8\""),
    );
    headers.insert(
        HeaderName::from_static("nt"),
        HeaderValue::from_str(&NotificationType::Event.to_string()).expect("upnp:event literal"),
    );
    headers.insert(
        HeaderName::from_static("nts"),
        HeaderValue::from_static("upnp:propchange"),
    );
    headers.insert(HeaderName::from_static("seq"), HeaderValue::from(seq));
    headers.insert(
        HeaderName::from_static("sid"),
        HeaderValue::from_str(&format!("uuid:{}", sid)).expect("uuid is ascii"),
    );

    let payload = NotifyPayload { properties }
        .to_xml_string()
        .expect("serialization not fail");

    tracing::debug!(%payload, ?headers, ?urls, "Sending event notification");
    for url in urls {
        let url = url.as_ref();
        match client
            .request(Method::from_str("NOTIFY").unwrap(), url)
            .body(payload.clone())
            .headers(headers.clone())
            .timeout(NOTIFY_ACK_TIMEOUT)
            .send()
            .await
            .and_then(Response::error_for_status)
        {
            Ok(r) => {
                tracing::info!(status = %r.status(), "Successfully sent event notification");
                return Ok(());
            }
            Err(e) => {
                tracing::warn!(url, "Failed to send notify message: {e}");
            }
        };
    }
    tracing::error!(?urls, "Failed to succussefuly notify any of the event urls");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{IntoXml, NotifyPayload, UpnpProperty};

    #[test]
    fn serialize_notify_payload() {
        let payload = NotifyPayload {
            properties: vec![UpnpProperty {
                key: "SystemUpdateID".into(),
                value: "42".into(),
            }],
        };

        assert_eq!(
            payload.to_xml_string().unwrap(),
            concat!(
                r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0">"#,
                "<e:property><SystemUpdateID>42</SystemUpdateID></e:property>",
                "</e:propertyset>",
            )
        );
    }
}
