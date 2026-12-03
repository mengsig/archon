use archon_core::effort_sizing::tagged_risk;
use archon_core::protocol::EnqueueNotice;
use archon_core::queue::QueueItem;
use archon_pipeline::builtin::DEFAULT_PIPELINE;

pub(super) fn notices(item: &QueueItem) -> Vec<EnqueueNotice> {
    debug_assert!(!item.title.trim().is_empty(), "a stored item has a title");
    debug_assert!(!item.pipeline.is_empty(), "enqueue resolves the pipeline");
    if item.pipeline == DEFAULT_PIPELINE && tagged_risk(&item.tags).is_some() {
        return vec![EnqueueNotice::DirectRisk];
    }
    Vec::new()
}
