# 回归测试用例（内部）

本文件记录必须随版本回归的业务用例。改动**融合 / 跟踪 / 媒体管线 / 双光通道 / 前端播放器**
任一处，发布前都要把这里标「必跑」的用例跑一遍。

一键执行：`powershell -ExecutionPolicy Bypass -File scripts\test_rgbir_case.ps1`
（脚本自带服务启动、推流、建模、判定与清理，参数见文末）

---

## TC-RGBIR-01 双光双模型融合视频流（必跑）

### 覆盖点

| 链路 | 覆盖内容 |
|------|----------|
| 双光采集 | 两路 RTSP 同时采集，分辨率不同（1920×1080 / 900×720）归一化到同一尺寸 |
| 多模型融合 | 双光单模型 `rgbir_model`（rgb+ir 双输入）+ 单光模型 `yolo11rgb` 走 MCCF 融合（Fire/Smoke）与 WBF 回退（其他类别） |
| 类别映射 | 两个模型的类别必须落到同一套名字（`smoke/fire/person`），不能出现 `Class 0` |
| 标注输出 | RGB `stream_annotated.m3u8` 与 IR `stream_ir_annotated.m3u8` 都要出帧、都要画框 |
| 跟踪事件 | 事件表按目标输出 Enter/Leave，活跃数、类别、时长、置信度可读 |
| 前端 | 40 秒内出画面；IR/RGB 切换后都有检测框；右侧"活跃"与画面框对应 |

### 测试数据（`testdata/`，不进 Git）

| 用途 | 路径 | 说明 |
|------|------|------|
| RGB 视频 | `testdata/video/video2_RGB.MP4` | 1920×1080 / 30fps / 348s / 1.5GB |
| IR 视频 | `testdata/video/video2_T.mp4` | 900×720 / 30fps / 348s（含音轨，推流时 `-an`） |
| 双光模型 | `testdata/model/rgbir_model.onnx` | 双输入 `rgb`+`ir`，类别 smoke/fire/person |
| 单光模型 | `testdata/model/yolo11rgb.onnx` | 单输入 rgb，类别 smoke/fire/person |

> `video2_RGB.MP4` 与 `video2_T.mp4` 是**同一场景的 RGB / 热成像对**，必须成对使用；
> 换素材时也要保证两路同轴，否则 IR 画面上的框会偏移（属预期，不算缺陷）。

### 任务配置

| 项 | 值 |
|----|-----|
| 任务类型 | 实时视频流（`stream`） |
| 输入模式 | RGB + IR |
| 数据来源 | RTSP 两路（`rtsp://…/tc_rgb;rtsp://…/tc_ir`） |
| 模型组合 | `rgbir_model.onnx`（权重 1.0）+ `yolo11rgb.onnx`（权重 1.0） |
| 全局阈值 | 0.45（低于 0.35 误检明显增多，高于 0.6 会漏掉远处烟雾） |
| 融合 IoU 阈值 | 0.55（MCCF 聚类 / WBF 共用，配置键 `wbf_iou_threshold`） |

### 执行方式

**A. 一键脚本（推荐）**

```powershell
# 默认用 dist\FireGuard\FireGuard.exe + testdata 素材，端口 8090
powershell -ExecutionPolicy Bypass -File scripts\test_rgbir_case.ps1

# 保留现场（日志、录像、抽帧都留下）
powershell -ExecutionPolicy Bypass -File scripts\test_rgbir_case.ps1 -KeepData

# 已经推好 tc_rgb / tc_ir 两路流，跳过推流
# （脚本自带 MediaMTX 须在 8555/9996 运行，源地址为脚本或 -StreamHost 选定的内网 IPv4）
powershell -ExecutionPolicy Bypass -File scripts\test_rgbir_case.ps1 -SkipStreams

# 指定推流绑定的内网 IPv4（默认自动选择带默认网关的 RFC1918 地址）
powershell -ExecutionPolicy Bypass -File scripts\test_rgbir_case.ps1 -StreamHost 192.168.1.10
```

脚本会：启动服务（临时数据目录）→ 注册账号 → 上传两个模型 → 另起测试 MediaMTX（8555/9996）→
ffmpeg 推两路 RTSP → 创建并执行双光任务 → 采集性能指标 → 判定 → 停止任务并清理。
退出码 0=自动判定项全通过，1=有失败项。

> 推流不使用后端自带的 MediaMTX（8554/9997）：该实例用随机凭据做了 internal 鉴权且只放行
> 已注册路径，匿名推流会被拒绝；后端出站策略也拒绝 loopback 源地址。测试实例与模拟器拓扑一致，
> 绑定本机内网 IPv4，任务源与真实局域网摄像头走同一条校验路径。

**B. 手工执行（对照用）**

1. 启动服务，注册账号并登录。
2. 模型管理上传 `rgbir_model.onnx`（输入 RGB+IR）与 `yolo11rgb.onnx`（输入 RGB）。
3. 起一个测试用 MediaMTX（与脚本相同：本机内网 IPv4、允许匿名发布），再推两路 RTSP：

   ```yaml
   # %TEMP%\mtx-test.yaml；把 <内网IPv4> 换成 ipconfig 里的局域网地址
   logLevel: warn
   rtspTransports: [tcp]
   rtspAddress: <内网IPv4>:8555
   api: yes
   apiAddress: 127.0.0.1:9996
   rtmp: no
   srt: no
   hls: no
   webrtc: no
   paths:
     all:
       source: publisher
   ```

   ```powershell
   dist\FireGuard\bin\mediamtx.exe $env:TEMP\mtx-test.yaml
   # GOP=15（1 秒）：原始观看通道是 -c:v copy，HLS 只能按关键帧切分
   ffmpeg -re -stream_loop -1 -i testdata\video\video2_RGB.MP4 -an -c:v libx264 -preset ultrafast `
     -tune zerolatency -g 15 -pix_fmt yuv420p -f rtsp -rtsp_transport tcp rtsp://<内网IPv4>:8555/tc_rgb
   ffmpeg -re -stream_loop -1 -i testdata\video\video2_T.mp4 -an -c:v libx264 -preset ultrafast `
     -tune zerolatency -g 15 -pix_fmt yuv420p -f rtsp -rtsp_transport tcp rtsp://<内网IPv4>:8555/tc_ir
   ```

4. 新建流任务：输入模式 RGB+IR，两个模型都选上，RGB/IR 地址分别填 `rtsp://<内网IPv4>:8555/tc_rgb` 与 `…/tc_ir`。
5. 执行，按下表逐项检查。

---

## 检查维度（三类，缺一不可）

### 一、性能

| # | 指标 | 采集方式 | 通过阈值 | 参考基线 |
|---|------|----------|----------|----------|
| P1 | 首次出画面 | `execute` → 两路 m3u8 都出现分片 | ≤ 40 秒 | 8–12 秒（含模型加载） |
| P2 | 推理耗时 | 日志 `[Infer] 平均单帧耗时 Xms` | ≤ 400 ms/帧 | GPU(DirectML) 82–86 ms；CPU 190–235 ms |
| P3 | 采集帧率 | 日志 `[Stream] 采集通道 0/1 已处理 N 帧` | 10 秒内两路各 ≥ 100 帧 | 30fps 源，实际按 `CAPTURE_FPS` 降频 |
| P4 | 分片增长率 | 间隔 5 秒两次统计 `.ts` 数量差 | ≥ 0.5 片/秒 | 约 1 片/秒（`hls_time=1`） |
| P5 | 前端流畅度 | 人工看播放 30 秒 | 无周期性卡顿/追帧 | 偶发 1–2 秒缓冲可接受 |
| P6 | 长时间稳定性 | 连续跑 ≥ 30 分钟 | 无任务自停、无内存持续上涨、磁盘不失控 | 每小时录像按码率估算 |

> P2 的阈值是按"最慢的日用例机"定的：超过 400ms/帧说明模型或预处理退化，
> 不是单纯机器慢。

### 二、检测情况

| # | 指标 | 采集方式 | 通过条件 | 判定 |
|---|------|----------|----------|------|
| D1 | 任务状态 | `GET /api/tasks/{id}` | `running` 且 `error_msg` 空 | 自动 |
| D2 | RGB 标注流 | 文件系统 | `stream_annotated.m3u8` 分片 > 0 | 自动 |
| D3 | IR 标注流 | 文件系统 | `stream_ir_annotated.m3u8` 分片 > 0 | 自动 |
| D4 | 类别名合法 | 事件接口 | 只出现 `smoke/fire/person`，**不得出现 `Class N`** | 自动 |
| D5 | 有目标 | 事件接口 | 事件总数 ≥ 3，活跃 ≥ 1 | 自动 |
| D6 | 检出完整性 | 抽帧目视 | 画面里明显的火焰/烟雾都有框，不整片漏检 | 人工 |
| D7 | 误检水平 | 抽帧目视 | 无大面积误检（栅栏/树枝被判成 fire 属模型精度问题，需记录） | 人工 |
| D8 | 框与标签 | 抽帧目视 | 标签完整可读（`#ID CLASS conf`），不被画面边缘裁切 | 人工 |

### 三、融合情况

| # | 指标 | 采集方式 | 通过条件 | 判定 |
|---|------|----------|----------|------|
| F1 | 类别对齐 | 事件接口 | 两个模型的输出类别同名（无 `Class N`，否则聚类不合并） | 自动 |
| F2 | 同类框已合并 | 检测记录按时间分组算 IoU | 同一时刻同类框 IoU>0.55 的对数 = 0（MCCF 每模型每簇至多 1 框，单模型孤框可保留） | 自动 |
| F3 | 双模型都加载 | 日志 `[Infer] 使用 … 推理:` 出现两条不同模型路径 | 计 2 个不同路径 | 半自动 |
| F4 | 跨模型互补 | 抽帧对比 RGB / IR | IR 能检到 RGB 看不清的目标（暗光、烟后），融合框数量 ≥ 单模型 | 人工 |
| F5 | 权重生效 | 改权重后对比 | 调高某模型权重，该模型独有目标的置信度应上升 | 人工（可选） |
| F6 | 双光同轴 | 抽帧对比 | IR 上的框与热源位置基本吻合（未配准素材允许偏移） | 人工 |

> F2 是"融合有没有真的合并"的硬指标：MCCF 按类别分组、IoU>0.55 聚类（每模型每簇至多 1 框），
> 若同帧同类出现大量重叠框，说明融合被绕过或类别名不一致。
> 2026-12-19 起多模型任务 Fire/Smoke 走 MCCF（见 `CLAUDE.md` / `CHANGELOG.md`），
> `test_modalities.ps1` 的 M1 已改为 `rgbir_model + lhrf + vlfire` 三模型用例，本文件保留旧双模型回归口径。

---

## 实测基线（2026-11-18，GTX 1060 Max-Q + DirectML，1080p/720p 双路）

| 指标 | 实测值 |
|------|--------|
| 首次出画面 | 3–12 秒（推流已就绪且模型已缓存时 3 秒；冷启动含模型加载 8–12 秒） |
| 推理耗时 | 82–110 ms/帧（双模型合计，DirectML） |
| 采集 | 任务开始 20 秒内两路各 200 帧 |
| 分片 | 约 1 片/秒 |
| 事件（约 30 秒） | 8–15 行，活跃 4–7（fire / smoke / person） |
| 同类重叠框 | 同帧同类 IoU>0.55 的对数 = 0（融合正常合并） |
| 跟踪丢弃率 | 约 15%（`[Track]` 的"未确认丢弃 / 累计新建"） |
| 抽帧 | `#24 FIRE 0.73`、`#30 SMOKE 0.85`，IR 通道同样有框 |

> 数值随机器浮动，判定看"是否越界/是否合理"，不是精确比对。

### 脚本自检记录

`scripts\test_rgbir_case.ps1` 已在 2026-11-18 连续跑通（末次结果）：

```
P1 首次出画面 ≤ 40s      PASS 3.2s
P2 推理耗时 ≤ 400ms      PASS 100.4 ms/帧
P3 采集帧数 ≥ 100/路     PASS 通道0=200 通道1=200
P4 分片持续增长 ≥ 0.5/s  PASS 1.0 片/秒（1→6）
D1 任务运行中            PASS running
D2/D3 双路标注流         PASS 分片=1/1
D4 类别名合法            PASS 类别=[fire,smoke]
D5 事件/活跃             PASS total=8 active=7
F1 类别名对齐            PASS
F2 同类框已融合          PASS IoU>0.55 对数=0
F3 双模型已加载          PASS 2 个
```

脚本本身踩过的坑（改脚本时注意）：

- **`curl -F` 把 `;` 当属性分隔符**：`source_url=rtsp://a;rtsp://b` 只剩第一段，
  必须写成文件用 `-F "source_url=<file"`。
- **PS 5.1 传内联 JSON 给原生 curl 会剥双引号**：注册/登录/`input_types` 一律写文件传。
- **`-f rtsp` 必须放在 `-i` 之后**，否则 ffmpeg 把它当输入格式，读不了 MP4。
- **`Start-Process -RedirectStandardError` 在 `HTTPS_PROXY`/`https_proxy` 并存时抛异常**，
  不要用它重定向日志。
- **`Get-Content` 默认按 ANSI 读 UTF-8 日志**，中文变乱码导致正则失效，必须 `-Encoding UTF8`。
- **`Select-String -SimpleMatch` 会让 `\.ts$` 变成字面量匹配**，统计分片数不能用它。

## 失败排查

| 现象 | 先看什么 | 常见原因 |
|------|----------|----------|
| 40 秒仍"正在准备监控画面" | `[HLS] 使用硬件编码器`、`video_storage` 下有无 `.m3u8` | 视频源没帧 / 编码器启动失败 / 端口被占 |
| 推理耗时明显超标 | `[Infer]` 日志、`[Infer] 使用 DirectML` 是否存在 | 回退到 CPU；模型被换成更大的；预处理退化 |
| IR 通道全黑无框 | `stream_ir_annotated.m3u8` 分片是否增长 | IR 源没填或推流失败；双光素材未配准 |
| 事件里出现 `Class 0` | 上传时 `class_names` 是否解析成功 | ONNX 缺 `names` 元数据，需手工配类别映射 |
| 同帧同类两个重叠框 | F2 统计、两个模型的类别名 | 融合未按类别合并（类别名不一致） |
| 画面框多、右侧少 | `[Track] 活跃/已确认/未确认`、`未确认丢弃` | 目标只出现一帧（噪声）或匹配失败 |
| 画面花屏/解码报错 | 日志 `decode_slice_header error` | 推流侧码流损坏，先查模拟器/ffmpeg 参数 |
| 播放 30 分钟后卡顿 | `[Stream]` 帧数是否停滞、`.ts` 是否堆积 | 磁盘满/保洁失效/编码器卡死 |

## 已知噪音（不算失败）

- 用 ffmpeg `-re -stream_loop` 推 1080p 时，日志会周期性出现
  `decode_slice_header error` / `concealing ... MV errors`，来自推流侧时序，画面仍可用。
- 事件表"活跃"包含 2.5 秒容忍窗口内的目标，可能出现"活跃 2、画面 1 个框"。
- IR 通道与 RGB 共用同一份融合框（双光按同轴已配准假设）。
