//! Matter's WiFi network commissioning, on a unit nlclient has already put
//! on its WiFi. A commissioner adding the node over Bluetooth hands it the
//! credentials of a WiFi network (CHIP's refuses to go on with a node that
//! offers neither WiFi nor Thread). The unit stays on the network nlclient
//! joined: connecting succeeds once it is online there, and the credentials
//! stay Matter's record of what the commissioner gave.
use std::sync::Mutex;

use rs_matter::dm::clusters::net_comm::{
    NetCtl, NetCtlError, NetCtlStatus, NetworkCommissioningStatusEnum, NetworkCommissioningStatusMap as _,
    NetworkScanInfo, NetworkType, WiFiBandEnum, WiFiSecurityBitmap, WirelessCreds,
};
use rs_matter::dm::clusters::wifi_diag::{WifiDiag, WirelessDiag};
use rs_matter::dm::networks::NetChangeNotif;
use rs_matter::error::{Error, ErrorCode};

use crate::logf;

pub type WifiNetworks = rs_matter::dm::networks::wireless::WifiNetworks<1>;

#[derive(Default)]
struct Status {
    id: Option<Vec<u8>>,
    status: Option<NetworkCommissioningStatusEnum>,
}

/// The network the unit is on, as connman reports it: SSID and signal.
type Current = fn() -> Option<(String, u8)>;

pub struct Controller {
    status: Mutex<Status>,
    current: Current,
}

impl Default for Controller {
    fn default() -> Self {
        Self { status: Mutex::default(), current: crate::system::network::wifi }
    }
}

/// connman's signal strength (0-100) as dBm, roughly.
fn rssi(strength: u8) -> i8 {
    (i16::from(strength.min(100)) / 2 - 100) as i8
}

impl NetCtl for Controller {
    fn net_type(&self) -> NetworkType {
        NetworkType::Wifi
    }

    /// The network the unit is on: the one a commissioner can have it join.
    async fn scan<F>(&self, network: Option<&[u8]>, mut f: F) -> Result<(), NetCtlError>
    where
        F: FnMut(&NetworkScanInfo) -> Result<(), Error>,
    {
        let Some((ssid, strength)) = (self.current)() else {
            return Ok(());
        };
        if network.is_none_or(|id| id == ssid.as_bytes()) {
            f(&NetworkScanInfo::Wifi {
                security: WiFiSecurityBitmap::WPA_2_PERSONAL,
                ssid: ssid.as_bytes(),
                bssid: &[0; 6],
                channel: 0,
                band: WiFiBandEnum::V2G4,
                rssi: rssi(strength),
            })?;
        }
        Ok(())
    }

    async fn connect(&self, creds: &WirelessCreds<'_>) -> Result<(), NetCtlError> {
        let WirelessCreds::Wifi { ssid, .. } = creds else {
            return Err(Error::from(ErrorCode::InvalidData).into());
        };
        let result = match (self.current)() {
            Some((current, _)) => {
                if current.as_bytes() != *ssid {
                    logf!(
                        "matter: the commissioner gave WiFi {:?}; the unit stays on {current:?}",
                        String::from_utf8_lossy(ssid)
                    );
                }
                Ok(())
            }
            None => Err(NetCtlError::NetworkNotFound),
        };
        let mut status = self.status.lock().unwrap();
        status.id = Some(ssid.to_vec());
        status.status = Some(
            NetworkCommissioningStatusEnum::map_ctl_status(&result)
                .map_or(NetworkCommissioningStatusEnum::OtherConnectionFailure, |(status, _)| status),
        );
        result
    }
}

impl NetCtlStatus for Controller {
    fn last_networking_status(&self) -> Result<Option<NetworkCommissioningStatusEnum>, Error> {
        Ok(self.status.lock().unwrap().status)
    }
    fn last_network_id<F, R>(&self, f: F) -> Result<R, Error>
    where
        F: FnOnce(Option<&[u8]>) -> Result<R, Error>,
    {
        f(self.status.lock().unwrap().id.as_deref())
    }
    fn last_connect_error_value(&self) -> Result<Option<i32>, Error> {
        Ok(None)
    }
}

impl WirelessDiag for Controller {
    fn connected(&self) -> Result<bool, Error> {
        Ok((self.current)().is_some())
    }
}
impl WifiDiag for Controller {}
impl super::NetworkController for Controller {
    type Store = WifiNetworks;

    fn root<'a>(
        &'a self,
        matter: &'a rs_matter::Matter<'a>,
        networks: super::netstore::Shared<'a, Self::Store>,
        rand: impl rand::Rng,
    ) -> impl rs_matter::dm::AsyncHandler + 'a {
        rs_matter::dm::endpoints::WifiSysHandlerBuilder::new(networks, self, self)
            .netif_diag(&super::netifs::Netifs)
            .build(matter, rand)
    }
}
impl NetChangeNotif for Controller {
    async fn wait_changed(&self) {
        std::future::pending().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on_home() -> Option<(String, u8)> {
        Some(("Home".into(), 60))
    }
    fn offline() -> Option<(String, u8)> {
        None
    }

    #[test]
    fn a_commissioners_wifi_connects_while_the_unit_is_online_on_its_own() {
        let on = Controller { status: Mutex::default(), current: on_home };
        for ssid in [&b"Home"[..], b"Phone's network"] {
            let creds = WirelessCreds::Wifi { ssid, pass: b"secret" };
            assert!(futures_lite::future::block_on(on.connect(&creds)).is_ok());
            assert_eq!(on.last_networking_status().unwrap(), Some(NetworkCommissioningStatusEnum::Success));
            assert_eq!(on.last_network_id(|id| Ok(id.map(<[u8]>::to_vec))).unwrap().as_deref(), Some(ssid));
        }
        let off = Controller { status: Mutex::default(), current: offline };
        let creds = WirelessCreds::Wifi { ssid: b"Home", pass: b"secret" };
        assert!(futures_lite::future::block_on(off.connect(&creds)).is_err());
        assert_ne!(off.last_networking_status().unwrap(), Some(NetworkCommissioningStatusEnum::Success));
        assert!(!off.connected().unwrap());
    }

    #[test]
    fn a_scan_finds_the_network_the_unit_is_on() {
        let on = Controller { status: Mutex::default(), current: on_home };
        let mut found = Vec::new();
        let mut collect = |info: &NetworkScanInfo| {
            if let NetworkScanInfo::Wifi { ssid, rssi, .. } = info {
                found.push((ssid.to_vec(), *rssi));
            }
            Ok(())
        };
        futures_lite::future::block_on(on.scan(None, &mut collect)).unwrap();
        futures_lite::future::block_on(on.scan(Some(b"Other"), &mut collect)).unwrap();
        assert_eq!(found, [(b"Home".to_vec(), -70)]);
    }
}
