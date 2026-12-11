//! `autonomy.escalate` of an item: `off` records the operator's acceptance
//! of risk on a direct item, whose build then goes ahead on risky work
//! instead of escalating; `on`, a tightening anyone may ask for, clears it.
//! Only operator provenance turns it off, and never for an external request,
//! an imported issue, an initiative member or a restack fix or refresh.

use archon_core::authority::OperatorMessage;
use archon_core::autonomy::EscalateMode;
use archon_core::error::ArchonError;
use archon_core::github::GithubThread;
use archon_core::id::{InitiativeId, QueueItemId};
use archon_core::notify::FeedEntry;
use archon_core::plan_origin::Authority;
use archon_core::protocol::github_links::{GithubRef, LinkRelation};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::risk_acceptance::RiskAcceptance;
use archon_pipeline::builtin::DEFAULT_PIPELINE;
use serde_json::json;

use crate::context::DaemonContext;

/// Who asks for an escalate change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Provenance {
    /// The orchestrator, an agent or archond itself: may only turn it on.
    Agent,
    /// The operator: their own CLI or TUI, or a message archond verified.
    Operator(RiskAcceptance),
}

impl Provenance {
    /// A request's own standing: only the operator's CLI or TUI is the operator.
    pub(crate) fn of(by: Authority) -> Self {
        match by {
            Authority::Operator => Self::Operator(RiskAcceptance::from_cli(archon_core::now())),
            Authority::Orchestrator | Authority::Daemon | Authority::Unknown => Self::Agent,
        }
    }
}

/// What an autonomy patch does to an item's acceptance of risk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RiskChange {
    Keep,
    Clear,
    Set(RiskAcceptance),
}

/// The item an escalate change is asked for.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Target<'a> {
    /// The pipeline it runs, after any steer switched it.
    pub pipeline: &'a str,
    /// The GitHub thread that asked for it.
    pub origin: Option<&'a GithubThread>,
    /// The GitHub issue it was imported from, whose words are its brief.
    pub imported: Option<&'a GithubRef>,
    /// The import key it was queued under: an import cut short before its link has only that.
    pub import_key: Option<&'a str>,
    /// A restack fix or refresh archond queued for another item's work.
    pub derived: bool,
    /// The initiative it is a member of, whose plan the operator never approved item by item.
    pub initiative: Option<&'a InitiativeId>,
    pub current: Option<&'a RiskAcceptance>,
    /// A steer gave it a stage list of its own, whose build prompt is not direct's.
    pub reshaped: bool,
}

pub(crate) const OPERATOR_ONLY: &str = "escalate=off is operator-only: call request_authority \
     with the operator's inbox sequence and a verbatim quote of them explicitly asking for a \
     direct, proof-of-concept or accept-the-risk build, or have the operator send `/archon item \
     <id> escalate=off` or use their own CLI";

pub(crate) const DIRECT_ONLY: &str = "escalate=off applies to the direct pipeline only";

/// Decide what `asked` does to `target` for `provenance`.
pub(crate) fn decide(
    asked: Option<EscalateMode>,
    target: Target<'_>,
    provenance: &Provenance,
) -> Result<RiskChange, ArchonError> {
    assert!(!target.pipeline.is_empty(), "an item runs a named pipeline");
    match asked {
        None => Ok(RiskChange::Keep),
        Some(EscalateMode::On) if target.current.is_some() => Ok(RiskChange::Clear),
        Some(EscalateMode::On) => Ok(RiskChange::Keep),
        Some(EscalateMode::Off) => grant(target, provenance),
    }
}

fn grant(target: Target<'_>, provenance: &Provenance) -> Result<RiskChange, ArchonError> {
    if target.pipeline != DEFAULT_PIPELINE {
        return Err(ArchonError::Invalid(format!(
            "{DIRECT_ONLY}; this item runs {:?}, whose review already covers risk",
            target.pipeline
        )));
    }
    if target.reshaped {
        return Err(ArchonError::Invalid(format!(
            "{DIRECT_ONLY}, as queued: a steer reshaped this item's stages; enqueue the work \
             afresh to accept its risk"
        )));
    }
    let Provenance::Operator(cited) = provenance else {
        return Err(ArchonError::Forbidden(OPERATOR_ONLY.into()));
    };
    refuse_external(target)?;
    if target.current.is_some() {
        return Ok(RiskChange::Keep);
    }
    Ok(RiskChange::Set(cited.clone()))
}

/// Refuse escalate=off for an item whose work an outsider, a plan or archond
/// wrote: a GitHub request, an imported issue, an initiative member or a fix.
fn refuse_external(target: Target<'_>) -> Result<(), ArchonError> {
    let afresh = "enqueue the work afresh, as a standalone item of your own, to accept its risk";
    if let Some(thread) = target.origin {
        return Err(ArchonError::Forbidden(format!(
            "this item was queued for the GitHub request {}: an item queued for an external \
             request never gets escalate=off; {afresh}",
            thread.url()
        )));
    }
    if let Some(issue) = target.imported {
        return Err(ArchonError::Forbidden(format!(
            "this item was imported from the GitHub issue https://{}/{}/issues/{}, whose \
             words are its brief: like an external request it never gets escalate=off; {afresh}",
            issue.host, issue.repo, issue.number
        )));
    }
    if let Some(key) = target.import_key {
        return Err(ArchonError::Forbidden(format!(
            "this item was queued under the import key {key:?}, so a GitHub issue's words \
             are its brief: like an external request it never gets escalate=off; {afresh}"
        )));
    }
    if target.derived {
        return Err(ArchonError::Forbidden(format!(
            "this item is a restack fix or refresh archond queued for another item's work: \
             escalate=off is an operator grant for one standalone item; {afresh}"
        )));
    }
    if let Some(initiative) = target.initiative {
        return Err(ArchonError::Forbidden(format!(
            "this item is a member of initiative {initiative}: escalate=off is an operator \
             grant for one standalone item, never for an initiative's planned work; {afresh}"
        )));
    }
    Ok(())
}

/// [`decide`] for `item` as it stands, on the pipeline a steer switched it to.
pub(crate) async fn decide_for(
    ctx: &DaemonContext,
    item: &QueueItem,
    asked: Option<EscalateMode>,
    provenance: &Provenance,
) -> Result<RiskChange, ArchonError> {
    if asked.is_none() {
        return Ok(RiskChange::Keep);
    }
    let (switched, reshaped, linked, key, derived) = {
        let store = ctx.store.lock().await;
        let switched = crate::executor::steer::switched_to(&store, item)?;
        let reshaped = crate::executor::steer::reshaped(&store, item)?;
        let key = store.import_key_of(&item.id)?;
        let derived = generated_fix(&store, &item.id)?;
        (
            switched,
            reshaped,
            imported_link(&store, item)?,
            key,
            derived,
        )
    };
    let target = Target {
        pipeline: switched.as_deref().unwrap_or(&item.pipeline),
        origin: item.origin.as_ref(),
        imported: item.imported_from.as_deref().or(linked.as_ref()),
        import_key: key.as_deref(),
        derived,
        initiative: item.initiative.as_ref(),
        current: item.risk_acceptance.as_deref(),
        reshaped,
    };
    decide(asked, target, provenance)
}

/// Whether `id` is a restack fix or refresh archond queued itself, not an
/// item its caller queued `onto` another item's branch.
fn generated_fix(store: &archon_queue::Store, id: &QueueItemId) -> Result<bool, ArchonError> {
    let fix = store.stack_fix(id)?;
    let onto = store.onto_branch(id)?;
    assert!(
        onto.is_none() || fix.is_some(),
        "an onto item is indexed as a fix"
    );
    Ok(fix.is_some() && onto.is_none())
}

/// The issue `item` was imported from by its `imported` link: an item
/// imported before `imported_from` was recorded has only that.
fn imported_link(
    store: &archon_queue::Store,
    item: &QueueItem,
) -> Result<Option<GithubRef>, ArchonError> {
    if item.imported_from.is_some() {
        return Ok(None);
    }
    let links = store.item_links(&item.id)?;
    let imported = links
        .into_iter()
        .find(|link| link.relation == LinkRelation::Imported);
    assert!(
        imported.as_ref().is_none_or(|link| link.item == item.id),
        "a link of this item"
    );
    Ok(imported.map(|link| link.reference))
}

/// Refuse `change` of an item whose build has started or succeeded: that
/// build keeps the prompt it started with, and its PR and outcome say so.
pub(crate) fn check_unstarted(item: &QueueItem, change: &RiskChange) -> Result<(), ArchonError> {
    assert_eq!(
        item.risk_accepted,
        item.risk_acceptance.is_some(),
        "the flag follows the citation"
    );
    if *change == RiskChange::Keep {
        return Ok(());
    }
    let started = item.state.is_active() || matches!(item.state, QueueState::Succeeded { .. });
    if !started {
        return Ok(());
    }
    Err(ArchonError::InvalidTransition(format!(
        "item {} is {}: its build keeps the prompt it started with, so change escalate while \
         it is queued, or with retry_item",
        item.id,
        item.state.kind()
    )))
}

/// What a change of an item's acceptance tells: the note for its history,
/// the acceptance whose `escalate=off` entry must exist (the one set or the
/// one cleared), and for a clear its own `escalate=on` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RiskNote {
    pub text: String,
    pub granted: RiskAcceptance,
    pub cleared: Option<FeedEntry>,
}

/// Apply `change` to `item`; what it tells when it changed.
pub(crate) fn apply(item: &mut QueueItem, change: &RiskChange) -> Option<RiskNote> {
    let note = match change {
        RiskChange::Keep => return None,
        RiskChange::Clear => {
            // A concurrent change may have cleared it already: nothing to tell.
            let cleared = item.risk_acceptance.as_deref()?.clone();
            item.set_risk_acceptance(None);
            let text = format!(
                "escalate of {} turned back on: risky work escalates again.",
                item.id
            );
            let entry = audit_clear(&item.id, &cleared, "escalate=on asked");
            RiskNote {
                text,
                granted: cleared,
                cleared: Some(entry),
            }
        }
        RiskChange::Set(cited) => {
            item.set_risk_acceptance(Some(cited.clone()));
            let text = format!(
                "escalate of {} turned off: {}. Its direct build lists the risks it takes \
                 instead of escalating.",
                item.id,
                cited.line()
            );
            RiskNote {
                text,
                granted: cited.clone(),
                cleared: None,
            }
        }
    };
    assert_eq!(
        item.risk_accepted,
        matches!(change, RiskChange::Set(_)),
        "the item follows the change"
    );
    Some(note)
}

/// Clear the acceptance of an item a steer moved off the direct pipeline's
/// own stages; what that tells when it held one.
pub(crate) fn clear_on_reshape(item: &mut QueueItem, why: &str) -> Option<RiskNote> {
    let cleared = item.risk_acceptance.as_deref()?.clone();
    item.set_risk_acceptance(None);
    assert!(!item.risk_accepted, "a reshaped item escalates again");
    let text = format!(
        "{why}, so its {} no longer applies: escalate is on again and risky work escalates.",
        cleared.line()
    );
    let entry = audit_clear(&item.id, &cleared, why);
    Some(RiskNote {
        text,
        granted: cleared,
        cleared: Some(entry),
    })
}

/// Post `note` to the item's history and write its Authority feed entries.
/// The change is already stored: a failed entry is logged, and a build start
/// or daemon start restores a missing set entry ([`ensure_audited`]).
pub(crate) async fn announce(ctx: &DaemonContext, id: &QueueItemId, note: &RiskNote) {
    super::items::post_note(ctx, id, &note.text).await;
    let mut written = Vec::new();
    let result = {
        let mut store = ctx.store.lock().await;
        write_note(&mut store, id, note, &mut written)
    };
    crate::feed::publish(ctx, written);
    if let Err(error) = result {
        tracing::error!(item = %id, %error, "escalate change not written to the Authority feed");
    }
}

/// Write `note`'s entries: the set's once, then any clear's, which cites it.
fn write_note(
    store: &mut archon_queue::Store,
    id: &QueueItemId,
    note: &RiskNote,
    written: &mut Vec<archon_core::notify::FeedItem>,
) -> Result<(), ArchonError> {
    written.extend(record_set(store, id, &note.granted)?);
    let Some(entry) = &note.cleared else {
        return Ok(());
    };
    assert!(
        matches!(entry, FeedEntry::Authority { action, .. } if action == "escalate=on"),
        "a clear's own entry"
    );
    written.push(store.append_feed(entry.clone(), archon_core::now())?);
    Ok(())
}

/// Append the `escalate=off` entry of `set` on item `id` with its marker, in
/// one transaction, unless the marker says it is there: so never twice.
fn record_set(
    store: &mut archon_queue::Store,
    id: &QueueItemId,
    set: &RiskAcceptance,
) -> Result<Option<archon_core::notify::FeedItem>, ArchonError> {
    let (key, marker) = (audit_key(id), marker(set));
    if store.kv_get(&key)?.as_deref() == Some(marker.as_str()) {
        return Ok(None);
    }
    let entry = audit_set(id, set);
    let written = store.append_feed_with_kv(entry, archon_core::now(), &[(&key, &marker)])?;
    assert!(
        matches!(written.entry, FeedEntry::Authority { .. }),
        "an Authority entry"
    );
    Ok(Some(written))
}

/// Make sure the acceptance `item` holds has its Authority entry before its
/// build takes the risk: restore a missing one, or refuse to start.
pub(crate) async fn ensure_audited(
    ctx: &DaemonContext,
    item: &QueueItem,
) -> Result<(), ArchonError> {
    let Some(set) = item.risk_acceptance.as_deref() else {
        return Ok(());
    };
    assert!(item.risk_accepted, "the flag follows the citation");
    let restored = record_set(&mut *ctx.store.lock().await, &item.id, set).map_err(|error| {
        error.with_detail(&format!(
            "item {} holds {} with no Authority entry, so its build does not start",
            item.id,
            set.line()
        ))
    })?;
    if let Some(restored) = restored {
        tracing::warn!(item = %item.id, "restored the Authority entry of an accepted risk");
        crate::feed::publish(ctx, vec![restored]);
    }
    Ok(())
}

/// At daemon start, restore the entry of every acceptance stored without
/// one, as a crash between the item's write and its entry leaves it. One
/// that fails is logged and never stops recovery: its build start refuses.
pub(crate) async fn restore_audits(ctx: &DaemonContext) -> Result<(), ArchonError> {
    let accepted = ctx.store.lock().await.risk_accepted_items()?;
    for id in accepted {
        let item = ctx.store.lock().await.item(&id);
        let restored = match item {
            Ok(item) => {
                assert_eq!(item.id, id, "the item asked for");
                ensure_audited(ctx, &item).await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = restored {
            tracing::error!(item = %id, %error, "accepted risk's Authority entry not restored; its build will not start without it");
        }
    }
    Ok(())
}

/// The kv key marking which acceptance of item `id` has its Authority entry.
fn audit_key(id: &QueueItemId) -> String {
    format!("risk_audit:{id}")
}

/// The marker of `set`: the moment it was set, which a later grant changes.
fn marker(set: &RiskAcceptance) -> String {
    set.set_at
        .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

/// The operator message `accepted` cites, as the Authority feed shows it.
fn evidence(accepted: &RiskAcceptance) -> OperatorMessage {
    OperatorMessage {
        agent: None,
        seq: accepted.inbox.unwrap_or(0),
        channel: accepted.channel.clone(),
        text: accepted.quote.clone(),
        at: accepted.said_at,
    }
}

/// The feed entry for a set as stored on item `id`, whichever way the
/// operator asked: the authority request's own entry names no new item.
fn audit_set(id: &QueueItemId, set: &RiskAcceptance) -> FeedEntry {
    assert!(
        !set.quote.trim().is_empty(),
        "a set cites the operator's words"
    );
    FeedEntry::Authority {
        evidence: evidence(set),
        action: "escalate=off".into(),
        result: format!("applied to {id}: {}", set.line()),
        before: json!({"item": id, "risk_acceptance": null}),
        after: json!({"item": id, "risk_acceptance": set}),
    }
}

/// The feed entry for clearing `cleared`, citing the acceptance it ends.
fn audit_clear(id: &QueueItemId, cleared: &RiskAcceptance, why: &str) -> FeedEntry {
    assert!(!why.trim().is_empty(), "a clear says why");
    FeedEntry::Authority {
        evidence: evidence(cleared),
        action: "escalate=on".into(),
        result: format!("applied to {id}: {} cleared ({why})", cleared.line()),
        before: json!({"item": id, "risk_acceptance": cleared}),
        after: json!({"item": id, "risk_acceptance": null}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use archon_core::authority::OperatorChannel;

    fn cited(channel: OperatorChannel) -> RiskAcceptance {
        let message = OperatorMessage {
            agent: None,
            seq: 14,
            channel,
            text: "it is a POC, build it on direct and accept the risk".into(),
            at: archon_core::now(),
        };
        RiskAcceptance::cited(
            &message,
            "build it on direct and accept the risk",
            message.at,
        )
        .expect("a quote")
    }

    fn direct() -> Target<'static> {
        Target {
            pipeline: DEFAULT_PIPELINE,
            origin: None,
            imported: None,
            import_key: None,
            derived: false,
            initiative: None,
            current: None,
            reshaped: false,
        }
    }

    fn thread(number: u64) -> GithubThread {
        GithubThread {
            repository: serde_json::from_str("\"o/r\"").unwrap(),
            number: std::num::NonZeroU64::new(number).unwrap(),
        }
    }

    #[test]
    fn the_knob_left_out_changes_nothing_for_anyone() {
        for who in [
            Provenance::Agent,
            Provenance::Operator(cited(OperatorChannel::Cli)),
        ] {
            assert_eq!(decide(None, direct(), &who).unwrap(), RiskChange::Keep);
        }
    }

    #[test]
    fn only_the_operator_turns_escalation_off() {
        let refused = decide(Some(EscalateMode::Off), direct(), &Provenance::Agent).unwrap_err();
        assert!(matches!(refused, ArchonError::Forbidden(_)), "{refused}");
        assert!(refused.to_string().contains("operator-only"), "{refused}");
        let operator = Provenance::Operator(cited(OperatorChannel::AetherChat));
        let set = decide(Some(EscalateMode::Off), direct(), &operator).unwrap();
        let RiskChange::Set(acceptance) = set else {
            panic!("an operator citation sets it")
        };
        assert_eq!(acceptance.cite(), "inbox 14");
        let cli = Provenance::of(Authority::Operator);
        assert!(matches!(
            decide(Some(EscalateMode::Off), direct(), &cli).unwrap(),
            RiskChange::Set(_)
        ));
        for agent in [
            Authority::Orchestrator,
            Authority::Daemon,
            Authority::Unknown,
        ] {
            assert_eq!(Provenance::of(agent), Provenance::Agent);
        }
    }

    #[test]
    fn turning_escalation_back_on_is_a_tightening_anyone_may_ask_for() {
        let held = cited(OperatorChannel::ArchonChat);
        let accepted = Target {
            current: Some(&held),
            ..direct()
        };
        let on = Some(EscalateMode::On);
        assert_eq!(
            decide(on, accepted, &Provenance::Agent).unwrap(),
            RiskChange::Clear
        );
        assert_eq!(
            decide(on, direct(), &Provenance::Agent).unwrap(),
            RiskChange::Keep
        );
        let adaptive = Target {
            pipeline: "adaptive",
            ..direct()
        };
        assert_eq!(
            decide(on, adaptive, &Provenance::Agent).unwrap(),
            RiskChange::Keep
        );
    }

    #[test]
    fn other_pipelines_refuse_escalate_off() {
        let operator = Provenance::Operator(cited(OperatorChannel::AetherChat));
        for pipeline in ["adaptive", "swarm"] {
            let target = Target {
                pipeline,
                ..direct()
            };
            let refused = decide(Some(EscalateMode::Off), target, &operator).unwrap_err();
            assert!(refused.to_string().contains(DIRECT_ONLY), "{refused}");
        }
        let reshaped = Target {
            reshaped: true,
            ..direct()
        };
        let refused = decide(Some(EscalateMode::Off), reshaped, &operator).unwrap_err();
        assert!(refused.to_string().contains("reshaped"), "{refused}");
    }

    #[test]
    fn an_external_request_never_gets_escalate_off() {
        let origin = thread(7);
        let target = Target {
            origin: Some(&origin),
            ..direct()
        };
        let on_thread = OperatorChannel::Github {
            repository: origin.repository.clone(),
            number: 7,
            login: "lead".into(),
        };
        for channel in [OperatorChannel::AetherChat, on_thread, OperatorChannel::Cli] {
            let operator = Provenance::Operator(cited(channel));
            let refused = decide(Some(EscalateMode::Off), target, &operator).unwrap_err();
            assert!(
                refused.to_string().contains("external request"),
                "{refused}"
            );
        }
        assert_eq!(
            decide(Some(EscalateMode::On), target, &Provenance::Agent).unwrap(),
            RiskChange::Keep
        );
    }

    #[test]
    fn an_import_an_initiative_member_or_a_fix_never_gets_escalate_off() {
        let issue = GithubRef {
            host: "github.com".into(),
            repo: "o/r".into(),
            number: 9,
            kind: archon_core::protocol::github_links::GithubKind::Issue,
        };
        let imported = Target {
            imported: Some(&issue),
            ..direct()
        };
        let initiative = InitiativeId::new();
        let member = Target {
            initiative: Some(&initiative),
            ..direct()
        };
        let keyed = Target {
            import_key: Some("github:github.com/o/r#9"),
            ..direct()
        };
        let derived = Target {
            derived: true,
            ..direct()
        };
        let operator = Provenance::Operator(cited(OperatorChannel::Cli));
        for (target, said) in [
            (
                imported,
                "imported from the GitHub issue https://github.com/o/r/issues/9",
            ),
            (keyed, "import key \"github:github.com/o/r#9\""),
            (derived, "restack fix or refresh"),
            (member, "member of initiative"),
        ] {
            let refused = decide(Some(EscalateMode::Off), target, &operator).unwrap_err();
            assert!(matches!(refused, ArchonError::Forbidden(_)), "{refused}");
            assert!(refused.to_string().contains(said), "{refused}");
            assert_eq!(
                decide(Some(EscalateMode::On), target, &Provenance::Agent).unwrap(),
                RiskChange::Keep
            );
        }
    }

    #[test]
    fn a_reshape_clears_the_acceptance_with_a_note() {
        let mut item =
            crate::knobs::tests::queued_on("direct", archon_core::autonomy::ReviewLevel::None);
        assert_eq!(clear_on_reshape(&mut item, "switched"), None);
        let note = apply(
            &mut item,
            &RiskChange::Set(cited(OperatorChannel::AetherChat)),
        )
        .unwrap();
        assert!(note.text.contains("risk accepted by operator (inbox 14)"));
        assert_eq!(note.cleared, None, "a set writes only its own entry");
        let FeedEntry::Authority { action, result, .. } = audit_set(&item.id, &note.granted) else {
            panic!("a cited set is in the Authority feed with its item: {note:?}");
        };
        assert_eq!(action, "escalate=off");
        assert!(
            result.contains(&format!("applied to {}", item.id)),
            "{result}"
        );
        assert_eq!(item.escalate(), EscalateMode::Off);
        let note = clear_on_reshape(&mut item, "it was switched to adaptive").unwrap();
        assert!(note.text.contains("no longer applies"), "{note:?}");
        assert_eq!(
            note.granted.inbox,
            Some(14),
            "a clear first makes sure of its set"
        );
        let Some(FeedEntry::Authority {
            action, evidence, ..
        }) = note.cleared
        else {
            panic!("a clear is in the Authority feed: {note:?}");
        };
        assert_eq!((action.as_str(), evidence.seq), ("escalate=on", 14));
        assert!(!item.risk_accepted && item.risk_acceptance.is_none());
        let cli = RiskAcceptance::from_cli(archon_core::now());
        let note = apply(&mut item, &RiskChange::Set(cli.clone()));
        assert_eq!(
            note.unwrap().granted,
            cli,
            "a CLI set is in the Authority feed"
        );
    }
}
