# Contributing to FireGuard

Thanks for taking the time to contribute.

## Repository layout

FireGuard ships two editions from **one shared core**:

| Edition | Purpose |
|---|---|
| Portable / Edge | Single node, offline-capable, zero external dependencies; also acts as an edge node of the platform edition |
| Platform / Center | Multi-site monitoring, 7×24, horizontally scalable, compliance-ready |

Differences between editions are expressed through **port implementations and profiles**, never through forked business logic.

```
rust/        Rust core (axum + sqlx + ort) — production runtime
frontend/    Vue 3 + TypeScript + Vite + Ant Design Vue
simulator/   Standalone RTSP stream simulator (separate project)
packaging/   Windows assembly + Inno Setup
docs/        public documentation (portable/, platform/, reference/)
```

Planned directories, created by tasks in the internal development plan:

```
sdk/python-model-adapter/          model adapter SDK
deploy/{compose,helm,systemd}/     deployment descriptors
tools/{bench,migrate,license-scan}/
```

## Development setup

### Rust core

```powershell
# Quality gates — run before every commit
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
powershell -ExecutionPolicy Bypass -File rust\check-deps.ps1   # layering gate

# Build / run
powershell -ExecutionPolicy Bypass -File rust\build.ps1 -Action build
powershell -ExecutionPolicy Bypass -File rust\build.ps1 -Action run
```

Minimum supported Rust version is **1.92** (required by `ort 2.0.0-rc.15`).

### Frontend

```bash
cd frontend
npm ci
npm run dev      # dev server on 5173
npm run build    # vue-tsc type check + vite build
```

### End-to-end regression

Run this whenever you touch fusion, tracking or the media pipeline:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\test_rgbir_case.ps1 [-KeepData]
```

### Integration tests (real PostgreSQL / Redis / S3 / FFmpeg)

Tests marked `#[ignore]` need real services; CI runs them, locally they are skipped by default.
Start the services (or point the variables at your own), then run:

```bash
docker run -d --name fg-pg -e POSTGRES_DB=fireguard -e POSTGRES_USER=fireguard \
  -e POSTGRES_PASSWORD=fireguard -p 5432:5432 postgres:16
docker run -d --name fg-redis -p 6379:6379 redis:7
docker run -d --name fg-minio -p 9000:9000 \
  -e MINIO_ROOT_USER=fireguard -e MINIO_ROOT_PASSWORD=fireguard123 \
  pgsty/minio:RELEASE.2026-08-04T00-00-00Z server /data

export FIREGUARD_TEST_PG_URL=postgresql://fireguard:fireguard@127.0.0.1:5432/fireguard
export FIREGUARD_TEST_REDIS_URL=redis://127.0.0.1:6379/0
export FIREGUARD_TEST_S3_ENDPOINT=http://127.0.0.1:9000
export FIREGUARD_TEST_S3_ACCESS_KEY=fireguard
export FIREGUARD_TEST_S3_SECRET_KEY=fireguard123
export FIREGUARD_TEST_S3_BUCKET=fireguard

cd rust
cargo test -p fg-store --features postgres --test postgres -- --ignored
cargo test -p fg-store --features postgres --test cross_form -- --ignored
cargo test -p fg-app --features postgres --test database_target -- --ignored
cargo test -p fg-infra --features postgres,redis-streams,object-store -- --ignored

# FFmpeg capture tests need a short source clip
ffmpeg -f lavfi -i testsrc=size=320x240:rate=10 -t 2 -c:v libx264 -pix_fmt yuv420p /tmp/fireguard-fire1.avi
FIREGUARD_TEST_VIDEO=/tmp/fireguard-fire1.avi cargo test -p fg-media --test ffmpeg_capture -- --ignored
```

On Windows use `$env:NAME="..."` instead of `export`, and `%TEMP%` instead of `/tmp`.

## Coding conventions

- **Comments are written in English** and explain *why* (concurrency and timing, protocol quirks, hardware limits, magic-number rationale, state-machine synchronisation). Do not restate what the code does.
- No version tags or decorative separators in comments.
- **Never swallow errors** with `let _ =` on fallible operations. Errors must propagate or be counted and surfaced.
  Exception: best-effort cleanup and process teardown (removing temp files, `kill()`/`wait()` on child processes)
  may discard the result; data writes must never be silently ignored.
- No new `unwrap()` / `expect()` outside tests.
- All SQL lives in `fg-store` (SQLite/generic repositories) and `fg-infra/src/postgres.rs`
  (PostgreSQL adapter). Other crates must go through repositories; `rust/check-deps.ps1`
  (and `check-deps.sh`) fail the build when `sqlx::` or SQL literals appear elsewhere.
- Frontend: no new `any`. Types are generated from the backend schema.

## API contract

`docs/api/openapi.json` is **generated**, never hand-edited:

```bash
cargo run -p fg-server --example gen_openapi
```

The `openapi_schema` test fails when the committed document drifts from the routes, so
regenerate and commit it together with any API change.

## Branch model

- `main` is the single source of truth and must always be green.
- Release preparation happens on `release/<version>` branches; hotfixes are cherry-picked back to `main`.
- No long-lived feature branches forked from archived copies — `fireguard-github` / `gitlab` / `ruanzhu` are archives only.

## Commit messages — Conventional Commits

Use [Conventional Commits](https://www.conventionalcommits.org/). **Empty commit messages are forbidden.**

```
<type>(<scope>): <subject>
```

- `type` — one of `feat`, `fix`, `refactor`, `docs`, `test`, `chore`.
- `scope` — the affected area: `portable`, `platform`, or `core`. Use `docs` / `ci` only for documentation-only or tooling-only changes.
- `subject` — imperative, concise, in Chinese (project convention).

Examples:

```
feat(portable): 关闭匿名注册并改为首启管理员初始化
fix(core): 续存时 track_id 从历史最大值继续
docs(core): 补充契约版本兼容说明
chore(ci): 固定 Rust 工具链到 1.92.0
```

A breaking change must be called out in the commit footer (`BREAKING CHANGE: ...`) and in the PR.

## Pull requests

- Target `main`; use `release/*` branches for release preparation.
- **State the affected scope** in the PR description using the checkboxes: `core` / `portable` / `platform` (plus `docs` / `ci` when relevant).
- CI must be green on both Linux and Windows.
- If you change a contract (result envelope, model contract, pipeline/recipe, fusion policy, port interfaces, event schema, configuration), say so explicitly — contract changes require review.

## Adding models or modalities

Do **not** modify the core to special-case a model. Instead:

1. Register the model with its `output_kind`, input/output schema and license metadata.
2. If a new output type is needed, add a fusion policy for that `output_kind`.
3. Optionally contribute a **Recipe** (pipeline + fusion strategy + thresholds + rules) for a monitoring goal.

The Python model adapter SDK (`sdk/python-model-adapter/`) is the supported way to bring your own model or connect a remote model service.

## Reporting security issues

Do not open public issues for security vulnerabilities. See [SECURITY.md](SECURITY.md).
