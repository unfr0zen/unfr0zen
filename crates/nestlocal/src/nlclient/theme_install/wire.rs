//! Fragmentation for Zigbee and Matter requests to the shared installer.
//! A token identifies one RPC, while the persisted installer job identifies
//! the operation across transport retries and device restarts.
use std::sync::{mpsc, Mutex};

use serde_json::{json, Value};

use crate::thermostat::bridge::Bridge;

const PUSH: u8 = 1;
const POLL: u8 = 2;
const ERROR: u8 = 0x7f;
const MALFORMED: u8 = 1;
const BUSY: u8 = 2;
const UNKNOWN_TOKEN: u8 = 3;
const CONFLICT: u8 = 4;
const TOO_LARGE: u8 = 5;
const MAX_REQUEST: usize = 24 * 1024;
const RESPONSE_HEADER: usize = 10;

#[derive(Default)]
pub(crate) struct ThemeWire {
    state: Mutex<WireState>,
}

#[derive(Default)]
struct WireState {
    token: u32,
    request: Vec<u8>,
    pending: Option<mpsc::Receiver<Value>>,
    response: Option<Vec<u8>>,
    /// How far the response has been read.
    read: usize,
}

fn header(op: u8, token: u32) -> Vec<u8> {
    let mut result = vec![op];
    result.extend_from_slice(&token.to_le_bytes());
    result
}

fn failure(token: u32, code: u8) -> Vec<u8> {
    let mut result = header(ERROR, token);
    result.push(code);
    result
}

impl WireState {
    fn refresh(&mut self) {
        let Some(rx) = &self.pending else {
            return;
        };
        let status = match rx.try_recv() {
            Ok(value) => value,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                let request: Value = serde_json::from_slice(&self.request).unwrap_or_default();
                json!({"job":request["job"],"state":"error","error":"theme installer unavailable"})
            }
        };
        let mut response = status.to_string().into_bytes();
        if response.len() > u16::MAX as usize {
            let request: Value = serde_json::from_slice(&self.request).unwrap_or_default();
            response = json!({"job":request["job"],"state":"error","error":"theme response too large"})
                .to_string()
                .into_bytes();
        }
        self.response = Some(response);
        self.pending = None;
    }

    fn push(
        &mut self,
        token: u32,
        offset: usize,
        last: bool,
        bytes: &[u8],
        submit: impl FnOnce(Value) -> Result<mpsc::Receiver<Value>, ()>,
    ) -> Result<Vec<u8>, u8> {
        if bytes.is_empty() {
            return Err(MALFORMED);
        }
        let end = offset + bytes.len();
        if end > MAX_REQUEST {
            return Err(TOO_LARGE);
        }
        if token != self.token {
            if offset != 0 {
                return Err(UNKNOWN_TOKEN);
            }
            if self.pending.is_some() {
                return Err(BUSY);
            }
            *self = Self { token, ..Default::default() };
        }
        if offset < self.request.len() {
            if self.request.get(offset..end) != Some(bytes) || (last && end != self.request.len()) {
                return Err(CONFLICT);
            }
        } else if offset == self.request.len() && self.pending.is_none() && self.response.is_none() {
            self.request.extend_from_slice(bytes);
        } else {
            return Err(CONFLICT);
        }
        if last && self.pending.is_none() && self.response.is_none() {
            let request: Value = serde_json::from_slice(&self.request).map_err(|_| MALFORMED)?;
            if !request.is_object() {
                return Err(MALFORMED);
            }
            self.pending = Some(submit(request).map_err(|_| BUSY)?);
        }
        let mut reply = header(PUSH, token);
        reply.extend_from_slice(&(self.request.len() as u16).to_le_bytes());
        Ok(reply)
    }

    /// A request is coming in pages, the installer has it, or its response has pages left to read.
    fn in_transfer(&self) -> bool {
        self.token != 0
            && (self.pending.is_some()
                || match &self.response {
                    Some(response) => self.read < response.len(),
                    None => !self.request.is_empty(),
                })
    }

    fn poll(&mut self, token: u32, offset: usize, max_reply: usize) -> Result<Vec<u8>, u8> {
        if token != self.token {
            return Err(UNKNOWN_TOKEN);
        }
        let mut reply = header(POLL, token);
        if let Some(response) = &self.response {
            if offset > response.len() {
                return Err(CONFLICT);
            }
            let end = offset.saturating_add(max_reply - RESPONSE_HEADER).min(response.len());
            self.read = self.read.max(end);
            reply.push(1);
            reply.extend_from_slice(&(response.len() as u16).to_le_bytes());
            reply.extend_from_slice(&(offset as u16).to_le_bytes());
            reply.extend_from_slice(&response[offset..end]);
        } else if offset == 0 {
            reply.push(0);
            reply.extend_from_slice(&[0; 4]);
        } else {
            return Err(CONFLICT);
        }
        Ok(reply)
    }
}

impl ThemeWire {
    /// Return a correlated acknowledgement or response page without blocking
    /// the Zigbee radio or Matter interaction loop.
    pub(crate) fn exchange(&self, bridge: &Bridge, packet: &[u8], max_reply: usize) -> Vec<u8> {
        let reply = self.exchange_with(packet, max_reply, |request| bridge.submit_theme_request(request));
        if reply[0] != ERROR {
            let id = self as *const Self as usize;
            if self.in_transfer() {
                bridge.theme_wire_activity(id);
            } else {
                bridge.theme_wire_done(id);
            }
        }
        reply
    }

    pub(super) fn in_transfer(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.refresh();
        state.in_transfer()
    }

    pub(super) fn exchange_with(
        &self,
        packet: &[u8],
        max_reply: usize,
        submit: impl FnOnce(Value) -> Result<mpsc::Receiver<Value>, ()>,
    ) -> Vec<u8> {
        let token = packet.get(1..5).map(|b| u32::from_le_bytes(b.try_into().unwrap())).unwrap_or_default();
        if token == 0 || packet.len() < 7 || max_reply < RESPONSE_HEADER + 1 {
            return failure(token, MALFORMED);
        }
        let offset = u16::from_le_bytes([packet[5], packet[6]]) as usize;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.refresh();
        let result = match packet[0] {
            PUSH if packet.get(7).is_some_and(|&last| last <= 1) && packet.len() > 8 => {
                state.push(token, offset, packet[7] != 0, &packet[8..], submit)
            }
            POLL if packet.len() == 7 => state.poll(token, offset, max_reply),
            _ => Err(MALFORMED),
        };
        result.unwrap_or_else(|code| failure(token, code))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(token: u32, offset: u16, last: bool, data: &[u8]) -> Vec<u8> {
        let mut out = header(PUSH, token);
        out.extend_from_slice(&offset.to_le_bytes());
        out.push(u8::from(last));
        out.extend_from_slice(data);
        out
    }

    fn poll(token: u32, offset: u16) -> Vec<u8> {
        let mut out = header(POLL, token);
        out.extend_from_slice(&offset.to_le_bytes());
        out
    }

    fn unexpected(_: Value) -> Result<mpsc::Receiver<Value>, ()> {
        panic!("duplicate request was submitted")
    }

    #[test]
    fn requests_and_responses_are_paged_and_duplicates_replayed() {
        let wire = ThemeWire::default();
        let data = br#"{"op":"inventory"}"#;
        let first = push(7, 0, false, &data[..5]);
        let last = push(7, 5, true, &data[5..]);
        assert!(!wire.in_transfer());
        let ack = wire.exchange_with(&first, 15, unexpected);
        assert_eq!(ack, [1, 7, 0, 0, 0, 5, 0]);
        assert!(wire.in_transfer(), "a request in pages");
        assert_eq!(wire.exchange_with(&first, 15, unexpected), ack);
        let (tx, rx) = mpsc::channel();
        let ack = wire.exchange_with(&last, 15, |request| {
            assert_eq!(request["op"], "inventory");
            Ok(rx)
        });
        assert_eq!(ack[0], PUSH);
        assert_eq!(wire.exchange_with(&last, 15, unexpected), ack);
        assert_eq!(wire.exchange_with(&poll(7, 0), 15, unexpected)[5], 0);
        assert_eq!(wire.exchange_with(&push(8, 0, true, data), 15, unexpected), failure(8, BUSY));
        assert!(wire.in_transfer(), "with the installer");
        let status = json!({"protocol":1,"active":"stock"});
        tx.send(status.clone()).unwrap();
        let mut bytes = Vec::new();
        loop {
            let reply = wire.exchange_with(&poll(7, bytes.len() as u16), 15, unexpected);
            assert_eq!(reply[0], POLL);
            assert_eq!(reply[5], 1);
            assert!(reply.len() <= 15);
            let total = u16::from_le_bytes([reply[6], reply[7]]) as usize;
            bytes.extend_from_slice(&reply[RESPONSE_HEADER..]);
            if bytes.len() == total {
                break;
            }
            assert!(wire.in_transfer(), "pages left to read");
        }
        assert!(!wire.in_transfer(), "read to its end");
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), status);
        assert_eq!(wire.exchange_with(&last, 15, unexpected), ack);
    }

    #[test]
    fn malformed_offsets_and_busy_queue_cannot_submit_partial_requests() {
        let wire = ThemeWire::default();
        let data = br#"{"op":"inventory"}"#;
        assert_eq!(wire.exchange_with(&[PUSH], 72, unexpected), failure(0, MALFORMED));
        assert_eq!(wire.exchange_with(&push(9, 1, true, data), 72, unexpected), failure(9, UNKNOWN_TOKEN));
        wire.exchange_with(&push(9, 0, false, &data[..5]), 72, unexpected);
        assert_eq!(wire.exchange_with(&push(9, 2, false, b"x"), 72, unexpected), failure(9, CONFLICT));
        assert_eq!(wire.exchange_with(&push(9, 6, true, &data[5..]), 72, unexpected), failure(9, CONFLICT));
        assert_eq!(wire.exchange_with(&push(9, 5, true, &data[5..]), 72, |_| Err(())), failure(9, BUSY));
        let (tx, rx) = mpsc::channel();
        assert_eq!(wire.exchange_with(&push(9, 5, true, &data[5..]), 72, |_| Ok(rx))[0], PUSH);
        tx.send(json!({"state":"installed"})).unwrap();
        assert_eq!(wire.exchange_with(&poll(9, 0), 72, unexpected)[5], 1);
        assert_eq!(wire.exchange_with(&poll(9, 500), 72, unexpected), failure(9, CONFLICT));
    }

    #[test]
    fn wire_rejects_invalid_json_and_bounds_incomplete_requests() {
        let wire = ThemeWire::default();
        assert_eq!(wire.exchange_with(&push(0, 0, true, b"{}"), 72, unexpected), failure(0, MALFORMED));
        assert_eq!(wire.exchange_with(&push(1, 0, true, b"[]"), 72, unexpected), failure(1, MALFORMED));
        assert_eq!(
            wire.exchange_with(&push(2, 0, false, &vec![0; MAX_REQUEST + 1]), 72, unexpected),
            failure(2, TOO_LARGE)
        );
        assert_eq!(wire.exchange_with(&push(3, 0, true, b"not-json"), 72, unexpected), failure(3, MALFORMED));
        assert_eq!(wire.exchange_with(&poll(3, 0), 10, unexpected), failure(3, MALFORMED));
    }

    #[test]
    fn disconnected_worker_returns_correlated_error_and_new_request_recovers() {
        let wire = ThemeWire::default();
        let request = br#"{"op":"status","job":"request-job"}"#;
        let (tx, rx) = mpsc::channel();
        assert_eq!(wire.exchange_with(&push(7, 0, true, request), 100, |_| Ok(rx))[0], PUSH);
        drop(tx);
        let response = wire.exchange_with(&poll(7, 0), 256, unexpected);
        let status: Value = serde_json::from_slice(&response[RESPONSE_HEADER..]).unwrap();
        assert_eq!(status["job"], "request-job");
        assert_eq!(status["state"], "error");
        let (tx, rx) = mpsc::channel();
        assert_eq!(wire.exchange_with(&push(8, 0, true, b"{}"), 72, |_| Ok(rx))[0], PUSH);
        assert_eq!(wire.exchange_with(&poll(7, 0), 72, unexpected), failure(7, UNKNOWN_TOKEN));
        tx.send(json!({"ok":true})).unwrap();
        assert_eq!(wire.exchange_with(&poll(8, 0), 72, unexpected)[5], 1);
    }
}
