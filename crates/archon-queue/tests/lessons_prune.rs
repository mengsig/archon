mod common;
use archon_core::error::ArchonError;
use archon_core::lesson::{
    Lesson, LessonKind, LessonPatch, LessonScope, LessonSource, LessonState,
};
use common::*;

/// One sentence of four made-up words, far from every other index's text.
fn text(n: u64) -> String {
    let mut seed = n.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
    let mut words = Vec::new();
    for _ in 0..4 {
        let word: String = (0..7)
            .map(|_| {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                char::from(b'a' + ((seed >> 33) % 26) as u8)
            })
            .collect();
        words.push(word);
    }
    format!("Prefer {}.", words.join(" "))
}

fn lesson(n: u64, source: LessonSource, state: LessonState) -> Lesson {
    Lesson::new(
        LessonScope::default(),
        LessonKind::Practice,
        &text(n),
        source,
        state,
        archon_core::now(),
    )
    .unwrap()
}

fn record(store: &archon_queue::Store, n: u64, state: LessonState) -> Lesson {
    let wanted = lesson(n, LessonSource::Orchestrator, state);
    let recorded = store.record_lesson(wanted.clone()).unwrap();
    assert_eq!(recorded.id, wanted.id, "lesson {n} is not a duplicate");
    recorded
}

fn set_state(store: &archon_queue::Store, lesson: &Lesson, state: LessonState) -> Lesson {
    let patch = LessonPatch {
        state: Some(state),
        ..Default::default()
    };
    store.update_lesson(&lesson.id, patch).unwrap()
}

fn is_gone(store: &archon_queue::Store, lesson: &Lesson) -> bool {
    matches!(store.lesson(&lesson.id), Err(ArchonError::NotFound(_)))
}

#[test]
fn only_active_and_proposed_lessons_hold_scope_slots() {
    let store = store();
    let mut lessons = Vec::new();
    for n in 0..100 {
        let state = if n % 2 == 0 {
            LessonState::Active
        } else {
            LessonState::Proposed
        };
        lessons.push(record(&store, n, state));
    }
    let full = store
        .record_lesson(lesson(
            100,
            LessonSource::Orchestrator,
            LessonState::Proposed,
        ))
        .unwrap_err();
    assert!(full.to_string().contains("archon lessons prune"), "{full}");

    set_state(&store, &lessons[0], LessonState::Retracted);
    set_state(&store, &lessons[1], LessonState::Retracted);
    record(&store, 100, LessonState::Proposed);
    record(&store, 101, LessonState::Active);
    assert!(
        store
            .record_lesson(lesson(102, LessonSource::Orchestrator, LessonState::Active))
            .is_err(),
        "two retracted lessons freed exactly two slots"
    );
}

#[test]
fn prune_deletes_unused_retracted_lessons_and_only_listed_stale_proposals() {
    let store = store();
    let retracted = set_state(
        &store,
        &record(&store, 1, LessonState::Active),
        LessonState::Retracted,
    );
    let mut old = lesson(2, LessonSource::Orchestrator, LessonState::Proposed);
    old.created_at = t(0);
    let old = store.record_lesson(old).unwrap();
    let fresh = record(&store, 3, LessonState::Proposed);
    let active = record(&store, 4, LessonState::Active);
    let pinned = record(&store, 5, LessonState::Active);
    let pin = LessonPatch {
        pinned: Some(true),
        ..Default::default()
    };
    store.update_lesson(&pinned.id, pin).unwrap();
    let pinned = set_state(&store, &pinned, LessonState::Retracted);
    assert!(pinned.pinned && pinned.state == LessonState::Retracted);

    let ids = |pruned: Vec<Lesson>| {
        let mut ids: Vec<_> = pruned.into_iter().map(|l| l.id).collect();
        ids.sort();
        ids
    };
    let mut retracted_ids = vec![retracted.id.clone(), pinned.id.clone()];
    retracted_ids.sort();
    let mut with_old = retracted_ids.clone();
    with_old.push(old.id.clone());
    with_old.sort();
    let stale = Some(archon_core::now() - chrono::Duration::days(30));
    assert_eq!(
        ids(store.prune_lessons(None, None, true).unwrap()),
        retracted_ids
    );
    let listed = store.prune_lessons(None, stale, true).unwrap();
    assert_eq!(listed[0].id, old.id, "oldest first");
    assert_eq!(ids(listed), with_old);
    assert!(
        !is_gone(&store, &retracted) && !is_gone(&store, &old),
        "dry run deletes nothing"
    );

    assert_eq!(
        ids(store.prune_lessons(None, None, false).unwrap()),
        retracted_ids
    );
    assert!(is_gone(&store, &retracted) && !is_gone(&store, &old));
    assert_eq!(
        ids(store.prune_lessons(None, stale, false).unwrap()),
        vec![old.id.clone()]
    );
    assert!(is_gone(&store, &old));
    assert!(
        is_gone(&store, &pinned),
        "a pinned retracted lesson goes too"
    );
    for kept in [&fresh, &active] {
        assert!(!is_gone(&store, kept), "{} stays", kept.id);
    }
    assert!(store.prune_lessons(None, stale, false).unwrap().is_empty());
}

#[test]
fn prune_keeps_used_lessons_what_replaced_them_and_other_repositories() {
    let mut store = store();
    let used = record(&store, 1, LessonState::Active);
    let item = store
        .insert_item(&item(None, "uses a lesson"), None)
        .unwrap();
    let run = start(&mut store, &item.id);
    store.lessons_for_run(&run.id, None, "direct").unwrap();
    let editor = record(&store, 2, LessonState::Active);
    let rewrite = LessonPatch {
        text: Some(used.text.clone()),
        ..Default::default()
    };
    store.update_lesson(&editor.id, rewrite).unwrap();
    let superseded = store.lesson(&used.id).unwrap();
    assert_eq!(superseded.superseded_by.as_ref(), Some(&editor.id));
    let editor = set_state(&store, &editor, LessonState::Retracted);

    let other = repo("other");
    store.insert_repo(&other).unwrap();
    let mut elsewhere = lesson(3, LessonSource::Orchestrator, LessonState::Active);
    elsewhere.scope.repo = Some(other.id.clone());
    let elsewhere = set_state(
        &store,
        &store.record_lesson(elsewhere).unwrap(),
        LessonState::Retracted,
    );
    let global = set_state(
        &store,
        &record(&store, 4, LessonState::Active),
        LessonState::Retracted,
    );

    let pruned = store.prune_lessons(Some(&other.id), None, false).unwrap();
    assert_eq!(
        pruned.iter().map(|l| &l.id).collect::<Vec<_>>(),
        [&elsewhere.id]
    );
    assert!(is_gone(&store, &elsewhere) && !is_gone(&store, &global));
    let pruned = store.prune_lessons(None, None, false).unwrap();
    assert_eq!(
        pruned.iter().map(|l| &l.id).collect::<Vec<_>>(),
        [&global.id]
    );
    assert!(!is_gone(&store, &used), "a run used it");
    assert!(
        !is_gone(&store, &editor),
        "the used lesson was superseded by it"
    );
}

#[test]
fn distillation_stops_at_the_proposed_cap_and_leaves_room_for_the_orchestrator() {
    let store = store();
    for n in 0..39 {
        record(&store, n, LessonState::Proposed);
    }
    let distilled = |n: u64| lesson(n, LessonSource::Distilled, LessonState::Proposed);
    let run = archon_core::id::PipelineRunId::new();
    let fortieth = distilled(39);
    store
        .apply_distillation(
            &run,
            vec![(fortieth.clone(), None), (distilled(40), None)],
            None,
        )
        .unwrap();
    assert_eq!(
        store.lesson(&fortieth.id).unwrap().state,
        LessonState::Proposed
    );
    assert!(
        store
            .kv_get(&format!("learning/applied/{run}"))
            .unwrap()
            .is_some()
    );
    let proposed = |store: &archon_queue::Store| {
        let query = archon_core::lesson::LessonQuery {
            state: Some(LessonState::Proposed),
            ..Default::default()
        };
        store.lessons(&query).unwrap().len()
    };
    assert_eq!(proposed(&store), 40, "the 41st proposal was skipped");

    let again = archon_core::id::PipelineRunId::new();
    let repeat = Lesson {
        id: archon_core::id::LessonId::new(),
        ..distilled(39)
    };
    store
        .apply_distillation(
            &again,
            vec![(repeat.clone(), None), (distilled(41), None)],
            None,
        )
        .unwrap();
    assert!(
        store.lesson(&repeat.id).is_err(),
        "it reinforced the known lesson"
    );
    assert_eq!(proposed(&store), 40);
    record(&store, 42, LessonState::Proposed);
    assert_eq!(proposed(&store), 41, "the orchestrator still has room");
}

#[test]
fn distillation_into_a_full_scope_skips_instead_of_failing() {
    let store = store();
    for n in 0..100 {
        record(&store, n, LessonState::Active);
    }
    let run = archon_core::id::PipelineRunId::new();
    let incoming = lesson(100, LessonSource::Distilled, LessonState::Proposed);
    store
        .apply_distillation(&run, vec![(incoming.clone(), None)], None)
        .unwrap();
    assert!(store.lesson(&incoming.id).is_err());
    assert!(
        store
            .kv_get(&format!("learning/applied/{run}"))
            .unwrap()
            .is_some()
    );
}

#[test]
fn accepting_a_retracted_lesson_needs_a_free_slot() {
    let store = store();
    let mut lessons: Vec<Lesson> = (0..100)
        .map(|n| record(&store, n, LessonState::Active))
        .collect();
    let retracted = set_state(&store, &lessons.remove(0), LessonState::Retracted);
    record(&store, 100, LessonState::Active);
    let accept = LessonPatch {
        state: Some(LessonState::Active),
        ..Default::default()
    };
    let full = store
        .update_lesson(&retracted.id, accept.clone())
        .unwrap_err();
    assert!(full.to_string().contains("archon lessons prune"), "{full}");
    let mut again = lesson(0, LessonSource::Operator, LessonState::Active);
    again.text = retracted.text.clone();
    let again = store.record_lesson(again).unwrap();
    assert_eq!(again.id, retracted.id, "re-recording leaves it retracted");
    assert_eq!(
        store.lesson(&retracted.id).unwrap().state,
        LessonState::Retracted
    );

    set_state(&store, &lessons[0], LessonState::Retracted);
    let accepted = store.update_lesson(&retracted.id, accept).unwrap();
    assert_eq!(accepted.state, LessonState::Active);
}

#[test]
fn prune_clears_a_deleted_cluster_from_the_lessons_it_keeps() {
    let mut store = store();
    let (low, high) = {
        let (a, b) = (
            archon_core::id::LessonId::new(),
            archon_core::id::LessonId::new(),
        );
        if a < b { (a, b) } else { (b, a) }
    };
    let mut used = lesson(1, LessonSource::Orchestrator, LessonState::Active);
    used.id = high;
    let used = store.record_lesson(used).unwrap();
    let item = store
        .insert_item(&item(None, "uses a lesson"), None)
        .unwrap();
    let run = start(&mut store, &item.id);
    store.lessons_for_run(&run.id, None, "direct").unwrap();
    let mut head = lesson(2, LessonSource::Orchestrator, LessonState::Active);
    head.id = low;
    head.text = "Run the migration tests against old stores before release.".into();
    let head = store.record_lesson(head).unwrap();
    let near = LessonPatch {
        text: Some("Run the migration tests against old stores before every release.".into()),
        ..Default::default()
    };
    let used = store.update_lesson(&used.id, near).unwrap();
    assert_eq!(
        used.cluster.as_ref(),
        Some(&head.id),
        "near-duplicates cluster"
    );
    let editor = record(&store, 3, LessonState::Active);
    let same = LessonPatch {
        text: Some(used.text.clone()),
        ..Default::default()
    };
    store.update_lesson(&editor.id, same).unwrap();
    let superseded = store.lesson(&used.id).unwrap();
    assert_eq!(superseded.superseded_by.as_ref(), Some(&editor.id));
    assert_eq!(superseded.cluster.as_ref(), Some(&head.id));
    set_state(&store, &head, LessonState::Retracted);

    let pruned = store.prune_lessons(None, None, false).unwrap();
    assert_eq!(pruned.iter().map(|l| &l.id).collect::<Vec<_>>(), [&head.id]);
    let kept = store.lesson(&used.id).unwrap();
    assert_eq!(kept.cluster, None);
    assert_eq!(kept.superseded_by.as_ref(), Some(&editor.id));
}

#[test]
fn distillation_rewriting_a_pruned_lesson_records_it_as_new() {
    let store = store();
    let run = archon_core::id::PipelineRunId::new();
    let pruned = archon_core::id::LessonId::new();
    let incoming = lesson(1, LessonSource::Distilled, LessonState::Proposed);
    let other = lesson(2, LessonSource::Distilled, LessonState::Proposed);
    store
        .apply_distillation(
            &run,
            vec![(incoming.clone(), Some(pruned)), (other.clone(), None)],
            None,
        )
        .unwrap();
    assert_eq!(
        store.lesson(&incoming.id).unwrap().state,
        LessonState::Proposed
    );
    assert!(store.lesson(&other.id).is_ok());
    assert!(store.kv_prefix("learning/rewrite/").unwrap().is_empty());
}

#[test]
fn distillation_never_takes_the_slots_kept_for_recorded_lessons() {
    let store = store();
    for n in 0..89 {
        record(&store, n, LessonState::Active);
    }
    let distilled = |n: u64| lesson(n, LessonSource::Distilled, LessonState::Proposed);
    let (first, second) = (distilled(89), distilled(90));
    let run = archon_core::id::PipelineRunId::new();
    store
        .apply_distillation(
            &run,
            vec![(first.clone(), None), (second.clone(), None)],
            None,
        )
        .unwrap();
    assert!(store.lesson(&first.id).is_ok(), "the 90th lesson fits");
    assert!(
        store.lesson(&second.id).is_err(),
        "the last ten slots are kept"
    );
    for n in 91..101 {
        record(&store, n, LessonState::Proposed);
    }
}

#[test]
fn accepting_a_retracted_rewrite_in_a_full_scope_retires_its_original() {
    let store = store();
    let original = record(&store, 0, LessonState::Active);
    let rewrite = lesson(1, LessonSource::Distilled, LessonState::Proposed);
    let run = archon_core::id::PipelineRunId::new();
    store
        .apply_distillation(
            &run,
            vec![(rewrite.clone(), Some(original.id.clone()))],
            None,
        )
        .unwrap();
    set_state(&store, &rewrite, LessonState::Retracted);
    for n in 2..101 {
        record(&store, n, LessonState::Active);
    }
    let accepted = set_state(&store, &rewrite, LessonState::Active);
    assert_eq!(accepted.state, LessonState::Active);
    let original = store.lesson(&original.id).unwrap();
    assert_eq!(original.state, LessonState::Retracted);
    assert_eq!(original.superseded_by.as_ref(), Some(&rewrite.id));
}
