//! Deterministic human-readable MIR pretty-printer (`bb0: ...`) for golden
//! snapshot tests and `finchc dump-mir`.

use std::fmt::Write as _;

use crate::ir::{
    AggregateKind, BasicBlock, BinaryOp, ClassKind, HandoffMode, LocalKind, MirCallee, MirConst,
    MirFunction, MirModule, MirType, Operand, Place, Projection, Rvalue, Statement, StatementKind,
    Terminator, TerminatorKind, TrapReason, UnaryOp,
};

/// Formats an entire [`MirModule`] deterministically as readable MIR text.
pub fn format_module(module: &MirModule) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "module {} {{", module.name);

    for s in &module.structs {
        let _ = write!(out, "  struct {} {{ ", s.name);
        for (i, f) in s.fields.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let kw = if f.is_mutable { "var" } else { "let" };
            let _ = write!(out, "{kw} {}: {}", f.name, format_type(module, &f.ty));
        }
        let _ = writeln!(
            out,
            " }} // send={} reaches_cycle={}",
            s.is_send, s.reaches_cycle
        );
    }

    for e in &module.enums {
        let _ = write!(out, "  enum {} {{ ", e.name);
        for (i, v) in e.variants.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let _ = write!(out, "case {}#{}", v.name, v.tag);
            if !v.fields.is_empty() {
                out.push('(');
                for (j, ty) in v.fields.iter().enumerate() {
                    if j > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(&format_type(module, ty));
                }
                out.push(')');
            }
        }
        let _ = writeln!(
            out,
            " }} // send={} reaches_cycle={}",
            e.is_send, e.reaches_cycle
        );
    }

    for c in &module.classes {
        let kind_tag = match &c.kind {
            ClassKind::User => String::new(),
            ClassKind::MutexStorage => " noncopyable".to_owned(),
            ClassKind::Actor => " actor".to_owned(),
            ClassKind::RangeCursor { inclusive } => {
                if *inclusive {
                    " [closed_range_cursor]".to_owned()
                } else {
                    " [range_cursor]".to_owned()
                }
            }
            ClassKind::ArrayCursor { elem_ty } => {
                format!(" [array_cursor<{}>]", format_type(module, elem_ty))
            }
            ClassKind::StringCursor => " [string_cursor]".to_owned(),
            ClassKind::ClosureEnv => " [closure_env]".to_owned(),
            ClassKind::JoinSlot { value_ty } => {
                format!(" [join_slot<{}>]", format_type(module, value_ty))
            }
        };
        let _ = write!(out, "  class {}{} {{ ", c.name, kind_tag);
        for (i, f) in c.fields.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let kw = if f.is_weak {
                "weak var"
            } else if f.is_mutable {
                "var"
            } else {
                "let"
            };
            let _ = write!(out, "{kw} {}: {}", f.name, format_type(module, &f.ty));
        }
        let _ = writeln!(
            out,
            " }} // drop={} can_cycle={} reaches_cycle={} send={}",
            c.has_drop, c.can_cycle, c.reaches_cycle, c.is_send
        );
    }

    for wt in &module.witness_tables {
        let _ = write!(
            out,
            "  witness {} ({} for {}) [",
            wt.name,
            wt.traits
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" & "),
            format_type(module, &wt.concrete_ty)
        );
        for (i, fid) in wt.methods.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            if let Some(f) = module.function(*fid) {
                out.push_str(&f.symbol);
            } else {
                let _ = write!(out, "{fid}");
            }
        }
        out.push_str("]\n");
    }

    if !module.structs.is_empty()
        || !module.enums.is_empty()
        || !module.classes.is_empty()
        || !module.witness_tables.is_empty()
    {
        out.push('\n');
    }

    for (i, func) in module.functions.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let formatted = format_function(module, func);
        for line in formatted.lines() {
            if line.is_empty() {
                out.push('\n');
            } else {
                let _ = writeln!(out, "  {line}");
            }
        }
    }

    out.push_str("}\n");
    out
}

/// Formats a single [`MirFunction`] deterministically as readable MIR text.
pub fn format_function(module: &MirModule, func: &MirFunction) -> String {
    let mut out = String::new();
    let _ = write!(out, "fn {}(", func.symbol);
    for (i, &param_id) in func.params.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        if let Some(decl) = func.local_decl(param_id) {
            if func.borrowed_params.contains(&param_id) || decl.is_borrowed {
                out.push_str("borrow ");
            }
            let _ = write!(out, "{param_id}: {}", format_type(module, &decl.ty));
            if let Some(name) = &decl.name {
                let _ = write!(out, " /* {name} */");
            }
        } else {
            let _ = write!(out, "{param_id}: <invalid>");
        }
    }
    let _ = write!(out, ") -> {}", format_type(module, &func.return_ty));
    if let Some(err_ty) = &func.error_ty {
        let _ = write!(out, " ! {}", format_type(module, err_ty));
    }
    if func.is_exit_action {
        out.push_str(" [exit_action]");
    }
    if func.parent_waits {
        out.push_str(" [parent_waits]");
    }
    if func.stop.is_some() {
        out.push_str(" [stops_at_start]");
    }
    out.push_str(" {\n");

    // Local declarations (non-parameter locals, including _0 return slot).
    for (idx, decl) in func.locals.iter().enumerate() {
        if decl.kind == LocalKind::Param {
            continue;
        }
        let mut_kw = match decl {
            decl if decl.is_borrowed => "borrow",
            decl if decl.is_mutable => "var",
            _ => "let",
        };
        let kind_note = match decl.kind {
            LocalKind::Return => " // return".to_owned(),
            LocalKind::DropFlag { tracked } => format!(" // drop_flag({tracked})"),
            LocalKind::JoinFlag { tracked } => format!(" // joined({tracked})"),
            LocalKind::Temp => {
                if let Some(name) = &decl.name {
                    format!(" // {name}")
                } else {
                    String::new()
                }
            }
            LocalKind::User => {
                if let Some(name) = &decl.name {
                    format!(" // {name}")
                } else {
                    String::new()
                }
            }
            LocalKind::Param => " // param".to_owned(),
        };
        let _ = writeln!(
            out,
            "  {mut_kw} _{idx}: {};{kind_note}",
            format_type(module, &decl.ty)
        );
    }

    for (bb, meta) in func.handoffs() {
        let _ = write!(out, "  // handoff@{bb}:");
        for arg in &meta.args {
            let mode = match arg.mode {
                HandoffMode::Transfer => "transfer",
                HandoffMode::ShareCopy => "share_copy",
            };
            let _ = write!(out, " arg[{}]={mode}", arg.arg_index);
            if !arg.aliases.is_empty() {
                let aliases: Vec<String> = arg.aliases.iter().map(|l| l.to_string()).collect();
                let _ = write!(out, "(aliases=[{}])", aliases.join(", "));
            }
            if arg.relies_on_drain {
                out.push_str("(relies_on_drain)");
            }
        }
        out.push('\n');
    }

    for block in &func.blocks {
        out.push('\n');
        format_block(module, block, &mut out);
    }

    out.push_str("}\n");
    out
}

fn format_block(module: &MirModule, block: &BasicBlock, out: &mut String) {
    let _ = writeln!(out, "  {}: {{", block.id);
    for stmt in &block.statements {
        let _ = writeln!(out, "    {};", format_statement(module, stmt));
    }
    match &block.terminator {
        Some(term) => {
            let _ = writeln!(out, "    {};", format_terminator(module, term));
        }
        None => {
            out.push_str("    <unterminated>;\n");
        }
    }
    out.push_str("  }\n");
}

/// Formats a [`MirType`] using nominal names from `module`.
pub fn format_type(module: &MirModule, ty: &MirType) -> String {
    match ty {
        MirType::Void => "Void".to_owned(),
        MirType::Bool => "Bool".to_owned(),
        MirType::Int {
            bits: 64,
            signed: true,
        } => "Int".to_owned(),
        MirType::Int {
            bits: 64,
            signed: false,
        } => "UInt".to_owned(),
        MirType::Int { bits, signed: true } => format!("Int{bits}"),
        MirType::Int {
            bits,
            signed: false,
        } => format!("UInt{bits}"),
        MirType::Float64 => "Float64".to_owned(),
        MirType::String => "String".to_owned(),
        MirType::Array(elem) => format!("[{}]", format_type(module, elem)),
        MirType::Dict(k, v) => format!("[{}: {}]", format_type(module, k), format_type(module, v)),
        MirType::Set(elem) => format!("Set<{}>", format_type(module, elem)),
        MirType::Stream(elem) => format!("Stream<{}>", format_type(module, elem)),
        MirType::Tuple(elems) => {
            let parts: Vec<String> = elems.iter().map(|e| format_type(module, e)).collect();
            format!("({})", parts.join(", "))
        }
        MirType::Struct(id) => module
            .struct_def(*id)
            .map_or_else(|| id.to_string(), |d| d.name.clone()),
        MirType::Enum(id) => module
            .enum_def(*id)
            .map_or_else(|| id.to_string(), |d| d.name.clone()),
        MirType::Class(id) => module
            .class_def(*id)
            .map_or_else(|| id.to_string(), |d| d.name.clone()),
        MirType::FnPtr { params, ret } => {
            let ps: Vec<String> = params.iter().map(|p| format_type(module, p)).collect();
            format!("fn({}) -> {}", ps.join(", "), format_type(module, ret))
        }
        MirType::Closure {
            abi,
            params,
            ret,
            is_send,
        } => {
            let ps: Vec<String> = params.iter().map(|p| format_type(module, p)).collect();
            let signature = format!("({}) -> {}", ps.join(", "), format_type(module, ret));
            let plain = match abi {
                crate::ClosureAbi::Direct => format!("direct {signature}"),
                crate::ClosureAbi::Outcome(None) => signature,
                crate::ClosureAbi::Outcome(Some(error)) => {
                    format!("{signature} throws {}", format_type(module, error))
                }
            };
            if *is_send {
                format!("({plain}) & Send")
            } else {
                plain
            }
        }
        MirType::Existential { traits, is_send } => {
            let mut ts: Vec<String> = traits.iter().map(|t| t.to_string()).collect();
            if *is_send {
                ts.push("Send".to_owned());
            }
            format!("any {}", ts.join(" & "))
        }
        MirType::OpaqueHandle(id) => module
            .opaque_def(*id)
            .map_or_else(|| id.to_string(), |d| d.name.clone()),
        MirType::RawPtr => "RawPtr".to_owned(),
    }
}

/// Formats a [`Place`] with its projections.
pub fn format_place(place: &Place) -> String {
    let mut out = place.local.to_string();
    for proj in &place.projections {
        match proj {
            Projection::Field(i) => {
                let _ = write!(out, ".{i}");
            }
            Projection::ClassField(i) => {
                let _ = write!(out, "->{i}");
            }
            Projection::VariantPayload { tag, field } => {
                let _ = write!(out, " as #{tag}.{field}");
            }
            Projection::Index(idx) => {
                let _ = write!(out, "[{idx}]");
            }
        }
    }
    out
}

/// Formats a [`MirConst`].
pub fn format_const(module: &MirModule, c: &MirConst) -> String {
    match c {
        MirConst::Void => "const ()".to_owned(),
        MirConst::Bool(b) => format!("const {b}"),
        MirConst::Int {
            value,
            bits: 64,
            signed: true,
        } => format!("const {value}_i64"),
        MirConst::Int {
            value,
            bits: 64,
            signed: false,
        } => format!("const {value}_u64"),
        MirConst::Int {
            value,
            bits,
            signed,
        } => {
            let s = if *signed { "i" } else { "u" };
            format!("const {value}_{s}{bits}")
        }
        MirConst::Float64(bits) => format!("const {}_f64", f64::from_bits(*bits)),
        MirConst::String(s) => format!("const {s:?}"),
        MirConst::NullPtr => "const null".to_owned(),
        MirConst::Made(by, _) => format!("const made by {by}"),
        MirConst::IsMade(by) => format!("const is made by {by}"),
        MirConst::IsQuiet(question) => format!("const is_quiet {question}"),
        MirConst::PackedFiles(symbol) => format!("const files {symbol}"),
        MirConst::FnPtr(fid) => {
            if let Some(f) = module.function(*fid) {
                format!("const fn({})", f.symbol)
            } else {
                format!("const fn({fid})")
            }
        }
        MirConst::EmptyBuffer(ty) => format!("const empty<{}>", format_type(module, ty)),
    }
}

/// Formats an [`Operand`].
pub fn format_operand(module: &MirModule, op: &Operand) -> String {
    match op {
        Operand::Const(c) => format_const(module, c),
        Operand::Copy(p) => format!("Copy({})", format_place(p)),
        Operand::Move(p) => format!("Move({})", format_place(p)),
    }
}

/// Formats a [`Rvalue`].
pub fn format_rvalue(module: &MirModule, rv: &Rvalue) -> String {
    match rv {
        Rvalue::Use(op) => format_operand(module, op),
        Rvalue::UnaryOp { op, operand } => {
            let op_s = match op {
                UnaryOp::Neg => "Neg",
                UnaryOp::Not => "Not",
                UnaryOp::BitNot => "BitNot",
                UnaryOp::IntCast {
                    to_bits,
                    to_signed: true,
                } => {
                    return format!("IntCast<i{to_bits}>({})", format_operand(module, operand));
                }
                UnaryOp::IntCast {
                    to_bits,
                    to_signed: false,
                } => {
                    return format!("IntCast<u{to_bits}>({})", format_operand(module, operand));
                }
                UnaryOp::IntToFloat => "IntToFloat",
                UnaryOp::FloatToInt {
                    to_bits,
                    to_signed: true,
                } => {
                    return format!(
                        "FloatToInt<i{to_bits}>({})",
                        format_operand(module, operand)
                    );
                }
                UnaryOp::FloatToInt {
                    to_bits,
                    to_signed: false,
                } => {
                    return format!(
                        "FloatToInt<u{to_bits}>({})",
                        format_operand(module, operand)
                    );
                }
                UnaryOp::FloatToBits => "FloatToBits",
                UnaryOp::BitsToFloat => "BitsToFloat",
            };
            format!("{op_s}({})", format_operand(module, operand))
        }
        Rvalue::BinaryOp { op, lhs, rhs } => {
            let sym = match op {
                BinaryOp::Add => "+",
                BinaryOp::Sub => "-",
                BinaryOp::Mul => "*",
                BinaryOp::Div => "/",
                BinaryOp::Rem => "%",
                BinaryOp::WrapAdd => "&+",
                BinaryOp::WrapSub => "&-",
                BinaryOp::WrapMul => "&*",
                BinaryOp::AddOverflows => "+?",
                BinaryOp::SubOverflows => "-?",
                BinaryOp::MulOverflows => "*?",
                BinaryOp::FAdd => "+.",
                BinaryOp::FSub => "-.",
                BinaryOp::FMul => "*.",
                BinaryOp::FDiv => "/.",
                BinaryOp::Eq => "==",
                BinaryOp::Ne => "!=",
                BinaryOp::Lt => "<",
                BinaryOp::Le => "<=",
                BinaryOp::Gt => ">",
                BinaryOp::Ge => ">=",
                BinaryOp::BitAnd => "&",
                BinaryOp::BitOr => "|",
                BinaryOp::BitXor => "^",
                BinaryOp::Shl => "<<",
                BinaryOp::Shr => ">>",
            };
            format!(
                "{} {sym} {}",
                format_operand(module, lhs),
                format_operand(module, rhs)
            )
        }
        Rvalue::Aggregate { kind, operands } => {
            let ops: Vec<String> = operands.iter().map(|o| format_operand(module, o)).collect();
            match kind {
                AggregateKind::Tuple => format!("({})", ops.join(", ")),
                AggregateKind::Struct(sid) => {
                    let name = module
                        .struct_def(*sid)
                        .map_or_else(|| sid.to_string(), |d| d.name.clone());
                    format!("{name} {{ {} }}", ops.join(", "))
                }
                AggregateKind::Enum { enum_id, tag } => {
                    let (ename, vname) = module.enum_def(*enum_id).map_or_else(
                        || (enum_id.to_string(), format!("#{tag}")),
                        |d| {
                            let vn = d
                                .variant_by_tag(*tag)
                                .map_or_else(|| format!("#{tag}"), |v| v.name.clone());
                            (d.name.clone(), vn)
                        },
                    );
                    if ops.is_empty() {
                        format!("{ename}.{vname}")
                    } else {
                        format!("{ename}.{vname}({})", ops.join(", "))
                    }
                }
                AggregateKind::Array(elem) => {
                    format!("[{}; {}]", format_type(module, elem), ops.join(", "))
                }
            }
        }
        Rvalue::AllocClass { class_id, fields } => {
            let name = module
                .class_def(*class_id)
                .map_or_else(|| class_id.to_string(), |d| d.name.clone());
            let ops: Vec<String> = fields.iter().map(|o| format_operand(module, o)).collect();
            format!("AllocClass {name}({})", ops.join(", "))
        }
        Rvalue::AllocClosure { func, captures } => {
            let fname = module
                .function(*func)
                .map_or_else(|| func.to_string(), |f| f.symbol.clone());
            let ops: Vec<String> = captures.iter().map(|o| format_operand(module, o)).collect();
            format!("AllocClosure {fname}[{}]", ops.join(", "))
        }
        Rvalue::Discriminant(place) => format!("Discriminant({})", format_place(place)),
        Rvalue::IsUnique(place) => format!("IsUnique({})", format_place(place)),
        Rvalue::SameBuffer(a, b) => format!("SameBuffer({}, {})", format_place(a), format_place(b)),
        Rvalue::BoxExistential { operand, witness } => {
            let wname = module
                .witness_table(*witness)
                .map_or_else(|| witness.to_string(), |w| w.name.clone());
            format!(
                "BoxExistential({}, {wname})",
                format_operand(module, operand)
            )
        }
        Rvalue::Take(place) => format!("Take({})", format_place(place)),
        Rvalue::WeakLoad(place) => format!("WeakLoad({})", format_place(place)),
    }
}

/// Formats a [`Statement`].
pub fn format_statement(module: &MirModule, stmt: &Statement) -> String {
    match &stmt.kind {
        StatementKind::Assign { dest, value } => {
            format!("{} = {}", format_place(dest), format_rvalue(module, value))
        }
        StatementKind::WeakStore { dest, value } => {
            format!(
                "WeakStore({}, {})",
                format_place(dest),
                format_operand(module, value)
            )
        }
        StatementKind::WeakClear(place) => format!("WeakClear({})", format_place(place)),
        StatementKind::RcInc(place) => format!("RcInc({})", format_place(place)),
        StatementKind::RcDec { place, cyclic } => {
            format!("RcDec({}, cyclic={cyclic})", format_place(place))
        }
        StatementKind::MakeShared(place) => format!("MakeShared({})", format_place(place)),
        StatementKind::MakeSharedLeaves(place) => {
            format!("MakeSharedLeaves({})", format_place(place))
        }
        StatementKind::FlushSuspects => "FlushSuspects".to_owned(),
        StatementKind::ArmExitAction(id) => format!("ArmExitAction({id})"),
        StatementKind::ConsumeExitAction(id) => format!("ConsumeExitAction({id})"),
        StatementKind::SetCancelMask(masked) => format!("SetCancelMask({masked})"),
        StatementKind::SetKeyCallback(begins) => format!("SetKeyCallback({begins})"),
        StatementKind::Vacated(place) => format!("Vacated({})", format_place(place)),
        StatementKind::Filled(place) => format!("Filled({})", format_place(place)),
        StatementKind::StorageLive(local) => format!("StorageLive({local})"),
        StatementKind::StorageDead(local) => format!("StorageDead({local})"),
        StatementKind::PollCheck => "PollCheck".to_owned(),
    }
}

/// Formats a [`Terminator`].
pub fn format_terminator(module: &MirModule, term: &Terminator) -> String {
    match &term.kind {
        TerminatorKind::Goto(bb) => format!("goto -> {bb}"),
        TerminatorKind::SwitchInt {
            discr,
            targets,
            otherwise,
        } => {
            let mut arms: Vec<String> = targets
                .iter()
                .map(|(val, bb)| format!("{val}: {bb}"))
                .collect();
            arms.push(format!("otherwise: {otherwise}"));
            format!(
                "switchInt({}) -> [{}]",
                format_operand(module, discr),
                arms.join(", ")
            )
        }
        TerminatorKind::Return => "return".to_owned(),
        TerminatorKind::PropagateError { error: Some(op) } => {
            format!("propagateError({})", format_operand(module, op))
        }
        TerminatorKind::PropagateError { error: None } => "propagateError".to_owned(),
        TerminatorKind::PropagateCancel => "propagateCancel".to_owned(),
        TerminatorKind::Trap { reason } => {
            let r = match reason {
                TrapReason::IntegerOverflow => "integer_overflow".to_owned(),
                TrapReason::DivisionByZero => "division_by_zero".to_owned(),
                TrapReason::IndexOutOfBounds => "index_out_of_bounds".to_owned(),
                TrapReason::InvalidCallStatus => "invalid_call_status".to_owned(),
                TrapReason::AssertionFailed => "assertion_failed".to_owned(),
                TrapReason::PreconditionFailed => "precondition_failed".to_owned(),
                TrapReason::Unreachable => "unreachable".to_owned(),
                TrapReason::ForceUnwrapNil => "force_unwrap_nil".to_owned(),
                TrapReason::ConversionOutOfRange => "conversion_out_of_range".to_owned(),
                TrapReason::Custom(msg) => format!("{msg:?}"),
            };
            format!("trap({r})")
        }
        TerminatorKind::Unreachable => "unreachable".to_owned(),
        TerminatorKind::Call {
            callee,
            args,
            dest,
            ok,
            err,
            cancel,
            commits_grant,
            ..
        } => {
            let callee_s = match callee {
                MirCallee::Direct(fid) => module
                    .function(*fid)
                    .map_or_else(|| fid.to_string(), |f| f.symbol.clone()),
                MirCallee::DynamicWitness { slot, requirement } => {
                    format!("witness(receiver)[{slot}] // requirement #{requirement}")
                }
                MirCallee::Witness { table, slot } => {
                    let wname = module
                        .witness_table(*table)
                        .map_or_else(|| table.to_string(), |w| w.name.clone());
                    format!("witness({wname})[{slot}]")
                }
                MirCallee::Runtime(sym) => format!("runtime::{sym}"),
                MirCallee::Builtin(id) => format!("runtime::{}", id.declaration().symbol),
                MirCallee::Foreign(sym) => format!("foreign::{sym}"),
                MirCallee::Closure(place) => format!("closure({})", format_place(place)),
                MirCallee::FnPtr(place) => format!("fnptr({})", format_place(place)),
            };
            let arg_list: Vec<String> = args.iter().map(|a| format_operand(module, a)).collect();
            let dest_s = dest.as_ref().map_or_else(|| "_".to_owned(), format_place);
            let mut edges = vec![format!("ok: {ok}")];
            if let Some(e) = err {
                edges.push(format!("err: {e}"));
            }
            if let Some(c) = cancel {
                edges.push(format!("cancel: {c}"));
            }
            let grant_tag = if *commits_grant {
                " [commits_grant]"
            } else {
                ""
            };
            format!(
                "{dest_s} = call {callee_s}({}) -> [{}]{grant_tag}",
                arg_list.join(", "),
                edges.join(", ")
            )
        }
    }
}
