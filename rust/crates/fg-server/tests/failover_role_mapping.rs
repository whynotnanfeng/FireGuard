//! M3-04：重派发角色映射与签名校验的纯函数测试（不触碰全局调度器）。

use fg_app::scheduler::TaskKind;
use fg_server::dispatch::{
    signature_header, verify_signature, DispatchRole, SignatureError, DISPATCH_METHOD,
};

#[test]
fn roles_are_derived_from_task_kind_and_task_type() {
    // 调度侧（TaskKind）与路由侧（task_type 字符串）必须得到同一份映射。
    assert_eq!(
        DispatchRole::for_task_kind(TaskKind::Stream),
        DispatchRole::MediaWorker
    );
    assert_eq!(
        DispatchRole::for_task_kind(TaskKind::File),
        DispatchRole::InferenceWorker
    );
    assert_eq!(
        DispatchRole::for_task_type("stream"),
        DispatchRole::MediaWorker
    );
    assert_eq!(
        DispatchRole::for_task_type("image"),
        DispatchRole::InferenceWorker
    );
    assert_eq!(
        DispatchRole::for_task_type("video"),
        DispatchRole::InferenceWorker
    );
}

#[test]
fn redispatch_signature_covers_timestamp_method_and_path() {
    let secret = "integration-secret-123456";
    let timestamp = 1_700_000_000_000i64;
    let path = "/internal/tasks/task-1/execute";
    let header = signature_header(secret, timestamp, DISPATCH_METHOD, path);

    verify_signature(
        secret,
        Some(&timestamp.to_string()),
        Some(&header),
        DISPATCH_METHOD,
        path,
        timestamp,
    )
    .expect("正确签名必须通过");

    assert_eq!(
        verify_signature(
            secret,
            Some(&timestamp.to_string()),
            Some(&header),
            DISPATCH_METHOD,
            "/internal/tasks/task-2/execute",
            timestamp,
        ),
        Err(SignatureError::Mismatch),
        "路径不同必须拒绝"
    );
}
