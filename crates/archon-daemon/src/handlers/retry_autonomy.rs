use archon_core::autonomy::{AutonomyPatch, ReviewLevel};
use archon_core::error::ArchonError;
use archon_core::queue::QueueItem;
use archon_pipeline::PipelineSpec;

/// Check autonomy after resolving the retry's stage list and legacy settings.
pub(super) fn check_retry_autonomy(
    asked: Option<AutonomyPatch>,
    effective: &QueueItem,
    spec: &PipelineSpec,
) -> Result<(), ArchonError> {
    let Some(asked) = asked else {
        return Ok(());
    };
    if asked.over(effective.autonomy) == effective.autonomy {
        return Ok(());
    }
    if spec.forbids_item_review()
        && let Some(level) = asked.review.filter(|level| *level != ReviewLevel::None)
    {
        return Err(ArchonError::Invalid(crate::knobs::build_only_refusal(
            level,
        )));
    }
    Err(ArchonError::Invalid(format!(
        "retry_item can only confirm autonomy. You asked for {}, and this retry would use {}. Enqueue new work to use different settings.",
        asked.describe(),
        effective.autonomy.describe(),
    )))
}
