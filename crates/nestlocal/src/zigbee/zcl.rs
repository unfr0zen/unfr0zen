//! The Zigbee Cluster Library as a server: frames, the data types nestlocal
//! uses, and the global commands (read, write, configure reporting,
//! discover) over whatever `Clusters` holds the attributes. Also the client
//! side of a read, for the time.

/// Registered Nest Labs code: the ZDO node descriptor's, and the one the
/// manufacturer-specific clusters and attributes take in their frames.
/// 0xABCD denotes Control4 and causes coordinators to apply its
/// proprietary-device quirks.
pub const MANUFACTURER_CODE: u16 = 0x10D6;
const MANUFACTURER_CLUSTERS: u16 = 0xFC00;
/// Nest's hold expiry on the standard Thermostat cluster, as UTCTime.
/// Kept separate from standard attributes in reads, discovery and reports.
pub const HOLD_EXPIRY: u16 = 0xF000;
/// The most an answer's ZCL frame may hold: one unfragmented APS message
/// under network security. The radio refuses a longer one.
pub const MAX_FRAME: usize = 82;

/// ZCL status codes.
pub mod status {
    pub const SUCCESS: u8 = 0x00;
    pub const MALFORMED_COMMAND: u8 = 0x80;
    pub const UNSUP_CLUSTER_COMMAND: u8 = 0x81;
    pub const UNSUP_GENERAL_COMMAND: u8 = 0x82;
    pub const UNSUP_MANUF_CLUSTER_COMMAND: u8 = 0x83;
    pub const UNSUP_MANUF_GENERAL_COMMAND: u8 = 0x84;
    pub const INVALID_FIELD: u8 = 0x85;
    pub const UNSUPPORTED_ATTRIBUTE: u8 = 0x86;
    pub const INVALID_VALUE: u8 = 0x87;
    pub const NOT_FOUND: u8 = 0x8B;
    pub const READ_ONLY: u8 = 0x88;
    pub const INSUFFICIENT_SPACE: u8 = 0x89;
    pub const INVALID_DATA_TYPE: u8 = 0x8D;
    pub const UNSUPPORTED_CLUSTER: u8 = 0xC3;
}

mod command {
    pub const READ: u8 = 0x00;
    pub const READ_RESPONSE: u8 = 0x01;
    pub const WRITE: u8 = 0x02;
    pub const WRITE_RESPONSE: u8 = 0x04;
    pub const WRITE_NO_RESPONSE: u8 = 0x05;
    pub const CONFIGURE_REPORTING: u8 = 0x06;
    pub const CONFIGURE_REPORTING_RESPONSE: u8 = 0x07;
    pub const REPORT: u8 = 0x0A;
    pub const DEFAULT_RESPONSE: u8 = 0x0B;
    pub const DISCOVER: u8 = 0x0C;
    pub const DISCOVER_RESPONSE: u8 = 0x0D;
}

// Frame control.
const CLUSTER_SPECIFIC: u8 = 0x01;
const MANUFACTURER_SPECIFIC: u8 = 0x04;
const TO_CLIENT: u8 = 0x08;
const NO_DEFAULT_RESPONSE: u8 = 0x10;

/// An attribute's value, as its ZCL data type.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Bool(bool),
    Bitmap8(u8),
    Bitmap16(u16),
    U8(u8),
    U16(u16),
    U32(u32),
    I8(i8),
    I16(i16),
    Enum8(u8),
    Enum16(u16),
    F32(f32),
    Str(String),
    Octets(Vec<u8>),
    /// UTCTime: seconds since 2000-01-01 UTC; 0xFFFFFFFF is none.
    Utc(u32),
}

impl Value {
    pub fn type_id(&self) -> u8 {
        match self {
            Value::Bool(_) => 0x10,
            Value::Bitmap8(_) => 0x18,
            Value::Bitmap16(_) => 0x19,
            Value::U8(_) => 0x20,
            Value::U16(_) => 0x21,
            Value::U32(_) => 0x23,
            Value::I8(_) => 0x28,
            Value::I16(_) => 0x29,
            Value::Enum8(_) => 0x30,
            Value::Enum16(_) => 0x31,
            Value::F32(_) => 0x39,
            Value::Octets(_) => 0x41,
            Value::Str(_) => 0x42,
            Value::Utc(_) => 0xE2,
        }
    }

    fn write(&self, out: &mut Vec<u8>) {
        match self {
            Value::Bool(v) => out.push(u8::from(*v)),
            Value::Bitmap8(v) | Value::U8(v) | Value::Enum8(v) => out.push(*v),
            Value::Bitmap16(v) | Value::U16(v) | Value::Enum16(v) => out.extend(v.to_le_bytes()),
            Value::F32(v) => out.extend(v.to_le_bytes()),
            Value::U32(v) | Value::Utc(v) => out.extend(v.to_le_bytes()),
            Value::I8(v) => out.push(*v as u8),
            Value::I16(v) => out.extend(v.to_le_bytes()),
            Value::Octets(bytes) => {
                let bytes = &bytes[..bytes.len().min(254)];
                out.push(bytes.len() as u8);
                out.extend_from_slice(bytes);
            }
            Value::Str(s) => {
                let bytes = &s.as_bytes()[..s.len().min(254)];
                out.push(bytes.len() as u8);
                out.extend_from_slice(bytes);
            }
        }
    }

    /// A value of type `type_id` off the front of `data`.
    fn read(type_id: u8, data: &mut &[u8]) -> Option<Value> {
        let take = |data: &mut &[u8], n: usize| -> Option<Vec<u8>> {
            let (head, rest) = data.split_at_checked(n)?;
            *data = rest;
            Some(head.to_vec())
        };
        Some(match type_id {
            0x10 => Value::Bool(take(data, 1)?[0] != 0),
            0x18 => Value::Bitmap8(take(data, 1)?[0]),
            0x19 => Value::Bitmap16(u16::from_le_bytes(take(data, 2)?.try_into().ok()?)),
            0x20 => Value::U8(take(data, 1)?[0]),
            0x21 => Value::U16(u16::from_le_bytes(take(data, 2)?.try_into().ok()?)),
            0x23 => Value::U32(u32::from_le_bytes(take(data, 4)?.try_into().ok()?)),
            0x28 => Value::I8(take(data, 1)?[0] as i8),
            0x29 => Value::I16(i16::from_le_bytes(take(data, 2)?.try_into().ok()?)),
            0x30 => Value::Enum8(take(data, 1)?[0]),
            0x31 => Value::Enum16(u16::from_le_bytes(take(data, 2)?.try_into().ok()?)),
            0x39 => Value::F32(f32::from_le_bytes(take(data, 4)?.try_into().ok()?)),
            0x41 => {
                let len = take(data, 1)?[0] as usize;
                if len == 255 {
                    return None;
                }
                Value::Octets(take(data, len)?)
            }
            0x42 => {
                let len = take(data, 1)?[0] as usize;
                Value::Str(String::from_utf8_lossy(&take(data, len)?).into_owned())
            }
            0xE2 => Value::Utc(u32::from_le_bytes(take(data, 4)?.try_into().ok()?)),
            _ => return None,
        })
    }
}

/// What a cluster-specific command answers.
#[derive(Debug, PartialEq)]
pub enum Answer {
    /// A status, as a default response.
    Status(u8),
    /// One of the cluster's own commands to the client, a frame for each
    /// payload: its ID and their payloads.
    Command(u8, Vec<Vec<u8>>),
}

impl From<u8> for Answer {
    fn from(status: u8) -> Self {
        Answer::Status(status)
    }
}

/// The attributes and commands of a node's server clusters, by endpoint.
pub trait Clusters {
    /// The endpoint's clusters, and in each its attribute IDs, ascending.
    fn attributes(&self, endpoint: u8, cluster: u16) -> Option<&'static [u16]>;
    /// An attribute's current value; None if it has none right now.
    fn read(&self, endpoint: u8, cluster: u16, attribute: u16) -> Option<Value>;
    /// Writes an attribute, which the caller has checked is one of the
    /// cluster's: a ZCL status.
    fn write(&self, endpoint: u8, cluster: u16, attribute: u16, value: Value) -> u8;
    /// A cluster-specific command.
    fn command(&self, endpoint: u8, cluster: u16, command: u8, payload: &[u8]) -> Answer;
}

/// The frames answering a ZCL frame for an endpoint's `cluster`: none, one,
/// or for some commands several. A manufacturer-specific frame is served,
/// with its code, for the manufacturer's own clusters and attributes.
pub fn serve_all(clusters: &impl Clusters, endpoint: u8, cluster: u16, frame: &[u8]) -> Vec<Vec<u8>> {
    let mut more = Vec::new();
    let first = serve_into(clusters, endpoint, cluster, frame, &mut more);
    first.into_iter().chain(more).collect()
}

/// The first frame answering `frame`, if one is due.
#[cfg(test)]
pub fn serve(clusters: &impl Clusters, endpoint: u8, cluster: u16, frame: &[u8]) -> Option<Vec<u8>> {
    serve_all(clusters, endpoint, cluster, frame).into_iter().next()
}

/// The first answer to `frame`, with any after it in `more`.
fn serve_into(
    clusters: &impl Clusters,
    endpoint: u8,
    cluster: u16,
    frame: &[u8],
    more: &mut Vec<Vec<u8>>,
) -> Option<Vec<u8>> {
    let (&control, rest) = frame.split_first()?;
    if control & TO_CLIENT != 0 {
        return None; // a response or report to us: nothing to answer
    }
    let (manufacturer, rest) = if control & MANUFACTURER_SPECIFIC != 0 {
        let (code, rest) = rest.split_at_checked(2)?;
        (Some(u16::from_le_bytes([code[0], code[1]])), rest)
    } else {
        (None, rest)
    };
    let (&sequence, rest) = rest.split_first()?;
    let (&cmd, payload) = rest.split_first()?;
    let quiet = control & NO_DEFAULT_RESPONSE != 0;
    let answer =
        |cmd, payload: &[u8]| Some(frame_out(TO_CLIENT | NO_DEFAULT_RESPONSE, manufacturer, sequence, cmd, payload));
    let default = |status: u8| {
        (!quiet || status != status::SUCCESS).then(|| answer(command::DEFAULT_RESPONSE, &[cmd, status])).flatten()
    };
    // What an answer's records have room for after its header.
    let room = MAX_FRAME - if manufacturer.is_some() { 5 } else { 3 };
    let specific = control & CLUSTER_SPECIFIC != 0;
    if manufacturer.is_some_and(|code| {
        code != MANUFACTURER_CODE || (cluster < MANUFACTURER_CLUSTERS && (cluster != 0x0201 || specific))
    }) {
        return default(if specific {
            status::UNSUP_MANUF_CLUSTER_COMMAND
        } else {
            status::UNSUP_MANUF_GENERAL_COMMAND
        });
    }
    let Some(ids) = clusters.attributes(endpoint, cluster) else {
        return default(status::UNSUPPORTED_CLUSTER);
    };
    let visible = |id: u16| cluster >= MANUFACTURER_CLUSTERS || attribute_manufacturer(cluster, id) == manufacturer;
    if specific {
        let out = |id, payload: &[u8]| {
            frame_out(CLUSTER_SPECIFIC | TO_CLIENT | NO_DEFAULT_RESPONSE, manufacturer, sequence, id, payload)
        };
        return match clusters.command(endpoint, cluster, cmd, payload) {
            Answer::Status(status) => default(status),
            Answer::Command(id, payloads) => {
                let mut frames = payloads.iter().map(|p| out(id, p));
                let first = frames.next();
                more.extend(frames);
                first
            }
        };
    }
    match cmd {
        command::READ => {
            let out = read_records(payload, room, |id| {
                (ids.contains(&id) && visible(id)).then(|| clusters.read(endpoint, cluster, id)).flatten()
            });
            answer(command::READ_RESPONSE, &out)
        }
        command::WRITE | command::WRITE_NO_RESPONSE => {
            let mut failed = Vec::new();
            let mut data = payload;
            while data.len() >= 3 {
                let id = u16::from_le_bytes([data[0], data[1]]);
                let type_id = data[2];
                data = &data[3..];
                let Some(value) = Value::read(type_id, &mut data) else {
                    failed.push(status::INVALID_DATA_TYPE);
                    failed.extend(id.to_le_bytes());
                    break; // the rest cannot be found without its length
                };
                let status = match clusters.read(endpoint, cluster, id) {
                    _ if !ids.contains(&id) || !visible(id) => status::UNSUPPORTED_ATTRIBUTE,
                    Some(current) if current.type_id() != type_id => status::INVALID_DATA_TYPE,
                    _ => clusters.write(endpoint, cluster, id, value),
                };
                if status != status::SUCCESS {
                    failed.push(status);
                    failed.extend(id.to_le_bytes());
                }
            }
            if cmd == command::WRITE_NO_RESPONSE {
                return None;
            }
            answer(command::WRITE_RESPONSE, if failed.is_empty() { &[status::SUCCESS] } else { &failed })
        }
        // Changes are reported to the coordinator whatever is configured.
        command::CONFIGURE_REPORTING => answer(command::CONFIGURE_REPORTING_RESPONSE, &[status::SUCCESS]),
        command::DISCOVER if payload.len() >= 3 => {
            let start = u16::from_le_bytes([payload[0], payload[1]]);
            let max = payload[2] as usize;
            let found: Vec<(u16, Value)> = ids
                .iter()
                .filter(|&&id| id >= start && visible(id))
                .filter_map(|&id| clusters.read(endpoint, cluster, id).map(|v| (id, v)))
                .collect();
            // A record is 3 bytes, after the complete flag.
            let max = max.min((room - 1) / 3);
            let mut out = vec![u8::from(found.len() <= max)];
            for (id, value) in found.iter().take(max) {
                out.extend(id.to_le_bytes());
                out.push(value.type_id());
            }
            answer(command::DISCOVER_RESPONSE, &out)
        }
        command::DISCOVER => default(status::MALFORMED_COMMAND),
        command::DEFAULT_RESPONSE | command::REPORT => None,
        _ => default(status::UNSUP_GENERAL_COMMAND),
    }
}

/// A Read Attributes Response's records for the attributes `payload` asks
/// for, as many as fit in `room`: the client reads the rest again.
fn read_records(payload: &[u8], room: usize, read: impl Fn(u16) -> Option<Value>) -> Vec<u8> {
    let mut out = Vec::new();
    for id in payload.as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)) {
        let mut record = id.to_le_bytes().to_vec();
        match read(id) {
            Some(value) => {
                record.extend([status::SUCCESS, value.type_id()]);
                value.write(&mut record);
            }
            None => record.push(status::UNSUPPORTED_ATTRIBUTE),
        }
        if out.len() + record.len() > room {
            break;
        }
        out.extend(record);
    }
    out
}

/// The answer to a standard Read Attributes request a server sends to one of
/// our client clusters, with `read` giving that cluster's attributes. None
/// for any other frame.
pub fn client_read(frame: &[u8], read: impl Fn(u16) -> Option<Value>) -> Option<Vec<u8>> {
    let [control, sequence, cmd, payload @ ..] = frame else {
        return None;
    };
    if control & (CLUSTER_SPECIFIC | TO_CLIENT | MANUFACTURER_SPECIFIC) != TO_CLIENT || *cmd != command::READ {
        return None;
    }
    let out = read_records(payload, MAX_FRAME - 3, read);
    Some(frame_out(NO_DEFAULT_RESPONSE, None, *sequence, command::READ_RESPONSE, &out))
}

/// Whether `frame`, an answer from `serve`, is a default response.
pub fn is_default_response(frame: &[u8]) -> bool {
    let cmd = if frame.first().is_some_and(|c| c & MANUFACTURER_SPECIFIC != 0) { 4 } else { 2 };
    frame.get(cmd) == Some(&command::DEFAULT_RESPONSE)
}

/// A Read Attributes request, client to server.
pub fn read_request(sequence: u8, attributes: &[u16]) -> Vec<u8> {
    let payload: Vec<u8> = attributes.iter().flat_map(|a| a.to_le_bytes()).collect();
    frame_out(NO_DEFAULT_RESPONSE, None, sequence, command::READ, &payload)
}

/// A Read Attributes Response to a request of ours: its sequence, and the
/// attributes it has values for (up to one of a type nestlocal has not).
pub fn read_response(frame: &[u8]) -> Option<(u8, Vec<(u16, Value)>)> {
    let [control, sequence, cmd, data @ ..] = frame else {
        return None;
    };
    if control & (TO_CLIENT | MANUFACTURER_SPECIFIC) != TO_CLIENT || *cmd != command::READ_RESPONSE {
        return None;
    }
    let mut values = Vec::new();
    let mut data = data;
    while let [lo, hi, status, rest @ ..] = data {
        let id = u16::from_le_bytes([*lo, *hi]);
        data = rest;
        if *status != status::SUCCESS {
            continue;
        }
        let Some((&type_id, rest)) = data.split_first() else {
            break;
        };
        data = rest;
        match Value::read(type_id, &mut data) {
            Some(value) => values.push((id, value)),
            None => break,
        }
    }
    Some((*sequence, values))
}

/// A cluster command, client to server, standard and asking no default
/// response.
pub fn client_command(sequence: u8, cmd: u8, payload: &[u8]) -> Vec<u8> {
    frame_out(CLUSTER_SPECIFIC | NO_DEFAULT_RESPONSE, None, sequence, cmd, payload)
}

/// A cluster command, server to client, standard and asking no default
/// response: one the server sends unasked.
pub fn server_command_out(sequence: u8, cmd: u8, payload: &[u8]) -> Vec<u8> {
    frame_out(CLUSTER_SPECIFIC | TO_CLIENT | NO_DEFAULT_RESPONSE, None, sequence, cmd, payload)
}

/// A standard cluster command from a server to us: its command and payload.
pub fn server_command(frame: &[u8]) -> Option<(u8, &[u8])> {
    let [control, _sequence, cmd, payload @ ..] = frame else {
        return None;
    };
    (control & (CLUSTER_SPECIFIC | TO_CLIENT | MANUFACTURER_SPECIFIC) == CLUSTER_SPECIFIC | TO_CLIENT)
        .then_some((*cmd, payload))
}

/// Whether a frame carries a manufacturer-specific header.
pub fn is_manufacturer_specific(frame: &[u8]) -> bool {
    frame.first().is_some_and(|control| control & MANUFACTURER_SPECIFIC != 0)
}

/// The manufacturer code a cluster's frames carry: the manufacturer's own
/// clusters' do.
pub fn manufacturer_of(cluster: u16) -> Option<u16> {
    (cluster >= MANUFACTURER_CLUSTERS).then_some(MANUFACTURER_CODE)
}

fn attribute_manufacturer(cluster: u16, attribute: u16) -> Option<u16> {
    manufacturer_of(cluster).or_else(|| (cluster == 0x0201 && attribute == HOLD_EXPIRY).then_some(MANUFACTURER_CODE))
}

/// An attribute report of `cluster`, server to client. Standard and
/// manufacturer-specific attributes go in separate reports.
pub fn report(sequence: u8, cluster: u16, attributes: &[(u16, Value)]) -> Vec<u8> {
    let mut payload = Vec::new();
    for (id, value) in attributes {
        payload.extend(id.to_le_bytes());
        payload.push(value.type_id());
        value.write(&mut payload);
    }
    let manufacturer = attributes.first().and_then(|(id, _)| attribute_manufacturer(cluster, *id));
    frame_out(TO_CLIENT | NO_DEFAULT_RESPONSE, manufacturer, sequence, command::REPORT, &payload)
}

fn frame_out(control: u8, manufacturer: Option<u16>, sequence: u8, cmd: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 5);
    match manufacturer {
        Some(code) => {
            frame.push(control | MANUFACTURER_SPECIFIC);
            frame.extend(code.to_le_bytes());
        }
        None => frame.push(control),
    }
    frame.extend([sequence, cmd]);
    frame.extend_from_slice(payload);
    frame
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Two clusters, 0x0201 and the manufacturer-specific 0xFC00, each with
    /// a writable int16 and a read-only enum.
    struct Fake(RefCell<i16>);

    impl Clusters for Fake {
        fn attributes(&self, _endpoint: u8, cluster: u16) -> Option<&'static [u16]> {
            match cluster {
                0x0201 => Some(&[0x0000, 0x0012, HOLD_EXPIRY]),
                0xFC00 => Some(&[0x0000, 0x0012]),
                _ => None,
            }
        }
        fn read(&self, _endpoint: u8, _cluster: u16, attribute: u16) -> Option<Value> {
            match attribute {
                0x0000 => Some(Value::Enum8(4)),
                0x0012 => Some(Value::I16(*self.0.borrow())),
                HOLD_EXPIRY => Some(Value::Utc(3600)),
                _ => None,
            }
        }
        fn write(&self, _endpoint: u8, _cluster: u16, attribute: u16, value: Value) -> u8 {
            match (attribute, value) {
                (0x0012, Value::I16(v)) => {
                    *self.0.borrow_mut() = v;
                    status::SUCCESS
                }
                _ => status::READ_ONLY,
            }
        }
        fn command(&self, _endpoint: u8, _cluster: u16, command: u8, payload: &[u8]) -> Answer {
            match command {
                0x00 => status::SUCCESS.into(),
                0x02 => Answer::Command(0x00, vec![payload.to_vec()]),
                _ => status::UNSUP_CLUSTER_COMMAND.into(),
            }
        }
    }

    #[test]
    fn reads() {
        let f = Fake(RefCell::new(2150));
        // Read 0x0012 and 0x0099 (not there).
        let out = serve(&f, 1, 0x0201, &[0x00, 7, 0x00, 0x12, 0x00, 0x99, 0x00]).unwrap();
        assert_eq!(out, [0x18, 7, 0x01, 0x12, 0x00, 0x00, 0x29, 0x66, 0x08, 0x99, 0x00, 0x86]);
        // Another cluster.
        let out = serve(&f, 1, 0x0006, &[0x00, 8, 0x00, 0x00, 0x00]).unwrap();
        assert_eq!(out, [0x18, 8, 0x0B, 0x00, 0xC3]);
    }

    #[test]
    fn writes() {
        let f = Fake(RefCell::new(2150));
        let out = serve(&f, 1, 0x0201, &[0x00, 9, 0x02, 0x12, 0x00, 0x29, 0x34, 0x08]).unwrap();
        assert_eq!(out, [0x18, 9, 0x04, 0x00]);
        assert_eq!(*f.0.borrow(), 2100);
        // Read-only, and the wrong type.
        let out =
            serve(&f, 1, 0x0201, &[0x00, 10, 0x02, 0x00, 0x00, 0x30, 0x01, 0x12, 0x00, 0x21, 0x00, 0x00]).unwrap();
        assert_eq!(out, [0x18, 10, 0x04, 0x88, 0x00, 0x00, 0x8D, 0x12, 0x00]);
        // No response asked.
        assert!(serve(&f, 1, 0x0201, &[0x00, 11, 0x05, 0x12, 0x00, 0x29, 0x00, 0x08]).is_none());
        assert_eq!(*f.0.borrow(), 2048);
    }

    #[test]
    fn commands_and_the_rest() {
        let f = Fake(RefCell::new(0));
        // A cluster command: a default response, unless it is not wanted and all went well.
        assert_eq!(serve(&f, 1, 0x0201, &[0x01, 3, 0x00, 0x00, 0x05]).unwrap(), [0x18, 3, 0x0B, 0x00, 0x00]);
        assert!(serve(&f, 1, 0x0201, &[0x11, 4, 0x00]).is_none());
        assert_eq!(serve(&f, 1, 0x0201, &[0x11, 5, 0x07]).unwrap(), [0x18, 5, 0x0B, 0x07, 0x81]);
        // One answered by a command of the cluster's, with the request's sequence.
        assert_eq!(serve(&f, 1, 0x0201, &[0x01, 9, 0x02, 0x7F, 0x01]).unwrap(), [0x19, 9, 0x00, 0x7F, 0x01]);
        // Configure reporting, discover.
        assert_eq!(serve(&f, 1, 0x0201, &[0x00, 6, 0x06, 0x00, 0x12, 0x00, 0x29]).unwrap(), [0x18, 6, 0x07, 0x00]);
        assert_eq!(
            serve(&f, 1, 0x0201, &[0x00, 7, 0x0C, 0x00, 0x00, 0x01]).unwrap(),
            [0x18, 7, 0x0D, 0x00, 0x00, 0x00, 0x30]
        );
        // Another manufacturer's, responses to us.
        assert_eq!(
            serve(&f, 1, 0x0201, &[0x04, 0x34, 0x12, 8, 0x00]).unwrap(),
            [0x1C, 0x34, 0x12, 8, 0x0B, 0x00, 0x84]
        );
        assert!(serve(&f, 1, 0x0201, &[0x18, 9, 0x0B, 0x00, 0x00]).is_none());
    }

    #[test]
    fn manufacturer_specific_frames_expose_only_the_manufacturers_attributes() {
        let f = Fake(RefCell::new(2150));
        // A read and a write of 0xFC00 with Nest Labs' code, answered with it.
        let out = serve(&f, 1, 0xFC00, &[0x04, 0xD6, 0x10, 7, 0x00, 0x12, 0x00]).unwrap();
        assert_eq!(out, [0x1C, 0xD6, 0x10, 7, 0x01, 0x12, 0x00, 0x00, 0x29, 0x66, 0x08]);
        let out = serve(&f, 1, 0xFC00, &[0x04, 0xD6, 0x10, 8, 0x02, 0x12, 0x00, 0x29, 0x34, 0x08]).unwrap();
        assert_eq!(out, [0x1C, 0xD6, 0x10, 8, 0x04, 0x00]);
        assert_eq!(*f.0.borrow(), 2100);
        assert!(is_default_response(&serve(&f, 1, 0xFC00, &[0x05, 0xD6, 0x10, 9, 0x07]).unwrap()));
        // The same read of a standard cluster, and with another code.
        assert_eq!(
            serve(&f, 1, 0x0201, &[0x04, 0xD6, 0x10, 7, 0x00, 0x12, 0x00]).unwrap(),
            [0x1C, 0xD6, 0x10, 7, 0x01, 0x12, 0x00, 0x86]
        );
        assert_eq!(
            serve(&f, 1, 0xFC00, &[0x04, 0x34, 0x12, 7, 0x00, 0x12, 0x00]).unwrap(),
            [0x1C, 0x34, 0x12, 7, 0x0B, 0x00, 0x84]
        );
        // A code cut short.
        assert!(serve(&f, 1, 0xFC00, &[0x04, 0xD6]).is_none());
    }

    #[test]
    fn hold_expiry_uses_manufacturer_reads_discovery_and_reports() {
        let f = Fake(RefCell::new(2150));
        assert_eq!(serve(&f, 1, 0x0201, &[0x00, 1, 0, 0, 0xF0]).unwrap(), [0x18, 1, 1, 0, 0xF0, 0x86]);
        assert_eq!(
            serve(&f, 1, 0x0201, &[0x04, 0xD6, 0x10, 1, 0, 0, 0xF0]).unwrap(),
            [0x1C, 0xD6, 0x10, 1, 1, 0, 0xF0, 0, 0xE2, 0x10, 0x0E, 0, 0]
        );
        assert_eq!(
            serve(&f, 1, 0x0201, &[0x04, 0xD6, 0x10, 1, 0x0C, 0, 0, 10]).unwrap(),
            [0x1C, 0xD6, 0x10, 1, 0x0D, 1, 0, 0xF0, 0xE2]
        );
        assert_eq!(
            report(1, 0x0201, &[(HOLD_EXPIRY, Value::Utc(3600))]),
            [0x1C, 0xD6, 0x10, 1, 0x0A, 0, 0xF0, 0xE2, 0x10, 0x0E, 0, 0]
        );
        assert_eq!(
            serve(&f, 1, 0x0201, &[0x04, 0xD6, 0x10, 1, 2, 0, 0xF0, 0xE2, 0, 0, 0, 0]).unwrap(),
            [0x1C, 0xD6, 0x10, 1, 4, 0x88, 0, 0xF0]
        );
    }

    #[test]
    fn reads_from_the_client_side() {
        assert_eq!(read_request(5, &[0x0000, 0x0002]), [0x10, 5, 0x00, 0x00, 0x00, 0x02, 0x00]);
        // Time, and TimeZone unsupported.
        let response = [0x18, 5, 0x01, 0x00, 0x00, 0x00, 0xE2, 0x80, 0x33, 0x74, 0x31, 0x02, 0x00, 0x86];
        assert_eq!(read_response(&response), Some((5, vec![(0x0000, Value::Utc(0x31743380))])));
        // Not a read response: a report, a request, a manufacturer-specific one.
        for frame in [
            &[0x18, 5, 0x0A, 0x00, 0x00, 0xE2, 0, 0, 0, 0][..],
            &[0x00, 5, 0x01, 0x00, 0x00, 0x00, 0x20, 1],
            &[0x1C, 0xD6, 0x10, 5, 0x01, 0x00, 0x00, 0x00, 0x20, 1],
            &[0x18, 5],
        ] {
            assert_eq!(read_response(frame), None, "{frame:02x?}");
        }
        // A value of an unknown type ends the list; what came before stays.
        let response = [
            0x18, 6, 0x01, 0x01, 0x00, 0x00, 0x20, 7, 0x00, 0x00, 0x00, 0x24, 1, 2, 3, 4, 5, 0x02, 0x00, 0x00, 0x20, 9,
        ];
        assert_eq!(read_response(&response), Some((6, vec![(0x0001, Value::U8(7))])));
        assert_eq!(read_response(&[0x18, 7, 0x01]), Some((7, vec![])));
    }

    #[test]
    fn reads_of_a_client_cluster_are_answered_to_the_server() {
        let read = |id| (id == 0x0002).then_some(Value::U32(0x0006_0200));
        // Read 0x0002 and the unknown 0x0003: the response goes client to server.
        assert_eq!(
            client_read(&[0x18, 9, 0x00, 0x02, 0x00, 0x03, 0x00], read),
            Some(vec![0x10, 9, 0x01, 0x02, 0x00, 0x00, 0x23, 0x00, 0x02, 0x06, 0x00, 0x03, 0x00, 0x86])
        );
        // Not a read to a client cluster: one to a server, a response, a
        // cluster command, a manufacturer's, one cut short.
        for frame in [
            &[0x00, 9, 0x00, 0x02, 0x00][..],
            &[0x18, 9, 0x01, 0x02, 0x00, 0x00, 0x20, 1],
            &[0x19, 9, 0x00, 0x02, 0x00],
            &[0x1C, 0xD6, 0x10, 9, 0x00, 0x02, 0x00],
            &[0x18, 9],
        ] {
            assert_eq!(client_read(frame, read), None, "{frame:02x?}");
        }
    }

    #[test]
    fn cluster_commands_from_the_client_side() {
        assert_eq!(client_command(4, 0x01, &[0xAA]), [0x11, 4, 0x01, 0xAA]);
        assert_eq!(server_command(&[0x19, 4, 0x02, 0x98]), Some((0x02, &[0x98][..])));
        // Not a cluster command to the client: a global one, one to a server, a manufacturer's.
        for frame in [&[0x18, 4, 0x0B, 0x01, 0x00][..], &[0x01, 4, 0x02], &[0x1D, 0xD6, 0x10, 4, 0x02], &[0x19, 4]] {
            assert_eq!(server_command(frame), None, "{frame:02x?}");
        }
    }

    #[test]
    fn values_both_ways() {
        let values = [
            Value::Bool(true),
            Value::Bitmap8(0xA5),
            Value::Bitmap16(0xBEEF),
            Value::U8(0xFE),
            Value::U16(0xFFFE),
            Value::I8(-128),
            Value::I16(-32768),
            Value::Enum8(4),
            Value::Enum16(98),
            Value::F32(-0.5),
            Value::Str(String::new()),
            Value::Str("Nest".into()),
            Value::Utc(0xFFFF_FFFE),
        ];
        for value in values {
            let mut out = Vec::new();
            value.write(&mut out);
            out.push(0x99); // what follows stays for the next read
            let mut data = &out[..];
            assert_eq!(Value::read(value.type_id(), &mut data), Some(value.clone()), "{value:?}");
            assert_eq!(data, [0x99], "{value:?}");
        }
        // Any nonzero byte is true.
        assert_eq!(Value::read(0x10, &mut &[0x02][..]), Some(Value::Bool(true)));
    }

    #[test]
    fn values_cut_short_or_of_unknown_types_are_not_read() {
        for (type_id, data) in [
            (0x10, &[][..]),
            (0x21, &[0x01]),
            (0x29, &[0x01]),
            (0x31, &[0x01]),
            (0x39, &[0x00, 0x00, 0x80]),
            (0x42, &[]),
            (0x42, &[5, b'N', b'e', b's', b't']),
            (0xE2, &[0x00, 0x00, 0x00]),
            (0x23, &[0x00, 0x00, 0x00]),
            (0x24, &[0x00, 0x00, 0x00, 0x00, 0x00]),
        ] {
            assert_eq!(Value::read(type_id, &mut &data[..]), None, "type {type_id:#04x}, {data:02x?}");
        }
    }

    #[test]
    fn strings_longer_than_254_bytes_are_cut_at_254() {
        let mut out = Vec::new();
        Value::Str("x".repeat(300)).write(&mut out);
        assert_eq!((out[0], out.len()), (254, 255));
    }

    #[test]
    fn frames_too_short_to_hold_a_command_get_no_answer() {
        let f = Fake(RefCell::new(0));
        for frame in [&[][..], &[0x00], &[0x00, 1], &[0x04, 0x34, 0x12, 1], &[0x04, 0x34]] {
            assert!(serve(&f, 1, 0x0201, frame).is_none(), "{frame:02x?}");
        }
    }

    #[test]
    fn reads_ignore_a_trailing_odd_byte() {
        let f = Fake(RefCell::new(0));
        let out = serve(&f, 1, 0x0201, &[0x00, 7, 0x00, 0x00, 0x00, 0x12]).unwrap();
        assert_eq!(out, [0x18, 7, 0x01, 0x00, 0x00, 0x00, 0x30, 0x04]);
        // Nothing asked: an empty response.
        assert_eq!(serve(&f, 1, 0x0201, &[0x00, 8, 0x00]).unwrap(), [0x18, 8, 0x01]);
    }

    #[test]
    fn writes_of_unknown_or_cut_short_types_stop_there() {
        let f = Fake(RefCell::new(0));
        // An unknown type before a good record: the good one cannot be found.
        let out = serve(&f, 1, 0x0201, &[0x00, 1, 0x02, 0x00, 0x00, 0xE0, 0x01, 0x12, 0x00, 0x29, 0x34, 0x08]).unwrap();
        assert_eq!(out, [0x18, 1, 0x04, 0x8D, 0x00, 0x00]);
        assert_eq!(*f.0.borrow(), 0);
        // A good record, then an int16 with one byte.
        let out = serve(&f, 1, 0x0201, &[0x00, 2, 0x02, 0x12, 0x00, 0x29, 0x34, 0x08, 0x12, 0x00, 0x29, 0x01]).unwrap();
        assert_eq!(out, [0x18, 2, 0x04, 0x8D, 0x12, 0x00]);
        assert_eq!(*f.0.borrow(), 2100);
        // An attribute the cluster does not have, and a record header cut short, which is ignored.
        let out = serve(&f, 1, 0x0201, &[0x00, 3, 0x02, 0x99, 0x00, 0x29, 0x00, 0x00, 0x12, 0x00]).unwrap();
        assert_eq!(out, [0x18, 3, 0x04, 0x86, 0x99, 0x00]);
    }

    #[test]
    fn discovery_says_whether_it_listed_everything() {
        let f = Fake(RefCell::new(0));
        // From 0x0000, one at most: there is more.
        assert_eq!(
            serve(&f, 1, 0x0201, &[0x00, 1, 0x0C, 0x00, 0x00, 1]).unwrap(),
            [0x18, 1, 0x0D, 0x00, 0x00, 0x00, 0x30]
        );
        // From 0x0001, both fit: the rest of the list, complete.
        assert_eq!(
            serve(&f, 1, 0x0201, &[0x00, 2, 0x0C, 0x01, 0x00, 5]).unwrap(),
            [0x18, 2, 0x0D, 0x01, 0x12, 0x00, 0x29]
        );
        // Past the last attribute: complete and empty.
        assert_eq!(serve(&f, 1, 0x0201, &[0x00, 3, 0x0C, 0x13, 0x00, 5]).unwrap(), [0x18, 3, 0x0D, 0x01]);
    }

    /// One cluster, 0x0201, with 40 int16 attributes.
    struct Many;

    impl Clusters for Many {
        fn attributes(&self, _endpoint: u8, _cluster: u16) -> Option<&'static [u16]> {
            const IDS: [u16; 40] = {
                let mut ids = [0; 40];
                let mut i = 0;
                while i < 40 {
                    ids[i] = i as u16;
                    i += 1;
                }
                ids
            };
            Some(&IDS)
        }
        fn read(&self, _endpoint: u8, _cluster: u16, attribute: u16) -> Option<Value> {
            Some(Value::I16(attribute as i16))
        }
        fn write(&self, _endpoint: u8, _cluster: u16, _attribute: u16, _value: Value) -> u8 {
            status::READ_ONLY
        }
        fn command(&self, _endpoint: u8, _cluster: u16, _command: u8, _payload: &[u8]) -> Answer {
            status::UNSUP_CLUSTER_COMMAND.into()
        }
    }

    #[test]
    fn answers_fit_a_frame_with_whole_records() {
        // Read all 40: 6-byte records, 13 of them after the 3-byte header.
        let mut read = vec![0x00, 1, 0x00];
        read.extend((0..40u16).flat_map(u16::to_le_bytes));
        let out = serve(&Many, 1, 0x0201, &read).unwrap();
        assert_eq!(out.len(), 3 + 13 * 6);
        assert_eq!(&out[out.len() - 6..], [12, 0x00, 0x00, 0x29, 12, 0x00], "the 13th, whole");
        // Discover all of them, asking for up to 255: 26 of 3 bytes, not complete.
        let out = serve(&Many, 1, 0x0201, &[0x00, 2, 0x0C, 0x00, 0x00, 255]).unwrap();
        assert_eq!(out.len(), 3 + 1 + 26 * 3);
        assert_eq!(out[3], 0x00, "more to discover");
        // A manufacturer-specific frame has two bytes less room.
        let out = serve(&Many, 1, 0xFC00, &[0x04, 0xD6, 0x10, 3, 0x0C, 0x00, 0x00, 255]).unwrap();
        assert!(out.len() <= MAX_FRAME, "{}", out.len());
    }

    #[test]
    fn a_discovery_cut_short_is_malformed() {
        let f = Fake(RefCell::new(0));
        for (sequence, frame) in [(1, &[0x00, 1, 0x0C][..]), (2, &[0x00, 2, 0x0C, 0x00, 0x00])] {
            assert_eq!(serve(&f, 1, 0x0201, frame).unwrap(), [0x18, sequence, 0x0B, 0x0C, 0x80], "{frame:02x?}");
        }
    }

    #[test]
    fn unknown_global_commands_are_refused_even_when_no_response_is_asked() {
        let f = Fake(RefCell::new(0));
        assert_eq!(serve(&f, 1, 0x0201, &[0x10, 4, 0x40]).unwrap(), [0x18, 4, 0x0B, 0x40, 0x82]);
        // A manufacturer-specific cluster command on a standard cluster.
        assert_eq!(
            serve(&f, 1, 0x0201, &[0x05, 0x34, 0x12, 5, 0x00]).unwrap(),
            [0x1C, 0x34, 0x12, 5, 0x0B, 0x00, 0x83]
        );
        // Reports and default responses sent to the server get none.
        assert!(serve(&f, 1, 0x0201, &[0x00, 6, 0x0A, 0x00, 0x00, 0x30, 0x04]).is_none());
        assert!(serve(&f, 1, 0x0201, &[0x00, 7, 0x0B, 0x00, 0x00]).is_none());
    }

    #[test]
    fn reports() {
        // The manufacturer's own clusters' carry its code.
        assert_eq!(
            report(4, 0xFC01, &[(0x0000, Value::Str(String::new()))]),
            [0x1C, 0xD6, 0x10, 4, 0x0A, 0x00, 0x00, 0x42, 0]
        );
        assert_eq!(
            report(1, 0x0201, &[(0x0000, Value::I16(1800)), (0x001C, Value::Enum8(4))]),
            [0x18, 1, 0x0A, 0x00, 0x00, 0x29, 0x08, 0x07, 0x1C, 0x00, 0x30, 0x04]
        );
        assert_eq!(
            report(2, 0x0201, &[(0x0005, Value::Str("Nest".into()))]),
            [0x18, 2, 0x0A, 0x05, 0x00, 0x42, 4, b'N', b'e', b's', b't']
        );
        assert_eq!(
            report(3, 0x0201, &[(0x0055, Value::F32(30.0)), (0x0000, Value::Bool(true))]),
            [0x18, 3, 0x0A, 0x55, 0x00, 0x39, 0x00, 0x00, 0xF0, 0x41, 0x00, 0x00, 0x10, 0x01]
        );
    }
}
