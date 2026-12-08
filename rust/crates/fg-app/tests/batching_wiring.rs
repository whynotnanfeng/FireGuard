//! 动态批处理接线测试（M4-01）。
//!
//! 不加载真实 ONNX：通过 `BatchService::with_runner_for_test` 注入 runner，
//! 验证跨流合并、结果按请求返回、单请求错误隔离、队列满/预算拒绝与回退决策。
//! 真实批 tensor 尚未实现，本文件只覆盖调度接线语义。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use fg_app::batching::BatchError;
use fg_app::batching::{
    batch_or_direct, dynamic_batching_enabled, inference_path, BatchCallError, BatchConfig,
    BatchOutput, BatchPayload, BatchRequest, BatchRunner, BatchService, BatchServiceStats,
    GpuBudget, GpuSharingConfig, GpuSharingMode, InferencePath, ModelKey,
};

fn key(name: &str) -> ModelKey {
    (PathBuf::from(format!("{name}.onnx")), false)
}

fn payload(byte: u8) -> BatchPayload {
    BatchPayload::new(2, 2, 1, vec![byte; 4])
}

fn config(max_batch: usize, wait_window_ms: u64, queue_capacity: usize) -> BatchConfig {
    BatchConfig {
        max_batch,
        wait_window_ms,
        latency_budget_ms: 1_000,
        queue_capacity,
        allow_degrade: false,
    }
}

fn echo(batch: &[BatchRequest]) -> Vec<Result<BatchOutput, BatchError>> {
    batch
        .iter()
        .map(|request| {
            Ok(BatchOutput {
                id: request.id.clone(),
                stream_id: request.stream_id.clone(),
                payload: request.payload.bytes.as_ref().clone(),
                degraded: false,
            })
        })
        .collect()
}

/// 记录每批请求的 stream_id，便于断言跨流合并。
#[derive(Default)]
struct RecordingRunner {
    batches: Mutex<Vec<Vec<String>>>,
}

impl RecordingRunner {
    fn batches(&self) -> Vec<Vec<String>> {
        self.batches.lock().unwrap().clone()
    }
}

impl BatchRunner for RecordingRunner {
    fn run(&self, batch: &[BatchRequest]) -> Vec<Result<BatchOutput, BatchError>> {
        self.batches
            .lock()
            .unwrap()
            .push(batch.iter().map(|r| r.stream_id.clone()).collect());
        echo(batch)
    }
}

/// 指定 stream 的请求显式失败，其余成功，用于验证单请求错误隔离。
struct FlakyRunner;

impl BatchRunner for FlakyRunner {
    fn run(&self, batch: &[BatchRequest]) -> Vec<Result<BatchOutput, BatchError>> {
        batch
            .iter()
            .map(|request| {
                if request.stream_id == "bad" {
                    Err(BatchError::Runner("模拟单帧推理失败".to_string()))
                } else {
                    Ok(BatchOutput {
                        id: request.id.clone(),
                        stream_id: request.stream_id.clone(),
                        payload: request.payload.bytes.as_ref().clone(),
                        degraded: false,
                    })
                }
            })
            .collect()
    }
}

/// 首批执行时阻塞，制造「worker 忙 + 队列满」。
struct GateRunner {
    started: Arc<AtomicBool>,
    gate: Mutex<Option<mpsc::Receiver<()>>>,
}

impl BatchRunner for GateRunner {
    fn run(&self, batch: &[BatchRequest]) -> Vec<Result<BatchOutput, BatchError>> {
        let gate = self.gate.lock().unwrap().take();
        self.started.store(true, Ordering::SeqCst);
        if let Some(gate) = gate {
            let _ = gate.recv();
        }
        echo(batch)
    }
}

fn wait_started(flag: &AtomicBool) {
    for _ in 0..400 {
        if flag.load(Ordering::SeqCst) {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("等待 runner 启动超时");
}

#[test]
fn switch_defaults_off_and_accepts_truthy_values() {
    assert!(!dynamic_batching_enabled(None), "未设置时必须关闭");
    assert!(!dynamic_batching_enabled(Some("0")));
    assert!(!dynamic_batching_enabled(Some("false")));
    assert!(!dynamic_batching_enabled(Some("off")));
    assert!(dynamic_batching_enabled(Some("1")));
    assert!(dynamic_batching_enabled(Some("true")));
    assert!(dynamic_batching_enabled(Some("2")), "非 0 整数也应开启");
}

#[test]
fn inference_path_follows_service_presence() {
    assert_eq!(inference_path(None), InferencePath::Direct);
    let service =
        BatchService::with_runner_for_test(config(4, 8, 16), Arc::new(RecordingRunner::default()));
    assert_eq!(inference_path(Some(&service)), InferencePath::DynamicBatch);
}

#[test]
fn two_stream_requests_merge_into_one_batch() {
    let runner = Arc::new(RecordingRunner::default());
    let batches = Arc::clone(&runner);
    let service = BatchService::with_runner_for_test(config(4, 150, 16), runner);
    let barrier = Arc::new(Barrier::new(2));

    thread::scope(|scope| {
        for stream in ["stream-a", "stream-b"] {
            let barrier = Arc::clone(&barrier);
            let service = &service;
            scope.spawn(move || {
                barrier.wait();
                service
                    .infer_raw_with_runner(key("m"), stream, payload(1), 0)
                    .expect("批处理应成功")
            });
        }
    });

    let batches = batches.batches();
    let max_size = batches.iter().map(Vec::len).max().unwrap_or(0);
    assert_eq!(max_size, 2, "两路流应合并成一批，实际批次 {batches:?}");
    assert_eq!(service.stats().models, 1, "同一模型只建立一个批处理器");
}

#[test]
fn results_are_returned_to_the_owning_request() {
    let runner = Arc::new(RecordingRunner::default());
    let service = BatchService::with_runner_for_test(config(4, 150, 16), runner);
    let barrier = Arc::new(Barrier::new(2));

    let outputs = thread::scope(|scope| {
        let mut handles = Vec::new();
        for (stream, byte) in [("stream-a", 7u8), ("stream-b", 9u8)] {
            let barrier = Arc::clone(&barrier);
            let service = &service;
            handles.push(scope.spawn(move || {
                barrier.wait();
                service
                    .infer_raw_with_runner(key("m"), stream, payload(byte), 0)
                    .map(|output| (stream, output.payload))
                    .expect("批处理应成功")
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>()
    });

    for (stream, bytes) in outputs {
        let expected = if stream == "stream-a" {
            vec![7u8; 4]
        } else {
            vec![9u8; 4]
        };
        assert_eq!(bytes, expected, "结果必须投递给对应请求：{stream}");
    }
}

#[test]
fn single_request_error_does_not_poison_the_batch() {
    let service = BatchService::with_runner_for_test(config(4, 150, 16), Arc::new(FlakyRunner));
    let barrier = Arc::new(Barrier::new(2));

    let outcomes = thread::scope(|scope| {
        let mut handles = Vec::new();
        for stream in ["good", "bad"] {
            let barrier = Arc::clone(&barrier);
            let service = &service;
            handles.push(scope.spawn(move || {
                barrier.wait();
                (
                    stream,
                    service.infer_raw_with_runner(key("m"), stream, payload(1), 0),
                )
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>()
    });

    for (stream, outcome) in outcomes {
        if stream == "good" {
            assert!(outcome.is_ok(), "同批其它请求不应受影响");
        } else {
            assert!(matches!(outcome, Err(BatchCallError::Inference(_))));
        }
    }
}

#[test]
fn queue_full_without_degrade_reports_unavailable() {
    let started = Arc::new(AtomicBool::new(false));
    let (gate_tx, gate_rx) = mpsc::channel();
    let runner = Arc::new(GateRunner {
        started: Arc::clone(&started),
        gate: Mutex::new(Some(gate_rx)),
    });
    let service = BatchService::with_runner_for_test(config(8, 5, 1), runner);

    thread::scope(|scope| {
        let service_ref = &service;
        let first =
            scope.spawn(move || service_ref.infer_raw_with_runner(key("m"), "a", payload(1), 0));
        wait_started(&started);

        // 队列容量 1：B 入队后 C 必然满，且不允许降级。
        let second =
            scope.spawn(move || service_ref.infer_raw_with_runner(key("m"), "b", payload(2), 0));
        thread::sleep(Duration::from_millis(30));
        let third = service.infer_raw_with_runner(key("m"), "c", payload(3), 0);
        assert!(matches!(third, Err(BatchCallError::Unavailable(_))));

        gate_tx.send(()).unwrap();
        first.join().unwrap().expect("A 应成功");
        second.join().unwrap().expect("B 应成功");
    });
}

#[test]
fn queue_full_degrades_to_single_when_allowed() {
    let started = Arc::new(AtomicBool::new(false));
    let (gate_tx, gate_rx) = mpsc::channel();
    let runner = Arc::new(GateRunner {
        started: Arc::clone(&started),
        gate: Mutex::new(Some(gate_rx)),
    });
    let mut cfg = config(8, 5, 1);
    cfg.allow_degrade = true;
    let service = BatchService::with_runner_for_test(cfg, runner);

    thread::scope(|scope| {
        let service_ref = &service;
        let first =
            scope.spawn(move || service_ref.infer_raw_with_runner(key("m"), "a", payload(1), 0));
        wait_started(&started);

        let second =
            scope.spawn(move || service_ref.infer_raw_with_runner(key("m"), "b", payload(2), 0));
        thread::sleep(Duration::from_millis(30));
        let third = service
            .infer_raw_with_runner(key("m"), "c", payload(3), 0)
            .expect("允许降级时不应拒绝");
        assert!(third.degraded, "队列满应以 batch=1 降级执行");

        gate_tx.send(()).unwrap();
        first.join().unwrap().expect("A 应成功");
        second.join().unwrap().expect("B 应成功");
    });
}

#[test]
fn gpu_budget_rejects_new_model_and_reports() {
    let budget = GpuBudget::new(GpuSharingConfig {
        mode: GpuSharingMode::None,
        vram_budget_mb: 800,
        max_concurrent_sessions: 8,
        per_session_vram_mb: 800,
    });
    let service = BatchService::with_runner_and_budget_for_test(
        config(4, 8, 16),
        Arc::new(RecordingRunner::default()),
        budget,
    );

    service
        .infer_raw_with_runner(key("model-a"), "a", payload(1), 0)
        .expect("首个模型在预算内");
    let rejected = service.infer_raw_with_runner(key("model-b"), "b", payload(1), 0);
    assert!(matches!(rejected, Err(BatchCallError::Unavailable(_))));

    let stats = service.stats();
    assert_eq!(stats.models, 1, "被拒绝的模型不得建立批处理器");
    assert_eq!(stats.budget_rejections, 1);
    assert_eq!(
        stats,
        BatchServiceStats {
            models: 1,
            fallbacks: 0,
            budget_rejections: 1,
        }
    );
}

#[test]
fn batch_or_direct_falls_back_and_counts_on_error() {
    let service = BatchService::with_runner_for_test(config(4, 8, 16), Arc::new(FlakyRunner));
    let (value, error) = batch_or_direct(
        Some(&service),
        |service| {
            service
                .infer_raw_with_runner(key("m"), "bad", payload(1), 0)
                .map(|_| "batch")
        },
        || "direct",
    );

    assert_eq!(value, "direct", "批服务失败必须回退直调");
    assert!(error.is_some());
    assert_eq!(service.stats().fallbacks, 1);
}

#[test]
fn batch_or_direct_skips_service_when_absent() {
    let (value, error) = batch_or_direct::<&str>(
        None,
        |_service| -> Result<&str, BatchCallError> {
            panic!("服务缺失时不得调用批路径")
        },
        || "direct",
    );
    assert_eq!(value, "direct");
    assert!(error.is_none());
}
