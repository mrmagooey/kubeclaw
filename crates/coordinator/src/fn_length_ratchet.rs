//! Function-length ratchet (spec `docs/specs/2026-12-02-v2-structure.md` section 2): every production function in
//! `crates/*/src/**/*.rs` is at most `max(200, its baseline)` lines, measured from the `fn` keyword line to the closing brace
//! (comments and blanks inside count; attributes and doc comments above do not). The baseline is
//! `scripts/fn-length-baseline.txt`; it only shrinks. Rules, all checked by `fn_length_ratchet`:
//!
//! 1. allowance: `len <= max(200, baseline)` for every production fn;
//! 2. new: a fn missing from the baseline with `len > 200` fails;
//! 3. stale: a baseline entry whose fn is gone, is now `<= 200`, or is now shorter than recorded fails ("shrink the baseline");
//! 4. exact: after an update the baseline equals the measurement for the entries it keeps;
//! 5. `EXEMPT`: `(key, max_len)` ceilings for fns accepted above the rule; skipped by rules 2-4, never in the baseline.
//!
//! `FN_BASELINE_UPDATE=1 cargo test -p kubeclaw-coordinator --lib fn_length_ratchet` rewrites the file shrink-only and refuses
//! (failing the test) when anything would grow or be added; a missing file is an error there (restore it from git).
//! `FN_BASELINE_UPDATE=bootstrap` creates a missing file from the measurement, and refuses when the file exists.
//! `--nocapture` prints every fn over 100 lines (key, length, baseline, exempt marker).

use crate::source_scan::{fn_lengths, non_test_code, production_sources, FnLen};
use std::collections::BTreeMap;
use std::path::Path;

/// The rule: a function longer than this needs a baseline entry (and may not exceed it).
const LIMIT: usize = 200;
/// Functions at or above this length are printed in the measured table.
const TABLE_MIN: usize = 100;
/// Accepted exceptions: `(key, max_len)`. A ceiling, not a baseline: growth is a deliberate edit of this constant with a reason.
/// `kubeclaw-admin.rs::run` is a flat CLI dispatch `match` (risk 449), not a god-module.
const EXEMPT: &[(&str, usize)] = &[("crates/coordinator/src/bin/kubeclaw-admin.rs::run", 2179)];

const HEADER: &str = "\
# Function-length baseline: production functions longer than 200 lines, as `<key> <len>`, sorted by key.
#
# What it is: the ratchet test `fn_length_ratchet` (crates/coordinator/src/fn_length_ratchet.rs, run by
# `scripts/ci.sh test-coordinator-lib`) fails when any production fn in crates/*/src is longer than max(200, its entry here).
# Length = lines from the `fn` keyword line to the closing brace, comments and blanks included.
# Key = crates/<c>/src/<file>::Type::fn (impl and trait methods), ::fn (free fns), ::outer::inner (nested fns); a repeated key
# gets #2, #3 in source order.
#
# Rules: this file only shrinks. An entry must equal the measured length; a fn that got shorter, fell to 200 or below, or is
# gone must be lowered or removed (\"shrink the baseline\"). Update with
#   FN_BASELINE_UPDATE=1 cargo test -p kubeclaw-coordinator --lib fn_length_ratchet
# which only lowers lengths and removes entries, and refuses if anything would grow or be added; if this file is missing it fails
# (restore it from git; a deliberate re-creation is FN_BASELINE_UPDATE=bootstrap, which refuses to overwrite an existing file).
# Growth, a new entry, a rename or a file move (it shows as one new plus one stale entry) and an earlier duplicate that renumbers
# the later #N ordinals need a hand edit, with a `# reason:` line above the entry.
# EXEMPT keys (see the constant in the test) never appear here.

";

/// The `crates/*/src` production functions under `crates_dir`, keyed by repo-relative path.
fn measure_tree(crates_dir: &Path) -> Vec<FnLen> {
    let mut names: Vec<String> = std::fs::read_dir(crates_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    let mut all = Vec::new();
    for name in names {
        let src = crates_dir.join(&name).join("src");
        if !src.is_dir() {
            continue;
        }
        for (rel, text) in production_sources(&src) {
            let path = format!("crates/{name}/src/{rel}");
            match fn_lengths(&path, &non_test_code(&text)) {
                Ok(found) => all.extend(found),
                Err(e) => panic!("function-length ratchet: {e}"),
            }
        }
    }
    all
}

fn exempt_max(key: &str, exempt: &[(&str, usize)]) -> Option<usize> {
    exempt.iter().find(|(k, _)| *k == key).map(|(_, m)| *m)
}

/// `<key> <len>` lines of a baseline file (comments and blank lines skipped).
fn parse_baseline(text: &str) -> Result<BTreeMap<String, usize>, String> {
    let mut map = BTreeMap::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let (Some(key), Some(len), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(format!(
                "baseline line {}: expected `<key> <len>`, got `{line}`",
                n + 1
            ));
        };
        let len: usize = len
            .parse()
            .map_err(|_| format!("baseline line {}: `{len}` is not a length", n + 1))?;
        if map.insert(key.to_string(), len).is_some() {
            return Err(format!("baseline line {}: duplicate key `{key}`", n + 1));
        }
    }
    Ok(map)
}

/// Rules 1-5 against `baseline`; every message names the key and the fix.
fn check(
    measured: &[FnLen],
    baseline: &BTreeMap<String, usize>,
    exempt: &[(&str, usize)],
) -> Vec<String> {
    let by_key: BTreeMap<&str, usize> = measured.iter().map(|f| (f.key.as_str(), f.len)).collect();
    let mut problems = Vec::new();
    for f in measured {
        if let Some(max) = exempt_max(&f.key, exempt) {
            if f.len > max {
                problems.push(format!(
                    "{} is {} lines, over its EXEMPT ceiling {max}: split it, or raise the ceiling by a deliberate edit of EXEMPT with a reason",
                    f.key, f.len
                ));
            }
            continue;
        }
        match baseline.get(&f.key) {
            Some(&b) if f.len > b.max(LIMIT) => problems.push(format!(
                "{} grew to {} lines (baseline {b}): split it; raising the baseline is a hand edit with a `# reason:` line",
                f.key, f.len
            )),
            None if f.len > LIMIT => problems.push(format!(
                "{} is a new function of {} lines (limit {LIMIT}): split it; a deliberate exception is a hand-edited baseline entry with a `# reason:` line",
                f.key, f.len
            )),
            _ => {}
        }
    }
    for (key, &b) in baseline {
        if exempt_max(key, exempt).is_some() {
            problems.push(format!(
                "{key} is EXEMPT and must not be in the baseline: remove the entry"
            ));
            continue;
        }
        match by_key.get(key.as_str()) {
            None => problems.push(format!(
                "baseline entry {key} {b}: the function is gone (renamed or moved?): shrink the baseline (remove the entry; a rename is a hand edit)"
            )),
            Some(&len) if len <= LIMIT => problems.push(format!(
                "baseline entry {key} {b}: the function is now {len} lines, within the limit: shrink the baseline (remove the entry)"
            )),
            Some(&len) if len < b => problems.push(format!(
                "baseline entry {key} {b}: the function is now {len} lines: shrink the baseline (FN_BASELINE_UPDATE=1)"
            )),
            _ => {}
        }
    }
    for (key, _) in exempt {
        if !by_key.contains_key(key) {
            problems.push(format!(
                "EXEMPT key {key} matches no function: remove or fix the EXEMPT entry"
            ));
        }
    }
    problems
}

/// The entries a fresh baseline holds: every non-exempt fn over `LIMIT`.
fn entries_over_limit(measured: &[FnLen], exempt: &[(&str, usize)]) -> BTreeMap<String, usize> {
    measured
        .iter()
        .filter(|f| f.len > LIMIT && exempt_max(&f.key, exempt).is_none())
        .map(|f| (f.key.clone(), f.len))
        .collect()
}

/// Bootstrap: the full file text for a measurement.
fn bootstrap_text(measured: &[FnLen], exempt: &[(&str, usize)]) -> String {
    let mut out = HEADER.to_string();
    for (key, len) in entries_over_limit(measured, exempt) {
        out.push_str(&format!("{key} {len}\n"));
    }
    out
}

/// Shrink-only update of an existing baseline text: lowers lengths and removes entries (with the `# reason:` lines directly
/// above them), keeps every other line. `Err` lists what would grow or be added.
fn update_text(
    old: &str,
    measured: &[FnLen],
    exempt: &[(&str, usize)],
) -> Result<String, Vec<String>> {
    let old_map = parse_baseline(old).map_err(|e| vec![e])?;
    let new_map = entries_over_limit(measured, exempt);
    let mut growth = Vec::new();
    for (key, &len) in &new_map {
        match old_map.get(key) {
            None => growth.push(format!(
                "{key} ({len} lines) is not in the baseline: update never adds; split it, or add the entry by hand with a `# reason:` line"
            )),
            Some(&b) if len > b => growth.push(format!(
                "{key} grew from {b} to {len} lines: update never raises; split it, or edit the entry by hand with a `# reason:` line"
            )),
            _ => {}
        }
    }
    if !growth.is_empty() {
        return Err(growth);
    }
    let mut out = String::new();
    let mut pending: Vec<&str> = Vec::new();
    for line in old.lines() {
        let t = line.trim();
        if t.starts_with('#') {
            pending.push(line);
            continue;
        }
        let entry = (!t.is_empty()).then(|| t.split_whitespace().next().unwrap());
        match entry {
            None => {
                for p in pending.drain(..) {
                    out.push_str(p);
                    out.push('\n');
                }
                out.push('\n');
            }
            Some(key) => match new_map.get(key) {
                Some(len) => {
                    for p in pending.drain(..) {
                        out.push_str(p);
                        out.push('\n');
                    }
                    out.push_str(&format!("{key} {len}\n"));
                }
                None => pending.clear(),
            },
        }
    }
    for p in pending {
        out.push_str(p);
        out.push('\n');
    }
    Ok(out)
}

/// What `FN_BASELINE_UPDATE` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdateMode {
    /// Unset or any other value: check only.
    Off,
    /// `1`: shrink-only rewrite of an existing file; a missing file is an error.
    Shrink,
    /// `bootstrap`: create the file from the measurement; refuses to overwrite one.
    Bootstrap,
}

fn update_mode(var: Option<&str>) -> UpdateMode {
    match var {
        Some("1") => UpdateMode::Shrink,
        Some("bootstrap") => UpdateMode::Bootstrap,
        _ => UpdateMode::Off,
    }
}

/// Writes `text` to `path` atomically: a temp file beside it, then a rename.
fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp{}", std::process::id()));
    let tmp = std::path::PathBuf::from(tmp);
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// The file side of `FN_BASELINE_UPDATE`: reads and rewrites `path` per `mode`. `Err` carries the message of the failing test.
fn apply_update(
    path: &Path,
    mode: UpdateMode,
    measured: &[FnLen],
    exempt: &[(&str, usize)],
) -> Result<(), String> {
    let old = match std::fs::read_to_string(path) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let text = match (mode, old) {
        (UpdateMode::Off, _) => return Ok(()),
        (UpdateMode::Shrink, None) => {
            return Err(format!(
                "{} does not exist: the baseline is missing; restore it from git, or bootstrap deliberately with FN_BASELINE_UPDATE=bootstrap",
                path.display()
            ))
        }
        (UpdateMode::Bootstrap, Some(_)) => {
            return Err(format!(
                "{} already exists: bootstrap only creates a missing baseline; use FN_BASELINE_UPDATE=1 to shrink it",
                path.display()
            ))
        }
        (UpdateMode::Bootstrap, None) => bootstrap_text(measured, exempt),
        (UpdateMode::Shrink, Some(old)) => update_text(&old, measured, exempt).map_err(|growth| {
            format!(
                "refusing to update {}: the baseline is shrink-only.\n  {}",
                path.display(),
                growth.join("\n  ")
            )
        })?,
    };
    write_atomic(path, &text).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

fn print_table(measured: &[FnLen], baseline: &BTreeMap<String, usize>, exempt: &[(&str, usize)]) {
    let mut rows: Vec<&FnLen> = measured.iter().filter(|f| f.len >= TABLE_MIN).collect();
    rows.sort_by(|a, b| b.len.cmp(&a.len).then_with(|| a.key.cmp(&b.key)));
    println!(
        "fn-length table: {} functions of {TABLE_MIN}+ lines (key, len, baseline, exempt)",
        rows.len()
    );
    for f in rows {
        let base = baseline
            .get(&f.key)
            .map_or("-".to_string(), |b| b.to_string());
        let ex = exempt_max(&f.key, exempt).map_or(String::new(), |m| format!(" EXEMPT<={m}"));
        println!("{:>5} {:>5}  {}{ex}", f.len, base, f.key);
    }
}

#[test]
fn fn_length_ratchet() {
    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let baseline_path = crates_dir.join("../scripts/fn-length-baseline.txt");
    let measured = measure_tree(&crates_dir);
    assert!(
        measured.len() > 1000,
        "the scan found only {} functions: wrong root?",
        measured.len()
    );

    let mode = update_mode(std::env::var("FN_BASELINE_UPDATE").ok().as_deref());
    if let Err(e) = apply_update(&baseline_path, mode, &measured, EXEMPT) {
        panic!("{e}");
    }

    let text = std::fs::read_to_string(&baseline_path).unwrap_or_else(|e| {
        panic!(
            "cannot read {}: {e}; the baseline is missing: restore it from git, or bootstrap deliberately with FN_BASELINE_UPDATE=bootstrap",
            baseline_path.display()
        )
    });
    let baseline = parse_baseline(&text).unwrap();
    print_table(&measured, &baseline, EXEMPT);
    let problems = check(&measured, &baseline, EXEMPT);
    assert!(
        problems.is_empty(),
        "function-length ratchet:\n  {}",
        problems.join("\n  ")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "crates/x/src/a.rs";

    fn lens(src: &str) -> Vec<(String, usize)> {
        fn_lengths(P, src)
            .unwrap()
            .into_iter()
            .map(|f| {
                (
                    f.key.strip_prefix(&format!("{P}::")).unwrap().to_string(),
                    f.len,
                )
            })
            .collect()
    }

    fn l(items: &[(&str, usize)]) -> Vec<(String, usize)> {
        items.iter().map(|(k, n)| (k.to_string(), *n)).collect()
    }

    #[test]
    fn spans_run_from_the_fn_line_to_the_closing_brace() {
        let src =
            "/// doc\n#[inline]\nfn a() {\n    // comment\n\n    if x {\n        y();\n    }\n}\n";
        let got = fn_lengths(P, src).unwrap();
        assert_eq!((got[0].start, got[0].end, got[0].len), (3, 9, 7));
    }

    #[test]
    fn braces_in_literals_comments_and_lifetimes_do_not_count() {
        let src = r##"fn a<'a>(s: &'a str) -> &'a str {
    let c = '{';
    let d = '}';
    let e = "{";
    let f = r#"{{"#;
    let g = b"}";
    // {
    /* { /* nested { */ } */
    s
}
fn b() {
}
"##;
        assert_eq!(lens(src), l(&[("a", 10), ("b", 2)]));
    }

    #[test]
    fn closures_count_toward_their_fn_and_nested_fns_are_separate() {
        let src = "fn outer() {\n    let f = |x| {\n        x + 1\n    };\n    fn inner() {\n        let y = 1;\n    }\n    f(1);\n}\n";
        assert_eq!(lens(src), l(&[("outer", 9), ("outer::inner", 3)]));
    }

    #[test]
    fn a_test_module_is_cut_and_an_item_level_cfg_test_fn_is_kept() {
        let src = "fn prod() {\n}\n#[cfg(test)]\nfn helper() {\n}\n#[cfg(test)]\nmod tests {\n    fn t() {\n    }\n}\n";
        let measured: Vec<_> = fn_lengths(P, &non_test_code(src))
            .unwrap()
            .into_iter()
            .map(|f| f.key)
            .collect();
        assert_eq!(measured, vec![format!("{P}::prod"), format!("{P}::helper")]);
    }

    #[test]
    fn macro_rules_bodies_are_skipped() {
        let src = "macro_rules! m {\n    ($x:expr) => {\n        fn inside() {\n        }\n    };\n}\nfn after() {\n}\nmacro_rules! n ( () => { fn q() {} } );\nfn last() {}\n";
        assert_eq!(lens(src), l(&[("after", 2), ("last", 1)]));
    }

    #[test]
    fn impl_and_trait_impl_methods_are_keyed_by_the_self_type() {
        let src = "\
impl Foo {
    fn a(&self) {}
}
impl<T: Clone> std::fmt::Display for Bar<T> {
    fn fmt(&self) {}
}
impl<'a> Baz for &'a Qux {
    fn b(&self) {}
}
impl Tr for [u8] {
    fn c() {}
}
impl Tr for Box<dyn Other> {
    fn d() {}
}
impl Tr for (u8, u8) {
    fn e() {}
}
impl Tr for &'a mut crate::m::Deep<T> {
    fn f() {}
}
impl<T> Tr for T where T: Fn() -> u8 {
    fn g() {}
}
trait Tr2 {
    fn req(&self);
    fn dflt(&self) {}
}
";
        assert_eq!(
            lens(src),
            l(&[
                ("Foo::a", 1),
                ("Bar::fmt", 1),
                ("Qux::b", 1),
                ("slice::c", 1),
                ("Box::d", 1),
                ("tuple::e", 1),
                ("Deep::f", 1),
                ("T::g", 1),
                ("Tr2::dflt", 1),
            ])
        );
    }

    #[test]
    fn duplicates_get_ordinals_in_source_order() {
        let src = "impl A {\n    fn go() {}\n}\nimpl A {\n    fn go() {\n    }\n}\nimpl A {\n    fn go() {}\n}\nfn go() {}\nfn go() {}\n";
        assert_eq!(
            lens(src),
            l(&[
                ("A::go", 1),
                ("A::go#2", 2),
                ("A::go#3", 1),
                ("go", 1),
                ("go#2", 1)
            ])
        );
    }

    #[test]
    fn bodiless_signatures_fn_pointers_and_impl_fn_are_not_functions() {
        let src = "\
trait T {
    fn sig(&self) -> u8;
    fn sig2<X: Into<u8>>(x: X) where X: Copy;
}
type F = fn(u8) -> u8;
struct S {
    cb: fn(&str) -> bool,
    cb2: Box<dyn Fn(u8) -> u8>,
}
fn takes(f: impl Fn(u8) -> u8, g: fn(u8)) -> impl Fn(u8) -> u8 {
    f
}
extern \"C\" {
    fn ext(x: u8) -> u8;
}
extern {
    fn ext2();
}
";
        assert_eq!(lens(src), l(&[("takes", 3)]));
    }

    #[test]
    fn async_const_unsafe_extern_fns_and_where_clauses_find_their_body() {
        let src = "\
pub(crate) async fn a() {
}
const fn b() -> u8 {
    1
}
unsafe fn c() {}
pub unsafe extern \"C\" fn d() {
}
fn e<T, const N: usize>(x: [T; N]) -> Result<Vec<T>, Box<dyn Error>>
where
    T: Clone + Iterator<Item = u8>,
    [(); N]: Sized,
{
    let _ = [0u8; { 3 }];
}
fn f() -> [u8; { 2 }] {
    [0; 2]
}
";
        assert_eq!(
            lens(src),
            l(&[("a", 2), ("b", 3), ("c", 1), ("d", 2), ("e", 7), ("f", 3)])
        );
    }

    #[test]
    fn real_world_shapes_in_a_module_are_found() {
        let src = "mod inner {\n    pub fn m() {\n    }\n}\nfn after() {}\n";
        assert_eq!(lens(src), l(&[("m", 2), ("after", 1)]));
    }

    // --- rules, against an in-memory baseline ---

    fn fl(key: &str, len: usize) -> FnLen {
        FnLen {
            key: key.into(),
            start: 1,
            end: len,
            len,
        }
    }

    fn base(items: &[(&str, usize)]) -> BTreeMap<String, usize> {
        items.iter().map(|(k, n)| (k.to_string(), *n)).collect()
    }

    #[test]
    fn allowance_new_stale_exact_and_exempt_rules() {
        let none: &[(&str, usize)] = &[];
        // allowance: at the limit and at the baseline is fine.
        assert!(check(&[fl("a", 200), fl("b", 350)], &base(&[("b", 350)]), none).is_empty());
        // growth past the baseline fails.
        let p = check(&[fl("b", 351)], &base(&[("b", 350)]), none);
        assert!(p.len() == 1 && p[0].contains("b grew to 351"), "{p:?}");
        // new over 200 fails; new at 200 is fine.
        let p = check(&[fl("n", 201)], &base(&[]), none);
        assert!(
            p.len() == 1 && p[0].contains("n is a new function"),
            "{p:?}"
        );
        // stale: gone, now within the limit, now shorter.
        let p = check(&[], &base(&[("g", 300)]), none);
        assert!(
            p[0].contains("gone") && p[0].contains("shrink the baseline"),
            "{p:?}"
        );
        let p = check(&[fl("s", 150)], &base(&[("s", 300)]), none);
        assert!(
            p[0].contains("within the limit") && p[0].contains("shrink the baseline"),
            "{p:?}"
        );
        let p = check(&[fl("s", 250)], &base(&[("s", 300)]), none);
        assert!(
            p[0].contains("now 250") && p[0].contains("shrink the baseline"),
            "{p:?}"
        );
        // exempt: a ceiling, not in the baseline, skipped by new/stale.
        let ex: &[(&str, usize)] = &[("e", 500)];
        assert!(check(&[fl("e", 500)], &base(&[]), ex).is_empty());
        assert!(check(&[fl("e", 400)], &base(&[]), ex).is_empty());
        let p = check(&[fl("e", 501)], &base(&[]), ex);
        assert!(p[0].contains("EXEMPT ceiling 500"), "{p:?}");
        let p = check(&[fl("e", 500)], &base(&[("e", 500)]), ex);
        assert!(p[0].contains("must not be in the baseline"), "{p:?}");
        let p = check(&[], &base(&[]), ex);
        assert!(p[0].contains("matches no function"), "{p:?}");
    }

    #[test]
    fn baseline_text_parses_and_rejects_malformed_lines() {
        let m = parse_baseline("# c\n\na::f 201\n# reason: x\nb::g 300\n").unwrap();
        assert_eq!(m, base(&[("a::f", 201), ("b::g", 300)]));
        assert!(parse_baseline("a::f\n").is_err());
        assert!(parse_baseline("a::f x\n").is_err());
        assert!(parse_baseline("a::f 1 2\n").is_err());
        assert!(parse_baseline("a::f 201\na::f 202\n").is_err());
    }

    #[test]
    fn bootstrap_creates_every_entry_over_the_limit_except_exempt() {
        let none: &[(&str, usize)] = &[];
        let m = [fl("z", 250), fl("a", 201), fl("small", 200), fl("e", 900)];
        let text = bootstrap_text(&m, &[("e", 900)]);
        assert!(text.starts_with("# Function-length baseline"));
        assert_eq!(
            parse_baseline(&text).unwrap(),
            base(&[("a", 201), ("z", 250)])
        );
        assert!(text.ends_with("a 201\nz 250\n"), "sorted by key: {text}");
        assert!(check(&m, &parse_baseline(&text).unwrap(), &[("e", 900)]).is_empty());
        assert!(!bootstrap_text(&m, none).contains("# reason: e"));
    }

    #[test]
    fn update_is_shrink_only_and_keeps_reasons_of_kept_entries() {
        let none: &[(&str, usize)] = &[];
        let old = "# header\n\n# reason: kept on purpose\na 300\nb 250\n# reason: for c\nc 400\n";
        // lower a, remove b (now small), keep c.
        let got = update_text(old, &[fl("a", 280), fl("b", 100), fl("c", 400)], none).unwrap();
        assert_eq!(
            got,
            "# header\n\n# reason: kept on purpose\na 280\n# reason: for c\nc 400\n"
        );
        // the result is exact against the measurement.
        let m = [fl("a", 280), fl("b", 100), fl("c", 400)];
        assert!(check(&m, &parse_baseline(&got).unwrap(), none).is_empty());
        // a removed entry takes its reason lines with it.
        let got = update_text(old, &[fl("a", 300), fl("b", 250)], none).unwrap();
        assert_eq!(got, "# header\n\n# reason: kept on purpose\na 300\nb 250\n");
        // growth, a new entry and an unchanged-but-new key all refuse.
        let e = update_text(old, &[fl("a", 301), fl("b", 250), fl("c", 400)], none).unwrap_err();
        assert!(
            e.len() == 1 && e[0].contains("a grew from 300 to 301"),
            "{e:?}"
        );
        let e = update_text(old, &[fl("a", 300), fl("n", 201)], none).unwrap_err();
        assert!(
            e[0].contains("n (201 lines) is not in the baseline"),
            "{e:?}"
        );
    }

    #[test]
    fn attributes_in_bodies_async_move_blocks_fn_pointer_impls_and_const_generic_bounds() {
        let src = "\
fn a() {
    #[allow(unused)]
    let x = 1;
    #[rustfmt::skip]
    let y = [1,
        2];
    let _ = async move {
        x + y[0]
    };
}
impl Tr for fn(u8) -> u8 {
    fn call(&self) {}
}
impl<T> Tr for Wrapper<T>
where
    T: Into<[u8; { 4 }]>,
    Foo<{ 3 }>: Sized,
{
    fn b() {
    }
}
fn c<T>(x: T) -> u8
where
    [(); { 2 }]: Sized,
    Bar<{ 1 }>: Sized,
{
    0
}
";
        assert_eq!(
            lens(src),
            l(&[("a", 10), ("fn::call", 1), ("Wrapper::b", 2), ("c", 7)])
        );
    }

    #[test]
    fn a_cfg_test_module_with_visibility_is_cut_and_code_after_it_is_measured() {
        let src = "fn prod() {\n}\n#[cfg(test)]\npub(crate) mod tests {\n    fn t() {\n    }\n}\nfn after() {\n}\n#[cfg(test)]\npub(super) mod more {\n    fn u() {}\n}\n";
        let measured: Vec<_> = fn_lengths(P, &non_test_code(src))
            .unwrap()
            .into_iter()
            .map(|f| (f.key, f.start, f.len))
            .collect();
        assert_eq!(
            measured,
            vec![(format!("{P}::prod"), 1, 2), (format!("{P}::after"), 8, 2)]
        );
    }

    // --- the file glue ---

    #[test]
    fn update_mode_reads_the_variable() {
        assert_eq!(update_mode(None), UpdateMode::Off);
        assert_eq!(update_mode(Some("")), UpdateMode::Off);
        assert_eq!(update_mode(Some("0")), UpdateMode::Off);
        assert_eq!(update_mode(Some("1")), UpdateMode::Shrink);
        assert_eq!(update_mode(Some("bootstrap")), UpdateMode::Bootstrap);
    }

    #[test]
    fn the_update_glue_bootstraps_only_on_request_and_shrinks_only() {
        let none: &[(&str, usize)] = &[];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("baseline.txt");
        let m = [fl("a", 300), fl("b", 250)];

        // `=1` with a missing file is an error that says how to recover, and creates nothing.
        let e = apply_update(&path, UpdateMode::Shrink, &m, none).unwrap_err();
        assert!(
            e.contains("the baseline is missing; restore it from git, or bootstrap deliberately with FN_BASELINE_UPDATE=bootstrap"),
            "{e}"
        );
        assert!(!path.exists());
        // `Off` never touches the file.
        apply_update(&path, UpdateMode::Off, &m, none).unwrap();
        assert!(!path.exists());

        // `=bootstrap` creates it, atomically (no temp file is left), and refuses to overwrite it.
        apply_update(&path, UpdateMode::Bootstrap, &m, none).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            parse_baseline(&text).unwrap(),
            base(&[("a", 300), ("b", 250)])
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        let e = apply_update(&path, UpdateMode::Bootstrap, &m, none).unwrap_err();
        assert!(e.contains("already exists"), "{e}");

        // `=1` on the existing file is shrink-only: lowers and removes, refuses growth (file unchanged).
        apply_update(
            &path,
            UpdateMode::Shrink,
            &[fl("a", 280), fl("b", 100)],
            none,
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(parse_baseline(&text).unwrap(), base(&[("a", 280)]));
        let e = apply_update(&path, UpdateMode::Shrink, &[fl("a", 281)], none).unwrap_err();
        assert!(e.contains("a grew from 280 to 281"), "{e}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// EXEMPT is a reviewed exception list, not a second baseline: adding an entry or raising a ceiling must be a deliberate
    /// edit of this test too (spec T7: exactly the CLI dispatch `run`, at its measured length).
    #[test]
    fn exempt_is_exactly_the_cli_dispatch_at_its_ceiling() {
        assert_eq!(
            EXEMPT,
            &[("crates/coordinator/src/bin/kubeclaw-admin.rs::run", 2179)]
        );
    }
}
