#!/usr/bin/env bash
# Build a seed corpus from the built-in demo modules (`byteflow help` lists them).
set -euo pipefail
cd "$(dirname "$0")/.."

# BYTEFLOW_BIN=path/to/byteflow reuses a built CLI instead of `cargo run`.
bf() {
  if [ -n "${BYTEFLOW_BIN:-}" ]; then "$BYTEFLOW_BIN" "$@"
  else cargo run --quiet --locked --bin byteflow -- "$@"; fi
}

for t in decode_verify sandbox_execute asm_roundtrip wire_frame; do
  mkdir -p "fuzz/corpus/$t"
done

# The demo names sit between "demo <name>" and "pack <demo>" in the help text.
demos=$(bf help 2>&1 | awk '/demo +<name>/ { f = 1; sub(/.*<name>/, ""); print; next }
                            /pack +<demo>/ { f = 0 }
                            f { print }')
[ -n "$demos" ] || { echo "seed.sh: no demos found in 'byteflow help'" >&2; exit 1; }

n=0
for demo in $demos; do
  out="fuzz/corpus/decode_verify/${demo}.bf"
  bf pack "$demo" "$out" >/dev/null
  cp "$out" fuzz/corpus/sandbox_execute/
  bf disasm "$out" > "fuzz/corpus/asm_roundtrip/${demo}.s"
  n=$((n + 1))
done
echo "seeded $n demo modules"
