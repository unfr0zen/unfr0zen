//! Representative device preflight and the larger host validation matrix.
//! Inputs follow the live view and native control model, with a fixed clock.
use super::*;
use chrono::{Datelike, TimeZone, Timelike};
use serde_json::json;

const EPOCH: i64 = 1_794_657_600; // 2026-11-14, noon UTC
const STAGED_SIZE: u32 = 120;

#[derive(Clone)]
struct Scene {
    label: String,
    state: Rc<Value>,
    native: Option<NativeState>,
    epoch: i64,
    offset: i32,
    turn: bool,
}

impl Scene {
    fn new(unit: u32, mode: u32, hvac: u32, label: &str) -> Self {
        let (scale, mode_name, action) = (
            if unit == 0 { "C" } else { "F" },
            ["heat", "cool", "range", "off", "eco"][mode as usize],
            ["idle", "heating", "cooling"][hvac as usize],
        );
        let target_mode = if mode == 4 { "heat" } else { mode_name };
        Self {
            label: format!("{scale}/{label}"),
            state: Rc::new(json!({
                "dev": { "temperature_scale": scale, "current_humidity": 45,
                    "away_temperature_low": 17.0, "away_temperature_low_enabled": true,
                    "away_temperature_high": 26.0, "away_temperature_high_enabled": true,
                    "eco": { "mode": if mode == 4 { "manual-eco" } else { "schedule" } } },
                "shared": { "target_temperature_type": target_mode, "target_temperature": 21.5,
                    "current_temperature": 20, "target_temperature_low": 18.5, "target_temperature_high":24,
                    "hvac_heater_state": hvac == 1, "hvac_ac_state": hvac == 2, "can_heat": true, "can_cool": true },
                "state": { "mode": if mode == 2 { "heat_cool" } else { mode_name }, "action": action,
                    "target": 21.5, "current_temperature": 20, "fan_mode": "auto", "eco_mode": mode == 4 },
                "weather": {}
            })),
            native: Some(NativeState {
                target: 21.5,
                current: 20.0,
                low: 18.5,
                high: 24.0,
                humidity: 45.0,
                unit,
                mode,
                hvac,
                ..Default::default()
            }),
            epoch: EPOCH,
            offset: 0,
            turn: false,
        }
    }

    fn set(&mut self, bucket: &str, key: &str, value: Value) {
        Rc::make_mut(&mut self.state)[bucket][key] = value;
    }

    fn native(&mut self) -> &mut NativeState {
        self.native.as_mut().unwrap()
    }

    fn weather(&mut self, condition: &str, temperature: f64, full: bool) {
        let icon = match condition {
            "clear-night" => Some("clear"),
            "sunny" => Some("sunny"),
            "partlycloudy" => Some("partlycloudy"),
            "cloudy" | "windy-variant" => Some("cloudy"),
            "fog" => Some("fog"),
            "rainy" | "pouring" => Some("rain"),
            "lightning" | "lightning-rainy" => Some("tstorms"),
            "snowy" => Some("snow"),
            "snowy-rainy" | "hail" => Some("sleet"),
            _ => None,
        };
        let day = (self.epoch + i64::from(self.offset)).div_euclid(86400) * 86400 - i64::from(self.offset);
        let mut weather = json!({ "condition": condition, "temp_c": temperature,
            "sunrise": day + 7*3600, "sunset": day + 17*3600 });
        if let Some(icon) = icon {
            weather["icon"] = json!(icon);
        }
        if full {
            weather["humidity"] = json!(70);
            weather["forecast"] = json!({
                "hourly": (1..=48).map(|h| json!({ "hour":h, "time": self.epoch + h*3600,
                    "temp_c":temperature + (h%10) as f64*0.5, "humidity":70 })).collect::<Vec<_>>(),
                "daily": (1..=6).map(|d| json!({ "date":day + d*86400, "temp_low_c":temperature-4.0,
                    "temp_high_c":temperature+5.0, "humidity":70 })).collect::<Vec<_>>()
            });
        }
        Rc::make_mut(&mut self.state)["weather"] = weather;
    }

    fn clock(&self, elapsed: f64) -> Clock {
        let epoch = self.epoch + elapsed.floor() as i64;
        let local = chrono::FixedOffset::east_opt(self.offset).unwrap().timestamp_opt(epoch, 0).single().unwrap();
        Clock {
            weekday: local.weekday().num_days_from_sunday() as u8,
            hour: local.hour() as u8,
            minute: local.minute() as u8,
            second: local.second() as u8,
            epoch,
            utc_offset: self.offset,
            ..Default::default()
        }
    }
}

/// An ordinary renderer and Lua instance, reused through sequential frames.
/// Errors identify whether loading, font setup or a particular frame failed.
struct Trial {
    theme: Theme,
    renderer: soft::Renderer,
    size: u32,
    motion: Motion,
    target: f32,
    frames: usize,
}

impl Trial {
    fn new(dir: &Path, size: u32, label: &str) -> Result<Self, String> {
        let context = |error: String| format!("{}: {size}px {label}: {error}", dir.display());
        let theme = Theme::load(dir).map_err(|e| context(format!("load: {e}")))?;
        let mut renderer = soft::Renderer::new(size, size).map_err(context)?;
        renderer.use_fonts(&theme.fonts).map_err(|e| context(format!("fonts: {e}")))?;
        Ok(Self { theme, renderer, size, motion: Motion::default(), target: f32::NAN, frames: 0 })
    }

    fn draw(&mut self, scene: &Scene, now: f64, elapsed: f64, changed: bool) -> Result<(), String> {
        let mut ui = view_at(&scene.state, now, self.motion.target, self.theme.design, scene.clock(elapsed));
        ui.dial_px = self.size as f32;
        let target = scene.native.as_ref().map_or(ui.thermostat.target, |native| native.apply(&mut ui));
        apply_eco(&mut ui, &scene.state, target);
        let input = self.motion.input + u64::from(changed && scene.turn);
        self.motion.update(now, input, self.motion.home, self.frames == 0, self.target != ui.thermostat.target);
        self.target = ui.thermostat.target;
        ui.changed_screen = self.motion.screen;
        ui.changed_target = self.motion.target;
        ui.turned_target = self.motion.turned.unwrap_or(-100.0);
        self.renderer.begin(self.size as f32, self.theme.design);
        self.frames += 1;
        self.theme.validate_frame(&mut self.renderer.painter(&self.theme.dir), &ui).map_err(|e| {
            format!(
                "{}: {}px {} frame {} at {now:.3}s: {e}",
                self.theme.dir.display(),
                self.size,
                scene.label,
                self.frames
            )
        })?;
        Ok(())
    }
}

fn representative(unit: u32) -> Vec<Scene> {
    let mut heat = Scene::new(unit, 0, 1, "heat-active");
    heat.weather("sunny", 8.0, false);
    let mut cool = Scene::new(unit, 1, 2, "cool-active");
    cool.weather("rainy", 28.0, false);
    let mut low = Scene::new(unit, 2, 0, "range-low-edit");
    low.native().range = 1;
    low.native().target = 18.7;
    low.turn = true;
    let mut high = Scene::new(unit, 2, 0, "range-high-edit");
    high.native().range = 2;
    high.native().target = 24.2;
    high.turn = true;
    let mut off = Scene::new(unit, 3, 0, "off-missing");
    off.state = Rc::new(json!({ "dev":{}, "shared":{}, "weather":{} }));
    off.native().humidity = 0.0;
    let mut idle = Scene::new(unit, 0, 0, "heat-idle-partial");
    idle.state = Rc::new(json!({ "dev":{ "temperature_scale": if unit == 0 { "C" } else { "F" } },
        "shared":{}, "weather":{ "temp_c": 12.0 } }));
    idle.native().humidity = 0.0;
    vec![heat.clone(), heat, cool, low, high, Scene::new(unit, 4, 0, "eco-idle"), off, idle]
}

/// One load, 16 frames across both units, no large display allocation on the
/// thermostat's bounded validation child. The host checks the larger matrix.
pub fn staged(dir: &Path) -> Result<(), String> {
    let mut trial = Trial::new(dir, STAGED_SIZE, "preflight")?;
    for (index, scene) in [0, 1].into_iter().flat_map(representative).enumerate() {
        trial.draw(&scene, index as f64 / 30.0, 0.0, index % 8 != 1)?;
    }
    Ok(())
}

#[cfg(test)]
fn full_scenes() -> Vec<Scene> {
    let mut scenes = Vec::new();
    for unit in [0, 1] {
        for (mode, mode_name, actions) in [
            (0, "heat", &[0, 1][..]),
            (1, "cool", &[0, 2]),
            (2, "range", &[0, 1, 2]),
            (4, "eco", &[0, 1, 2]),
            (3, "off", &[0]),
        ] {
            for &hvac in actions {
                scenes.push(Scene::new(
                    unit,
                    mode,
                    hvac,
                    &format!("{mode_name}-{}", ["idle", "heating", "cooling"][hvac as usize]),
                ));
            }
        }

        for (label, enabled) in [("eco-range", true), ("eco-range-heat-limit", false)] {
            let mut scene = Scene::new(unit, 4, 0, label);
            scene.set("shared", "target_temperature_type", json!("range"));
            scene.set("dev", "away_temperature_high_enabled", json!(enabled));
            scenes.push(scene);
        }
        for (range, label, target) in
            [(1, "low-edit", 18.7), (2, "high-edit", 24.2), (3, "low-picked", 18.5), (4, "high-picked", 24.0)]
        {
            let mut scene = Scene::new(unit, 2, 0, &format!("range-{label}"));
            scene.native().range = range;
            scene.native().target = target;
            scene.turn = range <= 2;
            scenes.push(scene);
        }
        for (label, mode, target, current) in [
            ("minimum", 0, 9.0, 7.0),
            ("maximum", 1, 32.0, 34.0),
            ("ring-up", 0, 21.7, 19.0),
            ("ring-down", 1, 21.3, 24.0),
        ] {
            let mut scene = Scene::new(unit, mode, 0, label);
            scene.native().target = target;
            scene.native().current = current;
            scene.turn = true;
            scene.set("shared", "target_temperature", json!(target));
            scene.set("shared", "current_temperature", json!(current));
            scenes.push(scene);
        }

        for (label, mode, hvac, bucket, key) in [
            ("heat-stage2", 0, 1, "shared", "hvac_heat_x2_state"),
            ("heat-stage3", 0, 1, "shared", "hvac_heat_x3_state"),
            ("cool-stage2", 1, 2, "shared", "hvac_cool_x2_state"),
            ("cool-stage3", 1, 2, "shared", "hvac_cool_x3_state"),
            ("auxiliary", 0, 1, "shared", "hvac_aux_heater_state"),
            ("emergency", 0, 1, "shared", "hvac_emer_heat_state"),
            ("alternate1", 0, 1, "shared", "hvac_alt_heat_state"),
            ("alternate2", 0, 1, "shared", "hvac_alt_heat_x2_state"),
            ("early-heat", 0, 1, "dev", "preconditioning_active"),
            ("early-cool", 1, 2, "dev", "preconditioning_active"),
            ("safety", 0, 0, "dev", "hvac_safety_shutoff_active"),
            ("sunblock", 0, 0, "dev", "sunlight_correction_active"),
            ("fan", 0, 0, "shared", "hvac_fan_state"),
            ("locked", 2, 0, "dev", "temperature_lock"),
        ] {
            let mut scene = Scene::new(unit, mode, hvac, label);
            scene.set(bucket, key, json!(true));
            scenes.push(scene);
        }
        let mut leaf = Scene::new(unit, 0, 0, "leaf-heat-only");
        leaf.set("shared", "can_cool", json!(false));
        leaf.native().leaf = 1;
        scenes.push(leaf);
        let mut cool_only = Scene::new(unit, 1, 0, "cool-only");
        cool_only.set("shared", "can_heat", json!(false));
        scenes.push(cool_only);
        let mut target_eta = Scene::new(unit, 0, 1, "time-to-target");
        target_eta.set("dev", "time_to_target", json!(EPOCH + 1800));
        scenes.push(target_eta);

        for (label, data, use_native) in [
            ("missing-all", json!(null), true),
            ("missing-buckets", json!({ "dev":null, "shared":null, "weather":null, "state":null }), true),
            (
                "empty-buckets",
                json!({ "dev":{ "temperature_scale": if unit == 0 { "C" } else { "F" } }, "shared":{}, "weather":{}, "state":{} }),
                false,
            ),
            (
                "partial-weather",
                json!({ "dev":{}, "shared":{}, "weather":{ "temp_c":10, "forecast":{ "hourly":[{"hour":1,"time": EPOCH+3600}] } } }),
                true,
            ),
        ] {
            let mut scene = Scene::new(unit, 0, 0, label);
            scene.state = Rc::new(data);
            if use_native {
                scene.native().humidity = 0.0;
            } else {
                scene.native = None;
            }
            scenes.push(scene);
        }
        // Weather conditions interact with dial modes and range editing.
        // Cycle only valid HVAC actions, and vary forecast availability.
        for (mode, mode_name, actions) in [
            (0, "heat", &[0, 1][..]),
            (1, "cool", &[0, 2]),
            (2, "range", &[0, 1, 2]),
            (4, "eco", &[0, 1, 2]),
            (3, "off", &[0]),
        ] {
            for (index, condition) in [
                "sunny",
                "clear-night",
                "partlycloudy",
                "cloudy",
                "fog",
                "rainy",
                "pouring",
                "lightning",
                "lightning-rainy",
                "snowy",
                "snowy-rainy",
                "hail",
                "windy",
                "windy-variant",
                "exceptional",
                "unknown",
            ]
            .into_iter()
            .enumerate()
            {
                let hvac = actions[index % actions.len()];
                let action = ["idle", "heating", "cooling"][hvac as usize];
                let mut scene = Scene::new(unit, mode, hvac, &format!("{mode_name}-{action}-weather-{condition}"));
                if condition == "clear-night" {
                    scene.epoch += 11 * 3600;
                }
                if mode == 2 {
                    let range = (index % 5) as u32;
                    scene.native().range = range;
                    if range != 0 {
                        scene.native().target = if range % 2 == 1 { 18.7 } else { 24.2 };
                    }
                    scene.turn = matches!(range, 1 | 2);
                }
                scene.weather(
                    condition,
                    match index % 3 {
                        0 => -12.0,
                        1 => 35.0,
                        _ => 12.0,
                    },
                    (index + mode as usize).is_multiple_of(2),
                );
                scenes.push(scene);
            }

            // The native control model may be available while buckets are
            // incomplete; where it is absent the bucket view itself must work.
            for use_native in [true, false] {
                let mut scene = Scene::new(
                    unit,
                    mode,
                    0,
                    &format!("{mode_name}-partial-{}", if use_native { "native" } else { "buckets" }),
                );
                let scale = if unit == 0 { "C" } else { "F" };
                let target_mode = if mode == 4 { "heat" } else { mode_name };
                scene.state = Rc::new(json!({
                    "dev":{"temperature_scale":scale, "eco":{"mode":if mode == 4 {"manual-eco"} else {"schedule"}}},
                    "shared":{"target_temperature_type":target_mode, "target_temperature":21.5},
                    "weather":{"temp_c":12.0}
                }));
                if use_native {
                    scene.native().humidity = 0.0;
                } else {
                    scene.native = None;
                }
                scenes.push(scene);
            }
        }
        for (label, epoch, offset, twelve) in [
            ("midnight", EPOCH - 12 * 3600, 0, 1),
            ("noon", EPOCH, 0, 1),
            ("dawn", EPOCH, -5 * 3600, 0),
            ("dusk", EPOCH, 5 * 3600 + 30 * 60, 0),
            ("midnight-rollover", EPOCH + 12 * 3600 - 1, 0, 0),
        ] {
            let mut scene = Scene::new(unit, 0, 0, label);
            scene.epoch = epoch;
            scene.offset = offset;
            scene.native().twelve_hour = twelve;
            scene.weather("partlycloudy", 14.0, true);
            scenes.push(scene);
        }
        for day in 0..7 {
            let mut scene = Scene::new(unit, 0, 0, &format!("weekday-{day}"));
            scene.epoch += day * 86400;
            scenes.push(scene);
        }
    }
    scenes
}

#[cfg(test)]
fn comprehensive(dir: &Path) -> Result<(usize, usize), String> {
    let scenes = full_scenes();
    let mut frames = 0;
    for (size, fps) in [(320, 30), (480, 60)] {
        let dt = 1.0 / f64::from(fps);
        // Each scenario must work immediately after selecting a theme, not
        // rely on Lua globals, cached assets or layers from an earlier state.
        for scene in &scenes {
            let mut trial = Trial::new(dir, size, &scene.label)?;
            for (index, now) in [0.0, dt, 1.25].into_iter().enumerate() {
                trial.draw(scene, now, now, index == 0)?;
                frames += 1;
            }
        }
        // Keep one Lua instance alive through every state and several
        // animation frames at the display's ordinary frame period.
        let mut trial = Trial::new(dir, size, "sequential")?;
        let mut now = 0.0;
        for scene in &scenes {
            for index in 0..3 {
                trial.draw(scene, now, index as f64 * dt, index == 0)?;
                frames += 1;
                now += dt;
            }
        }
        // A sustained run, including the second-to-minute clock transition.
        let mut animation = Scene::new(0, 2, 1, "animation-clock-rollover");
        animation.native().range = 1;
        animation.epoch = EPOCH + 59;
        animation.weather("rainy", 7.0, true);
        for index in 0..fps * 2 {
            animation.turn = index % (fps / 2) == 0;
            if animation.turn {
                animation.native().target += 0.2;
            }
            trial.draw(&animation, now, f64::from(index) * dt, animation.turn)?;
            frames += 1;
            now += dt;
        }
    }
    Ok((scenes.len(), frames))
}

#[cfg(test)]
pub fn catalog() {
    let root = std::env::var_os("THEME_PREVIEW_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("UNFR0ZEN_ROOT")).join("crates/nestlocal/themes"));
    let names = std::env::var("THEME_PREVIEW_THEMES").unwrap_or_else(|_| {
        let mut names: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.join("theme.lua").is_file())
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        names.sort();
        names.join(",")
    });
    assert!(!names.is_empty(), "set THEME_PREVIEW_ROOT to a directory containing theme folders");
    for name in names.split(',') {
        let dir = root.join(name);
        let started = Instant::now();
        staged(&dir).unwrap_or_else(|error| panic!("{name}: {error}"));
        let staged_ms = started.elapsed().as_millis();
        let (scenes, frames) = comprehensive(&dir).unwrap_or_else(|error| panic!("{name}: {error}"));
        eprintln!("{name}: staged 16 frames ({staged_ms}ms), {scenes} scenarios, {frames} host frames at 320/480px");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(label: &str, lua: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("theme-matrix-{label}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("theme.lua"), lua).unwrap();
            Self(dir)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn staged_preflight_catches_condition_dependent_errors() {
        let fixture = Fixture::new(
            "condition",
            r#"return {name="Condition", api=1, draw=function(gfx, ui)
                if ui.thermostat.mode == "cool" and ui.thermostat.unit == "F" then
                    error("cool Fahrenheit failed")
                end
                return false
            end}"#,
        );
        let error = staged(&fixture.0).unwrap_err();
        assert!(error.contains("120px F/cool-active") && error.contains("cool Fahrenheit failed"), "{error}");
    }

    #[test]
    fn staged_preflight_reuses_lua_state_after_the_first_frame() {
        let fixture = Fixture::new(
            "second-frame",
            r#"local frames = 0
            return {name="Animation", api=1, draw=function(gfx, ui)
                frames = frames + 1
                if frames == 2 then error("second frame failed") end
                return true
            end}"#,
        );
        let error = staged(&fixture.0).unwrap_err();
        assert!(error.contains("120px C/heat-active frame 2") && error.contains("second frame failed"), "{error}");
    }

    #[test]
    fn catalog_matrix_checks_fresh_range_selection_in_both_units() {
        let fixture = Fixture::new(
            "range",
            r#"return {name="Range", api=1, draw=function(gfx, ui)
                local t = ui.thermostat
                if t.unit == "F" and t.range == "high" and not t.range_editing then
                    error("selected high")
                end
                return false
            end}"#,
        );
        staged(&fixture.0).unwrap();
        let error = comprehensive(&fixture.0).unwrap_err();
        assert!(error.contains("320px F/range-high-picked frame 1") && error.contains("selected high"), "{error}");
    }

    #[test]
    fn validation_reports_missing_package_assets_even_when_lua_ignores_them() {
        let fixture = Fixture::new(
            "missing-image",
            r#"return {name="Image", api=1, draw=function(gfx, ui)
                if ui.thermostat.mode == "cool" then
                    gfx:image("missing.png", 0, 0, 12, 12)
                end
                return false
            end}"#,
        );
        let error = staged(&fixture.0).unwrap_err();
        assert!(error.contains("C/cool-active") && error.contains("asset \"missing.png\""), "{error}");
    }

    #[test]
    fn validation_accepts_optional_unit_images_and_rejects_a_broken_font() {
        let optional = Fixture::new(
            "optional",
            r#"return {name="Optional", api=1, draw=function(gfx, ui)
                gfx:image("unit:Weather_ClearDay.png", 0, 0, 12, 12)
                gfx:image("run:matter.png", 0, 0, 12, 12)
                return false
            end}"#,
        );
        staged(&optional.0).unwrap();
        let font = Fixture::new(
            "font",
            r#"return {name="Font", api=1, fonts={regular="bad.ttf"}, draw=function() return false end}"#,
        );
        std::fs::write(font.0.join("bad.ttf"), b"not a font").unwrap();
        let error = staged(&font.0).unwrap_err();
        assert!(error.contains("fonts:") && error.contains("bad.ttf"), "{error}");
    }
}
