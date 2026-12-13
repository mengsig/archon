//! Deciding one finished stage group (ARCHITECTURE §6.4 step 2): did the
//! gate pass, and if not, what feedback goes back to the looped-to stage.

use archon_core::catalog::{Gate, StageKind};
use archon_core::run::{
    CLIP_MARKER, RecordRepair, StageOutcome, StageRun, StageState, Verdict, VerdictNote,
};

use crate::record::Refusal;
use crate::review::Evidence;
use crate::ship::ShipRecord;
use crate::spec::{Owed, Scenarios, StageSpec};

/// Feedback handed to a looped-to stage is capped so a verbose reviewer
/// cannot blow up the next agent's objective.
pub const MAX_FEEDBACK_CHARS: usize = 32_000;

/// How much of a final restatement is kept for the failure report.
const MAX_RESTATED_CHARS: usize = 8_000;
/// Introduces the result of a stage whose final restatement stands over it.
const FINISHED_OTHERWISE: &str =
    "It then finished with this result, which does not change that verdict:";

const SHIP_REFUSAL: &str = "the ship record archond delivers is not on record";
const REVIEW_REFUSAL: &str = archon_core::run::REVIEW_NOT_ON_RECORD;
/// A stage that forbids reviewers submitted a review record.
pub const BUILD_ONLY_REVIEW_REFUSAL: &str = "this stage takes no review: \
     remove the `review` object from `structured` and delegate no reviewer; use `adaptive` \
     for reviewed build work";
/// The headline a review-only lead's verdict other than pass fails its run with.
const REVIEW_VERDICT_REFUSAL: &str = "the review's verdict is";
/// Most characters of an unreadable verdict quoted in a gate's refusal.
const MAX_QUOTED_VERDICT_CHARS: usize = 160;

/// The refusal a failed run's `error` reports when the run failed only
/// because the gate refused the ship record or review a finished stage owes;
/// `None` for every other failure. The error is `stage `id` failed[..]: {headline}`.
pub fn record_refusal(error: &str) -> Option<&str> {
    let headline_block = error.split("\n\n").next().unwrap_or(error);
    [SHIP_REFUSAL, REVIEW_REFUSAL].iter().find_map(|marker| {
        let at = headline_block.find(marker)?;
        let prefix = &headline_block[..at];
        let is_stage_failure =
            prefix.starts_with("stage `") && prefix.contains("` failed") && prefix.ends_with(": ");
        is_stage_failure.then(|| headline_block[at..].trim())
    })
}

/// Whether `text` opens with a ship or review record refusal, as a stage
/// failure that the one automatic record repair may retry must.
pub fn opens_with_record_refusal(text: &str) -> bool {
    [SHIP_REFUSAL, REVIEW_REFUSAL]
        .iter()
        .any(|marker| text.starts_with(marker))
}

/// Whether `refusal`, as [`record_refusal`] gives it, refuses the ship
/// record rather than the review: the work and its review may well stand.
pub fn refuses_ship_record(refusal: &str) -> bool {
    refusal.starts_with(SHIP_REFUSAL)
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum GroupResult {
    /// Summary of the group: the completed members' summaries joined.
    Pass { summary: String },
    /// `headline` is one line; `report` details every failing member.
    Fail { headline: String, report: String },
    /// A completed stage handed in a broken delivery record: no `structured`
    /// object, or a review that names no reviewer. One repair turn may fix it.
    Unrecorded { headline: String, report: String },
    /// A strict stage's scenario list fell short: a product defect, which no
    /// loop back to an earlier stage can fix, so the run fails.
    Defect { headline: String, report: String },
}

/// Evaluate a stage group whose every slot is terminal. `members` holds the
/// latest stage run per slot, by fan index; `owed` as for `recorded`. The
/// order is fixed: a stated failure fails on its merits, whatever its gate
/// or record; then a broken record is `Unrecorded`, before the gate and
/// scenarios that would read it; then the gate, scenarios and record. An
/// outcome from before repair turns keeps the order that decided it then:
/// gate, scenarios, record, with no stated failure read.
pub(crate) fn evaluate(
    stage: &StageSpec,
    attempt: u32,
    members: &[&StageRun],
    owed: Owed,
) -> GroupResult {
    assert_eq!(members.len(), stage.fan_out as usize, "one member per slot");
    assert!(
        members.iter().all(|m| m.state.is_terminal()),
        "only finished groups are evaluated"
    );
    if let [member] = members
        && owed.review.is_some_and(|duty| duty.reviewers > 0)
        && member.stopped_review_handoff().is_some()
    {
        let StageState::Failed { error } = &member.state else {
            unreachable!("a handoff repair follows a reported stop")
        };
        return GroupResult::Unrecorded {
            headline: "the lead stopped before recording its verified review".into(),
            report: clip(error, MAX_FEEDBACK_CHARS),
        };
    }
    if !owed.has_record_gate()
        && owed.refuses_review
        && let Some(refusal) = forbidden_review(stage, members)
    {
        return refusal;
    }
    if owed.has_record_gate()
        && members.iter().all(|m| decided_since_repairs(m))
        && repairable(stage, members, owed)
        && let unrecorded @ GroupResult::Unrecorded { .. } = recorded(stage, attempt, members, owed)
    {
        return unrecorded;
    }
    let total = members.len();
    let passes = members.iter().filter(|m| member_passes(stage, m)).count();
    let ok = match stage.gate {
        Gate::None | Gate::AllPass => passes == total,
        Gate::Majority => passes * 2 > total,
        Gate::Any => passes >= 1,
    };
    if ok
        && stage.scenarios == Scenarios::Strict
        && let Some(defect) = scenario_defect(stage, attempt, members)
    {
        return defect;
    }
    if ok && owed.has_record_gate() {
        return recorded(stage, attempt, members, owed);
    }
    if ok {
        return GroupResult::Pass {
            summary: joined_summary(stage, members),
        };
    }
    failed_group(stage, attempt, members, passes)
}

fn forbidden_review(stage: &StageSpec, members: &[&StageRun]) -> Option<GroupResult> {
    assert!(stage.refuses_review());
    assert_eq!(members.len(), stage.fan_out as usize);
    // Check every slot even when the stage's ordinary gate needs only one pass.
    members
        .iter()
        .any(|m| reports_review(m.structured.as_ref()))
        .then(|| GroupResult::Fail {
            headline: BUILD_ONLY_REVIEW_REFUSAL.to_owned(),
            report: clip(&joined_summary(stage, members), MAX_FEEDBACK_CHARS),
        })
}

fn failed_group(
    stage: &StageSpec,
    attempt: u32,
    members: &[&StageRun],
    passes: usize,
) -> GroupResult {
    let total = members.len();
    assert!(passes < total, "a failed gate has non-passing members");
    assert!(members.iter().all(|m| m.state.is_terminal()));
    let headline = match stage.gate {
        Gate::None if stage.kind == StageKind::Team => team_headline(stage, members),
        Gate::None => format!(
            "{} of {total} did not pass: {}",
            total - passes,
            failure_counts(stage, members)
        ),
        gate => format!(
            "gate {} failed: {passes} of {total} passed: {}",
            gate_name(gate),
            failure_counts(stage, members)
        ),
    };
    let headline = match first_cause(stage, members) {
        Some(cause) => format!("{headline} ({cause})"),
        None => headline,
    };
    // Bold labels, not headings: feedback is embedded at any heading depth.
    let mut report = format!("**Stage `{}` attempt {attempt}: {headline}**\n", stage.id);
    for member in members.iter().filter(|m| !member_passes(stage, m)) {
        report.push('\n');
        report.push_str(&member_report(stage, member));
    }
    GroupResult::Fail {
        headline,
        report: clip(&report, MAX_FEEDBACK_CHARS),
    }
}

/// The longest cause a headline quotes; the report keeps the whole text.
const MAX_CAUSE_CHARS: usize = 200;

/// Why the first member that stopped without a verdict stopped, from the
/// first line of its error or cancel reason, so the headline says why.
fn first_cause(stage: &StageSpec, members: &[&StageRun]) -> Option<String> {
    let member = members
        .iter()
        .find(|m| !member_passes(stage, m) && m.state != StageState::Completed)?;
    assert!(
        member.state.is_terminal(),
        "only finished members are named"
    );
    let why = match &member.state {
        StageState::Failed { error } => error.clone(),
        StageState::Cancelled => member.summary.clone().unwrap_or_default(),
        StageState::TimedOut => format!("timed out after {}", ran_for(member)),
        StageState::Completed | StageState::Spawning | StageState::Running => return None,
    };
    let line = why.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut cause: String = line.chars().take(MAX_CAUSE_CHARS).collect();
    if cause.len() < line.len() {
        cause.push('…');
    }
    assert!(!cause.contains('\n'), "a headline stays one line");
    Some(match members.len() {
        1 => cause,
        _ => format!("{}: {cause}", slot_label(stage, member.fan_index)),
    })
}

fn failure_counts(stage: &StageSpec, members: &[&StageRun]) -> String {
    assert!(members.iter().all(|m| m.state.is_terminal()));
    let mut counts = [0usize; 4];
    for member in members.iter().filter(|m| !member_passes(stage, m)) {
        let index = match member.state {
            StageState::Failed { .. } => 0,
            StageState::Cancelled => 1,
            StageState::TimedOut => 2,
            StageState::Completed => 3,
            StageState::Spawning | StageState::Running => unreachable!("terminal members"),
        };
        counts[index] += 1;
    }
    assert!(
        counts.iter().sum::<usize>() > 0,
        "a failed gate has non-passing members"
    );
    counts
        .into_iter()
        .zip(["failed", "cancelled", "timed out", "failing verdict"])
        .filter(|(count, _)| *count > 0)
        .map(|(count, label)| format!("{count} {label}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The strict stage's scenario shortfall, when its passing member has one.
fn scenario_defect(stage: &StageSpec, attempt: u32, members: &[&StageRun]) -> Option<GroupResult> {
    let [member] = members else {
        panic!("validated: a strict scenario stage has one agent")
    };
    assert_eq!(member.state, StageState::Completed, "it passed its gate");
    let short = crate::scenarios::shortfall(member.structured.as_ref())?;
    let summary = member.summary.as_deref().unwrap_or_default().trim();
    let report = format!(
        "**Stage `{}` attempt {attempt}: {}**\n\n{}\n\n{summary}\n",
        stage.id, short.headline, short.detail
    );
    Some(GroupResult::Defect {
        headline: short.headline,
        report: clip(&report, MAX_FEEDBACK_CHARS),
    })
}

/// A stage that passed its gate passes only with what it owes on record: the
/// ship record archond delivers, and the review, whose line then ends its summary.
fn recorded(stage: &StageSpec, attempt: u32, members: &[&StageRun], owed: Owed) -> GroupResult {
    let [member] = members else {
        panic!("validated: one agent holds a pipeline's review or ship record")
    };
    assert_eq!(member.state, StageState::Completed, "it passed its gate");
    let summary = joined_summary(stage, members);
    let structured = member.structured.as_ref();
    // A review-only lead's findings are its verdict's reasons: its fail reports them
    // first, so a long summary cannot clip them away.
    let findings = match owed.review.is_some_and(|duty| duty.records_verdict) {
        true => findings_text(structured),
        false => String::new(),
    };
    let failed = |headline: String| {
        let opening = format!("**Stage `{}` attempt {attempt}: {headline}**", stage.id);
        let result = format!("{findings}\n{summary}\n");
        // A final restatement that stands is the verdict's reason: it comes first.
        let report = match member.restated_said() {
            Some(said) => format!(
                "{opening}\n\n{}\n\n{FINISHED_OTHERWISE}\n{result}",
                said.trim()
            ),
            None => format!("{opening}\n{result}"),
        };
        let report = clip(&report, MAX_FEEDBACK_CHARS);
        GroupResult::Fail { headline, report }
    };
    // A stated failure is refused on its merits, whatever its gate or record.
    if decided_since_repairs(member) && states_failure(member) {
        let mut headline = archon_core::run::STATED_FAILURE.to_owned();
        if owed.review.is_some_and(|duty| duty.reviewers > 0) {
            headline.push_str(" (review was owed)");
        }
        return failed(headline);
    }
    // A review-only lead's verdict is the run's: anything but pass never merges.
    if let Some(note) = unpassed_review(member, owed) {
        return failed(format!("{REVIEW_VERDICT_REFUSAL} {note}"));
    }
    let broken = repairable(stage, members, owed);
    let refused = |headline: String, unrecorded: bool| {
        let report = format!(
            "**Stage `{}` attempt {attempt}: {headline}**\n\n{summary}\n",
            stage.id
        );
        let report = clip(&report, MAX_FEEDBACK_CHARS);
        match unrecorded {
            true => GroupResult::Unrecorded { headline, report },
            false => GroupResult::Fail { headline, report },
        }
    };
    match read_records(owed, structured) {
        Ok(None) => GroupResult::Pass { summary },
        Ok(Some(Evidence::Unreviewed { note })) if summary.lines().any(|line| line == note) => {
            GroupResult::Pass { summary }
        }
        Ok(Some(evidence)) => GroupResult::Pass {
            summary: format!("{summary}\n\n{}", evidence.line()),
        },
        Err(Refusal {
            why: headline,
            remedy,
        }) => {
            // A repair that still hands in no valid ship record has none to loop on.
            let spent = member.record_repair == Some(RecordRepair::Spent);
            // A missing review or one owed final read gets the repair turn, not a failure.
            let loops = matches!(
                remedy,
                crate::Remedy::MissingReview | crate::Remedy::FinalReview
            );
            // Finished work whose record a rewrite alone answers is corrected, not lost.
            let rewrite = remedy == crate::Remedy::Rewrite
                && member.record_repair == Some(RecordRepair::Open);
            let unrecorded =
                broken || loops || rewrite || (spent && refuses_ship_record(&headline));
            refused(headline, unrecorded)
        }
    }
}

/// The gate's refusal of a result's records after the daemon verified them.
pub fn check_records(owed: Owed, structured: Option<&serde_json::Value>) -> Result<(), Refusal> {
    read_records(owed, structured).map(drop)
}

fn read_records(
    owed: Owed,
    structured: Option<&serde_json::Value>,
) -> Result<Option<Evidence>, Refusal> {
    if owed.refuses_review && reports_review(structured) {
        return Err(Refusal::new(
            BUILD_ONLY_REVIEW_REFUSAL,
            crate::Remedy::Rewrite,
        ));
    }
    if owed.ship_record {
        if crate::ship::no_change_reason(structured).is_some() {
            return Ok(None);
        }
        ShipRecord::read(structured).map_err(|why| why.under(SHIP_REFUSAL))?;
    }
    owed.review
        .map(|duty| Evidence::read(structured, duty).map_err(|why| why.under(REVIEW_REFUSAL)))
        .transpose()
}

fn reports_review(structured: Option<&serde_json::Value>) -> bool {
    structured.is_some_and(|s| s.get("review").is_some())
}

/// Why a review-only lead's recorded verdict is not a pass, worded from its
/// note; `None` for a pass, another stage, or a lead spawned before review-only plans.
fn unpassed_review(member: &StageRun, owed: Owed) -> Option<&'static str> {
    let records = owed.review.is_some_and(|duty| duty.records_verdict);
    if !records || member.only_reviews != Some(true) {
        return None;
    }
    let (verdict, note) = member.verdict_reading()?;
    assert!(
        note.is_none() || verdict == Verdict::Unknown,
        "a note explains only an unknown verdict"
    );
    match (verdict, note) {
        (Verdict::Pass, _) => None,
        (Verdict::Fail, _) => Some("fail"),
        (Verdict::Unknown, Some(VerdictNote::DisputedPass)) => {
            Some("a pass beside a blocking finding (counts as fail)")
        }
        (Verdict::Unknown, Some(VerdictNote::MissingVerdictLine)) => {
            Some("missing (counts as fail)")
        }
        (Verdict::Unknown, _) => Some("unreadable as pass or fail (counts as fail)"),
    }
}

/// Whether the one agent holding a record completed with a broken record.
/// [`recorded`] refuses a stated fail on its merits before any repair.
fn repairable(stage: &StageSpec, members: &[&StageRun], owed: Owed) -> bool {
    let [member] = members else {
        return false;
    };
    assert_eq!(stage.fan_out, 1, "one agent holds a record");
    member.state == StageState::Completed && broken_record(member.structured.as_ref(), owed)
}

/// Whether `member`'s outcome was recorded since stages have repair turns:
/// one from before is replayed by the rules that decided it then.
fn decided_since_repairs(member: &StageRun) -> bool {
    assert!(member.state.is_terminal(), "only an outcome is decided");
    member.record_repair.is_some()
}

/// Whether a reply of a stage that owes a record is decided as sent, unverified:
/// it states a failure or has no `structured`, neither of which the gate passes.
pub(crate) fn decided_as_sent(
    owed: Owed,
    summary: &str,
    structured: Option<&serde_json::Value>,
) -> bool {
    if !owed.has_record_gate() {
        return false;
    }
    structured.is_none() || StageOutcome::states_failure(summary, structured)
}

/// Whether `member` stated its failure anywhere, even beside a pass
/// elsewhere: in the reply as its agent sent it, or its persisted verdict.
fn states_failure(member: &StageRun) -> bool {
    let summary = member.summary.as_deref().unwrap_or_default();
    let stated = StageOutcome::states_failure(summary, member.structured.as_ref());
    stated || member.verdict == Some(Verdict::Fail)
}

/// Whether a completed stage's record is broken rather than refused on its
/// merits: it has no `structured` object, or its owed review names no reviewer.
fn broken_record(structured: Option<&serde_json::Value>, owed: Owed) -> bool {
    assert!(owed.has_record_gate(), "only an owing stage has a record");
    let Some(structured) = structured else {
        return true;
    };
    let reviews = owed.review.is_some_and(|duty| duty.reviewers > 0);
    reviews && crate::review::names_no_reviewer(structured)
}

/// Which roles of a team group did not complete, and how.
fn team_headline(stage: &StageSpec, members: &[&StageRun]) -> String {
    let outcomes: Vec<String> = members
        .iter()
        .filter(|m| m.state != StageState::Completed)
        .map(|m| role_outcome(stage, m))
        .collect();
    assert!(
        !outcomes.is_empty(),
        "a failed team group has a failed role"
    );
    outcomes.join(", ")
}

/// How one team role ended, e.g. "role `api` failed".
pub(crate) fn role_outcome(stage: &StageSpec, member: &StageRun) -> String {
    let role = stage
        .roles
        .get(member.fan_index as usize)
        .expect("validated: one role per team slot");
    let how = match &member.state {
        StageState::Completed => "completed",
        StageState::Failed { .. } => "failed",
        StageState::TimedOut => "timed out",
        StageState::Cancelled => "was cancelled",
        StageState::Spawning | StageState::Running => "is still running",
    };
    format!("role `{role}` {how}")
}

/// A slot passes when its agent completed and, for gated stages, its
/// verdict is `pass`. `unknown` counts as fail.
pub(crate) fn member_passes(stage: &StageSpec, member: &StageRun) -> bool {
    if member.state != StageState::Completed {
        return false;
    }
    stage.gate == Gate::None || verdict_of(member) == Verdict::Pass
}

/// The persisted verdict, else the one [`Verdict::extract`] reads from the
/// summary and structured result.
pub(crate) fn verdict_of(member: &StageRun) -> Verdict {
    member.verdict.unwrap_or_else(|| {
        Verdict::extract(
            member.summary.as_deref().unwrap_or_default(),
            member.structured.as_ref(),
        )
    })
}

pub(crate) fn gate_name(gate: Gate) -> &'static str {
    match gate {
        Gate::None => "none",
        Gate::AllPass => "all_pass",
        Gate::Majority => "majority",
        Gate::Any => "any",
    }
}

/// How a slot is named in summaries: its role on a team stage, else `#n`.
fn slot_label(stage: &StageSpec, fan_index: u32) -> String {
    match stage.roles.get(fan_index as usize) {
        Some(role) => format!("role {role}"),
        None => format!("#{}", fan_index + 1),
    }
}

/// Completed members' summaries; fan-out slots are labelled `[#n]`, team
/// slots `[role <name>]`.
pub(crate) fn joined_summary(stage: &StageSpec, members: &[&StageRun]) -> String {
    let completed: Vec<&StageRun> = members
        .iter()
        .copied()
        .filter(|m| m.state == StageState::Completed)
        .collect();
    let text = |m: &StageRun| m.summary.as_deref().unwrap_or_default().trim().to_owned();
    if members.len() == 1 {
        return completed.first().map(|m| text(m)).unwrap_or_default();
    }
    completed
        .iter()
        .map(|m| format!("[{}] {}", slot_label(stage, m.fan_index), text(m)))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn member_report(stage: &StageSpec, member: &StageRun) -> String {
    let label = format!("**`{}` {}", stage.id, slot_label(stage, member.fan_index));
    let summary = member.summary.as_deref().unwrap_or_default().trim();
    match &member.state {
        StageState::Completed => {
            let verdict = match (restated_over(member), verdict_of(member)) {
                (Some(restated), _) => restated.to_owned(),
                (None, Verdict::Fail) => "fail".to_owned(),
                (None, _) => unreadable_verdict(member),
            };
            let findings = findings_text(member.structured.as_ref());
            let result = format!("{summary}\n{findings}");
            match member.restated_said() {
                Some(said) => format!(
                    "{label}: verdict {verdict}**\n\n{}\n\n{FINISHED_OTHERWISE}\n\n{result}",
                    said.trim()
                ),
                None => format!("{label}: verdict {verdict}**\n\n{result}"),
            }
        }
        StageState::Failed { error } => format!("{label}: failed**\n\n{}\n", error.trim()),
        StageState::TimedOut => format!("{label}: timed out after {}**\n", ran_for(member)),
        StageState::Cancelled if summary.is_empty() => {
            format!("{label}: cancelled before it finished**\n")
        }
        StageState::Cancelled => format!("{label}: cancelled before it finished**\n\n{summary}\n"),
        StageState::Spawning | StageState::Running => {
            unreachable!("evaluate() asserts every member is terminal")
        }
    }
}

/// The verdict of a member whose final restatement (`submit_verdict`) stands
/// over a result that reads otherwise; `None` when its result reads as recorded.
fn restated_over(member: &StageRun) -> Option<&'static str> {
    let stands = member.restated_over()?;
    assert_ne!(stands.verdict, Verdict::Pass, "only a non-pass stands");
    Some(match stands.verdict {
        Verdict::Fail => "fail, as it restated before completing (final)",
        _ => "unreadable as pass or fail, as it restated before completing (final; counts as fail)",
    })
}

/// A submission's summary and findings as a failure report shows them, each
/// clipped: what `submit_verdict` keeps of a final restatement that is no pass.
pub fn submission_text(summary: &str, structured: Option<&serde_json::Value>) -> String {
    // Half each, less the line that joins them and the note a cut part ends with.
    let share = (MAX_RESTATED_CHARS - 1) / 2 - CLIP_MARKER.chars().count();
    let summary = clip(summary.trim(), share);
    let findings = clip(&findings_text(structured), share);
    let text = format!("{summary}\n{findings}").trim_end().to_owned();
    assert!(
        text.chars().count() <= MAX_RESTATED_CHARS,
        "the kept text is bounded"
    );
    text
}

/// Why a completed member's verdict counts as fail, quoting what it said:
/// a pass beside a blocking finding, or words that read as no verdict.
fn unreadable_verdict(member: &StageRun) -> String {
    let summary = member.summary.as_deref().unwrap_or_default();
    let Some(said) = Verdict::stated(summary, member.structured.as_ref()) else {
        return "missing (counts as fail)".to_owned();
    };
    let quoted: String = said.chars().take(MAX_QUOTED_VERDICT_CHARS).collect();
    let structured = member.structured.as_ref();
    let worded = structured.and_then(Verdict::as_worded);
    let worded_pass = worded.or_else(|| Verdict::from_summary(summary)) == Some(Verdict::Pass);
    if worded_pass && structured.is_some_and(Verdict::lists_blocking) {
        return format!("{quoted:?} beside a blocking finding (counts as fail)");
    }
    format!("{quoted:?} unreadable as pass or fail (counts as fail)")
}

/// How long the member ran, from its own record: the deadline it had may be
/// an item's override, not the pipeline's `timeout_minutes`.
fn ran_for(member: &StageRun) -> String {
    match member.finished_at {
        Some(end) => match (end - member.started_at).num_minutes() {
            1 => "1 minute".to_owned(),
            minutes => format!("{minutes} minutes"),
        },
        None => "its deadline".to_owned(),
    }
}

/// `structured.findings` as a Markdown list; tolerant of missing fields
/// because agents write it by hand.
fn findings_text(structured: Option<&serde_json::Value>) -> String {
    let Some(findings) = structured
        .and_then(|s| s.get("findings"))
        .and_then(|f| f.as_array())
        .filter(|f| !f.is_empty())
    else {
        return String::new();
    };
    let field = |f: &serde_json::Value, key: &str| {
        f.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let mut out = String::from("\nFindings:\n");
    for finding in findings {
        let severity = field(finding, "severity");
        let path = field(finding, "path");
        let mut line = format!("- [{}] {}", or_dash(&severity), field(finding, "title"));
        if !path.is_empty() {
            line.push_str(&format!(" ({path})"));
        }
        out.push_str(&line);
        out.push('\n');
        let detail = field(finding, "detail");
        if !detail.is_empty() {
            out.push_str(&format!("  {}\n", detail.replace('\n', "\n  ")));
        }
    }
    out
}

fn or_dash(text: &str) -> &str {
    if text.is_empty() { "-" } else { text }
}

pub(crate) use archon_core::run::clip;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Remedy;

    /// `direct` only builds: its ship record passes alone, and one that also
    /// carries a `review` object is refused with a rewrite pointing at adaptive.
    #[test]
    fn a_build_only_record_with_a_review_is_refused() {
        let spec = crate::Catalog::builtin().get("direct").unwrap().clone();
        let owed = spec.owed(&spec.file.stages[0]);
        assert!(owed.refuses_review && owed.ship_record && owed.review.is_none());
        let id = "0123456789abcdef0123456789abcdef01234567";
        let mut record = serde_json::json!({"commit": id, "tree": id,
            "pr": {"title": "t", "summary": "s", "body": "b"}});
        check_records(owed, Some(&record)).expect("a ship record alone passes");
        record["review"] = serde_json::json!({"verdict": "pass", "reviewers": ["agt_x"]});
        let refused = check_records(owed, Some(&record)).expect_err("no review is held");
        assert_eq!(refused.remedy, Remedy::Rewrite);
        assert!(refused.why.contains("`adaptive`"), "{}", refused.why);
        let adaptive = crate::Catalog::builtin().get("adaptive").unwrap().clone();
        assert!(!adaptive.owed(&adaptive.file.stages[0]).refuses_review);
    }

    #[test]
    fn only_a_record_written_wrong_is_a_rewrite_to_answer() {
        let owed = Owed {
            ship_record: true,
            review: Some(crate::spec::ReviewDuty {
                explicit_verdict: false,
                role_based: false,
                reviewers: 1,
                may_skip: false,
                records_verdict: false,
            }),
            refuses_review: false,
        };
        let id = "0123456789abcdef0123456789abcdef01234567";
        let record = |review: serde_json::Value| {
            serde_json::json!({"commit": id, "tree": id,
                "pr": {"title": "t", "body": "b"}, "review": review})
        };
        let refused = |structured: Option<&serde_json::Value>| {
            check_records(owed, structured).expect_err("not a record that holds")
        };
        let pass = |more: serde_json::Value| {
            let mut review = serde_json::json!({"verdict": "pass"});
            let more = more.as_object().expect("an object").clone();
            review.as_object_mut().expect("an object").extend(more);
            review
        };
        for (review, words, remedy) in [
            (
                serde_json::Value::Null,
                "`review.verdict` is missing",
                Remedy::Rewrite,
            ),
            (
                serde_json::json!({"verdict": "ok?"}),
                "`review.verdict` is",
                Remedy::Rewrite,
            ),
            (
                serde_json::json!({"verdict": "skipped"}),
                "\"skipped\"",
                Remedy::Work,
            ),
            (
                serde_json::json!({"verdict": "skipped", "reason": "a typo"}),
                "\"skipped\"",
                Remedy::Work,
            ),
            (
                serde_json::json!({"verdict": "fail"}),
                "is `fail`",
                Remedy::Work,
            ),
            (pass(serde_json::json!({})), "not checked", Remedy::Work),
            (
                pass(serde_json::json!({"unverified": "it names no one",
                    "unverified_rewritable": true})),
                "it names no one",
                Remedy::Rewrite,
            ),
            (
                pass(serde_json::json!({"unverified": "agt_a failed it"})),
                "agt_a failed it",
                Remedy::Work,
            ),
        ] {
            let refusal = refused(Some(&record(review)));
            let why = &refusal.why;
            assert!(why.starts_with(REVIEW_REFUSAL), "{why}");
            assert!(why.contains(words) && why.contains(". Expected: "), "{why}");
            assert_eq!(refusal.remedy, remedy, "{why}");
        }
        let none = refused(None);
        assert!(none.why.starts_with(SHIP_REFUSAL), "{}", none.why);
        assert_eq!(none.remedy, Remedy::Rewrite);
        let skippable = Owed {
            review: owed.review.map(|duty| crate::spec::ReviewDuty {
                may_skip: true,
                ..duty
            }),
            ..owed
        };
        let unsaid = record(serde_json::json!({"verdict": "skipped"}));
        let unsaid = check_records(skippable, Some(&unsaid)).expect_err("no reason");
        assert!(unsaid.why.contains("`review.reason`"), "{}", unsaid.why);
        assert_eq!(unsaid.remedy, Remedy::Rewrite);
        let nothing = serde_json::json!({"no_change": {"reason": "already done"}});
        assert_eq!(check_records(owed, Some(&nothing)), Ok(()));
    }

    #[test]
    fn record_refusal_names_only_record_refusals() {
        let review =
            format!("stage `implement` failed: {REVIEW_REFUSAL}: no review object\n\nreport");
        assert_eq!(
            record_refusal(&review),
            Some("the review this pipeline declares is not on record: no review object")
        );
        assert!(!refuses_ship_record(record_refusal(&review).unwrap()));
        let ship = format!("stage `a` failed after 2 of 2 fix loop(s): {SHIP_REFUSAL}: bad tree");
        assert!(record_refusal(&ship).unwrap().ends_with("bad tree"));
        assert!(refuses_ship_record(record_refusal(&ship).unwrap()));
        assert_eq!(
            record_refusal("stage `a` failed: 1 of 1 agent(s) did not complete"),
            None
        );
        let quoted =
            format!("stage `a` failed: gate any failed: the agent wrote \"{REVIEW_REFUSAL}\"");
        assert_eq!(record_refusal(&quoted), None);
    }

    #[test]
    fn clip_keeps_short_text_and_cuts_on_char_boundaries() {
        assert_eq!(clip("abc", 3), "abc");
        let cut = clip("ééé", 2);
        assert!(cut.starts_with("éé\n"), "{cut}");
        assert!(cut.ends_with("[… truncated by Archon]"));
    }

    /// Neither part can push the other out, and the notes of both cuts fit.
    #[test]
    fn a_kept_submission_stays_within_its_bound_with_both_parts_cut() {
        let long = "s".repeat(MAX_RESTATED_CHARS);
        let structured = serde_json::json!({"findings": [
            {"severity": "high", "title": "no display", "detail": "d".repeat(MAX_RESTATED_CHARS)}
        ]});
        let kept = submission_text(&format!("  {long}"), Some(&structured));
        assert_eq!(kept.chars().count(), MAX_RESTATED_CHARS - 1, "the bound");
        let (summary, findings) = kept
            .split_once(&format!("{CLIP_MARKER}\n"))
            .expect("a cut summary, then the findings");
        assert!(long.starts_with(summary) && !summary.is_empty());
        assert!(
            findings.contains("- [high] no display\n  ddd"),
            "the finding"
        );
        assert!(findings.ends_with(CLIP_MARKER), "the findings are cut too");
        assert_eq!(findings.chars().count(), summary.chars().count() + 25);
        assert_eq!(submission_text(" Ran it.\n", None), "Ran it.");
    }

    #[test]
    fn findings_render_with_missing_fields() {
        let structured = serde_json::json!({"findings": [
            {"severity": "high", "title": "off by one", "path": "src/a.rs:3", "detail": "loop\nends early"},
            {"title": "nit"}
        ]});
        let text = findings_text(Some(&structured));
        assert!(text.contains("- [high] off by one (src/a.rs:3)"), "{text}");
        assert!(text.contains("  loop\n  ends early"), "{text}");
        assert!(text.contains("- [-] nit"), "{text}");
        assert_eq!(findings_text(None), "");
    }

    /// A completed review slot that returned `summary` and `structured`.
    fn completed(summary: &str, structured: serde_json::Value) -> StageRun {
        serde_json::from_value(serde_json::json!({
            "id": "stg_01M58B56K8HTQT169S0FYFQWDP",
            "run": "prun_01M58B56J7J5HAT01706PQRAVW",
            "stage_id": "review", "kind": "review", "attempt": 1, "fan_index": 0,
            "choice": {"model": {"provider": "claude-code", "model": "claude-sonnet-5-5"}, "effort": "medium"},
            "infrastructure_failure": false, "host_context": "full",
            "state": {"state": "completed"}, "cost_usd": 0.0,
            "started_at": "2026-10-18T20:27:24Z", "finished_at": "2026-10-18T20:57:24Z",
            "summary": summary, "structured": structured
        }))
        .unwrap()
    }

    #[test]
    fn a_fail_word_fails_the_gate_and_only_a_pass_is_named_beside_its_blocker() {
        let blocking = serde_json::json!([{"title": "data loss", "blocking": true}]);
        let said = |word: &str| serde_json::json!({"verdict": word, "findings": blocking});
        let rejected = completed("Reviewed.", said("changes_requested"));
        assert_eq!(verdict_of(&rejected), Verdict::Fail);
        let line = completed(
            "VERDICT: needs work",
            serde_json::json!({"findings": blocking}),
        );
        assert_eq!(verdict_of(&line), Verdict::Fail);

        let passed = completed("Reviewed.", said("approved"));
        assert_eq!(verdict_of(&passed), Verdict::Unknown);
        let why = unreadable_verdict(&passed);
        assert_eq!(
            why,
            "\"approved\" beside a blocking finding (counts as fail)"
        );
        let lined = completed("VERDICT: PASS", serde_json::json!({"findings": blocking}));
        assert!(unreadable_verdict(&lined).contains("beside a blocking finding"));

        let unclear = completed("Reviewed.", said("maybe"));
        assert_eq!(verdict_of(&unclear), Verdict::Unknown);
        let why = unreadable_verdict(&unclear);
        assert_eq!(why, "\"maybe\" unreadable as pass or fail (counts as fail)");
    }

    #[test]
    fn timed_out_report_names_the_time_the_stage_ran_not_the_pipeline_default() {
        let member: StageRun = serde_json::from_value(serde_json::json!({
            "id": "stg_01M58B56K8HTQT169S0FYFQWDP",
            "run": "prun_01M58B56J7J5HAT01706PQRAVW",
            "stage_id": "implement", "kind": "work", "attempt": 1, "fan_index": 0,
            "choice": {"model": {"provider": "claude-code", "model": "claude-sonnet-5-5"}, "effort": "medium"},
            "infrastructure_failure": false, "host_context": "full",
            "state": {"state": "timed_out"}, "cost_usd": 0.0,
            "started_at": "2026-10-18T20:27:24Z", "finished_at": "2026-10-18T22:57:24Z"
        }))
        .unwrap();
        assert_eq!(ran_for(&member), "150 minutes");
        let mut short = member.clone();
        short.finished_at = Some("2026-10-18T20:28:54Z".parse().unwrap());
        assert_eq!(ran_for(&short), "1 minute");
    }
}
