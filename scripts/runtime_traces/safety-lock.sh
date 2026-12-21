# Sourced by both safety entry points from the repository root.
# flock stays with the open file description after the helper exits.
if [[ "$OSTYPE" == darwin* ]]; then
    exec 9>>"$(python3 -I scripts/runtime_traces/host_lock.py path)"
    python3 -I scripts/runtime_traces/host_lock.py share <&9
fi
