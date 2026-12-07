---
name: Model adapter
about: Bring a new model, output type, modality or remote model service
title: "[adapter] "
labels: model-adapter
---

## What you want to integrate

- Model family / architecture:
- Output type (`output_kind`): bbox / classification / segmentation / keypoints / embedding / regression / anomaly_score / audio_event / text_structured
- Input modality: RGB / IR / audio / text / sensor time series / other
- Deployment form: in-process ONNX / sidecar gRPC / remote HTTP-gRPC / container job / edge

## Contract you can provide

- Input schema (resolution, normalisation, sample rate, channels):
- Output schema:
- Class list:
- Model licence (SPDX) and weight provenance:
- Resource profile (VRAM, latency, recommended batch size):

## Fusion

How should results from this model combine with others?

- Same output type as existing models (homogeneous fusion)
- New output type (needs a new fusion policy)
- Cross-modal / decision-level fusion (needs event-level normalisation and rules)

## Remote service (if applicable)

- Authentication method:
- Egress requirements and whether video/audio leaves the network:
- Timeout / retry / degradation expectations:

## Additional context
