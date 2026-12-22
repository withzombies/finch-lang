//! Module-qualified functions and their task and cleanup effects.

use super::{
    HirGenericParam, ModuleId, Owner, SemaContext, Ty, WellKnown, arg, declare, func, handle,
    named, plain_enum, projection, signature, stream,
};

impl SemaContext {
    pub(super) fn seed_stdlib_module_functions(&mut self) {
        self.seed_task_functions();
        self.seed_lock_functions();
        self.seed_json_functions();
        for &(_, std_mid) in crate::module_loader::STDLIB_MODULES {
            self.seed_runtime_builtins(&[std_mid], std_mid);
        }
        self.seed_stream_functions();
    }

    fn seed_task_functions(&mut self) {
        let [timed, timed_error] = ["T", "E"].map(|name| self.type_parameter(name, &[]));
        let [stopped, stopped_error] = ["T", "E"].map(|name| self.type_parameter(name, &[]));
        let raced = self.type_parameter("T", &[WellKnown::Send]);
        let limited = self.type_parameter("R", &[]);
        let pooled = self.type_parameter("R", &[]);
        let wraps = |ok: &HirGenericParam, wrapper: WellKnown, error: &HirGenericParam| {
            Ty::result(ok.ty(), Ty::well_known_enum(wrapper, vec![error.ty()]))
        };
        let competitor = |name: &str| {
            arg(name, func([], raced.ty()))
                .retained()
                .at_most_once()
                .on_child_task("`tasks.parRace` runs competitor on a child task")
        };
        // The body of `withPool` runs on the calling task.
        let pool = "`tasks.withPool` configures a concurrent worker pool scope";
        declare! { self, Owner::Free(ModuleId::STD_TASKS);
            TasksWithTimeout "withTimeout"(
                named("milliseconds", Ty::int()),
                arg("work", func([], Ty::result(timed.ty(), timed_error.ty()))).at_most_once(),
            ) -> wraps(&timed, WellKnown::TimeoutError, &timed_error),
                stays([timed.ty(), timed_error.ty()], "the work runs on the calling task"),
                generic([timed, timed_error]),
                parks("tasks.withTimeout", "`tasks.withTimeout` waits on a timer"),
                also_spawns();
            TasksWithCancellation "withCancellation"(
                arg("stop", handle(WellKnown::Cancellation, [])),
                arg("body", func([], Ty::result(stopped.ty(), stopped_error.ty()))).at_most_once(),
            ) -> wraps(&stopped, WellKnown::CancellationError, &stopped_error),
                generic([stopped, stopped_error]);
            TasksParRace "parRace"(competitor("first"), competitor("second")) -> raced.ty(),
                generic([raced]),
                spawns("tasks.parRace", "`tasks.parRace` spawns competing child tasks"),
                also_parks();
            TasksSleep "sleep"(named("milliseconds", Ty::int())) -> Ty::Void,
                parks("tasks.sleep", "`tasks.sleep` suspends the task");
            TasksYieldNow "yieldNow"() -> Ty::Void,
                parks("tasks.yieldNow", "`tasks.yieldNow` yields the current task");
            TasksWithPoolLimit "withPool"(
                named("limit", Ty::int()),
                arg("body", func([], limited.ty())).at_most_once(),
            ) -> limited.ty(),
                stays([limited.ty()], "the body runs on the calling task"),
                generic([limited]),
                spawns("tasks.withPool", pool);
            TasksWithPoolHandle "withPool"(
                arg("pool", handle(WellKnown::Pool, [])),
                arg("body", func([], pooled.ty())).at_most_once(),
            ) -> pooled.ty(),
                stays([pooled.ty()], "the body runs on the calling task"),
                generic([pooled]),
                spawns("tasks.withPool", pool);
        }
    }

    /// `sync.withLocks` accepts 2 to 10 mutexes.
    fn seed_lock_functions(&mut self) {
        use WellKnown::*;
        let names = [
            ("A", "a"),
            ("B", "b"),
            ("C", "c"),
            ("D", "d"),
            ("E", "e"),
            ("F", "f"),
            ("G", "g"),
            ("H", "h"),
            ("I", "i"),
            ("J", "j"),
        ];
        let ids = [
            SyncWithLocks2,
            SyncWithLocks3,
            SyncWithLocks4,
            SyncWithLocks5,
            SyncWithLocks6,
            SyncWithLocks7,
            SyncWithLocks8,
            SyncWithLocks9,
            SyncWithLocks10,
        ];
        for (id, arity) in ids.into_iter().zip(2..) {
            let mut generics = Vec::new();
            let mut values = Vec::new();
            let mut params = Vec::new();
            for (ty, name) in names.into_iter().take(arity) {
                let value = self.type_parameter(ty, &[Send]);
                params.push(arg(name, handle(Mutex, [value.ty()])));
                values.push(value.ty());
                generics.push(value);
            }
            let reply = self.type_parameter("R", &[]);
            let result = Ty::tuple([Ty::tuple(values.clone()), reply.ty()]);
            params.push(arg("work", Ty::func(values, result)).at_most_once());
            let result = reply.ty();
            generics.push(reply);
            self.register_builtin(
                Owner::Free(ModuleId::STD_SYNC),
                signature(id.def_id(), "withLocks", params, result)
                    .generic(generics)
                    .parks(
                        "sync.withLocks",
                        "`sync.withLocks` can park acquiring mutexes",
                    ),
            );
        }
    }

    fn seed_json_functions(&mut self) {
        let decoded = |ok: Ty| Ty::result(ok, plain_enum(WellKnown::JsonError));
        let text = || arg("text", Ty::String);
        let value = self.type_parameter("T", &[WellKnown::Encode]);
        let strict = self.type_parameter("T", &[WellKnown::Decode]);
        let lenient = self.type_parameter("T", &[WellKnown::Decode]);
        // Both forms of `decode` use the same witness. Only the final check for
        // unread record fields depends on the optional call-site policy.
        declare! { self, Owner::Free(ModuleId::STD_JSON);
            JsonEncode "encode"(arg("value", value.ty())) -> decoded(Ty::String), generic([value]);
            JsonDecode "decode"(text()) -> decoded(strict.ty()), generic([strict]);
            JsonDecodeIgnoringUnknownKeys "decode"(text(), named("ignoringUnknownKeys", Ty::Bool))
                -> decoded(lenient.ty()), generic([lenient]);
            JsonDecodeInt "decodeInt"(text()) -> decoded(Ty::int());
            JsonQuote "quote"(text()) -> Ty::String;
        }
    }

    fn seed_stream_functions(&mut self) {
        use WellKnown::{Cursor, Feeder, Hashable, Iterable, Send};
        let module = Owner::Free(ModuleId::STD_STREAMS);
        let item_of = |source: &HirGenericParam| {
            projection(projection(source.ty(), Iterable, "Iter"), Cursor, "Item")
        };
        let pair = |a: &HirGenericParam, b: &HirGenericParam| {
            [arg("first", a.ty()), arg("second", b.ty())]
        };

        let [a, b] = ["A", "B"].map(|name| self.type_parameter(name, &[Iterable, Send]));
        let sources = self.type_parameter("S", &[Iterable, Send]);
        let [first, second] = pair(&a, &b);
        let merge = "`streams.merge` starts producer tasks";
        declare! { self, module;
            StreamsMerge "merge"(first, second) -> stream(item_of(&a)),
                equal(item_of(&a), item_of(&b)),
                bound(item_of(&a), Send),
                generic([a, b]),
                spawns("streams.merge", merge);
            StreamsMergeCollection "merge"(arg("sources", Ty::array(sources.ty())))
                -> stream(item_of(&sources)),
                bound(item_of(&sources), Send),
                generic([sources]),
                spawns("streams.merge", merge);
        }

        let [seed, output] = ["T", "U"].map(|name| self.type_parameter(name, &[Send]));
        let unique = self.type_parameter("T", &[Send]);
        let key = self.type_parameter("K", &[Hashable, Send]);
        let unique_output = self.type_parameter("U", &[Send]);
        let limit = || named("limit", Ty::int()).default_int(0);
        let in_flight = || named("maxInFlight", Ty::int()).default_int(0);
        let worker = |item: &HirGenericParam, output: &HirGenericParam| {
            let feeder = handle(Feeder, [item.ty()]);
            arg("worker", func([item.ty(), feeder], output.ty()))
                .retained()
                .on_child_task("`streams.worklist` runs worker concurrently across worker tasks")
        };
        let worklist = "`streams.worklist` spawns concurrent worker tasks";
        declare! { self, module;
            StreamsWorklist "worklist"(
                named("seeds", Ty::array(seed.ty())),
                limit(),
                in_flight(),
                worker(&seed, &output),
            ) -> stream(output.ty()),
                generic([seed, output]), spawns("streams.worklist", worklist);
            StreamsWorklistDedup "worklist"(
                named("seeds", Ty::array(unique.ty())),
                named("dedupBy", func([unique.ty()], key.ty())).retained().on_child_task(
                    "`streams.worklist` runs dedupBy concurrently across worker tasks",
                ),
                limit(),
                in_flight(),
                worker(&unique, &unique_output),
            ) -> stream(unique_output.ty()),
                generic([unique, key, unique_output]), spawns("streams.worklist", worklist);
        }

        let [a, b] = ["A", "B"].map(|name| self.type_parameter(name, &[Iterable]));
        let [first, second] = pair(&a, &b);
        declare! { self, module;
            StreamsChain "chain"(first, second) -> stream(item_of(&a)),
                equal(item_of(&a), item_of(&b)), generic([a, b]);
        }
        let [a, b] = ["A", "B"].map(|name| self.type_parameter(name, &[Iterable]));
        let [first, second] = pair(&a, &b);
        declare! { self, module;
            StreamsZip "zip"(first, second) -> stream(Ty::tuple([item_of(&a), item_of(&b)])),
                generic([a, b]);
        }
    }
}
