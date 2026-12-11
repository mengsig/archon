//! `AetherBackend` and the typed commands against the fake daemon:
//! idempotent stage creation, task outcome mapping, and resubscribing from
//! a cursor after the connection drops.

mod common;

use std::sync::Arc;

use archon_aether::fake::{self, Scripted};
use archon_aether::wire::{self, EventQuery};
use archon_aether::{AetherBackend, AetherLink};
use archon_core::aether_ids::{AetherAgentId, AetherTaskId};
use archon_core::config::ModelsConfig;
use archon_core::error::ArchonError;
use archon_core::model::{Effort, ModelChoice};
use archon_core::policy::ModelPolicy;
use archon_core::ports::{
    AgentBackend, AgentUpdate, CheckedOn, CostBilling, DescendantState, NetworkPolicy,
    RunNodeRequest, SpawnRequest,
};
use archon_core::run::StageOutcome;
use common::{AGENT, RUN, TASK, WAIT, completed, connect};

/// The run node the stage request names as its parent.
const NODE: &str = "agt_01BX5ZZKBKACTAV9WEVGEMMVRZ";
use serde_json::{Value, json};

fn spawn_request() -> SpawnRequest {
    SpawnRequest {
        references: Vec::new(),
        host_context: Default::default(),
        idempotency_key: "stg_01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        role: "archon-stage:direct/implement".into(),
        name: "implement · the thing".into(),
        objective: "implement the thing".into(),
        instructions: "stage contract".into(),
        choice: ModelChoice {
            model: "claude-code/claude-opus-5-5".parse().unwrap(),
            effort: Effort::High,
            tier: None,
        },
        workspace: "/work/tree".into(),
        repository: Some("repo".into()),
        repository_root: None,
        labels: [("archon.item".to_owned(), "qi_1".to_owned())].into(),
        hidden_tools: vec!["mcp__archon__enqueue".into()],
        leaf: true,
        cost_budget_usd: Some(5.0),
        aether_cost_budget: None,
        cost_billing: None,
        deadline: None,
        attach_run: None,
        parent: Some(AetherAgentId::parse(NODE).unwrap()),
        network: Some(NetworkPolicy::Denied),
        keep: false,
        delegation_policy: None,
    }
}

fn node_request() -> RunNodeRequest {
    RunNodeRequest {
        host_context: Default::default(),
        idempotency_key: "prun_01ARZ3NDEKTSV4RRFFQ69G5FAV:node:1".into(),
        role: "archon-run:direct".into(),
        name: "the thing".into(),
        model: "claude-code/claude-opus-5-5".parse().unwrap(),
        workspace: "/work/tree".into(),
        repository: Some("repo".into()),
        repository_root: None,
        network: NetworkPolicy::Denied,
        labels: [("archon.item".to_owned(), "qi_1".to_owned())].into(),
        attach_run: None,
    }
}

async fn fake_aether() -> (tempfile::TempDir, fake::FakeAether) {
    let (dir, fake) = common::fake_aether().await;
    fake.set_default(
        "list_models",
        fake::Scripted::reply(
            "models",
            json!([{
                "model": {"provider": "claude-code", "model": "claude-opus-5-5"},
                "capabilities": {"cost": null},
            }]),
        ),
    );
    fake.set_default(
        "providers",
        fake::Scripted::reply(
            "providers",
            json!([
                {"provider": "claude-code", "protocol": "claude-code", "engine": true},
                {"provider": "codex", "protocol": "codex", "engine": true},
            ]),
        ),
    );
    (dir, fake)
}

async fn backend(fake: &fake::FakeAether, policy: ModelPolicy) -> AetherBackend {
    let link = Arc::new(AetherLink::new());
    link.replace(Some(Arc::new(connect(fake).await))).unwrap();
    AetherBackend::new(link, policy)
}

fn any_model() -> ModelPolicy {
    ModelsConfig::default().policy()
}

#[tokio::test]
async fn budgeted_codex_stage_spawns_without_an_unenforceable_aether_cost_budget() {
    let (_dir, fake) = fake_aether().await;
    // Use the model-list shape from the checked-in protocol schema. Archon's
    // current ModelInfo drops the capabilities supplied by Aether.
    fake.set_default(
        "list_models",
        Scripted::reply(
            "models",
            json!([{
                "model": {"provider": "codex", "model": "gpt-6-luna"},
                "name": "GPT-6 Luna", "provider_name": "Codex",
                "configured": true, "is_default": true,
                "capabilities": {
                    "context_window": 200_000, "max_output_tokens": 32_000,
                    "cost": null,
                },
            }]),
        ),
    );
    fake.set_responder(
        "create_agent",
        Arc::new(|frame| {
            assert_eq!(frame["model"]["provider"], "codex");
            assert_eq!(frame["model"]["model"], "gpt-6-luna");
            // Match Aether's check_cost_budget refusal for a provider that
            // reports no dollar cost; a create without a cap is accepted.
            if !frame["config"]["cost_budget"].is_null() {
                return Scripted::refuse(
                    "invalid_argument",
                    "provider codex reports no dollar cost, so a cost budget on it could never be enforced; set token_budget instead",
                );
            }
            Scripted::reply("agent", fake::agent(AGENT, Some(TASK)))
        }),
    );
    fake.set_default(
        "get_task",
        Scripted::reply(
            "task",
            fake::task(TASK, Some(AGENT), RUN, json!({"state": "assigned"})),
        ),
    );
    let backend = backend(&fake, any_model()).await;
    let mut request = spawn_request();
    request.choice.model = "codex/gpt-6-luna".parse().unwrap();
    request.choice.effort = Effort::Low;
    request.cost_budget_usd = None;
    let uncapped = backend.spawn(request.clone()).await.unwrap();

    request.idempotency_key.push_str(":budgeted");
    request.cost_budget_usd = Some(2.0);
    let budgeted = backend.spawn(request).await;
    assert!(
        budgeted.is_ok(),
        "a $2 Archon item budget must not cause an unenforceable Aether cost_budget: {budgeted:?}"
    );
    assert_eq!(budgeted.unwrap(), uncapped);
    let creates = fake.received_named("create_agent");
    assert_eq!(creates.len(), 2);
    assert!(creates[1]["config"]["cost_budget"].is_null());
}

#[tokio::test]
async fn spawn_sends_the_keyed_create_and_reads_task_and_run() {
    let (_dir, fake) = fake_aether().await;
    fake.set_default(
        "create_agent",
        Scripted::reply("agent", fake::agent(AGENT, Some(TASK))),
    );
    let task = fake::task(TASK, Some(AGENT), RUN, json!({"state": "assigned"}));
    fake.set_default("get_task", Scripted::reply("task", task));
    let backend = backend(&fake, any_model()).await;

    let spawned = backend.spawn(spawn_request()).await.unwrap();
    assert_eq!(spawned.agent.as_str(), AGENT);
    assert_eq!(spawned.task.as_str(), TASK);
    assert_eq!(spawned.run.as_str(), RUN);

    // A retry after a lost acknowledgement sends the same key again.
    let again = backend.spawn(spawn_request()).await.unwrap();
    assert_eq!(again, spawned);
    let creates = fake.received_named("create_agent");
    assert_eq!(creates.len(), 2);
    assert_eq!(
        creates[0]["idempotency_key"],
        "stg_01ARZ3NDEKTSV4RRFFQ69G5FAV"
    );
    assert_eq!(creates[0], creates[1].clone().with_req(&creates[0]));
    assert_create_shape(&creates[0]);
    assert_eq!(fake.received_named("get_task")[0]["id"], TASK);
}

/// The persisted network is what the frame states, whatever Aether's
/// default is now: a child may not widen its node, and a replay under the
/// key must repeat the frame.
#[tokio::test]
async fn spawn_states_the_persisted_network_without_asking_aether() {
    let (_dir, fake) = fake_aether().await;
    fake.set_default(
        "status",
        Scripted::reply("status", json!({"network_default": "allowed"})),
    );
    fake.set_default(
        "create_agent",
        Scripted::reply("agent", fake::agent(AGENT, Some(TASK))),
    );
    let task = fake::task(TASK, Some(AGENT), RUN, json!({"state": "assigned"}));
    fake.set_default("get_task", Scripted::reply("task", task));
    let backend = backend(&fake, any_model()).await;

    backend.spawn(spawn_request()).await.unwrap();
    let create = &fake.received_named("create_agent")[0];
    assert_eq!(create["scope"]["network"], "denied");
    assert!(fake.received_named("status").is_empty());
}

/// A record from before the network was persisted is sent as that daemon
/// sent it: with Aether's default of the moment.
#[tokio::test]
async fn a_request_without_a_persisted_network_states_aethers_default() {
    let (_dir, fake) = fake_aether().await;
    fake.set_default(
        "status",
        Scripted::reply("status", json!({"network_default": "denied"})),
    );
    fake.set_default(
        "create_agent",
        Scripted::reply("agent", fake::agent(AGENT, Some(TASK))),
    );
    let task = fake::task(TASK, Some(AGENT), RUN, json!({"state": "assigned"}));
    fake.set_default("get_task", Scripted::reply("task", task));
    let backend = backend(&fake, any_model()).await;

    let mut legacy = spawn_request();
    legacy.network = None;
    backend.spawn(legacy).await.unwrap();
    let create = &fake.received_named("create_agent")[0];
    assert_eq!(create["scope"]["network"], "denied");
    assert_eq!(fake.received_named("status").len(), 1);
}

/// A create checked on one connection is sent on that one only: after a
/// reconnect it is refused before any frame, and nothing but the create is
/// awaited, a legacy request stating the default read before its check.
#[tokio::test]
async fn a_checked_create_goes_out_only_on_its_connection() {
    let (_dir, fake) = fake_aether().await;
    fake.set_default(
        "create_agent",
        Scripted::reply("agent", fake::agent(AGENT, Some(TASK))),
    );
    let task = fake::task(TASK, Some(AGENT), RUN, json!({"state": "assigned"}));
    fake.set_default("get_task", Scripted::reply("task", task));
    let link = Arc::new(AetherLink::new());
    link.replace(Some(Arc::new(connect(&fake).await))).unwrap();
    let stale = link.generation().unwrap();
    link.replace(Some(Arc::new(connect(&fake).await))).unwrap();
    let backend = AetherBackend::new(Arc::clone(&link), any_model());
    let on = |connection| CheckedOn {
        connection,
        network_default: NetworkPolicy::Allowed,
        aliases: Default::default(),
    };
    let legacy = || SpawnRequest {
        aether_cost_budget: Some(true),
        network: None,
        ..spawn_request()
    };

    let refused = backend.spawn_on(legacy(), on(stale)).await;
    assert!(
        matches!(refused, Err(ArchonError::Unavailable(_))),
        "{refused:?}"
    );
    let current = on(link.generation().unwrap());
    let unpriced = backend.spawn_on(spawn_request(), current.clone()).await;
    assert!(
        matches!(unpriced, Err(ArchonError::Invalid(_))),
        "{unpriced:?}"
    );
    assert!(
        fake.received_named("create_agent").is_empty(),
        "no frame sent"
    );

    backend.spawn_on(legacy(), current).await.unwrap();
    let creates = fake.received_named("create_agent");
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0]["scope"]["network"], "allowed");
    let asked = ["status", "list_models", "providers"].map(|c| fake.received_named(c).len());
    assert_eq!(asked, [0, 0, 0], "nothing awaited after a check");
}

#[tokio::test]
async fn network_default_reads_aethers_status() {
    let (_dir, fake) = fake_aether().await;
    fake.script(
        "status",
        Scripted::reply("status", json!({"network_default": "denied"})),
    );
    fake.script("status", Scripted::reply("status", json!({})));
    let backend = backend(&fake, any_model()).await;
    assert_eq!(
        backend.network_default().await.unwrap(),
        NetworkPolicy::Denied
    );
    assert_eq!(
        backend.network_default().await.unwrap(),
        NetworkPolicy::Allowed,
        "a daemon predating the field ships allowed"
    );
}

fn assert_create_shape(create: &Value) {
    assert_eq!(create["role"], "archon-stage:direct/implement");
    assert_eq!(create["objective"], "implement the thing");
    assert_eq!(create["start"], true);
    assert_eq!(
        create["parent"], NODE,
        "stage agents sit under the run node"
    );
    assert_eq!(create["name"], "implement · the thing");
    assert_eq!(
        create["model"],
        json!({"provider": "claude-code", "model": "claude-opus-5-5"})
    );
    assert_eq!(create["scope"]["workspace_root"], "/work/tree");
    assert_eq!(create["scope"]["labels"]["archon.item"], "qi_1");
    // Aether denies network to an explicit scope that does not state it;
    // the request states what it persisted.
    assert_eq!(create["scope"]["network"], "denied");
    assert_eq!(create["approval"], json!({"require_for": []}));
    let config = &create["config"];
    assert_eq!(config["instructions"], "stage contract");
    assert_eq!(config["effort"], "high");
    assert_eq!(config["leaf"], true);
    assert_eq!(config["cost_budget"], 5.0);
    assert_eq!(
        config["tools"],
        json!({"mode": "except", "names": ["mcp__archon__enqueue"]})
    );
}

trait WithReq {
    fn with_req(self, other: &Value) -> Value;
}

impl WithReq for Value {
    /// The same frame under `other`'s request id, to compare bodies.
    fn with_req(mut self, other: &Value) -> Value {
        self["req"] = other["req"].clone();
        self
    }
}

#[tokio::test]
async fn spawn_refuses_a_disallowed_model_without_calling_aether() {
    let (_dir, fake) = fake_aether().await;
    let only_codex = ModelPolicy::from_lists(&["codex/astra".parse().unwrap()], &[], None);
    let backend = backend(&fake, only_codex).await;
    let error = backend.spawn(spawn_request()).await.unwrap_err();
    assert!(matches!(error, ArchonError::Policy(_)));
    assert!(fake.received_named("create_agent").is_empty());
}

#[tokio::test]
async fn spawn_fails_loudly_when_aether_makes_no_task() {
    let (_dir, fake) = fake_aether().await;
    fake.script(
        "create_agent",
        Scripted::reply("agent", fake::agent(AGENT, None)),
    );
    let backend = backend(&fake, any_model()).await;
    let error = backend.spawn(spawn_request()).await.unwrap_err();
    assert!(error.to_string().contains("without a task"), "{error}");
    assert!(fake.received_named("get_task").is_empty());
}

#[tokio::test]
async fn run_nodes_are_created_passive_and_keyed() {
    let (_dir, fake) = fake_aether().await;
    fake.script(
        "create_agent",
        Scripted::reply("agent", fake::agent(NODE, None)),
    );
    let backend = backend(&fake, any_model()).await;
    let node = backend.create_run_node(node_request()).await.unwrap();
    assert_eq!(node.agent.as_str(), NODE);
    assert_eq!(node.run.as_str(), fake::FAKE_RUN, "the run its stages join");
    let create = &fake.received_named("create_agent")[0];
    assert_eq!(
        create["idempotency_key"],
        "prun_01ARZ3NDEKTSV4RRFFQ69G5FAV:node:1"
    );
    assert_eq!(create["role"], "archon-run:direct");
    assert_eq!(create["name"], "the thing");
    assert_eq!(create["start"], false);
    assert!(create.get("objective").is_none() && create.get("parent").is_none());
    assert_eq!(create["scope"]["workspace_root"], "/work/tree");
    assert_eq!(
        create["scope"]["network"], "denied",
        "the request's, not the fake's `allowed` default"
    );
    assert_eq!(create["approval"], json!({"require_for": []}));
    assert_eq!(create["config"]["leaf"], false);
    assert_eq!(create["config"]["tools"]["mode"], "except");
    assert!(
        fake.received_named("get_task").is_empty(),
        "a node has no task"
    );
    assert!(fake.received_named("status").is_empty());
}

/// Aether's default changing between a node's lost reply and its replay
/// must not change the frame: the key would be refused and the node lost.
#[tokio::test]
async fn a_replayed_node_create_repeats_the_frame_after_the_default_changed() {
    let (_dir, fake) = fake_aether().await;
    fake.set_default(
        "status",
        Scripted::reply("status", json!({"network_default": "denied"})),
    );
    fake.script("create_agent", Scripted::Silent);
    fake.set_default(
        "create_agent",
        Scripted::reply("agent", fake::agent(NODE, None)),
    );
    let link = Arc::new(AetherLink::new());
    let options = archon_aether::client::ClientOptions {
        request_timeout: std::time::Duration::from_millis(200),
        ..Default::default()
    };
    let client = archon_aether::client::AetherClient::connect_with(&fake.endpoint(), options)
        .await
        .unwrap();
    link.replace(Some(Arc::new(client))).unwrap();
    let backend = AetherBackend::new(link, any_model());

    let lost = backend.create_run_node(node_request()).await.unwrap_err();
    assert!(matches!(lost, ArchonError::Unavailable(_)), "{lost}");
    fake.set_default(
        "status",
        Scripted::reply("status", json!({"network_default": "allowed"})),
    );
    let node = backend.create_run_node(node_request()).await.unwrap();
    assert_eq!(node.agent.as_str(), NODE);
    let creates = fake.received_named("create_agent");
    assert_eq!(creates.len(), 2);
    assert_eq!(creates[0], creates[1].clone().with_req(&creates[0]));
    assert_eq!(creates[1]["scope"]["network"], "denied");
}

#[tokio::test]
async fn a_run_node_given_a_task_is_a_protocol_error() {
    let (_dir, fake) = fake_aether().await;
    fake.script(
        "create_agent",
        Scripted::reply("agent", fake::agent(NODE, Some(TASK))),
    );
    let backend = backend(&fake, any_model()).await;
    let error = backend.create_run_node(node_request()).await.unwrap_err();
    assert!(matches!(error, ArchonError::Protocol(_)), "{error}");
    assert!(error.to_string().contains("passive"), "{error}");
}

#[tokio::test]
async fn a_run_node_without_a_run_is_a_protocol_error() {
    let (_dir, fake) = fake_aether().await;
    let mut runless = fake::agent(NODE, None);
    runless.as_object_mut().unwrap().remove("run");
    fake.script("create_agent", Scripted::reply("agent", runless));
    let backend = backend(&fake, any_model()).await;
    let error = backend.create_run_node(node_request()).await.unwrap_err();
    assert!(matches!(error, ArchonError::Protocol(_)), "{error}");
    assert!(error.to_string().contains("has no run"), "{error}");
}

#[tokio::test]
async fn is_live_reads_the_agent_state_and_treats_unknown_as_dead() {
    let (_dir, fake) = fake_aether().await;
    let mut cancelled = fake::agent(NODE, None);
    cancelled["status"] = json!({"state": "cancelled", "reason": "done"});
    fake.script(
        "get_agent",
        Scripted::reply("agent", fake::agent(NODE, None)),
    );
    fake.script("get_agent", Scripted::reply("agent", cancelled));
    fake.script("get_agent", Scripted::refuse("not_found", "no such agent"));
    fake.script("get_agent", Scripted::refuse("invalid_argument", "bad id"));
    let backend = backend(&fake, any_model()).await;
    let node = AetherAgentId::parse(NODE).unwrap();
    assert!(backend.is_live(&node).await.unwrap(), "ready is live");
    assert!(!backend.is_live(&node).await.unwrap(), "cancelled is dead");
    assert!(!backend.is_live(&node).await.unwrap(), "unknown is dead");
    let error = backend.is_live(&node).await.unwrap_err();
    assert!(!matches!(error, ArchonError::NotFound(_)), "{error}");
}

/// Only Aether's `running` is a turn in progress; waiting and ready agents
/// take a message, and a read that fails or names an unknown state is no answer.
#[tokio::test]
async fn agent_turn_reads_aethers_state_and_a_failed_read_refuses() {
    let (_dir, fake) = fake_aether().await;
    let states = [
        "running",
        "waiting",
        "ready",
        "completed",
        "failed",
        "cancelled",
    ];
    for (at, state) in states.iter().enumerate() {
        let mut agent = fake::agent(NODE, None);
        agent["status"] = json!({ "state": state });
        if at % 2 == 0 {
            agent["engine_session"] = json!("ses_1");
        }
        fake.script("get_agent", Scripted::reply("agent", agent));
    }
    let mut unknown = fake::agent(NODE, None);
    unknown["status"] = json!({ "state": "hibernating" });
    fake.script("get_agent", Scripted::reply("agent", unknown));
    fake.script("get_agent", Scripted::refuse("not_found", "no such agent"));
    let backend = backend(&fake, any_model()).await;
    let node = AetherAgentId::parse(NODE).unwrap();
    let mut read = Vec::new();
    for _ in states {
        let state = backend.agent_turn(&node).await.unwrap();
        read.push((state.turn, state.session));
    }
    use archon_core::ports::AgentTurn::{Ended, Gone, Idle, Running};
    let want = [(Running, true), (Idle, false), (Idle, true), (Ended, false)];
    assert_eq!(read[..4], want);
    assert_eq!(read[4..], [(Ended, true), (Gone, false)]);
    // A state Archon does not know says nothing of the turn: never guessed.
    let error = backend.agent_turn(&node).await.unwrap_err();
    assert!(
        matches!(&error, ArchonError::Protocol(why) if why.contains("hibernating")),
        "{error}"
    );
    let error = backend.agent_turn(&node).await.unwrap_err();
    assert!(matches!(error, ArchonError::NotFound(_)), "{error}");
}

#[tokio::test]
async fn is_stopped_takes_only_a_final_state_or_a_forgotten_agent() {
    let (_dir, fake) = fake_aether().await;
    let with_status = |status| {
        let mut agent = fake::agent(NODE, None);
        agent["status"] = status;
        Scripted::reply("agent", agent)
    };
    fake.script("get_agent", with_status(json!({"state": "failed"})));
    fake.script("get_agent", with_status(json!({"state": "running"})));
    fake.script("get_agent", with_status(json!({"state": "bogus"})));
    fake.script("get_agent", with_status(json!({})));
    fake.script("get_agent", Scripted::refuse("not_found", "no such agent"));
    fake.script("get_agent", Scripted::refuse("invalid_argument", "bad id"));
    let backend = backend(&fake, any_model()).await;
    let node = AetherAgentId::parse(NODE).unwrap();
    assert!(
        backend.is_stopped(&node).await.unwrap(),
        "failed is stopped"
    );
    assert!(!backend.is_stopped(&node).await.unwrap(), "running is not");
    assert!(!backend.is_stopped(&node).await.unwrap(), "bogus is not");
    assert!(!backend.is_stopped(&node).await.unwrap(), "none is not");
    assert!(
        backend.is_stopped(&node).await.unwrap(),
        "a forgotten agent is"
    );
    let error = backend.is_stopped(&node).await.unwrap_err();
    assert!(!matches!(error, ArchonError::NotFound(_)), "{error}");
}

#[tokio::test]
async fn update_agent_patches_only_what_the_update_names() {
    let (_dir, fake) = fake_aether().await;
    fake.set_default(
        "update_agent",
        Scripted::reply("agent", fake::agent(AGENT, None)),
    );
    let backend = backend(&fake, any_model()).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let deadline = archon_core::now();
    let update = AgentUpdate {
        choice: Some(ModelChoice {
            model: "claude-code/claude-opus-5-5".parse().unwrap(),
            effort: Effort::High,
            tier: None,
        }),
        cost_budget_usd: Some(7.5),
        deadline: Some(deadline),
    };
    backend.update_agent(&agent, update).await.unwrap();
    let longer = AgentUpdate {
        deadline: Some(deadline),
        ..AgentUpdate::default()
    };
    backend.update_agent(&agent, longer).await.unwrap();

    let sent = fake.received_named("update_agent");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["id"], AGENT);
    let patch = json!({
        "model": {"provider": "claude-code", "model": "claude-opus-5-5"},
        "effort": "high",
        "cost_budget": 7.5,
        "deadline": {"set": deadline},
    });
    assert_eq!(sent[0]["patch"], patch);
    assert_eq!(sent[1]["patch"], json!({"deadline": {"set": deadline}}));
}

/// A subtree update is sent only to an aetherd that lists `subtree_update`;
/// a keyed one carries its key and no `subtree`.
#[tokio::test]
async fn a_subtree_update_needs_the_feature_and_a_keyed_one_carries_its_key() {
    let (_dir, fake) = fake_aether().await;
    fake.set_default(
        "update_agent",
        Scripted::reply("agent", fake::agent(AGENT, None)),
    );
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let later = AgentUpdate {
        deadline: Some(archon_core::now()),
        cost_budget_usd: Some(9.0),
        ..AgentUpdate::default()
    };
    let old = backend(&fake, any_model()).await;
    assert!(!old.supports_subtree_update().await.unwrap());
    let error = old.update_subtree(&agent, later.clone()).await.unwrap_err();
    assert!(matches!(error, ArchonError::Unavailable(_)), "{error}");
    assert!(fake.received_named("update_agent").is_empty());
    old.update_agent_keyed(&agent, later.clone(), "ntf_1:agt_helper")
        .await
        .unwrap();

    fake.set_features(vec![archon_aether::wire::SUBTREE_UPDATE_FEATURE.into()]);
    let new = backend(&fake, any_model()).await;
    assert!(new.supports_subtree_update().await.unwrap());
    new.update_subtree(&agent, later).await.unwrap();
    let sent = fake.received_named("update_agent");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["idempotency_key"], "ntf_1:agt_helper");
    assert!(sent[0].get("subtree").is_none(), "{}", sent[0]);
    assert_eq!(sent[1]["subtree"], true);
    assert!(sent[1].get("idempotency_key").is_none(), "{}", sent[1]);
    assert_eq!(sent[1]["patch"]["cost_budget"], 9.0);
}

#[tokio::test]
async fn update_agent_refuses_a_disallowed_model_without_calling_aether() {
    let (_dir, fake) = fake_aether().await;
    let only_codex = ModelPolicy::from_lists(&["codex/astra".parse().unwrap()], &[], None);
    let backend = backend(&fake, only_codex).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let update = AgentUpdate {
        choice: Some(spawn_request().choice),
        ..AgentUpdate::default()
    };
    let error = backend.update_agent(&agent, update).await.unwrap_err();
    assert!(matches!(error, ArchonError::Policy(_)), "{error}");
    assert!(fake.received_named("update_agent").is_empty());
}

#[tokio::test]
async fn interrupt_reports_whether_a_turn_was_running() {
    let (_dir, fake) = fake_aether().await;
    let interrupted =
        |was_running: bool| Scripted::reply("interrupted", json!({"was_running": was_running}));
    fake.script("interrupt", interrupted(true));
    fake.script("interrupt", interrupted(false));
    fake.script("interrupt", Scripted::refuse("not_found", "no such agent"));
    let backend = backend(&fake, any_model()).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    assert!(backend.interrupt(&agent).await.unwrap());
    assert!(!backend.interrupt(&agent).await.unwrap());
    let error = backend.interrupt(&agent).await.unwrap_err();
    assert!(matches!(error, ArchonError::NotFound(_)), "{error}");
    let sent = fake.received_named("interrupt");
    assert_eq!(sent.len(), 3);
    assert!(sent.iter().all(|command| command["agent"] == AGENT));
}

/// An agent kept for its stage's fix loop outlives its task; any other ends
/// with it (ARCHITECTURE §6.7).
#[tokio::test]
async fn only_a_kept_agent_is_created_long_lived() {
    let (_dir, fake) = fake_aether().await;
    fake.set_default(
        "create_agent",
        Scripted::reply("agent", fake::agent(AGENT, Some(TASK))),
    );
    let task = fake::task(TASK, Some(AGENT), RUN, json!({"state": "assigned"}));
    fake.set_default("get_task", Scripted::reply("task", task));
    let backend = backend(&fake, any_model()).await;
    backend.spawn(spawn_request()).await.unwrap();
    let kept = SpawnRequest {
        references: Vec::new(),
        keep: true,
        ..spawn_request()
    };
    backend.spawn(kept).await.unwrap();
    let creates = fake.received_named("create_agent");
    assert_eq!(creates.len(), 2);
    assert_eq!(creates[0]["config"]["long_lived"], false);
    assert_eq!(creates[1]["config"]["long_lived"], true);
}

/// One event of agent `AGENT`, as `get_events` lists it.
fn agent_event(seq: u64, kind: Value) -> Value {
    json!({
        "id": format!("evt_{seq}"), "seq": seq, "at": "2026-10-14T10:00:00Z",
        "actor": {"type": "system"}, "agent_id": AGENT, "run": RUN, "kind": kind,
    })
}

/// The delivery of `text` to the agent's inbox as item `item`.
fn delivered(seq: u64, item: u64, text: &str) -> Value {
    let kind = json!({
        "kind": "message", "message_id": "msg_1", "from": {"actor": "system"},
        "content": [{"type": "text", "text": text}],
    });
    let item = json!({
        "id": "inb_1", "agent_id": AGENT, "seq": item,
        "delivered_at": "2026-10-14T10:00:00Z", "kind": kind,
    });
    agent_event(seq, json!({"type": "inbox.delivered", "item": item}))
}

/// The delivery of Archon's `note` to the agent's inbox as item `item`.
fn noted(seq: u64, item: u64, note: &str) -> Value {
    let kind = json!({
        "kind": "external_trigger", "source": "archon", "operator": false,
        "payload": {"note": note},
    });
    let item = json!({
        "id": "inb_1", "agent_id": AGENT, "seq": item,
        "delivered_at": "2026-10-14T10:00:00Z", "kind": kind,
    });
    agent_event(seq, json!({"type": "inbox.delivered", "item": item}))
}

fn said(seq: u64, text: &str) -> Value {
    let content = json!([{"type": "text", "text": text}]);
    let kind = json!({"type": "agent.message", "role": "assistant", "content": content});
    agent_event(seq, kind)
}

fn idle_agent() -> Value {
    let mut agent = fake::agent(AGENT, None);
    agent["status"] = json!({"state": "waiting", "condition": {"on": "inbox"}});
    agent
}

/// A resumed agent has no task: its answer is the last thing it said in the
/// turn that took the message, once it waits for its inbox again.
#[tokio::test]
async fn a_resumed_agents_answer_is_read_once_its_turn_ended() {
    const FINDINGS: &str = "Fix the two findings.";
    let (_dir, fake) = fake_aether().await;
    let backend = backend(&fake, any_model()).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let events = |events: Vec<Value>| Scripted::reply("events", json!(events));
    let consumed = agent_event(
        11,
        json!({"type": "inbox.consumed", "up_to": 4, "items": []}),
    );

    // Still in its turn: nothing is read.
    fake.script(
        "get_agent",
        Scripted::reply("agent", fake::agent(AGENT, None)),
    );
    assert_eq!(
        backend.resumed_outcome(&agent, FINDINGS).await.unwrap(),
        None
    );
    assert!(fake.received_named("get_events").is_empty());

    // Idle, but no turn took the message yet.
    fake.script("get_agent", Scripted::reply("agent", idle_agent()));
    fake.script("get_events", events(vec![delivered(10, 4, FINDINGS)]));
    fake.script("get_events", events(vec![]));
    assert_eq!(
        backend.resumed_outcome(&agent, FINDINGS).await.unwrap(),
        None
    );

    // Idle after the turn that took it: its last word is the outcome.
    fake.script("get_agent", Scripted::reply("agent", idle_agent()));
    fake.script("get_events", events(vec![delivered(10, 4, FINDINGS)]));
    let turn = vec![
        consumed,
        said(12, "On it."),
        said(13, "Fixed both in src/a.rs."),
    ];
    fake.script("get_events", events(turn));
    let outcome = backend.resumed_outcome(&agent, FINDINGS).await.unwrap();
    assert_eq!(outcome, Some(completed_outcome("Fixed both in src/a.rs.")));
    let reads = fake.received_named("get_events");
    assert_eq!(reads.len(), 4);
    assert_eq!(reads[3]["after"], 10, "read forward from the delivery");
    let own = reads.iter().all(|read| read["query"]["agent"] == AGENT);
    assert!(own, "only the agent's own events are asked for: {reads:?}");
}

/// A kept agent is resumed by Archon's note: its answer is read from the
/// turn that took the note, and another source's same text is not it.
#[tokio::test]
async fn a_resumed_agents_answer_follows_archons_note() {
    const FINDINGS: &str = "Fix the two findings.";
    let (_dir, fake) = fake_aether().await;
    let backend = backend(&fake, any_model()).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let events = |events: Vec<Value>| Scripted::reply("events", json!(events));
    let mut foreign = noted(9, 3, FINDINGS);
    foreign["kind"]["item"]["kind"]["source"] = json!("webhook");
    fake.script("get_agent", Scripted::reply("agent", idle_agent()));
    fake.script("get_events", events(vec![foreign, noted(10, 4, FINDINGS)]));
    let turn = vec![
        agent_event(
            11,
            json!({"type": "inbox.consumed", "up_to": 4, "items": []}),
        ),
        said(12, "Fixed both."),
    ];
    fake.script("get_events", events(turn));
    let outcome = backend.resumed_outcome(&agent, FINDINGS).await.unwrap();
    assert_eq!(outcome, Some(completed_outcome("Fixed both.")));
    let reads = fake.received_named("get_events");
    assert_eq!(reads[1]["after"], 10, "read forward from Archon's note");
}

/// A steer an earlier archond sent as a message and left owed is marked after the
/// upgrade, and Aether keeps the unmarked first delivery under its key: the
/// attempt anchored on the marked text still reads its answer from that delivery.
#[tokio::test]
async fn a_marked_legacy_anchor_reads_the_answer_to_its_unmarked_delivery() {
    const STEER: &str = "Archon steer: the brief of your task was amended.\n\nUse v2.";
    let (_dir, fake) = fake_aether().await;
    let backend = backend(&fake, any_model()).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let events = |events: Vec<Value>| Scripted::reply("events", json!(events));
    fake.script("get_agent", Scripted::reply("agent", idle_agent()));
    fake.script("get_events", events(vec![delivered(10, 4, STEER)]));
    let turn = vec![
        agent_event(
            11,
            json!({"type": "inbox.consumed", "up_to": 4, "items": []}),
        ),
        said(12, "Moved to v2."),
    ];
    fake.script("get_events", events(turn));
    let marked = format!("{} {STEER}", archon_core::ports::UNKNOWN_PROVENANCE);
    let outcome = backend.resumed_outcome(&agent, &marked).await.unwrap();
    assert_eq!(outcome, Some(completed_outcome("Moved to v2.")), "not lost");
    let reads = fake.received_named("get_events");
    assert_eq!(reads[1]["after"], 10, "read forward from that delivery");
}

fn completed_outcome(summary: &str) -> StageOutcome {
    StageOutcome::Completed {
        summary: summary.into(),
        structured: None,
    }
}

/// A kept agent that cannot answer fails its attempt as infrastructure, so
/// a fresh agent replaces it.
#[tokio::test]
async fn a_resumed_agent_that_cannot_answer_is_lost() {
    let (_dir, fake) = fake_aether().await;
    let backend = backend(&fake, any_model()).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let mut cancelled = fake::agent(AGENT, None);
    cancelled["status"] = json!({"state": "cancelled", "reason": "gone"});
    fake.script("get_agent", Scripted::reply("agent", cancelled));
    fake.script("get_agent", Scripted::refuse("not_found", "no such agent"));
    // Idle, and Aether never recorded the message it was resumed with.
    fake.script("get_agent", Scripted::reply("agent", idle_agent()));
    fake.script("get_events", Scripted::reply("events", json!([])));
    // Idle after a turn that took the message and said nothing.
    fake.script("get_agent", Scripted::reply("agent", idle_agent()));
    let found = vec![delivered(10, 4, "Fix it.")];
    fake.script("get_events", Scripted::reply("events", json!(found)));
    let silent = vec![agent_event(
        11,
        json!({"type": "inbox.consumed", "up_to": 4, "items": []}),
    )];
    fake.script("get_events", Scripted::reply("events", json!(silent)));
    for case in ["cancelled", "unknown", "no delivery", "silent turn"] {
        let outcome = backend.resumed_outcome(&agent, "Fix it.").await.unwrap();
        assert!(
            matches!(&outcome, Some(StageOutcome::Failed { infra: true, error })
                if error.starts_with("the agent kept for this stage could not answer: ")),
            "{case}: {outcome:?}"
        );
    }
    fake.script("get_agent", Scripted::refuse("internal", "store is busy"));
    let error = backend
        .resumed_outcome(&agent, "Fix it.")
        .await
        .unwrap_err();
    assert!(!matches!(error, ArchonError::NotFound(_)), "{error}");
}

/// A resumed or woken agent Aether holds as failed keeps the error it failed
/// on, so a retry can wait out a cause that passes.
#[tokio::test]
async fn a_resumed_agent_that_failed_keeps_its_error() {
    let (_dir, fake) = fake_aether().await;
    let backend = backend(&fake, any_model()).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let mut failed = fake::agent(AGENT, None);
    failed["status"] = json!({"state": "failed", "error": "Auth: not logged in"});
    fake.script("get_agent", Scripted::reply("agent", failed));
    let outcome = backend.resumed_outcome(&agent, "Fix it.").await.unwrap();
    let Some(StageOutcome::Failed { infra: true, error }) = outcome else {
        panic!("lost: {outcome:?}");
    };
    assert!(
        error.ends_with("Aether holds it as failed: Auth: not logged in"),
        "{error}"
    );
}

/// A node request frozen before generations were labelled shares its labels
/// with its run's earlier nodes: only the create that landed is its own.
#[tokio::test]
async fn a_legacy_node_lookup_leaves_out_the_runs_earlier_nodes() {
    let (_dir, fake) = fake_aether().await;
    let request = node_request();
    let node = |id: &str, state: &str| {
        let mut agent = fake::agent(id, None);
        agent["role"] = json!(request.role);
        agent["scope"] = json!({"labels": request.labels});
        agent["status"] = json!({"state": state});
        agent
    };
    let (dead, landed) = (node(NODE, "cancelled"), node(AGENT, "ready"));
    let backend = backend(&fake, any_model()).await;
    let earlier = [AetherAgentId::parse(NODE).unwrap()];

    fake.script("list_agents", Scripted::reply("agents", json!([dead])));
    let unsent = backend.find_run_node(&request, &earlier).await.unwrap();
    assert_eq!(unsent, None, "the earlier node is not this create's");

    let both = json!([dead, landed]);
    fake.script("list_agents", Scripted::reply("agents", both.clone()));
    let found = backend.find_run_node(&request, &earlier).await.unwrap();
    assert_eq!(found.unwrap().agent.as_str(), AGENT);

    fake.script("list_agents", Scripted::reply("agents", both));
    let ambiguous = backend.find_run_node(&request, &[]).await;
    assert!(
        matches!(ambiguous, Err(ArchonError::Unavailable(_))),
        "{ambiguous:?}"
    );
}

/// The stop of a lead's helpers waits on this: the whole run is read once,
/// archived agents included, and only what sits beneath the agent is returned.
#[tokio::test]
async fn descendants_lists_the_agents_run_once_and_keeps_only_its_subtree() {
    let (_dir, fake) = fake_aether().await;
    let held = |id: &str, parent: &str, state: &str| {
        let mut agent = fake::agent(id, None);
        agent["parent"] = json!(parent);
        agent["status"] = json!({"state": state});
        agent["config"] = json!({"effort": "x_high", "deadline": "2026-10-27T10:00:00Z",
                                 "cost_budget": 4.5});
        agent
    };
    let listed = json!([
        fake::agent(NODE, None),
        held(AGENT, NODE, "completed"),
        held("agt_helper", AGENT, "running"),
        held("agt_other_stage", NODE, "running"),
    ]);
    fake.script(
        "get_agent",
        Scripted::reply("agent", fake::agent(AGENT, None)),
    );
    fake.script("list_agents", Scripted::reply("agents", listed));
    fake.script("get_agent", Scripted::refuse("not_found", "no such agent"));
    let backend = backend(&fake, any_model()).await;
    let lead = AetherAgentId::parse(AGENT).unwrap();

    let found = backend.descendants(&lead).await.unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].agent.as_str(), "agt_helper");
    assert_eq!(found[0].parent, lead);
    assert_eq!(found[0].state, DescendantState::Live);
    assert_eq!(found[0].effort, Some(Effort::XHigh));
    let deadline = "2026-10-27T10:00:00Z".parse().unwrap();
    assert_eq!(found[0].deadline, Some(deadline));
    assert_eq!(found[0].cost_budget_usd, Some(4.5));
    let query = &fake.received_named("list_agents")[0]["query"];
    assert_eq!(query["run"], fake::FAKE_RUN);
    assert_eq!(query["include_archived"], true);
    assert!(query.get("parent").is_none(), "one read, not one per agent");

    let forgotten = backend.descendants(&lead).await.unwrap();
    assert!(forgotten.is_empty(), "a forgotten agent left nothing");
    assert_eq!(fake.received_named("list_agents").len(), 1);
}

/// Aether's subtree pause and resume reach a live agent beneath an archived
/// helper, so the read of a tree's pause does too: Aether lists an archived
/// agent only when asked, and without it nothing links the grandchild.
#[tokio::test]
async fn a_tree_s_pause_is_read_through_an_archived_helper() {
    let (_dir, fake) = fake_aether().await;
    let member = |id: &str, parent: &str, state: &str, paused: bool| {
        let mut agent = fake::agent(id, None);
        agent["parent"] = json!(parent);
        agent["status"] = json!({"state": state});
        agent["paused"] = json!(paused);
        agent
    };
    let mut helper = member("agt_helper", AGENT, "completed", false);
    helper["archived"] = json!(true);
    let stored = [
        fake::agent(NODE, None),
        member(AGENT, NODE, "running", false),
        helper,
        member("agt_grandchild", "agt_helper", "waiting", true),
        member("agt_other_stage", NODE, "running", true),
    ];
    fake.set_default(
        "get_agent",
        Scripted::reply("agent", member(AGENT, NODE, "running", false)),
    );
    fake.set_responder(
        "list_agents",
        Arc::new(move |frame| {
            let all = frame["query"]["include_archived"] == json!(true);
            let listed = |agent: &&Value| all || agent["archived"] != json!(true);
            let agents: Vec<&Value> = stored.iter().filter(listed).collect();
            Scripted::reply("agents", json!(agents))
        }),
    );
    let backend = backend(&fake, any_model()).await;
    let lead = AetherAgentId::parse(AGENT).unwrap();

    let found = backend.tree_pause(&lead).await.unwrap();
    let paused: Vec<&str> = found.paused.iter().map(|m| m.agent.as_str()).collect();
    assert_eq!(paused, ["agt_grandchild"], "{found:?}");
    assert_eq!(found.paused[0].via, None, "paused alone, by someone else");
    assert_eq!(found.unpaused, vec![lead], "the lead runs: {found:?}");
    assert!(found.stamped.is_empty(), "{found:?}");
    let query = &fake.received_named("list_agents")[0]["query"];
    assert_eq!(query["run"], fake::FAKE_RUN);
    assert_eq!(fake.received_named("list_agents").len(), 1, "one read");
}

/// A tree whose lead is found but whose helpers cannot be listed is no tree
/// Aether forgot: the read fails as a refusal, never as `NotFound`.
#[tokio::test]
async fn a_tree_whose_helpers_cannot_be_listed_is_not_taken_for_gone() {
    let (_dir, fake) = fake_aether().await;
    fake.set_default(
        "get_agent",
        Scripted::reply("agent", fake::agent(AGENT, None)),
    );
    fake.script("list_agents", Scripted::refuse("not_found", "no such run"));
    let backend = backend(&fake, any_model()).await;
    let lead = AetherAgentId::parse(AGENT).unwrap();

    let read = backend.tree_pause(&lead).await;
    assert!(
        matches!(&read, Err(ArchonError::Aether(why)) if why.contains("could not be listed")),
        "{read:?}"
    );
    assert_eq!(
        fake.received_named("list_agents").len(),
        1,
        "the listing was asked"
    );
}

/// A delegated agent's effort is its config's; an agent Aether forgot, or
/// one whose config states none, has none.
#[tokio::test]
async fn agent_effort_reads_the_agents_config() {
    let (_dir, fake) = fake_aether().await;
    let mut helper = fake::agent(AGENT, None);
    helper["config"] = json!({"effort": "high"});
    fake.script("get_agent", Scripted::reply("agent", helper));
    fake.script(
        "get_agent",
        Scripted::reply("agent", fake::agent(AGENT, None)),
    );
    fake.script("get_agent", Scripted::refuse("not_found", "no such agent"));
    let backend = backend(&fake, any_model()).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    assert_eq!(
        backend.agent_effort(&agent).await.unwrap(),
        Some(Effort::High)
    );
    assert_eq!(
        backend.agent_effort(&agent).await.unwrap(),
        None,
        "none stated"
    );
    assert_eq!(
        backend.agent_effort(&agent).await.unwrap(),
        None,
        "forgotten"
    );
    assert_eq!(fake.received_named("get_agent").len(), 3);
}

#[tokio::test]
async fn spawn_without_a_connection_is_unavailable() {
    let backend = AetherBackend::new(Arc::new(AetherLink::new()), any_model());
    let error = backend.spawn(spawn_request()).await.unwrap_err();
    assert!(matches!(error, ArchonError::Unavailable(_)));
}

#[tokio::test]
async fn task_outcomes_map_every_settled_state() {
    let (_dir, fake) = fake_aether().await;
    let statuses = [
        json!({"state": "active"}),
        json!({"state": "blocked", "reason": "waiting on a child"}),
        json!({"state": "completed", "result": {"summary": "VERDICT: PASS", "artifacts": [],
            "structured": {"verdict": "pass"}}}),
        json!({"state": "failed", "error": "tests failed"}),
        json!({"state": "cancelled", "reason": "deadline"}),
    ];
    for status in statuses {
        fake.script(
            "get_task",
            Scripted::reply("task", fake::task(TASK, Some(AGENT), RUN, status)),
        );
    }
    let backend = backend(&fake, any_model()).await;
    let task = AetherTaskId::parse(TASK).unwrap();
    let mut outcomes = Vec::new();
    for _ in 0..5 {
        outcomes.push(backend.task_outcome(&task).await.unwrap());
    }
    assert_eq!(outcomes[0], None);
    assert_eq!(outcomes[1], None, "blocked is still open");
    let Some(StageOutcome::Completed {
        summary,
        structured,
    }) = &outcomes[2]
    else {
        panic!("expected completed, got {:?}", outcomes[2]);
    };
    assert_eq!(summary, "VERDICT: PASS");
    assert_eq!(structured.as_ref().unwrap()["verdict"], "pass");
    assert_eq!(
        outcomes[3],
        Some(StageOutcome::Failed {
            error: "tests failed".into(),
            infra: false
        })
    );
    assert_eq!(
        outcomes[4],
        Some(StageOutcome::Cancelled {
            reason: Some("deadline".into())
        })
    );
}

#[tokio::test]
async fn images_reach_a_protocol_19_aetherd_and_are_refused_below_it() {
    use archon_core::attachment::ImageAttachment;
    let image = ImageAttachment::encode(b"\x89PNG\r\n\x1a\npixels", Some("shot.png")).unwrap();
    let (_dir, fake) = fake_aether().await;
    fake.set_default("send_message", Scripted::reply("message_sent", json!({})));
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let client = connect(&fake).await;
    client
        .send_message(&agent, "", std::slice::from_ref(&image), "fd_1")
        .await
        .unwrap();
    let sent = fake.received_named("send_message").remove(0);
    assert_eq!(sent["content"], "");
    assert_eq!(sent["attachments"], json!([image]));

    let (_old_dir, old) = fake_aether().await;
    old.set_protocol_window(17, 18);
    let client = connect(&old).await;
    assert_eq!(client.welcome().protocol_version, 18);
    let refused = client
        .send_message(&agent, "see this", &[image], "fd_2")
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, ArchonError::Unavailable(why) if why.contains("images need 19")),
        "{refused}"
    );
    assert!(
        old.received_named("send_message").is_empty(),
        "nothing sent"
    );
}

#[tokio::test]
async fn the_backend_sends_attachments_and_leaves_the_frame_alone_without_them() {
    use archon_core::attachment::ImageAttachment;
    use archon_core::ports::AgentBackend as _;
    let image = ImageAttachment::encode(b"\x89PNG\r\n\x1a\npixels", Some("crop.png")).unwrap();
    let (_dir, fake) = fake_aether().await;
    fake.set_default("send_message", Scripted::reply("message_sent", json!({})));
    let backend = backend(&fake, any_model()).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    backend
        .send_message_with_attachments(
            &agent,
            "D1: make it blue",
            "k1",
            std::slice::from_ref(&image),
        )
        .await
        .unwrap();
    backend
        .send_message_with_attachments(&agent, "D2: nothing to see", "k2", &[])
        .await
        .unwrap();
    backend.send_message(&agent, "plain", "k3").await.unwrap();
    let sent = fake.received_named("send_message");
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0]["attachments"], json!([image]));
    assert_eq!(sent[0]["content"], "D1: make it blue");
    assert_eq!(sent[0]["idempotency_key"], "k1");
    assert!(sent[1].get("attachments").is_none(), "{}", sent[1]);
    assert_eq!(sent[1]["content"], "D2: nothing to see");
    assert_eq!(sent[1]["idempotency_key"], "k2");
    assert!(sent[2].get("attachments").is_none(), "{}", sent[2]);
    assert_eq!(sent[2]["content"], "plain");
}

/// A review note goes as a keyed trigger from Archon, never a message: Aether
/// labels a message on Archon's socket an authenticated operator instruction.
#[tokio::test]
async fn the_backend_sends_a_note_as_archons_trigger_and_keeps_a_refusal() {
    use archon_core::ports::AgentBackend as _;
    let (_dir, fake) = fake_aether().await;
    fake.set_default("trigger", Scripted::ok());
    fake.set_default("send_message", Scripted::reply("message_sent", json!({})));
    let backend = backend(&fake, any_model()).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let note = "These blocking findings are open.\n\n- agt_x:1: missing null check";
    backend
        .send_note(&agent, note, "archon:review-findings:k1")
        .await
        .unwrap();
    let sent = fake.received_named("trigger");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["agent"], AGENT);
    assert_eq!(sent[0]["source"], "archon");
    assert_eq!(sent[0]["payload"], json!({ "note": note }));
    assert_eq!(sent[0]["idempotency_key"], "archon:review-findings:k1");
    assert!(
        fake.received_named("send_message").is_empty(),
        "never a message"
    );

    let completed = format!("agent {AGENT} is completed");
    fake.script("trigger", Scripted::refuse("invalid_argument", &completed));
    let error = backend
        .send_note(&agent, note, "archon:review-findings:k2")
        .await
        .unwrap_err();
    assert!(error.to_string().contains(&completed), "{error}");
    assert!(
        !error.is_store(),
        "a refusal is Aether's, not the store's: {error}"
    );
}

/// An Archon before this one sent the same delivery as a message under the
/// same key, and its acknowledgement was lost. Aether keeps the key and
/// refuses the trigger: the message was this delivery, so nothing is resent
/// and nothing is lost. Any other refusal still fails the note.
#[tokio::test]
async fn a_note_already_delivered_as_a_message_before_an_upgrade_counts_as_sent() {
    use archon_core::ports::AgentBackend as _;
    let (_dir, fake) = fake_aether().await;
    let conflict = |key: &str, created: &str| {
        Scripted::refuse(
            "invalid_argument",
            &format!(
                "idempotency_key `{key}` already created a {created} on \
                 2026-11-27T10:00:00Z; a different request needs a new key"
            ),
        )
    };
    fake.script("trigger", conflict("stg_1:deadline-warning", "message"));
    fake.script("trigger", conflict("stg_1:record", "trigger"));
    fake.script("trigger", conflict("another-key", "message"));
    let backend = backend(&fake, any_model()).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();

    backend
        .send_note(&agent, "deadline soon", "stg_1:deadline-warning")
        .await
        .expect("the earlier message was this delivery");
    let other_shape = backend.send_note(&agent, "record?", "stg_1:record").await;
    assert!(
        other_shape.is_err(),
        "a trigger under the key is another note"
    );
    let other_key = backend.send_note(&agent, "record?", "stg_1:record").await;
    assert!(
        other_key.is_err(),
        "a conflict on another key is not this one"
    );
    assert_eq!(fake.received_named("trigger").len(), 3);
    assert!(
        fake.received_named("send_message").is_empty(),
        "never resent as a message"
    );
}

#[tokio::test]
async fn legacy_aether_receives_design_note_text_without_attachments() {
    let image = archon_core::attachment::ImageAttachment::encode(
        b"\x89PNG\r\n\x1a\npixels",
        Some("crop.png"),
    )
    .unwrap();
    let agent = AetherAgentId::parse(AGENT).unwrap();
    for version in [17, 18] {
        let (_dir, fake) = fake_aether().await;
        fake.set_protocol_window(17, version);
        fake.set_default("send_message", Scripted::reply("message_sent", json!({})));
        let backend = backend(&fake, any_model()).await;
        backend
            .send_message_with_attachments(
                &agent,
                "D1: make it blue",
                "k1",
                std::slice::from_ref(&image),
            )
            .await
            .unwrap();
        let sent = fake.received_named("send_message");
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0]["content"],
            "D1: make it blue\n\n(picture available to the operator only)"
        );
        assert_eq!(sent[0]["idempotency_key"], "k1");
        assert!(sent[0].get("attachments").is_none(), "{}", sent[0]);
    }
}

/// A tree pause and its resume are keyed subtree commands; a plain resume
/// is keyed too and names the one agent. A pause says which agents it moved.
#[tokio::test]
async fn a_pause_and_a_resume_carry_their_key_and_their_reach() {
    let (_dir, fake) = fake_aether().await;
    let moved = json!({"agents": [fake::agent(AGENT, Some(TASK))], "mid_turn": []});
    fake.script("pause", Scripted::reply("paused", moved));
    let none = json!({"agents": [], "mid_turn": []});
    fake.set_default("pause", Scripted::reply("paused", none));
    fake.set_default("resume", Scripted::reply("agents", json!([])));
    let client = connect(&fake).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let first = client.pause_tree(&agent, "pause_1").await.unwrap();
    assert_eq!(first, vec![agent.clone()], "the root it paused");
    let again = client.pause_tree(&agent, "pause_0").await.unwrap();
    assert!(again.is_empty(), "a tree paused already is not Archon's");
    client.resume_tree(&agent, "resume_1").await.unwrap();
    client.resume(&agent, "resume_2").await.unwrap();

    let reach = |frame: &Value| (frame["subtree"].clone(), frame["idempotency_key"].clone());
    let (pauses, resumes) = (fake.received_named("pause"), fake.received_named("resume"));
    assert_eq!((pauses.len(), resumes.len()), (2, 2));
    assert_eq!(pauses[0]["agent"], AGENT);
    assert_eq!(reach(&pauses[0]), (json!(true), json!("pause_1")));
    assert_eq!(reach(&resumes[0]), (json!(true), json!("resume_1")));
    assert_eq!(reach(&resumes[1]), (json!(false), json!("resume_2")));
}

#[tokio::test]
async fn typed_commands_send_what_architecture_4_3_says() {
    let (_dir, fake) = fake_aether().await;
    let sent = json!({"message": "msg_1"});
    fake.set_default(
        "send_message",
        Scripted::reply("message_sent", sent.clone()),
    );
    fake.set_default("reply_to_question", Scripted::reply("message_sent", sent));
    fake.set_default("trigger", Scripted::ok());
    fake.set_default("cancel", Scripted::ok());
    fake.set_default("mcp_servers", Scripted::reply("mcp_servers", json!([])));
    let client = connect(&fake).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    client
        .send_message(&agent, "hello", &[], "fd_1")
        .await
        .unwrap();
    client.reply_to_question(&agent, 7, "yes").await.unwrap();
    client
        .trigger(&agent, json!({"kind": "news"}), "tr_1")
        .await
        .unwrap();
    client.cancel(&agent, "operator").await.unwrap();
    client.refresh_mcp("archon").await.unwrap();

    let got = |cmd: &str| fake.received_named(cmd).remove(0);
    let message = got("send_message");
    assert_eq!(
        (&message["idempotency_key"], &message["subtree"]),
        (&json!("fd_1"), &json!(false))
    );
    let answer = got("reply_to_question");
    assert_eq!(answer["question_seq"], 7);
    assert_eq!(
        answer["idempotency_key"],
        format!("archon-answer-{AGENT}-7"),
        "keyed per question so a retried answer is not refused as stale"
    );
    let trigger = got("trigger");
    assert_eq!(
        (&trigger["source"], &trigger["idempotency_key"]),
        (&json!("archon"), &json!("tr_1"))
    );
    assert_eq!(got("cancel")["reason"], "operator");
    let mcp = got("mcp_servers");
    assert_eq!(
        (&mcp["refresh"], &mcp["server"]),
        (&json!(true), &json!("archon"))
    );
}

#[tokio::test]
async fn list_models_reads_aethers_nested_model_ref() {
    let (_dir, fake) = fake_aether().await;
    let models = json!([{
        "model": {"provider": "claude-code", "model": "claude-opus-5-5"},
        "name": "Opus 5.5", "provider_name": "Claude Code", "capabilities": {},
        "configured": true, "is_default": true
    }]);
    fake.script("list_models", Scripted::reply("models", models));
    let client = connect(&fake).await;
    let listed = client.list_models().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].model.to_string(), "claude-code/claude-opus-5-5");
    assert!(listed[0].configured && listed[0].is_default);
}

#[tokio::test]
async fn catalog_metadata_and_legacy_models_decode() {
    let (_dir, fake) = fake_aether().await;
    fake.script(
        "list_models",
        Scripted::reply(
            "models",
            json!([
                {"model": "codex/gpt-6.1-sol", "configured": true, "superseded_by": "gpt-6.2-sol"},
                {"model": "codex/gpt-6.2-sol", "configured": true}
            ]),
        ),
    );
    fake.script(
        "list_retired_models",
        Scripted::reply(
            "retired_models",
            json!([
                {"model": "codex/gpt-6-sol", "successor": "codex/gpt-6.2-sol"}
            ]),
        ),
    );
    let client = connect(&fake).await;
    let models = client.list_models().await.unwrap();
    assert_eq!(models[0].superseded_by.as_ref().unwrap(), "gpt-6.2-sol");
    assert!(models[1].superseded_by.is_none());
    let retired = client.list_retired_models().await.unwrap();
    assert_eq!(retired[0].model.to_string(), "codex/gpt-6-sol");
    assert_eq!(retired[0].successor.as_ref().unwrap(), "codex/gpt-6.2-sol");
}

/// `archive` names one agent and reads the `agents` it moved: that agent,
/// or none when it was archived already; any other agent is a protocol error.
#[tokio::test]
async fn archive_reads_the_agents_it_moved() {
    let (_dir, fake) = fake_aether().await;
    let replies = [
        Scripted::reply("agents", json!([fake::agent(AGENT, None)])),
        Scripted::reply("agents", json!([])),
        Scripted::reply("agents", json!([fake::agent(common::AGENT_2, None)])),
        Scripted::reply("agent", fake::agent(AGENT, None)),
        Scripted::refuse("invalid_transition", "agent is running"),
        Scripted::refuse("not_found", "no agent"),
    ];
    for reply in replies {
        fake.script("archive", reply);
    }
    let client = connect(&fake).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    client.archive(&agent).await.expect("moved");
    client.archive(&agent).await.expect("archived already");
    let other = client.archive(&agent).await.unwrap_err();
    assert!(
        matches!(&other, ArchonError::Protocol(m) if m.contains("moved another agent")),
        "{other:?}"
    );
    let kind = client.archive(&agent).await.unwrap_err();
    assert!(matches!(kind, ArchonError::Protocol(_)), "{kind:?}");
    let live = client.archive(&agent).await.unwrap_err();
    assert!(
        matches!(live, ArchonError::InvalidTransition(_)),
        "{live:?}"
    );
    let gone = client.archive(&agent).await.unwrap_err();
    assert!(matches!(gone, ArchonError::NotFound(_)), "{gone:?}");
    let sent = fake.received_named("archive");
    assert_eq!(sent.len(), 6);
    assert_eq!(sent[0]["target"], json!({"agent": AGENT}));
    assert_eq!(sent[0]["archived"], json!(true));
}

#[tokio::test]
async fn restart_must_return_a_successor() {
    let (_dir, fake) = fake_aether().await;
    fake.script(
        "restart",
        Scripted::reply("agent", fake::agent(AGENT, None)),
    );
    fake.script(
        "restart",
        Scripted::reply("agent", fake::agent(common::AGENT_2, None)),
    );
    let client = connect(&fake).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    assert!(matches!(
        client.restart(&agent).await,
        Err(ArchonError::Protocol(_))
    ));
    assert_eq!(
        client.restart(&agent).await.unwrap().id.as_str(),
        common::AGENT_2
    );
}

/// A read into history retention deleted names the span: by the
/// `history_expired` code from an aetherd that lists the feature (which it
/// uses only because Archon's hello asks for it), else in a `not_found` text.
#[tokio::test]
async fn expired_history_is_named_by_its_code_or_by_its_text() {
    use archon_aether::wire::ExpiredSpan;
    let (_dir, fake) = fake_aether().await;
    for at in 1..=6 {
        fake.push_event(completed(&format!("event {at}")));
    }
    fake.expire_history(2, 4);
    let older = connect(&fake).await;
    assert!(!older.welcome().supports_history_expired());
    fake.set_features(vec![archon_aether::wire::HISTORY_EXPIRED_FEATURE.into()]);
    let newer = connect(&fake).await;
    assert!(newer.welcome().supports_history_expired());

    for client in [&older, &newer] {
        let gap = client.expired_history(1, EventQuery::default()).await;
        assert_eq!(gap.unwrap(), ExpiredSpan::new(2, 4));
        let past = client.expired_history(4, EventQuery::default()).await;
        assert_eq!(past.unwrap(), None, "nothing expired after event 4");
    }
    fake.script("get_events", Scripted::refuse("not_found", "no such agent"));
    let other = older.expired_history(1, EventQuery::default()).await;
    assert!(matches!(other, Err(ArchonError::NotFound(_))), "{other:?}");
}

#[tokio::test]
async fn a_dropped_connection_resumes_from_the_cursor_on_a_new_one() {
    let (_dir, fake) = fake_aether().await;
    let first = connect(&fake).await;
    let mut sub = first.subscribe(None, EventQuery::default()).await.unwrap();
    fake.push_event(completed("one"));
    fake.push_event(completed("two"));
    let mut cursor = 0;
    for _ in 0..2 {
        cursor = sub.next().await.unwrap().seq;
    }
    fake.hangup(Some(("unavailable", "aetherd is shutting down")));
    let error = sub.next().await.unwrap_err().to_string();
    assert!(error.contains("shutting down"), "{error}");

    // Missed while disconnected; the daemon also restarted.
    fake.push_event(completed("three"));
    fake.push_event(completed("four"));
    fake.set_instance_id("fake-instance-2");
    let second = connect(&fake).await;
    assert_ne!(second.welcome().instance_id, first.welcome().instance_id);
    let mut resumed = second
        .subscribe(Some(cursor), EventQuery::default())
        .await
        .unwrap();
    assert_eq!(resumed.last_seq, cursor);
    let mut summaries = Vec::new();
    for _ in 0..2 {
        let event = resumed.next().await.unwrap();
        let Some(StageOutcome::Completed { summary, .. }) = event.kind.stage_outcome() else {
            panic!("expected task.completed, got {:?}", event.kind);
        };
        summaries.push((event.seq, summary));
    }
    assert_eq!(summaries, [(3, "three".to_owned()), (4, "four".to_owned())]);
    assert_eq!(fake.connections_accepted(), 2);
    tokio::time::timeout(WAIT, second.ping())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn hard_cost_budgets_follow_capabilities_and_protocols_not_provider_names() {
    let (_dir, fake) = fake_aether().await;
    fake.set_default(
        "get_task",
        Scripted::reply(
            "task",
            fake::task(TASK, Some(AGENT), RUN, json!({"state": "assigned"})),
        ),
    );
    fake.set_default(
        "create_agent",
        Scripted::reply("agent", fake::agent(AGENT, Some(TASK))),
    );
    let backend = backend(&fake, any_model()).await;
    for (protocol, engine, cost, expected) in [
        ("codex", true, json!({"input_per_mtok": 1.0}), false),
        ("claude-code", true, Value::Null, true),
        (
            "openai-responses",
            false,
            json!({"input_per_mtok": 1.0}),
            true,
        ),
        ("openai-responses", false, Value::Null, false),
        ("future-engine", true, json!({"input_per_mtok": 1.0}), false),
    ] {
        fake.set_default(
            "providers",
            Scripted::reply(
                "providers",
                json!([{
                    "provider": "custom", "protocol": protocol, "engine": engine,
                }]),
            ),
        );
        fake.set_default(
            "list_models",
            Scripted::reply(
                "models",
                json!([{
                    "model": {"provider": "custom", "model": "canonical"},
                    "aliases": ["alias"], "capabilities": {"cost": cost},
                }]),
            ),
        );
        let mut req = spawn_request();
        req.choice.model = "custom/alias".parse().unwrap();
        req.idempotency_key = format!("{protocol}:{expected}");
        backend.spawn(req).await.unwrap();
        let creates = fake.received_named("create_agent");
        let create = creates.last().unwrap();
        assert_eq!(
            create["config"]["cost_budget"],
            if expected { json!(5.0) } else { Value::Null }
        );
        // Archon always states the primary. Aether inherits a parent's
        // fallback chain only when the primary is inherited too.
        assert_eq!(create["model"]["model"], "alias");
        assert!(create.get("fallbacks").is_none());
        assert!(fake.received_named("get_agent").is_empty());
    }
}

#[tokio::test]
async fn unknown_budget_capabilities_require_estimates_and_never_send_a_hard_cap() {
    let (_dir, fake) = fake_aether().await;
    fake.set_default(
        "list_models",
        Scripted::reply(
            "models",
            json!([{
                "model": {"provider": "custom", "model": "unpriced"},
            }]),
        ),
    );
    fake.set_default("providers", Scripted::reply("providers", json!([])));
    let backend = backend(&fake, any_model()).await;
    let mut req = spawn_request();
    req.choice.model = "custom/unpriced".parse().unwrap();
    let error = backend.prepare_spawn(&mut req, false).await.unwrap_err();
    assert!(matches!(error, ArchonError::Policy(_)));
    assert!(
        error
            .to_string()
            .contains("count_estimated_cost is disabled")
    );
    assert!(fake.received_named("create_agent").is_empty());
    backend.prepare_spawn(&mut req, true).await.unwrap();
    assert_eq!(req.aether_cost_budget, Some(false));
    assert_eq!(req.cost_budget_usd, Some(5.0), "keep Archon's grant");
    // A restart that disables estimates must refuse a stored soft cap too.
    let error = backend.prepare_spawn(&mut req, false).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("count_estimated_cost is disabled")
    );
}

#[tokio::test]
async fn an_unbudgeted_spawn_does_not_query_capabilities() {
    let (_dir, fake) = fake_aether().await;
    fake.set_default(
        "create_agent",
        Scripted::reply("agent", fake::agent(AGENT, Some(TASK))),
    );
    fake.set_default(
        "get_task",
        Scripted::reply(
            "task",
            fake::task(TASK, Some(AGENT), RUN, json!({"state": "assigned"})),
        ),
    );
    let backend = backend(&fake, any_model()).await;
    let mut req = spawn_request();
    req.cost_budget_usd = None;
    backend.spawn(req).await.unwrap();
    assert!(fake.received_named("list_models").is_empty());
    assert!(fake.received_named("providers").is_empty());
}

#[tokio::test]
async fn clear_inspection_tells_then_resumes_only_the_agents_blocked_for_inspection() {
    const LEAD: &str = "agt_01BX5ZZKBKACTAV9WEVGEMMVS1";
    const BLOCKED: &str = "agt_01BX5ZZKBKACTAV9WEVGEMMVS2";
    const QUOTA: &str = "agt_01BX5ZZKBKACTAV9WEVGEMMVS3";
    let (_dir, fake) = fake_aether().await;
    let mut lead = fake::agent(LEAD, Some(TASK));
    lead["status"] = json!({"state": "waiting", "condition": {"on": "task", "id": TASK}});
    let mut blocked = fake::agent(BLOCKED, None);
    blocked["parent"] = json!(LEAD);
    blocked["status"] = json!({"state": "blocked", "reason":
        {"block": "inspection", "detail": "a tool call started before the restart"}});
    let mut quota = fake::agent(QUOTA, None);
    quota["parent"] = json!(LEAD);
    quota["status"] = json!({"state": "blocked", "reason": {"block": "exhausted", "detail": "x"}});
    fake.set_default("get_agent", Scripted::reply("agent", lead.clone()));
    fake.set_default(
        "list_agents",
        Scripted::reply("agents", json!([lead, blocked.clone(), quota])),
    );
    fake.set_default("trigger", Scripted::ok());
    fake.set_default("resume", Scripted::reply("agents", json!([blocked])));
    let backend = backend(&fake, any_model()).await;
    let lead_id = AetherAgentId::parse(LEAD).unwrap();

    let pulse = backend.pulse(&lead_id).await.unwrap().expect("a tree");
    assert!(
        pulse.inspection && pulse.held && pulse.held_for_cause,
        "{pulse:?}"
    );
    let resumed = backend
        .clear_inspection(&lead_id, "check the state first", "inspect:1")
        .await
        .unwrap();

    assert_eq!(resumed, [AetherAgentId::parse(BLOCKED).unwrap()]);
    assert!(
        fake.received_named("send_message").is_empty(),
        "never a message"
    );
    let told = fake.received_named("trigger");
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0]["agent"], BLOCKED);
    assert_eq!(told[0]["source"], "archon", "Archon's own note");
    assert_eq!(told[0]["payload"], json!({"note": "check the state first"}));
    let order: Vec<String> = fake
        .received()
        .iter()
        .filter_map(|frame| frame["cmd"].as_str().map(str::to_owned))
        .filter(|cmd| cmd == "trigger" || cmd == "resume")
        .collect();
    assert_eq!(order, ["trigger", "resume"], "told before it runs");
    let resume = &fake.received_named("resume")[0];
    assert_eq!(resume["agent"], BLOCKED);
    assert_eq!(resume["subtree"], false, "a subtree resume skips them");
    let key = format!("inspect:1:{BLOCKED}:resume");
    assert_eq!(resume["idempotency_key"], key, "keyed by the clear");
}

/// Aether's resume only unpauses a paused agent, so one keeps its inspection
/// block and quota hold: neither is sent a resume that would undo the pause.
#[tokio::test]
async fn a_paused_agent_is_sent_no_resume_for_an_inspection_or_a_quota_hold() {
    let (_dir, fake) = fake_aether().await;
    let mut inspected = fake::agent(AGENT, Some(TASK));
    inspected["paused"] = json!(true);
    inspected["status"] =
        json!({"state": "blocked", "reason": {"block": "inspection", "detail": "x"}});
    fake.set_default("get_agent", Scripted::reply("agent", inspected.clone()));
    fake.set_default("list_agents", Scripted::reply("agents", json!([inspected])));
    fake.set_default("trigger", Scripted::ok());
    let backend = backend(&fake, any_model()).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let pulse = backend.pulse(&agent).await.unwrap().expect("a tree");
    assert!(pulse.held, "a paused tree is held, not stalled: {pulse:?}");
    let resumed = backend
        .clear_inspection(&agent, "check the state first", "inspect:1")
        .await
        .unwrap();
    assert!(resumed.is_empty(), "{resumed:?}");
    assert!(fake.received_named("trigger").is_empty(), "not told yet");

    let mut exhausted = fake::agent(AGENT, None);
    exhausted["paused"] = json!(true);
    exhausted["status"] = json!({"state": "blocked", "reason":
        {"block": "exhausted", "class": "quota_exhausted", "detail": "x"}});
    fake.set_default("get_agent", Scripted::reply("agent", exhausted));
    let waits = backend
        .release_quota_hold(&agent, "Archon switched your review.", "q:1")
        .await
        .unwrap_err();
    assert!(matches!(waits, ArchonError::Unavailable(_)), "{waits:?}");
    assert!(fake.received_named("resume").is_empty(), "never resumed");
}

#[tokio::test]
async fn a_refused_resume_is_an_error_not_a_resumed_agent() {
    let (_dir, fake) = fake_aether().await;
    let mut blocked = fake::agent(AGENT, Some(TASK));
    blocked["status"] =
        json!({"state": "blocked", "reason": {"block": "inspection", "detail": "x"}});
    fake.set_default("get_agent", Scripted::reply("agent", blocked.clone()));
    fake.set_default("list_agents", Scripted::reply("agents", json!([blocked])));
    fake.set_default("trigger", Scripted::ok());
    fake.script(
        "resume",
        Scripted::refuse("invalid_argument", "agent is not under inspection"),
    );
    let backend = backend(&fake, any_model()).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let error = backend
        .clear_inspection(&agent, "check the state first", "inspect:1")
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("not under inspection"),
        "{error}"
    );
}

/// Two agents are blocked for inspection and someone resumes the first after
/// the tree is read: its refusal is no failure, and the second is resumed.
#[tokio::test]
async fn a_refusal_for_an_agent_resumed_meanwhile_is_skipped() {
    const HELPER: &str = "agt_01BX5ZZKBKACTAV9WEVGEMMVS2";
    let (_dir, fake) = fake_aether().await;
    let inspection = json!({"state": "blocked", "reason": {"block": "inspection", "detail": "x"}});
    let mut lead = fake::agent(AGENT, Some(TASK));
    lead["status"] = inspection.clone();
    let mut helper = fake::agent(HELPER, None);
    helper["parent"] = json!(AGENT);
    helper["status"] = inspection;
    let mut running = lead.clone();
    running["status"] = json!({"state": "running"});
    fake.script("get_agent", Scripted::reply("agent", lead.clone()));
    fake.script("get_agent", Scripted::reply("agent", running));
    fake.set_default(
        "list_agents",
        Scripted::reply("agents", json!([lead, helper])),
    );
    fake.set_default("trigger", Scripted::ok());
    fake.script(
        "resume",
        Scripted::refuse("invalid_argument", "agent is not under inspection"),
    );
    fake.script("resume", Scripted::reply("agents", json!([helper])));
    let backend = backend(&fake, any_model()).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let resumed = backend
        .clear_inspection(&agent, "check the state first", "inspect:1")
        .await
        .unwrap();
    assert_eq!(resumed, [AetherAgentId::parse(HELPER).unwrap()]);
    assert_eq!(fake.received_named("resume").len(), 2);
}

/// A replacement reviewer still parked on its spent quota is told as Archon,
/// then resumed: a trigger alone does not lift the block a message used to.
#[tokio::test]
async fn a_quota_hold_is_released_by_archons_note_and_a_resume() {
    let (_dir, fake) = fake_aether().await;
    let mut exhausted = fake::agent(AGENT, None);
    exhausted["status"] = json!({"state": "blocked", "reason":
        {"block": "exhausted", "class": "quota_exhausted", "detail": "x"}});
    let mut waiting = fake::agent(AGENT, None);
    waiting["status"] = json!({"state": "waiting", "condition": {"on": "inbox"}});
    fake.set_default("trigger", Scripted::ok());
    fake.script("get_agent", Scripted::reply("agent", exhausted));
    fake.script("resume", Scripted::reply("agents", json!([])));
    fake.script("get_agent", Scripted::reply("agent", waiting));
    let backend = backend(&fake, any_model()).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    backend
        .release_quota_hold(&agent, "Archon switched your review.", "q:1")
        .await
        .unwrap();
    backend
        .release_quota_hold(&agent, "Archon switched your review.", "q:2")
        .await
        .unwrap();

    assert!(
        fake.received_named("send_message").is_empty(),
        "never a message"
    );
    let told = fake.received_named("trigger");
    assert_eq!(told.len(), 2, "{told:?}");
    assert_eq!(told[0]["source"], "archon");
    assert_eq!(told[0]["payload"]["note"], "Archon switched your review.");
    let order: Vec<String> = fake
        .received()
        .iter()
        .filter_map(|frame| frame["cmd"].as_str().map(str::to_owned))
        .filter(|cmd| cmd == "trigger" || cmd == "resume")
        .collect();
    assert_eq!(
        order,
        ["trigger", "resume", "trigger"],
        "only the blocked agent is resumed, after it is told"
    );
}

/// Claude Code reports list-price dollars whether or not its login bills
/// them. Aether's 5-hour and weekly usage windows show a subscription, whose
/// agent gets no hard cap; without them the cap stays and the billing is
/// recorded as unknown, so a stop on it is labelled notional cost.
#[tokio::test]
async fn a_subscription_claude_code_stage_gets_no_hard_cap_on_notional_dollars() {
    let (_dir, fake) = fake_aether().await;
    fake.set_default(
        "providers",
        Scripted::reply(
            "providers",
            json!([{
                "provider": "claude-code", "protocol": "claude-code", "engine": true,
                "headroom": {"windows": [
                    {"name": "five_hour", "window_minutes": 300, "remaining_percent": 58},
                    {"name": "seven_day", "window_minutes": 10080, "remaining_percent": 27},
                ], "stale": false},
            }]),
        ),
    );
    fake.set_default(
        "get_task",
        Scripted::reply(
            "task",
            fake::task(TASK, Some(AGENT), RUN, json!({"state": "assigned"})),
        ),
    );
    fake.set_default(
        "create_agent",
        Scripted::reply("agent", fake::agent(AGENT, Some(TASK))),
    );
    let backend = backend(&fake, any_model()).await;
    let mut req = spawn_request();
    backend.prepare_spawn(&mut req, false).await.unwrap();
    assert_eq!(req.aether_cost_budget, Some(false), "no hard cap");
    assert_eq!(req.cost_billing, Some(CostBilling::Subscription));
    assert_eq!(req.cost_budget_usd, Some(5.0), "Archon's grant is kept");
    backend
        .prepare_spawn(&mut req, false)
        .await
        .expect("a stored subscription is still accounted, estimates or not");
    backend.spawn(req).await.unwrap();
    let create = fake.received_named("create_agent").pop().unwrap();
    assert_eq!(create["config"]["cost_budget"], Value::Null);

    fake.set_default(
        "providers",
        Scripted::reply(
            "providers",
            json!([{"provider": "claude-code", "protocol": "claude-code", "engine": true}]),
        ),
    );
    let mut unknown = spawn_request();
    backend.prepare_spawn(&mut unknown, false).await.unwrap();
    assert_eq!(unknown.aether_cost_budget, Some(true), "enforced");
    assert_eq!(unknown.cost_billing, Some(CostBilling::Unknown));
}

#[tokio::test]
async fn reference_wire_shape_is_frozen_across_retries_and_refused_after_capability_loss() {
    let (_dir, fake) = fake_aether().await;
    fake.set_features(vec!["references".into()]);
    fake.set_default(
        "create_agent",
        Scripted::reply("agent", fake::agent(AGENT, Some(TASK))),
    );
    fake.set_default(
        "get_task",
        Scripted::reply(
            "task",
            fake::task(TASK, Some(AGENT), RUN, json!({"state":"assigned"})),
        ),
    );
    let capable = backend(&fake, any_model()).await;
    let mut request = spawn_request();
    request.references = vec![archon_core::reference::Reference {
        path: "/work/tree/reference.png".into(),
        kind: archon_core::reference::ReferenceKind::Image,
        label: Some("Approved layout".into()),
    }];
    let saved = serde_json::to_string(&request).unwrap();
    capable.spawn(request.clone()).await.unwrap();
    capable
        .spawn(serde_json::from_str(&saved).unwrap())
        .await
        .unwrap();
    let creates = fake.received_named("create_agent");
    assert_eq!(creates.len(), 2);
    assert_eq!(
        creates[0]["references"],
        json!([{"path":"/work/tree/reference.png","kind":"image","label":"Approved layout"}])
    );
    assert_eq!(creates[0]["references"], creates[1]["references"]);
    fake.set_features(vec![]);
    let older = backend(&fake, any_model()).await;
    assert!(
        older
            .spawn(request)
            .await
            .unwrap_err()
            .to_string()
            .contains("lacks references")
    );
    assert_eq!(fake.received_named("create_agent").len(), 2);
}

/// The quota sweep can recheck a live reviewer's own block with a single read.
#[tokio::test]
async fn a_quota_block_is_read_with_one_get_agent() {
    const REVIEWER: &str = "agt_01BX5ZZKBKACTAV9WEVGEMMVS4";
    let (_dir, fake) = fake_aether().await;
    let mut reviewer = fake::agent(REVIEWER, None);
    reviewer["run"] = json!(RUN);
    reviewer["status"] = json!({"state": "blocked", "reason":
        {"block": "exhausted", "class": "quota_exhausted", "detail": "x"}});
    fake.set_default("get_agent", Scripted::reply("agent", reviewer.clone()));
    fake.set_default("list_agents", Scripted::reply("agents", json!([reviewer])));
    let backend = backend(&fake, any_model()).await;
    let id = AetherAgentId::parse(REVIEWER).unwrap();
    let before = fake.received().len();

    assert_eq!(backend.quota_blocked(&id).await.unwrap(), Some(true));

    let sent: Vec<String> = fake.received()[before..]
        .iter()
        .filter_map(|frame| frame["cmd"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(sent, ["get_agent"], "one call, no list_agents");
    reviewer["status"] = json!({"state": "running"});
    fake.set_default("get_agent", Scripted::reply("agent", reviewer));
    assert_eq!(backend.quota_blocked(&id).await.unwrap(), Some(false));
}

#[tokio::test]
async fn a_review_is_attributed_to_the_model_running_when_the_task_completed() {
    let (_dir, fake) = fake_aether().await;
    let backend = backend(&fake, any_model()).await;
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let task = AetherTaskId::parse(TASK).unwrap();
    let mut history = [
        agent_event(
            54,
            json!({"type": "snapshot.created", "model": "claude-code/claude-opus-5-5"}),
        ),
        agent_event(53, json!({"type": "task.completed"})),
        agent_event(
            52,
            json!({"type": "snapshot.created", "model": "codex/gpt-5"}),
        ),
    ];
    for event in &mut history {
        event["task_id"] = json!(TASK);
    }
    fake.set_responder(
        "get_events",
        Arc::new(move |frame| {
            let before = frame["query"]["before"].as_u64().unwrap();
            let event = history
                .iter()
                .find(|event| {
                    event["seq"].as_u64().unwrap() < before
                        && event["kind"]["type"] == frame["query"]["types"][0]
                })
                .unwrap();
            Scripted::reply("events", json!([event]))
        }),
    );

    let model = backend.review_model(&agent, &task).await.unwrap().unwrap();
    assert_eq!(model.to_string(), "codex/gpt-5");
    let reads = fake.received_named("get_events");
    assert_eq!(reads.len(), 2);
    for read in &reads {
        assert_eq!(read["limit"], 1);
        assert_eq!(read["query"]["agent"], AGENT);
        assert_eq!(read["query"]["task"], TASK);
    }
    assert_eq!(reads[0]["query"]["before"], u64::MAX);
    assert_eq!(reads[0]["query"]["types"], json!(["task.completed"]));
    assert_eq!(reads[1]["query"]["before"], 53);
    assert_eq!(reads[1]["query"]["types"], json!(["snapshot.created"]));
}

/// Aether's event order says which children existed when a reviewer's task
/// settled, whenever Archon reads it: the ones created after are not counted.
#[tokio::test]
async fn the_children_before_a_settled_task_are_those_created_before_its_event() {
    const PEER: &str = "agt_01BX5ZZKBKACTAV9WEVGEMMVS5";
    const NEXT: &str = "agt_01BX5ZZKBKACTAV9WEVGEMMVS6";
    let (_dir, fake) = fake_aether().await;
    let backend = backend(&fake, any_model()).await;
    let event = |seq: u64, agent: &str, kind: &str| {
        let mut event = agent_event(seq, json!({"type": kind}));
        event["agent_id"] = json!(agent);
        event["task_id"] = json!(TASK);
        event
    };
    let history = [
        event(60, NEXT, "agent.created"),
        event(53, AGENT, "task.completed"),
        event(49, PEER, "agent.created"),
    ];
    fake.set_responder(
        "get_events",
        Arc::new(move |frame| {
            let query = &frame["query"];
            let found = history.iter().find(|event| {
                let task = query["task"].is_null() || event["task_id"] == query["task"];
                task && event["agent_id"] == query["agent"]
                    && query["types"]
                        .as_array()
                        .unwrap()
                        .contains(&event["kind"]["type"])
            });
            Scripted::reply("events", json!(found.into_iter().collect::<Vec<_>>()))
        }),
    );
    let ids = [AGENT, PEER, NEXT].map(|id| AetherAgentId::parse(id).unwrap());
    let task = AetherTaskId::parse(TASK).unwrap();

    let seen = backend.created_before_settled(&ids[0], &task, &ids).await;
    assert_eq!(
        seen.unwrap(),
        Some(2),
        "the peer, not the reviewer created after"
    );
    let reads = fake.received_named("get_events");
    assert_eq!(
        reads[0]["query"]["types"],
        json!(["task.completed", "task.failed"])
    );
    let unsettled = AetherTaskId::parse("tsk_01BX5ZZKBKACTAV9WEVGEMMVS9").unwrap();
    let unknown = backend
        .created_before_settled(&ids[0], &unsettled, &ids)
        .await;
    assert_eq!(unknown.unwrap(), None, "no event settled it");
}

/// A wake is refused, never retried, when Aether cannot carry its message or
/// answers naming no task: a keyed replay would only repeat that answer.
#[tokio::test]
async fn a_wake_aether_cannot_serve_or_that_names_no_task_is_a_refusal() {
    let (_dir, fake) = fake_aether().await;
    let node = AetherAgentId::parse(NODE).unwrap();
    let old = backend(&fake, any_model()).await;
    let error = old
        .reopen(&node, "Hand in the record.", "k:1")
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ArchonError::Aether(why) if why.contains("1.5.4")),
        "{error}"
    );

    let wake = [wire::WAKE_MESSAGE_FEATURE, wire::WAKE_KEY_FEATURE];
    fake.set_features(wake.map(str::to_owned).to_vec());
    fake.script("wake", Scripted::reply("agent", fake::agent(NODE, None)));
    fake.script(
        "wake",
        Scripted::reply("agent", fake::agent(NODE, Some(TASK))),
    );
    let current = backend(&fake, any_model()).await;
    let error = current
        .reopen(&node, "Hand in the record.", "k:2")
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ArchonError::Aether(why) if why.contains("on no task")),
        "{error}"
    );
    let woken = current
        .reopen(&node, "Hand in the record.", "k:3")
        .await
        .unwrap();
    assert_eq!(woken.task.as_str(), TASK);
}
