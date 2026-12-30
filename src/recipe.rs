//! Recipes: ready-made tasks and checks. `use:` picks one and `with:` fills in its settings.

use anyhow::{Context, Result, bail, ensure};
use serde_yaml_ng::{Mapping, Value};
use std::path::Path;

pub const BUILT_IN: [(&str, &str); 2] = [
    ("unit-tests", include_str!("../recipes/unit-tests.yml")),
    ("lint-fixes", include_str!("../recipes/lint-fixes.yml")),
];

/// Everything a recipe may set. Who does the work and what it may cost stay with the person running it.
const ALLOWED: [&str; 10] =
    ["description", "params", "goal", "title", "commit", "tasks", "setup", "format", "accept", "final"];

pub struct Param {
    pub name: String,
    pub help: String,
    pub default: Option<Value>,
}

pub struct Recipe {
    pub description: String,
    pub params: Vec<Param>,
    body: Mapping,
}

impl Recipe {
    pub fn load(name: &str, beside: &Path) -> Result<Self> {
        let text = if let Some((_, text)) = BUILT_IN.iter().find(|(known, _)| *known == name) {
            text.to_string()
        } else if name.contains('/') {
            let path = beside.join(name);
            std::fs::read_to_string(&path).with_context(|| format!("Couldn't read the recipe {}", path.display()))?
        } else {
            let known = BUILT_IN.map(|(name, _)| name).join(", ");
            bail!(
                "There's no recipe called `{name}`. Built in: {known}. For your own, use a path such as ./{name}.yml"
            );
        };
        Self::parse(&text).with_context(|| format!("The recipe `{name}` isn't valid"))
    }

    fn parse(text: &str) -> Result<Self> {
        let mut body: Mapping = serde_yaml_ng::from_str(text)?;
        for key in body.keys() {
            let key = key.as_str().unwrap_or("?");
            ensure!(ALLOWED.contains(&key), "a recipe can't set `{key}`");
        }
        let description = body.remove("description").and_then(|d| d.as_str().map(String::from)).unwrap_or_default();
        let mut params = Vec::new();
        if let Some(listed) = body.remove("params") {
            for (name, details) in listed.as_mapping().context("`params` should be a list of names")? {
                params.push(Param {
                    name: name.as_str().context("a param's name should be text")?.into(),
                    help: details.get("help").and_then(Value::as_str).unwrap_or_default().into(),
                    default: details.get("default").cloned(),
                });
            }
        }
        for reserved in ["item", "dir", "stem", "ext", "changed"] {
            ensure!(params.iter().all(|p| p.name != reserved), "`{reserved}` can't be a param");
        }
        Ok(Self { description, params, body })
    }

    fn fill(&self, with: &Mapping) -> Result<Value> {
        for key in with.keys() {
            let key = key.as_str().unwrap_or("?");
            let names: Vec<_> = self.params.iter().map(|p| p.name.as_str()).collect();
            ensure!(
                names.contains(&key),
                "`with` has `{key}`, which this recipe doesn't use. It takes: {}",
                names.join(", ")
            );
        }
        let mut values = Vec::new();
        for param in &self.params {
            let value = with.get(param.name.as_str()).or(param.default.as_ref());
            let value = value.with_context(|| format!("`with` needs `{}`. {}", param.name, param.help))?;
            values.push((param.name.as_str(), value.clone()));
        }
        // One setting can mention another, as in `run: node --test {test}`.
        let resolved: Vec<_> = values.iter().map(|(name, value)| (*name, substitute(value, &values))).collect();
        Ok(substitute(&Value::Mapping(self.body.clone()), &resolved))
    }
}

/// Replaces `{name}` inside text. Text that is only `{name}` becomes the value itself, so lists stay lists.
fn substitute(target: &Value, values: &[(&str, Value)]) -> Value {
    match target {
        Value::String(text) => {
            if let Some((_, value)) = values.iter().find(|(name, _)| text == &format!("{{{name}}}")) {
                return value.clone();
            }
            let mut text = text.clone();
            for (name, value) in values {
                let value = match value {
                    Value::String(value) => value.clone(),
                    Value::Number(value) => value.to_string(),
                    Value::Bool(value) => value.to_string(),
                    _ => continue,
                };
                text = text.replace(&format!("{{{name}}}"), &value);
            }
            Value::String(text)
        }
        Value::Sequence(items) => Value::Sequence(items.iter().map(|item| substitute(item, values)).collect()),
        Value::Mapping(map) => {
            Value::Mapping(map.iter().map(|(key, value)| (key.clone(), substitute(value, values))).collect())
        }
        other => other.clone(),
    }
}

/// Turns a file with `use` and `with` into a complete one. Other files are returned unchanged.
pub fn expand(file: Value, beside: &Path) -> Result<Value> {
    let Value::Mapping(mut file) = file else { return Ok(file) };
    let with = file.remove("with");
    let Some(name) = file.remove("use") else {
        ensure!(with.is_none(), "`with` only works together with `use`.");
        return Ok(Value::Mapping(file));
    };
    let name = name.as_str().context("`use` should be a recipe's name")?.to_string();
    ensure!(!file.contains_key("tasks"), "The recipe `{name}` sets the tasks. Remove `tasks` and use `with`.");
    let with = match with {
        None | Some(Value::Null) => Mapping::new(),
        Some(Value::Mapping(with)) => with,
        Some(_) => bail!("`with` should be a list of settings."),
    };

    let Value::Mapping(recipe) = Recipe::load(&name, beside)?.fill(&with)? else { unreachable!("a mapping stays one") };
    for (key, value) in recipe {
        match (file.get_mut(&key), value) {
            // The file's own setup, checks and final checks are added to the recipe's.
            (Some(Value::Sequence(own)), Value::Sequence(mut all)) => {
                all.append(own);
                *own = all;
            }
            (Some(_), _) => {}
            (None, value) => {
                file.insert(key, value);
            }
        }
    }
    Ok(Value::Mapping(file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    const WHO: &str = "
workers: { a: { agent: claude } }
escalate: [a]
";

    fn load(text: &str) -> Result<Config> {
        let file = serde_yaml_ng::from_str(&format!("{WHO}{text}"))?;
        let config: Config = serde_yaml_ng::from_value(expand(file, Path::new("."))?)?;
        config.validate()?;
        Ok(config)
    }

    #[test]
    fn settings_can_mention_each_other_and_checks_add_up() {
        let config = load(
            "use: unit-tests\nwith: { files: 'src/*.js', run: 'node --test {test}', catch: 80 }\naccept: [{ run: extra }]",
        )
        .unwrap();
        let rule = config.accept[1].catches_bugs.as_ref().unwrap();
        assert_eq!((rule.run.as_str(), rule.at_least), ("node --test {dir}/{stem}.test.{ext}", 80));
        assert_eq!(config.accept[2].run.as_deref(), Some("extra"));
        assert!(config.tasks.exclude.len() > 3, "a list setting stays a list");
    }

    #[test]
    fn explains_missing_and_unknown_settings() {
        let error = |text| format!("{:#}", load(text).unwrap_err());
        assert!(error("use: unit-tests\nwith: { files: x }").contains("needs `run`"));
        assert!(error("use: lint-fixes\nwith: { file: x }").contains("doesn't use"));
        assert!(error("use: nope").contains("Built in: unit-tests"));
        assert!(error("with: { a: b }").contains("only works together"));
    }

    #[test]
    fn a_recipe_cannot_choose_workers_or_spending() {
        assert!(Recipe::parse("budget: { total: 1000 }").is_err());
        assert!(Recipe::parse("workers: {}").is_err());
    }
}
