#![allow(
    clippy::unwrap_used,
    reason = "integration test helpers outside #[test] fns"
)]
mod core_support {
    pub mod forward;
    pub mod wait;
}
#[cfg(feature = "bench-internals")]
mod h2_support;
#[cfg(feature = "http3")]
mod h3_support;
#[cfg(feature = "html")]
mod html_pages;
mod http_support {
    pub mod httpbin_lite;
}
mod tls_support;

mod accounts_and_forms;
mod audit_regressions;
mod body_cap;
mod cfnetwork_live;
mod claim_guard;
mod combination_matrix;
mod connect_timeout;
#[cfg(feature = "bench-internals")]
mod connection_stats;
mod content_encoding;
mod contract_audit_fixes;
mod contract_proxy_and_retry;
mod contract_transport_matrix;
mod cookie_lifetime;
mod core_digest;
#[cfg(feature = "multipart")]
mod core_multipart;
mod core_retry;
mod core_streaming;
mod core_wire_fidelity;
#[cfg(feature = "html")]
mod crawl;
mod crawl_identity;
mod crawling;
mod credentials_hidden;
mod deadlines_and_lifecycle;
mod devices;
mod digest_redirects;
mod doh_and_ech;
mod echo;
mod enterprise_resilience;
mod enterprise_workloads;
mod ergonomics;
mod error_body_budget;
#[cfg(feature = "bench-internals")]
mod fingerprint_conformance;
mod forms_and_relay;
mod future_size;
mod h1_error_body;
#[cfg(feature = "bench-internals")]
mod h2_backpressure;
#[cfg(feature = "bench-internals")]
mod h2_body_cap;
#[cfg(feature = "bench-internals")]
mod h2_cancel_safety;
#[cfg(feature = "bench-internals")]
mod h2_connect_method;
#[cfg(feature = "bench-internals")]
mod h2_continuation_timeout;
#[cfg(feature = "bench-internals")]
mod h2_error_prefix;
#[cfg(all(feature = "bench-internals", feature = "websocket"))]
mod h2_extended_connect;
#[cfg(feature = "bench-internals")]
mod h2_fallback_upgrade;
#[cfg(feature = "bench-internals")]
mod h2_flow_control_e2e;
#[cfg(feature = "bench-internals")]
mod h2_flow_overflow;
#[cfg(feature = "bench-internals")]
mod h2_frame_roundtrip;
#[cfg(feature = "bench-internals")]
mod h2_hostile_server;
#[cfg(feature = "bench-internals")]
mod h2_idle_ping;
#[cfg(feature = "bench-internals")]
mod h2_informational_e2e;
#[cfg(feature = "bench-internals")]
mod h2_lanes;
#[cfg(feature = "bench-internals")]
mod h2_message_length;
#[cfg(feature = "bench-internals")]
mod h2_multiplex;
#[cfg(feature = "bench-internals")]
mod h2_output_budget;
#[cfg(feature = "bench-internals")]
mod h2_pool_stall;
#[cfg(feature = "bench-internals")]
mod h2_recv_window;
#[cfg(feature = "bench-internals")]
mod h2_refused_retry;
#[cfg(feature = "bench-internals")]
mod h2_resend;
#[cfg(feature = "bench-internals")]
mod h2_rst_flood;
#[cfg(feature = "bench-internals")]
mod h2_rst_flood_e2e;
#[cfg(feature = "bench-internals")]
mod h2_shutdown_streaming_e2e;
#[cfg(feature = "bench-internals")]
mod h2_stream_delivery;
#[cfg(feature = "bench-internals")]
mod h2_stream_lifecycle;
#[cfg(feature = "bench-internals")]
mod h2_write_batching;
mod h3_body_cap;
mod h3_error_prefix;
mod h3_request_rejected;
mod h3_stream_errors;
mod h3_stream_limit;
mod h3_timeout;
mod h3_timing;
mod host_limit_hops;
#[cfg(feature = "bench-internals")]
mod hpack_encoding;
mod http_semantics;
#[cfg(feature = "bench-internals")]
mod https_proxy;
mod identity_switch;
mod identity_table;
mod limit_settings;
mod limits_and_state;
#[cfg(all(feature = "bench-internals", feature = "http3", feature = "websocket"))]
mod live_connection_reuse;
#[cfg(all(feature = "bench-internals", feature = "http3", feature = "websocket"))]
mod live_protocols;
#[cfg(all(feature = "bench-internals", feature = "http3", feature = "websocket"))]
mod live_tcp_ttl;
mod pages_and_limits;
mod parity_builder;
#[cfg(feature = "bench-internals")]
mod pool_h1_framing;
#[cfg(feature = "bench-internals")]
mod pool_h1_injection;
#[cfg(feature = "bench-internals")]
mod pool_h1_keepalive;
#[cfg(feature = "bench-internals")]
mod pool_reconnect_storm;
mod power_surface;
mod pq_key_shares;
#[cfg(all(feature = "bench-internals", feature = "http3", feature = "websocket"))]
mod profile_and_builder_checks;
#[cfg(feature = "bench-internals")]
mod profile_builtin;
#[cfg(feature = "bench-internals")]
mod profile_validation;
mod property_invariants;
mod proxy_identity;
mod proxy_rebind;
mod proxy_rules;
#[cfg(all(feature = "bench-internals", feature = "http3", feature = "websocket"))]
mod proxy_wire_bytes;
mod public_debug;
mod public_options_matrix;
mod read_until;
mod recovery;
mod redirect_host;
mod referers_hints_and_proxies;
mod response_header_timeout;
mod responses_and_errors;
mod retry_rules;
mod retry_unsent_redirect;
mod robots;
mod run_per_core;
mod samesite_cookies;
mod send_sync;
mod server_chosen_urls;
mod session_clone;
mod session_lifecycle;
mod sessions_and_devices;
#[cfg(all(feature = "http3", feature = "bench-internals"))]
mod smoke;
mod state_files;
mod status_and_retry;
mod surface_unlocks;
mod timeouts;
#[cfg(feature = "bench-internals")]
mod tls_client_hello_order;
mod tls_features;
mod tls_floor;
#[cfg(feature = "bench-internals")]
mod tls_happy_eyeballs;
#[cfg(all(feature = "bench-internals", feature = "http3", feature = "websocket"))]
mod tls_peet;
#[cfg(feature = "bench-internals")]
mod tls_pinning_hostname;
mod tls_system_trust_live;
mod trace_unwind;
mod transport_features;
mod v030_workloads;
mod websocket_messages;
#[cfg(feature = "websocket")]
mod websocket_subprotocol;
#[cfg(feature = "bench-internals")]
mod wire_golden;
mod wire_headers;
