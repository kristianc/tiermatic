//! Fills in `{item}` and the parts of its path: `{dir}`, `{stem}` and `{ext}`.

struct Parts<'a> {
    dir: &'a str,
    stem: &'a str,
    ext: &'a str,
}

fn parts(item: &str) -> Parts<'_> {
    let (dir, name) = item.rsplit_once('/').unwrap_or(("", item));
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, ext),
        _ => (name, ""),
    };
    Parts { dir, stem, ext }
}

fn fill(template: &str, item: &str, wrap: impl Fn(&str) -> String) -> String {
    let Parts { dir, stem, ext } = parts(item);
    // A file at the top has no folder, and `./a.js` wouldn't match Git's `a.js`.
    let template = if dir.is_empty() { template.replace("{dir}/", "") } else { template.to_string() };
    let dir = if dir.is_empty() { "." } else { dir };
    let mut filled = String::new();
    let mut rest = template.as_str();
    // One pass, so a file called `{ext}` stays as it is.
    while let Some(at) = rest.find('{') {
        filled += &rest[..at];
        rest = &rest[at..];
        let found = [("{item}", item), ("{dir}", dir), ("{stem}", stem), ("{ext}", ext)]
            .into_iter()
            .find(|(name, _)| rest.starts_with(name));
        match found {
            Some((name, value)) => {
                filled += &wrap(value);
                rest = &rest[name.len()..];
            }
            None => {
                filled.push('{');
                rest = &rest[1..];
            }
        }
    }
    filled + rest
}

pub fn text(template: &str, item: &str) -> String {
    fill(template, item, |value| value.to_string())
}

pub fn glob(template: &str, item: &str) -> String {
    fill(template, item, globset::escape)
}

/// For shell commands. The values travel as variables, never as shell text, so a file name can't run anything.
pub fn shell(template: &str) -> String {
    ["ITEM", "DIR", "STEM", "EXT"].into_iter().fold(template.to_string(), |script, name| {
        script.replace(&format!("{{{}}}", name.to_lowercase()), &format!("\"$TIERMATIC_{name}\""))
    })
}

pub fn env(item: &str) -> [(&'static str, String); 4] {
    let Parts { dir, stem, ext } = parts(item);
    let dir = if dir.is_empty() { "." } else { dir };
    [
        ("TIERMATIC_ITEM", item.into()),
        ("TIERMATIC_DIR", dir.into()),
        ("TIERMATIC_STEM", stem.into()),
        ("TIERMATIC_EXT", ext.into()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_a_test_file_beside_the_item() {
        let test = "{dir}/{stem}.test.{ext}";
        assert_eq!(text(test, "src/a/money.js"), "src/a/money.test.js");
        assert_eq!(text(test, "money.js"), "money.test.js");
        assert_eq!(text("{item} {other}", "a.b.ts"), "a.b.ts {other}");
        assert_eq!(text("{item}", "src/{ext}.js"), "src/{ext}.js");
        assert_eq!(shell("run {item}"), "run \"$TIERMATIC_ITEM\"");
    }
}
