//! Walks the syntax of a file in the order in which it runs.

mod expressions;

use std::collections::{BTreeSet, HashMap};

use finch_diagnostics::{BytePos, SourceFile as Source, Span};

use super::flow::{End, Here, Way};
use super::{Anchor, MarkUse, Place, PlaceKind, Point};
use crate::ast::{
    AssignTarget, Block, DeclKind, ExprKind, FuncDecl, IfCondition, ImplItem, SourceFile, Stmt,
    StmtKind, TypeExpr, TypeKind,
};

pub(super) fn walk(
    source: &Source,
    ast: &SourceFile,
    is_allowed: &dyn Fn(Span) -> bool,
    mark_use: MarkUse,
) -> (Vec<Place>, Vec<(Anchor, u32)>) {
    let mut walker = Walker {
        source,
        is_allowed,
        places: Vec::new(),
        rights: HashMap::new(),
        lines: Vec::new(),
        anchors: Vec::new(),
        decisions: 0,
        here: Here::at(0),
        leaves: Leaves::default(),
        mark_use,
    };
    for decl in &ast.decls {
        walker.declaration(&decl.kind);
    }
    (walker.finish(), walker.anchors)
}

/// What the code so far can do besides coming to its end.
#[derive(Default, Clone, Copy)]
struct Leaves {
    /// The function, by `return` or `?`.
    function: bool,
    /// The loop around it, by `break`.
    breaks: bool,
    /// A child of this block can fail. Then every later wait can leave it.
    child_fails: bool,
}

struct Walker<'a> {
    source: &'a Source,
    is_allowed: &'a dyn Fn(Span) -> bool,
    places: Vec<Place>,
    /// The lines with code of each place.
    lines: Vec<BTreeSet<u32>>,
    /// The place of the right side of each operator that may skip it, and of the
    /// closure of each `mapError`.
    rights: HashMap<Span, u32>,
    anchors: Vec<(Anchor, u32)>,
    /// How many there are so far.
    decisions: u32,
    here: Here,
    leaves: Leaves,
    mark_use: MarkUse,
}

/// The decision that leads to a place.
#[derive(Clone, Copy)]
struct Decision {
    number: u32,
    /// A place that this decision needs before it can come to the new one.
    after: Option<u32>,
    /// Names it in an entry.
    text: Span,
    /// Where a comment can allow it.
    span: Span,
}

impl Walker<'_> {
    fn declaration(&mut self, decl: &DeclKind) {
        match decl {
            DeclKind::Func(func) => self.function(None, func),
            DeclKind::Type(ty) => {
                // The default of a field has none, as that of a parameter.
                for property in &ty.computed_props {
                    let name = format!("var {}.{}", ty.name.name, property.name.name);
                    self.body(name, property.span, &property.body);
                }
            }
            DeclKind::Trait(declared) => {
                for method in &declared.methods {
                    self.function(Some(&declared.name.name), method);
                }
            }
            DeclKind::Impl(block) => {
                let owner = self.type_name(&block.target_ty);
                for item in &block.items {
                    match item {
                        ImplItem::Init(init) => {
                            self.body(format!("init of {owner}"), init.span, &init.body);
                        }
                        ImplItem::Method(method) => self.function(Some(&owner), method),
                        // The compiler computes a constant.
                        ImplItem::Constant(_) => {}
                    }
                }
            }
            DeclKind::Import(_)
            | DeclKind::Enum(_)
            | DeclKind::TypeAlias(_)
            | DeclKind::ModuleLet(_)
            | DeclKind::Error => {}
        }
    }

    fn type_name(&self, ty: &TypeExpr) -> String {
        match &ty.kind {
            TypeKind::Path { segments } => {
                let names: Vec<_> = segments
                    .iter()
                    .map(|part| part.name.name.as_str())
                    .collect();
                names.join(".")
            }
            TypeKind::Optional(_)
            | TypeKind::Array(_)
            | TypeKind::Dict { .. }
            | TypeKind::Tuple(_)
            | TypeKind::Func { .. }
            | TypeKind::Existential(_)
            | TypeKind::Error => self.text(ty.span),
        }
    }

    fn function(&mut self, owner: Option<&str>, func: &FuncDecl) {
        let (Some(body), false) = (&func.body, func.is_test() && self.mark_use == MarkUse::Tell)
        else {
            return;
        };
        let word = if func.is_property { "var" } else { "func" };
        let owner = owner.map_or(String::new(), |owner| format!("{owner}."));
        self.body(format!("{word} {owner}{}", func.name.name), func.span, body);
    }

    fn body(&mut self, name: String, span: Span, body: &Block) {
        let decision = self.decision(span);
        let place = self.new_place(PlaceKind::Function, None, decision);
        let decided = (self.line_of(span.start), self.line_of(body.span.start));
        let entry = &mut self.places[place as usize];
        entry.text = name;
        entry.decided = decided;
        self.anchors.push((anchor(Point::Body, body.span), place));
        self.here = Here::at(place);
        self.leaves = Leaves::default();
        self.line(span.start);
        self.block(body);
    }

    fn text(&self, span: Span) -> String {
        self.source.slice(span).unwrap_or_default().to_owned()
    }

    fn line_of(&self, position: BytePos) -> u32 {
        u32::try_from(self.source.line_index(position) + 1).unwrap_or(u32::MAX)
    }

    /// The line at `position` has code that runs here.
    fn line(&mut self, position: BytePos) {
        let line = self.line_of(position);
        if let Some(lines) = self.lines.get_mut(self.here.place as usize) {
            lines.insert(line);
        }
    }

    fn decision(&mut self, span: Span) -> Decision {
        self.decision_of(span, span)
    }

    fn decision_of(&mut self, text: Span, span: Span) -> Decision {
        self.decisions += 1;
        Decision {
            number: self.decisions,
            after: None,
            text,
            span,
        }
    }

    fn new_place(&mut self, kind: PlaceKind, parent: Option<u32>, decision: Decision) -> u32 {
        let number = u32::try_from(self.places.len()).unwrap_or(u32::MAX);
        let first = self.line_of(decision.text.start);
        let last = self.line_of(decision.text.end);
        let start = self.line_of(decision.span.start);
        self.places.push(Place {
            kind,
            text: self.text(decision.text),
            parent: decision.after.or(parent),
            around: parent,
            decision: decision.number,
            decided: match kind {
                PlaceKind::Closure | PlaceKind::MapError | PlaceKind::Rest => (start, start),
                _ => (first, last),
            },
            first,
            last,
            lines: Vec::new(),
            is_allowed: (self.is_allowed)(decision.span),
        });
        self.lines.push(BTreeSet::new());
        number
    }

    /// Code for the current way that only runs from `at` on.
    fn enter(&mut self, kind: PlaceKind, decision: Decision, at: Anchor) -> u32 {
        let place = self.new_place(kind, Some(self.here.place), decision);
        self.anchors.push((at, place));
        self.here = Here::at(place);
        place
    }

    /// Walk code with a place of its own that begins `at`. Afterwards the walk is
    /// where it was.
    fn way(
        &mut self,
        kind: PlaceKind,
        decision: Decision,
        at: Anchor,
        walk: impl FnOnce(&mut Self),
    ) -> Way {
        let before = self.here;
        let start = self.enter(kind, decision, at);
        walk(self);
        let end = std::mem::replace(&mut self.here, before);
        Way::Marked { start, end }
    }

    fn block(&mut self, block: &Block) {
        let child_fails = self.leaves.child_fails;
        let mut before: Option<&Stmt> = None;
        for stmt in &block.stmts {
            if let Some(before) = before
                && self.here.end != End::Certain
            {
                let mut decision = self.decision_of(self.head(before), stmt.span);
                if let StmtKind::Guard { conditions, .. } = &before.kind {
                    decision.after = self.needed_by(conditions, true);
                }
                self.enter(PlaceKind::Rest, decision, anchor(Point::Before, stmt.span));
                // The last expression is the value of a block, and no statement.
                if let StmtKind::Expr { expr, .. } = &stmt.kind {
                    let value = anchor(Point::Before, expr.without_parentheses().span);
                    self.anchors.push((value, self.here.place));
                }
            }
            self.line(stmt.span.start);
            self.statement(stmt);
            if self.leaves.child_fails && self.here.end == End::Certain {
                self.here.end = End::Open;
            }
            before = Some(stmt);
        }
        self.leaves.child_fails = child_fails;
    }

    /// The part of a statement that names it: all of it, or what comes before
    /// its first block.
    fn head(&self, stmt: &Stmt) -> Span {
        let before = |block: Span| Span::new(stmt.span.file, stmt.span.start, block.start);
        match &stmt.kind {
            StmtKind::Guard { conditions, .. } => up_to_conditions(stmt.span, conditions),
            StmtKind::While { body, .. } | StmtKind::For { body, .. } => before(body.span),
            StmtKind::Expr { expr, .. } => match &expr.kind {
                ExprKind::If { conditions, .. } => up_to_conditions(expr.span, conditions),
                ExprKind::Match { subject, .. } => up_to(expr.span, subject.span),
                _ => stmt.span,
            },
            StmtKind::Let { .. }
            | StmtKind::Var { .. }
            | StmtKind::ParLet { .. }
            | StmtKind::Assign { .. }
            | StmtKind::Return(_)
            | StmtKind::Break
            | StmtKind::Continue
            | StmtKind::Decl(_)
            | StmtKind::Error => stmt.span,
        }
    }

    fn statement(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Let { init, .. } | StmtKind::Var { init, .. } => {
                if let Some(value) = init {
                    self.expression(value);
                }
            }
            StmtKind::ParLet {
                init,
                propagate_span,
                ..
            } => {
                // It runs in a task of its own, while this block goes on.
                let (here, leaves) = (self.here, self.leaves);
                self.expression(init);
                self.here = here;
                self.leaves = leaves;
                if let Some(question) = propagate_span {
                    let at = anchor(Point::ParError, init.without_parentheses().span);
                    let decision = self.decision_of(up_to(init.span, *question), init.span);
                    self.way(PlaceKind::Error, decision, at, |_| {});
                    self.leaves.child_fails = true;
                    self.leaves.function = true;
                }
            }
            StmtKind::Assign { target, value, .. } => {
                self.target(target);
                self.expression(value);
            }
            StmtKind::Return(value) => {
                if let Some(value) = value {
                    self.expression(value);
                }
                self.leaves.function = true;
                self.here.end = End::Never;
            }
            StmtKind::Guard {
                conditions,
                else_body,
            } => {
                let text = up_to_conditions(stmt.span, conditions);
                let mut decision = self.decision_of(text, stmt.span);
                self.conditions(conditions);
                decision.after = self.needed_by(conditions, false);
                let at = anchor(Point::Body, else_body.span);
                self.way(PlaceKind::Else, decision, at, |this| this.block(else_body));
                self.here.end = End::Open;
            }
            StmtKind::While { conditions, body } => {
                let start = self.here;
                let before = self.begin_loop();
                let is_endless = IfCondition::are_endless(conditions);
                if is_endless {
                    // Its body always runs, so it is no place of its own.
                    self.block(body);
                } else {
                    self.conditions(conditions);
                    let after = self.needed_by(conditions, true);
                    let text = up_to_conditions(stmt.span, conditions);
                    self.loop_body(text, stmt.span, after, body);
                }
                self.end_loop(start, before, is_endless);
            }
            StmtKind::For { iterable, body, .. } => {
                self.expression(iterable);
                let start = self.here;
                let before = self.begin_loop();
                self.loop_body(up_to(stmt.span, iterable.span), stmt.span, None, body);
                self.end_loop(start, before, false);
            }
            StmtKind::Break => {
                self.leaves.breaks = true;
                self.here.end = End::Never;
            }
            StmtKind::Continue => self.here.end = End::Never,
            StmtKind::Expr { expr, .. } => self.expression(expr),
            StmtKind::Decl(_) | StmtKind::Error => {}
        }
    }

    fn begin_loop(&mut self) -> Leaves {
        let before = self.leaves;
        self.leaves.function = false;
        self.leaves.breaks = false;
        before
    }

    fn loop_body(&mut self, text: Span, span: Span, after: Option<u32>, body: &Block) {
        let at = anchor(Point::Body, body.span);
        let mut decision = self.decision_of(text, span);
        decision.after = after;
        self.way(PlaceKind::Loop, decision, at, |this| this.block(body));
    }

    /// After the loop that began at `start`.
    fn end_loop(&mut self, start: Here, before: Leaves, is_endless: bool) {
        let inside = std::mem::replace(&mut self.leaves, before);
        self.leaves.function |= inside.function;
        self.here = match (is_endless, inside.breaks) {
            (true, false) => start.with(End::Never),
            (true, true) => start.with(End::Open),
            (false, _) if inside.function => start.with(End::Open),
            (false, _) => start,
        };
    }

    fn target(&mut self, target: &AssignTarget) {
        match target {
            AssignTarget::Place(place) => self.expression(place),
            AssignTarget::Wildcard(_) => {}
            AssignTarget::Tuple { elems, .. } => elems.iter().for_each(|part| self.target(part)),
        }
    }

    /// Give each place the lines that its entry shows.
    fn finish(&mut self) -> Vec<Place> {
        let mut places = std::mem::take(&mut self.places);
        // Whatever is inside a place comes after it. So all of it is known when
        // the walk back comes to the place.
        let mut whole = self.lines.clone();
        for number in (0..places.len()).rev() {
            let place = &mut places[number];
            place.lines = self.lines[number].iter().copied().collect();
            let lines = std::mem::take(&mut whole[number]);
            if place.kind != PlaceKind::Function
                && let (Some(first), Some(last)) = (lines.first(), lines.last())
            {
                (place.first, place.last) = (*first, *last);
            }
            if let Some(parent) = place.around {
                whole[parent as usize].extend(lines);
            }
        }
        places
    }
}

const fn anchor(point: Point, span: Span) -> Anchor {
    Anchor { point, span }
}

/// From the start of `whole` to the end of `part`.
fn up_to(whole: Span, part: Span) -> Span {
    Span::new(whole.file, whole.start, part.end)
}

/// `if a, let b = c`, without the block that follows.
fn up_to_conditions(whole: Span, conditions: &[IfCondition]) -> Span {
    let last = conditions.last().map(|condition| match condition {
        IfCondition::Expr(value) => value.span,
        IfCondition::Let { span, .. } | IfCondition::Case { span, .. } => *span,
    });
    last.map_or(whole, |last| up_to(whole, last))
}
