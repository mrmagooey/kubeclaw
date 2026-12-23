//! Migration 0072 `agent_profile` and `kubeclaw_store::agent_profile` (docs/specs/2026-11-21-v2-subagents.md 4.2, Q21).

use kubeclaw_store::agent_profile::{self, AgentMode, AgentProfile, PutOutcome, MAX_PROFILES};

fn profile(name: &str) -> AgentProfile {
    AgentProfile {
        name: name.into(),
        description: "does research".into(),
        system_prompt: "be brief".into(),
        model: None,
        tools: vec!["web__*".into(), "echo".into()],
        max_iterations: 10,
        max_output_tokens: None,
        timeout_seconds: 300,
        default_deadline_seconds: 3600,
        thinking_budget_tokens: None,
        modes: AgentMode::Both,
        updated_at: chrono::Utc::now(),
    }
}

#[tokio::test]
async fn put_get_list_delete_roundtrip() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let mut p = profile("researcher");
    p.model = Some("m-1".into());
    p.max_output_tokens = Some(2048);
    p.modes = AgentMode::Background;
    assert_eq!(agent_profile::put(&pool, &p).await.unwrap(), PutOutcome::Created);
    let got = agent_profile::get(&pool, "researcher").await.unwrap().unwrap();
    assert_eq!((got.name.as_str(), got.model.as_deref(), got.max_output_tokens), ("researcher", Some("m-1"), Some(2048)));
    assert_eq!(got.tools, p.tools);
    assert_eq!(got.modes, AgentMode::Background);

    p.description = "changed".into();
    p.max_output_tokens = None;
    assert_eq!(agent_profile::put(&pool, &p).await.unwrap(), PutOutcome::Updated);
    let got = agent_profile::get(&pool, "researcher").await.unwrap().unwrap();
    assert_eq!((got.description.as_str(), got.max_output_tokens), ("changed", None));

    let names: Vec<String> = agent_profile::list(&pool).await.unwrap().into_iter().map(|p| p.name).collect();
    assert_eq!(names, vec!["general", "researcher"], "name order, seed included");

    assert!(agent_profile::delete(&pool, "researcher").await.unwrap());
    assert!(!agent_profile::delete(&pool, "researcher").await.unwrap());
    assert!(agent_profile::get(&pool, "researcher").await.unwrap().is_none());
}

#[tokio::test]
async fn seeded_general_profile_exists_with_star_tools() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let g = agent_profile::get(&pool, "general").await.unwrap().expect("seeded");
    assert_eq!(g.tools, vec!["*"]);
    assert_eq!((g.max_iterations, g.timeout_seconds, g.default_deadline_seconds), (10, 300, 3600));
    assert_eq!((g.modes, g.model, g.max_output_tokens), (AgentMode::Both, None, None));
    assert!(g.system_prompt.starts_with("Complete the task you are given"));
}

#[tokio::test]
async fn twenty_first_profile_is_limit_reached() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    // `general` is the first of the 20.
    for i in 1..MAX_PROFILES {
        assert_eq!(agent_profile::put(&pool, &profile(&format!("p{i}"))).await.unwrap(), PutOutcome::Created);
    }
    assert_eq!(agent_profile::put(&pool, &profile("one_too_many")).await.unwrap(), PutOutcome::LimitReached);
    assert!(agent_profile::get(&pool, "one_too_many").await.unwrap().is_none());
    // An update of an existing profile is not a creation, so it still works at the limit.
    assert_eq!(agent_profile::put(&pool, &profile("p1")).await.unwrap(), PutOutcome::Updated);
    // Deleting one frees a slot.
    assert!(agent_profile::delete(&pool, "p1").await.unwrap());
    assert_eq!(agent_profile::put(&pool, &profile("one_too_many")).await.unwrap(), PutOutcome::Created);
}

#[tokio::test]
async fn check_constraints_refuse_out_of_range_iterations() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let bad: Vec<(&str, Box<dyn Fn(&mut AgentProfile)>)> = vec![
        ("iterations 0", Box::new(|p| p.max_iterations = 0)),
        // The column allows 1..=100; the operator ceiling (not the column) bounds 26..=100.
        ("iterations 101", Box::new(|p| p.max_iterations = 101)),
        ("timeout 9", Box::new(|p| p.timeout_seconds = 9)),
        ("timeout 601", Box::new(|p| p.timeout_seconds = 601)),
        ("deadline 29", Box::new(|p| p.default_deadline_seconds = 29)),
        ("deadline 86401", Box::new(|p| p.default_deadline_seconds = 86401)),
        ("thinking budget -1", Box::new(|p| p.thinking_budget_tokens = Some(-1))),
        ("thinking budget 1", Box::new(|p| p.thinking_budget_tokens = Some(1))),
        ("thinking budget 1023", Box::new(|p| p.thinking_budget_tokens = Some(1023))),
        ("max_output_tokens 0", Box::new(|p| p.max_output_tokens = Some(0))),
        ("129 tools", Box::new(|p| p.tools = (0..129).map(|i| format!("t{i}")).collect())),
        ("empty description", Box::new(|p| p.description = String::new())),
        ("newline in description", Box::new(|p| p.description = "a\nb".into())),
        ("U+0085 in description", Box::new(|p| p.description = "a\u{85}b".into())),
        ("U+2028 in description", Box::new(|p| p.description = "a\u{2028}b".into())),
        ("U+2029 in description", Box::new(|p| p.description = "a\u{2029}b".into())),
        ("whitespace-only description", Box::new(|p| p.description = "   ".into())),
        ("301-char description", Box::new(|p| p.description = "x".repeat(301))),
        ("empty prompt", Box::new(|p| p.system_prompt = String::new())),
        ("32001-char prompt", Box::new(|p| p.system_prompt = "x".repeat(32001))),
    ];
    for (what, mutate) in &bad {
        let mut p = profile("ok_name");
        mutate(&mut p);
        assert!(agent_profile::put(&pool, &p).await.is_err(), "{what} must be refused");
    }
    for name in ["Upper", "has-dash", "double__underscore", "_lead", "trail_", &"a".repeat(62)] {
        assert!(agent_profile::put(&pool, &profile(name)).await.is_err(), "name {name:?} must be refused");
    }
    // The boundaries themselves are accepted.
    let mut p = profile(&"a".repeat(61));
    p.max_iterations = 100;
    p.timeout_seconds = 10;
    p.default_deadline_seconds = 86400;
    p.max_output_tokens = Some(1);
    assert_eq!(agent_profile::put(&pool, &p).await.unwrap(), PutOutcome::Created);
    assert!(agent_profile::get(&pool, "ok_name").await.unwrap().is_none(), "nothing was written by the refusals");
}

#[tokio::test]
async fn thinking_budget_roundtrips_inherit_off_and_value() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let general = agent_profile::get(&pool, "general").await.unwrap().unwrap();
    assert_eq!(general.thinking_budget_tokens, None, "the seeded profile inherits");
    for want in [Some(0), Some(1024), Some(8000), None] {
        let mut p = profile("thinker");
        p.thinking_budget_tokens = want;
        agent_profile::put(&pool, &p).await.unwrap();
        let got = agent_profile::get(&pool, "thinker").await.unwrap().unwrap();
        assert_eq!(got.thinking_budget_tokens, want);
        assert_eq!(agent_profile::list(&pool).await.unwrap().iter().find(|x| x.name == "thinker").unwrap().thinking_budget_tokens, want);
    }
}
