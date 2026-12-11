//! How alike two sets of code are: the measure the originality check uses to compare a blinded
//! worker's output with an unblinded control's (or with any other code).
//!
//! Code is cut into tokens (words, numbers and single symbols; comments and spacing count as
//! nothing), tokens into overlapping runs of [`SHINGLE`], and the two sets of runs are compared by
//! their overlap (Jaccard). Renamed identifiers lower the score, so the stand-ins anonymization
//! leaves are put back before comparing. It is a measurement for maintainers, not a verdict:
//! two independent solutions to a small problem can share much, and a reworded copy can share little.

use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::Path;

/// Tokens in one compared run.
pub const SHINGLE: usize = 7;
/// Largest file read for a comparison.
const MAX_FILE: u64 = 2 * 1024 * 1024;
/// Most files read from one folder.
const MAX_FILES: usize = 5_000;
/// File endings read as code.
const CODE: &[&str] = &[
    "rs", "c", "h", "cc", "cpp", "hpp", "cs", "java", "kt", "swift", "go", "py", "js", "ts", "tsx", "jsx", "lua", "gd", "rb", "php", "html", "css", "scss",
    "glsl", "wgsl", "hlsl", "zig", "dart",
];
/// Folders of build output and dependencies, not read.
const SKIP: &[&str] = &["node_modules", "target", "vendor", "dist", "build", ".git", ".tmp"];

/// The tokens of a piece of code, with `//` and `/* */` comments left out.
pub fn tokens(code: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = code.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '/' if chars.peek() == Some(&'/') => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = ' ';
                for n in chars.by_ref() {
                    if prev == '*' && n == '/' {
                        break;
                    }
                    prev = n;
                }
            }
            c if c.is_alphanumeric() || c == '_' => {
                let mut word = String::from(c);
                while let Some(&n) = chars.peek().filter(|n| n.is_alphanumeric() || **n == '_') {
                    word.push(n);
                    chars.next();
                }
                out.push(word);
            }
            c if c.is_whitespace() => {}
            c => out.push(c.to_string()),
        }
    }
    out
}

/// Fingerprints of every run of [`SHINGLE`] tokens.
fn shingles(tokens: &[String]) -> HashSet<u64> {
    tokens
        .windows(SHINGLE)
        .map(|w| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            w.hash(&mut h);
            h.finish()
        })
        .collect()
}

/// How alike two pieces of code are, from 0 (nothing shared) to 1 (the same runs).
pub fn similarity(a: &str, b: &str) -> f64 {
    jaccard(&shingles(&tokens(a)), &shingles(&tokens(b)))
}

fn jaccard(a: &HashSet<u64>, b: &HashSet<u64>) -> f64 {
    let union = a.union(b).count();
    if union == 0 {
        return 0.0;
    }
    a.intersection(b).count() as f64 / union as f64
}

/// The code files in a folder, by path relative to it.
pub fn code_files(root: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            if out.len() >= MAX_FILES {
                return out;
            }
            let path = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                if !SKIP.contains(&name.as_str()) {
                    stack.push(path);
                }
                continue;
            }
            let code = path.extension().and_then(|x| x.to_str()).is_some_and(|x| CODE.contains(&x.to_ascii_lowercase().as_str()));
            if !code || e.metadata().is_ok_and(|m| m.len() > MAX_FILE) {
                continue;
            }
            if let (Ok(text), Ok(rel)) = (std::fs::read_to_string(&path), path.strip_prefix(root)) {
                out.insert(rel.to_string_lossy().replace('\\', "/"), text);
            }
        }
    }
    out
}

/// One file's closest match in the other folder.
#[derive(Debug, Clone, Serialize)]
pub struct FileMatch {
    pub file: String,
    pub closest: String,
    pub similarity: f64,
}

/// Two folders compared.
#[derive(Debug, Clone, Serialize)]
pub struct Comparison {
    /// All of `a`'s code against all of `b`'s.
    pub overall: f64,
    /// Each file of `a` and its closest file in `b`, most alike first.
    pub files: Vec<FileMatch>,
}

/// Compare the code in two folders.
pub fn compare(a: &BTreeMap<String, String>, b: &BTreeMap<String, String>) -> Comparison {
    let all = |m: &BTreeMap<String, String>| m.values().flat_map(|t| shingles(&tokens(t))).collect::<HashSet<u64>>();
    let overall = jaccard(&all(a), &all(b));
    let b_sh: Vec<(&String, HashSet<u64>)> = b.iter().map(|(k, v)| (k, shingles(&tokens(v)))).collect();
    let mut files: Vec<FileMatch> = a
        .iter()
        .filter_map(|(name, text)| {
            let sh = shingles(&tokens(text));
            b_sh.iter().map(|(other, osh)| (other, jaccard(&sh, osh))).max_by(|x, y| x.1.total_cmp(&y.1)).map(|(other, s)| FileMatch {
                file: name.clone(),
                closest: (*other).clone(),
                similarity: s,
            })
        })
        .collect();
    files.sort_by(|x, y| y.similarity.total_cmp(&x.similarity));
    Comparison { overall, files }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "fn step(pos: f32, vel: f32, dt: f32) -> f32 {\n    let next = pos + vel * dt;\n    if next < 0.0 { 0.0 } else { next }\n}\n";

    #[test]
    fn comments_and_spacing_do_not_make_code_different() {
        let same =
            "// moves a body\nfn step(pos: f32, vel: f32, dt: f32) -> f32 { let next = pos + vel * dt; /* clamp */ if next < 0.0 { 0.0 } else { next } }";
        assert!(similarity(A, same) > 0.99);
    }

    #[test]
    fn different_code_is_less_alike_than_a_copy() {
        let other = "def advance(state, delta):\n    state.x += state.speed * delta\n    return max(state.x, 0)\n";
        assert!(similarity(A, other) < similarity(A, A));
        assert!(similarity(A, other) < 0.1);
    }

    #[test]
    fn each_file_is_matched_with_its_closest_counterpart() {
        let a = BTreeMap::from([("physics.rs".to_string(), A.to_string())]);
        let b = BTreeMap::from([("ui.rs".to_string(), "fn draw() { println!(\"hi\"); }".to_string()), ("motion.rs".to_string(), A.to_string())]);
        let c = compare(&a, &b);
        assert_eq!(c.files.first().map(|m| m.closest.as_str()), Some("motion.rs"));
        assert!(c.overall > 0.0 && c.overall < 1.0);
    }
}
