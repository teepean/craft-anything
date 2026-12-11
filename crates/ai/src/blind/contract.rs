//! The contract that ends a blinded worker's report, and the checks it must pass before the Lead
//! sees it.
//!
//! A report is free text that ends with one fenced JSON block: the components it defines or found,
//! the constants it used and where each came from, the questions left open, and a citation for each
//! claim. A citation is an evidence id (`ev_` + 64 hex digits), a line range in an input
//! (`path:10-20`), or an address in an input (`path@0x1f00`). A contract that fails goes back to the
//! worker with [`Problems`], up to [`MAX_CORRECTIONS`] times.

use serde::{Deserialize, Serialize};

/// Times a report is sent back for correction before the step stops and the Lead is told.
pub const MAX_CORRECTIONS: u32 = 2;

/// The JSON block at the end of a report.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Contract {
    pub components: Vec<Component>,
    pub constants: Vec<Constant>,
    pub open_questions: Vec<String>,
    pub citations: Vec<Citation>,
}

/// A function, module or part the report defines or found.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Component {
    pub name: String,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub side_effects: Vec<String>,
}

/// A value the report relies on: where it came from, or marked as an estimate.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Constant {
    pub name: String,
    pub value: String,
    /// A citation (see [`Cite::parse`]); none only when `estimated`.
    pub source: Option<String>,
    pub estimated: bool,
}

/// One claim and what shows it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Citation {
    pub claim: String,
    pub at: String,
}

/// Where a citation points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cite {
    Evidence(String),
    Lines { path: String, start: u64, end: u64 },
    Address { path: String, address: u64 },
}

impl Cite {
    /// Read a citation, or `None` when it is none of the three forms.
    pub fn parse(s: &str) -> Option<Cite> {
        let s = s.trim();
        if s.starts_with("ev_") {
            return craft_anything_evidence::is_evidence_id(s).then(|| Cite::Evidence(s.to_string()));
        }
        if let Some((path, addr)) = s.rsplit_once('@') {
            let hex = addr.strip_prefix("0x").or_else(|| addr.strip_prefix("0X"))?;
            let address = u64::from_str_radix(hex, 16).ok()?;
            return (!path.is_empty()).then(|| Cite::Address { path: path.to_string(), address });
        }
        let (path, range) = s.rsplit_once(':')?;
        let (a, b) = range.split_once('-').unwrap_or((range, range));
        let (start, end) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
        (!path.is_empty()).then(|| Cite::Lines { path: path.to_string(), start, end })
    }
}

/// Why a contract can't be accepted, in words the worker can act on.
pub type Problems = Vec<String>;

/// What a contract is checked against: the evidence that exists and the files the worker had.
pub struct Known<'a> {
    pub evidence: &'a dyn Fn(&str) -> bool,
    pub inputs: &'a [String],
}

/// Take the contract from the end of a report: the last fenced block marked `json`.
pub fn from_report(report: &str) -> Result<Contract, Problems> {
    let Some(start) = report.rfind("```json") else {
        return Err(vec!["The report has no contract: end it with a ```json block.".into()]);
    };
    let body = report.get(start + "```json".len()..).unwrap_or("");
    let Some((json, _)) = body.split_once("```") else {
        return Err(vec!["The contract's ```json block isn't closed with ```.".into()]);
    };
    serde_json::from_str(json.trim()).map_err(|e| vec![format!("The contract isn't valid: {e}.")])
}

/// Check a contract. Every problem is named at once.
pub fn check(c: &Contract, known: &Known) -> Result<(), Problems> {
    let mut problems = Problems::new();
    for (i, comp) in c.components.iter().enumerate() {
        if comp.name.trim().is_empty() {
            problems.push(format!("components[{i}] has no name."));
        }
    }
    for (i, k) in c.constants.iter().enumerate() {
        match k.source.as_deref() {
            Some(src) => cite_problem(&mut problems, &format!("constants[{i}].source"), src, known),
            None if !k.estimated => problems.push(format!("constants[{i}] ({}) has no source; cite one or mark it estimated.", k.name)),
            None => {}
        }
    }
    for (i, cit) in c.citations.iter().enumerate() {
        if cit.claim.trim().is_empty() {
            problems.push(format!("citations[{i}] has no claim."));
        }
        cite_problem(&mut problems, &format!("citations[{i}]"), &cit.at, known);
    }
    if problems.is_empty() { Ok(()) } else { Err(problems) }
}

fn cite_problem(problems: &mut Problems, field: &str, at: &str, known: &Known) {
    let had = |path: &str| known.inputs.iter().any(|p| p.trim() == path.trim());
    match Cite::parse(at) {
        None => problems.push(format!("{field}: {at:?} isn't a citation (an evidence id, path:start-end, or path@0xaddress).")),
        Some(Cite::Evidence(id)) if !(known.evidence)(&id) => problems.push(format!("{field}: evidence {id} doesn't exist.")),
        Some(Cite::Lines { path, .. } | Cite::Address { path, .. }) if !had(&path) => {
            problems.push(format!("{field}: {path:?} isn't one of the inputs."));
        }
        Some(Cite::Lines { start, end, .. }) if start == 0 || start > end => {
            problems.push(format!("{field}: lines {start}-{end} aren't a range (lines count from 1)."));
        }
        Some(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EV: &str = "ev_00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

    fn known<'a>(inputs: &'a [String], f: &'a dyn Fn(&str) -> bool) -> Known<'a> {
        Known { evidence: f, inputs }
    }

    #[test]
    fn the_three_citation_forms_are_read_and_others_are_not() {
        assert_eq!(Cite::parse(EV), Some(Cite::Evidence(EV.into())));
        assert!(matches!(Cite::parse("src/a.c:10-20"), Some(Cite::Lines { start: 10, end: 20, .. })));
        assert!(matches!(Cite::parse("game.bin@0x1F00"), Some(Cite::Address { address: 0x1f00, .. })));
        for bad in ["ev_short", "a.c:ten", "@0x10", "x@1f00", "just words"] {
            assert_eq!(Cite::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_report_s_last_json_block_is_its_contract() {
        let report = format!(
            "Found it.\n```json\n{{\"open_questions\":[\"old\"]}}\n```\nMore.\n```json\n{{\"citations\":[{{\"claim\":\"c\",\"at\":\"{EV}\"}}]}}\n```\n"
        );
        let c = from_report(&report).unwrap();
        assert!(c.open_questions.is_empty() && c.citations.len() == 1);
        assert!(from_report("no contract here").is_err());
        assert!(from_report("```json\n{\"unknown_field\": 1}\n```").is_err());
    }

    #[test]
    fn citations_must_point_at_what_the_worker_had() {
        let inputs = vec!["level.bin".to_string()];
        let exists = |id: &str| id == EV;
        let c = Contract {
            constants: vec![
                Constant { name: "tile".into(), value: "16".into(), source: Some("level.bin@0x10".into()), estimated: false },
                Constant { name: "gravity".into(), value: "9.8".into(), source: None, estimated: true },
                Constant { name: "speed".into(), value: "3".into(), source: None, estimated: false },
            ],
            citations: vec![
                Citation { claim: "ok".into(), at: EV.into() },
                Citation { claim: "missing evidence".into(), at: EV.replace('0', "1") },
                Citation { claim: "not an input".into(), at: "other.bin:1-2".into() },
                Citation { claim: "backwards".into(), at: "level.bin:9-3".into() },
            ],
            ..Contract::default()
        };
        let problems = check(&c, &known(&inputs, &exists)).unwrap_err();
        let joined = problems.join("\n");
        assert_eq!(problems.len(), 4, "{joined}");
        for part in ["constants[2]", "citations[1]", "citations[2]", "citations[3]"] {
            assert!(joined.contains(part), "{part} missing from: {joined}");
        }
        let good = Contract { constants: c.constants[..2].to_vec(), citations: c.citations[..1].to_vec(), ..Contract::default() };
        assert!(check(&good, &known(&inputs, &exists)).is_ok());
    }
}
