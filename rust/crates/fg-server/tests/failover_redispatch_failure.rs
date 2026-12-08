//! M3-04：重派发失败时任务回到 pending，等待下一轮巡检重试。

mod common;

use std::time::Duration;

use axum::http::StatusCode;

use common::*;

#[tokio::test]
async fn failed_redispatch_returns_task_to_pending() {
    install_env(200);
    let env = DispatchEnv::capture();
    env.worker();

    let harness = harness().await;
    // w-a 正常接手首次派发；w-b 返回 500，模拟新 worker 不可用。
    let worker_a = MockWorker::start(vec![202]);
    let worker_b = MockWorker::start(vec![500]);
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
    assert_eq!(payload["dispatched"], 1, "{payload}");
    assert_eq!(payload["dispatch_failed"], 1, "{payload}");
    assert_eq!(payload["dispatches"][0]["to_worker"], "w-b", "{payload}");
    assert_eq!(payload["dispatches"][0]["result"], "failed", "{payload}");
    assert!(
        payload["dispatches"][0]["error"].is_string(),
        "失败必须带原因: {payload}"
    );
    assert_eq!(worker_b.captured().len(), 1, "w-b 应收到过派发尝试");

    // 任务回到 Pending，不再占用任何 worker 槽位。
    let (status, body) = call(
        &harness.router,
        request("GET", "/api/scheduler/pending", Some(&harness.admin), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pending = json_body(&body);
    assert_eq!(pending["total"], 1, "{pending}");
    assert_eq!(pending["pending"][0]["task_id"], "task-stream", "{pending}");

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
    assert_eq!(json_body(&body)["total"], 0, "派发失败后不应保留运行归属");

    let _ = worker_a.finish();
    let _ = worker_b.finish();
}
