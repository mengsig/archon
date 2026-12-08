//! What a lead running verification roles (`[review] strategy = "roles"`) is told.
//! Budgets and bookkeeping stay in Archon: the lead hears only what it must do.

use crate::contract::REVIEW_ROUND_CAP;
use crate::review::roles::MAX_ROLES;
use crate::spec::ReviewDuty;

const ROLE_RECORD: &str = "\
```json\n\
{\"role\": \"<code|tester|qa>\", \"head\": \"<full commit>\", \"base\": \"<full commit>\", \
\"scope\": [], \"findings\": [], \"resolved_findings\": []}\n\
```\n";

const ROLE_BRIEFS: &str = "\
- Role briefs, one per reviewer, pasted into its instructions:\n  \
- `code`: review the diff for logic, correctness, security, concurrency and regressions.\n  \
- `tester`: build and exercise the behaviour: run the affected tests and the change itself, \
probe edge cases and failure modes. It may launch the app and take screenshots; it reports \
what it ran and saw.\n  \
- `qa`: check the result against the original request, pasted verbatim from the item \
request block (never your restatement), and against the repository's docs and conventions.\n";

const ROLE_FINDINGS: &str = "\
- Tell each reviewer: read only, never edit, commit or stash. Each finding has a short `id`, \
a `title`, `blocking` and either `path` with a positive `line` or `evidence`. `scope` lists \
the paths its judgement rests on (empty for the whole change). End the summary with exactly \
one of `VERDICT: ACCEPTED`, `VERDICT: ACCEPTED_WITH_RECOMMENDATIONS` or `VERDICT: BLOCKED`; \
only BLOCKED findings are blockers. Precheck the record with `mcp__archon__submit_verdict` \
when available.\n\
- Recommendations never start a fix: list them in `pr.body`.\n";

const ROLE_ROUNDS: &str = "\
- Commit before review: every role reads the same committed head, in parallel \
(`wait: false`, then `wait_for`). Fix all blocking findings in one batch and commit, with a \
`Review-Fix: <id>` trailer per finding.\n\
- Only roles that BLOCKED re-check: delegate one fresh reviewer of that role (a stronger \
model if it is not converging) with its finding IDs and evidence and the fix diff from the \
head it read as `base`. It answers each ID in `resolved_findings` (`id`, `head`, `evidence`) \
or keeps it open in `findings`, and blocks on any new serious regression in the fix diff. A \
role that accepted keeps its acceptance unless Archon says the fix touched its scope.\n\
- A reviewer that is unreadable, cancelled or crashed counts as neither pass nor defect: \
replace it once on the same head.\n";

/// The review section of a lead whose run verifies with roles, for `duty`.
pub(super) fn role_review_rules(duty: ReviewDuty) -> String {
    assert!(
        duty.roles && duty.explicit_verdict,
        "roles are adaptive reviews"
    );
    assert!(
        (1..=MAX_ROLES as u32).contains(&duty.reviewers),
        "a roles review owes one to three roles"
    );
    let vendors = match duty.reviewers {
        1 => "",
        _ => ", on models from two vendors where the reviewer models allow it",
    };
    let rules = format!(
        "\n## Review on record\n\n\
         - Your stage holds this run's review, by verification roles you delegate to: at \
         least {least} distinct role(s){vendors}, at most {MAX_ROLES}, one agent per role. \
         Pick the roles and each one's model and effort for this change; a change touching \
         more than docs includes `code`.\n\
         - Give each reviewer the full `head` and `base` hashes and paste this record as its \
         `complete_task` `structured`:\n\n{ROLE_RECORD}\n\
         {ROLE_BRIEFS}{ROLE_FINDINGS}{ROLE_ROUNDS}\
         - Archon keeps the item's review budget across retries and runs: {REVIEW_ROUND_CAP} \
         reviewed heads, one full review and two fix cycles. When it says the budget is \
         spent, submit the ship record: Archon delivers a draft listing the open finding IDs.\n\
         - In `complete_task`'s `structured`, name the reviewers (`agt_…` IDs from \
         `delegate`):\n\n\
         ```json\n{{\"review\": {{\"verdict\": \"pass\", \"reviewers\": [\"<agent id>\"]}}}}\n```\n\n\
         - Archon adds the review as the last line of your summary: write no `REVIEW:` line \
         yourself.\n",
        least = duty.reviewers,
    );
    debug_assert!(rules.ends_with('\n'), "sections end with a newline");
    rules
}

#[cfg(test)]
mod tests {
    use super::*;

    fn duty(reviewers: u32) -> ReviewDuty {
        ReviewDuty {
            explicit_verdict: true,
            roles: true,
            reviewers,
            may_skip: false,
            records_verdict: false,
        }
    }

    #[test]
    fn the_roles_contract_names_the_minimum_the_vendors_and_the_outcomes() {
        let standard = role_review_rules(duty(1));
        assert!(standard.contains("at least 1 distinct role(s), at most 3"));
        assert!(!standard.contains("two vendors"));
        for needed in [
            "VERDICT: ACCEPTED_WITH_RECOMMENDATIONS",
            "VERDICT: BLOCKED",
            "includes `code`",
            "Only roles that BLOCKED re-check",
            "never your restatement",
            "Recommendations never start a fix",
        ] {
            assert!(standard.contains(needed), "{needed}");
        }
        assert!(!standard.contains("VERDICT: PASS`"), "no legacy ending");
        let strict = role_review_rules(duty(2));
        assert!(strict.contains("at least 2 distinct role(s), on models from two vendors"));
    }
}
