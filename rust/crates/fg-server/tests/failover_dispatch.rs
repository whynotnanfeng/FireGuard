//! M3-04：杀 worker 后手动触发 failover，自动把任务重派发到新 worker。
//!
//! 本文件独占一个测试进程：全局 `Scheduler` 是进程单例，跨用例会互相污染，
//! 因此同一份 `tests/*.rs` 只放一个状态相关用例（其余场景各自的文件）。

mod common;

use std::time::Duration;

use axum::http::StatusCode;

use common::*;

#[tokio::test]
async fn manual_failover_redispatches_to_new_worker_without_repeating() {
    // 心跳 200ms：先用短超时把 w-a 判失联，再验证新 worker 自动接手。
    install_env(200);
    let env = DispatchEnv::capture();
    env.worker();

    let harness = harness().await;
    let worker_a = MockWorker::start(vec![202]);
    let worker_b = MockWorker::start(vec![202]);
    register_worker(&harness, "w-a", &worker_a.address(), worker_caps(1, 1)).await;
    create_task(&harness.state, "task-stream", "stream").await;

    // 初始执行：worker 模式把任务派给 w-a（签名 + 路径 + 角色）。
    let (status, body) = call(
        &harness.router,
        request(
            "POST",
            "/api/tasks/task-stream/execute",
            Some(&harness.admin),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let initial = worker_a.captured();
    assert_eq!(initial.len(), 1, "w-a 应收到首次 execute");
    assert_signed(&initial[0], "/internal/tasks/task-stream/execute");
    assert_eq!(initial[0].json()["role"], "media-worker");

    // w-a 心跳超时，w-b 上线。
    tokio::time::sleep(Duration::from_millis(350)).await;
    register_worker(&harness, "w-b", &worker_b.address(), worker_caps(1, 1)).await;

    // 手动 failover：决策 + 真正的重派发。
    let (status, body) = call(
        &harness.router,
        request(
            "POST",
            "/api/scheduler/failover",
            Some(&harness.admin),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let payload = json_body(&body);
    assert_eq!(payload["total"], 1, "{payload}");
    assert_eq!(payload["reassigned"], 1, "{payload}");
    assert_eq!(payload["pending"], 0, "{payload}");
    assert_eq!(payload["dispatched"], 1, "{payload}");
    assert_eq!(payload["dispatch_failed"], 0, "{payload}");
    assert_eq!(payload["dispatches"][0]["to_worker"], "w-b", "{payload}");
    assert_eq!(payload["dispatches"][0]["from_worker"], "w-a", "{payload}");
    assert_eq!(payload["dispatches"][0]["result"], "accepted", "{payload}");

    let redispatched = worker_b.captured();
    assert_eq!(redispatched.len(), 1, "w-b 应收到一次 execute");
    assert_signed(&redispatched[0], "/internal/tasks/task-stream/execute");
    let body_json = redispatched[0].json();
    assert_eq!(body_json["task_id"], "task-stream");
    assert_eq!(body_json["role"], "media-worker");

    // 再触发一次：任务已在 w-b 上，同一决策不能重复派发。
    heartbeat(&harness, "w-b").await;
    let (status, body) = call(
        &harness.router,
        request(
            "POST",
            "/api/scheduler/failover",
            Some(&harness.admin),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let payload = json_body(&body);
    assert_eq!(payload["total"], 0, "同一决策不能重复产生: {payload}");
    assert_eq!(payload["dispatched"], 0, "{payload}");
    assert_eq!(worker_b.captured().len(), 1, "w-b 不能收到第二次 execute");

    let _ = worker_a.finish();
    let _ = worker_b.finish();
}
