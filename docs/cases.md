# The Python tests' cases and where each is in Rust

Every case of `inbound-bridge/test_bridge.py` and `outbound-bridge/test_bridge.py`. A Rust case that names both programs
runs against the Python one too when `CMLR_PYTHON` is set.

## Inbound

| Python case | Rust case |
|---|---|
| `DeliverOneTest.test_clean_delivery_is_ok_and_not_tempfail` | `inbound.rs::i15_stored` |
| `DeliverOneTest.test_lhlo_failure_is_always_temporary` | `inbound.rs::i08_to_i21_each_step_of_the_transaction` |
| `DeliverOneTest.test_4xx_is_temporary_and_5xx_is_permanent` | `inbound.rs::i08_to_i21_each_step_of_the_transaction` |
| `DeliverOneTest.test_connection_is_always_closed` | `inbound.rs::i08_to_i21_each_step_of_the_transaction` |
| `HttpBehaviourTest.test_success_is_200` | `inbound.rs::i15_stored` |
| `HttpBehaviourTest.test_temporary_failure_is_421_so_the_caller_retries` | `inbound.rs::i08_to_i21_each_step_of_the_transaction` |
| `HttpBehaviourTest.test_hard_refusal_is_550_so_the_caller_does_not_retry` | `inbound.rs::i08_to_i21_each_step_of_the_transaction` |
| `HttpBehaviourTest.test_one_lmtp_transaction_per_recipient` | `inbound.rs::i22_to_i24_several_recipients` |
| `HttpBehaviourTest.test_partial_success_reports_success` | `inbound.rs::i22_to_i24_several_recipients` |
| `HttpBehaviourTest.test_unauthorized_request_closes_the_connection` | `inbound.rs::an_answer_without_reading_the_body_closes_the_connection` |
| `HttpBehaviourTest.test_missing_recipients_closes_the_connection` | `inbound.rs::an_answer_without_reading_the_body_closes_the_connection` |
| `HttpBehaviourTest.test_bad_content_length_closes_the_connection` | `inbound.rs::an_answer_without_reading_the_body_closes_the_connection` |
| `HttpBehaviourTest.test_forbidden_client_closes_the_connection` | `inbound.rs::an_answer_without_reading_the_body_closes_the_connection` |
| `HttpBehaviourTest.test_wrong_bearer_is_rejected` | `inbound.rs::i02_to_i06_requests_that_are_refused` |
| `HttpBehaviourTest.test_missing_bearer_is_rejected` | `inbound.rs::i02_to_i06_requests_that_are_refused` |
| `HttpBehaviourTest.test_missing_recipients_is_a_client_error` | `inbound.rs::i02_to_i06_requests_that_are_refused` |
| `HttpBehaviourTest.test_oversized_body_is_refused` | `inbound.rs::i02_to_i06_requests_that_are_refused` |
| `HttpBehaviourTest.test_delivered_log_hides_the_local_part_shows_the_domain` | `inbound.rs::i15_stored` |
| `HttpBehaviourTest.test_tempfail_log_hides_the_local_part_shows_the_domain` | `inbound.rs::i08_to_i21_each_step_of_the_transaction` |
| `HttpBehaviourTest.test_refusal_log_hides_the_local_part_shows_the_domain` | `inbound.rs::i08_to_i21_each_step_of_the_transaction` |
| `HttpBehaviourTest.test_delivery_exception_is_temporary_never_a_drop` | `inbound.rs::i08_nothing_listens` |
| `PauseSwitchTest.test_paused_true_refuses_every_delivery` | `inbound.rs::i04_paused` |
| `PauseSwitchTest.test_switch_is_case_and_whitespace_tolerant` | `inbound.rs::i04_paused` |
| `PauseSwitchTest.test_paused_false_delivers` | `inbound.rs::i04_paused` |
| `PauseSwitchTest.test_switch_is_read_on_every_request` | `inbound.rs::the_switch_is_read_on_every_request` |
| `PauseSwitchTest.test_missing_switch_fails_closed` | `inbound.rs::i04_paused` |
| `PauseSwitchTest.test_unreadable_switch_fails_closed` | `inbound.rs::i04_paused` |
| `PauseSwitchTest.test_empty_or_garbled_switch_fails_closed` | `inbound.rs::i04_paused` |
| `PauseSwitchTest.test_unset_switch_is_the_old_behaviour` | `inbound.rs::i15_stored` |
| `PauseSwitchTest.test_paused_log_hides_the_local_part_shows_the_domain` | `inbound.rs::i04_paused` |
| `PauseSwitchTest.test_authentication_comes_before_the_pause` | `inbound.rs::authentication_comes_before_the_pause` |
| `BackSignalTest.test_the_signal_is_a_post_with_the_shared_secret_as_the_bearer` | `inbound.rs::i28_the_back_signal` |
| `BackSignalTest.test_the_signal_names_its_client` | `inbound.rs::i28_the_back_signal` |
| `BackSignalTest.test_unset_url_sends_nothing` | `inbound.rs::i15_stored` |
| `BackSignalTest.test_no_secret_or_a_non_http_url_sends_nothing` | `inbound.rs::no_secret_or_a_non_http_url_sends_nothing` |
| `BackSignalTest.test_a_refusal_is_retried_a_bounded_number_of_times_and_never_raises` | `inbound.rs::i28_a_refused_or_unreachable_back_signal` |
| `BackSignalTest.test_an_unreachable_worker_never_raises` | `inbound.rs::i28_a_refused_or_unreachable_back_signal` |
| `BackSignalTest.test_turning_the_pause_switch_off_signals_once_and_turning_it_on_does_not` | `inbound.rs::i28_the_back_signal` |
| `BackSignalTest.test_a_garbled_switch_is_paused_and_does_not_signal` | `inbound.rs::i28_the_back_signal` |
| `BackSignalTest.test_a_configmap_style_link_swap_signals` | `inbound.rs::a_configmap_style_link_swap_signals` |
| `BackSignalTest.test_no_pause_file_means_no_watcher` | not applicable: asks the Python function for its thread; a bridge without a switch is every other case |
| `BackSignalTest.test_a_missing_directory_leaves_the_watcher_off_without_raising` | `inbound.rs::a_missing_switch_directory_pauses_and_does_not_stop_the_start` |
| `StartSignalTest.test_start_signals_with_the_shared_secret` | `inbound.rs::i28_the_back_signal` |
| `StartSignalTest.test_start_while_running_signals_and_while_paused_waits_for_the_switch` | `inbound.rs::starting_with_the_switch_off_signals`, `inbound.rs::i28_the_back_signal` |
| `CloudflareAuthTagTest.test_edge_verdict_becomes_one_header_on_top` | `inbound.rs::the_message_reaches_the_mail_server_unchanged_but_for_the_verdict` |
| `CloudflareAuthTagTest.test_sender_supplied_headers_are_dropped_and_never_trusted` | `inbound.rs::the_message_reaches_the_mail_server_unchanged_but_for_the_verdict` |
| `CloudflareAuthTagTest.test_verdict_below_the_second_received_does_not_count` | `inbound.rs::the_message_reaches_the_mail_server_unchanged_but_for_the_verdict` |
| `CloudflareAuthTagTest.test_message_without_headers_passes_unchanged` | `inbound.rs::the_message_reaches_the_mail_server_unchanged_but_for_the_verdict` |
| `FailClosedTest.test_no_secret_and_no_opt_in_refuses_to_start` | `inbound.rs::i01_an_open_endpoint_does_not_start` |
| `RedactTest.test_domain_is_lowercased_and_the_local_part_dropped` | `redact.rs::domain_is_lowercased_and_the_local_part_dropped` |
| `RedactTest.test_no_at_sign_is_question_mark` | `redact.rs::no_at_sign_is_question_mark` |
| `RedactTest.test_list_is_a_count_and_sorted_unique_domains` | `redact.rs::list_is_a_count_and_sorted_unique_domains` |
| `RedactTest.test_embedded_addresses_in_free_text_are_redacted` | `redact.rs::embedded_addresses_in_free_text_are_redacted` |
| `RedactTest.test_a_non_ascii_local_part_goes_whole` | `redact.rs::a_non_ascii_local_part_goes_whole` |
| `SigtermTest.test_sigterm_ends_the_program_cleanly` | `inbound.rs::i27_sigterm_during_a_delivery` |

## Outbound

| Python case | Rust case |
|---|---|
| `AccessControlTest.test_empty_allow_list_means_loopback_only` | `outbound/config.rs::empty_allow_list_means_loopback_only` |
| `AccessControlTest.test_whitespace_only_allow_list_also_means_loopback` | `outbound/config.rs::whitespace_only_allow_list_also_means_loopback` |
| `AccessControlTest.test_bare_address_becomes_a_host_route` | `outbound/config.rs::bare_address_becomes_a_host_route` |
| `AccessControlTest.test_cidr_and_mixed_families_parse` | `outbound/config.rs::cidr_and_mixed_families_parse` |
| `AccessControlTest.test_default_nets_admit_loopback_and_refuse_the_internet` | `outbound/config.rs::default_nets_admit_loopback_and_refuse_the_internet` |
| `AccessControlTest.test_unparseable_or_absent_address_is_refused` | `outbound/config.rs::unparseable_or_absent_address_is_refused` |
| `SafeDefaultsTest.test_listen_host_defaults_to_loopback` | `outbound/config.rs::listen_host_defaults_to_loopback` |
| `ChainTest.test_unknown_relay_name_is_a_hard_failure` | `outbound.rs::o21_o22_a_chain_that_cannot_work_does_not_start` |
| `ChainTest.test_chain_includes_only_relays_with_a_key` | `cases_bodies.rs::chain_includes_only_relays_with_a_key` |
| `ChainTest.test_explicit_order_is_honoured` | `cases_bodies.rs::explicit_order_is_honoured` |
| `DeliveryTest.test_stops_at_the_first_relay_that_accepts` | `outbound.rs::o08_to_o11_answers_of_the_first_provider` |
| `DeliveryTest.test_falls_over_to_the_next_relay_on_failure` | `outbound.rs::o08_to_o11_answers_of_the_first_provider` |
| `DeliveryTest.test_a_raising_relay_is_a_failure_not_a_crash` | `outbound.rs::o14_to_o19_the_connection_fails` |
| `DeliveryTest.test_total_failure_defers_rather_than_bouncing` | `outbound.rs::o20_every_provider_fails` |
| `DeliveryTest.test_empty_chain_defers_rather_than_dropping` | not applicable: calls the handler with no provider; a running bridge without one does not start (o21_o22) |
| `DeliveryTest.test_disallowed_client_is_refused_at_data_too` | not applicable: calls the DATA handler past MAIL, which a client cannot; the second check is in smtp.rs, the first is o01 |
| `LogRedactionTest.test_delivered_log_hides_the_local_part_shows_the_domains` | `cases_bodies.rs::delivered_log_hides_the_local_part_shows_the_domains` |
| `LogRedactionTest.test_relay_failure_log_hides_the_local_part_shows_the_domain` | `cases_bodies.rs::relay_failure_log_hides_the_local_part_shows_the_domain` |
| `LogRedactionTest.test_all_relays_failed_log_hides_the_local_part_shows_the_domain` | `cases_bodies.rs::all_relays_failed_log_hides_the_local_part_shows_the_domain` |
| `RedactTest.test_domain_is_lowercased_and_the_local_part_dropped` | `redact.rs::domain_is_lowercased_and_the_local_part_dropped` |
| `RedactTest.test_no_at_sign_is_question_mark` | `redact.rs::no_at_sign_is_question_mark` |
| `RedactTest.test_list_is_a_count_and_sorted_unique_domains` | `redact.rs::list_is_a_count_and_sorted_unique_domains` |
| `RedactTest.test_embedded_addresses_in_free_text_are_redacted` | `redact.rs::embedded_addresses_in_free_text_are_redacted` |
| `RedactTest.test_a_non_ascii_local_part_goes_whole` | `redact.rs::a_non_ascii_local_part_goes_whole` |
| `ParseTest.test_addresses_are_extracted_with_names` | `cases_parse.rs::addresses_are_extracted_with_names` |
| `ParseTest.test_empty_header_yields_no_addresses` | `cases_parse.rs::empty_header_yields_no_addresses` |
| `ParseTest.test_message_parses_into_sender_and_recipients` | `cases_parse.rs::message_parses_into_sender_and_recipients` |
| `ParseTest.test_envelope_recipients_win_over_header_recipients` | `cases_parse.rs::envelope_recipients_win_over_header_recipients` |
| `ParseTest.test_duplicate_envelope_recipients_are_collapsed` | `cases_parse.rs::duplicate_envelope_recipients_are_collapsed` |
| `ThreadingTest.test_parse_keeps_the_threading_headers` | `cases_parse.rs::parse_keeps_the_threading_headers` |
| `ThreadingTest.test_a_new_message_has_no_threading` | `cases_parse.rs::a_new_message_has_no_threading`, `cases_bodies.rs::a_new_message_has_no_threading` |
| `ThreadingTest.test_resend_passes_headers` | `cases_bodies.rs::resend_passes_headers` |
| `ThreadingTest.test_mailersend_uses_its_dedicated_fields` | `cases_bodies.rs::mailersend_uses_its_dedicated_fields` |
| `ThreadingTest.test_mailersend_leaves_out_ids_outside_its_character_set` | `cases_bodies.rs::mailersend_leaves_out_ids_outside_its_character_set` |
| `ThreadingTest.test_smtp2go_passes_custom_headers_next_to_reply_to` | `cases_bodies.rs::smtp2go_passes_custom_headers_next_to_reply_to` |
| `ThreadingTest.test_smtp2go_asks_for_a_definite_answer` | `cases_bodies.rs::smtp2go_asks_for_a_definite_answer` |
| `ThreadingTest.test_postmark_passes_headers_and_keeps_our_message_id` | `cases_bodies.rs::postmark_passes_headers_and_keeps_our_message_id` |
| `ThreadingTest.test_brevo_sends_no_standard_headers` | `cases_bodies.rs::brevo_sends_no_standard_headers` |
| `VisibilityTest.test_two_hidden_at_one_domain` | `cases_parse.rs::two_hidden_at_one_domain` |
| `VisibilityTest.test_mixed_and_without_regard_to_case` | `cases_parse.rs::mixed_and_without_regard_to_case` |
| `VisibilityTest.test_only_cc_in_this_envelope_is_the_to` | `cases_parse.rs::only_cc_in_this_envelope_is_the_to` |
| `VisibilityTest.test_only_one_hidden_is_the_to` | `cases_parse.rs::only_one_hidden_is_the_to` |
| `VisibilityTest.test_a_forward_has_its_recipient_in_no_header` | `cases_parse.rs::a_forward_has_its_recipient_in_no_header` |
| `VisibilityTest.test_the_sender_among_the_hidden_is_named_once` | `cases_parse.rs::the_sender_among_the_hidden_is_named_once` |
| `VisibilityTest.test_a_display_name_containing_an_address_shows_nobody` | `cases_parse.rs::a_display_name_containing_an_address_shows_nobody` |
| `VisibilityTest.test_a_folded_header` | `cases_parse.rs::a_folded_header` |
| `VisibilityTest.test_several_to_headers` | `cases_parse.rs::several_to_headers` |
| `VisibilityTest.test_every_provider_gets_its_own_field_names` | `cases_bodies.rs::every_provider_gets_its_own_field_names` |
| `CalendarTest.test_parse_finds_the_calendar_part_with_its_method` | `cases_parse.rs::parse_finds_the_calendar_part_with_its_method` |
| `CalendarTest.test_parse_keeps_the_ics_attachment_and_the_inline_image_apart` | `cases_parse.rs::parse_keeps_the_ics_attachment_and_the_inline_image_apart` |
| `CalendarTest.test_method_falls_back_to_the_icalendar_property` | `cases_parse.rs::method_falls_back_to_the_icalendar_property` |
| `CalendarTest.test_invitations_keep_their_method_too` | `cases_parse.rs::invitations_keep_their_method_too` |
| `CalendarTest.test_a_top_level_inline_calendar_part_is_not_an_attachment` | `cases_parse.rs::a_top_level_inline_calendar_part_is_not_an_attachment` |
| `CalendarTest.test_plain_mail_has_no_calendar_or_inline_parts` | `cases_parse.rs::plain_mail_has_no_calendar_or_inline_parts` |
| `CalendarTest.test_resend_sends_the_calendar_part_with_its_content_type` | `cases_bodies.rs::resend_sends_the_calendar_part_with_its_content_type` |
| `CalendarTest.test_smtp2go_sends_the_calendar_mimetype_and_cid_inlines` | `cases_bodies.rs::smtp2go_sends_the_calendar_mimetype_and_cid_inlines` |
| `CalendarTest.test_postmark_sends_the_calendar_part_inline` | `cases_bodies.rs::postmark_sends_the_calendar_part_inline` |
| `CalendarTest.test_mailersend_sends_inline_images_but_cannot_carry_the_method` | `cases_bodies.rs::mailersend_sends_inline_images_but_cannot_carry_the_method` |
| `CalendarTest.test_brevo_keeps_only_the_ics_attachment` | `cases_bodies.rs::brevo_keeps_only_the_ics_attachment` |
| `SigtermTest.test_sigterm_ends_the_program_cleanly` | `stop.rs::an_idle_bridge_ends_with_0_on_either_signal` |
| `SigtermTest.test_sigterm_while_the_listener_starts_ends_the_program_cleanly` | `stop.rs::a_signal_that_is_there_at_the_start_ends_it_before_it_listens` |
| `SigtermTest.test_port_taken_exits_nonzero` | `stop.rs::a_taken_port_ends_it_without_saying_it_listens` |
| `SigtermTest.test_silent_open_connection_at_stop` | `stop.rs::connections_without_a_whole_message_are_cut` |
| `SigtermTest.test_sigterm_before_smtp_command_loop_ends_cleanly` | `stop.rs::connections_without_a_whole_message_are_cut` |
| `SigtermTest.test_stop_during_data_finishes_delivery_and_replies_250` | `stop.rs::the_mail_in_hand_is_delivered_and_answered` |
| `SigtermTest.test_stop_during_data_slower_than_limit_cuts_without_250` | `stop.rs::a_call_longer_than_the_limit_is_cut_without_an_answer` |
| `SigtermTest.test_second_signal_ends_at_once` | `stop.rs::a_second_signal_ends_it_at_once` |
| `SigtermTest.test_shutdown_timeout_exceeds_http_timeout_and_is_configurable` | `outbound/config.rs::shutdown_timeout_exceeds_http_timeout`, `stop.rs::a_call_longer_than_the_limit_is_cut_without_an_answer` |
| `SigtermTest.test_shutdown_deadline_bounds_hung_teardown` | `stop.rs::a_call_longer_than_the_limit_is_cut_without_an_answer` |
| `SigtermTest.test_stop_during_dns_starts_no_provider_call_and_defers` | `stop.rs::a_stop_while_still_connecting_sends_nothing` |
| `SigtermTest.test_stop_during_nat64_dns_starts_no_provider_call_and_defers` | not tested: a resolver is asked on port 53, which a test cannot serve; relay.rs checks for the stop after the lookup |
| `SigtermTest.test_stop_during_failover_starts_no_next_provider_call_and_defers` | `stop.rs::a_failure_after_the_stop_asks_no_further_provider` |
| `SigtermTest.test_no_private_aiosmtpd_or_asyncio_hooks` | not applicable: about the Python source |
| `SigtermTest.test_signal_during_imports_ends_cleanly` | `stop.rs::a_signal_that_is_there_at_the_start_ends_it_before_it_listens` |
| `SigtermTest.test_stop_during_parse_starts_no_provider_call_and_defers` | not tested: needs the reader held from inside; smtp.rs checks for the stop after reading |
| `SigtermTest.test_stop_during_httpx_dns_starts_no_provider_call_and_defers` | `stop.rs::a_stop_while_still_connecting_sends_nothing` |
| `SigtermTest.test_a_slow_answer_body_does_not_send_the_mail_again` | `stop.rs::an_answer_that_comes_slowly_does_not_send_the_mail_again` |
| `SigtermTest.test_socket_accepted_just_before_close_ends_cleanly` | not applicable: a race inside asyncio; open connections at a stop are connections_without_a_whole_message_are_cut |
| `SigtermTest.test_a_stdout_that_is_full_from_the_start_does_not_outlive_a_stop` | `stop.rs::a_full_log_pipe_holds_up_no_stop` |
| `SigtermTest.test_full_stdout_pipe_still_arms_deadline_and_second_signal` | `stop.rs::a_full_log_pipe_holds_up_no_stop` |
| `SigtermTest.test_stalled_getaddrinfo_bounded_at_interpreter_exit` | not tested: needs name lookup replaced inside the process; the lookup runs on a thread the exit does not wait for |
