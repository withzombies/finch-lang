//! Methods looked up by the declaration ID of an opaque standard library type.

use finch_abi::symbols::*;

use super::builtin::{
    Owner, arg, bytes, declare, duration, func, handle, in_flight, io_result, limit, named,
    plain_enum, signature, stream,
};
use crate::collect::SemaContext;
use crate::hir::Implicit;
use crate::ids::WellKnown;
use crate::ty::{IntKind, Ty};

impl SemaContext {
    pub(super) fn seed_handle_methods(&mut self) {
        self.seed_sync_methods();
        self.seed_scalar_methods();
        self.seed_stream_methods();
        self.seed_io_methods();
    }

    fn seed_sync_methods(&mut self) {
        let state = self.type_parameter("State", &[]);
        let error = self.type_parameter("E", &[WellKnown::Send]);
        declare! { self, Owner::Method(WellKnown::Scope);
            ScopeSpawnMethod "spawn"(
                arg("work", func([], Ty::Void)).retained().at_most_once()
                    .on_child_task("`scope.spawn` runs on a child task"),
            ) -> Ty::Void,
                spawns("Scope.spawn", "`scope.spawn` starts a child task");
            ScopeServeMethod "serve"(
                arg("service", handle(WellKnown::Service, [state.ty()])),
                arg("makeState", func([], Ty::result(state.ty(), error.ty())))
                    .retained().at_most_once()
                    .on_child_task("`scope.serve` runs the service factory on the owner task"),
            ) -> Ty::result(
                Ty::Void,
                Ty::well_known_enum(WellKnown::StartupError, vec![error.ty()]),
            ),
                stays([state.ty()], "the owner task makes the state and keeps it"),
                generic([state, error]),
                spawns(
                    "Scope.serve",
                    "`scope.serve` starts a service owner task and waits for readiness",
                ),
                also_parks();
        }

        let state = self.opaque_parameter(WellKnown::Service, "State");
        let reply = self.type_parameter("R", &[WellKnown::Send]);
        declare! { self, Owner::Method(WellKnown::Service);
            ServiceCallMethod "call"(
                arg("work", func([state.ty()], reply.ty())).retained().at_most_once()
                    .on_child_task("`Service.call` submits closure to the owner task"),
            ) -> Ty::result(reply.ty(), plain_enum(WellKnown::ServiceError)),
                stays([state.ty()], "only the owner task sees the state"),
                generic([reply]),
                parks("Service.call", "`Service.call` waits for mailbox capacity and reply");
        }

        declare! { self, Owner::Method(WellKnown::Atomic);
            AtomicReadMethod "read"() -> Ty::int(), runtime(RT_ATOMIC_READ), exit_safe();
            AtomicAddMethod "add"(arg("delta", Ty::int())) -> Ty::int(),
                runtime(RT_ATOMIC_ADD), exit_safe();
            AtomicFetchAddMethod "fetchAdd"(arg("delta", Ty::int())) -> Ty::int(),
                runtime(RT_ATOMIC_FETCH_ADD), exit_safe();
        }

        let value = self.opaque_parameter(WellKnown::Mutex, "T");
        let reply = self.type_parameter("R", &[]);
        let locks = "acquiring a `Mutex` can park";
        declare! { self, Owner::Method(WellKnown::Mutex);
            MutexReadMethod "read"() -> value.ty(), parks("Mutex.lock", locks);
            MutexUpdateMethod "update"(
                arg("transform", func([value.ty()], value.ty())).at_most_once(),
            ) -> value.ty(), parks("Mutex.lock", locks);
            MutexWithLockMethod "withLock"(
                arg("body", func([value.ty()], Ty::tuple([value.ty(), reply.ty()])))
                    .at_most_once(),
            ) -> reply.ty(), generic([reply]), parks("Mutex.lock", locks);
        }

        let work = self.type_parameter("T", &[]);
        let tried = self.type_parameter("T", &[]);
        let timed = self.type_parameter("T", &[]);
        declare! { self, Owner::Method(WellKnown::Semaphore);
            SemaphoreAcquireMethod "acquire"() -> Ty::Void, runtime(RT_SEMAPHORE_ACQUIRE),
                parks("Semaphore.acquire", "`Semaphore.acquire` can park waiting for a permit");
            SemaphoreTryAcquireMethod "tryAcquire"() -> plain_enum(WellKnown::PermitAttempt),
                exit_safe();
            SemaphoreReleaseMethod "release"() -> Ty::Void,
                runtime(RT_SEMAPHORE_RELEASE), exit_safe();
            SemaphoreWithPermitMethod "withPermit"(
                arg("work", func([], work.ty())).at_most_once(),
            ) -> work.ty(),
                generic([work]),
                parks("Semaphore.withPermit", "`Semaphore.withPermit` can park acquiring a permit");
            SemaphoreWithPermitWithinMethod "withPermit"(
                named("waitingAtMost", duration()),
                arg("work", func([], timed.ty())).at_most_once(),
            ) -> Ty::optional(timed.ty()),
                generic([timed]),
                parks("Semaphore.withPermit", "`Semaphore.withPermit` can park acquiring a permit");
            SemaphoreTryWithPermitMethod "tryWithPermit"(
                arg("work", func([], tried.ty())).at_most_once(),
            ) -> Ty::optional(tried.ty()), generic([tried]);
        }

        // A cancelled token stays cancelled: there is no `reset()`.
        declare! { self, Owner::Method(WellKnown::Cancellation);
            CancellationCancelMethod "cancel"() -> Ty::Void,
                runtime(RT_CANCELLATION_CANCEL), exit_safe();
            CancellationIsCancelledMethod "isCancelled"() -> Ty::Bool,
                runtime(RT_CANCELLATION_IS_CANCELLED), exit_safe();
        }
    }

    fn seed_scalar_methods(&mut self) {
        let value = self.type_parameter("T", &[WellKnown::Hashable]);
        declare! { self, Owner::Method(WellKnown::Hasher);
            HasherCombineMethod "combine"(arg("value", value.ty())) -> Ty::Void, generic([value]);
            HasherFinishMethod "finish"() -> Ty::int();
        }

        let scalar = || handle(WellKnown::UnicodeScalar, []);
        declare! { self, Owner::Method(WellKnown::Utf8View);
            Utf8ViewToArrayMethod "toArray"() -> Ty::array(Ty::u8());
        }
        declare! { self, Owner::Method(WellKnown::Utf16View);
            Utf16ViewToArrayMethod "toArray"() -> Ty::array(Ty::Int(IntKind::UInt16));
        }
        declare! { self, Owner::Method(WellKnown::Utf32View);
            Utf32ViewToArrayMethod "toArray"() -> Ty::array(Ty::Int(IntKind::UInt32));
        }
        declare! { self, Owner::Method(WellKnown::ScalarView);
            ScalarViewToArrayMethod "toArray"() -> Ty::array(scalar());
        }
        declare! { self, Owner::Static(WellKnown::UnicodeScalar);
            UnicodeScalarFromIntMethod "fromInt"(arg("value", Ty::int())) -> Ty::optional(scalar());
        }
        declare! { self, Owner::Method(WellKnown::UnicodeScalar);
            UnicodeScalarValueMethod "value"() -> Ty::int();
        }
        declare! { self, Owner::Method(WellKnown::Pool);
            PoolLimitMethod "limit"() -> Ty::int(), runtime(RT_POOL_LIMIT), exit_safe();
        }
    }

    fn seed_stream_methods(&mut self) {
        let item = self.opaque_parameter(WellKnown::Feeder, "T");
        let waits = "a `Feeder` can wait for `dedupBy:` and the comparison of its keys";
        declare! { self, Owner::Method(WellKnown::Feeder);
            FeederPushMethod "push"(arg("item", item.ty())) -> Ty::Bool,
                runtime(RT_FEEDER_PUSH), parks("Feeder.push", waits);
            FeederPushAllMethod "pushAll"(arg("items", Ty::array(item.ty()))) -> Ty::Void,
                runtime(RT_FEEDER_PUSH_ALL), parks("Feeder.pushAll", waits);
            FeederCloseMethod "close"() -> Ty::Void, runtime(RT_FEEDER_CLOSE), exit_safe();
        }

        // The counts never enumerate or compute a successor endpoint.
        use WellKnown::{Comparable, Send, Sequence};
        for (owner, contains, count, walk) in [
            (
                WellKnown::Range,
                WellKnown::RangeContainsMethod,
                WellKnown::RangeExactCountMethod,
                WellKnown::RangeStreamMethod,
            ),
            (
                WellKnown::ClosedRange,
                WellKnown::ClosedRangeContainsMethod,
                WellKnown::ClosedRangeExactCountMethod,
                WellKnown::ClosedRangeStreamMethod,
            ),
        ] {
            let item = self.opaque_parameter(owner, "T").ty();
            let range = handle(owner, [item.clone()]);
            let value = vec![arg("value", item.clone())];
            for row in [
                signature(contains.def_id(), "contains", value, Ty::Bool)
                    .bound(item.clone(), Comparable)
                    .implicit(Implicit::CompareItem),
                signature(
                    count.def_id(),
                    "exactCount",
                    vec![],
                    Ty::optional(Ty::int()),
                )
                .bound(range.clone(), Sequence),
                signature(walk.def_id(), "stream", vec![], stream(item)).bound(range, Sequence),
            ] {
                self.register_builtin(Owner::Method(owner), row.exit_safe());
            }
        }

        let item = self.opaque_parameter(WellKnown::Stream, "T");
        let mapped = self.type_parameter("U", &[]);
        let par_mapped = self.type_parameter("U", &[Send]);
        let ordered = self.type_parameter("U", &[Send]);
        let stage = "concurrent stream stage spawns child tasks";
        declare! { self, Owner::Method(WellKnown::Stream);
            StreamBufferMethod "buffer"(named("capacity", Ty::int())) -> stream(item.ty()),
                runtime(RT_STREAM_BUFFER), bound(item.ty(), Send), spawns("Stream", stage);
            StreamLatestMethod "latest"() -> stream(item.ty()), runtime(RT_STREAM_LATEST),
                bound(item.ty(), Send), spawns("Stream", stage);
            StreamMapMethod "map"(
                arg("transform", func([item.ty()], mapped.ty())).retained(),
            ) -> stream(mapped.ty()), runtime(RT_STREAM_MAP), generic([mapped]);
            StreamFilterMethod "filter"(
                arg("predicate", func([item.ty()], Ty::Bool)).retained(),
            ) -> stream(item.ty()), runtime(RT_STREAM_FILTER);
            StreamParMapMethod "parMap"(
                limit(),
                in_flight(),
                arg("transform", func([item.ty()], par_mapped.ty())).retained().on_child_task(
                    "`Stream.parMap` runs transform concurrently across worker tasks",
                ),
            ) -> stream(par_mapped.ty()), runtime(RT_STREAM_PAR_MAP),
                generic([par_mapped]), bound(item.ty(), Send), spawns("Stream", stage);
            StreamParMapOrderedMethod "parMapOrdered"(
                limit(),
                in_flight(),
                arg("transform", func([item.ty()], ordered.ty())).retained().on_child_task(
                    "`Stream.parMapOrdered` runs transform concurrently across worker tasks",
                ),
            ) -> stream(ordered.ty()), runtime(RT_STREAM_PAR_MAP),
                generic([ordered]), bound(item.ty(), Send), spawns("Stream", stage);
        }

        // These need a `Stream<Result<Ok, E>>`.
        let [mapped, ok, error] = ["U", "Ok", "E"].map(|name| self.type_parameter(name, &[]));
        let fallible = |ok: Ty| stream(Ty::result(ok, error.ty()));
        let receiver = fallible(ok.ty());
        let result = fallible(mapped.ty());
        declare! { self, Owner::Method(WellKnown::Stream);
            StreamTryMapMethod "tryMap"(
                arg("transform", func([ok.ty()], Ty::result(mapped.ty(), error.ty()))).retained(),
            ) -> result, runtime(RT_STREAM_MAP), generic([mapped, ok, error]), receiver(receiver);
        }
        for (id, name) in [
            (WellKnown::StreamTryParMapMethod, "tryParMap"),
            (WellKnown::StreamTryParMapOrderedMethod, "tryParMapOrdered"),
        ] {
            let [mapped, ok, error] =
                ["U", "Ok", "E"].map(|name| self.type_parameter(name, &[Send]));
            let trace = format!("`Stream.{name}` runs transform concurrently across worker tasks");
            let next = Ty::result(mapped.ty(), error.ty());
            let transform = arg("transform", func([ok.ty()], next.clone()))
                .retained()
                .on_child_task(&trace);
            let receiver = stream(Ty::result(ok.ty(), error.ty()));
            let params = vec![limit(), in_flight(), transform];
            self.register_builtin(
                Owner::Method(WellKnown::Stream),
                signature(id.def_id(), name, params, stream(next))
                    .runtime(RT_STREAM_PAR_MAP)
                    .generic([mapped, ok, error])
                    .receiver(receiver)
                    .spawns("Stream", stage),
            );
        }

        let total = self.type_parameter("Acc", &[Send]);
        let step = |name: &str, ty: Ty| {
            named(name, ty).retained().on_child_task(
                "`Stream.parReduce` runs reduction closure concurrently across worker tasks",
            )
        };
        declare! { self, Owner::Method(WellKnown::Stream);
            StreamParReduceMethod "parReduce"(
                limit(),
                step("identity", func([], total.ty())),
                step("fold", func([total.ty(), item.ty()], total.ty())),
                step("merge", func([total.ty(), total.ty()], total.ty())),
            ) -> total.ty(), runtime(RT_STREAM_PAR_REDUCE),
                generic([total]), bound(item.ty(), Send), spawns("Stream", stage);
            // The consumer fills these batches itself.
            StreamBatchedMethod "batched"(named("size", Ty::int()))
                -> stream(Ty::array(item.ty())), runtime(RT_STREAM_BATCHED),
                parks("Stream.batched", "`Stream.batched` may wait for its source");
            // A producer task fills these, so that a timer can end the wait.
            StreamBatchedTimedMethod "batched"(
                named("size", Ty::int()),
                named("flushAfter", duration()),
            ) -> stream(Ty::array(item.ty())), runtime(RT_STREAM_BATCHED),
                bound(item.ty(), Send), spawns("Stream", stage), also_parks();
            StreamStreamMethod "stream"() -> stream(item.ty()), exit_safe();
            StreamParEachMethod "parEach"(
                limit(),
                arg("body", func([item.ty()], Ty::Void))
                    .on_child_task("`Stream.parEach` runs body concurrently across worker tasks"),
            ) -> Ty::Void,
                runtime(RT_STREAM_PAR_EACH), bound(item.ty(), Send), spawns("Stream", stage);
            StreamToArrayMethod "toArray"() -> Ty::array(item.ty()),
                runtime(RT_STREAM_TO_ARRAY),
                parks("Stream.toArray", "`Stream.toArray` may wait for its source");
        }
    }

    fn seed_io_methods(&mut self) {
        let socket = || handle(WellKnown::Socket, []);
        let waits = "socket I/O can suspend the task";
        declare! { self, Owner::Static(WellKnown::Socket);
            SocketConnectHostMethod "connect"(
                named("host", Ty::String),
                named("port", Ty::int()),
                named("timeout", duration()),
            ) -> io_result(socket()),
                runtime(RT_FINCH_SOCKET_CONNECT_HOST), parks("Socket.io", waits);
        }
        declare! { self, Owner::Method(WellKnown::Socket);
            SocketPeerEndpointMethod "peerEndpoint"() -> io_result(Ty::String),
                runtime(RT_FINCH_SOCKET_PEER_ENDPOINT), parks("Socket.io", waits);
        }
        declare! { self, Owner::Static(WellKnown::Socket);
            SocketConnectMethod "connect"(arg("address", Ty::String)) -> io_result(socket()),
                runtime(RT_FINCH_SOCKET_CONNECT), parks("Socket.io", waits);
        }
        declare! { self, Owner::Method(WellKnown::Socket);
            SocketReadMethod "read"(named("maxBytes", Ty::int())) -> io_result(bytes()),
                runtime(RT_FINCH_SOCKET_READ), parks("Socket.io", waits);
            SocketReadByteMethod "readByte"() -> io_result(Ty::int()),
                runtime(RT_FINCH_SOCKET_READ_BYTE), parks("Socket.io", waits);
            SocketReadLineMethod "readLine"() -> io_result(Ty::String),
                runtime(RT_FINCH_SOCKET_READ_LINE), parks("Socket.io", waits);
            SocketWriteAllMethod "writeAll"(arg("text", Ty::String)) -> io_result(Ty::Void),
                runtime(RT_FINCH_SOCKET_WRITE_ALL), parks("Socket.io", waits);
            SocketWriteBytesMethod "writeBytes"(arg("bytes", bytes())) -> io_result(Ty::Void),
                runtime(RT_FINCH_SOCKET_WRITE_BYTES), parks("Socket.io", waits);
            SocketFinishMethod "finish"() -> io_result(Ty::Void),
                runtime(RT_FINCH_SOCKET_FINISH), parks("Socket.io", waits);
            SocketIsQuietMethod "isQuiet"() -> Ty::Bool,
                runtime(RT_FINCH_SOCKET_IS_QUIET), exit_safe();
            SocketUnconfirmedBytesMethod "unconfirmedBytes"() -> Ty::int(),
                runtime(RT_FINCH_SOCKET_UNCONFIRMED), exit_safe();
            SocketCloseMethod "close"() -> Ty::Void, runtime(RT_FINCH_SOCKET_CLOSE), exit_safe();
            SocketResetMethod "reset"() -> Ty::Void, runtime(RT_FINCH_SOCKET_RESET), exit_safe();
        }

        declare! { self, Owner::Static(WellKnown::Listener);
            ListenerBindMethod "bind"(arg("address", Ty::String))
                -> io_result(handle(WellKnown::Listener, [])),
                runtime(RT_FINCH_LISTENER_BIND), parks("Socket.io", waits);
        }
        declare! { self, Owner::Method(WellKnown::Listener);
            ListenerAcceptMethod "accept"() -> io_result(socket()),
                runtime(RT_FINCH_LISTENER_ACCEPT), parks("Socket.io", waits);
            ListenerLocalPortMethod "localPort"() -> Ty::int(),
                runtime(RT_FINCH_LISTENER_LOCAL_PORT), exit_safe();
            ListenerConnectionsMethod "connections"() -> stream(socket());
            ListenerCloseMethod "close"() -> Ty::Void,
                runtime(RT_FINCH_LISTENER_CLOSE), exit_safe();
        }

        let file = || handle(WellKnown::File, []);
        let waits = "file I/O can suspend the task";
        declare! { self, Owner::Static(WellKnown::File);
            FileOpenMethod "open"(arg("path", Ty::String)) -> io_result(file()),
                runtime(RT_FINCH_FILE_OPEN), parks("File.io", waits);
            FileOpenReadOnlyMethod "openReadOnly"(arg("path", Ty::String)) -> io_result(file()),
                runtime(RT_FINCH_FILE_OPEN_READ_ONLY), parks("File.io", waits);
        }
        declare! { self, Owner::Method(WellKnown::File);
            FileReadLineMethod "readLine"() -> io_result(Ty::String),
                runtime(RT_FINCH_FILE_READ_LINE), parks("File.io", waits);
            FileReadAllMethod "readAll"() -> io_result(Ty::String),
                runtime(RT_FINCH_FILE_READ_ALL), parks("File.io", waits);
            FileWriteAllMethod "writeAll"(arg("text", Ty::String)) -> io_result(Ty::Void),
                runtime(RT_FINCH_FILE_WRITE_ALL), parks("File.io", waits);
            FileWriteBytesMethod "writeBytes"(arg("bytes", bytes())) -> io_result(Ty::Void),
                runtime(RT_FINCH_FILE_WRITE_BYTES), parks("File.io", waits);
            FileReaderMethod "reader"() -> io_result(handle(WellKnown::Reader, [])),
                runtime(RT_FINCH_FILE_READER), parks("File.io", waits);
            FileReaderAtMethod "reader"(named("at", Ty::int()))
                -> io_result(handle(WellKnown::Reader, [])),
                runtime(RT_FINCH_FILE_READER_AT), parks("File.io", waits);
            FileSizeMethod "size"() -> io_result(Ty::int()),
                runtime(RT_FINCH_FILE_SIZE), parks("File.io", waits);
            FileCloseMethod "close"() -> Ty::Void, runtime(RT_FINCH_FILE_CLOSE), exit_safe();
        }
        declare! { self, Owner::Method(WellKnown::Reader);
            ReaderReadLineMethod "readLine"() -> io_result(Ty::String),
                runtime(RT_FINCH_READER_READ_LINE), parks("File.io", waits);
            ReaderReadBytesMethod "readBytes"(named("maxBytes", Ty::int())) -> io_result(bytes()),
                runtime(RT_FINCH_READER_READ_BYTES), parks("File.io", waits);
        }
    }
}
