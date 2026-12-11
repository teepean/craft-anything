//! The "Anonymized" switch ([`super::settings::BlindSettings::anonymize`]): names of the source are
//! replaced with stand-ins in what a blinded worker is sent, and put back in what it returns.
//!
//! The names are the project's [`Denylist`] terms. Each gets a stand-in of two words, `nym` and a
//! letter code (`nym a`, `nym b`, … `nym aa`), kept in `blind/map.json` in the project so a project
//! always uses the same ones. A name is found however it is written, as the leak check finds it,
//! and its stand-in is written the same way: `AcmeRacer` becomes `NymA`, `acme_racer` `nym_a`,
//! `ACME-RACER` `NYM-A`. Numbers, sizes and file structure are never touched.
//!
//! The map never goes into a step folder. Code a worker wrote keeps its stand-in names unless the
//! person chooses otherwise; reports and contracts are put back before the Lead reads them.

use super::leak::{Denylist, Span, spans};
use craft_anything_evidence::ToolError;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// The first word of every stand-in. Short and unusual, so putting names back doesn't touch the
/// worker's own words.
pub const STAND_IN_WORD: &str = "nym";

/// Where a project keeps its map, relative to its folder.
pub const MAP_FILE: &str = "blind/map.json";

/// One name and its stand-in, each as lower-case words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub name: Vec<String>,
    pub stand_in: Vec<String>,
}

/// A project's names and their stand-ins.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Map {
    pub entries: Vec<Entry>,
}

impl Map {
    /// The project's map, or an empty one when it has none yet.
    pub fn load(project: &Path) -> Result<Map, ToolError> {
        let path = project.join(MAP_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|e| ToolError::invalid(format!("{} can't be read: {e}", path.display())).with_remediation("Remove it to start a new map.")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::default()),
            Err(e) => Err(ToolError::io(path.display(), e)),
        }
    }

    pub fn save(&self, project: &Path) -> Result<(), ToolError> {
        let path = project.join(MAP_FILE);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| ToolError::io(dir.display(), e))?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| ToolError::internal(format!("saving the name map: {e}")))?;
        std::fs::write(&path, text).map_err(|e| ToolError::io(path.display(), e))
    }

    /// Give every term of `deny` that has none a stand-in, in the order they were added.
    pub fn cover(&mut self, deny: &Denylist) {
        for (words, _, _) in deny.terms() {
            if self.entries.iter().any(|e| e.name == words) {
                continue;
            }
            let code = letter_code(self.entries.len());
            self.entries.push(Entry { name: words.to_vec(), stand_in: vec![STAND_IN_WORD.to_string(), code] });
        }
    }

    /// `text` with every name replaced by its stand-in.
    pub fn hide(&self, text: &str) -> String {
        rewrite(text, self.entries.iter().map(|e| (&e.name, &e.stand_in)))
    }

    /// `text` with every stand-in replaced by its name.
    pub fn reveal(&self, text: &str) -> String {
        rewrite(text, self.entries.iter().map(|e| (&e.stand_in, &e.name)))
    }
}

/// `a`, `b`, … `z`, `aa`, `ab`, …: the n-th letter code (from 0).
fn letter_code(mut n: usize) -> String {
    let mut out = Vec::new();
    loop {
        out.push(char::from(b'a' + u8::try_from(n % 26).unwrap_or(0)));
        n /= 26;
        if n == 0 {
            break;
        }
        n -= 1;
    }
    out.iter().rev().collect()
}

/// Characters that may join the words of one name (`acme_racer`, `acme-racer`, `acme racer`,
/// `acme.racer`); none at all is a camel-case join.
const JOINERS: [char; 4] = ['_', '-', ' ', '.'];

/// Replace each run of words that equals a `from` with its `to`, written in the run's style. Longer
/// names are tried first, so `acme racer deluxe` wins over `acme racer`.
fn rewrite<'a>(text: &str, pairs: impl Iterator<Item = (&'a Vec<String>, &'a Vec<String>)>) -> String {
    let mut pairs: Vec<(&Vec<String>, &Vec<String>)> = pairs.filter(|(from, _)| !from.is_empty()).collect();
    pairs.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
    let words = spans(text);
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut i = 0;
    while i < words.len() {
        let found = pairs.iter().find(|(from, _)| run_at(text, &words, i, from));
        match (found, words.get(i)) {
            (Some((from, to)), Some(first)) => {
                let last = words.get(i + from.len() - 1).unwrap_or(first);
                let written = text.get(first.start..last.end).unwrap_or("");
                out.push_str(text.get(copied..first.start).unwrap_or(""));
                out.push_str(&in_style_of(written, to));
                copied = last.end;
                i += from.len();
            }
            _ => i += 1,
        }
    }
    out.push_str(text.get(copied..).unwrap_or(""));
    out
}

/// Whether `from` stands at word `i`, its words joined only by [`JOINERS`] or nothing.
fn run_at(text: &str, words: &[Span], i: usize, from: &[String]) -> bool {
    let Some(run) = words.get(i..i + from.len()) else { return false };
    if run.iter().zip(from).any(|(w, f)| &w.word != f) {
        return false;
    }
    run.windows(2).all(|pair| match pair {
        [a, b] => text.get(a.end..b.start).is_some_and(|gap| gap.is_empty() || (gap.chars().count() == 1 && gap.chars().all(|c| JOINERS.contains(&c)))),
        _ => true,
    })
}

/// `to` written the way `written` is: its joiner, and upper, title or lower case.
fn in_style_of(written: &str, to: &[String]) -> String {
    let joiner = written.chars().find(|c| JOINERS.contains(c));
    let letters: Vec<char> = written.chars().filter(|c| c.is_alphabetic()).collect();
    let upper = letters.len() > 1 && letters.iter().all(|c| c.is_uppercase());
    let title = letters.first().is_some_and(|c| c.is_uppercase());
    let cap = |w: &str| {
        let mut cs = w.chars();
        cs.next().map(|c| c.to_uppercase().chain(cs).collect::<String>()).unwrap_or_default()
    };
    if upper {
        return to.iter().map(|w| w.to_uppercase()).collect::<Vec<_>>().join(&joiner.map(String::from).unwrap_or_default());
    }
    match joiner {
        Some(j) if title => to.iter().map(|w| cap(w)).collect::<Vec<_>>().join(&j.to_string()),
        Some(j) => to.join(&j.to_string()),
        None if title => to.iter().map(|w| cap(w)).collect(),
        None => to.iter().enumerate().map(|(n, w)| if n == 0 { w.clone() } else { cap(w) }).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blind::leak::Source;

    fn map(terms: &[&str]) -> Map {
        let mut d = Denylist::default();
        for t in terms {
            d.add(t, Source::Added);
        }
        let mut m = Map::default();
        m.cover(&d);
        m
    }

    #[test]
    fn a_name_is_hidden_in_every_spelling_and_keeps_that_spelling() {
        let m = map(&["Acme Racer"]);
        let text = "class AcmeRacer; let acme_racer = load(\"acme-racer.cfg\"); const ACME_RACER = 1; // Acme Racer, acmeRacer";
        let hidden = m.hide(text);
        assert_eq!(hidden, "class NymA; let nym_a = load(\"nym-a.cfg\"); const NYM_A = 1; // Nym A, nymA");
        assert_eq!(m.reveal(&hidden), text, "putting the names back gives the text as it was");
    }

    #[test]
    fn longer_names_win_and_other_words_are_left_alone() {
        let m = map(&["Acme Racer", "Acme Racer Deluxe"]);
        let hidden = m.hide("AcmeRacerDeluxe beats AcmeRacer; acme alone and racers stay.");
        assert!(hidden.starts_with("NymB beats NymA;"), "{hidden}");
        assert!(hidden.ends_with("acme alone and racers stay."), "{hidden}");
    }

    #[test]
    fn numbers_and_structure_are_never_changed() {
        let m = map(&["Blaster"]);
        let json = r#"{"blaster": {"speed": 3.5, "size": [16, 16], "offset": "0x1f"}}"#;
        let before: serde_json::Value = serde_json::from_str(json).unwrap();
        let after: serde_json::Value = serde_json::from_str(&m.hide(json)).unwrap();
        let only = |v: &serde_json::Value| v.as_object().and_then(|o| o.values().next()).cloned();
        assert_eq!(only(&after), only(&before), "the values under the renamed key are unchanged");
        assert!(after.get("blaster").is_none());
    }

    #[test]
    fn stand_ins_are_stable_and_the_map_survives_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let mut d = Denylist::default();
        d.add("First Name", Source::Added);
        let mut m = Map::load(dir.path()).unwrap();
        m.cover(&d);
        m.save(dir.path()).unwrap();
        d.add("Second Name", Source::Added);
        let mut again = Map::load(dir.path()).unwrap();
        again.cover(&d);
        assert_eq!(again.entries.first(), m.entries.first(), "an earlier name keeps its stand-in");
        assert_eq!(again.entries.len(), 2);
        assert_ne!(again.entries.first().map(|e| &e.stand_in), again.entries.get(1).map(|e| &e.stand_in));
    }

    #[test]
    fn letter_codes_never_repeat() {
        let codes: std::collections::BTreeSet<String> = (0..2000).map(letter_code).collect();
        assert_eq!(codes.len(), 2000);
        assert_eq!((letter_code(0), letter_code(25), letter_code(26)), ("a".into(), "z".into(), "aa".into()));
    }
}
