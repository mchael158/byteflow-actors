//! End to end: any module that passes the untrusted decoder and verifier
//! runs inside the sandbox without crashing the host. A guest may fail,
//! trap or exhaust its budget; the host must only see a `FlowOutcome`.
#![no_main]

use std::time::Duration;

use byteflow::{decode_with, verify, NativeTable, QuotaConfig, Runtime, RuntimeConfig, TrustLevel};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(chunk) = decode_with(data, TrustLevel::Untrusted) else {
        return;
    };
    if verify(&chunk).is_err() || chunk.functions.is_empty() {
        return;
    }
    let mut config = RuntimeConfig::sandbox();
    config.workers = 1;
    config.quota = QuotaConfig {
        cpu_budget: 20_000,
        mem_limit: 1 << 20,
        ..QuotaConfig::sandbox()
    };
    let Ok(rt) = Runtime::with_natives_and_config(chunk, NativeTable::empty().into(), config) else {
        return;
    };
    if let Ok(handle) = rt.spawn(0, &[]) {
        // A guest blocked in `receive` never finishes; that is fine.
        let _ = handle.join_timeout(Duration::from_millis(200));
    }
    rt.shutdown();
});
