use super::*;

fn unmet() -> Assessment {
    Assessment {
        gaps: vec!["the change touches code: a `code` reviewer is owed".into()],
        owed: vec![(Role::Tester, "it blocked an earlier head".into())],
    }
}

fn spent() -> budget::Budget {
    let heads = (0..3).map(|n| format!("{n:040}")).collect();
    budget::Budget {
        heads,
        spawns: Default::default(),
    }
}

fn empty_cap() -> CapFindings {
    CapFindings {
        before_cap: false,
        blockers: Vec::new(),
        follow_ups: Vec::new(),
        fix_round: false,
    }
}

#[test]
fn an_unmet_assessment_refuses_a_pass_before_the_budget_is_spent() {
    let mut found: Result<(), Refusal> = Ok(());
    let mut cap = empty_cap();
    hold(&unmet(), None, &mut found, &mut cap);
    let refusal = found.expect_err("an unmet review never passes");
    assert!(
        refusal.why.starts_with("The roles review is incomplete"),
        "{}",
        refusal.why
    );
    assert!(
        refusal.why.contains("role tester must re-check"),
        "{}",
        refusal.why
    );
    assert!(cap.blockers.is_empty(), "uncapped, nothing is drafted");

    let mut found: Result<(), Refusal> = Ok(());
    let met = Assessment {
        gaps: Vec::new(),
        owed: Vec::new(),
    };
    hold(&met, None, &mut found, &mut cap);
    assert!(found.is_ok(), "a met assessment keeps the pass");
}

#[test]
fn a_capped_review_lists_what_is_unmet_as_draft_blockers_once() {
    let budget = spent();
    let mut found: Result<(), Refusal> = Ok(());
    let mut cap = empty_cap();
    hold(&unmet(), Some(&budget), &mut found, &mut cap);
    hold(&unmet(), Some(&budget), &mut found, &mut cap);
    assert!(
        found.is_ok(),
        "the draft, not a refusal, carries a capped gap"
    );
    assert_eq!(cap.blockers.len(), 2, "{:?}", cap.blockers);
    assert!(cap.blockers.iter().all(|b| b.starts_with("role-review: ")));
}

#[test]
fn a_spent_budget_with_a_refused_pass_and_no_blocker_still_drafts() {
    let budget = spent();
    let met = Assessment {
        gaps: Vec::new(),
        owed: Vec::new(),
    };
    let mut found: Result<(), Refusal> = Err(Refusal::new("unresolved", Remedy::FinalReview));
    let mut cap = empty_cap();
    hold(&met, Some(&budget), &mut found, &mut cap);
    assert_eq!(cap.blockers.len(), 1, "{:?}", cap.blockers);
    assert!(cap.blockers[0].starts_with("review-budget: The item's review budget is spent"));
    assert!(draft_note(&budget).contains("3 reviewed heads"));
}
