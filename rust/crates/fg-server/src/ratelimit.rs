//! 进程内限流与登录锁定（P-A06）。
//!
//! 桌面/边缘版是单进程、零外部依赖部署，不需要 Redis 计数器；这里用进程内
//! 状态实现三种常见策略：
//! - 登录失败锁定：同一 `IP + 用户名` 在窗口内失败达阈值后锁定一段时间；
//! - 注册频率：同一 IP 在窗口内最多尝试 N 次（滑动窗口）；
//! - 日志上报 / 上传：按 IP 的令牌桶，限制瞬时突发与长期速率。
//!
//! 阈值全部可通过环境变量覆盖（见 [`RatelimitPolicy::from_env`]），
//! 本模块不依赖 `fg-contracts`，避免与其他任务改动的配置结构耦合。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 限流阈值。所有时间窗口/速率都允许环境变量覆盖，便于现场调优。
#[derive(Debug, Clone)]
pub struct RatelimitPolicy {
    pub enabled: bool,
    /// 登录连续失败多少次触发锁定。
    pub login_max_failures: u32,
    /// 统计失败次数的时间窗口。
    pub login_window: Duration,
    /// 触发锁定后的持续时间。
    pub login_lock: Duration,
    /// 同一 IP 在注册窗口内允许的尝试次数。
    pub register_max: u32,
    pub register_window: Duration,
    /// 日志上报：每秒补充的令牌数与桶容量。
    pub logs_per_sec: f64,
    pub logs_burst: f64,
    /// 上传/建任务：每分钟补充的令牌数与桶容量。
    pub upload_per_min: f64,
    pub upload_burst: f64,
}

impl RatelimitPolicy {
    /// 从环境变量读取；未设置时使用保守默认值。
    pub fn from_env() -> Self {
        let defaults = Self::defaults();
        Self {
            enabled: !env_flag("SECURITY_RATELIMIT_DISABLED"),
            login_max_failures: env_uint(
                "SECURITY_LOGIN_MAX_FAILURES",
                defaults.login_max_failures,
            )
            .max(1),
            login_window: Duration::from_secs(env_uint(
                "SECURITY_LOGIN_WINDOW_SECS",
                defaults.login_window.as_secs() as u32,
            ) as u64),
            login_lock: Duration::from_secs(env_uint(
                "SECURITY_LOGIN_LOCK_SECS",
                defaults.login_lock.as_secs() as u32,
            ) as u64),
            register_max: env_uint("SECURITY_REGISTER_MAX", defaults.register_max).max(1),
            register_window: Duration::from_secs(env_uint(
                "SECURITY_REGISTER_WINDOW_SECS",
                defaults.register_window.as_secs() as u32,
            ) as u64),
            logs_per_sec: env_float("RATELIMIT_LOGS_PER_SEC", defaults.logs_per_sec).max(0.01),
            logs_burst: env_float("RATELIMIT_LOGS_BURST", defaults.logs_burst).max(1.0),
            upload_per_min: env_float("RATELIMIT_UPLOAD_PER_MIN", defaults.upload_per_min)
                .max(0.01),
            upload_burst: env_float("RATELIMIT_UPLOAD_BURST", defaults.upload_burst).max(1.0),
        }
    }

    fn defaults() -> Self {
        Self {
            enabled: true,
            login_max_failures: 5,
            login_window: Duration::from_secs(15 * 60),
            login_lock: Duration::from_secs(15 * 60),
            register_max: 5,
            register_window: Duration::from_secs(10 * 60),
            // 前端诊断日志批量上报可能一秒几十条，给到 50/s + 200 突发；
            // 正常心跳/页面操作远低于该阈值，只有异常循环才会被拦下。
            logs_per_sec: 50.0,
            logs_burst: 200.0,
            // 上传/建任务涉及数 GB 文件，频率本身很低（每分钟 6 次 + 突发 3）。
            upload_per_min: 6.0,
            upload_burst: 3.0,
        }
    }

    /// 测试用：完全关闭限流。
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::defaults()
        }
    }
}

fn env_uint(key: &str, default: u32) -> u32 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(default)
}

fn env_float(key: &str, default: f64) -> f64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(default)
}

fn env_flag(key: &str) -> bool {
    std::env::var(key)
        .ok()
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

#[derive(Default)]
struct WindowState {
    events: VecDeque<Instant>,
}

#[derive(Default)]
struct LoginState {
    failures: VecDeque<Instant>,
    locked_until: Option<Instant>,
}

struct Bucket {
    tokens: f64,
    last: Instant,
}

#[derive(Default)]
struct Inner {
    windows: HashMap<String, WindowState>,
    logins: HashMap<String, LoginState>,
    buckets: HashMap<String, Bucket>,
}

/// 进程内限流器。所有方法返回 `Some(剩余等待时间)` 表示本次请求应被拒绝。
pub struct RateLimiter {
    policy: RatelimitPolicy,
    inner: Mutex<Inner>,
}

impl RateLimiter {
    pub fn new(policy: RatelimitPolicy) -> Self {
        Self {
            policy,
            inner: Mutex::new(Inner::default()),
        }
    }

    pub fn policy(&self) -> &RatelimitPolicy {
        &self.policy
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// 登录前检查：已锁定则返回剩余锁定时间。
    pub fn check_login(&self, ip: &str, username: &str) -> Option<Duration> {
        if !self.policy.enabled {
            return None;
        }
        let now = Instant::now();
        let mut inner = self.lock_inner();
        let state = inner.logins.entry(login_key(ip, username)).or_default();
        if let Some(until) = state.locked_until {
            if now < until {
                return Some(until.saturating_duration_since(now));
            }
            state.locked_until = None;
            state.failures.clear();
        }
        prune(&mut state.failures, self.policy.login_window, now);
        if state.failures.len() as u32 >= self.policy.login_max_failures {
            state.locked_until = Some(now + self.policy.login_lock);
            return Some(self.policy.login_lock);
        }
        None
    }

    /// 记录一次登录失败；达到阈值时立刻进入锁定。
    pub fn record_login_failure(&self, ip: &str, username: &str) {
        if !self.policy.enabled {
            return;
        }
        let now = Instant::now();
        let mut inner = self.lock_inner();
        let state = inner.logins.entry(login_key(ip, username)).or_default();
        prune(&mut state.failures, self.policy.login_window, now);
        state.failures.push_back(now);
        if state.failures.len() as u32 >= self.policy.login_max_failures {
            state.locked_until = Some(now + self.policy.login_lock);
        }
    }

    /// 登录成功后清除该账号的失败计数。
    pub fn reset_login(&self, ip: &str, username: &str) {
        self.lock_inner().logins.remove(&login_key(ip, username));
    }

    /// 注册尝试：允许则记账并返回 `None`，超限返回需等待的时间。
    pub fn check_register(&self, ip: &str) -> Option<Duration> {
        if !self.policy.enabled {
            return None;
        }
        let now = Instant::now();
        let mut inner = self.lock_inner();
        let state = inner.windows.entry(ip.to_string()).or_default();
        prune(&mut state.events, self.policy.register_window, now);
        if state.events.len() as u32 >= self.policy.register_max {
            return state
                .events
                .front()
                .map(|first| (*first + self.policy.register_window).saturating_duration_since(now))
                .or(Some(self.policy.register_window));
        }
        state.events.push_back(now);
        None
    }

    /// 日志上报令牌桶。
    pub fn check_logs(&self, ip: &str) -> Option<Duration> {
        self.check_bucket(
            &format!("logs:{ip}"),
            self.policy.logs_per_sec,
            self.policy.logs_burst,
        )
    }

    /// 上传/建任务令牌桶。
    pub fn check_upload(&self, ip: &str) -> Option<Duration> {
        self.check_bucket(
            &format!("upload:{ip}"),
            self.policy.upload_per_min / 60.0,
            self.policy.upload_burst,
        )
    }

    fn check_bucket(&self, key: &str, per_sec: f64, burst: f64) -> Option<Duration> {
        if !self.policy.enabled {
            return None;
        }
        let now = Instant::now();
        let mut inner = self.lock_inner();
        let bucket = inner.buckets.entry(key.to_string()).or_insert(Bucket {
            tokens: burst,
            last: now,
        });
        let elapsed = now.saturating_duration_since(bucket.last).as_secs_f64();
        bucket.last = now;
        bucket.tokens = (bucket.tokens + elapsed * per_sec).min(burst);
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            return None;
        }
        let need = 1.0 - bucket.tokens;
        Some(Duration::from_secs_f64(need / per_sec.max(0.000_001)))
    }
}

fn login_key(ip: &str, username: &str) -> String {
    format!("{ip}\u{1f}{username}")
}

fn prune(events: &mut VecDeque<Instant>, window: Duration, now: Instant) {
    while let Some(front) = events.front() {
        if now.saturating_duration_since(*front) > window {
            events.pop_front();
        } else {
            break;
        }
    }
}

static GLOBAL: Mutex<Option<Arc<RateLimiter>>> = Mutex::new(None);

/// 全局限流器：首次访问时按环境变量初始化。
pub fn global() -> Arc<RateLimiter> {
    let mut slot = GLOBAL.lock().unwrap_or_else(|err| err.into_inner());
    if slot.is_none() {
        *slot = Some(Arc::new(RateLimiter::new(RatelimitPolicy::from_env())));
    }
    slot.as_ref()
        .map(Arc::clone)
        .unwrap_or_else(|| Arc::new(RateLimiter::new(RatelimitPolicy::disabled())))
}

/// 替换全局限流器；集成测试用短窗口注入，生产启动不调用。
pub fn install(policy: RatelimitPolicy) -> Arc<RateLimiter> {
    let limiter = Arc::new(RateLimiter::new(policy));
    *GLOBAL.lock().unwrap_or_else(|err| err.into_inner()) = Some(limiter.clone());
    limiter
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> RatelimitPolicy {
        RatelimitPolicy {
            enabled: true,
            login_max_failures: 3,
            login_window: Duration::from_secs(60),
            login_lock: Duration::from_millis(80),
            register_max: 2,
            register_window: Duration::from_secs(60),
            logs_per_sec: 10.0,
            logs_burst: 2.0,
            upload_per_min: 60.0,
            upload_burst: 1.0,
        }
    }

    #[test]
    fn login_locks_after_threshold_and_releases() {
        let limiter = RateLimiter::new(policy());
        for _ in 0..3 {
            assert!(limiter.check_login("1.1.1.1", "alice").is_none());
            limiter.record_login_failure("1.1.1.1", "alice");
        }
        let remaining = limiter.check_login("1.1.1.1", "alice").expect("应被锁定");
        assert!(remaining > Duration::ZERO);
        // 其他用户名不受影响
        assert!(limiter.check_login("1.1.1.1", "bob").is_none());

        std::thread::sleep(Duration::from_millis(120));
        assert!(limiter.check_login("1.1.1.1", "alice").is_none());
    }

    #[test]
    fn successful_login_resets_failures() {
        let limiter = RateLimiter::new(policy());
        limiter.record_login_failure("ip", "alice");
        limiter.record_login_failure("ip", "alice");
        limiter.reset_login("ip", "alice");
        limiter.record_login_failure("ip", "alice");
        assert!(limiter.check_login("ip", "alice").is_none());
    }

    #[test]
    fn register_sliding_window_limits_attempts() {
        let limiter = RateLimiter::new(policy());
        assert!(limiter.check_register("2.2.2.2").is_none());
        assert!(limiter.check_register("2.2.2.2").is_none());
        assert!(limiter.check_register("2.2.2.2").is_some());
        assert!(limiter.check_register("3.3.3.3").is_none());
    }

    #[test]
    fn token_bucket_caps_burst_and_refills() {
        let limiter = RateLimiter::new(policy());
        assert!(limiter.check_logs("ip").is_none());
        assert!(limiter.check_logs("ip").is_none());
        assert!(limiter.check_logs("ip").is_some());
        std::thread::sleep(Duration::from_millis(150));
        assert!(limiter.check_logs("ip").is_none());
    }

    #[test]
    fn disabled_policy_never_blocks() {
        let limiter = RateLimiter::new(RatelimitPolicy::disabled());
        for _ in 0..10 {
            assert!(limiter.check_login("ip", "alice").is_none());
            assert!(limiter.check_register("ip").is_none());
            assert!(limiter.check_logs("ip").is_none());
            assert!(limiter.check_upload("ip").is_none());
        }
    }
}
