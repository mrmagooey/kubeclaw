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
