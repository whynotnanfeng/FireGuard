# Third-Party Licences

This file lists the third-party components FireGuard depends on or bundles.
It complements the machine-generated inventory:

| Artefact | Scope |
|---|---|
| `SBOM.json` (repo root) | SPDX 2.3, every Rust and npm package (name/version/licence) |
| `tools/license-scan/out/THIRD_PARTY_LICENSES.generated.md` | Human-readable inventory grouped by licence |
| `THIRD_PARTY_LICENSES.md` (this file) | Manual components + obligations summary |

Regenerate and verify with `tools/license-scan/scan.ps1` (see `tools/license-scan/README.md`).
Entries marked **TO VERIFY / 待法务核对** are not yet legally confirmed — do not
rely on them for a redistribution decision.

---

## 1. Runtime binaries (not distributed in this repository)

These live in `bin/` and are acquired separately; their licences attach when you
redistribute them.

| Component | Version | Licence | Notes |
|---|---|---|---|
| MediaMTX | v1.18.1 | MIT (Copyright 2019 aler9) | `bin/LICENSE` covers this component only |
| FFmpeg / ffprobe | — | LGPL-2.1-or-later **or** GPL-2.0-or-later, **depending on build configuration** | **TO VERIFY / 待法务核对**: the shipped `ffmpeg.exe` build flags (e.g. `--enable-gpl`, GPL-only codecs/filters) determine LGPL vs GPL and the redistribution obligations. A GPL build would make the combined distribution subject to GPL terms; prefer an LGPL-only build for redistribution |
| ONNX Runtime | 1.24.x (via `ort 2.0.0-rc.15`, `api-24`) | MIT | Runtime DLL/so loaded dynamically (`load-dynamic`) |
| onnxruntime-directml | bundled with ONNX Runtime | MIT (runtime) | The DirectML execution provider itself is the same MIT-licensed runtime |
| DirectML | — | Microsoft proprietary (redistributable under Microsoft terms) | **TO VERIFY / 待法务核对**: redistribution terms of `DirectML.dll` must be confirmed |
| CUDA / cuDNN / cuBLAS | 12.x | NVIDIA proprietary EULA | **TO VERIFY / 待法务核对**: generally **not redistributable**; shipped only as an optional separate package (`FireGuard-GPU-Setup`), installed by the user |
| MinIO (community fork `pgsty/minio`) | `RELEASE.2026-08-04T00-00-00Z` | **AGPL-3.0** (upstream MinIO licence) | S3 service image in `deploy/compose`, pulled by the deployment — **not bundled** in release artefacts. Upstream pulled the official `minio/minio` community images in 2025; this image is the community drop-in fork ([pgsty/minio](https://github.com/pgsty/minio)). **TO VERIFY / 待法务核对**: if you redistribute the image or expose it as a network service, assess AGPL-3.0 source-offer obligations |
| Redis | — | N/A | Rust core uses an in-process broadcast bus; Redis is not a production dependency |

### FFmpeg build-configuration note

FFmpeg's licence depends on how the binary was compiled:

- A build **without** `--enable-gpl` / `--enable-nonfree` and without GPL-only
  libraries is **LGPL-2.1-or-later**; redistribution requires the LGPL text and,
  for a statically linked binary, relinking capability or object files.
- Any `--enable-gpl` build (e.g. `libx264`, some filters) is **GPL-2.0-or-later**,
  which would impose GPL terms on the combined distribution.
- `--enable-nonfree` builds are **not redistributable**.

The exact configuration of the `ffmpeg.exe` we ship must be captured (run
`ffmpeg -buildconf`) and archived with the release. **待法务核对** until confirmed.

---

## 2. Rust crates

The full, authoritative list is in `SBOM.json` and the generated Markdown
inventory (about 400 packages in the current workspace lock; count direct +
transitive entries in the `packages` array, see `tools/license-scan/README.md`
for the counting convention). They are almost entirely permissive dual-licensed
crates. Observed licence groups:

| Licence expression | Approx. count | Notes |
|---|---|---|
| `MIT OR Apache-2.0` (and `Apache-2.0 OR MIT`, `MIT/Apache-2.0`) | ~193 | Take either; both permissive |
| `MIT` | ~49 | Permissive |
| `Unicode-3.0` | ~18 | Unicode data (e.g. `unicode-ident`) |
| `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` | ~5 | e.g. `wasm-bindgen`-family; permissive |
| `Unlicense OR MIT` | ~4 | Permissive |
| `ISC`, `Zlib`, `BSD-2-Clause`, `BSD-3-Clause` and combinations | ~14 | Permissive |
| `MIT OR Apache-2.0 OR LGPL-2.1-or-later` (`r-efi`) | 2 | **Triple-licensed**; FireGuard selects the MIT/Apache-2.0 option, so no LGPL obligation applies |

Key direct dependencies: `axum`, `tokio`, `tower`, `tower-http`, `hyper`
(MIT); `sqlx`, `ort`, `rayon`, `serde`, `serde_json`, `ndarray`, `parking_lot`,
`reqwest` (MIT OR Apache-2.0); `bcrypt`, `hmac`, `sha2`, `base64`, `zip`,
`tracing` (MIT / MIT OR Apache-2.0).

No GPL/AGPL/SSPL crate is pulled in by the workspace.

---

## 3. Frontend

The full list (about 153 packages) is in `SBOM.json`. Licence distribution from
`frontend/package-lock.json`:

| Licence | Count |
|---|---|
| MIT | ~146 |
| ISC | 3 |
| Apache-2.0 | 2 (e.g. `typescript`, `hls.js` see below) |
| BSD-3-Clause | 1 |
| BSD-2-Clause | 1 |

Notable packages: Vue 3 / Vue Router / Pinia (MIT), Ant Design Vue (MIT),
Vite (MIT), TypeScript (Apache-2.0), hls.js (Apache-2.0), axios (MIT).

---

## 4. Python (model adapter SDK only)

The Python service shell (`backend/`) has been removed. The only supported
Python artefact is `sdk/python-model-adapter/`, whose dependencies are chosen by
the adapter author and are not part of the production runtime.

---

## 5. Models

Detector weights are **not** included. Users must supply their own trained or
appropriately licensed ONNX models. Each registered model records its licence
(SPDX identifier) and weight provenance as required metadata.

Some popular detector families are distributed under copyleft terms (for
example AGPL-3.0). FireGuard does not distribute weights; check the licence of
any model you register before using it in a commercial or government deployment.

---

## 6. Obligations summary

- **MIT / ISC / BSD / Apache-2.0**: retain the copyright notice and licence text;
  Apache-2.0 also requires stating changes and including a NOTICE if the upstream
  provides one.
- **LGPL (FFmpeg, if LGPL build)**: include the LGPL text; for static linking,
  provide relinking capability or object files. **Confirm the build first.**
- **GPL (FFmpeg, if GPL build)**: the whole combined distribution becomes subject
  to GPL — avoid shipping a GPL build unless intended.
- **NVIDIA CUDA components**: check the EULA before redistributing; distribute
  only as a separate optional package.
- **AGPL (MinIO community fork)**: the S3 service image is pulled by the
  deployment, not bundled in release artefacts. If you redistribute the image or
  offer it as a network service, comply with AGPL-3.0 (including source offer).
- **Copyleft model weights**: do not redistribute without complying with their
  terms.
- **DirectML**: confirm Microsoft redistribution terms before bundling.
