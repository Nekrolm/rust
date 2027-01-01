//! Support for coroutines of `#[durable] async fn`, whose state can be saved between polls.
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

use itertools::Itertools;
use rustc_abi::{FieldIdx, VariantIdx};
use rustc_data_structures::fingerprint::Fingerprint;
use rustc_data_structures::fx::FxIndexMap;
use rustc_data_structures::stable_hash::{StableHash, StableHasher};
use rustc_index::IndexVec;
use rustc_index::bit_set::{BitMatrix, DenseBitSet};
use rustc_middle::mir::interpret::Scalar;
use rustc_middle::mir::visit::{PlaceContext, Visitor};
use rustc_middle::mir::*;
use rustc_middle::ty::{self, CoroutineArgs, CoroutineArgsExt, Ty, TyCtxt};
use rustc_mir_dataflow::impls::{MaybeInitializedPlaces, MaybeUninitializedPlaces};
use rustc_mir_dataflow::move_paths::{MoveData, MovePathIndex};
use rustc_mir_dataflow::{Analysis, MaybeReachable, on_all_children_bits};
use rustc_span::span_bug;
use tracing::instrument;

use crate::diagnostics;
use crate::patch::MirPatch;
use crate::remove_uninit_drops::is_needs_drop_and_init;

/// Computes which locals are initialized at the suspension points of `body`, if it is the body of a
/// durable coroutine. This has to run on the MIR before drop elaboration. See
/// [`forget_moved_contents`] for how it changes `body`.
#[instrument(level = "debug", skip(tcx, body), ret)]
pub(crate) fn compute_durable_init_state<'tcx>(
    tcx: TyCtxt<'tcx>,
    body: &mut Body<'tcx>,
) -> Option<DurableInitState> {
    if body.coroutine.is_none() || !tcx.coroutine_is_durable(body.source.def_id()) {
        return None;
    }

    // Drop elaboration does not care about types without drop glue. However, parts of them may have
    // been moved as well, so we have to track them here.
    let move_data = MoveData::gather_moves(body, tcx, |_| true);
    let mut inits = MaybeInitializedPlaces::new(tcx, body, &move_data)
        .exclude_inactive_in_otherwise()
        .skipping_unreachable_unwind()
        .iterate_to_fixpoint(tcx, body, Some("durable"))
        .into_results_cursor(body);
    let mut uninits = MaybeUninitializedPlaces::new(tcx, body, &move_data)
        .mark_inactive_variants_as_uninit()
        .iterate_to_fixpoint(tcx, body, Some("durable"))
        .into_results_cursor(body);

    let typing_env = body.typing_env(tcx);
    let mut suspension_points = Vec::new();
    let mut forgotten = Vec::new();
    for (block, data) in body.basic_blocks.iter_enumerated() {
        let TerminatorKind::Yield { .. } = data.terminator.kind else { continue };

        let loc = body.terminator_loc(block);
        inits.seek_before_primary_effect(loc);
        uninits.seek_before_primary_effect(loc);

        let locals = body.local_decls.indices().map(|local| {
            // Only temporaries of `Derefer` have no move path, and they are never stored.
            let Some(path) = move_data.rev_lookup.find_local(local) else {
                return DurableLocal::Uninit;
            };

            let (mut maybe_init, mut maybe_uninit, mut paths) = (false, false, 0);
            on_all_children_bits(&move_data, path, |child| {
                maybe_init |= inits.get().contains(child);
                maybe_uninit |= uninits.get().contains(child);
                paths += 1;
            });
            match (maybe_init, maybe_uninit, paths) {
                (false, _, _) => DurableLocal::Uninit,
                (true, false, _) => DurableLocal::Init,
                (true, true, 1) => DurableLocal::MaybeInit { drop_flag: None },
                (true, true, _) => {
                    let ty = body.local_decls[local].ty;
                    if let MaybeReachable::Reachable(inits) = inits.get()
                        && ty.needs_drop(tcx, typing_env)
                        && !is_needs_drop_and_init(tcx, typing_env, inits, &move_data, ty, path)
                        && !is_used_after(body, block, local)
                    {
                        forgotten.push((local, loc));
                        DurableLocal::Forgotten
                    } else {
                        DurableLocal::PartiallyInit
                    }
                }
            }
        });
        suspension_points.push(DurableSuspensionPoint {
            source_info: data.terminator.source_info,
            locals: locals.collect(),
        });
    }

    let drop_flags = forget_moved_contents(tcx, body, forgotten);
    Some(DurableInitState { suspension_points, drop_flags })
}

/// Consider a value of which everything has been moved that needed to be dropped:
///
/// ```ignore (illustrative)
/// if let Some(x) = option {
///     foo().await;
/// }
/// ```
///
/// Borrowck considers `option` to be initialized during the `.await`, except for its contents. When
/// it goes out of scope, drop elaboration may have to look at its discriminant to find out that there
/// is nothing to do, for instance because of other paths to the same drop. So it has to be stored,
/// but there is no value that could be saved.
///
/// This gives each of these locals a flag that is set when it is suspended in this state, and makes
/// its drops conditional on the flag. They would not have had any effect, and now they do not even
/// look at the local. So it does not matter anymore what it contains.
///
/// `forgotten` consists of such locals together with the locations where they are suspended. Returns
/// the flags.
fn forget_moved_contents<'tcx>(
    tcx: TyCtxt<'tcx>,
    body: &mut Body<'tcx>,
    forgotten: Vec<(Local, Location)>,
) -> Vec<Local> {
    if forgotten.is_empty() {
        return Vec::new();
    }

    let mut patch = MirPatch::new(body);
    let mut flags = FxIndexMap::default();
    let set_flag = |patch: &mut MirPatch<'tcx>, loc, flag: Local, value: bool| {
        let source_info = patch.source_info_for_location(body, loc);
        let value = Operand::const_from_scalar(
            tcx,
            tcx.types.bool,
            Scalar::from_bool(value),
            source_info.span,
        );
        patch.add_assign(loc, flag.into(), Rvalue::Use(value, WithRetag::No));
    };

    for (local, loc) in forgotten {
        let flag = *flags.entry(local).or_insert_with(|| {
            let flag = patch.new_temp(tcx.types.bool, body.local_decls[local].source_info.span);
            set_flag(&mut patch, Location::START, flag, false);
            flag
        });
        set_flag(&mut patch, loc, flag, true);
    }

    for (block, data) in body.basic_blocks.iter_enumerated() {
        for (statement_index, statement) in data.statements.iter().enumerate() {
            if let StatementKind::Assign((place, _)) = &statement.kind
                && let Some(flag) = place.as_local().and_then(|local| flags.get(&local))
            {
                set_flag(&mut patch, Location { block, statement_index }, *flag, false);
            }
        }

        let terminator = &data.terminator;
        let new_block = |kind| {
            let terminator = Terminator { source_info: terminator.source_info, kind };
            BasicBlockData::new(terminator, data.is_cleanup)
        };
        match &terminator.kind {
            TerminatorKind::Drop { place, target, .. } => {
                let Some(flag) = place.as_local().and_then(|local| flags.get(&local)) else {
                    continue;
                };
                let drop_block = patch.new_block(new_block(terminator.kind.clone()));
                let discr = Operand::Copy((*flag).into());
                let targets = SwitchTargets::static_if(0, drop_block, *target);
                patch.patch_terminator(block, TerminatorKind::SwitchInt { discr, targets });
            }
            TerminatorKind::Call { destination, target: Some(target), .. } => {
                let Some(flag) = destination.as_local().and_then(|local| flags.get(&local)) else {
                    continue;
                };
                // Only on the edge for the successful return.
                let edge_block = patch.new_block(new_block(TerminatorKind::goto(*target)));
                let edge_loc = Location { block: edge_block, statement_index: 0 };
                set_flag(&mut patch, edge_loc, *flag, false);
                let mut kind = terminator.kind.clone();
                if let TerminatorKind::Call { target, .. } = &mut kind {
                    *target = Some(edge_block);
                }
                patch.patch_terminator(block, kind);
            }
            _ => {}
        }
    }

    patch.apply(body);
    flags.into_values().collect()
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
    state: &mut DurableInitState,
    move_data: &MoveData<'tcx>,
    drop_flags: &IndexVec<MovePathIndex, Option<Local>>,
) {
    state.drop_flags.extend(drop_flags.iter().copied().flatten());

    for suspension_point in &mut state.suspension_points {
        for (local, state) in suspension_point.locals.iter_enumerated_mut() {
            if let DurableLocal::MaybeInit { drop_flag } = state
                && let Some(path) = move_data.rev_lookup.find_local(local)
            {
                *drop_flag = drop_flags[path];
            }
        }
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
) -> Option<DurableLayout> {
    let init_state = body.coroutine.as_mut().unwrap().durable_init_state.take()?;

    let body_hash: Fingerprint = tcx.with_stable_hashing_context(|mut hcx| {
        let mut hasher = StableHasher::new();
        hcx.while_hashing_spans(false, |hcx| body.stable_hash(hcx, &mut hasher));
        hasher.finish()
    });

    if let Some(guar) = body.tainted_by_errors {
        // There may be values in all kinds of states after borrowck errors.
        tcx.dcx().span_delayed_bug(body.span, format!("tainted durable coroutine: {guar:?}"));
        return None;
    }

    assert_upvars_unused_while_suspended(tcx, body);

    // Invert `remap` and `variant_fields`.
    let mut saved_locals = IndexVec::from_elem(None, &layout.field_tys);
    for (local, &field) in remap.iter_enumerated() {
        if let Some((_, variant, field)) = field {
            saved_locals[layout.variant_fields[variant][field]] = Some(local);
        }
    }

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

    let mut partial_moves = Vec::new();
    for ((block, source_info), suspension_point) in
        suspending_blocks.into_iter().zip(&init_state.suspension_points)
    {
        let variant = variant_fields.next_index();
        let states = &suspension_point.locals;

        let local_of_field = |saved_local: CoroutineSavedLocal| saved_locals[saved_local].unwrap();
        let fields = layout.variant_fields[variant].iter().map(|&saved_local| {
            let local: Local = local_of_field(saved_local);
            if init_state.drop_flags.contains(&local) {
                return DurableField::DropFlag;
            }

            let span = body.local_decls[local].source_info.span;
            match states.get(local) {
                Some(DurableLocal::Init) => DurableField::Init,
                // If these have been moved then there still may be a drop for paths where they were
                // not. Liveness does not know that its drop flag is never set.
                Some(DurableLocal::Uninit | DurableLocal::Forgotten) => DurableField::Uninit,
                Some(DurableLocal::MaybeInit { drop_flag: Some(flag) }) => {
                    let flag = layout.variant_fields[variant]
                        .iter_enumerated()
                        .find(|&(_, &other)| local_of_field(other) == *flag);
                    let Some((flag, _)) = flag else {
                        span_bug!(span, "drop flag of {local:?} is not stored at {block:?}");
                    };
                    DurableField::InitIf(flag)
                }
                Some(DurableLocal::PartiallyInit) => {
                    partial_moves.push((span, source_info.span));
                    DurableField::Init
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

    Some(DurableLayout { variant_fields, body_hash })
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
    let upvars = args.as_coroutine().upvar_tys().iter().zip_eq(names).map(|(ty, &name)| {
        layout.field_tys.push(CoroutineSavedTy {
            ty,
            source_info,
            ignore_for_traits: false,
            debuginfo_name: Some(name),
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

/// The desugaring of `async fn` moves all upvars into locals before it runs any code of the user, so
/// there is no need to save them in suspended states. This makes sure that it stays like that.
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
