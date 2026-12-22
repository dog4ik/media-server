use std::sync::Arc;

use anyhow::Context;
use axum::{
    Router,
    http::HeaderMap,
    routing::{any, get, post},
};
use axum_extra::headers::{self, HeaderMapExt};
use tracing::Instrument;

#[derive(Debug)]
pub struct UpnpRouter<S> {
    base: String,
    state: Arc<UpnpState>,
    router: Router<S>,
}

impl<S> From<UpnpRouter<S>> for Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    fn from(upnp_router: UpnpRouter<S>) -> Self {
        Router::new().nest(&upnp_router.base, upnp_router.router)
    }
}

use crate::{
    action::{ActionError, ActionPayload, InArgumentPayload, IntoValueList},
    eventing,
    service::UpnpService,
    state::UpnpState,
};

use super::{
    action::{ActionResponse, SoapMessage},
    service::Service,
};

pub const DESC_PATH: &str = "/devicedesc.xml";

impl<T: Clone + Send + Sync + 'static> UpnpRouter<T> {
    pub fn new(base: String, state: Arc<UpnpState>) -> Self {
        let desc_state = state.clone();
        let serve_description = move || async move {
            tracing::debug!("Serving device description");

            let device_desc = desc_state
                .description
                .borrow()
                .to_xml()
                .expect("description serialized without errors");

            let mut headers = HeaderMap::new();
            headers.typed_insert(headers::ContentType::xml());
            (headers, device_desc)
        };
        let router = Router::new().route(DESC_PATH, get(serve_description));
        Self {
            base,
            router,
            state,
        }
    }

    pub fn register_service<S: Service + Send + Sync + Clone + 'static>(
        mut self,
        service: S,
    ) -> Self {
        let state = self.state.clone();
        let base_path = format!("/{}", S::NAME);
        let control_path = format!("{base_path}/control.xml");
        let event_path = format!("{base_path}/event.xml");
        let scpd_path = format!("{base_path}/scpd.xml");
        let service = UpnpService::new(service);

        let action_service = service.clone();

        let action_handler = |headers: HeaderMap, body: String| {
            let span = tracing::info_span!(
                "soap_action",
                service = %S::URN,
                action = tracing::field::Empty,
            );
            async move {
                let mut header = headers
                    .get("soapaction")
                    .context("get soapaction header")?
                    .to_str()
                    .context("convert header to string")?;
                if let Some(stripped) = header.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                    header = stripped;
                }
                let (_urn, action_name) =
                    header.split_once('#').context("split soapaction header")?;
                tracing::Span::current().record("action", action_name);
                tracing::info!(%action_name, "Action invoked");
                let action: SoapMessage<ActionPayload<InArgumentPayload>> =
                    SoapMessage::from_xml(body.as_bytes())?;
                let action = action.into_inner();

                if action.name() != action_name {
                    tracing::warn!(
                        "Inconsintence in soapaction header and action_payload: {} vs {}",
                        action_name,
                        action.name(),
                    );
                }
                let expected_action = action_service.find_action(action_name)?;
                let scanner = expected_action.input_scanner(action.arguments);

                let out_arguments = action_service
                    .s
                    .control_handler(action_name, scanner)
                    .await?
                    .into_value_list();

                let args = expected_action.map_out_variables(out_arguments);

                let action_response = ActionResponse {
                    service_urn: S::URN,
                    action_name: action_name.to_string(),
                    args,
                };
                Ok::<_, ActionError>(action_response)
            }
            .instrument(span)
        };
        let scpd = S::service_description()
            .to_xml()
            .expect("services serialize without errors");
        let scpd_handler = || async move {
            let mut headers = HeaderMap::new();
            headers.typed_insert(headers::ContentType::xml());
            let response = String::from_utf8(scpd).unwrap();
            Ok::<_, ActionError>((headers, response))
        };

        let event_handler = |request: axum::http::Request<axum::body::Body>| async move {
            // service.s.event_handler(request).await;
            eventing::handle_event(request, state).await
        };

        self.router = self.router.route(&scpd_path, get(scpd_handler));
        self.router = self.router.route(&control_path, post(action_handler));
        self.router = self.router.route(&event_path, any(event_handler));
        self
    }
}
