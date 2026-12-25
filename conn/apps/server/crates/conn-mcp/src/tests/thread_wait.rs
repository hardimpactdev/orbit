//! `conn_thread_wait` for an agent: it never blocks on a delegate whose end wakes it, and a wait
//! that times out on any other thread says how to be woken. Callers with no thread just wait.

use super::*;
use crate::tools::tasks::{RUNNING_TASK_NEXT, TIMED_OUT_WAIT_NEXT};

/// A wait far longer than the test allows, so only a call that does not block passes.
async fn at_once(c: &mut Client<'_>, mut args: Value) -> Value {
    args["timeoutMs"] = json!(600_000);
    tokio::time::timeout(Duration::from_secs(5), c.ok("conn_thread_wait", args))
        .await
        .expect("the wait must not block")
}

#[tokio::test(flavor = "current_thread")]
async fn an_agents_wait_on_its_own_running_delegate_returns_at_once_with_next() {
    let f = fixture("wait-own-delegate");
    let (_parent, mut operator, mut agent) = parent_with_agent(&f).await;
    let delegated = agent.ok("delegate_task", json!({"task": "hang"})).await;
    let delegated_child = delegated["childThreadId"].as_str().unwrap().to_owned();
    let adopted_child = launch_as_swamp(&mut operator, "Adopted", "hang", "auto", "default").await;
    until_provider_turn(&f, &adopted_child).await;
    let adopted = agent
        .ok("attach_subagent", json!({"threadId": adopted_child}))
        .await;

    for (child, task) in [(&delegated_child, &delegated), (&adopted_child, &adopted)] {
        until_provider_turn(&f, child).await;
        for args in [
            json!({"threadId": child}),
            json!({"threadId": child, "runId": task["childRunId"]}),
            json!({"threadId": child, "untilDelegatedWorkSettled": true}),
        ] {
            let waited = at_once(&mut agent, args).await;
            assert_eq!(waited["runId"], task["childRunId"], "{waited}");
            assert_eq!(waited["status"], "running", "{waited}");
            assert_eq!(waited["timedOut"], false, "{waited}");
            assert_eq!(waited["next"], RUNNING_TASK_NEXT, "{waited}");
        }
        // A caller with no thread still waits its time out on the same child.
        let started = std::time::Instant::now();
        let waited = operator
            .ok(
                "conn_thread_wait",
                json!({"threadId": child, "timeoutMs": 200}),
            )
            .await;
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert_eq!(waited["timedOut"], true, "{waited}");
        assert!(waited.get("next").is_none(), "{waited}");

        // Once the child is done, the agent's wait answers with its run as before.
        operator
            .ok(
                "conn_thread_send",
                json!({"threadId": child, "message": "done", "mode": "steer"}),
            )
            .await;
        operator
            .ok(
                "conn_thread_wait",
                json!({"threadId": child, "timeoutMs": 10_000}),
            )
            .await;
        let ended = at_once(&mut agent, json!({"threadId": child})).await;
        assert_eq!(ended["status"], "completed", "{ended}");
        assert_eq!(ended["timedOut"], false, "{ended}");
        assert!(ended.get("next").is_none(), "{ended}");

        // A follow-up on the child is its own task: the finished run still answers for itself.
        let sent = agent
            .ok(
                "conn_thread_send",
                json!({"threadId": child, "message": "hang"}),
            )
            .await;
        let waited = at_once(&mut agent, json!({"threadId": child})).await;
        assert_eq!(waited["runId"], sent["runId"], "{waited}");
        assert_eq!(waited["next"], RUNNING_TASK_NEXT, "{waited}");
        let first = json!({"threadId": child, "runId": task["childRunId"]});
        let ended = at_once(&mut agent, first).await;
        assert_eq!(ended["status"], "completed", "{ended}");
        assert!(ended.get("next").is_none(), "{ended}");
    }
    f.service.config.engine.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn an_agents_wait_that_times_out_elsewhere_advises_attach_subagent() {
    let f = fixture("wait-other-thread");
    let (_parent, mut operator, mut agent) = parent_with_agent(&f).await;
    let other = launch_as_swamp(&mut operator, "Other", "hang", "auto", "default").await;
    until_provider_turn(&f, &other).await;
    let wait = json!({"threadId": other, "timeoutMs": 200});

    let started = std::time::Instant::now();
    let waited = agent.ok("conn_thread_wait", wait.clone()).await;
    assert!(started.elapsed() >= Duration::from_millis(200));
    assert_eq!(waited["timedOut"], true, "{waited}");
    assert_eq!(waited["next"], TIMED_OUT_WAIT_NEXT);
    assert!(TIMED_OUT_WAIT_NEXT.contains("`attach_subagent`"));

    // Adopted, its end wakes the agent; detached, it no longer does and the wait blocks again.
    agent
        .ok("attach_subagent", json!({"threadId": other}))
        .await;
    assert_eq!(
        at_once(&mut agent, json!({"threadId": other})).await["next"],
        RUNNING_TASK_NEXT
    );
    agent
        .ok("detach_subagent", json!({"threadId": other}))
        .await;
    let waited = agent.ok("conn_thread_wait", wait).await;
    assert_eq!(waited["timedOut"], true, "{waited}");
    assert_eq!(waited["next"], TIMED_OUT_WAIT_NEXT);
    f.service.config.engine.shutdown().await;
}
