//! Whose pause it is, read through the real backend from a fake aetherd that
//! lists and pauses a tree as Aether does: an archived helper is listed only
//! when asked, and a subtree pause stamps and names a member paused already.

use super::*;
use archon_core::protocol::{PauseTarget, Request};

const LEAD: &str = "agt_0001";
const HELPER: &str = "agt_helper";
const GRANDCHILD: &str = "agt_grandchild";

fn can_act(agent: &Value) -> bool {
    !["completed", "failed", "cancelled"].contains(&agent["status"]["state"].as_str().unwrap())
}

/// As aetherd's subtree pause of `root` (`pause`) or its resume of `root`,
/// alone or with its subtree: the agents it moved. Every agent that can act
/// here sits beneath the one stage agent.
fn move_pause(tree: &mut [Value], frame: &Value, pause: bool) -> Vec<Value> {
    let (root, subtree) = (&frame["agent"], frame["subtree"] == json!(true));
    assert!(!pause || subtree, "Archon pauses whole trees only");
    assert!(frame["idempotency_key"].is_string(), "keyed: {frame}");
    let mut moved = Vec::new();
    for agent in tree.iter_mut().filter(|agent| can_act(agent)) {
        let reached = agent["id"] == *root || (subtree && agent["role"] != json!("run_node"));
        let via = if pause { root.clone() } else { Value::Null };
        if !reached || (agent["paused"] == json!(pause) && agent["paused_via"] == via) {
            continue;
        }
        agent["paused"] = json!(pause);
        agent["paused_via"] = via;
        moved.push(agent.clone());
    }
    moved
}

/// `get_agent`, `list_agents`, `pause` and `resume` read and change `tree`.
fn script_pauses(aether: &FakeAether, tree: &Arc<Mutex<Vec<Value>>>) {
    let read = tree.clone();
    aether.set_responder(
        "get_agent",
        Arc::new(move |frame: &Value| {
            let tree = read.lock().expect("tree");
            match tree.iter().find(|a| a["id"] == frame["id"]) {
                Some(agent) => Scripted::reply("agent", agent.clone()),
                None => Scripted::refuse("not_found", "no such agent"),
            }
        }),
    );
    let listed = tree.clone();
    aether.set_responder(
        "list_agents",
        Arc::new(move |frame: &Value| {
            let all = frame["query"]["include_archived"] == json!(true);
            let tree = listed.lock().expect("tree");
            let shown = |agent: &&Value| all || agent["archived"] != json!(true);
            Scripted::reply(
                "agents",
                json!(tree.iter().filter(shown).collect::<Vec<_>>()),
            )
        }),
    );
    for (command, pause) in [("pause", true), ("resume", false)] {
        let held = tree.clone();
        aether.set_responder(
            command,
            Arc::new(move |frame: &Value| {
                let moved = move_pause(&mut held.lock().expect("tree"), frame, pause);
                match pause {
                    true => Scripted::reply("paused", json!({"agents": moved, "mid_turn": []})),
                    false => Scripted::reply("agents", json!(moved)),
                }
            }),
        );
    }
}

/// A grandchild someone paused alone sits beneath a helper that completed and
/// was archived. The pause read reaches it, so it is spared: the lift resumes
/// the lead alone and never the tree, which would lift the other's pause.
#[tokio::test]
async fn a_pause_of_another_beneath_an_archived_helper_is_spared() {
    let dir = tempfile::tempdir().expect("tempdir");
    let aether = start_aether(dir.path()).await;
    let fleet = script_fleet(&aether);
    let h = harness(&aether).await;
    let item = h.enqueue("its helper was archived").await;
    h.dispatch().await;
    aether.wait_for("create_agent", 2, WAIT).await;

    let mut agents = fleet.lock().expect("fleet").agents();
    for agent in &mut agents {
        let node = agent["id"] != json!(LEAD);
        agent["role"] = json!(if node { "run_node" } else { "worker" });
        agent["status"] = json!({"state": if node { "waiting" } else { "running" }});
    }
    let member = |id: &str, parent: &str, state: &str| {
        let mut agent = fake::agent(id, None);
        agent["parent"] = json!(parent);
        agent["status"] = json!({"state": state});
        agent
    };
    let mut helper = member(HELPER, LEAD, "completed");
    helper["archived"] = json!(true);
    let mut grandchild = member(GRANDCHILD, HELPER, "waiting");
    grandchild["paused"] = json!(true);
    agents.extend([helper, grandchild]);
    let tree = Arc::new(Mutex::new(agents));
    script_pauses(&aether, &tree);

    let target = || PauseTarget::Item {
        item: item.id.clone(),
    };
    h.cli(Request::Pause(target())).await.expect("item pause");
    let pauses = aether.received_named("pause");
    assert_eq!(pauses.len(), 1, "{pauses:?}");
    assert_eq!(
        (&pauses[0]["agent"], &pauses[0]["subtree"]),
        (&json!(LEAD), &json!(true))
    );
    h.cli(Request::Resume(target())).await.expect("item resume");

    let resumes = aether.received_named("resume");
    assert_eq!(resumes.len(), 1, "the lead, and no one else: {resumes:?}");
    assert_eq!(resumes[0]["agent"], LEAD);
    assert_eq!(
        resumes[0]["subtree"], false,
        "never the tree: {}",
        resumes[0]
    );
    let tree = tree.lock().expect("tree");
    let paused: Vec<&Value> = (tree.iter().filter(|a| a["paused"] == json!(true)))
        .map(|agent| &agent["id"])
        .collect();
    assert_eq!(
        paused,
        [&json!(GRANDCHILD)],
        "the other's pause still holds"
    );
}
