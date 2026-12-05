//! Untrusted `.bf` bytes: decode and verify must never panic, and anything
//! the verifier accepts must survive an encode → decode round trip intact.
#![no_main]

use byteflow::{decode_with, encode, verify, TrustLevel};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = byteflow::decode_with(data, TrustLevel::Trusted);
    let Ok(chunk) = decode_with(data, TrustLevel::Untrusted) else {
        return;
    };
    if verify(&chunk).is_err() {
        return;
    }
    let bytes = encode(&chunk);
    let again = match decode_with(&bytes, TrustLevel::Untrusted) {
        Ok(c) => c,
        Err(e) => panic!("re-decoding an encoded verified chunk failed: {e}"),
    };
    assert_eq!(chunk, again, "encode/decode round trip changed the chunk");
    if let Err(e) = verify(&again) {
        panic!("verified chunk no longer verifies after round trip: {e}");
    }
});
