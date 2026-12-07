//! 推理熔断状态机（P-B05）。
//!
//! 现有 [`Detector::detect`](crate::detector::Detector::detect) 在推理失败时只打日志并返回空，
//! 任务会一直显示"运行中"却零检测。这里用一个可注入闭包的状态机表达：
//! **连续失败达阈值 → 标记不健康 → 尝试重建会话一次 → 仍失败返回显式错误**。
//!
//! [`Detector`](crate::detector::Detector) 内嵌一个实例记录失败计数并暴露
//! `health()` / `consecutive_failures()`；真正的会话重建由
//! [`InferenceRuntime::infer_checked`](crate::runtime::InferenceRuntime::infer_checked) 完成。

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// 连续失败阈值默认值：5 次足以跨过偶发坏帧，又能在秒级发现会话失效。
pub const DEFAULT_THRESHOLD: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerState {
    Healthy,
    Unhealthy,
}

impl fmt::Display for BreakerState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BreakerState::Healthy => write!(f, "healthy"),
            BreakerState::Unhealthy => write!(f, "unhealthy"),
        }
    }
}

/// 熔断执行的结果。`E` 是底层推理错误类型。
#[derive(Debug)]
pub enum BreakerError<E> {
    /// 尚未达到阈值，按原路径返回的推理错误。
    Inference(E),
    /// 达到阈值并成功重建会话，但重试仍然失败。
    RebuildFailed { original: E, retry: E },
    /// 达到阈值，重建会话本身失败。
    Unhealthy { failures: u32, rebuild: E },
}

impl<E: fmt::Display> fmt::Display for BreakerError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BreakerError::Inference(err) => write!(f, "推理失败: {err}"),
            BreakerError::RebuildFailed { original, retry } => {
                write!(f, "重建后仍推理失败（原错误: {original}，重试: {retry}）")
            }
            BreakerError::Unhealthy { failures, rebuild } => {
                write!(f, "连续 {failures} 次推理失败，重建会话失败: {rebuild}")
            }
        }
    }
}

impl<E: fmt::Debug + fmt::Display> std::error::Error for BreakerError<E> {}

/// 连续失败计数器与健康状态。
pub struct InferenceBreaker {
    threshold: u32,
    consecutive_failures: AtomicU32,
    healthy: AtomicBool,
}

impl Default for InferenceBreaker {
    fn default() -> Self {
        Self::new(DEFAULT_THRESHOLD)
    }
}

impl InferenceBreaker {
    pub fn new(threshold: u32) -> Self {
        Self {
            threshold: threshold.max(1),
            consecutive_failures: AtomicU32::new(0),
            healthy: AtomicBool::new(true),
        }
    }

    pub fn threshold(&self) -> u32 {
        self.threshold
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures.load(Ordering::Relaxed)
    }

    pub fn health(&self) -> BreakerState {
        if self.healthy.load(Ordering::Relaxed) {
            BreakerState::Healthy
        } else {
            BreakerState::Unhealthy
        }
    }

    pub fn record_success(&self) {
        self.consecutive_failures.store(0, Ordering::Relaxed);
        self.healthy.store(true, Ordering::Relaxed);
    }

    /// 记录一次失败并返回累计连续失败数；达到阈值时同步标记不健康。
    pub fn record_failure(&self) -> u32 {
        let failures = self.consecutive_failures.fetch_add(1, Ordering::Relaxed) + 1;
        if failures >= self.threshold {
            self.healthy.store(false, Ordering::Relaxed);
        }
        failures
    }

    /// 执行一次带熔断的推理。
    ///
    /// `run` 为实际推理闭包，`rebuild` 为会话重建闭包。两者都允许在重试时被再次调用，
    /// 便于用注入的失败闭包在单元测试里验证状态迁移（不依赖真实模型）。
    pub fn execute<T, E, F, B>(&self, mut run: F, mut rebuild: B) -> Result<T, BreakerError<E>>
    where
        F: FnMut() -> Result<T, E>,
        B: FnMut() -> Result<(), E>,
    {
        match run() {
            Ok(value) => {
                self.record_success();
                Ok(value)
            }
            Err(err) => {
                let failures = self.record_failure();
                if failures < self.threshold {
                    return Err(BreakerError::Inference(err));
                }
                // 达到阈值：record_failure 已把状态置为不健康，尝试重建一次并重试。
                match rebuild() {
                    Ok(()) => match run() {
                        Ok(value) => {
                            self.record_success();
                            Ok(value)
                        }
                        Err(retry) => Err(BreakerError::RebuildFailed {
                            original: err,
                            retry,
                        }),
                    },
                    Err(rebuild_err) => Err(BreakerError::Unhealthy {
                        failures,
                        rebuild: rebuild_err,
                    }),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn trips_after_threshold_and_retries_once() {
        let breaker = InferenceBreaker::new(2);
        let rebuilds = Cell::new(0u32);
        let fail = || Err::<(), &str>("boom");

        // 第一次未达阈值：直接返回推理错误，不重建。
        let first = breaker.execute(fail, || {
            rebuilds.set(rebuilds.get() + 1);
            Ok(())
        });
        assert!(matches!(first, Err(BreakerError::Inference("boom"))));
        assert_eq!(breaker.health(), BreakerState::Healthy);
        assert_eq!(rebuilds.get(), 0);

        // 第二次达阈值：重建一次，重试仍失败。
        let second = breaker.execute(fail, || {
            rebuilds.set(rebuilds.get() + 1);
            Ok(())
        });
        assert!(matches!(second, Err(BreakerError::RebuildFailed { .. })));
        assert_eq!(rebuilds.get(), 1);
        assert_eq!(breaker.health(), BreakerState::Unhealthy);
    }

    #[test]
    fn rebuild_recovers_after_retry_success() {
        let breaker = InferenceBreaker::new(2);
        let runs = Cell::new(0u32);
        let rebuilds = Cell::new(0u32);
        let mut run = || {
            let n = runs.get() + 1;
            runs.set(n);
            // 前两次失败，第三次（重建后的重试）成功。
            if n <= 2 {
                Err::<u32, &str>("boom")
            } else {
                Ok(42)
            }
        };
        let mut rebuild = || {
            rebuilds.set(rebuilds.get() + 1);
            Ok::<(), &str>(())
        };

        assert!(breaker.execute(&mut run, &mut rebuild).is_err());
        let result = breaker.execute(&mut run, &mut rebuild);
        assert_eq!(result.unwrap(), 42);
        assert_eq!(rebuilds.get(), 1);
        assert_eq!(breaker.consecutive_failures(), 0);
        assert_eq!(breaker.health(), BreakerState::Healthy);
    }

    #[test]
    fn rebuild_failure_returns_unhealthy() {
        let breaker = InferenceBreaker::new(1);
        let result = breaker.execute(|| Err::<(), &str>("infer"), || Err("rebuild"));
        assert!(matches!(
            result,
            Err(BreakerError::Unhealthy { failures: 1, .. })
        ));
        assert_eq!(breaker.health(), BreakerState::Unhealthy);
    }

    #[test]
    fn success_resets_counter() {
        let breaker = InferenceBreaker::new(3);
        assert_eq!(breaker.record_failure(), 1);
        assert_eq!(breaker.record_failure(), 2);
        breaker.record_success();
        assert_eq!(breaker.consecutive_failures(), 0);
        assert_eq!(breaker.health(), BreakerState::Healthy);
    }
}
