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

/// Deterministic UUID namespace prefix (`"wifirs"` in ASCII hex + v5 nibble)
/// used to identify hotspot profiles owned by `wifi-rs`.
const MANAGED_HOTSPOT_UUID_PREFIX: &str = "77696669-7273-5";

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivationOutcome {
    Activated,
    Failed,
    TimedOut,
}

struct MatchedAccessPoint {
    path: OwnedObjectPath,
    security: SecurityMode,
    strength: u8,
}

enum ScanOutcome {
    Matched(MatchedAccessPoint),
    IncompatibleSecurity,
    UnsupportedSecurity,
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
                    format!(
                        "Network interface '{}' is not a Wi-Fi device",
                        self.interface
                    ),
                ));
            }
        }

        if !self.interface_explicit {
            let devices: Vec<OwnedObjectPath> =
                nm.call("GetDevices", &()).map_err(dbus_err_to_io)?;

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

/// Derive a stable RFC-4122-formatted UUID uniquely owned by `wifi-rs` for a given interface.
fn managed_hotspot_uuid(interface_name: &str) -> String {
    // Two independent 64-bit FNV-1a hashes to fill the remaining 76 bits.
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for &b in interface_name.as_bytes() {
        h1 ^= b as u64;
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
        h2 ^= (b ^ 0x5a) as u64;
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let part3 = (h1 & 0x0fff) as u16;
    let part4 = (((h1 >> 12) & 0x3fff) | 0x8000) as u16; // RFC 4122 variant 10xx
    let part5 = h2 & 0x0000_ffff_ffff_ffff;
    format!(
        "{}{:03x}-{:04x}-{:012x}",
        MANAGED_HOTSPOT_UUID_PREFIX, part3, part4, part5
    )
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

fn deactivate_connection(
    bus: &DbusConnection,
    active_conn_path: &OwnedObjectPath,
) -> Result<(), io::Error> {
    let nm = nm_proxy(bus)?;
    match nm.call::<_, _, ()>("DeactivateConnection", &(active_conn_path.as_ref(),)) {
        Ok(()) => Ok(()),
        Err(err) if is_unknown_dbus_object(&err) => Ok(()),
        Err(err) => Err(dbus_err_to_io(err)),
    }
}

fn wait_for_activation(
    bus: &DbusConnection,
    active_conn_path: &OwnedObjectPath,
    timeout: Duration,
) -> Result<ActivationOutcome, io::Error> {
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
            Ok(state) if state == NM_ACTIVE_CONNECTION_STATE_ACTIVATED => {
                return Ok(ActivationOutcome::Activated)
            }
            Ok(state)
                if state == NM_ACTIVE_CONNECTION_STATE_DEACTIVATING
                    || state == NM_ACTIVE_CONNECTION_STATE_DEACTIVATED =>
            {
                return Ok(ActivationOutcome::Failed);
            }
            Ok(_) => {}
            Err(err) if is_unknown_dbus_object(&err) => {
                // NetworkManager removes the ActiveConnection object when activation fails.
                return Ok(ActivationOutcome::Failed);
            }
            Err(err) => return Err(dbus_err_to_io(err)),
        }

        if Instant::now() >= deadline {
            return Ok(ActivationOutcome::TimedOut);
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
    let uuid = match setting_str(settings, "connection", "uuid") {
        Some(u) if u.starts_with(MANAGED_HOTSPOT_UUID_PREFIX) => u,
        _ => return false,
    };
    if let Some(target_iface) = interface_filter {
        if setting_str(settings, "connection", "interface-name") != Some(target_iface) {
            return false;
        }
        if uuid != managed_hotspot_uuid(target_iface) {
            return false;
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
        let settings = get_connection_settings(bus, &conn_path)?;

        if setting_str(&settings, "connection", "type") != Some("802-11-wireless") {
            continue;
        }
        if setting_str(&settings, "802-11-wireless", "mode").unwrap_or("infrastructure")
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
                let secrets = get_connection_secrets(bus, &conn_path, "802-11-wireless-security")?;
                let key_field = if security == SecurityMode::Wep {
                    "wep-key0"
                } else {
                    "psk"
                };
                if setting_str(&secrets, "802-11-wireless-security", key_field) == Some(password) {
                    return Ok(Some(conn_path));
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

fn determine_security_mode(flags: u32, wpa_flags: u32, rsn_flags: u32) -> Option<SecurityMode> {
    if (flags & NM_802_11_AP_FLAGS_PRIVACY) == 0 && wpa_flags == 0 && rsn_flags == 0 {
        Some(SecurityMode::Open)
    } else if wpa_flags == 0 && rsn_flags == 0 {
        Some(SecurityMode::Wep)
    } else if (rsn_flags & NM_802_11_AP_SEC_KEY_MGMT_PSK) != 0
        || (wpa_flags & NM_802_11_AP_SEC_KEY_MGMT_PSK) != 0
    {
        Some(SecurityMode::WpaPsk)
    } else if (rsn_flags & NM_802_11_AP_SEC_KEY_MGMT_SAE) != 0 {
        Some(SecurityMode::Sae)
    } else {
        None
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
    let mut saw_unsupported = false;
    let mut last_read_err: Option<io::Error> = None;

    for ap_path in aps {
        let ap_proxy = match Proxy::new(
            bus,
            NM_DESTINATION,
            ap_path.as_ref(),
            NM_ACCESS_POINT_INTERFACE,
        ) {
            Ok(p) => p,
            Err(err) => {
                last_read_err = Some(dbus_err_to_io(err));
                continue;
            }
        };

        let ap_ssid: Vec<u8> = match ap_proxy.get_property("Ssid") {
            Ok(s) => s,
            Err(err) if is_unknown_dbus_object(&err) => continue,
            Err(err) => {
                last_read_err = Some(dbus_err_to_io(err));
                continue;
            }
        };

        if ap_ssid != target_bytes {
            continue;
        }
        saw_ssid = true;

        let flags: u32 = match ap_proxy.get_property("Flags") {
            Ok(v) => v,
            Err(err) => {
                last_read_err = Some(dbus_err_to_io(err));
                continue;
            }
        };
        let wpa_flags: u32 = match ap_proxy.get_property("WpaFlags") {
            Ok(v) => v,
            Err(err) => {
                last_read_err = Some(dbus_err_to_io(err));
                continue;
            }
        };
        let rsn_flags: u32 = match ap_proxy.get_property("RsnFlags") {
            Ok(v) => v,
            Err(err) => {
                last_read_err = Some(dbus_err_to_io(err));
                continue;
            }
        };
        let strength: u8 = ap_proxy.get_property("Strength").unwrap_or(0);
        let security = match determine_security_mode(flags, wpa_flags, rsn_flags) {
            Some(sec) => sec,
            None => {
                saw_unsupported = true;
                continue;
            }
        };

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

    if let Some(ap) = best {
        return Ok(ScanOutcome::Matched(ap));
    }
    if saw_unsupported {
        return Ok(ScanOutcome::UnsupportedSecurity);
    }
    if saw_ssid {
        return Ok(ScanOutcome::IncompatibleSecurity);
    }
    if let Some(err) = last_read_err {
        return Err(err);
    }
    Ok(ScanOutcome::NotFound)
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
    match wireless_proxy.call::<_, _, ()>("RequestScan", &(options,)) {
        Ok(()) => {}
        Err(err) => {
            let msg = err.to_string();
            // NetworkManager rejects overlapping scans with AlreadyInProgress / ScanningNotAllowed
            // (rate-limited within ~10s of a recent scan); fall back to polling cached/in-flight results.
            if !msg.contains("AlreadyInProgress") && !msg.contains("ScanningNotAllowed") {
                return Err(dbus_err_to_io(err));
            }
        }
    }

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
    uuid: &'a str,
) -> HashMap<&'a str, HashMap<&'a str, Value<'a>>> {
    let mut settings: HashMap<&str, HashMap<&str, Value<'_>>> = HashMap::new();

    let mut connection: HashMap<&str, Value<'_>> = HashMap::new();
    connection.insert("id", Value::from(HOTSPOT_GROUP));
    connection.insert("uuid", Value::from(uuid));
    connection.insert("type", Value::from("802-11-wireless"));
    connection.insert("interface-name", Value::from(interface_name));
    connection.insert("autoconnect", Value::from(false));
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

fn capture_complete_hotspot_backup(
    bus: &DbusConnection,
    conn_path: &OwnedObjectPath,
    mut settings: SavedSettings,
) -> Result<SavedSettings, io::Error> {
    if settings.contains_key("802-11-wireless-security") {
        let secrets = get_connection_secrets(bus, conn_path, "802-11-wireless-security")?;
        let sec_secrets = secrets
            .get("802-11-wireless-security")
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Missing security secrets for existing hotspot profile",
                )
            })?;

        let has_key = sec_secrets.contains_key("psk") || sec_secrets.contains_key("wep-key0");
        if !has_key {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Existing secured hotspot profile returned no passphrase/key secret",
            ));
        }

        let entry = settings
            .entry("802-11-wireless-security".to_string())
            .or_default();
        for (k, v) in sec_secrets {
            let cloned = v.try_clone().map_err(|err| {
                io::Error::new(io::ErrorKind::Other, err.to_string())
            })?;
            entry.insert(k.clone(), cloned);
        }
    }

    Ok(settings)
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
            ScanOutcome::UnsupportedSecurity => {
                return Err(WifiConnectionError::FailedToConnect(format!(
                    "Network '{}' uses an unsupported authentication mode",
                    ssid
                )));
            }
            ScanOutcome::NotFound => {
                let sec = if has_password {
                    SecurityMode::WpaPsk
                } else {
                    SecurityMode::Open
                };
                (sec, true, root_object_path())
            }
        };

        if let Some(saved_path) =
            find_compatible_saved_wifi_connection(&bus, ssid, password, &iface_name, security)
                .map_err(|err| WifiConnectionError::FailedToConnect(err.to_string()))?
        {
            let active_conn_path = activate_saved_connection(
                &bus,
                &saved_path,
                device_path.as_ref(),
                specific_object,
            )
            .map_err(|err| WifiConnectionError::FailedToConnect(err.to_string()))?;

            match wait_for_activation(&bus, &active_conn_path, ACTIVATION_TIMEOUT)
                .map_err(|err| WifiConnectionError::FailedToConnect(err.to_string()))?
            {
                ActivationOutcome::Activated => {
                    self.connection = Some(Connection {});
                    return Ok(true);
                }
                ActivationOutcome::Failed => return Ok(false),
                ActivationOutcome::TimedOut => {
                    let _ = deactivate_connection(&bus, &active_conn_path);
                    return Ok(false);
                }
            }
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
            Ok(ActivationOutcome::Activated) => {
                self.connection = Some(Connection {});
                Ok(true)
            }
            Ok(ActivationOutcome::Failed) => {
                let _ = delete_saved_connection(&bus, &settings_path);
                Ok(false)
            }
            Ok(ActivationOutcome::TimedOut) => {
                let _ = deactivate_connection(&bus, &active_conn_path);
                let _ = delete_saved_connection(&bus, &settings_path);
                Ok(false)
            }
            Err(err) => {
                let _ = deactivate_connection(&bus, &active_conn_path);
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
    /// Creates and activates a wireless hotspot service on the configured Wi-Fi interface.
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
        let uuid = managed_hotspot_uuid(&iface_name);

        let existing = find_managed_hotspot_connection(&bus, Some(&iface_name))
            .map_err(|_| WifiHotspotError::CreationFailed)?;

        if let Some((conn_path, previous_settings)) = existing {
            let backup = capture_complete_hotspot_backup(&bus, &conn_path, previous_settings)
                .map_err(|_| WifiHotspotError::CreationFailed)?;

            let new_settings =
                build_hotspot_settings(ssid, password, &iface_name, configuration, &uuid);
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
                Ok(ActivationOutcome::Activated) => Ok(true),
                Ok(ActivationOutcome::Failed) => {
                    update_saved_connection_owned(&bus, &conn_path, &backup)
                        .map_err(|_| WifiHotspotError::CreationFailed)?;
                    Ok(false)
                }
                Ok(ActivationOutcome::TimedOut) => {
                    let _ = deactivate_connection(&bus, &active_conn_path);
                    update_saved_connection_owned(&bus, &conn_path, &backup)
                        .map_err(|_| WifiHotspotError::CreationFailed)?;
                    Ok(false)
                }
                Err(_) => {
                    let _ = deactivate_connection(&bus, &active_conn_path);
                    let _ = update_saved_connection_owned(&bus, &conn_path, &backup);
                    Err(WifiHotspotError::CreationFailed)
                }
            }
        } else {
            let settings = build_hotspot_settings(ssid, password, &iface_name, configuration, &uuid);
            let (settings_path, active_conn_path) =
                add_and_activate_connection(&bus, settings, &device_path, root_object_path())
                    .map_err(|_| WifiHotspotError::CreationFailed)?;

            match wait_for_activation(&bus, &active_conn_path, ACTIVATION_TIMEOUT) {
                Ok(ActivationOutcome::Activated) => Ok(true),
                Ok(ActivationOutcome::Failed) => {
                    let _ = delete_saved_connection(&bus, &settings_path);
                    Ok(false)
                }
                Ok(ActivationOutcome::TimedOut) => {
                    let _ = deactivate_connection(&bus, &active_conn_path);
                    let _ = delete_saved_connection(&bus, &settings_path);
                    Ok(false)
                }
                Err(_) => {
                    let _ = deactivate_connection(&bus, &active_conn_path);
                    let _ = delete_saved_connection(&bus, &settings_path);
                    Err(WifiHotspotError::CreationFailed)
                }
            }
        }
    }

    /// Start serving publicly an already created wireless hotspot.
    fn start_hotspot() -> Result<bool, WifiHotspotError> {
        let map_err = |err: io::Error| WifiHotspotError::Other {
            kind: WifiError::IoError(err),
        };
        let bus = system_bus().map_err(map_err)?;
        let saved = find_managed_hotspot_connection(&bus, None).map_err(map_err)?;

        let (conn_path, _) = match saved {
            Some(found) => found,
            None => return Ok(false),
        };

        let root = root_object_path();
        let active_conn_path =
            activate_saved_connection(&bus, &conn_path, root.clone(), root).map_err(map_err)?;

        match wait_for_activation(&bus, &active_conn_path, ACTIVATION_TIMEOUT).map_err(map_err)? {
            ActivationOutcome::Activated => Ok(true),
            ActivationOutcome::Failed => Ok(false),
            ActivationOutcome::TimedOut => {
                let _ = deactivate_connection(&bus, &active_conn_path);
                Ok(false)
            }
        }
    }

    /// Stop serving a wireless network.
    ///
    /// **NOTE: All users connected will automatically be disconnected.**
    fn stop_hotspot(&mut self) -> Result<bool, WifiHotspotError> {
        let bus = system_bus().map_err(WifiHotspotError::FailedToStop)?;
        let (device_path, iface_name) = self
            .resolve_wifi_device(&bus)
            .map_err(WifiHotspotError::FailedToStop)?;
        let nm = nm_proxy(&bus).map_err(WifiHotspotError::FailedToStop)?;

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

            let devices: Vec<OwnedObjectPath> = match active_proxy.get_property("Devices") {
                Ok(devs) => devs,
                Err(_) => continue,
            };
            if !devices.iter().any(|d| d == &device_path) {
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
            if !is_managed_hotspot_settings(&settings, Some(&iface_name)) {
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
        const KEY_MGMT_802_1X: u32 = 0x0000_0200;

        assert_eq!(determine_security_mode(0, 0, 0), Some(SecurityMode::Open));
        assert_eq!(
            determine_security_mode(NM_802_11_AP_FLAGS_PRIVACY, 0, 0),
            Some(SecurityMode::Wep)
        );
        assert_eq!(
            determine_security_mode(NM_802_11_AP_FLAGS_PRIVACY, 0, NM_802_11_AP_SEC_KEY_MGMT_PSK),
            Some(SecurityMode::WpaPsk)
        );
        assert_eq!(
            determine_security_mode(NM_802_11_AP_FLAGS_PRIVACY, 0, NM_802_11_AP_SEC_KEY_MGMT_SAE),
            Some(SecurityMode::Sae)
        );
        // Enterprise 802.1X must not fall back to WPA-PSK
        assert_eq!(
            determine_security_mode(NM_802_11_AP_FLAGS_PRIVACY, 0, KEY_MGMT_802_1X),
            None
        );

        assert!(!is_security_compatible(SecurityMode::Open, true));
        assert!(is_security_compatible(SecurityMode::Open, false));
        assert!(is_security_compatible(SecurityMode::WpaPsk, true));
        assert!(!is_security_compatible(SecurityMode::WpaPsk, false));
    }

    #[test]
    fn hotspot_ownership_and_channel_band_default() {
        let uuid = managed_hotspot_uuid("wlan0");
        assert!(uuid.starts_with(MANAGED_HOTSPOT_UUID_PREFIX));
        assert_ne!(uuid, managed_hotspot_uuid("wlp2s0"));

        let cfg = HotspotConfig::new(None, Some(Channel::Six));
        let settings = build_hotspot_settings("MyAP", "secret123", "wlan0", Some(&cfg), &uuid);
        let wireless = settings.get("802-11-wireless").unwrap();
        assert_eq!(wireless.get("band"), Some(&Value::from("bg")));
        assert_eq!(wireless.get("channel"), Some(&Value::from(6u32)));

        let mut owned: SavedSettings = HashMap::new();
        let mut conn = HashMap::new();
        conn.insert("id".to_string(), OwnedValue::from(zbus::zvariant::Str::from(HOTSPOT_GROUP)));
        conn.insert("type".to_string(), OwnedValue::from(zbus::zvariant::Str::from("802-11-wireless")));
        conn.insert("interface-name".to_string(), OwnedValue::from(zbus::zvariant::Str::from("wlan0")));
        conn.insert("uuid".to_string(), OwnedValue::from(zbus::zvariant::Str::from(uuid.as_str())));
        owned.insert("connection".to_string(), conn);
        let mut w = HashMap::new();
        w.insert("mode".to_string(), OwnedValue::from(zbus::zvariant::Str::from("ap")));
        owned.insert("802-11-wireless".to_string(), w);

        assert!(is_managed_hotspot_settings(&owned, Some("wlan0")));
        assert!(!is_managed_hotspot_settings(&owned, Some("wlp2s0")));

        // Unrelated Hotspot profile with foreign UUID must be rejected
        owned
            .get_mut("connection")
            .unwrap()
            .insert("uuid".to_string(), OwnedValue::from(zbus::zvariant::Str::from("11111111-2222-3333-4444-555555555555")));
        assert!(!is_managed_hotspot_settings(&owned, Some("wlan0")));
    }
}
