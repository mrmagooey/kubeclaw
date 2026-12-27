//! Every place the gateway spends or reads the per-task nested-call budget takes its limit from `task_nested_cap`, never from
//! the raw deployment value.

use std::fs;
use std::path::{Path, PathBuf};

fn gateway_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/gateway")
}

/// The non-test part of a source file: everything before the first `#[cfg(test)]` test module.
fn production(src: &str) -> &str {
    src.split("#[cfg(test)]\nmod ").next().unwrap()
}

fn sources() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for entry in fs::read_dir(gateway_dir()).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "rs") {
            let src = fs::read_to_string(&path).unwrap();
            out.push((
                path.file_name().unwrap().to_string_lossy().into_owned(),
                src,
            ));
        }
    }
    out
}

/// Lines of `src` (production part) that contain `needle`, with the lines that follow, up to the statement's end.
fn call_windows(src: &str, needle: &str) -> Vec<String> {
    let lines: Vec<&str> = production(src).lines().collect();
    lines
        .iter()
        .enumerate()
        .filter(|(_, l)| {
            l.contains(needle) && !l.trim_start().starts_with("//") && !l.contains("fn ")
        })
        .map(|(i, _)| lines[i..(i + 6).min(lines.len())].join("\n"))
        .collect()
}

#[test]
fn every_charge_site_takes_its_cap_from_task_nested_cap() {
    let mut seen = 0;
    for (name, src) in sources() {
        for needle in ["consume_task_budget(", "task_budget_remaining("] {
            for w in call_windows(&src, needle) {
                seen += 1;
                assert!(
                    w.contains(", cap)") && src.contains("let cap = task_nested_cap("),
                    "{name}: {needle} must take the effective cap:\n{w}"
                );
                assert!(
                    !w.contains("max_nested_calls_per_task"),
                    "{name}: {needle} uses the raw deployment value:\n{w}"
                );
            }
        }
    }
    assert!(
        seen >= 2,
        "positive control: both charge calls were found ({seen})"
    );
}

#[test]
fn every_background_run_request_takes_its_cap_from_task_nested_cap() {
    let mut seen = 0;
    for (name, src) in sources() {
        let prod = production(&src);
        let mut rest = prod;
        while let Some(i) = rest.find("BackgroundRunRequest {") {
            let tail = &rest[i..];
            if !tail.starts_with("BackgroundRunRequest {\n") && !tail.contains("max_nested_calls") {
                rest = &rest[i + 1..];
                continue;
            }
            let end = tail.find("})").unwrap_or(tail.len());
            let body = &tail[..end];
            if body.contains("max_nested_calls") {
                seen += 1;
                assert!(
                    !body.contains("max_nested_calls_per_task"),
                    "{name}: raw deployment value:\n{body}"
                );
            }
            rest = &rest[i + 1..];
        }
        if prod.contains("max_nested_calls,") {
            assert!(
                prod.contains("task_nested_cap("),
                "{name}: the request's cap must come from task_nested_cap"
            );
        }
    }
    assert!(seen >= 1, "positive control: the construction was found");
}

#[test]
fn the_raw_deployment_value_is_read_only_inside_task_nested_cap() {
    let mut in_cap = 0;
    for (name, src) in sources() {
        let prod = production(&src);
        for (i, line) in prod.lines().enumerate() {
            if !line.contains("max_nested_calls_per_task") || line.trim_start().starts_with("//") {
                continue;
            }
            if name != "mod.rs" {
                panic!(
                    "{name}:{}: the raw deployment value is read outside gateway/mod.rs",
                    i + 1
                );
            }
            // Allowed in mod.rs: the config struct field, its parsing, and `task_nested_cap`.
            let around = prod
                .lines()
                .skip(i.saturating_sub(12))
                .take(14)
                .collect::<Vec<_>>()
                .join("\n");
            let ok = around.contains("fn task_nested_cap")
                || line.contains("pub max_nested_calls_per_task")
                || around.contains("KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TASK")
                || line.contains("max_nested_calls_per_task:");
            assert!(
                ok,
                "mod.rs:{}: unexpected use of the raw deployment value: {line}",
                i + 1
            );
            if around.contains("fn task_nested_cap") {
                in_cap += 1;
            }
        }
    }
    assert_eq!(
        in_cap, 1,
        "positive control: task_nested_cap reads the deployment value once"
    );
}
