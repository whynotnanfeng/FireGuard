# FireGuard 部署启动指南 (v3.0.0)

> 生产运行只需要发布包；Python/Node 仅用于参考实现与前端源码构建。

## 一、系统要求

| 组件 | 最低 | 推荐 |
|------|------|------|
| CPU | 4 核 | 8 核+ |
| 内存 | 8 GB | 16 GB+ |
| 磁盘 | 10 GB 可用 | SSD 50 GB+ |
| GPU（可选） | 无 | 支持 DX12 或 NVIDIA（CUDA 包） |

发布包自带 FFmpeg、MediaMTX 与 ONNX Runtime（DirectML），无需额外安装。

## 二、生产运行（Rust 核心）

| 形态 | 启动方式 | 数据目录 |
|------|---------|---------|
| 便携包 | 解压 `FireGuard-Portable.zip`，双击 `FireGuard\FireGuard.exe` | 程序目录 `data\` |
| 安装版 | 运行 `FireGuard-Setup-3.0.0.exe`，开始菜单启动 | `%ProgramData%\FireGuard\data` |

- 双击自动打开默认浏览器；重复双击复用已运行实例。
- 关闭最后一个页面约 10 秒后退出；有任务运行时等待任务结束。常驻加 `--keep-alive`。
- 实时日志：`FireGuard.exe --console`；常规日志 `data\logs\fireguardd.log.*`。
- 停止后台：`FireGuard.exe stop`，或双击 `StopFireGuard.bat`。
- 首次启动自动创建内置超级管理员 `fireadmin`（初始密码 `fireadmin`）；其他账号可在登录页注册（默认操作员）。

## 三、从源码构建与开发

```powershell
# Rust 开发构建 / 运行
powershell -ExecutionPolicy Bypass -File rust\build.ps1 -Action build
powershell -ExecutionPolicy Bypass -File rust\build.ps1 -Action run

# 完整发布（前端 + Rust + 便携 zip + 安装包 + GPU 包）
powershell -ExecutionPolicy Bypass -File packaging\build_rust.ps1
```

本地开发常用环境变量：

```powershell
$env:FIREGUARD_RESOURCE_DIR="<仓库根>"          # bin/ 与 frontend/dist
$env:FIREGUARD_DATA_DIR="<数据目录>"            # 可选，覆盖默认 data\
$env:ONNXRUNTIME_DLL="<venv>\Lib\site-packages\onnxruntime\capi\onnxruntime.dll"
$env:FIREGUARD_PORT="8000"
```

质量门禁：

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
powershell -ExecutionPolicy Bypass -File rust\check-deps.ps1
```

## 四、前端开发

```bash
cd frontend
npm install
npm run dev      # http://localhost:5173，代理 /api /ws /storage
npm run build    # 输出 frontend/dist，由 Rust 服务同端口托管
```

生产不需要单独起 Node：`dist\FireGuard\frontend\dist` 已包含构建产物。

## 五、参考实现（Python/FastAPI，不打包）

```bash
cd backend
pip install -r requirements.txt
uvicorn app.main:app --host 0.0.0.0 --port 8000 --reload
pytest
```

用于算法实验与对照，接口与 Rust 核心保持一致。

## 六、模拟器（独立项目，可选）

```bash
cd simulator
pip install -r requirements.txt
uvicorn main:app --host 0.0.0.0 --port 8001
```

发布形态：`dist\FireGuardSimulator\FireGuardSimulator.exe` 或
`FireGuard-Simulator-Setup-*.exe`；控制台 `http://localhost:8001`。
模拟器自带 MediaMTX（RTSP 8555 / API 9996），与检测端互不冲突。

## 七、端口

| 服务 | 端口 |
|------|------|
| API + 前端 | 8000 |
| 前端开发服务器 | 5173 |
| MediaMTX RTSP | 8554 |
| MediaMTX HLS | 8888 |
| MediaMTX WebRTC / UDP | 8889 / 8189 |
| MediaMTX API | 9997 |
| 模拟器 | 8001 |
| 模拟器 MediaMTX | 8555 / 9996 |
| Redis（仅 Python 参考实现，可选） | 6379 |

## 八、GPU

- 基础包内置 DirectML：DX12 显卡开箱即用，失败自动回退 CPU。
- 需要 CUDA 时安装 `FireGuard-GPU-Setup-3.0.0.exe`，覆盖到基础安装目录后重启程序。
- `USE_GPU=false` 可强制 CPU；日志会打印实际使用的 provider。
- 同机多实例需用 `MEDIAMTX_*_PORT` 与 `FIREGUARD_PORT` 错开端口。

## 九、常见问题

| 现象 | 排查 |
|------|------|
| 双击无反应 | 用 `--console` 看日志；检查 8000 端口是否被占用 |
| 页面一直“正在连接” | 检查 MediaMTX 是否就绪（`/api/startup/status`）与源流是否可拉取 |
| HLS 黑屏/花屏 | 确认强制 TCP、编码器参数未被改动；看 `[HLS:*]` 日志 |
| 检测框不跟手 | 检查记录是否带 `media_pts_ms`，前端是否 seek 到直播边缘 |
| GPU 未启用 | 看 `[Infer]` 日志；确认 DirectML.dll 或 CUDA 运行时存在 |
| 服务提前退出 | 默认关闭浏览器即退出；需要常驻加 `--keep-alive` |
| 安装/卸载 | 安装包需要管理员权限；数据目录默认保留 |
