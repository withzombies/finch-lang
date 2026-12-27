//! Text for values whose types the compiler registers. An error can reach a
//! program that never imports a module, so its wording lives here and not in
//! a library file.

use finch_abi::prelude_cases::{
    CancellationErrorCase, DecodeErrorCase, EncodeErrorCase, IOErrorCase, PreludeCase,
    SendErrorCase, ServiceErrorCase, StartupErrorCase, TimeoutErrorCase,
};
use finch_diagnostics::Span;
use finch_sema::{Ty, WellKnown};

use super::LowerCtx;
use crate::builder::MirBuilder;
use crate::ir::{LocalId, MirType, Operand, Place, Rvalue};

/// How a case describes itself.
enum Text {
    /// The same words every time.
    Fixed(&'static str),
    /// These words, then the payload as it prints.
    Then(&'static str),
    /// These words, then a name from the input in quotes.
    Quoted(&'static str),
}

/// The text of the case with this tag. Each enum has one match over all of
/// its cases, so a new case needs its text before the compiler builds.
fn case_text(error: WellKnown, tag: u32) -> Option<Text> {
    use Text::{Fixed, Quoted, Then};
    Some(match error {
        WellKnown::IOError => match IOErrorCase::from_tag(tag)? {
            IOErrorCase::Closed => Fixed("stream closed"),
            IOErrorCase::Unsupported => Fixed("unsupported I/O operation"),
            IOErrorCase::NotFound => Fixed("not found"),
            IOErrorCase::Other => Then(""),
            IOErrorCase::LimitExceeded => Fixed("byte limit exceeded"),
        },
        WellKnown::EncodeError => match EncodeErrorCase::from_tag(tag)? {
            EncodeErrorCase::Failed => Then("encoding failed: "),
            EncodeErrorCase::AmbiguousNull => {
                Fixed("nested optional has no unambiguous encoded form")
            }
            EncodeErrorCase::UnsupportedName => Quoted("unsupported name "),
        },
        WellKnown::DecodeError => match DecodeErrorCase::from_tag(tag)? {
            DecodeErrorCase::MissingKey => Quoted("missing key "),
            DecodeErrorCase::UnknownKey => Quoted("unknown key "),
            DecodeErrorCase::DuplicateKey => Quoted("duplicate key "),
            DecodeErrorCase::InvalidValue => Then("invalid value: "),
        },
        WellKnown::SendError => match SendErrorCase::from_tag(tag)? {
            SendErrorCase::Closed => Fixed("receiver is closed"),
            SendErrorCase::Full => Fixed("buffer is full"),
        },
        WellKnown::ServiceError => match ServiceErrorCase::from_tag(tag)? {
            ServiceErrorCase::Unavailable => Fixed("service is not running"),
            ServiceErrorCase::Closed => Fixed("service is closed"),
            ServiceErrorCase::OutcomeUnknown => {
                Fixed("service stopped before it replied, so the request may have run")
            }
        },
        WellKnown::StartupError => match StartupErrorCase::from_tag(tag)? {
            StartupErrorCase::Service => Then("service did not start: "),
            StartupErrorCase::Initialization => Then("service initialization failed: "),
        },
        WellKnown::TimeoutError => match TimeoutErrorCase::from_tag(tag)? {
            TimeoutErrorCase::Expired => Fixed("timed out"),
            TimeoutErrorCase::Operation => Then(""),
        },
        WellKnown::CancellationError => match CancellationErrorCase::from_tag(tag)? {
            CancellationErrorCase::Cancelled => Fixed("cancelled"),
            CancellationErrorCase::Operation => Then(""),
        },
        _ => return None,
    })
}

impl LowerCtx<'_> {
    pub(super) fn emit_error_description(&mut self, b: &mut MirBuilder, ty: &Ty, span: Span) {
        let error = ty.nominal_def().and_then(WellKnown::from_def_id);
        let value = Place::local(LocalId::new(1));
        let tag = b.new_temp(MirType::i64(), None, span);
        b.assign(tag, Rvalue::Discriminant(value.clone()), span);
        let out = b.new_local(MirType::String, true, Some("text".into()), span);
        for arm in self.case_arms(b, ty, tag, span) {
            b.switch_to_block(arm.block);
            let Some(text) = error.and_then(|error| case_text(error, arm.case.tag)) else {
                self.emit_internal_error("missing text for a prelude error case", span);
                continue;
            };
            let (words, quoted) = match text {
                Text::Fixed(words) => (words, None),
                Text::Then(words) => (words, Some(false)),
                Text::Quoted(words) => (words, Some(true)),
            };
            b.assign(out, Rvalue::Use(Operand::const_str(words)), span);
            if let (Some(quoted), Some(payload)) = (quoted, arm.payload.first()) {
                let operand = Operand::Copy(value.clone().variant_payload(arm.case.tag, 0));
                let shown = if quoted {
                    self.emit_debug_with_cancel(b, operand, payload, None, span)
                } else {
                    self.emit_to_string_with_cancel(b, operand, payload, None, span)
                };
                if words.is_empty() {
                    b.assign(out, Rvalue::Use(Operand::move_local(shown)), span);
                } else {
                    self.append_str_local(b, out, shown, span);
                }
            }
            b.assign(
                LocalId::RETURN_PLACE,
                Rvalue::Use(Operand::move_local(out)),
                span,
            );
            b.ret(span);
        }
    }

    /// `0..<3` or `1...3`, as the program would write it.
    pub(super) fn emit_range_debug(&mut self, b: &mut MirBuilder, ty: &Ty, span: Span) {
        let value = Place::local(LocalId::new(1));
        let Ty::Opaque { args, .. } = ty else {
            self.emit_internal_error("expected a range for Debug", span);
            return;
        };
        let element = args.first().cloned().unwrap_or(Ty::int());
        let closed = ty.nominal_def() == Some(WellKnown::ClosedRange.def_id());
        let out = b.new_local(MirType::String, true, Some("text".into()), span);
        b.assign(out, Rvalue::Use(Operand::const_str("")), span);
        for (index, before) in [(0, ""), (1, if closed { "..." } else { "..<" })] {
            if !before.is_empty() {
                self.append_str_const(b, out, before.into(), span);
            }
            let bound = Operand::Copy(value.clone().field(index));
            let shown = self.emit_debug_with_cancel(b, bound, &element, None, span);
            self.append_str_local(b, out, shown, span);
        }
        b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Use(Operand::move_local(out)),
            span,
        );
        b.ret(span);
    }
}
