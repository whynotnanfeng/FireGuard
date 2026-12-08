# FireGuard 性能基线（M0-07）

> 本文件是 `tools/bench/` 的**报告交付物**，补齐 M0-07 的"瓶颈排序 + 外推模型 + 目标硬件预算区间"。
> **硬规则（开发文档 8.2）：`extrapolated` / `estimated` 数字不得写入验收标准，只作设计输入。**
> 真机到位后必须重跑并复算 M3/M4 目标；本文件中的"实测"只代表下表中的这一台开发笔记本。

- 报告日期：2026-12-08（Asia/Shanghai）
- 实测主机：`DESKTOP-OFODS7M`
- 数据来源：`tools/bench/out/`（已 gitignore，可随时重跑覆盖）

---

## 0. 结论摘要

1. **本机可测项只有存储**：磁盘顺序写 **117.4 MB/s**（WriteThrough）、小文件 **722 files/s**、SQLite 单事务 WAL 写入 **2362.5 rows/s**（均为 measured）。
2. **推理与媒体没有 measured**：仓库无独立推理 CLI，且本轮不启动服务，`bench_infer.ps1` / `bench_media.ps1` 只跑 DryRun；其数值是占位外推，不引用为结论。
3. **瓶颈排序（综合 50 路 / 500 路）**：推理算力（GPU 显存与吞吐）> 解码 CPU > 标注编码 CPU > 磁盘写 > 网络 > 事件库写入。
   - ≤50 路（S 档）的硬约束是**单卡推理吞吐**：按项目已有 30 ms/帧（GTX 1060 Max-Q，720p 单模型），15 fps/路时单卡只能带约 2 路。
   - 50–500 路（M 档）的硬约束转为**解码 CPU 总量 + GPU 总量**：500 路软件解码约需 225–325 vCPU；500 路 720p 标注写入约 62–83 MB/s，已接近单块 SATA SSD 的实测上限（117 MB/s）。
4. **预算区间**（全部 `estimated` / `TO VERIFY`，见第 4 章）：S 档建议 32–64 vCPU（软件编解码，GPU 编解码路径 8–16）/ 32 GB / 1–5×24 GB GPU / 0.5–2 TB SSD / 1 GbE；M 档按 500 路峰值约 80–650 vCPU / 128–256 GB / 72 GB–1.1 TB VRAM（随检测帧率与模型数变化很大）/ 10–50 TB 可用存储 / 10 GbE。

---

## 1. 实测（measured）

### 1.1 环境

| 项 | 值 | 采集方式 |
|---|---|---|
| 主机 | DESKTOP-OFODS7M | `$env:COMPUTERNAME` |
| OS | Windows 10 (19045) | `Environment.OSVersion` |
| CPU | Intel Core i7-8750H，6 核 / 12 线程，2.2 GHz | `Win32_Processor` |
| 内存 | 15.8 GB | `Win32_ComputerSystem.TotalPhysicalMemory` |
| 磁盘 | 2× SATA SSD：Micron 1100 512 GB、Colorful SL500 1 TB（无 NVMe） | `Get-PhysicalDisk` |
| `%TEMP%` 所在盘 | C:（Micron SATA SSD），基准写入落在这里 | `$env:TEMP` |
| GPU | NVIDIA GeForce GTX 1060 Max-Q，6144 MiB，驱动 581.57 | `nvidia-smi` |
| sqlite3 | 3.45.3（`D:\Anaconda\Library\bin\sqlite3.exe`） | `sqlite3 --version` |
| PowerShell | 5.1（脚本按 PowerShell 5 兼容编写） | `$PSVersionTable` |

### 1.2 实测命令

```powershell
# 磁盘顺序写 + 小文件 IOPS（WriteThrough，32 MB，4 MB chunk，100 个 4 KB 小文件）
powershell -ExecutionPolicy Bypass -File tools\bench\bench_storage.ps1 -Target disk -MaxBytesMB 32 -SmallFiles 100 -WriteThrough

# SQLite WAL 单事务插入（5000 行）
powershell -ExecutionPolicy Bypass -File tools\bench\bench_storage.ps1 -Target sqlite -Records 5000

# 推理 / 媒体：无 runner、无运行进程，只做冒烟（不产生 measured）
powershell -ExecutionPolicy Bypass -File tools\bench\bench_infer.ps1 -DryRun
powershell -ExecutionPolicy Bypass -File tools\bench\bench_media.ps1 -DryRun
```

原始报告文件（`tools/bench/out/`，gitignore）：

- `report-storage-20261208-094953.{json,md}`（disk）
- `report-storage-20261208-095008.{json,md}`（sqlite）
- `report-infer-20261208-095008.{json,md}`（DryRun）
- `report-media-20261208-095007.{json,md}`（DryRun）

### 1.3 原始数字

| 指标 | 值 | 单位 | kind | tier | 备注 |
|---|---|---|---|---|---|
| `seq_write_throughput` | 117.4 | MB/s | measured | B | 32 MB，WriteThrough，chunk 4 MB |
| `seq_write_iops` | 29.3 | ops/s | measured | B | 4 MB/op |
| `small_file_iops` | 722.3 | files/s | measured | B | 100 × 4 KB（非 WriteThrough） |
| `sqlite_insert_throughput` | 2362.5 | rows/s | measured | A | 5000 行，WAL，单事务，sqlite3 CLI |

由实测值换算的派生量（同一数据，仅单位换算）：

| 派生指标 | 换算 | 值 |
|---|---|---|
| 4 MB 块写入延迟 | 1000 / 29.3 ops/s | ≈ 34.1 ms/op |
| 4 KB 小文件创建+写延迟 | 1000 / 722.3 files/s | ≈ 1.38 ms/file |
| SQLite 单行写入延迟 | 1000 / 2362.5 rows/s | ≈ 0.42 ms/row |

### 1.4 本轮未能实测的项（明确不伪造）

| 项 | 状态 | 原因 |
|---|---|---|
| 推理延迟 / 吞吐 / 显存 | **未实测** | 仓库无独立推理 CLI（`bench_infer.ps1` 需要 `-Runner`）；未提供 runner 时脚本输出 `status=skipped` |
| 单路媒体资源曲线 | **未实测** | 本轮不启动 `fireguardd`，`bench_media.ps1` 找不到进程即 `skipped`；DryRun 数值为占位 |
| MinIO 集群写入 | **未实测** | 需要 `mc` + 运行中的 MinIO，超出本轮约束 |
| 多卡 / MIG / MPS / 50–500 路端到端 | **未实测** | C 档，必须真机 |

> `bench_infer.ps1 -DryRun` 的 `latency_b*` / `vram_b*`、`bench_media.ps1 -DryRun` 的 `cpu_avg` / `rss_growth`
> 均为脚本内写死的占位公式，**本文件不引用其数值作为结论**。

---

## 2. 瓶颈排序（按对 50 路 / 500 路的影响）

前提假设：720p、H.264、检测 5–15 fps/路（`DETECTION_FPS_STREAM` 默认 15）、标注 HLS 10 fps/路
（`ANNOTATED_HLS_FPS` 默认 10）、单模型为主（双光双模型时推理项 ×2）。

| 排名 | 环节 | 50 路影响 | 500 路影响 | 依据类别 | 主要缓解 |
|---|---|---|---|---|---|
| 1 | **推理算力（GPU 吞吐/显存）** | 15 fps/路时单张 GTX 1060 只能带约 2 路，S 档即需 1–4 张 24 GB 卡 | 15 fps 单模型需 23–45 张 24 GB 卡；降到 2 fps 可降到 3–6 张 | **项目已有数据 + 公式推导** | 降检测帧率、动态批处理、FP16、多卡 |
| 2 | **解码 CPU** | 软件解码 0.45–0.65 vCPU/路 → 23–33 vCPU | 软件解码 225–325 vCPU，单机不可行 | **项目已有数据 + 公式推导** | GPU 硬解（NVDEC）/ 多 worker |
| 3 | **标注编码 CPU** | libx264 0.1–0.25 vCPU/路 → 5–13 vCPU | 50–125 vCPU | **estimated + 公式推导** | NVENC/QSV/AMF，或降标注帧率 |
| 4 | **磁盘写** | 50 × 1 Mbps ≈ 6.3 MB/s，占实测单盘 5% | 62–83 MB/s，占实测单盘（117 MB/s）的 53–71%，且随保留时长线性涨 | **实测 + 代码公式**（`target_bitrate`） | NVMe / MinIO 集群 / 缩短保留 |
| 5 | **网络** | 50 × 2–4 Mbps ≈ 100–200 Mbps 入向 | 1–2 Gbps 入向，回放再叠加 | **公式推导** | 10 GbE、边缘侧解码、就近存储 |
| 6 | **事件/检测记录写入** | 50 × 2 条/s = 100 行/s，远低于实测 2362 行/s | 1000 行/s，仍低于实测单事务吞吐；需换 PG + 批量提交 | **实测 + 项目已有数据** | `write_batch`（512 条/30 ms）、PG |

### 2.1 逐条依据说明

- **推理（排名 1）**：`docs/reference/test-cases.md` 实测 GTX 1060 Max-Q + DirectML：720p 单模型约
  30 ms/帧（`CLAUDE.md`），双模型合计 82–110 ms/帧；CPU 推理 190–235 ms/帧。
  按 15 fps/路：单模型每路占用 GPU 时间 = 15 × 30 ms = **0.45 GPU·秒/秒**，即单卡理论上限约 2.2 路；
  50 路 15 fps ≈ 22.5 张 GTX 1060 当量，500 路 ≈ 225 张当量。降到 5 fps 时分别 ÷3。
  这是**项目已有实测**（不是本机本轮实测），跨 GPU 代际换算见 3.2。
- **解码（排名 2）**：`docs/simulator.md` 记录 1080p H.264 软件解码 CPU 约 10–15%（该文机器），
  GPU 硬解约 2%；折算到本机 12 线程约 1.0–1.5 vCPU/路（1080p），按像素比 0.444 折到 720p 为
  0.45–0.65 vCPU/路。属**项目已有数据 + 公式推导**，非本轮实测。
- **编码（排名 3）**：本轮没有 libx264 编码基准，系数 0.1–0.25 vCPU/路（720p@10 fps，veryfast 级）
  是**estimated**，`TO VERIFY`。无硬件编码器时 `fg-media` 回退 libx264（见 `CLAUDE.md`）。
- **磁盘（排名 4）**：码率不是拍脑袋——`rust/crates/fg-media/src/ffmpeg.rs::target_bitrate`
  规定 1080p30 ≈ 6 Mbps 线性缩放并钳制在 1–16 Mbps。720p@10 fps 计算值 0.89 Mbps 被钳到
  **1 Mbps/路**；500 路即 62.5 MB/s，与实测单块 SATA SSD 117 MB/s 对比只剩不到 2 倍余量，
  且这只是 annotated 一路（`RECORD_RAW_HLS` 关闭时）。
- **网络（排名 5）**：入向按摄像机 2–4 Mbps/路（720p/1080p 常见值，**公式假设**）；
  回放每观众 1–2 Mbps，按并发观众数另加。
- **事件库（排名 6）**：默认 `DETECTION_RECORD_FPS=2`；500 路 = 1000 行/s。本轮 SQLite CLI 实测
  2362 行/s 是**含进程启动与逐句解析的下界**，生产用预编译语句 + `write_batch` 会更高，
  因此单机 SQLite 在 500 路记录写入上不是首要不稳定源；但控制面/查询并发需要 PG（M 档设计）。

---

## 3. 外推模型

> 本章全部是**模型与区间**，不是实测。除特别注明外均为 `estimated`，真机必须复核。

### 3.1 显存模型

```
VRAM(batch) ≈ S × (W + O_sess) + A1 × k(batch) + Slack
  S       = 每模型会话数（GPU 默认 INFERENCE_POOL_SIZE=2）
  W       = 权重占用（ONNX 文件大小量级，FP32；FP16/INT8 约 ×0.5–0.6）
  O_sess  = 单会话上下文/工作区，estimated 0.2–0.5 GB
  A1      = batch=1 的激活占用，estimated 0.15–0.30 GB（640×640 输入量级）
  Slack   = arena 预留，取 (S×W + S×O_sess + A1×k) 的 20–30%
```

batch 系数区间 `k(batch)`（`estimated`，不同模型/算子融合差异大，**TO VERIFY**）：

| batch | k 区间 | 说明 |
|---|---|---|
| 1 | 1.0 | 基准 |
| 2 | 1.8–2.0 | 近似线性 |
| 4 | 3.4–4.0 | 仍近线性，arena 复用略有节省 |
| 8 | 6.5–8.0 | 接近线性，收益来自吞吐而非显存 |

本仓库模型的权重量级（**实测：文件大小**，`testdata/model/`）：

| 模型 | ONNX 大小 | 备注 |
|---|---|---|
| `yolo11n.onnx` | 10.1 MB | 通用 COCO |
| `yolo11n_single_fire.onnx` | 9.9 MB | 单类别火焰 |
| `rgbir_model.onnx` | 16.7 MB | 双光单模型 |
| `yolo11rgb.onnx` / `yolo11ir.onnx` | 36.3 MB | 单光对照 |
| `ssd_rgb.onnx` / `ssd_ir.onnx` | 91.8 MB | 旧 SSD |

示例（`estimated`）：`yolo11n` + 2 会话 + batch 1 ≈ 2×(0.01+0.35) + 0.22 ≈ **0.94 GB**，
含 slack 约 **1.1–1.3 GB**；测试集 7 个模型全部加载（权重约 293 MB）+ 2 会话 + batch 8
≈ **9–15 GB**，因此 24 GB 卡可容纳多模型池，但仍需按实际 arena 复核。

### 3.2 CPU 每路系数（按分辨率缩放）

缩放规则：`系数(目标分辨率) ≈ 系数(1080p) × (目标像素数 / 1920×1080) × (fps / 30)`
（编码/解码帧率按实际处理帧率，不是源帧率）。

| 阶段 | 1080p30 系数 | 720p 折算 | 依据类别 | 备注 |
|---|---|---|---|---|
| 软件解码（H.264） | 1.0–1.5 vCPU | 0.45–0.65 vCPU | 项目已有数据（10–15%）+ 公式 | 480p 约再 ×0.25 |
| 硬件解码（NVDEC） | 0.05–0.1 vCPU | 0.02–0.05 vCPU | estimated | 受每卡解码器数量上限约束（消费级 1–2 个/卡） |
| 标注编码 libx264（10–15 fps） | 0.3–0.7 vCPU | 0.1–0.25 vCPU | estimated，TO VERIFY | veryfast 级；无硬件编码器时的回退路径 |
| 标注编码 NVENC | 0.05–0.1 vCPU | 0.02–0.05 vCPU | estimated | 消费级驱动有并发会话上限（历史 2–5，需实测） |
| 预处理（缩放/归一化/BGR） | 0.06–0.15 vCPU | 0.03–0.08 vCPU | estimated | Rust 侧，随分辨率线性 |
| 融合/跟踪（每路每帧 1 次） | 0.02–0.05 vCPU | 0.01–0.03 vCPU | estimated | WBF + 全局贪心匹配 |

合计（`estimated`）：

- 全软件路径：720p 约 **0.6–1.0 vCPU/路** → 50 路 30–50 vCPU，500 路 300–500 vCPU。
- GPU 解/编码路径：约 **0.12–0.25 vCPU/路** → 50 路 6–13 vCPU，500 路 60–125 vCPU。

推理算力换算（项目已有实测：30 ms/帧 @GTX 1060 Max-Q，720p 单模型）：

| 场景 | GTX 1060 当量 | 换算为 24 GB 数据中心卡（相对性能 r=5–10×，estimated） |
|---|---|---|
| 50 路 @2 fps | 3.0 | 0.3–0.6 张 |
| 50 路 @5 fps | 7.6 | 0.8–1.5 张 |
| 50 路 @15 fps | 22.5 | 2.3–4.5 张 |
| 500 路 @2 fps | 30 | 3–6 张 |
| 500 路 @5 fps | 75 | 8–15 张 |
| 500 路 @15 fps | 225 | 23–45 张 |

> 双光双模型任务在表中数字上 ×2。动态批处理可在吞吐上再乘 1.3–1.8×（`estimated`，拐点待 M0/M4 曲线，
> 见 3.5），但会放大单批延迟。

### 3.3 带宽模型

```
入向带宽 = 路数 × 单路码率（摄像机原始码流，2–4 Mbps/路）
出向带宽 = 并发观众数 × 单路播放码率（标注流 1–2 Mbps/路）
总带宽   = 入向 + 出向 + 存储/复制流量（集群内部另计）
```

| 规模 | 入向（2–4 Mbps/路） | 出向（按 10% 并发观众，1–2 Mbps） |
|---|---|---|
| 50 路 | 100–200 Mbps | 5–10 Mbps |
| 500 路 | 1–2 Gbps | 50–100 Mbps |

### 3.4 存储模型

```
逻辑写入速率 = 路数 × 单路标注码率
容量         = 路数 × 单路码率 × 保留时长 × 冗余系数
```

单路码率来自代码公式（720p@10 fps → 1 Mbps；720p@15 fps → 1.33 Mbps；1080p@10 fps → 2 Mbps）。
1 Mbps ≈ 450 MB/小时/路。

| 规模 | 写入（1–1.33 Mbps/路） | 12 h 保留（逻辑） | 冗余后（MinIO 1.5×） |
|---|---|---|---|
| 50 路 | 6.3–8.3 MB/s | 270–360 GB | 0.4–0.55 TB |
| 500 路 | 63–83 MB/s | 2.7–3.6 TB | 4.0–5.4 TB |

> 实测单块 SATA SSD 顺序写 117.4 MB/s：500 路已占用 53–71%，且这是**平均码率**，CBR 峰值、
> 分片重写与保洁删除会进一步放大 IO。检测记录另计：500 路 × 2 条/s × 30 天 ≈ 2.6×10⁹ 行，
> 按 100 B/行估算约 260 GB（不含索引，estimated）——这也是 M 档必须上 PG 分区/归档的原因之一。

### 3.5 动态批处理：延迟-吞吐形状

- **形状**：吞吐随 batch 次线性上升，在 batch≈4–8 接近拐点后趋平；单批延迟近似线性上升，
  并额外叠加排队等待（到达率接近容量时，等待 ≈ (b−1)/2 × 单条服务时间）。
- **收益来源**：固定开销（kernel launch、H2D/D2H、ORT 调度）被摊薄；拐点由算子融合与显存带宽决定。
- **可用占位形状（`extrapolated`，来自 `bench_infer.ps1 -DryRun`，仅示意，不可用于容量规划）**：

| batch | 延迟（ms/batch，占位） | 吞吐（items/s，占位） |
|---|---|---|
| 1 | 30.0 | 33.3 |
| 2 | 46.5 | 43.0 |
| 4 | 79.5 | 50.3 |
| 8 | 145.5 | 55.0 |

- **真实曲线待 M0 推理 runner / M4 动态批处理实测**；替换方式见第 6 章与 `README.md`。

---

## 4. 目标硬件预算区间（estimated / TO VERIFY）

> 以下**全部是估算区间**，用于部署描述（`deploy/compose`、`deploy/helm`）的 sizing 输入，
> **不是验收值**。区间宽度来自"检测帧率 × 模型数 × 硬件路径（CPU 软编解 vs GPU 硬编解）"的组合。

### 4.1 S 档（≤50 路）

| 资源 | 估算区间 | 假设与依据 | 状态 |
|---|---|---|---|
| CPU | **32–64 vCPU**（软件编解码）；**8–16 vCPU**（GPU 编解码） | 0.6–1.0 vCPU/路 × 50 = 30–50，留 30% 余量；GPU 路径 0.12–0.25 × 50 | estimated / TO VERIFY |
| 内存 | **32 GB**（最低 16 GB） | 每路缓冲 100–200 MB + 服务与 DB 缓存 4–8 GB | estimated / TO VERIFY |
| GPU | **1–2× 24 GB**（≤5 fps 单模型）；**3–5× 24 GB**（15 fps 单模型）；双模型 ×2 | 表 3.2 换算 + 显存模型 3.1 | estimated / TO VERIFY |
| 磁盘 | **0.5–2 TB 可用 SSD**，写入 6–8 MB/s | 12 h 保留 0.27–0.36 TB + OS/模型/DB/临时；≥2× 余量 | estimated / TO VERIFY |
| 网络 | **1 GbE** | 入向 100–200 Mbps + 回放 | estimated / TO VERIFY |

### 4.2 M 档（50–500 路，一期 500 路峰值）

| 资源 | 估算区间（500 路） | 假设与依据 | 状态 |
|---|---|---|---|
| CPU | **80–160 vCPU**（GPU 编解码）；**390–650 vCPU**（全软件） | 0.12–0.25 与 0.6–1.0 vCPU/路 × 500，含 30% 余量 | estimated / TO VERIFY |
| 内存 | **128–256 GB** | 每路 100–200 MB 缓冲（50–100 GB）+ 控制面/DB/PG/MinIO 客户端 | estimated / TO VERIFY |
| GPU 显存 | **72–360 GB**（2–5 fps 单模型，3–15×24 GB）；**550–1080 GB**（15 fps 单模型）；双模型 ×2 | 表 3.2 + 显存模型 | estimated / TO VERIFY |
| 磁盘（对象存储） | **10–50 TB 可用**（随保留时长线性） | 12 h 逻辑 2.7–3.6 TB × 1.5 冗余 + 余量；24 h 翻倍 | estimated / TO VERIFY |
| 网络 | **10 GbE 起**，建议 2×10 GbE 上联 | 入向 1–2 Gbps + 回放 + 集群复制 | estimated / TO VERIFY |

对照现有 Helm 默认值（`deploy/helm/fireguard/values.yaml`）：control 请求 0.5 vCPU / 512 Mi，
media-worker 2–4 vCPU / 2–4 GiB，inference-worker 请求 1 vCPU / 4 GiB + 1 GPU。这些是**起步值**，
不等于 500 路容量结论；`values.yaml` 中的 GPU 请求按"每 worker 1 卡"给，扩缩由 HPA/调度器决定。

### 4.3 预算使用方式

- 先把**检测帧率与模型数**定死，再套表 3.2 得到 GPU 总当量；不要直接用"路数 × 固定卡数"。
- CPU 预算必须标注走的是软件编解码还是 GPU 编解码路径；两条路径差 4–5 倍。
- 存储预算按"码率公式 × 保留时长 × 冗余系数"重算，`STREAM_RETENTION_HOURS` 是最大杠杆。

---

## 5. 待真机复核清单（C 档）

| # | 复核项 | 为什么必须真机 | 建议方法 |
|---|---|---|---|
| 1 | 推理真实延迟/吞吐/显存（batch 1/2/4/8） | 本机无 runner，现有 30 ms 只来自 GTX 1060 Max-Q | 提供 `-Runner` 跑 `bench_infer.ps1`，或实现 M0 bench harness |
| 2 | 动态批处理拐点与延迟 SLO | 拐点由算子/带宽决定，占位公式不可用 | 逐 batch 测吞吐-延迟曲线，定位 knee |
| 3 | MIG / MPS 共享效果 | 切分后的实际算力、显存隔离与抖动未知 | A100/H100 上开 MIG 实例对比独立卡；MPS 测多进程并发 |
| 4 | 多卡扩展效率 | PCIe 带宽、数据加载、会话池争用 | 2/4/8 卡下吞吐曲线与单卡线性外推对比 |
| 5 | 50–500 路 720p/1080p 端到端 | 解码/编码/推理/融合/HLS 全链路叠加后非线性 | 合成 RTSP 源 + 真实摄像机，按 2/5/15 fps 检测分档压测 |
| 6 | MinIO 集群写吞吐与分片 churn | 纠删码、小对象、并发 PUT 与单盘测试差异大 | 4+2 纠删码集群，按 62–83 MB/s 持续写 + 保洁删除 |
| 7 | 硬件解码器/编码器会话上限 | 消费级驱动并发上限与数据中心卡不同 | 单卡跑满 NVDEC/NVENC 会话，记录失败点 |
| 8 | PG 写入与保留清理并发 | 1000 行/s + 保留清扫 + 查询并发 | PG 主从 + `write_batch` 压测，观察 p99 |
| 9 | 网络入向/出向峰值 | 200–400 路以上受交换机与多播/单播策略影响 | 用 10 GbE 环境抓包统计实际码率与丢包 |

---

## 6. 复跑与替换数字

完整流程见 [`README.md`](./README.md) 的"复跑与替换数字"一节。要点：

1. 跑 `bench_storage.ps1 -Target disk ...`、`bench_storage.ps1 -Target sqlite ...` 得到本机 measured；
2. 跑 `bench_infer.ps1 -Runner <exe> -ModelPath <onnx>` 与 `bench_media.ps1 -ProcessName fireguardd`
   才能在报告里新增 measured 的推理/媒体数据；
3. 把 `tools/bench/out/report-*.md` 中的数值与日期填回本文件第 1 章，并保留 `kind` 标注；
4. 第 2–4 章如需调整，必须继续标注 `实测` / `项目已有数据` / `公式推导` / `estimated`，
   且**不得**把外推值写成验收阈值。

---

## 7. 局限与假设

- 存储实测是**单次小样本**（32 MB、100 个 4 KB 文件），且 `%TEMP%` 在系统盘，可能受杀毒/索引影响；
  只代表这块 Micron SATA SSD 的当下状态，不代表目标硬件。
- 小文件测试未使用 WriteThrough，测到的包含文件系统缓存效应；顺序写使用了 WriteThrough。
- SQLite CLI 吞吐包含进程启动与逐条语句解析，是应用批量写入的**下界**。
- 推理结论来自**项目历史实测**（GTX 1060 Max-Q，720p，DirectML），不是本轮测量；
  换 GPU 代际、换模型、换 FP16/INT8 都需要重测。
- 本机为笔记本（Max-Q），存在功耗/温度限制，绝对性能不宜直接外推到服务器 CPU。
- 所有 estimated 区间未考虑：模型数量增长、双光双模型、GB28181 级联、跨机房复制。
