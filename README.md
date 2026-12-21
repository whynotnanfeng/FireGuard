# FireGuard — Intelligent Fire Monitoring System

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.92%2B-orange.svg)](rust/Cargo.toml)
[![Vue](https://img.shields.io/badge/Vue-3.3-42b883.svg)](frontend/package.json)
[![ONNX Runtime](https://img.shields.io/badge/ONNX%20Runtime-DirectML%20%7C%20CUDA-005CED.svg)](https://onnxruntime.ai/)

**FireGuard** is an AI-based, multi-model multimodal fire and smoke detection platform.
It runs deep-learning detectors over images, video files and live video streams, and serves
the results through a web console for task management, model management, live monitoring
and detection-event forensics.

## Two editions, one core

| Edition | Purpose | Docs |
|---|---|---|
| **Portable / Edge** | Single node, offline-capable, zero external dependencies. Also acts as an edge node of the platform edition. | [docs/portable/](docs/portable/) |
| **Platform / Center** | Multi-site monitoring, 7×24, horizontally scalable, compliance-ready. | [docs/platform/](docs/platform/) |

Both editions share one kernel — the same contracts, data model and API. They differ only in
assembly and scale.

> **Current status:** the repository ships the **Portable edition** runtime (v3.0.0, Rust
> single process). The Platform edition is planned.

## Why FireGuard

Industrial production, warehousing and logistics, commercial buildings, forests and
grasslands all face fire as one of the most destructive safety hazards. Conventional fire
monitoring relies on hardware sensors such as smoke and temperature detectors, which have
limited coverage, a high false-alarm rate, and offer no way to visually confirm an alarm.

Computer-vision-based detection changes this: it identifies flames and smoke directly in
camera footage, giving earlier warning and evidence a human can actually review.

| # | Requirement | How FireGuard meets it |
|---|-------------|------------------------|
| 1 | **Multi-model fusion detection** | Load several ONNX detectors per task and fuse their output to reduce misses and false positives |
| 2 | **Multimodal input** | RGB and IR (thermal) channels fused by MCDF (modality gating, confidence calibration, evidence weighting and per-class clustering) |
| 3 | **Live video monitoring** | Low-latency HLS/WebRTC delivery with server-rendered bounding boxes overlaid on the picture |
| 4 | **Playback and resume** | Review past detections and query the event timeline; stream tasks resume from their last checkpoint |
| 5 | **Bounded concurrency** | Configurable limits on concurrent stream tasks, file tasks and per-model inference sessions |

## Core capabilities

### Detection engine

- **Three task types** — `image`, `video`, and `stream`, each configurable with multiple models.
- **MCDF multi-model fusion** (`fg-infer/src/mcdf.rs`) — threshold pre-filter → confidence
  temperature calibration → per-frame evidence weights → per-class chained WBF clustering
  (IoU 0.55, one box per model per cluster) → cluster confidence scaled by max member weight
  and multi-model consensus gain. Modality gating drops RGB-IR models when no fresh IR frame
  is available. Each model keeps its own per-class thresholds.
- **Model roles inferred from structure** — dual-input RGB+IR → `rgbt`, single-input query
  head (boxes + scores) → `vlfire`, single-input YOLO head → `lhrf`, other → `generic`
  (uncalibrated). Fire/Smoke go through MCDF; other classes fall back to WBF; single-model
  tasks pass through uncalibrated.
- **In-process inference pool** — each model keeps a small ONNX Runtime session pool
  (GPU default 2, CPU 1) and Rayon workers; no cross-process frame shipping.
- **Runtime selection** — DirectML first (any DX12 GPU), CUDA when the optional runtime
  pack is installed, automatic CPU fallback when GPU initialisation fails.

### Event and recording pipeline

- **Event-driven detection records** — Enter/Leave lifecycle events replace per-frame
  database writes, cutting database I/O by ~99.8%.
- **Server-side annotation rendering** — boxes are drawn in Rust and encoded straight into
  the HLS stream, guaranteeing frame-exact sync and removing frontend canvas complexity.
- **Single annotated HLS channel** — `stream_annotated.m3u8` by default; optional raw feed
  behind `RECORD_RAW_HLS`. Segment windows follow the task's retention hours and are
  rotated by FFmpeg, with orphan cleanup and a disk quota janitor.
- **Media time base** — FFmpeg `showinfo` PTS is normalised by `MediaClock`; records store
  `abs_ms` and `media_pts_ms`, so playback seeks and boxes share one timeline (no NTP/EWMA).
- **Cross-modal alignment** — an RGB/IR freshness window (500 ms) keeps stale IR frames
  out of fusion.
- **Resumable execution** — stopping a stream task keeps segments, playlists and records;
  the next run appends and continues track IDs from the previous maximum.
- **Batch persistence** — detection records are committed by a single writer thread
  (up to 512 rows / 30 ms per transaction); storage and record janitors enforce retention.

### Media gateway

- RTSP / RTMP / HLS ingestion over TCP through an FFmpeg subprocess, with a watchdog that
  restarts capture after a 6-second frame stall.
- Encoder selection: NVENC → QSV → AMF → libx264, all driven by PTS-throttled frame rates.
- A MediaMTX gateway with separated RTSP / HLS / WebRTC ports and lifecycle management.
- ONVIF device discovery for IP cameras.

### Web console

Vue 3 + TypeScript + Ant Design Vue, covering authentication, model management, task
management, multi-channel live monitoring with a dashboard grid, historical playback,
detection-event tracking, and storage/log diagnostics.

## Architecture

```
┌──────────────────────────────────────────────────────────┐
│             Frontend — Vue 3 + TypeScript                │
└───────────────────────────┬──────────────────────────────┘
                            │  REST /api · WebSocket /ws · HLS /storage
┌───────────────────────────▼──────────────────────────────┐
│        Runtime — Rust core (v3.0.0, single process)      │
│  ┌────────────┐   ┌──────────────┐   ┌────────────────┐  │
│  │ fg-app     │   │ fusion       │   │ fg-infer       │  │
│  │ task types │   │ 3-stage      │   │ ort CPU / DML  │  │
│  └────────────┘   └──────────────┘   └────────────────┘  │
│  ┌──────────────┐ ┌───────────────┐ ┌─────────────────┐  │
│  │ fg-media     │ │ session pool  │ │ tracker         │  │
│  │ RTSP/RTMP/HLS│ │ per model     │ │ Enter / Leave   │  │
│  └──────────────┘ └───────────────┘ └─────────────────┘  │
│  ┌──────────────┐ ┌───────────────┐ ┌─────────────────┐  │
│  │ HLS writer   │ │ annotated     │ │ fg-server       │  │
│  │ resumable    │ │ boxes burned  │ │ axum HTTP/WS    │  │
│  └──────────────┘ └───────────────┘ └─────────────────┘  │
└──────┬────────────────┬────────────────┬──────────┬──────┘
       │                │                │          │
┌──────▼──────┐ ┌───────▼────────┐ ┌─────▼──────┐ ┌─▼──────────┐
│ SQLite (WAL)│ │ in-process bus │ │ MediaMTX   │ │ storage    │
│ fg-store    │ │ broadcast      │ │ RTSP/HLS/  │ │ segments + │
│             │ │ (no Redis)     │ │ WebRTC     │ │ artifacts  │
└─────────────┘ └────────────────┘ └────────────┘ └────────────┘
```

Crates: `fg-domain` → `fg-contracts` → `{fg-infer, fg-media, fg-store}` → `fg-app` → `fg-server`.
Layering is enforced by `rust/check-deps.ps1`.

## Tech stack

| Layer | Technology |
|-------|------------|
| Runtime | Rust workspace: `fg-domain` / `fg-contracts` / `fg-infer` / `fg-media` / `fg-store` / `fg-app` / `fg-server` |
| Frontend | Vue 3, TypeScript, Vite, Ant Design Vue, Pinia, Vue Router, hls.js |
| Inference | ONNX Runtime via `ort` (DirectML by default, optional CUDA runtime pack) |
| Streaming | FFmpeg, MediaMTX (RTSP / HLS / WebRTC) |
| Data | SQLite (WAL) through `fg-store` repositories; in-process event bus (no Redis) |
| Auth | JWT + bcrypt, 60-second WebSocket tickets |

Supported detector families: **YOLO**, **RT-DETR**, and custom-trained ONNX models.

## Repository layout

```
.
├── rust/
│   ├── fireguardd/               # entry point: CLI, single instance, Job Object, logging
│   └── crates/
│       ├── fg-domain/            # pure domain models and time helpers
│       ├── fg-contracts/         # config, API DTOs, event payloads
│       ├── fg-infer/             # ort sessions, pre/post-processing, model pool, fusion, tracking
│       ├── fg-media/             # FFmpeg capture/encode, MediaMTX lifecycle, HLS writers
│       ├── fg-store/             # sqlx + repositories (task/model/user/record)
│       ├── fg-app/               # engine, task lifecycle, tracker, janitor
│       └── fg-server/            # axum routes, auth, static assets
├── frontend/                     # Vue 3 console
├── packaging/                    # Windows build scripts + Inno Setup
├── simulator/                    # synthetic RTSP stream generator (separate project)
├── docs/                         # public documentation (portable/, platform/, reference/)
├── bin/                          # runtime binaries (not committed; see below)
└── testdata/                     # test models, videos, golden baselines (not committed)
```

`bin/` and `testdata/` are excluded from version control. Obtain runtime binaries
(FFmpeg, MediaMTX) separately and place them in `bin/`; see `THIRD_PARTY_LICENSES.md`
for the licence obligations that apply to redistribution.

## Quick start

### Prerequisites

- Rust toolchain **1.92+** (required by `ort 2.0.0-rc.15`)
- Node.js 18+ (frontend build)
- FFmpeg and MediaMTX binaries in `bin/` (portable build)
- Python 3.10+ **only** for the optional stream simulator

### Build and run the portable edition

```powershell
powershell -ExecutionPolicy Bypass -File packaging\build_rust.ps1
# artifacts: dist\FireGuard\FireGuard.exe, dist\FireGuard-Portable.zip,
#            packaging\installer\Output\FireGuard-Setup-3.0.0.exe
```

Run `dist\FireGuard\FireGuard.exe` (double-click opens the browser). It serves the API and
the built frontend on <http://localhost:8000>, stores data in `data\` next to the exe
(portable) or `%ProgramData%\FireGuard\data` (installed), and exits about 10 seconds after
the last console page closes. Use `--keep-alive` to keep it resident.

For day-to-day delivery, produce the portable zip only:

```powershell
powershell -ExecutionPolicy Bypass -File packaging\build_rust.ps1 -SkipFrontend -SkipInstaller
```

### Quality gates

Run before submitting a change:

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
powershell -ExecutionPolicy Bypass -File rust\check-deps.ps1
```

End-to-end regression (required when touching fusion, tracking or the media pipeline):

```powershell
powershell -ExecutionPolicy Bypass -File scripts\test_rgbir_case.ps1
```

### Frontend development

```bash
cd frontend
npm install
npm run dev      # http://localhost:5173, proxies /api, /ws, /storage to :8000
npm run build    # vue-tsc type check + vite build
```

## Configuration

All settings come from environment variables. The authoritative list is
`rust/crates/fg-contracts/src/config.rs`; the most used ones:

| Variable | Default | Purpose |
|----------|---------|---------|
| `FIREGUARD_DATA_DIR` | program dir / `%ProgramData%` | Data directory |
| `FIREGUARD_RESOURCE_DIR` | program dir | Location of `bin/` and `frontend/dist` |
| `FIREGUARD_PORT` | `8000` | API port |
| `SECRET_KEY` | generated into `data/instance.json` | JWT signing secret |
| `MAX_STREAM_TASKS` | `2` | Concurrent stream tasks (clamped 1–16) |
| `MAX_TOTAL_WORKERS` | `cores/2`, max `4` | Concurrent file tasks |
| `INFERENCE_POOL_SIZE` | `2` (CPU fixed at 1) | Per-model inference sessions on GPU |
| `DETECTION_FPS_STREAM` | `15` | Detection frame rate for streams |
| `ANNOTATED_HLS_FPS` | `10` | Annotated HLS frame rate |
| `CAPTURE_FPS` | `max(detection, annotated)` | Capture frame rate |
| `DETECTION_RECORD_FPS` | `2` | Detection record persistence rate |
| `MAX_STORAGE_BYTES` | `21474836480` | Total storage quota (20 GiB) |
| `STREAM_RETENTION_HOURS` | `12` | HLS retention window |
| `RECORD_RAW_HLS` | `false` | Also record the raw feed |

### Port map

| Service | Port |
|---------|------|
| API + frontend | 8000 |
| Frontend dev server | 5173 |
| MediaMTX RTSP | 8554 |
| MediaMTX HLS | 8888 |
| MediaMTX WebRTC | 8889 |
| MediaMTX WebRTC UDP | 8189 |
| MediaMTX control API | 9997 |
| Stream simulator API | 8001 |
| Simulator MediaMTX RTSP / API | 8555 / 9996 |

## Detection models

FireGuard runs standard ONNX object detectors. Export your model to ONNX, then register it
in the console under **Model Management**. See [`docs/reference/onnx-export.md`](docs/reference/onnx-export.md).

Expected output contract:

- **Input** — one image tensor, typically `[1, 3, H, W]`, normalised to `0..1` with `RGB` channel order.
- **Output** — `[1, N, 5 + num_classes]`, laid out as `[cx, cy, w, h, objectness, class scores...]`
  in **input-image pixel coordinates**.

Compatible architectures include YOLO (v5/v8-style exports) and RT-DETR. Label names are
mapped to display names through the label-mapping editor in the console.

GPU execution requires an NVIDIA driver (>= 525.60) and CUDA Toolkit 12.1. FFmpeg hardware
decoding is tried in the order CUDA (NVDEC) → Intel QSV → AMD AMF → CPU.

Detector weights are **not** included — supply your own trained or appropriately licensed
ONNX models.

## API overview

| Method | Path | Description |
|--------|------|-------------|
| `POST` | `/api/auth/login` | Authenticate and obtain a JWT |
| `GET` | `/api/models` | List registered detection models |
| `POST` | `/api/models` | Register a model |
| `GET` | `/api/tasks` | List detection tasks |
| `POST` | `/api/tasks` | Create an `image` / `video` / `stream` task |
| `POST` | `/api/tasks/{id}/execute` | Start a task |
| `POST` | `/api/tasks/{id}/stop` | Stop a task |
| `GET` | `/api/tasks/{id}/detection-events` | Detection events for a task |
| `WS` | `/ws/notifications?ticket=` | Real-time notification channel |
| `WS` | `/ws/stream/{task_id}?ticket=` | Live annotated stream session |

WebSocket connections need a short-lived ticket from `POST /api/auth/ws-ticket`.
The detailed endpoint reference lives in [`docs/reference/api.md`](docs/reference/api.md).

## Streaming setup

Place the `mediamtx` binary where the service can find it, then adjust the gateway settings
(API port `9997`, RTSP `8554`, HLS `8888` are the defaults).

| Source | Type | Notes |
|--------|------|-------|
| RTSP camera | `rtsp` | Standard IP cameras (Hikvision, Dahua, Uniview…), TCP transport |
| ONVIF device | — | Built-in WS-Discovery in the Rust core returns the RTSP URL |
| Drone downlink | `rtsp` / `url` | UAVs such as DJI Matrice or Autel EVO pushing RTSP/RTMP |
| Video file upload | `upload` | Local file, transcoded into an RTSP stream |
| HTTP / RTMP stream | `url` | Any HTTP or RTMP source |

For RGB + IR fusion, register both stream URLs; the core keeps a 500 ms freshness window so
stale IR frames are excluded from fusion.

## Stream simulator

`simulator/` contains a lightweight synthetic stream generator, useful for development when
no physical camera is available. It publishes uploaded video files over RTSP and exposes a
small dashboard for monitoring stream health.

```bash
cd simulator
python -m venv .venv
# Windows:   .venv\Scripts\activate
# Linux/macOS: source .venv/bin/activate
pip install -r requirements.txt
python -m uvicorn main:app --host 0.0.0.0 --port 8001
```

The dashboard is available at <http://localhost:8001>. The simulator starts its own media
gateway on RTSP `8555` / API `9996` (deliberately offset from the service gateway on `8554` /
`9997`, so both can run side by side).

## Documentation

| Where | What |
|---|---|
| [`docs/README.md`](docs/README.md) | Documentation index |
| [`docs/portable/`](docs/portable/) | Portable / edge edition |
| [`docs/platform/`](docs/platform/) | Platform / center edition |
| [`docs/reference/`](docs/reference/) | Cross-edition reference (API, database, frontend, models, test cases) |
| [`CONTRIBUTING.md`](CONTRIBUTING.md) | Development setup, conventions, PR checklist |
| [`SECURITY.md`](SECURITY.md) | Vulnerability reporting and hardening guidance |
| [`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md) | Third-party components and licence obligations |

## License

Released under the [MIT License](LICENSE).

## Acknowledgements

Built on the shoulders of excellent open-source projects, including Rust (axum, sqlx, ort),
Vue 3, ONNX Runtime, FFmpeg, MediaMTX and SQLite.
