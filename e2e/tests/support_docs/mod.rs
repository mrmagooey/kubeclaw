//! Shared helpers of the cluster-free doc tests (`e2e/tests/docs_*.rs`); docs/specs/2026-11-29-v2-ci-and-doc-tests.md D3a and
//! docs/DOC-TESTS.md. Plain string and file work only: nothing here contacts a cluster, starts a process or opens a socket,
//! and `docs_support_selftest.rs` pins that. This is a module of each test crate, not the cluster `support` module.
//!
//! Semantics every doc test relies on, kept exactly as the private copies they replace had them:
//! - `read_norm` is the file with every run of whitespace collapsed to one space (`split_whitespace().join(" ")`);
//! - `assert_mentions` needs each needle as a plain substring of the (normalised) document;
//! - `assert_absent` needs that no needle is a substring.
//!
//! A failing call reports ALL its failing needles, each with the closest passage of the document, so one run shows the
//! whole edit. The first line of the panic message is stable: `<name> does not mention <k> of <n> needle(s)`,
//! `<name> still contains <k> of <n> forbidden needle(s)`, `<name> has no heading ..`, `<name> has no table row ..`.
#![allow(dead_code)]

use std::path::PathBuf;

/// Longest passage (in characters) printed for one needle.
pub const PASSAGE_CAP: usize = 400;
/// Occurrences of one seed that are scored; bounds the work on a document of any size.
const MAX_SEED_HITS: usize = 200;
/// Occurrences counted when ranking seeds by rarity.
const MAX_SEED_COUNT: usize = 2000;
/// Seeds (rarest first) whose occurrences are scored.
const MAX_SEEDS: usize = 6;

/// The repository root (the parent of the e2e crate).
pub fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("e2e crate has a parent")
        .to_path_buf()
}

/// A repository file as it is on disk.
pub fn read_raw(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|e| panic!("reading {rel}: {e}"))
}

/// Whitespace normalisation of the doc tests: every run of whitespace becomes one space, the ends are trimmed.
pub fn normalise(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A repository file with whitespace normalised (so a needle may span a wrapped line).
pub fn read_norm(rel: &str) -> String {
    normalise(&read_raw(rel))
}

/// Every needle must occur in `doc`. Panics once, after checking all of them, naming each missing needle and the closest
/// passage of `doc`.
pub fn assert_mentions(name: &str, doc: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !doc.contains(**n)).collect();
    if missing.is_empty() {
        return;
    }
    let mut msg = format!(
        "{name} does not mention {} of {} needle(s)",
        missing.len(),
        needles.len()
    );
    for (i, n) in missing.iter().enumerate() {
        msg.push_str(&format!(
            "\n  [{}/{}] missing needle: {:?}",
            i + 1,
            missing.len(),
            n
        ));
        match closest_passage(doc, n) {
            Some(p) => {
                msg.push_str(&format!(
                    "\n      closest passage (at byte {} of {}): {:?}",
                    p.offset,
                    doc.len(),
                    p.text
                ));
                if let Some(d) = p.divergence {
                    msg.push_str(&format!("\n      {d}"));
                }
            }
            None => {
                msg.push_str("\n      no passage of the document shares a word with the needle")
            }
        }
    }
    msg.push_str("\n  (if the sentence was reworded on purpose, change the needle to the new wording: docs/DOC-TESTS.md)");
    panic!("{msg}");
}

/// No needle may occur in `doc` (stale or forbidden wording). Panics once, naming where each present needle is. An empty
/// needle is a substring of every document, so it fails (as the private copies this replaces did): it is a mistake in the
/// test, never a pass.
pub fn assert_absent(name: &str, doc: &str, needles: &[&str]) {
    let present: Vec<&&str> = needles.iter().filter(|n| doc.contains(**n)).collect();
    if present.is_empty() {
        return;
    }
    let mut msg = format!(
        "{name} still contains {} of {} forbidden needle(s)",
        present.len(),
        needles.len()
    );
    for (i, n) in present.iter().enumerate() {
        msg.push_str(&format!(
            "\n  [{}/{}] forbidden needle: {:?}",
            i + 1,
            present.len(),
            n
        ));
        if n.is_empty() {
            msg.push_str(
                "\n      the empty needle is contained in every document; remove it from the test",
            );
            continue;
        }
        for (k, at) in doc.match_indices(**n).map(|(at, _)| at).take(3).enumerate() {
            msg.push_str(&format!(
                "\n      occurrence {} at byte {at}: {:?}",
                k + 1,
                context(doc, at, n.len())
            ));
        }
        let total = doc.matches(**n).count();
        if total > 3 {
            msg.push_str(&format!(
                "\n      ({} more occurrence(s) not shown)",
                total - 3
            ));
        }
    }
    panic!("{msg}");
}

/// `doc_raw` (the file as on disk, not normalised) must have a line that is exactly `heading` (including its `#`s).
pub fn assert_heading(name: &str, doc_raw: &str, heading: &str) {
    if doc_raw.lines().any(|l| l.trim_end() == heading) {
        return;
    }
    let mut msg = format!("{name} has no heading {heading:?}");
    let near: Vec<&str> = doc_raw
        .lines()
        .filter(|l| l.starts_with('#'))
        .filter(|l| shares_a_word(l, heading))
        .take(5)
        .collect();
    for l in near {
        msg.push_str(&format!("\n  similar heading: {l:?}"));
    }
    if let Some(p) = closest_passage(doc_raw, heading) {
        msg.push_str(&format!(
            "\n  closest passage (at byte {}): {:?}",
            p.offset, p.text
        ));
    }
    panic!("{msg}");
}

/// `doc_raw` must have a table row (a line starting with `|`) that starts with `row_prefix` (for example `| \`field\` |`).
pub fn assert_table_row(name: &str, doc_raw: &str, row_prefix: &str) {
    if doc_raw
        .lines()
        .any(|l| l.trim_start().starts_with('|') && l.trim_start().starts_with(row_prefix))
    {
        return;
    }
    let mut msg = format!("{name} has no table row starting {row_prefix:?}");
    let near: Vec<&str> = doc_raw
        .lines()
        .filter(|l| l.trim_start().starts_with('|'))
        .filter(|l| shares_a_word(l, row_prefix))
        .take(5)
        .collect();
    for l in near {
        msg.push_str(&format!(
            "\n  similar row: {:?}",
            l.chars().take(160).collect::<String>()
        ));
    }
    panic!("{msg}");
}

/// The accepted-risks list of `docs/PROJECT-STATE.md`: the text after its `## ... Accepted risks ...` heading, up to the next `## `
/// heading (empty when there is no such heading). A numbered line elsewhere in the file (a milestone row, a step list, a prose example)
/// is not a risk.
fn accepted_risks_section(project_state_raw: &str) -> &str {
    let mut start = None;
    let mut offset = 0;
    for line in project_state_raw.split_inclusive('\n') {
        let heading = line.starts_with("## ");
        if let Some(from) = start {
            if heading {
                return &project_state_raw[from..offset];
            }
        } else if heading && line.contains("Accepted risks") {
            start = Some(offset + line.len());
        }
        offset += line.len();
    }
    start.map_or("", |from| &project_state_raw[from..])
}

/// The number of an accepted-risk line, if `line` is one: it starts at column 0 with `N. **` (a title in bold).
fn risk_number(line: &str) -> Option<u32> {
    let (digits, rest) = line.split_once(". **")?;
    if digits.is_empty() || digits.len() > 6 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // A risk line carries a title; a bare marker would be a stray list item.
    (!rest.trim().is_empty())
        .then(|| digits.parse().ok())
        .flatten()
}

/// Structural pin of a risk: the accepted-risks list of `project_state_raw` (the file as on disk) has a line starting `n. **` at column
/// 0, so the title and text may be reworded freely. Docs "Structural, not prose" rule: docs/DOC-TESTS.md.
pub fn risk_exists(project_state_raw: &str, n: u32) -> bool {
    accepted_risks_section(project_state_raw)
        .lines()
        .any(|l| risk_number(l) == Some(n))
}

/// The highest risk number of the accepted-risks list of `project_state_raw` (0 when there is none). A test that pins it must change
/// when a risk is added.
pub fn highest_risk(project_state_raw: &str) -> u32 {
    accepted_risks_section(project_state_raw)
        .lines()
        .filter_map(risk_number)
        .max()
        .unwrap_or(0)
}

/// `docs/PROJECT-STATE.md` must list accepted risk `n` (see `risk_exists`).
pub fn assert_risk_exists(n: u32) {
    let raw = read_raw("docs/PROJECT-STATE.md");
    assert!(
        risk_exists(&raw, n),
        "docs/PROJECT-STATE.md has no accepted-risk entry {n} (a line starting `{n}. **` in the accepted-risks list); highest is {}",
        highest_risk(&raw)
    );
}

/// The status of the scenario-gaps table row whose first cell is `name`: its second cell, trimmed (`present`, `partial`, ...).
pub fn scenario_status(scenario_gaps_raw: &str, name: &str) -> Option<String> {
    scenario_gaps_raw.lines().find_map(|l| {
        let l = l.trim_start();
        if !l.starts_with('|') {
            return None;
        }
        let mut cells = l.trim_start_matches('|').split('|');
        let first = cells.next()?.trim();
        let second = cells.next()?.trim();
        (first == name).then(|| second.to_string())
    })
}

/// `docs/scenario-gaps.md` must have a row `name` whose status cell is exactly `status`.
pub fn assert_scenario_status(name: &str, status: &str) {
    let raw = read_raw("docs/scenario-gaps.md");
    match scenario_status(&raw, name) {
        Some(s) if s == status => {}
        Some(s) => {
            panic!("docs/scenario-gaps.md row {name:?} has status {s:?}, expected {status:?}")
        }
        None => panic!("docs/scenario-gaps.md has no table row {name:?}"),
    }
}

/// Whether the (whitespace-normalised) changelog contains `keyword`: a heading word, a migration number, a variable name; never
/// a sentence.
pub fn changelog_mentions(changelog_raw: &str, keyword: &str) -> bool {
    normalise(changelog_raw).contains(&normalise(keyword))
}

/// `CHANGELOG.md` must contain every keyword (short: a heading word, a migration number, a variable name).
pub fn assert_changelog_mentions(keywords: &[&str]) {
    let raw = read_raw("CHANGELOG.md");
    let missing: Vec<&&str> = keywords
        .iter()
        .filter(|k| !changelog_mentions(&raw, k))
        .collect();
    assert!(
        missing.is_empty(),
        "CHANGELOG.md does not mention {} of {} keyword(s): {missing:?}",
        missing.len(),
        keywords.len()
    );
}

fn shares_a_word(line: &str, wanted: &str) -> bool {
    let w = alnum_words(wanted);
    let l = line.to_lowercase();
    w.iter().any(|x| x.len() >= 4 && l.contains(x.as_str()))
}

/// The closest passage of a document to a needle that is not in it.
pub struct Passage {
    /// Byte offset in the document of the first printed character.
    pub offset: usize,
    /// The passage, at most `PASSAGE_CAP` characters.
    pub text: String,
    /// Where the passage stops matching the needle, when the best seed lines the two up.
    pub divergence: Option<String>,
}

fn floor(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Characters of a long forbidden needle printed in its context (followed by `…`).
const NEEDLE_HEAD: usize = 120;

/// The occurrence of a forbidden needle at `at` (`len` bytes) with up to 80 bytes of the document on each side. When that
/// window is longer than `PASSAGE_CAP` and the needle is longer than `NEEDLE_HEAD` characters, the needle is shortened to its
/// first `NEEDLE_HEAD` characters and `…`, so the text after the occurrence is still shown (cutting the window at the cap would
/// drop it).
fn context(doc: &str, at: usize, len: usize) -> String {
    let a = floor(doc, at.saturating_sub(80));
    let b = ceil(doc, at + len + 80);
    let needle = &doc[at..at + len];
    if doc[a..b].chars().count() <= PASSAGE_CAP || needle.chars().count() <= NEEDLE_HEAD {
        return doc[a..b].chars().take(PASSAGE_CAP).collect();
    }
    let head: String = needle.chars().take(NEEDLE_HEAD).collect();
    format!("{}{head}…{}", &doc[a..at], &doc[at + len..b])
}

fn alnum_words(s: &str) -> Vec<String> {
    let mut w: Vec<String> = s
        .split(|c: char| !c.is_alphanumeric())
        .filter(|x| x.chars().count() >= 2)
        .map(|x| x.to_lowercase())
        .collect();
    w.sort();
    w.dedup();
    w
}

/// Seeds (byte offset in the needle, text) from which candidate windows are anchored: the rarest two-word shingles, the
/// rarest words and the longest prefix and suffix of the needle that the document does contain. Rarity is counted with a
/// cap, so the cost is a few linear scans of the document whatever its size.
/// Byte length of the longest prefix of `needle` that `doc` contains (binary search: a prefix of a present prefix is present).
fn longest_prefix_found(doc: &str, needle: &str) -> usize {
    let (mut lo, mut hi) = (0usize, needle.len());
    while lo < hi {
        let mid = floor(needle, (lo + hi + 1) / 2);
        if mid <= lo {
            break;
        }
        if doc.contains(&needle[..mid]) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

fn seeds(doc: &str, needle: &str) -> Vec<(usize, String)> {
    let mut words: Vec<(usize, &str)> = Vec::new();
    for w in needle.split_whitespace() {
        words.push((w.as_ptr() as usize - needle.as_ptr() as usize, w));
    }
    let mut cands: Vec<(usize, String)> = Vec::new();
    for pair in words.windows(2) {
        cands.push((pair[0].0, format!("{} {}", pair[0].1, pair[1].1)));
    }
    for (off, w) in &words {
        if w.chars().count() >= 4 {
            cands.push((*off, w.to_string()));
        }
    }
    cands.sort();
    cands.dedup();
    let mut ranked: Vec<(usize, usize, (usize, String))> = cands
        .into_iter()
        .filter_map(|c| {
            let n = doc.matches(c.1.as_str()).take(MAX_SEED_COUNT).count();
            (n > 0).then(|| (n, usize::MAX - c.1.len(), c))
        })
        .collect();
    ranked.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
    let mut out: Vec<(usize, String)> = ranked
        .into_iter()
        .take(MAX_SEEDS - 2)
        .map(|r| r.2)
        .collect();
    // Longest prefix / suffix of the needle present in the document (monotone, so a binary search over lengths).
    let lo = longest_prefix_found(doc, needle);
    if lo >= 8 {
        out.push((0, needle[..lo].to_string()));
    }
    let (mut lo, mut hi) = (0usize, needle.len()); // suffix lengths
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let from = ceil(needle, needle.len() - mid);
        if needle.len() - from <= lo {
            break;
        }
        if doc.contains(&needle[from..]) {
            lo = needle.len() - from;
        } else {
            hi = mid - 1;
        }
    }
    if lo >= 8 {
        let from = ceil(needle, needle.len() - lo);
        out.push((from, needle[from..].to_string()));
    }
    out
}

/// The passage of `doc` closest to `needle`: windows are anchored at occurrences of the needle's rarest word pairs and
/// words (and of its longest present prefix and suffix) and scored by how many of the needle's words they contain. The
/// result is at most `PASSAGE_CAP` characters; the work is bounded (see `MAX_SEEDS`, `MAX_SEED_HITS`).
pub fn closest_passage(doc: &str, needle: &str) -> Option<Passage> {
    if doc.is_empty() || needle.trim().is_empty() {
        return None;
    }
    let want = alnum_words(needle);
    let window = (needle.len() + 40).clamp(80, PASSAGE_CAP);
    let mut best: Option<(usize, usize, usize, usize)> = None; // (score, start, seed offset, hit)
    for (noff, seed) in seeds(doc, needle) {
        for (hit, _) in doc.match_indices(seed.as_str()).take(MAX_SEED_HITS) {
            let start = floor(doc, hit.saturating_sub(noff));
            let end = ceil(doc, start + window);
            let lower = doc[start..end].to_lowercase();
            let score = want.iter().filter(|w| lower.contains(w.as_str())).count();
            if best.map_or(true, |b| score > b.0 || (score == b.0 && start < b.1)) {
                best = Some((score, start, noff, hit));
            }
        }
    }
    let (score, start, _, _) = best?;
    if score == 0 {
        return None;
    }
    let from = floor(doc, start.saturating_sub(30));
    let to = ceil(doc, start + window);
    let text: String = doc[from..to].chars().take(PASSAGE_CAP).collect();
    // Where the needle stops being the text: its longest prefix that the document contains, and what follows on each side.
    let lp = longest_prefix_found(doc, needle);
    let divergence = (lp >= 8).then(|| {
        let at = doc.find(&needle[..lp]).expect("the prefix was found");
        let tail = |s: &str| s.chars().take(40).collect::<String>();
        let (n_tail, d_tail) = (tail(&needle[lp..]), tail(&doc[at + lp..]));
        if n_tail.is_empty() {
            "the whole needle is in the document".to_string()
        } else {
            format!(
                "the first {} character(s) of the needle are in the document (at byte {at}); then the needle has {n_tail:?} and the document has {d_tail:?}",
                needle[..lp].chars().count()
            )
        }
    });
    Some(Passage {
        offset: from,
        text,
        divergence,
    })
}
