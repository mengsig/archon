use super::*;

mod verification;

#[tokio::test]
async fn late_reviewer_wake_at_cap_one() {
    use archon_aether::events::{AetherEvent, EventKind};
    let mut config = Config::default();
    config.limits.max_parallel_agents = 1;
    let h = Harness::with_config(config).await;
    add_origin(&h);
    crate::executor::planned_item(&h, "adaptive", &["build"]).await;
    let stage = h.running().await.remove(0);
    let lead = stage.aether_agent.as_ref().unwrap();
    let (r1, _) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    for (seq, (agent, kind)) in [
        (lead, EventKind::AgentWaiting { idle: false }),
        (&r1, EventKind::AgentStarted { turn: 1 }),
        (&r1, EventKind::AgentWaiting { idle: false }),
        (lead, EventKind::AgentStarted { turn: 2 }),
        (lead, EventKind::AgentWaiting { idle: false }),
        (&r1, EventKind::AgentStarted { turn: 2 }),
    ]
    .into_iter()
    .enumerate()
    {
        let event = AetherEvent {
            seq: 100 + seq as u64,
            at: archon_core::now(),
            agent: Some(agent.clone()),
            task: None,
            parent: None,
            run: None,
            kind,
        };
        crate::review_rounds::handle(&h, &event).await;
    }
    executor::admit_waiting_reviewers(&h.ctx).await.unwrap();
    let store = h.ctx.store.lock().await;
    assert!(
        store.kv_get("review_waiting").unwrap().is_none(),
        "paused reviewer on round 2 with lead already waiting: {:?}",
        store.kv_get("review_waiting")
    );
}

#[tokio::test]
async fn cap_with_terminal_second_result() {
    for claim in [
        None,
        Some(json!({"review":{"verdict":"pass","reviewers":["agt_unknown"]}})),
    ] {
        verify_terminal_count(claim).await;
    }
}

async fn verify_terminal_count(claim: Option<Value>) {
    let (h, gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (r1, _) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    let first = change(&workspace);
    let f1 = failing_verdict(
        &first["commit"],
        None,
        json!([blocking_finding("first issue")]),
        Some(json!({"model":SECOND_REVIEW_MODEL,"reason":"risk","focus":"another component"})),
    );
    submit_round(&h, &r1, "fail", f1).await;
    let (r2, refusal) = admit_reviewer(&h, &stage, lead, SECOND_REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let second = change(&workspace);
    let third = change(&workspace);
    for commit in [&second, &third] {
        submit_round(
            &h,
            &r1,
            "fail",
            failing_verdict(
                &commit["commit"],
                None,
                json!([blocking_finding("first issue")]),
                None,
            ),
        )
        .await;
    }
    h.backend.complete_delegated(
        &r1,
        failing_verdict(
            &third["commit"],
            None,
            json!([blocking_finding("first issue")]),
            None,
        ),
    );
    let mut secondary = failing_verdict(
        &third["commit"],
        None,
        json!([blocking_finding("second issue")]),
        None,
    );
    secondary["resolved_findings"] = json!([{"id":format!("{r1}:1"),"status":"open"}]);
    h.backend.complete_delegated(&r2, secondary);
    let outcome = finish_with_ship(third, claim);
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    let line = delivered_summary(&h, &item).await;
    assert!(
        line.contains("open blocking findings: 2") && gh.created().1.contains("second issue"),
        "{}",
        line
    );
}

#[tokio::test]
async fn terminal_other_agent_resolution() {
    let (h, _gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (r1, _) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    let initial = change(&workspace);
    let f1 = failing_verdict(
        &initial["commit"],
        None,
        json!([blocking_finding("owner must verify")]),
        Some(json!({"model":SECOND_REVIEW_MODEL,"reason":"risk","focus":"other component"})),
    );
    submit_round(&h, &r1, "fail", f1.clone()).await;
    let (r2, refusal) = admit_reviewer(&h, &stage, lead, SECOND_REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let mut foreign = passing_verdict(&initial["commit"], None, vec![]);
    foreign["resolved_findings"] = json!([{"id":format!("{r2}:1"),"status":"open"}]);
    let rejected = submit_verdict(&h, &r1, "hold secondary finding open", Some(foreign)).await;
    assert!(
        rejected
            .unwrap_err()
            .to_string()
            .contains("must verify its own findings")
    );
    submit_round(
        &h,
        &r2,
        "pass",
        passing_verdict(&initial["commit"], None, vec![]),
    )
    .await;
    h.backend.complete_delegated(&r1, f1);
    let fixed = change(&workspace);
    let approval = passing_verdict(
        &fixed["commit"],
        initial["commit"].as_str(),
        vec![format!("{r1}:1")],
    );
    assert!(
        submit_verdict(&h, &r2, "pass", Some(approval.clone()))
            .await
            .is_err()
    );
    h.backend.complete_delegated(&r2, approval);
    let outcome = finish_with_ship(
        fixed,
        Some(json!({"review":{"verdict":"pass","reviewers":["agt_unknown"]}})),
    );
    h.settle_running(|_| outcome.clone()).await;
    let run = h.run(&item.id).await;
    assert!(
        !matches!(run.state, RunState::Succeeded { .. }),
        "{}",
        serde_json::to_string(&run.state).unwrap()
    );
}

#[tokio::test]
async fn delta_after_amend() {
    let (h, _gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (r1, _) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    let initial = change(&workspace);
    submit_round(
        &h,
        &r1,
        "pass",
        passing_verdict(&initial["commit"], None, vec![]),
    )
    .await;
    std::fs::write(workspace.join("change.txt"), "amended content").unwrap();
    crate::common::git(&workspace, &["add", "change.txt"]);
    crate::common::git(&workspace, &["commit", "--amend", "--no-edit"]);
    let amended = crate::common::delivery::record(&workspace);
    let delta = passing_verdict(&amended["commit"], initial["commit"].as_str(), vec![]);
    submit_round(&h, &r1, "pass of delta", delta.clone()).await;
    h.backend.complete_delegated(&r1, delta);
    let outcome = finish_with_ship(amended, Some(pass_by(&[r1])));
    h.settle_running(|_| outcome.clone()).await;
    let run = h.run(&item.id).await;
    assert!(
        !matches!(run.state, RunState::Succeeded { .. }),
        "{:?}",
        run.state
    );
}

#[tokio::test]
async fn an_issued_successor_contract_can_deliver_its_fix() {
    let (h, _gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let key = format!("spawn_request:{}", stage.id);
    let mut spawn: Value = serde_json::from_str(&h.kv(&key).await.unwrap()).unwrap();
    spawn["request"]["instructions"] = json!(include_str!("issued-review.txt"));
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &spawn.to_string())
        .unwrap();
    let (first, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let initial = change(&workspace);
    let issue = json!({"title":"failing check","blocking":true,"citation":"the request",
        "probe":{"command":"cargo test","expected":"ok","observed":"failed"}});
    h.backend.complete_delegated(
        &first,
        failing_verdict(&initial["commit"], None, json!([issue]), None),
    );
    executor::reviewer_settled(&h.ctx, lead, &first)
        .await
        .unwrap();
    let id = format!("{first}:1");
    change(&workspace);
    crate::common::git(
        &workspace,
        &[
            "commit",
            "--amend",
            "-m",
            &format!("fix: correct check\n\nReview-Fix: {id}"),
        ],
    );
    let fixed = crate::common::delivery::record(&workspace);
    let (second, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    assert!(
        notes_for(&h, &second)
            .iter()
            .any(|note| note.contains("failing check"))
    );
    let pass = passing_verdict(&fixed["commit"], initial["commit"].as_str(), vec![id]);
    h.backend.complete_delegated(&second, pass);
    let outcome = finish_with_ship(fixed, Some(pass_by(&[first, second])));
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    assert!(delivered_summary(&h, &item).await.contains("REVIEW: pass"));
}

#[tokio::test]
async fn live_unable() {
    let (h, _gh, _item, stage, _workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (r1, _) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    let unable = json!({"verdict":"unable","reason":"test tools unavailable"});
    let result = submit_verdict(&h, &r1, "unable", Some(unable)).await;
    assert!(
        !format!("{result:?}").contains("Restate your verdict once"),
        "{:?}",
        result
    );
}

#[tokio::test]
async fn large_incomplete_delivery() {
    let (h, gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (r1, _) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    let items: Vec<_> = (1..=360)
        .map(|n| blocking_finding(&format!("failure {n} {}", "detail ".repeat(53))))
        .collect();
    let mut latest = Value::Null;
    for _ in 0..3 {
        latest = change(&workspace);
        submit_round(
            &h,
            &r1,
            "fail",
            failing_verdict(&latest["commit"], None, json!(items), None),
        )
        .await;
    }
    h.backend.end_delegated(&r1, DescendantState::Stopped);
    let outcome = finish_with_ship(latest, None);
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    assert!(
        delivered_summary(&h, &item)
            .await
            .contains("open blocking findings: 360")
    );
    let body = gh.created().1;
    assert!(body.contains("open blocking findings: 360"));
    for n in 1..=360 {
        assert!(
            body.contains(&format!("- {r1}:{n}:")),
            "missing finding {n}"
        );
    }
}

#[tokio::test]
async fn a_secondary_must_use_the_requested_model() {
    let h = Harness::new().await;
    let _gh = FakeGh::install(&h);
    let chosen = "claude-code/claude-opus-5-5";
    let weaker = "codex/cheap";
    let entry = |model: &str, tier| CatalogModel {
        model: model.parse().unwrap(),
        tier: Some(tier),
        is_default: false,
    };
    h.set_catalog(ModelCatalog::new(vec![
        entry(crate::common::MODEL, Tier::Balanced),
        entry(chosen, Tier::Strong),
        entry(weaker, Tier::Fast),
    ]))
    .await;
    adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&stage.run).unwrap().workspace;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (r1, refusal) = admit_reviewer(&h, &stage, lead, chosen).await;
    assert_eq!(refusal, None);
    let commit = change(&workspace);
    let mut pass = passing_verdict(&commit["commit"], None, vec![]);
    pass["escalate"] = json!({"model":chosen,"reason":"high risk","focus":"settlement"});
    submit_round(&h, &r1, "pass with escalation", pass.clone()).await;
    h.backend.complete_delegated(&r1, pass);
    let (_, refusal) = admit_reviewer(&h, &stage, lead, weaker).await;
    assert!(refusal.unwrap().contains(chosen));
    let (_, accepted) = admit_reviewer(&h, &stage, lead, chosen).await;
    assert_eq!(accepted, None);
}

#[tokio::test]
async fn worker_round_cap() {
    let (h, _gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let mut newest = Value::Null;
    for _ in 0..3 {
        newest = change(&workspace);
        let worker = h.backend.delegate_as(lead, REVIEW_MODEL, "worker");
        let failed = failing_verdict(
            &newest["commit"],
            None,
            json!([blocking_finding("integration check failed")]),
            None,
        );
        h.backend.complete_delegated(&worker, failed);
        executor::reviewer_settled(&h.ctx, lead, &worker)
            .await
            .unwrap();
    }
    let outcome = finish_with_ship(newest, None);
    h.settle_running(|_| outcome.clone()).await;
    let run = h.run(&item.id).await;
    assert!(
        !matches!(run.state, RunState::Succeeded { .. }),
        "{:?}",
        run.state
    );
}

#[tokio::test]
async fn replayed_verdict_message() {
    use archon_aether::events::{AetherEvent, EventKind, InboxMessage};
    let (h, _gh, _item, stage, _workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (r1, _) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    let evt = AetherEvent {
        seq: 100,
        at: archon_core::now(),
        agent: Some(lead.clone()),
        parent: None,
        task: None,
        run: None,
        kind: EventKind::InboxDelivered {
            seq: 7,
            from_operator: false,
            message: Some(InboxMessage {
                channel: None,
                device: None,
                sender: archon_core::agent_message::MessageSender::Agent { id: r1.clone() },
                text: "REVIEW VERDICT: unknown".into(),
                images: vec![],
            }),
        },
    };
    crate::review_rounds::handle(&h, &evt).await;
    crate::review_rounds::handle(&h, &evt).await;
    let notes = notes_for(&h, lead);
    assert!(
        !notes
            .iter()
            .any(|line| line.contains("after one restate request")),
        "{notes:?}"
    );
}

#[tokio::test]
async fn replay_retries_undelivered_findings_and_escalation() {
    use archon_core::error::ArchonError;
    let (h, _, _, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap();
    let (reviewer, _) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
    let head = change(&workspace);
    let verdict = failing_verdict(
        &head["commit"],
        None,
        json!([blocking_finding("retry the notification")]),
        Some(json!({"model":SECOND_REVIEW_MODEL,"reason":"risk","focus":"notifications"})),
    );
    let message = format!("REVIEW VERDICT: {verdict}");
    h.backend
        .fail_next_message(ArchonError::Unavailable("transient disconnect".into()));
    let send = || executor::reviewer_message(&h.ctx, lead, &reviewer, 7, &message);
    assert!(matches!(send().await, Err(ArchonError::Unavailable(_))));
    send().await.unwrap();
    send().await.unwrap();
    let notes = notes_for(&h, lead);
    assert_eq!(
        notes.iter().filter(|s| s.contains("requested ONE")).count(),
        1
    );
    assert_eq!(
        notes
            .iter()
            .filter(|s| s.contains("retry the notification"))
            .count(),
        1
    );
}

#[tokio::test]
async fn inbox_escalation_uses_the_delivery_event_order() {
    for (created, legacy, eligible) in [
        (Some(90), false, false),
        (Some(110), false, true),
        (None, true, false),
    ] {
        let (h, _, item, stage, workspace) = setup_shipping_adaptive().await;
        let lead = stage.aether_agent.as_ref().unwrap();
        let (first, refused) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
        assert_eq!(refused, None);
        let ship = change(&workspace);
        let mut pass = passing_verdict(&ship["commit"], None, vec![]);
        pass["escalate"] = json!({"model":SECOND_REVIEW_MODEL,"focus":"boundary","reason":"risk"});
        let next = h.backend.delegate(lead, SECOND_REVIEW_MODEL);
        let model = SECOND_REVIEW_MODEL.parse().unwrap();
        {
            let mut store = h.ctx.store.lock().await;
            if let Some(created) = created {
                store
                    .record_delegation_event(&next, lead, &model, created)
                    .unwrap();
            } else {
                store.record_delegated(&next, lead, &model, None).unwrap();
            }
        }
        if legacy {
            h.backend
                .complete_delegated(&next, passing_verdict(&ship["commit"], None, vec![]));
        }
        let event = verdict_event(100, lead, &first, &pass);
        crate::review_rounds::handle(&h, &event).await;
        if legacy {
            remove_escalation_sequence(&h, &stage).await;
        }
        assert_eq!(
            executor::on_reviewer_created(&h.ctx, &stage, lead, &next, Some(&model))
                .await
                .unwrap(),
            None
        );
        h.backend.complete_delegated(&first, pass);
        h.backend
            .complete_delegated(&next, passing_verdict(&ship["commit"], None, vec![]));
        let result = submit_verdict(
            &h,
            lead,
            "ship",
            Some(ship_with(ship.clone(), pass_by(&[first.clone(), next]))),
        )
        .await;
        assert_eq!(matches!(result, Ok(Reply::Ok)), eligible, "{result:?}");
        if legacy {
            verify_later_attempt_can_fulfill_escalation(&h, &item, first, ship).await;
        }
    }
}

async fn remove_escalation_sequence(h: &Harness, stage: &StageRun) {
    let key = archon_core::run::review_tally_key(&stage.id);
    let mut store = h.ctx.store.lock().await;
    let mut tally: Value = serde_json::from_str(&store.kv_get(&key).unwrap().unwrap()).unwrap();
    let record = tally["escalations"][0].as_object_mut().unwrap();
    assert_eq!(record.remove("delivered_at"), Some(json!(100)));
    assert!(record.contains_key("by"));
    store.kv_set(&key, &tally.to_string()).unwrap();
}

async fn verify_later_attempt_can_fulfill_escalation(
    h: &Harness,
    item: &QueueItem,
    requester: AetherAgentId,
    ship: Value,
) {
    h.settle_running(|_| StageOutcome::Failed {
        error: "ESCALATE: need a later independent read".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    let retry = crate::capped_retry::retried(h, item, false).await;
    let lead = retry.aether_agent.as_ref().unwrap();
    let (reader, refusal) = admit_reviewer(h, &retry, lead, SECOND_REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    assert_ne!(reader, requester);
    h.backend
        .complete_delegated(&reader, passing_verdict(&ship["commit"], None, vec![]));
    submit_round(
        h,
        lead,
        "ship",
        ship_with(ship, pass_by(&[requester, reader])),
    )
    .await;
}
