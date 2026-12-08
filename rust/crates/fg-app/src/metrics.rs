//! 可观测性指标（P-C11）。
//!
//! 无第三方依赖的进程内指标注册表：计数器/仪表全部用原子变量维护，
//! [`render_prometheus`] 输出 Prometheus 文本格式（`text/plain; version=0.0.4`）。
//!
//! - 热路径（每帧检测、每帧采集）只做一次原子加，不加锁；
//! - 磁盘水位 / CPU / GPU 属于慢变量，由 [`spawn_disk_sampler`] 后台线程每 60s
//!   采样一次后写入缓存，HTTP 请求只读缓存值，不在请求内扫描目录或调用 nvidia-smi。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
#[cfg(windows)]
use std::sync::Mutex;
use std::sync::{LazyLock, Once};
use std::time::Duration;

/// 慢变量（磁盘/CPU/GPU）的采样周期。
const SAMPLE_INTERVAL: Duration = Duration::from_secs(60);

/// 进程级全局指标注册表。
pub struct Metrics {
    active_streams: AtomicI64,
    detection_frames: AtomicU64,
    detection_boxes: AtomicU64,
    detection_latency_ms: AtomicU64,
    dropped_frames: AtomicU64,
    dropped_records: AtomicU64,
    /// 检测记录写队列的当前积压与最大容量；由导出端点从引擎快照写入。
    record_queue_depth: AtomicI64,
    record_queue_capacity: AtomicI64,
    disk_usage_bytes: AtomicU64,
    /// CPU 使用率，单位千分之一（保留一位小数）。
    cpu_usage_permille: AtomicU64,
    cpu_available: AtomicBool,
    /// GPU 使用率，单位千分之一。
    gpu_utilization_permille: AtomicU64,
    gpu_memory_used_bytes: AtomicU64,
    gpu_available: AtomicBool,
}

impl Metrics {
    fn new() -> Self {
        Self {
            active_streams: AtomicI64::new(0),
            detection_frames: AtomicU64::new(0),
            detection_boxes: AtomicU64::new(0),
            detection_latency_ms: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            dropped_records: AtomicU64::new(0),
            record_queue_depth: AtomicI64::new(0),
            record_queue_capacity: AtomicI64::new(0),
            disk_usage_bytes: AtomicU64::new(0),
            cpu_usage_permille: AtomicU64::new(0),
            cpu_available: AtomicBool::new(false),
            gpu_utilization_permille: AtomicU64::new(0),
            gpu_memory_used_bytes: AtomicU64::new(0),
            gpu_available: AtomicBool::new(false),
        }
    }

    pub fn inc_active_streams(&self) {
        self.active_streams.fetch_add(1, Ordering::Relaxed);
    }

    /// 递减活跃流；饱和到 0，避免重复调用把仪表打成负数。
    pub fn dec_active_streams(&self) {
        let mut current = self.active_streams.load(Ordering::Relaxed);
        while current > 0 {
            match self.active_streams.compare_exchange_weak(
                current,
                current - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    pub fn active_streams(&self) -> i64 {
        self.active_streams.load(Ordering::Relaxed)
    }

    /// 记录一个检测批次：帧数 +1、框数累加、推理耗时累加。
    pub fn observe_detection(&self, boxes: usize, latency_ms: u64) {
        self.detection_frames.fetch_add(1, Ordering::Relaxed);
        self.detection_boxes
            .fetch_add(boxes as u64, Ordering::Relaxed);
        self.detection_latency_ms
            .fetch_add(latency_ms, Ordering::Relaxed);
    }

    pub fn detection_frames(&self) -> u64 {
        self.detection_frames.load(Ordering::Relaxed)
    }

    pub fn detection_boxes(&self) -> u64 {
        self.detection_boxes.load(Ordering::Relaxed)
    }

    pub fn detection_latency_ms(&self) -> u64 {
        self.detection_latency_ms.load(Ordering::Relaxed)
    }

    /// 采集侧丢帧：推理消费不过来时"最新帧槽位"被覆盖即计一次。
    pub fn inc_dropped_frames(&self) {
        self.dropped_frames.fetch_add(1, Ordering::Relaxed);
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    pub fn inc_dropped_records(&self) {
        self.dropped_records.fetch_add(1, Ordering::Relaxed);
    }

    /// 覆盖式写入（引擎侧已有独立计数器时由调用方同步过来）。
    pub fn set_dropped_records(&self, value: u64) {
        self.dropped_records.store(value, Ordering::Relaxed);
    }

    pub fn dropped_records(&self) -> u64 {
        self.dropped_records.load(Ordering::Relaxed)
    }

    /// 写入记录写队列的积压与容量（`remaining` 是 mpsc 剩余容量）。
    pub fn set_record_queue(&self, remaining: usize, capacity: usize) {
        let capacity = capacity as i64;
        self.record_queue_capacity
            .store(capacity, Ordering::Relaxed);
        self.record_queue_depth
            .store((capacity - remaining as i64).max(0), Ordering::Relaxed);
    }

    pub fn record_queue_depth(&self) -> i64 {
        self.record_queue_depth.load(Ordering::Relaxed)
    }

    pub fn record_queue_capacity(&self) -> i64 {
        self.record_queue_capacity.load(Ordering::Relaxed)
    }

    /// 由采样线程写入磁盘水位（字节）。
    pub fn set_disk_usage(&self, bytes: u64) {
        self.disk_usage_bytes.store(bytes, Ordering::Relaxed);
    }

    pub fn disk_usage_bytes(&self) -> u64 {
        self.disk_usage_bytes.load(Ordering::Relaxed)
    }

    /// 渲染 Prometheus 文本格式。慢变量不可用时整条指标省略，而不是谎报 0。
    pub fn render_prometheus(&self) -> String {
        let mut out = String::with_capacity(1536);
        push_metric(
            &mut out,
            "fireguard_active_streams",
            "gauge",
            "当前活跃的视频流会话数",
            self.active_streams(),
        );
        push_metric(
            &mut out,
            "fireguard_detection_frames_total",
            "counter",
            "已完成推理的检测批次数",
            self.detection_frames(),
        );
        push_metric(
            &mut out,
            "fireguard_detection_boxes_total",
            "counter",
            "检测框累计数量",
            self.detection_boxes(),
        );
        push_metric(
            &mut out,
            "fireguard_detection_latency_ms_sum",
            "counter",
            "推理耗时累计毫秒数",
            self.detection_latency_ms(),
        );
        push_metric(
            &mut out,
            "fireguard_dropped_frames_total",
            "counter",
            "采集侧因消费滞后被覆盖的帧数",
            self.dropped_frames(),
        );
        push_metric(
            &mut out,
            "fireguard_dropped_records_total",
            "counter",
            "写入队列满载丢弃的检测记录数",
            self.dropped_records(),
        );
        push_metric(
            &mut out,
            "fireguard_record_queue_depth",
            "gauge",
            "检测记录写队列当前积压条数",
            self.record_queue_depth(),
        );
        push_metric(
            &mut out,
            "fireguard_record_queue_capacity",
            "gauge",
            "检测记录写队列最大容量",
            self.record_queue_capacity(),
        );
        push_metric(
            &mut out,
            "fireguard_disk_usage_bytes",
            "gauge",
            "录像与结果目录占用的字节数",
            self.disk_usage_bytes(),
        );
        if self.cpu_available.load(Ordering::Relaxed) {
            let value = format!(
                "{:.1}",
                self.cpu_usage_permille.load(Ordering::Relaxed) as f64 / 10.0
            );
            push_metric(
                &mut out,
                "fireguard_cpu_usage_percent",
                "gauge",
                "进程所在主机的 CPU 使用率（百分比）",
                value,
            );
        }
        if self.gpu_available.load(Ordering::Relaxed) {
            let value = format!(
                "{:.1}",
                self.gpu_utilization_permille.load(Ordering::Relaxed) as f64 / 10.0
            );
            push_metric(
                &mut out,
                "fireguard_gpu_utilization_percent",
                "gauge",
                "NVIDIA GPU 使用率（百分比）",
                value,
            );
            push_metric(
                &mut out,
                "fireguard_gpu_memory_used_bytes",
                "gauge",
                "NVIDIA GPU 已用显存（字节）",
                self.gpu_memory_used_bytes.load(Ordering::Relaxed),
            );
        }
        out
    }

    /// 采样一次 CPU（Windows 用 `GetSystemTimes` 系统调用；其它平台跳过）。
    fn sample_cpu(&self) {
        #[cfg(windows)]
        {
            let Some((idle, total)) = read_cpu_times() else {
                return;
            };
            // 第一次采样只建立基线，差值不足一个周期时无法计算百分比。
            let mut last = match LAST_CPU.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some((prev_idle, prev_total)) = *last {
                let total_delta = total.saturating_sub(prev_total);
                let idle_delta = idle.saturating_sub(prev_idle);
                if total_delta > 0 {
                    let busy = total_delta.saturating_sub(idle_delta);
                    let permille = (busy as f64 * 1000.0 / total_delta as f64).round() as u64;
                    self.cpu_usage_permille
                        .store(permille.min(1000), Ordering::Relaxed);
                    self.cpu_available.store(true, Ordering::Relaxed);
                }
            }
            *last = Some((idle, total));
        }
    }

    /// 采样一次 GPU：复用与 `system.rs` 相同的 nvidia-smi 查询方式。
    fn sample_gpu(&self) {
        let mut cmd = std::process::Command::new("nvidia-smi");
        cmd.args([
            "--query-gpu=utilization.gpu,memory.used",
            "--format=csv,noheader,nounits",
        ]);
        // 发布版是 GUI 子系统：不隐藏控制台会闪黑窗。
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let Ok(output) = cmd.output() else {
            return;
        };
        if !output.status.success() {
            return;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let Some(line) = text.lines().next() else {
            return;
        };
        let mut parts = line.split(',').map(str::trim);
        let Some(utilization) = parts.next().and_then(|v| v.parse::<f64>().ok()) else {
            return;
        };
        if let Some(memory_mb) = parts.next().and_then(|v| v.parse::<u64>().ok()) {
            self.gpu_memory_used_bytes
                .store(memory_mb.saturating_mul(1024 * 1024), Ordering::Relaxed);
        }
        self.gpu_utilization_permille.store(
            (utilization * 10.0).round().clamp(0.0, 1000.0) as u64,
            Ordering::Relaxed,
        );
        self.gpu_available.store(true, Ordering::Relaxed);
    }
}

/// 进程级指标单例；热路径通过本模块的自由函数访问。
static METRICS: LazyLock<Metrics> = LazyLock::new(Metrics::new);

/// 采样线程是否已启动。`build_router` 可能被调用多次（测试/热重载），只允许起一个。
static SAMPLER: Once = Once::new();

/// CPU 采样的上一次 (idle, total) 系统时间片，用于计算差值。
#[cfg(windows)]
static LAST_CPU: Mutex<Option<(u64, u64)>> = Mutex::new(None);

pub fn inc_active_streams() {
    METRICS.inc_active_streams();
}

pub fn dec_active_streams() {
    METRICS.dec_active_streams();
}

pub fn active_streams() -> i64 {
    METRICS.active_streams()
}

pub fn observe_detection(boxes: usize, latency_ms: u64) {
    METRICS.observe_detection(boxes, latency_ms);
}

pub fn inc_dropped_frames() {
    METRICS.inc_dropped_frames();
}

pub fn inc_dropped_records() {
    METRICS.inc_dropped_records();
}

pub fn set_dropped_records(value: u64) {
    METRICS.set_dropped_records(value);
}

/// 由导出端点调用：把引擎当前的队列快照同步到指标。
pub fn set_record_queue(remaining: usize, capacity: usize) {
    METRICS.set_record_queue(remaining, capacity);
}

pub fn set_disk_usage(bytes: u64) {
    METRICS.set_disk_usage(bytes);
}

pub fn disk_usage_bytes() -> u64 {
    METRICS.disk_usage_bytes()
}

/// 渲染全局注册表的 Prometheus 文本。
pub fn render_prometheus() -> String {
    METRICS.render_prometheus()
}

/// 立即扫描并更新磁盘水位，返回本次统计到的字节数。
///
/// 同步阻塞（递归读目录），只允许在采样线程或 `spawn_blocking` 中调用。
pub fn sample_disk_usage(storage_dir: &Path, results_dir: &Path) -> u64 {
    let bytes = dir_size(storage_dir) + dir_size(results_dir);
    METRICS.set_disk_usage(bytes);
    bytes
}

/// 启动后台采样线程（幂等）：磁盘水位、CPU、GPU 每 60s 刷新一次。
///
/// 由 `build_router` 在装配路由时调用；多实例/测试中重复调用只会生效一次。
pub fn spawn_disk_sampler(storage_dir: PathBuf, results_dir: PathBuf) {
    SAMPLER.call_once(move || {
        let spawned = std::thread::Builder::new()
            .name("fg-metrics-sampler".to_string())
            .spawn(move || {
                // CPU 百分比依赖两次采样的差值，先建立基线并短暂等待，
                // 避免服务启动后的第一分钟没有 CPU 指标。
                METRICS.sample_cpu();
                std::thread::sleep(Duration::from_millis(500));
                loop {
                    sample_disk_usage(&storage_dir, &results_dir);
                    METRICS.sample_cpu();
                    METRICS.sample_gpu();
                    std::thread::sleep(SAMPLE_INTERVAL);
                }
            });
        if let Err(err) = spawned {
            tracing::warn!("[Metrics] 启动指标采样线程失败: {err}");
        }
    });
}

/// 递归统计目录占用；符号链接跳过，避免环导致的死循环。
fn dir_size(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file() {
                total = total.saturating_add(entry.metadata().map(|m| m.len()).unwrap_or(0));
            }
        }
    }
    total
}

fn push_metric(out: &mut String, name: &str, kind: &str, help: &str, value: impl AsMetricValue) {
    out.push_str("# HELP ");
    out.push_str(name);
    out.push(' ');
    out.push_str(help);
    out.push_str("\n# TYPE ");
    out.push_str(name);
    out.push(' ');
    out.push_str(kind);
    out.push('\n');
    out.push_str(name);
    out.push(' ');
    value.write_to(out);
    out.push('\n');
}

/// 统一整数/字符串两种取值，避免在渲染处反复 `to_string` 分配。
trait AsMetricValue {
    fn write_to(self, out: &mut String);
}

impl AsMetricValue for i64 {
    fn write_to(self, out: &mut String) {
        out.push_str(&self.to_string());
    }
}

impl AsMetricValue for u64 {
    fn write_to(self, out: &mut String) {
        out.push_str(&self.to_string());
    }
}

impl AsMetricValue for String {
    fn write_to(self, out: &mut String) {
        out.push_str(&self);
    }
}

#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct FileTime {
    low: u32,
    high: u32,
}

#[cfg(windows)]
fn filetime_to_u64(time: &FileTime) -> u64 {
    (u64::from(time.high) << 32) | u64::from(time.low)
}

/// 读取系统累计 idle/total 时间片；返回 `None` 表示调用失败。
#[cfg(windows)]
fn read_cpu_times() -> Option<(u64, u64)> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetSystemTimes(
            idle_time: *mut FileTime,
            kernel_time: *mut FileTime,
            user_time: *mut FileTime,
        ) -> i32;
    }

    let mut idle = FileTime::default();
    let mut kernel = FileTime::default();
    let mut user = FileTime::default();
    // SAFETY: 三个指针都指向本栈帧上有效的 FILETIME 结构。
    let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    // Windows 的 kernel time 已包含 idle time，total = kernel + user。
    let total = filetime_to_u64(&kernel).saturating_add(filetime_to_u64(&user));
    Some((filetime_to_u64(&idle), total))
}

#[cfg(test)]
mod tests {
    use super::Metrics;

    #[test]
    fn detection_counters_accumulate() {
        let metrics = Metrics::new();
        metrics.observe_detection(3, 40);
        metrics.observe_detection(0, 10);
        assert_eq!(metrics.detection_frames(), 2);
        assert_eq!(metrics.detection_boxes(), 3);
        assert_eq!(metrics.detection_latency_ms(), 50);
    }

    #[test]
    fn active_stream_gauge_never_negative() {
        let metrics = Metrics::new();
        metrics.inc_active_streams();
        metrics.inc_active_streams();
        assert_eq!(metrics.active_streams(), 2);
        metrics.dec_active_streams();
        assert_eq!(metrics.active_streams(), 1);
        metrics.dec_active_streams();
        metrics.dec_active_streams();
        assert_eq!(metrics.active_streams(), 0, "重复递减应饱和到 0");
    }

    #[test]
    fn dropped_counters_are_visible() {
        let metrics = Metrics::new();
        metrics.inc_dropped_frames();
        metrics.inc_dropped_frames();
        metrics.inc_dropped_records();
        assert_eq!(metrics.dropped_frames(), 2);
        assert_eq!(metrics.dropped_records(), 1);
    }

    #[test]
    fn render_contains_all_core_metrics_with_help_and_type() {
        let metrics = Metrics::new();
        metrics.inc_active_streams();
        metrics.observe_detection(5, 30);
        metrics.inc_dropped_frames();
        metrics.inc_dropped_records();
        metrics.set_disk_usage(2048);

        let text = metrics.render_prometheus();

        for name in [
            "fireguard_active_streams",
            "fireguard_detection_frames_total",
            "fireguard_detection_boxes_total",
            "fireguard_detection_latency_ms_sum",
            "fireguard_dropped_frames_total",
            "fireguard_dropped_records_total",
            "fireguard_disk_usage_bytes",
        ] {
            assert!(
                text.contains(&format!("# HELP {name} ")),
                "缺少 {name} 的 HELP 行"
            );
            assert!(
                text.contains(&format!("# TYPE {name} ")),
                "缺少 {name} 的 TYPE 行"
            );
            assert!(
                text.lines()
                    .any(|line| line.starts_with(&format!("{name} "))),
                "缺少 {name} 的取值行"
            );
        }

        assert!(text.contains("fireguard_active_streams 1"));
        assert!(text.contains("fireguard_detection_frames_total 1"));
        assert!(text.contains("fireguard_detection_boxes_total 5"));
        assert!(text.contains("fireguard_detection_latency_ms_sum 30"));
        assert!(text.contains("fireguard_disk_usage_bytes 2048"));

        // 未采样时 CPU/GPU 指标整条省略，避免谎报 0。
        assert!(!text.contains("fireguard_cpu_usage_percent"));
        assert!(!text.contains("fireguard_gpu_utilization_percent"));
    }

    #[test]
    fn gauge_values_are_not_negative_in_output() {
        let metrics = Metrics::new();
        metrics.dec_active_streams();
        let text = metrics.render_prometheus();
        assert!(text.contains("fireguard_active_streams 0"));
        assert!(!text.contains("fireguard_active_streams -"));
    }
}
