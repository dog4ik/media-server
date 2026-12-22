use std::{collections::HashMap, fmt::Display, str::FromStr, sync::Arc, time::Duration};

use anyhow::Context;
use axum::{extract::FromRequest, http, response::IntoResponse};
use reqwest::StatusCode;
use time::OffsetDateTime;

use crate::{
    eventing::{
        http_messages::{subscribe::SubscribeResponse, unsubscribe::UnsubscribeMessage},
        subscribers_store::{Subscription, SubscriptionsMemoryStorage},
    },
    ssdp::NotificationType,
    state::UpnpState,
    templates::UpnpAgent,
};

mod http_messages;
pub mod subscribers_store;

pub struct SubscriptionError(StatusCode);

const DEFAULT_SUBSCRIPTION_DURATION: Duration = Duration::from_mins(30);

impl SubscriptionError {
    /// An SID header field and one of NT or CALLBACK header fields are present.
    const INCOMPATIBLE_HEADER_FIELD: Self = Self(StatusCode::BAD_REQUEST);
    /// CALLBACK header field is missing or does not contain a valid HTTP URL;
    /// or the NT header field does not equal upnp:event.
    const PRECONDITION_FAILED: Self = Self(StatusCode::PRECONDITION_FAILED);
}

pub async fn handle_event(
    request: http::Request<axum::body::Body>,
    state: Arc<UpnpState>,
) -> Result<http::Response<axum::body::Body>, StatusCode> {
    // The renewal message uses the same method as the subscription message, but the two
    // messages use a disjoint set of header fields; renewal uses SID and subscription uses NT and CALLBACK.
    // A message that includes SID and either of NT or CALLBACK header fields is an error.
    match request.method().as_str() {
        "SUBSCRIBE" if !request.headers().contains_key("sid") => {
            tracing::debug!(headers = ?request.headers(), "Got subscribe message");
            let request = http_messages::subscribe::SubscriptionMessage::from_request(request)
                .map_err(|e| {
                    tracing::warn!("Failed to parse subscription message: {e}");
                    StatusCode::PRECONDITION_FAILED
                })?;
            let timeout = request.timeout.unwrap_or(DEFAULT_SUBSCRIPTION_DURATION);
            let Some(sid) = state.subscriptions.insert_subscription(Subscription::new(
                request.callback.clone().into_inner(),
                timeout,
                request.statevar.clone(),
            )) else {
                return Err(StatusCode::INTERNAL_SERVER_ERROR);
            };
            let url_list = request.callback.into_inner();

            {
                let state = state.clone();
                tokio::spawn(async move {
                    /// Sleep a little so the client can get handler response with sid.
                    /// Otherwise there is a chance client will not see the sid.
                    ///
                    /// That is unfortunate because there is no convenient way (yet) to run code after request is
                    /// flushed in axum.
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    http_messages::notify::send_notify_request(
                        &state.http_client,
                        &url_list,
                        sid,
                        0,
                        /// TODO: get the fucking state values
                        vec![],
                    )
                    .await
                });
            }

            Ok(SubscribeResponse {
                user_agent: &state.agent,
                timeout,
                accepted_statevar: request.statevar,
                sid,
                date: OffsetDateTime::now_utc(),
            }
            .into_response())
        }
        "SUBSCRIBE" => {
            if request.headers().contains_key("nt") || request.headers().contains_key("callback") {
                return Err(StatusCode::BAD_REQUEST);
            }
            let resubscribe = http_messages::resubscribe::ResubscribeMessage::from_request(request)
                .map_err(|e| {
                    tracing::warn!("Failed to parse resubscription message: {e}");
                    StatusCode::PRECONDITION_FAILED
                })?;
            let timeout = resubscribe.timeout.unwrap_or(DEFAULT_SUBSCRIPTION_DURATION);
            match state
                .subscriptions
                .renew_subscription(resubscribe.sid, timeout)
            {
                Some(statevar) => Ok(SubscribeResponse {
                    user_agent: &state.agent,
                    timeout,
                    accepted_statevar: statevar,
                    sid: resubscribe.sid,
                    date: OffsetDateTime::now_utc(),
                }
                .into_response()),
                None => Err(StatusCode::PRECONDITION_FAILED),
            }
        }
        "UNSUBSCRIBE" => {
            let unsubscribe = http_messages::unsubscribe::UnsubscribeMessage::from_request(request)
                .map_err(|e| {
                    tracing::warn!("Failed to parse unsubscribe message: {e}");
                    StatusCode::PRECONDITION_FAILED
                })?;
            match state.subscriptions.cancel_subscription(unsubscribe.sid) {
                Some(_) => Ok(StatusCode::OK.into_response()),
                None => Err(StatusCode::PRECONDITION_FAILED),
            }
        }
        _ => Err(StatusCode::NOT_FOUND),
    }
}
