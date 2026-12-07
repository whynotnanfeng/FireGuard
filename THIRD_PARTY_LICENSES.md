# Third-Party Licences

This file lists the third-party components FireGuard depends on or bundles.

> **Status: incomplete — automation pending (task `M0-05`).**
> A complete, machine-generated inventory (SBOM) must be produced with
> `cargo deny` / `cargo license` for Rust crates and `license-checker` for the
> frontend. Items marked **TO VERIFY** below must be confirmed before any
> binary redistribution.

## Runtime binaries (not distributed in this repository)

| Component | Version | Licence | Notes |
|---|---|---|---|
| MediaMTX | v1.18.1 | MIT (Copyright 2019 aler9) | `bin/LICENSE` covers this component only |
| FFmpeg / ffprobe | — | LGPL-2.1+ or GPL-2.0+ **depending on build configuration** | **TO VERIFY**: the exact build options of the shipped `ffmpeg.exe` determine whether LGPL or GPL applies, and whether redistribution is permitted |
| ONNX Runtime | 1.24.x (via `ort 2.0.0-rc.15`, `api-24`) | MIT | — |
| DirectML | — | Microsoft licence **TO VERIFY** | redistribution terms must be confirmed |
| CUDA / cuDNN / cuBLAS | 12.x | NVIDIA EULA | **not redistributable** in most cases; shipped as an optional separate package — **TO VERIFY** |
| Redis | — | version-dependent (BSD / RSALv2 / SSPLv1) **TO VERIFY** | only used by the Python service shell, which is being archived |

## Rust crates (direct, production)

| Crate | Licence |
|---|---|
| axum, tokio, tower, tower-http, hyper | MIT |
| sqlx | MIT OR Apache-2.0 |
| ort | MIT OR Apache-2.0 |
| rayon | MIT OR Apache-2.0 |
| serde, serde_json | MIT OR Apache-2.0 |
| ndarray | MIT OR Apache-2.0 |
| parking_lot | MIT OR Apache-2.0 |
| bcrypt | MIT |
| hmac, sha2, base64 | MIT OR Apache-2.0 |
| reqwest | MIT OR Apache-2.0 |
| tracing, tracing-subscriber, tracing-appender | MIT |
| zip | MIT |
| anyhow, thiserror | MIT OR Apache-2.0 |

The authoritative list is `rust/Cargo.lock`; run `cargo deny check licenses` to generate it.

## Frontend

| Package | Licence |
|---|---|
| Vue 3, Vue Router, Pinia | MIT |
| Ant Design Vue | MIT |
| Vite | MIT |
| TypeScript | Apache-2.0 |
| hls.js | BSD-3-Clause |
| axios | MIT |

## Python (adapter SDK only)

The Python model adapter SDK depends on packages chosen by the adapter author.
The Python service shell that previously lived in `backend/` is being archived
and is not part of the production runtime.

## Models

Detector weights are **not** included. Users must supply their own trained or
appropriately licensed ONNX models. Each registered model records its licence
(SPDX identifier) and weight provenance as required metadata.

Note that some popular detector families are distributed under copyleft terms
(for example AGPL-3.0). FireGuard does not distribute weights; check the licence
of any model you register before using it in a commercial or government
deployment.

## Obligations summary

- MIT-licensed components: retain copyright notice and licence text.
- LGPL/GPL components (FFmpeg): comply with the applicable terms, including
  source availability or relinking obligations where relevant — **verify the
  build configuration first**.
- NVIDIA CUDA components: check the EULA before redistributing.
- Copyleft model weights: do not redistribute without complying with their terms.
