//! The risk label of a delivered pull request (ARCHITECTURE §8.7): the
//! repository gets the three `risk:` labels where it lacks them, the pull
//! request exactly the one its delivery settled on, and its body Archon's
//! sections: the level and what changed on top, then the evidence, the
//! body's own text, and the "Risk" section at the foot. Strictly advisory:
//! nothing merges or gates by it, and a step GitHub refuses is told in the
//! body and the run's summary, never a reason the delivery fails.

use std::path::Path;

use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::pull_request::PullRequestRef;
use archon_core::repo::Repo;
use archon_core::risk::{LABEL_PREFIX, RiskLevel};
use archon_pipeline::evidence::{self as shown, Hosted};
use archon_pipeline::layout;
use archon_pipeline::risk::{self, Assessment, DiffStat, Evidence};
use serde::Deserialize;

use super::super::gh;
use super::evidence::{self, Source};
use crate::context::DaemonContext;

/// GitHub refuses a longer pull request body.
const MAX_BODY_CHARS: usize = layout::MAX_BODY_CHARS;

/// What a delivery labels its pull request by.
pub(crate) struct Labelling<'a> {
    pub assessment: Assessment,
    /// Whether the commits were added to a pull request that had others:
    /// its label then never goes lower than it was.
    pub onto: bool,
    pub diff: Option<&'a DiffStat>,
    /// What `diff` is measured against, in words.
    pub against: String,
    pub checks: &'a [String],
    pub review: Option<&'a str>,
    pub outcome: Outcome<'a>,
}

/// What the pull request shows of its change above its own text.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Outcome<'a> {
    /// The stage that wrote the change, or `Archon` for its own.
    pub by: &'a str,
    /// What changed at a high level, as `by` said.
    pub summary: Option<&'a str>,
    pub evidence: &'a shown::Evidence,
    /// Where its screenshot files are read from, if anywhere.
    pub source: Option<Source<'a>>,
}

/// What `gh pr view` shows of a pull request's labels and body.
#[derive(Debug, Deserialize)]
struct Shown {
    #[serde(default)]
    labels: Vec<Named>,
    #[serde(default)]
    body: String,
}

#[derive(Debug, Deserialize)]
struct Named {
    name: String,
}

/// How labelling a pull request went.
pub(super) struct Labelled {
    /// The line for the run's summary.
    pub note: String,
    /// The body written to the pull request, when GitHub took it.
    pub body: Option<String>,
}

/// Label the pull request at `url` and write its risk section, then record
/// the level on the `item` that delivered it, if one did. The line it returns
/// says how that went, for the run's summary; only a failing store is an `Err`.
pub(crate) async fn label(
    ctx: &DaemonContext,
    repo: &Repo,
    item: Option<&QueueItemId>,
    url: &str,
    labelling: Labelling<'_>,
) -> Result<String, ArchonError> {
    Ok(labelled(ctx, repo, item, url, labelling, None).await?.note)
}

/// [`label`], with the body it wrote besides the line it returns.
pub(super) async fn labelled(
    ctx: &DaemonContext,
    repo: &Repo,
    item: Option<&QueueItemId>,
    url: &str,
    labelling: Labelling<'_>,
    rerouted: Option<(&str, super::remote::Prepared)>,
) -> Result<Labelled, ArchonError> {
    assert!(url.starts_with("https://"), "a pull request GitHub listed");
    assert!(!labelling.against.is_empty(), "the diff's base is named");
    let binary = &ctx.config.github.binary;
    let (rerouted_body, evidence_destination) = rerouted.unzip();
    // A rerouted record already includes acceptance checked for this delivery.
    let refresh = item.filter(|_| rerouted_body.is_none());
    let shown = shown_to_accept(ctx, repo, refresh, url).await?;
    let mut assessment = labelling.assessment.clone();
    if labelling.onto {
        let before = shown
            .as_ref()
            .ok()
            .and_then(|shown| highest_label(&shown.labels));
        assessment = assessment.onto(before);
    }
    let level = assessment.level;
    // Without the labels it has, a new one could lower it or sit beside another.
    let labelled = match &shown {
        Ok(shown) => set_label(binary, repo, url, level, &shown.labels).await,
        Err(why) => Err(format!("the pull request could not be read: {why}")),
    };
    let name = level.label();
    let label_note = match &labelled {
        Ok(()) => format!("`{name}` is set."),
        Err(why) => format!("`{name}` could not be set, so set it by hand: {why}"),
    };
    let (written, unattached, full) = match &shown {
        Ok(shown) => {
            let sections = Sections {
                assessment: &assessment,
                labelling: &labelling,
                label: &label_note,
                rerouted_body,
            };
            write_sections(ctx, repo, url, &shown.body, sections, evidence_destination).await?
        }
        Err(why) => (
            Err(format!("the pull request could not be read: {why}")),
            0,
            None,
        ),
    };
    if let Some(item) = item {
        record(ctx, item, level).await?;
    }
    let note = summary_line(level, &labelled, &written, unattached, full.as_deref());
    tracing::info!(%url, %level, %note, "risk labelled");
    Ok(Labelled {
        note,
        body: written.ok(),
    })
}

/// The pull request at `url` as GitHub shows it, or why it cannot be read;
/// its body tells how ready for acceptance `item` is, when it has an intent.
async fn shown_to_accept(
    ctx: &DaemonContext,
    repo: &Repo,
    item: Option<&QueueItemId>,
    url: &str,
) -> Result<Result<Shown, String>, ArchonError> {
    let mut shown = view(&ctx.config.github.binary, repo, url).await;
    let (Some(item), Ok(read)) = (item, &mut shown) else {
        return Ok(shown);
    };
    let item = ctx.store.lock().await.item(item)?;
    if item.intent.is_some() {
        let readiness =
            super::super::acceptance::readiness(ctx, &item, crate::readers::ReadOn::Writer).await?;
        read.body = acceptance_body(
            &read.body,
            &super::super::acceptance::readiness_text(&readiness, item.autonomy.proposal),
        );
    }
    Ok(shown)
}

/// What Archon writes into a pull request body besides the label.
struct Sections<'a> {
    assessment: &'a Assessment,
    labelling: &'a Labelling<'a>,
    /// How setting the label went, in one sentence.
    label: &'a str,
    rerouted_body: Option<&'a str>,
}

/// Upload the evidence's screenshots, then write `body` with Archon's
/// sections, each replacing its old self; the text GitHub took or why it
/// did not, and how many screenshots could not be attached.
async fn write_sections(
    ctx: &DaemonContext,
    repo: &Repo,
    url: &str,
    body: &str,
    sections: Sections<'_>,
    evidence_destination: Option<super::remote::Prepared>,
) -> Result<(Result<String, String>, usize, Option<String>), ArchonError> {
    let outcome = sections.labelling.outcome;
    assert!(!outcome.by.is_empty(), "someone wrote the change");
    let hosted = evidence::host(
        ctx,
        repo,
        (outcome.source, evidence_destination),
        url,
        outcome.evidence,
    )
    .await;
    let unattached = hosted.values().filter(|link| link.is_err()).count();
    let (text, full) = match sections.rerouted_body {
        Some(recorded) => rerouted_description(body, recorded, url, |detail| {
            composed(detail, &sections, &hosted)
        })?,
        None => composed(body, &sections, &hosted),
    };
    if sections.rerouted_body.is_some()
        && (text.chars().count() > MAX_BODY_CHARS || !risk::decided_in(&text, sections.assessment))
    {
        return Err(ArchonError::Invalid(format!(
            "BLOCKED: the required reroute sections of {url} cannot be shown within the \
             {MAX_BODY_CHARS}-character body limit. Shorten the description and retry"
        )));
    }
    let written = write_body(&ctx.config.github.binary, repo, url, &text).await;
    assert!(unattached <= hosted.len(), "counted among the uploads");
    Ok((written.map(|()| text), unattached, full))
}

/// Keep a reused PR's own text alongside the canonical delivery record.
fn rerouted_description(
    shown: &str,
    recorded: &str,
    url: &str,
    compose: impl Fn(&str) -> (String, Option<String>),
) -> Result<(String, Option<String>), ArchonError> {
    assert!(!recorded.trim().is_empty(), "a reroute has a record");
    let current = compose(recorded);
    let acceptance = recorded.contains("<!-- archon:acceptance -->");
    let technical = |body: &str| layout::technical_text(body, acceptance);
    let record = technical(recorded);
    let prior = technical(shown);
    assert!(
        !record.is_empty(),
        "the reroute note is part of the technical detail"
    );
    let (expected, result) =
        if prior.is_empty() || prior == record || prior == technical(&current.0) {
            (recorded.to_owned(), current)
        } else {
            let owner = prior
                .strip_prefix(&record)
                .and_then(|suffix| suffix.strip_prefix("\n\n"))
                .unwrap_or(&prior);
            let combined = format!("{}\n\n{owner}", recorded.trim_end());
            let result = compose(&combined);
            (combined, result)
        };
    if result.0.chars().count() > MAX_BODY_CHARS
        || layout::technical_text(&result.0, false) != layout::technical_text(&expected, false)
    {
        return Err(ArchonError::Invalid(format!(
            "BLOCKED: the recorded delivery and owner's text on {url} do not fit the \
             {MAX_BODY_CHARS}-character pull request body. Shorten the description and retry"
        )));
    }
    Ok(result)
}

/// `body` with the summary and evidence sections atop its own text and the
/// risk section at its foot.
fn composed(body: &str, sections: &Sections<'_>, hosted: &Hosted) -> (String, Option<String>) {
    let (labelling, outcome) = (sections.labelling, sections.labelling.outcome);
    let level = sections.assessment.level;
    let summary = layout::summary_section(level, outcome.by, outcome.summary);
    let evidence = shown::section(outcome.evidence, outcome.by, hosted);
    let facts = Evidence {
        diff: labelling.diff,
        against: &labelling.against,
        checks: labelling.checks,
        review: labelling.review,
        label: sections.label,
    };
    let risk = risk::section(sections.assessment, facts);
    let full = layout::compose(body, &[&summary, &evidence], &[&risk]);
    let text = layout::compose_pr(body, &[&summary, &evidence], &risk);
    debug_assert!(text.starts_with(&summary), "the level leads");
    debug_assert!(text.contains(&evidence), "the evidence stays intact");
    let omitted = (text != full).then_some(full);
    (text, omitted)
}

/// How labelling went, followed by the full body when it was shortened.
fn summary_line<Body>(
    level: RiskLevel,
    labelled: &Result<(), String>,
    written: &Result<Body, String>,
    unattached: usize,
    full: Option<&str>,
) -> String {
    let mut line = format!("RISK: {level}");
    match labelled {
        Ok(()) => line.push_str(&format!(", labelled `{}`", level.label())),
        Err(why) => line.push_str(&format!("; the label could not be set: {why}")),
    }
    if let Err(why) = written {
        line.push_str(&format!(
            "; the body's risk and evidence sections could not be written: {why}"
        ));
    }
    if unattached > 0 {
        line.push_str(&format!(
            "; {unattached} screenshot(s) could not be attached, as the evidence section says"
        ));
    }
    let mut line: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(!line.contains('\n'), "one line");
    if let Some(full) = full {
        assert!(
            full.chars().count() > MAX_BODY_CHARS,
            "only oversized bodies are shortened"
        );
        line.push_str(&format!(
            "\n\nFull pull request text before truncation:\n\n{full}"
        ));
    }
    line
}

/// The highest risk level among `labels`, if any is a risk label.
fn highest_label(labels: &[Named]) -> Option<RiskLevel> {
    labels
        .iter()
        .filter_map(|l| RiskLevel::of_label(&l.name))
        .max()
}

/// The highest `risk:` label the pull request at `url` carries now; `None`
/// when it has none. A pull request GitHub cannot show is worth a retry.
pub(super) async fn level_of(
    binary: &Path,
    repo: &Repo,
    url: &str,
) -> Result<Option<RiskLevel>, ArchonError> {
    assert!(url.starts_with("https://"), "a pull request GitHub listed");
    let shown = view(binary, repo, url).await.map_err(|why| {
        ArchonError::Unavailable(format!("the risk label of {url} could not be read: {why}"))
    })?;
    let level = highest_label(&shown.labels);
    assert!(
        level.is_none() || !shown.labels.is_empty(),
        "a level comes from a label"
    );
    Ok(level)
}

/// Fails, for another try, unless GitHub shows the pull request at `url`
/// labelled no lower than `decided`'s level, with exactly the body `written`
/// there by this delivery, whose risk section is `decided`'s, naming `merged`.
pub(super) async fn shows(
    binary: &Path,
    repo: &Repo,
    url: &str,
    (decided, merged): (&Assessment, &str),
    written: Option<&str>,
) -> Result<(), ArchonError> {
    assert_ne!(url, merged, "two pull requests");
    assert!(
        decided.decided.contains(merged),
        "a rerouted change's decision names the merged pull request"
    );
    let level = decided.level;
    let shown = view(binary, repo, url).await.map_err(|why| {
        ArchonError::Unavailable(format!("{url} could not be read after labelling: {why}"))
    })?;
    let labelled = highest_label(&shown.labels).is_some_and(|shown| shown >= level);
    let noted = written.is_some_and(|written| reads_as(&shown.body, written, decided));
    if labelled && noted {
        return Ok(());
    }
    Err(ArchonError::Unavailable(format!(
        "{url} does not show the `{}` label and the risk section this delivery writes, naming \
         {merged}, yet",
        level.label()
    )))
}

/// Whether GitHub's `shown` body is the one `written` to it, line ends and
/// outer blank space aside, and its risk section the one of `decided`. A
/// body edited since, or one only quoting the decision, is neither.
fn reads_as(shown: &str, written: &str, decided: &Assessment) -> bool {
    assert!(!written.trim().is_empty(), "a body with Archon's sections");
    assert!(
        !decided.decided.is_empty(),
        "a level says how it was decided"
    );
    let plain = |text: &str| text.replace("\r\n", "\n").trim().to_owned();
    plain(shown) == plain(written) && risk::decided_in(written, decided)
}

async fn view(binary: &Path, repo: &Repo, url: &str) -> Result<Shown, String> {
    let shown = gh::text(binary, repo, &["pr", "view", url, "--json", "labels,body"])
        .await
        .map_err(|e| e.to_string())?;
    serde_json::from_str(&shown).map_err(|e| format!("invalid `gh pr view` response: {e}"))
}

/// Give the pull request `level`'s label and take every other risk label
/// off it, once the repository has the labels.
async fn set_label(
    binary: &Path,
    repo: &Repo,
    url: &str,
    level: RiskLevel,
    present: &[Named],
) -> Result<(), String> {
    ensure_labels(binary, repo, url).await?;
    let wanted = level.label();
    let stale: Vec<&str> = present
        .iter()
        .map(|l| l.name.as_str())
        .filter(|name| name.starts_with(LABEL_PREFIX) && *name != wanted)
        .collect();
    if stale.is_empty() && present.iter().any(|l| l.name == wanted) {
        return Ok(());
    }
    let mut args = vec!["pr", "edit", url, "--add-label", wanted.as_str()];
    for name in &stale {
        args.extend(["--remove-label", name]);
    }
    gh::text(binary, repo, &args)
        .await
        .map(drop)
        .map_err(|e| e.to_string())
}

/// Create whichever of the three risk labels the repository of the pull
/// request at `url` lacks: that one by name, whichever `gh` selects by now.
async fn ensure_labels(binary: &Path, repo: &Repo, url: &str) -> Result<(), String> {
    let Some(pr) = PullRequestRef::from_url(url) else {
        return Err(format!(
            "{url} names no repository to keep the risk labels in"
        ));
    };
    let within = super::remote::repository_of(&pr);
    let within = within.as_str();
    let list = [
        "label", "list", "--json", "name", "--limit", "1000", "--repo", within,
    ];
    let listed = gh::text(binary, repo, &list)
        .await
        .map_err(|e| format!("the repository's labels could not be listed: {e}"))?;
    let names: Vec<Named> = serde_json::from_str(&listed)
        .map_err(|e| format!("invalid `gh label list` response: {e}"))?;
    for level in RiskLevel::ALL {
        let label = level.label();
        if names.iter().any(|n| n.name == label) {
            continue;
        }
        let args = [
            "label",
            "create",
            label.as_str(),
            "--color",
            level.color(),
            "--description",
            level.meaning(),
            "--repo",
            within,
        ];
        let created = gh::run(binary, repo, &args, None)
            .await
            .map_err(|e| e.to_string())?;
        // Another delivery may have created it meanwhile.
        if !created.ok && !created.detail().to_lowercase().contains("already exists") {
            return Err(format!(
                "the label `{label}` could not be created: {}",
                created.detail()
            ));
        }
    }
    Ok(())
}

async fn write_body(binary: &Path, repo: &Repo, url: &str, body: &str) -> Result<(), String> {
    assert!(!body.trim().is_empty(), "a body with Archon's sections");
    assert!(url.starts_with("https://"), "a pull request GitHub listed");
    if body.chars().count() > MAX_BODY_CHARS {
        return Err(format!(
            "with it the body would pass GitHub's {MAX_BODY_CHARS} characters"
        ));
    }
    let args = ["pr", "edit", url, "--body-file", "-"];
    let ran = gh::run(binary, repo, &args, Some(body))
        .await
        .map_err(|e| e.to_string())?;
    match ran.ok {
        true => Ok(()),
        false => Err(format!("`gh pr edit` failed: {}", ran.detail())),
    }
}

/// Keep `level` on the item, for `get_item` and `list_queue` to show.
async fn record(
    ctx: &DaemonContext,
    item: &QueueItemId,
    level: RiskLevel,
) -> Result<(), ArchonError> {
    let mut store = ctx.store.lock().await;
    let mut stored = store.item(item)?;
    assert_eq!(&stored.id, item, "the delivering item's own record");
    if stored.risk == Some(level) {
        return Ok(());
    }
    stored.risk = Some(level);
    stored.updated_at = archon_core::now();
    store.update_item(&stored)
}

pub(super) fn acceptance_body(body: &str, readiness: &str) -> String {
    const START: &str = "<!-- archon:acceptance -->";
    const END: &str = "<!-- /archon:acceptance -->";
    let section = format!("{START}\n{readiness}\n{END}");
    if let Some(start) = body.find(START)
        && let Some(end) = body[start..].find(END)
    {
        return format!(
            "{}{}{}",
            &body[..start],
            section,
            &body[start + end + END.len()..]
        );
    }
    format!("{body}\n\n{section}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(names: &[&str]) -> Vec<Named> {
        names.iter().map(|n| Named { name: (*n).into() }).collect()
    }

    /// A body Archon composes around the risk section of `assessment`.
    fn body_of(assessment: &Assessment, own: &str) -> String {
        let facts = Evidence {
            diff: None,
            against: "`main`",
            checks: &[],
            review: None,
            label: "`risk: high` is set.",
        };
        layout::compose(own, &[], &[&risk::section(assessment, facts)])
    }

    #[test]
    fn composing_a_reused_record_twice_keeps_one_copy_and_preserves_the_owner() {
        let record = "Rerouted.\n\n## Technical detail\n\nThe recorded change.";
        let acceptance = |text| acceptance_body(record, text);
        let canonical = acceptance("Passed");
        let compose = |detail: &str| (layout::compose(detail, &[], &[]), None);
        let owner = "Owner's first line.\r\nOwner's second line.";
        let render = |shown: &str| {
            rerouted_description(shown, &canonical, "https://example.org/pr", compose)
                .unwrap()
                .0
        };
        let written = render(owner);
        assert!(written.contains("Owner's first line.\nOwner's second line."));
        assert_eq!(render(&written), written);
        assert_eq!(render(&acceptance("Previous")), compose(&canonical).0);
        assert_eq!(written.matches(record).count(), 1);
    }

    #[test]
    fn reroutes_refuse_a_shortened_record_even_when_the_owner_added_no_text() {
        let record = format!("Rerouted.\n\n## Technical detail\n\n{}", "r".repeat(52_600));
        let evidence = layout::wrap(
            layout::EVIDENCE_START,
            layout::EVIDENCE_END,
            &"e".repeat(12_000),
        );
        let risk = layout::wrap(layout::RISK_START, layout::RISK_END, "## Risk: high");
        let compose = |body: &str| (layout::compose_pr(body, &[&evidence], &risk), None);
        let shortened = compose(&record).0;
        assert!(shortened.chars().count() <= MAX_BODY_CHARS);
        assert!(
            !shortened.contains(&record),
            "the formatter shortened the technical detail"
        );
        for shown in ["", &record, &shortened] {
            let err = rerouted_description(shown, &record, "https://example.org/pr", compose)
                .unwrap_err();
            assert!(matches!(err, ArchonError::Invalid(reason) if reason.starts_with("BLOCKED:")));
        }
    }

    #[test]
    fn a_rerouted_body_reads_only_as_this_delivery_wrote_it() {
        let merged = "https://github.com/o/r/pull/100";
        let own = Assessment {
            level: RiskLevel::Low,
            decided: "`build` proposed `low`.".into(),
            why: "Docs only.".into(),
        };
        let decided = own.clone().rerouted(merged, Some(RiskLevel::High));
        let written = body_of(&decided, "The change.");
        assert!(reads_as(&written, &written, &decided));
        let as_github = format!("{}\r\n", written.trim_end().replace('\n', "\r\n"));
        assert!(reads_as(&as_github, &written, &decided), "line ends aside");

        // What GitHub shows was edited after the write, or never took it.
        let edited = written.replace("so `high` stays", "so `low` is fine");
        assert!(!reads_as(&edited, &written, &decided));
        assert!(!reads_as(
            &format!("{written}\nA note."),
            &written,
            &decided
        ));
        // A body of the change's own level whose reasons quote the decision.
        let mut quoting = Assessment {
            level: RiskLevel::High,
            ..own.clone()
        };
        for quote in [
            format!("> **Why this level.** {}", decided.decided),
            format!(
                "```\n## Risk: high\n**Why this level.** {}\n```",
                decided.decided
            ),
            format!("`{}`", decided.decided),
        ] {
            quoting.why = quote;
            let stale = body_of(&quoting, "The change.");
            assert!(stale.contains(&decided.decided), "it quotes the decision");
            assert!(!reads_as(&stale, &stale, &decided), "{stale}");
            assert!(!reads_as(&stale, &written, &decided), "{stale}");
        }
    }

    #[test]
    fn the_highest_risk_label_counts_and_others_are_ignored() {
        assert_eq!(
            highest_label(&named(&["bug", "risk: low", "risk: high"])),
            Some(RiskLevel::High)
        );
        assert_eq!(highest_label(&named(&["bug", "risk: urgent"])), None);
    }

    #[test]
    fn the_summary_line_says_what_failed_in_one_line() {
        let set = summary_line(RiskLevel::Medium, &Ok(()), &Ok(()), 0, None);
        assert_eq!(set, "RISK: medium, labelled `risk: medium`");
        let refused = Err("HTTP 403:\nResource not accessible".to_owned());
        let line = summary_line(
            RiskLevel::High,
            &refused,
            &Err::<(), _>("too long".into()),
            2,
            None,
        );
        assert!(
            line.starts_with("RISK: high; the label could not be set: HTTP 403:"),
            "{line}"
        );
        assert!(
            line.contains("evidence sections could not be written: too long")
                && !line.contains('\n')
        );
        assert!(
            line.ends_with("2 screenshot(s) could not be attached, as the evidence section says")
        );
    }
}
