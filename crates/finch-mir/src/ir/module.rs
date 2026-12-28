//! Top-level MIR compilation unit (`MirModule`) holding concrete nominal
//! layouts, static witness tables, and MIR functions.

use finch_abi::TypeFlags;
use finch_diagnostics::Span;
use finch_syntax::places::MarkUse;

use crate::ir::func::{LocalDecl, MirFunction};
use crate::ir::layout::{
    ClassDef, ClassKind, EnumDef, EnumShape, EnumVariantDef, FieldDef, OpaqueDef, StructDef,
    WitnessTableDef,
};
use crate::ir::place::{Operand, Place, Projection};
use crate::ir::release::VisibleReleases;
use crate::ir::term::MirCallee;
use crate::ir::types::{
    ClassId, EnumId, FuncId, LocalId, MirType, OpaqueId, StructId, TraitId, WitnessTableId,
};

/// How a function looks to the closure values that point at it. The verifier,
/// the code generator and the interpreter each judge a closure by this one
/// reading, with their own conditions.
#[derive(Debug, Clone, Copy)]
pub struct ClosureEntry<'a> {
    /// The first parameter, which receives the environment.
    pub env: LocalId,
    /// Its declaration. The type is a class with one field for each capture,
    /// or a plain pointer when the closure captures nothing.
    pub env_decl: &'a LocalDecl,
    /// The parameters after the environment, which the caller supplies.
    pub inputs: &'a [LocalId],
    /// What a successful call produces.
    pub ret: &'a MirType,
    /// An actor guards the function. No closure may point at such a function.
    pub guarded: bool,
    function: &'a MirFunction,
}

impl ClosureEntry<'_> {
    /// The class that holds the captures, if the entry takes any.
    pub fn env_class(&self) -> Option<ClassId> {
        match self.env_decl.ty {
            MirType::Class(id) => Some(id),
            _ => None,
        }
    }

    /// Does a closure of this type call the function with the arguments and
    /// the result that it declares?
    pub fn accepts(&self, params: &[MirType], ret: &MirType) -> bool {
        self.function.takes(self.inputs, params, ret)
    }
}

impl MirFunction {
    /// Do `inputs` have the types `params`, and does the function return `ret`?
    pub fn takes(&self, inputs: &[LocalId], params: &[MirType], ret: &MirType) -> bool {
        self.return_ty == *ret
            && inputs.len() == params.len()
            && inputs
                .iter()
                .zip(params)
                .all(|(&input, ty)| self.local_decl(input).is_some_and(|decl| decl.ty == *ty))
    }
}

/// Object-safe part of a trait requirement. Its receiver comes from the box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WitnessSignature {
    /// Declaration identity, independent of selectors shared across traits.
    pub requirement: u32,
    /// Arguments after the receiver.
    pub params: Vec<MirType>,
    /// Value produced by a successful call.
    pub ret: MirType,
}

/// A self-contained MIR compilation unit ready for optimization passes,
/// verification, pretty-printing, and Cranelift code generation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MirModule {
    /// Module or package name.
    pub name: String,
    /// Concrete monomorphized `struct` layout definitions.
    pub structs: Vec<StructDef>,
    /// Concrete monomorphized `enum` layout definitions.
    pub enums: Vec<EnumDef>,
    /// Concrete monomorphized `class` layout definitions.
    pub classes: Vec<ClassDef>,
    /// Opaque runtime / FFI handle definitions.
    pub opaques: Vec<OpaqueDef>,
    /// C-ABI symbols associated with generated Rust imports only.
    pub rust_functions:
        std::collections::BTreeMap<String, finch_sema::module_loader::RustFunctionAbi>,
    /// Object-safe requirements per trait in declaration order.
    pub witness_signatures: std::collections::HashMap<TraitId, Vec<WitnessSignature>>,
    /// Static trait witness tables for `any Trait` dynamic dispatch.
    pub witness_tables: Vec<WitnessTableDef>,
    /// Compiled MIR functions in this module.
    pub functions: Vec<MirFunction>,
    /// Monomorphized callback pair (hash, equality) for dictionary/set keys
    /// whose semantics cannot be supplied by a scalar runtime import.
    pub key_callbacks: std::collections::HashMap<MirType, (FuncId, FuncId)>,
    /// Optional entry point function (`finch_main`).
    pub entry_fn: Option<FuncId>,
    /// A call through a trait lends the receiver, and one through a closure
    /// lends the environment. Both hand the other arguments over.
    pub lends_receivers: bool,
    /// The types whose last release a program can see, once the module is
    /// complete. Ask with [`Self::release_is_visible`].
    pub visible_releases: Option<VisibleReleases>,
    /// Each assignment to storage in an object that copies, because something
    /// can look at the storage during the call that makes the new value.
    pub kept_values: Vec<crate::passes::KeptValue>,
    /// Where each function stands in the source, in a test program only.
    pub declared: DeclaredFunctions,
    /// How many places can have a [`StatementKind::Mark`](crate::ir::StatementKind::Mark).
    pub marks: u32,
    pub mark_use: MarkUse,
    /// The handle of a task scope, once a function names one.
    pub scope_handle: Option<OpaqueId>,
}

/// The names of the functions in the source, for the way to a failed check. One
/// that nobody wrote has an empty name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeclaredFunctions(Vec<(Span, String)>);

impl DeclaredFunctions {
    /// The order of `functions` has no effect.
    pub fn new(mut functions: Vec<(Span, String)>) -> Self {
        // An inner function comes after the one around it, also at one start.
        functions.sort_by(|(a, name), (b, other)| {
            let (a, b) = ((a.file, a.start, b.end), (b.file, b.start, a.end));
            a.cmp(&b).then_with(|| name.cmp(other))
        });
        Self(functions)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The innermost function around `span`. A closure has the name of the
    /// function that it stands in.
    pub fn around(&self, span: Span) -> Option<&str> {
        let end = self
            .0
            .partition_point(|(f, _)| (f.file, f.start) <= (span.file, span.start));
        self.0[..end]
            .iter()
            .rev()
            .take_while(|(f, _)| f.file == span.file)
            .find(|(f, _)| span.end <= f.end)
            .map(|(_, name)| name.as_str())
    }
}

impl MirModule {
    /// Creates an empty `MirModule`.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    /// Registers a concrete `struct` definition and returns its [`StructId`].
    pub fn add_struct(
        &mut self,
        name: impl Into<String>,
        fields: Vec<FieldDef>,
        is_send: bool,
        can_cycle: bool,
        reaches_cycle: bool,
        span: Span,
    ) -> StructId {
        let id = StructId::new(self.structs.len() as u32);
        self.structs.push(StructDef {
            id,
            name: name.into(),
            fields,
            is_send,
            can_cycle,
            reaches_cycle,
            span,
        });
        id
    }

    /// Registers a concrete `enum` definition and returns its [`EnumId`].
    pub fn add_enum(
        &mut self,
        name: impl Into<String>,
        variants: Vec<EnumVariantDef>,
        is_send: bool,
        can_cycle: bool,
        reaches_cycle: bool,
        span: Span,
    ) -> EnumId {
        let id = EnumId::new(self.enums.len() as u32);
        self.enums.push(EnumDef {
            id,
            name: name.into(),
            variants,
            shape: EnumShape::Other,
            is_send,
            can_cycle,
            reaches_cycle,
            beside_tag: None,
            span,
        });
        id
    }

    /// Records that an enum is the `Optional` or the `Result` of the prelude.
    /// [`Self::add_enum`] makes an enum of another shape.
    pub fn set_enum_shape(&mut self, id: EnumId, shape: EnumShape) {
        if let Some(def) = self.enums.get_mut(id.index()) {
            def.shape = shape;
        }
    }

    /// What `.some` holds, if the enum is an `Optional`.
    pub fn optional_payload(&self, id: EnumId) -> Option<&MirType> {
        self.enum_def(id)?.optional_payload()
    }

    /// What `.ok` and `.err` hold, if the enum is a `Result`.
    pub fn result_parts(&self, id: EnumId) -> Option<(&MirType, &MirType)> {
        self.enum_def(id)?.result_parts()
    }

    /// Registers a concrete `class` definition and returns its [`ClassId`].
    #[allow(clippy::too_many_arguments)]
    pub fn add_class(
        &mut self,
        name: impl Into<String>,
        fields: Vec<FieldDef>,
        has_drop: bool,
        can_cycle: bool,
        reaches_cycle: bool,
        is_send: bool,
        kind: ClassKind,
        span: Span,
    ) -> ClassId {
        let id = ClassId::new(self.classes.len() as u32);
        self.classes.push(ClassDef {
            id,
            name: name.into(),
            fields,
            has_drop,
            drop_fn: None,
            can_cycle,
            reaches_cycle,
            is_send,
            kind,
            span,
        });
        id
    }

    /// Registers an opaque handle type and returns its [`OpaqueId`].
    pub fn add_opaque(
        &mut self,
        name: impl Into<String>,
        needs_arc: bool,
        is_send: bool,
        can_cycle: bool,
        reaches_cycle: bool,
        has_drop: bool,
    ) -> OpaqueId {
        let id = OpaqueId::new(self.opaques.len() as u32);
        self.opaques.push(OpaqueDef {
            id,
            name: name.into(),
            needs_arc,
            rust_descriptor: None,
            is_storage: false,
            is_send,
            can_cycle,
            reaches_cycle,
            has_drop,
        });
        id
    }

    /// Registers a static trait witness table and returns its [`WitnessTableId`].
    pub fn add_witness_table(
        &mut self,
        name: impl Into<String>,
        trait_id: TraitId,
        concrete_ty: MirType,
        methods: Vec<FuncId>,
        type_flags: TypeFlags,
    ) -> WitnessTableId {
        self.add_witness_table_for_traits(name, vec![trait_id], concrete_ty, methods, type_flags)
    }

    pub(crate) fn add_witness_table_for_traits(
        &mut self,
        name: impl Into<String>,
        traits: Vec<TraitId>,
        concrete_ty: MirType,
        methods: Vec<FuncId>,
        type_flags: TypeFlags,
    ) -> WitnessTableId {
        let id = WitnessTableId::new(self.witness_tables.len() as u32);
        self.witness_tables.push(WitnessTableDef {
            id,
            name: name.into(),
            traits,
            concrete_ty,
            methods,
            type_flags,
        });
        id
    }

    /// Allocates the next [`FuncId`] and inserts `func` (updating `func.id` to match).
    pub fn add_function(&mut self, mut func: MirFunction) -> FuncId {
        let id = FuncId::new(self.functions.len() as u32);
        func.id = id;
        self.functions.push(func);
        id
    }

    /// Returns the next [`FuncId`] that will be assigned by [`Self::add_function`].
    pub fn next_func_id(&self) -> FuncId {
        FuncId::new(self.functions.len() as u32)
    }

    /// Looks up a struct definition by ID.
    pub fn struct_def(&self, id: StructId) -> Option<&StructDef> {
        self.structs.get(id.index())
    }

    /// Looks up an enum definition by ID.
    pub fn enum_def(&self, id: EnumId) -> Option<&EnumDef> {
        self.enums.get(id.index())
    }

    /// Looks up a class definition by ID.
    pub fn class_def(&self, id: ClassId) -> Option<&ClassDef> {
        self.classes.get(id.index())
    }

    /// Looks up an opaque handle definition by ID.
    pub fn opaque_def(&self, id: OpaqueId) -> Option<&OpaqueDef> {
        self.opaques.get(id.index())
    }

    /// Looks up a static witness table by ID.
    pub fn witness_table(&self, id: WitnessTableId) -> Option<&WitnessTableDef> {
        self.witness_tables.get(id.index())
    }

    /// Looks up a function by ID.
    pub fn function(&self, id: FuncId) -> Option<&MirFunction> {
        self.functions.get(id.index())
    }

    /// Reads a function as the entry of a closure. It needs a parameter for
    /// the environment. Whether a closure may point at it is a separate
    /// question: see [`MirFunction::is_closure_entry`].
    pub fn closure_entry(&self, id: FuncId) -> Option<ClosureEntry<'_>> {
        let function = self.function(id)?;
        let (&env, inputs) = function.params.split_first()?;
        Some(ClosureEntry {
            env,
            env_decl: function.local_decl(env)?,
            inputs,
            ret: &function.return_ty,
            guarded: function.actor_guard.is_some(),
            function,
        })
    }

    /// Looks up a mutable function by ID.
    pub fn function_mut(&mut self, id: FuncId) -> Option<&mut MirFunction> {
        self.functions.get_mut(id.index())
    }

    /// Finds a function by symbol name.
    pub fn find_function_by_symbol(&self, symbol: &str) -> Option<&MirFunction> {
        self.functions.iter().find(|f| f.symbol == symbol)
    }

    /// Resolves the same value type for verification, lowering and codegen.
    pub fn operand_ty(&self, func: &MirFunction, op: &Operand) -> Option<MirType> {
        match op {
            Operand::Const(c) => Some(c.ty()),
            Operand::Copy(p) | Operand::Move(p) => self.place_ty(func, p),
        }
    }

    /// Resolves the concrete [`MirType`] of a projected [`Place`] inside `func`.
    pub fn place_ty(&self, func: &MirFunction, place: &Place) -> Option<MirType> {
        self.place_ty_ref(func, place).cloned()
    }

    /// Borrow the final type so verification and projection walks avoid
    /// cloning each field, including entire tuple and closure signatures.
    pub(crate) fn place_ty_ref<'a>(
        &'a self,
        func: &'a MirFunction,
        place: &Place,
    ) -> Option<&'a MirType> {
        let mut ty = &func.local_decl(place.local)?.ty;
        for proj in &place.projections {
            ty = match proj {
                Projection::Field(idx) => match ty {
                    MirType::Tuple(elems) => elems.get(*idx)?,
                    MirType::Struct(sid) => &self.struct_def(*sid)?.fields.get(*idx)?.ty,
                    _ => return None,
                },
                Projection::ClassField(idx) => match ty {
                    MirType::Class(cid) => &self.class_def(*cid)?.fields.get(*idx)?.ty,
                    _ => return None,
                },
                Projection::VariantPayload { tag, field } => match ty {
                    MirType::Enum(eid) => self
                        .enum_def(*eid)?
                        .variant_by_tag(*tag)?
                        .fields
                        .get(*field)?,
                    _ => return None,
                },
                Projection::Index(_) => match ty {
                    MirType::Array(elem) => elem,
                    _ => return None,
                },
            };
        }
        Some(ty)
    }

    /// Can a program see when the last reference to such a value goes away?
    /// Until the module is complete, every object counts as visible.
    pub(crate) fn release_is_visible(&self, ty: &MirType) -> bool {
        match &self.visible_releases {
            Some(visible) => visible.contains(ty),
            None => ty.release_is_observable(self),
        }
    }

    /// Is the parameter at `index` lent to a function that is called through a
    /// trait table or a closure? Only the receiver and the environment are.
    pub(crate) fn lends_unnamed(&self, index: usize) -> bool {
        self.lends_receivers && index == 0
    }

    /// Does the function behind this call borrow the argument? Without its
    /// name only the receiver of a trait method is certain. The caller holds
    /// that one anyway, as it holds the environment of a closure.
    pub(crate) fn lends_receiver(&self, callee: &MirCallee, index: usize) -> bool {
        self.lends_unnamed(index)
            && matches!(
                callee,
                MirCallee::Witness { .. } | MirCallee::DynamicWitness { .. }
            )
    }

    /// Does the value at `place` stay the same for as long as its local holds
    /// the value that it has now? A path may cross inline parts of the local
    /// and `let` fields of objects. A `var` field can be replaced at any
    /// time, and reading an array element makes a new claim.
    pub fn place_is_fixed(&self, func: &MirFunction, place: &Place) -> bool {
        let Some(decl) = func.local_decl(place.local) else {
            return false;
        };
        let mut ty = &decl.ty;
        let mut path = Place::local(place.local);
        for &step in &place.projections {
            match (step, ty) {
                (Projection::Field(_) | Projection::VariantPayload { .. }, _) => {}
                (Projection::ClassField(index), MirType::Class(id)) => {
                    if !self
                        .class_def(*id)
                        .is_some_and(|class| class.is_fixed(index))
                    {
                        return false;
                    }
                }
                _ => return false,
            }
            path.projections.push(step);
            match self.place_ty_ref(func, &path) {
                Some(next) => ty = next,
                None => return false,
            }
        }
        !decl.is_weak
    }

    /// Can a local read `place` without a claim while the local of `place`
    /// holds the value that it has now? This also holds for an element of an
    /// array that stays the same. An array changes in place only through the
    /// local that owns it, which counts as a new value. Every other owner
    /// forces a copy.
    pub fn place_is_lendable(&self, func: &MirFunction, place: &Place) -> bool {
        if !place.is_array_element() {
            return self.place_is_fixed(func, place);
        }
        place
            .parent()
            .is_some_and(|array| self.place_is_fixed(func, &array))
    }

    /// Returns `true` if `place` refers to a `weak var` class property.
    pub fn place_is_weak(&self, func: &MirFunction, place: &Place) -> bool {
        if place.projections.is_empty() {
            return func.local_decl(place.local).is_some_and(|d| d.is_weak);
        }
        let Some(parent) = place.parent() else {
            return false;
        };
        let Some(parent_ty) = self.place_ty(func, &parent) else {
            return false;
        };
        match (parent_ty, place.projections.last()) {
            (MirType::Class(cid), Some(Projection::ClassField(idx))) => self
                .class_def(cid)
                .and_then(|def| def.fields.get(*idx))
                .is_some_and(|f| f.is_weak),
            _ => false,
        }
    }
}
