//! Support for coroutines of `#[durable]` items, whose state can be saved between polls.
//!
//! The coroutine layout tells which locals are stored at a suspension point, but not if they still
//! hold a value: a local that is conditionally moved is stored together with its drop flag, and only
//! the latter tells whether there is something to save. Once the coroutine has been transformed this
//! relation is lost, so it is recorded here while it is still known:
//!
//! - Drop elaboration computes a [`DurableInitState`] on the MIR that it is about to change, and then
//!   adds the drop flags that it has created.
//! - The state transform combines it with the coroutine layout to a [`DurableLayout`]. This is what
//!   the `Durable` shims are built from.

use rustc_abi::{FieldIdx, VariantIdx};
use rustc_data_structures::fx::{FxIndexMap, FxIndexSet};
use rustc_errors::ErrorGuaranteed;
use rustc_hir::def_id::DefId;
use rustc_index::IndexVec;
use rustc_index::bit_set::{BitMatrix, DenseBitSet, MixedBitSet};
use rustc_middle::mir::interpret::Scalar;
use rustc_middle::mir::visit::{PlaceContext, Visitor};
use rustc_middle::mir::*;
use rustc_middle::ty::{self, CoroutineArgs, CoroutineArgsExt, Ty, TyCtxt, Upcast};
use rustc_mir_dataflow::impls::{MaybeInitializedPlaces, MaybeUninitializedPlaces};
use rustc_mir_dataflow::move_paths::{LookupResult, MoveData, MovePathIndex};
use rustc_mir_dataflow::{
    Analysis, MaybeReachable, ResultsCursor, move_path_children_matching, on_all_children_bits,
};
use rustc_span::{Span, Symbol, span_bug, sym};
use rustc_trait_selection::infer::TyCtxtInferExt as _;
use rustc_trait_selection::traits::query::evaluate_obligation::InferCtxtExt as _;
use rustc_trait_selection::traits::{Obligation, ObligationCause};
use tracing::instrument;

use crate::diagnostics;
use crate::patch::MirPatch;

mod captures;
mod names;
mod origins;

use captures::{captures, move_captures_to_locals};
use names::Names;
pub(crate) use origins::field_ty;
use origins::{SuspendedLocals, suspended_locals};

/// Computes which locals are initialized at the suspension points of `body`, if it is the body of a
/// durable coroutine. This has to run on the MIR before drop elaboration. See
/// [`move_captures_to_locals`] and [`guard_moved_contents`] for how it changes `body`.
#[instrument(level = "debug", skip(tcx, body), ret)]
pub(crate) fn compute_durable_init_state<'tcx>(
    tcx: TyCtxt<'tcx>,
    body: &mut Body<'tcx>,
) -> Option<DurableInitState<'tcx>> {
    if body.coroutine.is_none() || !tcx.coroutine_is_durable(body.source.def_id()) {
        return None;
    }

    let captures = move_captures_to_locals(tcx, body);
    keep_external_upvars(tcx, body);
    let mut tainted = check_upvars(tcx, body);
    let mut suspended = suspended_locals(tcx, body);

    // Drop elaboration does not care about types without drop glue. However, parts of them may have
    // been moved as well, so we have to track them here.
    let move_data = MoveData::gather_moves(body, tcx, |_| true);
    let mut analysis = InitAnalysis::new(tcx, body, &move_data);

    let mut suspension_points = Vec::new();
    let mut guards: FxIndexMap<Local, Guard> = FxIndexMap::default();
    let mut drop_flags = Vec::new();
    let mut new_locals = body.local_decls.len()..;
    let mut reported = FxIndexSet::default();
    for (block, data) in body.basic_blocks.iter_enumerated() {
        let TerminatorKind::Yield { .. } = data.terminator.kind else { continue };

        analysis.seek_before_terminator(block);
        let suspended = suspended.swap_remove(&block).unwrap();
        let locals = body.local_decls.indices().map(|local| {
            // Memory for borrowed locals is reserved as long as they exist, but there is nothing to
            // save once neither the local nor a reference to it is used anymore.
            if !suspended.needed.contains(local) {
                return DurableLocal::Uninit;
            }
            if suspended.references.contains(local) {
                return DurableLocal::Reference;
            }

            let intact = match analysis.local_state(block, local) {
                LocalState::Init => return DurableLocal::Init,
                LocalState::Uninit => return DurableLocal::Uninit,
                LocalState::MaybeInit => return DurableLocal::MaybeInit { drop_flag: None },
                LocalState::PartiallyInit => return DurableLocal::PartiallyInit,
                LocalState::Emptied => false,
                LocalState::MaybeEmptied => true,
            };

            let guard = guards.entry(local).or_insert_with(|| {
                let guard = Guard {
                    intact: Local::from_usize(new_locals.next().unwrap()),
                    stored: Local::from_usize(new_locals.next().unwrap()),
                    suspended_at: Vec::new(),
                };
                drop_flags.extend([(guard.intact, local), (guard.stored, local)]);
                guard
            });
            guard.suspended_at.push(body.terminator_loc(block));
            if intact {
                DurableLocal::MaybeInit { drop_flag: Some(guard.stored) }
            } else {
                DurableLocal::Uninit
            }
        });
        let locals: IndexVec<Local, DurableLocal> = locals.collect();
        let source_info = data.terminator.source_info;
        if tainted.is_none() || !reported.is_empty() {
            let span = source_info.span;
            tainted = check_suspended_locals(tcx, body, span, &suspended, &locals, &mut reported)
                .or(tainted);
        }
        let mut references = suspended.origins;
        // The coroutine may still have to drop a future that has been moved before.
        references.retain(|reference| {
            !matches!(reference.base, DurableBase::Local(base) if locals[base] == DurableLocal::Uninit)
        });
        suspension_points.push(DurableSuspensionPoint { source_info, locals, references });
    }

    let guards: Vec<_> = guards
        .into_iter()
        .map(|(local, guard)| {
            let partial_moves = analysis.partial_moves.swap_remove(&local).unwrap();
            (local, guard, partial_moves.moves, partial_moves.inits)
        })
        .collect();
    guard_moved_contents(tcx, body, guards);
    body.tainted_by_errors = body.tainted_by_errors.or(tainted);
    Some(DurableInitState { suspension_points, drop_flags, captures })
}

/// The coroutine that `body` belongs to. This is also correct for by-move bodies of async closures.
fn coroutine_def_id(body: &Body<'_>) -> Option<DefId> {
    match body.local_decls[ty::CAPTURE_STRUCT_LOCAL].ty.kind() {
        ty::Coroutine(def_id, _) => Some(def_id),
        _ => None,
    }
}

/// References from outside are needed whenever the references of a coroutine are restored. This is not
/// only done after the coroutine has been restored, but also after it has been saved, in any state. So
/// they have to stay where they are, as upvars, even though the coroutine moves all of its upvars into
/// locals when it starts. This turns these moves into reborrows.
fn keep_external_upvars<'tcx>(tcx: TyCtxt<'tcx>, body: &mut Body<'tcx>) {
    let Some(coroutine) = coroutine_def_id(body) else { return };
    let external_upvars = tcx.coroutine_external_upvars(coroutine);
    let local_decls = &body.local_decls;
    for data in body.basic_blocks.as_mut_preserves_cfg() {
        for statement in &mut data.statements {
            if let StatementKind::Assign((_, rvalue)) = &mut statement.kind
                && let Rvalue::Use(Operand::Move(place), _) = *rvalue
                && place.local == ty::CAPTURE_STRUCT_LOCAL
                && let [ProjectionElem::Field(index, ty)] = place.projection[..]
                && external_upvars.get(index.as_usize()) == Some(&true)
            {
                *rvalue = match ty.kind() {
                    ty::Ref(region, _, ty::Mutability::Mut) => {
                        let kind = BorrowKind::Mut { kind: MutBorrowKind::Default };
                        Rvalue::Ref(region, kind, tcx.mk_place_deref(place))
                    }
                    _ => Rvalue::Use(Operand::Copy(place), WithRetag::Yes),
                };
            }
        }
        if let TerminatorKind::Call { args, .. } = &data.terminator.kind {
            for arg in args {
                if let Operand::Move(place) = arg.node
                    && place.local == ty::CAPTURE_STRUCT_LOCAL
                {
                    span_bug!(
                        local_decls[place.local].source_info.span,
                        "argument moved by a call"
                    );
                }
            }
        }
    }
}

/// Whether the values of this type are `Durable` without references from outside. Returns `None` if they
/// are not even `Durable`, or if there is no such trait.
fn is_owned<'tcx>(tcx: TyCtxt<'tcx>, body: &Body<'tcx>, ty: Ty<'tcx>) -> Option<bool> {
    let items = tcx.lang_items();
    let durable_trait = items.durable_trait()?;
    let (refs, owned) = (items.durable_refs()?, items.durable_refs_owned()?);

    let (infcx, param_env) = tcx.infer_ctxt().build_with_typing_env(body.typing_env(tcx));
    let holds = |predicate: ty::Clause<'tcx>| {
        let obligation = Obligation::new(tcx, ObligationCause::dummy(), param_env, predicate);
        infcx.predicate_must_hold_modulo_regions(&obligation)
    };
    if !holds(ty::TraitRef::new(tcx, durable_trait, [ty]).upcast(tcx)) {
        return None;
    }
    let projection = ty::ProjectionClause {
        projection_term: ty::AliasTerm::new(
            tcx,
            ty::AliasTermKind::ProjectionTy { def_id: refs },
            [ty],
        ),
        term: tcx.type_of(owned).instantiate_identity().skip_norm_wip().into(),
    };
    Some(holds(projection.upcast(tcx)))
}

/// Reports an error for each upvar that has to be saved, but depends on references from outside. Only
/// references themselves are provided by whoever restores the coroutine.
fn check_upvars<'tcx>(tcx: TyCtxt<'tcx>, body: &Body<'tcx>) -> Option<ErrorGuaranteed> {
    let ty::Coroutine(coroutine, args) = body.local_decls[ty::CAPTURE_STRUCT_LOCAL].ty.kind()
    else {
        return None;
    };
    let (names, _) = captures(tcx, body);
    let external_upvars = tcx.coroutine_external_upvars(coroutine);
    let upvar_tys = args.as_coroutine().upvar_tys();
    let mut guar = None;
    for ((ty, &is_external), &(_, span)) in upvar_tys.iter().zip(external_upvars).zip(&names) {
        if !is_external && is_owned(tcx, body, ty) == Some(false) {
            guar = Some(tcx.dcx().emit_err(diagnostics::DurableUpvarNotOwned { span, ty }));
        }
    }
    guar
}

/// Reports an error for each local that is stored at a suspension point, but cannot be restored. What
/// is an error because of its type alone has already been found by the trait system.
fn check_suspended_locals<'tcx>(
    tcx: TyCtxt<'tcx>,
    body: &Body<'tcx>,
    suspension_span: Span,
    suspended: &SuspendedLocals<'tcx>,
    locals: &IndexVec<Local, DurableLocal>,
    reported: &mut FxIndexSet<Local>,
) -> Option<ErrorGuaranteed> {
    let mut guar = None;

    for reference in &suspended.origins {
        // A future that has been moved does not need its arguments.
        if let DurableBase::Local(base) = reference.base
            && locals[base] != DurableLocal::Uninit
            && let DurableRoot::Base(DurableBase::Local(root)) = reference.origin.root
            && !matches!(locals[root], DurableLocal::Init | DurableLocal::Reference)
            && reported.insert(root)
        {
            let span = body.local_decls[root].source_info.span;
            let path = reference.path;
            let error = diagnostics::DurableReferenceToMoved { span, suspension_span, path };
            guar = Some(tcx.dcx().emit_err(error));
        }
    }

    if tcx.lang_items().durable_trait().is_none() {
        // There is nothing that could save this future.
        return guar;
    }
    for local in suspended.needed.iter() {
        if suspended.references.contains(local)
            || suspended.futures.contains(local)
            || locals[local] == DurableLocal::Uninit
        {
            continue;
        }
        let LocalDecl { ty, source_info, .. } = body.local_decls[local];
        let is_owned = is_owned(tcx, body, ty);
        if is_owned == Some(true) || !reported.insert(local) {
            continue;
        }

        let span = source_info.span;
        guar = Some(if let Some(unknown) = suspended.unknown.get(&local) {
            let reason = unknown.reason;
            tcx.dcx().emit_err(diagnostics::DurableUnknownOrigin {
                span,
                suspension_span,
                ty,
                reason,
            })
        } else if is_owned == Some(false) {
            tcx.dcx().emit_err(diagnostics::DurableNotOwned { span, suspension_span, ty })
        } else {
            tcx.dcx().span_delayed_bug(span, format!("`{ty}` is not `Durable`"))
        });
    }
    guar
}

/// What is known about a local at a suspension point.
enum LocalState {
    Init,
    Uninit,
    MaybeInit,
    /// Parts of it may have been moved, and it matters what is left of it.
    PartiallyInit,
    /// Everything has been moved out of it, apart from things that do not matter anymore.
    Emptied,
    /// Either `Init` or `Emptied` or `Uninit`.
    MaybeEmptied,
}

struct InitAnalysis<'a, 'tcx> {
    tcx: TyCtxt<'tcx>,
    body: &'a Body<'tcx>,
    move_data: &'a MoveData<'tcx>,
    inits: ResultsCursor<'a, 'tcx, MaybeInitializedPlaces<'a, 'tcx>>,
    uninits: ResultsCursor<'a, 'tcx, MaybeUninitializedPlaces<'a, 'tcx>>,
    partial_moves: FxIndexMap<Local, PartialMoves<'a, 'tcx>>,
}

impl<'a, 'tcx> InitAnalysis<'a, 'tcx> {
    fn new(tcx: TyCtxt<'tcx>, body: &'a Body<'tcx>, move_data: &'a MoveData<'tcx>) -> Self {
        let inits = MaybeInitializedPlaces::new(tcx, body, move_data)
            .exclude_inactive_in_otherwise()
            .skipping_unreachable_unwind()
            .iterate_to_fixpoint(tcx, body, Some("durable"))
            .into_results_cursor(body);
        let uninits = MaybeUninitializedPlaces::new(tcx, body, move_data)
            .mark_inactive_variants_as_uninit()
            .iterate_to_fixpoint(tcx, body, Some("durable"))
            .into_results_cursor(body);
        InitAnalysis { tcx, body, move_data, inits, uninits, partial_moves: FxIndexMap::default() }
    }

    fn seek_before_terminator(&mut self, block: BasicBlock) {
        let loc = self.body.terminator_loc(block);
        self.inits.seek_before_primary_effect(loc);
        self.uninits.seek_before_primary_effect(loc);
    }

    /// Returns the state before the terminator of `block`, which has to be the current position.
    fn local_state(&mut self, block: BasicBlock, local: Local) -> LocalState {
        let InitAnalysis { tcx, body, move_data, .. } = *self;
        // Only temporaries of `Derefer` have no move path, and they are never stored.
        let Some(path) = move_data.rev_lookup.find_local(local) else {
            return LocalState::Uninit;
        };

        let (mut maybe_init, mut maybe_uninit, mut paths) = (false, false, 0);
        on_all_children_bits(move_data, path, |child| {
            maybe_init |= self.inits.get().contains(child);
            maybe_uninit |= self.uninits.get().contains(child);
            paths += 1;
        });
        match (maybe_init, maybe_uninit, paths) {
            (false, _, _) => return LocalState::Uninit,
            (true, false, _) => return LocalState::Init,
            (true, true, 1) => return LocalState::MaybeInit,
            (true, true, _) => {}
        }

        let partial_moves = self
            .partial_moves
            .entry(local)
            .or_insert_with(|| PartialMoves::compute(tcx, body, move_data, local, path));
        let state = partial_moves.state_before_terminator(block);
        let Some(mut moved) = state.moved else {
            return if state.intact { LocalState::Init } else { LocalState::Uninit };
        };
        if let MaybeReachable::Reachable(inits) = self.inits.get() {
            on_all_children_bits(move_data, path, |child| {
                if !inits.contains(child) {
                    moved.remove(child);
                }
            });
        }
        if partial_moves.needs_drop(&moved, body.local_decls[local].ty, path)
            || is_used_after(body, block, local)
        {
            LocalState::PartiallyInit
        } else if state.intact {
            LocalState::MaybeEmptied
        } else {
            LocalState::Emptied
        }
    }
}

/// What can be in a local of which parts are moved somewhere.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PartialMoveState {
    /// It may be that nothing has been moved out of the local since it has been initialized.
    intact: bool,

    /// If anything else is possible, then these are the move paths that may still be initialized in
    /// that case. This is empty if the local is uninitialized.
    ///
    /// Different from the usual analysis, the path of an enum is not included if its contents have
    /// been moved, as this tells which variant is active. Each variant that has a path of its own is
    /// represented by that.
    moved: Option<MixedBitSet<MovePathIndex>>,
}

impl PartialMoveState {
    fn join(&mut self, other: &PartialMoveState) -> bool {
        let old = self.clone();
        self.intact |= other.intact;
        match (&mut self.moved, &other.moved) {
            (Some(this), Some(other)) => {
                this.union(other);
            }
            (this @ None, Some(other)) => *this = Some(other.clone()),
            (_, None) => {}
        }
        *self != old
    }
}

/// Tells the case that a local is intact apart from the case that its contents have been moved. The
/// usual analysis only knows for each part whether it may be initialized.
struct PartialMoves<'a, 'tcx> {
    tcx: TyCtxt<'tcx>,
    body: &'a Body<'tcx>,
    move_data: &'a MoveData<'tcx>,
    local: Local,
    path: MovePathIndex,
    /// The states at the start of each block.
    states: IndexVec<BasicBlock, PartialMoveState>,
    /// The locations before which the local is not intact anymore.
    moves: FxIndexSet<Location>,
    /// The locations after which the local is intact.
    inits: FxIndexSet<Location>,
}

impl<'a, 'tcx> PartialMoves<'a, 'tcx> {
    fn compute(
        tcx: TyCtxt<'tcx>,
        body: &'a Body<'tcx>,
        move_data: &'a MoveData<'tcx>,
        local: Local,
        path: MovePathIndex,
    ) -> Self {
        let mut this = PartialMoves {
            tcx,
            body,
            move_data,
            local,
            path,
            states: IndexVec::from_elem(PartialMoveState::default(), &body.basic_blocks),
            moves: FxIndexSet::default(),
            inits: FxIndexSet::default(),
        };

        let mut uninit = MixedBitSet::new_empty(move_data.move_paths.len());
        if local.index() <= body.arg_count {
            // There is no location where this is initialized, so do not claim that it is intact.
            uninit.insert_all();
        }
        this.states[START_BLOCK].moved = Some(uninit);

        let mut worklist = vec![START_BLOCK];
        while let Some(block) = worklist.pop() {
            let mut state = this.state_before_terminator(block);
            let loc = body.terminator_loc(block);
            this.apply_moves(&mut state, loc);

            let terminator = &body.basic_blocks[block].terminator;
            let call_return = match terminator.kind {
                TerminatorKind::Call { destination, target: Some(target), .. }
                    if destination.as_local() == Some(local) =>
                {
                    this.inits.insert(loc);
                    Some(target)
                }
                _ => None,
            };
            for successor in terminator.successors() {
                let mut state = state.clone();
                if call_return == Some(successor) {
                    state = PartialMoveState { intact: true, moved: None };
                } else {
                    this.apply_other_inits(&mut state, loc);
                }
                if this.states[successor].join(&state) {
                    worklist.push(successor);
                }
            }
        }
        this
    }

    fn state_before_terminator(&mut self, block: BasicBlock) -> PartialMoveState {
        let mut state = self.states[block].clone();
        let body = self.body;
        for (statement_index, statement) in body.basic_blocks[block].statements.iter().enumerate() {
            let loc = Location { block, statement_index };
            self.apply_moves(&mut state, loc);
            match &statement.kind {
                StatementKind::Assign((place, _)) if place.as_local() == Some(self.local) => {
                    self.inits.insert(loc);
                    state = PartialMoveState { intact: true, moved: None };
                }
                StatementKind::StorageLive(local) | StatementKind::StorageDead(local)
                    if *local == self.local =>
                {
                    self.moves.insert(loc);
                    let uninit = MixedBitSet::new_empty(self.move_data.move_paths.len());
                    state = PartialMoveState { intact: false, moved: Some(uninit) };
                }
                _ => self.apply_other_inits(&mut state, loc),
            }
        }
        state
    }

    fn is_part(&self, path: MovePathIndex) -> bool {
        self.move_data.base_local(path) == self.local
    }

    fn moved<'s>(&self, state: &'s mut PartialMoveState) -> &'s mut MixedBitSet<MovePathIndex> {
        let moved = state
            .moved
            .get_or_insert_with(|| MixedBitSet::new_empty(self.move_data.move_paths.len()));
        if std::mem::take(&mut state.intact) {
            on_all_children_bits(self.move_data, self.path, |child| {
                moved.insert(child);
            });
        }
        moved
    }

    fn apply_moves(&mut self, state: &mut PartialMoveState, loc: Location) {
        let move_data = self.move_data;
        for move_out in &move_data.move_out_loc_map[loc] {
            let path = move_out.move_path_index(move_data);
            if !self.is_part(path) {
                continue;
            }
            self.moves.insert(loc);
            let moved = self.moved(state);

            // If this is the field of an enum, then the other variants are not active.
            let mut child = path;
            while let Some(parent) = move_data.move_paths[child].parent {
                if let Some(ProjectionElem::Downcast(..)) =
                    move_data.move_paths[child].place.projection.last()
                {
                    moved.remove(parent);
                    let mut variant = move_data.move_paths[parent].first_child;
                    while let Some(path) = variant {
                        if path != child {
                            on_all_children_bits(move_data, path, |path| {
                                moved.remove(path);
                            });
                        }
                        variant = move_data.move_paths[path].next_sibling;
                    }
                }
                child = parent;
            }
            on_all_children_bits(move_data, path, |path| {
                moved.remove(path);
            });
        }

        // This is not a move, but there is nothing left either.
        if let Some(Terminator { kind: TerminatorKind::Drop { place, .. }, .. }) =
            self.body.stmt_at(loc).right()
            && let LookupResult::Exact(path) = move_data.rev_lookup.find(place.as_ref())
            && self.is_part(path)
        {
            self.moves.insert(loc);
            let moved = self.moved(state);
            on_all_children_bits(move_data, path, |path| {
                moved.remove(path);
            });
        }
    }

    /// Anything but an assignment to the whole local.
    fn apply_other_inits(&self, state: &mut PartialMoveState, loc: Location) {
        for &init in &self.move_data.init_loc_map[loc] {
            let path = self.move_data.inits[init].path;
            if self.is_part(path)
                && let Some(moved) = &mut state.moved
            {
                on_all_children_bits(self.move_data, path, |path| {
                    moved.insert(path);
                });
            }
        }
    }

    /// Whether there may be something in `path` that still has to be dropped, if `moved` are the
    /// initialized paths of [`PartialMoveState::moved`].
    fn needs_drop(
        &self,
        moved: &MixedBitSet<MovePathIndex>,
        ty: Ty<'tcx>,
        path: MovePathIndex,
    ) -> bool {
        let tcx = self.tcx;
        let typing_env = self.body.typing_env(tcx);
        let child = |path, cond: &dyn Fn(PlaceElem<'tcx>) -> bool| {
            move_path_children_matching(self.move_data, path, cond)
        };
        // A part without a move path is in the same state as what contains it.
        let part_needs_drop = |parent, part: Option<MovePathIndex>, ty: Ty<'tcx>| match part {
            Some(part) => self.needs_drop(moved, ty, part),
            None => moved.contains(parent) && ty.needs_drop(tcx, typing_env),
        };
        let field_needs_drop = |parent, (index, ty)| {
            let field = FieldIdx::from_usize(index);
            part_needs_drop(parent, child(parent, &|elem| elem.is_field_to(field)), ty)
        };

        match ty.kind() {
            ty::Adt(def, args)
                if !def.is_union() && !def.is_manually_drop() && !def.has_dtor(tcx) =>
            {
                def.variants().iter_enumerated().any(|(index, variant)| {
                    let mut fields = variant
                        .fields
                        .iter()
                        .map(|field| field.ty(tcx, args).skip_norm_wip())
                        .enumerate();
                    if !def.is_enum() {
                        return fields.any(|field| field_needs_drop(path, field));
                    }
                    match child(path, &|elem| elem.is_downcast_to(index)) {
                        Some(variant) => fields.any(|field| field_needs_drop(variant, field)),
                        None => {
                            moved.contains(path)
                                && fields.any(|(_, ty)| ty.needs_drop(tcx, typing_env))
                        }
                    }
                })
            }
            ty::Tuple(tys) => tys.iter().enumerate().any(|field| field_needs_drop(path, field)),
            ty::Array(ty, len)
                if self.move_data.move_paths[path].first_child.is_some()
                    && let Some(len) = len.try_to_target_usize(tcx) =>
            {
                (0..len).any(|index| {
                    let elem = child(path, &|elem| {
                        matches!(
                            elem,
                            ProjectionElem::ConstantIndex { offset, from_end: false, .. }
                                if offset == index
                        )
                    });
                    part_needs_drop(path, elem, ty)
                })
            }
            _ => moved.contains(path) && ty.needs_drop(tcx, typing_env),
        }
    }
}

/// The flags of a local that is handled by [`guard_moved_contents`].
struct Guard {
    /// Whether the local has been initialized and nothing has been moved out of it since.
    intact: Local,
    /// Whether the local was intact when the coroutine was suspended. Also true if the local has been
    /// initialized later, or if the coroutine has never been suspended.
    stored: Local,
    suspended_at: Vec<Location>,
}

/// Consider a value of which everything has been moved that needed to be dropped:
///
/// ```ignore (illustrative)
/// if let Some(x) = option && condition {
///     consume(x);
/// }
/// foo().await;
/// ```
///
/// Borrowck considers `option` to be initialized during the `.await`, except for its contents. When
/// it goes out of scope, drop elaboration may have to look at its discriminant to find out if there
/// is something to do. So it has to be stored, but if its contents have been moved then there is no
/// value that could be saved.
///
/// This gives each of these locals a flag that tells at run time if it is intact when it is
/// suspended, and makes its drops conditional on the flag. If it was not intact they would not have
/// had any effect, and now they do not even look at the local. So it does not matter anymore what it
/// contains.
///
/// `guards` consists of such locals together with the locations where they are moved and initialized.
fn guard_moved_contents<'tcx>(
    tcx: TyCtxt<'tcx>,
    body: &mut Body<'tcx>,
    guards: Vec<(Local, Guard, FxIndexSet<Location>, FxIndexSet<Location>)>,
) {
    if guards.is_empty() {
        return;
    }

    let mut patch = MirPatch::new(body);
    let bool_operand = |value| {
        Operand::const_from_scalar(tcx, tcx.types.bool, Scalar::from_bool(value), body.span)
    };
    let set_flag = |patch: &mut MirPatch<'tcx>, loc, flag: Local, value| {
        patch.add_assign(loc, flag.into(), Rvalue::Use(value, WithRetag::No));
    };

    let mut stored_flags = FxIndexMap::default();
    for (local, guard, moves, inits) in guards {
        let span = body.local_decls[local].source_info.span;
        assert_eq!(patch.new_temp(tcx.types.bool, span), guard.intact);
        assert_eq!(patch.new_temp(tcx.types.bool, span), guard.stored);
        stored_flags.insert(local, guard.stored);

        set_flag(&mut patch, Location::START, guard.intact, bool_operand(false));
        set_flag(&mut patch, Location::START, guard.stored, bool_operand(true));
        for loc in moves {
            set_flag(&mut patch, loc, guard.intact, bool_operand(false));
        }
        // These come after the moves because the same statement may do both.
        for loc in inits {
            let mut init_loc = loc;
            if let Some(terminator) = body.stmt_at(loc).right() {
                // Only on the edge for the successful return.
                let mut kind = terminator.kind.clone();
                let TerminatorKind::Call { target: Some(target), .. } = &mut kind else {
                    span_bug!(span, "{local:?} initialized by {kind:?}");
                };
                let edge = Terminator {
                    source_info: terminator.source_info,
                    kind: TerminatorKind::goto(*target),
                };
                let is_cleanup = body.basic_blocks[loc.block].is_cleanup;
                *target = patch.new_block(BasicBlockData::new(edge, is_cleanup));
                init_loc = Location { block: *target, statement_index: 0 };
                patch.patch_terminator(loc.block, kind);
            }
            set_flag(&mut patch, init_loc, guard.intact, bool_operand(true));
            set_flag(&mut patch, init_loc, guard.stored, bool_operand(true));
        }
        for loc in guard.suspended_at {
            set_flag(&mut patch, loc, guard.stored, Operand::Copy(guard.intact.into()));
        }
    }

    for (block, data) in body.basic_blocks.iter_enumerated() {
        if let TerminatorKind::Drop { place, target, .. } = &data.terminator.kind
            && let Some(flag) = place.as_local().and_then(|local| stored_flags.get(&local))
        {
            let drop_block =
                patch.new_block(BasicBlockData::new(data.terminator.clone(), data.is_cleanup));
            let discr = Operand::Copy((*flag).into());
            let targets = SwitchTargets::static_if(0, *target, drop_block);
            patch.patch_terminator(block, TerminatorKind::SwitchInt { discr, targets });
        }
    }

    patch.apply(body);
}

/// Whether anything but a drop may use `local` after the suspension point in `block`, before it gets
/// a new value.
fn is_used_after(body: &Body<'_>, block: BasicBlock, local: Local) -> bool {
    struct UseVisitor {
        local: Local,
        used: bool,
    }

    impl<'tcx> Visitor<'tcx> for UseVisitor {
        fn visit_local(&mut self, local: Local, context: PlaceContext, _: Location) {
            self.used |= local == self.local && context.is_use() && !context.is_drop();
        }
    }

    let mut visitor = UseVisitor { local, used: false };
    let mut reachable = DenseBitSet::new_empty(body.basic_blocks.len());
    let mut worklist: Vec<_> = body.basic_blocks[block].terminator.successors().collect();
    'blocks: while let Some(block) = worklist.pop() {
        if !reachable.insert(block) {
            continue;
        }

        let data = &body.basic_blocks[block];
        for (statement_index, statement) in data.statements.iter().enumerate() {
            let loc = Location { block, statement_index };
            match &statement.kind {
                StatementKind::StorageDead(other) | StatementKind::StorageLive(other)
                    if *other == local =>
                {
                    continue 'blocks;
                }
                StatementKind::Assign((place, rvalue)) if place.as_local() == Some(local) => {
                    visitor.visit_rvalue(rvalue, loc);
                    if visitor.used {
                        return true;
                    }
                    continue 'blocks;
                }
                _ => visitor.visit_statement(statement, loc),
            }
        }
        let loc = Location { block, statement_index: data.statements.len() };
        visitor.visit_terminator(&data.terminator, loc);
        if visitor.used {
            return true;
        }
        worklist.extend(data.terminator.successors());
    }
    false
}

/// Adds the drop flags that were created by drop elaboration to `state`.
pub(crate) fn record_drop_flags<'tcx>(
    state: &mut DurableInitState<'tcx>,
    move_data: &MoveData<'tcx>,
    drop_flags: &IndexVec<MovePathIndex, Option<Local>>,
) {
    for (path, flag) in drop_flags.iter_enumerated() {
        if let Some(flag) = *flag {
            state.drop_flags.push((flag, move_data.move_paths[path].place.local));
        }
    }

    for suspension_point in &mut state.suspension_points {
        for (local, state) in suspension_point.locals.iter_enumerated_mut() {
            if let DurableLocal::MaybeInit { drop_flag: drop_flag @ None } = state
                && let Some(path) = move_data.rev_lookup.find_local(local)
            {
                *drop_flag = drop_flags[path];
            }
        }
    }
}

/// Returns the local of each field of `layout`, which is the inverse of `remap`.
fn saved_locals<'tcx>(
    remap: &IndexVec<Local, Option<(Ty<'tcx>, VariantIdx, FieldIdx)>>,
    layout: &CoroutineLayout<'tcx>,
) -> IndexVec<CoroutineSavedLocal, Option<Local>> {
    let mut saved_locals = IndexVec::from_elem(None, &layout.field_tys);
    for (local, &field) in remap.iter_enumerated() {
        if let Some((_, variant, field)) = field {
            saved_locals[layout.variant_fields[variant][field]] = Some(local);
        }
    }
    saved_locals
}

/// Excludes everything from the types that have to be `Durable` that is not going to be saved. These are
/// references, because they are restored by borrowing again, and locals without a value. The latter can
/// be stored if they were borrowed before they have been moved.
///
/// [`compute_durable_init_state`] will come to the same conclusion later. Other traits have to take into
/// account everything that may be reachable, so this does not apply to them.
pub(super) fn ignore_references<'tcx>(
    tcx: TyCtxt<'tcx>,
    body: &Body<'tcx>,
    remap: &IndexVec<Local, Option<(Ty<'tcx>, VariantIdx, FieldIdx)>>,
    layout: &mut CoroutineLayout<'tcx>,
) {
    let move_data = MoveData::gather_moves(body, tcx, |_| true);
    let mut analysis = InitAnalysis::new(tcx, body, &move_data);

    let saved_locals = saved_locals(remap, layout);
    let mut is_value = DenseBitSet::new_empty(layout.field_tys.len());
    for (block, suspended) in suspended_locals(tcx, body) {
        analysis.seek_before_terminator(block);
        for (field, local) in saved_locals.iter_enumerated() {
            let local = local.unwrap();
            // There will be an error if the origin is unknown, unless the value can be saved.
            if suspended.needed.contains(local)
                && !suspended.references.contains(local)
                && !suspended.unknown.contains_key(&local)
                && !matches!(
                    analysis.local_state(block, local),
                    LocalState::Uninit | LocalState::Emptied
                )
            {
                is_value.insert(field);
            }
        }
    }

    for (field, decl) in layout.field_tys.iter_enumerated_mut() {
        decl.ignore_for_durable = !is_value.contains(field);
    }
}

/// Builds the [`DurableLayout`] of a durable coroutine. This has to run before the locals of `body`
/// are replaced with fields of the coroutine.
///
/// Emits an error if one of the stored locals is in a state that cannot be saved.
#[instrument(level = "debug", skip(tcx, body, remap, layout), ret)]
pub(super) fn build_durable_layout<'tcx>(
    tcx: TyCtxt<'tcx>,
    body: &mut Body<'tcx>,
    remap: &IndexVec<Local, Option<(Ty<'tcx>, VariantIdx, FieldIdx)>>,
    layout: &CoroutineLayout<'tcx>,
) -> Option<DurableLayout<'tcx>> {
    let init_state = body.coroutine.as_mut().unwrap().durable_init_state.take()?;

    if let Some(guar) = body.tainted_by_errors {
        // There may be values in all kinds of states after borrowck errors.
        tcx.dcx().span_delayed_bug(body.span, format!("tainted durable coroutine: {guar:?}"));
        return None;
    }

    assert_upvars_unused_while_suspended(tcx, body);

    let saved_locals = saved_locals(remap, layout);

    // Variants are created in the order of suspending blocks.
    let suspending_blocks: Vec<_> = body
        .basic_blocks
        .iter_enumerated()
        .filter(|(_, data)| matches!(data.terminator.kind, TerminatorKind::Yield { .. }))
        .map(|(block, data)| (block, data.terminator.source_info))
        .collect();
    // Async drops could add suspension points after drop elaboration.
    if !suspending_blocks.iter().map(|&(_, source_info)| source_info).eq(init_state
        .suspension_points
        .iter()
        .map(|suspension_point| suspension_point.source_info))
    {
        span_bug!(
            body.span,
            "suspension points of durable coroutine changed after drop elaboration"
        );
    }

    let mut variant_fields: IndexVec<VariantIdx, IndexVec<FieldIdx, DurableField>> =
        IndexVec::from_elem_n(IndexVec::new(), CoroutineArgs::RESERVED_VARIANTS);
    let mut variant_references: IndexVec<VariantIdx, Vec<DurableReference<'tcx>>> =
        IndexVec::from_elem_n(Vec::new(), CoroutineArgs::RESERVED_VARIANTS);

    let names = Names::new(tcx, body, &init_state.captures);
    let yield_spans: Vec<_> = suspending_blocks.iter().map(|(_, info)| info.span).collect();
    // The names of the reserved variants cannot be confused with those of functions.
    let mut variant_names: IndexVec<VariantIdx, Symbol> =
        IndexVec::from_raw(vec![sym::durable_start, sym::durable_done, sym::durable_poisoned]);
    assert_eq!(variant_names.len(), CoroutineArgs::RESERVED_VARIANTS);
    variant_names.extend(names.suspension_points(&yield_spans));

    let mut partial_moves = Vec::new();
    for ((block, source_info), suspension_point) in
        suspending_blocks.into_iter().zip(&init_state.suspension_points)
    {
        let variant = variant_fields.next_index();
        let states = &suspension_point.locals;

        let local_of_field = |saved_local: CoroutineSavedLocal| saved_locals[saved_local].unwrap();
        let field_of_local = |local: Local| {
            layout.variant_fields[variant]
                .iter_enumerated()
                .find_map(|(field, &other)| (local_of_field(other) == local).then_some(field))
        };
        let owner_of_flag = |local: Local| {
            init_state.drop_flags.iter().find_map(|&(flag, owner)| (flag == local).then_some(owner))
        };

        let has_name = |local: Local| {
            owner_of_flag(local).is_none()
                && !matches!(states.get(local), Some(DurableLocal::Uninit))
        };
        let named_locals: Vec<Local> = layout.variant_fields[variant]
            .iter()
            .map(|&saved_local| local_of_field(saved_local))
            .filter(|local| has_name(*local))
            .collect();
        let local_names = names.locals(body, &named_locals);

        let field_of_base = |base: DurableBase| match base {
            DurableBase::Local(local) => match field_of_local(local) {
                Some(field) => DurableBase::Field(field),
                None => span_bug!(source_info.span, "{local:?} is not stored at {block:?}"),
            },
            DurableBase::Field(_) => unreachable!(),
        };
        let references = suspension_point.references.iter().cloned().map(|mut reference| {
            if let DurableBase::Local(local) = reference.base {
                let index = named_locals.iter().position(|&other| other == local);
                reference.name = reference.name.and(index.map(|index| local_names[index]));
            }
            reference.base = field_of_base(reference.base);
            if let DurableRoot::Base(base) = &mut reference.origin.root {
                *base = field_of_base(*base);
            }
            reference
        });
        variant_references.push(references.collect());
        let mut local_names = local_names.iter().copied();

        let fields = layout.variant_fields[variant].iter().map(|&saved_local| {
            let local: Local = local_of_field(saved_local);
            let span = body.local_decls[local].source_info.span;
            if let Some(owner) = owner_of_flag(local) {
                return DurableField::DropFlag(match states.get(owner) {
                    Some(DurableLocal::Init) => DurableDropFlag::Known(true),
                    // For partial moves there is going to be an error.
                    Some(
                        DurableLocal::Uninit
                        | DurableLocal::PartiallyInit
                        | DurableLocal::Reference,
                    ) => {
                        DurableDropFlag::Known(false)
                    }
                    // Without the owner there would be nothing to drop.
                    state @ (None | Some(DurableLocal::MaybeInit { .. })) => {
                        let Some(owner) = field_of_local(owner) else {
                            span_bug!(span, "drop flag of {owner:?}, which is {state:?}, is stored at {block:?} without it");
                        };
                        DurableDropFlag::IsInit(owner)
                    }
                });
            }

            let mut name = || local_names.next().unwrap();
            match states.get(local) {
                Some(DurableLocal::Init) => DurableField::Init { name: name() },
                // If these have been moved then there still may be a drop for paths where they were
                // not. Liveness does not know that its drop flag is never set.
                Some(DurableLocal::Uninit) => DurableField::Uninit,
                Some(DurableLocal::Reference) => {
                    name();
                    DurableField::Reference
                }
                Some(DurableLocal::MaybeInit { drop_flag: Some(flag) }) => {
                    let Some(flag) = field_of_local(*flag) else {
                        span_bug!(span, "drop flag of {local:?} is not stored at {block:?}");
                    };
                    DurableField::InitIf { name: name(), flag }
                }
                Some(DurableLocal::PartiallyInit) => {
                    partial_moves.push((span, source_info.span));
                    DurableField::Init { name: name() }
                }
                state @ (None | Some(DurableLocal::MaybeInit { drop_flag: None })) => {
                    span_bug!(span, "{local:?} is stored at {block:?}, but it is {state:?}");
                }
            }
        });
        variant_fields.push(fields.collect());
    }
    assert_eq!(variant_fields.len(), layout.variant_fields.len());

    partial_moves.dedup_by_key(|&mut (span, _)| span);
    for (span, suspension_span) in partial_moves {
        let guar = tcx.dcx().emit_err(diagnostics::DurablePartialMove { span, suspension_span });
        body.tainted_by_errors = Some(guar);
    }

    let hash = names.source_hash();
    Some(DurableLayout {
        variant_fields,
        variant_references,
        variant_names,
        upvar_names: names.upvars(),
        anonymous_name: names.anonymous_name(tcx),
        source_hash: [hash as u64, (hash >> 64) as u64],
    })
}

/// Makes the upvars fields of the unresumed state.
///
/// Usually they are common to all states, and so they have to be valid in all of them. This holds
/// even after they have been moved, because that does not change them. But a coroutine that has been
/// restored in a suspended state never had any upvars.
pub(super) fn move_upvars_to_unresumed<'tcx>(
    tcx: TyCtxt<'tcx>,
    body: &Body<'tcx>,
    layout: &mut CoroutineLayout<'tcx>,
) {
    let ty::Coroutine(def_id, args) = body.local_decls[ty::CAPTURE_STRUCT_LOCAL].ty.kind() else {
        span_bug!(body.span, "expected a coroutine");
    };

    let locals = layout.field_tys.len();
    let unresumed = VariantIdx::from_usize(CoroutineArgs::UNRESUMED);
    let source_info = layout.variant_source_info[unresumed];
    let names = tcx.closure_saved_names_of_captured_variables(def_id);
    let upvars = args.as_coroutine().upvar_tys().iter().enumerate().map(|(index, ty)| {
        layout.field_tys.push(CoroutineSavedTy {
            ty,
            source_info,
            ignore_for_traits: false,
            ignore_for_durable: false,
            // There are no names if the body has type errors.
            debuginfo_name: names.get(FieldIdx::from_usize(index)).copied(),
        })
    });
    layout.variant_fields[unresumed] = upvars.collect();

    // The coroutine is still in the unresumed state while upvars are moved into locals, which may be
    // stored in other states. So they must not overlap.
    let fields = layout.field_tys.len();
    let mut storage_conflicts = BitMatrix::new(fields, fields);
    for row in layout.field_tys.indices() {
        for column in layout.field_tys.indices() {
            if row.index() >= locals
                || column.index() >= locals
                || layout.storage_conflicts.contains(row, column)
            {
                storage_conflicts.insert(row, column);
            }
        }
    }
    layout.storage_conflicts = storage_conflicts;
}

/// All upvars are moved into locals before any code of the user runs, so there is no need to save them
/// in suspended states. The desugaring of `async fn` and async closures does this for arguments, and
/// [`move_captures_to_locals`] for everything else. This makes sure that it stays like that.
fn assert_upvars_unused_while_suspended<'tcx>(tcx: TyCtxt<'tcx>, body: &Body<'tcx>) {
    struct UpvarUses<'a, 'tcx> {
        tcx: TyCtxt<'tcx>,
        body: &'a Body<'tcx>,
    }

    impl<'tcx> Visitor<'tcx> for UpvarUses<'_, 'tcx> {
        fn visit_local(&mut self, local: Local, context: PlaceContext, location: Location) {
            if local == ty::CAPTURE_STRUCT_LOCAL && context.is_use() && !context.is_drop() {
                let span = self.body.source_info(location).span;
                span_bug!(span, "upvar of durable coroutine used after it was suspended");
            }
        }

        fn visit_terminator(&mut self, terminator: &Terminator<'tcx>, location: Location) {
            if let TerminatorKind::Drop { place, .. } = terminator.kind
                && place.local == ty::CAPTURE_STRUCT_LOCAL
            {
                let typing_env = self.body.typing_env(self.tcx);
                let ty = place.ty(self.body, self.tcx).ty;
                // The drop of the coroutine itself stands for drops of all its upvars.
                let needs_drop = match ty.kind() {
                    ty::Coroutine(_, args) if place.as_local().is_some() => args
                        .as_coroutine()
                        .upvar_tys()
                        .iter()
                        .any(|ty| ty.needs_drop(self.tcx, typing_env)),
                    _ => ty.needs_drop(self.tcx, typing_env),
                };
                if needs_drop {
                    let span = terminator.source_info.span;
                    span_bug!(span, "upvar of durable coroutine dropped after it was suspended");
                }
            }
            self.super_terminator(terminator, location);
        }
    }

    let mut reachable = DenseBitSet::new_empty(body.basic_blocks.len());
    let mut worklist: Vec<BasicBlock> = Vec::new();
    for data in body.basic_blocks.iter() {
        if let TerminatorKind::Yield { .. } = data.terminator.kind {
            worklist.extend(data.terminator.successors());
        }
    }
    let mut visitor = UpvarUses { tcx, body };
    while let Some(block) = worklist.pop() {
        if reachable.insert(block) {
            let data = &body.basic_blocks[block];
            visitor.visit_basic_block_data(block, data);
            worklist.extend(data.terminator.successors());
        }
    }
}
