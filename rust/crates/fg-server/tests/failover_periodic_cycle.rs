//! M3-04：周期巡检（`run_failover_cycle`）自动重派发，且同一决策只派发一次。
//!
//! 直接调用后台循环使用的同一函数，避免测试等待真实定时器；文件任务用于验证
//! 角色映射为 `inference-worker`（流任务在 `failover_dispatch.rs` 验证 `media-worker`）。

mod common;

use std::time::Duration;

use axum::http::StatusCode;

use common::*;
use fg_domain::time::now_epoch_ms;
use fg_server::routes::scheduler::run_failover_cycle;

fn now() -> u64 {
    now_epoch_ms().max(0) as u64
}

#[tokio::test]
async fn periodic_cycle_redispatches_file_task_once() {
    install_env(200);
    let env = DispatchEnv::capture();
    env.worker();

    let harness = harness().await;
    let worker_a = MockWorker::start(vec![202]);
    let worker_b = MockWorker::start(vec![202]);
    register_worker(&harness, "w-a", &worker_a.address(), worker_caps(1, 1)).await;
    create_task(&harness.state, "task-file", "video").await;

    let (status, body) = call(
        &harness.router,
        request(
            "POST",
            "/api/tasks/task-file/execute",
            Some(&harness.admin),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let initial = worker_a.captured();
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].json()["role"], "inference-worker");

    tokio::time::sleep(Duration::from_millis(350)).await;
    register_worker(&harness, "w-b", &worker_b.address(), worker_caps(1, 1)).await;

    // 第一轮巡检：w-a 失联 → 任务迁移到 w-b 并派发。
    let first = run_failover_cycle(&harness.state, now()).await;
    assert_eq!(first.decisions.len(), 1);
    assert_eq!(first.dispatches.len(), 1);
    assert_eq!(first.dispatches[0].to_worker, "w-b");
    assert_eq!(first.dispatches[0].role, "inference-worker");
    assert_eq!(first.dispatches[0].result, "accepted");

    let redispatched = worker_b.captured();
    assert_eq!(redispatched.len(), 1, "w-b 应收到一次 execute");
    assert_signed(&redispatched[0], "/internal/tasks/task-file/execute");
    assert_eq!(redispatched[0].json()["task_id"], "task-file");
    assert_eq!(redispatched[0].json()["role"], "inference-worker");

    // 第二轮巡检：任务已在 w-b 上，不能重复派发。
    heartbeat(&harness, "w-b").await;
    let second = run_failover_cycle(&harness.state, now()).await;
    assert!(second.decisions.is_empty(), "不应产生新决策");
    assert!(second.dispatches.is_empty(), "不应重复派发");
    assert_eq!(worker_b.captured().len(), 1);

    let _ = worker_a.finish();
    let _ = worker_b.finish();
}
