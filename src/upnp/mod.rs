use std::{sync::Arc, time::Duration};

use connection_manager::MediaServerConnectionManager;
use content_directory::MediaServerContentDirectory;
use tokio_util::sync::CancellationToken;
use upnp::{
    config::UpnpConfig,
    connection_manager::ConnectionManagerService,
    content_directory::ContentDirectoryService,
    device_description::Icon,
    router::UpnpRouter,
    ssdp::SsdpListenerConfig,
    state::UpnpState,
    templates::{SpecVersion, UpnpAgent},
};

use crate::{app_state::AppState, config, db::DbActions, utils};

pub mod connection_manager;
/// Service for UI devices to browse the content on the server and to obtain detailed information about
/// individual content objects
pub mod content_directory;

#[derive(Debug)]
pub struct Upnp {
    pub router: UpnpRouter<AppState>,
}

const RETRY_TIME: Duration = Duration::from_secs(5);

async fn sleep_with_cancel(sleep_duration: Duration, cancellation_token: &CancellationToken) {
    tokio::select! {
        _ = tokio::time::sleep(sleep_duration) => {}
        _ = cancellation_token.cancelled() => {}
    }
}

#[tracing::instrument(level = "debug", parent = None, fields(ssdp_config))]
async fn run_retry_ssdp(
    mut ssdp_config: SsdpListenerConfig,
    state: Arc<UpnpState>,
    cancellation_token: CancellationToken,
) {
    let mut is_enabled_watcher = config::CONFIG.watch_value::<config::UpnpEnabled>();
    let mut ttl_watcher = config::CONFIG.watch_value::<config::UpnpTtl>();
    loop {
        if is_enabled_watcher.current_value().0 {
            let mut listener =
                match upnp::ssdp::SsdpListener::bind(ssdp_config.clone(), state.clone()).await {
                    Ok(listener) => listener,
                    Err(err) => {
                        tracing::error!(
                            "Failed to bind ssdp listener: {err}, retrying in {:?}",
                            RETRY_TIME
                        );
                        tokio::select! {
                            _ = tokio::time::sleep(RETRY_TIME) => {}
                            _ = cancellation_token.cancelled() => {
                                return;
                            }
                        }
                        continue;
                    }
                };
            tokio::select! {
                res = listener.listen(cancellation_token.clone()) => {
                    match res {
                        Ok(_) => {
                            return
                        },
                        Err(err) => {
                            tracing::error!("Ssdp listener failed: {err}, retrying in {:?}", RETRY_TIME);
                            sleep_with_cancel(RETRY_TIME, &cancellation_token).await;
                        }
                    }
                },
                new_ttl = ttl_watcher.watch_change() => {
                    tracing::warn!("Detected config change, recreating listener");
                    ssdp_config.ttl = Some(new_ttl.0);
                },
                new_enabled = is_enabled_watcher.watch_change() => {
                    tracing::debug!("SSDP enabled changed to: {}", new_enabled.0);
                },
            };
            if !cancellation_token.is_cancelled() {
                if let Err(e) = listener.handle_shutdown().await {
                    tracing::error!("Failed to gracefully shutdown ssdp listener: {e}");
                };
            } else {
                return;
            }
        } else {
            tokio::select! {
                _ = is_enabled_watcher.watch_change() => {}
                _ = cancellation_token.cancelled() => {
                    return;
                }
            }
        }
    }
}

impl Upnp {
    #[tracing::instrument(name = "upnp_init", skip_all)]
    pub async fn init(app_state: AppState) -> Self {
        let os = &config::APP_RESOURCES.os;
        let os_version = &config::APP_RESOURCES.os_version;
        let product_version = config::APP_RESOURCES.app_version;
        let cancellation_token = app_state.cancelation_token.child_token();
        let tracker = app_state.tasks.tracker.clone();
        let (config::Port(port), config::UpnpTtl(ttl), config::UpnpFriendlyName(friendly_name)) =
            config::CONFIG.get_values();

        let uuid = app_state.db.get_uuid().await.unwrap_or_else(|_| {
            tracing::error!("Failed to get uuid, using random one");
            uuid::Uuid::new_v4()
        });

        tracing::debug!("Server uuid: {uuid}");
        let agent = UpnpAgent {
            os: os.to_string(),
            os_version: os_version.to_string(),
            upnp_version: SpecVersion::upnp_v2(),
            product: config::AppResources::APP_NAME.to_string(),
            product_version: product_version.to_string(),
        };

        let ssdp_config = upnp::ssdp::SsdpListenerConfig {
            location_port: port,
            ttl: Some(ttl),
        };

        let upnp_config = UpnpConfig {
            agent,
            device_config: upnp::config::DeviceConfig {
                uuid,
                urn: upnp::urn::URN::media_server(),
                friendly_name,
                manufacturer: "media-server".into(),
                manufacturer_url: Some("https://github.com/dog4ik".into()),
                model_description: Some("The media server".into()),
                model_name: "Media server".to_string(),
                model_number: Some(product_version.to_string()),
                model_url: Some("https://github.com/dog4ik/media-server".into()),
                serial_number: None,
                icon_list: vec![
                    Icon {
                        mimetype: "image/webp".into(),
                        width: 32,
                        height: 32,
                        depth: 25,
                        url: "/logo.webp".into(),
                    },
                    Icon {
                        mimetype: "image/png".into(),
                        width: 32,
                        height: 32,
                        depth: 25,
                        url: "/logo.png".into(),
                    },
                    Icon {
                        mimetype: "image/jpeg".into(),
                        width: 32,
                        height: 32,
                        depth: 25,
                        url: "/logo.jpeg".into(),
                    },
                ],
                presentation_url: None,
            },
        };

        let state = Arc::new(UpnpState::new(
            upnp_config,
            rand::random(),
            app_state.http_client.clone(),
        ));

        tracker.spawn(run_retry_ssdp(
            ssdp_config,
            state.clone(),
            cancellation_token,
        ));

        let mut router = upnp::router::UpnpRouter::new("/upnp".to_string(), state);
        match utils::local_addr().await {
            Ok(local_addr) => {
                let server_location = format!("http://{}:{}", local_addr.ip(), port);
                let content_directory =
                    MediaServerContentDirectory::new(app_state, server_location);
                let content_directory = ContentDirectoryService::new(content_directory);
                let connection_manager = MediaServerConnectionManager;
                let connection_manager = ConnectionManagerService::new(connection_manager);
                router = router.register_service(content_directory);
                router = router.register_service(connection_manager);
            }
            Err(e) => {
                tracing::error!("Failed to resolve server local address: {e}");
                tracing::warn!("Skipping initiation of upnp services");
            }
        }

        Self { router }
    }
}
