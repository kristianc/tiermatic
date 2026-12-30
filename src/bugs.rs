//! Tests the tests: breaks the code in small ways and counts how many breaks they notice.
//! It works on text, so it suits most languages, but it only knows simple changes.

use crate::tougher;

/// More than this adds time without changing the answer much.
const MOST: usize = 20;

#[derive(Debug, Clone, PartialEq)]
pub struct Bug {
    pub line: usize,
    pub was: String,
    pub now: String,
    pub source: String,
}

impl std::fmt::Display for Bug {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let Self { line, was, now, .. } = self;
        if now.is_empty() || now == ";" {
            write!(f, "line {line}: `{was}` removed")
        } else {
            write!(f, "line {line}: `{was}` changed to `{now}`")
        }
    }
}

/// Small slips and bigger mistakes, kept apart so that catching plenty of one can't hide missing the other.
pub fn plant_all(source: &str, extension: &str) -> [(&'static str, Vec<Bug>); 2] {
    [
        ("small", plant(source, extension)),
        ("tougher", tougher::plant(source, extension, hash_comments(extension), MOST)),
    ]
}

fn hash_comments(extension: &str) -> bool {
    matches!(extension, "py" | "rb" | "sh" | "ex" | "exs" | "r" | "R" | "pl")
}

/// Longest first, so `===` isn't read as `==`. Spaces keep generics, arrows and pointers out of it.
const SWAPS: [(&str, &str); 18] = [
    ("===", "!=="),
    ("!==", "==="),
    ("==", "!="),
    ("!=", "=="),
    ("<=", ">"),
    (">=", "<"),
    ("&&", "||"),
    ("||", "&&"),
    (" and ", " or "),
    (" or ", " and "),
    (" < ", " >= "),
    (" > ", " <= "),
    (" + ", " - "),
    (" - ", " + "),
    (" * ", " / "),
    (" / ", " * "),
    ("++", "--"),
    ("--", "++"),
];
const WORDS: [(&str, &str); 4] = [("true", "false"), ("false", "true"), ("True", "False"), ("False", "True")];

/// An even spread of single changes to `source`.
fn plant(source: &str, extension: &str) -> Vec<Bug> {
    let hash_comments = hash_comments(extension);
    let mut all = Vec::new();
    let (mut offset, mut in_block) = (0, false);
    for (number, line) in source.split_inclusive('\n').enumerate() {
        let trimmed = line.trim_start();
        let starts_block = !hash_comments && trimmed.starts_with("/*");
        let skip = in_block || starts_block || trimmed.starts_with("import ") || trimmed.starts_with("#[");
        if in_block || starts_block {
            in_block = !line.contains("*/");
        }
        if !skip {
            for (at, was, now) in changes(line, hash_comments) {
                let at = offset + at;
                all.push(Bug {
                    line: number + 1,
                    source: format!("{}{now}{}", &source[..at], &source[at + was.len()..]),
                    was: was.trim().into(),
                    now: now.trim().into(),
                });
            }
        }
        offset += line.len();
    }
    if all.len() <= MOST {
        return all;
    }
    (0..MOST).map(|n| all[n * all.len() / MOST].clone()).collect()
}

fn changes(line: &str, hash_comments: bool) -> Vec<(usize, String, String)> {
    let mut found = Vec::new();
    let mut quote = None;
    let mut before = ' ';
    let mut at = 0;
    while let Some(c) = line[at..].chars().next() {
        let rest = &line[at..];
        let mut step = c.len_utf8();
        if let Some(open) = quote {
            if c == '\\' {
                step += rest[step..].chars().next().map_or(0, char::len_utf8);
            } else if c == open {
                quote = None;
            }
        } else if matches!(c, '"' | '\'' | '`') {
            quote = Some(c);
        } else if (hash_comments && c == '#') || (!hash_comments && rest.starts_with("//")) {
            break;
        } else if let Some((was, now)) = SWAPS.iter().find(|(was, _)| rest.starts_with(was)) {
            found.push((at, was.to_string(), now.to_string()));
            step = was.trim_end().len();
        } else if !is_word(before) && is_word(c) {
            let word: String = rest.chars().take_while(|c| is_word(*c)).collect();
            if let Some((was, now)) = WORDS.iter().find(|(was, _)| *was == word) {
                found.push((at, was.to_string(), now.to_string()));
            } else if let Ok(number) = word.parse::<u32>() {
                found.push((at, word.clone(), (u64::from(number) + 1).to_string()));
            }
            step = word.len();
        }
        before = line[at..at + step].chars().next_back().unwrap_or(' ');
        at += step;
    }
    found
}

pub fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn swaps(source: &str, extension: &str) -> Vec<(String, String)> {
        plant(source, extension).into_iter().map(|bug| (bug.was, bug.now)).collect()
    }

    fn pair(was: &str, now: &str) -> (String, String) {
        (was.into(), now.into())
    }

    #[test]
    fn changes_operators_numbers_and_booleans() {
        assert_eq!(
            swaps("if (a === 1 && b < c) {}", "js"),
            [pair("===", "!=="), pair("1", "2"), pair("&&", "||"), pair("<", ">=")]
        );
        assert_eq!(swaps("return x and True # 1 < 2", "py"), [pair("and", "or"), pair("True", "False")]);
    }

    #[test]
    fn leaves_strings_comments_and_names_alone() {
        for source in
            ["x = 'a && 1'", "// a < 1", "/* a < 1\n * 2 < 3\n */", "let utf8 = v1x", "a => b", "\"é \\\" 1\""]
        {
            assert_eq!(swaps(source, "js"), [], "{source}");
        }
    }

    #[test]
    fn makes_one_change_at_a_time_and_spreads_them_out() {
        let bugs = plant("é = 1\nb = 2\n", "js");
        assert_eq!(bugs[1].source, "é = 1\nb = 3\n");
        assert_eq!(bugs[1].line, 2);
        let long = plant(&"a = 1\n".repeat(100), "js");
        assert_eq!((long.len(), long[0].line, long[19].line), (20, 1, 96));
    }
}
