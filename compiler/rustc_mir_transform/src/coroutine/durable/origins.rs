//! Finds out where the references point to that a durable future holds while it is suspended.
//!
//! References are not saved. To restore one, the coroutine borrows the same place again, after all
//! values are at their final address. That is only possible if the place follows from the code alone,
//! so this tracks for each local with references its *origin*: a place in a local or in something
//! that an argument refers to, a constant, or a call of another durable function with such references
//! as arguments. For everything else the origin is [`Origin::Unknown`], together with the reason.
//!
//! An origin never depends on the current value of another reference. For example, `q` still points to
//! `a` after this, and not to `b`:
//!
//! ```ignore (illustrative)
//! let mut r = &mut a;
//! let q = &mut *r;
//! r = &mut b;
//! ```
//!
//! However, as long as both are alive the order matters: if `q` was derived from `r`, then taking them
//! again must derive it from `r` as well. Otherwise the second borrow would invalidate the first one.
//! [`Via`] keeps track of this.
//!
//! Borrowck runs later than the first use of this analysis, and its results are not needed. But this
//! relies on what it guarantees: a place is neither moved nor changed in an incompatible way as long as
//! there is a live reference to it.

use rustc_attr_ir::find_attr;
use rustc_attr_ir::lang_items::LangItem;
use rustc_data_structures::fx::FxIndexMap;
use rustc_index::bit_set::DenseBitSet;
use rustc_middle::mir::*;
use rustc_middle::ty::adjustment::PointerCoercion;
use rustc_middle::ty::{self, Ty, TyCtxt, TypeVisitableExt};
use rustc_mir_dataflow::Analysis;
use rustc_mir_dataflow::impls::MaybeLiveLocals;
use rustc_span::{DesugaringKind, Span, Spanned, Symbol, sym};

use super::captures::captures;
use crate::diagnostics::DurableUnknownReason;

/// What is stored at a suspension point.
#[derive(Debug)]
pub(super) struct SuspendedLocals<'tcx> {
    /// Locals whose contents are needed once the coroutine is resumed, either by the code that
    /// follows or because there is a reference to them.
    pub(super) needed: DenseBitSet<Local>,

    /// Locals among them that consist of references with a known origin, so they do not have to be
    /// saved.
    pub(super) references: DenseBitSet<Local>,

    /// Futures of durable functions. They have to be saved, apart from references that are among their
    /// arguments.
    pub(super) futures: DenseBitSet<Local>,

    /// Locals that may contain references with an unknown origin.
    pub(super) unknown: FxIndexMap<Local, Unknown>,

    /// How to restore `references` and the arguments of `futures`, in the order in which this has to
    /// happen.
    pub(super) origins: Vec<DurableReference<'tcx>>,
}

/// Why it is not known where a reference points to.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct Unknown {
    pub(super) reason: DurableUnknownReason,
}

impl Unknown {
    fn new(reason: fn(Span) -> DurableUnknownReason, span: Span) -> Self {
        Unknown { reason: reason(span) }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Origin<'tcx> {
    Reference(Reference<'tcx>),
    /// The future of a durable function or async block, with the references among its upvars.
    Future(Vec<Option<Reference<'tcx>>>),
    /// A temporary of `Derefer`, which stands for this place.
    Alias(Target<'tcx>),
    Unknown(Unknown),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Reference<'tcx> {
    target: Target<'tcx>,
    kind: DurableOriginKind,
}

/// A place that does not depend on any other reference in the coroutine.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Target<'tcx> {
    root: DurableRoot<'tcx>,
    projection: Vec<DurableElem<'tcx>>,
    /// Whether this is behind a mutable reference from outside, so that its contents may change.
    through_mut: bool,
    via: Option<Via>,
}

/// The mutable reference that a place has been accessed through.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Via {
    local: Local,
    /// The length of the projection that leads to what `local` points to.
    prefix: usize,
}

type State<'tcx> = FxIndexMap<Local, Origin<'tcx>>;

/// Returns the state at each suspension point.
pub(super) fn suspended_locals<'tcx>(
    tcx: TyCtxt<'tcx>,
    body: &Body<'tcx>,
) -> FxIndexMap<BasicBlock, SuspendedLocals<'tcx>> {
    let analysis = OriginAnalysis::new(tcx, body);
    let states = analysis.iterate_to_fixpoint();

    let mut liveness =
        MaybeLiveLocals.iterate_to_fixpoint(tcx, body, Some("durable")).into_results_cursor(body);
    let mut suspension_points = FxIndexMap::default();
    for (block, data) in body.basic_blocks.iter_enumerated() {
        let TerminatorKind::Yield { resume_arg, .. } = &data.terminator.kind else { continue };

        let mut state = states.get(&block).cloned().unwrap_or_default();
        analysis.apply_statements(&mut state, block);

        liveness.seek_to_block_end(block);
        let mut live = liveness.get().clone();
        live.remove(ty::CAPTURE_STRUCT_LOCAL);
        live.remove(resume_arg.local);
        suspension_points.insert(block, analysis.suspend(&state, live));
    }
    suspension_points
}

struct OriginAnalysis<'a, 'tcx> {
    tcx: TyCtxt<'tcx>,
    body: &'a Body<'tcx>,
    /// Locals of types that contain references or raw pointers. The type of a future does not tell if
    /// it contains `'static` references, so there can be origins of other locals as well.
    tracked: DenseBitSet<Local>,
    /// Locals that may be changed through a raw pointer.
    escaped: DenseBitSet<Local>,
}

impl<'a, 'tcx> OriginAnalysis<'a, 'tcx> {
    fn new(tcx: TyCtxt<'tcx>, body: &'a Body<'tcx>) -> Self {
        let mut tracked = DenseBitSet::new_empty(body.local_decls.len());
        for (local, decl) in body.local_decls.iter_enumerated() {
            if is_tracked(decl.ty) {
                tracked.insert(local);
            }
        }

        let mut escaped = DenseBitSet::new_empty(body.local_decls.len());
        for data in body.basic_blocks.iter() {
            for statement in &data.statements {
                if let StatementKind::Assign((_, Rvalue::RawPtr(_, place))) = &statement.kind
                    && !place.is_indirect()
                {
                    escaped.insert(place.local);
                }
            }
        }
        OriginAnalysis { tcx, body, tracked, escaped }
    }

    /// Returns the states at the start of each block that is reachable.
    fn iterate_to_fixpoint(&self) -> FxIndexMap<BasicBlock, State<'tcx>> {
        let mut states: FxIndexMap<BasicBlock, State<'tcx>> = FxIndexMap::default();
        states.insert(START_BLOCK, State::default());
        let mut worklist = vec![START_BLOCK];
        while let Some(block) = worklist.pop() {
            let mut state = states[&block].clone();
            self.apply_statements(&mut state, block);
            self.apply_terminator(&mut state, &self.body.basic_blocks[block].terminator);

            let mut propagate = |successor| {
                let changed = match states.get_mut(&successor) {
                    Some(other) => join(other, &state),
                    None => {
                        states.insert(successor, state.clone());
                        true
                    }
                };
                if changed {
                    worklist.push(successor);
                }
            };
            match self.body.basic_blocks[block].terminator.kind {
                // The other edges only exist for borrowck.
                TerminatorKind::FalseEdge { real_target, .. }
                | TerminatorKind::FalseUnwind { real_target, .. } => propagate(real_target),
                _ => self.body.basic_blocks[block].terminator.successors().for_each(propagate),
            }
        }
        states
    }

    fn apply_statements(&self, state: &mut State<'tcx>, block: BasicBlock) {
        for statement in &self.body.basic_blocks[block].statements {
            match &statement.kind {
                StatementKind::Assign((place, rvalue)) => {
                    self.apply_assign(state, *place, rvalue, statement.source_info.span);
                }
                StatementKind::SetDiscriminant { place, .. } => {
                    let unknown =
                        Unknown::new(DurableUnknownReason::Stored, statement.source_info.span);
                    self.assign(state, **place, Some(Origin::Unknown(unknown)));
                }
                StatementKind::StorageLive(local) | StatementKind::StorageDead(local) => {
                    remove(state, *local);
                }
                _ => {}
            }
        }
    }

    fn apply_assign(
        &self,
        state: &mut State<'tcx>,
        place: Place<'tcx>,
        rvalue: &Rvalue<'tcx>,
        span: Span,
    ) {
        if let Rvalue::CopyForDeref(source) = rvalue {
            let origin = match self.resolve(state, *source, span) {
                Ok(target) => Origin::Alias(target),
                Err(unknown) => Origin::Unknown(unknown),
            };
            state.insert(place.local, origin);
            return;
        }

        let origin = self.rvalue_origin(state, place, rvalue, span);

        match rvalue {
            Rvalue::Use(Operand::Move(source), _) => {
                if let (Some(source), Some(destination)) = (source.as_local(), place.as_local()) {
                    // What was derived from the reference now depends on its new owner.
                    self.assign(state, place, None);
                    for_each_via(state, |via| {
                        if let Some(via) = via
                            && via.local == source
                        {
                            via.local = destination;
                        }
                    });
                    state.shift_remove(&source);
                    if let Some(origin) = origin {
                        state.insert(destination, self.unless_escaped(destination, origin, span));
                    }
                    return;
                }
            }
            Rvalue::Use(operand, _)
            | Rvalue::Repeat(operand, _)
            | Rvalue::Cast(_, operand, _)
            | Rvalue::UnaryOp(_, operand)
            | Rvalue::WrapUnsafeBinder(operand, _) => self.apply_move(state, operand),
            Rvalue::Aggregate(_, operands) => {
                operands.iter().for_each(|operand| self.apply_move(state, operand));
            }
            // This may be used to change the reference itself.
            Rvalue::Ref(_, BorrowKind::Mut { .. }, borrowed) | Rvalue::RawPtr(_, borrowed)
                if !borrowed.is_indirect() && !self.is_awaited_future(borrowed.local) =>
            {
                let unknown = Unknown::new(DurableUnknownReason::Changed, span);
                if let Some(origin) = state.get_mut(&borrowed.local) {
                    *origin = Origin::Unknown(unknown);
                } else if self.tracked.contains(borrowed.local)
                    && borrowed.local != ty::CAPTURE_STRUCT_LOCAL
                {
                    state.insert(borrowed.local, Origin::Unknown(unknown));
                }
            }
            _ => {}
        }

        self.assign(state, place, origin);
        if let Some(local) = place.as_local()
            && let Some(origin) = state.get_mut(&local)
        {
            *origin = self.unless_escaped(local, origin.clone(), span);
        }
    }

    fn unless_escaped(&self, local: Local, origin: Origin<'tcx>, span: Span) -> Origin<'tcx> {
        if self.escaped.contains(local) && !self.is_awaited_future(local) {
            Origin::Unknown(Unknown::new(DurableUnknownReason::Changed, span))
        } else {
            origin
        }
    }

    fn apply_move(&self, state: &mut State<'tcx>, operand: &Operand<'tcx>) {
        if let Operand::Move(place) = operand
            && let Some(local) = place.as_local()
        {
            remove(state, local);
        }
    }

    fn assign(&self, state: &mut State<'tcx>, place: Place<'tcx>, origin: Option<Origin<'tcx>>) {
        if let Some(local) = place.as_local() {
            remove(state, local);
            if let Some(origin) = origin {
                state.insert(local, origin);
            }
        } else if !place.is_indirect()
            && (self.tracked.contains(place.local) || state.contains_key(&place.local))
            && place.local != ty::CAPTURE_STRUCT_LOCAL
        {
            let span = self.body.local_decls[place.local].source_info.span;
            let unknown = Unknown::new(DurableUnknownReason::Stored, span);
            state.insert(place.local, Origin::Unknown(unknown));
        }
    }

    fn apply_terminator(&self, state: &mut State<'tcx>, terminator: &Terminator<'tcx>) {
        let span = terminator.source_info.span;
        let unknown = |place: Place<'tcx>, reason| {
            self.is_tracked_place(place).then(|| Origin::Unknown(Unknown::new(reason, span)))
        };
        match &terminator.kind {
            TerminatorKind::Call { func, args, destination, fn_span, .. } => {
                let origin = self.call_origin(state, func, args, *destination, *fn_span);
                for arg in args {
                    self.apply_move(state, &arg.node);
                }
                self.assign(state, *destination, origin);
                if let Some(local) = destination.as_local()
                    && let Some(origin) = state.get_mut(&local)
                {
                    *origin = self.unless_escaped(local, origin.clone(), span);
                }
            }
            TerminatorKind::Drop { place, .. } => {
                if let Some(local) = place.as_local() {
                    remove(state, local);
                }
            }
            TerminatorKind::Yield { resume_arg, .. } => {
                self.assign(state, *resume_arg, unknown(*resume_arg, DurableUnknownReason::Stored));
            }
            TerminatorKind::InlineAsm { operands, .. } => {
                for operand in operands {
                    if let InlineAsmOperand::Out { place: Some(place), .. }
                    | InlineAsmOperand::InOut { out_place: Some(place), .. } = operand
                    {
                        self.assign(state, *place, unknown(*place, DurableUnknownReason::Stored));
                    }
                }
            }
            _ => {}
        }
    }

    fn is_tracked_place(&self, place: Place<'tcx>) -> bool {
        match place.as_local() {
            Some(local) => self.tracked.contains(local),
            None => is_tracked(place.ty(self.body, self.tcx).ty),
        }
    }

    /// Whether this is the variable that `.await` stores a future in. It is borrowed mutably to poll
    /// it, but nothing else can access it. So it is still the same future after that.
    fn is_awaited_future(&self, local: Local) -> bool {
        self.body.local_decls[local].source_info.span.is_desugaring(DesugaringKind::Await)
            && user_name(self.body, local) == Some(sym::__awaitee)
    }

    fn rvalue_origin(
        &self,
        state: &State<'tcx>,
        destination: Place<'tcx>,
        rvalue: &Rvalue<'tcx>,
        span: Span,
    ) -> Option<Origin<'tcx>> {
        match rvalue {
            Rvalue::Use(operand, _) => self.operand_origin(state, operand, span),
            // These are only read by borrowck.
            Rvalue::Ref(_, BorrowKind::Fake(_), _) => None,
            Rvalue::Ref(_, kind, place) => Some(match self.resolve(state, *place, span) {
                Ok(target) => {
                    let kind = DurableOriginKind::Borrow(*kind);
                    Origin::Reference(Reference { target, kind })
                }
                Err(unknown) => Origin::Unknown(unknown),
            }),
            Rvalue::Cast(
                CastKind::PointerCoercion(PointerCoercion::Unsize, _),
                operand,
                target_ty,
            ) => {
                let mut origin = self.operand_origin(state, operand, span)?;
                if let Origin::Reference(reference) = &mut origin {
                    let ty::Ref(_, pointee, mutability) = target_ty.kind() else {
                        return Some(Origin::Unknown(Unknown::new(
                            DurableUnknownReason::Stored,
                            span,
                        )));
                    };
                    if let DurableOriginKind::Copy = reference.kind {
                        reference.target.projection.push(DurableElem::Deref);
                        reference.kind = DurableOriginKind::Borrow(borrow_kind(mutability));
                    }
                    reference.target.projection.push(DurableElem::Unsize(pointee));
                }
                Some(origin)
            }
            Rvalue::Aggregate(AggregateKind::Coroutine(def_id, _), operands)
                if self.tcx.coroutine_is_durable(*def_id) =>
            {
                self.future_origin(
                    state,
                    self.is_tracked_place(destination),
                    operands.iter().map(|operand| (operand, span)),
                    self.tcx.coroutine_external_upvars(*def_id),
                )
            }
            _ => self
                .is_tracked_place(destination)
                .then(|| Origin::Unknown(Unknown::new(DurableUnknownReason::Stored, span))),
        }
    }

    fn operand_origin(
        &self,
        state: &State<'tcx>,
        operand: &Operand<'tcx>,
        span: Span,
    ) -> Option<Origin<'tcx>> {
        let ty = operand.ty(self.body, self.tcx);
        match operand {
            Operand::Copy(place) | Operand::Move(place) => {
                if let Some(local) = place.as_local()
                    && let Some(origin) = state.get(&local)
                {
                    return Some(origin.clone());
                }
                is_tracked(ty).then(|| {
                    let origin = self
                        .resolve(state, *place, span)
                        .and_then(|target| self.load(state, target, ty, span));
                    origin.unwrap_or_else(Origin::Unknown)
                })
            }
            Operand::Constant(constant) => is_tracked(ty).then(|| {
                if !self.consists_of_references(ty) {
                    return Origin::Unknown(Unknown::new(DurableUnknownReason::Stored, span));
                }
                let target = Target {
                    root: DurableRoot::Const(constant.const_),
                    projection: Vec::new(),
                    through_mut: false,
                    via: None,
                };
                Origin::Reference(Reference { target, kind: DurableOriginKind::Copy })
            }),
            Operand::RuntimeChecks(_) => None,
        }
    }

    /// Whether values of this type can be restored by copying them from where they came from.
    fn consists_of_references(&self, ty: Ty<'tcx>) -> bool {
        let typing_env = self.body.typing_env(self.tcx);
        ty.is_ref()
            || ty.is_raw_ptr()
            || self.tcx.type_is_copy_modulo_regions(typing_env, ty)
                && ty.is_freeze(self.tcx, typing_env)
    }

    /// The origin of the value that is stored at `target`.
    fn load(
        &self,
        state: &State<'tcx>,
        mut target: Target<'tcx>,
        ty: Ty<'tcx>,
        span: Span,
    ) -> Result<Origin<'tcx>, Unknown> {
        let stored = Unknown::new(DurableUnknownReason::Stored, span);
        if let DurableRoot::Base(DurableBase::Local(local)) = target.root {
            let origin = state.get(&local).ok_or(stored)?;
            if target.projection.is_empty() {
                return Ok(origin.clone());
            }
            match origin {
                Origin::Reference(reference) if reference.kind == DurableOriginKind::Copy => {
                    target = reference.target.join(target.projection);
                }
                Origin::Unknown(unknown) => return Err(*unknown),
                _ => return Err(stored),
            }
        }

        if target.through_mut {
            return Err(Unknown::new(DurableUnknownReason::Load, span));
        }
        match ty.kind() {
            ty::Ref(_, _, mutability) => {
                target.projection.push(DurableElem::Deref);
                target.through_mut = mutability.is_mut();
                target.via = None;
                let kind = DurableOriginKind::Borrow(borrow_kind(mutability));
                Ok(Origin::Reference(Reference { target, kind }))
            }
            _ if self.consists_of_references(ty)
                && (!ty.is_raw_ptr() || matches!(target.root, DurableRoot::Const(_))) =>
            {
                target.via = None;
                Ok(Origin::Reference(Reference { target, kind: DurableOriginKind::Copy }))
            }
            _ => Err(stored),
        }
    }

    /// Finds out which place `place` refers to at the moment.
    fn resolve(
        &self,
        state: &State<'tcx>,
        place: Place<'tcx>,
        span: Span,
    ) -> Result<Target<'tcx>, Unknown> {
        let mut projection = place.iter_projections();
        let mut target = Target {
            root: DurableRoot::Base(DurableBase::Local(place.local)),
            projection: Vec::new(),
            through_mut: false,
            via: None,
        };
        if place.local == ty::CAPTURE_STRUCT_LOCAL {
            let Some((_, ProjectionElem::Field(index, _))) = projection.next() else {
                return Err(Unknown::new(DurableUnknownReason::Stored, span));
            };
            target.root = DurableRoot::Argument(index);
        } else if let Some(Origin::Alias(alias)) = state.get(&place.local) {
            target = alias.clone();
        }

        for (base, elem) in projection {
            let base_ty = base.ty(self.body, self.tcx).ty;
            match elem {
                ProjectionElem::Deref if base_ty.is_box() => {
                    target.projection.push(DurableElem::Deref);
                }
                ProjectionElem::Deref => {
                    let is_mut = match base_ty.kind() {
                        ty::Ref(_, _, mutability) | ty::RawPtr(_, mutability) => {
                            mutability.is_mut()
                        }
                        _ => return Err(Unknown::new(DurableUnknownReason::Stored, span)),
                    };
                    target = self.deref(state, target, is_mut, span)?;
                }
                ProjectionElem::Field(..) if base_ty.is_union() => {
                    return Err(Unknown::new(DurableUnknownReason::Stored, span));
                }
                ProjectionElem::Field(index, _) => {
                    target.projection.push(DurableElem::Field(index));
                }
                ProjectionElem::Downcast(_, index) => {
                    target.projection.push(DurableElem::Downcast(index));
                }
                ProjectionElem::ConstantIndex { offset, from_end, .. }
                    if let ty::Array(_, len) = base_ty.kind()
                        && let Some(len) = len.try_to_target_usize(self.tcx) =>
                {
                    let index = if from_end { len - offset } else { offset };
                    target.projection.push(DurableElem::Index(index));
                }
                ProjectionElem::ConstantIndex { .. }
                | ProjectionElem::Index(_)
                | ProjectionElem::Subslice { .. } => {
                    return Err(Unknown::new(DurableUnknownReason::Index, span));
                }
                ProjectionElem::OpaqueCast(_) => {}
                _ => return Err(Unknown::new(DurableUnknownReason::Stored, span)),
            }
        }
        Ok(target)
    }

    /// Follows the reference that is stored at `target`.
    fn deref(
        &self,
        state: &State<'tcx>,
        mut target: Target<'tcx>,
        is_mut: bool,
        span: Span,
    ) -> Result<Target<'tcx>, Unknown> {
        let stored = Unknown::new(DurableUnknownReason::Stored, span);
        let mut via = None;
        if let DurableRoot::Base(DurableBase::Local(local)) = target.root {
            let reference = match state.get(&local).ok_or(stored)? {
                Origin::Reference(reference) => reference,
                Origin::Unknown(unknown) => return Err(*unknown),
                Origin::Alias(_) | Origin::Future(_) => return Err(stored),
            };
            let is_reference = target.projection.is_empty();
            if is_reference && let DurableOriginKind::Borrow(_) = reference.kind {
                let mut pointee = reference.target.clone();
                if is_mut {
                    pointee.via = Some(Via { local, prefix: pointee.projection.len() });
                }
                return Ok(pointee);
            }
            if reference.kind != DurableOriginKind::Copy {
                return Err(stored);
            }
            if is_reference && is_mut {
                via = Some(local);
            }
            target = reference.target.join(target.projection);
        }

        if target.through_mut {
            return Err(Unknown::new(DurableUnknownReason::Load, span));
        }
        target.projection.push(DurableElem::Deref);
        target.through_mut = is_mut;
        target.via = via.map(|local| Via { local, prefix: target.projection.len() });
        Ok(target)
    }

    fn call_origin(
        &self,
        state: &State<'tcx>,
        func: &Operand<'tcx>,
        args: &[Spanned<Operand<'tcx>>],
        destination: Place<'tcx>,
        span: Span,
    ) -> Option<Origin<'tcx>> {
        let tcx = self.tcx;
        let is_tracked = self.is_tracked_place(destination);
        let unknown = Origin::Unknown(Unknown::new(DurableUnknownReason::Call, span));
        let Some((def_id, _)) = func.const_fn_def() else { return is_tracked.then_some(unknown) };

        // This returns the same value if it is a future.
        if tcx.is_lang_item(def_id, LangItem::IntoFutureIntoFuture)
            && let [arg] = args
            && let Some(origin @ (Origin::Future(_) | Origin::Unknown(_))) =
                self.operand_origin(state, &arg.node, span)
        {
            return Some(origin);
        }

        // It is not known which function implements a method of a trait.
        if !tcx.asyncness(def_id).is_async()
            || tcx.trait_of_assoc(def_id).is_some()
            || !find_attr!(tcx, def_id, Durable { .. })
        {
            return is_tracked.then_some(unknown);
        }

        let external_args = tcx.durable_external_args(def_id);
        let args = args.iter().map(|arg| (&arg.node, arg.span));
        self.future_origin(state, is_tracked, args, external_args)
    }

    /// The origin of a durable future that is created with these arguments or captures.
    fn future_origin<'op>(
        &self,
        state: &State<'tcx>,
        is_tracked: bool,
        args: impl Iterator<Item = (&'op Operand<'tcx>, Span)>,
        external_args: &[bool],
    ) -> Option<Origin<'tcx>>
    where
        'tcx: 'op,
    {
        if !is_tracked && !external_args.contains(&true) {
            return None;
        }
        let references = args.zip(external_args).map(|((arg, span), &is_external)| {
            if !is_external {
                return Ok(None);
            }
            match self.operand_origin(state, arg, span) {
                Some(Origin::Reference(reference)) => Ok(Some(reference)),
                Some(Origin::Unknown(unknown)) => Err(unknown),
                _ => Err(Unknown::new(DurableUnknownReason::Stored, span)),
            }
        });
        Some(references.collect::<Result<_, _>>().map_or_else(Origin::Unknown, Origin::Future))
    }

    fn suspend(&self, state: &State<'tcx>, live: DenseBitSet<Local>) -> SuspendedLocals<'tcx> {
        let empty = || DenseBitSet::new_empty(self.body.local_decls.len());
        let mut suspended = SuspendedLocals {
            needed: empty(),
            references: empty(),
            futures: empty(),
            unknown: FxIndexMap::default(),
            origins: Vec::new(),
        };

        let mut worklist: Vec<Local> = live.iter().collect();
        while let Some(local) = worklist.pop() {
            if !suspended.needed.insert(local) {
                continue;
            }
            let mut add_root = |reference: &Reference<'tcx>| {
                if let DurableRoot::Base(DurableBase::Local(root)) = reference.target.root {
                    worklist.push(root);
                }
            };
            match state.get(&local) {
                Some(Origin::Reference(reference)) => {
                    add_root(reference);
                    suspended.references.insert(local);
                }
                Some(Origin::Future(args)) => {
                    args.iter().flatten().for_each(add_root);
                    suspended.futures.insert(local);
                }
                Some(Origin::Unknown(unknown)) => {
                    suspended.unknown.insert(local, *unknown);
                }
                Some(Origin::Alias(_)) => {
                    let span = self.body.local_decls[local].source_info.span;
                    let unknown = Unknown::new(DurableUnknownReason::Stored, span);
                    suspended.unknown.insert(local, unknown);
                }
                None if self.tracked.contains(local) => {
                    let span = self.body.local_decls[local].source_info.span;
                    let unknown = Unknown::new(DurableUnknownReason::Stored, span);
                    suspended.unknown.insert(local, unknown);
                }
                None => {}
            }
        }

        // To borrow a place again invalidates shared references to it, but not the other way round.
        let (mutable, shared): (Vec<Local>, Vec<Local>) =
            suspended.needed.iter().partition(|local| match state.get(local) {
                Some(Origin::Reference(reference)) => reference.is_mut(),
                Some(Origin::Future(args)) => args.iter().flatten().any(Reference::is_mut),
                _ => false,
            });
        let mut visited = empty();
        for local in mutable.into_iter().chain(shared) {
            self.order_origins(state, &mut suspended, &mut visited, local);
        }
        suspended
    }

    /// Adds the references in `local`, after everything that they depend on.
    fn order_origins(
        &self,
        state: &State<'tcx>,
        suspended: &mut SuspendedLocals<'tcx>,
        visited: &mut DenseBitSet<Local>,
        local: Local,
    ) {
        if !visited.insert(local) {
            return;
        }
        let references: Vec<_> = match state.get(&local) {
            Some(Origin::Reference(reference)) => vec![(None, reference)],
            Some(Origin::Future(args)) => args
                .iter()
                .enumerate()
                .filter_map(|(index, arg)| Some((Some(index.into()), arg.as_ref()?)))
                .collect(),
            _ => return,
        };
        let mut origins = Vec::new();
        for (argument, reference) in references {
            let origin = self.live_origin(state, &suspended.needed, reference);
            if let DurableRoot::Base(DurableBase::Local(root)) = origin.root {
                self.order_origins(state, suspended, visited, root);
            }
            origins.push(DurableReference {
                base: DurableBase::Local(local),
                argument,
                name: user_name(self.body, local).filter(|_| argument.is_none()),
                path: self.describe(&reference.target),
                origin,
            });
        }
        suspended.origins.extend(origins);
    }

    /// Derives the reference from the mutable one that it was derived from, if that is still alive.
    fn live_origin(
        &self,
        state: &State<'tcx>,
        needed: &DenseBitSet<Local>,
        reference: &Reference<'tcx>,
    ) -> DurableOrigin<'tcx> {
        let Reference { target, kind } = reference;
        let parent =
            ancestors(state, target.via).into_iter().find(|via| needed.contains(via.local));
        match parent {
            Some(via) => {
                let mut projection = vec![DurableElem::Deref];
                projection.extend_from_slice(&target.projection[via.prefix..]);
                let root = DurableRoot::Base(DurableBase::Local(via.local));
                DurableOrigin { root, projection, kind: *kind }
            }
            None => DurableOrigin {
                root: target.root.clone(),
                projection: target.projection.clone(),
                kind: *kind,
            },
        }
    }

    /// A description like `order.items`. It only depends on the source of the function.
    fn describe(&self, target: &Target<'tcx>) -> Symbol {
        let tcx = self.tcx;
        let (mut path, ty) = match &target.root {
            DurableRoot::Base(DurableBase::Local(local)) => {
                let name = user_name(self.body, *local);
                let name = name.map_or_else(|| "<temp>".to_owned(), |name| name.to_string());
                (name, self.body.local_decls[*local].ty)
            }
            DurableRoot::Base(DurableBase::Field(_)) => unreachable!(),
            DurableRoot::Argument(index) => {
                let (name, _) = captures(tcx, self.body).0[*index];
                let ty::Coroutine(_, args) =
                    self.body.local_decls[ty::CAPTURE_STRUCT_LOCAL].ty.kind()
                else {
                    unreachable!()
                };
                (name.to_string(), args.as_coroutine().upvar_tys()[index.as_usize()])
            }
            DurableRoot::Const(constant) => ("<const>".to_owned(), constant.ty()),
        };

        let mut place_ty = PlaceTy::from_ty(ty);
        for elem in &target.projection {
            place_ty = match *elem {
                DurableElem::Deref => {
                    PlaceTy::from_ty(place_ty.ty.builtin_deref(true).expect("deref of no pointer"))
                }
                DurableElem::Field(index) => {
                    let name = match place_ty.ty.kind() {
                        ty::Adt(def, _) => {
                            let variant =
                                place_ty.variant_index.unwrap_or(rustc_abi::FIRST_VARIANT);
                            def.variant(variant).fields[index].name.to_string()
                        }
                        _ => index.as_usize().to_string(),
                    };
                    path.push_str(&format!(".{name}"));
                    PlaceTy::from_ty(field_ty(tcx, self.body.typing_env(tcx), place_ty, index))
                }
                DurableElem::Downcast(index) => {
                    if let ty::Adt(def, _) = place_ty.ty.kind() {
                        path.push_str(&format!(".{}", def.variant(index).name));
                    }
                    PlaceTy { ty: place_ty.ty, variant_index: Some(index) }
                }
                DurableElem::Index(index) => {
                    path.push_str(&format!("[{index}]"));
                    PlaceTy::from_ty(place_ty.ty.builtin_index().expect("index into no array"))
                }
                DurableElem::Unsize(ty) => PlaceTy::from_ty(ty),
            };
        }
        Symbol::intern(&path)
    }
}

/// The type of a field of `place_ty`, which may be a variant.
pub(crate) fn field_ty<'tcx>(
    tcx: TyCtxt<'tcx>,
    typing_env: ty::TypingEnv<'tcx>,
    place_ty: PlaceTy<'tcx>,
    index: rustc_abi::FieldIdx,
) -> Ty<'tcx> {
    let ty = PlaceTy::field_ty(tcx, place_ty.ty, place_ty.variant_index, index);
    tcx.try_normalize_erasing_regions(typing_env, ty)
        .unwrap_or_else(|_| tcx.erase_and_anonymize_regions(ty.skip_norm_wip()))
}

impl<'tcx> Target<'tcx> {
    /// Appends a projection of the value that is stored here.
    fn join(&self, projection: Vec<DurableElem<'tcx>>) -> Self {
        let mut target = self.clone();
        target.projection.extend(projection);
        target
    }
}

impl<'tcx> Reference<'tcx> {
    fn is_mut(&self) -> bool {
        matches!(self.kind, DurableOriginKind::Borrow(BorrowKind::Mut { .. }))
    }
}

fn borrow_kind(mutability: ty::Mutability) -> BorrowKind {
    match mutability {
        ty::Mutability::Not => BorrowKind::Shared,
        ty::Mutability::Mut => BorrowKind::Mut { kind: MutBorrowKind::Default },
    }
}

fn is_tracked(ty: Ty<'_>) -> bool {
    ty.is_raw_ptr() || ty.has_free_regions() || ty.has_erased_regions()
}

pub(super) fn user_name(body: &Body<'_>, local: Local) -> Option<Symbol> {
    body.var_debug_info.iter().find_map(|info| match info.value {
        VarDebugInfoContents::Place(place) if place.as_local() == Some(local) => Some(info.name),
        _ => None,
    })
}

fn for_each_via<'tcx>(state: &mut State<'tcx>, mut f: impl FnMut(&mut Option<Via>)) {
    for origin in state.values_mut() {
        match origin {
            Origin::Reference(reference) => f(&mut reference.target.via),
            Origin::Future(args) => {
                args.iter_mut().flatten().for_each(|reference| f(&mut reference.target.via));
            }
            Origin::Alias(target) => f(&mut target.via),
            Origin::Unknown(_) => {}
        }
    }
}

/// Forgets about `local`, because it does not hold this value anymore.
fn remove<'tcx>(state: &mut State<'tcx>, local: Local) {
    let parent = match state.shift_remove(&local) {
        Some(Origin::Reference(reference)) => reference.target.via,
        _ => None,
    };
    for_each_via(state, |via| {
        if via.is_some_and(|via| via.local == local) {
            *via = parent;
        }
    });
}

/// All mutable references that something was derived from, starting with the closest one.
fn ancestors<'tcx>(state: &State<'tcx>, mut via: Option<Via>) -> Vec<Via> {
    let mut ancestors = Vec::new();
    while let Some(next) = via
        && !ancestors.contains(&next)
    {
        ancestors.push(next);
        via = match state.get(&next.local) {
            Some(Origin::Reference(reference)) => reference.target.via,
            _ => None,
        };
    }
    ancestors
}

/// Returns whether `state` has changed.
fn join<'tcx>(state: &mut State<'tcx>, other: &State<'tcx>) -> bool {
    let old = state.clone();
    for (&local, other_origin) in other {
        // If a local is only initialized on one path then nothing can use it afterwards.
        let Some(origin) = old.get(&local) else {
            state.insert(local, other_origin.clone());
            continue;
        };
        if origin == other_origin {
            continue;
        }

        let join_references = |reference: &Reference<'tcx>, other_reference: &Reference<'tcx>| {
            let mut joined = reference.clone();
            // If these are different then one of them is not alive anymore.
            let other_ancestors = ancestors(other, other_reference.target.via);
            joined.target.via = ancestors(&old, reference.target.via)
                .into_iter()
                .find(|via| other_ancestors.contains(via));
            let mut expected = other_reference.clone();
            expected.target.via = joined.target.via;
            (joined == expected).then_some(joined)
        };
        let joined = match (origin, other_origin) {
            (Origin::Unknown(unknown), _) | (_, Origin::Unknown(unknown)) => {
                Some(Origin::Unknown(*unknown))
            }
            (Origin::Reference(reference), Origin::Reference(other)) => {
                join_references(reference, other).map(Origin::Reference)
            }
            (Origin::Future(args), Origin::Future(other)) if args.len() == other.len() => args
                .iter()
                .zip(other)
                .map(|args| match args {
                    (Some(arg), Some(other)) => join_references(arg, other).map(Some),
                    (None, None) => Some(None),
                    _ => None,
                })
                .collect::<Option<_>>()
                .map(Origin::Future),
            _ => None,
        };
        let joined = joined
            .unwrap_or(Origin::Unknown(Unknown { reason: DurableUnknownReason::ControlFlow }));
        state.insert(local, joined);
    }
    *state != old
}
