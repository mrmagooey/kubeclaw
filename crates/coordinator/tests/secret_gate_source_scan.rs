//! Source scans for the weak-channel `/secret` gate: its position in the handler, the flag the interception passes and the shape of
//! every `SecretAttempt::new` call. Each scan has a positive control (a synthetic source that violates it).

const CHAT: &str = include_str!("../src/secrets/chat.rs");
const PREP: &str = include_str!("../src/channel/inbound_prep.rs");
const CHANNEL: &str = include_str!("../src/channel/mod.rs");

/// The body of `pub async fn handle_attempt(`, up to the next top-level item.
fn handler_body(src: &str) -> &str {
    let start = src
        .find("pub async fn handle_attempt(")
        .expect("handle_attempt present");
    let rest = &src[start..];
    let end = rest.find("\n}\n").expect("handle_attempt ends");
    &rest[..end]
}

/// `None` when the gate precedes every guarded use; otherwise what came first.
fn gate_violation(body: &str) -> Option<String> {
    let gate = body
        .find("channel_may_set_keys(")
        .ok_or("no gate call")
        .unwrap_or(usize::MAX);
    for needle in [
        "if !direct",
        "resolve_service(",
        "preview(",
        "SecretCommand::Usage =>",
    ] {
        if let Some(at) = body.find(needle) {
            if at < gate {
                return Some(format!("`{needle}` precedes the gate"));
            }
        }
    }
    (gate == usize::MAX).then(|| "no gate call".to_string())
}

#[test]
fn the_gate_precedes_the_direct_check_service_resolution_and_the_preview() {
    assert_eq!(gate_violation(handler_body(CHAT)), None);
    // Positive control: the gate after the DIRECT check is caught.
    let bad = "pub async fn handle_attempt() {\n if !direct { return; }\n channel_may_set_keys(d).await;\n}\n";
    assert!(gate_violation(handler_body(bad)).is_some());
    let bad = "pub async fn handle_attempt() {\n resolve_service(p);\n channel_may_set_keys(d).await;\n}\n";
    assert!(gate_violation(handler_body(bad)).is_some());
    let bad = "pub async fn handle_attempt() {\n None => preview(&c),\n channel_may_set_keys(d).await;\n}\n";
    assert!(gate_violation(handler_body(bad)).is_some());
}

fn secret_constructions_pass_weak(src: &str) -> bool {
    let mut seen = 0;
    for (at, _) in src.match_indices("Admit::Secret(") {
        let rest = &src[at..];
        let call = &rest[..rest.find("));").unwrap_or(rest.len())];
        if !call.contains("SecretAttempt::new(") {
            continue;
        }
        seen += 1;
        if !call.contains("verified.weak") {
            return false;
        }
    }
    seen == 1
}

#[test]
fn the_interception_passes_the_verified_weak_flag() {
    assert!(secret_constructions_pass_weak(PREP));
    // Positive controls: a hard-coded flag, and a missing construction.
    let bad = PREP.replace("verified.weak,", "false,");
    assert!(!secret_constructions_pass_weak(&bad));
    assert!(!secret_constructions_pass_weak("fn nothing() {}"));
}

/// The argument count of every `SecretAttempt::new(` call in `src` (a trailing comma adds none).
fn attempt_arities(src: &str) -> Vec<usize> {
    src.match_indices("SecretAttempt::new(")
        .map(|(at, pat)| {
            let rest = &src[at + pat.len()..];
            let (mut depth, mut commas, mut last) = (0i32, 0usize, ' ');
            for ch in rest.chars() {
                match ch {
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' if depth == 0 => break,
                    ')' | ']' | '}' => depth -= 1,
                    ',' if depth == 0 => commas += 1,
                    _ => {}
                }
                if !ch.is_whitespace() {
                    last = ch;
                }
            }
            match last {
                '(' => 0,
                ',' => commas,
                _ => commas + 1,
            }
        })
        .collect()
}

fn six_args(src: &str) -> bool {
    let arities = attempt_arities(src);
    !arities.is_empty() && arities.iter().all(|n| *n == 6)
}

#[test]
fn every_attempt_construction_outside_the_handler_module_has_six_arguments() {
    assert!(six_args(PREP), "inbound_prep");
    let at = CHANNEL
        .find("SecretAttempt::new(")
        .expect("the channel module's test builds an attempt");
    assert!(six_args(&CHANNEL[at..at + 400]), "channel");
    // Positive controls.
    assert!(
        !six_args("SecretAttempt::new(a, b, true, &i, None)"),
        "five arguments"
    );
    assert!(
        !six_args("SecretAttempt::new(a, b, true, true, true, &i, None)"),
        "seven arguments"
    );
    assert!(
        six_args("SecretAttempt::new(a, b, true, w, &i, None,)"),
        "a trailing comma"
    );
}
