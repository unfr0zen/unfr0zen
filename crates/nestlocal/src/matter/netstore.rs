//! The node's network store, shared by the Network Commissioning handler,
//! which owns what it is given, and nestlocal, which reads it.

use rs_matter::dm::clusters::net_comm::{NetworkType, Networks, NetworksError, WirelessCreds};
use rs_matter::error::Error;
use rs_matter::utils::cell::RefCell;
use rs_matter::utils::sync::blocking::Mutex;

pub struct Shared<'a, N>(pub &'a Mutex<RefCell<N>>);

impl<N> Clone for Shared<'_, N> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<N> Copy for Shared<'_, N> {}

impl<N: Networks> Shared<'_, N> {
    fn with<R>(&self, f: impl FnOnce(&mut N) -> R) -> R {
        self.0.lock(|networks| f(&mut networks.borrow_mut()))
    }
}

impl<N: Networks> Networks for Shared<'_, N> {
    fn max_networks(&self) -> Result<u8, Error> {
        self.with(|n| n.max_networks())
    }

    fn networks(&self, f: &mut dyn FnMut(&[u8]) -> Result<(), Error>) -> Result<(), Error> {
        self.with(|n| n.networks(f))
    }

    fn creds(
        &self,
        network_id: &[u8],
        f: &mut dyn FnMut(&WirelessCreds) -> Result<(), Error>,
    ) -> Result<u8, NetworksError> {
        self.with(|n| n.creds(network_id, f))
    }

    fn next_creds(
        &self,
        last_network_id: Option<&[u8]>,
        f: &mut dyn FnMut(&WirelessCreds) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        self.with(|n| n.next_creds(last_network_id, f))
    }

    fn enabled(&self) -> Result<bool, Error> {
        self.with(|n| n.enabled())
    }

    fn set_enabled(&mut self, enabled: bool) -> Result<(), Error> {
        self.with(|n| n.set_enabled(enabled))
    }

    fn add_or_update(&mut self, creds: &WirelessCreds<'_>) -> Result<u8, NetworksError> {
        self.with(|n| n.add_or_update(creds))
    }

    fn reorder(&mut self, index: u8, network_id: &[u8]) -> Result<u8, NetworksError> {
        self.with(|n| n.reorder(index, network_id))
    }

    fn remove(&mut self, network_id: &[u8]) -> Result<u8, NetworksError> {
        self.with(|n| n.remove(network_id))
    }

    fn managed(&self) -> Result<bool, Error> {
        self.with(|n| n.managed())
    }

    fn set_managed(&mut self, managed: bool) -> Result<(), Error> {
        self.with(|n| n.set_managed(managed))
    }

    fn reset(&mut self) -> Result<(), Error> {
        self.with(|n| n.reset())
    }

    fn load(&mut self, data: &[u8]) -> Result<(), Error> {
        self.with(|n| n.load(data))
    }

    fn save(&self, buf: &mut [u8]) -> Result<Option<usize>, Error> {
        self.with(|n| n.save(buf))
    }

    fn net_type(&self) -> Option<NetworkType> {
        self.with(|n| n.net_type())
    }
}
