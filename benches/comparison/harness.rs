#![allow(dead_code)]

use std::env;
use std::fs;
use std::sync::Arc;
use std::time::Duration;

/// Time every window-mode task spends before its counted window opens.
pub const WINDOW_WARM: Duration = Duration::from_millis(300);

/// Reads the DER CA certificate named by CMP_CA; exits when it is absent.
pub fn ca() -> Vec<u8> {
    let Some(path) = env::var_os("CMP_CA") else {
        eprintln!(
            "CMP_CA is not set: every comparison client verifies the origin certificate; run pki.sh or a suite script"
        );
        std::process::exit(2)
    };
    fs::read(&path).unwrap_or_else(|error| {
        eprintln!("read CA certificate {}: {error}", path.to_string_lossy());
        std::process::exit(2)
    })
}

/// Returns the body every response must carry.
pub fn expected_body() -> Arc<[u8]> {
    match env::var_os("CMP_BODY") {
        Some(size) => (0..size
            .to_str()
            .expect("CMP_BODY is UTF-8")
            .parse::<usize>()
            .expect("CMP_BODY is a byte count"))
            .map(|i| (i % 251) as u8)
            .collect::<Vec<_>>()
            .into(),
        None => Arc::from(b"ok-10byte!".as_slice()),
    }
}

/// Hashes a body for the harness equivalence check.
pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Formats a window-mode result from each task's completions inside the window.
pub fn window_line(counts: &[u64], seconds: f64) -> String {
    let total: u64 = counts.iter().sum();
    format!(
        "WINDOW rps={:.1} tasks={} task_min={} task_max={}",
        total as f64 / seconds,
        counts.len(),
        counts.iter().min().copied().unwrap_or(0),
        counts.iter().max().copied().unwrap_or(0)
    )
}
