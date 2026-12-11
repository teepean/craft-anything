//! A project's blinded tasks: what was sent, to whom, and what came back.
//!
//! [`Board::send`] takes a package from the Lead, checks it, anonymizes it when the switch is on,
//! leak-checks what the worker would see (its files' contents too), fills a step folder and starts
//! the worker on its own thread. At most `parallel` workers of one project run at once; the rest
//! wait. Everything is kept in the project under `blind/tasks/<id>/`: `task.json` (the package as
//! the worker saw it, the status, the report with names put back) and `out/` (the files the worker
//! made or changed).
//!
//! A step whose worker declined waits for the person ([`Board::decide`]): until then no package for
//! that step is sent, however it is reworded.

use super::anonymize::Map;
use super::contract::{Contract, Known};
use super::host::{self, BlindHost};
use super::leak::{Denylist, Leak};
use super::worker::{self, Ending};
use super::{Mode, TaskPackage};
use crate::Conversation;
use craft_anything_engine::workspace::{ProjectUsage, UsageRead};
use craft_anything_evidence::{ErrorCode, ToolError};
use craft_anything_platform::sync::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

/// Where a project keeps its tasks, relative to its folder.
pub const TASKS_DIR: &str = "blind/tasks";
/// Terms the Lead added, relative to the project folder.
pub const TERMS_FILE: &str = "blind/terms.json";
/// Asks a worker run by another program to stop.
const STOP_FILE: &str = "stop";
/// Longest a worker may run.
pub const WORKER_LIMIT: Duration = Duration::from_secs(2 * 60 * 60);

/// Starts a worker's conversation on its host.
pub type Starter = Arc<dyn Fn(&Arc<BlindHost>, Mode) -> Result<Box<dyn Conversation>, ToolError> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    Running,
    Done,
    /// The worker declined; the step waits for the person.
    Refused,
    ContractFailed,
    Failed,
    Stopped,
    /// The person chose to skip the step.
    Skipped,
}

impl Status {
    pub fn finished(self) -> bool {
        !matches!(self, Status::Queued | Status::Running)
    }
}

/// What the person decided about a declined step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// Stop the step: no more packages for it.
    Stop,
    /// Skip the step and go on without it.
    Skip,
    /// The Lead may send a package that takes a different technical approach.
    OtherApproach,
}

/// One task, as kept in `task.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    /// The Lead's name for the step, so a declined step stays declined.
    pub step: String,
    pub status: Status,
    /// The package as the worker saw it (anonymized when the switch was on).
    pub sent: TaskPackage,
    pub anonymized: bool,
    /// An unblinded control run for the originality check: sent as written, not leak-checked,
    /// never merged into the app.
    #[serde(default)]
    pub control: bool,
    /// A fingerprint of `sent`.
    pub package_hash: u64,
    /// The report, with names put back.
    #[serde(default)]
    pub report: String,
    #[serde(default)]
    pub contract: Option<Contract>,
    #[serde(default)]
    pub problems: Vec<String>,
    #[serde(default)]
    pub corrections: u32,
    #[serde(default)]
    pub cost_usd: f64,
    /// Files the worker made or changed, relative to `out/` in the task's folder.
    #[serde(default)]
    pub produced: Vec<String>,
    #[serde(default)]
    pub decision: Option<Decision>,
}

/// A project's board. Its record is the project's `blind/tasks/` folder, which every board on the
/// project reads: the app, the CLI and a running build each have their own, and what one does (a
/// decision, a stop) the others see on their next read.
pub struct Board {
    project: PathBuf,
    /// Serializes this process's writes to one task's record.
    writing: Mutex<()>,
    stops: Mutex<BTreeMap<String, Arc<AtomicBool>>>,
    running: AtomicUsize,
    /// A task that says it is running but isn't this board's, and whose record hasn't changed for
    /// this long, is shown as stopped: the program running it has gone.
    stale_after: Duration,
}

/// What [`Board::send`] needs besides the package.
pub struct SendCx {
    pub deny: Denylist,
    pub anonymize: bool,
    pub parallel: usize,
    pub command_limit: Duration,
    pub starter: Starter,
    /// An unblinded control run (see [`Task::control`]).
    pub control: bool,
}

impl Board {
    /// The board of `project`.
    pub fn open(project: &Path) -> Board {
        Board {
            project: project.to_path_buf(),
            writing: Mutex::new(()),
            stops: Mutex::default(),
            running: AtomicUsize::new(0),
            stale_after: WORKER_LIMIT + Duration::from_secs(10 * 60),
        }
    }

    pub fn project(&self) -> &Path {
        &self.project
    }

    /// The task as its record says, as [`Board::shown`] shows it.
    pub fn get(&self, id: &str) -> Option<Task> {
        self.read(id).map(|t| self.shown(t))
    }

    /// Every task of the project, oldest first.
    pub fn list(&self) -> Vec<Task> {
        let Ok(rd) = std::fs::read_dir(self.project.join(TASKS_DIR)) else { return Vec::new() };
        let mut ids: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        ids.sort();
        ids.iter().filter_map(|id| self.get(id)).collect()
    }

    fn read(&self, id: &str) -> Option<Task> {
        let text = std::fs::read_to_string(self.task_dir(id).join("task.json")).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// A task left running by a program that has gone shows as stopped.
    fn shown(&self, mut t: Task) -> Task {
        let ours = self.stops.lock().unwrap_or_else(PoisonError::into_inner).contains_key(&t.id);
        let age = std::fs::metadata(self.task_dir(&t.id).join("task.json")).and_then(|m| m.modified()).ok().and_then(|m| m.elapsed().ok());
        if !t.status.finished() && !ours && age.is_none_or(|a| a >= self.stale_after) {
            t.status = Status::Stopped;
        }
        t
    }

    fn task_dir(&self, id: &str) -> PathBuf {
        self.project.join(TASKS_DIR).join(id)
    }

    fn save(&self, t: &Task) -> Result<(), ToolError> {
        let dir = self.task_dir(&t.id);
        std::fs::create_dir_all(&dir).map_err(|e| ToolError::io(dir.display(), e))?;
        let text = serde_json::to_string_pretty(t).map_err(|e| ToolError::internal(format!("saving a task: {e}")))?;
        // Written whole, then put in place, so a reader never sees half a record.
        let tmp = dir.join("task.json.new");
        std::fs::write(&tmp, text).map_err(|e| ToolError::io(tmp.display(), e))?;
        std::fs::rename(&tmp, dir.join("task.json")).map_err(|e| ToolError::io(dir.display(), e))
    }

    fn update(&self, id: &str, f: impl FnOnce(&mut Task)) {
        let _w = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(mut t) = self.read(id) else { return };
        f(&mut t);
        if let Err(e) = self.save(&t) {
            log::warn!("blind task {id}: {}", e.message);
        }
    }

    /// The step `step` waits for the person: its last task was declined and nobody decided yet,
    /// or the person stopped it.
    fn blocked(&self, step: &str) -> Option<&'static str> {
        let tasks = self.list();
        let last = tasks.iter().filter(|t| t.step == step).max_by(|a, b| a.id.cmp(&b.id))?;
        match (last.status, last.decision) {
            (Status::Refused, None) => Some("its last task was declined, and the person hasn't decided what to do"),
            (_, Some(Decision::Stop)) => Some("the person stopped it"),
            (_, Some(Decision::Skip)) => Some("the person chose to skip it"),
            _ => None,
        }
    }

    /// The package as the worker will see it, checked; or the leaks and problems that stop it.
    /// `read` gives an input's bytes by its project path.
    pub fn prepare(&self, pkg: &TaskPackage, cx: &SendCx, read: &dyn Fn(&str) -> Result<Vec<u8>, ToolError>) -> Result<Prepared, ToolError> {
        pkg.validate()?;
        if cx.control {
            let contents = pkg.inputs.iter().map(|i| read(&i.from)).collect::<Result<Vec<_>, _>>()?;
            return Ok(Prepared { sent: pkg.clone(), contents, map: None });
        }
        let mut map = if cx.anonymize { Some(Map::load(&self.project)?) } else { None };
        if let Some(m) = map.as_mut() {
            m.cover(&cx.deny);
        }
        let hide = |s: &str| map.as_ref().map_or_else(|| s.to_string(), |m| m.hide(s));
        let mut sent = pkg.clone();
        sent.problem = hide(&pkg.problem);
        sent.interface = hide(&pkg.interface);
        for k in &mut sent.known {
            k.fact = hide(&k.fact);
        }
        for q in sent.questions.iter_mut().chain(sent.constraints.iter_mut()) {
            *q = hide(q);
        }
        for f in &mut sent.files {
            f.path = hide(&f.path);
            f.content = hide(&f.content);
        }
        let mut contents = Vec::new();
        for i in &mut sent.inputs {
            let bytes = read(&i.from)?;
            i.to = hide(i.seen());
            // Text is anonymized; a binary file is copied as it is, and the leak check reads it.
            let bytes = match (map.as_ref(), String::from_utf8(bytes)) {
                (Some(m), Ok(text)) => m.hide(&text).into_bytes(),
                (_, Ok(text)) => text.into_bytes(),
                (_, Err(e)) => e.into_bytes(),
            };
            contents.push(bytes);
        }
        let mut leaks: Vec<Leak> = cx.deny.check(&sent);
        for (n, bytes) in contents.iter().enumerate() {
            leaks.extend(cx.deny.check_bytes(&format!("inputs[{n}] contents"), bytes));
        }
        if !leaks.is_empty() {
            let named: Vec<String> = leaks.iter().map(|l| format!("{} names {:?}", l.field, l.term)).collect();
            let hint = if cx.anonymize {
                "Anonymization can't rename this (a binary file, or a name inside other words): leave that file out, or describe what it holds."
            } else {
                "Write the package without these names, rename the files with `to`, or turn on the Anonymized switch."
            };
            return Err(ToolError::invalid(format!("The package names the source: {}.", named.join("; ")))
                .with_remediation(hint)
                .with_details(serde_json::json!({"leaks": leaks})));
        }
        if let Some(m) = &map {
            m.save(&self.project)?;
        }
        Ok(Prepared { sent, contents, map })
    }

    /// Check `pkg` for step `step`, start its worker, and return the task's id.
    pub fn send(self: &Arc<Self>, step: &str, pkg: &TaskPackage, cx: SendCx, read: &dyn Fn(&str) -> Result<Vec<u8>, ToolError>) -> Result<String, ToolError> {
        if let Some(why) = self.blocked(step) {
            return Err(ToolError::new(ErrorCode::NoPermission, format!("Step {step:?} can't be sent: {why}."))
                .with_remediation("Ask the person with core_person_ask; they decide with rebuild_task_decide. Don't reword the package to get it accepted."));
        }
        let p = self.prepare(pkg, &cx, read)?;
        let id = self.next_id()?;
        let dir = host::step_dir(&format!("{}-{id}", std::process::id()))?;
        for (input, bytes) in p.sent.inputs.iter().zip(&p.contents) {
            write_in(&dir, input.seen(), bytes)?;
        }
        for f in &p.sent.files {
            write_in(&dir, &f.path, f.content.as_bytes())?;
        }
        let task = Task {
            id: id.clone(),
            step: step.to_string(),
            status: Status::Queued,
            package_hash: fingerprint(&p.sent),
            sent: p.sent,
            anonymized: p.map.is_some(),
            control: cx.control,
            report: String::new(),
            contract: None,
            problems: Vec::new(),
            corrections: 0,
            cost_usd: 0.0,
            produced: Vec::new(),
            decision: None,
        };
        self.save(&task)?;
        let stop = Arc::new(AtomicBool::new(false));
        self.stops.lock().unwrap_or_else(PoisonError::into_inner).insert(id.clone(), stop.clone());
        let board = Arc::clone(self);
        let map = p.map;
        std::thread::Builder::new()
            .name(format!("blind-{id}"))
            .spawn(move || board.work(task, dir, map, cx, stop))
            .map_err(|e| ToolError::internal(format!("couldn't start the worker: {e}")))?;
        Ok(id)
    }

    /// The next free id, `t001` on: its folder is made here, so two programs can't take the same.
    fn next_id(&self) -> Result<String, ToolError> {
        let root = self.project.join(TASKS_DIR);
        std::fs::create_dir_all(&root).map_err(|e| ToolError::io(root.display(), e))?;
        for n in 1..100_000 {
            let id = format!("t{n:03}");
            match std::fs::create_dir(root.join(&id)) {
                Ok(()) => return Ok(id),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(ToolError::io(root.display(), e)),
            }
        }
        Err(ToolError::internal("no free task id"))
    }

    /// The worker's thread: wait for a free place, run, take the result in.
    fn work(&self, task: Task, dir: PathBuf, map: Option<Map>, cx: SendCx, stop: Arc<AtomicBool>) {
        let id = task.id.clone();
        loop {
            if self.stop_asked(&id, &stop) {
                self.update(&id, |t| t.status = Status::Stopped);
                return;
            }
            let now = self.running.load(Ordering::SeqCst);
            if now < cx.parallel.max(1) && self.running.compare_exchange(now, now + 1, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        self.update(&id, |t| t.status = Status::Running);
        let outcome = self.run_worker(&task, &dir, &cx, &stop);
        self.running.fetch_sub(1, Ordering::SeqCst);
        if let Ok((o, _)) = &outcome {
            self.record_usage(&o.turns);
        }
        let reveal = |s: &str| map.as_ref().map_or_else(|| s.to_string(), |m| m.reveal(s));
        let produced = match outcome {
            Ok((_, ref before)) => self.keep_outputs(&id, &dir, before),
            Err(_) => Vec::new(),
        };
        let _ = std::fs::remove_dir_all(&dir);
        self.update(&id, |t| match outcome {
            Ok((o, _)) => {
                t.status = match o.ending {
                    Ending::Done => Status::Done,
                    Ending::Refused => Status::Refused,
                    Ending::ContractFailed => Status::ContractFailed,
                    Ending::Failed => Status::Failed,
                    Ending::Stopped => Status::Stopped,
                };
                t.report = reveal(&o.report);
                t.contract = o.contract.and_then(|c| serde_json::to_string(&c).ok()).and_then(|s| serde_json::from_str(&reveal(&s)).ok());
                t.problems = o.problems.iter().map(|p| reveal(p)).collect();
                t.corrections = o.corrections;
                t.cost_usd = o.cost_usd;
                t.produced = produced;
            }
            Err(e) => {
                t.status = Status::Failed;
                t.problems = vec![e.message];
            }
        });
    }

    fn run_worker(&self, task: &Task, dir: &Path, cx: &SendCx, stop: &AtomicBool) -> Result<(worker::Outcome, BTreeMap<String, u64>), ToolError> {
        let host = Arc::new(BlindHost::new(dir, task.sent.mode, cx.command_limit)?);
        let before = host::fingerprints(dir);
        let mut conv = (cx.starter)(&host, task.sent.mode)?;
        let inputs: Vec<String> = task.sent.inputs.iter().map(|i| i.seen().to_string()).chain(task.sent.files.iter().map(|f| f.path.clone())).collect();
        let given: Vec<String> = task.sent.known.iter().filter_map(|k| k.evidence.clone()).collect();
        let evidence = |id: &str| given.iter().any(|g| g == id);
        let known = Known { evidence: &evidence, inputs: &inputs };
        let out = worker::run(conv.as_mut(), &task.sent, &known, &|| host.refused(), &|| self.stop_asked(&task.id, stop), WORKER_LIMIT);
        self.keep_journal(&task.id, &host.log());
        Ok((out, before))
    }

    /// Keep what the worker's loop recorded (each model turn and tool call), one JSON line each,
    /// with keys and secrets scrubbed, as `journal.jsonl` beside the task. Names stay as the worker
    /// saw them: this is the record of exactly what it did.
    fn keep_journal(&self, id: &str, log: &[(String, serde_json::Value)]) {
        let text: String = log
            .iter()
            .map(|(kind, entry)| craft_anything_engine::journal::scrubbed_line(&serde_json::json!({"kind": kind, "entry": entry}).to_string()) + "\n")
            .collect();
        let path = self.task_dir(id).join("journal.jsonl");
        if let Err(e) = std::fs::create_dir_all(self.task_dir(id)).and_then(|()| std::fs::write(&path, text)) {
            log::warn!("Couldn't keep blinded task {id}'s journal: {e}");
        }
    }

    /// Add a worker's turns to the project's usage, as a builder's are, so they count against its
    /// spending limit.
    fn record_usage(&self, turns: &[worker::TurnUse]) {
        if turns.is_empty() {
            return;
        }
        let saved = ProjectUsage::update(&self.project, |u| {
            for t in turns {
                u.add_turn(t.input_tokens, t.output_tokens, t.cost_usd, t.estimate);
            }
        });
        if let Err(e) = saved {
            log::warn!("Couldn't save a blinded worker's usage in {}: {}", self.project.display(), e.message);
        }
    }

    /// Copy the files the worker made or changed into `out/`, and name them.
    fn keep_outputs(&self, id: &str, dir: &Path, before: &BTreeMap<String, u64>) -> Vec<String> {
        let out = self.task_dir(id).join("out");
        let mut kept = Vec::new();
        for (rel, fp) in host::fingerprints(dir) {
            if before.get(&rel) == Some(&fp) {
                continue;
            }
            if std::fs::read(dir.join(&rel)).ok().is_some_and(|bytes| write_in(&out, &rel, &bytes).is_ok()) {
                kept.push(rel);
            }
        }
        kept
    }

    /// Ask a task's worker to stop, whichever program runs it: this board's thread directly, any
    /// other through a `stop` file in the task's folder, which a worker looks for as it waits.
    /// Returns whether the task was still queued or running.
    pub fn stop(&self, id: &str) -> bool {
        if let Some(s) = self.stops.lock().unwrap_or_else(PoisonError::into_inner).get(id) {
            s.store(true, Ordering::SeqCst);
        }
        let live = self.get(id).is_some_and(|t| !t.status.finished());
        if live {
            let _ = std::fs::write(self.task_dir(id).join(STOP_FILE), b"");
        }
        live
    }

    fn stop_asked(&self, id: &str, flag: &AtomicBool) -> bool {
        flag.load(Ordering::SeqCst) || self.task_dir(id).join(STOP_FILE).exists()
    }

    /// The person's decision about a declined step.
    pub fn decide(&self, id: &str, decision: Decision) -> Result<Task, ToolError> {
        let t = self.get(id).ok_or_else(|| ToolError::new(ErrorCode::NotFound, format!("There is no task {id}.")))?;
        if t.status != Status::Refused {
            return Err(ToolError::invalid(format!("Task {id} wasn't declined; there is nothing to decide.")));
        }
        self.update(id, |t| {
            t.decision = Some(decision);
            if decision == Decision::Skip {
                t.status = Status::Skipped;
            }
        });
        self.get(id).ok_or_else(|| ToolError::internal("the task went away"))
    }

    /// Copy a finished task's files into `into` (a folder inside the app). Returns the files
    /// written, relative to `into`.
    pub fn merge(&self, id: &str, into: &Path) -> Result<Vec<String>, ToolError> {
        let t = self.get(id).ok_or_else(|| ToolError::new(ErrorCode::NotFound, format!("There is no task {id}.")))?;
        if t.status != Status::Done {
            return Err(ToolError::invalid(format!("Task {id} isn't done ({:?}); only a done task's files are merged.", t.status)));
        }
        if t.control {
            return Err(ToolError::invalid(format!("Task {id} is an unblinded control run; its files are only for comparing, never for the app.")));
        }
        let out = self.task_dir(id).join("out");
        let mut written = Vec::new();
        for rel in &t.produced {
            let bytes = std::fs::read(out.join(rel)).map_err(|e| ToolError::io(rel.as_str(), e))?;
            write_in(into, rel, &bytes)?;
            written.push(rel.clone());
        }
        Ok(written)
    }
}

/// A package checked and ready: as the worker sees it, its inputs' contents, and the map used.
pub struct Prepared {
    pub sent: TaskPackage,
    pub contents: Vec<Vec<u8>>,
    pub map: Option<Map>,
}

/// Write `bytes` at `rel` inside `root`, refusing a path that leaves it.
fn write_in(root: &Path, rel: &str, bytes: &[u8]) -> Result<(), ToolError> {
    if let Some(why) = super::outside_step_folder(rel) {
        return Err(ToolError::invalid(format!("{rel:?} {why}")));
    }
    let path = root.join(rel.trim());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| ToolError::io(dir.display(), e))?;
    }
    std::fs::write(&path, bytes).map_err(|e| ToolError::io(path.display(), e))
}

fn fingerprint(pkg: &TaskPackage) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(pkg).unwrap_or_default().hash(&mut h);
    h.finish()
}

/// Refuse a new task when the project's spending limit is used up, or when what was spent can't
/// be read while a limit is set (a cost that can't be known never counts as money left).
pub fn within_budget(project: &Path, limit: Option<f64>) -> Result<(), ToolError> {
    let Some(limit) = limit else { return Ok(()) };
    let spent = match ProjectUsage::read(project) {
        UsageRead::Unreadable => None,
        read => read.known().map(|u| u.api_billed_usd),
    };
    match spent {
        Some(spent) if spent < limit => Ok(()),
        Some(spent) => Err(ToolError::new(ErrorCode::NoPermission, format!("The project's spending limit (${limit:.2}) is used up (${spent:.2} billed)."))
            .with_remediation("Ask the person to raise the limit on the project's page; no worker was started.")),
        None => Err(ToolError::new(ErrorCode::NoPermission, "What this project has spent can't be read, and it has a spending limit.")
            .with_remediation("Ask the person to check usage.json; no worker was started.")),
    }
}

/// Terms the Lead added for a project.
pub fn added_terms(project: &Path) -> Vec<String> {
    std::fs::read_to_string(project.join(TERMS_FILE)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Add terms for a project, keeping the ones it has.
pub fn add_terms(project: &Path, terms: &[String]) -> Result<Vec<String>, ToolError> {
    let mut all = added_terms(project);
    for t in terms.iter().map(|t| t.trim()).filter(|t| !t.is_empty()) {
        if !all.iter().any(|a| a == t) {
            all.push(t.to_string());
        }
    }
    let path = project.join(TERMS_FILE);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| ToolError::io(dir.display(), e))?;
    }
    let text = serde_json::to_string_pretty(&all).map_err(|e| ToolError::internal(format!("saving terms: {e}")))?;
    std::fs::write(&path, text).map_err(|e| ToolError::io(path.display(), e))?;
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tests::{Scripted, turn};
    use crate::agent::{ApiConversation, LoopConfig, ModelSlot};
    use crate::blind::leak::Source;
    use crate::blind::{InlineFile, Input};
    use crate::model::{Block, StopReason};
    use std::collections::VecDeque;

    const REPORT: &str = "Built it.\n```json\n{\"components\": [{\"name\": \"NymA\"}]}\n```";

    fn starter(script: Vec<Vec<Block>>, stops: Vec<StopReason>) -> Starter {
        let script = Arc::new(Mutex::new(Some((script, stops))));
        Arc::new(move |host: &Arc<BlindHost>, _mode| {
            let (blocks, stops) = script.lock().unwrap_or_else(PoisonError::into_inner).take().unwrap_or_default();
            let turns: VecDeque<_> = blocks.into_iter().zip(stops).map(|(b, s)| turn(b, s)).collect();
            let model = Scripted { turns, seen: Arc::default() };
            let slot = ModelSlot {
                name: "Fake".into(),
                model: Box::new(model),
                local: false,
                effort: None,
                max_turns: 10,
                context_tokens: 0,
                tools: Default::default(),
            };
            let h: Arc<dyn crate::agent::ToolHost> = host.clone();
            Ok(Box::new(ApiConversation::start_with(
                h,
                vec![slot],
                LoopConfig { system: Some(worker::SYSTEM.into()), ..LoopConfig::default() },
                host::worker_toolsets(),
            )?) as Box<dyn Conversation>)
        })
    }

    fn cx(deny: Denylist, anonymize: bool, starter: Starter) -> SendCx {
        SendCx { deny, anonymize, parallel: 2, command_limit: Duration::from_secs(10), starter, control: false }
    }

    fn deny() -> Denylist {
        let mut d = Denylist::default();
        d.add("Acme Racer", Source::Target);
        d
    }

    fn wait(board: &Board, id: &str) -> Task {
        for _ in 0..500 {
            if let Some(t) = board.get(id).filter(|t| t.status.finished()) {
                return t;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("task {id} didn't finish: {:?}", board.get(id));
    }

    fn reader(files: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Result<Vec<u8>, ToolError> {
        move |p: &str| files.iter().find(|(n, _)| *n == p).map(|(_, c)| c.as_bytes().to_vec()).ok_or_else(|| ToolError::new(ErrorCode::NotFound, p.to_string()))
    }

    #[test]
    fn without_the_switch_a_package_that_names_the_source_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let board = Arc::new(Board::open(dir.path()));
        let pkg = TaskPackage { problem: "Port the AcmeRacer physics.".into(), ..TaskPackage::default() };
        let e = board.send("physics", &pkg, cx(deny(), false, starter(vec![], vec![])), &reader(&[])).unwrap_err();
        assert!(e.message.contains("Acme Racer"), "{e:?}");
        assert!(board.list().is_empty(), "nothing was started");
    }

    #[test]
    fn with_the_switch_the_worker_sees_stand_ins_and_the_lead_gets_names_back() {
        let dir = tempfile::tempdir().unwrap();
        let board = Arc::new(Board::open(dir.path()));
        let pkg = TaskPackage {
            problem: "Write the AcmeRacer physics step.".into(),
            mode: Mode::Implement,
            inputs: vec![Input { from: "capture/acme_racer.json".into(), to: "data/acme_racer.json".into() }],
            files: vec![InlineFile { path: "spec.md".into(), content: "Acme Racer moves 3 px per frame.".into() }],
            ..TaskPackage::default()
        };
        let write =
            Block::ToolUse { id: "w".into(), name: host::WRITE_TOOL.into(), input: serde_json::json!({"path": "src/nym_a.rs", "content": "pub struct NymA;"}) };
        let s = starter(vec![vec![write], vec![Block::Text { text: REPORT.into() }]], vec![StopReason::ToolUse, StopReason::EndTurn]);
        let id = board.send("physics", &pkg, cx(deny(), true, s), &reader(&[("capture/acme_racer.json", "{\"acmeRacer\": {\"speed\": 3}}")])).unwrap();
        let t = wait(&board, &id);
        assert_eq!(t.status, Status::Done, "{t:?}");
        // What the worker is told (an input's project path, `from`, is never shown to it).
        let seen = worker::task_message(&t.sent).to_lowercase();
        assert!(!seen.contains("acme"), "the worker saw a name: {seen}");
        assert!(t.report.contains("AcmeRacer"), "the Lead reads the name: {}", t.report);
        assert_eq!(t.produced, ["src/nym_a.rs"]);
        let journal = std::fs::read_to_string(dir.path().join(TASKS_DIR).join(&id).join("journal.jsonl")).unwrap();
        assert!(journal.lines().count() > 1 && !journal.to_lowercase().contains("acme"), "the worker's own record keeps its stand-ins: {journal}");
        let app = dir.path().join("app");
        assert_eq!(board.merge(&id, &app).unwrap(), ["src/nym_a.rs"]);
        assert!(app.join("src/nym_a.rs").exists());
    }

    #[test]
    fn a_declined_step_waits_for_the_person_however_the_package_is_reworded() {
        let dir = tempfile::tempdir().unwrap();
        let board = Arc::new(Board::open(dir.path()));
        let pkg = TaskPackage { problem: "Decode the file format.".into(), ..TaskPackage::default() };
        let id = board.send("decode", &pkg, cx(Denylist::default(), false, starter(vec![vec![]], vec![StopReason::Refusal])), &reader(&[])).unwrap();
        assert_eq!(wait(&board, &id).status, Status::Refused);
        let reworded = TaskPackage { problem: "Please, decode this harmless file format.".into(), ..TaskPackage::default() };
        assert!(board.send("decode", &reworded, cx(Denylist::default(), false, starter(vec![], vec![])), &reader(&[])).is_err());
        board.decide(&id, Decision::OtherApproach).unwrap();
        let again = TaskPackage { problem: "Read the header fields only.".into(), ..TaskPackage::default() };
        let s = starter(vec![vec![Block::Text { text: "ok\n```json\n{}\n```".into() }]], vec![StopReason::EndTurn]);
        let id2 = board.send("decode", &again, cx(Denylist::default(), false, s), &reader(&[])).unwrap();
        assert_eq!(wait(&board, &id2).status, Status::Done);
    }

    #[test]
    fn a_control_run_is_sent_as_written_and_never_merged() {
        let dir = tempfile::tempdir().unwrap();
        let board = Arc::new(Board::open(dir.path()));
        let pkg = TaskPackage { problem: "Write the AcmeRacer physics step.".into(), mode: Mode::Implement, ..TaskPackage::default() };
        let s = starter(vec![vec![Block::Text { text: "ok\n```json\n{}\n```".into() }]], vec![StopReason::EndTurn]);
        let id = board.send("physics-control", &pkg, SendCx { control: true, ..cx(deny(), true, s) }, &reader(&[])).unwrap();
        let t = wait(&board, &id);
        assert!(t.control && t.sent.problem.contains("AcmeRacer"));
        assert!(board.merge(&id, &dir.path().join("app")).is_err());
    }

    fn task(id: &str, status: Status) -> Task {
        Task {
            id: id.into(),
            step: "s".into(),
            status,
            sent: TaskPackage::default(),
            anonymized: false,
            control: false,
            package_hash: 0,
            report: String::new(),
            contract: None,
            problems: vec![],
            corrections: 0,
            cost_usd: 0.0,
            produced: vec![],
            decision: None,
        }
    }

    #[test]
    fn a_decision_made_elsewhere_reaches_the_board_of_a_running_build() {
        let dir = tempfile::tempdir().unwrap();
        let build = Board::open(dir.path());
        build.save(&task("t001", Status::Refused)).unwrap();
        assert!(build.blocked("s").is_some());
        // The person decides from the CLI, which has a board of its own.
        Board::open(dir.path()).decide("t001", Decision::OtherApproach).unwrap();
        assert!(build.blocked("s").is_none());
    }

    #[test]
    fn a_task_left_running_by_a_program_that_went_away_shows_as_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let b = Board::open(dir.path());
        b.save(&task("t001", Status::Running)).unwrap();
        assert_eq!(b.get("t001").map(|t| t.status), Some(Status::Running), "fresh: someone may be running it");
        let later = Board { stale_after: Duration::ZERO, ..Board::open(dir.path()) };
        assert_eq!(later.get("t001").map(|t| t.status), Some(Status::Stopped));
    }

    #[test]
    fn two_boards_never_hand_out_the_same_id() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (Board::open(dir.path()), Board::open(dir.path()));
        let ids = [a.next_id().unwrap(), b.next_id().unwrap(), a.next_id().unwrap()];
        assert_eq!(ids.iter().collect::<std::collections::BTreeSet<_>>().len(), 3, "{ids:?}");
    }

    #[test]
    fn a_worker_s_cost_counts_against_the_project_limit() {
        let dir = tempfile::tempdir().unwrap();
        assert!(within_budget(dir.path(), Some(1.0)).is_ok());
        let board = Board::open(dir.path());
        board.record_usage(&[worker::TurnUse { input_tokens: 10, output_tokens: 5, cost_usd: Some(2.0), estimate: false }]);
        assert!(within_budget(dir.path(), Some(1.0)).is_err(), "billed past the limit");
        assert!(within_budget(dir.path(), Some(5.0)).is_ok());
        assert!(within_budget(dir.path(), None).is_ok(), "no limit");
    }

    #[test]
    fn terms_the_lead_adds_are_kept_once() {
        let dir = tempfile::tempdir().unwrap();
        add_terms(dir.path(), &["Blaster".into(), " ".into()]).unwrap();
        let all = add_terms(dir.path(), &["Blaster".into(), "com.example.game".into()]).unwrap();
        assert_eq!(all, ["Blaster", "com.example.game"]);
    }
}
