//! Keep nlclient's service tier when replacing its service URLs. A tier
//! change tells nlclient to discard cached buckets, including paired sensors.

use crate::nlclient::nlsettings;

/// The saved tier, or the existing local default when none can be read.
pub fn read(path: &str) -> String {
    let bytes = std::fs::read(path).unwrap_or_default();
    nlsettings::value(&bytes, "cz_tier")
        .and_then(|value| std::str::from_utf8(value).ok())
        .filter(|value| !value.is_empty())
        .unwrap_or("local")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_stock_and_existing_local_tiers_without_changing_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.config");
        for tier in ["production", "local", "staging-1"] {
            let bytes = format!(r#"<settings><s key="cz_tier" value="{tier}"/></settings>"#);
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(read(path.to_str().unwrap()), tier);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn falls_back_when_no_readable_tier_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.config");
        assert_eq!(read(path.to_str().unwrap()), "local");
        for bytes in [
            &b"<settings/>"[..],
            br#"<settings><s key="cz_tier" value=""/></settings>"#,
            b"<settings><s key=\"cz_tier\" value=\"\xff\"/></settings>",
        ] {
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(read(path.to_str().unwrap()), "local");
        }
    }

    #[test]
    fn latin1_settings_do_not_hide_the_saved_tier() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.config");
        std::fs::write(
            &path,
            b"<settings><s key=\"name\" value=\"Caf\xe9\"/><s key=\"cz_tier\" value=\"production\"/></settings>",
        )
        .unwrap();
        assert_eq!(read(path.to_str().unwrap()), "production");
    }
}
