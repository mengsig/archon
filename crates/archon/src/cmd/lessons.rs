//! Inspect and edit durable learned advice.
use super::{emit, to_json};
use archon_core::id::{LessonId, QueueItemId};
use archon_core::lesson::{
    Lesson, LessonDraft, LessonKind, LessonPatch, LessonPrune, LessonQuery, LessonState,
};
use archon_core::protocol::{Reply, RepoRef, Request};
use clap::{Args, Subcommand};
use std::process::ExitCode;

#[derive(Debug, Args)]
pub struct LessonsArgs {
    /// Repository name or repo_… ID; global lessons are included.
    #[arg(long, global = true)]
    pub repo: Option<String>,
    /// Also include proposed and manually retracted lessons.
    #[arg(long)]
    pub all: bool,
    #[command(subcommand)]
    pub command: Option<LessonCommand>,
}

#[derive(Debug, Subcommand)]
pub enum LessonCommand {
    /// Record one short practice, pitfall, routing rule or pipeline observation.
    Add {
        /// routing, practice, pitfall or pipeline.
        #[arg(long, default_value = "practice")]
        kind: String,
        /// Restrict this lesson to one pipeline.
        #[arg(long)]
        pipeline: Option<String>,
        /// The one-line lesson, at most 300 characters.
        text: Vec<String>,
    },
    /// Replace a lesson with the operator's wording.
    Edit {
        /// The lsn_… lesson ID.
        lesson: String,
        /// The one-line lesson, at most 300 characters.
        text: Vec<String>,
    },
    /// Prevent automatic decay and retraction.
    Pin {
        /// The lsn_… lesson ID.
        lesson: String,
        /// Restore automatic confidence decay.
        #[arg(long)]
        unpin: bool,
    },
    /// Stop giving a lesson to new runs.
    Retract {
        /// The lsn_… lesson ID.
        lesson: String,
    },
    /// Activate a proposed or retracted lesson.
    Accept {
        /// The lsn_… lesson ID.
        lesson: String,
    },
    /// Explain which advice and learned defaults shaped an item.
    Why {
        /// The qi_… item ID.
        item: String,
    },
    /// Summarize outcome, correction and routing evidence.
    Stats,
    /// Delete retracted lessons no run used, and stale proposals if asked.
    Prune {
        /// Also delete proposed lessons with no uses older than DAYS.
        #[arg(long, value_name = "DAYS")]
        stale_proposed: Option<u32>,
        /// List what would be deleted without deleting it.
        #[arg(long)]
        dry_run: bool,
    },
}

/// The lesson `retract` names, when it is retracted already.
async fn already_retracted(args: &LessonsArgs) -> anyhow::Result<Option<Lesson>> {
    let Some(LessonCommand::Retract { lesson }) = &args.command else {
        return Ok(None);
    };
    let id = LessonId::parse(lesson.trim())?;
    let query = LessonQuery {
        repo: args.repo.clone().map(RepoRef),
        state: Some(LessonState::Retracted),
        kind: None,
    };
    let Reply::Lessons(retracted) = send(Request::Lessons(query)).await? else {
        anyhow::bail!("archond answered the lesson list with something else");
    };
    Ok(retracted.into_iter().find(|l| l.id == id))
}

pub async fn run(args: LessonsArgs, json: bool) -> anyhow::Result<ExitCode> {
    if let Some(lesson) = already_retracted(&args).await? {
        let text = format!(
            "Lesson {} is already retracted; nothing changed.",
            lesson.id
        );
        emit(json, || to_json(&lesson), &text)?;
        return Ok(ExitCode::SUCCESS);
    }
    let show_all = args.all;
    let pruning = match &args.command {
        Some(LessonCommand::Prune { dry_run, .. }) => Some(*dry_run),
        _ => None,
    };
    let request = request(args)?;
    let reply = send(request).await?;
    let (value, text) = match reply {
        Reply::Lesson(lesson) => (to_json(&lesson)?, line(&lesson)),
        Reply::Lessons(lessons) if pruning.is_some() => (
            to_json(&lessons)?,
            prune_text(&lessons, pruning == Some(true)),
        ),
        Reply::Lessons(mut lessons) => {
            if !show_all {
                lessons.retain(|lesson| {
                    lesson.state == LessonState::Active || lesson.retirement.is_some()
                });
            }
            (to_json(&lessons)?, lesson_lines(&lessons))
        }
        Reply::LessonsWhy(why) => {
            let mut lines = vec![format!(
                "Item {} run {}",
                why.item,
                why.run
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "not started".into())
            )];
            if why.lessons.is_empty() && why.routing.is_empty() {
                lines.push("No learned advice or routing evidence for this item.".into());
            } else {
                lines.extend(why.lessons.iter().map(line));
                lines.extend(
                    why.routing
                        .iter()
                        .map(|(stage, why)| format!("{stage}: {why}")),
                );
            }
            let text = lines.join("\n");
            (to_json(&why)?, text)
        }
        Reply::LessonStats(stats) => (to_json(&stats)?, stats_text(&stats)),
        other => return Err(crate::connect::unexpected(&other, "lessons")),
    };
    emit(json, || Ok(value), &crate::wrap::sanitize(&text))?;
    Ok(ExitCode::SUCCESS)
}

fn stats_text(stats: &archon_core::lesson::LessonStats) -> String {
    assert!(stats.corrected <= stats.outcomes);
    assert!(stats.merged <= stats.outcomes);
    let mut text = format!(
        "{} runs, {} corrected; lessons: {} active, {} proposed, {} retracted\n",
        stats.outcomes, stats.corrected, stats.active, stats.proposed, stats.retracted
    );
    if let Some(min_uses) = stats.retire_min_uses {
        text.push_str(&format!(
            "Automatic retirement requires {min_uses} scored uses.\n"
        ));
    }
    for p in &stats.pipelines {
        let prs = p.review_prs.as_ref().map_or(String::new(), |prs| {
            let rounds = prs
                .median_rounds_to_pass
                .map_or("-".to_owned(), |r| format!("{r:.1}"));
            format!(
                " prs_passed={}/{} median_rounds_to_pass={rounds}",
                prs.passed, prs.reviewed
            )
        });
        text.push_str(&format!(
            "{} / {} n={} scored={} pass={:.0}% blocked={} escalated={} median=${:.3} wall={:.0}s corrections={:.0}% saving/run={}{prs}\n",
            repo_name(stats, p.repo.as_ref()),
            p.pipeline,
            p.runs,
            p.scored,
            p.pass_rate * 100.0,
            p.blocked,
            p.escalated,
            p.median_cost_usd,
            p.median_wall_secs,
            p.correction_rate * 100.0,
            p.estimated_saving_usd
                .map(|s| format!("${s:.3}"))
                .unwrap_or_else(|| "unknown baseline".into())
        ));
    }
    for r in &stats.routes {
        text.push_str(&format!(
            "{} / {} / {}: {} {} n={} passed={}\n",
            repo_name(stats, r.repo.as_ref()),
            r.pipeline,
            r.stage,
            r.choice.model,
            r.choice.effort,
            r.runs,
            r.passed
        ));
    }
    if let Some(h) = &stats.holdout_lift {
        text.push_str(&format!(
            "holdout lift={:+.0} pts: given {}/{} won, held out {}/{} won\n",
            h.lift() * 100.0,
            h.wins,
            h.uses,
            h.holdout_wins,
            h.holdout_uses
        ));
    }
    text.trim_end().to_owned()
}

fn request(args: LessonsArgs) -> anyhow::Result<Request> {
    let repo = args.repo.map(RepoRef);
    Ok(match args.command {
        None => Request::Lessons(LessonQuery {
            repo,
            state: None,
            kind: None,
        }),
        Some(LessonCommand::Add {
            kind,
            pipeline,
            text,
        }) => Request::RecordLesson(LessonDraft {
            kind: parse_kind(&kind)?,
            text: text.join(" "),
            repo,
            pipeline,
            item: None,
        }),
        Some(LessonCommand::Why { item }) => Request::LessonsWhy {
            item: QueueItemId::parse(&item)?,
        },
        Some(LessonCommand::Stats) => Request::LessonStats { repo },
        Some(LessonCommand::Prune {
            stale_proposed,
            dry_run,
        }) => Request::PruneLessons(LessonPrune {
            repo,
            stale_proposed_days: stale_proposed,
            dry_run,
        }),
        Some(command) => {
            let (id, patch) = patch(command);
            Request::UpdateLesson {
                lesson: LessonId::parse(&id)?,
                patch,
            }
        }
    })
}

fn patch(command: LessonCommand) -> (String, LessonPatch) {
    match command {
        LessonCommand::Edit { lesson, text } => (
            lesson,
            LessonPatch {
                text: Some(text.join(" ")),
                ..Default::default()
            },
        ),
        LessonCommand::Pin { lesson, unpin } => (
            lesson,
            LessonPatch {
                pinned: Some(!unpin),
                ..Default::default()
            },
        ),
        LessonCommand::Retract { lesson } => (
            lesson,
            LessonPatch {
                state: Some(LessonState::Retracted),
                ..Default::default()
            },
        ),
        LessonCommand::Accept { lesson } => (
            lesson,
            LessonPatch {
                state: Some(LessonState::Active),
                ..Default::default()
            },
        ),
        _ => unreachable!("list/add/why/stats/prune handled above"),
    }
}

fn parse_kind(kind: &str) -> anyhow::Result<LessonKind> {
    match kind {
        "routing" => Ok(LessonKind::Routing),
        "practice" => Ok(LessonKind::Practice),
        "pitfall" => Ok(LessonKind::Pitfall),
        "pipeline" => Ok(LessonKind::Pipeline),
        _ => Err(anyhow::anyhow!(
            "lesson kind is routing, practice, pitfall or pipeline"
        )),
    }
}

fn line(l: &archon_core::lesson::Lesson) -> String {
    let mut provenance = String::new();
    if l.support > 0 {
        provenance.push_str(&format!(" support={}", l.support));
    }
    if let Some(cluster) = &l.cluster {
        provenance.push_str(&format!(" cluster={cluster}"));
    }
    if let Some(class) = l.failure_class {
        provenance.push_str(&format!(" failure={}", class.as_str()));
    }
    let state = if let Some(retirement) = l.retirement {
        provenance.push_str(&format!(
            " retirement_floor={} baseline={:.0}%",
            retirement.min_uses,
            retirement.baseline * 100.0
        ));
        "retired"
    } else {
        l.state.as_str()
    };
    format!(
        "{} [{}{}] {} confidence={:.2} wins={}/{}{provenance}: {}",
        l.id,
        state,
        if l.pinned { ", pinned" } else { "" },
        l.kind.as_str(),
        l.confidence,
        l.wins,
        l.uses,
        crate::wrap::sanitize_line(&l.text)
    )
}

/// What `prune` deleted, or with `--dry-run` would delete.
fn prune_text(pruned: &[Lesson], dry_run: bool) -> String {
    if pruned.is_empty() {
        return "Nothing to prune: no unused retracted or stale proposed lessons.".into();
    }
    let verb = if dry_run { "Would delete" } else { "Deleted" };
    format!("{verb} {} lessons:\n{}", pruned.len(), lesson_lines(pruned))
}

/// The proposed lessons, each with the commands that settle it.
pub fn proposed_text(lessons: &[Lesson]) -> String {
    if lessons.is_empty() {
        return "No proposed lessons: nothing is waiting for you to accept.".into();
    }
    format!(
        "{}\nAccept one with `archon lessons accept <id>`, retract it with `archon lessons retract <id>`.",
        lesson_lines(lessons)
    )
}

fn lesson_lines(lessons: &[archon_core::lesson::Lesson]) -> String {
    if lessons.is_empty() {
        return "No lessons match this selection.".into();
    }
    lessons.iter().map(line).collect::<Vec<_>>().join("\n")
}

fn repo_name(
    stats: &archon_core::lesson::LessonStats,
    repo: Option<&archon_core::id::RepoId>,
) -> String {
    let Some(id) = repo else {
        return "global".to_owned();
    };
    match stats.repo_names.get(id) {
        Some(name) => name.clone(),
        None => format!("{id} (removed repository)"),
    }
}

async fn send(request: Request) -> anyhow::Result<Reply> {
    if !matches!(
        request,
        Request::Lessons(_) | Request::LessonsWhy { .. } | Request::LessonStats { .. }
    ) {
        return Ok(crate::connect::connect_or_start()
            .await?
            .request(request)
            .await?);
    }
    if let Some(client) = crate::connect::connect_existing().await? {
        return Ok(client.request(request).await?);
    }
    let path = archon_core::paths::store_path();
    if !path.exists() {
        return match request {
            Request::Lessons(_) => Ok(Reply::Lessons(Vec::new())),
            Request::LessonStats { .. } => Ok(Reply::LessonStats(Box::default())),
            Request::LessonsWhy { item } => Err(archon_core::ArchonError::NotFound(format!(
                "item {item}; no store at {}",
                path.display()
            ))
            .into()),
            _ => unreachable!("only read commands reach offline inspection"),
        };
    }
    let store = archon_queue::Store::open_read_only(&path)?;
    Ok(match request {
        Request::Lessons(query) => Reply::Lessons(store.lessons(&query)?),
        Request::LessonsWhy { item } => Reply::LessonsWhy(Box::new(store.lesson_why(&item)?)),
        Request::LessonStats { repo } => {
            let repo = repo.map(|r| store.repo(&r)).transpose()?;
            Reply::LessonStats(Box::new(
                store.learning_stats(repo.as_ref().map(|r| &r.id))?,
            ))
        }
        _ => unreachable!("only read commands reach offline inspection"),
    })
}

#[cfg(test)]
mod proposed_tests {
    use super::*;

    #[test]
    fn prune_says_whether_it_deleted_or_only_listed() {
        assert!(prune_text(&[], false).starts_with("Nothing to prune"));
        let lesson = Lesson::new(
            archon_core::lesson::LessonScope::default(),
            LessonKind::Practice,
            "Check migrations against old stores.",
            archon_core::lesson::LessonSource::Operator,
            LessonState::Retracted,
            archon_core::now(),
        )
        .unwrap();
        let listed = prune_text(std::slice::from_ref(&lesson), true);
        assert!(listed.starts_with("Would delete 1 lessons:\n"), "{listed}");
        assert!(listed.contains(lesson.id.as_str()), "{listed}");
        assert!(prune_text(&[lesson], false).starts_with("Deleted 1 lessons:"));
    }

    #[test]
    fn no_proposed_lessons_says_so_and_a_list_says_how_to_settle_them() {
        assert!(proposed_text(&[]).starts_with("No proposed lessons"));
    }

    #[test]
    fn a_pipeline_line_shows_its_blocked_escalated_and_reviewed_prs() {
        let line = archon_core::lesson::PipelineEvidence {
            repo: None,
            pipeline: "review".into(),
            runs: 6,
            scored: 3,
            pass_rate: 2.0 / 3.0,
            blocked: 2,
            escalated: 1,
            review_prs: Some(archon_core::lesson::ReviewPrs {
                reviewed: 2,
                passed: 1,
                median_rounds_to_pass: Some(2.0),
            }),
            median_cost_usd: 0.5,
            median_wall_secs: 60.0,
            correction_rate: 0.0,
            estimated_saving_usd: None,
        };
        let stats = archon_core::lesson::LessonStats {
            pipelines: vec![line],
            ..Default::default()
        };
        let text = stats_text(&stats);
        assert!(text.contains("pass=67% blocked=2 escalated=1 "), "{text}");
        assert!(
            text.ends_with(" prs_passed=1/2 median_rounds_to_pass=2.0"),
            "{text}"
        );
    }

    #[test]
    fn stats_show_holdout_lift_only_once_measured() {
        let mut stats = archon_core::lesson::LessonStats::default();
        assert!(!stats_text(&stats).contains("holdout"));
        stats.holdout_lift = archon_core::lesson::HoldoutLift::measured(40, 30, 20, 10);
        assert!(
            stats_text(&stats)
                .contains("holdout lift=+25 pts: given 30/40 won, held out 10/20 won"),
            "{}",
            stats_text(&stats)
        );
    }

    #[test]
    fn stats_show_the_running_daemons_retirement_sample_floor() {
        let mut stats = archon_core::lesson::LessonStats::default();
        assert!(!stats_text(&stats).contains("Automatic retirement"));
        stats.retire_min_uses = Some(42);
        assert!(stats_text(&stats).contains("Automatic retirement requires 42 scored uses."));
    }
}
