//! Source scans for the schedule controls: production code creates schedules only through the capped function, and a
//! schedule's payload reaches a turn only through `framed_payload`. Test modules are cut with the shared lexer rule in
//! `crate::source_scan`, so a brace or a keyword inside a string or comment never changes what is scanned.

use crate::source_scan::{non_test_code, production_sources};
use std::path::Path;

/// True when the source calls the uncapped creation function (the capped one is a different identifier).
fn calls_uncapped_create(code: &str) -> bool {
    code.lines().any(|l| {
        let l = l.trim_start();
        !l.starts_with("//") && l.contains("create_schedule(")
    })
}

/// Production sources of the coordinator and the store, as (path, code without test modules).
fn production_code() -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut out = Vec::new();
    for (krate, dir) in [("coordinator", "src"), ("store", "../store/src")] {
        for (rel, src) in production_sources(&root.join(dir)) {
            out.push((format!("{krate}/{rel}"), non_test_code(&src)));
        }
    }
    out
}

#[test]
fn production_code_creates_schedules_only_through_the_capped_function() {
    let files = production_code();
    assert!(files.len() > 50, "the scan sees the sources");
    let offenders: Vec<&str> = files
        .iter()
        .filter(|(p, _)| p != "store/schedule.rs")
        .filter(|(_, code)| calls_uncapped_create(code))
        .map(|(p, _)| p.as_str())
        .collect();
    assert!(
        offenders.is_empty(),
        "uncapped schedule creation in production code: {offenders:?}"
    );
}

#[test]
fn the_scan_flags_a_synthetic_uncapped_call_and_passes_the_capped_one() {
    assert!(calls_uncapped_create(
        "let id = kubeclaw_store::schedule::create_schedule(pool, p).await?;"
    ));
    assert!(!calls_uncapped_create(
        "let id = kubeclaw_store::schedule::create_schedule_capped(pool, p).await?;"
    ));
    assert!(!calls_uncapped_create(
        "// create_schedule( is fixture-only"
    ));
    assert!(!calls_uncapped_create("fn x() {}\n"));
}

#[test]
fn test_modules_are_cut_in_every_form_and_code_after_them_stays() {
    let call = "fn t() { create_schedule(p); }";
    // A string with a brace, a one-line module, and an attribute between `#[cfg(test)]` and `mod`.
    let forms = [
        format!("#[cfg(test)]\nmod tests {{\n    const S: &str = \"}}\";\n    {call}\n}}\nfn after() {{}}\n"),
        format!("#[cfg(test)] mod tests {{ {call} }}\nfn after() {{}}\n"),
        format!("#[cfg(test)]\n#[allow(dead_code)]\nmod tests {{\n    {call}\n}}\nfn after() {{}}\n"),
    ];
    for src in forms {
        let code = non_test_code(&src);
        assert!(!calls_uncapped_create(&code), "the module is cut: {code}");
        assert!(code.contains("fn after()"), "code after it stays: {code}");
    }
    // An item-level test attribute hides nothing.
    let kept = non_test_code(
        "struct S {\n    #[cfg(test)]\n    f: u8,\n}\nfn a() { create_schedule(p); }\n",
    );
    assert!(calls_uncapped_create(&kept));
}

/// Lines of `code` (comments left out) that hand a schedule's raw payload to a turn: a `run_turn`/`run_turn_inner` line naming a payload
/// without `framed_payload`, or a `view.payload` read outside a `framed_payload(..)` call.
fn passes_a_raw_payload(code: &str) -> Vec<String> {
    code.lines()
        .map(str::trim_start)
        .filter(|l| !l.starts_with("//"))
        .filter(|l| !l.contains("framed_payload"))
        .filter(|l| {
            ((l.contains("run_turn(") || l.contains("run_turn_inner(")) && l.contains("payload"))
                || l.contains("view.payload")
        })
        .map(str::to_string)
        .collect()
}

/// `code` with all whitespace removed, so an exact-text match survives line wrapping.
fn squeezed(code: &str) -> String {
    code.split_whitespace().collect()
}

#[test]
fn a_schedules_payload_reaches_a_turn_only_through_framed_payload() {
    let files = production_code();
    let code_of = |p: &str| {
        let (_, code) = files.iter().find(|(f, _)| f == p).expect(p);
        squeezed(code)
    };
    // The two fire sites call it.
    assert!(code_of("coordinator/schedule/mod.rs")
        .contains("run_turn(deps,ctx,Some(framed_payload(&payload))"));
    assert!(code_of("coordinator/turn/resume.rs").contains("framed_payload(&view.payload)"));
    // No production file passes a raw payload to a turn, and the function is called nowhere else.
    let mut raw = Vec::new();
    let mut callers = Vec::new();
    for (path, code) in files.iter().filter(|(p, _)| p.starts_with("coordinator/")) {
        raw.extend(
            passes_a_raw_payload(code)
                .into_iter()
                .map(|l| format!("{path}: {l}")),
        );
        if code.contains("framed_payload(")
            && path != "coordinator/schedule/mod.rs"
            && path != "coordinator/turn/resume.rs"
        {
            callers.push(path.as_str());
        }
    }
    assert!(
        raw.is_empty(),
        "a raw schedule payload reaches a turn: {raw:?}"
    );
    assert!(
        callers.is_empty(),
        "framed_payload is called outside the two fire sites: {callers:?}"
    );
    // Positive control: the scan flags a raw call.
    assert!(
        !passes_a_raw_payload("crate::turn::run_turn(deps, ctx, Some(payload), Vec::new())")
            .is_empty()
    );
    assert!(
        !passes_a_raw_payload("(ResumeMode::Scratch, Some(view.payload), Vec::new())").is_empty()
    );
    assert!(passes_a_raw_payload("run_turn(d, c, Some(framed_payload(&payload)), v)").is_empty());
}

/// True when a built-in's source (an `impl BuiltinTool for ScheduleTurnBuiltin` block) overrides `offered_in`.
fn overrides_offered_in(code: &str) -> bool {
    let Some(start) = code.find("BuiltinTool for ScheduleTurnBuiltin") else {
        return false;
    };
    code[start..]
        .lines()
        .take_while(|l| !l.starts_with('}'))
        .any(|l| l.trim_start().starts_with("fn offered_in("))
}

#[test]
fn the_schedule_builtin_overrides_offered_in() {
    let files = production_code();
    let (_, code) = files
        .iter()
        .find(|(p, _)| p == "coordinator/schedule/mod.rs")
        .unwrap();
    assert!(overrides_offered_in(code));
    // Positive control: a built-in without the override is flagged.
    assert!(!overrides_offered_in(
        "impl crate::turn::tools::BuiltinTool for ScheduleTurnBuiltin {\n    fn name(&self) {}\n}\n"
    ));
}

/// The lines of `code` that call `take_core_notes` (its definition is not a call).
fn core_note_drains(code: &str) -> Vec<&str> {
    code.lines()
        .map(str::trim_start)
        .filter(|l| {
            !l.starts_with("//")
                && l.contains("take_core_notes(")
                && !l.contains("fn take_core_notes")
        })
        .collect()
}

#[test]
fn the_end_text_is_extended_in_one_place() {
    let files = production_code();
    let callers: Vec<(&str, usize)> = files
        .iter()
        .map(|(p, c)| (p.as_str(), core_note_drains(c).len()))
        .filter(|(_, n)| *n > 0)
        .collect();
    assert_eq!(
        callers,
        [("coordinator/turn/mod.rs", 1)],
        "one production caller"
    );
    let (_, code) = files
        .iter()
        .find(|(p, _)| p == "coordinator/turn/mod.rs")
        .unwrap();
    let send = &code[code.find("async fn send_ending(").expect("send_ending")..];
    let end = send.find("\nasync fn ").unwrap_or(send.len());
    assert_eq!(
        core_note_drains(&send[..end]).len(),
        1,
        "the drain is inside send_ending"
    );
    // Positive control: the scan sees a call and ignores the definition and a comment.
    assert_eq!(
        core_note_drains("let n = trail.take_core_notes();").len(),
        1
    );
    assert!(
        core_note_drains("fn take_core_notes(&self) {}\n// trail.take_core_notes()").is_empty()
    );
}

#[test]
fn a_run_never_drains_core_notes() {
    let files = production_code();
    let agent: Vec<_> = files
        .iter()
        .filter(|(p, _)| p.starts_with("coordinator/turn/agent/"))
        .collect();
    assert!(!agent.is_empty(), "the scan sees the run sources");
    assert!(agent.iter().all(|(_, c)| core_note_drains(c).is_empty()));
}

#[test]
fn the_result_split_has_one_production_caller() {
    let files = production_code();
    let callers: Vec<_> = files
        .iter()
        .filter(|(p, c)| p != "coordinator/schedule/mod.rs" && c.contains("split_core_note("))
        .map(|(p, _)| p.as_str())
        .collect();
    assert_eq!(callers, ["coordinator/turn/mod.rs"]);
}

/// Byte offset of `needle` in `hay` at or after `from`.
fn find_from(hay: &str, needle: &str, from: usize) -> Option<usize> {
    hay[from..].find(needle).map(|i| i + from)
}

/// The body of `fn name` (from its signature to the next top-level `fn` or the end), whitespace removed.
fn fn_body(code: &str, name: &str) -> String {
    let squeezed: String = code.split_whitespace().collect();
    let start = squeezed
        .find(&format!("fn{name}("))
        .unwrap_or_else(|| panic!("fn {name}"));
    let end = [
        find_from(&squeezed, "\nfn", start + 1),
        find_from(&squeezed, "asyncfn", start + 8),
    ]
    .into_iter()
    .flatten()
    .min()
    .unwrap_or(squeezed.len());
    squeezed[start..end].to_string()
}

/// True when `chain_limit_refused` is called before the first `check_and_consume` (and after `after`, when given).
fn chain_check_precedes_quota(body: &str, after: Option<&str>) -> bool {
    let (Some(chain), Some(quota)) = (
        body.find("chain_limit_refused("),
        body.find("check_and_consume("),
    ) else {
        return false;
    };
    chain < quota && after.is_none_or(|a| body.find(a).is_some_and(|i| i < chain))
}

#[test]
fn both_start_paths_check_the_chain_limit_before_the_quota() {
    let files = production_code();
    let code_of = |p: &str| {
        files
            .iter()
            .find(|(f, _)| f == p)
            .map(|(_, c)| c.clone())
            .expect(p)
    };
    // Job start: the helper is called first in `start_inner`; the helper holds the check and no quota.
    let bg = code_of("coordinator/task/background.rs");
    let inner = fn_body(&bg, "start_inner");
    let call = inner
        .find("chain_refusal(")
        .expect("start_inner calls the helper");
    assert!(
        call < inner.find("check_and_consume(").expect("quota"),
        "the helper runs before the quota"
    );
    assert!(
        call < inner.find("job_task_delegation(").expect("mint"),
        "and before the delegation mint"
    );
    assert!(
        call < inner.find("register(").expect("registration"),
        "and before the registration"
    );
    assert!(fn_body(&bg, "chain_refusal").contains("chain_limit_refused("));
    // Capability start: after the duplicate lookup, before the quota.
    let run = fn_body(&code_of("coordinator/task/create.rs"), "run");
    assert!(
        chain_check_precedes_quota(&run, Some("find_by_external_id(")),
        "{run}"
    );
    // Positive controls: the scan flags a check after the quota, before the lookup, or missing.
    assert!(!chain_check_precedes_quota(
        "check_and_consume(x);chain_limit_refused(d,l);",
        None
    ));
    assert!(!chain_check_precedes_quota(
        "chain_limit_refused(d,l);find_by_external_id(x);check_and_consume(x);",
        Some("find_by_external_id(")
    ));
    assert!(!chain_check_precedes_quota("check_and_consume(x);", None));
    assert!(chain_check_precedes_quota(
        "find_by_external_id(x);chain_limit_refused(d,l);check_and_consume(x);",
        Some("find_by_external_id(")
    ));
}
