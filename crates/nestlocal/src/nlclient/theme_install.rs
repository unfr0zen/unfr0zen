//! Signed theme packages transferred over local integrations. Live managed IDs are links to
//! immutable versions; switching the link is the commit point. The hidden
//! marketplace directory is never offered by the normal themes catalog.
mod wire;
pub(crate) use wire::ThemeWire;

use super::theme::{self, Catalog};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const CHUNK: usize = 16 * 1024;
const PACKED_LIMIT: u64 = 16 * 1024 * 1024;
const UNPACKED_LIMIT: u64 = 32 * 1024 * 1024;
const FILE_LIMIT: usize = 256;
const RECEIPT_LIMIT: usize = 128;
const MANAGED_LIMIT: u64 = 64 * 1024 * 1024;
const VERSION_LIMIT: usize = 32;
// Filesystem blocks, staging metadata and the shared Lua modules.
const DISK_RESERVE: u64 = 4 * 1024 * 1024;
const SESSION: &str = "session.json";
// A transfer no client has resumed for this long lost its client (an
// integration removed mid-install); a new job may take its place.
const ABANDONED: std::time::Duration = std::time::Duration::from_secs(15 * 60);
const MANAGED: &str = ".marketplace";
const RESERVED: &[&str] = &["stock", "common"];
/// Beside the themes folder: the shared modules as the firmware ships them
/// (unfr0zen-core's scratch::THEME_COMMON).
const FIRMWARE_COMMON: &str = "theme-common";
const RELEASE_KEY: &str = include_str!("../../../../utils/themes/release.pub");

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: u8,
    id: String,
    version: String,
    api: u8,
    size: u64,
    sha256: String,
    unpacked_size: u64,
}

impl Manifest {
    fn check(&self) -> Result<(), String> {
        if self.schema != 1
            || self.api != 1
            || !theme::theme_id(&self.id)
            || RESERVED.contains(&self.id.as_str())
            || self.version.is_empty()
            || self.version.len() > 64
            || !self.version.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_+".contains(&b))
            || self.size == 0
            || self.size > PACKED_LIMIT
            || self.unpacked_size == 0
            || self.unpacked_size > UNPACKED_LIMIT
            || self.sha256.len() != 64
            || !self.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("unsupported manifest or package limits".into());
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Session {
    job: String,
    manifest: Manifest,
    signed: String,
    signature: String,
    state: String,
}

#[derive(Serialize, Deserialize)]
struct ManageJob {
    op: String,
    id: String,
    before: String,
    sha256: String,
    complete: bool,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn valid_job(job: &str) -> bool {
    job.len() == 36
        && job
            .bytes()
            .enumerate()
            .all(|(i, b)| if [8, 13, 18, 23].contains(&i) { b == b'-' } else { b.is_ascii_hexdigit() })
}

fn digest(reader: impl Read) -> Result<String, String> {
    crate::update::sha256_hex_of(reader).map_err(err)
}

fn require_space(path: &Path, bytes: u64) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(err)?;
    let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
        return Err(err(io::Error::last_os_error()));
    }
    let info = unsafe { info.assume_init() };
    let available = (info.f_bavail as u128) * (info.f_frsize as u128);
    if available < bytes as u128 {
        Err("not enough free scratch space".into())
    } else {
        Ok(())
    }
}

fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

fn atomic_json(path: &Path, content: &impl Serialize) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    let mut file = File::create(&tmp).map_err(err)?;
    serde_json::to_writer(&mut file, content).map_err(err)?;
    file.sync_all().map_err(err)?;
    fs::rename(&tmp, path).map_err(err)?;
    sync_dir(path.parent().unwrap()).map_err(err)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    serde_json::from_reader(File::open(path).map_err(err)?.take(16 * 1024)).map_err(err)
}

/// No directories or links outside the hidden marketplace tree can be
/// modified through managed operations. The path is checked lexically
/// against the exact expected immutable data layout.
fn managed(root: &Path, id: &str) -> Option<(PathBuf, Manifest)> {
    if !theme::theme_id(id) || RESERVED.contains(&id) {
        return None;
    }
    let target = fs::read_link(root.join(id)).ok()?;
    let parts: Vec<_> = target.iter().collect();
    if parts.len() != 4 || parts[0] != MANAGED || parts[1] != id || parts[3] != id {
        return None;
    }
    let hash = parts[2].to_str()?;
    let path = root.join(&target);
    let manifest: Manifest = read_json(&path.parent()?.join("manifest.json")).ok()?;
    if manifest.check().is_err() || manifest.id != id || manifest.sha256 != hash || !path.join("theme.lua").is_file() {
        return None;
    }
    Some((target, manifest))
}

/// A theme entry that is not a managed link (a folder or a link installed by
/// hand or by older firmware), which only `remove` may delete: never Stock or
/// the shared modules.
fn local(root: &Path, id: &str) -> bool {
    theme::theme_id(id)
        && !RESERVED.contains(&id)
        && root.join(id).join("theme.lua").is_file()
        && managed(root, id).is_none()
}

/// Deletes a local theme entry: a folder with its files, or a link alone,
/// never what it points to.
fn remove_local(root: &Path, id: &str) -> Result<(), String> {
    let path = root.join(id);
    if fs::symlink_metadata(&path).map_err(err)?.is_dir() {
        fs::remove_dir_all(&path).map_err(err)?;
    } else {
        fs::remove_file(&path).map_err(err)?;
    }
    sync_dir(root).map_err(err)
}

fn previous(root: &Path, id: &str, current: &Manifest) -> Option<(PathBuf, Manifest)> {
    let target: PathBuf = read_json(&root.join(MANAGED).join(id).join(&current.sha256).join("previous.json")).ok()?;
    let parts: Vec<_> = target.iter().collect();
    if parts.len() != 4
        || parts[0] != MANAGED
        || parts[1] != id
        || parts[3] != id
        || parts[2] == current.sha256.as_str()
        || !root.join(&target).join("theme.lua").is_file()
    {
        return None;
    }
    let manifest: Manifest = read_json(&root.join(&target).parent()?.join("manifest.json")).ok()?;
    if manifest.check().is_err() || manifest.id != id || parts[2] != manifest.sha256.as_str() {
        return None;
    }
    Some((target, manifest))
}

pub fn inventory(root: &Path, catalog: &Catalog) -> Value {
    let themes: Vec<_> = theme::themes(root)
        .iter()
        .map(|id| {
            let label = theme::label(root, id);
            if let Some((_, manifest)) = managed(root, id) {
                json!({"id":id,"label":label,"source":"managed","version":manifest.version,"sha256":manifest.sha256,
            "can_rollback": previous(root,id,&manifest).is_some()})
            } else {
                json!({"id":id,"label":label,"source":if id == "stock" {"bundled"} else {"local"}})
            }
        })
        .collect();
    let active = catalog.active_id();
    let mut inventory =
        json!({"protocol":1,"chunk_size":CHUNK,"active":if active.is_empty() {"stock"} else {&active},"themes":themes});
    if let Ok(failure) = read_json::<Value>(&root.join(MANAGED).join("failure.json")) {
        inventory["last_failure"] = failure;
    }
    inventory
}

pub fn device_inventory(catalog: &Catalog) -> Value {
    inventory(Path::new(theme::INSTALLED), catalog)
}

/// Drops the last failure from the inventory; true if there was one.
pub(super) fn forget_failure(root: &Path) -> bool {
    fs::remove_file(root.join(MANAGED).join("failure.json")).is_ok()
}

/// A number that changes with the inventory (FNV-1a of it): controllers read the inventory again when it does.
pub fn inventory_revision(catalog: &Catalog) -> u32 {
    revision(&device_inventory(catalog))
}

fn revision(inventory: &Value) -> u32 {
    inventory.to_string().bytes().fold(0x811c_9dc5u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193))
}

fn signature(manifest: &str, signature: &str, public_key: &[u8]) -> Result<Manifest, String> {
    if manifest.len() > 4096 || signature.len() > 128 {
        return Err("signed manifest is too large".into());
    }
    let bytes = STANDARD.decode(manifest).map_err(err)?;
    let signature = STANDARD.decode(signature).map_err(err)?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, public_key)
        .verify(&bytes, &signature)
        .map_err(|_| "invalid manifest signature".to_string())?;
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(err)?;
    manifest.check()?;
    Ok(manifest)
}

/// Extracts exactly the signed number of file bytes, with independent
/// limits on entries, decompression, and paths. No archive metadata is
/// used for ownership, permissions, links, or timestamps.
fn unpack(package: &Path, dest: &Path, manifest: &Manifest) -> Result<(), String> {
    let gz = flate2::read::GzDecoder::new(File::open(package).map_err(err)?);
    // Each member has a header and at most 511 bytes of padding.
    // Each member's header and padding, the end blocks, and the zeros that
    // pad a tar to its 10 KiB record (Python's tarfile writes them).
    let mut archive = tar::Archive::new(gz.take(UNPACKED_LIMIT + (FILE_LIMIT as u64 + 4) * 1024 + 10 * 1024));
    let mut seen = HashSet::new();
    let mut total = 0u64;
    for entry in archive.entries().map_err(err)?.raw(true) {
        let mut entry = entry.map_err(err)?;
        let raw = entry.path_bytes();
        let path = std::str::from_utf8(&raw).map_err(err)?.trim_end_matches('/');
        if path.is_empty()
            || path.len() > 200
            || path.split('/').any(|p| {
                p.is_empty()
                    || p == "."
                    || p == ".."
                    || p.starts_with('.')
                    || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
            })
        {
            return Err("unsafe archive member path".into());
        }
        if seen.len() == FILE_LIMIT || !seen.insert(path.to_string()) {
            return Err("duplicate or too many archive members".into());
        }
        if entry.header().as_ustar().is_none() {
            return Err("expected ustar archive".into());
        }
        let target = dest.join(path);
        let size = entry.size();
        if entry.header().entry_type().is_dir() && size == 0 {
            fs::create_dir_all(&target).map_err(err)?;
        } else if entry.header().entry_type().is_file() {
            total = total.checked_add(size).filter(|n| *n <= manifest.unpacked_size).ok_or("unpacked size limit")?;
            fs::create_dir_all(target.parent().unwrap()).map_err(err)?;
            let mut file = OpenOptions::new().create_new(true).write(true).open(&target).map_err(err)?;
            if io::copy(&mut entry, &mut file).map_err(err)? != size {
                return Err("truncated archive member".into());
            }
            file.sync_all().map_err(err)?;
        } else {
            return Err("archive members must be regular files or directories".into());
        }
    }
    // Read through gzip's footer (CRC and length are verified by the decoder).
    let mut decoded = archive.into_inner();
    io::copy(&mut decoded, &mut io::sink()).map_err(err)?;
    if decoded.limit() == 0 || total != manifest.unpacked_size || !dest.join("theme.lua").is_file() {
        return Err("unpacked size mismatch or missing theme.lua".into());
    }
    sync_tree(dest).map_err(err)
}

fn sync_tree(root: &Path) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sync_tree(&entry.path())?;
        }
    }
    sync_dir(root)
}

/// A single durable transfer at a time, using a private scratch location.
pub struct Installer {
    root: PathBuf,
    work: PathBuf,
    key: Vec<u8>,
    validate: fn(&Path) -> Result<(), String>,
}

impl Installer {
    pub fn device() -> Self {
        Self::new(
            Path::new(theme::INSTALLED),
            STANDARD.decode(RELEASE_KEY.trim()).unwrap_or_default(),
            validate_runtime,
        )
    }

    fn new(root: &Path, key: Vec<u8>, validate: fn(&Path) -> Result<(), String>) -> Self {
        Self { root: root.into(), work: root.join(MANAGED), key, validate }
    }

    fn session(&self) -> Result<Session, String> {
        read_json(&self.work.join(SESSION))
    }
    fn save(&self, s: &Session) -> Result<(), String> {
        atomic_json(&self.work.join(SESSION), s)?;
        if s.state != "receiving" {
            self.archive(s)?;
        }
        Ok(())
    }

    fn archived(&self, job: &str) -> PathBuf {
        self.work.join(".finished").join(format!("{job}.json"))
    }

    fn archive(&self, s: &Session) -> Result<(), String> {
        let path = self.archived(&s.job);
        if path.exists() {
            return Ok(());
        }
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir).map_err(err)?;
        let mut receipts: Vec<_> = fs::read_dir(dir)
            .map_err(err)?
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
            .collect();
        if receipts.len() >= RECEIPT_LIMIT {
            receipts.sort_by_key(|e| e.metadata().and_then(|m| m.modified()).ok());
            fs::remove_file(receipts[0].path()).map_err(err)?;
        }
        atomic_json(&path, s)?;
        sync_dir(&self.work).map_err(err)
    }
    fn package(&self) -> PathBuf {
        self.work.join("download.tgz")
    }
    fn clear_transfer(&self) -> Result<(), String> {
        for result in [fs::remove_file(self.package()), fs::remove_dir_all(self.work.join(".stage"))] {
            if let Err(e) = result {
                if e.kind() != io::ErrorKind::NotFound {
                    return Err(err(e));
                }
            }
        }
        sync_dir(&self.work).map_err(err)
    }

    /// Whether the receiving transfer has had no chunk for ABANDONED.
    fn abandoned(&self) -> bool {
        let last = fs::metadata(self.package()).or_else(|_| fs::metadata(self.work.join(SESSION)));
        last.and_then(|m| m.modified()).ok().and_then(|time| time.elapsed().ok()).is_some_and(|idle| idle >= ABANDONED)
    }

    fn offset(&self) -> u64 {
        fs::metadata(self.package()).map_or(0, |m| m.len())
    }
    fn report(&self, s: &Session) -> Value {
        let mut out = json!({"job":s.job,"state":s.state,"id":s.manifest.id,"sha256":s.manifest.sha256});
        if s.state == "receiving" {
            out["offset"] = json!(self.offset());
        }
        out
    }

    fn free_id(&self, id: &str) -> Result<(), String> {
        match fs::symlink_metadata(self.root.join(id)) {
            Ok(_) if managed(&self.root, id).is_none() => Err("theme ID belongs to a local theme".into()),
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(err(e)),
        }
    }

    pub fn request(&self, request: &Value, catalog: &Catalog) -> Value {
        let job = request["job"].as_str().unwrap_or_default();
        let answer = if !valid_job(job) { Err("invalid job ID".into()) } else { self.handle(request, job, catalog) };
        answer.unwrap_or_else(|error| json!({"job":job,"state":"error","error":error}))
    }

    fn handle(&self, r: &Value, job: &str, catalog: &Catalog) -> Result<Value, String> {
        if !self.root.is_dir() {
            return Err("themes scratch directory unavailable".into());
        }
        if !self.work.is_dir() {
            fs::create_dir(&self.work).map_err(err)?;
            sync_dir(&self.root).map_err(err)?;
        }
        let op = r["op"].as_str().unwrap_or_default();
        if op == "begin" {
            let signed = r["manifest"].as_str().ok_or("missing manifest")?;
            let sig = r["signature"].as_str().ok_or("missing signature")?;
            let manifest = signature(signed, sig, &self.key)?;
            if let Ok(s) = read_json::<Session>(&self.archived(job)) {
                if s.manifest != manifest {
                    return Err("job already has a different package".into());
                }
                return Ok(self.report(&s));
            }
            self.free_id(&manifest.id)?;
            if let Ok(s) = self.session() {
                let mut s = self.reconcile(s)?;
                if s.job == job {
                    if s.manifest != manifest {
                        return Err("job already has a different package".into());
                    }
                    return Ok(self.report(&self.reconcile(s)?));
                }
                if s.state == "receiving" {
                    if !self.abandoned() {
                        return Err("another job is receiving".into());
                    }
                    s.state = "cancelled".into();
                    self.save(&s)?;
                    self.clear_transfer()?;
                }
                self.archive(&s)?;
            }
            // A committed identical digest needs no more data.
            let state = if managed(&self.root, &manifest.id).is_some_and(|(_, m)| m == manifest) {
                "installed"
            } else {
                self.clear_transfer()?;
                require_space(&self.work, manifest.size + manifest.unpacked_size + DISK_RESERVE)?;
                self.check_capacity(&manifest)?;
                File::create(self.package()).and_then(|f| f.sync_all()).map_err(err)?;
                "receiving"
            };
            let s = Session {
                job: job.into(),
                manifest,
                signed: signed.into(),
                signature: sig.into(),
                state: state.into(),
            };
            self.save(&s)?;
            return Ok(self.report(&s));
        }
        if ["activate", "rollback", "remove"].contains(&op) {
            return self.manage(r, job, op, catalog);
        }
        if op == "status" {
            if let Ok(receipt) = read_json::<ManageJob>(&self.receipt(job)) {
                // Status only reports: an unfinished command runs again only
                // when its client repeats it.
                if !receipt.complete {
                    return Err(format!("{} not finished; repeat it with the same job", receipt.op));
                }
                return self.apply_manage(job, receipt, catalog);
            }
        }
        if ["status", "finish", "chunk", "cancel"].contains(&op) {
            if let Ok(s) = read_json::<Session>(&self.archived(job)) {
                return Ok(self.report(&s));
            }
        }
        let session = self.session();
        if op == "cancel" && !session.as_ref().is_ok_and(|s| s.job == job) {
            return Ok(json!({"job":job,"state":"cancelled"}));
        }
        let mut s = session.map_err(|_| "unknown job")?;
        if s.job != job {
            return Err("unknown job".into());
        }
        s = self.reconcile(s)?;
        if op == "status"
            || (["finish", "chunk", "cancel"].contains(&op) && s.state == "installed")
            || (op == "cancel" && s.state == "cancelled")
        {
            if s.state != "receiving" {
                self.archive(&s)?;
            }
            return Ok(self.report(&s));
        }
        if s.state != "receiving" {
            return Err("job is no longer receiving".into());
        }
        match op {
            "chunk" => {
                let offset = r["offset"].as_u64().ok_or("invalid chunk offset")?;
                let encoded = r["data"].as_str().ok_or("missing chunk data")?;
                if encoded.len() > CHUNK.div_ceil(3) * 4 {
                    return Err("chunk too large".into());
                }
                let bytes = STANDARD.decode(encoded).map_err(err)?;
                if bytes.is_empty()
                    || bytes.len() > CHUNK
                    || offset.checked_add(bytes.len() as u64).is_none_or(|end| end > s.manifest.size)
                {
                    return Err("chunk beyond package limits".into());
                }
                let mut file = OpenOptions::new().read(true).write(true).open(self.package()).map_err(err)?;
                let have = file.metadata().map_err(err)?.len();
                if offset < have && offset + bytes.len() as u64 <= have {
                    let mut old = vec![0; bytes.len()];
                    file.seek(SeekFrom::Start(offset)).and_then(|_| file.read_exact(&mut old)).map_err(err)?;
                    if bytes != old {
                        return Err("duplicate chunk has different bytes".into());
                    }
                } else if offset == have {
                    file.seek(SeekFrom::End(0))
                        .and_then(|_| file.write_all(&bytes))
                        .and_then(|_| file.sync_all())
                        .map_err(err)?;
                } else {
                    return Err("chunk offset mismatch".into());
                }
            }
            "finish" => {
                // Recheck signature and complete file after a service restart.
                if signature(&s.signed, &s.signature, &self.key)? != s.manifest {
                    return Err("session manifest mismatch".into());
                }
                if self.offset() != s.manifest.size {
                    return Err("package incomplete".into());
                }
                if digest(File::open(self.package()).map_err(err)?)? != s.manifest.sha256 {
                    // Keep the same signed job but restart its byte stream.
                    File::create(self.package()).and_then(|f| f.sync_all()).map_err(err)?;
                    return Err("package hash mismatch; retry from offset zero".into());
                }
                self.commit(&s.manifest, catalog)?;
                s.state = "installed".into();
                self.save(&s)?;
                let _ = fs::remove_file(self.package());
            }
            "cancel" => {
                s.state = "cancelled".into();
                self.save(&s)?;
                self.clear_transfer()?;
            }
            _ => return Err("unknown operation".into()),
        }
        Ok(self.report(&s))
    }

    fn reconcile(&self, mut s: Session) -> Result<Session, String> {
        if s.state == "receiving" && managed(&self.root, &s.manifest.id).is_some_and(|(_, m)| m == s.manifest) {
            s.state = "installed".into();
            self.save(&s)?;
        }
        Ok(s)
    }

    fn switch(&self, id: &str, target: &Path) -> Result<(), String> {
        let tmp = self.work.join(".switch");
        let _ = fs::remove_file(&tmp);
        std::os::unix::fs::symlink(target, &tmp).map_err(err)?;
        fs::rename(&tmp, self.root.join(id)).map_err(err)?;
        sync_dir(&self.root).map_err(err)?;
        sync_dir(&self.work).map_err(err)
    }

    fn check_capacity(&self, m: &Manifest) -> Result<(), String> {
        if !self.work.join(&m.id).join(&m.sha256).exists() {
            let mut total = m.unpacked_size;
            let mut count = 1;
            for entry in fs::read_dir(&self.work).map_err(err)? {
                let entry = entry.map_err(err)?;
                if !entry.file_type().map_err(err)?.is_dir() || !entry.file_name().to_str().is_some_and(theme::theme_id)
                {
                    continue;
                }
                for version in fs::read_dir(entry.path()).map_err(err)? {
                    let version = version.map_err(err)?;
                    if let Ok(saved) = read_json::<Manifest>(&version.path().join("manifest.json")) {
                        total = total.saturating_add(saved.unpacked_size);
                        count += 1;
                    }
                }
            }
            if total > MANAGED_LIMIT || count > VERSION_LIMIT {
                return Err("managed theme storage is full; remove an unused theme first".into());
            }
        }
        Ok(())
    }

    fn commit(&self, m: &Manifest, catalog: &Catalog) -> Result<(), String> {
        self.free_id(&m.id)?;
        let staging = self.work.join(".stage");
        if staging.exists() {
            fs::remove_dir_all(&staging).map_err(err)?;
        }
        let versions = self.work.join(&m.id);
        let target = versions.join(&m.sha256);
        self.check_capacity(m)?;
        require_space(&self.work, m.unpacked_size + DISK_RESERVE)?;
        let dest = staging.join(&m.id);
        fs::create_dir_all(&dest).map_err(err)?;
        unpack(&self.package(), &dest, m)?;
        // A revision keeps the shared modules it was validated with: the
        // firmware's own copy, which setup replaces on every update, or the
        // user's common folder on a unit set up before there was one.
        let firmware = self.root.parent().map(|dir| dir.join(FIRMWARE_COMMON)).filter(|dir| dir.is_dir());
        let common = firmware.unwrap_or_else(|| self.root.join("common"));
        if common.is_dir() {
            fs::create_dir(staging.join("common")).map_err(err)?;
            let mut modules = 0;
            for entry in fs::read_dir(&common).map_err(err)? {
                let entry = entry.map_err(err)?;
                let name = entry.file_name();
                let is_module =
                    name.to_str().is_some_and(|n| n.ends_with(".lua") && theme::theme_id(&n[..n.len() - 4]));
                if is_module && fs::symlink_metadata(entry.path()).is_ok_and(|m| m.is_file() && m.len() <= 256 * 1024) {
                    modules += 1;
                    if modules > 64 {
                        return Err("too many shared theme modules".into());
                    }
                    fs::copy(entry.path(), staging.join("common").join(&name)).map_err(err)?;
                }
            }
        }
        (self.validate)(&dest)?;
        fs::create_dir_all(&versions).map_err(err)?;
        if !target.exists() {
            let ready = staging.join(".ready");
            fs::create_dir(&ready).map_err(err)?;
            fs::rename(&dest, ready.join(&m.id)).map_err(err)?;
            if staging.join("common").is_dir() {
                fs::rename(staging.join("common"), ready.join("common")).map_err(err)?;
                for entry in fs::read_dir(ready.join("common")).map_err(err)? {
                    File::open(entry.map_err(err)?.path()).and_then(|f| f.sync_all()).map_err(err)?;
                }
            }
            atomic_json(&ready.join("manifest.json"), m)?;
            sync_tree(&ready).map_err(err)?;
            fs::rename(&ready, &target).map_err(err)?;
            sync_dir(&versions).map_err(err)?;
            sync_dir(&self.work).map_err(err)?;
        } else {
            let existing: Manifest = read_json(&target.join("manifest.json"))?;
            if existing != *m {
                return Err("version identity collision".into());
            }
        }
        let link = Path::new(MANAGED).join(&m.id).join(&m.sha256).join(&m.id);
        if let Some((previous, _)) = managed(&self.root, &m.id) {
            if previous != link {
                atomic_json(&target.join("previous.json"), &previous)?;
            }
        }
        self.free_id(&m.id)?;
        self.switch(&m.id, &link)?;
        self.prune(&m.id);
        if catalog.active_id() == m.id {
            if let Err(e) = catalog.pick_id(&m.id) {
                crate::logf!("theme: could not reload installed revision: {e}");
            }
        }
        let _ = fs::remove_dir_all(staging);
        Ok(())
    }

    /// Keeps a managed theme's live revision and the one it rolls back to;
    /// older revisions would only use up the managed storage limit.
    fn prune(&self, id: &str) {
        let Some((_, live)) = managed(&self.root, id) else {
            return;
        };
        let kept = previous(&self.root, id, &live).map(|(_, m)| m.sha256);
        let versions = self.work.join(id);
        let Ok(entries) = fs::read_dir(&versions) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name == live.sha256 || kept.as_deref() == Some(name) || !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            if let Err(e) = fs::remove_dir_all(entry.path()) {
                crate::logf!("theme: cannot prune revision {id}/{name}: {e}");
            }
        }
        let _ = sync_dir(&versions);
    }

    /// The renderer reports load/draw failure for a pinned managed revision.
    /// A stale report must not undo a newer selection or install.
    pub fn recover(&self, catalog: &Catalog) -> bool {
        let path = Path::new(super::settings_ui::DIR).join("theme.failure");
        self.recover_notice(catalog, &path, |id| {
            catalog.recovering.store(true, std::sync::atomic::Ordering::SeqCst);
            activate(catalog, id)
        })
    }

    fn recover_notice(&self, catalog: &Catalog, path: &Path, select: impl Fn(&str) -> Result<(), String>) -> bool {
        let Ok(event) = read_json::<Value>(path) else {
            return false;
        };
        let Some(id) = event["id"].as_str() else {
            return false;
        };
        let Some(hash) = event["sha256"].as_str() else {
            return false;
        };
        if catalog.active_id().is_empty() {
            return false;
        }
        // The active ID and digest must still match this revision.
        if catalog.active_id() != id {
            let _ = fs::remove_file(path);
            return false;
        }
        let Some((_, m)) = managed(&self.root, id) else {
            let _ = fs::remove_file(path);
            return false;
        };
        if m.sha256 != hash {
            let _ = fs::remove_file(path);
            return false;
        }
        let version = self.work.join(id).join(hash);
        if let Err(e) = atomic_json(&version.join("failed.json"), &event) {
            crate::logf!("theme: cannot mark failed managed revision: {e}");
            return false;
        }
        let alternate = previous(&self.root, id, &m)
            .filter(|(_, previous)| !self.work.join(id).join(&previous.sha256).join("failed.json").exists());
        let (recovered, action) = if let Some((target, _)) = alternate {
            // The live pointer is the commit point. Reload it if possible;
            // the guard and renderer also recognize the new pinned revision.
            let switched = self.switch(id, &target);
            if switched.is_ok() {
                if let Err(e) = select(id) {
                    crate::logf!("theme: could not request rolled-back revision reload: {e}");
                }
            }
            (switched, "rolled_back")
        } else {
            (select("stock"), "stock")
        };
        let error: String = event["error"].as_str().unwrap_or("runtime failure").chars().take(512).collect();
        let status = json!({"id":id,"sha256":hash,"error":error,"action":if recovered.is_ok() {action} else {"error"}});
        let stored = atomic_json(&self.work.join("failure.json"), &status);
        if let Err(e) = &stored {
            crate::logf!("theme: could not record failure: {e}");
        }
        crate::logf!("theme: managed revision {id}/{hash} failed: recovery {recovered:?}");
        if recovered.is_ok() && stored.is_ok() && read_json::<Value>(path).is_ok_and(|current| current == event) {
            let _ = fs::remove_file(path);
        }
        true
    }

    fn receipt(&self, job: &str) -> PathBuf {
        self.work.join(".receipts").join(format!("{job}.json"))
    }

    fn manage(&self, r: &Value, job: &str, op: &str, catalog: &Catalog) -> Result<Value, String> {
        let id = r["id"].as_str().ok_or("missing theme ID")?;
        if let Ok(receipt) = read_json::<ManageJob>(&self.receipt(job)) {
            if receipt.op != op || receipt.id != id {
                return Err("job already has a different command".into());
            }
            return self.apply_manage(job, receipt, catalog);
        }
        let (before, m) = if op == "activate" {
            if !theme::themes(&self.root).iter().any(|name| name == id) {
                return Err("unknown theme ID".into());
            }
            let manifest = managed(&self.root, id).map(|(_, m)| m);
            (manifest.as_ref().map_or(String::new(), |m| m.sha256.clone()), manifest)
        } else if op == "remove" && local(&self.root, id) {
            (String::new(), None)
        } else {
            let (_, manifest) = managed(&self.root, id).ok_or("not a managed theme")?;
            (manifest.sha256.clone(), Some(manifest))
        };
        let sha256 = match op {
            "remove" if catalog.active_id() == id => return Err("select another theme before removing this one".into()),
            "rollback" => {
                previous(&self.root, id, m.as_ref().unwrap()).ok_or("no previous installed version")?.1.sha256
            }
            _ => before.clone(),
        };
        let dir = self.receipt(job);
        let dir = dir.parent().unwrap();
        fs::create_dir_all(dir).map_err(err)?;
        let mut receipts: Vec<_> = fs::read_dir(dir)
            .map_err(err)?
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
            .collect();
        if receipts.len() >= RECEIPT_LIMIT {
            receipts.sort_by_key(|e| e.metadata().and_then(|m| m.modified()).ok());
            if let Some(old) = receipts.iter().find(|e| read_json::<ManageJob>(&e.path()).is_ok_and(|j| j.complete)) {
                fs::remove_file(old.path()).map_err(err)?;
            } else {
                return Err("too many pending management jobs".into());
            }
        }
        let receipt = ManageJob { op: op.into(), id: id.into(), before, sha256, complete: false };
        atomic_json(&self.receipt(job), &receipt)?;
        sync_dir(&self.work).map_err(err)?;
        self.apply_manage(job, receipt, catalog)
    }

    fn apply_manage(&self, job: &str, mut receipt: ManageJob, catalog: &Catalog) -> Result<Value, String> {
        let id = &receipt.id;
        let state = match receipt.op.as_str() {
            "activate" => "active",
            "rollback" => "rolled_back",
            "remove" => "removed",
            _ => return Err("unknown management command".into()),
        };
        if !receipt.complete {
            let current = managed(&self.root, id).map(|(_, m)| m.sha256);
            match receipt.op.as_str() {
                "activate" => {
                    if current.as_deref().unwrap_or_default() != receipt.sha256
                        || !theme::themes(&self.root).iter().any(|name| name == id)
                    {
                        return Err("theme changed since activation request".into());
                    }
                    activate(catalog, id)?;
                }
                "rollback" => {
                    if current.as_deref() != Some(&receipt.sha256) {
                        if current.as_deref() != Some(&receipt.before) {
                            return Err("theme changed since rollback request".into());
                        }
                        let target = Path::new(MANAGED).join(id).join(&receipt.sha256).join(id);
                        let manifest: Manifest =
                            read_json(&self.root.join(&target).parent().unwrap().join("manifest.json"))?;
                        manifest.check()?;
                        if manifest.id != *id
                            || manifest.sha256 != receipt.sha256
                            || !self.root.join(&target).join("theme.lua").is_file()
                        {
                            return Err("invalid previous revision".into());
                        }
                        self.switch(id, &target)?;
                    }
                    if catalog.active_id() == *id {
                        catalog.pick_id(id)?;
                    }
                }
                "remove" => {
                    if catalog.active_id() == *id {
                        return Err("select another theme before removing this one".into());
                    }
                    if current.as_deref() == Some(&receipt.before) {
                        fs::remove_file(self.root.join(id)).map_err(err)?;
                        sync_dir(&self.root).map_err(err)?;
                    } else if receipt.before.is_empty()
                        && current.is_none()
                        && fs::symlink_metadata(self.root.join(id)).is_ok()
                    {
                        // Checked as a local theme when requested; a removal
                        // cut short may have taken its theme.lua already.
                        remove_local(&self.root, id)?;
                    } else if fs::symlink_metadata(self.root.join(id)).is_ok() {
                        return Err("theme changed since removal request".into());
                    }
                    if self.work.join(id).exists() {
                        fs::remove_dir_all(self.work.join(id)).map_err(err)?;
                        sync_dir(&self.work).map_err(err)?;
                    }
                }
                _ => unreachable!(),
            }
            receipt.complete = true;
            atomic_json(&self.receipt(job), &receipt)?;
        }
        let mut response = json!({"job":job,"state":state,"id":id});
        if !receipt.sha256.is_empty() {
            response["sha256"] = json!(receipt.sha256);
        }
        Ok(response)
    }
}

fn activate(catalog: &Catalog, id: &str) -> Result<(), String> {
    catalog.pick_id(id)?;
    // The settings worker writes the chosen state asynchronously.
    let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while catalog.active_id() != id && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if catalog.active_id() == id {
        Ok(())
    } else {
        Err("theme activation not confirmed".into())
    }
}

/// The validator's exit status when the theme library is missing or has no
/// validator, as on a unit whose nestlocal is newer than its library.
pub const NO_VALIDATOR: i32 = 3;

/// Uses the production theme host rather than linking a second Lua engine
/// into nestlocal. A unit missing the updated library cannot validate.
fn validate_runtime(path: &Path) -> Result<(), String> {
    use std::process::{Command, Stdio};
    // The running executable, even once its file is replaced on disk, where
    // current_exe names a path that no longer exists.
    let program = if cfg!(target_os = "linux") {
        PathBuf::from("/proc/self/exe")
    } else {
        std::env::current_exe().map_err(err)?
    };
    let mut child = Command::new(program)
        .arg("--validate-theme")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(err)?;
    wait_validator(&mut child, std::time::Duration::from_secs(10))
}

/// The helper is reaped on completion or killed and reaped on any wait
/// failure. Its wall budget includes decoding, Lua execution and drawing.
fn wait_validator(child: &mut std::process::Child, budget: std::time::Duration) -> Result<(), String> {
    let until = std::time::Instant::now() + budget;
    loop {
        let failure = match child.try_wait() {
            Ok(Some(status)) => {
                return match status.code() {
                    Some(0) => Ok(()),
                    Some(NO_VALIDATOR) => Err("theme validation library unavailable".into()),
                    _ => Err("theme failed runtime validation".into()),
                };
            }
            Err(error) => Some(err(error)),
            Ok(None) if std::time::Instant::now() >= until => Some("theme runtime validation timed out".into()),
            Ok(None) => None,
        };
        if let Some(failure) = failure {
            let _ = child.kill();
            let _ = child.wait();
            return Err(failure);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Private subprocess entry point, returning its exit status: 0 for a valid
/// theme, NO_VALIDATOR without the library's validator, 1 otherwise. The
/// validator shares no mutable address space with the always-running
/// thermostat service.
pub fn validate_child(path: &Path) -> i32 {
    let limit = libc::rlimit { rlim_cur: 96 * 1024 * 1024, rlim_max: 96 * 1024 * 1024 };
    if unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) } != 0 {
        return 1;
    }
    #[cfg(target_os = "linux")]
    let _ = fs::write("/proc/self/oom_score_adj", b"1000");
    use std::ffi::{c_char, c_void, CString};
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return 1;
    };
    unsafe {
        let library = libc::dlopen(
            c"/media/scratch/.unfr0zen/lib/libnestlocal_theme.so".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL,
        );
        if library.is_null() {
            return NO_VALIDATOR;
        }
        let symbol = libc::dlsym(library, c"nestlocal_theme_validate".as_ptr());
        let status = if symbol.is_null() {
            NO_VALIDATOR
        } else {
            let validate: unsafe extern "C" fn(*const c_char) -> bool = std::mem::transmute::<*mut c_void, _>(symbol);
            if validate(path.as_ptr()) {
                0
            } else {
                1
            }
        };
        libc::dlclose(library);
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_revision_follows_the_inventory() {
        let a = json!({"protocol": 1, "active": "stock", "themes": []});
        let b = json!({"protocol": 1, "active": "dial", "themes": []});
        assert_eq!(revision(&a), revision(&a.clone()));
        assert_ne!(revision(&a), revision(&b));
    }
    use ring::signature::{Ed25519KeyPair, KeyPair};

    const JOB: &str = "00000000-0000-0000-0000-000000000001";
    const JOB2: &str = "00000000-0000-0000-0000-000000000002";
    const JOB3: &str = "00000000-0000-0000-0000-000000000003";
    const JOB4: &str = "00000000-0000-0000-0000-000000000004";

    fn key() -> Ed25519KeyPair {
        Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap()
    }

    fn validator(path: &Path) -> Result<(), String> {
        let lua = fs::read_to_string(path.join("theme.lua")).map_err(err)?;
        if lua.contains("INVALID") {
            Err("invalid Lua".into())
        } else {
            Ok(())
        }
    }

    fn installer(root: &Path) -> Installer {
        Installer::new(root, key().public_key().as_ref().to_vec(), validator)
    }

    fn package(id: &str, version: &str, contents: &[(&str, &[u8])]) -> (Manifest, Vec<u8>) {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut tar = tar::Builder::new(gz);
        for (path, bytes) in contents {
            let mut h = tar::Header::new_ustar();
            h.set_mode(0o644);
            h.set_size(bytes.len() as u64);
            h.set_entry_type(tar::EntryType::Regular);
            tar.append_data(&mut h, path, *bytes).unwrap();
        }
        let bytes = tar.into_inner().unwrap().finish().unwrap();
        (
            Manifest {
                schema: 1,
                id: id.into(),
                version: version.into(),
                api: 1,
                size: bytes.len() as u64,
                sha256: digest(&bytes[..]).unwrap(),
                unpacked_size: contents.iter().map(|(_, b)| b.len() as u64).sum(),
            },
            bytes,
        )
    }

    fn begin(job: &str, m: &Manifest) -> Value {
        let bytes = serde_json::to_vec(m).unwrap();
        json!({"op":"begin","job":job,"manifest":STANDARD.encode(&bytes),"signature":STANDARD.encode(key().sign(&bytes).as_ref())})
    }

    fn chunk(job: &str, offset: usize, data: &[u8]) -> Value {
        json!({"op":"chunk","job":job,"offset":offset,"data":STANDARD.encode(data)})
    }

    fn install(installer: &Installer, catalog: &Catalog, job: &str, m: &Manifest, bytes: &[u8]) -> Value {
        assert_eq!(installer.request(&begin(job, m), catalog)["state"], "receiving");
        for (i, bytes) in bytes.chunks(CHUNK).enumerate() {
            assert_eq!(installer.request(&chunk(job, i * CHUNK, bytes), catalog)["state"], "receiving");
        }
        installer.request(&json!({"op":"finish","job":job}), catalog)
    }

    #[test]
    fn radio_frames_carry_signed_install_and_reject_corruption_without_replacing_local_themes() {
        for (request_size, reply_size) in [(73, 72), (768, 768)] {
            let root = tempfile::tempdir().unwrap();
            let catalog = Catalog::default();
            let service = installer(root.path());
            let local = root.path().join("local");
            fs::create_dir(&local).unwrap();
            fs::write(local.join("theme.lua"), b"name = \"Local\"").unwrap();
            let wire = ThemeWire::default();
            let mut token = 0u32;
            let mut rpc = |request: Value| -> Value {
                token += 1;
                let bytes = serde_json::to_vec(&request).unwrap();
                let mut offset = 0usize;
                for fragment in bytes.chunks(request_size - 8) {
                    let mut packet = vec![1];
                    packet.extend_from_slice(&token.to_le_bytes());
                    packet.extend_from_slice(&(offset as u16).to_le_bytes());
                    offset += fragment.len();
                    packet.push(u8::from(offset == bytes.len()));
                    packet.extend_from_slice(fragment);
                    let reply = wire.exchange_with(&packet, reply_size, |request| {
                        let (tx, rx) = std::sync::mpsc::channel();
                        tx.send(service.request(&request, &catalog)).unwrap();
                        Ok(rx)
                    });
                    assert_eq!(reply[0], 1);
                    assert_eq!(u16::from_le_bytes([reply[5], reply[6]]) as usize, offset);
                    // Lost ACK: retransmitting the last fragment must not run the operation twice.
                    assert_eq!(wire.exchange_with(&packet, reply_size, |_| panic!("duplicate RPC")), reply);
                }
                let mut response = Vec::new();
                loop {
                    let mut poll = vec![2];
                    poll.extend_from_slice(&token.to_le_bytes());
                    poll.extend_from_slice(&(response.len() as u16).to_le_bytes());
                    let page = wire.exchange_with(&poll, reply_size, |_| unreachable!());
                    assert_eq!(page[0], 2);
                    assert_eq!(page[5], 1);
                    assert!(page.len() <= reply_size);
                    assert_eq!(wire.exchange_with(&poll, reply_size, |_| unreachable!()), page);
                    response.extend_from_slice(&page[10..]);
                    if response.len() == u16::from_le_bytes([page[6], page[7]]) as usize {
                        break;
                    }
                }
                serde_json::from_slice(&response).unwrap()
            };
            let (manifest, bytes) = package("market", "1", &[("theme.lua", b"name = \"Market\"")]);
            assert_eq!(rpc(begin(JOB, &manifest))["state"], "receiving");
            let mut corrupt = bytes.clone();
            corrupt[0] ^= 1;
            assert_eq!(rpc(chunk(JOB, 0, &corrupt))["offset"], bytes.len());
            assert_eq!(rpc(json!({"op":"finish","job":JOB}))["state"], "error");
            assert!(!root.path().join("market").exists());
            assert_eq!(rpc(begin(JOB, &manifest))["offset"], 0);
            assert_eq!(rpc(chunk(JOB, 0, &bytes))["offset"], bytes.len());
            assert_eq!(rpc(json!({"op":"finish","job":JOB}))["state"], "installed");
            let (conflict, _) = package("local", "1", &[("theme.lua", b"name = \"Replacement\"")]);
            assert_eq!(rpc(begin(JOB2, &conflict))["state"], "error");
            assert_eq!(fs::read(local.join("theme.lua")).unwrap(), b"name = \"Local\"");
        }
    }

    #[test]
    fn signed_install_is_restartable_and_duplicate_chunks_are_safe() {
        let root = tempfile::tempdir().unwrap();
        let catalog = Catalog::default();
        let (m, bytes) = package("market", "1.0", &[("theme.lua", b"return {\nname = \"Marketplace\",\n}")]);
        let service = installer(root.path());
        let signed = begin(JOB, &m);
        assert_eq!(service.request(&signed, &catalog)["offset"], 0);
        let half = bytes.len() / 2;
        assert_eq!(service.request(&chunk(JOB, 0, &bytes[..half]), &catalog)["offset"], half);
        drop(service);
        let service = installer(root.path());
        assert_eq!(service.request(&signed, &catalog)["offset"], half);
        assert_eq!(service.request(&chunk(JOB, 0, &bytes[..half]), &catalog)["offset"], half);
        assert_eq!(service.request(&chunk(JOB, 0, &[1, 2, 3]), &catalog)["state"], "error");
        assert_eq!(service.request(&chunk(JOB, half + 1, &bytes[half..]), &catalog)["state"], "error");
        assert_eq!(service.request(&chunk(JOB, half, &bytes[half..]), &catalog)["offset"], bytes.len());
        assert!(!root.path().join("market").exists());
        let finish = json!({"op":"finish","job":JOB});
        assert_eq!(service.request(&finish, &catalog)["state"], "installed");
        drop(service);
        let service = installer(root.path());
        assert_eq!(service.request(&finish, &catalog)["state"], "installed");
        assert_eq!(service.request(&signed, &catalog)["state"], "installed");
        let inv = inventory(root.path(), &catalog);
        assert!(inv["themes"]
            .as_array()
            .unwrap()
            .contains(&json!({"id":"market","label":"Marketplace","source":"managed",
            "version":"1.0","sha256":m.sha256,"can_rollback":false})));
        assert_eq!(inv["active"], "stock");
    }

    #[test]
    fn only_signed_and_valid_packages_can_replace_a_live_managed_version() {
        let root = tempfile::tempdir().unwrap();
        let catalog = Catalog::default();
        let service = installer(root.path());
        let (m, bytes) = package("market", "1", &[("theme.lua", b"name = \"First\"")]);
        let mut forged = begin(JOB, &m);
        forged["signature"] = json!(STANDARD.encode([0u8; 64]));
        assert_eq!(service.request(&forged, &catalog)["state"], "error");
        assert_eq!(install(&service, &catalog, JOB, &m, &bytes)["state"], "installed");
        let first = fs::read(root.path().join("market/theme.lua")).unwrap();
        let (m2, bytes2) = package("market", "2", &[("theme.lua", b"INVALID")]);
        assert_eq!(install(&service, &catalog, JOB2, &m2, &bytes2)["state"], "error");
        assert_eq!(fs::read(root.path().join("market/theme.lua")).unwrap(), first);
        assert_eq!(service.request(&json!({"op":"cancel","job":JOB2}), &catalog)["state"], "cancelled");
        let (m3, mut bytes3) = package("market", "3", &[("theme.lua", b"valid")]);
        bytes3[0] ^= 1;
        assert_eq!(install(&service, &catalog, JOB3, &m3, &bytes3)["state"], "error");
        assert_eq!(fs::read(root.path().join("market/theme.lua")).unwrap(), first);
        assert_eq!(service.request(&begin(JOB3, &m3), &catalog)["offset"], 0);
        bytes3[0] ^= 1;
        assert_eq!(install(&service, &catalog, JOB3, &m3, &bytes3)["state"], "installed");
    }

    #[test]
    fn failed_staged_preflight_preserves_the_active_version_and_rollback_history() {
        // Renderer tests exercise real Lua and media decoding. Here the
        // injected validator simulates their rejection at the installer's
        // staging boundary, after successful signature and byte checks.
        fn preflight(path: &Path) -> Result<(), String> {
            assert_eq!(path.file_name().unwrap(), "market");
            assert_eq!(path.parent().unwrap().file_name().unwrap(), ".stage");
            let lua = fs::read_to_string(path.join("theme.lua")).map_err(err)?;
            if lua.contains("cooling draw") {
                return Err("cooling frame: cooling draw".into());
            }
            if path.join("dial.png").is_file() {
                assert_eq!(fs::read(path.join("dial.png")).unwrap(), b"corrupt PNG");
                return Err("invalid PNG asset".into());
            }
            Ok(())
        }

        let root = tempfile::tempdir().unwrap();
        let catalog = Catalog::default();
        let open = || Installer::new(root.path(), key().public_key().as_ref().to_vec(), preflight);
        let service = open();
        let (first, b1) = package("market", "1", &[("theme.lua", b"name = \"First\"")]);
        let (live, b2) = package("market", "2", &[("theme.lua", b"name = \"Live\"")]);
        assert_eq!(install(&service, &catalog, JOB, &first, &b1)["state"], "installed");
        assert_eq!(install(&service, &catalog, JOB2, &live, &b2)["state"], "installed");
        theme::tests::set(&catalog, vec![("stock".into(), "Stock".into()), ("market".into(), "Live".into())], "market");
        let pointer = fs::read_link(root.path().join("market")).unwrap();
        let assert_live = || {
            assert_eq!(catalog.active_id(), "market");
            assert_eq!(fs::read_link(root.path().join("market")).unwrap(), pointer);
            assert_eq!(managed(root.path(), "market").unwrap().1, live);
            assert_eq!(previous(root.path(), "market", &live).unwrap().1, first);
            assert_eq!(fs::read(root.path().join("market/theme.lua")).unwrap(), b"name = \"Live\"");
        };

        let (broken, bytes) = package(
            "market",
            "3",
            &[(
                "theme.lua",
                b"return {api=1, name='Only heat works', draw=function(gfx,ui) if ui.thermostat.mode=='cool' then error('cooling draw') end end}",
            )],
        );
        let response = install(&service, &catalog, JOB3, &broken, &bytes);
        assert_eq!(response["state"], "error");
        assert_eq!(response["error"], "cooling frame: cooling draw");
        assert_live();
        assert!(!service.work.join("market").join(&broken.sha256).exists());
        assert_eq!(service.request(&json!({"op":"status","job":JOB3}), &catalog)["offset"], bytes.len());
        drop(service);

        // A service restart neither commits the failed staged tree nor
        // rewrites the rollback pointer: finish can be attempted again.
        let service = open();
        let response = service.request(&json!({"op":"finish","job":JOB3}), &catalog);
        assert_eq!(response["error"], "cooling frame: cooling draw");
        assert_live();
        assert_eq!(service.request(&json!({"op":"cancel","job":JOB3}), &catalog)["state"], "cancelled");
        assert!(!service.work.join(".stage").exists());
        assert!(!service.package().exists());

        let (invalid_asset, bytes) = package(
            "market",
            "4",
            &[
                ("theme.lua", b"return {api=1, name='Image', draw=function(gfx) gfx:image('dial.png',0,0,10,10) end}"),
                ("dial.png", b"corrupt PNG"),
            ],
        );
        let response = install(&service, &catalog, JOB4, &invalid_asset, &bytes);
        assert_eq!(response["state"], "error");
        assert_eq!(response["error"], "invalid PNG asset");
        assert_live();
        assert!(!service.work.join("market").join(&invalid_asset.sha256).exists());
        assert_eq!(service.request(&json!({"op":"cancel","job":JOB4}), &catalog)["state"], "cancelled");
        assert!(!service.work.join(".stage").exists());
        assert_live();
    }

    #[test]
    fn child_validation_status_and_timeout_are_bounded_and_reaped() {
        use std::process::Command;
        use std::time::Duration;

        for (code, expected) in [
            (0, Ok(())),
            (1, Err("theme failed runtime validation")),
            (NO_VALIDATOR, Err("theme validation library unavailable")),
        ] {
            let mut child = Command::new("/bin/sh").args(["-c", &format!("exit {code}")]).spawn().unwrap();
            let result = wait_validator(&mut child, Duration::from_secs(2));
            assert_eq!(result, expected.map_err(String::from), "exit {code}");
            assert_eq!(child.try_wait().unwrap().unwrap().code(), Some(code));
        }
        let mut child = Command::new("/bin/sleep").arg("5").spawn().unwrap();
        assert_eq!(
            wait_validator(&mut child, Duration::from_millis(1)).unwrap_err(),
            "theme runtime validation timed out"
        );
        assert!(!child.try_wait().unwrap().unwrap().success());
    }

    #[test]
    fn rollback_and_remove_are_idempotent_across_restart() {
        let root = tempfile::tempdir().unwrap();
        let catalog = Catalog::default();
        let service = installer(root.path());
        let (m1, b1) = package("market", "1", &[("theme.lua", b"name = \"First\"")]);
        let (m2, b2) = package("market", "2", &[("theme.lua", b"name = \"Second\"")]);
        assert_eq!(install(&service, &catalog, JOB, &m1, &b1)["state"], "installed");
        assert_eq!(install(&service, &catalog, JOB2, &m2, &b2)["state"], "installed");
        let rollback = json!({"op":"rollback","job":JOB3,"id":"market"});
        assert_eq!(service.request(&rollback, &catalog)["sha256"], m1.sha256);
        drop(service);
        let service = installer(root.path());
        assert_eq!(service.request(&rollback, &catalog)["sha256"], m1.sha256);
        let status = service.request(&json!({"op":"status","job":JOB3}), &catalog);
        assert_eq!(status["state"], "rolled_back");
        let remove = json!({"op":"remove","job":JOB4,"id":"market"});
        assert_eq!(service.request(&remove, &catalog)["state"], "removed");
        assert!(!root.path().join("market").exists());
        drop(service);
        assert_eq!(installer(root.path()).request(&remove, &catalog)["state"], "removed");
    }

    #[test]
    fn revisions_take_the_firmware_shared_modules_over_the_users() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("themes");
        fs::create_dir_all(root.join("common")).unwrap();
        fs::write(root.join("common/color.lua"), b"user's edit").unwrap();
        fs::create_dir(dir.path().join(FIRMWARE_COMMON)).unwrap();
        for (name, body) in [("color.lua", "firmware color"), ("newer.lua", "a module added later")] {
            fs::write(dir.path().join(FIRMWARE_COMMON).join(name), body).unwrap();
        }
        fs::write(dir.path().join(FIRMWARE_COMMON).join("notes.txt"), b"not a module").unwrap();
        let catalog = Catalog::default();
        let service = installer(&root);
        let (m, bytes) = package("market", "1", &[("theme.lua", b"name = \"Market\"")]);
        assert_eq!(install(&service, &catalog, JOB, &m, &bytes)["state"], "installed");
        let common = service.work.join("market").join(&m.sha256).join("common");
        assert_eq!(fs::read(common.join("color.lua")).unwrap(), b"firmware color");
        assert_eq!(fs::read(common.join("newer.lua")).unwrap(), b"a module added later");
        assert!(!common.join("notes.txt").exists());
        assert_eq!(fs::read(root.join("common/color.lua")).unwrap(), b"user's edit");
    }

    #[test]
    fn an_abandoned_transfer_gives_way_to_a_new_job() {
        let root = tempfile::tempdir().unwrap();
        let catalog = Catalog::default();
        let service = installer(root.path());
        let (first, _) = package("market", "1", &[("theme.lua", b"name = \"First\"")]);
        let (second, _) = package("other", "1", &[("theme.lua", b"name = \"Other\"")]);
        assert_eq!(service.request(&begin(JOB, &first), &catalog)["state"], "receiving");
        assert_eq!(service.request(&begin(JOB2, &second), &catalog)["error"], "another job is receiving");
        let stale = std::time::SystemTime::now() - ABANDONED - std::time::Duration::from_secs(60);
        File::options().write(true).open(service.package()).unwrap().set_modified(stale).unwrap();
        assert_eq!(service.request(&begin(JOB2, &second), &catalog)["state"], "receiving");
        // The abandoned job's client, if it ever returns, learns it was cancelled.
        assert_eq!(service.request(&begin(JOB, &first), &catalog)["state"], "cancelled");
    }

    #[test]
    fn status_reports_an_unfinished_command_without_running_it() {
        let root = tempfile::tempdir().unwrap();
        let catalog = Catalog::default();
        let service = installer(root.path());
        let receipt = ManageJob {
            op: "activate".into(),
            id: "stock".into(),
            before: String::new(),
            sha256: String::new(),
            complete: false,
        };
        fs::create_dir_all(service.receipt(JOB).parent().unwrap()).unwrap();
        atomic_json(&service.receipt(JOB), &receipt).unwrap();
        let status = service.request(&json!({"op":"status","job":JOB}), &catalog);
        assert_eq!(status["error"], "activate not finished; repeat it with the same job");
        assert!(!read_json::<ManageJob>(&service.receipt(JOB)).unwrap().complete);
    }

    #[test]
    fn updates_keep_only_the_live_and_rollback_revisions() {
        let root = tempfile::tempdir().unwrap();
        let catalog = Catalog::default();
        let service = installer(root.path());
        let (m1, b1) = package("market", "1", &[("theme.lua", b"name = \"One\"")]);
        let (m2, b2) = package("market", "2", &[("theme.lua", b"name = \"Two\"")]);
        let (m3, b3) = package("market", "3", &[("theme.lua", b"name = \"Three\"")]);
        for (job, m, b) in [(JOB, &m1, &b1), (JOB2, &m2, &b2), (JOB3, &m3, &b3)] {
            assert_eq!(install(&service, &catalog, job, m, b)["state"], "installed");
        }
        let versions = service.work.join("market");
        assert!(!versions.join(&m1.sha256).exists());
        assert!(versions.join(&m2.sha256).exists());
        assert!(versions.join(&m3.sha256).exists());
        assert_eq!(previous(root.path(), "market", &m3).unwrap().1, m2);
    }

    #[test]
    fn local_themes_can_be_removed_but_stock_and_the_active_theme_cannot() {
        let root = tempfile::tempdir().unwrap();
        let catalog = Catalog::default();
        let service = installer(root.path());
        for id in ["custom", "analog", "common"] {
            fs::create_dir(root.path().join(id)).unwrap();
            fs::write(root.path().join(id).join("theme.lua"), b"local").unwrap();
        }
        theme::tests::set(
            &catalog,
            vec![("stock".into(), "Stock".into()), ("analog".into(), "Analog".into())],
            "analog",
        );
        let remove = |job: &str, id: &str| service.request(&json!({"op":"remove","job":job,"id":id}), &catalog);
        assert_eq!(remove(JOB, "stock")["state"], "error");
        assert_eq!(remove(JOB, "common")["state"], "error");
        assert_eq!(remove(JOB, "analog")["state"], "error");
        assert!(root.path().join("analog/theme.lua").is_file());
        assert!(root.path().join("common/theme.lua").is_file());
        assert_eq!(remove(JOB2, "custom")["state"], "removed");
        assert!(!root.path().join("custom").exists());
        assert_eq!(remove(JOB2, "custom")["state"], "removed");

        // A linked theme loses its link; the folder it points to stays.
        let elsewhere = tempfile::tempdir().unwrap();
        fs::write(elsewhere.path().join("theme.lua"), b"linked").unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), root.path().join("linked")).unwrap();
        assert_eq!(remove(JOB3, "linked")["state"], "removed");
        assert!(fs::symlink_metadata(root.path().join("linked")).is_err());
        assert!(elsewhere.path().join("theme.lua").is_file());

        // A shared folder that is not a theme is never removed.
        fs::create_dir(root.path().join("fonts")).unwrap();
        fs::write(root.path().join("fonts/shared.ttf"), b"font").unwrap();
        assert_eq!(remove(JOB, "fonts")["state"], "error");
        assert!(root.path().join("fonts/shared.ttf").is_file());

        // A broken marketplace link lists as local and is deletable too.
        std::os::unix::fs::symlink(".marketplace/broken/0/broken", root.path().join("broken")).unwrap();
        fs::create_dir_all(root.path().join(".marketplace/broken/0/broken")).unwrap();
        fs::write(root.path().join(".marketplace/broken/0/broken/theme.lua"), b"x").unwrap();
        assert_eq!(remove(JOB4, "broken")["state"], "removed");
        assert!(fs::symlink_metadata(root.path().join("broken")).is_err());
    }

    #[test]
    fn preserves_local_and_reserved_ids_and_rejects_unsafe_members() {
        let root = tempfile::tempdir().unwrap();
        let catalog = Catalog::default();
        let service = installer(root.path());
        fs::create_dir(root.path().join("custom")).unwrap();
        fs::write(root.path().join("custom/theme.lua"), b"local").unwrap();
        fs::create_dir(root.path().join("analog")).unwrap();
        fs::write(root.path().join("analog/theme.lua"), b"legacy modified").unwrap();
        for id in ["custom", "stock", "common", "analog"] {
            let (m, _) = package(id, "1", &[("theme.lua", b"valid")]);
            assert_eq!(service.request(&begin(JOB, &m), &catalog)["state"], "error");
        }
        assert_eq!(fs::read(root.path().join("custom/theme.lua")).unwrap(), b"local");
        assert_eq!(fs::read(root.path().join("analog/theme.lua")).unwrap(), b"legacy modified");
        let inventory = inventory(root.path(), &catalog);
        assert_eq!(
            inventory["themes"].as_array().unwrap().iter().find(|t| t["id"] == "analog").unwrap()["source"],
            "local"
        );

        let (m, bytes) = package("market", "1", &[("theme.lua", b"valid"), (".hidden", b"not allowed")]);
        assert_eq!(install(&service, &catalog, JOB, &m, &bytes)["state"], "error");
        assert!(!root.path().join("market").exists());
        assert_eq!(service.request(&json!({"op":"cancel","job":JOB}), &catalog)["state"], "cancelled");
        assert_eq!(service.request(&json!({"op":"cancel","job":JOB}), &catalog)["state"], "cancelled");
        assert_eq!(service.request(&json!({"op":"cancel","job":JOB2}), &catalog)["state"], "cancelled");
    }
    #[test]
    fn recovery_rolls_back_and_does_not_select_a_previously_failed_revision() {
        let root = tempfile::tempdir().unwrap();
        let catalog = Catalog::default();
        let service = installer(root.path());
        let (m1, b1) = package("market", "1", &[("theme.lua", br#"name = "First""#)]);
        let (m2, b2) = package("market", "2", &[("theme.lua", br#"name = "Second""#)]);
        assert_eq!(install(&service, &catalog, JOB, &m1, &b1)["state"], "installed");
        assert_eq!(install(&service, &catalog, JOB2, &m2, &b2)["state"], "installed");
        assert_eq!(service.request(&begin(JOB, &m1), &catalog)["state"], "installed");
        assert_eq!(managed(root.path(), "market").unwrap().1.sha256, m2.sha256);
        let event = root.path().join("failure-notice");
        theme::tests::set(
            &catalog,
            vec![("market".into(), "Market".into()), ("stock".into(), "Stock".into())],
            "market",
        );
        let select = |id: &str| {
            theme::tests::set(&catalog, catalog.offered(), id);
            Ok(())
        };
        atomic_json(&event, &json!({"id":"market","sha256":m2.sha256,"error":"broken frame"})).unwrap();
        assert!(service.recover_notice(&catalog, &event, select));
        assert!(!event.exists());
        assert_eq!(managed(root.path(), "market").unwrap().1.sha256, m1.sha256);
        assert_eq!(inventory(root.path(), &catalog)["last_failure"]["action"], "rolled_back");
        atomic_json(&event, &json!({"id":"market","sha256":m2.sha256,"error":"stale frame"})).unwrap();
        assert!(!service.recover_notice(&catalog, &event, select));
        assert!(!event.exists());
        atomic_json(&event, &json!({"id":"market","sha256":m1.sha256,"error":"also broken"})).unwrap();
        assert!(service.recover_notice(&catalog, &event, select));
        assert_eq!(catalog.active_id(), "stock");
        assert_eq!(inventory(root.path(), &catalog)["last_failure"]["action"], "stock");
        assert!(forget_failure(root.path()));
        assert_eq!(inventory(root.path(), &catalog).get("last_failure"), None);
    }

    #[test]
    fn journal_recognizes_commit_after_install_ack_is_lost() {
        let root = tempfile::tempdir().unwrap();
        let catalog = Catalog::default();
        let service = installer(root.path());
        let (m, bytes) = package("market", "1", &[("theme.lua", b"valid")]);
        assert_eq!(service.request(&begin(JOB, &m), &catalog)["state"], "receiving");
        assert_eq!(service.request(&chunk(JOB, 0, &bytes), &catalog)["offset"], bytes.len());
        // A durable live pointer exists but the transfer's terminal receipt
        // was not written before the service stopped.
        service.commit(&m, &catalog).unwrap();
        drop(service);
        let service = installer(root.path());
        assert_eq!(service.request(&json!({"op":"status","job":JOB}), &catalog)["state"], "installed");
    }
    #[test]
    fn former_bundled_ids_can_be_installed_on_new_devices() {
        let root = tempfile::tempdir().unwrap();
        let catalog = Catalog::default();
        let service = installer(root.path());
        let (m, bytes) = package("analog", "1", &[("theme.lua", b"valid")]);
        assert_eq!(install(&service, &catalog, JOB, &m, &bytes)["state"], "installed");
        assert_eq!(managed(root.path(), "analog").unwrap().1.sha256, m.sha256);
    }
}
