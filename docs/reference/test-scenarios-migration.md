# Python 测试场景清单（迁移依据）

> 从 `algo-reference/tests/`（原 `backend/tests/`）提取，作为迁移到 Rust 测试的场景依据。
> Python 代码已清理，本清单保留场景语义；Rust 侧应据此建立等价用例。
共 **110** 个用例，来自 15 个测试文件。

## test_auth.py（11 个用例）

- `test_register_success`
- `test_register_duplicate_username`
- `test_register_short_username`
- `test_register_short_password`
- `test_register_long_username`
- `test_login_success`
- `test_login_wrong_password`
- `test_login_nonexistent_user`
- `test_get_me_success`
- `test_get_me_no_token`
- `test_get_me_invalid_token`

## test_detector.py（6 个用例）

- `test_detector_singleton`
- `test_label_mapping_isolation`
- `test_mapping_with_string_keys`
- `test_rt_detr_variant_mapping`
- `test_videostream_mapping_propagation`
- `test_metadata_extraction` — Verify that detector correctly extract labels from various metadata formats.

## test_ffmpeg_capture.py（14 个用例）

- `test_init_with_defaults` — Test initialization with default parameters
- `test_init_with_custom_params` — Test initialization with custom parameters
- `test_start_success` — Test successful startup
- `test_start_failure` — Test startup failure
- `test_start_creates_log_file` — Test that startup creates a log file
- `test_read_frame_process_not_running` — Test read_frame when process is not running
- `test_read_frame_before_start` — Test reading frame before starting capture
- `test_stop_terminates_process` — Test that stop terminates the FFmpeg process
- `test_stop_without_start` — Test stopping without starting (should not raise)
- `test_restart_resets_counters` — Test that restart resets internal counters
- `test_showinfo_regex`
- `test_take_pts_is_single_use`
- `test_read_frame_pairs_decode_pts`
- `test_missing_decode_pts_extrapolates`

## test_full_system_flow.py（2 个用例）

- `test_full_incident_to_playback_pipeline` — Full-pipeline verification (new architecture):
- `test_storage_cleanup_mechanism` — Verify whether the expired cleanup logic is robust

## test_media_clock.py（8 个用例）

- `test_first_frame_starts_at_zero`
- `test_normal_progression_tracks_source_pts`
- `test_missing_timestamp_extrapolates`
- `test_loop_keeps_timeline_monotonic`
- `test_reconnect_keeps_timeline_monotonic`
- `test_small_backwards_jitter_is_clamped`
- `test_reset_starts_a_new_session`
- `test_interval_ignores_implausible_deltas`

## test_media_gateway.py（14 个用例）

- `test_init_default_service_type` — Test initialization with default service type
- `test_init_with_service_type` — Test initialization with specific service type
- `test_init_from_env` — Test initialization from environment variable
- `test_service_lazy_loading` — Test that service is loaded lazily
- `test_service_creation` — Test service creation through factory
- `test_register_non_stream_url` — Test registration with non-stream URL (should return as-is)
- `test_register_local_stream` — Test registration of local stream (should skip proxy)
- `test_register_proxy_success` — Test successful proxy registration
- `test_unregister_proxy` — Test proxy unregistration
- `test_clear_all_proxies_deprecated` — Test that clear_all_proxies shows deprecation warning
- `test_close_clears_service` — Test that close clears the service reference
- `test_is_local_127` — Test detection of 127.0.0.1 local stream
- `test_is_local_localhost` — Test detection of localhost stream
- `test_is_not_local` — Test detection of non-local stream

## test_model_upload_metadata.py（2 个用例）

- `test_model_upload_auto_populate_metadata` — Verify that uploading a model with ONNX metadata automatically 
- `test_model_upload_no_metadata` — Verify that if no metadata is detected, the user's label_config is preserved.

## test_new_architecture.py（14 个用例）

- `test_inject_empty_detections`
- `test_inject_single_detection`
- `test_inject_multiple_detections`
- `test_custom_colors`
- `test_enter_event`
- `test_update_event`
- `test_leave_event`
- `test_multiple_objects`
- `test_iou_matching`
- `test_reset`
- `test_handle_enter`
- `test_handle_update`
- `test_handle_leave`
- `test_reset`

## test_onnx_audit.py（1 个用例）

- `test_bundled_models_load_with_shapes` — Every bundled model must load on CPU and expose at least one input/output.

## test_service_boundary.py（4 个用例）

- `test_development_without_discovery_uses_own_ports`
- `test_development_with_discovery_uses_simulator_ports`
- `test_production_always_uses_own_ports`
- `test_deprecated_simulator_mode_is_standalone` — FIREGUARD_MODE=simulator must behave like a normal install.

## test_service_probe.py（5 个用例）

- `test_finds_simulator_on_second_port`
- `test_ignores_other_services`
- `test_returns_none_when_unreachable`
- `test_reachable`
- `test_unreachable`

## test_stream_service.py（13 个用例）

- `test_abstract_methods` — Test that StreamService cannot be instantiated directly
- `test_concrete_implementation_required` — Test that concrete classes must implement all methods
- `test_init` — Test initialization
- `test_init_with_custom_urls` — Test initialization with custom URLs
- `test_register_stream` — Test stream registration (MediaMTX doesn't require explicit registration)
- `test_unregister_stream` — Test stream unregistration
- `test_get_hls_url` — Test HLS URL generation
- `test_get_webrtc_url` — Test WebRTC URL generation
- `test_health_check_success` — Test successful health check
- `test_health_check_failure` — Test failed health check
- `test_create_mediamtx_service` — Test creating MediaMTX service
- `test_create_default_service` — Test creating default service (should be MediaMTX)
- `test_create_unknown_service` — Test creating unknown service type (should default to MediaMTX)

## test_tasks.py（7 个用例）

- `test_model`
- `test_list_tasks_empty`
- `test_list_tasks_with_auth`
- `test_list_tasks_no_auth`
- `test_create_task_validation_invalid_type`
- `test_create_task_validation_invalid_input_types`
- `test_create_task_model_not_found`

## test_time_base.py（5 个用例）

- `test_legacy_naive_time_is_interpreted_as_beijing` — A naive 14:23 row must map to 06:23Z regardless of host timezone.
- `test_abs_ms_wins_over_detected_at`
- `test_iso_always_carries_explicit_offset`
- `test_iso_from_abs_ms_round_trips`
- `test_media_pts_is_preserved_for_frame_alignment`

## test_video_stream.py（4 个用例）

- `test_video_stream_initial_grace_period` — Verify that the 5-3 Physical Isolation Protocol correctly suppresses
- `test_video_stream_dynamic_grace_after_success` — Verify that once a frame is received (self._ret = True), the 5s grace
- `test_video_stream_exception_bypass_grace_period` — Verify that 'exception' status correctly bypasses the initial 5s grace period.
- `test_video_stream_active_broadcast_grace` — Verify that _active_broadcast forces 'running/connecting' during the grace period.

---

## 迁移状态（2026-12-08）

状态口径：

- **已迁移**：Rust 侧存在语义等价的用例，可直接回归；
- **等价覆盖**：实现形态已变化（进程模型/服务分层不同），由覆盖同一不变量的 Rust 用例替代；
- **部分**：核心分支已有覆盖，剩余部分依赖真实素材或外部服务（单独标注）；
- **废弃**：对应能力已随 Python 服务层删除，Rust 架构不提供该入口（记录原因，避免误迁）。

| 来源文件 | 用例数 | 状态 | Rust 对应用例 / 说明 |
|---|---:|---|---|
| test_auth.py | 11 | 已迁移 | `fg-server/tests/auth_matrix.rs::auth_scenarios_match_python_suite`（注册/重复名/长度/登录/me/token 缺失与非法）+ `login_lockout_after_failures` |
| test_detector.py | 6 | 已迁移 | `fg-infer/src/detector.rs` 新增 `parse_label_metadata_sorts_numeric_object_keys`、`parse_label_metadata_accepts_array_and_rejects_scalars`、`class_name_prefers_label_mapping_over_metadata_names`、`label_mappings_are_isolated_between_calls`；单例由 `fg-infer/tests/detector_metadata.rs::model_pool_is_process_singleton` 覆盖。标签映射下发到逐模型推理由 `plans.rs` 计划携带、流/文件任务逐模型传入，无全局单例 |
| test_ffmpeg_capture.py | 14 | 等价覆盖 | `fg-media/tests/ffmpeg_capture.rs`（配置投影/分片编号/码率/真实 FFmpeg 三项）+ `media_clock.rs`（连续与断流时间轴）+ `time_base.rs`。Python 的 `showinfo` 正则与 PTS 单次消费属于旧解析实现细节，Rust 以 `CapturedFrame.pts_ms` 直接承载 |
| test_full_system_flow.py | 2 | 等价覆盖 | 端到端由 `scripts/test_rgbir_case.ps1`（双光双模型、观看/证据双通道、证据导出）承担；存储清理由 `fg-app/tests/evidence_lifecycle.rs` 与存储保洁单测覆盖。脚本执行依赖 `testdata/` 素材 |
| test_media_clock.py | 8 | 等价覆盖 | `fg-media/tests/media_clock.rs`（连续录制单调、断流新会话偏移递增）；回绕/跳变在采集 PTS 归一化中处理，并在 `capture_reads_frames_with_non_decreasing_pts`（真实 FFmpeg）验证 |
| test_media_gateway.py | 14 | 等价覆盖 | Python 网关/服务工厂已删除；Rust 由 `MediaServer` 统一生命周期。配置/鉴权/回环绑定由 `fg-media/src/mediamtx.rs` 单测覆盖；代理注册与本地流判定在 `stream.rs` 装配，属于集成路径（e2e 脚本） |
| test_model_upload_metadata.py | 2 | 部分 | 元数据解析由上述 `parse_label_value` 用例覆盖；上传路由用 `inspect_model` 自动填充，非法 ONNX 拒绝由 `fg-server/tests/model_onnx_guard.rs` 覆盖。真实 ONNX 自动填充需 `testdata/model/` 素材，CI 中未固定提供 |
| test_new_architecture.py | 14 | 已迁移 | 注入空/单/多检测与颜色由 `fg-media/src/annotate.rs` 新增 4 个用例覆盖；进入/离开/更新、IoU 匹配、多目标与类别抖动由 `fg-infer/src/tracking.rs` 用例覆盖；`reset` 在新会话创建 `Tracker` 时天然成立 |
| test_onnx_audit.py | 1 | 部分 | `fireguardd/src/golden.rs::golden_baseline_matches` 校验真实 ONNX 推理输出；缺少 `ONNXRUNTIME_DLL` 时按设计跳过。批量模型“全部可加载”依赖 `testdata/model/` 素材 |
| test_service_boundary.py | 4 | 废弃 | 模拟器发现/端口让渡逻辑已删除：后端只探测配置端口上的 MediaMTX，模拟器是独立项目，不再影响检测端端口选择 |
| test_service_probe.py | 5 | 废弃 | 同上，探测外部服务并“借用端口”的行为不再存在 |
| test_stream_service.py | 13 | 废弃 | Python 抽象 `StreamService` 与工厂已删除；Rust 仅保留 `MediaServer`（MediaMTX 编排），生命周期与配置由 `mediamtx.rs` 用例覆盖 |
| test_tasks.py | 7 | 已迁移 | `fg-server/tests/auth_matrix.rs` 覆盖任务/模型路由鉴权与列表；`fg-server/src/routes/tasks/create.rs` 单测覆盖输入类型、双光约束、文件任务拒绝 RGBIR；未绑定模型返回 400 由 `dispatch_api.rs` 覆盖 |
| test_time_base.py | 5 | 已迁移 | `fg-media/tests/time_base.rs` 4 项 + `fg-domain/src/time.rs`（epoch 往返、ISO 偏移、旧格式解析）；`abs_ms` 优先于 `detected_at` 由记录序列化 `record_abs_ms` 统一实现 |
| test_video_stream.py | 4 | 废弃 | Python 的 5 秒宽限期状态机已由 Rust 引擎实时状态广播替代；前端按 `detection` 消息存活判断“检测恢复中”，不再有服务层宽限逻辑 |

> 结论：110 个场景已全部给出处置。可迁移的不变量均有 Rust 用例；4 个文件（service boundary/probe、stream service、video stream）对应能力已随 Python 服务层删除而废弃。

