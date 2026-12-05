//! Assembler text: `assemble` must never panic, and a verified chunk must
//! survive `disassemble` → `assemble`.
#![no_main]

use byteflow::{assemble, disassemble, verify};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(chunk) = assemble(text) else {
        return;
    };
    if verify(&chunk).is_err() {
        return;
    }
    let listing = disassemble(&chunk);
    match assemble(&listing) {
        Ok(again) => assert_eq!(chunk, again, "disasm/asm round trip changed the chunk"),
        Err(e) => panic!("disassembly of a verified chunk does not assemble: {e}\n{listing}"),
    }
});
