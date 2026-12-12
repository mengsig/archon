use super::*;
use crate::client::REQUEST_TIMEOUT;
use crate::precheck::with_precheck_event_retries;
use crate::wire::EventQuery;
use tokio::time::{Instant, sleep, timeout};

fn events() -> Command {
    Command::GetEvents {
        after: 0,
        limit: 16,
        query: EventQuery {
            agent: Some(archon_core::aether_ids::AetherAgentId::parse("agt_1").unwrap()),
            task: Some(archon_core::aether_ids::AetherTaskId::parse("tsk_1").unwrap()),
            types: vec!["agent.message".into()],
            before: Some(42),
            ..EventQuery::default()
        },
    }
}

#[tokio::test(start_paused = true)]
async fn precheck_retries_a_timed_out_event_page_then_returns_the_answer() {
    let (tx, mut rx) = mpsc::channel(4);
    let shared = Arc::new(Shared::new(tx, REQUEST_TIMEOUT));
    let command = events();
    let start = Instant::now();
    let daemon = async {
        let first = rx.recv().await.unwrap();
        let second = rx.recv().await.unwrap();
        let mut first: Value = serde_json::from_str(&first).unwrap();
        let mut second: Value = serde_json::from_str(&second).unwrap();
        assert_eq!(first.as_object_mut().unwrap().remove("req"), Some(1.into()));
        assert_eq!(
            second.as_object_mut().unwrap().remove("req"),
            Some(2.into())
        );
        assert_eq!(first, second, "retry reads the same filtered page");
        assert_eq!(start.elapsed(), Duration::from_secs(111));
        assert!(
            shared.take(1).is_none(),
            "late replies cannot answer the retry"
        );
        sleep(Duration::from_secs(65)).await;
        Router::new(shared.clone(), 4)
            .route(br#"{"frame":"reply","id":2,"result":{"Ok":{"reply":"events","data":[]}}}"#)
            .unwrap();
    };
    let (answer, ()) = timeout(Duration::from_secs(181), async {
        tokio::join!(
            with_precheck_event_retries(shared.call(&command, None)),
            daemon
        )
    })
    .await
    .expect("the precheck and its retry both finish");
    assert_eq!(answer.unwrap().unwrap().data, serde_json::json!([]));
    assert!(rx.try_recv().is_err(), "success stops the retries");
}

#[tokio::test(start_paused = true)]
async fn precheck_event_retry_exhaustion_is_unavailable_and_tells_the_agent_to_resubmit() {
    let (tx, mut rx) = mpsc::channel(4);
    let shared = Shared::new(tx, REQUEST_TIMEOUT);
    let start = Instant::now();
    let error = timeout(
        Duration::from_secs(181),
        with_precheck_event_retries(shared.call(&events(), None)),
    )
    .await
    .expect("the retry budget runs out")
    .unwrap_err();
    let reply = archon_core::protocol::ErrorReply::from(&error);
    assert_eq!(reply.code, archon_core::protocol::ErrorCode::Unavailable);
    assert!(reply.message.contains("Verdict precheck could not run"));
    assert!(reply.message.contains("Resubmit `submit_verdict` shortly"));
    assert!(
        reply
            .message
            .contains("aetherd did not answer `get_events`")
    );
    assert_eq!(start.elapsed(), Duration::from_secs(180));
    assert_eq!(std::iter::from_fn(|| rx.try_recv().ok()).count(), 2);
    assert!(shared.lock().pending.is_empty());
}

#[tokio::test(start_paused = true)]
async fn precheck_never_retries_a_refused_event_read() {
    let (tx, mut rx) = mpsc::channel(4);
    let shared = Arc::new(Shared::new(tx, REQUEST_TIMEOUT));
    let command = events();
    let daemon = async {
        assert!(rx.recv().await.unwrap().contains("\"cmd\":\"get_events\""));
        Router::new(shared.clone(), 4)
            .route(br#"{"frame":"reply","id":1,"result":{"Err":{"code":"invalid_argument","message":"bad event filter"}}}"#)
            .unwrap();
    };
    let (answer, ()) = timeout(Duration::from_secs(181), async {
        tokio::join!(
            with_precheck_event_retries(shared.call(&command, None)),
            daemon
        )
    })
    .await
    .expect("the refused page returns immediately");
    assert_eq!(answer.unwrap().unwrap_err().message, "bad event filter");
    assert!(rx.try_recv().is_err(), "refusal must leave no second read");
}
