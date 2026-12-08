//! The gen 1's and gen 2's loopback-only RCS input, restricted to the
//! temperature command. Every edited site, call target and object field is
//! found in the stock executable, from its strings, imports and code; a build
//! where any of them is missing or ambiguous is refused before any edit.
use super::arm::{Arm, Value};
use super::discovery::{imported, legal_layer_factory, referencing_instructions};
use super::elf::{align, bytes, half, word, Elf};
use crate::{device, Result};
use std::collections::{BTreeMap, BTreeSet};

const COMMAND: &[u8] = b"kryptonitedata\0";
const RETRY_REPLY: &[u8] = b"Retry\0";

/// Where one build's patch edits, what it calls and the fields it uses.
#[derive(Debug, Clone, PartialEq)]
struct Sites {
    /// The client initialization's `movw` of "simulatercsdevices", with
    /// r4 the client, and its nlConfig::GetValue call.
    hook: u32,
    hook_word: u32,
    mock_sensors: u32,
    /// The client's globals, testaccess object and testaccess thread, the
    /// last two stopped, joined and deleted by the client's teardown.
    client_globals: u32,
    client_testaccess: u32,
    client_thread: u32,
    /// testaccess's state (its globals first) and its reply string.
    state: u32,
    reply: u32,
    thread_entry: u32,
    /// The server's store of its run flag, the register holding the flag,
    /// and its socket and read calls.
    run_flag: u32,
    run_register: u32,
    open_call: u32,
    read_call: u32,
    command_table: u32,
    command_count: u32,
    command_count_word: u32,
    /// The dormant RCS sample command: its native post, the reply it then
    /// appends and the instruction addressing the reply string.
    handler: u32,
    post_reading: u32,
    post_reply: u32,
    reply_add: u32,
    reply_back: u32,
    done_reply: u32,
    /// The Active Sensor menu's screen lookup, and the configuration it calls.
    sensor_menu: u32,
    configure: u32,
    configure_word: u32,
    /// The Settings carousel's branch for the RCS entry.
    settings_entry: u32,
    settings_entry_word: u32,
    /// The thermostat's RCS temperature call, the branch after it, the
    /// backplate fallback and the return of the temperature.
    temperature_call: u32,
    temperature_result: u32,
    fallback: u32,
    temperature_done: u32,
    remote_temperature: u32,
    latest_temperature: u32,
    sensor_field: u32,
    operator_new: u32,
    create_thread: u32,
    open_socket: u32,
    native_handle: u32,
    set_socket_option: u32,
    /// The RCS screen object's natives and layouts, by the names it links to.
    screen: BTreeMap<String, u32>,
}

impl Sites {
    /// The stock words the patch replaces.
    fn edited(&self) -> [u32; 15] {
        [
            self.hook,
            self.mock_sensors,
            self.command_count,
            self.run_flag,
            self.read_call,
            self.open_call,
            self.command_table,
            self.command_table + 4,
            self.sensor_menu,
            self.settings_entry,
            self.configure,
            self.post_reading,
            self.post_reply,
            self.temperature_call,
            self.temperature_result,
        ]
    }
}

fn missing<T>(what: impl std::fmt::Display) -> Result<T> {
    device(format!("{what} not found"))
}

fn one<T: Ord>(values: impl IntoIterator<Item = T>, what: &str) -> Result<T> {
    let mut values: BTreeSet<T> = values.into_iter().collect();
    match values.len() {
        1 => Ok(values.pop_first().unwrap()),
        0 => missing(what),
        n => device(format!("{n} candidates for {what}")),
    }
}

fn destination(at: u32, w: u32) -> u32 {
    at.wrapping_add(8).wrapping_add((((w & 0xff_ffff) << 8) as i32 >> 6) as u32)
}
/// `bl` (always).
fn bl(at: u32, w: u32) -> Option<u32> {
    (w >> 24 == 0xeb).then_some(destination(at, w))
}
/// `b` (always).
fn jump(at: u32, w: u32) -> Option<u32> {
    (w >> 24 == 0xea).then_some(destination(at, w))
}
/// A conditional `b`: its condition and destination.
fn branch_if(at: u32, w: u32) -> Option<(u32, u32)> {
    (w & 0x0f00_0000 == 0x0a00_0000 && w >> 28 < 0xe).then_some((w >> 28, destination(at, w)))
}
fn wide(w: u32) -> u32 {
    ((w >> 4) & 0xf000) | (w & 0xfff)
}
/// `movw rd,#imm`: (rd, imm).
fn movw(w: u32) -> Option<(u32, u32)> {
    (w & 0xfff0_0000 == 0xe300_0000).then_some(((w >> 12) & 15, wide(w)))
}
/// `movt rd,#imm`: (rd, imm).
fn movt(w: u32) -> Option<(u32, u32)> {
    (w & 0xfff0_0000 == 0xe340_0000).then_some(((w >> 12) & 15, wide(w)))
}
/// `ldr rd,[rn,#imm]`: (rd, rn, imm).
fn load(w: u32) -> Option<(u32, u32, u32)> {
    (w & 0xfff0_0000 == 0xe590_0000).then_some(((w >> 12) & 15, (w >> 16) & 15, w & 0xfff))
}
/// `str rd,[rn,#imm]`: (rd, rn, imm).
fn store(w: u32) -> Option<(u32, u32, u32)> {
    (w & 0xfff0_0000 == 0xe580_0000).then_some(((w >> 12) & 15, (w >> 16) & 15, w & 0xfff))
}
fn rotated(w: u32) -> u32 {
    (w & 255).rotate_right(((w >> 8) & 15) * 2)
}
/// `cmp rn,#imm`: (rn, imm).
fn compare(w: u32) -> Option<(u32, u32)> {
    (w & 0xfff0_f000 == 0xe350_0000).then_some(((w >> 16) & 15, rotated(w)))
}
/// `add rd,rn,#imm`: (rd, rn, imm).
fn add(w: u32) -> Option<(u32, u32, u32)> {
    (w & 0xfff0_0000 == 0xe280_0000).then_some(((w >> 12) & 15, (w >> 16) & 15, rotated(w)))
}
/// `mov rd,rm`: (rd, rm).
fn copy(w: u32) -> Option<(u32, u32)> {
    (w & 0xffff_0ff0 == 0xe1a0_0000).then_some(((w >> 12) & 15, w & 15))
}
/// `mov rd,#imm`: (rd, imm).
fn set(w: u32) -> Option<(u32, u32)> {
    (w & 0xffff_0000 == 0xe3a0_0000).then_some(((w >> 12) & 15, rotated(w)))
}

/// The one NUL-delimited string starting with `text` (equal to it when
/// `whole`) in the read-only data.
fn string(elf: &Elf, text: &[u8], whole: bool) -> Result<u32> {
    let mut found = Vec::new();
    for s in elf.sections.iter().filter(|s| s.kind == 1 && s.flags & 7 == 2) {
        let data = elf.contents(s);
        let mut at = 0;
        while let Some(i) = data[at..].windows(text.len()).position(|w| w == text) {
            let start = at + i;
            if (start == 0 || data[start - 1] == 0) && (!whole || data.get(start + text.len()) == Some(&0)) {
                found.push(s.address + start as u32);
            }
            at = start + 1;
        }
    }
    one(found, &format!("the string {:?}", String::from_utf8_lossy(text)))
}

/// The functions that load `address`, with the instruction completing it.
fn users(elf: &Elf, arm: &Arm, address: u32) -> Vec<(u32, u32)> {
    referencing_instructions(elf, address).into_iter().filter_map(|at| Some((at, arm.enclosing(at)?))).collect()
}

fn function_using(elf: &Elf, arm: &Arm, text: &[u8], whole: bool, what: &str) -> Result<u32> {
    one(users(elf, arm, string(elf, text, whole)?).into_iter().map(|(_, f)| f), what)
}

/// Each `bl callee` in the executable.
fn callers(elf: &Elf, callee: u32) -> Vec<u32> {
    let mut found = Vec::new();
    for s in elf.sections.iter().filter(|s| s.kind == 1 && s.flags & 4 != 0) {
        for (i, w) in elf.contents(s).as_chunks::<4>().0.iter().enumerate() {
            let at = s.address + 4 * i as u32;
            if bl(at, u32::from_le_bytes(*w)) == Some(callee) {
                found.push(at);
            }
        }
    }
    found
}

/// A function's instructions, as (address, word).
fn code(arm: &Arm, function: u32) -> Result<Vec<(u32, u32)>> {
    Ok(arm.code(function, None)?.iter().map(|i| (i.address, i.word)).collect())
}

/// The value of each movw/movt pair of a register.
fn pairs(code: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut low = BTreeMap::new();
    let mut found = Vec::new();
    for &(_, w) in code {
        if let Some((r, v)) = movw(w) {
            low.insert(r, v);
        } else if let Some((r, v)) = movt(w) {
            if let Some(l) = low.remove(&r) {
                found.push((r, v << 16 | l));
            }
        }
    }
    found
}

/// The client's teardown stops testaccess, then joins its thread:
/// `ldr r0,[r4,#object]; cmp r0,#0; beq; bl stop; ldr r0,[r4,#thread]; bl PR_JoinThread`.
fn teardown(elf: &Elf, arm: &Arm, join: u32) -> Result<(u32, u32)> {
    let stop = function_using(elf, arm, b"testaccess: Stopping thread", false, "testaccess's stop")?;
    let call = one(callers(elf, stop), "the client's testaccess teardown")?;
    match (load(elf.read(call - 12)?), elf.read(call - 8)?, load(elf.read(call + 4)?), elf.read(call + 8)?) {
        (Some((0, 4, object)), 0xe350_0000, Some((0, 4, thread)), w) if bl(call + 8, w) == Some(join) => {
            Ok((object, thread))
        }
        _ => missing("the client's testaccess fields"),
    }
}

/// A getter's one field: `ldr r0,[r0,#field]` and no call.
fn getter(arm: &Arm, function: u32) -> Option<u32> {
    let body = arm.body(function).ok()?;
    if body.iter().any(|i| i.name.starts_with("bl")) {
        return None;
    }
    let fields: Vec<_> = body.iter().filter_map(|i| load(i.word)).filter(|&(d, n, _)| d == 0 && n == 0).collect();
    match fields[..] {
        [(_, _, field)] => Some(field),
        _ => None,
    }
}

/// The hash-table field each function calling `callee` reads from its first
/// argument before the call (`ldr rd,[r0,#field]`, rd r0 when `direct`).
/// Each function is decoded once, however many of the calls it holds: the
/// large ones hold dozens, and the OMAP units decode slowly.
fn tables(elf: &Elf, arm: &Arm, callee: u32, direct: bool) -> BTreeMap<u32, BTreeSet<u32>> {
    let mut calls: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for call in callers(elf, callee) {
        if let Some(function) = arm.enclosing(call) {
            calls.entry(function).or_default().push(call);
        }
    }
    let mut found: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
    for (function, calls) in calls {
        let Ok(words) = code(arm, function) else { continue };
        for call in calls {
            let field = words
                .iter()
                .take_while(|&&(at, _)| at < call)
                .find_map(|&(_, w)| load(w).filter(|&(d, n, _)| n == 0 && (!direct || d == 0)));
            if let Some((_, _, field)) = field {
                found.entry(field).or_default().insert(function);
            }
        }
    }
    found
}

/// nlLayer's initialization stores its event target (second argument), its
/// width (fourth) and its height (first on the stack) in the layer.
fn layer_fields(arm: &Arm, init: u32) -> Result<(u32, u32, u32)> {
    let mut roles: BTreeMap<String, &str> =
        [("r0", "this"), ("r1", "target"), ("r3", "width")].map(|(r, v)| (r.to_owned(), v)).into();
    let mut fields = BTreeMap::new();
    for i in arm.body(init)? {
        match (i.name.as_str(), i.ops.first().and_then(|o| o.reg()), i.ops.get(1)) {
            ("mov", Some(d), Some(source)) => {
                let role = source.reg().and_then(|s| roles.get(s).copied());
                match role {
                    Some(role) => roles.insert(d.to_owned(), role),
                    None => roles.remove(d),
                };
            }
            ("ldr", Some(d), Some(source)) if source.mem() == Some(("fp", 4, false)) => {
                roles.insert(d.to_owned(), "height");
            }
            ("str", Some(value), Some(target)) => {
                if let (Some(&role), Some((base, offset, false))) = (roles.get(value), target.mem()) {
                    if roles.get(base) == Some(&"this") && role != "this" && offset >= 0 {
                        fields.entry(role).or_insert(offset as u32);
                    }
                }
            }
            (name, _, _) if name.starts_with("bl") => {
                for r in ["r0", "r1", "r2", "r3", "ip", "lr"] {
                    roles.remove(r);
                }
            }
            _ => {
                for r in &i.writes {
                    roles.remove(r);
                }
            }
        }
    }
    match (fields.get("target"), fields.get("width"), fields.get("height")) {
        (Some(&t), Some(&w), Some(&h)) => Ok((t, w, h)),
        _ => missing("nlLayer's target and size fields"),
    }
}

/// The last sites found, by the SHA-256 of their nlclient: a setup checks
/// the stock before linking its screen, then patches the same stock.
static LAST: std::sync::Mutex<Option<(String, Sites)>> = std::sync::Mutex::new(None);

fn discover(stock: &[u8]) -> Result<Sites> {
    let sha = crate::shell::sha256_hex(stock);
    let mut last = LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, sites)) = last.as_ref().filter(|(of, _)| *of == sha) {
        return Ok(sites.clone());
    }
    let sites = find(stock)
        .map_err(|e| crate::Error::Device(format!("the external temperature requires a supported nlclient: {e}")))?;
    *last = Some((sha, sites.clone()));
    Ok(sites)
}

fn find(stock: &[u8]) -> Result<Sites> {
    let elf = Elf::parse(stock)?;
    let arm = Arm::new(&elf)?;
    let imports = imported(&elf)?;
    let import = |name: &str| imports.get(name).copied().map_or_else(|| missing(format!("the import {name}")), Ok);
    let imported_at: BTreeSet<u32> = imports.values().copied().collect();
    let internal = |target: &u32| !imported_at.contains(target);
    let operator_new = import("_Znwj")?;

    // testaccess: its teardown in the client, thread, server and dispatcher.
    let (client_testaccess, client_thread) = teardown(&elf, &arm, import("PR_JoinThread")?)?;
    let thread_entry = function_using(&elf, &arm, b"testacc", true, "the testaccess thread")?;
    if !arm.calls(thread_entry)?.contains(&import("prctl")?) {
        return missing("the testaccess thread's name");
    }
    let server = one(arm.tails(thread_entry)?, "the testaccess server")?;
    let words = code(&arm, server)?;
    let run_register = words
        .iter()
        .find_map(|&(_, w)| copy(w).filter(|&(_, m)| m == 0).map(|(d, _)| d))
        .map_or_else(|| missing("the testaccess run flag"), Ok)?;
    let run_flag = words
        .iter()
        .enumerate()
        .find(|&(_, &(_, w))| store(w).is_some_and(|(_, n, o)| n == run_register && o == 0))
        .filter(|&(i, &(_, w))| {
            let value = (w >> 12) & 15;
            words[..i].iter().any(|&(_, x)| set(x) == Some((value, 1)))
        })
        .map_or_else(|| missing("the testaccess run flag's store"), |(_, &(at, _))| Ok(at))?;
    let call_of =
        |callee: u32, what: &str| one(words.iter().filter(|&&(a, w)| bl(a, w) == Some(callee)).map(|p| p.0), what);
    let open_socket = import("PR_OpenTCPSocket")?;
    let open_call = call_of(open_socket, "the testaccess socket")?;
    let read_call = call_of(import("PR_Read")?, "the testaccess read")?;
    let dispatcher =
        one(words.iter().filter_map(|&(a, w)| bl(a, w)).filter(internal), "the testaccess command dispatcher")?;
    let words = code(&arm, dispatcher)?;
    let command_table = one(
        pairs(&words).into_iter().map(|(_, v)| v).filter(|&v| elf.at(v).is_some_and(|s| s.flags & 7 == 3)),
        "the testaccess command table",
    )?;
    let command_count = one(
        words
            .windows(2)
            .filter(|p| match (add(p[0].1), compare(p[1].1)) {
                (Some((d, n, 1)), Some((r, _))) => d == n && r == d,
                _ => false,
            })
            .map(|p| p[1].0),
        "the testaccess command count",
    )?;
    let command_count_word = elf.read(command_count)?;
    for k in 0..rotated(command_count_word) {
        let entry = command_table + 12 * k;
        if elf.ident(elf.read(entry)?).is_none() || !elf.text(elf.read(entry + 4)?) {
            return missing("a well-formed testaccess command table");
        }
    }

    // The RCS sample command: the native post of a reading, then "Done".
    let handler = function_using(&elf, &arm, b"Usage: nltestaccess kryptonitedata ", false, "the RCS sample command")?;
    let words = code(&arm, handler)?;
    let (state_register, state) = *pairs(&words).first().map_or_else(|| missing("testaccess's state"), Ok)?;
    let append = import("_ZN8nlString6AppendEPKc")?;
    let posts: Vec<_> = words
        .windows(5)
        .filter_map(|p| {
            let post = bl(p[0].0, p[0].1).filter(internal)?;
            let ((1, low), (0, base, offset), (1, high)) = (movw(p[1].1)?, add(p[2].1)?, movt(p[3].1)?) else {
                return None;
            };
            (base == state_register && bl(p[4].0, p[4].1) == Some(append)).then_some((
                p[0].0,
                post,
                p[1].0,
                p[2].1,
                offset,
                high << 16 | low,
                p[4].0,
            ))
        })
        .collect();
    let [(post_reading, native_post, post_reply, reply_add, reply_offset, done_reply, reply_back)] = posts[..] else {
        return missing("the RCS sample's post and reply");
    };

    // The native post's association gate: settings, their associated
    // sensors, and the registry it requires.
    let words = code(&arm, native_post)?;
    let settings_at = words
        .iter()
        .position(|&(_, w)| load(w).is_some_and(|(d, n, _)| d == 0 && n == 0))
        .map_or_else(|| missing("the RCS settings field"), Ok)?;
    let globals_settings = words[settings_at].1 & 0xfff;
    let mut calls = words[settings_at..].iter().filter_map(|&(a, w)| bl(a, w));
    let (Some(associated), Some(find)) = (calls.next(), calls.next()) else {
        return missing("the RCS association check");
    };
    if find != import("_ZNK8nlString4FindERKS_6nlBOOL")? {
        return missing("the RCS association search");
    }
    let globals_register = words
        .iter()
        .find_map(|&(_, w)| copy(w).filter(|&(_, m)| m == 0).map(|(d, _)| d))
        .map_or_else(|| missing("the native post's globals"), Ok)?;
    let globals_registry = words
        .windows(2)
        .find_map(|p| {
            let (d, n, offset) = load(p[0].1)?;
            (n == globals_register && offset != globals_settings && compare(p[1].1) == Some((d, 0))).then_some(offset)
        })
        .map_or_else(|| missing("the RCS registry field"), Ok)?;

    // The Active Sensor menu looks its screen up and configures it, then
    // shows it with the globals' event handler.
    let screen_name = string(&elf, b"remotecomfortscreen", true)?;
    let screen_users = users(&elf, &arm, screen_name);
    let mut menus = Vec::new();
    for &(_, function) in &screen_users {
        let Ok(words) = code(&arm, function) else { continue };
        for p in words.windows(3) {
            if let (Some(lookup), 0xe3a0_1000, Some(configure)) = (bl(p[0].0, p[0].1), p[1].1, bl(p[2].0, p[2].1)) {
                if load(elf.read(configure)?).is_some_and(|(d, n, _)| d == 0 && n == 0) {
                    menus.push((function, p[0].0, lookup, configure));
                }
            }
        }
    }
    let (menu, sensor_menu, screen_lookup, configure) = one(menus, "the Active Sensor menu")?;
    let mut handlers = Vec::new();
    for (at, w) in code(&arm, menu)?.into_iter().filter(|&(at, _)| at > sensor_menu + 4) {
        if let Some(target) = bl(at, w).filter(|t| internal(t) && ![screen_lookup, configure].contains(t)) {
            handlers.extend(getter(&arm, target));
        }
    }
    let globals_handler = one(handlers, "the globals' event handler")?;

    // The Settings carousel: strcmp(name, "remotecomfortscreen") selects the
    // entry's case, which branches to the hidden-entry path or adds it.
    let strcmp = import("strcmp")?;
    let mut entries = Vec::new();
    for &(at, function) in &screen_users {
        let (Some(call), cmp, case) = (bl(at + 4, elf.read(at + 4)?), elf.read(at + 8)?, elf.read(at + 12)?) else {
            continue;
        };
        let Some((0, case)) = branch_if(at + 12, case).filter(|_| call == strcmp && cmp == 0xe350_0000) else {
            continue;
        };
        let Some((at, hidden)) = (0..8).map(|k| case + 4 * k).find_map(|a| {
            let w = elf.read(a).ok()?;
            let (_, hidden) = branch_if(a, w)?;
            jump(a + 4, elf.read(a + 4).ok()?).filter(|&shown| shown != hidden)?;
            Some((a, hidden))
        }) else {
            continue;
        };
        // Other names, always hidden, branch straight there.
        let hides = code(&arm, function).is_ok_and(|words| {
            words.windows(3).any(|p| {
                bl(p[0].0, p[0].1) == Some(strcmp)
                    && p[1].1 == 0xe350_0000
                    && branch_if(p[2].0, p[2].1) == Some((0, hidden))
            })
        });
        if hides {
            entries.push(at);
        }
    }
    let settings_entry = one(entries, "the Settings carousel's RCS entry")?;

    // The thermostat's control: an RCS sensor's temperature, else the backplate's.
    let fallback_log = string(&elf, b"thermostat: Fallback to backplate for current temperature", false)?;
    let functions: BTreeSet<_> = users(&elf, &arm, fallback_log).into_iter().map(|(_, f)| f).collect();
    let mut controls = Vec::new();
    for function in functions {
        let Ok(words) = code(&arm, function) else { continue };
        for p in words.windows(5) {
            let (Some((0, 0)), Some((0, fallback)), Some(remote), Some((r, 0)), Some(check)) =
                (compare(p[0].1), branch_if(p[1].0, p[1].1), bl(p[2].0, p[2].1), copy(p[3].1), jump(p[4].0, p[4].1))
            else {
                continue;
            };
            if compare(elf.read(check)?) == Some((r, 0)) {
                if let Some((1, done)) = branch_if(check + 4, elf.read(check + 4)?) {
                    controls.push((p[2].0, p[4].0, fallback, done, remote));
                }
            }
        }
    }
    let (temperature_call, temperature_result, fallback, temperature_done, remote_temperature) =
        one(controls, "the thermostat's RCS temperature")?;
    let words = code(&arm, remote_temperature)?;
    let field_at = words
        .iter()
        .position(|&(_, w)| load(w).is_some_and(|(d, n, _)| d == 0 && n == 0))
        .map_or_else(|| missing("the RCS sensor's reading"), Ok)?;
    let sensor_field = words[field_at].1 & 0xfff;
    let latest_temperature = words[field_at..]
        .iter()
        .find_map(|&(a, w)| bl(a, w))
        .map_or_else(|| missing("the RCS sensor's latest temperature"), Ok)?;

    // The globals' screen and layer tables, and the client loop filling them.
    let lookups = tables(&elf, &arm, import("PL_HashTableLookupConst")?, true);
    let adds = tables(&elf, &arm, import("PL_HashTableAdd")?, false);
    let screen_table =
        one(lookups.iter().filter(|(_, f)| f.contains(&screen_lookup)).map(|(&t, _)| t), "the globals' screen table")?;
    let add_screen = one(adds.get(&screen_table).into_iter().flatten().copied(), "the globals' screen registration")?;
    let call = one(callers(&elf, add_screen), "the client's screen creation")?;
    let Some((0, _, client_globals)) = load(elf.read(call - 4)?) else {
        return missing("the client's globals");
    };
    let creation = arm.enclosing(call).map_or_else(|| missing("the client's screen creation"), Ok)?;
    let (layer_table, add_layer) = one(
        code(&arm, creation)?.into_iter().filter_map(|(a, w)| bl(a, w)).flat_map(|t| {
            adds.iter()
                .filter(move |(field, f)| **field != screen_table && f.contains(&t))
                .map(move |(field, _)| (*field, t))
        }),
        "the globals' layer registration",
    )?;
    let layer_lookup = one(lookups.get(&layer_table).into_iter().flatten().copied(), "the globals' layer lookup")?;

    // r4 holds the client where it reads the simulated-sensors setting.
    let simulate = string(&elf, b"simulatercsdevices", true)?;
    let completed = one(referencing_instructions(&elf, simulate), "the simulated sensors setting")?;
    let register = movt(elf.read(completed)?).map_or_else(|| missing("the simulated sensors setting's address"), Ok)?.0;
    let hook = (1..=6)
        .map(|k| completed - 4 * k)
        .find(|&a| elf.read(a).ok().and_then(movw).is_some_and(|(r, _)| r == register))
        .map_or_else(|| missing("the client initialization hook"), Ok)?;
    let get_value = import("_ZNK8nlConfig8GetValueEPKc")?;
    let mock_sensors = (1..=4)
        .map(|k| completed + 4 * k)
        .find_map(|a| bl(a, elf.read(a).ok()?).map(|t| (a, t)))
        .filter(|&(_, t)| t == get_value)
        .map_or_else(|| missing("the simulated sensors lookup"), |(a, _)| Ok(a))?;
    // The startup code sets the flags: nothing up to the lookup may read them.
    for at in (hook..mock_sensors).step_by(4) {
        if elf.read(at)? >> 28 != 0xe {
            return missing("an unconditional client initialization hook");
        }
    }
    let init = arm.enclosing(hook).map_or_else(|| missing("the client initialization"), Ok)?;
    let before = arm.code(init, Some((hook - init) as usize))?;
    let writes_r4: Vec<_> =
        before.iter().filter(|i| i.writes.iter().any(|r| r == "r4") && !i.writes.iter().any(|r| r == "pc")).collect();
    if writes_r4.is_empty()
        || writes_r4.iter().any(|i| i.word != 0xe1a0_4000)
        || !before.iter().any(|i| load(i.word).is_some_and(|(_, n, o)| n == 4 && o == client_globals))
    {
        return missing("the client in its initialization");
    }

    // The RCS layer and screen the firmware builds but never registers, and
    // the fields of the Legal Info layer the screen copies.
    let layer_new = function_using(
        &elf,
        &arm,
        b"nlRemoteComfortLayer: failed to initialize remotecomfortlayer",
        false,
        "the RCS layer",
    )?;
    let screen_new = function_using(
        &elf,
        &arm,
        b"nlRemoteComfortScreen: failed to allocate remotecomfortscreen",
        false,
        "the RCS screen",
    )?;
    for constructor in [layer_new, screen_new] {
        if arm.calls(constructor)?.first() != Some(&operator_new) {
            return missing("the RCS views' allocations");
        }
    }
    let legal = arm.calls(legal_layer_factory(&elf)?)?;
    let [new, constructor, ..] = legal[..] else { return missing("the Legal Info layer's constructor") };
    let (stores, _) = arm.stores(constructor, None)?;
    let Some(&Value::Number(vtable)) = stores.get(&0).filter(|_| new == operator_new) else {
        return missing("the Legal Info layer's vtable");
    };
    // The offset of its nlLayer base precedes the vtable.
    let common = elf.read(vtable.wrapping_sub(12))?;
    let Some(&Value::Number(common_vtable)) = stores.get(&(common as i32)) else {
        return missing("nlLayer's vtable");
    };
    let layer_init = arm.calls(elf.read(common_vtable + 0x60)?)?.into_iter().find(internal);
    let (layer_target, layer_width, layer_height) =
        layer_fields(&arm, layer_init.map_or_else(|| missing("nlLayer's initialization"), Ok)?)?;

    let mut screen: BTreeMap<String, u32> = [
        ("rcs_screen_lookup", screen_lookup),
        ("rcs_layer_lookup", layer_lookup),
        ("rcs_layer_new", layer_new),
        ("rcs_screen_new", screen_new),
        ("rcs_add_layer", add_layer),
        ("rcs_add_screen", add_screen),
        ("rcs_associated", associated),
        ("rcs_native_post", native_post),
        ("layout_GLOBALS_HANDLER", globals_handler),
        ("layout_GLOBALS_SETTINGS", globals_settings),
        ("layout_GLOBALS_REGISTRY", globals_registry),
        ("layout_LAYER_EVENT_TARGET", layer_target),
        ("layout_LAYER_WIDTH", layer_width),
        ("layout_LAYER_HEIGHT", layer_height),
    ]
    .into_iter()
    .map(|(name, value)| (name.into(), value))
    .collect();
    for (name, symbol) in [
        ("strcmp", "strcmp"),
        ("rcs_string_find", "_ZNK8nlString4FindERKS_6nlBOOL"),
        ("rcs_native_read", "PR_Read"),
        ("rcs_interval", "PR_MillisecondsToInterval"),
        ("rcs_string_clear", "_ZN8nlString5ClearEv"),
        ("rcs_poll", "PR_Poll"),
    ] {
        screen.insert(name.into(), import(symbol)?);
    }
    Ok(Sites {
        hook,
        hook_word: elf.read(hook)?,
        mock_sensors,
        client_globals,
        client_testaccess,
        client_thread,
        state,
        reply: state + reply_offset,
        thread_entry,
        run_flag,
        run_register,
        open_call,
        read_call,
        command_table,
        command_count,
        command_count_word,
        handler,
        post_reading,
        post_reply,
        reply_add,
        reply_back,
        done_reply,
        sensor_menu,
        configure,
        configure_word: elf.read(configure)?,
        settings_entry,
        settings_entry_word: elf.read(settings_entry)?,
        temperature_call,
        temperature_result,
        fallback,
        temperature_done,
        remote_temperature,
        latest_temperature,
        sensor_field,
        operator_new,
        create_thread: import("PR_CreateThread")?,
        open_socket,
        native_handle: import("PR_FileDesc2NativeHandle")?,
        set_socket_option: import("setsockopt")?,
        screen,
    })
}

fn branch(from: u32, to: u32, opcode: u32) -> Result<u32> {
    let delta = i64::from(to) - i64::from(from) - 8;
    if delta % 4 != 0 || !(-(1 << 25)..(1 << 25)).contains(&delta) {
        return device("external temperature branch out of range");
    }
    Ok(opcode | ((delta >> 2) as u32 & 0xffffff))
}

/// Fill in each (index, destination, opcode) branch of code at `address`.
fn assemble(address: u32, mut code: Vec<u32>, links: &[(usize, u32, u32)]) -> Result<Vec<u8>> {
    for &(index, target, opcode) in links {
        code[index] = branch(address + index as u32 * 4, target, opcode)?;
    }
    Ok(code.into_iter().flat_map(u32::to_le_bytes).collect())
}

/// A load or store instruction's 12-bit offset.
fn field(instruction: u32, offset: u32) -> Result<u32> {
    if offset > 0xfff {
        return device("external temperature field offset out of range");
    }
    Ok(instruction | offset)
}

fn move_wide(register: u32, value: u32, top: bool) -> u32 {
    let (opcode, half) = if top { (0xe340_0000, value >> 16) } else { (0xe300_0000, value & 0xffff) };
    opcode | (half >> 12) << 16 | register << 12 | (half & 0xfff)
}

/// Called at client initialization with r4 = client. Its existing teardown
/// stops, joins and deletes the testaccess object and thread stored here.
fn startup(address: u32, s: &Sites) -> Result<Vec<u8>> {
    let code = vec![
        0xe92d500f,                              // push {r0-r3,r12,lr}
        0xe24dd010,                              // sub sp,sp,#16 (NSPR's three stack arguments, aligned)
        field(0xe5940000, s.client_testaccess)?, // ldr r0,[r4,#testaccess]
        0xe3500000,                              // cmp r0,#0
        0,                                       // bne done
        0xe3a00004,                              // mov r0,#4 (testaccess's run flag)
        0,                                       // bl operator new
        0xe3500000,                              // cmp r0,#0
        0,                                       // beq done
        field(0xe5840000, s.client_testaccess)?, // str r0,[r4,#testaccess]
        field(0xe5941000, s.client_globals)?,    // ldr r1,[r4,#globals]
        move_wide(2, s.state, false),            // movw r2,#state
        move_wide(2, s.state, true),             // movt r2,#state
        0xe5821000,                              // str r1,[r2] (testaccess's globals)
        0xe3a01001,                              // mov r1,#1
        0xe5801000,                              // str r1,[r0] (run flag set before the thread can start)
        0xe1a02000,                              // mov r2,r0 (the thread's argument)
        0xe3a00000,                              // mov r0,#0 (PR_USER_THREAD)
        move_wide(1, s.thread_entry, false),     // movw r1,#entry
        move_wide(1, s.thread_entry, true),      // movt r1,#entry
        0xe3a03001,                              // mov r3,#1 (PR_PRIORITY_NORMAL)
        0xe58d3000,                              // str r3,[sp] (PR_GLOBAL_THREAD)
        0xe3a0c000,                              // mov r12,#0
        0xe58dc004,                              // str r12,[sp,#4] (PR_JOINABLE_THREAD)
        0xe58dc008,                              // str r12,[sp,#8] (default stack size)
        0,                                       // bl PR_CreateThread
        field(0xe5840000, s.client_thread)?,     // str r0,[r4,#thread]
        0xe28dd010,                              // done: add sp,sp,#16
        0xe8bd500f,                              // pop {r0-r3,r12,lr}
        s.hook_word,                             // the displaced movw
        0,                                       // b hook+4
    ];
    let done = address + 27 * 4;
    assemble(
        address,
        code,
        &[
            (4, done, 0x1a000000),
            (6, s.operator_new, 0xeb000000),
            (8, done, 0x0a000000),
            (25, s.create_thread, 0xeb000000),
            (30, s.hook + 4, 0xea000000),
        ],
    )
}

/// Pass the native run flag and reply string to the bounded command reader.
fn bounded_read(address: u32, reader: u32, s: &Sites) -> Result<Vec<u8>> {
    // ldr r12,[pc,#12]; push {r12,lr}; mov r3,<run flag>; bl reader; pop {r12,pc}; .word reply
    assemble(
        address,
        vec![0xe59fc00c, 0xe92d5000, 0xe1a03000 | s.run_register, 0, 0xe8bd9000, s.reply],
        &[(3, reader, 0xeb000000)],
    )
}

/// Set SO_REUSEADDR before binding, so accepted connections in TIME_WAIT do
/// not prevent the next nlclient process from starting its listener.
fn reusable_socket(address: u32, s: &Sites) -> Result<Vec<u8>> {
    let code = vec![
        0xe92d4010, // push {r4,lr}
        0xe24dd010, // sub sp,sp,#16
        0,          // bl PR_OpenTCPSocket
        0xe1b04000, // movs r4,r0
        0,          // beq done
        0,          // bl PR_FileDesc2NativeHandle
        0xe3a01001, // mov r1,#1 (SOL_SOCKET)
        0xe3a02002, // mov r2,#2 (SO_REUSEADDR)
        0xe3a03001, // mov r3,#1
        0xe58d3004, // str r3,[sp,#4] (optval)
        0xe3a03004, // mov r3,#4
        0xe58d3000, // str r3,[sp] (optlen, fifth argument)
        0xe28d3004, // add r3,sp,#4
        0,          // bl setsockopt
        0xe1a00004, // mov r0,r4
        0xe28dd010, // done: add sp,sp,#16
        0xe8bd8010, // pop {r4,pc}
    ];
    assemble(
        address,
        code,
        &[
            (2, s.open_socket, 0xeb000000),
            (4, address + 15 * 4, 0x0a000000),
            (5, s.native_handle, 0xeb000000),
            (13, s.set_socket_option, 0xeb000000),
        ],
    )
}

/// Return temperature and validity separately: 0 °C is a valid sample, not
/// the native caller's missing-temperature sentinel. Preserve error handling.
fn control_reading(address: u32, s: &Sites) -> Result<Vec<u8>> {
    let code = vec![
        0xe92d4010,                         // push {r4,lr}
        0xe24dd008,                         // sub sp,sp,#8
        0xe1a04000,                         // mov r4,r0
        field(0xe5900000, s.sensor_field)?, // ldr r0,[r0,#reading]
        0xe3500000,                         // cmp r0,#0
        0,                                  // beq invalid
        0xe1a0100d,                         // mov r1,sp
        0,                                  // bl latest temperature
        0xe3500000,                         // cmp r0,#0
        0,                                  // bne invalid
        0xe59d0000,                         // ldr r0,[sp]
        0xe3a01001,                         // mov r1,#1
        0,                                  // b done
        0xe1a00004,                         // invalid: mov r0,r4
        0,                                  // bl RCS temperature
        0xe3a01000,                         // mov r1,#0
        0xe28dd008,                         // done: add sp,sp,#8
        0xe8bd4010,                         // pop {r4,lr}
        0xe12fff1e,                         // bx lr
    ];
    assemble(
        address,
        code,
        &[
            (5, address + 13 * 4, 0x0a000000),
            (7, s.latest_temperature, 0xeb000000),
            (9, address + 13 * 4, 0x1a000000),
            (12, address + 16 * 4, 0xea000000),
            (14, s.remote_temperature, 0xeb000000),
        ],
    )
}

fn control_result(address: u32, s: &Sites) -> Result<Vec<u8>> {
    // cmp r1,#0; beq fallback; b done
    assemble(address, vec![0xe3510000, 0, 0], &[(1, s.fallback, 0x0a000000), (2, s.temperature_done, 0xea000000)])
}

fn screen_guard(address: u32, s: &Sites) -> Result<Vec<u8>> {
    // cmp r0,#0; bxeq lr; <the configuration's first instruction>; b configure+4
    assemble(address, vec![0xe3500000, 0x012fff1e, s.configure_word, 0], &[(3, s.configure + 4, 0xea000000)])
}

fn sample_reply(address: u32, retry: u32, s: &Sites) -> Result<Vec<u8>> {
    // cmp r0,#0; ldrne r1,=done; ldreq r1,=retry; <the reply's address>; b append
    assemble(
        address,
        vec![0xe3500000, 0x159f1008, 0x059f1008, s.reply_add, 0, s.done_reply, retry],
        &[(4, s.reply_back, 0xea000000)],
    )
}

/// Checks the stock executable before allocating a linked screen or applying edits.
pub fn check_stock(stock: &[u8]) -> Result<()> {
    discover(stock).map(|_| ())
}

/// Extend the screen builder's executable load segment. The caller includes
/// these edits in the same reversible screen journal.
pub fn patch(stock: &[u8], output: &mut Vec<u8>, screen_object: &[u8]) -> Result<()> {
    let sites = discover(stock)?;
    extend(stock, output, screen_object, &sites)
}

fn extend(stock: &[u8], output: &mut Vec<u8>, screen_object: &[u8], s: &Sites) -> Result<()> {
    let elf = Elf::parse(stock)?;
    for site in s.edited() {
        let at = elf.offset(site)?;
        if word(output, at)? != word(stock, at)? {
            return device("the external temperature patch site changed");
        }
    }
    let table = elf.offset(s.command_table)?;
    if bytes(output, table, 12)? != bytes(stock, table, 12)? {
        return device("the external temperature command table changed");
    }
    let phoff = word(output, 28)? as usize;
    let stride = half(output, 42)? as usize;
    if stride != 32 {
        return device("unsupported nlclient program header size");
    }
    let mut segment = None;
    for i in 0..half(output, 44)? as usize {
        let at = phoff + i * stride;
        let offset = word(output, at + 4)? as usize;
        let size = word(output, at + 16)? as usize;
        if word(output, at)? == 1
            && word(output, at + 24)? == 5
            && offset >= stock.len()
            && offset.checked_add(size) == Some(output.len())
            && word(output, at + 20)? as usize == size
        {
            if segment.is_some() {
                return device("ambiguous nlclient payload segment");
            }
            segment = Some((at, offset, word(output, at + 8)?));
        }
    }
    let Some((header, offset, base)) = segment else {
        return device("the external temperature needs the linked screen payload");
    };
    let start = align(output.len(), 4)?;
    let address = base
        .checked_add((start - offset) as u32)
        .ok_or_else(|| crate::Error::Device("external temperature payload address overflow".into()))?;
    let mut code = startup(address, s)?;
    let read_address = address + code.len() as u32;
    code.extend(bounded_read(read_address, read_address, s)?);
    let socket_address = address + code.len() as u32;
    code.extend(reusable_socket(socket_address, s)?);
    let temperature_address = address + code.len() as u32;
    code.extend(control_reading(temperature_address, s)?);
    let result_address = address + code.len() as u32;
    code.extend(control_result(result_address, s)?);
    let guard_address = address + code.len() as u32;
    code.extend(screen_guard(guard_address, s)?);
    let reply_address = address + code.len() as u32;
    code.extend(sample_reply(reply_address, reply_address + 28 + COMMAND.len() as u32, s)?);
    let command = address + code.len() as u32;
    code.extend(COMMAND);
    code.extend(RETRY_REPLY);
    code.resize(align(code.len(), 4)?, 0);
    let screen = super::linker::link(screen_object, address + code.len() as u32, &s.screen)?;
    let post_entry = screen
        .symbols
        .get("rcs_post_reading")
        .copied()
        .ok_or_else(|| crate::Error::Device("the RCS payload has no reading gate".into()))?;
    let reader = screen
        .symbols
        .get("rcs_read_command")
        .copied()
        .ok_or_else(|| crate::Error::Device("the RCS payload has no command reader".into()))?;
    let read_code = bounded_read(read_address, reader, s)?;
    let read_at = (read_address - address) as usize;
    code[read_at..read_at + read_code.len()].copy_from_slice(&read_code);
    code.extend(screen.bytes);
    let edits = [
        (s.hook, branch(s.hook, address, 0xea000000)?),
        (s.read_call, branch(s.read_call, read_address, 0xeb000000)?),
        (s.open_call, branch(s.open_call, socket_address, 0xeb000000)?),
        (s.sensor_menu, branch(s.sensor_menu, screen.entry, 0xeb000000)?),
        (s.configure, branch(s.configure, guard_address, 0xea000000)?),
        (s.post_reading, branch(s.post_reading, post_entry, 0xeb000000)?),
        (s.post_reply, branch(s.post_reply, reply_address, 0xea000000)?),
        (s.temperature_call, branch(s.temperature_call, temperature_address, 0xeb000000)?),
        (s.temperature_result, branch(s.temperature_result, result_address, 0xea000000)?),
        // The main menu already offers Active Sensor. The Settings carousel's
        // entry always takes its hidden path.
        (s.settings_entry, (s.settings_entry_word & 0x0fff_ffff) | 0xe000_0000),
        // Only the cloud-associated virtual sensor is used, never the firmware's
        // fixed Bedroom/Hallway test devices, even on a simulated unit.
        (s.mock_sensors, 0xe3a00000),
        // The worker must not overwrite a stop request made before it runs.
        (s.run_flag, 0xe1a00000),
        // Only this command is searched. None of the stock diagnostic handlers
        // (including reset and HVAC controls) can be reached through the server.
        (s.command_count, (s.command_count_word & 0xffff_f000) | 1),
        (s.command_table, command),
        (s.command_table + 4, s.handler),
    ];
    output.resize(start, 0);
    output.extend(code);
    let size = u32::try_from(output.len() - offset)
        .map_err(|_| crate::Error::Device("external temperature payload size overflow".into()))?;
    for at in [header + 16, header + 20] {
        output[at..at + 4].copy_from_slice(&size.to_le_bytes());
    }
    for (site, value) in edits {
        let at = elf.offset(site)?;
        output[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sites of the 2019 build of 5.9.4-5, as `j49-5.9.4-5.S` assembles
    /// them, without the imports the RCS screen also links to.
    pub(super) fn reference() -> Sites {
        Sites {
            hook: 0x47e88,
            hook_word: 0xe3051140,
            mock_sensors: 0x47e94,
            client_globals: 0x70,
            client_testaccess: 0x3d4,
            client_thread: 0xa8,
            state: 0x4fa9bc,
            reply: 0x4fa9c0,
            thread_entry: 0x141e7c,
            run_flag: 0x141c74,
            run_register: 8,
            open_call: 0x141c7c,
            read_call: 0x141d40,
            command_table: 0x4ef920,
            command_count: 0x141bc4,
            command_count_word: 0xe3560068,
            handler: 0x14173c,
            post_reading: 0x141858,
            post_reply: 0x14185c,
            reply_add: 0xe2840004,
            reply_back: 0x141868,
            done_reply: 0x3dfa1c,
            sensor_menu: 0x14282c,
            configure: 0x19a668,
            configure_word: 0xe59000ec,
            settings_entry: 0x11474c,
            settings_entry_word: 0x0affffb0,
            temperature_call: 0x237af4,
            temperature_result: 0x237afc,
            fallback: 0x237a8c,
            temperature_done: 0x237ad8,
            remote_temperature: 0x1b72ec,
            latest_temperature: 0x1ebc18,
            sensor_field: 0x18,
            operator_new: 0x2ad84,
            create_thread: 0x2bf24,
            open_socket: 0x29e3c,
            native_handle: 0x2c608,
            set_socket_option: 0x2cbfc,
            screen: [
                ("rcs_screen_lookup", 0x51a1c),
                ("rcs_layer_lookup", 0x519a0),
                ("rcs_layer_new", 0x19862c),
                ("rcs_screen_new", 0x19a6f8),
                ("rcs_add_layer", 0x51968),
                ("rcs_add_screen", 0x519e8),
                ("rcs_associated", 0x96a08),
                ("rcs_native_post", 0x6c180),
                ("layout_GLOBALS_HANDLER", 0xb0),
                ("layout_GLOBALS_SETTINGS", 0x98),
                ("layout_GLOBALS_REGISTRY", 0x9c),
                ("layout_LAYER_EVENT_TARGET", 0x14),
                ("layout_LAYER_WIDTH", 0x64),
                ("layout_LAYER_HEIGHT", 0x68),
            ]
            .into_iter()
            .map(|(name, value)| (name.into(), value))
            .collect(),
        }
    }

    #[test]
    fn unknown_firmware_is_rejected_without_changing_output() {
        let mut output = b"linked screen".to_vec();
        assert!(patch(b"unknown firmware", &mut output, b"").is_err());
        assert_eq!(output, b"linked screen");
    }

    #[test]
    fn startup_replays_the_hook_and_branches_back() {
        let address = 0x520000;
        let sites = reference();
        let code = startup(address, &sites).unwrap();
        assert_eq!(word(&code, 0).unwrap(), 0xe92d500f);
        assert_eq!(word(&code, 28 * 4).unwrap(), 0xe8bd500f);
        assert_eq!(word(&code, 29 * 4).unwrap(), sites.hook_word);
        assert_eq!(word(&code, 30 * 4).unwrap(), branch(address + 30 * 4, sites.hook + 4, 0xea000000).unwrap());
    }

    #[test]
    fn fields_beyond_an_immediate_offset_are_refused() {
        let mut sites = reference();
        sites.client_thread = 0x1000;
        assert!(startup(0x520000, &sites).is_err());
    }

    #[test]
    fn machine_instructions_match_the_arm_assembler() {
        let tmp = tempfile::tempdir().unwrap();
        let object = tmp.path().join("reference.o");
        let source = std::path::Path::new(env!("UNFR0ZEN_ROOT"))
            .join("platform/common/nlclient/tests/external-temperature/j49-5.9.4-5.S");
        let compiled = std::process::Command::new("clang")
            .args(["--target=arm-none-eabi", "-march=armv7-a", "-c"])
            .arg(source)
            .arg("-o")
            .arg(&object)
            .output();
        let compiled = match compiled {
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    && std::env::var_os("NLCLIENT_REQUIRE_FIRMWARE").is_none() =>
            {
                return
            }
            result => result.unwrap(),
        };
        assert!(compiled.status.success(), "{}", String::from_utf8_lossy(&compiled.stderr));
        let object = std::fs::read(object).unwrap();
        let elf = Elf::parse(&object).unwrap();
        let text = elf.section(".text").unwrap();
        let symtab = elf.section(".symtab").unwrap();
        let strings = elf.contents(&elf.sections[symtab.link]);
        let base = 0x520000;
        let mut labels = std::collections::BTreeMap::new();
        for at in (symtab.offset..symtab.offset + symtab.size).step_by(16) {
            if half(&object, at + 14).unwrap() as usize != elf.section(".rel.text").unwrap().info {
                continue;
            }
            let name = super::super::elf::string(strings, word(&object, at).unwrap() as usize).unwrap();
            labels.insert(name, base + word(&object, at + 4).unwrap());
        }
        let sites = reference();
        let mut emitted = startup(base, &sites).unwrap();
        for (name, code) in [
            ("bounded_read", bounded_read(labels["bounded_read"], base, &sites).unwrap()),
            ("reusable_socket", reusable_socket(labels["reusable_socket"], &sites).unwrap()),
            ("control_reading", control_reading(labels["control_reading"], &sites).unwrap()),
            ("control_result", control_result(labels["control_result"], &sites).unwrap()),
            ("screen_guard", screen_guard(labels["screen_guard"], &sites).unwrap()),
            ("sample_reply", sample_reply(labels["sample_reply"], labels["retry_reply"], &sites).unwrap()),
        ] {
            assert_eq!(base + emitted.len() as u32, labels[name], "{name}");
            emitted.extend(code);
        }
        assert_eq!(base + emitted.len() as u32, labels["command_name"]);
        emitted.extend(COMMAND);
        emitted.extend(RETRY_REPLY);
        emitted.resize(align(emitted.len(), 4).unwrap(), 0);
        let mut expected = elf.contents(text).to_vec();
        // A relocatable assembly supplies the instructions and local branches.
        // Externally linked operands are checked on the actual mapped stock patch.
        let rel = elf.section(".rel.text").unwrap();
        for at in (rel.offset..rel.offset + rel.size).step_by(8) {
            let offset = word(&object, at).unwrap() as usize;
            let width = match word(&object, at + 4).unwrap() & 255 {
                2 => 4,       // ABS32
                28 | 29 => 3, // CALL/JUMP24 immediate, preserving condition and opcode
                kind => panic!("unexpected assembler relocation {kind}"),
            };
            expected[offset..offset + width].fill(0);
            emitted[offset..offset + width].fill(0);
        }
        assert_eq!(emitted, expected);
    }

    #[test]
    fn branches_reject_unaligned_or_unreachable_targets() {
        assert!(branch(0x1000, 0x1001, 0xea000000).is_err());
        assert!(branch(0x1000, 0x4000000, 0xea000000).is_err());
    }
}

#[cfg(test)]
mod firmware_tests;
