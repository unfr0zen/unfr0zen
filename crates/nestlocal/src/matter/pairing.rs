//! Confirmed pairing forgets controllers before opening a fresh window.
//! Legacy pairing requests replace fabrics only after CommissioningComplete.
use std::io::Write;
use std::num::NonZeroU8;
use std::path::{Path, PathBuf};

use rs_matter::error::{Error, ErrorCode};
use rs_matter::fabric::FabricPersist;
use rs_matter::persist::{KvBlobStoreAccess, FABRIC_KEYS_START};
use rs_matter::sc::pase::CommWindowState;
use rs_matter::Matter;

pub struct Replacement {
    path: PathBuf,
    previous: Option<Vec<NonZeroU8>>,
}

fn io_error(_: impl std::fmt::Debug) -> Error {
    ErrorCode::StdIoError.into()
}

fn committed(kv: &impl KvBlobStoreAccess, index: NonZeroU8) -> Result<bool, Error> {
    kv.access(|store, buf| store.load(FABRIC_KEYS_START + index.get() as u16, buf).map(|data| data.is_some()))
}

/// The fabrics whose credentials are committed.
pub fn committed_fabrics(matter: &Matter<'_>, kv: &impl KvBlobStoreAccess) -> Result<Vec<u8>, Error> {
    let indices: Vec<_> = matter.with_state(|s| s.fabrics.iter().map(|f| f.fab_idx()).collect());
    let mut committed_indices = Vec::new();
    for index in indices {
        if committed(kv, index)? {
            committed_indices.push(index.get());
        }
    }
    Ok(committed_indices)
}

pub fn has_committed_fabrics(matter: &Matter<'_>, kv: &impl KvBlobStoreAccess) -> Result<bool, Error> {
    let indices: Vec<_> = matter.with_state(|s| s.fabrics.iter().map(|f| f.fab_idx()).collect());
    for index in indices {
        if committed(kv, index)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// End local commissioning and return staged settings and fabrics to their committed state.
pub fn revoke(matter: &Matter<'_>, ctx: &impl rs_matter::dm::HandlerContext) -> Result<(), Error> {
    matter.close_comm_window(ctx)?;
    let expiry = matter.with_state(|state| {
        use rs_matter::transport::session::SessionMode;
        // End both the handshake exchange and any PASE session it established.
        state
            .sessions
            .remove_where(|s| matches!(s.get_session_mode(), SessionMode::PlainText | SessionMode::Pase { .. }));
        let expiry = state.failsafe.expire(
            state.fabrics,
            || {},
            ctx.kv(),
            || matter.transport().notify_comm_window_changed(),
            |endpoint, cluster| ctx.notify_cluster_changed(endpoint, cluster),
        )?;
        if let Some(index) = expiry.and_then(|e| e.removed_fabric) {
            state.sessions.remove_where(|s| s.get_local_fabric_idx() == index.get());
        }
        Ok::<_, Error>(expiry)
    })?;
    matter.transport().notify_session_removed();
    if let Some(expiry) = expiry {
        expiry.notify(ctx);
    }
    Ok(())
}

impl Replacement {
    pub fn load(storage: &Path) -> Result<Self, Error> {
        let path = storage.join("pairing-replacement.json");
        let previous = match std::fs::read(&path) {
            // Unreadable, the intent is set aside: every fabric stays.
            Ok(data) => serde_json::from_slice(&data)
                .map_err(|e| {
                    crate::logf!("matter: pairing replacement intent unreadable, keeping every fabric: {e}");
                    if let Err(e) = std::fs::rename(&path, path.with_extension("corrupt")) {
                        crate::logf!("matter: {}: {e}", path.display());
                    }
                })
                .ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(io_error(e)),
        };
        Ok(Self { path, previous })
    }

    pub async fn forget(
        &mut self,
        matter: &Matter<'_>,
        kv: &impl KvBlobStoreAccess,
        notify: &impl rs_matter::dm::AttrChangeNotifier,
    ) -> Result<Vec<NonZeroU8>, Error> {
        matter.close_comm_window(notify)?;
        matter.with_state(|state| state.sessions.remove_where(|_| true));
        matter.transport().notify_session_removed();
        // Let an in-flight commissioning roll back before deleting its baseline.
        // Its fail-safe can otherwise restore credentials from persistent storage.
        while matter.is_icd_busy() {
            async_io::Timer::after(std::time::Duration::from_millis(250)).await;
        }
        let mut removed = Vec::new();
        let indices: Vec<_> = matter.with_state(|state| state.fabrics.iter().map(|f| f.fab_idx()).collect());
        let mut persist = FabricPersist::new(kv);
        for index in indices {
            persist.remove(index)?;
            matter.with_state(|state| state.fabrics.remove(index))?;
            removed.push(index);
        }
        persist.run()?;
        matter.with_state(|state| state.sessions.remove_where(|_| true));
        matter.transport().notify_session_removed();
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_error(e)),
        }
        self.previous = None;
        Ok(removed)
    }

    pub fn begin(&mut self, matter: &Matter<'_>, kv: &impl KvBlobStoreAccess) -> Result<(), Error> {
        // Keep the baseline when a second click reopens an unfinished attempt.
        if self.previous.is_some() {
            return Ok(());
        }
        let indices: Vec<_> = matter.with_state(|s| s.fabrics.iter().map(|f| f.fab_idx()).collect());
        let mut previous = Vec::new();
        for index in indices {
            if committed(kv, index)? {
                previous.push(index);
            }
        }
        let temp = self.path.with_extension("tmp");
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp).map_err(io_error)?;
        file.write_all(&serde_json::to_vec(&previous).map_err(io_error)?).map_err(io_error)?;
        file.sync_all().map_err(io_error)?;
        std::fs::rename(&temp, &self.path).map_err(io_error)?;
        self.previous = Some(previous);
        Ok(())
    }

    pub fn finish(&mut self, matter: &Matter<'_>, kv: &impl KvBlobStoreAccess) -> Result<Vec<NonZeroU8>, Error> {
        let Some(previous) = &self.previous else {
            return Ok(Vec::new());
        };
        if !matches!(matter.comm_window_state(), CommWindowState::Closed) {
            return Ok(Vec::new());
        }
        let indices: Vec<_> = matter.with_state(|s| s.fabrics.iter().map(|f| f.fab_idx()).collect());
        let mut accepted = false;
        for index in indices {
            // rs-matter writes this blob only on CommissioningComplete, after
            // the new controller proves its operational credentials over CASE.
            if !previous.contains(&index) && committed(kv, index)? {
                accepted = true;
            }
        }
        let mut removed = Vec::new();
        if accepted {
            let mut persist = FabricPersist::new(kv);
            for &index in previous {
                // Disk first: a restart must not bring the old credentials back.
                // The intent remains on disk until all removals succeed.
                persist.remove(index)?;
                let present = matter.with_state(|state| {
                    let present = state.fabrics.get(index).is_some();
                    if present {
                        state.fabrics.remove(index)?;
                    }
                    state.sessions.remove_where(|session| session.get_local_fabric_idx() == index.get());
                    Ok::<_, Error>(present)
                })?;
                // A fabric its controller already removed is not reported again.
                if present {
                    removed.push(index);
                }
            }
            persist.run()?;
            matter.transport().notify_session_removed();
        }
        // Closed without a committed new fabric means timeout/cancellation.
        // Preserve every old fabric in that case.
        std::fs::remove_file(&self.path).map_err(io_error)?;
        self.previous = None;
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rs_matter::crypto::default_crypto;
    use rs_matter::dm::clusters::basic_info::BasicInfoConfig;
    use rs_matter::dm::devices::test::DAC_PRIVKEY;
    use rs_matter::dm::devices::test::TEST_DEV_ATT;
    use rs_matter::dm::AttrChangeNotifier;
    use rs_matter::persist::DirKvBlobStore;
    use rs_matter::sc::pase::{Spake2pVerifierPassword, Spake2pVerifierPasswordRef};
    use rs_matter::BasicCommData;

    struct Notify;
    impl AttrChangeNotifier for Notify {
        fn notify_attr_changed(&self, _: u16, _: u32, _: u32) {}
        fn notify_cluster_changed(&self, _: u16, _: u32) {}
        fn notify_endpoint_changed(&self, _: u16) {}
        fn notify_all_changed(&self) {}
    }

    fn credentials() -> BasicCommData {
        BasicCommData {
            password: Spake2pVerifierPassword::new_from_ref(Spake2pVerifierPasswordRef::new(
                &20202021u32.to_le_bytes(),
            )),
            discriminator: 3840,
        }
    }

    struct Store(PathBuf);
    impl Store {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "unfr0zen-matter-pairing-{}-{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Store {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn add(matter: &Matter<'_>, kv: &impl KvBlobStoreAccess, save: bool) -> NonZeroU8 {
        matter.with_state(|state| {
            let fabric = state.fabrics.add_with_post_init(|_| Ok(())).unwrap();
            if save {
                FabricPersist::new(kv).store(fabric).unwrap();
            }
            fabric.fab_idx()
        })
    }

    #[test]
    fn revoking_a_window_keeps_only_committed_pairing_state() {
        use crate::matter::{netstore, wifi, NetworkController};
        use rs_matter::dm::clusters::net_comm::{Networks, WirelessCreds};
        use rs_matter::dm::{HandlerContext, LifecycleOp, Node};
        use rs_matter::im::{InteractionModel, InteractionModelState};
        use rs_matter::transport::network::Address;
        use rs_matter::transport::session::{ReservedSession, SessionMode};
        use rs_matter::transport::MatterBuffers;
        use rs_matter::utils::{cell::RefCell, sync::blocking::Mutex};

        let store = Store::new();
        let info = BasicInfoConfig::new();
        let matter = Matter::new(&info, credentials().into(), &TEST_DEV_ATT, 5540);
        let kv = matter.kv(DirKvBlobStore::new(store.0.clone()));
        let crypto = default_crypto(rand::rng(), DAC_PRIVKEY);
        let state: InteractionModelState = InteractionModelState::new();
        let buffers: MatterBuffers = MatterBuffers::new();
        let networks = Mutex::new(RefCell::new(wifi::WifiNetworks::new()));
        let mut shared = netstore::Shared(&networks);
        let controller = wifi::Controller::default();
        let root = controller.root(&matter, shared, rand::rng());
        let im = InteractionModel::new(&matter, &crypto, &buffers, (Node { endpoints: &[] }, root), &kv, &state);
        let old = add(&matter, &kv, true);
        let network = |pass| WirelessCreds::Wifi { ssid: b"home", pass };
        shared.add_or_update(&network(b"committed")).unwrap();
        im.broadcast_lifecycle(LifecycleOp::FailSafeCommit).unwrap();
        let session = |mode| {
            let mut s = ReservedSession::reserve_now(matter.transport(), &crypto).unwrap();
            s.update(1, 2, 1, 1, Address::new(), mode, None, None, None, None).unwrap();
            s.complete();
        };
        session(SessionMode::Case { fab_idx: old, cat_ids: Default::default() });
        for armed in [false, true] {
            im.open_basic_comm_window(900).unwrap();
            session(SessionMode::PlainText);
            session(SessionMode::Pase { fab_idx: 0 });
            if armed {
                shared.add_or_update(&network(b"pending")).unwrap();
                let pending = add(&matter, &kv, false);
                let mode = SessionMode::Pase { fab_idx: pending.get() };
                matter.with_state(|s| s.failsafe.arm(60, 1, &mode, true)).unwrap();
                session(SessionMode::Case { fab_idx: pending, cat_ids: Default::default() });
            }
            revoke(&matter, &im).unwrap();
            assert!(matches!(matter.comm_window_state(), CommWindowState::Closed));
            assert_eq!(fabrics(&matter), [old]);
            shared
                .creds(b"home", &mut |creds| {
                    assert!(matches!(creds, WirelessCreds::Wifi { pass: b"committed", .. }));
                    Ok(())
                })
                .unwrap();
            matter.with_state(|s| {
                assert!(s.failsafe.expires_at().is_none());
                let remaining: Vec<_> = s.sessions.iter().map(|s| s.get_local_fabric_idx()).collect();
                assert_eq!(remaining, [old.get()]);
            });
        }
        let restarted = Matter::new(&info, credentials().into(), &TEST_DEV_ATT, 5540);
        restarted.startup(restarted.kv(DirKvBlobStore::new(store.0.clone()))).unwrap();
        assert_eq!(fabrics(&restarted), [old]);
    }

    #[test]
    fn confirmed_pairing_forgets_controllers_before_the_new_window_and_after_restart() {
        let store = Store::new();
        let info = BasicInfoConfig::new();
        let matter = Matter::new(&info, credentials().into(), &TEST_DEV_ATT, 5540);
        let kv = matter.kv(DirKvBlobStore::new(store.0.clone()));
        std::fs::write(store.0.join("k_0102"), b"saved network settings").unwrap();
        let first = add(&matter, &kv, true);
        let second = add(&matter, &kv, true);
        let mut replacement = Replacement::load(&store.0).unwrap();
        replacement.begin(&matter, &kv).unwrap();
        matter.open_basic_comm_window(900, default_crypto(rand::rng(), DAC_PRIVKEY), &Notify).unwrap();
        matter.with_state(|state| {
            state.sessions.add(0, false, rs_matter::transport::network::Address::new(), None).unwrap();
        });
        assert_eq!(
            futures_lite::future::block_on(replacement.forget(&matter, &kv, &Notify)).unwrap(),
            vec![first, second]
        );
        assert!(!matter.has_fabrics());
        assert_eq!(matter.with_state(|state| state.sessions.iter().count()), 0);
        assert!(matches!(matter.comm_window_state(), CommWindowState::Closed));
        assert!(!committed(&kv, first).unwrap());
        assert!(!committed(&kv, second).unwrap());
        assert!(!store.0.join("pairing-replacement.json").exists());
        assert_eq!(std::fs::read(store.0.join("k_0102")).unwrap(), b"saved network settings");
        let restarted = Matter::new(&info, credentials().into(), &TEST_DEV_ATT, 5540);
        let restarted_kv = restarted.kv(DirKvBlobStore::new(store.0.clone()));
        restarted.startup(&restarted_kv).unwrap();
        assert!(!restarted.has_fabrics());
        matter.open_basic_comm_window(900, default_crypto(rand::rng(), DAC_PRIVKEY), &Notify).unwrap();
        let new = add(&matter, &kv, true);
        assert!(replacement.finish(&matter, &kv).unwrap().is_empty());
        assert!(committed(&kv, new).unwrap());
        assert_eq!(futures_lite::future::block_on(replacement.forget(&matter, &kv, &Notify)).unwrap(), vec![new]);
        assert!(!matter.has_fabrics());
    }

    #[test]
    fn provisional_credentials_are_not_reported_as_paired() {
        let store = Store::new();
        let info = BasicInfoConfig::new();
        let matter = Matter::new(&info, credentials().into(), &TEST_DEV_ATT, 5540);
        let kv = matter.kv(DirKvBlobStore::new(store.0.clone()));
        assert!(!has_committed_fabrics(&matter, &kv).unwrap());
        add(&matter, &kv, false);
        assert!(matter.has_fabrics());
        assert!(!has_committed_fabrics(&matter, &kv).unwrap());
        add(&matter, &kv, true);
        assert!(has_committed_fabrics(&matter, &kv).unwrap());
    }

    #[test]
    fn provisional_or_failed_commissioning_keeps_previous_host() {
        let store = Store::new();
        let info = BasicInfoConfig::new();
        let matter = Matter::new(&info, credentials().into(), &TEST_DEV_ATT, 5540);
        let kv = matter.kv(DirKvBlobStore::new(store.0.clone()));
        let old = add(&matter, &kv, true);
        let mut replacement = Replacement::load(&store.0).unwrap();
        replacement.begin(&matter, &kv).unwrap();
        matter.open_basic_comm_window(900, default_crypto(rand::rng(), DAC_PRIVKEY), &Notify).unwrap();
        let pending = add(&matter, &kv, false);
        assert!(replacement.finish(&matter, &kv).unwrap().is_empty());
        assert!(store.0.join("pairing-replacement.json").exists());
        // The window expires or is cancelled before CommissioningComplete.
        matter.close_comm_window(&Notify).unwrap();
        assert!(replacement.finish(&matter, &kv).unwrap().is_empty());
        assert!(committed(&kv, old).unwrap());
        assert!(matter.with_state(|s| s.fabrics.get(old).is_some()));
        assert!(!committed(&kv, pending).unwrap());
    }

    #[test]
    fn successful_commissioning_removes_all_old_credentials_even_after_restart() {
        let store = Store::new();
        let info = BasicInfoConfig::new();
        let matter = Matter::new(&info, credentials().into(), &TEST_DEV_ATT, 5540);
        let kv = matter.kv(DirKvBlobStore::new(store.0.clone()));
        let first = add(&matter, &kv, true);
        let second = add(&matter, &kv, true);
        let mut replacement = Replacement::load(&store.0).unwrap();
        replacement.begin(&matter, &kv).unwrap();
        matter.open_basic_comm_window(900, default_crypto(rand::rng(), DAC_PRIVKEY), &Notify).unwrap();
        let new = add(&matter, &kv, true);
        assert!(replacement.finish(&matter, &kv).unwrap().is_empty());
        assert!(committed(&kv, first).unwrap());
        matter.close_comm_window(&Notify).unwrap();
        // Reload the durable intent as after a restart just after acceptance.
        let mut replacement = Replacement::load(&store.0).unwrap();
        assert_eq!(replacement.finish(&matter, &kv).unwrap(), vec![first, second]);
        assert!(!committed(&kv, first).unwrap());
        assert!(!committed(&kv, second).unwrap());
        assert!(committed(&kv, new).unwrap());
        assert_eq!(matter.with_state(|s| s.fabrics.iter().map(|f| f.fab_idx()).collect::<Vec<_>>()), vec![new]);
        assert!(!store.0.join("pairing-replacement.json").exists());
        assert!(replacement.finish(&matter, &kv).unwrap().is_empty());
        // A fresh process loading the real on-disk Matter store retains only
        // the new credentials, so the old host cannot return after reboot.
        let restarted = Matter::new(&info, credentials().into(), &TEST_DEV_ATT, 5540);
        let restarted_kv = restarted.kv(DirKvBlobStore::new(store.0.clone()));
        restarted.startup(&restarted_kv).unwrap();
        assert_eq!(restarted.with_state(|s| s.fabrics.iter().map(|f| f.fab_idx()).collect::<Vec<_>>()), vec![new]);
    }

    fn fabrics(matter: &Matter<'_>) -> Vec<NonZeroU8> {
        matter.with_state(|s| s.fabrics.iter().map(|f| f.fab_idx()).collect())
    }

    #[test]
    fn enabling_pairing_again_keeps_the_first_baseline() {
        let store = Store::new();
        let info = BasicInfoConfig::new();
        let matter = Matter::new(&info, credentials().into(), &TEST_DEV_ATT, 5540);
        let kv = matter.kv(DirKvBlobStore::new(store.0.clone()));
        let old = add(&matter, &kv, true);
        let mut replacement = Replacement::load(&store.0).unwrap();
        replacement.begin(&matter, &kv).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.0.join("pairing-replacement.json")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(!store.0.join("pairing-replacement.tmp").exists());
        matter.open_basic_comm_window(900, default_crypto(rand::rng(), DAC_PRIVKEY), &Notify).unwrap();
        let new = add(&matter, &kv, true);
        // A second click before the window closed, after the new controller
        // committed: the new controller is not part of what gets replaced.
        replacement.begin(&matter, &kv).unwrap();
        assert_eq!(Replacement::load(&store.0).unwrap().previous, Some(vec![old]));
        matter.close_comm_window(&Notify).unwrap();
        assert_eq!(replacement.finish(&matter, &kv).unwrap(), vec![old]);
        assert_eq!(fabrics(&matter), vec![new]);
        assert!(committed(&kv, new).unwrap());
    }

    #[test]
    fn first_pairing_through_the_settings_screen_removes_nothing() {
        let store = Store::new();
        let info = BasicInfoConfig::new();
        let matter = Matter::new(&info, credentials().into(), &TEST_DEV_ATT, 5540);
        let kv = matter.kv(DirKvBlobStore::new(store.0.clone()));
        let mut replacement = Replacement::load(&store.0).unwrap();
        replacement.begin(&matter, &kv).unwrap();
        matter.open_basic_comm_window(900, default_crypto(rand::rng(), DAC_PRIVKEY), &Notify).unwrap();
        let new = add(&matter, &kv, true);
        matter.close_comm_window(&Notify).unwrap();
        assert!(replacement.finish(&matter, &kv).unwrap().is_empty());
        assert_eq!(fabrics(&matter), vec![new]);
        assert!(!store.0.join("pairing-replacement.json").exists());
        // The intent is spent: a later close does nothing.
        assert!(Replacement::load(&store.0).unwrap().finish(&matter, &kv).unwrap().is_empty());
    }

    #[test]
    fn a_previous_host_that_left_during_pairing_does_not_stop_the_replacement() {
        let store = Store::new();
        let info = BasicInfoConfig::new();
        let matter = Matter::new(&info, credentials().into(), &TEST_DEV_ATT, 5540);
        let kv = matter.kv(DirKvBlobStore::new(store.0.clone()));
        let first = add(&matter, &kv, true);
        let second = add(&matter, &kv, true);
        let mut replacement = Replacement::load(&store.0).unwrap();
        replacement.begin(&matter, &kv).unwrap();
        matter.open_basic_comm_window(900, default_crypto(rand::rng(), DAC_PRIVKEY), &Notify).unwrap();
        // The first controller removes its own fabric meanwhile.
        let mut persist = FabricPersist::new(&kv);
        persist.remove(first).unwrap();
        persist.run().unwrap();
        matter.with_state(|s| s.fabrics.remove(first)).unwrap();
        let new = add(&matter, &kv, true);
        assert_ne!(new, first);
        matter.close_comm_window(&Notify).unwrap();
        // Only the fabric still there is reported removed.
        assert_eq!(replacement.finish(&matter, &kv).unwrap(), vec![second]);
        assert_eq!(fabrics(&matter), vec![new]);
        assert!(!committed(&kv, second).unwrap());
        assert!(!store.0.join("pairing-replacement.json").exists());
    }

    #[test]
    fn a_corrupt_replacement_intent_is_set_aside_and_keeps_every_host() {
        let store = Store::new();
        let info = BasicInfoConfig::new();
        let matter = Matter::new(&info, credentials().into(), &TEST_DEV_ATT, 5540);
        let kv = matter.kv(DirKvBlobStore::new(store.0.clone()));
        let old = add(&matter, &kv, true);
        std::fs::write(store.0.join("pairing-replacement.json"), b"[1, 2").unwrap();
        let mut replacement = Replacement::load(&store.0).unwrap();
        assert_eq!(replacement.previous, None);
        assert!(!store.0.join("pairing-replacement.json").exists());
        assert!(store.0.join("pairing-replacement.corrupt").exists());
        let new = add(&matter, &kv, true);
        assert!(replacement.finish(&matter, &kv).unwrap().is_empty());
        assert_eq!(fabrics(&matter), vec![old, new]);
    }
}
