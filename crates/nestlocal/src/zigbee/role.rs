//! The unit's role on its Zigbee or Thread network, chosen when it joins. A
//! router's receiver never turns off, a steady draw that a thermostat powering
//! itself by power stealing (R wired, no C wire: a trickle through the
//! equipment's control circuit, the battery covering the rest) cannot afford.
//! Wired so, it joins as a sleepy end device instead, its receiver and the
//! radio's processor off between polls of its parent; otherwise as a router.

use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::nlclient::nlsettings;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    #[default]
    Router,
    SleepyEndDevice,
}

/// EmberNodeType's values for the two.
const ROUTER: u8 = 0x02;
const SLEEPY_END_DEVICE: u8 = 0x04;

impl Role {
    pub fn node_type(self) -> u8 {
        match self {
            Role::Router => ROUTER,
            Role::SleepyEndDevice => SLEEPY_END_DEVICE,
        }
    }

    /// The role of a node type the stack reports; only the two nestlocal
    /// joins as are ever there.
    pub fn of_node_type(node_type: u8) -> Role {
        match node_type {
            SLEEPY_END_DEVICE => Role::SleepyEndDevice,
            _ => Role::Router,
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Role::Router => "router",
            Role::SleepyEndDevice => "sleepy end device",
        })
    }
}

/// The settings key nlclient saves the backplate's wires under: its
/// MSG_WIRES bytes, comma-separated, bit 0 of each set for a wired terminal.
const HVAC_WIRES: &str = "hvac_wires";
/// MSG_WIRES's bytes for C, Rc and Rh (its order: W1, Y1, G, O/B, AUX/W2, -,
/// -, Y2, C, Rc, Rh, STAR, -).
const C: usize = 8;
const RC: usize = 9;
const RH: usize = 10;

/// The role the wiring nlclient saved in its settings file calls for: a
/// sleepy end device on power stealing, else a router. With no wiring saved
/// (a unit on a stand) a router; a Heat Link powers R and C, so a router. A
/// remote thermostat's saved wiring is simulated: its base's own decides.
pub fn wanted(settings: &Path) -> Role {
    let wires = crate::thermostat::remote::own_wires(settings).or_else(|| {
        let file = std::fs::read(settings).ok()?;
        nlsettings::value(&file, HVAC_WIRES).map(|value| String::from_utf8_lossy(value).into_owned())
    });
    match wires {
        Some(wires) if power_stealing(&wires) => Role::SleepyEndDevice,
        _ => Role::Router,
    }
}

/// Whether hvac_wires has R (Rc or Rh) wired and no C. Anything it cannot
/// read is not power stealing.
fn power_stealing(hvac_wires: &str) -> bool {
    let Some(wires) = hvac_wires.split(',').map(|b| b.trim().parse::<u8>().ok()).collect::<Option<Vec<u8>>>() else {
        return false;
    };
    let wired = |i: usize| wires.get(i).is_some_and(|b| b & 1 != 0);
    wires.len() > RH && (wired(RC) || wired(RH)) && !wired(C)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// hvac_wires with these MSG_WIRES bytes set.
    fn wires(set: &[usize]) -> String {
        (0..13).map(|i| if set.contains(&i) { "1" } else { "0" }).collect::<Vec<_>>().join(",")
    }

    #[test]
    fn r_without_c_is_power_stealing() {
        // Rh, W1, Y1, G.
        assert!(power_stealing(&wires(&[RH, 0, 1, 2])));
        assert!(power_stealing(&wires(&[RC, 1])));
        assert!(!power_stealing(&wires(&[RH, C, 0, 1, 2])), "a C wire");
        assert!(!power_stealing(&wires(&[0, 1])), "no R");
        assert!(!power_stealing(&wires(&[])), "nothing wired");
    }

    #[test]
    fn the_wiring_stock_nlclient_saves() {
        // Stock 6.4-8 on the gen3, over a backplate wired Rh, C, W1, Y1, G,
        // then with C taken off.
        assert!(!power_stealing("1,1,1,0,0,0,0,0,1,0,1,0,0"));
        assert!(power_stealing("1,1,1,0,0,0,0,0,0,0,1,0,0"));
    }

    #[test]
    fn only_bit_0_says_wired_and_unreadable_wiring_is_not_power_stealing() {
        let mut bytes = wires(&[RH]).split(',').map(str::to_owned).collect::<Vec<_>>();
        bytes[C] = "2".into();
        assert!(power_stealing(&bytes.join(",")));
        bytes[C] = "3".into();
        assert!(!power_stealing(&bytes.join(",")));
        assert!(!power_stealing(""));
        assert!(!power_stealing("0,0,1"), "too short to say C");
        assert!(!power_stealing(&wires(&[RH]).replace("0,1", "0,x")));
        assert!(power_stealing(&wires(&[RH]).replace(',', " , ")), "spaces");
    }

    #[test]
    fn the_settings_file_decides_with_a_router_by_default() {
        let dir = std::env::temp_dir().join(format!("nestlocal-role-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.config");
        let file = |wiring: &str| {
            format!("<settings>\n  <s key=\"other\" value=\"1\"/>\n  <s key=\"hvac_wires\" value=\"{wiring}\"/>\n</settings>\n")
        };
        assert_eq!(wanted(&path), Role::Router, "no settings file");
        std::fs::write(&path, file(&wires(&[RH, 0]))).unwrap();
        assert_eq!(wanted(&path), Role::SleepyEndDevice);
        std::fs::write(&path, file(&wires(&[RH, C, 0]))).unwrap();
        assert_eq!(wanted(&path), Role::Router);
        std::fs::write(&path, "<settings>\n</settings>\n").unwrap();
        assert_eq!(wanted(&path), Role::Router, "no wiring saved");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn node_types_both_ways_and_the_saved_form() {
        for role in [Role::Router, Role::SleepyEndDevice] {
            assert_eq!(Role::of_node_type(role.node_type()), role);
        }
        assert_eq!(serde_json::to_string(&Role::SleepyEndDevice).unwrap(), "\"sleepy-end-device\"");
        assert_eq!(Role::default(), Role::Router);
    }
}
