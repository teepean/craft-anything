//! Test vectors: inputs given to the original and the output it produced, replayed against the
//! rebuild and compared byte for byte.
//!
//! The Lead records vectors while it studies the original (or a worker reports them in an analyse
//! step) and saves them in the project as `blind/vectors.json`, with how to run the rebuild in
//! `blind/replay.json`. Implement workers get them as files without being told where they came from;
//! the Check step replays them against the built app ([`replay`]), so a blinded build is held to the
//! original's observed behaviour, not to a worker's own claims.

use craft_anything_evidence::ToolError;
use craft_anything_platform::process::Process;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::Duration;

/// Where a project keeps its vectors, relative to its folder.
pub const VECTORS_FILE: &str = "blind/vectors.json";
/// How to run the rebuild for a replay, relative to the project folder.
pub const REPLAY_FILE: &str = "blind/replay.json";
/// Longest one vector's run may take when the setup names no limit.
pub const DEFAULT_LIMIT: Duration = Duration::from_secs(30);
/// Most vectors replayed in one go.
pub const MAX_VECTORS: usize = 500;
/// Most output kept from one run.
const OUTPUT_CAP: usize = 4 * 1024 * 1024;

/// One input and the output the original gave for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Vector {
    pub name: String,
    /// Arguments after the setup's own.
    #[serde(default)]
    pub args: Vec<String>,
    /// Standard input as text, or as hex with `stdin_hex`.
    #[serde(default)]
    pub stdin: String,
    #[serde(default)]
    pub stdin_hex: bool,
    /// The standard output the original produced: text, or hex with `expected_hex`.
    pub expected_stdout: String,
    #[serde(default)]
    pub expected_hex: bool,
    /// The exit code the original ended with, when it matters.
    #[serde(default)]
    pub expected_exit: Option<i32>,
}

/// How to run the rebuild: a program and its first arguments, in a folder of the app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Setup {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Relative to the app folder; empty is the app folder.
    #[serde(default)]
    pub folder: String,
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

/// What one vector gave.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Replayed {
    pub name: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    /// Byte offset of the first difference in standard output, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_difference: Option<usize>,
    /// Why it didn't run, or what differed, in words.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
}

fn bytes_of(text: &str, hex: bool) -> Result<Vec<u8>, ToolError> {
    if !hex {
        return Ok(text.as_bytes().to_vec());
    }
    let clean: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    if !clean.len().is_multiple_of(2) {
        return Err(ToolError::invalid("A hex value has an odd number of digits."));
    }
    (0..clean.len())
        .step_by(2)
        .map(|i| clean.get(i..i + 2).and_then(|b| u8::from_str_radix(b, 16).ok()).ok_or_else(|| ToolError::invalid(format!("{clean:?} isn't hex."))))
        .collect()
}

/// Load a project's vectors and setup.
pub fn load(project: &Path) -> Result<(Setup, Vec<Vector>), ToolError> {
    let read = |rel: &str| {
        let path = project.join(rel);
        std::fs::read_to_string(&path).map_err(|e| ToolError::io(path.display(), e))
    };
    let setup: Setup = serde_json::from_str(&read(REPLAY_FILE)?).map_err(|e| ToolError::invalid(format!("{REPLAY_FILE} can't be read: {e}")))?;
    let vectors: Vec<Vector> = serde_json::from_str(&read(VECTORS_FILE)?).map_err(|e| ToolError::invalid(format!("{VECTORS_FILE} can't be read: {e}")))?;
    Ok((setup, vectors))
}

/// The Check step's id for the replay.
pub const CHECK_ID: &str = "vectors";

/// A replay as one check's outcome: passed only when every vector did, with a note naming the
/// ones that didn't.
pub fn summary(results: &[Replayed]) -> (bool, String) {
    let failed: Vec<&Replayed> = results.iter().filter(|r| !r.passed).collect();
    if results.is_empty() {
        return (false, "No test vectors ran.".into());
    }
    if failed.is_empty() {
        return (true, format!("All {} test vectors give the original's output.", results.len()));
    }
    let shown: Vec<String> = failed.iter().take(10).map(|r| format!("{}: {}", r.name, r.note)).collect();
    (false, format!("{} of {} test vectors differ from the original: {}", failed.len(), results.len(), shown.join("; ")))
}

/// Whether a project has both a setup and vectors to replay.
pub fn present(project: &Path) -> bool {
    project.join(REPLAY_FILE).is_file() && project.join(VECTORS_FILE).is_file()
}

/// Run every vector against the rebuild in `app`. `stop` is asked between vectors.
pub fn replay(app: &Path, setup: &Setup, vectors: &[Vector], stop: &dyn Fn() -> bool) -> Result<Vec<Replayed>, ToolError> {
    if let Some(why) = super::outside_step_folder(&setup.folder).filter(|_| !setup.folder.trim().is_empty()) {
        return Err(ToolError::invalid(format!("The replay folder {:?} {why}", setup.folder)));
    }
    if vectors.len() > MAX_VECTORS {
        return Err(ToolError::invalid(format!("{} vectors; at most {MAX_VECTORS} are replayed at once.", vectors.len())));
    }
    let cwd = app.join(setup.folder.trim());
    let limit = setup.timeout_seconds.map(Duration::from_secs).unwrap_or(DEFAULT_LIMIT);
    let mut out = Vec::new();
    for v in vectors {
        if stop() {
            break;
        }
        let (stdin, expected) = match (bytes_of(&v.stdin, v.stdin_hex), bytes_of(&v.expected_stdout, v.expected_hex)) {
            (Ok(i), Ok(e)) => (i, e),
            (Err(e), _) | (_, Err(e)) => {
                out.push(Replayed { name: v.name.clone(), passed: false, exit_code: None, first_difference: None, note: e.message });
                continue;
            }
        };
        let run = Process::new(&setup.program).args(setup.args.iter().chain(&v.args)).cwd(&cwd).stdin_bytes(stdin).timeout(limit).stdout_cap(OUTPUT_CAP).run();
        let r = match run {
            Err(e) => Replayed { name: v.name.clone(), passed: false, exit_code: None, first_difference: None, note: e.message },
            Ok(o) => {
                let diff = first_difference(&o.stdout, &expected);
                let exit_ok = v.expected_exit.is_none_or(|want| o.code == Some(want));
                let note = match (diff, exit_ok) {
                    (None, true) => String::new(),
                    (Some(at), _) => format!("standard output differs from byte {at} ({} bytes expected, {} given)", expected.len(), o.stdout.len()),
                    (None, false) => format!("exit code {:?}, expected {:?}", o.code, v.expected_exit),
                };
                Replayed { name: v.name.clone(), passed: diff.is_none() && exit_ok && !o.stdout_truncated, exit_code: o.code, first_difference: diff, note }
            }
        };
        out.push(r);
    }
    Ok(out)
}

fn first_difference(got: &[u8], want: &[u8]) -> Option<usize> {
    match got.iter().zip(want).position(|(a, b)| a != b) {
        Some(at) => Some(at),
        None if got.len() != want.len() => Some(got.len().min(want.len())),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vector(name: &str, stdin: &str, expected: &str) -> Vector {
        Vector {
            name: name.into(),
            args: vec![],
            stdin: stdin.into(),
            stdin_hex: false,
            expected_stdout: expected.into(),
            expected_hex: false,
            expected_exit: None,
        }
    }

    #[test]
    fn differences_are_found_at_the_first_byte_that_differs() {
        assert_eq!(first_difference(b"abc", b"abc"), None);
        assert_eq!(first_difference(b"abx", b"abc"), Some(2));
        assert_eq!(first_difference(b"ab", b"abc"), Some(2), "a shorter output differs where it ends");
        assert_eq!(bytes_of("de ad", true).unwrap(), [0xde, 0xad]);
        assert!(bytes_of("abc", true).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_rebuild_passes_the_vectors_it_matches_and_fails_the_others() {
        let app = tempfile::tempdir().unwrap();
        let setup = Setup { program: "tr".into(), args: vec!["a-z".into(), "A-Z".into()], folder: String::new(), timeout_seconds: Some(10) };
        let vs = vec![vector("upper", "hello", "HELLO"), vector("wrong", "hello", "HELLo"), Vector { expected_exit: Some(3), ..vector("exit", "x", "X") }];
        let got = replay(app.path(), &setup, &vs, &|| false).unwrap();
        let passed: Vec<bool> = got.iter().map(|r| r.passed).collect();
        assert_eq!(passed, [true, false, false]);
        assert_eq!(got.get(1).and_then(|r| r.first_difference), Some(4));
    }

    #[test]
    fn a_replay_passes_only_when_every_vector_does() {
        let r = |name: &str, passed| Replayed { name: name.into(), passed, exit_code: Some(0), first_difference: None, note: "differs".into() };
        assert!(summary(&[r("a", true), r("b", true)]).0);
        let (ok, note) = summary(&[r("a", true), r("b", false)]);
        assert!(!ok && note.contains("b: differs"), "{note}");
        assert!(!summary(&[]).0, "nothing replayed is not a pass");
    }

    #[test]
    fn a_replay_folder_outside_the_app_is_refused() {
        let app = tempfile::tempdir().unwrap();
        let setup = Setup { program: "x".into(), args: vec![], folder: "../..".into(), timeout_seconds: None };
        assert!(replay(app.path(), &setup, &[], &|| false).is_err());
    }
}
