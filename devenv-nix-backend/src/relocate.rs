//! Let a cached shell serve the same project at a different path.
//!
//! The shell's cache key holds the project root, so a project that moves
//! (for example a CI checkout in a new temporary directory for each job)
//! never gets a hit. With `DEVENV_RELOCATABLE_EVAL_CACHE=1`, the root and
//! the runtime directory in the key are replaced with fixed tokens.
//!
//! The evaluated shell still holds the root: a small number of
//! devenv-generated derivations write it into their outputs. On a cache miss
//! we walk the shell's derivation graph once and record the outputs of every
//! derivation that depends on the root. Other store paths are identical for
//! any root and are reused as they are.
//!
//! On a hit at a different root, we copy only the recorded paths into
//! `.devenv/relocated/<hash>/`, rewriting the old root, the old runtime
//! directory and the old store paths, and rewrite the cached environment the
//! same way. If any step fails, the caller evaluates again.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use devenv_cache_core::compute_string_hash;
use devenv_core::DevenvPaths;

pub const ROOT_TOKEN: &str = "/@devenv-root@";
pub const RUNTIME_TOKEN: &str = "/@devenv-runtime@";

/// Name of the file that records which root a relocated directory serves.
const ROOT_MARKER: &str = ".devenv-root";

pub fn enabled() -> bool {
    std::env::var("DEVENV_RELOCATABLE_EVAL_CACHE").is_ok_and(|v| v == "1")
}

/// Replace the root and runtime directory in the cache-key seed so the key
/// is the same at any project path.
pub fn normalize_key_args(args: &str, root: &Path, runtime: &Path) -> String {
    let pairs = [
        (
            runtime.to_string_lossy().into_owned(),
            RUNTIME_TOKEN.to_owned(),
        ),
        (root.to_string_lossy().into_owned(), ROOT_TOKEN.to_owned()),
    ];
    replace_paths(args, &pairs)
}

/// Where a cached shell was evaluated, and which of its store paths hold
/// that location.
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Relocation {
    #[serde(default)]
    pub root: Option<String>,
    #[serde(default)]
    pub runtime: Option<String>,
    /// Realised store paths that hold the root.
    #[serde(default)]
    pub paths: Vec<String>,
}

impl Relocation {
    /// Record the store paths in the closure of `drv_path` that depend on
    /// the project root.
    pub fn record(drv_path: &str, paths: &DevenvPaths) -> io::Result<Self> {
        let root = paths.root.to_string_lossy().into_owned();
        let found = tainted_outputs(drv_path, &root)?
            .into_iter()
            // Outputs that only exist at build time are not in the shell.
            .filter(|p| fs::symlink_metadata(p).is_ok())
            .collect();
        Ok(Self {
            root: Some(root),
            runtime: Some(paths.runtime.to_string_lossy().into_owned()),
            paths: found,
        })
    }

    /// Make a cached shell usable at `paths.root`.
    ///
    /// Returns `None` when the shell was evaluated at this root, and a
    /// rewriter for the cached environment when it was copied for this root.
    pub fn prepare(&self, paths: &DevenvPaths, has_env: bool) -> io::Result<Option<Rewriter>> {
        let (Some(old_root), Some(old_runtime)) = (&self.root, &self.runtime) else {
            return Err(io::Error::other("cached shell has no relocation data"));
        };
        let new_root = paths.root.to_string_lossy();
        if *old_root == new_root {
            return Ok(None);
        }
        if !has_env {
            return Err(io::Error::other("cached shell has no environment file"));
        }
        let parent = paths.dotfile.join("relocated");
        let dest = parent.join(&compute_string_hash(&new_root)[..16]);
        remove_stale(&parent, &dest)?;

        let started = std::time::Instant::now();
        let mut pairs: Vec<(String, String)> = self
            .paths
            .iter()
            .map(|p| {
                let name = Path::new(p).file_name().unwrap_or_default();
                (p.clone(), dest.join(name).to_string_lossy().into_owned())
            })
            .collect();
        pairs.push((
            old_runtime.clone(),
            paths.runtime.to_string_lossy().into_owned(),
        ));
        pairs.push((old_root.clone(), new_root.into_owned()));
        let rw = Rewriter { pairs };

        if dest.exists() {
            make_writable(&dest)?;
            fs::remove_dir_all(&dest)?;
        }
        fs::create_dir_all(&dest)?;
        for p in &self.paths {
            let src = Path::new(p);
            let name = src
                .file_name()
                .ok_or_else(|| io::Error::other(format!("bad store path {p}")))?;
            copy_rewrite(src, &dest.join(name), &rw)?;
        }
        fs::write(
            dest.join(ROOT_MARKER),
            paths.root.as_os_str().as_encoded_bytes(),
        )?;
        tracing::info!(
            paths = self.paths.len(),
            ms = started.elapsed().as_millis() as u64,
            from = %old_root,
            "Relocated cached shell to a new project root"
        );
        Ok(Some(rw))
    }
}

/// Remove relocated copies whose project root no longer exists.
fn remove_stale(parent: &Path, keep: &Path) -> io::Result<()> {
    let Ok(entries) = fs::read_dir(parent) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if dir == keep {
            continue;
        }
        let gone = match fs::read(dir.join(ROOT_MARKER)) {
            Ok(root) => !Path::new(&*String::from_utf8_lossy(&root)).exists(),
            Err(_) => true,
        };
        if gone {
            let _ = make_writable(&dir);
            let _ = fs::remove_dir_all(&dir);
        }
    }
    Ok(())
}

fn is_name_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"+-._?=".contains(&c)
}

/// Replace each `from` with its `to`, but only where `from` ends at a path
/// boundary, so `/a/job` does not match inside `/a/job2`. Pairs are applied
/// in order.
fn replace_paths(text: &str, pairs: &[(String, String)]) -> String {
    let mut out = text.to_owned();
    for (from, to) in pairs {
        if from.is_empty() || !out.contains(from.as_str()) {
            continue;
        }
        let bytes = out.as_bytes();
        let mut res = String::with_capacity(out.len());
        let mut last = 0;
        for (i, _) in out.match_indices(from.as_str()) {
            if i < last {
                continue;
            }
            let end = i + from.len();
            if end < bytes.len() && is_name_char(bytes[end]) {
                continue;
            }
            res.push_str(&out[last..i]);
            res.push_str(to);
            last = end;
        }
        res.push_str(&out[last..]);
        out = res;
    }
    out
}

/// Every `<store>/<name>` string in `text`.
pub(crate) fn store_paths_in<'a>(text: &'a str, store: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while let Some(off) = text[i..].find(store) {
        let start = i + off;
        let mut end = start + store.len();
        while end < bytes.len() && is_name_char(bytes[end]) {
            end += 1;
        }
        if end > start + store.len() {
            out.push(&text[start..end]);
        }
        i = end;
    }
    out
}

/// Outputs at the start of an ATerm derivation: `Derive([("out","<path>",…`.
fn drv_outputs(text: &str, store: &str) -> Vec<String> {
    let head = text.split("],[").next().unwrap_or("");
    store_paths_in(head, store)
        .into_iter()
        .map(str::to_owned)
        .collect()
}

/// Outputs of every derivation reachable from `drv_path` that depends on
/// `root`, plus plain sources (such as `builtins.toFile`) that hold it.
fn tainted_outputs(drv_path: &str, root: &str) -> io::Result<Vec<String>> {
    let store = Path::new(drv_path)
        .parent()
        .map(|p| format!("{}/", p.display()))
        .ok_or_else(|| io::Error::other("derivation path has no store directory"))?;
    let mut memo: HashMap<String, bool> = HashMap::new();
    let mut tainted: HashSet<String> = HashSet::new();
    let mut texts: HashMap<String, String> = HashMap::new();
    // Iterative post-order walk: a derivation is tainted if its text holds
    // the root or any of its inputs is tainted.
    let mut stack: Vec<(String, bool)> = vec![(drv_path.to_owned(), false)];
    while let Some((p, expanded)) = stack.pop() {
        if memo.contains_key(&p) {
            continue;
        }
        if !expanded {
            let text = fs::read_to_string(&p)?;
            stack.push((p.clone(), true));
            for child in store_paths_in(&text, &store) {
                if memo.contains_key(child) {
                    continue;
                }
                if child.ends_with(".drv") {
                    stack.push((child.to_owned(), false));
                } else {
                    let holds_root = match fs::symlink_metadata(child) {
                        Ok(m) if m.is_file() && m.len() < (1 << 20) => fs::read(child)
                            .map(|b| contains(&b, root.as_bytes()))
                            .unwrap_or(false),
                        _ => false,
                    };
                    if holds_root {
                        tainted.insert(child.to_owned());
                    }
                    memo.insert(child.to_owned(), holds_root);
                }
            }
            texts.insert(p, text);
        } else {
            let text = texts.remove(&p).unwrap_or_default();
            let t = text.contains(root)
                || store_paths_in(&text, &store)
                    .iter()
                    .any(|c| memo.get(*c).copied().unwrap_or(false));
            if t {
                tainted.extend(drv_outputs(&text, &store));
            }
            memo.insert(p, t);
        }
    }
    let mut v: Vec<String> = tainted.into_iter().collect();
    v.sort();
    Ok(v)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

pub struct Rewriter {
    pairs: Vec<(String, String)>,
}

impl Rewriter {
    pub fn apply(&self, s: &str) -> String {
        replace_paths(s, &self.pairs)
    }
}

fn copy_rewrite(src: &Path, dst: &Path, rw: &Rewriter) -> io::Result<()> {
    let m = fs::symlink_metadata(src)?;
    if m.file_type().is_symlink() {
        let target = fs::read_link(src)?;
        symlink(rw.apply(&target.to_string_lossy()), dst)?;
    } else if m.is_dir() {
        fs::create_dir(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_rewrite(&entry.path(), &dst.join(entry.file_name()), rw)?;
        }
    } else {
        let bytes = fs::read(src)?;
        let out = match String::from_utf8(bytes) {
            Ok(text) if !text.contains('\0') => rw.apply(&text).into_bytes(),
            Ok(text) => check_binary(src, text.into_bytes(), rw)?,
            Err(e) => check_binary(src, e.into_bytes(), rw)?,
        };
        fs::write(dst, out)?;
        fs::set_permissions(
            dst,
            fs::Permissions::from_mode(m.permissions().mode() | 0o200),
        )?;
    }
    Ok(())
}

/// A binary file can't be rewritten safely: refuse if it holds a path.
fn check_binary(src: &Path, bytes: Vec<u8>, rw: &Rewriter) -> io::Result<Vec<u8>> {
    if rw.pairs.iter().any(|(f, _)| contains(&bytes, f.as_bytes())) {
        return Err(io::Error::other(format!(
            "binary file {} holds a path to rewrite",
            src.display()
        )));
    }
    Ok(bytes)
}

fn make_writable(dir: &Path) -> io::Result<()> {
    let m = fs::symlink_metadata(dir)?;
    if !m.is_dir() {
        return Ok(());
    }
    fs::set_permissions(
        dir,
        fs::Permissions::from_mode(m.permissions().mode() | 0o700),
    )?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            make_writable(&entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn replace_respects_path_boundaries() {
        let p = pairs(&[("/w/job", "/x/job")]);
        assert_eq!(
            replace_paths("/w/job /w/job/a /w/job2 \"/w/job\" /w/job:/b", &p),
            "/x/job /x/job/a /w/job2 \"/x/job\" /x/job:/b"
        );
    }

    #[test]
    fn key_args_are_the_same_at_any_root() {
        let a = normalize_key_args(
            "root=/w/a/job rt=/run/devenv-1",
            Path::new("/w/a/job"),
            Path::new("/run/devenv-1"),
        );
        let b = normalize_key_args(
            "root=/w/b/job rt=/run/devenv-2",
            Path::new("/w/b/job"),
            Path::new("/run/devenv-2"),
        );
        assert_eq!(a, b);
        assert_eq!(a, format!("root={ROOT_TOKEN} rt={RUNTIME_TOKEN}"));
    }

    #[test]
    fn finds_store_paths() {
        let t = r#"Derive([("out","/nix/store/aaa-x","","")],[("/nix/store/bbb-y.drv",["out"])],["/nix/store/ccc-z"])"#;
        assert_eq!(
            store_paths_in(t, "/nix/store/"),
            vec![
                "/nix/store/aaa-x",
                "/nix/store/bbb-y.drv",
                "/nix/store/ccc-z"
            ]
        );
        assert_eq!(drv_outputs(t, "/nix/store/"), vec!["/nix/store/aaa-x"]);
    }

    /// A fake store: `top` depends on `mid`, which holds the root;
    /// `clean` holds no root.
    #[test]
    fn taint_propagates_up_the_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let s = tmp.path().join("store");
        fs::create_dir(&s).unwrap();
        let st = format!("{}/", s.display());
        let w = |n: &str, t: String| fs::write(s.join(n), t).unwrap();
        w(
            "c-clean.drv",
            format!(r#"Derive([("out","{st}c-clean-out","","")],[],[])"#),
        );
        w(
            "m-mid.drv",
            format!(r#"Derive([("out","{st}m-mid-out","","")],[],[("root","/w/job")])"#),
        );
        w(
            "t-top.drv",
            format!(
                r#"Derive([("out","{st}t-top-out","","")],[("{st}m-mid.drv",["out"]),("{st}c-clean.drv",["out"])],[])"#
            ),
        );
        let got = tainted_outputs(&format!("{st}t-top.drv"), "/w/job").unwrap();
        assert_eq!(
            got,
            vec![format!("{st}m-mid-out"), format!("{st}t-top-out")]
        );
    }

    #[test]
    fn copy_rewrites_text_and_links_and_refuses_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("bin")).unwrap();
        fs::write(src.join("bin/run"), "cd /w/job && /s/aaa-dep/bin/x").unwrap();
        symlink("/s/aaa-dep/bin/x", src.join("bin/link")).unwrap();
        let rw = Rewriter {
            pairs: pairs(&[("/s/aaa-dep", "/d/aaa-dep"), ("/w/job", "/v/job")]),
        };
        copy_rewrite(&src, &tmp.path().join("dst"), &rw).unwrap();
        assert_eq!(
            fs::read_to_string(tmp.path().join("dst/bin/run")).unwrap(),
            "cd /v/job && /d/aaa-dep/bin/x"
        );
        assert_eq!(
            fs::read_link(tmp.path().join("dst/bin/link")).unwrap(),
            Path::new("/d/aaa-dep/bin/x")
        );

        fs::write(src.join("bin/blob"), b"\xff\x00/w/job").unwrap();
        assert!(copy_rewrite(&src, &tmp.path().join("dst2"), &rw).is_err());
    }
}
