//! What the nestlocal service and the thread-rcp bridge share: the units'
//! device tables, the radio's SPI, and its wake line.

pub mod device;
pub mod radio;

pub use radio::{spi, wakeup as radio_wakeup};
