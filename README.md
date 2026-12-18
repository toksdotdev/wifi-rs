# WiFi-rs

A Rust crate to interface with and manage Wi-Fi networks using native OS APIs.

## Native Backends

- **macOS**: CoreWLAN (`CWWiFiClient`, `CWInterface`)
- **Linux**: NetworkManager over D-Bus (`org.freedesktop.NetworkManager`)
- **Windows**: Native WiFi API (`wlanapi.dll`) and IP Helper (`iphlpapi.dll`)

## Features

- Connect to a Wi-Fi network (`Windows`, `Linux`, `macOS`).
- Disconnect from a Wi-Fi network (`Windows`, `Linux`, `macOS`).
- Create, start, and stop a hotspot (`Windows`, `Linux`).

## Supported Network Types

**Open**, **WEP**, **WPA/WPA2-PSK**, and **WPA3-SAE** personal networks are supported (IP configuration obtained via DHCP; enterprise/802.1X networks are not supported).

## Example

```rust
use wifi_rs::{prelude::*, WiFi};

fn main() -> Result<(), WifiConnectionError> {
    let config = Some(Config {
        interface: Some("wlo1"),
    });

    let mut wifi = WiFi::new(config);

    match wifi.connect("AndroidAPSD22", "belm4235") {
        Ok(true) => println!("Connection successful."),
        Ok(false) => println!("Could not connect (wrong password, unavailable network, incompatible security, or timeout)."),
        Err(err) => println!("The following error occurred: {:?}", err),
    }

    Ok(())
}
```

## Contribution

Any feature you feel is missing, why not send in a Pull Request, and let's help make this project better. Or if there are any bugs, kindly create an issue, so we could work together towards fixing it.

## Support

Love this project, please show some love by starring the project 😃.
