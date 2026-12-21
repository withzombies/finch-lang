/*
 * Replay just the first 3 ms Rust timer in this Finch fixture. The
 * reactor must be free to deliver while its caller is still registering.
 * Only this process's first short-timer return pauses, once for 12 ms.
 */
dtrace:::BEGIN { printf("attached\n"); }

pid$target::rt_rust_timer_after:entry
/arg0 == 3000000 && !chosen/
{
    chosen = 1;
    key = arg1;
    waiting = 1;
    self->registration = 1;
}

pid$target::*finch_runtime*request*dispatch*:entry
/waiting && arg0 == key/
{
    self->matchkey = 1;
}

pid$target::*finch_runtime*request*dispatch*:return
/self->matchkey/
{
    @events["completed"] = sum(1);
    completed = 1;
    self->matchkey = 0;
}

pid$target::rt_rust_timer_after:return
/self->registration/
{
    chill(12000000);
    @events["delayed"] = sum(1);
    @events["before-return"] = sum(completed);
    waiting = 0;
    self->registration = 0;
}

dtrace:::END { printa("calls %s %@d\n", @events); }
