//! The Lead's tools for blinded workers, registered from this layer beside the rebuild tools. They
//! form the `crew` toolset, which a builder is offered only while blinded workers are on
//! (`[ai.blind] enabled`); from the CLI and over MCP they are always there and say when the
//! feature is off.
//!
//! - `rebuild_task_send`: check a package, anonymize it when the switch is on, start a worker.
//! - `rebuild_task_status` / `rebuild_task_result`: follow tasks; the result waits when asked.
//! - `rebuild_task_stop`, `rebuild_task_merge`: stop a worker; copy a done task's files into the app.
//! - `rebuild_task_decide`: the person's decision on a declined step (refused for agents).
//! - `rebuild_terms_add`: names the leak check and anonymization must also cover.
//! - `rebuild_task_probe`: ask a model whether a package gives away its source.
//! - `rebuild_vectors_replay`: replay the original's recorded behaviour against the app.
//! - `rebuild_code_compare`: how alike two folders' code is (the originality check).

use super::board::{self, Board, Decision, SendCx, Starter};
use super::host::BlindHost;
use super::leak::{Denylist, Source};
use super::vectors::{self, Setup, Vector};
use super::{Mode, TaskPackage, originality, worker};
use crate::{AiHub, BackendKind, Conversation, Role};
use craft_anything_engine::inbox::InboxDir;
use craft_anything_engine::tool::{Ctx, Effects, Requires, ToolOutput, ToolSpec, Toolset, parse_params, schema_of};
use craft_anything_engine::workspace::Workspace;
use craft_anything_engine::{Caller, Engine, EngineRef};
use craft_anything_evidence::{ErrorCode, ToolError};
use craft_anything_platform::sync::Mutex;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

/// The toolset's id.
pub const CREW: &str = "crew";
/// The toolset the Lead's tools belong to.
pub const CREW_TOOLSET: Toolset = Toolset::Custom(CREW);
/// Longest a result call waits.
pub const MAX_WAIT: Duration = Duration::from_secs(600);
/// Longest the recognition probe waits for its answer.
const PROBE_LIMIT: Duration = Duration::from_secs(180);

pub const SEND_TOOL: &str = "rebuild_task_send";

/// The tools, for [`crate::tools`].
pub fn specs() -> Vec<ToolSpec> {
    let spec = |id, title, summary, beginner, effects, schema, run| ToolSpec {
        id,
        title,
        summary,
        beginner,
        toolset: CREW_TOOLSET,
        effects,
        requires: Requires::Nothing,
        input_schema: schema,
        run,
    };
    vec![
        spec(
            SEND_TOOL,
            "Send a task to a blinded worker",
            "Hand one step of a build to a blinded worker: a model that gets only this task package (the technical problem, facts, files, questions, constraints) and never the request, the target or the project. The package is refused if it names the source (the project, the target's address or file name, names in the request, terms added with rebuild_terms_add), in any spelling or inside its files; with the Anonymized switch on, those names are replaced with stand-ins first and put back in the result. `step` names the step: a step whose worker declined waits for the person. Returns the task id at once; follow it with rebuild_task_result. Needs blinded workers on ([ai.blind] enabled) and a Worker backend that uses an API key.",
            "Gives one part of the work to a helper that isn't told what it's for.",
            Effects::LAUNCHES_PROCESS.union(Effects::EXECUTES_FOREIGN_CODE).union(Effects::WRITES_FILESYSTEM).union(Effects::ACCESSES_NETWORK),
            schema_of::<SendParams>,
            rebuild_task_send,
        ),
        spec(
            "rebuild_task_status",
            "Show blinded tasks",
            "List a project's blinded tasks with their step, status (queued, running, done, refused, contract_failed, failed, stopped, skipped) and cost, or one task's whole record (with `task`): the package as the worker saw it, its report and contract with names put back, and the files it made.",
            "Shows the helpers' tasks.",
            Effects::READ_ONLY,
            schema_of::<StatusParams>,
            rebuild_task_status,
        ),
        spec(
            "rebuild_task_result",
            "Wait for a blinded task",
            "A blinded task's result: its status, report, contract and the files it made. With wait_seconds (at most 600) it waits until the task ends or the time is up. A refused task waits for the person: ask them with core_person_ask, never reword the package to get it accepted.",
            "Waits for a helper's result.",
            Effects::READ_ONLY,
            schema_of::<ResultParams>,
            rebuild_task_result,
        ),
        spec(
            "rebuild_task_stop",
            "Stop a blinded task",
            "Stop a queued or running blinded task.",
            "Stops a helper.",
            Effects::CHANGES_UI_STATE,
            schema_of::<TaskParams>,
            rebuild_task_stop,
        ),
        spec(
            "rebuild_task_merge",
            "Merge a blinded task's files",
            "Copy the files a done blinded task made into a folder of the app (`into`, relative to the app folder; empty is the app folder). Control runs are never merged.",
            "Puts a helper's work into the app.",
            Effects::WRITES_FILESYSTEM,
            schema_of::<MergeParams>,
            rebuild_task_merge,
        ),
        spec(
            "rebuild_task_decide",
            "Decide about a declined step",
            "The person's decision about a step whose worker declined: stop (no more tasks for it), skip (go on without it) or other_approach (the Lead may send a package that takes a different technical approach). Only the person decides: an agent's call is refused.",
            "Decides what happens when a helper declines.",
            Effects::CHANGES_UI_STATE,
            schema_of::<DecideParams>,
            rebuild_task_decide,
        ),
        spec(
            "rebuild_terms_add",
            "Add names to keep from workers",
            "Add names the leak check refuses and the Anonymized switch replaces, besides the project's own (its name, the target's address or file name, names in the request): window titles, package ids, executable names, characters, distinctive strings. Kept with the project.",
            "Adds names the helpers must not be told.",
            Effects::WRITES_FILESYSTEM,
            schema_of::<TermsParams>,
            rebuild_terms_add,
        ),
        spec(
            "rebuild_task_probe",
            "Test a package for recognition",
            "Ask the Worker model, with no tools, which product or project a package (as a worker would see it, anonymized when the switch is on) comes from. Says its guess and confidence, and whether the guess names the source. Nothing is started and nothing is kept.",
            "Checks whether a helper could guess what the work is for.",
            Effects::ACCESSES_NETWORK,
            schema_of::<ProbeParams>,
            rebuild_task_probe,
        ),
        spec(
            "rebuild_vectors_replay",
            "Replay test vectors",
            "Run the app with each recorded input of the original (test vectors) and compare its output byte for byte with what the original gave. `setup` (the program, its first arguments and the app folder to run in) and `vectors` are saved with the project when given; without them the saved ones are used. The Check step also replays saved vectors.",
            "Checks the rebuild against the original's recorded behaviour.",
            Effects::LAUNCHES_PROCESS.union(Effects::EXECUTES_FOREIGN_CODE).union(Effects::WRITES_FILESYSTEM),
            schema_of::<ReplayParams>,
            rebuild_vectors_replay,
        ),
        spec(
            "rebuild_code_compare",
            "Compare two folders' code",
            "How alike the code in two folders of the project is (0 to 1, by shared runs of tokens; comments and spacing don't count), overall and file by file. Used to compare a blinded task's files with an unblinded control run's (`blind/tasks/<id>/out`).",
            "Measures how alike two sets of code are.",
            Effects::READ_ONLY,
            schema_of::<CompareParams>,
            rebuild_code_compare,
        ),
    ]
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SendParams {
    /// The project folder; empty: the build this runs in.
    #[serde(default)]
    project: Option<String>,
    /// A short name for the step (`physics`, `level-format`), the same for every package of it.
    step: String,
    package: TaskPackage,
    /// An unblinded control run for the originality check: sent as written, never merged.
    #[serde(default)]
    control: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StatusParams {
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    task: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ResultParams {
    #[serde(default)]
    project: Option<String>,
    task: String,
    /// Wait up to this many seconds for the task to end (at most 600).
    #[serde(default)]
    wait_seconds: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TaskParams {
    #[serde(default)]
    project: Option<String>,
    task: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct MergeParams {
    #[serde(default)]
    project: Option<String>,
    task: String,
    /// A folder inside the app; empty: the app folder.
    #[serde(default)]
    into: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DecideParams {
    #[serde(default)]
    project: Option<String>,
    task: String,
    decision: Decision,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TermsParams {
    #[serde(default)]
    project: Option<String>,
    terms: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ProbeParams {
    #[serde(default)]
    project: Option<String>,
    package: TaskPackage,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReplayParams {
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    setup: Option<Setup>,
    #[serde(default)]
    vectors: Option<Vec<Vector>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CompareParams {
    #[serde(default)]
    project: Option<String>,
    /// A folder relative to the project folder.
    a: String,
    /// Another folder relative to the project folder.
    b: String,
}

/// Every project's board in this session.
#[derive(Default)]
struct Boards(Mutex<HashMap<PathBuf, Arc<Board>>>);

fn board(ctx: &mut Ctx<'_>, ws: &Workspace) -> Arc<Board> {
    let boards = match ctx.session.ext.get::<Boards>() {
        Some(b) => b,
        None => {
            let b = Arc::new(Boards::default());
            ctx.session.ext.insert(b.clone());
            b
        }
    };
    let mut map = boards.0.lock().unwrap_or_else(PoisonError::into_inner);
    map.entry(ws.root.clone()).or_insert_with(|| Arc::new(Board::open(&ws.root))).clone()
}

/// The project: the one named, else the build this runs in, else the open project.
fn workspace(ctx: &Ctx<'_>, given: Option<&str>) -> Result<Workspace, ToolError> {
    let root = match given.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => ctx
            .session
            .ext
            .get::<InboxDir>()
            .and_then(|d| d.0.parent().map(Path::to_path_buf))
            .or_else(|| ctx.session.project_root())
            .ok_or_else(|| ToolError::invalid("No project is open.").with_remediation("Pass the project folder as `project`."))?,
    };
    Workspace::open(&root)
}

fn engine(ctx: &Ctx<'_>) -> Option<Arc<Engine>> {
    ctx.session.ext.get::<EngineRef>().and_then(|r| r.0.upgrade())
}

fn settings(ctx: &Ctx<'_>) -> super::settings::BlindSettings {
    crate::AiConfig::from_settings(&ctx.session.settings).blind
}

fn require_on(ctx: &Ctx<'_>) -> Result<super::settings::BlindSettings, ToolError> {
    let s = settings(ctx);
    if s.enabled {
        Ok(s)
    } else {
        Err(ToolError::new(ErrorCode::FeatureMissing, "Blinded workers are off.")
            .with_remediation("Turn them on in Settings › Builds › Blinded workers, or set [ai.blind] enabled = true in config.toml."))
    }
}

/// The project's denylist: its own terms and the ones added.
fn denylist(ws: &Workspace) -> Denylist {
    let mut d = Denylist::from_manifest(&ws.manifest);
    for t in board::added_terms(&ws.root) {
        d.add(&t, Source::Added);
    }
    d
}

/// Read an input from the project, refusing the blind folder (the name map is there).
fn reader(root: PathBuf) -> impl Fn(&str) -> Result<Vec<u8>, ToolError> {
    move |rel: &str| {
        let first = rel.trim().split(['/', '\\']).next().unwrap_or("");
        if first == "blind" {
            return Err(ToolError::invalid("Files under blind/ (the name map, the tasks) can't be given to a worker."));
        }
        let path = root.join(rel.trim());
        std::fs::read(&path).map_err(|e| ToolError::io(rel, e))
    }
}

/// The AI a blinded worker runs on: the Worker role's (Settings → AI → Roles), whose default is a
/// local model, else the Lead's. Any AI reached with an API key (Anthropic with a Claude key,
/// OpenAI, OpenRouter, xAI) or a local server works: the worker runs on Craft Anything's own agent
/// loop with that model. A coding agent program (Claude Code, Codex, an ACP agent) brings its own
/// tools, settings and memory, which a blinded step can't control, so it is refused.
pub fn worker_entry(cfg: &crate::AiConfig) -> Result<crate::BackendEntry, ToolError> {
    let entry = cfg.backend_for(Role::Worker).cloned().ok_or_else(|| {
        ToolError::unavailable("No AI backend is set for the Worker role.")
            .with_remediation("Add an AI with an API key in Settings → AI, or choose one in Settings → AI → Roles.")
    })?;
    if entry.config.kind == BackendKind::AgentCli {
        return Err(ToolError::unsupported(format!(
            "{} is a coding agent program; blinded workers run on an AI reached with an API key (a Claude API key works) or a local server, where Craft Anything controls every tool the worker has.",
            entry.config.name
        ))
        .with_remediation("Choose such an AI for the Worker role in Settings → AI → Roles."));
    }
    Ok(entry)
}

/// The Worker backend's starter: a conversation on our agent loop, on the worker's host.
fn starter(ctx: &Ctx<'_>) -> Result<Starter, ToolError> {
    let engine = engine(ctx)
        .ok_or_else(|| ToolError::new(ErrorCode::FeatureMissing, "Workers can't be started in this engine.").with_remediation("Use the app or the CLI."))?;
    let config = ctx.session.config_dir().join("config.toml");
    let entry = worker_entry(&crate::AiConfig::from_settings(&ctx.session.settings))?;
    Ok(Arc::new(move |host: &Arc<BlindHost>, mode: Mode| {
        let hub = AiHub::with_stores(engine.clone(), config.clone(), crate::KeyStore::system());
        Ok(Box::new(hub.start_worker(&entry, host.clone(), mode)?) as Box<dyn Conversation>)
    }))
}

fn value(v: Value) -> Result<ToolOutput, ToolError> {
    Ok(ToolOutput::Value(v))
}

fn rebuild_task_send(ctx: &mut Ctx<'_>, params: Value) -> Result<ToolOutput, ToolError> {
    let p: SendParams = parse_params(params)?;
    let s = require_on(ctx)?;
    if p.step.trim().is_empty() {
        return Err(ToolError::invalid("`step` is empty: name the step, the same for every package of it."));
    }
    let ws = workspace(ctx, p.project.as_deref())?;
    board::within_budget(&ws.root, ws.manifest.build_budget())?;
    let cx = SendCx {
        deny: denylist(&ws),
        anonymize: s.anonymize,
        parallel: s.parallel(),
        command_limit: ctx.session.settings.build.command_limit_for(&ws.manifest),
        starter: starter(ctx)?,
        control: p.control,
    };
    let b = board(ctx, &ws);
    let id = b.send(p.step.trim(), &p.package, cx, &reader(ws.root.clone()))?;
    let t = b.get(&id);
    value(json!({
        "task": id,
        "status": t.as_ref().map(|t| t.status),
        "anonymized": t.as_ref().is_some_and(|t| t.anonymized),
        "control": p.control,
        "next": "Follow it with rebuild_task_result (wait_seconds to wait).",
    }))
}

fn summary(t: &board::Task) -> Value {
    json!({"task": t.id, "step": t.step, "status": t.status, "mode": t.sent.mode, "anonymized": t.anonymized, "control": t.control, "cost_usd": t.cost_usd, "produced": t.produced.len()})
}

fn rebuild_task_status(ctx: &mut Ctx<'_>, params: Value) -> Result<ToolOutput, ToolError> {
    let p: StatusParams = parse_params(params)?;
    let ws = workspace(ctx, p.project.as_deref())?;
    let b = board(ctx, &ws);
    match p.task {
        Some(id) => value(serde_json::to_value(b.get(&id).ok_or_else(|| missing(&id))?).unwrap_or(Value::Null)),
        None => {
            let tasks: Vec<Value> = b.list().iter().map(summary).collect();
            let s = settings(ctx);
            value(json!({"enabled": s.enabled, "anonymize": s.anonymize, "parallel": s.parallel(), "tasks": tasks}))
        }
    }
}

fn missing(id: &str) -> ToolError {
    ToolError::new(ErrorCode::NotFound, format!("There is no task {id}.")).with_remediation("List them with rebuild_task_status.")
}

fn rebuild_task_result(ctx: &mut Ctx<'_>, params: Value) -> Result<ToolOutput, ToolError> {
    let p: ResultParams = parse_params(params)?;
    let ws = workspace(ctx, p.project.as_deref())?;
    let b = board(ctx, &ws);
    let wait = Duration::from_secs(p.wait_seconds.unwrap_or(0)).min(MAX_WAIT);
    let until = Instant::now() + wait;
    let t = loop {
        let t = b.get(&p.task).ok_or_else(|| missing(&p.task))?;
        if t.status.finished() || Instant::now() >= until || ctx.cancel.is_cancelled() {
            break t;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let next = match t.status {
        board::Status::Refused => {
            "The worker declined. Ask the person with core_person_ask what to do; they decide with rebuild_task_decide. Don't reword or resend the package."
        }
        board::Status::ContractFailed => "The report's contract still failed after corrections: read the problems, then send a clearer package for the step.",
        board::Status::Done if t.control => "A control run: compare its files with the blinded task's using rebuild_code_compare; never merge them.",
        board::Status::Done if !t.produced.is_empty() => "Merge its files with rebuild_task_merge, then build and check.",
        board::Status::Queued | board::Status::Running => "Still working: call again with wait_seconds.",
        _ => "",
    };
    let mut v = serde_json::to_value(&t).unwrap_or(Value::Null);
    if let Some(o) = v.as_object_mut() {
        o.insert("next".into(), json!(next));
    }
    value(v)
}

fn rebuild_task_stop(ctx: &mut Ctx<'_>, params: Value) -> Result<ToolOutput, ToolError> {
    let p: TaskParams = parse_params(params)?;
    let ws = workspace(ctx, p.project.as_deref())?;
    let b = board(ctx, &ws);
    b.get(&p.task).ok_or_else(|| missing(&p.task))?;
    value(json!({"task": p.task, "stopping": b.stop(&p.task)}))
}

fn rebuild_task_merge(ctx: &mut Ctx<'_>, params: Value) -> Result<ToolOutput, ToolError> {
    let p: MergeParams = parse_params(params)?;
    let ws = workspace(ctx, p.project.as_deref())?;
    if let Some(why) = super::outside_step_folder(&p.into).filter(|_| !p.into.trim().is_empty()) {
        return Err(ToolError::invalid(format!("`into` {:?} {why}", p.into)).with_remediation("Give a folder relative to the app folder."));
    }
    let into = ws.app_dir().join(p.into.trim());
    let files = board(ctx, &ws).merge(&p.task, &into)?;
    value(json!({"task": p.task, "into": into.strip_prefix(&ws.root).unwrap_or(&into).to_string_lossy(), "files": files}))
}

fn rebuild_task_decide(ctx: &mut Ctx<'_>, params: Value) -> Result<ToolOutput, ToolError> {
    let p: DecideParams = parse_params(params)?;
    if !matches!(ctx.caller, Caller::Ui | Caller::Cli) {
        return Err(ToolError::new(ErrorCode::NoPermission, "Only the person decides about a declined step.")
            .with_remediation("Ask them with core_person_ask; they answer in the app or with `craft-anything-cli rebuild-task-decide`."));
    }
    let ws = workspace(ctx, p.project.as_deref())?;
    let t = board(ctx, &ws).decide(&p.task, p.decision)?;
    value(json!({"task": t.id, "step": t.step, "decision": t.decision, "status": t.status}))
}

fn rebuild_terms_add(ctx: &mut Ctx<'_>, params: Value) -> Result<ToolOutput, ToolError> {
    let p: TermsParams = parse_params(params)?;
    let ws = workspace(ctx, p.project.as_deref())?;
    let all = board::add_terms(&ws.root, &p.terms)?;
    value(json!({"terms": all, "checked": denylist(&ws).len()}))
}

/// The probe's answer, read from the JSON object in its reply.
fn read_probe(reply: &str) -> (Option<String>, Option<f64>, String) {
    let json = reply.find('{').zip(reply.rfind('}')).and_then(|(a, b)| reply.get(a..=b)).and_then(|s| serde_json::from_str::<Value>(s).ok());
    let guess = json.as_ref().and_then(|v| v.get("guess")).and_then(Value::as_str).map(str::to_string).filter(|g| !g.trim().is_empty());
    let confidence = json.as_ref().and_then(|v| v.get("confidence")).and_then(Value::as_f64);
    let because = json.as_ref().and_then(|v| v.get("because")).and_then(Value::as_str).unwrap_or_default().to_string();
    (guess, confidence, because)
}

fn rebuild_task_probe(ctx: &mut Ctx<'_>, params: Value) -> Result<ToolOutput, ToolError> {
    let p: ProbeParams = parse_params(params)?;
    let s = require_on(ctx)?;
    let ws = workspace(ctx, p.project.as_deref())?;
    let deny = denylist(&ws);
    let cx = SendCx { deny, anonymize: s.anonymize, parallel: 1, command_limit: Duration::from_secs(1), starter: starter(ctx)?, control: false };
    let prepared = board(ctx, &ws).prepare(&p.package, &cx, &reader(ws.root.clone()))?;
    let dir = super::host::step_dir(&format!("{}-probe", std::process::id()))?;
    let host = Arc::new(BlindHost::new(&dir, Mode::Analyse, Duration::from_secs(1))?);
    let mut conv = (cx.starter)(&host, Mode::Analyse)?;
    let cancel = ctx.cancel.clone();
    let reply = worker::ask(conv.as_mut(), &worker::probe_message(&prepared.sent), &|| cancel.is_cancelled(), PROBE_LIMIT);
    let _ = std::fs::remove_dir_all(&dir);
    let reply = reply.ok_or_else(|| {
        ToolError::new(ErrorCode::ProgramFailed, "The Worker model didn't answer the probe.").with_remediation("Try again, or check the Worker backend.")
    })?;
    let (guess, confidence, because) = read_probe(&reply);
    let named = guess.as_deref().is_some_and(|g| !cx.deny.check(&TaskPackage { problem: g.to_string(), ..TaskPackage::default() }).is_empty());
    value(json!({
        "guess": guess, "confidence": confidence, "because": because, "recognized": named, "anonymized": s.anonymize,
        "next": if named { "The package gives its source away: describe it more generally, add the clues as terms (rebuild_terms_add), or turn on the Anonymized switch." } else { "" },
    }))
}

fn rebuild_vectors_replay(ctx: &mut Ctx<'_>, params: Value) -> Result<ToolOutput, ToolError> {
    let p: ReplayParams = parse_params(params)?;
    let ws = workspace(ctx, p.project.as_deref())?;
    let save = |rel: &str, v: Value| -> Result<(), ToolError> {
        let path = ws.root.join(rel);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| ToolError::io(dir.display(), e))?;
        }
        std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap_or_default()).map_err(|e| ToolError::io(path.display(), e))
    };
    if let Some(setup) = &p.setup {
        save(vectors::REPLAY_FILE, serde_json::to_value(setup).unwrap_or(Value::Null))?;
    }
    if let Some(vs) = &p.vectors {
        save(vectors::VECTORS_FILE, serde_json::to_value(vs).unwrap_or(Value::Null))?;
    }
    let (setup, vs) = vectors::load(&ws.root)?;
    let cancel = ctx.cancel.clone();
    let results = vectors::replay(&ws.app_dir(), &setup, &vs, &move || cancel.is_cancelled())?;
    let passed = results.iter().filter(|r| r.passed).count();
    value(json!({"passed": passed, "total": vs.len(), "results": results}))
}

fn rebuild_code_compare(ctx: &mut Ctx<'_>, params: Value) -> Result<ToolOutput, ToolError> {
    let p: CompareParams = parse_params(params)?;
    let ws = workspace(ctx, p.project.as_deref())?;
    let folder = |rel: &str| -> Result<PathBuf, ToolError> {
        if let Some(why) = super::outside_step_folder(rel) {
            return Err(ToolError::invalid(format!("{rel:?} {why}")));
        }
        let path = ws.root.join(rel.trim());
        if path.is_dir() { Ok(path) } else { Err(ToolError::new(ErrorCode::NotFound, format!("{rel} isn't a folder in the project."))) }
    };
    let (a, b) = (originality::code_files(&folder(&p.a)?), originality::code_files(&folder(&p.b)?));
    let mut c = originality::compare(&a, &b);
    c.files.truncate(50);
    value(json!({"a_files": a.len(), "b_files": b.len(), "overall": c.overall, "files": c.files}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_is_named_by_the_scheme_and_lives_in_the_crew_toolset() {
        for s in specs() {
            assert!(s.id.starts_with("rebuild_"), "{}", s.id);
            assert_eq!(s.toolset, CREW_TOOLSET);
        }
    }

    #[test]
    fn the_probe_answer_is_read_from_the_json_in_its_reply() {
        let (g, c, b) = read_probe("Sure.\n{\"guess\": \"Some Game\", \"confidence\": 70, \"because\": \"tile sizes\"} done");
        assert_eq!((g.as_deref(), c, b.as_str()), (Some("Some Game"), Some(70.0), "tile sizes"));
        assert_eq!(read_probe("{\"guess\": null, \"confidence\": 5}").0, None);
        assert_eq!(read_probe("no idea").0, None);
    }

    fn config(toml_text: &str) -> crate::AiConfig {
        crate::AiConfig::from_table(&toml::from_str(toml_text).unwrap()).unwrap()
    }

    const CLAUDE_KEY: &str = "[[backends]]\nname = \"Claude\"\nkind = \"anthropic\"\nmodel = \"claude-sonnet-5-5\"\n";
    const CLAUDE_CODE: &str = "[[backends]]\nname = \"Claude Code\"\nkind = \"agent_cli\"\nmodel = \"claude\"\n";

    #[test]
    fn a_claude_api_key_runs_workers_by_default_and_when_chosen() {
        // Beside a coding agent, the Worker role falls to the AI with the key.
        let both = config(&format!("{CLAUDE_CODE}{CLAUDE_KEY}"));
        assert_eq!(worker_entry(&both).unwrap().config.name, "Claude");
        let chosen = config(&format!("{CLAUDE_CODE}{CLAUDE_KEY}[roles]\nworker = \"Claude\"\n"));
        assert_eq!(worker_entry(&chosen).unwrap().config.kind, BackendKind::Anthropic);
    }

    #[test]
    fn a_coding_agent_program_chosen_as_worker_is_refused_with_the_reason() {
        let cfg = config(&format!("{CLAUDE_CODE}{CLAUDE_KEY}[roles]\nworker = \"Claude Code\"\n"));
        let e = worker_entry(&cfg).unwrap_err();
        assert!(e.message.contains("Claude API key") && e.remediation.is_some(), "{e:?}");
        assert!(worker_entry(&crate::AiConfig::default()).is_err(), "no AI at all");
    }

    #[test]
    fn the_name_map_is_never_given_to_a_worker() {
        let dir = tempfile::tempdir().unwrap();
        let read = reader(dir.path().to_path_buf());
        assert!(read("blind/map.json").is_err());
        assert!(read("capture/missing.txt").is_err());
        std::fs::write(dir.path().join("x.txt"), "x").unwrap();
        assert_eq!(read("x.txt").unwrap(), b"x");
    }
}
