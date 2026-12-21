dtrace:::BEGIN { printf("attached\n"); }
/* Kernel providers see other processes. Always match the test PID. */
syscall:::entry /pid == $target/ { @calls[probefunc] = count(); }
mach_trap:::entry /pid == $target/ { @mach[probefunc] = count(); }
syscall::kevent:entry /pid == $target/ {
    @queue[arg2 == 0 ? "wait" : "change"] = count();
}
dtrace:::END {
    printa("calls %s %@d\n", @calls);
    printa("calls mach:%s %@d\n", @mach);
    printa("calls kevent:%s %@d\n", @queue);
}
