use crate::connectivity::{Connectivity, NetworkInfo, WifiConnectionError};
use crate::platforms::{Connection, WiFi, WifiError, WifiInterface};
use std::io::{self, ErrorKind};
use std::process::Command;

/// Wireless network connectivity functionality.
impl Connectivity for WiFi {
    /// Attempts to connect to a wireless network with a given SSID and password.
    fn connect(&mut self, ssid: &str, password: &str) -> Result<bool, WifiConnectionError> {
        if !WiFi::is_wifi_enabled().map_err(|err| WifiConnectionError::Other { kind: err })? {
            return Err(WifiConnectionError::Other {
                kind: WifiError::WifiDisabled,
            });
        }

        let output = Command::new("nmcli")
            .args(&[
                "d",
                "wifi",
                "connect",
                ssid,
                "password",
                &password,
                "ifname",
                &self.interface,
            ])
            .output()
            .map_err(|err| WifiConnectionError::FailedToConnect(format!("{}", err)))?;

        if !String::from_utf8_lossy(&output.stdout)
            .as_ref()
            .contains("successfully activated")
        {
            return Ok(false);
        }

        self.connection = Some(Connection {
            // ssid: String::from(ssid),
        });

        Ok(true)
    }

    /// Attempts to disconnect from a wireless network currently connected to.
    fn disconnect(&self) -> Result<bool, WifiConnectionError> {
        let output = Command::new("nmcli")
            .args(&["d", "disconnect", "ifname", &self.interface])
            .output()
            .map_err(|err| WifiConnectionError::FailedToDisconnect(format!("{}", err)))?;

        Ok(String::from_utf8_lossy(&output.stdout)
            .as_ref()
            .contains("disconnect"))
    }

    /// Attemps to list all available netowrks
    fn list_networks(&self) -> Result<Vec<NetworkInfo>, WifiConnectionError> {
        if !WiFi::is_wifi_enabled().map_err(|err| WifiConnectionError::Other { kind: err })? {
            return Err(WifiConnectionError::Other {
                kind: WifiError::WifiDisabled,
            });
        }

        let output = Command::new("nmcli")
            .args(&[
                "-t",
                "-f",
                "ACTIVE,SSID,SIGNAL,BSSID",
                "dev",
                "wifi",
                // "list", // using interface gives us 0 results
                // "ifname",
                // &self.interface,
            ])
            .output()
            .map_err(|err| WifiConnectionError::FailedToConnect(format!("{}", err)))?;

        let stdout = String::from_utf8_lossy(&output.stdout);

        let mut networks = Vec::new();
        for line in stdout.lines() {
            let mut parts = line.splitn(4, ':');

            let (Some(active), Some(ssid), Some(signal_str), Some(bssid)) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
                return Err(WifiConnectionError::Other {
                    kind: WifiError::IoError(
                        io::Error::new(
                            ErrorKind::InvalidInput,
                            format!("Failed to parse mcli output")
                        )
                    )
                });
            };

            networks.push(NetworkInfo {
                active: active == "yes",
                ssid: ssid.to_string(),
                mac_address: bssid.to_string(),
                signal: signal_str.parse::<i32>().unwrap_or(0),
            });
        }

        Ok(networks)
    }
}
