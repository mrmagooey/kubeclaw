//! Test support for the source-scan guards (compiled only for tests): the shared test-module cut rule and a walker over the
//! production `.rs` files of a source tree. Used by the route scanners in `admin/access.rs` and by `sql_boundary_tests`.

use std::path::Path;

/// `src` up to the test module: the first `#[cfg(test)]` that is followed (after whitespace and further attributes) by `mod`.
/// An item-level `#[cfg(test)]` (a method, a field) does not end the scanned code.
pub(crate) fn non_test_code(src: &str) -> &str {
    const MARK: &str = "#[cfg(test)]";
    let mut from = 0;
    while let Some(i) = src[from..].find(MARK) {
        let at = from + i;
        let mut rest = src[at + MARK.len()..].trim_start();
        while rest.starts_with("#[") {
            match rest.find(']') {
                Some(e) => rest = rest[e + 1..].trim_start(),
                None => break,
            }
        }
        if rest.starts_with("mod ") || rest.starts_with("pub mod ") {
            return &src[..at];
        }
        from = at + MARK.len();
    }
    src
}

/// The names of the out-of-line test modules `src` declares (`#[cfg(test)] mod tests;`): their files are test code too.
fn out_of_line_test_modules(src: &str) -> Vec<String> {
    const MARK: &str = "#[cfg(test)]";
    let mut names = Vec::new();
    for (at, _) in src.match_indices(MARK) {
        let mut rest = src[at + MARK.len()..].trim_start();
        while rest.starts_with("#[") {
            match rest.find(']') {
                Some(e) => rest = rest[e + 1..].trim_start(),
                None => break,
            }
        }
        let rest = rest.strip_prefix("pub(crate) ").unwrap_or(rest);
        let rest = rest.strip_prefix("pub ").unwrap_or(rest);
        let Some(rest) = rest.strip_prefix("mod ") else {
            continue;
        };
        let name: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if rest[name.len()..].trim_start().starts_with(';') {
            names.push(name);
        }
    }
    names
}

/// Every production `.rs` file under `root` (recursively), as (path relative to `root`, source), sorted. A file that its
/// parent declares as an out-of-line test module (`#[cfg(test)] mod tests;` -> `tests.rs` or `tests/mod.rs`) is skipped.
pub(crate) fn production_sources(root: &Path) -> Vec<(String, String)> {
    fn walk(dir: &Path, rel: &str, out: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let rel_name = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if path.is_dir() {
                walk(&path, &rel_name, out);
            } else if name.ends_with(".rs") {
                out.push((rel_name, std::fs::read_to_string(&path).unwrap()));
            }
        }
    }
    let mut all = Vec::new();
    walk(root, "", &mut all);
    let mut test_files = std::collections::BTreeSet::new();
    for (rel, src) in &all {
        let dir = match rel.rsplit_once('/') {
            Some((d, f)) if f == "mod.rs" || f == "lib.rs" || f == "main.rs" => d.to_string(),
            Some((d, f)) => format!("{d}/{}", f.trim_end_matches(".rs")),
            None if rel == "lib.rs" || rel == "main.rs" || rel == "mod.rs" => String::new(),
            None => rel.trim_end_matches(".rs").to_string(),
        };
        for m in out_of_line_test_modules(src) {
            let base = if dir.is_empty() {
                m
            } else {
                format!("{dir}/{m}")
            };
            test_files.insert(format!("{base}.rs"));
            test_files.insert(format!("{base}/mod.rs"));
        }
    }
    let mut out: Vec<_> = all
        .into_iter()
        .filter(|(rel, _)| !test_files.contains(rel))
        .collect();
    out.sort();
    out
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Tok {
    Ident(String),
    Punct(String),
    Str(String),
}

/// Lexes Rust source into tokens with their 1-based line: comments dropped, string contents kept (escapes undone
/// loosely, a `\` line continuation removed).
pub(crate) fn lex(src: &str) -> Vec<(Tok, usize)> {
    let c: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let mut line = 1;
    let is_ident = |ch: char| ch.is_alphanumeric() || ch == '_';
    while i < c.len() {
        let ch = c[i];
        if ch == '\n' {
            line += 1;
            i += 1;
        } else if ch.is_whitespace() {
            i += 1;
        } else if ch == '/' && c.get(i + 1) == Some(&'/') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && c.get(i + 1) == Some(&'*') {
            let mut depth = 0;
            while i < c.len() {
                if c[i] == '/' && c.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if c[i] == '*' && c.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    if c[i] == '\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
        } else if let Some((prefix, hashes)) = raw_string_start(&c, i) {
            let start_line = line;
            i += prefix + hashes + 1;
            let mut s = String::new();
            while i < c.len() {
                if c[i] == '"' && (0..hashes).all(|k| c.get(i + 1 + k) == Some(&'#')) {
                    i += 1 + hashes;
                    break;
                }
                if c[i] == '\n' {
                    line += 1;
                }
                s.push(c[i]);
                i += 1;
            }
            out.push((Tok::Str(s), start_line));
        } else if ch == '"' || (ch == 'b' && c.get(i + 1) == Some(&'"')) {
            let start_line = line;
            i += if ch == 'b' { 2 } else { 1 };
            let mut s = String::new();
            while i < c.len() && c[i] != '"' {
                if c[i] == '\\' {
                    match c.get(i + 1) {
                        Some('\n') => {
                            // Line continuation: the newline and the next line's leading whitespace vanish.
                            line += 1;
                            i += 2;
                            while i < c.len() && c[i].is_whitespace() {
                                if c[i] == '\n' {
                                    line += 1;
                                }
                                i += 1;
                            }
                            continue;
                        }
                        Some('n') | Some('t') | Some('r') => s.push(' '),
                        Some(&e) => s.push(e),
                        None => {}
                    }
                    i += 2;
                    continue;
                }
                if c[i] == '\n' {
                    line += 1;
                }
                s.push(c[i]);
                i += 1;
            }
            i += 1;
            out.push((Tok::Str(s), start_line));
        } else if ch == '\'' {
            // A char literal ('a', '\n', '"') or a lifetime ('a).
            if c.get(i + 1) == Some(&'\\') {
                i += 3;
                while i < c.len() && c[i] != '\'' {
                    i += 1;
                }
                i += 1;
            } else if c.get(i + 2) == Some(&'\'') {
                i += 3;
            } else {
                i += 1;
                while i < c.len() && is_ident(c[i]) {
                    i += 1;
                }
            }
            out.push((Tok::Punct("'".into()), line));
        } else if is_ident(ch) {
            let s = i;
            if ch == 'r' && c.get(i + 1) == Some(&'#') {
                i += 2; // raw identifier r#name
            }
            while i < c.len() && is_ident(c[i]) {
                i += 1;
            }
            let word: String = c[s..i].iter().collect();
            out.push((Tok::Ident(word.trim_start_matches("r#").to_string()), line));
        } else if ch == ':' && c.get(i + 1) == Some(&':') {
            out.push((Tok::Punct("::".into()), line));
            i += 2;
        } else {
            out.push((Tok::Punct(ch.to_string()), line));
            i += 1;
        }
    }
    out
}

/// At `i`, a raw string `r"`, `r#"`, `br"`, `br#"`..: (prefix length, number of `#`).
pub(crate) fn raw_string_start(c: &[char], i: usize) -> Option<(usize, usize)> {
    if i > 0 && (c[i - 1].is_alphanumeric() || c[i - 1] == '_') {
        return None;
    }
    let prefix = match (c.get(i), c.get(i + 1)) {
        (Some('r'), _) => 1,
        (Some('b'), Some('r')) => 2,
        _ => return None,
    };
    let mut j = i + prefix;
    while c.get(j) == Some(&'#') {
        j += 1;
    }
    (c.get(j) == Some(&'"')).then_some((prefix, j - i - prefix))
}

/// One measured function: `key` is `<path>::<qualified name>` (see `fn_lengths`), `start`/`end` the 1-based lines of the `fn`
/// keyword and of the closing brace, `len` their inclusive span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FnLen {
    pub(crate) key: String,
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) len: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Impl,
    Trait,
    Fn,
    Mod,
    Extern,
    Other,
}

struct Block {
    kind: Kind,
    /// The qualified name children of this block hang under (`Type`, `Type::method`, ...); blocks that name nothing inherit it.
    qual: String,
    start: usize,
}

fn join_qual(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}::{name}")
    }
}

fn is_punct(t: Option<&(Tok, usize)>, s: &str) -> bool {
    matches!(t, Some((Tok::Punct(p), _)) if p == s)
}

fn ident_of(t: Option<&(Tok, usize)>) -> Option<&str> {
    match t {
        Some((Tok::Ident(w), _)) => Some(w),
        _ => None,
    }
}

/// `toks[i]` opens a delimiter group (`(`, `[`, `{`): the index after its matching close.
fn skip_group(toks: &[(Tok, usize)], i: usize) -> usize {
    let mut depth = 0i32;
    let mut j = i;
    while j < toks.len() {
        if let Tok::Punct(p) = &toks[j].0 {
            match p.as_str() {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => {
                    depth -= 1;
                    if depth <= 0 {
                        return j + 1;
                    }
                }
                _ => {}
            }
        }
        j += 1;
    }
    toks.len()
}

/// From `from`, the first `{` (true) or `;` (false) at paren and angle depth 0: the end of an item header. Braces nested in
/// parens or generics (`[u8; { N }]`, `Foo<{ N }>`) are skipped. `->` and `=>` do not close an angle bracket.
fn header_end(toks: &[(Tok, usize)], from: usize) -> Option<(usize, bool)> {
    let (mut paren, mut angle) = (0i32, 0i32);
    let mut i = from;
    while i < toks.len() {
        if let Tok::Punct(p) = &toks[i].0 {
            match p.as_str() {
                "(" | "[" => paren += 1,
                ")" | "]" => paren -= 1,
                "<" => angle += 1,
                ">" => {
                    let arrow = i > from
                        && (is_punct(toks.get(i - 1), "-") || is_punct(toks.get(i - 1), "="));
                    if !arrow && angle > 0 {
                        angle -= 1;
                    }
                }
                "{" if paren > 0 || angle > 0 => {
                    i = skip_group(toks, i);
                    continue;
                }
                "{" => return Some((i, true)),
                ";" if paren == 0 => return Some((i, false)),
                _ => {}
            }
        }
        i += 1;
    }
    None
}

/// The index after the `<..>` group that starts at `i` (which must be a `<`).
fn skip_angle(toks: &[(Tok, usize)], i: usize) -> usize {
    let mut depth = 0i32;
    let mut j = i;
    while j < toks.len() {
        if let Tok::Punct(p) = &toks[j].0 {
            match p.as_str() {
                "<" => depth += 1,
                ">" if !(is_punct(toks.get(j - 1), "-") || is_punct(toks.get(j - 1), "=")) => {
                    depth -= 1;
                    if depth == 0 {
                        return j + 1;
                    }
                }
                _ => {}
            }
        }
        j += 1;
    }
    toks.len()
}

/// The key name of a self type: the last path segment without generics (`crate::a::Foo<T>` gives `Foo`); `&Foo`/`&'a mut Foo`
/// give `Foo`, `[T]`/`[T; N]` give `slice`, a tuple gives `tuple`, `Box<dyn X>` gives `Box`; anything else gives `type`.
fn self_type_name(t: &[(Tok, usize)]) -> String {
    let mut i = 0;
    loop {
        match t.get(i).map(|x| &x.0) {
            Some(Tok::Punct(p)) if p == "&" || p == "*" || p == "'" || p == "!" => i += 1,
            Some(Tok::Ident(w))
                if matches!(w.as_str(), "mut" | "const" | "dyn" | "impl" | "unsafe") =>
            {
                i += 1
            }
            _ => break,
        }
    }
    match t.get(i).map(|x| &x.0) {
        Some(Tok::Punct(p)) if p == "[" => "slice".into(),
        Some(Tok::Punct(p)) if p == "(" => "tuple".into(),
        Some(Tok::Punct(p)) if p == "::" => self_type_name(&t[i + 1..]),
        Some(Tok::Ident(first)) => {
            let mut name = first.clone();
            let mut j = i + 1;
            while is_punct(t.get(j), "::") {
                match ident_of(t.get(j + 1)) {
                    Some(n) => {
                        name = n.to_string();
                        j += 2;
                    }
                    None => break,
                }
            }
            name
        }
        _ => "type".into(),
    }
}

/// The key name of the self type of the `impl` header in `toks[i + 1..brace]` (`i` is the `impl` keyword).
fn impl_self_type(toks: &[(Tok, usize)], i: usize, brace: usize) -> String {
    let mut j = i + 1;
    if is_punct(toks.get(j), "<") {
        j = skip_angle(toks, j);
    }
    let mut end = brace;
    let mut for_at = None;
    let (mut angle, mut paren) = (0i32, 0i32);
    for k in j..brace {
        match &toks[k].0 {
            Tok::Punct(p) => match p.as_str() {
                "<" => angle += 1,
                ">" if !(is_punct(toks.get(k - 1), "-") || is_punct(toks.get(k - 1), "=")) => {
                    angle -= 1
                }
                "(" | "[" => paren += 1,
                ")" | "]" => paren -= 1,
                _ => {}
            },
            Tok::Ident(w) if angle == 0 && paren == 0 => {
                if w == "where" {
                    end = k;
                    break;
                }
                if w == "for" && for_at.is_none() {
                    for_at = Some(k);
                }
            }
            _ => {}
        }
    }
    let from = for_at.map_or(j, |f| f + 1);
    self_type_name(&toks[from..end])
}

/// Measures the functions of `src` (production text: the caller applies `non_test_code`). `path` is the repo-relative file path
/// used as the key prefix. Keys: `path::Type::fn` for impl and trait methods (`path::Trait::fn` for default methods), `path::fn`
/// for free functions, `path::outer::inner` for nested ones; a key that repeats gets `#2`, `#3` in source order. The span runs
/// from the line of the `fn` keyword to the line of the closing brace (attributes and doc comments above are not counted).
/// Bodiless signatures, `extern` blocks, fn-pointer types and `macro_rules!` bodies yield nothing.
pub(crate) fn fn_lengths(path: &str, src: &str) -> Vec<FnLen> {
    let toks = lex(src);
    let mut stack: Vec<Block> = Vec::new();
    let mut found: Vec<FnLen> = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let line = toks[i].1;
        let parent = stack.last().map(|b| b.qual.clone()).unwrap_or_default();
        match &toks[i].0 {
            Tok::Ident(w) => match w.as_str() {
                "fn" => {
                    let named = ident_of(toks.get(i + 1)).filter(|_| {
                        is_punct(toks.get(i + 2), "(") || is_punct(toks.get(i + 2), "<")
                    });
                    if let Some(name) = named {
                        match header_end(&toks, i + 2) {
                            Some((b, true)) => {
                                stack.push(Block {
                                    kind: Kind::Fn,
                                    qual: join_qual(&parent, name),
                                    start: line,
                                });
                                i = b + 1;
                            }
                            Some((s, false)) => i = s + 1,
                            None => i += 1,
                        }
                        continue;
                    }
                }
                "impl" => {
                    if let Some((b, true)) = header_end(&toks, i + 1) {
                        let ty = impl_self_type(&toks, i, b);
                        stack.push(Block {
                            kind: Kind::Impl,
                            qual: join_qual(&parent, &ty),
                            start: line,
                        });
                        i = b + 1;
                        continue;
                    }
                }
                "trait" => {
                    if let (Some(name), Some((b, true))) =
                        (ident_of(toks.get(i + 1)), header_end(&toks, i + 1))
                    {
                        stack.push(Block {
                            kind: Kind::Trait,
                            qual: join_qual(&parent, name),
                            start: line,
                        });
                        i = b + 1;
                        continue;
                    }
                }
                "mod" => {
                    if ident_of(toks.get(i + 1)).is_some() && is_punct(toks.get(i + 2), "{") {
                        stack.push(Block {
                            kind: Kind::Mod,
                            qual: parent,
                            start: line,
                        });
                        i += 3;
                        continue;
                    }
                }
                "macro_rules" => {
                    if is_punct(toks.get(i + 1), "!") && ident_of(toks.get(i + 2)).is_some() {
                        i = skip_group(&toks, i + 3);
                        continue;
                    }
                }
                "extern" => {
                    let at = if matches!(toks.get(i + 1), Some((Tok::Str(_), _))) {
                        i + 2
                    } else {
                        i + 1
                    };
                    if is_punct(toks.get(at), "{") {
                        stack.push(Block {
                            kind: Kind::Extern,
                            qual: parent,
                            start: line,
                        });
                        i = at + 1;
                        continue;
                    }
                }
                _ => {}
            },
            Tok::Punct(p) if p == "{" => stack.push(Block {
                kind: Kind::Other,
                qual: parent,
                start: line,
            }),
            Tok::Punct(p) if p == "}" => {
                if let Some(b) = stack.pop() {
                    if b.kind == Kind::Fn {
                        found.push(FnLen {
                            key: format!("{path}::{}", b.qual),
                            start: b.start,
                            end: line,
                            len: line - b.start + 1,
                        });
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    found.sort_by_key(|f| (f.start, f.end));
    let mut seen: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for f in &mut found {
        let n = seen.entry(f.key.clone()).or_insert(0);
        *n += 1;
        if *n > 1 {
            f.key = format!("{}#{}", f.key, n);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_test_code_cuts_only_at_the_test_module() {
        assert_eq!(
            non_test_code("a #[cfg(test)] fn x() {} b"),
            "a #[cfg(test)] fn x() {} b"
        );
        assert_eq!(
            non_test_code("a #[cfg(test)]\n#[allow(dead_code)]\nmod t {}"),
            "a "
        );
        assert_eq!(
            non_test_code("a #[cfg(test)] fn x() {} #[cfg(test)] mod t {}"),
            "a #[cfg(test)] fn x() {} "
        );
    }

    #[test]
    fn out_of_line_test_modules_are_found() {
        assert_eq!(
            out_of_line_test_modules("fn a() {}\n#[cfg(test)]\nmod tests;\n"),
            vec!["tests"]
        );
        assert!(out_of_line_test_modules("fn a() {}\n#[cfg(test)]\nmod tests {}\n").is_empty());
        assert!(out_of_line_test_modules("fn a() {}\n").is_empty());
        assert_eq!(
            out_of_line_test_modules(
                "#[cfg(test)]\npub(crate) mod a;\n#[cfg(test)]\nmod b;\n#[cfg(test)]\nmod c {}"
            ),
            vec!["a", "b"]
        );
    }
}
