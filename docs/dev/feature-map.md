# 功能点与测试映射

设计锚点：`tsic/agent-shell-design@ecb933aadc07dbf01d6d06e119d796516458d194` 的 `docs/design/feature-inventory.md`。本页按该清单 160 项逐项核对实现仓证据，状态沿用清单三态，不另立编号。

## 核对结果

- 160 项：已实现 141、按设计应有但缺失 1、明确不在本期 18；无「待核」态。
- 146 个唯一 C/AC 锚点，清单内无重复误计、无遗漏（锚点复用处按行为分列，不另编号）。
- 证据类型：`（单测）` 为各 crate 内联 `#[test]`/`#[tokio::test]`；`（验收/集成）` 为 `tests/acceptance` 的原生测试目标。清单状态按公开测试行为断言判读，不以目标名称或退出码代替。
- 后续冻结锚点 `tsic/agent-shell-design@20be7193a857c35d040205124ed860e2704480ad` 的 C-162（MCP 会话内并发）不在上述 160 项清单内；在 M-1 映射表补一行正向追溯，不改动上面的清单计数与编号。

## 偏差登记：C-026 未加载分支

冻结条款要求「已装且已启用、当前会话未加载」时给安装提示；实现仓公开测试 `daemon/src/dispatch.rs::enabled_but_unregistered_extension__reports_session_not_loaded` 断言的是提示重新登录且不含安装提示。该差异不影响其他行为，按 C-159（改变固定机制之外的设计变更须人工裁决）与 AC-94（缺陷报告协作流程）登记，不单方面改断言或改产品。

## 映射表


### M-1 入口与用户域服务

| 功能点 | 状态 | 旧项 | 实现仓测试 | 断言/证据 |
| --- | --- | --- | --- | --- |
| C-001 入口 | 已实现 | TC-journey-01 | `cli/src/repl.rs::command_socket_falls_back_to_the_repl_endpoint`（单测）<br>`tests/acceptance/TC-journey-01.rs::ordered_journey_records_every_step_and_gate_matches_results`（验收/集成） | 子命令走 CLI、无子命令走交互入口、MCP 调用经 RPC 投影；旅程用例从 CLI 入口串起全部命令。 |
| C-001 图形入口 | 明确不在本期 | — | —（无单测，见证据说明） | 设计明确只提供 CLI/交互/MCP 三种非图形入口，不提供图形界面；无对应测试目标。 |
| C-002 输出格式 | 已实现 | — | `cli/src/main.rs::render_info_json_is_structured_and_keeps_capabilities`（单测）<br>`cli/src/format.rs::table_has_header_and_row`（单测）<br>`cli/src/format.rs::json_includes_stacking_and_type_fields`（单测） | 信息/列表可切 JSON 或表格；表格保留完整标识，JSON 结构化字段；格式选择不改变语义。 |
| C-003 退出状态 | 已实现 | TC-windows-03 | `cli/src/main.rs::a11y_query_zero_hit_exits_zero_by_default`（单测）<br>`cli/src/main.rs::a11y_query_zero_hit_with_fail_on_empty_exits_two`（单测）<br>`tests/acceptance/TC-windows-03.rs::focus_updates_desktop_state_and_missing_target_fails_with_404`（验收/集成） | 成功 0、语义不满足 2；语义空结果在显式要求非空时退出 2。 |
| C-004 版本识别 | 已实现 | TC-doctor-07 | `tests/acceptance/TC-doctor-07.rs::version_embeds_package_version_and_build_commit`（验收/集成） | 版本行含包版本与构建提交短标识；本版构建不附加脏标记。 |
| C-011 空结果 | 已实现 | TC-events-02 | `cli/src/format.rs::empty_list_renders_header_only`（单测）<br>`tests/acceptance/TC-events-02.rs::replay_preserves_order_applies_filter_and_reports_empty_history`（验收/集成） | 空列表/无历史缺省返回空集并退出 0；表格仍渲染表头。 |
| C-012 占位回执 | 已实现 | TC-system-10 | `daemon/src/dispatch.rs::every_placeholder_method_reports_not_implemented`（单测）<br>`tests/acceptance/TC-system-10.rs::every_placeholder_method_reports_exact_receipt_without_backend_touch`（验收/集成） | 已登记未接线方法返回未实现状态、服务名为方法名、退出 0，且不触达组件。 |
| C-013 MCP 投影 | 已实现 | TC-mcp-01 | `mcp/src/server.rs::tool_registry_build_includes_every_documented_tool_name`（单测）<br>`tests/acceptance/mcp_projection.rs::mcp_projection_preserves_tools_errors_and_receipts`（验收/集成） | 单页列举、入参映射、项目错误码与占位状态保留；目标消歧不取首个。 |
| C-162 MCP 会话内并发 | 已实现 | — | `mcp/src/server.rs::tool_budgets_start_at_the_transport_receipt_through_the_real_entry`（单测）<br>`mcp/src/server.rs::receipts_stay_with_their_call_across_later_receipts`（单测）<br>`mcp/src/server.rs::late_answer_is_a_timeout_even_before_the_waiter_runs`（单测）<br>`mcp/src/server.rs::response_before_the_request_is_fully_sent_is_a_protocol_error`（单测）<br>`mcp/src/server.rs::protocol_error_fails_writing_and_queued_calls_with_backend_error`（单测）<br>`mcp/src/server.rs::replacement_accepts_once_after_both_sides_close`（单测）<br>`mcp/src/server.rs::peer_identity_binds_pid_and_start_id_to_the_connection_peer`（单测）<br>`mcp/src/server.rs::resident_attach_and_recovery_work_without_so_peerpidfd`（单测）<br>`daemon/src/serve.rs::eof_closes_both_sides_without_waiting_for_a_screenshot`（单测）<br>`daemon/src/serve.rs::event_write_failure_closes_the_connection_and_spares_other_connections`（单测）<br>`tests/acceptance/mcp_session_multiplex.rs::mcp_session_multiplexes_and_recovers_over_one_service_connection`（验收/集成）<br>`tests/acceptance/mcp_session_multiplex.rs::transient_stdio_multiplexes_status_while_a_screenshot_is_pending`（验收/集成） | 常驻/瞬态两形态下同一 MCP 会话共用一条服务连接并按连接内 id 乱序归属；状态与截图预算自 MCP 收包起算，死线不因排队/通知/调度重置；单次超时进入放弃状态并丢弃首条迟到应答；协议错/帧失步使连接退役；旧两侧真实关闭后才建替代连接（首个 id 为 1），常驻实例身份绑定对端（无 `SO_PEERPIDFD` 时回退 `pidfd_open`）；服务端连接结束即注销订阅并关闭两侧，不等待截图。 |
| C-013 MCP 推送和退订工具 | 明确不在本期 | — | —（无单测，见证据说明） | 设计明确本版不向 MCP 客户端推送事件、不列退订工具；服务协议本身的订阅不受影响。 |
| C-100 传输与端点 | 已实现 | — | `rpc/src/endpoint.rs::foreign_uid_names_both_uids_and_the_path`（单测）<br>`daemon/src/serve.rs::bind_creates_owner_only_socket`（单测）<br>`daemon/src/serve.rs::drop_spares_socket_bound_by_another_daemon`（单测） | 行分隔 JSON-RPC；端点仅属主可读写；回收时复核设备与 inode，不删除被替换端点。 |
| C-101 服务生命周期 | 已实现 | TC-tech-09 | `daemon/src/serve.rs::idle_exit_requires_no_active_connection`（单测）<br>`daemon/src/serve.rs::serve_socket_stop_request_unlinks_endpoint_immediately`（单测）<br>`daemon/src/serve.rs::stop_request_is_not_blocked_by_an_in_flight_request`（单测）<br>`daemon/src/serve.rs::assembly_stop_request_reclaims_endpoint_without_waiting_for_connect`（单测）<br>`cli/src/client.rs::connect_socket_hint_mentions_lock_override`（单测）<br>`tests/acceptance/TC-tech-09.rs::unit_exec_start_serves_runtime_endpoint_and_keeps_default_client_unblocked`（验收/集成）<br>`daemon/tests/socket_endpoint.rs::stop_signal_reclaims_endpoint_and_releases_lock`（集成）<br>`daemon/tests/socket_endpoint.rs::stop_signal_during_assembly_reclaims_endpoint_and_releases_lock`（集成）<br>`daemon/tests/socket_endpoint.rs::stop_signal_during_synchronously_blocked_assembly_reclaims_endpoint`（集成）<br>`daemon/tests/socket_endpoint.rs::stop_signal_during_synchronously_blocked_request_reclaims_endpoint`（集成） | 默认优先常驻端点、否则派生瞬态；常驻空闲 30 分钟退出；停服信号（SIGTERM/SIGINT）与空闲退出共用收尾并回收端点，装配期与在途请求都不拖延停服，执行器被同步阻塞时由独立看门狗线程按期限兜底回收端点并退出，看门狗线程起不来按启动错误退出；未被接管的致命信号与崩溃留下的端点由下次绑定的连通性探测回收；标准输入结束不停止常驻服务。 |
| C-102 单实例 | 已实现 | — | `daemon/src/single_instance.rs::lock_acquire_and_release_roundtrip`（单测）<br>`daemon/src/single_instance.rs::lock_wait_times_out_when_holder_persists`（单测）<br>`daemon/src/single_instance.rs::resolve_lock_path_falls_back_to_default_when_unset_or_blank`（单测） | 两种服务形态共用锁；每 100ms 检查，等待 30 秒仍占用则失败；空白覆盖值视为未设。 |
| C-103 方法与错误 | 已实现 | TC-mcp-01 | `daemon/src/dispatch.rs::unknown_method_returns_method_not_found`（单测）<br>`rpc/src/lib.rs::response_ok_and_err_roundtrip`（单测）<br>`tests/acceptance/mcp_projection.rs::mcp_projection_preserves_tools_errors_and_receipts`（验收/集成） | 固定方法面；JSON-RPC 错误与项目错误可区分；权限错误与后端错误分流。 |
| C-104 远程门禁 | 已实现 | — | `daemon/src/dispatch.rs::deny_short_circuits_before_handler`（单测）<br>`daemon/src/serve.rs::ping_fast_path_denies_like_dispatch_and_audits`（单测） | 组件触达前检查权限；拒绝不执行；占位方法在确认分支短路且不假称需确认。 |
| C-105 策略优先级 | 已实现 | — | `core/src/security.rs::deny_wins_over_everything`（单测）<br>`core/src/security.rs::confirm_override_precedes_whitelist`（单测）<br>`core/src/security.rs::whitelist_raises_agent_level`（单测） | 黑名单先拒绝；确认覆盖按精确优先、同级通配按字典序；再比较级别。 |
| C-106 权限级别 | 已实现 | — | `core/src/security.rs::default_config_auto_allows_below_confirm_level`（单测）<br>`daemon/src/dispatch.rs::above_level_without_whitelist_returns_confirmation_required`（单测）<br>`daemon/src/dispatch.rs::a11y_action_requires_confirmation_when_whitelist_below_l1`（单测） | 中风险自动执行并审计、高风险默认确认、系统级另需授权；应用确认不代替系统授权。 |
| C-107 审计与授权查询 | 已实现 | — | `core/src/audit.rs::query_filters_every_dimension`（单测）<br>`core/src/audit.rs::query_is_read_only_and_repeatable`（单测）<br>`core/src/security.rs::grant_rolls_back_on_save_failure`（单测）<br>`daemon/src/dispatch.rs::security_audit_filters_by_result`（单测） | 逐行 JSON；查询无副作用；授权写盘失败回滚内存态；不写凭据。 |
| C-108 用户配置 | 已实现 | — | `core/src/security.rs::default_config_auto_allows_below_confirm_level`（单测）<br>`core/src/security.rs::config_toml_roundtrip`（单测）<br>`core/src/security.rs::audit_path_uses_config_override`（单测） | 缺省启用审计、默认确认级别为高风险；解析失败明确报错，不静默回退。 |
| C-109 用户目录 | 已实现 | — | `daemon/src/single_instance.rs::state_dir_ends_with_agent_shell`（单测）<br>`core/src/security.rs::audit_default_path_ends_with_audit_jsonl`（单测）<br>`daemon/src/dispatch.rs::audit_stays_out_of_host_state_dir`（单测） | 配置、状态、审计分目录；未设置 XDG 时使用用户级默认路径，不落当前目录。 |
| C-123 随包常驻端点 | 已实现 | TC-tech-09 | `daemon/src/serve.rs::bind_creates_owner_only_socket`（单测）<br>`tests/acceptance/TC-tech-09.rs::unit_exec_start_serves_runtime_endpoint_and_keeps_default_client_unblocked`（验收/集成） | 用户运行时目录套接字可应答；默认入口复用可应答实例；标准输入结束不停止服务。 |
| C-151 失败可见 | 已实现 | TC-windows-03 | `cli/src/main.rs::process_rootd_error_maps_all_five_branches`（单测）<br>`daemon/src/dispatch.rs::missing_params_is_invalid_params_not_panic`（单测）<br>`tests/acceptance/TC-windows-03.rs::focus_updates_desktop_state_and_missing_target_fails_with_404`（验收/集成） | 无后端/无授权/目标缺失/参数非法均非零退出并给出可理解信息。 |

### M-2 会话装配与健康诊断

| 功能点 | 状态 | 旧项 | 实现仓测试 | 断言/证据 |
| --- | --- | --- | --- | --- |
| C-020 体检报告 | 已实现 | TC-doctor-01 | `tests/acceptance/TC-doctor-01.rs::health_report_has_fixed_top_level_order_and_explicit_statuses`（验收/集成）<br>`daemon/src/dispatch.rs::doctor_always_responds_even_without_compositor`（单测） | 固定顺序输出桌面/合成器/无障碍/截图/输入；不可用行使整体退出 2；无废弃标签。 |
| C-021 桌面检测行 | 已实现 | TC-doctor-03 | `core/src/de_detection.rs::detection_report_summary_formats_for_doctor`（单测）<br>`tests/acceptance/TC-doctor-03.rs::detection_row_matches_five_target_combinations_and_fallback`（验收/集成） | 显示桌面环境、会话类型与信号来源；未识别时可见未知类型或无来源。 |
| C-022 KWin 诊断 | 已实现 | TC-doctor-02 | `components/compositor/kwin/src/kwin_compositor.rs::doctor_lines_render_five_rows_in_fixed_order_with_readiness`（单测）<br>`tests/acceptance/TC-doctor-02.rs::kwin_sub_rows_are_rendered_in_order_with_readiness`（验收/集成） | 按序报告协议/服务/D-Bus 桥接/输入/事件脚本；失败带原因，输入区分认证三态。 |
| C-023 截图诊断 | 已实现 | TC-doctor-04 | `modules/capture/src/lib.rs::render_capture_doctor_line_with_active_backend`（单测）<br>`tests/acceptance/TC-doctor-04.rs::capture_doctor_row_covers_bound_and_annotation_branches`（验收/集成） | 就绪显示后端；未绑定显示候选链及括注；全不可用报不可用。 |
| C-024 输入诊断 | 已实现 | TC-doctor-05 | `components/input/src/dispatcher.rs::empty_chain_error_composes_probe_and_fallback_reasons`（单测）<br>`tests/acceptance/TC-doctor-05.rs::input_row_reports_chain_selection_and_unavailable_reason`（验收/集成） | 就绪行显示链与选中后端；不可用行显示根因，无根因才报 TTY/无注入后端。 |
| C-025 无障碍诊断 | 已实现 | TC-doctor-06 | `daemon/src/a11y.rs::status_line_keeps_anchor_prefix_and_appends_detail`（单测）<br>`tests/acceptance/TC-doctor-06.rs::a11y_row_distinguishes_reachable_from_unavailable`（验收/集成） | 就绪行说明总线可用与注册表可达；失败指出阶段和行动；不主动激活总线。 |
| C-026 扩展行与安装提示 | 已实现 | — | `daemon/src/dispatch.rs::missing_extension__reports_install_action`（单测）<br>`daemon/src/dispatch.rs::enabled_and_registered_extension__reports_ready`（单测） | GNOME 行反映安装与启用状态；缺装时提示安装；非 GNOME 不输出该行。 |
| C-026 未加载分支 | 按设计应有但缺失 | — | `daemon/src/dispatch.rs::enabled_but_unregistered_extension__reports_session_not_loaded`（单测） | 偏差登记：现测试断言“已启用未注册→提示重新登录”，冻结条款要求未就绪时给安装提示。按 C-159/AC-94 先登记不改产品与断言，缺陷处理走协作流程。 |
| C-027 体检不修复 | 已实现 | TC-doctor-01 | `daemon/src/dispatch.rs::doctor_always_responds_even_without_compositor`（单测）<br>`tests/acceptance/TC-doctor-01.rs::health_report_has_fixed_top_level_order_and_explicit_statuses`（验收/集成） | 只探测并呈现状态；唯一允许的写副作用是按 C-025 激活注册表。 |
| C-030 检测顺序 | 已实现 | TC-doctor-03 | `core/src/de_detection.rs::dde_dbus_beats_kde_when_deepin_kwin_shares_name`（单测）<br>`core/src/de_detection.rs::x11_display_uses_wm_check_result`（单测）<br>`core/src/de_detection.rs::wayland_hyprland_signature_wins_without_xdg`（单测） | Deepin/DDE 优先于 KDE；会话类型独立按端点判定；无有效信号走终端或未知。 |
| C-031 支持矩阵 | 已实现 | TC-doctor-08 | `daemon/src/state.rs::connect_survives_without_compositor`（单测）<br>`tests/acceptance/TC-doctor-08.rs::component_slot_matrix_matches_execution_paths`（验收/集成） | KDE/DDE/GNOME 有合成器槽；其他受支持会话按契约报不可用；未知环境明确不支持。 |
| C-032 构建门控 | 已实现 | TC-tech-01 | `tests/acceptance/TC-tech-01.rs::tech_family_targets_are_visible_in_default_build_metadata`（验收/集成）<br>`components/input/src/lib.rs::assemble_with_reason_returns_probe_failure_for_missing_connect_to_eis`（单测） | 运行时需要未编入后端时返回不支持并说明重建特性；特性选择不改变已编入后端语义。 |
| C-033 无显示会话 | 已实现 | TC-doctor-08 | `daemon/src/state.rs::connect_survives_without_compositor`（单测）<br>`shell/src/lib.rs::tty_assemble_does_not_panic`（单测）<br>`components/compositor/x11/src/compositor.rs::new_fails_cleanly_without_display`（单测） | TTY 仅装配系统服务族；窗口/输入/截图/无障碍明确报无显示服务器。 |
| C-034 装配与降级 | 已实现 | TC-doctor-08 | `daemon/src/state.rs::assembly_retry_budget_and_cooldown_are_bounded`（单测）<br>`components/input/src/dispatcher.rs::operation_falls_back_when_active_backend_setup_fails`（单测）<br>`tests/acceptance/TC-doctor-08.rs::late_session_components_recover_on_first_use`（验收/集成） | 体检与操作看到同一可用性状态；单槽失败不使全表失败；空槽带原因。 |
| C-034 显示器布局 | 明确不在本期 | — | —（无单测，见证据说明） | 设计明确本版布局槽恒空、无后端；未提供布局命令，故无测试目标。 |
| C-035 合成器通道 | 已实现 | TC-doctor-02 | `components/compositor/kwin/src/kwin_compositor.rs::unset_probe_triggers_probe_and_becomes_ok`（单测）<br>`components/compositor/mutter/src/mutter_compositor.rs::gnome_47_plus_dual_failure__keeps_extension_root_cause_over_eval_hint`（单测）<br>`tests/acceptance/TC-doctor-02.rs::kwin_sub_rows_are_rendered_in_order_with_readiness`（验收/集成） | KDE 原生优先；GNOME 按版本选择；DDE 按实际形态委托；桥接缺失报告并按需重试。 |
| C-036 Wayland 协议绑定 | 已实现 | — | `components/compositor/kwin/src/wayland.rs::not_advertised_description_names_the_permission_filter`（单测）<br>`components/displayserver/wayland/src/core_protocols.rs::seat_version_within_core_spec`（单测）<br>`components/compositor/hyprland/src/wayland.rs::private_protocol_version_ranges_within_interface_versions`（单测） | 取规范上限与公布值的较小者绑定；失败记录缺失供调用方降级，不抛异常。 |
| C-037 KWin 单客户端 | 已实现 | TC-doctor-02 | `components/compositor/kwin/src/kwin_compositor.rs::compositor_and_bridge_share_event_dedup_handle`（单测）<br>`tests/acceptance/TC-doctor-02.rs::kwin_sub_rows_are_rendered_in_order_with_readiness`（验收/集成） | 由服务绑定、入口使用服务结果；测试核对共享同一桥接/去重句柄，入口不各自绑定。 |
| C-150 旅程前置 | 已实现 | TC-journey-01 | `daemon/src/dispatch.rs::doctor_always_responds_even_without_compositor`（单测）<br>`tests/acceptance/TC-journey-01.rs::ordered_journey_records_every_step_and_gate_matches_results`（验收/集成） | 体检出现不可用行整体不健康、退出 2，旅程停止后续步骤。 |

### M-3 窗口与工作区

| 功能点 | 状态 | 旧项 | 实现仓测试 | 断言/证据 |
| --- | --- | --- | --- | --- |
| C-005 窗口目标 | 已实现 | TC-windows-02 | `rpc/src/window_target.rs::braces_are_optional_on_both_sides`（单测）<br>`rpc/src/window_target.rs::single_match_is_returned`（单测）<br>`cli/src/cli.rs::resolve_target_entry_accepts_bare_native_id`（单测） | 按标识前缀/裸标识/精确标题/标题与应用子串匹配；多命中要求消歧不取首个。 |
| C-006 窗口匹配 | 已实现 | TC-windows-02 | `daemon/src/dispatch.rs::filter_matches_covers_four_modes_and_app_id`（单测）<br>`core/src/types.rs::invalid_regex_is_no_match_not_panic`（单测）<br>`tests/acceptance/TC-windows-02.rs::match_modes_select_the_documented_windows_and_never_error_on_no_match`（验收/集成） | 默认标题子串，也支持精确/正则/通配；坏正则视为不匹配；标题或应用命中即保留。 |
| C-007 工作区切换 | 已实现 | TC-workspaces-02 | `daemon/src/state.rs::resolve_workspace_prefers_number_over_native_id`（单测）<br>`tests/acceptance/TC-workspaces-02.rs::workspace_switch_resolves_number_first_and_rejects_unknown`（验收/集成） | 按序号、原生标识、名称顺序解析；X11 底层标识从 0、序号从 1；无效目标报错。 |
| C-008 等待窗口 | 已实现 | TC-windows-07 | `router/src/executor/tests.rs::wait_for_window_times_out_when_absent`（单测）<br>`router/src/executor/tests.rs::wait_for_window_succeeds_once_window_appears`（单测）<br>`tests/acceptance/TC-windows-07.rs::windows_wait_returns_the_window_or_times_out_within_budget`（验收/集成） | 每 200ms 探测、命中返回并退出 0；预算用尽非零退出且不挂死。 |
| C-009 列表缓存 | 已实现 | — | `daemon/src/state.rs::windows_cached_reports_count_when_warm_and_none_when_cold`（单测）<br>`rpc/src/lib.rs::windows_list_response_carries_top_level_from_cache`（单测） | 响应标明是否命中服务端缓存；新鲜期 2 秒；缓存不改变列表语义。 |
| C-010 列表与详情投影 | 已实现 | TC-windows-01 | `daemon/src/dispatch.rs::window_entry_json_projects_nine_legacy_and_four_new_fields`（单测）<br>`daemon/src/dispatch.rs::workspace_entry_json_projects_flat_id_and_active`（单测）<br>`tests/acceptance/TC-windows-01.rs::list_reports_complete_fields_and_an_empty_desktop_is_not_an_error`（验收/集成） | 列表为平面投影、详情为完整嵌套对象；工作区含标识/名称/序号/当前标记。 |
| C-040 窗口读写 | 已实现 | TC-windows-04 | `components/compositor/kwin/src/kwin_compositor.rs::move_window_without_scripting_reports_not_implemented`（单测）<br>`components/compositor/kwin/src/kwin_compositor.rs::state_matches_pins_both_directions`（单测）<br>`tests/acceptance/TC-windows-04.rs::move_forwards_coordinates_and_reads_them_back_including_boundaries`（验收/集成） | 列/读/聚焦/移动/缩放/最小化/还原/关闭/等待；成功可读回；非法几何不崩溃。 |
| C-041 窗口目标错误 | 已实现 | TC-windows-03 | `rpc/src/window_target.rs::zero_matches_list_every_visible_title`（单测）<br>`rpc/src/window_target.rs::multiple_matches_report_count_and_candidates`（单测）<br>`tests/acceptance/TC-windows-03.rs::focus_updates_desktop_state_and_missing_target_fails_with_404`（验收/集成） | 零命中提示原始目标与可见标题；多命中给数量/候选/消歧方式；均非零退出。 |
| C-042 无窗口列表 | 已实现 | TC-windows-01 | `cli/src/format.rs::empty_list_renders_header_only`（单测）<br>`tests/acceptance/TC-windows-01.rs::list_reports_complete_fields_and_an_empty_desktop_is_not_an_error`（验收/集成） | 成功查询无窗口时退出 0、返回空列表；后端不可用不归为无窗口。 |
| C-043 能力缺失 | 已实现 | — | `components/compositor/kwin/src/kwin_compositor.rs::resize_window_without_scripting_reports_not_implemented`（单测）<br>`router/src/executor/tests.rs::type_text_falls_back_to_input_when_a11y_set_text_fails`（单测） | 不支持与参数语义不满足两类失败可区分；不静默返回空集或成功。 |
| C-044 工作区列表 | 已实现 | TC-workspaces-01 | `components/compositor/kwin/src/kwin_compositor.rs::x11_workspaces_builds_indexed_workspaces`（单测）<br>`tests/acceptance/TC-workspaces-01.rs::workspace_list_projects_fields_and_handles_single_workspace`（验收/集成） | 每项含标识/名称/从 1 起序号/当前标志；单工作区返回一项。 |
| C-045 标识复用 | 已实现 | TC-windows-08 | `rpc/src/window_target.rs::single_match_is_returned`（单测）<br>`tests/acceptance/TC-windows-08.rs::info_returns_full_window_details_and_missing_target_is_explicit`（验收/集成） | 同一标识在同一服务通道指向相同对象；入口经服务通道读写。 |
| C-046 工作区过滤 | 已实现 | — | `daemon/src/dispatch.rs::workspace_matches_filters_by_native_id`（单测） | 服务端按原生标识精确过滤；适配层不补客户端过滤。 |
| AC-12 聚焦 | 已实现 | TC-windows-03 | `tests/acceptance/TC-windows-03.rs::focus_updates_desktop_state_and_missing_target_fails_with_404`（验收/集成）<br>`components/compositor/kwin/src/kwin_compositor.rs::focus_window_without_scripting_reports_not_implemented`（单测） | 目标成为活动窗口；不存在明确报错并非零退出。 |
| AC-13 移动 | 已实现 | TC-windows-04 | `tests/acceptance/TC-windows-04.rs::move_forwards_coordinates_and_reads_them_back_including_boundaries`（验收/集成）<br>`components/compositor/kwin/src/kwin_compositor.rs::move_landing_accepts_diagonal_layout_final_position`（单测） | 读回位置与目标相同；边界坐标行为可解释，不崩溃。 |
| AC-14 缩放 | 已实现 | TC-windows-05 | `tests/acceptance/TC-windows-05.rs::resize_reads_back_and_zero_or_negative_sizes_have_a_defined_outcome`（验收/集成）<br>`components/compositor/kwin/src/kwin_compositor.rs::rect_matches_checks_only_requested_dimensions`（单测） | 读回尺寸与目标相同；非法尺寸明确报错或按最小尺寸约束。 |
| AC-15 最小化 | 已实现 | TC-windows-06 | `tests/acceptance/TC-windows-06.rs::minimize_adds_state_and_restore_removes_it`（验收/集成）<br>`components/compositor/kwin/src/kwin_compositor.rs::state_matches_pins_both_directions`（单测） | 窗口从桌面消失并反映到列表状态；不以退出 0 代替可见性变化。 |

### M-4 输入与输入法

| 功能点 | 状态 | 旧项 | 实现仓测试 | 断言/证据 |
| --- | --- | --- | --- | --- |
| C-050 组合输入 | 已实现 | TC-input-01 | `components/input/src/keymap.rs::press_sequence_orders_modifiers_before_keys`（单测）<br>`components/input/src/keymap.rs::uppercase_char_gets_temp_shift`（单测）<br>`cli/src/cli.rs::parses_modifier_combo`（单测） | 按 + 分段、ASCII 小写化、按契约次序按下并逆序释放；无修饰键则失败。 |
| C-051 封闭键名 | 已实现 | TC-input-06 | `components/input/src/keymap.rs::named_mapping_is_total_over_keyname`（单测）<br>`cli/src/cli.rs::all_function_keys_parse`（单测）<br>`cli/src/cli.rs::rejects_unknown_key`（单测） | 只识别契约命名键与别名；单字符可解析；非法简称不接收。 |
| C-052 键错误 | 已实现 | TC-input-06 | `daemon/src/input.rs::parse_combo_modifiers_and_rejects`（单测）<br>`cli/src/cli.rs::rejects_unknown_key`（单测）<br>`tests/acceptance/TC-input-06.rs::vocabulary_grammar_and_canonical_string_hold`（验收/集成） | 客户端与服务同词表同错误语义；注入失败带原因、非零退出，不静默丢键。 |
| C-053 规范串 | 已实现 | TC-input-06 | `components/shortcut/src/combo.rs::canonical_form_lists_modifiers_then_key`（单测）<br>`tests/acceptance/TC-input-06.rs::vocabulary_grammar_and_canonical_string_hold`（验收/集成） | 回执与读回同串：修饰键定序、字符小写、命名键取长名。 |
| C-054 输入候选链 | 已实现 | TC-input-05 | `components/input/src/dispatcher.rs::picks_first_available_backend_in_chain_order`（单测）<br>`components/input/src/dispatcher.rs::capability_gap_skips_op_without_demoting_backend`（单测）<br>`tests/acceptance/TC-input-05.rs::candidate_gates_and_xwayland_x_test_negative_hold`（验收/集成） | 按契约顺序选满足门控子集；KDE 原生注入须绑定且认证；XTest 仅限原生 X11。 |
| C-055 降级与重放 | 已实现 | — | `components/input/src/dispatcher.rs::operation_falls_back_when_active_backend_setup_fails`（单测）<br>`components/input/src/dispatcher.rs::injection_failure_is_not_replayed_on_next_backend`（单测）<br>`components/input/src/dispatcher.rs::transient_setup_failure_is_retried_before_demote`（单测） | 仅准备失败可降级重放；注入期失败直接报错；降级后持久化实际后端。 |
| C-056 XWayland 输入门控 | 已实现 | TC-input-05 | `components/input/src/dispatcher.rs::xdotool_candidate_requires_display_and_binary`（单测）<br>`tests/acceptance/TC-input-05.rs::candidate_gates_and_xwayland_x_test_negative_hold`（验收/集成） | 只走允许候选；全链不可用报错；不使用 XTest、不静默成功。 |
| C-119 输入法 | 已实现 | TC-system-08 | `daemon/src/ime_session.rs::ime_type_text_ascii_commits_verbatim_and_marks_verified`（单测）<br>`daemon/src/ime_session.rs::ime_engine_set_then_current_reads_back`（单测）<br>`tests/acceptance/TC-system-08.rs::ime_engines_and_text_verification_flags`（验收/集成） | 引擎跨命令保留；返回提交文本与验证标志，ASCII 为真、非 ASCII 为假。 |
| C-119 非 ASCII 验证成功 | 明确不在本期 | — | —（无单测，见证据说明） | 设计明确本版只保证提交、不保证非 ASCII 验证；不将验证标志为假升级为成功。 |
| C-161 跨命令授权 | 已实现 | TC-input-01 | `tests/acceptance/TC-input-01.rs::delayed_portal_authorization_resumes_the_same_session`（验收/集成）<br>`tests/acceptance/TC-input-07.rs::pending_authorization_survives_commands_and_keeps_its_own_budget`（验收/集成） | 常驻首条待确认、后续复用授权；瞬态退出撤销请求；耗尽撤下界面并重发。 |
| AC-30 按键动作 | 已实现 | TC-input-01 | `tests/acceptance/TC-input-01.rs::modifier_combo_reaches_backend_and_illegal_tokens_fail_loudly`（验收/集成）<br>`components/input/src/keymap.rs::press_sequence_orders_modifiers_before_keys`（单测） | 应用收到按键且动作可观察；非法键名非零退出。 |
| AC-31 普通文本输入 | 已实现 | TC-input-02 | `tests/acceptance/TC-input-02.rs::text_is_forwarded_verbatim_and_empty_input_is_defined`（验收/集成）<br>`router/src/executor/tests.rs::type_text_falls_back_to_input_when_a11y_set_text_fails`（单测） | 编辑器显示逐字一致文本；空串与特殊字符不崩溃。 |
| AC-32 指针点击 | 已实现 | TC-input-03 | `tests/acceptance/TC-input-03.rs::coordinate_click_routes_by_absolute_pointer_capability`（验收/集成）<br>`daemon/src/input.rs::click_at_parses_two_element_array_only`（单测） | 点击指定位置或当前位置；有坐标与无坐标不可混同；后端失败不冒充点中。 |
| AC-33 滚动 | 已实现 | TC-input-04 | `tests/acceptance/TC-input-04.rs::scroll_direction_and_sign_reach_backend_both_ways`（验收/集成）<br>`components/input/src/uinput.rs::scroll_sign_matches_backend_contract`（单测） | 按指定方向滚动、负数反向；正反向不返回相同动作。 |

### M-5 截图捕获

| 功能点 | 状态 | 旧项 | 实现仓测试 | 断言/证据 |
| --- | --- | --- | --- | --- |
| C-060 捕获链 | 已实现 | TC-capture-05 | `modules/capture/src/lib.rs::portal_fallback_decides_x11_or_fail`（单测）<br>`modules/capture/src/lib.rs::wayland_session_detection`（单测）<br>`tests/acceptance/TC-capture-05.rs::capture_chain_selects_session_path_and_fails_loudly_without_backend`（验收/集成） | Wayland 先 portal 屏幕流再 portal 截图；原生 X11 走 X11；有令牌优先静默恢复。 |
| C-061 编码 | 已实现 | TC-capture-04 | `daemon/src/capture.rs::ppm_writer_respects_pixel_format`（单测）<br>`daemon/src/capture.rs::ppm_writer_rgb565_expands_channels`（单测）<br>`tests/acceptance/TC-capture-04.rs::output_encoding_follows_backend_not_extension`（验收/集成） | X11/屏幕流写 PPM(P6)，portal 截图写 PNG；以内容而非扩展名判定编码。 |
| C-062 窗口截图 | 已实现 | TC-capture-02 | `daemon/src/capture.rs::parse_window_id_accepts_braced_and_prefixed_forms`（单测）<br>`modules/capture/src/lib.rs::window_capture_gate_rejects_ids_in_wayland_sessions`（单测）<br>`tests/acceptance/TC-capture-02.rs::window_capture_parses_decimal_ids_and_rejects_non_x11_ids`（验收/集成） | 内容限于目标窗口；十六进制列表标识换算；坏标识/Wayland 标识明确报错。 |
| C-063 捕获拒绝 | 已实现 | TC-capture-05 | `daemon/src/capture.rs::map_capture_err_classifies_portal_permission_as_denied`（单测）<br>`daemon/src/capture.rs::map_capture_err_classifies_not_supported_as_invalid_params`（单测）<br>`tests/acceptance/TC-capture-05.rs::capture_chain_selects_session_path_and_fails_loudly_without_backend`（验收/集成） | Wayland 无授权返回拒绝抓取、非 Wayland 无 X11 返回后端不可用；不产生空图/黑图。 |
| C-064 静默探测 | 已实现 | TC-capture-01-gnome-min-wait | `modules/capture/src/lib.rs::silent_probe_leaves_room_for_interactive_and_x11_fallback`（单测）<br>`modules/capture/src/lib.rs::validated_screenshot_frame_rejects_black_and_keeps_valid`（单测）<br>`tests/acceptance/TC-capture-01-gnome-min-wait.rs::minimum_wait_reaches_the_interactive_level_after_a_slow_silent_probe`（验收/集成） | 只有有效产物才判绑定；全黑帧或无效 PNG 报候选，不报就绪。 |
| C-065 超时与落盘 | 已实现 | TC-capture-01 | `modules/capture/src/lib.rs::capture_with_budget_passes_fast_and_times_out_slow`（单测）<br>`modules/capture/src/lib.rs::minimum_wait_reserves_an_executable_interactive_window`（单测）<br>`tests/acceptance/TC-capture-01.rs::fullscreen_capture_writes_nonempty_file_and_rejects_bad_path`（验收/集成） | 屏幕流超时降级到 portal 截图；最终失败给出错误、不留半成品。 |
| AC-40 全屏图像 | 已实现 | TC-capture-01 | `tests/acceptance/TC-capture-01.rs::fullscreen_capture_writes_nonempty_file_and_rejects_bad_path`（验收/集成） | 文件非空且对应屏幕；路径不可写明确报错、无半成品。 |
| AC-42 区域图像 | 已实现 | TC-capture-03 | `tests/acceptance/TC-capture-03.rs::area_capture_crops_exact_region_and_rejects_invalid_area`（验收/集成）<br>`daemon/src/capture.rs::ppm_writer_crops_to_area`（单测） | 图像尺寸与内容对应矩形；非法区域明确处理，不以整屏冒充裁切。 |

### M-6 无障碍

| 功能点 | 状态 | 旧项 | 实现仓测试 | 断言/证据 |
| --- | --- | --- | --- | --- |
| C-070 状态 | 已实现 | TC-atspi-01 | `daemon/src/a11y.rs::status_line_keeps_anchor_prefix_and_appends_detail`（单测）<br>`tests/acceptance/TC-atspi-01.rs::a11y_status_reports_reachability_truthfully_and_matches_doctor`（验收/集成） | 状态命令与体检同源同结论；不可达给原因，不误报可用。 |
| C-071 元素查询 | 已实现 | TC-atspi-02 | `components/a11y/src/semantic_locator.rs::find_elements_without_filter_enumerates_full_tree`（单测）<br>`components/a11y/src/semantic_locator.rs::find_elements_with_role_filter_keeps_filtering`（单测）<br>`tests/acceptance/TC-atspi-02.rs::full_tree_query_projects_every_documented_field_and_text_name`（验收/集成） | 按角色/名称/组合/全树返回计数与元素；保留总线/路径/名称/角色/状态/层级。 |
| C-072 查询无命中 | 已实现 | TC-atspi-03 | `cli/src/main.rs::a11y_query_zero_hit_exits_zero_by_default`（单测）<br>`tests/acceptance/TC-atspi-03.rs::role_alias_and_combined_filters_locate_elements_without_error_on_empty`（验收/集成） | 合法条件无元素返回空数组并退出 0；显式要求有结果时退出 2。 |
| C-073 元素可见文本 | 已实现 | TC-atspi-02 | `tests/acceptance/TC-atspi-02.rs::full_tree_query_projects_every_documented_field_and_text_name`（验收/集成） | 文本/标签角色提供的无障碍名称与界面可见文本一致；不新增独立文本字段。 |
| C-073 仅文本接口的元素 | 明确不在本期 | — | —（无单测，见证据说明） | 设计明确本版无命令读取仅文本接口；不以名称为空判失败。 |
| C-074 元素点击 | 已实现 | TC-atspi-04 | `components/a11y/src/action.rs::click_point_uses_rect_center`（单测）<br>`tests/acceptance/TC-atspi-04.rs::action_reaches_queried_element_by_bus_and_path_exactly_once`（验收/集成）<br>`tests/acceptance/a11y_click_fallback.rs::a11y_click_fallback_uses_coordinates_and_separates_failure_causes`（验收/集成） | 优先主动作；无动作接口以文本/几何定位点击；降级失败明确说明。 |
| C-075 元素消歧 | 已实现 | — | `components/a11y/src/semantic_locator.rs::locate_by_path_tuple_match_disambiguates_same_path_across_buses`（单测）<br>`components/a11y/src/semantic_locator.rs::locate_by_path_returns_window_not_found_for_unknown_path`（单测） | 指定总线时精确匹配二者；仅路径唯一可定位；多应用同路径报目标不存在并提示加总线名。 |
| C-076 服务不可达 | 已实现 | TC-atspi-05 | `components/a11y/src/atspi_bridge.rs::registry_reachability_fails_closed_without_reachable_bus`（单测）<br>`components/a11y/src/atspi_bridge.rs::bus_outcome_reasons_are_stage_specific`（单测）<br>`tests/acceptance/TC-atspi-05.rs::unavailable_and_failed_action_map_to_unavailable_and_backend_errors_promptly`（验收/集成） | 总线/注册表不可达返回后端不可用，体检行指出失败阶段；不把不可达当无命中。 |
| C-077 分阶段超时 | 已实现 | — | `components/a11y/src/atspi_bridge.rs::get_address_timeout_follows_activation_possibility`（单测）<br>`components/a11y/src/atspi_bridge.rs::timeout_constants_anchor_atspi_activation_contract`（单测）<br>`daemon/src/dispatch.rs::a11y_query_fails_within_budget_when_a_node_never_answers`（单测） | 调用/连接各最多 5 秒、地址获取 30 秒、注册表按需拉起另有 10 秒兜底；失败不挂起。 |

### M-7 事件

| 功能点 | 状态 | 旧项 | 实现仓测试 | 断言/证据 |
| --- | --- | --- | --- | --- |
| C-080 事件模型 | 已实现 | TC-events-05 | `core/src/event.rs::priority_high_for_window_lifecycle`（单测）<br>`tests/acceptance/TC-events-05.rs::event_payloads_are_complete_and_subscribe_response_is_minimal`（验收/集成） | 归一化对象带来源与单调毫秒发生时刻；未知类型有兜底；登记不等于产出。 |
| C-081 事件载荷 | 已实现 | TC-events-05 | `tests/acceptance/TC-events-05.rs::event_payloads_are_complete_and_subscribe_response_is_minimal`（验收/集成）<br>`components/compositor/kwin/src/event_ewmh.rs::diff_window_sets_detects_added_and_removed`（单测） | 窗口/工作区/显示器/指针各给契约字段；状态携带完整集合、元数据只带变化项。 |
| C-082 线格式 | 已实现 | TC-events-02 | `daemon/src/state.rs::dde_event_source_maps_all_kinds`（单测）<br>`tests/acceptance/TC-events-02.rs::replay_preserves_order_applies_filter_and_reports_empty_history`（验收/集成） | 外部标签对象、字段下划线形式；通知逐行独立可解析；兜底事件为字符串。 |
| C-083 优先级 | 已实现 | — | `core/src/event.rs::priority_high_for_window_lifecycle`（单测）<br>`core/src/event.rs::hub_backpressure_drops_low_keeps_high`（单测） | 仅改变背压处理，不改变事件含义、不作过滤条件。 |
| C-084 移动合并 | 已实现 | TC-events-05 | `components/compositor/kwin/src/dbus_bridge.rs::event_deduper_preserves_distinct_events_and_dedups_legacy`（单测）<br>`tests/acceptance/TC-events-05.rs::event_payloads_are_complete_and_subscribe_response_is_minimal`（验收/集成） | 同一窗口 100ms 内多次移动只发布最后位置；消失/不可解析不发、不广播零几何。 |
| C-085 实际事件源 | 已实现 | TC-events-03 | `components/compositor/kwin/src/event_ewmh.rs::diff_window_sets_detects_added_and_removed`（单测）<br>`components/compositor/kwin/src/event_native.rs::map_window_removed_carries_kde_wayland_source`（单测）<br>`tests/acceptance/TC-events-03.rs::subscribe_installs_the_event_pipeline_and_doctor_renders_load_state`（验收/集成） | KWin 产窗开/关/聚焦/移动；无原生事件流时以列表差分产开关；差分不是其他种类来源。 |
| C-085 其余事件源 | 明确不在本期 | — | —（无单测，见证据说明） | 设计明确无障碍树变化等事件不因类型已登记而产出，也不作为运行验收断言。 |
| C-086 背压投递 | 已实现 | — | `core/src/event.rs::hub_backpressure_drops_low_keeps_high`（单测）<br>`core/src/event.rs::hub_publish_and_subscribe`（单测） | 通道独立、容量 1024；高优先级并发投递、单次等待至多 250ms；超时丢弃并计数。 |
| C-087 历史回放 | 已实现 | TC-events-02 | `event/src/ring.rs::ring_evicts_oldest`（单测）<br>`event/src/ring.rs::default_capacity_is_1000`（单测）<br>`daemon/src/dispatch.rs::events_replay_returns_ring_contents`（单测） | 默认 1000 条环形缓冲由旧至新输出匹配事件；无历史返回空不报错。 |
| C-088 订阅过滤 | 已实现 | TC-events-01 | `core/src/event.rs::filter_matches_by_category`（单测）<br>`daemon/src/dispatch.rs::parse_event_filter_accepts_event_enum_names`（单测）<br>`tests/acceptance/TC-events-01.rs::subscribe_filter_boundaries_and_replay`（验收/集成） | 类别匹配全类、枚举仅匹配自身、all 重置全类；空串视为全类；未知词报参数错误。 |
| C-089 订阅生命周期 | 已实现 | — | `core/src/event.rs::hub_unsubscribe_removes_subscriber`（单测）<br>`daemon/src/dispatch.rs::events_unsubscribe_is_idempotent`（单测）<br>`daemon/src/dispatch.rs::events_unsubscribe_invalid_id_is_invalid_params`（单测） | 连接终止即清理订阅；未知句柄退订幂等；句柄缺失/格式无效报参数错误。 |
| C-090 订阅和回放响应 | 已实现 | TC-events-05 | `daemon/src/dispatch.rs::events_subscribe_returns_subscriber_id`（单测）<br>`tests/acceptance/TC-events-05.rs::event_payloads_are_complete_and_subscribe_response_is_minimal`（验收/集成） | 订阅返回句柄且无额外确认；推送无标识；回放计数等于数组长度。 |
| C-091 标识归属 | 已实现 | TC-events-05 | `daemon/src/state.rs::dde_de_type_maps_all_kinds`（单测）<br>`tests/acceptance/TC-events-05.rs::event_payloads_are_complete_and_subscribe_response_is_minimal`（验收/集成） | 标识环境类型取当前会话检测；不取事件源类型；非窗口事件源不造窗口/工作区标识。 |
| C-092 脚本启停 | 已实现 | TC-events-04 | `components/compositor/kwin/src/kwin_compositor.rs::doctor_event_script_line_marks_unloaded`（单测）<br>`components/compositor/kwin/src/kwin_compositor.rs::doctor_event_script_line_reports_external_instance`（单测）<br>`tests/acceptance/TC-events-04.rs::event_script_row_is_truthful_and_annotations_do_not_flip_health`（验收/集成） | 首订阅才装配；脚本留合成器，重启后按外部实例报告状态；未装载说明懒启动。 |

### M-8 桌面设置与服务查询

| 功能点 | 状态 | 旧项 | 实现仓测试 | 断言/证据 |
| --- | --- | --- | --- | --- |
| C-110 亮度 | 已实现 | TC-system-01 | `components/power/src/brightness.rs::normalize_maps_absolute_to_percent_and_clamps`（单测）<br>`daemon/src/dispatch.rs::brightness_set_dispatches_value_to_backend`（单测）<br>`tests/acceptance/TC-system-01.rs::brightness_query_set_readback_and_policy_deny`（验收/集成） | 返回当前值/最大值/自适应/显示器；越界拒绝或明示钳制；无后端与执行失败分别报告。 |
| C-111 MIME 查询 | 已实现 | TC-system-03 | `components/mime/src/lib.rs::parse_defaults_applies_browser_fallback_order`（单测）<br>`components/mime/src/lib.rs::default_app_reports_xdg_mime_output`（单测）<br>`tests/acceptance/TC-system-03.rs::mime_query_default_browser_and_placeholder_set`（验收/集成） | 默认应用与来源可见；浏览器单独查询；不将写入占位退出 0 当设置成功。 |
| C-111 MIME 写入 | 明确不在本期 | TC-system-03 | `tests/acceptance/TC-system-03.rs::mime_query_default_browser_and_placeholder_set`（验收/集成） | 本版仅 C-012 占位，不承诺写后读回；用例确认占位回执。 |
| C-112 蓝牙列表 | 已实现 | — | `components/bluetooth/src/lib.rs::maps_devices_and_skips_adapters_and_incomplete_objects`（单测）<br>`components/bluetooth/src/lib.rs::lists_devices_from_private_bluez_service`（单测）<br>`daemon/src/dispatch.rs::bluetooth_list_projects_devices`（单测） | 返回设备数组；不把列表当扫描或连接结果。 |
| C-112 蓝牙操作 | 明确不在本期 | TC-system-10 | `tests/acceptance/TC-system-10.rs::every_placeholder_method_reports_exact_receipt_without_backend_touch`（验收/集成） | 按 C-122 返回占位，不执行真实操作、不返回操作后设备状态。 |
| C-113 已装应用 | 已实现 | — | `components/software/src/lib.rs::parses_realistic_list_output`（单测）<br>`components/software/src/lib.rs::skips_rows_without_application_id`（单测）<br>`daemon/src/dispatch.rs::flatpak_list_projects_apps`（单测） | 返回已安装应用列表，查询只读；不触发安装/刷新/更新。 |
| C-113 安装与更新查询 | 明确不在本期 | TC-system-10 | `tests/acceptance/TC-system-10.rs::every_placeholder_method_reports_exact_receipt_without_backend_touch`（验收/集成） | 本版仅占位，不返回安装结果或更新列表；不实际调用包管理器。 |
| C-114 触控板状态 | 已实现 | TC-system-04 | `components/peripherals/src/kde.rs::kwin_lists_devices_and_projects_first_to_top_level`（单测）<br>`components/peripherals/src/gnome.rs::gsettings_stub_drives_gnome_touchpad`（单测）<br>`tests/acceptance/TC-system-04.rs::touchpad_status_shape_and_set_placeholder`（验收/集成） | 返回来源/启用/自然滚动/点按/设备列表；不可读维度可空，不等于关闭。 |
| C-114 触控板写入 | 明确不在本期 | TC-system-04 | `tests/acceptance/TC-system-04.rs::touchpad_status_shape_and_set_placeholder`（验收/集成） | 本版仅占位、无写后状态；不据读回原值判失败。 |
| C-115 键盘布局列表 | 已实现 | TC-system-05 | `components/peripherals/src/x11.rs::query_parses_layouts_and_aligns_variant`（单测）<br>`components/peripherals/src/kde.rs::kde_layouts_reads_kxkbrc_file`（单测）<br>`tests/acceptance/TC-system-05.rs::keyboard_layout_list_shape_and_set_placeholder`（验收/集成） | 返回来源/生效索引/布局表；索引从 0 开始；列表不证明可写。 |
| C-115 键盘布局写入 | 明确不在本期 | TC-system-05 | `tests/acceptance/TC-system-05.rs::keyboard_layout_list_shape_and_set_placeholder`（验收/集成） | 本版仅占位、无写后布局；不据读回原值判失败。 |
| C-116 真实凭据存取 | 明确不在本期 | TC-system-06 | `tests/acceptance/TC-system-06.rs::secret_placeholders_never_persist_plaintext`（验收/集成） | 本版仅占位、不实际存取；不回显、不产生明文落盘，值不入审计或错误文本。 |
| C-117 快捷键绑定 | 已实现 | TC-system-07 | `components/shortcut/src/lib.rs::bind_rejects_multi_key_combos_before_touching_backends`（单测）<br>`daemon/src/dispatch.rs::shortcut_bind_parses_combo_and_forwards_action`（单测）<br>`tests/acceptance/TC-system-07.rs::shortcut_bind_canonicalizes_real_backend_and_trigger_is_placeholder`（验收/集成） | 返回后端/组件/规范串/动作；多键或非法组合报错。 |
| C-117 快捷键触发 | 明确不在本期 | TC-system-07 | `tests/acceptance/TC-system-07.rs::shortcut_bind_canonicalizes_real_backend_and_trigger_is_placeholder`（验收/集成） | 本版仅占位、不执行动作；不以回执或无报错证明已触发。 |
| C-118 定时器 | 已实现 | — | `components/systemd/src/lib.rs::parse_timer_renders_unscheduled_as_empty_and_inactive_as_not_running`（单测）<br>`components/systemd/src/lib.rs::list_timers_reads_units_and_properties_over_the_bus`（单测）<br>`daemon/src/dispatch.rs::timer_list_and_next_read_from_systemd_component`（单测） | 只读返回单元与下次触发时间；空串为未安排、空值为读取失败。 |
| C-120 扩展管理 | 已实现 | TC-journey-01 | `daemon/src/dispatch.rs::extension_status_reports_structured_truth`（单测）<br>`daemon/src/dispatch.rs::extension_enable_uninstalled_returns_status_not_error`（单测）<br>`daemon/src/dispatch.rs::extension_install_channel_failure_is_backend_unavailable`（单测） | 可查状态；安装/卸载成功退出 0；未安装/未启用时状态或启用命令退出 2。 |
| C-121 服务与会话状态 | 已实现 | TC-system-09 | `daemon/src/portal_sessions.rs::portal_session_token_set_then_get_returns_stored_token`（单测）<br>`daemon/src/portal_sessions.rs::session_timestamp_is_real_utc_iso_8601`（单测）<br>`tests/acceptance/TC-system-09.rs::daemon_status_and_portal_session_listing`（验收/集成） | 报告服务运行态；会话记录与体检绑定态同口径；未建立会话不冒报已绑定。 |
| C-122 未接线方法集合 | 已实现 | TC-system-10 | `daemon/src/dispatch.rs::every_placeholder_method_reports_not_implemented`（单测）<br>`daemon/src/dispatch.rs::placeholder_above_confirm_level_reports_not_implemented`（单测）<br>`tests/acceptance/TC-system-10.rs::every_placeholder_method_reports_exact_receipt_without_backend_touch`（验收/集成） | 清单内方法全部遵循 C-012，不真实触达后端；未登记方法不是占位。 |
| C-122 真实文件操作 | 明确不在本期 | TC-system-02 | `tests/acceptance/TC-system-02.rs::file_placeholders_report_not_implemented_without_touching_files`（验收/集成） | 本版仅占位、不弹选择器/不移文件/不开目录；实际接线后的行为不作本期交付。 |

### M-9 特权代理

| 功能点 | 状态 | 旧项 | 实现仓测试 | 断言/证据 |
| --- | --- | --- | --- | --- |
| C-130 系统服务 | 已实现 | TC-rootd-08 | `rootd/src/lib.rs::hello_reports_version_and_security_model`（单测）<br>`tests/acceptance/TC-rootd-08.rs::interface_whitelist_payloads_errors_and_authorization_match_the_contract`（验收/集成） | 单例 D-Bus 服务、接口/对象路径固定、方法与信号归属一致；运行期状态不落盘。 |
| C-131 白名单 | 已实现 | TC-rootd-08 | `rootd/src/lib.rs::whitelist_matches_design_doc`（单测）<br>`rootd/src/lib.rs::whitelist_has_no_extra_methods`（单测）<br>`rootd/src/lib.rs::non_whitelisted_method_is_rejected`（单测） | 仅呈现固定方法面；白名单外报方法不存在，不归为参数错误。 |
| C-132 授权主体 | 已实现 | TC-rootd-07 | `rootd/src/dbus.rs::start_time_of_current_process_is_positive`（单测）<br>`tests/acceptance/TC-rootd-07.rs::polkit_denial_surfaces_authentication_required_and_gate_precedes_rootd`（验收/集成） | 以调用方进程实例作授权主体、允许用户交互；主体含进程号/启动时刻/用户。 |
| C-133 策略分组 | 已实现 | — | `rootd/src/lib.rs::polkit_action_for_service_control_methods`（单测）<br>`rootd/src/lib.rs::polkit_action_for_package_methods`（单测）<br>`rootd/src/lib.rs::polkit_action_none_for_hello_and_token`（单测） | 同族共享授权动作；任意用户与非活动会话默认不许可；未登记动作拒绝。 |
| C-134 返回形状 | 已实现 | TC-rootd-08 | `rootd/src/lib.rs::job_status_dispatch_known_job`（单测）<br>`rootd/src/lib.rs::journal_query_requires_json_object`（单测）<br>`tests/acceptance/TC-rootd-08.rs::interface_whitelist_payloads_errors_and_authorization_match_the_contract`（验收/集成） | 无出参/日志/内核参数/任务查询分别返回空体、逐行 JSON、原始值、JSON 状态。 |
| C-135 握手 | 已实现 | TC-rootd-08 | `rootd/src/lib.rs::hello_reports_version_and_security_model`（单测）<br>`tests/acceptance/TC-rootd-08.rs::interface_whitelist_payloads_errors_and_authorization_match_the_contract`（验收/集成） | 存在则握手、无授权与副作用；代理缺失报后端不可用；模型不同拒绝并说明。 |
| C-136 令牌写入 | 已实现 | — | `rootd/src/lib.rs::set_token_stores_and_retrieves`（单测）<br>`rootd/src/lib.rs::set_token_rejects_empty`（单测） | 写入进程内状态、不落盘；非法长度拒绝；本版无消费方。 |
| C-137 进程终止参数 | 已实现 | — | `rootd/src/lib.rs::process_kill_rejects_pid_zero_and_one`（单测）<br>`rootd/src/lib.rs::process_kill_validates_signal_range`（单测）<br>`rootd/src/lib.rs::process_kill_rejects_pid_out_of_i32_range`（单测） | 仅接收合法目标与 1..31 信号；进程号非正/为 1/指向自身则拒绝。 |
| C-138 内核参数写入表示 | 已实现 | TC-rootd-03 | `rootd/src/lib.rs::sysctl_key_validation_blocks_traversal`（单测）<br>`tests/acceptance/TC-rootd-03.rs::sysctl_set_is_read_back_and_original_value_is_restored`（验收/集成） | 整数十进制、布尔 1/0、字符串按文本；值含空白或分号则拒绝。 |
| C-139 系统操作参数校验 | 已实现 | TC-rootd-05 | `rootd/src/lib.rs::mount_validates_paths`（单测）<br>`rootd/src/lib.rs::hostname_validation`（单测）<br>`rootd/src/lib.rs::package_install_rejects_invalid_name`（单测）<br>`tests/acceptance/TC-rootd-05.rs::mount_and_unmount_validate_arguments_before_invoking_commands`（验收/集成） | 按白名单/字符集/数值范围/路径规则判定；非法值保留在错误说明中，不入系统调用。 |
| C-140 异步任务 | 已实现 | TC-rootd-04 | `rootd/src/lib.rs::package_job_tracks_success`（单测）<br>`rootd/src/lib.rs::package_job_tracks_failure`（单测）<br>`tests/acceptance/TC-rootd-04.rs::package_jobs_and_authorization_follow_rootd_contract`（验收/集成） | 软件包操作立即返回任务 ID 与包管理器；其他方法同步；任务状态系统级共享。 |
| C-141 任务信号 | 已实现 | — | `rootd/src/dbus.rs::drive_signals_emits_progress_and_done_and_drains_registry`（单测）<br>`rootd/src/dbus.rs::next_signal_counts_transport_error_and_continues`（单测） | 有变化才发进度、每任务只发一次完成；初始进度不发；不以单个信号当完成凭据。 |
| C-142 任务状态 | 已实现 | — | `rootd/src/lib.rs::job_status_after_drain_reads_completed_cache`（单测）<br>`rootd/src/lib.rs::job_drain_done_cache_evicts_oldest_beyond_bound`（单测）<br>`rootd/src/lib.rs::truncate_utf8_respects_byte_boundary`（单测） | 返回找到/方法名/进度/完成/成功/退出码/标准错误；完成缓存 64 项 FIFO；错误按 UTF-8 限 4096。 |
| C-143 查询授权 | 已实现 | TC-rootd-04 | `rootd/src/lib.rs::job_status_dispatch_known_job`（单测）<br>`tests/acceptance/TC-rootd-04.rs::package_jobs_and_authorization_follow_rootd_contract`（验收/集成） | 活动会话可无交互查询；非活动默认拒绝、须先授权一次。 |
| C-144 超时分层 | 已实现 | — | `rootd/src/dbus.rs::journal_query_uses_dedicated_timeout`（单测）<br>`rootd/src/dbus.rs::other_methods_use_default_timeout`（单测）<br>`rootd/src/dbus.rs::timeout_kills_spawned_child`（单测） | 代理方法 30 秒、日志 60 秒；外层 90/91 秒预算；执行超时终止派生子进程。 |
| C-145 并发闸 | 已实现 | — | `rootd/src/dbus.rs::semaphore_limits_concurrency`（单测）<br>`rootd/src/dbus.rs::timeout_returns_when_blocking_pool_saturated`（单测） | 阻塞命令最多并发 16；软件包任务独立执行；排队不占执行预算。 |
| C-146 不自动重试 | 已实现 | TC-rootd-07 | `rootd/src/dbus.rs::slow_dispatch_times_out_in_wrapper`（单测）<br>`tests/acceptance/TC-rootd-07.rs::polkit_denial_surfaces_authentication_required_and_gate_precedes_rootd`（验收/集成） | 失败/超时只返回一次错误，由调用方决定是否重发；超时不代表未执行。 |
| C-147 特权错误映射 | 已实现 | TC-rootd-07 | `cli/src/main.rs::process_rootd_error_maps_all_five_branches`（单测）<br>`daemon/src/dispatch.rs::auth_failed_maps_to_authentication_required`（单测）<br>`tests/acceptance/TC-rootd-07.rs::polkit_denial_surfaces_authentication_required_and_gate_precedes_rootd`（验收/集成） | 分别映射需授权/后端不可用/后端失败；授权类退出 2、后端类退出 1；未知方法不混入。 |
| AC-80 服务重启 | 已实现 | TC-rootd-01 | `tests/acceptance/TC-rootd-01.rs::service_restart_is_forwarded_and_status_reads_back_active`（验收/集成） | 状态与系统工具相符，重启后读回活动；无授权明确拒绝。 |
| AC-81 日志查询 | 已实现 | TC-rootd-02 | `tests/acceptance/TC-rootd-02.rs::journal_filter_is_forwarded_and_no_match_is_an_empty_success`（验收/集成） | 返回匹配日志，无匹配为空且退出 0；非法过滤拒绝。 |
| AC-82 内核参数读回 | 已实现 | TC-rootd-03 | `tests/acceptance/TC-rootd-03.rs::sysctl_set_is_read_back_and_original_value_is_restored`（验收/集成） | 查询正确、写入读回、验收后还原；未还原为流程违规。 |
| AC-83 软件包安装 | 已实现 | TC-rootd-04 | `tests/acceptance/TC-rootd-04.rs::package_jobs_and_authorization_follow_rootd_contract`（验收/集成） | 授权且可回滚环境中安装完成后可读回结果；不在生产机做有副作用安装。 |
| AC-84 可逆挂载 | 已实现 | TC-rootd-05 | `tests/acceptance/TC-rootd-05.rs::mount_and_unmount_validate_arguments_before_invoking_commands`（验收/集成） | 文件系统类型与选项对应输入，收尾卸载夹具；不操作真实挂载点。 |
| AC-85 临时主机名 | 已实现 | TC-rootd-06 | `tests/acceptance/TC-rootd-06.rs::hostname_set_validates_labels_before_invoking_hostnamectl`（验收/集成）<br>`rootd/src/lib.rs::hostname_guard_restore_writes_static_and_transient`（单测） | 设置读回相符且可还原；未还原或生产机执行属流程违规。 |

### 跨模块：构建与验收

| 功能点 | 状态 | 旧项 | 实现仓测试 | 断言/证据 |
| --- | --- | --- | --- | --- |
| C-152 可逆操作 | 已实现 | TC-journey-03 | `rootd/src/lib.rs::hostname_guard_restore_writes_static_and_transient`（单测）<br>`tests/acceptance/TC-journey-03.rs::journey_rounds_are_repeatable_and_leave_no_host_residue`（验收/集成） | 变更可读回、可还原；测试结束恢复原状态；不可逆操作只在一次性环境执行。 |
| C-153 真实环境取证迁入单测 | 明确不在本期 | — | —（无单测，见证据说明） | 设计明确五种目标桌面组合保留运行验收证据，不纳入单测迁移；构建腿不能代填。 |
| C-154 预算与容量 | 已实现 | — | `rpc/src/lib.rs::parses_duration_units_to_ms`（单测）<br>`cli/src/main.rs::command_budget_keeps_compositor_calls_at_five_seconds`（单测）<br>`modules/capture/src/lib.rs::capture_budgets_leave_margin_for_x11_fallback`（单测）<br>`daemon/src/serve.rs::hung_window_op_does_not_block_later_requests`（单测） | 命令默认 5 秒、等待默认 15 秒；缓存/事件/通道遵守各自预算；单次调用不放大超时或容量。 |
| C-155 工具链真源 | 已实现 | TC-toolchain-01 | `tests/acceptance/TC-toolchain-01.rs::toolchain_version_has_single_in_repo_source`（验收/集成）<br>`tests/acceptance/TC-toolchain-03.rs::rust_version_matches_toolchain_and_is_inherited_everywhere`（验收/集成） | 仓根唯一双引号精确三段式 stable 版本；浮动/重复/单引号失败。 |
| C-156 CI 工具链 | 已实现 | TC-toolchain-02 | `tests/acceptance/TC-toolchain-02.rs::ci_declares_no_version_and_installs_from_declaration`（验收/集成）<br>`tests/acceptance/TC-toolchain-05.rs::every_ci_job_prints_and_verifies_the_active_toolchain`（验收/集成） | CI 读真源、幂等安装指定组件并断言实际版本；工作流不声明版本。 |
| C-157 最低支持版本 | 已实现 | TC-toolchain-04 | `tests/acceptance/TC-toolchain-04.rs::old_toolchain_is_rejected_before_compilation_and_pinned_build_succeeds`（验收/集成）<br>`tests/acceptance/TC-toolchain-03.rs::rust_version_matches_toolchain_and_is_inherited_everywhere`（验收/集成） | 根与成员最低版本同值；旧版本编译前非零退出并点名所需版本。 |
| C-158 漂移证据 | 已实现 | TC-toolchain-05 | `tests/acceptance/TC-toolchain-05.rs::every_ci_job_prints_and_verifies_the_active_toolchain`（验收/集成） | 每 job 输出生效工具链，含版本前缀与仓库覆盖来源锚点。 |
| C-159 改变固定机制 | 明确不在本期 | — | —（无单测，见证据说明） | 设计明确改变固定方式须人工决策，不作为普通迁移改动；无测试目标。 |
| C-160 扩大工具链固定范围 | 明确不在本期 | — | —（无单测，见证据说明） | 设计明确第二构建路径不迁入固定机制或 F6；低于最低版本按 C-157 报错。 |
| AC-90 旅程裁决 | 已实现 | TC-journey-01 | `tests/acceptance/TC-journey-01.rs::ordered_journey_records_every_step_and_gate_matches_results`（验收/集成） | P0/P1 均过才可通过；未跑 P2 标跳过；任一 P0/P1 失败不能以整体成功掩盖。 |
| AC-91 验收报告 | 已实现 | TC-journey-02 | `tests/acceptance/TC-journey-02.rs::report_carries_measured_environment_and_exact_exit_code_table`（验收/集成） | 报告可核对版本、环境和逐步退出码；字段缺失或与实际不符不算完整。 |
| AC-92 验收清理 | 已实现 | TC-journey-03 | `tests/acceptance/TC-journey-03.rs::journey_rounds_are_repeatable_and_leave_no_host_residue`（验收/集成） | 清理产物、恢复原值、下一轮可重复；跨轮污染不算通过。 |
| AC-94 缺陷报告单测 | 明确不在本期 | — | —（无单测，见证据说明） | 属协作流程、无产品测试入口；验收 README 与 TC-journey-03 已声明不在用例内。 |
| AC-111 契约用例执行取证 | 已实现 | TC-tech-05 | `tests/acceptance/TC-tech-05.rs::ci_log_evidences_execution_pass_count_and_zero_ignored`（验收/集成）<br>`tests/acceptance/TC-tech-01.rs::tech_family_targets_are_visible_in_default_build_metadata`（验收/集成） | 有默认执行入口并可取实际执行与通过计数；任一目标缺席/失败/忽略即不通过。 |
| AC-112 测试装置判别力 | 已实现 | TC-tech-07 | `tests/acceptance/TC-tech-07.rs::fallback_branches_reject_constant_pass`（验收/集成）<br>`tests/acceptance/TC-tech-08.rs::undeterminable_branches_reject_constant_skip`（验收/集成） | 副本单点折叠判定分支后同一入口新增失败并指向被折叠分支。 |

