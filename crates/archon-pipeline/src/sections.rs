//! Sections appended to a rendered stage prompt: what the autonomy knobs add
//! (ARCHITECTURE §18.1, §18.3) and the hand-off from earlier stages (§6.5).
//! They are appended after rendering, so a stage summary is never parsed as
//! a template.

use std::collections::BTreeMap;

use archon_core::catalog::StageKind;
use archon_core::run::{GateSubject, StageOutcome};

use crate::autonomy;
use crate::contract::SHIP_RECORD_JSON;
use crate::gate;
use crate::spec::{Owed, PipelineSpec, StageSpec};
use crate::template;

/// What stands in for the summary of a stage a steer passed over.
pub(crate) const SKIPPED_SUMMARY: &str = "(This stage was skipped by a steer and left no result.)";

/// A header for displaying worker feedback. Scheduling uses structured slots.
pub(crate) const REDISPATCH_PREFIX: &str = "REDISPATCH:";

/// What a planned team's worker is told when the integrator failed without it.
const NO_TASK_SENT_BACK: &str = "The integrator failed without sending a task back \
     (no `REDISPATCH:` line), so no task is yours to redo: change nothing and \
     complete at once, saying so.";

/// One stage's share of a hand-off, and the whole of it, in characters.
pub(crate) const HANDOFF_STAGE_CHARS: usize = 1_200;
pub(crate) const HANDOFF_TOTAL_CHARS: usize = 4_000;

/// What a kept agent is told to fix its own work: the findings and how to hand
/// in, a new ship record (§8.7) included when it owes one.
pub(crate) fn resume_message(
    stage: &StageSpec,
    attempt: u32,
    feedback: &str,
    owed: Owed,
) -> String {
    let feedback = feedback.trim();
    assert!(!feedback.is_empty(), "an agent is resumed with findings");
    assert!(attempt > 1, "the first attempt has nothing to resume");
    assert!(owed.review.is_none(), "the review's holder is never kept");
    if stage.kind == StageKind::Design {
        return design_resume_message(stage, attempt, feedback);
    }
    let record = match owed.ship_record {
        true => format!(
            " End that message with the ship record of the commit you leave, read after \
             your last commit, as its last fenced block; Archon ships exactly that commit \
             and tree:\n\n{SHIP_RECORD_JSON}\n"
        ),
        false => " ".to_owned(),
    };
    format!(
        "Archon stage `{id}`, attempt {attempt}: your work on this task did not pass. Fix it in \
         the same workspace and on the same branch; what you already learned still holds, so \
         do not start over.\n\n\
         ## Feedback to address\n\n{feedback}\n\n\
         ## Finishing\n\n\
         Your task is already recorded, so do not call `complete_task` or `fail_task` again. \
         When the fix is committed and verified, end your turn with a final message that is \
         your summary: what you changed and where, how you verified it, and what is left.\
         {record}If you cannot fix it, start that message with `FAILED:` and say what stops \
         you, with `{blocked}` when only the operator can unblock it, or with `{escalate}` \
         when the task needs another pipeline. Do not wait for a reply.\n",
        id = stage.id,
        blocked = StageOutcome::BLOCKED_PREFIX,
        escalate = StageOutcome::ESCALATE_PREFIX,
    )
}

/// A kept design agent resumed after the operator asked for changes. The
/// fix-and-end-your-turn message of other stages would have it commit the
/// feedback outside any note and end its turn without a Finish, which Archon
/// refuses: the request comes to it as the new session's first note instead.
fn design_resume_message(stage: &StageSpec, attempt: u32, feedback: &str) -> String {
    format!(
        "Archon stage `{id}`, attempt {attempt}: a new live design session; what you already \
         learned still holds.\n\n\
         ## Feedback on the previous session (for context)\n\n{feedback}\n\n\
         ## What to do\n\n\
         1. From the run worktree, start the preview stack again if needed (`design_recipe` has \
         what worked), each long-running process in its own process group with `setsid`. Record \
         each actual PID in `.archon/services/<name>.pid` before calling `design_preview` with its \
         URL.\n\
         2. Change the code only for a note. When the operator asked for changes on the design, \
         Archon sends that request as this session's first note; make it like any note: exactly \
         one commit with its `Archon-Note: D<n>` trailer, then `design_note` with \
         `status: \"done\"`. Otherwise wait for the operator's notes.\n\
         3. Keep calling `wait_for` and work through the notes one at a time, as before.\n\
         4. On `finish`, stop every server by the PIDs you recorded, and your Compose project, and end your turn with a \
         one-line summary. Your task is already recorded, so do not call `complete_task` or \
         `fail_task` again.\n\n\
         Archon refuses a commit outside a note and an end before `finish`.\n",
        id = stage.id,
    )
}

/// Opens the feedback of a stage re-entered to repair its delivery record.
pub(crate) const RECORD_REPAIR_OPENING: &str = "Archon record repair:";

/// The feedback of `stage` re-entered once after attempt `attempt` completed
/// with a broken delivery record, which `report` quotes; `unfinished` when
/// that record said its work is not done.
pub(crate) fn record_repair(
    stage: &StageSpec,
    attempt: u32,
    owed: Owed,
    report: &str,
    handoff: Option<&serde_json::Value>,
    unfinished: bool,
) -> String {
    assert!(attempt >= 1, "attempts are 1-based");
    assert!(owed != Owed::default(), "only an owed record is repaired");
    let report = report.trim();
    assert!(!report.is_empty(), "a repair quotes what was refused");
    if let Some(handoff) = handoff {
        return format!(
            "{RECORD_REPAIR_OPENING} attempt {attempt} of stage `{id}` stopped at the handoff. \
             Archon verified the committed head and its review. If a real blocker or failed check \
             remains, report its cause. Otherwise keep the branch unchanged and use these fields \
             in your `structured` result without delegating another review. Supply the remaining \
             record fields from the work and checks, call `submit_verdict`, and complete with the \
             accepted record. This is the one repair turn.\n\n```json\n{handoff}\n```\n\n\
             Previous lead's report:\n{report}",
            id = stage.id,
        );
    }
    let opening = match unfinished {
        true => {
            "handed in a result that says its work is unfinished (`\"unfinished\": true`), \
             which never ships, so Archon gives it this one repair turn. The committed work on \
             the branch stands: redo nothing that is done, finish what is left and verify it."
        }
        false => {
            "finished its work, but the record it handed in is broken, so Archon gives it \
             this one repair turn. The committed work on the branch stands: redo nothing that \
             is done and change no code unless a reviewer finds a defect."
        }
    };
    let (record, review) = repair_duties(owed);
    format!(
        "{RECORD_REPAIR_OPENING} attempt {attempt} of stage `{id}` {opening} End with the \
         result your contract asks for, its `structured` object included.{record}{review} A \
         second broken record fails the run.\n\n{report}",
        id = stage.id,
    )
}

/// What a repair turn's record must hold beyond its `structured` object: the
/// ship record's hashes, and the review on record, as `owed` asks.
fn repair_duties(owed: Owed) -> (&'static str, &'static str) {
    let record = match owed.ship_record {
        true => {
            " Read `git rev-parse HEAD` and `git rev-parse HEAD^{tree}` after your last \
                 commit and hand in the ship record with those full hashes."
        }
        false => "",
    };
    let review = match owed.review.is_some_and(|duty| duty.reviewers > 0) {
        true => {
            " Archon counts only reviewers the agent handing in the record delegated \
                 itself, and checks every agent id against Aether: name in \
                 `review.reviewers` each review the pass relies on, including earlier failures \
                 whose fixes were confirmed. Copy the agent IDs exactly. If no review ran, call `mcp__aether__delegate` for the \
                 required whole-change reviewers, then `wait_for` and record their results. If \
                 the refusal owes one more review, delegate exactly one reviewer of the whole \
                 change from the merge base at the branch head, give it the open finding IDs, \
                 and name it beside the reviewers named before. Its fail stands like any \
                 other; with only follow-ups it passes."
        }
        false => "",
    };
    (record, review)
}

/// The `{{feedback}}` a stage re-entered from an operator gate receives.
pub(crate) fn operator_feedback(subject: GateSubject, feedback: &str) -> String {
    let feedback = feedback.trim();
    assert!(!feedback.is_empty(), "a revision always carries feedback");
    format!(
        "The operator reviewed the {} and asked for changes:\n\n{feedback}",
        subject.noun()
    )
}

/// A planned team's workers see only the feedback from its `REDISPATCH:` header.
pub(crate) fn stage_feedback(stage: &StageSpec, feedback: &str) -> String {
    if stage.roles_from.is_none() || feedback.trim().is_empty() {
        return feedback.to_owned();
    }
    let line_start = |at: usize| at == 0 || feedback[..at].ends_with('\n');
    let found = feedback
        .match_indices(REDISPATCH_PREFIX)
        .find(|(at, _)| line_start(*at));
    let Some((at, _)) = found else {
        return NO_TASK_SENT_BACK.to_owned();
    };
    let kept = feedback[at..].trim_end();
    assert!(kept.starts_with(REDISPATCH_PREFIX), "kept from its line on");
    kept.to_owned()
}

/// What `stage` gets beyond its own template: the `feedback` it was entered
/// with when its template does not show it, and context from the summaries
/// of the stages passed so far (`previous`) and the gates approved.
pub(crate) fn context(
    spec: &PipelineSpec,
    stage: &StageSpec,
    feedback: &str,
    previous: &BTreeMap<String, String>,
    approved: &BTreeMap<String, Option<String>>,
) -> String {
    let summary_of = |id: &str| previous.get(&template::previous_variable(id));
    let feedback = stage_feedback(stage, feedback);
    let mut out = unshown_feedback(&spec.prompts[&stage.prompt], &feedback);
    out.push_str(&handoff(spec, stage, previous));
    // A planned team's workers follow the direction through their own task.
    let planned = stage.roles_from.is_some();
    if let Some(propose) = autonomy::propose_stage(spec).filter(|p| p.id != stage.id && !planned)
        && let Some(summary) = summary_of(&propose.id)
    {
        out.push_str(&direction(summary, approved.get(&propose.id)));
    }
    if stage.prompt == autonomy::REPORT_PROMPT {
        out.push_str(&earlier_summaries(spec, stage, previous));
    }
    if stage.kind == StageKind::Ship
        && let Some(report) = autonomy::change_report_stage(spec)
        && let Some(summary) = summary_of(&report.id)
    {
        out.push_str(&change_report(summary));
    }
    out
}

/// The stages whose summary `stage` gets no other way: not the proposal
/// (it has its own section), nor one its template or the change report shows.
/// A planned team's workers get none: the plan's and their peers' reports
/// name other tasks, and a worker sees its own task only.
fn handed_off<'a>(spec: &'a PipelineSpec, stage: &StageSpec) -> Vec<&'a StageSpec> {
    let index = spec.stage_index(&stage.id).expect("stage of this pipeline");
    if stage.roles_from.is_some() {
        return Vec::new();
    }
    let template = &spec.prompts[&stage.prompt];
    let shown = template::placeholders(template).expect("validated prompts parse");
    let lists_all = stage.prompt == autonomy::REPORT_PROMPT;
    let reported = autonomy::change_report_stage(spec).filter(|_| stage.kind == StageKind::Ship);
    spec.file.stages[..=index]
        .iter()
        .filter(|s| !matches!(s.kind, StageKind::Propose | StageKind::Design) && !lists_all)
        .filter(|s| reported.is_none_or(|report| report.id != s.id))
        .filter(|s| !shown.contains(&template::previous_variable(&s.id)))
        .collect()
}

/// A bounded digest of what the earlier stages, and this stage's own last
/// attempt, reported: the nearest stage first when the budget runs out.
fn handoff(spec: &PipelineSpec, stage: &StageSpec, previous: &BTreeMap<String, String>) -> String {
    let mut left = HANDOFF_TOTAL_CHARS;
    let mut parts: Vec<String> = Vec::new();
    for earlier in handed_off(spec, stage).into_iter().rev() {
        let Some(summary) = previous.get(&template::previous_variable(&earlier.id)) else {
            continue;
        };
        let summary = summary.trim();
        let share = HANDOFF_STAGE_CHARS.min(left);
        if summary.is_empty() || summary == SKIPPED_SUMMARY || share == 0 {
            continue;
        }
        let title = match earlier.id == stage.id {
            true => format!("`{}`, your stage's last attempt", earlier.id),
            false => format!("`{}`", earlier.id),
        };
        left -= summary.chars().count().min(share);
        parts.push(format!("\n### {title}\n\n{}\n", gate::clip(summary, share)));
    }
    if parts.is_empty() {
        return String::new();
    }
    assert!(
        left <= HANDOFF_TOTAL_CHARS,
        "the digest stays within its budget"
    );
    parts.reverse();
    format!(
        "\n\n## Handoff from earlier stages\n\nWhat they reported, so that you need not \
         rediscover it. The workspace is the truth where they differ.\n{}",
        parts.concat()
    )
}

/// A loop or a revision must never lose its feedback: a template without
/// `{{feedback}}` gets it as a section of its own.
fn unshown_feedback(template: &str, feedback: &str) -> String {
    let feedback = feedback.trim();
    if feedback.is_empty() {
        return String::new();
    }
    let names = template::placeholders(template).expect("validated prompts parse");
    if names.iter().any(|n| n == "feedback") {
        return String::new();
    }
    format!("\n\n## Feedback to address\n\n{feedback}\n")
}

/// `approval` is `Some(note)` once the operator approved the proposal.
fn direction(summary: &str, approval: Option<&Option<String>>) -> String {
    let status = match approval {
        Some(_) => {
            "The operator approved this proposal. Follow it; where you must deviate, say where and why in your summary."
        }
        None => {
            "The operator did not review this proposal. Treat it as the plan unless the task says otherwise."
        }
    };
    let mut out = format!(
        "\n\n## Direction from the propose stage\n\n{status} The full proposal is \
         `.archon/reports/proposal/index.html` in the workspace; do not commit it.\n\n{}\n",
        summary.trim()
    );
    if let Some(Some(note)) = approval {
        out.push_str(&format!(
            "\nThe operator's note on approving: {}\n",
            note.trim()
        ));
    }
    out
}

/// The shared change-report prompt cannot name a pipeline's stages, so
/// every earlier summary is listed here, the proposal excepted.
fn earlier_summaries(
    spec: &PipelineSpec,
    stage: &StageSpec,
    previous: &BTreeMap<String, String>,
) -> String {
    let index = spec.stage_index(&stage.id).expect("stage of this pipeline");
    let mut out = String::from("\n\n## Earlier stages\n");
    for earlier in &spec.file.stages[..index] {
        if matches!(earlier.kind, StageKind::Propose | StageKind::Design) {
            continue;
        }
        if let Some(summary) = previous.get(&template::previous_variable(&earlier.id)) {
            out.push_str(&format!("\n### `{}`\n\n{}\n", earlier.id, summary.trim()));
        }
    }
    out
}

fn change_report(summary: &str) -> String {
    format!(
        "\n\n## Change report\n\nA change report was written before shipping. Its summary:\n\n{}\n\n\
         When you write the pull request body, include this report under a `## Change report` \
         heading: the summary above and the key points of the page it names. Do not commit \
         the report page, and do not wait for anyone to read it.\n",
        summary.trim()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_design_agent_is_resumed_into_a_new_session_not_told_to_fix_and_stop() {
        let spec = crate::autonomy::augment(
            &crate::catalog::Catalog::builtin()
                .get("direct")
                .expect("built-in")
                .clone(),
            &archon_core::autonomy::Autonomy {
                proposal: archon_core::autonomy::ProposalMode::Live,
                ..Default::default()
            },
        )
        .expect("live");
        let stage = &spec.file.stages[0];
        assert_eq!(stage.kind, StageKind::Design);
        let feedback = operator_feedback(GateSubject::Proposal, "a darker green");
        let text = resume_message(stage, 2, &feedback, spec.owed(stage));
        assert!(text.contains("a darker green"));
        assert!(text.contains("first note"));
        assert!(text.contains("design_preview"));
        assert!(text.contains("wait_for"));
        assert!(!text.contains("Fix it in the same workspace"));
        assert!(!text.contains("Do not wait for a reply"));
    }

    #[test]
    fn operator_feedback_names_what_was_reviewed() {
        let text = operator_feedback(GateSubject::Report, "  add a test  ");
        assert!(text.starts_with("The operator reviewed the change report"));
        assert!(text.ends_with("add a test"));
    }

    #[test]
    fn feedback_is_appended_only_where_the_template_does_not_show_it() {
        let section = unshown_feedback("Fix {{task.title}}.", "  add a test \n");
        assert_eq!(section, "\n\n## Feedback to address\n\nadd a test\n");
        assert_eq!(unshown_feedback("Fix it.\n{{feedback}}", "add a test"), "");
        assert_eq!(unshown_feedback("Fix it.", " \n"), "");
    }

    #[test]
    fn an_approved_direction_carries_the_note() {
        let note = Some("keep the flag".to_owned());
        let text = direction("Use a trait.", Some(&note));
        assert!(text.contains("The operator approved this proposal"));
        assert!(text.contains("note on approving: keep the flag"));
        let unreviewed = direction("Use a trait.", None);
        assert!(unreviewed.contains("did not review"));
        assert!(!unreviewed.contains("note on approving"));
    }
}
