//! The cache key of a command: what it runs, where, and the content of what it reads.
//!
//! Content comes from git. The worktree, tracked and untracked files alike but not ignored ones,
//! is staged into a throwaway index copied from the real one (so git's stat cache does most of
//! the work) and written as a tree. Two worktrees with the same content get the same tree hash,
//! whatever their paths, branches or commits.

use crate::sha256::{self, Digest, Sha256};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

pub const KEY_VERSION: &str = "nanoci-key 1";

/// Variables that change what Rust builds and tests do, always part of the key.
pub const ENV_DEFAULT: &[&str] = &[
    "RUSTFLAGS",
    "RUSTDOCFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "CARGO_BUILD_TARGET",
    "CARGO_BUILD_RUSTFLAGS",
    "RUSTUP_TOOLCHAIN",
    "RUST_MIN_STACK",
];

/// Programs whose results depend on the Rust toolchain, keyed with `rustc -vV` under `auto`.
const RUST_PROGRAMS: &[&str] = &[
    "cargo",
    "rustc",
    "rustdoc",
    "cargo-nextest",
    "clippy-driver",
];

pub const INPUTS_MAX: usize = 256;
pub const ENV_MAX: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toolchain {
    Auto,
    Rust,
    None,
}

#[derive(Clone, Debug)]
pub struct Spec {
    pub argv: Vec<OsString>,
    /// Paths (relative to the working directory) whose content the command reads. Empty means
    /// the whole repository.
    pub inputs: Vec<PathBuf>,
    pub env: Vec<String>,
    pub extra: Vec<String>,
    pub toolchain: Toolchain,
}

#[derive(Debug)]
pub struct Key {
    pub digest: Digest,
    pub material: Vec<u8>,
    pub root: PathBuf,
}

pub fn compute(cwd: &Path, spec: &Spec, scratch: &Path) -> Result<Key, String> {
    assert!(!spec.argv.is_empty(), "a key needs a command");
    if spec.inputs.len() > INPUTS_MAX {
        return Err(format!("at most {INPUTS_MAX} inputs"));
    }
    if spec.env.len() > ENV_MAX {
        return Err(format!("at most {ENV_MAX} environment variables"));
    }
    let cwd = fs::canonicalize(cwd).map_err(|error| format!("working directory: {error}"))?;
    let root = PathBuf::from(git(&cwd, &["rev-parse", "--show-toplevel"], None)?);
    let root = fs::canonicalize(&root).map_err(|error| format!("repository root: {error}"))?;
    let cwd_rel = relative(&root, &cwd).ok_or("working directory is outside the repository")?;
    let tree = worktree_tree(&root, scratch)?;

    let mut material = Vec::new();
    line(&mut material, KEY_VERSION.as_bytes());
    field(&mut material, "os", std::env::consts::OS.as_bytes());
    field(&mut material, "arch", std::env::consts::ARCH.as_bytes());
    field(&mut material, "cwd", path_bytes(&cwd_rel));
    for arg in &spec.argv {
        field(&mut material, "arg", arg.as_bytes());
    }
    if spec.inputs.is_empty() {
        field(&mut material, "tree .", tree.as_bytes());
    } else {
        let mut inputs = Vec::with_capacity(spec.inputs.len());
        for input in &spec.inputs {
            let absolute = normalize(&cwd.join(input));
            let rel = relative(&root, &absolute)
                .ok_or_else(|| format!("input {} is outside the repository", input.display()))?;
            inputs.push(rel);
        }
        inputs.sort();
        inputs.dedup();
        for rel in &inputs {
            let object = subtree(&root, &tree, rel)?;
            let mut name = b"tree ".to_vec();
            name.extend_from_slice(path_bytes(rel));
            field_raw(&mut material, &name, object.as_bytes());
        }
    }
    let mut names: Vec<&str> = ENV_DEFAULT
        .iter()
        .copied()
        .chain(spec.env.iter().map(String::as_str))
        .collect();
    names.sort_unstable();
    names.dedup();
    for name in names {
        let mut entry = name.as_bytes().to_vec();
        match std::env::var_os(name) {
            Some(value) => {
                entry.push(b'=');
                entry.extend_from_slice(value.as_bytes());
            }
            None => entry.extend_from_slice(b" unset"),
        }
        field(&mut material, "env", &entry);
    }
    if wants_rust(spec) {
        let version = Command::new("rustc")
            .arg("-vV")
            .current_dir(&cwd)
            .output()
            .map_err(|error| format!("rustc -vV: {error}"))?;
        if !version.status.success() {
            return Err("rustc -vV failed".into());
        }
        field(&mut material, "rustc", &version.stdout);
    }
    for extra in &spec.extra {
        field(&mut material, "extra", extra.as_bytes());
    }
    let mut hasher = Sha256::new();
    hasher.update(&material);
    Ok(Key {
        digest: hasher.finish(),
        material,
        root,
    })
}

fn wants_rust(spec: &Spec) -> bool {
    match spec.toolchain {
        Toolchain::Rust => true,
        Toolchain::None => false,
        Toolchain::Auto => {
            let program = Path::new(&spec.argv[0]);
            let name = program.file_name().unwrap_or(program.as_os_str());
            RUST_PROGRAMS.iter().any(|known| name == OsStr::new(known))
        }
    }
}

/// The tree hash of the worktree as `git add -A` would stage it, without touching the real index.
fn worktree_tree(root: &Path, scratch: &Path) -> Result<String, String> {
    fs::create_dir_all(scratch).map_err(|error| format!("scratch directory: {error}"))?;
    let index = scratch.join(format!(
        "index-{}-{}",
        std::process::id(),
        crate::store::now_ms()
    ));
    let real = PathBuf::from(git(
        root,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        None,
    )?);
    if real.exists() {
        // The real index is replaced by rename, never written in place, so a copy is consistent.
        fs::copy(&real, &index).map_err(|error| format!("copy index: {error}"))?;
    }
    let result = git(root, &["add", "--all", "--", "."], Some(&index))
        .and_then(|_| git(root, &["write-tree"], Some(&index)));
    let _ = fs::remove_file(&index);
    let tree = result?;
    if tree.len() < 40 || !tree.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("git write-tree printed {tree:?}"));
    }
    Ok(tree)
}

fn subtree(root: &Path, tree: &str, rel: &Path) -> Result<String, String> {
    if rel.as_os_str().is_empty() {
        return Ok(tree.to_string());
    }
    let mut spec = OsString::from(tree);
    spec.push(":");
    spec.push(rel.as_os_str());
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(&spec)
        .output()
        .map_err(|error| format!("git rev-parse: {error}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Ok("absent".to_string())
    }
}

pub fn git(dir: &Path, args: &[&str], index: Option<&Path>) -> Result<String, String> {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir).args(args);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let output = command.output().map_err(|error| format!("git: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Lexical normalization: drops `.` and folds `..`, without touching the file system, so a
/// deleted input still has a path.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn relative(root: &Path, path: &Path) -> Option<PathBuf> {
    path.strip_prefix(root).ok().map(Path::to_path_buf)
}

fn path_bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

fn line(material: &mut Vec<u8>, bytes: &[u8]) {
    material.extend_from_slice(bytes);
    material.push(b'\n');
}

/// `name len:bytes\n`, so no value can be confused with the next field.
fn field(material: &mut Vec<u8>, name: &str, value: &[u8]) {
    field_raw(material, name.as_bytes(), value);
}

fn field_raw(material: &mut Vec<u8>, name: &[u8], value: &[u8]) {
    material.extend_from_slice(name);
    material.push(b' ');
    material.extend_from_slice(value.len().to_string().as_bytes());
    material.push(b':');
    material.extend_from_slice(value);
    material.push(b'\n');
}

pub fn short(digest: &Digest) -> String {
    sha256::hex(digest)[..12].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_folds_parents() {
        assert_eq!(
            normalize(Path::new("/a/b/../c/./d")),
            PathBuf::from("/a/c/d")
        );
    }

    #[test]
    fn fields_are_length_prefixed() {
        let mut one = Vec::new();
        field(&mut one, "arg", b"a b");
        let mut two = Vec::new();
        field(&mut two, "arg", b"a");
        field(&mut two, "arg", b"b");
        assert_ne!(one, two);
        assert_eq!(one, b"arg 3:a b\n");
    }
}
