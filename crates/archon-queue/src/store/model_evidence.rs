//! Stage observations and finished-run evidence for inspectable model defaults.

use std::collections::{BTreeMap, HashMap, HashSet};

use archon_core::Timestamp;
use archon_core::cost::DayRange;
use archon_core::effort_sizing::RiskClass;
use archon_core::error::ArchonError;
use archon_core::feedback::feedback_window;
use archon_core::id::{FeedbackId, PipelineRunId, QueueItemId, RepoId};
use archon_core::model::{Effort, ModelChoice};
use archon_core::model_evidence::{
    MAX_ROWS, ModelEvidenceQuery, ModelEvidenceReport, ModelEvidenceRow, ProviderEvidenceRow,
    RoutingEvidenceRow, SizingEvidenceRow, TierEvidenceRow,
};
use archon_core::model_tier::{ModelCatalog, Tier};
use archon_core::outcome::{
    CorrectionCause, DiffSize, FailureClass, Outcome, OutcomeResult, RouteContext,
};
use archon_core::plan_origin::PlanSource;
use archon_core::queue::QueueItem;
use archon_core::run::{StageRun, StageState, Verdict, VerdictNote};
use rusqlite::{Connection, params};

use super::codec::{SqlContext, from_json};
use super::operator_feedback as feedback;

#[derive(Default)]
struct Samples {
    attempts: usize,
    costs: Vec<f64>,
    minutes: Vec<f64>,
    verdicts: usize,
    passed: usize,
    disputed: usize,
    first_attempt_verdicts: usize,
    first_attempt_passed: usize,
    review_findings: Option<usize>,
    fixups: HashSet<QueueItemId>,
    reverts: HashSet<QueueItemId>,
}

/// Owned observations, so classification can read files without a store lock.
#[derive(Debug)]
pub struct ModelEvidenceSnapshot {
    attempts: Vec<Attempt>,
    routing: Vec<RoutingEvidenceRow>,
    candidates: Vec<String>,
    reviews: Vec<(String, String)>,
    range: DayRange,
    estimates: bool,
}

#[derive(Debug)]
struct Attempt {
    stage: StageRun,
    item: QueueItem,
    pipeline: String,
    branch: String,
    pull_request: Option<archon_core::pull_request::PullRequestRef>,
    billed: Option<f64>,
    estimated: Option<f64>,
    /// What the agents the stage agent delegated to were charged.
    delegated_billed: f64,
    delegated_estimated: f64,
}

pub(super) fn read(
    conn: &Connection,
    query: &ModelEvidenceQuery,
    range: &DayRange,
    estimates: bool,
) -> Result<ModelEvidenceSnapshot, ArchonError> {
    if range.since > range.until {
        return Err(ArchonError::Invalid(
            "evidence range starts after it ends".into(),
        ));
    }
    let repo = query
        .repo
        .as_ref()
        .map(|r| super::repos::find(conn, r))
        .transpose()?;
    let attempts = read_attempts(conn, query, range, repo.as_ref().map(|r| &r.id))?;
    let (candidates, reviews) = if attempts.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        (
            super::evidence_links::read(conn, range)?,
            super::evidence_links::read_reviews(conn, range)?,
        )
    };
    Ok(ModelEvidenceSnapshot {
        attempts,
        routing: super::routing::read(
            conn,
            repo.as_ref().map(|r| &r.id),
            query.pipeline.as_deref(),
            range,
        )?,
        candidates,
        reviews,
        range: *range,
        estimates,
    })
}

fn read_attempts(
    conn: &Connection,
    query: &ModelEvidenceQuery,
    range: &DayRange,
    repo: Option<&RepoId>,
) -> Result<Vec<Attempt>, ArchonError> {
    let (start, end) = super::evidence_links::utc_bounds(range)?;
    let mut statement = conn.prepare(EVIDENCE_SQL).ctx("prepare model evidence")?;
    let mut rows = statement
        .query(params![
            repo.map(|id| id.as_str()),
            query.pipeline,
            query.stage,
            range.since.to_string(),
            range.until.to_string(),
            start,
            end,
        ])
        .ctx("query model evidence")?;
    let mut attempts = Vec::new();
    while let Some(row) = rows.next().ctx("read model evidence")? {
        let attempt = attempt(row)?;
        if !attempt.stage.failed_on_engine_login() && !attempt.stage.zero_cost_create_refusal() {
            attempts.push(attempt);
        }
    }
    Ok(attempts)
}

const EVIDENCE_SQL: &str =
        "WITH selected AS MATERIALIZED (
             SELECT st.* FROM stage_runs st INDEXED BY stage_runs_by_started_at JOIN runs r ON r.id = st.run
             JOIN items i ON i.id = r.item
             WHERE (?1 IS NULL OR i.repo = ?1) AND (?2 IS NULL OR r.pipeline = ?2)
               AND (?3 IS NULL OR st.stage_id = ?3)
               AND st.started_at >= ?6 AND st.started_at < ?7
               AND date(st.started_at, 'localtime') BETWEEN ?4 AND ?5
         )
         SELECT st.data, i.data,
                SUM(CASE WHEN w.root IS NOT NULL THEN x.cost_usd END),
                SUM(CASE WHEN w.root IS NOT NULL THEN x.estimated_cost_usd END),
                r.pipeline,
                SUM(CASE WHEN w.root IS NULL THEN COALESCE(x.cost_usd, 0) ELSE 0 END),
                SUM(CASE WHEN w.root IS NULL THEN COALESCE(x.estimated_cost_usd, 0) ELSE 0 END),
                p.host, p.repository, p.number, json_extract(r.data, '$.branch')
         FROM selected st JOIN runs r ON r.id = st.run JOIN items i ON i.id = r.item
         LEFT JOIN stage_spend x ON x.stage = st.id
         LEFT JOIN stage_spend_windows w ON w.root = x.agent AND w.stage = x.stage
         LEFT JOIN run_pull_requests p ON p.run = st.run
         GROUP BY st.id";

#[cfg(test)]
mod snapshot_plan_tests {
    use super::*;

    #[test]
    fn selected_attempts_drive_indexed_spend_lookup() {
        let store = super::super::Store::open_in_memory().unwrap();
        let sql = format!("EXPLAIN QUERY PLAN {EVIDENCE_SQL}");
        let mut statement = store.conn.prepare(&sql).unwrap();
        let plan: Vec<String> = statement
            .query_map(
                params![
                    None::<String>,
                    None::<String>,
                    None::<String>,
                    "2026-01-01",
                    "2026-01-02",
                    "2025-12-31",
                    "2026-01-04"
                ],
                |row| row.get(3),
            )
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(
            plan.iter()
                .any(|line| line.contains("stage_runs_by_started_at")),
            "{plan:?}"
        );
        assert!(
            plan.iter().any(|line| line.contains("stage_spend_by_stage")
                || line.contains("sqlite_autoindex_stage_spend")),
            "{plan:?}"
        );
    }
}

/// One row of `read`: a stage run, its item, and the charges on both sides.
fn attempt(row: &rusqlite::Row<'_>) -> Result<Attempt, ArchonError> {
    let stage = row.get::<_, String>(0).ctx("read evidence stage")?;
    let item = row.get::<_, String>(1).ctx("read evidence item")?;
    let host: Option<String> = row.get(7).ctx("read evidence PR host")?;
    let repository: Option<String> = row.get(8).ctx("read evidence PR repository")?;
    let number: Option<i64> = row.get(9).ctx("read evidence PR number")?;
    let pull_request = match (host, repository, number) {
        (None, None, None) => None,
        (Some(host), Some(repository), Some(number)) => {
            let url = format!("https://{host}/{repository}/pull/{number}");
            Some(
                archon_core::pull_request::PullRequestRef::from_url(&url).ok_or_else(|| {
                    ArchonError::Store(format!("invalid evidence pull request {url}"))
                })?,
            )
        }
        _ => {
            return Err(ArchonError::Store(
                "incomplete evidence pull request".into(),
            ));
        }
    };
    Ok(Attempt {
        stage: from_json(&stage, "evidence stage")?,
        item: from_json(&item, "evidence item")?,
        pipeline: row.get(4).ctx("read evidence pipeline")?,
        branch: row.get(10).ctx("read evidence branch")?,
        pull_request,
        billed: row.get(2).ctx("read evidence cost")?,
        estimated: row.get(3).ctx("read evidence estimate")?,
        delegated_billed: row.get(5).ctx("read delegated evidence cost")?,
        delegated_estimated: row.get(6).ctx("read delegated evidence estimate")?,
    })
}

impl ModelEvidenceSnapshot {
    /// Each attempt's item, executed pipeline name and stage run.
    pub fn attempts(&self) -> impl Iterator<Item = (&QueueItem, &str, &StageRun)> {
        self.attempts
            .iter()
            .map(|a| (&a.item, a.pipeline.as_str(), &a.stage))
    }

    /// Aggregate the captured rows with the caller's stage classification,
    /// by model and by tier: the tier an attempt recorded, else `catalog`'s.
    pub fn report(
        self,
        catalog: &ModelCatalog,
        mut is_verdict_stage: impl FnMut(&QueueItem, &StageRun) -> Result<bool, ArchonError>,
    ) -> Result<ModelEvidenceReport, ArchonError> {
        let mut groups: HashMap<(String, ModelChoice, archon_core::config::HostContext), Samples> =
            HashMap::new();
        let mut tiers: HashMap<(String, Tier, Effort), Samples> = HashMap::new();
        let mut providers: BTreeMap<String, ProviderEvidenceRow> = BTreeMap::new();
        let mut sized: HashMap<(RiskClass, PlanSource), Samples> = HashMap::new();
        let decoded = decode_links(&self.candidates, &self.reviews)?;
        let links = super::evidence_links::Links::new(&decoded.candidates, &decoded.reviews);
        for attempt in self.attempts {
            let stage = &attempt.stage;
            let choice = stage.current_choice();
            let sample = sample(&attempt, self.estimates, &mut is_verdict_stage)?;
            add_provider(&mut providers, &choice.model.provider, sample);
            let key = (
                stage.stage_id.clone(),
                choice.without_tier(),
                stage.host_context,
            );
            let group = groups.entry(key).or_default();
            group.add(sample);
            add_links(group, &attempt, &links);
            if let (Some(class), Some(source)) =
                (stage.sizing.risk_class, stage.sizing.effort_source)
            {
                sized.entry((class, source)).or_default().add(sample);
            }
            let tier = match &choice.tier {
                Some(tier) => Some(tier.resolved),
                None => catalog.tier_of(&choice.model),
            };
            if let Some(tier) = tier {
                let key = (stage.stage_id.clone(), tier, choice.effort);
                tiers.entry(key).or_default().add(sample);
            }
        }
        let mut report = finish(groups, tiers, self.range, self.estimates);
        report.routing = self.routing;
        report.providers = provider_rows(providers);
        report.sizing = sizing_rows(sized);
        Ok(report)
    }
}

struct DecodedLinks {
    candidates: Vec<QueueItem>,
    reviews: Vec<(QueueItemId, StageRun)>,
}

fn decode_links(
    candidates: &[String],
    reviews: &[(String, String)],
) -> Result<DecodedLinks, ArchonError> {
    let candidates = candidates
        .iter()
        .map(|data| from_json(data, "evidence candidate item"))
        .collect::<Result<_, _>>()?;
    let reviews = reviews
        .iter()
        .map(|(id, data)| {
            Ok((
                QueueItemId::parse(id)?,
                from_json(data, "evidence review stage")?,
            ))
        })
        .collect::<Result<_, ArchonError>>()?;
    Ok(DecodedLinks {
        candidates,
        reviews,
    })
}

fn add_links(group: &mut Samples, attempt: &Attempt, links: &super::evidence_links::Links<'_>) {
    let stage = &attempt.stage;
    if !matches!(
        stage.kind,
        Some(archon_core::catalog::StageKind::Work | archon_core::catalog::StageKind::Team)
    ) || stage.state != StageState::Completed
    {
        return;
    }
    links.add(
        &attempt.item,
        &attempt.branch,
        attempt.pull_request.as_ref(),
        stage.started_at,
        &mut group.fixups,
        &mut group.reverts,
    );
}

fn add_provider(rows: &mut BTreeMap<String, ProviderEvidenceRow>, provider: &str, sample: Sample) {
    assert!(!provider.is_empty(), "a model names its provider");
    let row = rows
        .entry(provider.to_owned())
        .or_insert_with(|| ProviderEvidenceRow {
            provider: provider.to_owned(),
            attempts: 0,
            completed: 0,
            cost_usd: 0.0,
        });
    row.attempts += 1;
    if let Some(done) = sample.completed {
        row.completed += 1;
        row.cost_usd += done.cost;
    }
    debug_assert!(row.completed <= row.attempts && row.cost_usd.is_finite());
}

/// Most attempts first, then by name.
fn provider_rows(rows: BTreeMap<String, ProviderEvidenceRow>) -> Vec<ProviderEvidenceRow> {
    let mut rows: Vec<_> = rows.into_values().collect();
    rows.sort_by(|a, b| {
        b.attempts
            .cmp(&a.attempts)
            .then_with(|| a.provider.cmp(&b.provider))
    });
    debug_assert!(rows.windows(2).all(|w| w[0].attempts >= w[1].attempts));
    rows
}

/// The display-only grouping of sized attempts: lowest class first, then by
/// source name. Nothing that routes or sizes reads these rows.
fn sizing_rows(sized: HashMap<(RiskClass, PlanSource), Samples>) -> Vec<SizingEvidenceRow> {
    let mut rows: Vec<_> = sized
        .into_iter()
        .map(|((risk_class, effort_source), samples)| {
            let s = samples.summary();
            SizingEvidenceRow {
                risk_class,
                effort_source,
                attempts: s.attempts,
                completed: s.completed,
                median_cost_usd: s.median_cost_usd,
                p90_cost_usd: s.p90_cost_usd,
                median_minutes: s.median_minutes,
                verdicts: s.verdicts,
                passed: s.passed,
                disputed: s.disputed,
            }
        })
        .collect();
    rows.sort_by_key(|row| (row.risk_class, row.effort_source.to_string()));
    debug_assert!(rows.len() <= 4 * 9, "one row per class and source");
    debug_assert!(rows.iter().all(|row| row.completed <= row.attempts));
    rows
}

/// What one attempt adds to its groups; only a completed one is measured.
#[derive(Clone, Copy)]
struct Sample {
    completed: Option<Completed>,
    first_attempt: Option<bool>,
    review_findings: Option<usize>,
}

#[derive(Clone, Copy)]
struct Completed {
    cost: f64,
    minutes: Option<f64>,
    verdict: Option<Scored>,
}

/// How a verdict stage's completed attempt counts toward its pass share.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scored {
    Passed,
    Failed,
    /// A pass its own findings dispute: a format clash, not a fail of the model.
    Disputed,
}

impl Scored {
    fn of(verdict: Verdict, note: Option<VerdictNote>) -> Self {
        assert!(
            note.is_none() || verdict == Verdict::Unknown,
            "a note explains only unknown"
        );
        match (verdict, note) {
            (Verdict::Pass, _) => Self::Passed,
            (Verdict::Unknown, Some(VerdictNote::DisputedPass)) => Self::Disputed,
            _ => Self::Failed,
        }
    }
}

impl Samples {
    fn add(&mut self, sample: Sample) {
        self.attempts += 1;
        if let Some(passed) = sample.first_attempt {
            self.first_attempt_verdicts += 1;
            self.first_attempt_passed += usize::from(passed);
        }
        debug_assert!(self.first_attempt_passed <= self.first_attempt_verdicts);
        if let Some(count) = sample.review_findings {
            *self.review_findings.get_or_insert(0) += count;
        }
        let Some(done) = sample.completed else {
            return;
        };
        self.costs.push(done.cost);
        self.minutes.extend(done.minutes);
        match done.verdict {
            None => {}
            Some(Scored::Disputed) => self.disputed += 1,
            Some(scored) => {
                self.verdicts += 1;
                self.passed += usize::from(scored == Scored::Passed);
            }
        }
        debug_assert!(self.passed <= self.verdicts);
    }

    /// Sorted, with the summary every evidence row shows.
    fn summary(mut self) -> Summary {
        self.costs.sort_by(f64::total_cmp);
        self.minutes.sort_by(f64::total_cmp);
        Summary {
            attempts: self.attempts,
            completed: self.costs.len(),
            median_cost_usd: median(&self.costs),
            // Nearest-rank p90, including the maximum for fewer than ten samples.
            p90_cost_usd: self
                .costs
                .get((self.costs.len() * 9).div_ceil(10).saturating_sub(1))
                .copied(),
            median_minutes: median(&self.minutes),
            verdicts: self.verdicts,
            passed: self.passed,
            disputed: self.disputed,
            first_attempt_verdicts: self.first_attempt_verdicts,
            first_attempt_passed: self.first_attempt_passed,
            review_findings: self.review_findings,
            fix_up_items: (!self.fixups.is_empty()).then_some(self.fixups.len()),
            revert_items: (!self.reverts.is_empty()).then_some(self.reverts.len()),
        }
    }
}

struct Summary {
    attempts: usize,
    completed: usize,
    median_cost_usd: Option<f64>,
    p90_cost_usd: Option<f64>,
    median_minutes: Option<f64>,
    verdicts: usize,
    passed: usize,
    disputed: usize,
    first_attempt_verdicts: usize,
    first_attempt_passed: usize,
    review_findings: Option<usize>,
    fix_up_items: Option<usize>,
    revert_items: Option<usize>,
}

fn sample(
    attempt: &Attempt,
    estimates: bool,
    is_verdict_stage: &mut impl FnMut(&QueueItem, &StageRun) -> Result<bool, ArchonError>,
) -> Result<Sample, ArchonError> {
    let stage = &attempt.stage;
    if stage.state != StageState::Completed {
        let first_attempt = (stage.attempt == 1
            && !stage.infrastructure_failure
            && (stage.kind.is_some() || stage.only_reviews == Some(true))
            && matches!(stage.state, StageState::Failed { .. }))
        .then_some(false);
        return Ok(Sample {
            completed: None,
            first_attempt,
            review_findings: None,
        });
    }
    let cost = attempt.billed.unwrap_or(stage.cost_usd)
        + attempt.delegated_billed
        + if estimates {
            attempt.estimated.unwrap_or(0.0) + attempt.delegated_estimated
        } else {
            0.0
        };
    if !cost.is_finite() || cost < 0.0 {
        return Err(ArchonError::Store(format!(
            "stage {} has invalid evidence cost {cost}",
            stage.id
        )));
    }
    let boundary = stage
        .model_segments
        .last()
        .map_or(0.0, |s| s.cost_before_usd.min(cost));
    let minutes = elapsed_minutes(stage)?;
    let is_verdict = is_verdict_stage(&attempt.item, stage)?;
    let verdict = match is_verdict {
        true => stage
            .verdict_reading()
            .map(|(verdict, note)| Scored::of(verdict, note)),
        false => None,
    };
    Ok(Sample {
        completed: Some(Completed {
            cost: cost - boundary,
            minutes,
            verdict,
        }),
        first_attempt: first_attempt(stage, is_verdict),
        review_findings: review_findings(stage),
    })
}

fn elapsed_minutes(stage: &StageRun) -> Result<Option<f64>, ArchonError> {
    let Some(end) = stage.finished_at else {
        return Ok(None);
    };
    let elapsed = end.signed_duration_since(stage.started_at);
    if elapsed < chrono::Duration::zero() {
        return Err(ArchonError::Store(format!(
            "stage {} finishes before it starts",
            stage.id
        )));
    }
    Ok(Some(elapsed.num_milliseconds() as f64 / 60_000.0))
}

fn first_attempt(stage: &StageRun, is_verdict: bool) -> Option<bool> {
    if stage.attempt != 1
        || stage.infrastructure_failure
        || (stage.kind.is_none() && stage.only_reviews != Some(true))
    {
        return None;
    }
    let is_verdict = is_verdict
        || matches!(
            stage.kind,
            Some(archon_core::catalog::StageKind::Review | archon_core::catalog::StageKind::Test)
        )
        || stage.only_reviews == Some(true);
    let verdict = is_verdict
        .then(|| {
            stage
                .verdict_reading()
                .map(|(verdict, note)| Scored::of(verdict, note))
        })
        .flatten();
    match verdict {
        Some(Scored::Passed) => Some(true),
        Some(Scored::Failed) => Some(false),
        Some(Scored::Disputed) => None,
        None if !is_verdict && stage.kind.is_some() => Some(!stage.review_refused()),
        None => None,
    }
}

fn review_findings(stage: &StageRun) -> Option<usize> {
    if stage.kind != Some(archon_core::catalog::StageKind::Review)
        && stage.only_reviews != Some(true)
    {
        return None;
    }
    stage
        .structured
        .as_ref()?
        .get("findings")?
        .as_array()
        .map(Vec::len)
}

fn finish(
    groups: HashMap<(String, ModelChoice, archon_core::config::HostContext), Samples>,
    tiers: HashMap<(String, Tier, Effort), Samples>,
    range: DayRange,
    estimates: bool,
) -> ModelEvidenceReport {
    let mut rows: Vec<_> = groups
        .into_iter()
        .map(|((stage, choice, host_context), samples)| {
            let s = samples.summary();
            ModelEvidenceRow {
                stage,
                choice,
                host_context,
                attempts: s.attempts,
                completed: s.completed,
                median_cost_usd: s.median_cost_usd,
                p90_cost_usd: s.p90_cost_usd,
                median_minutes: s.median_minutes,
                verdicts: s.verdicts,
                passed: s.passed,
                disputed: s.disputed,
                first_attempt_verdicts: s.first_attempt_verdicts,
                first_attempt_passed: s.first_attempt_passed,
                review_findings: s.review_findings,
                fix_up_items: s.fix_up_items,
                revert_items: s.revert_items,
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        a.stage
            .cmp(&b.stage)
            .then_with(|| {
                a.median_cost_usd
                    .unwrap_or(f64::INFINITY)
                    .total_cmp(&b.median_cost_usd.unwrap_or(f64::INFINITY))
            })
            .then_with(|| a.host_context.cmp(&b.host_context))
            .then_with(|| a.choice.model.to_string().cmp(&b.choice.model.to_string()))
            .then_with(|| {
                a.choice
                    .effort
                    .to_string()
                    .cmp(&b.choice.effort.to_string())
            })
    });
    let omitted = rows.len().saturating_sub(MAX_ROWS);
    rows.truncate(MAX_ROWS);
    ModelEvidenceReport {
        range,
        estimates_counted: estimates,
        rows,
        omitted,
        tiers: finish_tiers(tiers),
        providers: Vec::new(),
        sizing: Vec::new(),
        pipelines: Vec::new(),
        routing: Vec::new(),
        repo_names: Default::default(),
    }
}

fn finish_tiers(tiers: HashMap<(String, Tier, Effort), Samples>) -> Vec<TierEvidenceRow> {
    let mut tiers: Vec<_> = tiers
        .into_iter()
        .map(|((stage, tier, effort), samples)| {
            let s = samples.summary();
            TierEvidenceRow {
                stage,
                tier,
                effort,
                attempts: s.attempts,
                completed: s.completed,
                median_cost_usd: s.median_cost_usd,
                p90_cost_usd: s.p90_cost_usd,
                median_minutes: s.median_minutes,
                verdicts: s.verdicts,
                passed: s.passed,
                disputed: s.disputed,
            }
        })
        .collect();
    tiers.sort_by(|a, b| (&a.stage, a.tier, a.effort).cmp(&(&b.stage, b.tier, b.effort)));
    tiers.truncate(MAX_ROWS);
    tiers
}

fn median(sorted: &[f64]) -> Option<f64> {
    let middle = sorted.len() / 2;
    let upper = *sorted.get(middle)?;
    Some(if sorted.len().is_multiple_of(2) {
        sorted[middle - 1] / 2.0 + upper / 2.0
    } else {
        upper
    })
}

/// One model's independent run samples, including all its attempts and descendants.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RouteEvidence {
    pub route: archon_core::outcome::LearnedRoute,
    pub median_cost_usd: Option<f64>,
}

impl RouteEvidence {
    pub fn quality_interval(&self) -> (f64, f64) {
        assert!(self.route.passed <= self.route.runs);
        assert!(
            self.median_cost_usd
                .is_none_or(|cost| cost.is_finite() && cost >= 0.0)
        );
        if self.route.runs == 0 {
            return (0.0, 1.0);
        }
        let n = f64::from(self.route.runs);
        let p = f64::from(self.route.passed) / n;
        let z2 = 1.96_f64.powi(2);
        let center = p + z2 / (2.0 * n);
        let radius = 1.96 * ((p * (1.0 - p) + z2 / (4.0 * n)) / n).sqrt();
        (
            (center - radius).max(0.0) / (1.0 + z2 / n),
            (center + radius) / (1.0 + z2 / n),
        )
    }

    fn quality_cost_score(&self, highest_known: Option<f64>) -> f64 {
        let cost = self.median_cost_usd.or(highest_known);
        let penalty = cost.map_or(1.0, |cost| 1.0 + 0.05 * cost.ln_1p());
        self.quality_interval().0 / penalty
    }

    /// Ascending cost, with unpriced routes after measured ones.
    pub fn cmp_cost(&self, other: &Self) -> std::cmp::Ordering {
        match (self.median_cost_usd, other.median_cost_usd) {
            (Some(a), Some(b)) => a.total_cmp(&b),
            (a, b) => b.is_some().cmp(&a.is_some()),
        }
    }
}

pub fn preferred_route(evidence: &[RouteEvidence]) -> Option<&RouteEvidence> {
    let candidates = evidence
        .iter()
        .filter(|e| e.route.runs >= 5 && e.quality_interval().1 >= 0.3);
    // Use the same conservative penalty for all unpriced candidates.
    let highest_known = candidates
        .clone()
        .filter_map(|e| e.median_cost_usd)
        .max_by(f64::total_cmp);
    candidates.max_by(|a, b| {
        a.quality_cost_score(highest_known)
            .total_cmp(&b.quality_cost_score(highest_known))
            .then_with(|| b.cmp_cost(a))
    })
}

/// One stage's routing cohort: whose finished runs a learned default reads.
#[derive(Debug, Clone, Copy)]
pub struct RouteQuery<'a> {
    pub repo: Option<&'a RepoId>,
    pub pipeline: &'a str,
    pub stage: &'a str,
    pub size: Option<DiffSize>,
    pub context: Option<&'a RouteContext>,
}

/// A cohort's routing samples and the operator corrections behind them.
#[derive(Debug, Clone)]
pub struct CohortEvidence {
    pub routes: Vec<RouteEvidence>,
    /// Corrections penalizing a sample this repository cohort reads now.
    pub penalties: Vec<FeedbackId>,
    /// A correction of this repository cohort penalizes now, its sample
    /// read or not: the cohort explores no other model.
    pub corrected: bool,
    /// The cohort has had a credited quality correction: it reads only runs
    /// of the last 90 days, and never pools global evidence.
    pub feedback_history: bool,
}

/// Whether a finished run is a sample of model quality at all.
pub(super) fn counts_for_routing(outcome: &Outcome) -> bool {
    let excluded = matches!(
        outcome.failure,
        Some(
            FailureClass::Infrastructure
                | FailureClass::Budget
                | FailureClass::Timeout
                | FailureClass::Blocked
                | FailureClass::Escalated
                | FailureClass::Ship
        )
    );
    outcome.result != OutcomeResult::Cancelled && !excluded
}

impl super::Store {
    pub fn route_evidence(
        &self,
        repo: Option<&RepoId>,
        pipeline: &str,
        stage: &str,
        size: Option<DiffSize>,
    ) -> Result<Vec<RouteEvidence>, ArchonError> {
        self.contextual_route_evidence(repo, pipeline, stage, size, None)
    }

    pub fn contextual_route_evidence(
        &self,
        repo: Option<&RepoId>,
        pipeline: &str,
        stage: &str,
        size: Option<DiffSize>,
        context: Option<&RouteContext>,
    ) -> Result<Vec<RouteEvidence>, ArchonError> {
        let query = RouteQuery {
            repo,
            pipeline,
            stage,
            size,
            context,
        };
        Ok(self.cohort_evidence(&query, archon_core::now())?.routes)
    }

    /// The cohort's evidence `as_of`. In a repository cohort each active
    /// quality correction turns the one sample it names unsuccessful; the
    /// corrections are read by indexed columns, only for the samples read.
    pub fn cohort_evidence(
        &self,
        query: &RouteQuery<'_>,
        as_of: Timestamp,
    ) -> Result<CohortEvidence, ArchonError> {
        if query.pipeline.is_empty() || query.stage.is_empty() {
            return Err(ArchonError::Invalid(
                "route needs pipeline and stage".into(),
            ));
        }
        let history = feedback::has_cohort_feedback(&self.conn, query, as_of)?;
        let window = history.then(|| (as_of - feedback_window(), as_of));
        let outcomes = self.route_outcomes(query, window)?;
        let masks = if history {
            let runs: Vec<&PipelineRunId> = outcomes.iter().map(|o| &o.run).collect();
            feedback::active_masks(&self.conn, &runs, query.stage, as_of)?
        } else {
            Vec::new()
        };
        let masked: HashSet<(&PipelineRunId, &ModelChoice)> =
            masks.iter().map(|m| (&m.run, &m.choice)).collect();
        let groups = route_samples(&outcomes, query, &masked);
        assert!(history || masked.is_empty(), "no mask without feedback");
        let corrected =
            !masks.is_empty() || (history && feedback::cohort_corrected(&self.conn, query, as_of)?);
        assert!(history || !corrected, "a correction is feedback history");
        Ok(CohortEvidence {
            routes: finish_routes(groups, query)?,
            penalties: masks.into_iter().map(|m| m.feedback).collect(),
            corrected,
            feedback_history: history,
        })
    }
}

#[derive(Default)]
struct RouteSamples {
    costs: Vec<f64>,
    runs: usize,
    passed: u32,
}

/// Costs and successes per (model, effort); a legacy quality correction
/// masks the whole stage, a typed one the one choice it credits.
fn route_samples(
    outcomes: &[Outcome],
    query: &RouteQuery<'_>,
    masks: &HashSet<(&PipelineRunId, &ModelChoice)>,
) -> BTreeMap<(String, String), RouteSamples> {
    let mut groups = BTreeMap::new();
    for outcome in outcomes {
        let other_size = query.size.is_some_and(|s| outcome.size() != Some(s));
        if outcome.pipeline != query.pipeline || other_size || !counts_for_routing(outcome) {
            continue;
        }
        let corrected = outcome
            .feedback
            .iter()
            .any(|e| e.stage == query.stage && e.cause == CorrectionCause::Quality);
        for observed in outcome
            .stages
            .iter()
            .filter(|s| s.stage == query.stage && s.passed.is_some())
        {
            let samples: &mut RouteSamples = groups
                .entry((
                    observed.choice.model.to_string(),
                    observed.choice.effort.to_string(),
                ))
                .or_default();
            samples.runs += 1;
            // OutcomeStage uses zero when there is no recorded charge.
            if observed.cost_usd > 0.0 {
                samples.costs.push(observed.cost_usd);
            }
            let masked = corrected || masks.contains(&(&outcome.run, &observed.choice));
            samples.passed += u32::from(observed.passed == Some(true) && !masked);
        }
    }
    assert!(groups.values().all(|s| s.passed as usize <= s.runs));
    assert!(groups.values().all(|s| s.costs.len() <= s.runs));
    groups
}

fn finish_routes(
    groups: BTreeMap<(String, String), RouteSamples>,
    query: &RouteQuery<'_>,
) -> Result<Vec<RouteEvidence>, ArchonError> {
    use archon_core::outcome::LearnedRoute;
    use std::str::FromStr;
    let mut evidence = Vec::new();
    for (
        (model, effort),
        RouteSamples {
            mut costs,
            runs,
            passed,
        },
    ) in groups
    {
        assert!(passed as usize <= runs);
        assert!(costs.len() <= runs);
        let runs =
            u32::try_from(runs).map_err(|_| ArchonError::Store("too many route samples".into()))?;
        costs.sort_by(f64::total_cmp);
        evidence.push(RouteEvidence {
            median_cost_usd: median(&costs),
            route: LearnedRoute {
                repo: query.repo.cloned(),
                pipeline: query.pipeline.into(),
                stage: query.stage.into(),
                size: query.size,
                choice: ModelChoice {
                    model: archon_core::model::ModelRef::from_str(&model)?,
                    effort: archon_core::model::Effort::from_str(&effort)?,
                    tier: None,
                },
                runs,
                passed,
            },
        });
    }
    evidence.sort_by(RouteEvidence::cmp_cost);
    Ok(evidence)
}

impl super::Store {
    /// The static fallback used by plan filling, for a measured counterfactual.
    pub fn record_static_plan(
        &self,
        repo: Option<&archon_core::id::RepoId>,
        pipeline: &str,
        plan: &archon_core::model::ModelPlan,
    ) -> Result<(), ArchonError> {
        if !self.learning_config()?.enabled {
            return Ok(());
        }
        if pipeline.is_empty() || plan.0.values().any(Vec::is_empty) {
            return Err(ArchonError::Invalid(
                "a static baseline names a pipeline and nonempty choices".into(),
            ));
        }
        self.save_learning_value(
            &format!(
                "learning/static/{}/{pipeline}",
                repo.map_or("global", |r| r.as_str())
            ),
            &super::codec::to_json(plan, "static model baseline")?,
        )
    }

    pub fn estimated_model_saving(
        &self,
        repo: Option<&archon_core::id::RepoId>,
        pipeline: &str,
        selected: &[archon_core::outcome::LearnedRoute],
    ) -> Result<Option<f64>, ArchonError> {
        let key = format!(
            "learning/static/{}/{pipeline}",
            repo.map_or("global", |r| r.as_str())
        );
        let Some(raw) = self.kv_get(&key)? else {
            return Ok(None);
        };
        let plan: archon_core::model::ModelPlan = from_json(&raw, "static model baseline")?;
        let by_stage: BTreeMap<_, _> = selected
            .iter()
            .map(|route| (route.stage.as_str(), route))
            .collect();
        assert_eq!(
            by_stage.len(),
            selected.len(),
            "one selected route per stage"
        );
        assert!(
            selected
                .iter()
                .all(|route| route.pipeline == pipeline && route.repo.as_ref() == repo)
        );
        let mut saving = 0.0;
        let mut measured = false;
        for (stage, choices) in plan.0 {
            let Some(selected) = by_stage.get(stage.as_str()) else {
                continue;
            };
            let evidence = self.route_evidence(repo, pipeline, &stage, None)?;
            let price = |choice: &ModelChoice| {
                evidence
                    .iter()
                    .find(|e| {
                        e.route.runs >= 5
                            && e.route.choice.model == choice.model
                            && e.route.choice.effort == choice.effort
                    })
                    .and_then(|e| e.median_cost_usd)
            };
            let Some(selected) = price(&selected.choice) else {
                return Ok(None);
            };
            for choice in choices {
                let Some(baseline) = price(&choice) else {
                    return Ok(None);
                };
                saving += baseline - selected;
                measured = true;
            }
        }
        assert!(saving.is_finite());
        assert!(!measured || !raw.is_empty());
        Ok(measured.then_some(saving))
    }
}
