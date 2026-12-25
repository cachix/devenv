//! Keep the shell's derivations in `.devenv`, for a store that loses them.
//!
//! A relocatable cache hit (see [`crate::relocate`]) needs the shell's `.drv`
//! and its outputs in the store. Some CI runners give each job a fresh store
//! but keep `.devenv` between jobs. In such a store the `.drv` is gone, so the
//! hit is thrown away and the shell is evaluated again.
//!
//! On a miss we copy the shell's derivation closure (its `.drv` files and the
//! sources they use) into a binary cache folder, `.devenv/drv-cache`. On a hit
//! whose `.drv` is missing, we copy back only the paths the store lacks, then
//! build the shell from them. Any user may add these paths to the store:
//! each one's name is the hash of its content.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use nix_bindings_store::store::Store;

use crate::relocate::store_paths_in;

const DIR: &str = "drv-cache";

fn cache_dir(dotfile: &Path) -> PathBuf {
    dotfile.join(DIR)
}

fn open_cache(dir: &Path) -> Result<Store> {
    fs::create_dir_all(dir)?;
    let url = format!("file://{}", dir.display());
    Store::open(Some(&url), [("compression", "none")])
        .with_context(|| format!("failed to open the derivation cache at {}", dir.display()))
}

/// `<hash>-<name>` of a store path.
fn base(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn hash_part(base: &str) -> &str {
    base.split('-').next().unwrap_or(base)
}

fn narinfo(dir: &Path, base: &str) -> PathBuf {
    dir.join(format!("{}.narinfo", hash_part(base)))
}

/// The `References:` of a `.narinfo`, as `<hash>-<name>`.
fn narinfo_references(text: &str) -> Vec<String> {
    text.lines()
        .find_map(|l| l.strip_prefix("References:"))
        .map(|r| r.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// Order `roots` and their dependencies so each path comes after the paths
/// it depends on. `deps` gives a path's dependencies, or `None` to leave the
/// path and its dependencies out.
fn post_order(
    roots: &[String],
    mut deps: impl FnMut(&str) -> Result<Option<Vec<String>>>,
) -> Result<Vec<String>> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut order = Vec::new();
    let mut stack: Vec<(String, Option<Vec<String>>)> = Vec::new();
    for root in roots {
        if !seen.insert(root.clone()) {
            continue;
        }
        let Some(d) = deps(root)? else { continue };
        stack.push((root.clone(), Some(d)));
        while let Some((p, pending)) = stack.last_mut() {
            match pending.as_mut().and_then(Vec::pop) {
                Some(child) => {
                    if seen.insert(child.clone())
                        && let Some(d) = deps(&child)?
                    {
                        stack.push((child, Some(d)));
                    }
                }
                None => {
                    order.push(p.clone());
                    stack.pop();
                }
            }
        }
    }
    Ok(order)
}

/// Copy the derivation closure of `drv_path` into `.devenv/drv-cache`,
/// skipping the paths already there. Returns how many paths were copied.
pub fn save(store: &mut Store, drv_path: &str, dotfile: &Path) -> Result<usize> {
    let dir = cache_dir(dotfile);
    if narinfo(&dir, base(drv_path)).exists() {
        return Ok(0);
    }
    let cache = open_cache(&dir)?;
    let storedir = format!("{}/", store.get_storedir()?);
    let top = store.parse_store_path(drv_path)?;

    let mut paths: HashMap<String, String> = HashMap::new();
    for p in store.get_fs_closure(&top, false, false, false)? {
        let real = store.real_path(&p)?;
        paths.insert(base(&real).to_owned(), real);
    }

    // A binary cache takes a path only after the paths it refers to.
    let order = post_order(&[base(drv_path).to_owned()], |b| {
        if narinfo(&dir, b).exists() {
            return Ok(None);
        }
        let real = paths
            .get(b)
            .with_context(|| format!("{b} is not in the closure of {drv_path}"))?;
        let deps: Vec<String> = if b.ends_with(".drv") {
            // A derivation refers to exactly the store paths of its inputs,
            // which are all in the closure. Its own outputs are not.
            let text = fs::read_to_string(real)?;
            store_paths_in(&text, &storedir)
                .into_iter()
                .map(|p| base(p).to_owned())
                .filter(|d| d != b && paths.contains_key(d))
                .collect()
        } else {
            let p = store.parse_store_path(&format!("{storedir}{b}"))?;
            store
                .get_fs_closure(&p, false, false, false)?
                .iter()
                .map(|d| store.real_path(d).map(|r| base(&r).to_owned()))
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .filter(|d| d != b)
                .collect()
        };
        Ok(Some(deps))
    })?;

    for b in &order {
        let p = store.parse_store_path(&format!("{storedir}{b}"))?;
        store
            .copy_path(&cache, &p, false, false)
            .with_context(|| format!("failed to copy {b} to the derivation cache"))?;
    }
    Ok(order.len())
}

/// Copy back from `.devenv/drv-cache` the paths of the derivation closure of
/// `drv_path` that the store lacks. Returns how many paths were copied.
pub fn restore(store: &mut Store, drv_path: &str, dotfile: &Path) -> Result<usize> {
    let dir = cache_dir(dotfile);
    if !narinfo(&dir, base(drv_path)).exists() {
        bail!("{drv_path} is not in the derivation cache");
    }
    let storedir = format!("{}/", store.get_storedir()?);
    let mut have = |b: &str| -> Result<bool> {
        let p = store.parse_store_path(&format!("{storedir}{b}"))?;
        Ok(Path::new(&store.real_path(&p)?).exists())
    };

    // A path in the store has all its references there too, so stop there.
    let order = post_order(&[base(drv_path).to_owned()], |b| {
        if have(b)? {
            return Ok(None);
        }
        let info = fs::read_to_string(narinfo(&dir, b))
            .with_context(|| format!("{b} is not in the derivation cache"))?;
        Ok(Some(
            narinfo_references(&info)
                .into_iter()
                .filter(|d| d != b)
                .collect(),
        ))
    })?;

    let mut cache = open_cache(&dir)?;
    for b in &order {
        let p = cache.parse_store_path(&format!("{storedir}{b}"))?;
        cache
            .copy_path(store, &p, false, false)
            .with_context(|| format!("failed to copy {b} from the derivation cache"))?;
    }
    Ok(order.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn reads_narinfo_references() {
        let info = "StorePath: /nix/store/aaa-x.drv\nURL: nar/1.nar\nReferences: bbb-y.drv ccc-z\nCA: text:sha256:1\n";
        assert_eq!(narinfo_references(info), s(&["bbb-y.drv", "ccc-z"]));
        assert!(narinfo_references("StorePath: /nix/store/aaa-x\nReferences: \n").is_empty());
    }

    /// `top` needs `mid` and `leaf`; `mid` needs `leaf`; `have` is skipped
    /// with everything below it.
    #[test]
    fn orders_dependencies_first_and_skips_present_paths() {
        let graph: HashMap<&str, Vec<&str>> = HashMap::from([
            ("top", vec!["mid", "leaf", "have"]),
            ("mid", vec!["leaf"]),
            ("leaf", vec![]),
            ("have", vec!["under"]),
            ("under", vec![]),
        ]);
        let order = post_order(&s(&["top"]), |p| Ok((p != "have").then(|| s(&graph[p])))).unwrap();
        assert_eq!(order, s(&["leaf", "mid", "top"]));
    }
}
