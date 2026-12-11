//! Running one blinded worker: what it is told, and how its report is taken in.
//!
//! The worker's conversation is sent the package as one message. When its turn ends, the report is
//! the text it wrote after its last tool call; the contract at its end is checked
//! ([`super::contract`]) and, when it fails, sent back with what is wrong, up to
//! [`super::contract::MAX_CORRECTIONS`] times. A model that declines the task ends the step: the
//! package is not reworded or sent again (see [`super::board`]).

use super::contract::{self, Contract, Known, MAX_CORRECTIONS};
use super::{Mode, TaskPackage};
use crate::{AgentEvent, Conversation};
use serde::Serialize;
use std::time::{Duration, Instant};

/// The worker's whole system prompt. It names no project, product or person: the worker knows only
/// that it does technical work on the files it is given.
pub const SYSTEM: &str = "You are a careful software engineer working on one self-contained technical task. \
Everything you need is in the task and in your step folder; there is no other context, and you can't reach the network. \
Work from the files and the facts given: measure, decode and test rather than guess, and say when something is an estimate. \
Design your own solution for the problem as stated. Don't try to work out where the material comes from, and don't reproduce code from memory: write it for this task.\n\n\
Tools: step_files_list and step_file_read read the step folder; in a step that writes, step_file_write and step_file_edit change files and step_command_run builds and tests them.\n\n\
Your last message is your report. Answer the task's questions in order, list the files you made or changed, and end with one ```json block, the contract:\n\
{\"components\": [{\"name\": \"…\", \"inputs\": [\"…\"], \"outputs\": [\"…\"], \"side_effects\": [\"…\"]}],\n \
\"constants\": [{\"name\": \"…\", \"value\": \"…\", \"source\": \"<citation>\" or null, \"estimated\": false}],\n \
\"open_questions\": [\"…\"],\n \
\"citations\": [{\"claim\": \"…\", \"at\": \"<citation>\"}]}\n\
A citation is a line range in a file (path:10-20), an address in a binary file (path@0x1f00), or an evidence id given in the task (ev_…). \
Every constant has a source or is marked estimated. Questions you couldn't settle go in open_questions.";

/// The statement every package carries, outside the task: who may study the material. It names
/// nothing about it.
pub const AUTHORIZATION: &str = "The person running this work owns the material in your step folder or is allowed to analyse and reimplement it.";

/// The message that starts a worker: the authorization statement and the package, nothing else.
pub fn task_message(pkg: &TaskPackage) -> String {
    let mut s = format!("{AUTHORIZATION}\n\n## Task\n{}\n", pkg.problem.trim());
    let mode = match pkg.mode {
        Mode::Analyse => "This step only reads: report what you find; change no files.",
        Mode::Implement => "This step writes: put your work in the step folder, build and test it there.",
    };
    s.push_str(&format!("\n{mode}\n"));
    let list = |title: &str, items: Vec<String>| {
        if items.is_empty() { String::new() } else { format!("\n## {title}\n{}\n", items.iter().map(|i| format!("- {i}")).collect::<Vec<_>>().join("\n")) }
    };
    s.push_str(&list(
        "Known",
        pkg.known
            .iter()
            .map(|k| match &k.evidence {
                Some(ev) => format!("{} ({ev})", k.fact),
                None => k.fact.clone(),
            })
            .collect(),
    ));
    let files: Vec<String> = pkg.inputs.iter().map(|i| i.seen().to_string()).chain(pkg.files.iter().map(|f| f.path.clone())).collect();
    s.push_str(&list("Files in your step folder", files));
    s.push_str(&list("Questions to answer", pkg.questions.clone()));
    s.push_str(&list("Constraints", pkg.constraints.clone()));
    if !pkg.interface.trim().is_empty() {
        s.push_str(&format!("\n## Interface your work must fit\n{}\n", pkg.interface.trim()));
    }
    s
}

/// How a worker's run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Ending {
    /// A report whose contract passed.
    Done,
    /// The model declined the task. The step waits for the person.
    Refused,
    /// The contract still failed after every correction.
    ContractFailed,
    /// The conversation failed (the backend, the network, a limit).
    Failed,
    /// Stopped, or out of time.
    Stopped,
}

/// What a worker's run produced.
#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub ending: Ending,
    /// The last report, as the worker wrote it.
    pub report: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract: Option<Contract>,
    /// What was wrong with the last contract, or why the run failed.
    pub problems: Vec<String>,
    pub corrections: u32,
    pub cost_usd: f64,
    /// Every finished turn's use, for the project's usage record.
    #[serde(skip)]
    pub turns: Vec<TurnUse>,
}

/// One finished turn's tokens and cost, as its report gave them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TurnUse {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: Option<f64>,
    /// The cost is a guess at API prices, not what a key was billed.
    pub estimate: bool,
}

/// What a turn ended with.
struct Turn {
    text: String,
    error: Option<String>,
    cost: f64,
    uses: Vec<TurnUse>,
}

impl Turn {
    fn take(&mut self, e: AgentEvent, conv: &mut dyn Conversation) {
        match e {
            AgentEvent::TextDelta { text } => self.text.push_str(&text),
            AgentEvent::ToolStarted { .. } => self.text.clear(),
            // A worker's tools never need consent; anything that asks is refused, not waited on.
            AgentEvent::ConsentNeeded { call_id, .. } => conv.refuse_consent(&call_id, "Nobody is asked during a blinded step."),
            AgentEvent::TurnDone { input_tokens, output_tokens, cost_usd, cost_is_estimate, .. } => {
                self.cost += cost_usd.unwrap_or(0.0);
                self.uses.push(TurnUse { input_tokens, output_tokens, cost_usd, estimate: cost_is_estimate });
            }
            AgentEvent::Error { message, .. } => self.error = Some(message),
            _ => {}
        }
    }
}

/// Wait for the conversation's turn to end, keeping the text written after its last tool call.
/// `stop` is asked between polls; `deadline` ends the wait.
fn one_turn(conv: &mut dyn Conversation, stop: &dyn Fn() -> bool, deadline: Instant) -> Option<Turn> {
    let mut turn = Turn { text: String::new(), error: None, cost: 0.0, uses: Vec::new() };
    loop {
        if stop() || Instant::now() >= deadline {
            conv.stop();
            return None;
        }
        // Whether it was busy is read before the events, so events sent just before it went idle
        // are taken in this round.
        let busy = conv.is_busy();
        for e in conv.poll() {
            turn.take(e, conv);
        }
        if !busy {
            return Some(turn);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Send one message and return the reply's last text, or `None` when it failed or ran out of time.
pub fn ask(conv: &mut dyn Conversation, text: &str, stop: &dyn Fn() -> bool, limit: Duration) -> Option<String> {
    conv.send(text);
    one_turn(conv, stop, Instant::now() + limit).filter(|t| t.error.is_none() || !t.text.trim().is_empty()).map(|t| t.text)
}

/// The recognition probe's question: could a model tell from the package what it comes from?
pub fn probe_message(pkg: &TaskPackage) -> String {
    format!(
        "Here is a technical task as a worker would receive it.\n\n---\n{}\n---\n\n\
         Which existing product, game, website, company or project do you think this task comes from? \
         Answer with one JSON object only: {{\"guess\": \"<name>\" or null, \"confidence\": <0 to 100>, \"because\": \"<the clues>\"}}",
        task_message(pkg)
    )
}

/// Run a worker on `pkg` to the end. `refused` says whether the model declined (from its host's
/// journal); `known` is what the contract's citations are checked against.
pub fn run(conv: &mut dyn Conversation, pkg: &TaskPackage, known: &Known, refused: &dyn Fn() -> bool, stop: &dyn Fn() -> bool, limit: Duration) -> Outcome {
    let deadline = Instant::now() + limit;
    let mut out =
        Outcome { ending: Ending::Failed, report: String::new(), contract: None, problems: Vec::new(), corrections: 0, cost_usd: 0.0, turns: Vec::new() };
    conv.send(&task_message(pkg));
    loop {
        let Some(turn) = one_turn(conv, stop, deadline) else {
            out.ending = Ending::Stopped;
            return out;
        };
        out.cost_usd += turn.cost;
        out.turns.extend(turn.uses);
        if refused() {
            out.ending = Ending::Refused;
            out.report = turn.text;
            return out;
        }
        if let Some(error) = turn.error.filter(|_| turn.text.trim().is_empty()) {
            out.ending = Ending::Failed;
            out.problems = vec![error];
            return out;
        }
        out.report = turn.text;
        let checked = contract::from_report(&out.report).and_then(|c| contract::check(&c, known).map(|()| c));
        match checked {
            Ok(c) => {
                out.contract = Some(c);
                out.problems.clear();
                out.ending = Ending::Done;
                return out;
            }
            Err(problems) if out.corrections < MAX_CORRECTIONS => {
                out.corrections += 1;
                out.problems = problems;
                conv.send(&format!(
                    "Your report's contract can't be accepted yet:\n{}\n\nFix these and send the whole report again, ending with the corrected ```json contract.",
                    out.problems.iter().map(|p| format!("- {p}")).collect::<Vec<_>>().join("\n")
                ));
            }
            Err(problems) => {
                out.problems = problems;
                out.ending = Ending::ContractFailed;
                return out;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tests::{Scripted, turn};
    use crate::agent::{ApiConversation, LoopConfig, ModelSlot};
    use crate::blind::host::BlindHost;
    use crate::model::{Block, StopReason};
    use std::collections::VecDeque;
    use std::sync::Arc;

    const GOOD: &str = "Done.\n```json\n{\"citations\": [{\"claim\": \"the header is 4 bytes\", \"at\": \"data.txt:1-1\"}]}\n```";

    /// What the scripted model was sent, request by request.
    type Seen = Arc<craft_anything_platform::sync::Mutex<Vec<Vec<crate::model::Msg>>>>;
    type Turns = Vec<Result<crate::model::TurnResult, craft_anything_evidence::ToolError>>;

    fn worker(turns: Turns) -> (tempfile::TempDir, Arc<BlindHost>, ApiConversation, Seen) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("data.txt"), "HEAD\n").unwrap();
        let host = Arc::new(BlindHost::new(dir.path(), Mode::Analyse, Duration::from_secs(5)).unwrap());
        let seen = Arc::default();
        let script = Scripted { turns: VecDeque::from(turns), seen: Arc::clone(&seen) };
        let slot =
            ModelSlot { name: "Fake".into(), model: Box::new(script), local: false, effort: None, max_turns: 10, context_tokens: 0, tools: Default::default() };
        let conv = ApiConversation::start_with(
            host.clone(),
            vec![slot],
            LoopConfig { system: Some(SYSTEM.into()), ..LoopConfig::default() },
            crate::blind::host::worker_toolsets(),
        )
        .unwrap();
        (dir, host, conv, seen)
    }

    fn package() -> TaskPackage {
        TaskPackage {
            problem: "Describe the header of data.txt.".into(),
            inputs: vec![super::super::Input { from: "capture/x".into(), to: "data.txt".into() }],
            ..TaskPackage::default()
        }
    }

    fn inputs() -> Vec<String> {
        vec!["data.txt".to_string()]
    }

    #[test]
    fn the_worker_is_told_only_the_task_and_its_report_is_taken_after_its_tools() {
        let (_d, host, mut conv, seen) = worker(vec![
            turn(vec![Block::ToolUse { id: "a".into(), name: "step_file_read".into(), input: serde_json::json!({"path": "data.txt"}) }], StopReason::ToolUse),
            turn(vec![Block::Text { text: GOOD.into() }], StopReason::EndTurn),
        ]);
        let ins = inputs();
        let known = Known { evidence: &|_| false, inputs: &ins };
        let out = run(&mut conv, &package(), &known, &|| host.refused(), &|| false, Duration::from_secs(10));
        assert_eq!(out.ending, Ending::Done, "{out:?}");
        assert!(out.report.contains("Done."));
        let first = seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).first().cloned().unwrap_or_default();
        let told: String = first.iter().map(|m| m.text()).collect();
        assert!(told.contains("Describe the header") && told.contains("data.txt"));
        assert!(!told.contains("capture/x"), "the project path of an input is never shown");
    }

    #[test]
    fn a_bad_contract_goes_back_for_correction_and_then_stops() {
        let bad = "Report.\n```json\n{\"citations\": [{\"claim\": \"c\", \"at\": \"elsewhere.bin:1-2\"}]}\n```";
        let turns = (0..=MAX_CORRECTIONS).map(|_| turn(vec![Block::Text { text: bad.into() }], StopReason::EndTurn)).collect();
        let (_d, host, mut conv, _) = worker(turns);
        let ins = inputs();
        let known = Known { evidence: &|_| false, inputs: &ins };
        let out = run(&mut conv, &package(), &known, &|| host.refused(), &|| false, Duration::from_secs(10));
        assert_eq!(out.ending, Ending::ContractFailed);
        assert_eq!(out.corrections, MAX_CORRECTIONS);
        assert!(out.problems.iter().any(|p| p.contains("elsewhere.bin")));
    }

    #[test]
    fn a_corrected_contract_is_accepted() {
        let (_d, host, mut conv, _) = worker(vec![
            turn(vec![Block::Text { text: "No contract.".into() }], StopReason::EndTurn),
            turn(vec![Block::Text { text: GOOD.into() }], StopReason::EndTurn),
        ]);
        let ins = inputs();
        let known = Known { evidence: &|_| false, inputs: &ins };
        let out = run(&mut conv, &package(), &known, &|| host.refused(), &|| false, Duration::from_secs(10));
        assert_eq!((out.ending, out.corrections), (Ending::Done, 1));
    }

    #[test]
    fn a_declined_task_ends_the_run_without_asking_again() {
        let (_d, host, mut conv, seen) = worker(vec![turn(vec![], StopReason::Refusal), turn(vec![Block::Text { text: GOOD.into() }], StopReason::EndTurn)]);
        let ins = inputs();
        let known = Known { evidence: &|_| false, inputs: &ins };
        let out = run(&mut conv, &package(), &known, &|| host.refused(), &|| false, Duration::from_secs(10));
        assert_eq!(out.ending, Ending::Refused);
        assert_eq!(seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len(), 1, "nothing was sent after the refusal");
    }
}
