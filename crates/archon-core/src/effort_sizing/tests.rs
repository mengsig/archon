use super::*;

fn tags(named: &[&str]) -> Vec<String> {
    named.iter().map(|tag| (*tag).to_owned()).collect()
}

fn risk(title: &str, named: &[&str], review: ReviewLevel, size: Option<DiffSize>) -> ItemRisk {
    let tags = tags(named);
    classify(RiskInput {
        title,
        brief: "",
        tags: &tags,
        review,
        size,
    })
}

fn class(title: &str, named: &[&str], review: ReviewLevel, size: Option<DiffSize>) -> RiskClass {
    risk(title, named, review, size).class
}

fn sized(base: Effort, risk: &ItemRisk, cap: Effort, model: &str) -> SizedEffort {
    let facts = StageFacts::new(base, StageKind::Work, false);
    let model: ModelRef = model.parse().unwrap();
    size_effort(facts, (risk, ReviewLevel::Standard), cap, &model)
}

const CLAUDE: &str = "claude-code/claude-opus-5-5";

#[test]
fn the_class_follows_the_recorded_effort_policy() {
    use ReviewLevel::{Standard, Strict};
    for (title, tags, review, size, expected) in [
        ("Add a button", &[][..], Standard, None, RiskClass::Ordinary),
        (
            "docs: fix a typo",
            &[],
            Standard,
            None,
            RiskClass::Mechanical,
        ),
        (
            "Tidy",
            &["changelog"],
            Standard,
            None,
            RiskClass::Mechanical,
        ),
        ("Add a button", &[], Strict, None, RiskClass::Elevated),
        (
            "Fix the checkout",
            &[],
            Standard,
            Some(DiffSize::Large),
            RiskClass::Ordinary,
        ),
        (
            "Prevent reads across accounts",
            &[ELEVATED_TAG],
            Standard,
            None,
            RiskClass::Elevated,
        ),
        (
            "Prevent reads across accounts",
            &[ELEVATED_TAG, "RISK:CRITICAL"],
            Strict,
            None,
            RiskClass::Critical,
        ),
    ] {
        assert_eq!(class(title, tags, review, size), expected, "{title}");
    }
}

#[test]
fn risk_words_are_inspection_cues_even_for_large_or_strict_items() {
    let classify_change = |title, brief, tags, review, size| {
        classify(RiskInput {
            title,
            brief,
            tags,
            review,
            size,
        })
    };
    let title = "Update the security banner";
    let brief = "Update the text displayed after the migration.";
    let large = Some(DiffSize::Large);
    let harmless = classify_change(title, brief, &[], ReviewLevel::Standard, large);
    assert_eq!(harmless.class, RiskClass::Ordinary);
    assert_eq!(
        harmless.signals,
        ["domain:migration", "domain:security", "size:large"]
    );
    assert_eq!(
        sized(Effort::Medium, &harmless, Effort::XHigh, CLAUDE).effort,
        Effort::Medium
    );
    let strict = classify_change(title, brief, &[], ReviewLevel::Strict, large);
    assert_eq!(strict.class, RiskClass::Elevated);
    assert_eq!(
        sized(Effort::Medium, &strict, Effort::XHigh, CLAUDE).effort,
        Effort::High
    );
    let critical = tags(&[CRITICAL_TAG]);
    let loss = classify_change(
        "Backfill account owners",
        "A wrong mapping could expose one customer's records to another.",
        &critical,
        ReviewLevel::Standard,
        None,
    );
    assert_eq!(loss.class, RiskClass::Critical);
    assert_eq!(loss.signals, [CRITICAL_TAG]);
    assert_eq!(
        sized(Effort::Medium, &loss, Effort::XHigh, CLAUDE).effort,
        Effort::XHigh
    );
}

#[test]
fn scope_words_and_tags_keep_mechanical_work_at_low_effort() {
    let label = risk(
        "docs: describe the public API",
        &["release"],
        ReviewLevel::Standard,
        None,
    );
    assert_eq!(label.class, RiskClass::Mechanical);
    assert_eq!(label.signals, ["scope:release", "mechanical"]);
    assert_eq!(
        sized(Effort::High, &label, Effort::XHigh, CLAUDE).effort,
        Effort::Low
    );
    let notes = risk("docs: release notes", &[], ReviewLevel::Standard, None);
    assert_eq!(notes.class, RiskClass::Mechanical);
    assert_eq!(notes.signals, ["mechanical"]);
}

#[test]
fn a_small_ordinary_item_says_so_and_the_tag_names_the_size() {
    let small = risk(
        "Add a button",
        &[],
        ReviewLevel::Standard,
        Some(DiffSize::Small),
    );
    assert_eq!(small.signals, ["size:small"]);
    assert_eq!(
        tagged_size(&tags(&["x", "diff:large"])),
        Some(DiffSize::Large)
    );
    assert_eq!(tagged_size(&tags(&["diff:small"])), Some(DiffSize::Small));
    assert_eq!(tagged_size(&tags(&["large"])), None);
}

/// The design's table: one row per stage default, one column per class.
#[test]
fn the_effort_follows_the_class_table_for_each_stage_default() {
    use ReviewLevel::{Standard, Strict};
    let small = Some(DiffSize::Small);
    let large = Some(DiffSize::Large);
    let columns = [
        risk("docs: tidy", &[], Standard, None),
        risk("Add a button", &[], Standard, small),
        risk("Add a button", &[], Standard, None),
        risk("Add a button", &[], Strict, None),
        risk("Add a button", &[], Standard, large),
        risk("Fix the mutex", &[ELEVATED_TAG], Standard, None),
        risk("Fix the mutex", &[], Strict, None),
        risk("Fix the mutex", &[], Standard, large),
        risk("Fix the mutex", &[CRITICAL_TAG], Standard, None),
    ];
    use Effort::{High, Low, Medium, XHigh};
    let rows = [
        (
            Medium,
            [Low, Medium, Medium, High, Medium, High, High, Medium, XHigh],
        ),
        (High, [Low, High, High, High, High, High, High, High, XHigh]),
    ];
    for (base, efforts) in rows {
        for (risk, effort) in columns.iter().zip(efforts) {
            let got = sized(base, risk, XHigh, CLAUDE);
            assert_eq!(
                got.effort, effort,
                "{base} default, {risk:?}: {}",
                got.reason
            );
            assert!(
                got.reason
                    .starts_with(&format!("sizer: {} -> ", risk.class))
            );
        }
    }
}

#[test]
fn a_cap_lowers_the_target_and_the_reason_says_so() {
    let critical = risk(
        "Fix the mutex",
        &["risk:critical"],
        ReviewLevel::Standard,
        None,
    );
    let open = sized(Effort::Medium, &critical, Effort::XHigh, CLAUDE);
    assert_eq!(
        (open.effort, open.reason.as_str()),
        (Effort::XHigh, "sizer: critical -> x_high")
    );
    let capped = sized(Effort::Medium, &critical, Effort::High, CLAUDE);
    assert_eq!(capped.effort, Effort::High);
    let why = "sizer: critical -> x_high; capped at high; consider a stronger tier";
    assert_eq!(capped.reason, why);
    assert_eq!(sizer_cap(Some(Effort::High), Effort::XHigh), Effort::High);
    assert_eq!(sizer_cap(Some(Effort::XHigh), Effort::High), Effort::High);
    assert_eq!(sizer_cap(None, Effort::High), Effort::High);
    assert_eq!(sizer_cap(Some(Effort::Max), Effort::XHigh), Effort::XHigh);
}

/// `x_high` is planned only on the engines that honour it.
#[test]
fn an_engine_that_does_not_honour_x_high_gets_high_with_the_reason() {
    let critical = risk("x", &["risk:critical"], ReviewLevel::Standard, None);
    for engine in [CLAUDE, "codex/gpt-6.2-sol"] {
        assert_eq!(
            sized(Effort::Medium, &critical, Effort::XHigh, engine).effort,
            Effort::XHigh
        );
    }
    let other = sized(
        Effort::Medium,
        &critical,
        Effort::XHigh,
        "openrouter/some-model",
    );
    assert_eq!(other.effort, Effort::High);
    let why = "sizer: critical -> x_high; openrouter runs no more than high, so high";
    assert_eq!(other.reason, why);
    let elevated = risk(
        "Fix the mutex",
        &[ELEVATED_TAG],
        ReviewLevel::Standard,
        None,
    );
    let unchanged = sized(
        Effort::Medium,
        &elevated,
        Effort::XHigh,
        "openrouter/some-model",
    );
    assert_eq!(unchanged.reason, "sizer: elevated -> high");
}

/// The table's parenthesis: a check of mechanical work under a strict review
/// thinks at medium. The classifier never pairs the two; the rule holds anyway.
#[test]
fn a_check_of_mechanical_work_under_a_strict_review_gets_medium() {
    let mechanical = ItemRisk {
        class: RiskClass::Mechanical,
        signals: vec!["mechanical".to_owned()],
    };
    let model: ModelRef = CLAUDE.parse().unwrap();
    let effort = |kind, reviewers, review| {
        let facts = StageFacts::new(Effort::High, kind, reviewers);
        size_effort(facts, (&mechanical, review), Effort::XHigh, &model).effort
    };
    use ReviewLevel::{Standard, Strict};
    assert_eq!(effort(StageKind::Review, false, Strict), Effort::Medium);
    assert_eq!(effort(StageKind::Test, false, Strict), Effort::Medium);
    assert_eq!(effort(StageKind::Work, true, Strict), Effort::Medium);
    assert_eq!(effort(StageKind::Work, false, Strict), Effort::Low);
    assert_eq!(effort(StageKind::Review, false, Standard), Effort::Low);
}

#[test]
fn a_small_diff_lowers_nothing() {
    let small = risk(
        "Add a button",
        &[],
        ReviewLevel::Standard,
        Some(DiffSize::Small),
    );
    for base in [Effort::Low, Effort::Medium, Effort::High] {
        assert_eq!(sized(base, &small, Effort::XHigh, CLAUDE).effort, base);
    }
}

#[test]
fn without_the_opt_in_no_class_goes_above_the_stage_default() {
    let classes = [
        risk("docs: tidy", &[], ReviewLevel::Standard, None),
        risk("Add a button", &[], ReviewLevel::Standard, None),
        risk("Add a button", &[], ReviewLevel::Strict, None),
        risk("Fix the mutex", &[CRITICAL_TAG], ReviewLevel::Strict, None),
    ];
    for base in [Effort::Low, Effort::Medium, Effort::High] {
        for risk in &classes {
            let cap = key_cap(Effort::XHigh, false, base);
            let got = sized(base, risk, cap, CLAUDE).effort;
            assert!(got <= base, "{base} default, {risk:?}: {got}");
        }
    }
    let docs = &classes[0];
    assert_eq!(
        sized(
            Effort::High,
            docs,
            key_cap(Effort::XHigh, false, Effort::High),
            CLAUDE
        )
        .effort,
        Effort::Low
    );
}

#[test]
fn a_critical_item_keeps_a_max_default_and_the_opt_in_reaches_the_cap() {
    let critical = risk("Fix the mutex", &[CRITICAL_TAG], ReviewLevel::Strict, None);
    let kept = key_cap(Effort::Max, false, Effort::Max);
    assert_eq!(
        sized(Effort::Max, &critical, kept, CLAUDE).effort,
        Effort::Max
    );
}

#[test]
fn the_opt_in_lets_a_critical_default_reach_the_cap() {
    let critical = risk("Fix the mutex", &[CRITICAL_TAG], ReviewLevel::Strict, None);
    let off = key_cap(Effort::XHigh, false, Effort::Medium);
    let on = key_cap(Effort::XHigh, true, Effort::Medium);
    assert_eq!(
        sized(Effort::Medium, &critical, off, CLAUDE).effort,
        Effort::Medium
    );
    assert_eq!(
        sized(Effort::Medium, &critical, on, CLAUDE).effort,
        Effort::XHigh
    );
}
