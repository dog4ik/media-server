use reqwest::Client;
use tokio::sync::watch;

use crate::{
    config::UpnpConfig, device_description::DeviceDescription,
    eventing::subscribers_store::SubscriptionsMemoryStorage, templates::UpnpAgent,
};

#[derive(Debug)]
pub struct UpnpState {
    pub description: watch::Sender<DeviceDescription<'static>>,
    pub boot_id: u32,
    pub http_client: Client,
    pub root_device_id: uuid::Uuid,
    pub agent: UpnpAgent,
    pub subscriptions: SubscriptionsMemoryStorage,
}

impl UpnpState {
    pub fn new(config: UpnpConfig, boot_id: u32, http_client: Client) -> Self {
        let root_device_id = config.device_config.uuid;
        let description = DeviceDescription::new(config.device_config);
        let subscriptions = SubscriptionsMemoryStorage::new();
        let (sender, _) = watch::channel(description);
        Self {
            boot_id,
            description: sender,
            http_client,
            subscriptions,
            agent: config.agent,
            root_device_id,
        }
    }

    pub fn update_description<F>(&self, update: F)
    where
        F: FnOnce(&mut DeviceDescription<'static>),
    {
        self.description.send_if_modified(|v| {
            let old_id = v.config_id;
            update(v);
            v.config_id = 0;
            let new_id = v.calculate_hash();
            v.config_id = old_id;
            old_id == new_id
        });
    }

    pub fn config_id(&self) -> u32 {
        self.description.borrow().config_id
    }
}
