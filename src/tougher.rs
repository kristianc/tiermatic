//! Bigger mistakes than a swapped operator: a filter removed, a step skipped, a condition that always goes one way,
//! or one part of a check left out.

use crate::bugs::{Bug, is_word};

/// Calls that narrow or tidy a value. The code still runs without them.
const FILTERS: [&str; 24] = [
    "eq",
    "neq",
    "gt",
    "gte",
    "lt",
    "lte",
    "is",
    "in",
    "not",
    "filter",
    "where",
    "and_where",
    "exclude",
    "limit",
    "order",
    "order_by",
    "sort",
    "trim",
    "strip",
    "toLowerCase",
    "toUpperCase",
    "lower",
    "upper",
    "distinct",
];
/// Words that look like calls but aren't, and calls whose loss no test should notice.
const NOT_STEPS: [&str; 17] = [
    "if", "for", "while", "switch", "match", "catch", "return", "function", "fn", "def", "super", "elif", "with",
    "print", "println", "console", "logger",
];

pub fn plant(source: &str, extension: &str, hash_comments: bool, most: usize) -> Vec<Bug> {
    let code = Code { text: source, live: live(source, hash_comments) };
    let kinds = [filters(&code), steps(&code, extension, hash_comments), conditions(&code, extension), parts(&code)];
    // Share the places between the kinds, so a file full of conditions still gets its filters tested.
    let mut shares = [0; 4];
    let mut left = most;
    while left > 0 && (0..4).any(|kind| shares[kind] < kinds[kind].len()) {
        for kind in 0..4 {
            if left > 0 && shares[kind] < kinds[kind].len() {
                shares[kind] += 1;
                left -= 1;
            }
        }
    }
    let mut bugs: Vec<Bug> = kinds
        .iter()
        .zip(shares)
        .flat_map(|(all, share)| (0..share).map(move |n| &all[n * all.len() / share]))
        .map(|(start, end, now)| Bug {
            line: source[..*start].matches('\n').count() + 1,
            was: short(&source[*start..*end]),
            now: now.trim().into(),
            source: format!("{}{now}{}", &source[..*start], &source[*end..]),
        })
        .collect();
    bugs.sort_by_key(|bug| bug.line);
    bugs
}

type Change = (usize, usize, String);

struct Code<'a> {
    text: &'a str,
    /// False for every byte in a string, a comment or an import.
    live: Vec<bool>,
}

impl Code<'_> {
    fn at(&self, at: usize) -> u8 {
        if self.live.get(at) == Some(&true) { self.text.as_bytes()[at] } else { 0 }
    }

    /// Live places where `word` starts.
    fn find(&self, word: &str) -> Vec<usize> {
        self.text.match_indices(word).map(|(at, _)| at).filter(|at| self.live[*at]).collect()
    }

    /// The end of the bracket that opens at `open`, just past its closing half.
    fn closes(&self, open: usize) -> Option<usize> {
        let mut depth = 0;
        for at in open..self.text.len() {
            match self.at(at) {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(at + 1);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn joins(&self, at: usize) -> bool {
        matches!((self.at(at), self.at(at + 1)), (b'&', b'&') | (b'|', b'|')) && self.at(at + 2) != b'='
    }
}

fn filters(code: &Code) -> Vec<Change> {
    let mut found = Vec::new();
    for dot in code.find(".") {
        let name: String = code.text[dot + 1..].chars().take_while(|c| is_word(*c)).collect();
        let open = dot + 1 + name.len();
        if FILTERS.contains(&name.as_str())
            && code.at(open) == b'('
            && let Some(end) = code.closes(open)
        {
            let start = if code.text[..dot].ends_with('?') { dot - 1 } else { dot };
            found.push((start, end, String::new()));
        }
    }
    found
}

/// Whole lines that only call something, such as `check(result);`.
fn steps(code: &Code, extension: &str, hash_comments: bool) -> Vec<Change> {
    let mut found = Vec::new();
    let (mut offset, mut before) = (0, String::new());
    for line in code.text.split_inclusive('\n') {
        let start = offset + line.len() - line.trim_start().len();
        offset += line.len();
        let previous = std::mem::replace(&mut before, line.trim().to_string());
        if line.trim().is_empty() {
            before = previous;
            continue;
        }
        let rest = &code.text[start..];
        let call = rest.strip_prefix("await ").unwrap_or(rest);
        let name: String = call.chars().take_while(|c| is_word(*c) || *c == '.').collect();
        let first = name.split('.').next().unwrap_or_default();
        // In the middle of a longer expression, taking the line out would only break the syntax.
        let unfinished = previous.ends_with(['=', '(', '[', ',', '?', '+', '&', '|', '>', '.', '\\']);
        let open = start + rest.len() - call.len() + name.len();
        if !code.live[start] || name.is_empty() || NOT_STEPS.contains(&first) || unfinished || code.at(open) != b'(' {
            continue;
        }
        let Some(end) = code.closes(open) else { continue };
        let after = code.text[end..].lines().next().unwrap_or_default().trim();
        if after.is_empty() || after == ";" {
            let now = match extension {
                "py" => "pass",
                _ if hash_comments => "",
                // `if (x)` on the line above still needs something to follow it.
                _ if after.is_empty() => ";",
                _ => "",
            };
            found.push((start, end, now.to_string()));
        }
    }
    found
}

fn conditions(code: &Code, extension: &str) -> Vec<Change> {
    let (yes, no) = if extension == "py" { ("True", "False") } else { ("true", "false") };
    let mut spans = Vec::new();
    for at in code.find("if") {
        if code.text[..at].chars().next_back().is_some_and(is_word) || code.text[at + 2..].starts_with(is_word) {
            continue;
        }
        let start = at + 2 + code.text[at + 2..].len() - code.text[at + 2..].trim_start().len();
        if code.at(start) == b'('
            && extension != "py"
            && let Some(end) = code.closes(start)
        {
            spans.push((start + 1, end - 1));
        } else if let Some(line) = code.text[start..].lines().next() {
            let stop = if extension == "py" { b':' } else { b'{' };
            let end = (start..start + line.len()).find(|at| code.at(*at) == stop);
            if let Some(end) = end.filter(|end| !["let ", ":=", ";"].iter().any(|s| code.text[start..*end].contains(s)))
            {
                spans.push((start, start + code.text[start..end].trim_end().len()));
            }
        }
    }
    // A comparison in its own brackets, such as `x !== (mode === 'live')`.
    for open in code.find("(") {
        let joined = code.text[..open].chars().next_back().is_some_and(|c| is_word(c) || matches!(c, ')' | ']' | '>'));
        let word = code.text[..open].trim_end().chars().next_back().is_some_and(is_word);
        if !joined
            && !word
            && let Some(end) = code.closes(open)
            && !code.text[end..].trim_start().starts_with("=>")
            && (open..end).any(|at| matches!(code.at(at), b'=' | b'!') && code.at(at + 1) == b'=')
            && !code.text[open..end].contains("=>")
        {
            spans.push((open + 1, end - 1));
        }
    }
    spans.sort_unstable();
    let choices = |(start, end)| [no, yes].map(|now| (start, end, now.to_string()));
    spans.into_iter().flat_map(choices).filter(|(start, end, now)| code.text[*start..*end] != **now).collect()
}

/// One side of an `&&` or `||`.
fn parts(code: &Code) -> Vec<Change> {
    let ends = |at: usize| matches!(code.at(at), b')' | b']' | b'}' | b';' | b',' | b':') || code.joins(at);
    let mut found = Vec::new();
    for at in (0..code.text.len()).filter(|at| code.joins(*at)) {
        // The part after it.
        let start = at + 2 + code.text[at + 2..].len() - code.text[at + 2..].trim_start().len();
        let mut end = start;
        while end < code.text.len() {
            let question = code.at(end) == b'?' && code.at(end + 1) != b'.';
            if ends(end) || question || code.at(end) == b'\n' {
                break;
            }
            end =
                if matches!(code.at(end), b'(' | b'[' | b'{') { code.closes(end).unwrap_or(end + 1) } else { end + 1 };
        }
        // An arrow function would be cut in half.
        if end > start && !code.text[start..end].contains("=>") {
            let from = code.text[..at].trim_end().len();
            found.push((from, from + code.text[from..end].trim_end().len(), String::new()));
        }
        // The part before it, when it's the first in its brackets.
        let (mut depth, mut open) = (0, at);
        while open > 0 {
            open -= 1;
            match code.at(open) {
                b')' | b']' | b'}' => depth += 1,
                b'(' if depth == 0 => {
                    found.push((open + 1, start, String::new()));
                    break;
                }
                b'(' | b'[' | b'{' if depth > 0 => depth -= 1,
                b'[' | b'{' | b';' | b',' | b'?' | b':' | b'\n' if depth == 0 => break,
                b'>' if depth == 0 && code.at(open.saturating_sub(1)) == b'=' => break,
                _ if depth == 0 && open > 0 && code.joins(open - 1) => break,
                _ => {}
            }
        }
    }
    found
}

fn live(source: &str, hash_comments: bool) -> Vec<bool> {
    let mut live = vec![true; source.len()];
    let mut offset = 0;
    let (mut quote, mut in_block, mut in_import) = (None, false, false);
    for line in source.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if quote.is_none() && !in_block && (trimmed.starts_with("import ") || trimmed.starts_with("#[")) {
            in_import = true;
        }
        let mut chars = line.char_indices().peekable();
        while let Some((at, c)) = chars.next() {
            let rest = &line[at..];
            let mut hide = in_import;
            if in_block {
                hide = true;
                if rest.starts_with("*/") {
                    in_block = false;
                    chars.next();
                    live[offset + at + 1] = false;
                }
            } else if let Some(open) = quote {
                hide = true;
                if c == '\\' {
                    if let Some((next, skipped)) = chars.next() {
                        live[offset + next..offset + next + skipped.len_utf8()].fill(false);
                    }
                } else if c == open {
                    quote = None;
                }
            } else if matches!(c, '"' | '\'' | '`') {
                quote = Some(c);
                hide = true;
            } else if !hash_comments && rest.starts_with("/*") {
                in_block = true;
                hide = true;
            } else if (hash_comments && c == '#') || (!hash_comments && rest.starts_with("//")) {
                live[offset + at..offset + line.trim_end_matches('\n').len()].fill(false);
                break;
            }
            if hide {
                live[offset + at..offset + at + c.len_utf8()].fill(false);
            }
        }
        // Only backticks can carry on to the next line.
        quote = quote.filter(|open| *open == '`');
        if !line.trim_end().ends_with(['{', ',', '(']) {
            in_import = false;
        }
        offset += line.len();
    }
    live
}

/// One line, short enough to read in a list.
fn short(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= 90 { line } else { format!("{}…", line.chars().take(90).collect::<String>()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every changed version of `source`.
    fn versions(source: &str, extension: &str) -> Vec<String> {
        plant(source, extension, extension == "py", 100).into_iter().map(|bug| bug.source).collect()
    }

    #[test]
    fn removes_filters_whatever_is_inside_them() {
        let found = versions("db.from('t').eq('a)', f(1)).in('b', [2]).run();", "ts");
        assert_eq!(versions("x = a?.trim();", "ts"), ["x = a;"]);
        assert_eq!(found, ["db.from('t').in('b', [2]).run();", "db.from('t').eq('a)', f(1)).run();"]);
    }

    #[test]
    fn skips_steps_but_not_parts_of_an_expression() {
        assert_eq!(versions("a = 1;\n  check(x,\n    y);\n", "ts"), ["a = 1;\n  ;\n"]);
        assert_eq!(versions("if (go)\n  run()\n", "ts").last().unwrap(), "if (go)\n  ;\n");
        assert_eq!(versions("def f():\n    save(x)\n", "py"), ["def f():\n    pass\n"]);
        for source in ["const a =\n  load(x);", "load(x).then(y);", "function go() {\n}", "console.log(x);", "// go();"]
        {
            assert_eq!(versions(source, "ts"), [""; 0], "{source}");
        }
    }

    #[test]
    fn forces_conditions_both_ways() {
        assert_eq!(versions("if (a(1)) b = 2;", "ts"), ["if (false) b = 2;", "if (true) b = 2;"]);
        assert_eq!(versions("if a.b:\n  c = 1", "py"), ["if False:\n  c = 1", "if True:\n  c = 1"]);
        assert_eq!(versions("if a.b {}", "rs"), ["if false {}", "if true {}"]);
        assert_eq!(versions("x = live !== (mode === 'live');", "ts")[0], "x = live !== (false);");
        assert_eq!(versions("if let Some(x) = y {}", "rs"), [""; 0]);
    }

    #[test]
    fn leaves_out_one_part_of_a_check() {
        let found = versions("x = (a.b(1) || c?.d || e);", "ts");
        for expected in ["x = (c?.d || e);", "x = (a.b(1) || e);", "x = (a.b(1) || c?.d);"] {
            assert!(found.iter().any(|source| source == expected), "{expected} not in {found:?}");
        }
        assert_eq!(found.len(), 3);
    }

    #[test]
    fn leaves_strings_and_comments_alone() {
        for source in
            ["x = 'a || b'", "/* if (a) */", "// .eq(1)", "x = `if (a)\n.eq(1)`", "import {\n  a,\n} from 'b.is(1)'"]
        {
            assert_eq!(versions(source, "ts"), [""; 0], "{source}");
        }
    }

    #[test]
    fn shares_the_places_between_kinds() {
        let source = format!("{}x.eq(1);\n", "if (a) b = 1;\n".repeat(50));
        let bugs = plant(&source, "ts", false, 20);
        assert_eq!(bugs.len(), 20);
        assert!(bugs.iter().any(|bug| bug.was == ".eq(1)" && bug.now.is_empty()));
    }
}
