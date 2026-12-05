//! The properties the `fuzz/` targets assert, checked on every built-in
//! sample so a regression shows up in `cargo test`, not only under libFuzzer.
//! If one of these fails, the fuzz target would report a false crash too.

use byteflow::samples;
use byteflow::{assemble, decode_with, disassemble, encode, verify, Chunk, TrustLevel};

fn all_samples() -> Vec<(&'static str, Chunk)> {
    vec![
        ("add_forty_two", samples::add_forty_two()),
        ("ping_pong", samples::ping_pong()),
        ("atomic_request_reply", samples::atomic_request_reply()),
        ("selective_receive", samples::selective_receive()),
        (
            "selective_receive_timeout",
            samples::selective_receive_timeout(),
        ),
        (
            "selective_receive_after",
            samples::selective_receive_after(),
        ),
        ("process_alive", samples::process_alive()),
        ("process_dict", samples::process_dict()),
        ("receive_match_eq", samples::receive_match_eq()),
        ("exit_signal", samples::exit_signal()),
        ("supervised_tree", samples::supervised_tree()),
        ("receive_match_kind", samples::receive_match_kind()),
        ("ask_reply", samples::ask_reply()),
        ("ask_timeout_expires", samples::ask_timeout_expires()),
        ("ask_target_exits", samples::ask_target_exits()),
        ("server_loop", samples::server_loop()),
        ("named_service", samples::named_service()),
        ("atomic_actors", samples::atomic_actors()),
        ("cap_in_payload", samples::cap_in_payload()),
        ("cap_in_list", samples::cap_in_list()),
        ("forged_sender_send", samples::forged_sender_send()),
        ("forged_sender_ask", samples::forged_sender_ask()),
        ("monitor_down", samples::monitor_down()),
        ("waiting_send", samples::waiting_send()),
        ("boom", samples::boom()),
    ]
}

/// `fuzz_targets/decode_verify.rs`: verified chunks survive encode → decode.
#[test]
fn encode_decode_round_trips_every_sample() {
    for (name, chunk) in all_samples() {
        if verify(&chunk).is_err() {
            continue;
        }
        let bytes = encode(&chunk);
        let trust = if decode_with(&bytes, TrustLevel::Untrusted).is_ok() {
            TrustLevel::Untrusted
        } else {
            TrustLevel::Trusted
        };
        let again =
            decode_with(&bytes, trust).unwrap_or_else(|e| panic!("{name}: re-decode failed: {e}"));
        assert_eq!(chunk, again, "{name}: encode/decode changed the chunk");
    }
}

/// `fuzz_targets/asm_roundtrip.rs`: verified chunks survive disasm → asm.
#[test]
fn disassemble_assemble_round_trips_every_sample() {
    for (name, chunk) in all_samples() {
        if verify(&chunk).is_err() {
            continue;
        }
        let listing = disassemble(&chunk);
        let again = assemble(&listing)
            .unwrap_or_else(|e| panic!("{name}: listing does not assemble: {e}\n{listing}"));
        assert_eq!(
            chunk, again,
            "{name}: disasm/asm changed the chunk\n{listing}"
        );
    }
}
