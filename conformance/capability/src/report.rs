use std::fmt::Write as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Fail,
    Skip,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Pass => "PASS",
            Status::Fail => "FAIL",
            Status::Skip => "SKIP",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CheckResult {
    pub id: &'static str,
    pub title: &'static str,
    pub status: Status,
    pub detail: String,
}

#[derive(Debug, Clone, Default)]
pub struct SuiteReport {
    pub results: Vec<CheckResult>,
}

impl SuiteReport {
    pub fn count(&self, s: Status) -> usize {
        self.results.iter().filter(|r| r.status == s).count()
    }

    /// 0 iff no check failed.
    pub fn exit_code(&self) -> i32 {
        if self.count(Status::Fail) == 0 {
            0
        } else {
            1
        }
    }

    pub fn summary(&self) -> String {
        format!(
            "{} passed, {} failed, {} skipped",
            self.count(Status::Pass),
            self.count(Status::Fail),
            self.count(Status::Skip)
        )
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        for r in &self.results {
            let _ = writeln!(
                out,
                "{} {} {}: {}",
                r.status.label(),
                r.id,
                r.title,
                r.detail
            );
        }
        out.push_str(&self.summary());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(status: Status) -> CheckResult {
        CheckResult {
            id: "C1",
            title: "initialize (5i)",
            status,
            detail: "d".into(),
        }
    }

    fn rep(p: usize, f: usize, s: usize) -> SuiteReport {
        let mut v = vec![];
        v.extend((0..p).map(|_| r(Status::Pass)));
        v.extend((0..f).map(|_| r(Status::Fail)));
        v.extend((0..s).map(|_| r(Status::Skip)));
        SuiteReport { results: v }
    }

    #[test]
    fn exit_code() {
        assert_eq!(rep(2, 0, 3).exit_code(), 0);
        assert_eq!(rep(2, 1, 3).exit_code(), 1);
    }

    #[test]
    fn summary() {
        assert_eq!(rep(2, 1, 3).summary(), "2 passed, 1 failed, 3 skipped");
    }

    #[test]
    fn render_lines() {
        let out = rep(1, 1, 1).render();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "PASS C1 initialize (5i): d");
        assert!(lines[1].starts_with("FAIL "));
        assert!(lines[2].starts_with("SKIP "));
        assert_eq!(lines[3], "1 passed, 1 failed, 1 skipped");
    }
}
