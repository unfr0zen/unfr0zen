//! The switches over Matter: an On/Off Plug-in Unit each (extras::Switch),
//! whose device type requires the On/Off Lighting feature and, beside it, the
//! Groups and Scenes Management clusters (mod.rs serves those). rs-matter's
//! On/Off handler, one per switch, keeps the Lighting feature's state
//! (GlobalSceneControl, OnTime, OffWaitTime, StartUpOnOff). On, Off and
//! Toggle set the unit's setting first (`Handlers::command`); the handler's
//! own changes (a timed off, a recalled scene) reach the unit through its
//! hooks; and the unit's own changes come back to the handler as updates
//! (`Handlers::refresh`), which drive nothing.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use rs_matter::dm::clusters::app::on_off::{
    self, EffectVariantEnum, NoLevelControl, OffWithEffectRequest, OnOffHandler, OnOffHooks, OnWithTimedOffRequest,
    OutOfBandMessage, StartUpOnOffEnum,
};
use rs_matter::dm::clusters::decl::scenes_management::{self, AttributeValuePairStruct};
use rs_matter::dm::clusters::scenes::{SceneClusterHandler, SceneClusters, SceneInvalidator};
use rs_matter::dm::{
    AttrId, Cluster, ClusterId, Dataver, EndptId, HandlerContext, InvokeContext, LifecycleOp, ReadContext, WriteContext,
};
use rs_matter::error::{Error, ErrorCode};
use rs_matter::persist::{KvBlobStoreAccess, Persist, VENDOR_KEYS_START};
use rs_matter::tlv::{FromTLV, Nullable, TLVArray, TLVBuilderParent, ToTLV};
use rs_matter::utils::sync::MaybeSend;
use rs_matter::with;

use super::extras::Switches;

/// The On/Off cluster with the Lighting feature.
pub const CLUSTER: Cluster<'static> = on_off::FULL_CLUSTER
    .with_revision(6)
    .with_features(on_off::Feature::LIGHTING.bits())
    .with_attrs(with!(
        required;
        on_off::AttributeId::OnOff
            | on_off::AttributeId::GlobalSceneControl
            | on_off::AttributeId::OnTime
            | on_off::AttributeId::OffWaitTime
            | on_off::AttributeId::StartUpOnOff
    ))
    .with_cmds(with!(
        on_off::CommandId::Off
            | on_off::CommandId::On
            | on_off::CommandId::Toggle
            | on_off::CommandId::OffWithEffect
            | on_off::CommandId::OnWithRecallGlobalScene
            | on_off::CommandId::OnWithTimedOff
    ));

/// Where each switch's handler keeps its OnOff and StartUpOnOff, in the
/// vendor's keys: by its setting rather than its endpoint, which moves with
/// the equipment. Append only.
const SETTINGS: [&str; 20] = [
    "learning_mode",
    "auto_away_enable",
    "sunlight_correction_enabled",
    "preconditioning_enabled",
    "away_temperature_low_enabled",
    "away_temperature_high_enabled",
    "target_humidity_enabled",
    "filter_reminder_enabled",
    "filter_reset",
    "fan_schedule",
    "hot_water_boost",
    "hot_water_schedule",
    "schedule_enabled",
    "hold",
    "screen_always_on",
    "screen_brightness_auto",
    "motion",
    "emer_heat_enable",
    "radiant_control_enabled",
    "stock_temperature_rounding",
];

fn kv_key(setting: &str) -> u16 {
    let index = SETTINGS.iter().position(|s| *s == setting).expect("every switch's setting is in SETTINGS");
    VENDOR_KEYS_START + index as u16
}

/// What rs-matter's On/Off handler keeps under a switch's key, in its layout.
#[derive(FromTLV, ToTLV)]
struct Persisted {
    on_off: bool,
    start_up_on_off: Option<StartUpOnOffEnum>,
}

/// Whether this is the first Matter start since the unit booted, the only
/// one StartUpOnOff applies to: its kernel's boot ID differs from the one
/// kept in `storage`. A unit without a boot ID never has one.
pub fn first_since_boot(storage: &Path) -> bool {
    let Ok(boot) = std::fs::read_to_string("/proc/sys/kernel/random/boot_id") else {
        return false;
    };
    let kept = storage.join("switches-boot");
    if std::fs::read_to_string(&kept).is_ok_and(|k| k == boot) {
        return false;
    }
    if let Err(e) = std::fs::write(&kept, &boot) {
        crate::logf!("matter: {}: {e}", kept.display());
    }
    true
}

/// One switch's setting, as the handler drives it.
pub struct Hooks {
    switches: Arc<Switches>,
    endpoint: EndptId,
    /// Whether the handler's startup has made its call, which `Handlers::seed`
    /// has already answered on the unit.
    started: AtomicBool,
    /// Word from `Handlers::refresh` that the unit's setting differs.
    moved: async_channel::Receiver<()>,
}

impl OnOffHooks for Hooks {
    const CLUSTER: Cluster<'static> = CLUSTER;

    fn set_on_off(&self, on: bool) {
        if !self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        // The unit has it already: a command applied it first.
        if self.switches.on(self.endpoint).is_ok_and(|now| now == on) {
            return;
        }
        if let Err(e) = self.switches.set(self.endpoint, Some(on)) {
            crate::logf!("matter: switch {}: {e:?}", self.endpoint);
        }
    }

    fn handle_off_with_effect(&self, _effect: EffectVariantEnum) -> impl Future<Output = ()> {
        // A setting has no light to fade.
        std::future::ready(())
    }

    async fn run<F: Fn(OutOfBandMessage) + MaybeSend>(&self, notify: F) {
        while self.moved.recv().await.is_ok() {
            if let Ok(on) = self.switches.on(self.endpoint) {
                notify(OutOfBandMessage::Update(on));
            }
        }
        std::future::pending().await
    }
}

/// Whether the scene a controller recalled still holds.
pub const RECALLED: (ClusterId, AttrId) =
    (scenes_management::FULL_CLUSTER.id, scenes_management::AttributeId::FabricSceneInfo as AttrId);

/// The scenes the switches are in, for their handlers: as a switch moves, its scene holds no longer, which controllers
/// are told (`Handlers::run`).
pub struct Recalled<'a> {
    scenes: &'a dyn SceneInvalidator,
    moved: (async_channel::Sender<EndptId>, async_channel::Receiver<EndptId>),
}

impl<'a> Recalled<'a> {
    pub fn new(scenes: &'a dyn SceneInvalidator) -> Self {
        Self { scenes, moved: async_channel::unbounded() }
    }
}

impl SceneInvalidator for Recalled<'_> {
    fn scenable_attribute_changed(&self, endpoint: EndptId) {
        self.scenes.scenable_attribute_changed(endpoint);
        let _ = self.moved.0.try_send(endpoint);
    }
}

/// The switches' On/Off handlers, the cluster's handler on every switch
/// endpoint: each request goes to its endpoint's.
pub struct Handlers<'a> {
    dataver: Dataver,
    switches: Arc<Switches>,
    handlers: Vec<OnOffHandler<'a, Hooks, NoLevelControl>>,
    /// Each handler's word to its hooks that the unit moved.
    moved: Vec<async_channel::Sender<()>>,
    scenes: &'a Recalled<'a>,
}

impl<'a> Handlers<'a> {
    pub fn new(mut rand: impl rand::Rng, switches: Arc<Switches>, scenes: &'a Recalled<'a>) -> Self {
        let mut moved = Vec::new();
        let handlers = switches
            .all
            .iter()
            .map(|s| {
                let (sender, receiver) = async_channel::bounded(1);
                moved.push(sender);
                let hooks = Hooks {
                    switches: switches.clone(),
                    endpoint: s.endpoint,
                    started: AtomicBool::new(false),
                    moved: receiver,
                };
                OnOffHandler::new_standalone(Dataver::new_rand(&mut rand), s.endpoint, kv_key(s.key), hooks)
                    .with_scene_invalidator(scenes)
            })
            .collect();
        Self { dataver: Dataver::new_rand(&mut rand), switches, handlers, moved, scenes }
    }

    fn at(&self, endpoint: EndptId) -> Result<&OnOffHandler<'a, Hooks, NoLevelControl>, Error> {
        self.handlers
            .iter()
            .find(|h| SceneClusterHandler::endpoint_id(*h) == endpoint)
            .ok_or_else(|| ErrorCode::NotFound.into())
    }

    /// Before the handlers start: each takes its OnOff from the unit, and on
    /// the unit's first start (`first_since_boot`) its StartUpOnOff first sets
    /// the unit's setting. The handlers' own startup then changes nothing.
    pub fn seed(&self, kv: impl KvBlobStoreAccess, power_up: bool) -> Result<(), Error> {
        let mut persist = Persist::new(kv);
        for s in &self.switches.all {
            let Ok(mut on_off) = self.switches.on(s.endpoint) else {
                continue;
            };
            let key = kv_key(s.key);
            let start_up_on_off = persist.load_tlv::<Persisted>(key)?.and_then(|p| p.start_up_on_off);
            let start_up = match start_up_on_off {
                Some(StartUpOnOffEnum::Off) => Some(false),
                Some(StartUpOnOffEnum::On) => Some(true),
                Some(StartUpOnOffEnum::Toggle) => Some(!on_off),
                None => None,
            };
            if let Some(on) = start_up.filter(|on| power_up && *on != on_off) {
                match self.switches.set(s.endpoint, Some(on)) {
                    Ok(()) => on_off = on,
                    Err(e) => crate::logf!("matter: switch {} at startup: {e:?}", s.endpoint),
                }
            }
            persist.store_tlv(key, Persisted { on_off, start_up_on_off })?;
        }
        Ok(())
    }

    /// Brings each handler the unit's own changes, as updates.
    pub fn refresh(&self) {
        for (h, moved) in self.handlers.iter().zip(&self.moved) {
            let endpoint = SceneClusterHandler::endpoint_id(h);
            if self.switches.on(endpoint).is_ok_and(|on| on != h.on_off()) {
                let _ = moved.try_send(());
            }
        }
    }

    /// A command that leaves the switch `on` (None: over), set on the unit
    /// first: a refusal answers it, and a repeat still reaches the unit (Hold
    /// renews, Schedule Off ends a hold). The handler takes it only once the
    /// unit holds the result, so a switch that reads off again (Motion,
    /// Filter reset) stays off.
    fn command(
        &self,
        endpoint: EndptId,
        on: Option<bool>,
        handle: impl FnOnce(&OnOffHandler<'a, Hooks, NoLevelControl>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let h = self.at(endpoint)?;
        let on = match on {
            Some(on) => on,
            None => !self.switches.on(endpoint)?,
        };
        self.switches.set(endpoint, Some(on))?;
        if self.switches.on(endpoint)? == on {
            handle(h)
        } else {
            self.refresh();
            Ok(())
        }
    }
}

impl on_off::ClusterHandler for Handlers<'_> {
    const CLUSTER: Cluster<'static> = CLUSTER;

    // One version for every endpoint's: it moves with any of them.
    fn dataver(&self) -> u32 {
        self.handlers.iter().fold(self.dataver.get(), |sum, h| sum.wrapping_add(h.dataver()))
    }

    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    fn lifecycle(&self, ctx: impl HandlerContext, op: LifecycleOp) -> Result<(), Error> {
        for h in &self.handlers {
            h.lifecycle(&ctx, op)?;
        }
        Ok(())
    }

    async fn run(&self, ctx: impl HandlerContext) -> Result<(), Error> {
        if self.handlers.is_empty() {
            return std::future::pending().await;
        }
        type Run<'r> = Pin<Box<dyn Future<Output = Result<(), Error>> + 'r>>;
        let ctx = &ctx;
        let mut all: Pin<Box<[Run<'_>]>> =
            Box::into_pin(self.handlers.iter().map(|h| Box::pin(h.run(ctx)) as Run<'_>).collect());
        let tell = async {
            while let Ok(endpoint) = self.scenes.moved.1.recv().await {
                ctx.notify_attr_changed(endpoint, RECALLED.0, RECALLED.1);
            }
        };
        match embassy_futures::select::select(embassy_futures::select::select_slice(all.as_mut()), tell).await {
            embassy_futures::select::Either::First((ended, _)) => ended,
            embassy_futures::select::Either::Second(()) => Ok(()),
        }
    }

    fn on_off(&self, ctx: impl ReadContext) -> Result<bool, Error> {
        let endpoint = ctx.attr().endpoint_id;
        // A switch the unit can't offer now reads as it refuses.
        self.switches.on(endpoint)?;
        on_off::ClusterHandler::on_off(self.at(endpoint)?, ctx)
    }

    fn global_scene_control(&self, ctx: impl ReadContext) -> Result<bool, Error> {
        self.at(ctx.attr().endpoint_id)?.global_scene_control(ctx)
    }

    fn on_time(&self, ctx: impl ReadContext) -> Result<u16, Error> {
        self.at(ctx.attr().endpoint_id)?.on_time(ctx)
    }

    fn off_wait_time(&self, ctx: impl ReadContext) -> Result<u16, Error> {
        self.at(ctx.attr().endpoint_id)?.off_wait_time(ctx)
    }

    fn start_up_on_off(&self, ctx: impl ReadContext) -> Result<Nullable<StartUpOnOffEnum>, Error> {
        self.at(ctx.attr().endpoint_id)?.start_up_on_off(ctx)
    }

    fn set_on_time(&self, ctx: impl WriteContext, value: u16) -> Result<(), Error> {
        self.at(ctx.attr().endpoint_id)?.set_on_time(ctx, value)
    }

    fn set_off_wait_time(&self, ctx: impl WriteContext, value: u16) -> Result<(), Error> {
        self.at(ctx.attr().endpoint_id)?.set_off_wait_time(ctx, value)
    }

    fn set_start_up_on_off(&self, ctx: impl WriteContext, value: Nullable<StartUpOnOffEnum>) -> Result<(), Error> {
        self.at(ctx.attr().endpoint_id)?.set_start_up_on_off(ctx, value)
    }

    fn handle_off(&self, ctx: impl InvokeContext) -> Result<(), Error> {
        self.command(ctx.cmd().endpoint_id, Some(false), |h| h.handle_off(ctx))
    }

    fn handle_on(&self, ctx: impl InvokeContext) -> Result<(), Error> {
        self.command(ctx.cmd().endpoint_id, Some(true), |h| h.handle_on(ctx))
    }

    fn handle_toggle(&self, ctx: impl InvokeContext) -> Result<(), Error> {
        self.command(ctx.cmd().endpoint_id, None, |h| h.handle_toggle(ctx))
    }

    fn handle_off_with_effect(&self, ctx: impl InvokeContext, request: OffWithEffectRequest<'_>) -> Result<(), Error> {
        self.command(ctx.cmd().endpoint_id, Some(false), |h| h.handle_off_with_effect(ctx, request))
    }

    fn handle_on_with_recall_global_scene(&self, ctx: impl InvokeContext) -> Result<(), Error> {
        self.at(ctx.cmd().endpoint_id)?.handle_on_with_recall_global_scene(ctx)
    }

    fn handle_on_with_timed_off(
        &self,
        ctx: impl InvokeContext,
        request: OnWithTimedOffRequest<'_>,
    ) -> Result<(), Error> {
        self.at(ctx.cmd().endpoint_id)?.handle_on_with_timed_off(ctx, request)
    }
}

/// The switches' OnOff, what Scenes Management stores and recalls.
impl SceneClusters for &Handlers<'_> {
    fn capture<P: TLVBuilderParent>(&self, endpoint_id: EndptId, parent: P) -> Result<P, Error> {
        match self.at(endpoint_id) {
            Ok(h) => (h, ()).capture(endpoint_id, parent),
            Err(_) => Ok(parent),
        }
    }

    fn check_scenable(&self, cluster_id: ClusterId, attribute_id: AttrId) -> Option<bool> {
        (cluster_id == CLUSTER.id).then(|| {
            <OnOffHandler<'_, Hooks, NoLevelControl> as SceneClusterHandler>::is_scenable_attribute(attribute_id)
        })
    }

    async fn apply<C: HandlerContext>(
        &self,
        ctx: &C,
        endpoint_id: EndptId,
        cluster_id: ClusterId,
        avp_list: &TLVArray<'_, AttributeValuePairStruct<'_>>,
        transition_time_ms: u32,
    ) -> Result<bool, Error> {
        match self.at(endpoint_id) {
            Ok(h) => (h, ()).apply(ctx, endpoint_id, cluster_id, avp_list, transition_time_ms).await,
            Err(_) => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matter::extras::{switches, HOLD, MOTION};
    use crate::matter::tests::{ctx, field, nest, test_matter};
    use on_off::ClusterHandler as _;
    use rs_matter::dm::clusters::scenes::ScenesState;
    use rs_matter::persist::DirKvBlobStore;
    use serde_json::Value;
    use std::time::Duration;

    /// The handlers' state machines, for a moment, and what they told of.
    fn settle(handlers: &Handlers) -> Vec<(EndptId, ClusterId, AttrId)> {
        let run_ctx = ctx(0);
        futures_lite::future::block_on(embassy_futures::select::select(
            handlers.run(&run_ctx),
            async_io::Timer::after(Duration::from_millis(100)),
        ));
        run_ctx.told.into_inner().unwrap()
    }

    fn handlers<'a>(unit: &Arc<crate::matter::Nest>, scenes: &'a Recalled<'a>) -> Handlers<'a> {
        Handlers::new(rand::rng(), Arc::new(Switches { nest: unit.clone(), all: switches(unit) }), scenes)
    }

    #[test]
    fn a_command_sets_the_unit_and_the_units_own_change_comes_back() {
        let unit = nest(crate::fields! {"learning_mode" => false, "auto_away_enable" => true}, crate::fields! {});
        let scenes = ScenesState::<3>::new();
        let scenes = Recalled::new(&scenes);
        let handlers = handlers(&unit, &scenes);
        // Auto-Schedule (learning_mode) and Home/Away Assist (auto_away_enable).
        handlers.refresh();
        settle(&handlers);
        handlers.handle_on(ctx(10)).unwrap();
        settle(&handlers);
        assert_eq!(field(&unit, "device", "learning_mode"), Value::Bool(true));
        assert!(handlers.on_off(ctx(10)).unwrap());
        assert!(handlers.on_off(ctx(11)).unwrap());
        // Turned off on the unit: the handler follows, and leaves the unit so.
        unit.bridge.apply("mqtt", "learning_mode", "OFF").unwrap();
        handlers.refresh();
        settle(&handlers);
        assert!(!handlers.on_off(ctx(10)).unwrap());
        assert_eq!(field(&unit, "device", "learning_mode"), Value::Bool(false));
        assert_eq!(handlers.handle_on(ctx(99)).unwrap_err().code(), ErrorCode::NotFound);
    }

    #[test]
    fn controllers_are_told_when_a_switch_leaves_its_scene() {
        let unit = nest(crate::fields! {"learning_mode" => true}, crate::fields! {});
        let scenes = ScenesState::<3>::new();
        let scenes = Recalled::new(&scenes);
        let handlers = handlers(&unit, &scenes);
        handlers.refresh();
        settle(&handlers);
        let scene = (10, RECALLED.0, RECALLED.1);
        assert!(!settle(&handlers).contains(&scene));
        unit.bridge.apply("mqtt", "learning_mode", "OFF").unwrap();
        handlers.refresh();
        assert!(settle(&handlers).contains(&scene));
    }

    #[test]
    fn a_command_the_unit_refuses_fails_and_changes_nothing() {
        let unit = nest(
            crate::fields! {"learning_mode" => true},
            crate::fields! {"can_heat" => true, "target_temperature_type" => "heat", "target_temperature" => 21},
        );
        let key = format!("schedule.{}", unit.bridge.serial);
        let days =
            serde_json::json!({"0": {"1": {"entry_type": "setpoint", "time": 23400, "temp": 20.5, "type": "HEAT"}}});
        unit.bridge.store.merge(&key, &crate::fields! {"schedule_mode" => "HEAT", "days" => days}, 0, 0, true);
        let scenes = ScenesState::<3>::new();
        let scenes = Recalled::new(&scenes);
        let handlers = handlers(&unit, &scenes);
        handlers.refresh();
        settle(&handlers);
        // A hold suspends the schedule, learning with it, and the unit
        // refuses learning changes then.
        handlers.handle_on(ctx(HOLD)).unwrap();
        handlers.refresh();
        settle(&handlers);
        assert_eq!(field(&unit, "device", "learning_mode"), Value::Bool(false));
        assert!(handlers.handle_on(ctx(10)).is_err());
        settle(&handlers);
        assert!(!handlers.on_off(ctx(10)).unwrap());
        assert_eq!(field(&unit, "device", "learning_mode"), Value::Bool(false));
    }

    #[test]
    fn the_motion_switch_stays_off_after_on() {
        use std::sync::atomic::Ordering;
        let unit = nest(crate::fields! {}, crate::fields! {});
        let (motion, sent) = crate::thermostat::motion::counting();
        let _ = unit.bridge.motion.set(motion);
        let scenes = ScenesState::<3>::new();
        let scenes = Recalled::new(&scenes);
        let handlers = handlers(&unit, &scenes);
        handlers.handle_on(ctx(MOTION)).unwrap();
        settle(&handlers);
        assert_eq!(sent.load(Ordering::Relaxed), 1);
        assert!(!handlers.on_off(ctx(MOTION)).unwrap());
    }

    #[test]
    fn start_up_on_off_applies_on_the_first_start_after_a_boot_alone() {
        let dir = tempfile::tempdir().unwrap();
        let kv = test_matter().kv(DirKvBlobStore::new(dir.path().to_path_buf()));
        let unit = nest(crate::fields! {"learning_mode" => true}, crate::fields! {});
        let scenes = ScenesState::<3>::new();
        let scenes = Recalled::new(&scenes);
        let handlers = handlers(&unit, &scenes);
        let toggle = Persisted { on_off: false, start_up_on_off: Some(StartUpOnOffEnum::Toggle) };
        Persist::new(&kv).store_tlv(kv_key("learning_mode"), toggle).unwrap();
        let seeded = |kv| Persist::new(kv).load_tlv::<Persisted>(kv_key("learning_mode")).unwrap().unwrap();
        // A Matter restart: the unit's setting stays, and so does StartUpOnOff.
        handlers.seed(&kv, false).unwrap();
        assert_eq!(field(&unit, "device", "learning_mode"), Value::Bool(true));
        let kept = seeded(&kv);
        assert_eq!((kept.on_off, kept.start_up_on_off), (true, Some(StartUpOnOffEnum::Toggle)));
        // The unit booted: Toggle turns it over.
        handlers.seed(&kv, true).unwrap();
        assert_eq!(field(&unit, "device", "learning_mode"), Value::Bool(false));
        assert!(!seeded(&kv).on_off);
        let fresh = Persist::new(&kv).load_tlv::<Persisted>(kv_key("auto_away_enable")).unwrap().unwrap();
        assert_eq!((fresh.on_off, fresh.start_up_on_off), (false, None));
    }

    #[test]
    fn every_switch_has_a_key_of_its_own() {
        let unit = nest(
            crate::fields! {"has_fan" => true, "has_air_filter" => true, "has_hot_water_control" => true,
            "has_humidifier" => true, "has_emer_heat" => true},
            crate::fields! {"can_heat" => true, "can_cool" => true},
        );
        for s in switches(&unit) {
            assert!(SETTINGS.contains(&s.key), "{} has no key", s.key);
        }
        let mut keys: Vec<_> = SETTINGS.iter().map(|s| kv_key(s)).collect();
        keys.dedup();
        assert_eq!(keys.len(), SETTINGS.len());
    }
}
