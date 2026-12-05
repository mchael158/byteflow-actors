# Fuzzing

Coverage-guided fuzz targets for every path that reads untrusted input.
Requires nightly and [`cargo-fuzz`](https://github.com/rust-fuzz/cargo-fuzz)
(Linux or macOS).

| Target            | Input                         | Property                                               |
|-------------------|-------------------------------|--------------------------------------------------------|
| `decode_verify`   | `.bf` bytes                   | no panic; verified chunks round-trip through `encode`  |
| `asm_roundtrip`   | assembler text                | no panic; verified chunks round-trip through `disasm`  |
| `wire_frame`      | TCP byte stream               | no panic; frames never exceed the wire cap             |
| `sandbox_execute` | `.bf` bytes                   | any verified module runs in the sandbox without crashing the host |

```console
cargo install cargo-fuzz
cd byteflow
./fuzz/seed.sh                      # seed corpus from the built-in demos
cargo +nightly fuzz run decode_verify -- -max_total_time=300
```

A crash leaves a reproducer in `fuzz/artifacts/<target>/`. Turn it into a
regression test under `tests/` before fixing the bug, so it stays fixed.

CI runs every target for a short time on each pull request
(`.github/workflows/fuzz.yml`) and longer on a nightly schedule.
