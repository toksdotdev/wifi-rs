use crate::{
    connectivity::{Connectivity, WifiConnectionError},
    hotspot::{WifiHotspot, WifiHotspotError},
    platform::{Config, WifiError, WifiInterface},
};
use std::collections::HashMap;
use std::convert::TryFrom;
use std::fmt;
use std::io;
use std::thread;
use std::time::{Duration, Instant};
use zbus::blocking::connection::Builder as DbusBuilder;
use zbus::blocking::{Connection as DbusConnection, Proxy};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

const NM_DESTINATION: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const NM_INTERFACE: &str = "org.freedesktop.NetworkManager";
const NM_SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";
const NM_SETTINGS_INTERFACE: &str = "org.freedesktop.NetworkManager.Settings";
const NM_SETTINGS_CONNECTION_INTERFACE: &str =
    "org.freedesktop.NetworkManager.Settings.Connection";
const NM_DEVICE_INTERFACE: &str = "org.freedesktop.NetworkManager.Device";
const NM_DEVICE_WIRELESS_INTERFACE: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const NM_ACCESS_POINT_INTERFACE: &str = "org.freedesktop.NetworkManager.AccessPoint";
const NM_ACTIVE_CONNECTION_INTERFACE: &str = "org.freedesktop.NetworkManager.Connection.Active";

const NM_DEVICE_TYPE_WIFI: u32 = 2;
const NM_ACTIVE_CONNECTION_STATE_ACTIVATED: u32 = 2;
const NM_ACTIVE_CONNECTION_STATE_DEACTIVATING: u32 = 3;
const NM_ACTIVE_CONNECTION_STATE_DEACTIVATED: u32 = 4;

const NM_802_11_AP_FLAGS_PRIVACY: u32 = 0x0000_0001;
const NM_802_11_AP_SEC_KEY_MGMT_PSK: u32 = 0x0000_0100;
const NM_802_11_AP_SEC_KEY_MGMT_SAE: u32 = 0x0000_0400;

const DBUS_METHOD_TIMEOUT: Duration = Duration::from_secs(15);
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(200);
const SCAN_TIMEOUT: Duration = Duration::from_secs(5);
const SCAN_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Name of the group upon which the hotspot would be created.
/// This name must be fixed, in order to still interact with
/// the same hotspot previously created.
const HOTSPOT_GROUP: &str = "Hotspot";

type SavedSettings = HashMap<String, HashMap<String, OwnedValue>>;

#[derive(Debug)]
pub struct Connection {}

/// Wireless network interface for linux operating system.
#[derive(Debug)]
pub struct Linux {
    pub(crate) connection: Option<Connection>,
    pub(crate) interface: String,
    interface_explicit: bool,
}

/// Configuration for a wireless hotspot.
pub struct HotspotConfig {
    /// The band to broadcast network on.
    band: Option<HotspotBand>,
    /// The channel to broadcast network on.
    channel: Option<Channel>,
}

/// Function to create a new config object.
#[allow(dead_code)]
impl HotspotConfig {
    pub fn new(band: Option<HotspotBand>, channel: Option<Channel>) -> HotspotConfig {
        HotspotConfig { band, channel }
    }
}

/// Band type of wireless hotspot.
#[allow(dead_code)]
#[derive(Debug)]
pub enum HotspotBand {
    /// Band `A`
    A,
    /// Band `BG`
    Bg,
}

impl fmt::Display for HotspotBand {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "{}",
            match self {
                HotspotBand::A => "a",
                HotspotBand::Bg => "bg",
            }
        )
    }
}

/// Channel to broadcast wireless hotspot on.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub enum Channel {
    /// Channel 1
    One = 1,
    /// Channel 2
    Two = 2,
    /// Channel 3
    Three = 3,
    /// Channel 4
    Four = 4,
    /// Channel 5
    Five = 5,
    /// Channel 6
    Six = 6,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SecurityMode {
    Open,
    Wep,
    WpaPsk,
    Sae,
}

struct MatchedAccessPoint {
    path: OwnedObjectPath,
    security: SecurityMode,
    strength: u8,
}

enum ScanOutcome {
    Matched(MatchedAccessPoint),
    IncompatibleSecurity,
    NotFound,
}

impl Linux {
    pub fn new(config: Option<Config>) -> Self {
        let explicit_interface = config.and_then(|cfg| cfg.interface);
        Linux {
            connection: None,
            interface: explicit_interface.unwrap_or("wlan0").to_string(),
            interface_explicit: explicit_interface.is_some(),
        }
    }

    fn resolve_wifi_device(
        &self,
        bus: &DbusConnection,
    ) -> Result<(OwnedObjectPath, String), io::Error> {
        let nm = nm_proxy(bus)?;

        if let Ok(path) = nm.call::<_, _, OwnedObjectPath>("GetDeviceByIpIface", &(&self.interface,))
        {
            let dev_proxy = Proxy::new(bus, NM_DESTINATION, path.as_ref(), NM_DEVICE_INTERFACE)
                .map_err(dbus_err_to_io)?;
            let dev_type: u32 = dev_proxy
                .get_property("DeviceType")
                .map_err(dbus_err_to_io)?;
            drop(dev_proxy);
            if dev_type == NM_DEVICE_TYPE_WIFI {
                return Ok((path, self.interface.clone()));
            }
            if self.interface_explicit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Network interface '{}' is not a Wi-Fi device", self.interface),
                ));
            }
        }

        if !self.interface_explicit {
            let devices: Vec<OwnedObjectPath> = nm.call("GetDevices", &()).map_err(dbus_err_to_io)?;

            for dev_path in devices {
                let dev_proxy =
                    Proxy::new(bus, NM_DESTINATION, dev_path.as_ref(), NM_DEVICE_INTERFACE)
                        .map_err(dbus_err_to_io)?;
                let dev_type: u32 = dev_proxy
                    .get_property("DeviceType")
                    .map_err(dbus_err_to_io)?;
                if dev_type == NM_DEVICE_TYPE_WIFI {
                    let iface_name: String = dev_proxy
                        .get_property("Interface")
                        .map_err(dbus_err_to_io)?;
                    drop(dev_proxy);
                    return Ok((dev_path, iface_name));
                }
            }
        }

        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "Wi-Fi interface '{}' not found in NetworkManager",
                self.interface
            ),
        ))
    }
}

fn system_bus() -> Result<DbusConnection, io::Error> {
    DbusBuilder::system()
        .map_err(dbus_err_to_io)?
        .method_timeout(DBUS_METHOD_TIMEOUT)
        .build()
        .map_err(dbus_err_to_io)
}

fn nm_proxy(bus: &DbusConnection) -> Result<Proxy<'_>, io::Error> {
    Proxy::new(bus, NM_DESTINATION, NM_PATH, NM_INTERFACE).map_err(dbus_err_to_io)
}

fn dbus_err_to_io(err: zbus::Error) -> io::Error {
    io::Error::new(io::ErrorKind::Other, err.to_string())
}

fn root_object_path() -> ObjectPath<'static> {
    ObjectPath::from_static_str_unchecked("/")
}

fn is_unknown_dbus_object(err: &zbus::Error) -> bool {
    match err {
        zbus::Error::FDO(fdo_err) => matches!(
            fdo_err.as_ref(),
            zbus::fdo::Error::UnknownObject(_) | zbus::fdo::Error::UnknownInterface(_)
        ),
        zbus::Error::MethodError(name, _, _) => {
            name.as_str().contains("UnknownObject") || name.as_str().contains("UnknownInterface")
        }
        _ => false,
    }
}

fn wait_for_activation(
    bus: &DbusConnection,
    active_conn_path: &OwnedObjectPath,
    timeout: Duration,
) -> Result<bool, io::Error> {
    let deadline = Instant::now() + timeout;
    let active_proxy = Proxy::new(
        bus,
        NM_DESTINATION,
        active_conn_path.as_ref(),
        NM_ACTIVE_CONNECTION_INTERFACE,
    )
    .map_err(dbus_err_to_io)?;

    loop {
        match active_proxy.get_property::<u32>("State") {
            Ok(state) if state == NM_ACTIVE_CONNECTION_STATE_ACTIVATED => return Ok(true),
            Ok(state)
                if state == NM_ACTIVE_CONNECTION_STATE_DEACTIVATING
                    || state == NM_ACTIVE_CONNECTION_STATE_DEACTIVATED =>
            {
                return Ok(false);
            }
            Ok(_) => {}
            Err(err) if is_unknown_dbus_object(&err) => {
                // NetworkManager removes the ActiveConnection object when activation fails.
                return Ok(false);
            }
            Err(err) => return Err(dbus_err_to_io(err)),
        }

        if Instant::now() >= deadline {
            return Ok(false);
        }

        thread::sleep(POLL_INTERVAL);
    }
}

fn setting_str<'a>(settings: &'a SavedSettings, section: &str, key: &str) -> Option<&'a str> {
    settings
        .get(section)
        .and_then(|s| s.get(key))
        .and_then(|v| <&str>::try_from(v).ok())
}

fn setting_bytes(settings: &SavedSettings, section: &str, key: &str) -> Option<Vec<u8>> {
    settings
        .get(section)
        .and_then(|s| s.get(key))
        .and_then(|v| <Vec<u8>>::try_from(v.try_clone().ok()?).ok())
}

fn is_managed_hotspot_settings(settings: &SavedSettings, interface_filter: Option<&str>) -> bool {
    if setting_str(settings, "connection", "id") != Some(HOTSPOT_GROUP) {
        return false;
    }
    if setting_str(settings, "connection", "type") != Some("802-11-wireless") {
        return false;
    }
    if setting_str(settings, "802-11-wireless", "mode") != Some("ap") {
        return false;
    }
    if let Some(target_iface) = interface_filter {
        if let Some(conn_iface) = setting_str(settings, "connection", "interface-name") {
            if !conn_iface.is_empty() && conn_iface != target_iface {
                return false;
            }
        }
    }
    true
}

fn list_saved_connections(bus: &DbusConnection) -> Result<Vec<OwnedObjectPath>, io::Error> {
    let settings_proxy = Proxy::new(bus, NM_DESTINATION, NM_SETTINGS_PATH, NM_SETTINGS_INTERFACE)
        .map_err(dbus_err_to_io)?;
    settings_proxy
        .call("ListConnections", &())
        .map_err(dbus_err_to_io)
}

fn get_connection_settings(
    bus: &DbusConnection,
    conn_path: &OwnedObjectPath,
) -> Result<SavedSettings, io::Error> {
    let conn_proxy = Proxy::new(
        bus,
        NM_DESTINATION,
        conn_path.as_ref(),
        NM_SETTINGS_CONNECTION_INTERFACE,
    )
    .map_err(dbus_err_to_io)?;
    conn_proxy.call("GetSettings", &()).map_err(dbus_err_to_io)
}

fn get_connection_secrets(
    bus: &DbusConnection,
    conn_path: &OwnedObjectPath,
    section: &str,
) -> Result<SavedSettings, io::Error> {
    let conn_proxy = Proxy::new(
        bus,
        NM_DESTINATION,
        conn_path.as_ref(),
        NM_SETTINGS_CONNECTION_INTERFACE,
    )
    .map_err(dbus_err_to_io)?;
    conn_proxy
        .call("GetSecrets", &(section,))
        .map_err(dbus_err_to_io)
}

fn find_managed_hotspot_connection(
    bus: &DbusConnection,
    interface_filter: Option<&str>,
) -> Result<Option<(OwnedObjectPath, SavedSettings)>, io::Error> {
    for conn_path in list_saved_connections(bus)? {
        let settings = match get_connection_settings(bus, &conn_path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        if is_managed_hotspot_settings(&settings, interface_filter) {
            return Ok(Some((conn_path, settings)));
        }
    }
    Ok(None)
}

fn find_compatible_saved_wifi_connection(
    bus: &DbusConnection,
    ssid: &str,
    password: &str,
    interface_name: &str,
    security: SecurityMode,
) -> Result<Option<OwnedObjectPath>, io::Error> {
    let target_ssid = ssid.as_bytes();
    for conn_path in list_saved_connections(bus)? {
        let settings = match get_connection_settings(bus, &conn_path) {
            Ok(s) => s,
            Err(_) => continue,
        };

        if setting_str(&settings, "connection", "type") != Some("802-11-wireless") {
            continue;
        }
        if setting_str(&settings, "802-11-wireless", "mode")
            .unwrap_or("infrastructure")
            != "infrastructure"
        {
            continue;
        }
        if setting_bytes(&settings, "802-11-wireless", "ssid").as_deref() != Some(target_ssid) {
            continue;
        }
        if let Some(conn_iface) = setting_str(&settings, "connection", "interface-name") {
            if !conn_iface.is_empty() && conn_iface != interface_name {
                continue;
            }
        }

        let has_sec_section = settings.contains_key("802-11-wireless-security");
        match security {
            SecurityMode::Open => {
                if !has_sec_section && password.is_empty() {
                    return Ok(Some(conn_path));
                }
            }
            SecurityMode::Wep | SecurityMode::WpaPsk | SecurityMode::Sae => {
                if !has_sec_section || password.is_empty() {
                    continue;
                }
                let expected_mgmt = match security {
                    SecurityMode::Wep => "none",
                    SecurityMode::WpaPsk => "wpa-psk",
                    SecurityMode::Sae => "sae",
                    SecurityMode::Open => unreachable!(),
                };
                if setting_str(&settings, "802-11-wireless-security", "key-mgmt")
                    != Some(expected_mgmt)
                {
                    continue;
                }
                if let Ok(secrets) =
                    get_connection_secrets(bus, &conn_path, "802-11-wireless-security")
                {
                    let key_field = if security == SecurityMode::Wep {
                        "wep-key0"
                    } else {
                        "psk"
                    };
                    if setting_str(&secrets, "802-11-wireless-security", key_field)
                        == Some(password)
                    {
                        return Ok(Some(conn_path));
                    }
                }
            }
        }
    }
    Ok(None)
}

fn delete_saved_connection(
    bus: &DbusConnection,
    conn_path: &OwnedObjectPath,
) -> Result<(), io::Error> {
    let conn_proxy = Proxy::new(
        bus,
        NM_DESTINATION,
        conn_path.as_ref(),
        NM_SETTINGS_CONNECTION_INTERFACE,
    )
    .map_err(dbus_err_to_io)?;

    conn_proxy
        .call::<_, _, ()>("Delete", &())
        .map_err(dbus_err_to_io)
}

fn update_saved_connection_values(
    bus: &DbusConnection,
    conn_path: &OwnedObjectPath,
    settings: HashMap<&str, HashMap<&str, Value<'_>>>,
) -> Result<(), io::Error> {
    let conn_proxy = Proxy::new(
        bus,
        NM_DESTINATION,
        conn_path.as_ref(),
        NM_SETTINGS_CONNECTION_INTERFACE,
    )
    .map_err(dbus_err_to_io)?;

    conn_proxy
        .call::<_, _, ()>("Update", &(settings,))
        .map_err(dbus_err_to_io)
}

fn update_saved_connection_owned(
    bus: &DbusConnection,
    conn_path: &OwnedObjectPath,
    settings: &SavedSettings,
) -> Result<(), io::Error> {
    let conn_proxy = Proxy::new(
        bus,
        NM_DESTINATION,
        conn_path.as_ref(),
        NM_SETTINGS_CONNECTION_INTERFACE,
    )
    .map_err(dbus_err_to_io)?;

    conn_proxy
        .call::<_, _, ()>("Update", &(settings,))
        .map_err(dbus_err_to_io)
}

fn add_and_activate_connection(
    bus: &DbusConnection,
    settings: HashMap<&str, HashMap<&str, Value<'_>>>,
    device: &OwnedObjectPath,
    specific_object: ObjectPath<'_>,
) -> Result<(OwnedObjectPath, OwnedObjectPath), io::Error> {
    let nm = nm_proxy(bus)?;
    nm.call(
        "AddAndActivateConnection",
        &(settings, device.as_ref(), specific_object),
    )
    .map_err(dbus_err_to_io)
}

fn activate_saved_connection(
    bus: &DbusConnection,
    conn_path: &OwnedObjectPath,
    device: ObjectPath<'_>,
    specific_object: ObjectPath<'_>,
) -> Result<OwnedObjectPath, io::Error> {
    let nm = nm_proxy(bus)?;
    nm.call(
        "ActivateConnection",
        &(conn_path.as_ref(), device, specific_object),
    )
    .map_err(dbus_err_to_io)
}

fn determine_security_mode(flags: u32, wpa_flags: u32, rsn_flags: u32) -> SecurityMode {
    if (flags & NM_802_11_AP_FLAGS_PRIVACY) == 0 && wpa_flags == 0 && rsn_flags == 0 {
        SecurityMode::Open
    } else if wpa_flags == 0 && rsn_flags == 0 {
        SecurityMode::Wep
    } else if (rsn_flags & NM_802_11_AP_SEC_KEY_MGMT_SAE) != 0
        && (rsn_flags & NM_802_11_AP_SEC_KEY_MGMT_PSK) == 0
        && (wpa_flags & NM_802_11_AP_SEC_KEY_MGMT_PSK) == 0
    {
        SecurityMode::Sae
    } else {
        SecurityMode::WpaPsk
    }
}

fn is_security_compatible(mode: SecurityMode, has_password: bool) -> bool {
    if has_password {
        mode != SecurityMode::Open
    } else {
        mode == SecurityMode::Open
    }
}

fn find_access_point(
    bus: &DbusConnection,
    device_path: &OwnedObjectPath,
    ssid: &str,
    has_password: bool,
) -> Result<ScanOutcome, io::Error> {
    let wireless_proxy = Proxy::new(
        bus,
        NM_DESTINATION,
        device_path.as_ref(),
        NM_DEVICE_WIRELESS_INTERFACE,
    )
    .map_err(dbus_err_to_io)?;

    let aps: Vec<OwnedObjectPath> = wireless_proxy
        .call("GetAllAccessPoints", &())
        .map_err(dbus_err_to_io)?;
    let target_bytes = ssid.as_bytes();
    let mut best: Option<MatchedAccessPoint> = None;
    let mut saw_ssid = false;

    for ap_path in aps {
        let ap_proxy = match Proxy::new(
            bus,
            NM_DESTINATION,
            ap_path.as_ref(),
            NM_ACCESS_POINT_INTERFACE,
        ) {
            Ok(p) => p,
            Err(_) => continue,
        };

        let ap_ssid: Vec<u8> = match ap_proxy.get_property("Ssid") {
            Ok(s) => s,
            Err(_) => continue,
        };

        if ap_ssid != target_bytes {
            continue;
        }
        saw_ssid = true;

        let flags: u32 = match ap_proxy.get_property("Flags") {
            Ok(v) => v,
            Err(_) => continue,
        };
        let wpa_flags: u32 = match ap_proxy.get_property("WpaFlags") {
            Ok(v) => v,
            Err(_) => continue,
        };
        let rsn_flags: u32 = match ap_proxy.get_property("RsnFlags") {
            Ok(v) => v,
            Err(_) => continue,
        };
        let strength: u8 = ap_proxy.get_property("Strength").unwrap_or(0);
        let security = determine_security_mode(flags, wpa_flags, rsn_flags);

        if !is_security_compatible(security, has_password) {
            continue;
        }

        let is_better = best.as_ref().map_or(true, |b| strength > b.strength);
        drop(ap_proxy);
        if is_better {
            best = Some(MatchedAccessPoint {
                path: ap_path,
                security,
                strength,
            });
        }
    }

    match best {
        Some(ap) => Ok(ScanOutcome::Matched(ap)),
        None if saw_ssid => Ok(ScanOutcome::IncompatibleSecurity),
        None => Ok(ScanOutcome::NotFound),
    }
}

fn scan_for_access_point(
    bus: &DbusConnection,
    device_path: &OwnedObjectPath,
    ssid: &str,
    has_password: bool,
) -> Result<ScanOutcome, io::Error> {
    let initial = find_access_point(bus, device_path, ssid, has_password)?;
    if matches!(initial, ScanOutcome::Matched(_)) {
        return Ok(initial);
    }

    let wireless_proxy = Proxy::new(
        bus,
        NM_DESTINATION,
        device_path.as_ref(),
        NM_DEVICE_WIRELESS_INTERFACE,
    )
    .map_err(dbus_err_to_io)?;
    let options: HashMap<&str, Value<'_>> = HashMap::new();
    let _ = wireless_proxy.call::<_, _, ()>("RequestScan", &(options,));

    let mut last_outcome = initial;
    let deadline = Instant::now() + SCAN_TIMEOUT;
    while Instant::now() < deadline {
        thread::sleep(SCAN_POLL_INTERVAL);
        last_outcome = find_access_point(bus, device_path, ssid, has_password)?;
        if matches!(last_outcome, ScanOutcome::Matched(_)) {
            return Ok(last_outcome);
        }
    }

    Ok(last_outcome)
}

fn build_connection_settings<'a>(
    ssid: &'a str,
    password: &'a str,
    interface_name: &'a str,
    security: SecurityMode,
    hidden: bool,
) -> HashMap<&'a str, HashMap<&'a str, Value<'a>>> {
    let mut settings: HashMap<&str, HashMap<&str, Value<'_>>> = HashMap::new();

    let mut connection: HashMap<&str, Value<'_>> = HashMap::new();
    connection.insert("id", Value::from(ssid));
    connection.insert("type", Value::from("802-11-wireless"));
    connection.insert("interface-name", Value::from(interface_name));
    settings.insert("connection", connection);

    let mut wireless: HashMap<&str, Value<'_>> = HashMap::new();
    wireless.insert("ssid", Value::from(ssid.as_bytes().to_vec()));
    wireless.insert("mode", Value::from("infrastructure"));
    if hidden {
        wireless.insert("hidden", Value::from(true));
    }
    settings.insert("802-11-wireless", wireless);

    match security {
        SecurityMode::Open => {}
        SecurityMode::Wep => {
            let mut sec: HashMap<&str, Value<'_>> = HashMap::new();
            sec.insert("key-mgmt", Value::from("none"));
            sec.insert("wep-key0", Value::from(password));
            sec.insert("wep-key-type", Value::from(1u32));
            settings.insert("802-11-wireless-security", sec);
        }
        SecurityMode::WpaPsk => {
            let mut sec: HashMap<&str, Value<'_>> = HashMap::new();
            sec.insert("key-mgmt", Value::from("wpa-psk"));
            sec.insert("psk", Value::from(password));
            settings.insert("802-11-wireless-security", sec);
        }
        SecurityMode::Sae => {
            let mut sec: HashMap<&str, Value<'_>> = HashMap::new();
            sec.insert("key-mgmt", Value::from("sae"));
            sec.insert("psk", Value::from(password));
            settings.insert("802-11-wireless-security", sec);
        }
    }

    let mut ipv4: HashMap<&str, Value<'_>> = HashMap::new();
    ipv4.insert("method", Value::from("auto"));
    settings.insert("ipv4", ipv4);

    let mut ipv6: HashMap<&str, Value<'_>> = HashMap::new();
    ipv6.insert("method", Value::from("auto"));
    settings.insert("ipv6", ipv6);

    settings
}

fn build_hotspot_settings<'a>(
    ssid: &'a str,
    password: &'a str,
    interface_name: &'a str,
    configuration: Option<&'a HotspotConfig>,
    existing_uuid: Option<&'a str>,
) -> HashMap<&'a str, HashMap<&'a str, Value<'a>>> {
    let mut settings: HashMap<&str, HashMap<&str, Value<'_>>> = HashMap::new();

    let mut connection: HashMap<&str, Value<'_>> = HashMap::new();
    connection.insert("id", Value::from(HOTSPOT_GROUP));
    connection.insert("type", Value::from("802-11-wireless"));
    connection.insert("interface-name", Value::from(interface_name));
    connection.insert("autoconnect", Value::from(false));
    if let Some(uuid) = existing_uuid {
        connection.insert("uuid", Value::from(uuid));
    }
    settings.insert("connection", connection);

    let mut wireless: HashMap<&str, Value<'_>> = HashMap::new();
    wireless.insert("ssid", Value::from(ssid.as_bytes().to_vec()));
    wireless.insert("mode", Value::from("ap"));

    if let Some(config) = configuration {
        let band_str = match (&config.band, config.channel) {
            (Some(HotspotBand::A), _) => Some("a"),
            (Some(HotspotBand::Bg), _) => Some("bg"),
            // NetworkManager requires `band` whenever `channel` is set;
            // Channel::One..Six are 2.4 GHz (bg) channels.
            (None, Some(_)) => Some("bg"),
            (None, None) => None,
        };
        if let Some(band) = band_str {
            wireless.insert("band", Value::from(band));
        }

        if let Some(channel) = config.channel {
            wireless.insert("channel", Value::from(channel as u32));
        }
    }
    settings.insert("802-11-wireless", wireless);

    if !password.is_empty() {
        let mut security: HashMap<&str, Value<'_>> = HashMap::new();
        security.insert("key-mgmt", Value::from("wpa-psk"));
        security.insert("psk", Value::from(password));
        security.insert("proto", Value::from(vec!["rsn"]));
        security.insert("pairwise", Value::from(vec!["ccmp"]));
        security.insert("group", Value::from(vec!["ccmp"]));
        settings.insert("802-11-wireless-security", security);
    }

    let mut ipv4: HashMap<&str, Value<'_>> = HashMap::new();
    ipv4.insert("method", Value::from("shared"));
    settings.insert("ipv4", ipv4);

    let mut ipv6: HashMap<&str, Value<'_>> = HashMap::new();
    ipv6.insert("method", Value::from("ignore"));
    settings.insert("ipv6", ipv6);

    settings
}

/// Wifi interface for linux operating system.
/// This provides basic functionalities for wifi interface.
impl WifiInterface for Linux {
    /// Check if wireless network adapter is enabled.
    fn is_wifi_enabled() -> Result<bool, WifiError> {
        let bus = system_bus().map_err(WifiError::IoError)?;
        let nm = nm_proxy(&bus).map_err(WifiError::IoError)?;

        let enabled: bool = nm
            .get_property("WirelessEnabled")
            .map_err(|err| WifiError::IoError(dbus_err_to_io(err)))?;
        let hw_enabled: bool = nm
            .get_property("WirelessHardwareEnabled")
            .unwrap_or(true);

        Ok(enabled && hw_enabled)
    }

    /// Turn on the wireless network adapter.
    fn turn_on() -> Result<(), WifiError> {
        let bus = system_bus().map_err(WifiError::IoError)?;
        let nm = nm_proxy(&bus).map_err(WifiError::IoError)?;

        nm.set_property("WirelessEnabled", true).map_err(|err| {
            WifiError::IoError(io::Error::new(io::ErrorKind::Other, err.to_string()))
        })
    }

    /// Turn off the wireless network adapter.
    fn turn_off() -> Result<(), WifiError> {
        let bus = system_bus().map_err(WifiError::IoError)?;
        let nm = nm_proxy(&bus).map_err(WifiError::IoError)?;

        nm.set_property("WirelessEnabled", false).map_err(|err| {
            WifiError::IoError(io::Error::new(io::ErrorKind::Other, err.to_string()))
        })
    }
}

/// Wireless network connectivity functionality.
impl Connectivity for Linux {
    /// Attempts to connect to a wireless network with a given SSID and password.
    fn connect(&mut self, ssid: &str, password: &str) -> Result<bool, WifiConnectionError> {
        if !Linux::is_wifi_enabled().map_err(|err| WifiConnectionError::Other { kind: err })? {
            return Err(WifiConnectionError::Other {
                kind: WifiError::WifiDisabled,
            });
        }

        let bus =
            system_bus().map_err(|err| WifiConnectionError::FailedToConnect(err.to_string()))?;
        let (device_path, iface_name) = self
            .resolve_wifi_device(&bus)
            .map_err(|err| WifiConnectionError::FailedToConnect(err.to_string()))?;

        let has_password = !password.is_empty();
        let scan_outcome = scan_for_access_point(&bus, &device_path, ssid, has_password)
            .map_err(|err| WifiConnectionError::FailedToConnect(err.to_string()))?;

        let (security, hidden, specific_object) = match scan_outcome {
            ScanOutcome::Matched(ref ap) => (ap.security, false, ap.path.as_ref()),
            ScanOutcome::IncompatibleSecurity => return Ok(false),
            ScanOutcome::NotFound => {
                let sec = if has_password {
                    SecurityMode::WpaPsk
                } else {
                    SecurityMode::Open
                };
                (sec, true, root_object_path())
            }
        };

        if let Ok(Some(saved_path)) =
            find_compatible_saved_wifi_connection(&bus, ssid, password, &iface_name, security)
        {
            let active_conn_path = activate_saved_connection(
                &bus,
                &saved_path,
                device_path.as_ref(),
                specific_object,
            )
            .map_err(|err| WifiConnectionError::FailedToConnect(err.to_string()))?;

            let activated = wait_for_activation(&bus, &active_conn_path, ACTIVATION_TIMEOUT)
                .map_err(|err| WifiConnectionError::FailedToConnect(err.to_string()))?;

            if activated {
                self.connection = Some(Connection {});
                return Ok(true);
            }
            return Ok(false);
        }

        let settings = build_connection_settings(ssid, password, &iface_name, security, hidden);

        let (settings_path, active_conn_path) =
            match add_and_activate_connection(&bus, settings, &device_path, specific_object) {
                Ok(res) => res,
                Err(err) => {
                    let msg = err.to_string();
                    if msg.contains("InvalidProperty") && msg.contains("802-11-wireless-security") {
                        return Ok(false);
                    }
                    return Err(WifiConnectionError::FailedToConnect(msg));
                }
            };

        match wait_for_activation(&bus, &active_conn_path, ACTIVATION_TIMEOUT) {
            Ok(true) => {
                self.connection = Some(Connection {});
                Ok(true)
            }
            Ok(false) => {
                let _ = delete_saved_connection(&bus, &settings_path);
                Ok(false)
            }
            Err(err) => {
                let _ = delete_saved_connection(&bus, &settings_path);
                Err(WifiConnectionError::FailedToConnect(err.to_string()))
            }
        }
    }

    /// Attempts to disconnect from a wireless network currently connected to.
    fn disconnect(&self) -> Result<bool, WifiConnectionError> {
        let bus =
            system_bus().map_err(|err| WifiConnectionError::FailedToDisconnect(err.to_string()))?;
        let (device_path, _) = self
            .resolve_wifi_device(&bus)
            .map_err(|err| WifiConnectionError::FailedToDisconnect(err.to_string()))?;

        let dev_proxy = Proxy::new(&bus, NM_DESTINATION, device_path.as_ref(), NM_DEVICE_INTERFACE)
            .map_err(|err| {
                WifiConnectionError::FailedToDisconnect(dbus_err_to_io(err).to_string())
            })?;

        match dev_proxy.call::<_, _, ()>("Disconnect", &()) {
            Ok(()) => Ok(true),
            Err(zbus::Error::MethodError(name, _, _)) if name.as_str().contains("NotActive") => {
                Ok(false)
            }
            Err(err) => Err(WifiConnectionError::FailedToDisconnect(err.to_string())),
        }
    }
}

/// Wireless hotspot functionality for a wifi interface.
impl WifiHotspot for Linux {
    /// Creates wireless hotspot service for host machine. This only creates the wifi network,
    /// and isn't responsible for initiating the serving of the wifi network process.
    /// To begin serving the hotspot, use ```start_hotspot()```.
    fn create_hotspot(
        &mut self,
        ssid: &str,
        password: &str,
        configuration: Option<&HotspotConfig>,
    ) -> Result<bool, WifiHotspotError> {
        let bus = system_bus().map_err(|_| WifiHotspotError::CreationFailed)?;
        let (device_path, iface_name) = self
            .resolve_wifi_device(&bus)
            .map_err(|_| WifiHotspotError::CreationFailed)?;

        let existing = find_managed_hotspot_connection(&bus, Some(&iface_name))
            .map_err(|_| WifiHotspotError::CreationFailed)?;

        if let Some((conn_path, previous_settings)) = existing {
            let prev_uuid = setting_str(&previous_settings, "connection", "uuid").map(str::to_owned);
            let mut backup = previous_settings;
            if let Ok(secrets) =
                get_connection_secrets(&bus, &conn_path, "802-11-wireless-security")
            {
                if let Some(sec_secrets) = secrets.get("802-11-wireless-security") {
                    let entry = backup
                        .entry("802-11-wireless-security".to_string())
                        .or_default();
                    for (k, v) in sec_secrets {
                        if let Ok(cloned) = v.try_clone() {
                            entry.insert(k.clone(), cloned);
                        }
                    }
                }
            }

            let new_settings = build_hotspot_settings(
                ssid,
                password,
                &iface_name,
                configuration,
                prev_uuid.as_deref(),
            );
            update_saved_connection_values(&bus, &conn_path, new_settings)
                .map_err(|_| WifiHotspotError::CreationFailed)?;

            let active_conn_path = match activate_saved_connection(
                &bus,
                &conn_path,
                device_path.as_ref(),
                root_object_path(),
            ) {
                Ok(path) => path,
                Err(_) => {
                    let _ = update_saved_connection_owned(&bus, &conn_path, &backup);
                    return Err(WifiHotspotError::CreationFailed);
                }
            };

            match wait_for_activation(&bus, &active_conn_path, ACTIVATION_TIMEOUT) {
                Ok(true) => Ok(true),
                Ok(false) => {
                    let _ = update_saved_connection_owned(&bus, &conn_path, &backup);
                    Ok(false)
                }
                Err(_) => {
                    let _ = update_saved_connection_owned(&bus, &conn_path, &backup);
                    Err(WifiHotspotError::CreationFailed)
                }
            }
        } else {
            let settings = build_hotspot_settings(ssid, password, &iface_name, configuration, None);
            let (settings_path, active_conn_path) =
                add_and_activate_connection(&bus, settings, &device_path, root_object_path())
                    .map_err(|_| WifiHotspotError::CreationFailed)?;

            match wait_for_activation(&bus, &active_conn_path, ACTIVATION_TIMEOUT) {
                Ok(true) => Ok(true),
                Ok(false) => {
                    let _ = delete_saved_connection(&bus, &settings_path);
                    Ok(false)
                }
                Err(_) => {
                    let _ = delete_saved_connection(&bus, &settings_path);
                    Err(WifiHotspotError::CreationFailed)
                }
            }
        }
    }

    /// Start serving publicly an already created wireless hotspot.
    fn start_hotspot() -> Result<bool, WifiHotspotError> {
        let bus = system_bus().map_err(WifiHotspotError::FailedToStop)?;
        let saved =
            find_managed_hotspot_connection(&bus, None).map_err(WifiHotspotError::FailedToStop)?;

        let (conn_path, _) = match saved {
            Some(found) => found,
            None => return Ok(false),
        };

        let root = root_object_path();
        let active_conn_path = activate_saved_connection(&bus, &conn_path, root.clone(), root)
            .map_err(WifiHotspotError::FailedToStop)?;

        wait_for_activation(&bus, &active_conn_path, ACTIVATION_TIMEOUT)
            .map_err(WifiHotspotError::FailedToStop)
    }

    /// Stop serving a wireless network.
    ///
    /// **NOTE: All users connected will automatically be disconnected.**
    fn stop_hotspot(&mut self) -> Result<bool, WifiHotspotError> {
        let bus = system_bus().map_err(WifiHotspotError::FailedToStop)?;
        let nm = nm_proxy(&bus).map_err(WifiHotspotError::FailedToStop)?;
        let iface_filter = self
            .resolve_wifi_device(&bus)
            .ok()
            .map(|(_, iface)| iface);

        let active_connections: Vec<OwnedObjectPath> = nm
            .get_property("ActiveConnections")
            .map_err(|err| WifiHotspotError::FailedToStop(dbus_err_to_io(err)))?;

        let mut deactivated_any = false;
        for active_path in active_connections {
            let active_proxy = match Proxy::new(
                &bus,
                NM_DESTINATION,
                active_path.as_ref(),
                NM_ACTIVE_CONNECTION_INTERFACE,
            ) {
                Ok(p) => p,
                Err(_) => continue,
            };

            let id: String = match active_proxy.get_property("Id") {
                Ok(id) => id,
                Err(_) => continue,
            };
            if id != HOTSPOT_GROUP {
                continue;
            }

            let conn_path: OwnedObjectPath = match active_proxy.get_property("Connection") {
                Ok(p) => p,
                Err(_) => continue,
            };
            drop(active_proxy);

            let settings = match get_connection_settings(&bus, &conn_path) {
                Ok(s) => s,
                Err(_) => continue,
            };
            if !is_managed_hotspot_settings(&settings, iface_filter.as_deref()) {
                continue;
            }

            nm.call::<_, _, ()>("DeactivateConnection", &(active_path.as_ref(),))
                .map_err(|err| {
                    WifiHotspotError::FailedToStop(io::Error::new(
                        io::ErrorKind::Other,
                        err.to_string(),
                    ))
                })?;
            deactivated_any = true;
        }

        Ok(deactivated_any)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn security_mode_classification_and_compatibility() {
        assert_eq!(determine_security_mode(0, 0, 0), SecurityMode::Open);
        assert_eq!(
            determine_security_mode(NM_802_11_AP_FLAGS_PRIVACY, 0, 0),
            SecurityMode::Wep
        );
        assert_eq!(
            determine_security_mode(NM_802_11_AP_FLAGS_PRIVACY, 0, NM_802_11_AP_SEC_KEY_MGMT_PSK),
            SecurityMode::WpaPsk
        );
        assert_eq!(
            determine_security_mode(NM_802_11_AP_FLAGS_PRIVACY, 0, NM_802_11_AP_SEC_KEY_MGMT_SAE),
            SecurityMode::Sae
        );

        assert!(!is_security_compatible(SecurityMode::Open, true));
        assert!(is_security_compatible(SecurityMode::Open, false));
        assert!(is_security_compatible(SecurityMode::WpaPsk, true));
        assert!(!is_security_compatible(SecurityMode::WpaPsk, false));
    }

    #[test]
    fn hotspot_channel_without_band_defaults_to_bg() {
        let cfg = HotspotConfig::new(None, Some(Channel::Six));
        let settings = build_hotspot_settings("MyAP", "secret123", "wlan0", Some(&cfg), None);
        let wireless = settings.get("802-11-wireless").unwrap();
        assert_eq!(wireless.get("band"), Some(&Value::from("bg")));
        assert_eq!(wireless.get("channel"), Some(&Value::from(6u32)));
    }
}
