//! The repo map behind `RepoMap`: a compact, ranked outline of a workspace's source, to orient
//! the agent before it has read a file (#8).
//!
//! Every backend finds the files the same way ([`collect`], through its own confined listing and
//! reading) and builds the map the same way ([`build`]), so a map is the same wherever it runs.
//! tree-sitter parses each file, and the grammar's own tags query says what it defines and what
//! it refers to; a definition ranks by how many other files refer to its name.

mod langs;
mod outline;
mod render;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use breacher_contracts::{DirEntry, Outcome, glob_matches};

use langs::Lang;
pub(crate) use render::Cache;
use render::build;

/// The most source files one map reads.
const MAX_FILES: usize = 2_000;
/// The biggest source file the map reads.
const MAX_FILE_BYTES: u64 = 256 * 1024;
/// The most text one map reads.
const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
/// The most directories one map lists: past it the map is built from what was found and says so.
const MAX_DIRS: usize = 5_000;
/// Directories of other people's code and build output, which no map is about.
const SKIPPED_DIRS: [&str; 7] = ["node_modules", "target", "vendor", "dist", "build", "__pycache__", "venv"];
/// Where the workspace stands while `.gitignore` patterns are matched: the matching is on paths
/// alone, never on the filesystem.
const ROOT: &str = "/workspace";

/// How a backend lists and reads the workspace, confined to it like every action.
#[async_trait]
pub(crate) trait Tree: Send + Sync {
    /// The entries of a workspace-relative directory (`""` is the root), or `None` if it can't be
    /// listed.
    async fn list(&self, dir: &str) -> Option<Vec<DirEntry>>;
    /// The text of a workspace-relative file, or `None` if it can't be read.
    async fn read(&self, path: &str) -> Option<String>;
}

/// Files held in memory, by workspace-relative path.
#[async_trait]
impl Tree for HashMap<String, String> {
    async fn list(&self, dir: &str) -> Option<Vec<DirEntry>> {
        let prefix = if dir.is_empty() { String::new() } else { format!("{dir}/") };
        let mut entries: HashMap<String, DirEntry> = HashMap::new();
        for (path, text) in self.iter().filter(|(path, _)| path.starts_with(&prefix)) {
            let rest = &path[prefix.len()..];
            let entry = match rest.split_once('/') {
                Some((name, _)) => DirEntry { name: name.to_string(), is_dir: true, size: None },
                None => DirEntry { name: rest.to_string(), is_dir: false, size: Some(text.len() as u64) },
            };
            entries.insert(entry.name.clone(), entry);
        }
        Some(entries.into_values().collect())
    }

    async fn read(&self, path: &str) -> Option<String> {
        self.get(path).cloned()
    }
}

/// The `.gitignore` files above a directory, outermost first.
type Ignores = Arc<Vec<Gitignore>>;

fn skipped_dir(name: &str) -> bool {
    name.starts_with('.') || SKIPPED_DIRS.contains(&name)
}

/// Whether a listed entry can be part of a map at all, from its name, kind and size.
fn wanted(entry: &DirEntry) -> bool {
    if entry.is_dir {
        return !skipped_dir(&entry.name);
    }
    !entry.name.starts_with('.')
        && Lang::of_path(&entry.name).is_some()
        && entry.size.is_none_or(|size| size <= MAX_FILE_BYTES)
}

/// Whether the caller leaves `path` out.
fn excluded(exclude: &[String], path: &str) -> bool {
    #[cfg(test)]
    tests::GLOBBED.with_borrow_mut(|paths| paths.push(path.to_string()));
    exclude.iter().any(|glob| glob_matches(glob, path))
}

/// `parent` and the patterns in `text`, the `.gitignore` of `dir`. A line that is not a pattern
/// is skipped, as git does.
fn with_gitignore(parent: &Ignores, dir: &str, text: &str) -> Ignores {
    let mut builder = GitignoreBuilder::new(Path::new(ROOT).join(dir));
    for line in text.lines() {
        if builder.add_line(None, line).is_err() {
            continue;
        }
    }
    match builder.build() {
        Ok(gitignore) => Arc::new(parent.iter().cloned().chain([gitignore]).collect()),
        Err(_) => Arc::clone(parent),
    }
}

/// Whether the `.gitignore` files say to leave `path` out: the innermost file with a say wins.
fn ignored(ignores: &Ignores, path: &str, is_dir: bool) -> bool {
    let path = Path::new(ROOT).join(path);
    for gitignore in ignores.iter().rev() {
        match gitignore.matched(&path, is_dir) {
            Match::Ignore(_) => return true,
            Match::Whitelist(_) => return false,
            Match::None => {}
        }
    }
    false
}

/// The source files of a workspace with their text, in a fixed order, up to the map's limits (and
/// whether a limit cut the walk short):
/// not the ones the caller excludes, the ones `.gitignore` files ignore, hidden ones, or the ones
/// in build output and other people's code.
pub(crate) async fn collect(tree: &dyn Tree, exclude: &[String]) -> (Vec<(String, String)>, bool) {
    let mut found = Vec::new();
    let mut total = 0;
    let mut dirs = 0;
    let mut partial = false;
    let mut pending = vec![(String::new(), Ignores::default())];
    'walk: while let Some((dir, inherited)) = pending.pop() {
        dirs += 1;
        if dirs > MAX_DIRS {
            partial = true;
            break;
        }
        let Some(mut entries) = tree.list(&dir).await else { continue };
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        let join = |name: &str| if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") };
        let own = entries.iter().any(|entry| entry.name == ".gitignore" && !entry.is_dir);
        let ignores = match own {
            true => match tree.read(&join(".gitignore")).await {
                Some(text) => with_gitignore(&inherited, &dir, &text),
                None => inherited,
            },
            false => inherited,
        };
        for entry in entries {
            // The patterns last: most entries of a big repository aren't source at all.
            if !wanted(&entry) {
                continue;
            }
            let path = join(&entry.name);
            if excluded(exclude, &path) || ignored(&ignores, &path, entry.is_dir) {
                continue;
            }
            if entry.is_dir {
                pending.push((path, Arc::clone(&ignores)));
                continue;
            }
            if found.len() >= MAX_FILES || total >= MAX_TOTAL_BYTES {
                partial = true;
                break 'walk;
            }
            if let Some(text) = tree.read(&path).await {
                total += text.len();
                found.push((path, text));
            }
        }
    }
    (found, partial)
}

/// The answer to `RepoMap` for the workspace behind `tree`.
pub(crate) async fn run(tree: &dyn Tree, budget: u32, exclude: &[String], cache: &Cache) -> Outcome {
    if budget == 0 {
        return Outcome::Failed { message: "a budget of 0 outlines nothing".into() };
    }
    let (files, partial) = collect(tree, exclude).await;
    let cache = cache.clone();
    match tokio::task::spawn_blocking(move || build(&files, budget, partial, &cache)).await {
        Ok(content) => Outcome::Text { content },
        Err(err) => Outcome::Failed { message: format!("the repo map could not be built: {err}") },
    }
}
