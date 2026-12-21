/*
 * Include after the kernel probes. The trace driver supplies the PID
 * filter and the host page and stack sizes. Finch sets the guard on
 * the allocating thread, immediately after mmap. Retirement may happen
 * on another worker, so match releases in aggregate by reservation size.
 *
 * Reuse the same thread-local slots. Clearing one after every syscall
 * can exhaust DTrace's dynamic variable pool during a large burst.
 */
syscall::mmap:entry /FIXTURE/ {
    self->length = arg1;
}
syscall::mmap:return
/FIXTURE && (self->length == ROOT_BYTES || self->length == GROWTH_BYTES)/
{
    self->base = arg0;
    @regions["mmap", self->length] = count();
}
syscall::mprotect:entry
/FIXTURE && arg0 == self->base && arg1 == GUARD_BYTES && arg2 == 0/
{
    @regions["mprotect", arg1] = count();
    self->base = 1;
}
syscall::munmap:entry
/FIXTURE && (arg1 == ROOT_BYTES || arg1 == GROWTH_BYTES)/
{
    @regions["munmap", arg1] = count();
}
syscall::mmap:return,syscall::munmap:return,syscall::mprotect:return
/FIXTURE && errno != 0/
{
    @errors["failures"] = count();
}
dtrace:::END {
    printa("calls stack:%s-%d %@d\n", @regions);
    printa("calls stack:%s %@d\n", @errors);
}
