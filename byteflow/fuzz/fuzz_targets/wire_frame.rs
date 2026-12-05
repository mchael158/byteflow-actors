//! Bytes off a socket: the framed reader and the BFH1 frame decoder must
//! reject garbage without panicking or allocating past the cap.
#![no_main]

use byteflow::{decode_frame, read_wire_frame};
use libfuzzer_sys::fuzz_target;

/// Small cap so a forged length cannot make the fuzzer allocate gigabytes.
const MAX_WIRE: u32 = 64 * 1024;

fuzz_target!(|data: &[u8]| {
    let _ = decode_frame(data);
    let mut cursor = std::io::Cursor::new(data);
    while let Ok(frame) = read_wire_frame(&mut cursor, MAX_WIRE) {
        assert!(frame.len() <= MAX_WIRE as usize, "frame exceeds the wire cap");
        let _ = decode_frame(&frame);
    }
});
