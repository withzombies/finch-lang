#!/usr/bin/env bash
# Run the real, optimized register and stack tests on this architecture.
# Keep the decoder checks portable so each host catches changes to either ISA.
set -euo pipefail
cd "$(dirname "$0")/.."

case "$(uname -s)-$(uname -m)" in
    Darwin-arm64|Linux-aarch64|Linux-arm64) arch=arm64 ;;
    Linux-x86_64) arch=x64 ;;
    *) echo "Unsupported Finch host $(uname -sm)" >&2; exit 1 ;;
esac

cargo test --locked -p finch-rt --lib sched::asm_verify
cargo test --locked --release -p finch-rt --lib "sched::context_$arch"
cargo build --locked --release -p finch-rt
LIB_RT="${CARGO_TARGET_DIR:-target}/release/libfinch_rt.a"

# A program without traps has no trap table. One strong reference to its ends,
# in any object file of the runtime, stops such a program from linking.
if [[ "$(uname -s)" == Linux ]]; then
    TRAP_ENDS="$(nm "$LIB_RT" 2>/dev/null | grep -E ' __(start|stop)_finch_traps$' || true)"
    if [[ -z "$TRAP_ENDS" ]] || grep -qvE ' w __' <<<"$TRAP_ENDS"; then
        echo "ERROR: the ends of the trap table must be weak in ${LIB_RT}" >&2
        echo "$TRAP_ENDS" >&2
        exit 1
    fi
fi

if [[ "$arch" == x64 ]]; then
    ./scripts/verify-x64-asm.sh --self-test
    ./scripts/verify-x64-asm.sh "$LIB_RT"
elif [[ "$(uname -s)" == Darwin ]]; then
    NM_OUT="$(nm -g "$LIB_RT" 2>/dev/null || true)"
    for sym in _finch_context_switch _finch_task_trampoline _finch_call_on_stack; do
        if ! grep -q " T ${sym}$" <<<"$NM_OUT"; then
            echo "ERROR: expected global text symbol ${sym} in ${LIB_RT}" >&2
            exit 1
        fi
    done

    DISASM_OUT="$(otool -tv "$LIB_RT" 2>/dev/null || true)"
    python3 -c '
import sys
disasm = sys.stdin.read()

def section_for(sym):
    marker = f"{sym}:\n"
    idx = disasm.find(marker)
    if idx < 0:
        sys.exit(f"missing disassembly section for {sym}")
    rest = disasm[idx + len(marker):]
    lines = []
    for line in rest.splitlines():
        if line and not line[0].isdigit() and not line.startswith("\t") and line.endswith(":"):
            break
        if line.strip():
            lines.append(line.strip())
    return "\n".join(lines)

ctx = section_for("_finch_context_switch")
for expected in ("mov\tx2, sp", "str\tx2, [x0]", "stp\tx19, x20, [x0, #0x8]", "stp\td14, d15, [x0, #0x98]", "ldr\tx2, [x1]", "mov\tsp, x2", "ldp\td14, d15, [x1, #0x98]", "ret"):
    if expected not in ctx:
        sys.exit(f"_finch_context_switch missing expected instruction: {expected}")

tramp = section_for("_finch_task_trampoline")
for expected in ("mov\tx0, x20", "blr\tx19", "brk\t#0x1"):
    if expected not in tramp:
        sys.exit(f"_finch_task_trampoline missing expected instruction: {expected}")

call_stk = section_for("_finch_call_on_stack")
for expected in ("stp\tx29, x30, [sp, #-0x20]!", "str\tx19, [sp, #0x10]", "and\tx0, x0, #0xfffffffffffffff0", "blr\tx1", "ldp\tx29, x30, [sp], #0x20", "ret"):
    if expected not in call_stk:
        sys.exit(f"_finch_call_on_stack missing expected instruction: {expected}")

print("    -> otool -tv verified _finch_context_switch, _finch_task_trampoline, _finch_call_on_stack")
' <<<"$DISASM_OUT"
else
    # Linux arm64 checks the live code in the decoder tests above.
    NM_OUT="$(nm -g --defined-only "$LIB_RT" 2>/dev/null)"
    for sym in finch_context_switch finch_task_trampoline finch_call_on_stack; do
        grep -q " T ${sym}$" <<<"$NM_OUT"
    done
fi
