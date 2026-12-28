//! Typed runtime declarations visible inside trusted standard library modules.

use finch_abi::symbols::*;

use super::builtin::{
    Owner, arg, bytes, declare, func, handle, io_result, labeled, named, scope, signature, stream,
};
use super::prelude::Sharing;
use crate::collect::SemaContext;
use crate::hir::{ExitEffectSummary, ExitViolationKind, ExitViolationReason, Vis};
use crate::ids::{ModuleId, WellKnown};
use crate::ty::{IntKind, Ty};

/// Declares in the given module what only the source of one standard module
/// can name.
type PrivateSeed = fn(&mut SemaContext, ModuleId);

/// The private declarations that the source of one standard module sees.
/// `io` has two more, listed in [`SemaContext::seed_private_declarations`].
const PRIVATE_SEEDS: &[(ModuleId, PrivateSeed)] = &[
    (ModuleId::STD_FS, SemaContext::seed_shared_file),
    (ModuleId::STD_JSON, SemaContext::seed_json_error_place),
    (ModuleId::STD_CODEC, SemaContext::seed_decode_error_place),
    (ModuleId::STD_PROCESS, SemaContext::seed_signal_registration),
    (ModuleId::STD_TASKS, SemaContext::seed_scoped_slots),
    (ModuleId::STD_TESTING, SemaContext::seed_test_cleanup),
    (ModuleId::STD_RANGES, SemaContext::seed_range_positions),
    (ModuleId::STD_ITER, SemaContext::seed_pull_stream_factory),
];

impl SemaContext {
    /// Give the toolchain source `module` of the standard modules `owners`
    /// the declarations that only this source can name.
    pub(super) fn seed_private_declarations(&mut self, owners: &[ModuleId], module: ModuleId) {
        // These two go to files that are source of `io` and of nothing
        // else. The rows below also reach a directory that modules share.
        // `io` has its own directory, so the rules agree today.
        if owners == [ModuleId::STD_IO] {
            self.seed_udp_operations(module);
            self.seed_shared_file_operations(module);
        }
        for &(owner, seed) in PRIVATE_SEEDS {
            let is_source = self
                .modules
                .get(&module)
                .is_some_and(|scope| scope.is_toolchain_source_of(owner));
            if is_source {
                seed(self, module);
            }
        }
        if module.raw() >= ModuleId::FIRST_USER && !owners.is_empty() {
            self.seed_runtime_builtins(owners, module);
        }
    }

    /// The trusted io module defines the public surface in Finch. Only its
    /// own source can see the primitive operations and the raw endpoint pair.
    /// Each has the name of the runtime function that it calls.
    fn seed_udp_operations(&mut self, module: ModuleId) {
        let id = WellKnown::UdpSocket;
        self.seed_opaque(
            id,
            module,
            "UdpSocket",
            Vis::Pub,
            &[],
            Sharing::Shared,
            true,
        );
        let socket = || handle(id, []);
        let receiver = || arg("socket", socket());
        let data = || arg("bytes", bytes());
        let endpoint = || arg("endpoint", Ty::String);
        let side = || arg("side", Ty::int());
        let refused = "UDP I/O is not permitted during cleanup";
        declare! { self, Owner::Private(module);
            UdpBind RT_FINCH_UDP_BIND(endpoint()) -> io_result(socket()), suspends(refused);
            UdpConnect RT_FINCH_UDP_CONNECT(endpoint()) -> io_result(socket()), suspends(refused);
            UdpLocal RT_FINCH_UDP_LOCAL(receiver()) -> io_result(Ty::String), suspends(refused);
            UdpPeer RT_FINCH_UDP_PEER(receiver()) -> io_result(Ty::String), suspends(refused);
            UdpSend RT_FINCH_UDP_SEND(receiver(), data()) -> io_result(Ty::Void), suspends(refused);
            UdpSendTo RT_FINCH_UDP_SEND_TO(receiver(), data(), endpoint())
                -> io_result(Ty::Void), suspends(refused);
            UdpReceive RT_FINCH_UDP_RECEIVE(receiver(), arg("limit", Ty::int()))
                -> io_result(Ty::tuple([bytes(), Ty::String])),
                suspends(refused);
            UdpReceiveMany RT_FINCH_UDP_RECEIVE_MANY(receiver(), arg("limit", Ty::int()))
                -> io_result(Ty::tuple([Ty::array(bytes()), Ty::array(Ty::String)])),
                suspends(refused);
            UdpSetBuffer RT_FINCH_UDP_SET_BUFFER(receiver(), side(), arg("bytes", Ty::int()))
                -> io_result(Ty::int()), suspends(refused);
            UdpBuffer RT_FINCH_UDP_BUFFER(receiver(), side()) -> io_result(Ty::int()),
                suspends(refused);
            UdpDropped RT_FINCH_UDP_DROPPED(receiver()) -> io_result(Ty::int()), suspends(refused);
            UdpClose RT_FINCH_UDP_CLOSE(receiver()) -> Ty::Void, exit_safe();
            ListenerLocalEndpoint RT_FINCH_LISTENER_LOCAL_ENDPOINT(
                arg("listener", handle(WellKnown::Listener, []))
            ) -> io_result(Ty::String), exit_safe();
        }
    }

    /// A `SharedFile` is the open file behind a `File`. Only operations that
    /// leave its position alone exist for it, so several tasks can use it.
    /// `fs` owns the type and opens files.
    fn seed_shared_file(&mut self, module: ModuleId) {
        let id = WellKnown::SharedFile;
        self.seed_opaque(
            id,
            module,
            "SharedFile",
            Vis::Pub,
            &[],
            Sharing::Shared,
            true,
        );
        let shared = || handle(id, []);
        let refused = "file I/O can suspend the task";
        declare! { self, Owner::Private(module);
            SharedFileOpen RT_FINCH_FILE_OPEN_READ_ONLY(arg("path", Ty::String))
                -> io_result(shared()), suspends(refused);
            SharedFileFromInput RT_FINCH_FILE_FROM_INPUT(arg("input", Ty::int()))
                -> io_result(shared());
            SharedFileMetadata RT_FINCH_FILE_METADATA(arg("file", shared()))
                -> io_result(Ty::array(Ty::u8())), suspends(refused);
        }
    }

    /// `io` reads it.
    fn seed_shared_file_operations(&mut self, module: ModuleId) {
        let receiver = || arg("file", handle(WellKnown::SharedFile, []));
        let refused = "file I/O can suspend the task";
        declare! { self, Owner::Private(module);
            SharedFileReader RT_FINCH_FILE_READER_AT(receiver(), arg("offset", Ty::int()))
                -> io_result(handle(WellKnown::Reader, [])),
                suspends(refused);
            SharedFileSize RT_FINCH_FILE_SIZE(receiver()) -> io_result(Ty::int()),
                suspends(refused);
        }
    }

    fn seed_signal_registration(&mut self, module: ModuleId) {
        declare! { self, Owner::Private(module);
            SignalRegister "registerSignalCancel"(
                arg("mask", Ty::int()),
                arg("token", handle(WellKnown::Cancellation, [])),
            ) -> Ty::int(), runtime(RT_SIGNAL_REGISTER);
        }
    }

    /// The path in an error as text. `json.finch` offers it as
    /// `JsonError.path()`.
    fn seed_json_error_place(&mut self, module: ModuleId) {
        let error = Ty::well_known_enum(WellKnown::JsonError, vec![]);
        declare! { self, Owner::Private(module);
            JsonErrorPlace "errorPlace"(arg("error", error)) -> Ty::String;
        }
    }

    /// The number that an error keeps on its way out of a decoder, or 0, and
    /// the same error with another number. `codec.ErrorPaths` keeps a path
    /// for each number that it hands out.
    fn seed_decode_error_place(&mut self, module: ModuleId) {
        let error = || Ty::well_known_enum(WellKnown::DecodeError, vec![]);
        declare! { self, Owner::Private(module);
            DecodeErrorPlace "placeOf"(arg("error", error())) -> Ty::Int(IntKind::UInt32);
            DecodeErrorPlaced "placed"(
                arg("error", error()),
                labeled("at", "place", Ty::Int(IntKind::UInt32)),
            ) -> error();
        }
    }

    /// `ranges` walks every integer type through `Int` positions in the
    /// same order. The callers require a range that is a `Sequence`.
    fn seed_range_positions(&mut self, module: ModuleId) {
        let from = self.type_parameter("T", &[]);
        let to = self.type_parameter("T", &[]);
        declare! { self, Owner::Private(module);
            RangePosition "position"(arg("value", from.ty())) -> Ty::int(),
                generic([from]), exit_safe();
            RangeValue "valueAt"(arg("position", Ty::int())) -> to.ty(),
                generic([to]), exit_safe();
        }
    }

    /// A scoped task key has exactly one payload type. The trusted tasks
    /// implementation never exposes these key-based operations to callers.
    fn seed_scoped_slots(&mut self, module: ModuleId) {
        let bound = self.type_parameter("T", &[WellKnown::Send]);
        let read = self.type_parameter("T", &[WellKnown::Send]);
        declare! { self, Owner::Private(module);
            TaskScopedBind "bindScopedValue"(arg("key", Ty::int()), arg("value", bound.ty()))
                -> Ty::int(), runtime(RT_TASK_BIND), generic([bound]);
            TaskScopedRead "readScopedValue"(arg("key", Ty::int()), arg("value", read.ty()))
                -> read.ty(), runtime(RT_TASK_READ), generic([read]);
        }
    }

    /// `testing.afterwards` gives its action to the running case.
    fn seed_test_cleanup(&mut self, module: ModuleId) {
        declare! { self, Owner::Private(module);
            TestAfterwards "runAfterTest"(
                arg("action", func([], Ty::Void)).retained().at_most_once()
                    .on_child_task("`testing.afterwards` runs its action on another task"),
            ) -> Ty::Void,
                spawns("testing.afterwards", "`testing.afterwards` starts a task later");
        }
    }

    /// Expose the scoped factory only to the verified iterator library.
    /// Both callbacks use normal closure ABI and their precise generic types.
    fn seed_pull_stream_factory(&mut self, module: ModuleId) {
        let cursor = self.type_parameter("C", &[WellKnown::Cursor]);
        let item = self.type_parameter("T", &[]);
        declare! { self, Owner::Private(module);
            StreamFromPull "makePullStream"(
                arg("open", func([scope()], cursor.ty())).retained(),
                arg("next", func([cursor.ty()], Ty::optional(item.ty()))).retained(),
            ) -> stream(item.ty()),
                runtime(RT_STREAM_FROM_PULL), generic([cursor, item]), exit_safe();
        }
    }

    fn seed_private_runtime_intrinsic(
        &mut self,
        module_id: ModuleId,
        decl: &finch_abi::builtins::Builtin,
    ) {
        use finch_abi::builtins::Effects;
        let def_id = self.def_gen.next_id();
        let name = decl.symbol;
        self.runtime_builtins.insert(def_id, decl.id);
        let params = decl
            .params
            .iter()
            .enumerate()
            .map(|(index, param)| {
                let ty = runtime_type(&param.ty);
                match param.label {
                    Some(label) => named(label, ty),
                    None => arg(&format!("arg{index}"), ty),
                }
            })
            .collect();
        let mut summary = ExitEffectSummary::default();
        match decl.effects {
            Effects::Pure | Effects::Cleanup => summary.audited_safe = true,
            Effects::Suspend => {
                summary.can_park = true;
                summary.reasons.push(ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: format!("runtime operation `{name}` may suspend"),
                    call_chain: Vec::new(),
                });
            }
            Effects::Allocate | Effects::Blocking | Effects::Wait | Effects::Release => {
                let blocks = decl.effects != Effects::Allocate;
                summary.can_block = blocks;
                summary.unbounded_work = !blocks;
                summary.reasons.push(ExitViolationReason {
                    kind: if blocks {
                        ExitViolationKind::BlocksWorker
                    } else {
                        ExitViolationKind::UnboundedLoop
                    },
                    detail: if blocks {
                        format!("runtime operation `{name}` may block")
                    } else {
                        format!("runtime operation `{name}` may allocate or perform unbounded work")
                    },
                    call_chain: Vec::new(),
                });
            }
        }
        self.register_builtin(
            Owner::Private(module_id),
            signature(def_id, name, params, runtime_type(&decl.result)).effects(summary),
        );
    }

    pub(super) fn seed_runtime_builtins(
        &mut self,
        source_modules: &[ModuleId],
        target_mid: ModuleId,
    ) {
        let modules: Vec<_> = source_modules
            .iter()
            .filter_map(|&id| {
                crate::module_loader::embedded_stdlib_sources(id).map(|(module, _)| module)
            })
            .collect();
        for decl in finch_abi::builtins::ALL {
            if decl.lowering.is_declared()
                && modules.iter().any(|module| decl.modules.contains(module))
            {
                self.seed_private_runtime_intrinsic(target_mid, decl);
            }
        }
    }
}

/// Attach a runtime operation to the public function that the source of a
/// standard module declares with the same name, labels and types.
pub(in crate::collect) fn attach_source_builtins(
    ctx: &mut SemaContext,
    loaded: &crate::module_loader::LoadedPackage,
) {
    // A source-backed optimization is attached only after the ordinary
    // declaration and its labels have been resolved in the trusted module.
    for (&mid, module) in &loaded.modules {
        let &[source] = module.trusted_toolchain.as_slice() else {
            continue;
        };
        let Some((owner, _)) = crate::module_loader::embedded_stdlib_sources(source) else {
            continue;
        };
        for decl in finch_abi::builtins::ALL {
            if decl.lowering.is_declared() || !decl.modules.contains(&owner) {
                continue;
            }
            let Some(ids) = ctx.modules[&mid].funcs_by_base.get(decl.symbol) else {
                continue;
            };
            for &id in ids {
                let sig = &ctx.funcs[&id];
                if sig.has_body
                    && sig.vis.is_pub()
                    && !sig.is_external_ffi
                    && sig.generics.is_empty()
                    && sig.ret_ty == runtime_type(&decl.result)
                    && sig.params.len() == decl.params.len()
                    && sig.params.iter().zip(decl.params).all(|(p, expected)| {
                        p.ext_label.as_deref() == expected.label
                            && p.ty == runtime_type(&expected.ty)
                            && !p.is_variadic
                            && !p.is_sending
                    })
                {
                    ctx.runtime_builtins.insert(id, decl.id);
                }
            }
        }
    }
}

fn runtime_type(ty: &finch_abi::builtins::Type) -> Ty {
    use finch_abi::builtins::Type;
    match ty {
        Type::Bool => Ty::Bool,
        Type::Int => Ty::int(),
        Type::UInt => Ty::Int(IntKind::UInt),
        Type::Float64 => Ty::Float64,
        Type::Bytes | Type::ExclusiveBytes => Ty::array(Ty::Int(IntKind::UInt8)),
        Type::Utf16Units => Ty::array(Ty::Int(IntKind::UInt16)),
        Type::Utf32Units => Ty::array(Ty::Int(IntKind::UInt32)),
        Type::Scalars => Ty::array(Ty::well_known_opaque(WellKnown::UnicodeScalar, vec![])),
        Type::Text => Ty::String,
        Type::Optional(inner) => Ty::optional(runtime_type(inner)),
        Type::Fallible(inner) => Ty::result(runtime_type(inner), Ty::int()),
        Type::Tuple(fields) => Ty::tuple(fields.iter().map(runtime_type)),
    }
}
