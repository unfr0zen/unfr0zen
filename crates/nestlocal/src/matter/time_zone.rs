//! The Time Synchronization cluster's TimeZone feature, on the root
//! endpoint: a controller's SetTimeZone names the unit's time zone, as
//! MQTT's set/time_zone does. The unit's zone files keep each zone's
//! daylight saving time (TimeZoneDatabase Full), so it asks for no DST
//! offsets; DSTOffset is the one in effect now, for LocalTime.

use std::path::Path;
use std::sync::Arc;

use rs_matter::dm::clusters::time_sync::{
    DSTOffsetEntry, SetDSTOffsetRequest, SetTimeZoneRequest, TimeZoneDatabaseEnum, TimeZoneEntry, TimeZones,
};
use rs_matter::error::{Error, ErrorCode};

use super::Nest;
use crate::system::clock;

/// Offsets Matter allows, in seconds.
const OFFSETS: std::ops::RangeInclusive<i32> = -12 * 3600..=14 * 3600;
/// The longest name Matter allows, in bytes.
const NAME_MAX: usize = 64;

pub struct Zones(pub Arc<Nest>);

impl Zones {
    /// Takes a SetTimeZone entry: its name if the unit has the zone, or else
    /// a zone that keeps its offset, as the Zigbee coordinator's does. True
    /// when the zone came by offset alone, its DST unknown.
    fn take(&self, zoneinfo: &Path, offset: i32, name: Option<&str>) -> Result<bool, Error> {
        if let Some(name) = name.filter(|name| clock::zone_known(zoneinfo, name)) {
            self.0.apply("time_zone", name).map_err(|_| ErrorCode::ConstraintError)?;
            return Ok(false);
        }
        let zone = clock::offset_zone(zoneinfo, i64::from(offset)).ok_or(ErrorCode::ConstraintError)?;
        if self.0.bridge.outdoor.set_offset_zone(&zone).map_err(|_| ErrorCode::ConstraintError)? {
            crate::logf!("matter: time zone {zone}, for offset {offset} s");
        }
        Ok(true)
    }
}

impl TimeZones for Zones {
    fn time_zone(&self, visit: &mut dyn FnMut(&TimeZoneEntry<'_>) -> Result<(), Error>) -> Result<(), Error> {
        let outdoor = &self.0.bridge.outdoor;
        let Some(zone) = outdoor.zone() else {
            // The list's default entry: it holds one at least.
            return visit(&TimeZoneEntry { offset: 0, valid_at: 0, name: None });
        };
        let offset = clock::standard_offset(&outdoor.zoneinfo().join(&zone)).unwrap_or(0);
        visit(&TimeZoneEntry { offset: offset as i32, valid_at: 0, name: Some(&zone) })
    }

    fn dst_offset(&self, visit: &mut dyn FnMut(&DSTOffsetEntry) -> Result<(), Error>) -> Result<(), Error> {
        let outdoor = &self.0.bridge.outdoor;
        let Some(standard) = outdoor.zone().and_then(|zone| clock::standard_offset(&outdoor.zoneinfo().join(zone)))
        else {
            return Ok(());
        };
        let now = i64::from(chrono::Local::now().offset().local_minus_utc());
        visit(&dst_in_effect(standard, now))
    }

    fn time_zone_database(&self) -> Result<TimeZoneDatabaseEnum, Error> {
        Ok(TimeZoneDatabaseEnum::Full)
    }

    fn time_zone_list_max_size(&self) -> Result<u8, Error> {
        Ok(1)
    }

    fn dst_offset_list_max_size(&self) -> Result<u8, Error> {
        Ok(1)
    }

    /// Takes the list's one entry; an empty list changes nothing. Returns
    /// DSTOffsetRequired.
    fn set_time_zone(&self, request: &SetTimeZoneRequest<'_>) -> Result<bool, Error> {
        let mut entries = request.time_zone()?.iter();
        let Some(entry) = entries.next() else {
            return Ok(false);
        };
        if entries.next().is_some() {
            return Err(ErrorCode::ResourceExhausted.into());
        }
        let entry = entry?;
        let (offset, name) = (entry.offset()?, entry.name()?);
        if entry.valid_at()? != 0 || !OFFSETS.contains(&offset) || name.is_some_and(|n| n.len() > NAME_MAX) {
            return Err(ErrorCode::ConstraintError.into());
        }
        self.take(&self.0.bridge.outdoor.zoneinfo(), offset, name)
    }

    /// DST comes from the unit's zone files.
    fn set_dst_offset(&self, _request: &SetDSTOffsetRequest<'_>) -> Result<(), Error> {
        Ok(())
    }
}

/// The daylight saving offset in effect, the unit's local offset `now`
/// past the zone's `standard` one, from now on: read again at each read.
fn dst_in_effect(standard: i64, now: i64) -> DSTOffsetEntry {
    DSTOffsetEntry { offset: (now - standard) as i32, valid_starting: 0, valid_until: None }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zones(name: &str) -> (Zones, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("nestlocal-matter-zones-{name}-{}", std::process::id()));
        for (zone, rule) in [("America/New_York", "EST5EDT,M3.2.0,M11.1.0"), ("Etc/GMT+5", "<-05>5")] {
            std::fs::create_dir_all(dir.join(zone).parent().unwrap()).unwrap();
            std::fs::write(dir.join(zone), format!("TZif2\n{rule}\n")).unwrap();
        }
        let nest = super::super::tests::nest(Default::default(), Default::default());
        nest.bridge.outdoor.use_zoneinfo(&dir);
        (Zones(nest), dir)
    }

    fn listed(z: &Zones) -> Vec<(i32, Option<String>)> {
        let mut out = Vec::new();
        z.time_zone(&mut |e| {
            out.push((e.offset, e.name.map(String::from)));
            Ok(())
        })
        .unwrap();
        out
    }

    #[test]
    fn the_dst_offset_is_the_local_offset_past_the_standard_one() {
        assert_eq!(dst_in_effect(-18_000, -14_400).offset, 3600, "New York in summer");
        assert_eq!(dst_in_effect(-18_000, -18_000).offset, 0, "in winter");
        assert_eq!(dst_in_effect(37_800, 41_400).offset, 3600, "Adelaide's half hours");
        let (z, dir) = zones("dst");
        let mut entries = Vec::new();
        z.dst_offset(&mut |e| {
            entries.push(e.clone());
            Ok(())
        })
        .unwrap();
        assert!(entries.is_empty(), "no zone yet");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_name_sets_the_units_zone_and_an_offset_alone_one_that_keeps_it() {
        let (z, dir) = zones("named");
        assert_eq!(listed(&z), [(0, None)], "the default entry");
        assert!(!z.take(&dir, -18_000, Some("America/New_York")).unwrap(), "no DST offsets needed");
        assert_eq!(listed(&z), [(-18_000, Some("America/New_York".into()))], "the standard offset");
        let answer = z.0.bridge.outdoor.answer().unwrap();
        assert_eq!(answer["location"]["timezone_long"], "America/New_York");

        // A name the unit lacks falls back to the offset, which does not
        // replace a zone by name.
        assert!(z.take(&dir, -18_000, Some("America/Nowhere")).unwrap(), "DST unknown");
        assert_eq!(z.0.bridge.outdoor.zone().as_deref(), Some("America/New_York"));

        std::fs::remove_dir_all(&dir).unwrap();

        let (z, dir) = zones("offset");
        assert!(z.take(&dir, -18_000, None).unwrap(), "DST unknown");
        assert_eq!(listed(&z), [(-18_000, Some("Etc/GMT+5".into()))]);
        assert!(z.take(&dir, 3600, None).is_err(), "no zone keeps that offset");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
