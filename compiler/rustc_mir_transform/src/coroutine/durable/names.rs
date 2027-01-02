//! Names for what a durable coroutine stores, and for where it is suspended.
//!
//! A saved coroutine refers to suspension points and locals by name, so that it can be restored by a
//! program that was built with other options, for another platform or by another compiler. For that,
//! names have to follow from the source of the function alone. In particular, they must not depend on
//! MIR, which is different with and without overflow checks or unwinding.
//!
//! Names which are not unique get a suffix: `#` with a number, or `@` with a position. Such names
//! only mean the same thing as long as the source of the function does not change. The library relies
//! on `#` and `@` to recognize them.

use rustc_abi::FieldIdx;
use rustc_attr_ir::find_attr;
use rustc_data_structures::fx::FxIndexMap;
use rustc_hir as hir;
use rustc_hir::HirId;
use rustc_hir::def::DefKind;
use rustc_hir::def_id::LocalDefId;
use rustc_hir::intravisit::{self, Visitor};
use rustc_index::IndexVec;
use rustc_lexer::{FrontmatterAllowed, TokenKind};
use rustc_middle::hir::nested_filter;
use rustc_middle::mir::*;
use rustc_middle::ty::TyCtxt;
use rustc_span::{BytePos, SourceFileHash, SourceFileHashAlgorithm, Span, Symbol, sym};

pub(super) struct Names {
    coroutine: LocalDefId,
    source: Source,
    /// The names of the upvars and the spans of their definitions.
    upvars: IndexVec<FieldIdx, (Symbol, Span)>,
    /// Locals that hold an upvar after the coroutine has been resumed.
    captures: FxIndexMap<Local, FieldIdx>,
    /// All bindings with the same name, in the order of the source.
    bindings: FxIndexMap<Symbol, Vec<Span>>,
    /// The name of what is awaited by a `yield` with this span. There is more than one if a macro
    /// repeats an `.await`.
    awaits: FxIndexMap<Span, Vec<String>>,
}

impl Names {
    pub(super) fn new<'tcx>(
        tcx: TyCtxt<'tcx>,
        body: &Body<'tcx>,
        captures: &[(Local, FieldIdx)],
    ) -> Self {
        let coroutine = hir_coroutine(tcx, body);
        let source = tcx.coroutine_source_def_id(coroutine.to_def_id()).expect_local();
        let source_span = tcx.hir_span_with_body(tcx.local_def_id_to_hir_id(source));

        let (upvars, _) = super::captures(tcx, body);
        let mut collector = Collector { tcx, bindings: FxIndexMap::default(), awaits: Vec::new() };
        // These are variables of the coroutine like all others, except that they are defined outside
        // of it. Arguments are not among them, as the desugaring has its own bindings for them.
        for &(_, field) in captures {
            let (name, span) = upvars[field];
            collector.bindings.entry(name).or_default().push(span);
        }
        collector.visit_body(tcx.hir_body_owned_by(coroutine));

        let (spans, mut names): (Vec<_>, Vec<_>) = collector.awaits.into_iter().unzip();
        number_duplicates(&mut names);
        let mut awaits: FxIndexMap<_, Vec<_>> = FxIndexMap::default();
        for (span, name) in spans.into_iter().zip(names) {
            awaits.entry(span).or_default().push(name);
        }

        Names {
            coroutine,
            source: Source::new(tcx, source_span),
            upvars,
            captures: captures.iter().copied().collect(),
            bindings: collector.bindings,
            awaits,
        }
    }

    /// A hash of the source of the function.
    pub(super) fn source_hash(&self) -> u128 {
        self.source.hash
    }

    /// Names of the upvars, which are the fields of the unresumed state.
    pub(super) fn upvars(&self) -> Vec<Symbol> {
        unique_names(self.upvars.iter().map(|(name, _)| name.to_string()).collect())
    }

    /// The name of an async block or async closure within the item that it is in, unless the user
    /// gave it one. Items have a name already.
    ///
    /// Only what is `#[durable]` counts, so that it does not matter which other closures there are.
    pub(super) fn anonymous_name(&self, tcx: TyCtxt<'_>) -> Option<Symbol> {
        let source = tcx.coroutine_source_def_id(self.coroutine.to_def_id()).expect_local();
        if !tcx.is_closure_like(source.to_def_id())
            || find_attr!(tcx, source, Durable { name: Some(_), .. })
        {
            return None;
        }

        let mut collector = AnonymousCollector { tcx, found: Vec::new() };
        let root = tcx.typeck_root_def_id_local(source);
        collector.visit_body(tcx.hir_body_owned_by(root));
        let index = collector.found.iter().position(|&(other, _)| other == source);
        let names = collector.found.into_iter().map(|(_, name)| name.to_owned()).collect();
        Some(unique_names(names)[index.expect("durable coroutine is not in the body of its item")])
    }

    /// Names of suspension points, which are given by the spans of their `yield`s.
    pub(super) fn suspension_points(&self, spans: &[Span]) -> Vec<Symbol> {
        let mut seen: FxIndexMap<Span, usize> = FxIndexMap::default();
        let names = spans.iter().map(|&span| {
            let Some(names) = self.awaits.get(&span) else {
                return format!("await{}", self.source.position(span));
            };
            // MIR building lowers some code more than once. If this has an `.await`, then these will
            // be numbered below.
            let index = seen.entry(span).or_default();
            *index += 1;
            names.get(*index - 1).unwrap_or(&names[0]).clone()
        });
        unique_names(names.collect())
    }

    /// Names of locals that are stored at the same suspension point.
    pub(super) fn locals(&self, body: &Body<'_>, locals: &[Local]) -> Vec<Symbol> {
        unique_names(locals.iter().map(|&local| self.local(body, local)).collect())
    }

    fn local(&self, body: &Body<'_>, local: Local) -> String {
        if let Some(&field) = self.captures.get(&local) {
            let (name, span) = self.upvars[field];
            return self.binding(name, span);
        }

        let span = body.local_decls[local].source_info.span;
        let user_name = body.var_debug_info.iter().find_map(|info| match info.value {
            VarDebugInfoContents::Place(place) if place.as_local() == Some(local) => {
                Some(info.name)
            }
            _ => None,
        });
        let Some(name) = user_name else {
            return format!("<temp>{}", self.source.position(span));
        };
        if name == sym::__awaitee {
            // There is only one at a time.
            return "<awaited>".to_owned();
        }
        self.binding(name, span)
    }

    /// The name of a variable, which is given by the span of its definition.
    fn binding(&self, name: Symbol, span: Span) -> String {
        match self.bindings.get(&name).map_or(&[][..], |spans| spans) {
            [_] => name.to_string(),
            spans => {
                let mut matches = spans.iter().enumerate().filter(|&(_, &other)| other == span);
                match (matches.next(), matches.next()) {
                    (Some((index, _)), None) => format!("{name}#{}", index + 1),
                    _ => format!("{name}{}", self.source.position(span)),
                }
            }
        }
    }
}

fn unique_names(mut names: Vec<String>) -> Vec<Symbol> {
    number_duplicates(&mut names);
    names.into_iter().map(|name| Symbol::intern(&name)).collect()
}

/// Appends a number to all names that are not unique.
fn number_duplicates(names: &mut Vec<String>) {
    let mut counts: FxIndexMap<String, (usize, usize)> = FxIndexMap::default();
    for name in &*names {
        counts.entry(name.clone()).or_default().0 += 1;
    }
    for name in names {
        let (count, index) = &mut counts[&*name];
        if *count > 1 {
            *index += 1;
            *name = format!("{name}#{index}");
        }
    }
}

/// The source of a function, as a sequence of tokens. So it does not matter how it is formatted.
struct Source {
    hash: u128,
    span: Span,
    /// The start of each token, relative to the start of the function.
    tokens: Vec<u32>,
}

impl Source {
    fn new(tcx: TyCtxt<'_>, span: Span) -> Self {
        let source_map = tcx.sess.source_map();
        let mut tokens = Vec::new();
        let mut text = Vec::new();

        // If the function comes from a macro, take both the definition and the arguments of the macro.
        let callsite = span.source_callsite();
        let spans = [Some(callsite), (callsite != span).then_some(span)];
        for (index, span) in spans.into_iter().flatten().enumerate() {
            let Ok(snippet) = source_map.span_to_snippet(span) else { continue };
            let mut start = 0;
            for token in rustc_lexer::tokenize(&snippet, FrontmatterAllowed::No) {
                let end = start + token.len as usize;
                let is_trivia = matches!(
                    token.kind,
                    TokenKind::Whitespace
                        | TokenKind::LineComment { .. }
                        | TokenKind::BlockComment { .. }
                );
                if !is_trivia {
                    if index == 0 {
                        tokens.push(start as u32);
                    }
                    text.extend_from_slice(snippet[start..end].as_bytes());
                    text.push(0);
                }
                start = end;
            }
        }

        // `StableHasher` may be different in other versions of the compiler.
        let hash = SourceFileHash::new_in_memory(SourceFileHashAlgorithm::Sha256, text);
        let hash = u128::from_le_bytes(*hash.hash_bytes().first_chunk().unwrap());
        Source { hash, span: callsite, tokens }
    }

    /// Describes the position of `span` within the function.
    fn position(&self, span: Span) -> String {
        let span = span.source_callsite();
        if !self.span.contains(span) {
            return "@?".to_owned();
        }
        let index = |pos: BytePos| {
            let offset = (pos - self.span.lo()).0;
            self.tokens.partition_point(|&start| start < offset)
        };
        format!("@{}..{}", index(span.lo()), index(span.hi()))
    }
}

/// Returns the coroutine that `body` comes from. This is another one only for the by-move bodies of
/// async closures, which do not exist in HIR.
pub(super) fn hir_coroutine(tcx: TyCtxt<'_>, body: &Body<'_>) -> LocalDefId {
    let def_id = body.source.def_id();
    if tcx.def_kind(def_id) == DefKind::SyntheticCoroutineBody {
        tcx.coroutine_for_closure(tcx.parent(def_id)).expect_local()
    } else {
        def_id.expect_local()
    }
}

/// Finds all durable async blocks and async closures without a name, including nested ones.
struct AnonymousCollector<'tcx> {
    tcx: TyCtxt<'tcx>,
    found: Vec<(LocalDefId, &'static str)>,
}

impl<'tcx> Visitor<'tcx> for AnonymousCollector<'tcx> {
    type NestedFilter = nested_filter::OnlyBodies;

    fn maybe_tcx(&mut self) -> TyCtxt<'tcx> {
        self.tcx
    }

    fn visit_expr(&mut self, expr: &'tcx hir::Expr<'tcx>) {
        if let hir::ExprKind::Closure(closure) = expr.kind
            && find_attr!(self.tcx, closure.def_id, Durable { name: None, .. })
        {
            let name = match closure.kind {
                hir::ClosureKind::CoroutineClosure(_) => "{async closure}",
                _ => "{async block}",
            };
            self.found.push((closure.def_id, name));
        }
        intravisit::walk_expr(self, expr);
    }
}

struct Collector<'tcx> {
    tcx: TyCtxt<'tcx>,
    bindings: FxIndexMap<Symbol, Vec<Span>>,
    awaits: Vec<(Span, String)>,
}

impl<'tcx> Visitor<'tcx> for Collector<'tcx> {
    fn visit_pat(&mut self, pat: &'tcx hir::Pat<'tcx>) {
        // All alternatives of an or-pattern refer to the first one.
        if let hir::PatKind::Binding(_, canonical_id, ident, _) = pat.kind
            && canonical_id == pat.hir_id
        {
            self.bindings.entry(ident.name).or_default().push(pat.span);
        }
        intravisit::walk_pat(self, pat);
    }

    fn visit_expr(&mut self, expr: &'tcx hir::Expr<'tcx>) {
        intravisit::walk_expr(self, expr);
        if let hir::ExprKind::Yield(_, hir::YieldSource::Await { expr: Some(awaited) }) = expr.kind
        {
            self.awaits.push((expr.span, self.name_of_awaited(awaited)));
        }
    }
}

impl<'tcx> Collector<'tcx> {
    /// The name of the function or variable that is awaited.
    fn name_of_awaited(&self, hir_id: HirId) -> String {
        let mut expr = self.tcx.hir_expect_expr(hir_id);
        loop {
            let name = match expr.kind {
                hir::ExprKind::Call(callee, _) if let hir::ExprKind::Path(path) = &callee.kind => {
                    last_segment(path)
                }
                hir::ExprKind::Path(ref path) => last_segment(path),
                hir::ExprKind::MethodCall(segment, ..) => Some(segment.ident.name),
                hir::ExprKind::Field(_, field) => Some(field.name),
                hir::ExprKind::DropTemps(inner) => {
                    expr = inner;
                    continue;
                }
                _ => None,
            };
            return name.map_or_else(|| "await".to_owned(), |name| name.to_string());
        }
    }
}

fn last_segment(path: &hir::QPath<'_>) -> Option<Symbol> {
    match path {
        hir::QPath::Resolved(_, path) => path.segments.last().map(|segment| segment.ident.name),
        hir::QPath::TypeRelative(_, segment) => Some(segment.ident.name),
    }
}
