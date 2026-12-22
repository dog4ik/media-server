use uuid::Uuid;

use crate::{device_description::Icon, templates::UpnpAgent, urn::URN};

#[derive(Debug)]
pub struct UpnpConfig {
    pub agent: UpnpAgent,
    pub device_config: DeviceConfig,
}

#[derive(Debug)]
pub struct DeviceConfig {
    pub urn: URN,
    pub friendly_name: String,
    /// Manufacturer name. Should be < 64 characters.
    pub manufacturer: String,
    pub manufacturer_url: Option<String>,
    /// Should be < 128 characters
    pub model_description: Option<String>,
    pub model_name: String,
    pub model_number: Option<String>,
    pub model_url: Option<String>,
    pub serial_number: Option<String>,
    pub icon_list: Vec<Icon<'static>>,
    pub presentation_url: Option<String>,
    pub uuid: Uuid,
}
