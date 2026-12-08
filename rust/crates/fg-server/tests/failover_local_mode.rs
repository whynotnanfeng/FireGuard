//! M3-04：local 模式只做状态扫描（重分配），不发起任何重派发请求。

mod common;

use std::time::Duration;

use axum::http::StatusCode;

use common::*;

#[tokio::test]
async fn local_mode_reassigns_without_dispatch() {
    install_env(200);
    let env = DispatchEnv::capture();
    // 首次执行需要 worker 模式才能把任务落到 w-a。
    env.worker();

    let harness = harness().await;
    let worker_a = MockWorker::start(vec![202]);
    let worker_b = MockWorker::start(vec![202]);
    register_worker(&harness, "w-a", &worker_a.address(), worker_caps(1, 1)).await;
    create_task(&harness.state, "task-stream", "stream").await;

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
    assert_eq!(worker_a.captured().len(), 1);

    // 切回 local 模式：后续巡检只更新调度状态。
    env.local();
    tokio::time::sleep(Duration::from_millis(350)).await;
    register_worker(&harness, "w-b", &worker_b.address(), worker_caps(1, 1)).await;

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
    assert_eq!(payload["dispatched"], 0, "local 模式不得派发: {payload}");
    assert_eq!(payload["dispatches"].as_array().unwrap().len(), 0);

    // 重分配已生效，但没有网络请求打到 w-b。
    let (status, body) = call(
        &harness.router,
        request(
            "GET",
            "/api/scheduler/assignments",
            Some(&harness.admin),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let assignments = json_body(&body);
    assert_eq!(assignments["total"], 1, "{assignments}");
    assert_eq!(
        assignments["assignments"][0]["worker_id"], "w-b",
        "{assignments}"
    );
    assert!(
        worker_b.captured().is_empty(),
        "local 模式不能向 worker 发请求"
    );

    let _ = worker_a.finish();
    let _ = worker_b.finish();
}
