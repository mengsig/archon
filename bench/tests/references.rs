//! Verify patch, answer and naive variants without needing an external suite.

use std::path::Path;

use archon_bench::task::BenchTask;
use archon_bench::verify::verify;

#[tokio::test]
async fn sample_graders_reject_untouched_and_accept_patch_or_answer() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let suite = manifest.join("tests/fixtures/suite");
    let base = tempfile::tempdir().unwrap();
    let tasks = BenchTask::load_all(&suite).unwrap();
    assert_eq!(tasks.len(), 2);
    for task in tasks {
        let id = &task.file.id;
        let verification = verify(&task, &base.path().join(id)).await.unwrap();
        assert!(verification.holds(), "{verification:#?}");
        assert_eq!(verification.naive.is_some(), id == "sample-note");
    }
}
