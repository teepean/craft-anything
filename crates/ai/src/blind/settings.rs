//! `[ai.blind]` in `config.toml`: whether builds use blinded workers, and whether what they are sent
//! is anonymized.
//!
//! ```toml
//! [ai.blind]
//! enabled = false     # blinded workers; off by default
//! parallel = 2        # workers of one project at the same time
//! anonymize = false   # the "Anonymized" switch: rename names before a worker sees them
//! ```

use serde::{Deserialize, Serialize};

/// Most workers one project may run at once, whatever the setting says.
pub const MAX_PARALLEL: usize = 8;

/// Blinded-worker settings. Everything is off until the person turns it on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BlindSettings {
    /// Builds hand steps to blinded workers. Off: builds run as they always have.
    pub enabled: bool,
    /// Workers of one project that may work at the same time. Read through
    /// [`BlindSettings::parallel`].
    pub parallel: usize,
    /// The "Anonymized" switch. On: names of the source (product, site, file and symbol names) are
    /// replaced with stand-ins in what a worker is sent, and put back in what it returns. Off: the
    /// worker is still told only the task, and the leak check still refuses a package that names
    /// the source, but nothing is renamed.
    pub anonymize: bool,
}

impl Default for BlindSettings {
    fn default() -> Self {
        BlindSettings { enabled: false, parallel: 2, anonymize: false }
    }
}

impl BlindSettings {
    /// Workers at once: at least 1 and at most [`MAX_PARALLEL`].
    pub fn parallel(&self) -> usize {
        self.parallel.clamp(1, MAX_PARALLEL)
    }

    /// Whether these are the defaults, so a config that never set them doesn't gain a section.
    pub fn is_default(&self) -> bool {
        *self == BlindSettings::default()
    }

    /// Anonymize what is sent: only when blinded workers are on and the switch is on.
    pub fn anonymizes(&self) -> bool {
        self.enabled && self.anonymize
    }
}

/// The settings as `config.toml`'s `[ai]` table holds them.
pub fn read_from(ai: &toml::Table) -> BlindSettings {
    ai.get("blind").and_then(|v| v.clone().try_into().ok()).unwrap_or_default()
}

/// Put `s` into `config.toml`'s `[ai]` table, leaving its other keys as they are. The defaults
/// take the section out.
pub fn write_into(ai: &mut toml::Table, s: &BlindSettings) {
    if s.is_default() {
        ai.remove("blind");
    } else if let Ok(v) = toml::Value::try_from(s) {
        ai.insert("blind".into(), v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_does_nothing_unless_blinded_workers_are_on() {
        assert!(!BlindSettings::default().anonymizes());
        assert!(!BlindSettings { anonymize: true, ..BlindSettings::default() }.anonymizes());
        assert!(BlindSettings { enabled: true, anonymize: true, ..BlindSettings::default() }.anonymizes());
    }

    #[test]
    fn a_config_that_never_set_them_gains_no_section_and_a_set_one_is_read() {
        let saved = crate::AiConfig::default().to_table().unwrap();
        assert!(!saved.contains_key("blind"), "{saved:?}");
        let t: toml::Table = toml::from_str("[blind]\nenabled = true\nanonymize = true\n").unwrap();
        assert!(crate::AiConfig::from_table(&t).unwrap().blind.anonymizes());
    }

    #[test]
    fn writing_the_section_leaves_the_rest_of_the_ai_table_alone() {
        let mut ai: toml::Table = toml::from_str("fallback_chain = [\"A\"]\n[roles]\nlead = \"A\"\n").unwrap();
        let on = BlindSettings { enabled: true, anonymize: true, ..BlindSettings::default() };
        write_into(&mut ai, &on);
        assert_eq!(read_from(&ai), on);
        assert!(ai.contains_key("fallback_chain") && ai.contains_key("roles"));
        write_into(&mut ai, &BlindSettings::default());
        assert!(!ai.contains_key("blind"), "the defaults take the section out");
    }

    #[test]
    fn parallel_stays_within_bounds() {
        let at = |n| BlindSettings { parallel: n, ..BlindSettings::default() }.parallel();
        assert!(at(0) >= 1);
        assert!(at(10_000) <= MAX_PARALLEL);
    }
}
