//! Turns `tasks` into a list of pieces of work. No model is involved.

use crate::config::Config;
use crate::item;
use anyhow::{Context, Result, ensure};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use std::collections::{BTreeSet, HashSet};

#[derive(Debug, Clone, PartialEq)]
pub struct Piece {
    pub item: String,
    pub prompt: String,
}

/// The tasks, which must include something for `for_each` to match.
pub fn expand(config: &Config, tracked: &[String]) -> Result<Vec<Piece>> {
    let pieces = pieces(config, tracked)?;
    if let Some(pattern) = &config.tasks.for_each {
        ensure!(pieces.len() > config.tasks.list.len(), "Nothing committed to this repository matches `{pattern}`.");
    }
    Ok(pieces)
}

/// The tasks there are now, which may be none.
pub fn pieces(config: &Config, tracked: &[String]) -> Result<Vec<Piece>> {
    let mut pieces = Vec::new();
    if let (Some(pattern), Some(prompt)) = (&config.tasks.for_each, &config.tasks.prompt) {
        let wanted = globs(&[pattern.trim_end_matches('/').to_string()])?;
        let excluded = globs(&config.tasks.exclude)?;
        for path in files_and_folders(tracked) {
            if wanted.is_match(path) && !excluded.is_match(path) {
                pieces.push(Piece { item: path.into(), prompt: item::text(prompt, path) });
            }
        }
    }
    for task in &config.tasks.list {
        pieces.push(Piece { item: task.item.clone(), prompt: item::text(&task.prompt, &task.item) });
    }

    let mut seen = HashSet::new();
    for piece in &pieces {
        ensure!(!piece.item.trim().is_empty(), "A task has an empty `item`.");
        ensure!(!piece.item.chars().any(char::is_control), "{:?} has control characters in its name.", piece.item);
        ensure!(seen.insert(&piece.item), "`{}` is in `tasks` twice.", piece.item);
        allowed(config, &piece.item)?;
    }
    Ok(pieces)
}

/// The paths a task may change, or None when any path is fine.
pub fn allowed(config: &Config, item: &str) -> Result<Option<GlobSet>> {
    config
        .allowed_paths()
        .map(|paths| globs(&paths.iter().map(|path| item::glob(path, item)).collect::<Vec<_>>()))
        .transpose()
}

fn globs(patterns: &[String]) -> Result<GlobSet> {
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = GlobBuilder::new(pattern).literal_separator(true).build();
        set.add(glob.with_context(|| format!("`{pattern}` isn't a valid pattern"))?);
    }
    Ok(set.build()?)
}

fn files_and_folders(tracked: &[String]) -> BTreeSet<&str> {
    let mut all = BTreeSet::new();
    for file in tracked {
        all.insert(file.as_str());
        all.extend(file.match_indices('/').map(|(at, _)| &file[..at]));
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(tasks: &str, only: &str) -> Config {
        serde_yaml_ng::from_str(&format!(
            "workers: {{ a: {{ agent: claude }} }}\ntasks: {tasks}\naccept: [{{ only_changes: '{only}' }}]\nescalate: [a]"
        ))
        .unwrap()
    }

    fn tracked() -> Vec<String> {
        ["services/a/index.ts", "services/b/deep/x.ts", "services/README.md", "app/[id]/page.tsx"]
            .map(String::from)
            .to_vec()
    }

    #[test]
    fn matches_files_and_folders_one_level_deep() {
        let config = config("{ for_each: 'services/*', exclude: ['**/*.md'], prompt: 'Test {item}' }", "**");
        let items: Vec<_> = expand(&config, &tracked()).unwrap().into_iter().map(|p| p.prompt).collect();
        assert_eq!(items, ["Test services/a", "Test services/b"]);
    }

    #[test]
    fn special_characters_in_an_item_are_literal() {
        let config = config("{ list: [{ item: 'app/[id]', prompt: x }] }", "{item}/**");
        let allowed = allowed(&config, "app/[id]").unwrap().unwrap();
        assert!(allowed.is_match("app/[id]/page.tsx"));
        assert!(!allowed.is_match("app/i/page.tsx"));
        assert!(!allowed.is_match("package.json"));
    }

    #[test]
    fn refuses_empty_and_repeated_work() {
        assert!(expand(&config("{ for_each: 'nope/*', prompt: x }", "**"), &tracked()).is_err());
        let twice = "{ list: [{ item: a, prompt: x }, { item: a, prompt: y }] }";
        assert!(expand(&config(twice, "**"), &tracked()).is_err());
    }
}
