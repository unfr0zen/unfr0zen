//! Host operating system, network and power integration.

pub(crate) mod arp;
pub(crate) mod clock;
pub(crate) mod durable;
pub(crate) mod entropy;
pub(crate) mod logger;
pub(crate) mod network;
pub(crate) mod power;
pub(crate) mod thread_sleep;
pub(crate) mod wake;
pub(crate) mod wifi;
