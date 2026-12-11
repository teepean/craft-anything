//! Blinded workers: what a Lead may hand to a worker that must not know which product, project or
//! request its work belongs to (plan: `docs/blind-workers.md`).
//!
//! A worker that recognizes the program it is rebuilding tends to reproduce code it has seen
//! instead of deriving its own. A [`TaskPackage`] carries only the technical problem; [`leak`]
//! refuses a package that names the source, and [`contract`] checks what the worker sends back.
//!
//! Phase 1 holds the types and checks only: nothing starts a worker yet, and
//! [`settings::BlindSettings`] is off by default.

pub mod contract;
pub mod leak;
pub mod settings;

use craft_anything_evidence::ToolError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Longest `problem` text, in characters.
pub const MAX_PROBLEM_CHARS: usize = 8_000;
/// Longest single entry of a list field (a fact, a question, a constraint), in characters.
pub const MAX_ITEM_CHARS: usize = 1_000;
/// Longest `interface` text, in characters.
pub const MAX_INTERFACE_CHARS: usize = 8_000;
/// Most entries in one list field.
pub const MAX_ITEMS: usize = 50;
/// Most input files in one package.
pub const MAX_INPUTS: usize = 200;

/// What a worker may do with its step folder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Read the inputs and report; write nothing.
    #[default]
    Analyse,
    /// Write code in its own step folder (never in `app/`) and report.
    Implement,
}

/// A fact the Lead has already established, with the evidence that shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct KnownFact {
    /// The fact, stated without naming the source.
    pub fact: String,
    /// The evidence record (`ev_` + 64 hex digits) that shows it, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

/// Everything one blinded worker is told, and nothing else.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskPackage {
    /// The technical problem on its own: given these inputs, produce output with these
    /// properties. Never a product, brand, title, author or site name, never "recreate", "clone"
    /// or "like X", and never the person's request or why the work is done.
    pub problem: String,
    /// Facts already established, each with its evidence id when there is one.
    #[serde(default)]
    pub known: Vec<KnownFact>,
    /// Files the worker may read, relative to its step folder.
    #[serde(default)]
    pub inputs: Vec<String>,
    /// What the report must answer, asked without suggesting an answer.
    #[serde(default)]
    pub questions: Vec<String>,
    /// What the worker must respect: language, stack, limits, licence rules.
    #[serde(default)]
    pub constraints: Vec<String>,
    /// Signatures or a file layout the result must fit; may be empty.
    #[serde(default)]
    pub interface: String,
    #[serde(default)]
    pub mode: Mode,
}

impl TaskPackage {
    /// Check the package's shape: a problem, sizes within bounds, input paths that stay inside the
    /// step folder, evidence ids that are ids. Says every problem at once, so the Lead can fix
    /// them in one go. Whether it names the source is [`leak::Denylist::check`]'s job.
    pub fn validate(&self) -> Result<(), ToolError> {
        let mut problems = Vec::new();
        if self.problem.trim().is_empty() {
            problems.push("`problem` is empty: say what this step must find out or produce.".to_string());
        }
        too_long(&mut problems, "problem", &self.problem, MAX_PROBLEM_CHARS);
        too_long(&mut problems, "interface", &self.interface, MAX_INTERFACE_CHARS);
        too_many(&mut problems, "known", self.known.len(), MAX_ITEMS);
        too_many(&mut problems, "questions", self.questions.len(), MAX_ITEMS);
        too_many(&mut problems, "constraints", self.constraints.len(), MAX_ITEMS);
        too_many(&mut problems, "inputs", self.inputs.len(), MAX_INPUTS);
        for (i, k) in self.known.iter().enumerate() {
            too_long(&mut problems, &format!("known[{i}]"), &k.fact, MAX_ITEM_CHARS);
            if let Some(id) = k.evidence.as_deref().filter(|id| !craft_anything_evidence::is_evidence_id(id)) {
                problems.push(format!("known[{i}]: {id:?} isn't an evidence id (`ev_` and 64 hex digits)."));
            }
        }
        for (field, list) in [("questions", &self.questions), ("constraints", &self.constraints)] {
            for (i, item) in list.iter().enumerate() {
                too_long(&mut problems, &format!("{field}[{i}]"), item, MAX_ITEM_CHARS);
            }
        }
        for (i, path) in self.inputs.iter().enumerate() {
            if let Some(why) = outside_step_folder(path) {
                problems.push(format!("inputs[{i}] {path:?} {why}"));
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(ToolError::invalid(format!("The task package can't be sent: {}", problems.join(" ")))
                .with_remediation("Fix these fields and send the package again."))
        }
    }

    /// Every text the worker would read, with the field it is in, for checks that look at all of it.
    pub fn texts(&self) -> Vec<(String, &str)> {
        let mut out = vec![("problem".to_string(), self.problem.as_str()), ("interface".to_string(), self.interface.as_str())];
        out.extend(self.known.iter().enumerate().map(|(i, k)| (format!("known[{i}]"), k.fact.as_str())));
        out.extend(self.inputs.iter().enumerate().map(|(i, s)| (format!("inputs[{i}]"), s.as_str())));
        out.extend(self.questions.iter().enumerate().map(|(i, s)| (format!("questions[{i}]"), s.as_str())));
        out.extend(self.constraints.iter().enumerate().map(|(i, s)| (format!("constraints[{i}]"), s.as_str())));
        out
    }
}

fn too_long(problems: &mut Vec<String>, field: &str, text: &str, max: usize) {
    let n = text.chars().count();
    if n > max {
        problems.push(format!("`{field}` is {n} characters; at most {max}."));
    }
}

fn too_many(problems: &mut Vec<String>, field: &str, n: usize, max: usize) {
    if n > max {
        problems.push(format!("`{field}` has {n} entries; at most {max}."));
    }
}

/// Why `path` would reach outside the step folder, or `None` when it stays inside.
fn outside_step_folder(path: &str) -> Option<&'static str> {
    let p = path.trim();
    if p.is_empty() {
        return Some("is empty.");
    }
    // Both separators, whatever this computer uses: a package may be written on another one.
    if p.starts_with('/') || p.starts_with('\\') || p.chars().nth(1) == Some(':') {
        return Some("is absolute; give it relative to the step folder.");
    }
    if p.split(['/', '\\']).any(|part| part == "..") {
        return Some("leaves the step folder with `..`.");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package() -> TaskPackage {
        TaskPackage { problem: "Decode the attached level files into a grid of tiles.".into(), inputs: vec!["levels/01.bin".into()], ..TaskPackage::default() }
    }

    #[test]
    fn a_plain_package_is_accepted() {
        assert!(package().validate().is_ok());
    }

    #[test]
    fn every_problem_is_named_at_once() {
        let bad = TaskPackage {
            problem: " ".into(),
            inputs: vec!["../secret.txt".into(), "/etc/passwd".into(), "C:\\x".into()],
            known: vec![KnownFact { fact: "tiles are 16 px".into(), evidence: Some("ev_nothex".into()) }],
            ..TaskPackage::default()
        };
        let msg = bad.validate().unwrap_err().message;
        for part in ["`problem` is empty", "inputs[0]", "inputs[1]", "inputs[2]", "known[0]"] {
            assert!(msg.contains(part), "{part} missing from: {msg}");
        }
    }

    #[test]
    fn a_package_with_fields_it_does_not_know_is_refused() {
        // The Lead can't slip the request or the target into a field the checks don't read.
        let json = serde_json::json!({"problem": "p", "request": "make it like the original"});
        assert!(serde_json::from_value::<TaskPackage>(json).is_err());
    }
}
