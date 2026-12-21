/* Attach to a paused, unprivileged launcher. Count only after it starts
 * the Finch workload. Include the subprocesses created by this workload.
 * Child counts are a breakdown of the totals, never add them twice. */
dtrace:::BEGIN { printf("attached\n"); }
proc:::exec-success /ppid == $target/ {
    fixture = pid;
    @starts["exec"] = count();
}
syscall:::entry /fixture && (pid == fixture || progenyof(fixture))/ {
    @calls[probefunc] = count();
}
mach_trap:::entry /fixture && (pid == fixture || progenyof(fixture))/ {
    @mach[probefunc] = count();
}
syscall:::entry /fixture && pid != fixture && progenyof(fixture)/ {
    @children[probefunc] = count();
}
syscall::kevent:entry /fixture && pid == fixture/ {
    @queue[arg2 == 0 ? "wait" : "change"] = count();
}
dtrace:::END {
    printa("calls fixture:%s %@d\n", @starts);
    printa("calls %s %@d\n", @calls);
    printa("calls child:%s %@d\n", @children);
    printa("calls mach:%s %@d\n", @mach);
    printa("calls kevent:%s %@d\n", @queue);
}
