dtrace:::BEGIN { printf("attached\n"); }
pid$target:libsystem_kernel.dylib:*:entry { @calls[probefunc] = count(); }
dtrace:::END { printa("calls %s %@d\n", @calls); }
