//! What a blinded worker can reach: its step folder and nothing else.
//!
//! [`BlindHost`] is the [`ToolHost`] a worker's agent loop runs on. It offers its own few tools,
//! not the engine's: the engine's tools see the project, its target and its evidence, which would
//! tell the worker what it is working on. Paths are relative to the step folder, which sits outside
//! the project (see [`step_dir`]) so not even its location names the source. Commands run there
//! with a cleared environment whose home and temporary folders are the step folder, and with web
//! proxies set to an address nothing answers on, so package managers and most programs can't reach
//! the network. A program that ignores proxies still can: this is a barrier against accidents and
//! habits, not a sandbox.

use super::Mode;
use crate::agent::ToolHost;
use crate::model::ToolDef;
use craft_anything_engine::{CancelToken, ToolOutput, Toolset};
use craft_anything_evidence::{ErrorCode, ToolError};
use craft_anything_platform::process::Process;
use craft_anything_platform::sync::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::PoisonError;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const LIST_TOOL: &str = "step_files_list";
pub const READ_TOOL: &str = "step_file_read";
pub const WRITE_TOOL: &str = "step_file_write";
pub const EDIT_TOOL: &str = "step_file_edit";
pub const RUN_TOOL: &str = "step_command_run";

/// Largest piece of a file one read returns.
const MAX_READ: usize = 256 * 1024;
/// Largest file a write may create.
const MAX_WRITE: usize = 8 * 1024 * 1024;
/// Most entries one listing returns.
const MAX_ENTRIES: usize = 2_000;
/// Output kept from a command: its end, where errors are.
const OUTPUT_TAIL: usize = 24 * 1024;
/// A command's limit when it asks for none.
pub const DEFAULT_COMMAND_LIMIT: Duration = Duration::from_secs(10 * 60);
/// The folder inside a step folder that commands use for temporary files.
const TMP: &str = ".tmp";
/// Where nothing answers: web proxies point here, so web requests fail at once.
const NO_PROXY_ADDRESS: &str = "http://127.0.0.1:9";

/// A new, empty step folder outside every project: `<temp>/cany-steps/<id>`.
pub fn step_dir(id: &str) -> Result<PathBuf, ToolError> {
    let dir = std::env::temp_dir().join("cany-steps").join(id);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|e| ToolError::io(dir.display(), e))?;
    }
    std::fs::create_dir_all(dir.join(TMP)).map_err(|e| ToolError::io(dir.display(), e))?;
    Ok(dir)
}

/// The toolsets a worker's loop starts with: its host files every tool under Build.
pub fn worker_toolsets() -> std::collections::BTreeSet<Toolset> {
    std::collections::BTreeSet::from([Toolset::Build])
}

/// The host a blinded worker's agent loop runs on.
pub struct BlindHost {
    root: PathBuf,
    mode: Mode,
    command_limit: Duration,
    refused: AtomicBool,
    log: Mutex<Vec<(String, Value)>>,
}

impl BlindHost {
    /// A host for the step folder `root` (which must exist). `command_limit` is the longest a
    /// command may run.
    pub fn new(root: &Path, mode: Mode, command_limit: Duration) -> Result<BlindHost, ToolError> {
        let root = root.canonicalize().map_err(|e| ToolError::io(root.display(), e))?;
        Ok(BlindHost { root, mode, command_limit, refused: AtomicBool::new(false), log: Mutex::new(Vec::new()) })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The model declined the task (its turn ended with a refusal).
    pub fn refused(&self) -> bool {
        self.refused.load(Ordering::SeqCst)
    }

    /// What the loop journaled, oldest first.
    pub fn log(&self) -> Vec<(String, Value)> {
        self.log.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn writes(&self) -> bool {
        self.mode == Mode::Implement
    }

    /// `rel` inside the step folder, or why not. With `new`, the file may not exist yet; its folder
    /// is made.
    fn resolve(&self, rel: &str, new: bool) -> Result<PathBuf, ToolError> {
        if let Some(why) = super::outside_step_folder(rel) {
            return Err(ToolError::invalid(format!("{rel:?} {why}")).with_remediation("Use a path relative to the step folder."));
        }
        let joined = self.root.join(rel.trim());
        let real = if new {
            let parent = joined.parent().unwrap_or(&self.root);
            std::fs::create_dir_all(parent).map_err(|e| ToolError::io(parent.display(), e))?;
            let parent = parent.canonicalize().map_err(|e| ToolError::io(parent.display(), e))?;
            parent.join(joined.file_name().unwrap_or_default())
        } else {
            joined.canonicalize().map_err(|_| ToolError::new(ErrorCode::NotFound, format!("{rel} doesn't exist in the step folder.")))?
        };
        // A link that leads out of the folder is refused like `..`.
        if !real.starts_with(&self.root) {
            return Err(ToolError::invalid(format!("{rel:?} leads outside the step folder.")));
        }
        Ok(real)
    }

    fn rel(&self, p: &Path) -> String {
        p.strip_prefix(&self.root).unwrap_or(p).to_string_lossy().replace('\\', "/")
    }

    fn list(&self, p: ListParams) -> Result<Value, ToolError> {
        let start = match p.path.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(rel) => self.resolve(rel, false)?,
            None => self.root.clone(),
        };
        let mut out = Vec::new();
        let mut stack = vec![start];
        let mut more = false;
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            let mut entries: Vec<_> = rd.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for e in entries {
                let path = e.path();
                if path.strip_prefix(&self.root).is_ok_and(|r| r.starts_with(TMP)) {
                    continue;
                }
                if out.len() >= MAX_ENTRIES {
                    more = true;
                    break;
                }
                let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
                let size = if is_dir { None } else { e.metadata().ok().map(|m| m.len()) };
                out.push(json!({"path": self.rel(&path), "dir": is_dir, "bytes": size}));
                if is_dir {
                    stack.push(path);
                }
            }
        }
        Ok(json!({"entries": out, "more": more}))
    }

    fn read(&self, p: ReadParams) -> Result<Value, ToolError> {
        let path = self.resolve(&p.path, false)?;
        let bytes = std::fs::read(&path).map_err(|e| ToolError::io(p.path.as_str(), e))?;
        let Ok(text) = String::from_utf8(bytes.clone()) else {
            let shown: String = bytes.iter().take(4096).map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ");
            return Ok(json!({"path": p.path, "binary": true, "bytes": bytes.len(), "first_bytes_hex": shown}));
        };
        let offset = p.offset.unwrap_or(1).max(1);
        let limit = p.limit.unwrap_or(2_000).max(1);
        let total = text.lines().count();
        let mut piece = String::new();
        let mut cut = false;
        for line in text.lines().skip(offset - 1).take(limit) {
            if piece.len() + line.len() + 1 > MAX_READ {
                cut = true;
                break;
            }
            piece.push_str(line);
            piece.push('\n');
        }
        let shown_to = (offset + piece.lines().count()).saturating_sub(1);
        Ok(json!({"path": p.path, "content": piece, "lines_total": total, "from_line": offset, "to_line": shown_to, "more": cut || shown_to < total}))
    }

    fn write(&self, p: WriteParams) -> Result<Value, ToolError> {
        if p.content.len() > MAX_WRITE {
            return Err(ToolError::invalid(format!("That is {} bytes; one file may be at most {MAX_WRITE}.", p.content.len())));
        }
        let path = self.resolve(&p.path, true)?;
        std::fs::write(&path, &p.content).map_err(|e| ToolError::io(p.path.as_str(), e))?;
        Ok(json!({"path": p.path, "bytes": p.content.len()}))
    }

    fn edit(&self, p: EditParams) -> Result<Value, ToolError> {
        let path = self.resolve(&p.path, false)?;
        let text = std::fs::read_to_string(&path).map_err(|e| ToolError::io(p.path.as_str(), e))?;
        match text.matches(&p.old_text).count() {
            1 => {
                std::fs::write(&path, text.replacen(&p.old_text, &p.new_text, 1)).map_err(|e| ToolError::io(p.path.as_str(), e))?;
                Ok(json!({"path": p.path, "edited": true}))
            }
            0 => Err(ToolError::invalid(format!("old_text isn't in {}.", p.path)).with_remediation("Read the file and copy the text exactly.")),
            n => {
                Err(ToolError::invalid(format!("old_text is in {} {n} times.", p.path))
                    .with_remediation("Give more of the text around it, so it is there once."))
            }
        }
    }

    fn run(&self, p: RunParams, cancel: CancelToken) -> Result<Value, ToolError> {
        let cwd = match p.folder.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(rel) => self.resolve(rel, false)?,
            None => self.root.clone(),
        };
        let limit = p.timeout_seconds.map(Duration::from_secs).unwrap_or(DEFAULT_COMMAND_LIMIT).min(self.command_limit);
        let tmp = self.root.join(TMP);
        let mut cmd = Process::new(&p.program).args(&p.args).cwd(cwd).timeout(limit).stdout_cap(OUTPUT_TAIL).stderr_cap(OUTPUT_TAIL).env_clear();
        for keep in ["PATH", "SystemRoot", "SYSTEMROOT", "ComSpec", "PATHEXT", "WINDIR", "LANG"] {
            if let Some(v) = std::env::var_os(keep) {
                cmd = cmd.env(keep, v);
            }
        }
        for (k, v) in [
            ("HOME", self.root.as_os_str()),
            ("USERPROFILE", self.root.as_os_str()),
            ("TMPDIR", tmp.as_os_str()),
            ("TEMP", tmp.as_os_str()),
            ("TMP", tmp.as_os_str()),
        ] {
            cmd = cmd.env(k, v);
        }
        for k in ["http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "all_proxy"] {
            cmd = cmd.env(k, NO_PROXY_ADDRESS);
        }
        if let Some(input) = p.stdin {
            cmd = cmd.stdin_bytes(input.into_bytes());
        }
        let cancel2 = cancel.clone();
        let out = cmd.cancel_when(move || cancel2.is_cancelled()).run()?;
        Ok(json!({
            "exit_code": out.code,
            "succeeded": out.success,
            "stdout": out.stdout_end_text(),
            "stderr": out.stderr_end_text(),
            "seconds": out.duration.as_secs_f64(),
        }))
    }
}

/// Every file in a step folder (but its temporary folder) and a fingerprint of its contents, to
/// tell afterwards which files a worker made or changed.
pub fn fingerprints(root: &Path) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let path = e.path();
            let Ok(rel) = path.strip_prefix(root) else { continue };
            if rel.starts_with(TMP) {
                continue;
            }
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(path);
            } else if let Ok(bytes) = std::fs::read(&path) {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                bytes.hash(&mut h);
                out.insert(rel.to_string_lossy().replace('\\', "/"), h.finish());
            }
        }
    }
    out
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ListParams {
    #[serde(default)]
    path: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadParams {
    path: String,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteParams {
    path: String,
    content: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditParams {
    path: String,
    old_text: String,
    new_text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunParams {
    program: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    folder: Option<String>,
    #[serde(default)]
    stdin: Option<String>,
    #[serde(default)]
    timeout_seconds: Option<u64>,
}

fn params<T: for<'de> Deserialize<'de>>(input: Value) -> Result<T, ToolError> {
    // A model sometimes sends `{}` for "no arguments" as null.
    let input = if input.is_null() { json!({}) } else { input };
    serde_json::from_value(input).map_err(|e| ToolError::invalid(format!("The arguments don't fit this tool: {e}")))
}

fn def(name: &str, description: &str, schema: Value) -> ToolDef {
    ToolDef { name: name.into(), description: description.into(), schema }
}

impl ToolHost for BlindHost {
    fn tools(&self, _enabled: &std::collections::BTreeSet<Toolset>) -> Vec<ToolDef> {
        let path = json!({"type": "string", "description": "Relative to the step folder."});
        let mut v = vec![
            def(
                LIST_TOOL,
                "List the files in the step folder (or a folder inside it), with their sizes.",
                json!({"type": "object", "properties": {"path": path}}),
            ),
            def(
                READ_TOOL,
                "Read a file in the step folder: text by lines (offset is the first line, from 1; limit the number of lines), or the first bytes of a binary file in hex.",
                json!({"type": "object", "properties": {"path": path, "offset": {"type": "integer"}, "limit": {"type": "integer"}}, "required": ["path"]}),
            ),
        ];
        if self.writes() {
            v.push(def(
                WRITE_TOOL,
                "Write a file in the step folder, making its folders; an existing file is replaced.",
                json!({"type": "object", "properties": {"path": path, "content": {"type": "string"}}, "required": ["path", "content"]}),
            ));
            v.push(def(
                EDIT_TOOL,
                "Replace text that appears exactly once in a file of the step folder.",
                json!({"type": "object", "properties": {"path": path, "old_text": {"type": "string"}, "new_text": {"type": "string"}}, "required": ["path", "old_text", "new_text"]}),
            ));
            v.push(def(
                RUN_TOOL,
                "Run a program in the step folder (or a folder inside it) to build or test your work: program and its arguments, with optional text on its standard input. The network can't be used.",
                json!({"type": "object", "properties": {
                    "program": {"type": "string"}, "args": {"type": "array", "items": {"type": "string"}},
                    "folder": path, "stdin": {"type": "string"}, "timeout_seconds": {"type": "integer"}
                }, "required": ["program"]}),
            ));
        }
        v
    }

    fn toolset_of(&self, id: &str) -> Option<Toolset> {
        self.tools(&Default::default()).iter().any(|t| t.name == id).then_some(Toolset::Build)
    }

    fn toolsets(&self) -> Vec<Toolset> {
        Vec::new()
    }

    fn call(&self, id: &str, input: Value, _consent: bool, cancel: CancelToken) -> Result<ToolOutput, ToolError> {
        let changes = [WRITE_TOOL, EDIT_TOOL, RUN_TOOL].contains(&id);
        if changes && !self.writes() {
            return Err(ToolError::new(ErrorCode::NoPermission, format!("{id} isn't available: this step only reads.")));
        }
        let v = match id {
            LIST_TOOL => self.list(params(input)?)?,
            READ_TOOL => self.read(params(input)?)?,
            WRITE_TOOL => self.write(params(input)?)?,
            EDIT_TOOL => self.edit(params(input)?)?,
            RUN_TOOL => self.run(params(input)?, cancel)?,
            other => return Err(ToolError::invalid(format!("There is no tool {other} here.")).with_remediation(format!("Use {LIST_TOOL} to see the files."))),
        };
        Ok(ToolOutput::Value(v))
    }

    fn journal(&self, kind: &str, entry: Value) {
        if kind == "error" && entry.get("kind").and_then(Value::as_str) == Some("refusal") {
            self.refused.store(true, Ordering::SeqCst);
        }
        self.log.lock().unwrap_or_else(PoisonError::into_inner).push((kind.to_string(), entry));
    }

    fn investigation(&self) -> String {
        String::new()
    }

    fn clean_room(&self) -> bool {
        true
    }

    fn title(&self, id: &str) -> String {
        id.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(mode: Mode) -> (tempfile::TempDir, BlindHost) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("data.txt"), "one\ntwo\nthree\n").unwrap();
        let h = BlindHost::new(dir.path(), mode, Duration::from_secs(30)).unwrap();
        (dir, h)
    }

    fn call(h: &BlindHost, id: &str, input: Value) -> Result<Value, ToolError> {
        h.call(id, input, false, CancelToken::default()).map(|o| match o {
            ToolOutput::Value(v) => v,
            ToolOutput::Evidence(_) => Value::Null,
        })
    }

    #[test]
    fn a_reading_step_offers_no_way_to_change_anything() {
        let (_d, h) = host(Mode::Analyse);
        let names: Vec<String> = h.tools(&Default::default()).into_iter().map(|t| t.name).collect();
        assert!(names.contains(&READ_TOOL.to_string()) && !names.contains(&WRITE_TOOL.to_string()) && !names.contains(&RUN_TOOL.to_string()));
        assert!(call(&h, WRITE_TOOL, json!({"path": "x", "content": "y"})).is_err());
        assert!(call(&h, READ_TOOL, json!({"path": "data.txt", "offset": 2, "limit": 1})).unwrap()["content"].as_str().unwrap().starts_with("two"));
    }

    #[test]
    fn nothing_outside_the_step_folder_can_be_reached() {
        let (d, h) = host(Mode::Implement);
        let outside = d.path().parent().unwrap().join(format!("outside-{}.txt", std::process::id()));
        std::fs::write(&outside, "secret").unwrap();
        for path in ["../outside.txt", "/etc/passwd", "a/../../x"] {
            assert!(call(&h, READ_TOOL, json!({"path": path})).is_err(), "{path}");
            assert!(call(&h, WRITE_TOOL, json!({"path": path, "content": "x"})).is_err(), "{path}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, d.path().join("link.txt")).unwrap();
            assert!(call(&h, READ_TOOL, json!({"path": "link.txt"})).is_err(), "a link out of the folder is refused");
        }
        let _ = std::fs::remove_file(outside);
    }

    #[test]
    fn written_and_edited_files_show_as_changed() {
        let (d, h) = host(Mode::Implement);
        let before = fingerprints(d.path());
        call(&h, WRITE_TOOL, json!({"path": "src/new.rs", "content": "fn a() {}\n"})).unwrap();
        call(&h, EDIT_TOOL, json!({"path": "data.txt", "old_text": "two", "new_text": "2"})).unwrap();
        assert!(call(&h, EDIT_TOOL, json!({"path": "data.txt", "old_text": "nothing", "new_text": "x"})).is_err());
        let after = fingerprints(d.path());
        let changed: Vec<&String> = after.iter().filter(|(k, v)| before.get(*k) != Some(v)).map(|(k, _)| k).collect();
        assert_eq!(changed, ["data.txt", "src/new.rs"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_command_runs_in_the_step_folder_with_its_own_home_and_no_web_proxy_left_open() {
        let (d, h) = host(Mode::Implement);
        let out = call(&h, RUN_TOOL, json!({"program": "sh", "args": ["-c", "pwd; echo $HOME; echo $https_proxy"]})).unwrap();
        let text = out["stdout"].as_str().unwrap();
        let root = d.path().canonicalize().unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.first().map(PathBuf::from), Some(root.clone()));
        assert_eq!(lines.get(1).map(PathBuf::from), Some(root));
        assert_eq!(lines.get(2).copied(), Some(NO_PROXY_ADDRESS));
    }

    #[test]
    fn a_refused_turn_is_noticed_from_the_journal() {
        let (_d, h) = host(Mode::Analyse);
        h.journal("model_turn", json!({}));
        assert!(!h.refused());
        h.journal("error", json!({"kind": "refusal"}));
        assert!(h.refused());
    }
}
