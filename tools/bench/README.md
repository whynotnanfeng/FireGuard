# 基准脚本（M0-07）

> 实现任务 **M0-07**。脚本只报告、不判定；**外推数字不得写入验收标准**（开发文档 8.2）。

## 用途

在本地低配硬件约束下建立**可外推的相对性能模型 + 瓶颈分解**，并产出可重复脚本，真机到位后直接重跑。

## 三档分类（报告里必须标注）

| 档 | 含义 | 本项目脚本 |
|---|---|---|
| **A** | 本地可直接测，外推性强 | `bench_infer.ps1`（batch 延迟/吞吐/显存）、`bench_storage.ps1`（SQLite/MinIO/磁盘吞吐与 IOPS） |
| **B** | 缩比或等价替代 | `bench_media.ps1`（320×180@2fps 单路资源曲线）、`bench_storage.ps1` 的磁盘 IOPS |
| **C** | 真需目标硬件 | 脚本不覆盖（多卡调度、MIG/MPS、50–500 路 720p/1080p、多节点纠删码） |

## 脚本

| 脚本 | 说明 | 关键参数 |
|---|---|---|
| `bench_infer.ps1` | 推理耗时 / 吞吐 / 显存采样 | `-BatchSizes 1,2,4,8`、`-Iterations`、`-Warmup`、`-Runner`、`-ModelPath`、`-DryRun` |
| `bench_media.ps1` | 最小画面配方单路资源曲线 | `-ProcessName`、`-DurationSec`、`-SampleMs`、`-Width 320 -Height 180 -Fps 2`、`-DryRun` |
| `bench_storage.ps1` | SQLite / MinIO / 磁盘写入与 IOPS | `-Target disk\|sqlite\|minio\|all`、`-MaxBytesMB`（硬上限 256）、`-WriteThrough`、`-DryRun` |
| `run_all.ps1` | 依次运行并汇总 | `-DryRun`、`-SkipMedia`、`-ProcessName`、`-MediaDurationSec` |

## 运行

```powershell
# 冒烟：不启动推理/服务，产出样例报告（全部标记 extrapolated）
powershell -ExecutionPolicy Bypass -File tools\bench\bench_infer.ps1 -DryRun
powershell -ExecutionPolicy Bypass -File tools\bench\run_all.ps1 -DryRun

# 真实测量
powershell -ExecutionPolicy Bypass -File tools\bench\bench_storage.ps1 -Target all -WriteThrough
powershell -ExecutionPolicy Bypass -File tools\bench\bench_media.ps1 -ProcessName fireguardd -DurationSec 20
powershell -ExecutionPolicy Bypass -File tools\bench\bench_infer.ps1 -Runner path\to\runner.exe -ModelPath testdata\model\yolo11n.onnx
```

> `bench_infer.ps1` 真实测量需要一个能执行单次推理的 runner（本仓库暂无独立推理 CLI）。
> 未提供 `-Runner` 时输出 `status=skipped`，不会伪造 measured 数据。

## 输出

`tools/bench/out/`：

- `report-<bench>-<timestamp>.json` / `.md`：单组件报告。
- `report-all-<timestamp>.json` / `.md`：`run_all.ps1` 汇总。

每条指标包含 `kind = measured | extrapolated` 与 `tier = A | B | C`，以及 `note` 说明外推公式或采样方式。

## 硬规则

- **外推数字不得进入验收标准**，只作设计输入。
- 每项必须标注属于哪一档。
- 报告必须区分"实测"与"外推"，并给出外推依据与不确定性区间。
- 真机到位后重跑全部基准，并复算 M3/M4 目标。

## 测试卫生（脚本已内置）

- 存储写入只落 `%TEMP%\fg-bench-*`，**单次 ≤ 256MB**；超过会钳制并记录。
- `WriteThrough` 可选；不加时测到的是文件系统缓存速度。
- 清理一律用 `[System.IO.File]::Delete()` / `[System.IO.Directory]::Delete()`，不用 `Remove-Item`。
- 不写项目 `data/` 或仓库根目录。

## 参考

- M0 任务清单：开发文档第 6 章；基准规范：8.2
