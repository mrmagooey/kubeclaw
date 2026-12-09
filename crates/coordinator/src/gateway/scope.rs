//! C3 (docs/specs/2026-12-07-v2-tool-execution-hardening.md, N1 step 5): the run and API-key scope of a nested `/mcp` call.
//! Only a turn-mode delegation minted inside an agent run is scoped; an ordinary turn is never read from the database here.

use kubeclaw_store::agent_run;
use sqlx::PgPool;
use uuid::Uuid;

/// `KUBECLAW_GATEWAY_RUN_SCOPE`: `enforce` (default) refuses; `audit` allows and writes one allow audit row per would-be refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScopeMode {
    #[default]
    Enforce,
    Audit,
}

impl ScopeMode {
    pub(crate) fn parse(raw: Option<String>) -> anyhow::Result<Self> {
        match raw.as_deref() {
            None | Some("enforce") => Ok(ScopeMode::Enforce),
            Some("audit") => Ok(ScopeMode::Audit),
            Some(other) => anyhow::bail!(
                "KUBECLAW_GATEWAY_RUN_SCOPE must be `enforce` or `audit`, got {other:?}"
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScopeVerdict {
    InScope,
    OutsideRun,
    OutsideKey,
}

/// What bounds one run's nested calls. `effective` is `None` for the reserved tool-call profile (exempt from the run check).
#[derive(Debug, Clone)]
pub(crate) struct RunScope {
    effective: Option<Vec<String>>,
    key_scope: Option<Vec<String>>,
}

impl RunScope {
    /// The run check first, then the key check; both are exact matches on the qualified `<Y>__<raw>` name.
    pub(crate) fn verdict(&self, qualified: &str) -> ScopeVerdict {
        if self
            .effective
            .as_ref()
            .is_some_and(|e| !e.iter().any(|t| t == qualified))
        {
            return ScopeVerdict::OutsideRun;
        }
        if self
            .key_scope
            .as_ref()
            .is_some_and(|k| !k.iter().any(|t| t == qualified))
        {
            return ScopeVerdict::OutsideKey;
        }
        ScopeVerdict::InScope
    }
}

/// `None` = no such run row, or a run of another principal than `principal` (the caller fails closed). One statement; the key's scope is read live. A run whose API key row is gone
/// gets an empty key scope: every nested call is refused.
pub(crate) async fn load_run_scope(
    pool: &PgPool,
    run: Uuid,
    principal: Uuid,
) -> Result<Option<RunScope>, anyhow::Error> {
    let Some(r) = agent_run::scope_inputs(pool, run).await? else {
        return Ok(None);
    };
    if r.principal != principal {
        return Ok(None); // a token naming another principal's run: fail closed
    }
    let effective = (r.profile != agent_run::TOOL_CALL_PROFILE).then(|| {
        r.effective_tools
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    });
    let key_scope = match (r.api_key_id, r.key_row_present) {
        (Some(_), false) => Some(Vec::new()),
        (Some(_), true) => r.key_scope,
        (None, _) => None,
    };
    Ok(Some(RunScope {
        effective,
        key_scope,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(effective: Option<&[&str]>, key: Option<&[&str]>) -> RunScope {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        RunScope {
            effective: effective.map(v),
            key_scope: key.map(v),
        }
    }

    #[test]
    fn exempt_run_is_only_key_scoped() {
        assert_eq!(
            scope(None, None).verdict("mail__send"),
            ScopeVerdict::InScope
        );
        let keyed = scope(None, Some(&["mail__list"]));
        assert_eq!(keyed.verdict("mail__list"), ScopeVerdict::InScope);
        assert_eq!(keyed.verdict("mail__send"), ScopeVerdict::OutsideKey);
    }

    #[test]
    fn effective_tools_bound_the_call() {
        let s = scope(Some(&["mail__send"]), None);
        assert_eq!(s.verdict("mail__send"), ScopeVerdict::InScope);
        assert_eq!(s.verdict("mail__list"), ScopeVerdict::OutsideRun);
        assert_eq!(
            scope(Some(&[]), None).verdict("mail__send"),
            ScopeVerdict::OutsideRun
        );
    }

    #[test]
    fn key_scope_is_exact_match() {
        let s = scope(None, Some(&["mail__*", "mail__Send"]));
        assert_eq!(
            s.verdict("mail__send"),
            ScopeVerdict::OutsideKey,
            "no globs, no case folding"
        );
        assert_eq!(s.verdict("mail__Send"), ScopeVerdict::InScope);
    }

    #[test]
    fn both_scopes_apply_run_first() {
        let s = scope(Some(&["a__x", "b__y"]), Some(&["a__x", "c__z"]));
        assert_eq!(s.verdict("a__x"), ScopeVerdict::InScope);
        assert_eq!(
            s.verdict("b__y"),
            ScopeVerdict::OutsideKey,
            "in the run, not in the key"
        );
        assert_eq!(
            s.verdict("c__z"),
            ScopeVerdict::OutsideRun,
            "in the key, not in the run"
        );
        assert_eq!(
            s.verdict("d__w"),
            ScopeVerdict::OutsideRun,
            "outside both: the run check reports first"
        );
    }
}
