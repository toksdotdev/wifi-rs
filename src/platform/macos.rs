use crate::{
    connectivity::{Connectivity, WifiConnectionError},
    hotspot::WifiHotspot,
    platform::{Config, WifiError, WifiInterface},
};
use objc2::rc::{autoreleasepool, Retained};
use objc2_core_wlan::{
    CWErr, CWErrorDomain, CWInterface, CWInterfaceMode, CWNetwork, CWPHYMode, CWSecurity,
    CWWiFiClient,
};
use objc2_foundation::{NSError, NSString};
use std::io;

#[derive(Debug)]
pub struct Connection {
    #[allow(dead_code)]
    pub(crate) ssid: String,
}

/// Wireless network interface for mac operating system.
#[derive(Debug)]
pub struct Osx {
    pub(crate) connection: Option<Connection>,
    pub(crate) interface: String,
    interface_explicit: bool,
}

/// Configuration for a wireless hotspot.
#[allow(dead_code)]
pub struct HotspotConfig;

impl Osx {
    pub fn new(config: Option<Config>) -> Self {
        let explicit_interface = config.and_then(|cfg| cfg.interface);
        Osx {
            connection: None,
            interface: explicit_interface.unwrap_or("en0").to_string(),
            interface_explicit: explicit_interface.is_some(),
        }
    }

    fn resolve_interface(&self) -> Result<Retained<CWInterface>, io::Error> {
        let client = unsafe { CWWiFiClient::sharedWiFiClient() };
        let ns_name = NSString::from_str(&self.interface);

        if let Some(iface) = unsafe { client.interfaceWithName(Some(&ns_name)) } {
            return Ok(iface);
        }

        if !self.interface_explicit {
            if let Some(iface) = unsafe { client.interface() } {
                return Ok(iface);
            }
        }

        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Wi-Fi interface '{}' not found", self.interface),
        ))
    }
}

fn default_interface() -> Option<Retained<CWInterface>> {
    let client = unsafe { CWWiFiClient::sharedWiFiClient() };
    unsafe { client.interface() }
}

fn ns_error_to_io_error(err: &NSError) -> io::Error {
    io::Error::new(io::ErrorKind::Other, err.localizedDescription().to_string())
}

fn is_auth_or_association_rejection(err: &NSError) -> bool {
    let cw_domain = unsafe { CWErrorDomain };
    if &*err.domain() != cw_domain {
        return false;
    }

    matches!(
        CWErr(err.code()),
        CWErr::CWEAPOLErr
            | CWErr::CWReassociationDeniedErr
            | CWErr::CWAssociationDeniedErr
            | CWErr::CWAuthenticationAlgorithmUnsupportedErr
            | CWErr::CWInvalidAuthenticationSequenceNumberErr
            | CWErr::CWChallengeFailureErr
            | CWErr::CWAPFullErr
            | CWErr::CWInvalidPMKErr
            | CWErr::CWSupplicantTimeoutErr
    )
}

fn select_strongest_compatible_network<'a>(
    networks: &'a [Retained<CWNetwork>],
    has_password: bool,
) -> Option<&'a CWNetwork> {
    networks
        .iter()
        .filter(|net| {
            let is_open = unsafe { net.supportsSecurity(CWSecurity::None) };
            if has_password {
                !is_open
            } else {
                is_open
            }
        })
        .max_by_key(|net| unsafe { net.rssiValue() })
        .map(|net| net.as_ref())
}

/// Wifi interface for osx operating system.
/// This provides basic functionalities for wifi interface.
impl WifiInterface for Osx {
    fn is_wifi_enabled() -> Result<bool, WifiError> {
        autoreleasepool(|_| match default_interface() {
            Some(iface) => Ok(unsafe { iface.powerOn() }),
            None => Ok(false),
        })
    }

    /// Turn on the wireless network adapter.
    fn turn_on() -> Result<(), WifiError> {
        autoreleasepool(|_| {
            let iface = default_interface().ok_or_else(|| {
                WifiError::IoError(io::Error::new(
                    io::ErrorKind::NotFound,
                    "No Wi-Fi interface found",
                ))
            })?;

            unsafe { iface.setPower_error(true) }
                .map_err(|err| WifiError::IoError(ns_error_to_io_error(&err)))
        })
    }

    /// Turn off the wireless adapter.
    fn turn_off() -> Result<(), WifiError> {
        autoreleasepool(|_| {
            let iface = default_interface().ok_or_else(|| {
                WifiError::IoError(io::Error::new(
                    io::ErrorKind::NotFound,
                    "No Wi-Fi interface found",
                ))
            })?;

            unsafe { iface.setPower_error(false) }
                .map_err(|err| WifiError::IoError(ns_error_to_io_error(&err)))
        })
    }
}

/// Wireless network connectivity functionality.
impl Connectivity for Osx {
    /// Attempts to connect to a wireless network with a given SSID and password.
    fn connect(&mut self, ssid: &str, password: &str) -> Result<bool, WifiConnectionError> {
        autoreleasepool(|_| {
            let iface =
                self.resolve_interface()
                    .map_err(|err| WifiConnectionError::Other {
                        kind: WifiError::IoError(err),
                    })?;

            if !unsafe { iface.powerOn() } {
                return Err(WifiConnectionError::Other {
                    kind: WifiError::WifiDisabled,
                });
            }

            let ns_ssid = NSString::from_str(ssid);
            let scan_results = unsafe { iface.scanForNetworksWithName_error(Some(&ns_ssid)) }
                .map_err(|err| {
                    WifiConnectionError::FailedToConnect(err.localizedDescription().to_string())
                })?;

            let networks: Vec<Retained<CWNetwork>> = scan_results.to_vec();
            let network = match select_strongest_compatible_network(&networks, !password.is_empty())
            {
                Some(net) => net,
                None => return Ok(false),
            };

            let ns_password = if password.is_empty() {
                None
            } else {
                Some(NSString::from_str(password))
            };

            match unsafe { iface.associateToNetwork_password_error(network, ns_password.as_deref()) }
            {
                Ok(()) => {
                    self.connection = Some(Connection {
                        ssid: String::from(ssid),
                    });
                    Ok(true)
                }
                Err(err) => {
                    if is_auth_or_association_rejection(&err) {
                        Ok(false)
                    } else {
                        Err(WifiConnectionError::FailedToConnect(
                            err.localizedDescription().to_string(),
                        ))
                    }
                }
            }
        })
    }

    /// Attempts to disconnect from a wireless network currently connected to.
    fn disconnect(&self) -> Result<bool, WifiConnectionError> {
        autoreleasepool(|_| {
            let iface = self
                .resolve_interface()
                .map_err(|err| WifiConnectionError::FailedToDisconnect(err.to_string()))?;

            let was_associated = unsafe {
                iface.wlanChannel().is_some()
                    || iface.activePHYMode() != CWPHYMode::ModeNone
                    || iface.interfaceMode() != CWInterfaceMode::None
            };

            if !was_associated {
                return Ok(false);
            }

            unsafe {
                iface.disassociate();
            }

            Ok(true)
        })
    }
}

/// Wireless hotspot functionality for a wifi interface.
impl WifiHotspot for Osx {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corewlan_is_wifi_enabled_succeeds() {
        let enabled = Osx::is_wifi_enabled();
        assert!(enabled.is_ok(), "CoreWLAN power query failed: {:?}", enabled);
    }

    #[test]
    fn rejects_non_cw_error_domain_for_auth_classification() {
        autoreleasepool(|_| {
            let domain = NSString::from_str("NSPOSIXErrorDomain");
            let err = NSError::new(1, &domain);
            assert!(!is_auth_or_association_rejection(&err));

            let cw_domain = unsafe { CWErrorDomain };
            let pmk_err = NSError::new(CWErr::CWInvalidPMKErr.0, cw_domain);
            assert!(is_auth_or_association_rejection(&pmk_err));

            let param_err = NSError::new(CWErr::CWInvalidParameterErr.0, cw_domain);
            assert!(!is_auth_or_association_rejection(&param_err));
        });
    }
}
