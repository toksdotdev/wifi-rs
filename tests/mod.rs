use std::fmt::Debug;
use std::io;
use wifi_rs::{prelude::*, WiFi};

#[test]
fn public_api_surface_intact() {
    fn assert_debug<T: Debug>() {}
    fn assert_clone<T: Clone>() {}
    fn assert_connectivity<T: Connectivity>() {}
    fn assert_hotspot<T: WifiHotspot>() {}

    assert_debug::<WiFi>();
    assert_debug::<Config<'_>>();
    assert_clone::<Config<'_>>();
    assert_debug::<WifiConnectionError>();
    assert_debug::<WifiHotspotError>();
    assert_connectivity::<WiFi>();
    assert_hotspot::<WiFi>();

    let cfg = Config {
        interface: Some("en0"),
    };
    let _cfg_clone = cfg.clone();
    let _wifi_default = WiFi::new(None);
    let _wifi_cfg = WiFi::new(Some(cfg));

    // Verify exact method signatures via function pointer coercion
    let _new_fn: fn(Option<Config<'_>>) -> WiFi = WiFi::new;
    let _connect_fn: fn(&mut WiFi, &str, &str) -> Result<bool, WifiConnectionError> =
        <WiFi as Connectivity>::connect;
    let _disconnect_fn: fn(&WiFi) -> Result<bool, WifiConnectionError> =
        <WiFi as Connectivity>::disconnect;
    let _create_hotspot_fn: fn(
        &mut WiFi,
        &str,
        &str,
        Option<&HotspotConfig>,
    ) -> Result<bool, WifiHotspotError> = <WiFi as WifiHotspot>::create_hotspot;
    let _start_hotspot_fn: fn() -> Result<bool, WifiHotspotError> =
        <WiFi as WifiHotspot>::start_hotspot;
    let _stop_hotspot_fn: fn(&mut WiFi) -> Result<bool, WifiHotspotError> =
        <WiFi as WifiHotspot>::stop_hotspot;

    // Verify From<io::Error> for WifiConnectionError
    let io_err = io::Error::new(io::ErrorKind::Other, "test");
    let conn_err: WifiConnectionError = io_err.into();
    match conn_err {
        WifiConnectionError::Other { .. } => {}
        WifiConnectionError::FailedToConnect(_) | WifiConnectionError::FailedToDisconnect(_) => {
            panic!("expected Other variant")
        }
        #[cfg(target_os = "windows")]
        WifiConnectionError::AddNetworkProfileFailed => panic!("expected Other variant"),
    }

    // Verify platform-specific HotspotConfig and providers prelude re-exports
    #[cfg(target_os = "linux")]
    {
        let _hc: HotspotConfig = HotspotConfig::new(Some(HotspotBand::Bg), Some(Channel::One));
        let _hc2: providers::prelude::HotspotConfig =
            HotspotConfig::new(Some(HotspotBand::A), Some(Channel::Six));
        assert_eq!(format!("{}", HotspotBand::A), "a");
        assert_eq!(format!("{}", HotspotBand::Bg), "bg");
        assert_eq!(Channel::One as u8, 1);
        assert_eq!(Channel::Six as u8, 6);
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let _hc: HotspotConfig = HotspotConfig;
        let _hc2: providers::prelude::HotspotConfig = providers::prelude::HotspotConfig;
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_corewlan_nonexistent_interface_returns_error() {
    let mut wifi = WiFi::new(Some(Config {
        interface: Some("nonexistent_wifi_iface_999"),
    }));

    let connect_res = wifi.connect("DoesNotExist", "password123");
    assert!(matches!(connect_res, Err(WifiConnectionError::Other { .. })));

    let disconnect_res = wifi.disconnect();
    assert!(matches!(
        disconnect_res,
        Err(WifiConnectionError::FailedToDisconnect(_))
    ));
}
