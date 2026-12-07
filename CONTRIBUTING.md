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

## Coding conventions

- **Comments are written in English** and explain *why* (concurrency and timing, protocol quirks, hardware limits, magic-number rationale, state-machine synchronisation). Do not restate what the code does.
- No version tags or decorative separators in comments.
- **Never swallow errors** with `let _ =` on fallible operations. Errors must propagate or be counted and surfaced.
- No new `unwrap()` / `expect()` outside tests.
- All SQL lives in `fg-store`. Other crates must go through repositories.
- Frontend: no new `any`. Types are generated from the backend schema.

## Commit and authorship conventions

Current repository convention:

- **Commit messages are left empty.** Do not author commit messages.
- Author and committer must both be `NanFeng <swmayifan@163.com>`.
- Pushes go through the system proxy and only from the `fireguard-github` working copy.

> Migrating to Conventional Commits is under evaluation (task `M0-03`). If this changes, this section will be updated first.

## Pull requests

- Target `main`; use `release/*` branches for release preparation.
- State the affected scope in the PR description: `core` / `portable` / `platform` / `docs`.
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
