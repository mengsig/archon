//! Read, preserve and publish the effective risk and delivery history of a pull request.

use std::path::Path;

use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::pull_request::PullRequestRef;
use archon_core::repo::Repo;
use archon_core::risk::RiskLevel;
use archon_pipeline::evidence::{self as shown, Hosted};
use archon_pipeline::layout;
use archon_pipeline::risk::{self, Assessment, DiffStat, Evidence};
use serde::Deserialize;

use super::super::gh;
use super::evidence::{self, Source};
use super::merge_risk;
use super::risk_history::History;
use crate::context::DaemonContext;

/// GitHub refuses a longer pull request body.
const MAX_BODY_CHARS: usize = layout::MAX_BODY_CHARS;

/// What a delivery labels its pull request by.
pub(crate) struct Labelling<'a> {
    pub assessment: Assessment,
    /// A stable identifier for retries of this delivery.
    pub id: &'a str,
    pub diff: Option<&'a DiffStat>,
    /// What `diff` is measured against, in words.
    pub against: String,
    pub checks: &'a [String],
    pub review: Option<&'a str>,
    /// Technical notes for a delivery into a body that already exists.
    pub detail: Option<&'a str>,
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
pub(super) struct Shown {
    labels: Vec<Named>,
    body: String,
}

impl Shown {
    pub(super) fn level(&self) -> Result<Option<RiskLevel>, String> {
        Ok(History::read(&self.body)?
            .level()
            .max(highest_label(&self.labels)))
    }
}

#[derive(Debug, Deserialize)]
struct Named {
    name: String,
}

pub(super) async fn hold(
    ctx: &DaemonContext,
    url: &str,
) -> Result<tokio::sync::OwnedMutexGuard<()>, ArchonError> {
    let pr = PullRequestRef::from_url(url)
        .ok_or_else(|| ArchonError::Invalid(format!("invalid pull request URL {url:?}")))?;
    Ok(ctx.coordination.pull_requests.hold(&pr).await)
}

/// Read both fields before calling any operation that can change them.
pub(super) async fn read(
    ctx: &DaemonContext,
    repo: &Repo,
    url: &str,
) -> Result<Shown, ArchonError> {
    let binary = &ctx.config.github.binary;
    let unreadable = |why: &str| format!("the pull request {url} could not be read: {why}");
    let shown = gh::text(binary, repo, &["pr", "view", url, "--json", "labels,body"])
        .await
        .map_err(|e| match e {
            // Kept a `gh` failure, which is retried, so the delivery's labelling still lands.
            ArchonError::Unavailable(why) => {
                assert!(why.starts_with("gh "), "a gh failure: {why}");
                ArchonError::Unavailable(format!("{why}; {}", unreadable("see above")))
            }
            other => ArchonError::Invalid(unreadable(&other.to_string())),
        })?;
    serde_json::from_str(&shown).map_err(|e| ArchonError::Invalid(unreadable(&e.to_string())))
}

/// What a pull request carried, and lost, before its branch was advanced.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Prior {
    level: Option<RiskLevel>,
    auto_merge_withdrawn: bool,
    /// This delivery opened it, so its text may be cut to fit.
    opened: bool,
}

/// Check the existing report under the pull request lock, before an onto
/// delivery advances its branch or any delivery changes its metadata.
pub(super) async fn check_existing(
    ctx: &DaemonContext,
    repo: &Repo,
    url: &str,
    labelling: &Labelling<'_>,
) -> Result<Prior, ArchonError> {
    let shown = read(ctx, repo, url).await?;
    let history = History::read(&shown.body).map_err(ArchonError::Invalid)?;
    let kept = merge_risk::raised(&*ctx.store.lock().await, url)?;
    let before = history.level().max(highest_label(&shown.labels)).max(kept);
    let delivered = labelling.assessment.level;
    let effective = before.unwrap_or(delivered).max(delivered);
    assert!(effective >= delivered && before.is_none_or(|was| effective >= was));
    let (fitted, _) = history.append(labelling.id, effective, ["", "", ""]);
    require_fit(url, &fitted)?;
    merge_risk::record_raised(&mut *ctx.store.lock().await, url, effective)?;
    let auto_merge_withdrawn = merge_risk::withdraw_outranked(ctx, repo, url, effective).await?;
    Ok(Prior {
        level: before,
        auto_merge_withdrawn,
        opened: false,
    })
}

/// Label a pull request and update its delivery history under its lock.
pub(crate) async fn label(
    ctx: &DaemonContext,
    repo: &Repo,
    item: Option<&QueueItemId>,
    url: &str,
    labelling: Labelling<'_>,
) -> Result<String, ArchonError> {
    let _held = hold(ctx, url).await?;
    label_locked(ctx, repo, item, url, labelling, Prior::default()).await
}

/// [`label`] for the pull request this delivery just opened.
pub(super) async fn label_opened(
    ctx: &DaemonContext,
    repo: &Repo,
    item: Option<&QueueItemId>,
    url: &str,
    labelling: Labelling<'_>,
) -> Result<String, ArchonError> {
    let _held = hold(ctx, url).await?;
    let prior = Prior {
        opened: true,
        ..Prior::default()
    };
    label_locked(ctx, repo, item, url, labelling, prior).await
}

pub(super) async fn label_locked(
    ctx: &DaemonContext,
    repo: &Repo,
    item: Option<&QueueItemId>,
    url: &str,
    mut labelling: Labelling<'_>,
    prior: Prior,
) -> Result<String, ArchonError> {
    assert!(url.starts_with("https://"), "a pull request GitHub listed");
    assert!(!labelling.against.is_empty(), "the diff's base is named");
    let shown = read(ctx, repo, url).await?;
    let body = with_readiness(ctx, item, &shown.body).await?;
    let history = History::read(&body).map_err(ArchonError::Invalid)?;
    let kept = merge_risk::raised(&*ctx.store.lock().await, url)?;
    let before = history
        .level()
        .max(highest_label(&shown.labels))
        .max(prior.level)
        .max(kept);
    labelling.detail = labelling
        .detail
        .filter(|detail| !shown.body.contains(detail.trim()));
    let assessment = labelling.assessment.clone().onto(before);
    let level = assessment.level;
    let withdrawn = merge_risk::withdraw_outranked(ctx, repo, url, level).await?;
    let outcome = labelling.outcome;
    let hosted = evidence::host(ctx, repo, outcome.source, url, outcome.evidence).await;
    let render = |note: &str| {
        let report = report(&labelling, &assessment, note, &hosted);
        let report = report.each_ref().map(String::as_str);
        if prior.opened {
            history.append_opening(labelling.id, level, report)
        } else {
            history.append(labelling.id, level, report)
        }
    };
    let labels = LabelEdit::new(&shown.labels, level);
    let published = publish(ctx, repo, url, &shown.body, &labels, render).await?;
    if let Some(item) = item {
        record(ctx, item, level).await?;
    }
    let note = summary_line(
        level,
        &published.labelled,
        &labels.wanted,
        withdrawn || prior.auto_merge_withdrawn,
        hosted.values().filter(|link| link.is_err()).count(),
        published.full.as_deref(),
    );
    tracing::info!(%url, %level, %note, "risk labelled");
    Ok(note)
}

/// `body` with the item's acceptance readiness as it stands now, if it has intent.
async fn with_readiness(
    ctx: &DaemonContext,
    item: Option<&QueueItemId>,
    body: &str,
) -> Result<String, ArchonError> {
    let Some(id) = item else {
        return Ok(body.to_owned());
    };
    let item = ctx.store.lock().await.item(id)?;
    assert_eq!(&item.id, id, "the delivering item's own record");
    if item.intent.is_none() {
        return Ok(body.to_owned());
    }
    let readiness = super::super::acceptance::readiness(ctx, &item).await?;
    let text = super::super::acceptance::readiness_text(&readiness, item.autonomy.proposal);
    Ok(acceptance_body(body, &text))
}

/// How the label went, and the whole body when the one written was shortened.
struct Published {
    labelled: Result<(), String>,
    full: Option<String>,
}

/// Set the labels, then write the body `render` makes of how that went, over `shown`.
async fn publish(
    ctx: &DaemonContext,
    repo: &Repo,
    url: &str,
    shown: &str,
    labels: &LabelEdit<'_>,
    render: impl Fn(&str) -> (String, Option<String>),
) -> Result<Published, ArchonError> {
    let (mut text, mut full) = render(&format!("`{}` is set.", labels.wanted));
    require_fit(url, &text)?;
    let binary = &ctx.config.github.binary;
    let labelled = labels.apply(binary, repo, url).await;
    if let Err(why) = &labelled {
        if !labels.lower.is_empty() {
            return Err(ArchonError::Unavailable(format!(
                "gh pr edit {url} could not remove lower risk labels: {why}"
            )));
        }
        let notice = format!(
            "`{}` could not be set, so set it by hand: {why}",
            labels.wanted
        );
        (text, full) = render(&notice);
        require_fit(url, &text)?;
    }
    if text != shown {
        write_body(binary, repo, url, &text)
            .await
            .map_err(ArchonError::Unavailable)?;
    }
    Ok(Published { labelled, full })
}

fn require_fit(url: &str, body: &str) -> Result<(), ArchonError> {
    if body.chars().count() > MAX_BODY_CHARS {
        return Err(ArchonError::Invalid(format!(
            "the body of {url} leaves no room for its delivery report within GitHub's {MAX_BODY_CHARS} character limit"
        )));
    }
    Ok(())
}

fn report(
    labelling: &Labelling<'_>,
    assessment: &Assessment,
    label: &str,
    hosted: &Hosted,
) -> [String; 3] {
    let outcome = labelling.outcome;
    let summary = layout::summary_section(assessment.level, outcome.by, outcome.summary);
    let evidence = shown::section(outcome.evidence, outcome.by, hosted);
    let facts = Evidence {
        diff: labelling.diff,
        against: &labelling.against,
        checks: labelling.checks,
        review: labelling.review,
        label,
    };
    let risk = risk::section(assessment, facts);
    let mut report = super::risk_history::report([&summary, &evidence, &risk]).map(str::to_owned);
    if let Some(detail) = labelling.detail.filter(|text| !text.trim().is_empty()) {
        report[2].push_str(&format!(
            "\n\n<details>\n<summary>Delivery notes</summary>\n\n{}\n\n</details>",
            layout::defused(detail.trim())
        ));
    }
    report
}

/// How labelling went, followed by the full body when it was shortened.
fn summary_line(
    level: RiskLevel,
    labelled: &Result<(), String>,
    wanted: &str,
    auto_merge_withdrawn: bool,
    unattached: usize,
    full: Option<&str>,
) -> String {
    let mut line = format!("RISK: {level}");
    match labelled {
        Ok(()) => line.push_str(&format!(", labelled `{wanted}`")),
        Err(why) => line.push_str(&format!("; the label could not be set: {why}")),
    }
    if auto_merge_withdrawn {
        line.push_str(
            "; auto-merge was turned off, as the risk is now above what was judged when it was \
             turned on",
        );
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

/// Keep an existing spelling of the effective label and remove every lower one.
struct LabelEdit<'a> {
    wanted: String,
    already_set: bool,
    lower: Vec<&'a str>,
}

impl<'a> LabelEdit<'a> {
    fn new(present: &'a [Named], level: RiskLevel) -> Self {
        let mut existing = None;
        let mut lower = Vec::new();
        for label in present {
            let name = label.name.as_str();
            match RiskLevel::of_label(name) {
                Some(found) if found == level => {
                    existing.get_or_insert(name);
                }
                Some(found) => {
                    assert!(found < level, "the effective risk includes all labels");
                    lower.push(name);
                }
                None => {}
            }
        }
        Self {
            wanted: existing.map_or_else(|| level.label(), str::to_owned),
            already_set: existing.is_some(),
            lower,
        }
    }

    async fn apply(&self, binary: &Path, repo: &Repo, url: &str) -> Result<(), String> {
        if self.already_set && self.lower.is_empty() {
            return Ok(());
        }
        let mut args = vec!["pr", "edit", url];
        if !self.already_set {
            ensure_labels(binary, repo).await?;
            args.extend(["--add-label", &self.wanted]);
        }
        for name in &self.lower {
            args.extend(["--remove-label", name]);
        }
        gh::text(binary, repo, &args)
            .await
            .map(drop)
            .map_err(|e| e.to_string())
    }
}

/// Create whichever of the three risk labels the repository lacks.
async fn ensure_labels(binary: &Path, repo: &Repo) -> Result<(), String> {
    let listed = gh::text(
        binary,
        repo,
        &["label", "list", "--json", "name", "--limit", "1000"],
    )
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
        let set = summary_line(RiskLevel::Medium, &Ok(()), "risk: medium", false, 0, None);
        assert_eq!(set, "RISK: medium, labelled `risk: medium`");
        let refused = Err("HTTP 403:\nResource not accessible".to_owned());
        let line = summary_line(RiskLevel::High, &refused, "risk: high", false, 2, None);
        assert!(
            line.starts_with("RISK: high; the label could not be set: HTTP 403:"),
            "{line}"
        );
        assert!(!line.contains('\n'));
        assert!(
            line.ends_with("2 screenshot(s) could not be attached, as the evidence section says")
        );
    }
}
