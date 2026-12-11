//! The leak check: does a task package name the source a blinded worker must not know?
//!
//! Terms come from the project (its name, the target's address or file name, names the person used
//! in the request) and from the Lead, which adds what the study found (window titles, package ids,
//! distinctive text). Text and terms are both split into lower-case words, at punctuation and at
//! the joins inside identifiers (`AcmeRaceCar`, `acme_race_car` and `acme-race-car` are all
//! `acme race car`), and a term matches where its words stand in a row. A false hit only sends the
//! package back to the Lead; a missed one tells the worker what it is rebuilding.

use super::TaskPackage;
use craft_anything_engine::workspace::{Manifest, TargetRef};
use serde::Serialize;

/// Single-word terms shorter than this are left out: they match too much ("an", "io").
pub const MIN_WORD_CHARS: usize = 3;

/// Words a web address is made of that say nothing about the site.
const ADDRESS_NOISE: &[&str] = &["www", "com", "org", "net", "io", "app", "dev", "co", "uk", "localhost"];

/// Where a denied term came from, so the Lead knows what it gave away.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The project's name.
    ProjectName,
    /// The target's web address, file or folder name.
    Target,
    /// A name the person used in their request.
    Request,
    /// Added by the Lead or the study.
    Added,
}

/// One term a package must not contain.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Term {
    words: Vec<String>,
    shown: String,
    source: Source,
}

/// A term found in a package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Leak {
    /// The field it is in (`problem`, `inputs[2]`…).
    pub field: String,
    /// The term as it was added.
    pub term: String,
    pub source: Source,
}

/// The terms one project's packages must not contain.
#[derive(Debug, Clone, Default)]
pub struct Denylist {
    terms: Vec<Term>,
}

impl Denylist {
    /// Terms from a project: its name, the target, and the names in the person's request.
    pub fn from_manifest(m: &Manifest) -> Denylist {
        Denylist::from_parts(&m.name, &m.target, &m.request)
    }

    /// Terms from a project's name, its target and the person's request.
    pub fn from_parts(name: &str, target: &TargetRef, request: &str) -> Denylist {
        let mut d = Denylist::default();
        d.add(name, Source::ProjectName);
        match target {
            TargetRef::Website { url } => {
                for part in address_parts(url) {
                    d.add(&part, Source::Target);
                }
            }
            TargetRef::Local { path } => {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    d.add(stem, Source::Target);
                }
            }
            TargetRef::None => {}
        }
        for name in names_in_request(request) {
            d.add(&name, Source::Request);
        }
        d
    }

    /// Add a term. One that is empty after splitting, or a single short word, is left out.
    pub fn add(&mut self, term: &str, source: Source) {
        let words = words(term);
        let too_short = matches!(words.as_slice(), [one] if one.chars().count() < MIN_WORD_CHARS);
        if words.is_empty() || too_short || self.terms.iter().any(|t| t.words == words) {
            return;
        }
        self.terms.push(Term { words, shown: term.trim().to_string(), source });
    }

    /// How many terms the list holds.
    pub fn len(&self) -> usize {
        self.terms.len()
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    /// The terms, as words, with how each was added and where it came from.
    pub fn terms(&self) -> impl Iterator<Item = (&[String], &str, Source)> {
        self.terms.iter().map(|t| (t.words.as_slice(), t.shown.as_str(), t.source))
    }

    /// Terms found in a file's contents. Text is read as text; anything else by its runs of
    /// printable ASCII of 4 or more characters, as `strings` reads a program. `field` names the
    /// file in what is returned.
    pub fn check_bytes(&self, field: &str, bytes: &[u8]) -> Vec<Leak> {
        let text = match std::str::from_utf8(bytes) {
            Ok(t) => t.to_string(),
            Err(_) => printable_runs(bytes),
        };
        let text_words = words(&text);
        self.terms
            .iter()
            .filter(|t| contains_run(&text_words, &t.words))
            .map(|t| Leak { field: field.to_string(), term: t.shown.clone(), source: t.source })
            .collect()
    }

    /// Every term found in any field of `pkg`, in field order.
    pub fn check(&self, pkg: &TaskPackage) -> Vec<Leak> {
        let mut out = Vec::new();
        for (field, text) in pkg.texts() {
            let text_words = words(text);
            for t in &self.terms {
                if contains_run(&text_words, &t.words) {
                    out.push(Leak { field: field.clone(), term: t.shown.clone(), source: t.source });
                }
            }
        }
        out
    }
}

/// Lower-case words of `s`, split at anything that isn't a letter or digit, at a lower-case letter
/// followed by a capital (`raceCar`), and at the last capital of a run followed by a lower-case
/// letter (`HTTPServer` is `http server`).
pub fn words(s: &str) -> Vec<String> {
    spans(s).into_iter().map(|w| w.word).collect()
}

/// A word of a text and where it stands in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    /// Byte offsets into the text: `text[start..end]` is the word as written.
    pub start: usize,
    pub end: usize,
    /// The word in lower case.
    pub word: String,
}

/// The words of `s` (as [`words`] splits them) with their byte offsets.
pub fn spans(s: &str) -> Vec<Span> {
    let mut out = Vec::new();
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    let mut cur: Option<Span> = None;
    for (i, &(at, c)) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            out.extend(cur.take());
            continue;
        }
        let prev = i.checked_sub(1).and_then(|j| chars.get(j)).map(|&(_, p)| p);
        let next = chars.get(i + 1).map(|&(_, n)| n);
        let camel = c.is_uppercase() && prev.is_some_and(|p| p.is_lowercase() || p.is_ascii_digit());
        let acronym_end = c.is_uppercase() && prev.is_some_and(char::is_uppercase) && next.is_some_and(char::is_lowercase);
        if camel || acronym_end {
            out.extend(cur.take());
        }
        let w = cur.get_or_insert_with(|| Span { start: at, end: at, word: String::new() });
        w.word.extend(c.to_lowercase());
        w.end = at + c.len_utf8();
    }
    out.extend(cur);
    out
}

/// Runs of 4 or more printable ASCII characters, one per line.
fn printable_runs(bytes: &[u8]) -> String {
    let mut out = String::new();
    for run in bytes.split(|b| !(0x20..0x7f).contains(b)) {
        if run.len() >= 4 {
            out.push_str(&String::from_utf8_lossy(run));
            out.push('\n');
        }
    }
    out
}

/// Whether `needle` stands as a run of whole words inside `hay`.
fn contains_run(hay: &[String], needle: &[String]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

/// The parts of a web address that name the site: each label of the host other than `www` and
/// the ending, and the labels joined. The path is left out: its words (`shop`, `about`) name
/// pages, not the site, and would refuse ordinary packages.
fn address_parts(url: &str) -> Vec<String> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let host = host.split(':').next().unwrap_or(host);
    let labels: Vec<&str> = host.split('.').filter(|l| !l.is_empty() && !ADDRESS_NOISE.contains(&l.to_ascii_lowercase().as_str())).collect();
    let mut out: Vec<String> = labels.iter().map(|l| l.to_string()).collect();
    if labels.len() > 1 {
        out.push(labels.join(" "));
    }
    out
}

/// Names in the person's request: quoted phrases, web addresses, and runs of two or more
/// capitalized words that don't start a sentence ("Recreate the Acme Racer menu" gives "Acme
/// Racer"). A single capitalized word is left out: it is as often a language or tool the package
/// must name ("in Rust") as the source, so the Lead adds such a name itself.
fn names_in_request(request: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (open, close) in [('"', '"'), ('\u{201c}', '\u{201d}')] {
        let mut rest = request;
        while let Some((_, after)) = rest.split_once(open) {
            let Some((inside, tail)) = after.split_once(close) else { break };
            if !inside.trim().is_empty() {
                out.push(inside.trim().to_string());
            }
            rest = tail;
        }
    }
    for token in request.split_whitespace() {
        let t = token.trim_matches(|c: char| !c.is_alphanumeric());
        let dotted = t.split('.').count() > 1 && t.split('.').all(|p| !p.is_empty()) && t.chars().any(char::is_alphabetic);
        if token.contains("://") || dotted {
            out.extend(address_parts(t));
        }
    }
    let mut run: Vec<&str> = Vec::new();
    let mut sentence_start = true;
    for token in request.split_whitespace() {
        let word = token.trim_matches(|c: char| !c.is_alphanumeric());
        let capital = word.chars().next().is_some_and(char::is_uppercase);
        if capital && !sentence_start {
            run.push(word);
        } else {
            end_run(&mut run, &mut out);
        }
        sentence_start = token.ends_with(['.', '!', '?', ':']);
        if sentence_start || token.ends_with([',', ';', ')']) {
            end_run(&mut run, &mut out);
        }
    }
    end_run(&mut run, &mut out);
    out
}

/// Keep a run of two or more capitalized words as a name, and start a new run.
fn end_run(run: &mut Vec<&str>, out: &mut Vec<String>) {
    if run.len() > 1 {
        out.push(run.join(" "));
    }
    run.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkg(problem: &str) -> TaskPackage {
        TaskPackage { problem: problem.into(), ..TaskPackage::default() }
    }

    #[test]
    fn identifiers_split_into_the_same_words_however_they_are_written() {
        let want = words("acme race car");
        for spelled in ["AcmeRaceCar", "acme_race_car", "acme-race-car", "ACME RACE CAR", "acmeRaceCar"] {
            assert_eq!(words(spelled), want, "{spelled}");
        }
        assert_eq!(words("HTTPServer2Go"), ["http", "server2", "go"]);
    }

    #[test]
    fn a_site_name_is_found_in_any_spelling_but_not_inside_another_word() {
        let d = Denylist::from_parts("Shop rebuild", &TargetRef::Website { url: "https://www.acme-racer.com/shop/index.html".into() }, "Recreate this website");
        assert!(!d.check(&pkg("Write a module AcmeRacerShop that lays out cards.")).is_empty());
        assert!(!d.check(&pkg("The page acme-racer.com loads a grid.")).is_empty());
        // "racers" is another word, and "com" and "www" say nothing about the site.
        assert!(d.check(&pkg("Lay out a grid of racers for the shop. Serve www and com pages.")).is_empty());
    }

    #[test]
    fn names_in_the_request_are_denied_but_ordinary_words_are_not() {
        let d = Denylist::from_parts("p", &TargetRef::None, "Recreate the gameplay of Acme Racer Deluxe in Rust. Keep it \"Turbo Mode\" friendly.");
        assert!(!d.check(&pkg("Implement the Turbo Mode timer.")).is_empty());
        assert!(!d.check(&pkg("Port acme_racer_deluxe physics.")).is_empty());
        // A language named alone ("in Rust") is not taken as a name of the source.
        assert!(d.check(&pkg("Write the physics step in Rust.")).is_empty());
    }

    #[test]
    fn a_local_program_is_denied_by_its_file_name_in_any_field() {
        let d = Denylist::from_parts("p", &TargetRef::Local { path: "/games/SuperBlaster.exe".into() }, "Make my own version");
        let mut p = pkg("Decode the level format.");
        p.inputs = vec![super::super::Input { from: "capture/levels.bin".into(), to: "super_blaster/levels.bin".into() }];
        let leaks = d.check(&p);
        assert_eq!(leaks.len(), 1);
        assert_eq!(leaks.first().map(|l| (l.field.as_str(), l.source)), Some(("inputs[0]", Source::Target)));
    }

    #[test]
    fn a_name_inside_a_binary_file_is_found_by_its_printable_runs() {
        let d = Denylist::from_parts("p", &TargetRef::Local { path: "/games/SuperBlaster.exe".into() }, "");
        let mut bytes = vec![0u8, 1, 2, 255];
        bytes.extend_from_slice(b"SUPER_BLASTER v1.2");
        bytes.extend_from_slice(&[0, 0, 0xfe]);
        assert_eq!(d.check_bytes("inputs[0]", &bytes).len(), 1);
        assert!(d.check_bytes("inputs[0]", b"\x00\x01plain data\x00").is_empty());
    }

    #[test]
    fn spans_point_at_the_words_as_written() {
        let text = "let AcmeRaceCar = 1;";
        let got: Vec<&str> = spans(text).iter().map(|w| text.get(w.start..w.end).unwrap_or("")).collect();
        assert_eq!(got, ["let", "Acme", "Race", "Car", "1"]);
    }

    #[test]
    fn terms_the_lead_adds_are_checked_and_short_single_words_are_ignored() {
        let mut d = Denylist::default();
        d.add("com.example.blaster", Source::Added);
        d.add("ok", Source::Added);
        assert_eq!(d.len(), 1);
        assert!(!d.check(&pkg("Read com.example.blaster's settings.")).is_empty());
        assert!(d.check(&pkg("ok")).is_empty());
    }
}
