use crate::{
    connectivity::{Connectivity, WifiConnectionError},
    hotspot::{WifiHotspot, WifiHotspotError},
    platform::{Config, WifiError, WifiInterface},
};
use std::ffi::c_void;
use std::fmt::Write as _;
use std::io;
use std::mem::{size_of, zeroed};
use std::ptr::{addr_of, null, null_mut};
use std::slice;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
use windows_sys::core::{GUID, PWSTR};
use windows_sys::Win32::Foundation::{BOOL, ERROR_NOT_FOUND, ERROR_SUCCESS, HANDLE};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    ConvertInterfaceGuidToLuid, ConvertInterfaceLuidToAlias,
};
use windows_sys::Win32::NetworkManagement::Ndis::NET_LUID_LH;
use windows_sys::Win32::NetworkManagement::WiFi::{
    dot11_BSS_type_any, dot11_radio_state_off, dot11_radio_state_on, dot11_radio_state_unknown,
    wlan_connection_mode_profile, wlan_hosted_network_opcode_connection_settings,
    wlan_hosted_network_opcode_enable, wlan_hosted_network_reason_success,
    wlan_intf_opcode_radio_state, wlan_notification_acm_connection_attempt_fail,
    wlan_notification_acm_connection_complete, WlanCloseHandle, WlanConnect, WlanDeleteProfile,
    WlanDisconnect, WlanEnumInterfaces, WlanFreeMemory, WlanGetAvailableNetworkList,
    WlanGetProfile, WlanHostedNetworkForceStart, WlanHostedNetworkForceStop,
    WlanHostedNetworkInitSettings, WlanHostedNetworkQueryProperty,
    WlanHostedNetworkQuerySecondaryKey, WlanHostedNetworkSetProperty,
    WlanHostedNetworkSetSecondaryKey, WlanOpenHandle, WlanQueryInterface, WlanRegisterNotification,
    WlanSetInterface, WlanSetProfile, DOT11_AUTH_ALGO_80211_OPEN, DOT11_AUTH_ALGO_80211_SHARED_KEY,
    DOT11_AUTH_ALGO_RSNA_PSK, DOT11_AUTH_ALGO_WPA3_SAE, DOT11_AUTH_ALGO_WPA_PSK,
    DOT11_CIPHER_ALGO_NONE, DOT11_CIPHER_ALGO_TKIP, DOT11_CIPHER_ALGO_WEP,
    DOT11_CIPHER_ALGO_WEP104, DOT11_CIPHER_ALGO_WEP40, DOT11_SSID, L2_NOTIFICATION_DATA,
    WLAN_AVAILABLE_NETWORK, WLAN_AVAILABLE_NETWORK_LIST, WLAN_CONNECTION_NOTIFICATION_DATA,
    WLAN_CONNECTION_PARAMETERS, WLAN_HOSTED_NETWORK_CONNECTION_SETTINGS,
    WLAN_HOSTED_NETWORK_REASON, WLAN_INTERFACE_INFO, WLAN_INTERFACE_INFO_LIST,
    WLAN_NOTIFICATION_SOURCE_ACM, WLAN_NOTIFICATION_SOURCE_NONE, WLAN_PHY_RADIO_STATE,
    WLAN_PROFILE_USER, WLAN_RADIO_STATE, WLAN_REASON_CODE_SUCCESS,
};

const WLAN_API_VERSION_2: u32 = 2;
const NDIS_IF_MAX_STRING_SIZE: usize = 256;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_PEERS: u32 = 100;

#[derive(Debug)]
pub struct Connection {
    #[allow(dead_code)]
    pub(crate) ssid: String,
}

/// Wireless network interface for windows operating system.
#[derive(Debug)]
pub struct Windows {
    pub(crate) connection: Option<Connection>,
    pub(crate) interface: String,
    interface_explicit: bool,
}

/// Configuration for a wireless hotspot.
pub struct HotspotConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileSecurity {
    Open,
    Wep,
    WpaPskTkip,
    WpaPskAes,
    Wpa2PskTkip,
    Wpa2PskAes,
    Wpa3SaeAes,
}

struct ExistingProfile {
    xml: String,
    /// Preserves per-user (`WLAN_PROFILE_USER`) vs all-user (`0`) scope.
    set_flags: u32,
}

struct HostedNetworkBackup {
    enabled: Option<BOOL>,
    connection_settings: Option<WLAN_HOSTED_NETWORK_CONNECTION_SETTINGS>,
    secondary_key: Option<(Vec<u8>, BOOL, BOOL)>,
}

struct WlanHandle(HANDLE);

impl WlanHandle {
    fn open() -> Result<Self, io::Error> {
        let mut negotiated_version: u32 = 0;
        let mut handle: HANDLE = null_mut();
        let status = unsafe {
            WlanOpenHandle(
                WLAN_API_VERSION_2,
                null(),
                &mut negotiated_version,
                &mut handle,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        Ok(WlanHandle(handle))
    }

    fn raw(&self) -> HANDLE {
        self.0
    }

    fn close(mut self) -> u32 {
        if self.0.is_null() {
            return ERROR_SUCCESS;
        }
        let h = self.0;
        self.0 = null_mut();
        unsafe { WlanCloseHandle(h, null()) }
    }
}

impl Drop for WlanHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                WlanCloseHandle(self.0, null());
            }
        }
    }
}

struct WlanMemory<T>(*mut T);

impl<T> WlanMemory<T> {
    fn new(ptr: *mut T) -> Self {
        WlanMemory(ptr)
    }
}

impl<T> Drop for WlanMemory<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                WlanFreeMemory(self.0 as *const c_void);
            }
        }
    }
}

struct WlanInterfaceEntry {
    guid: GUID,
    description: String,
    alias: Option<String>,
}

struct ConnectWaitContext {
    interface_guid: GUID,
    profile_name: String,
    ssid_bytes: Vec<u8>,
    state: Mutex<Option<bool>>,
    condvar: Condvar,
}

/// Owns the WLAN handle and notification callback context together so that
/// unregistration and `WlanCloseHandle` are guaranteed to complete before
/// `context` is freed. If both teardown calls fail, the context is intentionally
/// retained (leaked) rather than risking a use-after-free in a late callback.
struct NotificationSession {
    handle: Option<WlanHandle>,
    registered: bool,
    context: Option<Box<ConnectWaitContext>>,
}

impl NotificationSession {
    fn new(handle: WlanHandle, guid: GUID, ssid: &str) -> Result<Self, io::Error> {
        let mut session = NotificationSession {
            handle: Some(handle),
            registered: false,
            context: Some(Box::new(ConnectWaitContext {
                interface_guid: guid,
                profile_name: ssid.to_string(),
                ssid_bytes: ssid.as_bytes().to_vec(),
                state: Mutex::new(None),
                condvar: Condvar::new(),
            })),
        };

        let raw_handle = session.handle.as_ref().unwrap().raw();
        let ctx_ptr =
            (&**session.context.as_ref().unwrap() as *const ConnectWaitContext) as *const c_void;
        let status = unsafe {
            WlanRegisterNotification(
                raw_handle,
                WLAN_NOTIFICATION_SOURCE_ACM,
                1,
                Some(wlan_connect_callback),
                ctx_ptr,
                null(),
                null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        session.registered = true;
        Ok(session)
    }

    fn handle(&self) -> &WlanHandle {
        self.handle
            .as_ref()
            .expect("WLAN handle active during session")
    }

    fn context(&self) -> &ConnectWaitContext {
        self.context
            .as_deref()
            .expect("callback context active during session")
    }
}

impl Drop for NotificationSession {
    fn drop(&mut self) {
        let mut teardown_confirmed = !self.registered;
        if let Some(handle) = self.handle.take() {
            if self.registered {
                let unreg_status = unsafe {
                    WlanRegisterNotification(
                        handle.raw(),
                        WLAN_NOTIFICATION_SOURCE_NONE,
                        0,
                        None,
                        null(),
                        null(),
                        null_mut(),
                    )
                };
                if unreg_status == ERROR_SUCCESS {
                    teardown_confirmed = true;
                }
            }
            let close_status = handle.close();
            if close_status == ERROR_SUCCESS {
                teardown_confirmed = true;
            }
        }
        if !teardown_confirmed {
            // Neither unregistration nor WlanCloseHandle confirmed teardown;
            // retain the context allocation so a late callback cannot UAF.
            if let Some(ctx) = self.context.take() {
                let _ = Box::into_raw(ctx);
            }
        }
    }
}

fn wide_slice_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

fn wide_ptr_to_string(ptr: PWSTR) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(slice::from_raw_parts(ptr, len))
    }
}

fn str_to_wide_null(s: &str) -> Result<Vec<u16>, io::Error> {
    if s.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "String contains embedded NUL character",
        ));
    }
    Ok(s.encode_utf16().chain(std::iter::once(0)).collect())
}

fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

fn format_guid(g: &GUID) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7],
    )
}

fn lookup_interface_alias(guid: &GUID) -> Option<String> {
    unsafe {
        let mut luid: NET_LUID_LH = zeroed();
        if ConvertInterfaceGuidToLuid(guid, &mut luid) != ERROR_SUCCESS {
            return None;
        }
        let mut alias_buf = [0u16; NDIS_IF_MAX_STRING_SIZE + 1];
        if ConvertInterfaceLuidToAlias(&luid, alias_buf.as_mut_ptr(), alias_buf.len())
            != ERROR_SUCCESS
        {
            return None;
        }
        Some(wide_slice_to_string(&alias_buf))
    }
}

fn enum_interfaces(handle: &WlanHandle) -> Result<Vec<WlanInterfaceEntry>, io::Error> {
    let mut list_ptr: *mut WLAN_INTERFACE_INFO_LIST = null_mut();
    let status = unsafe { WlanEnumInterfaces(handle.raw(), null(), &mut list_ptr) };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    if list_ptr.is_null() {
        return Ok(Vec::new());
    }
    let _mem = WlanMemory::new(list_ptr);

    let count = unsafe { (*list_ptr).dwNumberOfItems as usize };
    if count == 0 {
        return Ok(Vec::new());
    }

    // SAFETY: `WlanEnumInterfaces` allocates a flexible-array buffer containing
    // `dwNumberOfItems` contiguous `WLAN_INTERFACE_INFO` entries starting at `InterfaceInfo`.
    let infos_ptr = unsafe { addr_of!((*list_ptr).InterfaceInfo) as *const WLAN_INTERFACE_INFO };
    let infos = unsafe { slice::from_raw_parts(infos_ptr, count) };

    let mut entries = Vec::with_capacity(count);
    for info in infos {
        let guid = info.InterfaceGuid;
        let description = wide_slice_to_string(&info.strInterfaceDescription);
        let alias = lookup_interface_alias(&guid);
        entries.push(WlanInterfaceEntry {
            guid,
            description,
            alias,
        });
    }

    Ok(entries)
}

fn query_radio_states(
    handle: &WlanHandle,
    guid: &GUID,
) -> Result<Vec<WLAN_PHY_RADIO_STATE>, io::Error> {
    let mut data_size: u32 = 0;
    let mut data_ptr: *mut c_void = null_mut();
    let status = unsafe {
        WlanQueryInterface(
            handle.raw(),
            guid,
            wlan_intf_opcode_radio_state,
            null(),
            &mut data_size,
            &mut data_ptr,
            null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    if data_ptr.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Null WLAN_RADIO_STATE response",
        ));
    }
    let _mem = WlanMemory::new(data_ptr);

    let header_size = size_of::<u32>();
    if (data_size as usize) < header_size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Truncated WLAN_RADIO_STATE response",
        ));
    }

    let radio_ptr = data_ptr as *const WLAN_RADIO_STATE;
    let num_phys = unsafe { (*radio_ptr).dwNumberOfPhys as usize };
    let max_in_buffer = ((data_size as usize) - header_size) / size_of::<WLAN_PHY_RADIO_STATE>();
    let count = num_phys.min(max_in_buffer).min(64);
    if count == 0 {
        return Ok(Vec::new());
    }

    let phys_ptr = unsafe { addr_of!((*radio_ptr).PhyRadioState) as *const WLAN_PHY_RADIO_STATE };
    let phys_slice = unsafe { slice::from_raw_parts(phys_ptr, count) };
    Ok(phys_slice.to_vec())
}

fn is_interface_radio_enabled(handle: &WlanHandle, guid: &GUID) -> Result<bool, io::Error> {
    let phys = query_radio_states(handle, guid)?;
    Ok(phys.iter().any(|phy| {
        phy.dot11SoftwareRadioState == dot11_radio_state_on
            && phy.dot11HardwareRadioState == dot11_radio_state_on
    }))
}

fn set_all_interfaces_radio_state(enable: bool) -> Result<(), WifiError> {
    let handle = WlanHandle::open().map_err(WifiError::IoError)?;
    let interfaces = enum_interfaces(&handle).map_err(WifiError::IoError)?;

    if interfaces.is_empty() {
        return Err(WifiError::IoError(io::Error::new(
            io::ErrorKind::NotFound,
            "No wireless interface found",
        )));
    }

    let desired_state = if enable {
        dot11_radio_state_on
    } else {
        dot11_radio_state_off
    };

    for iface in &interfaces {
        let phys = query_radio_states(&handle, &iface.guid).map_err(WifiError::IoError)?;
        if phys.is_empty() {
            return Err(WifiError::IoError(io::Error::new(
                io::ErrorKind::InvalidData,
                "Wireless interface reported no radio PHYs",
            )));
        }

        for phy in phys {
            let phy_state = WLAN_PHY_RADIO_STATE {
                dwPhyIndex: phy.dwPhyIndex,
                dot11SoftwareRadioState: desired_state,
                dot11HardwareRadioState: dot11_radio_state_unknown,
            };

            let status = unsafe {
                WlanSetInterface(
                    handle.raw(),
                    &iface.guid,
                    wlan_intf_opcode_radio_state,
                    size_of::<WLAN_PHY_RADIO_STATE>() as u32,
                    &phy_state as *const WLAN_PHY_RADIO_STATE as *const c_void,
                    null(),
                )
            };

            if status != ERROR_SUCCESS {
                return Err(WifiError::IoError(io::Error::from_raw_os_error(
                    status as i32,
                )));
            }
        }
    }

    Ok(())
}

fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{:02X}", b);
    }
    out
}

fn is_raw_hex_psk(password: &str) -> bool {
    password.len() == 64 && password.bytes().all(|b| b.is_ascii_hexdigit())
}

fn build_wifi_profile(ssid: &str, password: &str, security: ProfileSecurity) -> String {
    let escaped_ssid = escape_xml(ssid);
    let hex_ssid = encode_hex(ssid.as_bytes());
    let escaped_password = escape_xml(password);

    let security_xml = match security {
        ProfileSecurity::Open => String::from(
            r#"        <security>
            <authEncryption>
                <authentication>open</authentication>
                <encryption>none</encryption>
                <useOneX>false</useOneX>
            </authEncryption>
        </security>"#,
        ),
        ProfileSecurity::Wep => format!(
            r#"        <security>
            <authEncryption>
                <authentication>open</authentication>
                <encryption>WEP</encryption>
                <useOneX>false</useOneX>
            </authEncryption>
            <sharedKey>
                <keyType>networkKey</keyType>
                <protected>false</protected>
                <keyMaterial>{}</keyMaterial>
            </sharedKey>
        </security>"#,
            escaped_password
        ),
        ProfileSecurity::WpaPskTkip
        | ProfileSecurity::WpaPskAes
        | ProfileSecurity::Wpa2PskTkip
        | ProfileSecurity::Wpa2PskAes
        | ProfileSecurity::Wpa3SaeAes => {
            let (auth, enc) = match security {
                ProfileSecurity::WpaPskTkip => ("WPAPSK", "TKIP"),
                ProfileSecurity::WpaPskAes => ("WPAPSK", "AES"),
                ProfileSecurity::Wpa2PskTkip => ("WPA2PSK", "TKIP"),
                ProfileSecurity::Wpa2PskAes => ("WPA2PSK", "AES"),
                ProfileSecurity::Wpa3SaeAes => ("WPA3SAE", "AES"),
                _ => unreachable!(),
            };
            let key_type = if is_raw_hex_psk(password) {
                "networkKey"
            } else {
                "passPhrase"
            };
            format!(
                r#"        <security>
            <authEncryption>
                <authentication>{}</authentication>
                <encryption>{}</encryption>
                <useOneX>false</useOneX>
            </authEncryption>
            <sharedKey>
                <keyType>{}</keyType>
                <protected>false</protected>
                <keyMaterial>{}</keyMaterial>
            </sharedKey>
        </security>"#,
                auth, enc, key_type, escaped_password
            )
        }
    };

    format!(
        r#"<?xml version="1.0"?>
<WLANProfile xmlns="http://www.microsoft.com/networking/WLAN/profile/v1">
    <name>{name}</name>
    <SSIDConfig>
        <SSID>
            <hex>{hex}</hex>
            <name>{name}</name>
        </SSID>
    </SSIDConfig>
    <connectionType>ESS</connectionType>
    <connectionMode>auto</connectionMode>
    <MSM>
{security}
    </MSM>
</WLANProfile>"#,
        name = escaped_ssid,
        hex = hex_ssid,
        security = security_xml,
    )
}

unsafe extern "system" fn wlan_connect_callback(
    data: *mut L2_NOTIFICATION_DATA,
    context: *mut c_void,
) {
    if data.is_null() || context.is_null() {
        return;
    }

    let notif = &*data;
    if notif.NotificationSource != WLAN_NOTIFICATION_SOURCE_ACM {
        return;
    }

    let ctx = &*(context as *const ConnectWaitContext);
    if !guid_eq(&notif.InterfaceGuid, &ctx.interface_guid) {
        return;
    }

    let code = notif.NotificationCode as i32;
    if code != wlan_notification_acm_connection_complete
        && code != wlan_notification_acm_connection_attempt_fail
    {
        return;
    }

    if notif.pData.is_null()
        || (notif.dwDataSize as usize) < size_of::<WLAN_CONNECTION_NOTIFICATION_DATA>()
    {
        return;
    }

    let conn_data = &*(notif.pData as *const WLAN_CONNECTION_NOTIFICATION_DATA);
    let notif_profile = wide_slice_to_string(&conn_data.strProfileName);
    let ssid_len = (conn_data.dot11Ssid.uSSIDLength as usize).min(conn_data.dot11Ssid.ucSSID.len());
    let notif_ssid = &conn_data.dot11Ssid.ucSSID[..ssid_len];

    let matches_target = if !notif_profile.is_empty() {
        notif_profile == ctx.profile_name
    } else {
        notif_ssid == ctx.ssid_bytes.as_slice()
    };
    if !matches_target {
        return;
    }

    let succeeded = code == wlan_notification_acm_connection_complete
        && conn_data.wlanReasonCode == WLAN_REASON_CODE_SUCCESS;

    if let Ok(mut guard) = ctx.state.lock() {
        *guard = Some(succeeded);
        ctx.condvar.notify_one();
    }
}

fn classify_windows_security(
    security_enabled: bool,
    auth: i32,
    cipher: i32,
) -> Option<ProfileSecurity> {
    if !security_enabled || cipher == DOT11_CIPHER_ALGO_NONE {
        return if auth == DOT11_AUTH_ALGO_80211_OPEN {
            Some(ProfileSecurity::Open)
        } else {
            None
        };
    }

    let is_wep_cipher = matches!(
        cipher,
        DOT11_CIPHER_ALGO_WEP | DOT11_CIPHER_ALGO_WEP40 | DOT11_CIPHER_ALGO_WEP104
    );
    let is_tkip = cipher == DOT11_CIPHER_ALGO_TKIP;

    match auth {
        DOT11_AUTH_ALGO_80211_OPEN | DOT11_AUTH_ALGO_80211_SHARED_KEY if is_wep_cipher => {
            Some(ProfileSecurity::Wep)
        }
        DOT11_AUTH_ALGO_WPA_PSK => Some(if is_tkip {
            ProfileSecurity::WpaPskTkip
        } else {
            ProfileSecurity::WpaPskAes
        }),
        DOT11_AUTH_ALGO_RSNA_PSK => Some(if is_tkip {
            ProfileSecurity::Wpa2PskTkip
        } else {
            ProfileSecurity::Wpa2PskAes
        }),
        DOT11_AUTH_ALGO_WPA3_SAE => Some(ProfileSecurity::Wpa3SaeAes),
        _ => None,
    }
}

fn detect_network_security(
    handle: &WlanHandle,
    guid: &GUID,
    ssid: &str,
    password: &str,
) -> Result<Option<ProfileSecurity>, WifiConnectionError> {
    let mut list_ptr: *mut WLAN_AVAILABLE_NETWORK_LIST = null_mut();
    let status =
        unsafe { WlanGetAvailableNetworkList(handle.raw(), guid, 0, null(), &mut list_ptr) };

    if status != ERROR_SUCCESS {
        return Err(WifiConnectionError::FailedToConnect(
            io::Error::from_raw_os_error(status as i32).to_string(),
        ));
    }

    let has_password = !password.is_empty();
    let mut best: Option<(u32, ProfileSecurity)> = None;
    let mut saw_ssid = false;
    let mut saw_unsupported = false;

    if !list_ptr.is_null() {
        let _mem = WlanMemory::new(list_ptr);
        let count = unsafe { (*list_ptr).dwNumberOfItems as usize };
        if count > 0 {
            // SAFETY: `WlanGetAvailableNetworkList` allocates `dwNumberOfItems`
            // contiguous `WLAN_AVAILABLE_NETWORK` elements starting at `Network`.
            let nets_ptr = unsafe { addr_of!((*list_ptr).Network) as *const WLAN_AVAILABLE_NETWORK };
            let networks = unsafe { slice::from_raw_parts(nets_ptr, count) };

            let target_bytes = ssid.as_bytes();
            for net in networks {
                let ssid_len =
                    (net.dot11Ssid.uSSIDLength as usize).min(net.dot11Ssid.ucSSID.len());
                if &net.dot11Ssid.ucSSID[..ssid_len] != target_bytes {
                    continue;
                }
                saw_ssid = true;

                let classified = classify_windows_security(
                    net.bSecurityEnabled != 0,
                    net.dot11DefaultAuthAlgorithm,
                    net.dot11DefaultCipherAlgorithm,
                );

                let sec = match classified {
                    Some(s) => s,
                    None => {
                        saw_unsupported = true;
                        continue;
                    }
                };

                let compatible = if has_password {
                    sec != ProfileSecurity::Open
                } else {
                    sec == ProfileSecurity::Open
                };
                if !compatible {
                    continue;
                }

                let quality = net.wlanSignalQuality;
                if best.map_or(true, |(best_q, _)| quality > best_q) {
                    best = Some((quality, sec));
                }
            }
        }
    }

    if let Some((_, sec)) = best {
        return Ok(Some(sec));
    }
    if saw_unsupported {
        return Err(WifiConnectionError::FailedToConnect(format!(
            "Network '{}' uses an unsupported authentication algorithm",
            ssid
        )));
    }
    if saw_ssid {
        // Matching SSID was seen, but only with incompatible security (e.g. open AP
        // when caller supplied a password). Refuse silent downgrade.
        return Ok(None);
    }

    Ok(Some(if has_password {
        ProfileSecurity::Wpa2PskAes
    } else {
        ProfileSecurity::Open
    }))
}

fn get_existing_profile(
    handle: &WlanHandle,
    guid: &GUID,
    profile_name: &str,
) -> Result<Option<ExistingProfile>, io::Error> {
    let profile_wide = str_to_wide_null(profile_name)?;
    let mut xml_ptr: PWSTR = null_mut();
    let mut flags: u32 = 0;
    let status = unsafe {
        WlanGetProfile(
            handle.raw(),
            guid,
            profile_wide.as_ptr(),
            null(),
            &mut xml_ptr,
            &mut flags,
            null_mut(),
        )
    };
    if status == ERROR_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    if xml_ptr.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "WlanGetProfile succeeded with null XML pointer",
        ));
    }
    let _mem = WlanMemory::new(xml_ptr);
    Ok(Some(ExistingProfile {
        xml: wide_ptr_to_string(xml_ptr),
        set_flags: flags & WLAN_PROFILE_USER,
    }))
}

fn restore_or_delete_profile(
    handle: &WlanHandle,
    guid: &GUID,
    profile_name: &str,
    previous: Option<&ExistingProfile>,
) {
    if let Some(prev) = previous {
        if let Ok(xml_wide) = str_to_wide_null(&prev.xml) {
            let mut reason_code: u32 = 0;
            unsafe {
                WlanSetProfile(
                    handle.raw(),
                    guid,
                    prev.set_flags,
                    xml_wide.as_ptr(),
                    null(),
                    1,
                    null(),
                    &mut reason_code,
                );
            }
        }
    } else if let Ok(name_wide) = str_to_wide_null(profile_name) {
        unsafe {
            WlanDeleteProfile(handle.raw(), guid, name_wide.as_ptr(), null());
        }
    }
}

fn backup_hosted_network(handle: &WlanHandle) -> HostedNetworkBackup {
    let mut enabled = None;
    {
        let mut size: u32 = 0;
        let mut ptr: *mut c_void = null_mut();
        let status = unsafe {
            WlanHostedNetworkQueryProperty(
                handle.raw(),
                wlan_hosted_network_opcode_enable,
                &mut size,
                &mut ptr,
                null_mut(),
                null(),
            )
        };
        if status == ERROR_SUCCESS && !ptr.is_null() {
            let _mem = WlanMemory::new(ptr);
            if (size as usize) >= size_of::<BOOL>() {
                enabled = Some(unsafe { *(ptr as *const BOOL) });
            }
        }
    }

    let mut connection_settings = None;
    {
        let mut size: u32 = 0;
        let mut ptr: *mut c_void = null_mut();
        let status = unsafe {
            WlanHostedNetworkQueryProperty(
                handle.raw(),
                wlan_hosted_network_opcode_connection_settings,
                &mut size,
                &mut ptr,
                null_mut(),
                null(),
            )
        };
        if status == ERROR_SUCCESS && !ptr.is_null() {
            let _mem = WlanMemory::new(ptr);
            if (size as usize) >= size_of::<WLAN_HOSTED_NETWORK_CONNECTION_SETTINGS>() {
                connection_settings =
                    Some(unsafe { *(ptr as *const WLAN_HOSTED_NETWORK_CONNECTION_SETTINGS) });
            }
        }
    }

    let mut secondary_key = None;
    {
        let mut key_len: u32 = 0;
        let mut key_ptr: *mut u8 = null_mut();
        let mut is_passphrase: BOOL = 0;
        let mut is_persistent: BOOL = 0;
        let mut fail_reason: WLAN_HOSTED_NETWORK_REASON = wlan_hosted_network_reason_success;
        let status = unsafe {
            WlanHostedNetworkQuerySecondaryKey(
                handle.raw(),
                &mut key_len,
                &mut key_ptr,
                &mut is_passphrase,
                &mut is_persistent,
                &mut fail_reason,
                null(),
            )
        };
        if status == ERROR_SUCCESS
            && fail_reason == wlan_hosted_network_reason_success
            && !key_ptr.is_null()
            && key_len > 0
        {
            let _mem = WlanMemory::new(key_ptr);
            let bytes = unsafe { slice::from_raw_parts(key_ptr, key_len as usize) }.to_vec();
            secondary_key = Some((bytes, is_passphrase, is_persistent));
        }
    }

    HostedNetworkBackup {
        enabled,
        connection_settings,
        secondary_key,
    }
}

fn restore_hosted_network(handle: &WlanHandle, backup: &HostedNetworkBackup) {
    let mut fail_reason: WLAN_HOSTED_NETWORK_REASON = wlan_hosted_network_reason_success;
    if let Some(ref conn_settings) = backup.connection_settings {
        unsafe {
            WlanHostedNetworkSetProperty(
                handle.raw(),
                wlan_hosted_network_opcode_connection_settings,
                size_of::<WLAN_HOSTED_NETWORK_CONNECTION_SETTINGS>() as u32,
                conn_settings as *const WLAN_HOSTED_NETWORK_CONNECTION_SETTINGS as *const c_void,
                &mut fail_reason,
                null(),
            );
        }
    }
    if let Some((ref key_bytes, is_passphrase, is_persistent)) = backup.secondary_key {
        unsafe {
            WlanHostedNetworkSetSecondaryKey(
                handle.raw(),
                key_bytes.len() as u32,
                key_bytes.as_ptr(),
                is_passphrase,
                is_persistent,
                &mut fail_reason,
                null(),
            );
        }
    }
    if let Some(enabled) = backup.enabled {
        unsafe {
            WlanHostedNetworkSetProperty(
                handle.raw(),
                wlan_hosted_network_opcode_enable,
                size_of::<BOOL>() as u32,
                &enabled as *const BOOL as *const c_void,
                &mut fail_reason,
                null(),
            );
        }
    }
}

fn build_dot11_ssid(ssid: &str) -> Result<DOT11_SSID, WifiHotspotError> {
    let bytes = ssid.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return Err(WifiHotspotError::CreationFailed);
    }

    let mut uc_ssid = [0u8; 32];
    uc_ssid[..bytes.len()].copy_from_slice(bytes);
    Ok(DOT11_SSID {
        uSSIDLength: bytes.len() as u32,
        ucSSID: uc_ssid,
    })
}

fn validate_hosted_network_passphrase(password: &str) -> Result<Vec<u8>, WifiHotspotError> {
    // Win32 WlanHostedNetworkSetSecondaryKey with bIsPassPhrase=TRUE requires
    // an 8..=63 ASCII character passphrase (plus NUL terminator).
    let bytes = password.as_bytes();
    if bytes.len() < 8
        || bytes.len() > 63
        || !bytes.iter().all(|&b| (0x20..=0x7E).contains(&b))
    {
        return Err(WifiHotspotError::CreationFailed);
    }

    let mut key_bytes = Vec::with_capacity(bytes.len() + 1);
    key_bytes.extend_from_slice(bytes);
    key_bytes.push(0);
    Ok(key_bytes)
}

impl Windows {
    pub fn new(config: Option<Config>) -> Self {
        let explicit_interface = config.and_then(|cfg| cfg.interface);
        Windows {
            connection: None,
            interface: explicit_interface.unwrap_or("wlan0").to_string(),
            interface_explicit: explicit_interface.is_some(),
        }
    }

    fn resolve_interface_guid(&self, handle: &WlanHandle) -> Result<GUID, io::Error> {
        let interfaces = enum_interfaces(handle)?;
        if interfaces.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "No wireless interface found",
            ));
        }

        let target = self.interface.trim();
        for iface in &interfaces {
            if let Some(ref alias) = iface.alias {
                if alias.eq_ignore_ascii_case(target) {
                    return Ok(iface.guid);
                }
            }
            if iface.description.eq_ignore_ascii_case(target) {
                return Ok(iface.guid);
            }
            if format_guid(&iface.guid)
                .eq_ignore_ascii_case(target.trim_matches(|c| c == '{' || c == '}'))
            {
                return Ok(iface.guid);
            }
        }

        if !self.interface_explicit {
            return Ok(interfaces[0].guid);
        }

        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Wireless interface '{}' not found", self.interface),
        ))
    }

    fn set_profile(
        handle: &WlanHandle,
        guid: &GUID,
        ssid: &str,
        password: &str,
        security: ProfileSecurity,
        set_flags: u32,
    ) -> Result<(), WifiConnectionError> {
        let xml = build_wifi_profile(ssid, password, security);
        let xml_wide =
            str_to_wide_null(&xml).map_err(|_| WifiConnectionError::AddNetworkProfileFailed)?;
        let mut reason_code: u32 = 0;

        let status = unsafe {
            WlanSetProfile(
                handle.raw(),
                guid,
                set_flags,
                xml_wide.as_ptr(),
                null(),
                1,
                null(),
                &mut reason_code,
            )
        };

        if status != ERROR_SUCCESS {
            return Err(WifiConnectionError::AddNetworkProfileFailed);
        }

        Ok(())
    }

    fn try_turn_on_network_if_down() -> Result<(), WifiError> {
        if !Self::is_wifi_enabled()? {
            Self::turn_on().map_err(|_| WifiError::InterfaceFailedToOn)?;
        }

        Ok(())
    }
}

/// Wifi interface for windows operating system.
/// This provides basic functionalities for wifi interface.
impl WifiInterface for Windows {
    /// Check if wireless network adapter is enabled.
    fn is_wifi_enabled() -> Result<bool, WifiError> {
        let handle = WlanHandle::open().map_err(WifiError::IoError)?;
        let interfaces = enum_interfaces(&handle).map_err(WifiError::IoError)?;

        if interfaces.is_empty() {
            return Ok(false);
        }

        let mut last_err = None;
        for iface in &interfaces {
            match is_interface_radio_enabled(&handle, &iface.guid) {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(err) => last_err = Some(err),
            }
        }

        if let Some(err) = last_err {
            return Err(WifiError::IoError(err));
        }

        Ok(false)
    }

    /// Turn on the wireless network adapter.
    fn turn_on() -> Result<(), WifiError> {
        set_all_interfaces_radio_state(true)
    }

    /// Turn off the wireless network adapter.
    fn turn_off() -> Result<(), WifiError> {
        set_all_interfaces_radio_state(false)
    }
}

/// Wireless network connectivity functionality.
impl Connectivity for Windows {
    /// Attempts to connect to a wireless network with a given SSID and password.
    fn connect(&mut self, ssid: &str, password: &str) -> Result<bool, WifiConnectionError> {
        if ssid.contains('\0') || password.contains('\0') {
            return Err(WifiConnectionError::FailedToConnect(
                "SSID or password contains embedded NUL character".to_string(),
            ));
        }

        let handle = WlanHandle::open()
            .map_err(|err| WifiConnectionError::FailedToConnect(err.to_string()))?;
        let guid = self
            .resolve_interface_guid(&handle)
            .map_err(|err| WifiConnectionError::FailedToConnect(err.to_string()))?;

        let radio_on =
            is_interface_radio_enabled(&handle, &guid).map_err(|err| WifiConnectionError::Other {
                kind: WifiError::IoError(err),
            })?;
        if !radio_on {
            return Err(WifiConnectionError::Other {
                kind: WifiError::WifiDisabled,
            });
        }

        let security = match detect_network_security(&handle, &guid, ssid, password)? {
            Some(sec) => sec,
            None => return Ok(false),
        };

        let previous_profile = get_existing_profile(&handle, &guid, ssid)
            .map_err(|err| WifiConnectionError::FailedToConnect(err.to_string()))?;
        let set_flags = previous_profile.as_ref().map_or(0, |p| p.set_flags);

        Self::set_profile(&handle, &guid, ssid, password, security, set_flags)?;

        let session = match NotificationSession::new(handle, guid, ssid) {
            Ok(s) => s,
            Err(err) => {
                // Handle was closed on error; open a temporary handle to restore profile.
                if let Ok(cleanup_handle) = WlanHandle::open() {
                    restore_or_delete_profile(
                        &cleanup_handle,
                        &guid,
                        ssid,
                        previous_profile.as_ref(),
                    );
                }
                return Err(WifiConnectionError::FailedToConnect(err.to_string()));
            }
        };

        let profile_wide = str_to_wide_null(ssid)
            .map_err(|err| WifiConnectionError::FailedToConnect(err.to_string()))?;
        let params = WLAN_CONNECTION_PARAMETERS {
            wlanConnectionMode: wlan_connection_mode_profile,
            strProfile: profile_wide.as_ptr(),
            pDot11Ssid: null_mut(),
            pDesiredBssidList: null_mut(),
            dot11BssType: dot11_BSS_type_any,
            dwFlags: 0,
        };

        let connect_status =
            unsafe { WlanConnect(session.handle().raw(), &guid, &params, null()) };
        if connect_status != ERROR_SUCCESS {
            restore_or_delete_profile(session.handle(), &guid, ssid, previous_profile.as_ref());
            return Err(WifiConnectionError::FailedToConnect(
                io::Error::from_raw_os_error(connect_status as i32).to_string(),
            ));
        }

        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let mut guard = session
            .context()
            .state
            .lock()
            .map_err(|err| WifiConnectionError::FailedToConnect(err.to_string()))?;

        let mut timed_out = false;
        while guard.is_none() {
            let now = Instant::now();
            if now >= deadline {
                timed_out = true;
                break;
            }
            let remaining = deadline - now;
            let (next_guard, timeout_res) = session
                .context()
                .condvar
                .wait_timeout(guard, remaining)
                .map_err(|err| WifiConnectionError::FailedToConnect(err.to_string()))?;
            guard = next_guard;
            if timeout_res.timed_out() && guard.is_none() {
                timed_out = true;
                break;
            }
        }

        let connected = guard.unwrap_or(false);
        drop(guard);

        if timed_out {
            // Cancel any pending connection attempt so Windows doesn't silently connect later.
            unsafe {
                WlanDisconnect(session.handle().raw(), &guid, null());
            }
        }

        if connected {
            self.connection = Some(Connection {
                ssid: String::from(ssid),
            });
            Ok(true)
        } else {
            restore_or_delete_profile(session.handle(), &guid, ssid, previous_profile.as_ref());
            Ok(false)
        }
    }

    /// Attempts to disconnect from a wireless network currently connected to.
    fn disconnect(&self) -> Result<bool, WifiConnectionError> {
        let handle = WlanHandle::open()
            .map_err(|err| WifiConnectionError::FailedToDisconnect(err.to_string()))?;
        let guid = self
            .resolve_interface_guid(&handle)
            .map_err(|err| WifiConnectionError::FailedToDisconnect(err.to_string()))?;

        let status = unsafe { WlanDisconnect(handle.raw(), &guid, null()) };
        if status != ERROR_SUCCESS {
            return Err(WifiConnectionError::FailedToDisconnect(
                io::Error::from_raw_os_error(status as i32).to_string(),
            ));
        }

        Ok(true)
    }
}

/// Wireless hotspot functionality for a wifi interface.
impl WifiHotspot for Windows {
    /// Creates and starts a wireless hosted network on Windows.
    fn create_hotspot(
        &mut self,
        ssid: &str,
        password: &str,
        _configuration: Option<&HotspotConfig>,
    ) -> Result<bool, WifiHotspotError> {
        // Validate inputs BEFORE mutating any persistent hosted network settings.
        let dot11_ssid = build_dot11_ssid(ssid)?;
        let key_bytes = validate_hosted_network_passphrase(password)?;

        let handle = WlanHandle::open().map_err(|_| WifiHotspotError::CreationFailed)?;
        let backup = backup_hosted_network(&handle);
        let mut fail_reason: WLAN_HOSTED_NETWORK_REASON = wlan_hosted_network_reason_success;

        let init_status =
            unsafe { WlanHostedNetworkInitSettings(handle.raw(), &mut fail_reason, null()) };
        if init_status != ERROR_SUCCESS || fail_reason != wlan_hosted_network_reason_success {
            return Err(WifiHotspotError::CreationFailed);
        }

        let enable: BOOL = 1;
        let enable_status = unsafe {
            WlanHostedNetworkSetProperty(
                handle.raw(),
                wlan_hosted_network_opcode_enable,
                size_of::<BOOL>() as u32,
                &enable as *const BOOL as *const c_void,
                &mut fail_reason,
                null(),
            )
        };
        if enable_status != ERROR_SUCCESS || fail_reason != wlan_hosted_network_reason_success {
            restore_hosted_network(&handle, &backup);
            return Err(WifiHotspotError::CreationFailed);
        }

        let conn_settings = WLAN_HOSTED_NETWORK_CONNECTION_SETTINGS {
            hostedNetworkSSID: dot11_ssid,
            dwMaxNumberOfPeers: DEFAULT_MAX_PEERS,
        };
        let settings_status = unsafe {
            WlanHostedNetworkSetProperty(
                handle.raw(),
                wlan_hosted_network_opcode_connection_settings,
                size_of::<WLAN_HOSTED_NETWORK_CONNECTION_SETTINGS>() as u32,
                &conn_settings as *const WLAN_HOSTED_NETWORK_CONNECTION_SETTINGS as *const c_void,
                &mut fail_reason,
                null(),
            )
        };
        if settings_status != ERROR_SUCCESS || fail_reason != wlan_hosted_network_reason_success {
            restore_hosted_network(&handle, &backup);
            return Err(WifiHotspotError::CreationFailed);
        }

        let key_status = unsafe {
            WlanHostedNetworkSetSecondaryKey(
                handle.raw(),
                key_bytes.len() as u32,
                key_bytes.as_ptr(),
                1,
                1,
                &mut fail_reason,
                null(),
            )
        };
        if key_status != ERROR_SUCCESS || fail_reason != wlan_hosted_network_reason_success {
            restore_hosted_network(&handle, &backup);
            return Err(WifiHotspotError::CreationFailed);
        }

        if let Err(err) = Self::try_turn_on_network_if_down() {
            restore_hosted_network(&handle, &backup);
            return Err(err.into());
        }

        let start_status =
            unsafe { WlanHostedNetworkForceStart(handle.raw(), &mut fail_reason, null()) };
        if start_status != ERROR_SUCCESS {
            restore_hosted_network(&handle, &backup);
            return Err(WifiHotspotError::CreationFailed);
        }

        if fail_reason != wlan_hosted_network_reason_success {
            restore_hosted_network(&handle, &backup);
            return Ok(false);
        }

        Ok(true)
    }

    /// Start serving publicly an already created wireless hotspot.
    fn start_hotspot() -> Result<bool, WifiHotspotError> {
        Self::try_turn_on_network_if_down()?;

        let handle = WlanHandle::open().map_err(|_| WifiHotspotError::CreationFailed)?;
        let mut fail_reason: WLAN_HOSTED_NETWORK_REASON = wlan_hosted_network_reason_success;

        let status =
            unsafe { WlanHostedNetworkForceStart(handle.raw(), &mut fail_reason, null()) };
        if status != ERROR_SUCCESS {
            return Err(WifiHotspotError::CreationFailed);
        }

        Ok(fail_reason == wlan_hosted_network_reason_success)
    }

    /// Stop serving a wireless network.
    ///
    /// **NOTE: All users connected will automatically be disconnected.**
    fn stop_hotspot(&mut self) -> Result<bool, WifiHotspotError> {
        let handle = WlanHandle::open().map_err(|_| WifiHotspotError::CreationFailed)?;
        let mut fail_reason: WLAN_HOSTED_NETWORK_REASON = wlan_hosted_network_reason_success;

        let status = unsafe { WlanHostedNetworkForceStop(handle.raw(), &mut fail_reason, null()) };
        if status != ERROR_SUCCESS {
            return Err(WifiHotspotError::CreationFailed);
        }

        Ok(fail_reason == wlan_hosted_network_reason_success)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_escaped_wpa2_profile() {
        let xml = build_wifi_profile(
            "My <WiFi> & \"Net\"",
            "p&ss<word>",
            ProfileSecurity::Wpa2PskAes,
        );
        assert!(xml.contains("<name>My &lt;WiFi&gt; &amp; &quot;Net&quot;</name>"));
        assert!(xml.contains("<keyType>passPhrase</keyType>"));
        assert!(xml.contains("<keyMaterial>p&amp;ss&lt;word&gt;</keyMaterial>"));
        assert!(xml.contains("<authentication>WPA2PSK</authentication>"));
        assert!(xml.contains("<encryption>AES</encryption>"));
    }

    #[test]
    fn builds_raw_hex_psk_as_network_key() {
        let raw_psk = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let xml = build_wifi_profile("HexNet", raw_psk, ProfileSecurity::Wpa2PskAes);
        assert!(xml.contains("<keyType>networkKey</keyType>"));
        assert!(xml.contains(&format!("<keyMaterial>{}</keyMaterial>", raw_psk)));
    }

    #[test]
    fn builds_open_profile_without_shared_key() {
        let xml = build_wifi_profile("CafeWiFi", "", ProfileSecurity::Open);
        assert!(xml.contains("<authentication>open</authentication>"));
        assert!(xml.contains("<encryption>none</encryption>"));
        assert!(!xml.contains("<sharedKey>"));
    }

    #[test]
    fn validates_hosted_network_passphrase() {
        assert!(validate_hosted_network_passphrase("").is_err());
        assert!(validate_hosted_network_passphrase("short").is_err());
        assert!(validate_hosted_network_passphrase(&"a".repeat(64)).is_err());
        assert!(validate_hosted_network_passphrase("bad\0pass123").is_err());
        let valid = validate_hosted_network_passphrase("password123").unwrap();
        assert_eq!(valid, b"password123\0");
    }

    #[test]
    fn rejects_embedded_nul_in_wide_conversion() {
        assert!(str_to_wide_null("abc\0def").is_err());
        assert_eq!(str_to_wide_null("abc").unwrap(), vec![97, 98, 99, 0]);
    }
}
