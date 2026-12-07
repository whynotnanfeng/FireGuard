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
