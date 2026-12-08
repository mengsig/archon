use super::*;
use serde_json::json;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const BASE: &str = "0000000000000000000000000000000000000000";

fn read(summary: &str, data: Value) -> Result<Verdict, String> {
    Verdict::role_read(summary, Some(&data))
}

fn blocker() -> Value {
    json!({"id": "C1", "title": "empty input panics", "path": "src/lib.rs", "line": 4})
}

#[test]
fn recommendations_never_block_and_only_a_located_blocked_finding_does() {
    let data = json!({"role": "code", "head": A, "base": BASE, "findings": [blocker()]});
    let advised = read(
        "Looks fine.\nVERDICT: ACCEPTED_WITH_RECOMMENDATIONS",
        data.clone(),
    )
    .unwrap();
    assert!(advised.pass, "a recommendation never starts a fix cycle");
    assert_eq!(advised.blocking, Some(0));
    assert_eq!(advised.findings, Some(1));
    assert_eq!(advised.role.as_deref(), Some("code"));
    let blocked = read("VERDICT: BLOCKED", data).unwrap();
    assert!(!blocked.pass);
    assert_eq!(blocked.blocking, Some(1));
    let vague = json!({"role": "qa", "head": A, "findings": [{"title": "feels off"}]});
    assert!(
        read("VERDICT: BLOCKED", vague).is_err(),
        "a blocker must be located"
    );
    let evidenced = json!({"role": "tester", "head": A,
        "findings": [{"id": "T1", "title": "crash", "evidence": "`app --empty` exits 101"}]});
    let tested = read("VERDICT: BLOCKED", evidenced).unwrap();
    assert!(!tested.pass && tested.blocking_findings[0].contains("exits 101"));
}

#[test]
fn an_unreadable_role_result_is_never_a_pass() {
    let data = json!({"role": "code", "head": A, "findings": []});
    for summary in [
        "VERDICT: PASS",
        "Accepted.",
        "VERDICT: ACCEPTED\nThanks",
        "",
    ] {
        assert!(read(summary, data.clone()).is_err(), "{summary:?}");
    }
    assert!(read("VERDICT: ACCEPTED", json!({"head": A, "findings": []})).is_err());
    assert!(read("VERDICT: ACCEPTED", json!({"role": "code", "findings": []})).is_err());
    assert!(read("VERDICT: ACCEPTED", json!({"role": "code", "head": A})).is_err());
    assert!(
        read(
            "VERDICT: ACCEPTED",
            json!({"role": "x", "head": A, "findings": []})
        )
        .is_err()
    );
}

#[test]
fn a_recheck_resolves_ids_at_its_own_head_only() {
    let data = json!({"role": "code", "head": B, "base": A, "findings": [],
        "resolved_findings": [
            {"id": "C1", "head": B, "evidence": "test empty_input passes"},
            {"id": "C2", "head": A, "evidence": "elsewhere"},
            {"id": "C3", "evidence": "no head"},
            {"id": "C4", "head": B},
            {"id": "C5", "head": B, "evidence": "still broken", "resolved": false}]});
    let recheck = read("VERDICT: ACCEPTED", data).unwrap();
    assert_eq!(recheck.resolved_findings, ["C1", "C3"]);
    assert_eq!(recheck.base.as_deref(), Some(A));
}

fn role(agent: &'static str, role: Role, head: &'static str, pass: bool) -> RoleRead<'static> {
    RoleRead {
        agent,
        vendor: "claude-code",
        role,
        head,
        pass,
        scope: &[],
    }
}

fn selection(minimum: u32, code: bool) -> Selection {
    Selection {
        minimum,
        strict: minimum >= 2,
        code,
        vendors: 2,
    }
}

#[test]
fn selection_honours_the_level_minimum_the_code_rule_and_two_vendors() {
    let none_changed = |_: &str| Vec::new();
    let qa = [role("a", Role::Qa, A, true)];
    let docs_only = assess(&qa, A, selection(1, false), none_changed);
    assert!(docs_only.holds(), "{:?}", docs_only.lines());
    let code_change = assess(&qa, A, selection(1, true), none_changed);
    assert!(code_change.lines()[0].contains("code reviewer"));
    let one = [role("a", Role::Code, A, true)];
    let strict = assess(&one, A, selection(2, true), none_changed);
    assert!(
        strict
            .lines()
            .iter()
            .any(|l| l.contains("at least 2 distinct roles"))
    );
    let same_vendor = [
        role("a", Role::Code, A, true),
        role("b", Role::Tester, A, true),
    ];
    let strict = assess(&same_vendor, A, selection(2, true), none_changed);
    assert_eq!(
        strict.lines(),
        ["a strict review needs roles on models from two vendors"]
    );
    let mut mixed = same_vendor.clone();
    mixed[1].vendor = "codex";
    assert!(assess(&mixed, A, selection(2, true), none_changed).holds());
    let single_vendor = Selection {
        vendors: 1,
        ..selection(2, true)
    };
    assert!(assess(&same_vendor, A, single_vendor, none_changed).holds());
    assert!(!assess(&[], A, selection(0, true), none_changed).holds());
    assert!(assess(&[], A, selection(0, false), none_changed).holds());
}

#[test]
fn only_blocking_roles_recheck_unless_the_fix_touches_an_accepted_scope() {
    let tests = ["tests/".to_owned()];
    let mut reads = vec![
        role("c", Role::Code, A, false),
        role("t", Role::Tester, A, true),
        role("q", Role::Qa, A, true),
    ];
    reads[1].scope = &tests;
    let src_fix = |_: &str| vec!["src/lib.rs".to_owned()];
    let owed = assess(&reads, B, selection(1, true), src_fix);
    let roles: Vec<_> = owed.owed.iter().map(|(role, _)| *role).collect();
    assert_eq!(
        roles,
        [Role::Code, Role::Qa],
        "qa's whole-change scope moved"
    );
    let test_fix = |_: &str| vec!["tests/empty.rs".to_owned()];
    let owed = assess(&reads, B, selection(1, true), test_fix);
    let roles: Vec<_> = owed.owed.iter().map(|(role, _)| *role).collect();
    assert_eq!(roles, [Role::Code, Role::Tester, Role::Qa]);
    let docs_fix = |_: &str| vec!["docs/guide.md".to_owned()];
    reads[2].scope = &tests;
    let owed = assess(&reads, B, selection(1, true), docs_fix);
    let roles: Vec<_> = owed.owed.iter().map(|(role, _)| *role).collect();
    assert_eq!(roles, [Role::Code], "docs move no code or test judgement");
    reads.push(role("c2", Role::Code, B, true));
    assert!(assess(&reads, B, selection(1, true), docs_fix).holds());
}

#[test]
fn docs_and_code_paths_are_told_apart() {
    for docs in [
        "README.md",
        "docs/review.md",
        "./CHANGELOG",
        "notes/plan.rst",
        "LICENSE",
    ] {
        assert!(is_docs(docs), "{docs}");
    }
    for code in ["src/lib.rs", "Makefile", "docs.rs", "config/review.toml"] {
        assert!(!is_docs(code), "{code}");
    }
    assert!(touches_code(["README.md", "src/lib.rs"]));
    assert!(!touches_code(["README.md", "docs/a.md"]));
    assert_eq!(Role::parse("Code-Reviewer"), Some(Role::Code));
    assert_eq!(Role::parse("QA"), Some(Role::Qa));
}
