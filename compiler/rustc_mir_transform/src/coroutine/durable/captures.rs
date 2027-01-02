//! Moves what a durable async block or async closure captures into locals.
//!
//! The desugaring of `async fn` moves all arguments into locals before anything else happens. So they
//! only are upvars in the unresumed state, and from then on they can be moved, dropped and saved like
//! any other variable. Captured variables usually stay upvars for as long as the coroutine exists.
//! This treats them like arguments, as if an async block was the body of a function which has all
//! captured variables as parameters.
//!
//! This is not a part of the desugaring, because captures are only known after type checking. It also
//! has to happen after borrowck, which has its own rules and diagnostics for upvars.

use rustc_abi::FieldIdx;
use rustc_data_structures::fx::FxHashMap;
use rustc_hir as hir;
use rustc_index::IndexVec;
use rustc_middle::mir::visit::{MutVisitor, PlaceContext};
use rustc_middle::mir::*;
use rustc_middle::ty::{self, TyCtxt};
use rustc_span::{Span, Symbol, span_bug};

use super::names::hir_coroutine;

/// Returns the names of all upvars of a durable coroutine with the spans of their definitions, and
/// how many of them are arguments. Arguments come first, and the desugaring takes care of them.
pub(super) fn captures<'tcx>(
    tcx: TyCtxt<'tcx>,
    body: &Body<'tcx>,
) -> (IndexVec<FieldIdx, (Symbol, Span)>, usize) {
    let coroutine = hir_coroutine(tcx, body);
    let upvars = tcx.closure_captures(coroutine);
    let parent = tcx.local_parent(coroutine);
    let (args, captures) = match tcx.coroutine_kind(coroutine) {
        Some(hir::CoroutineKind::Desugared(_, hir::CoroutineSource::Fn)) => (upvars, &[][..]),
        Some(hir::CoroutineKind::Desugared(_, hir::CoroutineSource::Closure)) => {
            let num_args = tcx.hir_body_owned_by(parent).params.len();
            let (args, captures) = upvars.split_at(num_args);
            if body.source.def_id() == coroutine.to_def_id() {
                (args, captures)
            } else {
                // A by-move body has the captures of the closure instead.
                (args, tcx.closure_captures(parent))
            }
        }
        _ => (&[][..], upvars),
    };
    let all = args
        .iter()
        .chain(captures)
        .map(|capture| (capture.to_symbol(), tcx.hir_span(capture.get_root_variable())));
    (all.collect(), args.len())
}

/// Replaces all captured variables with new locals, which are returned together with the upvars that
/// they come from. They are dropped where the upvars would have been.
pub(super) fn move_captures_to_locals<'tcx>(
    tcx: TyCtxt<'tcx>,
    body: &mut Body<'tcx>,
) -> Vec<(Local, FieldIdx)> {
    let (names, num_args) = captures(tcx, body);
    if names.len() == num_args {
        return Vec::new();
    }

    let ty::Coroutine(_, args) = body.local_decls[ty::CAPTURE_STRUCT_LOCAL].ty.kind() else {
        span_bug!(body.span, "expected a coroutine");
    };
    let upvar_tys = args.as_coroutine().upvar_tys();
    if upvar_tys.len() != names.len() {
        // There are no captures if the body has type errors.
        let message = "durable coroutine with unexpected upvars";
        tcx.dcx().span_delayed_bug(body.span, message);
        return Vec::new();
    }

    let mut locals = IndexVec::from_elem(None, &names);
    let mut moves = Vec::new();
    let source_info = SourceInfo::outermost(body.span);
    for (index, ty) in upvar_tys.iter().enumerate().skip(num_args) {
        let field = FieldIdx::from_usize(index);
        let (_, span) = names[field];
        let local = body.local_decls.push(LocalDecl::new(ty, span));
        locals[field] = Some(local);
        let upvar = tcx.mk_place_field(Place::from(ty::CAPTURE_STRUCT_LOCAL), field, ty);
        let value = Rvalue::Use(Operand::Move(upvar), WithRetag::Yes);
        moves.push(Statement::new(
            source_info,
            StatementKind::Assign(Box::new((Place::from(local), value))),
        ));
    }

    let deref_temps = remove_deref_temps(body, &locals);
    ReplaceCaptures { tcx, locals: &locals, deref_temps }.visit_body(body);
    let captures: Vec<_> =
        locals.iter_enumerated().filter_map(|(field, &local)| Some((local?, field))).collect();
    drop_captures(tcx, body, &captures);
    // Nothing jumps to the start block, so this only happens once.
    body.basic_blocks_mut()[START_BLOCK].statements.splice(0..0, moves);
    captures
}

/// If a captured variable is a pointer, then `Derefer` has introduced temporaries that hold copies of
/// it. Other locals can be dereferenced directly, and everything relies on that there are no such copies
/// of them. So this removes the temporaries of `captures`, and returns what to use instead.
fn remove_deref_temps<'tcx>(
    body: &mut Body<'tcx>,
    captures: &IndexVec<FieldIdx, Option<Local>>,
) -> FxHashMap<Local, Local> {
    let mut deref_temps = FxHashMap::default();
    for data in body.basic_blocks.as_mut_preserves_cfg() {
        for statement in &mut data.statements {
            if let StatementKind::Assign((temp, Rvalue::CopyForDeref(source))) = &statement.kind
                && source.local == ty::CAPTURE_STRUCT_LOCAL
                && let [ProjectionElem::Field(field, _)] = source.projection[..]
                && let Some(capture) = captures[field]
            {
                deref_temps.insert(temp.as_local().unwrap(), capture);
                statement.make_nop();
            }
        }
    }
    deref_temps
}

struct ReplaceCaptures<'a, 'tcx> {
    tcx: TyCtxt<'tcx>,
    locals: &'a IndexVec<FieldIdx, Option<Local>>,
    deref_temps: FxHashMap<Local, Local>,
}

impl<'tcx> MutVisitor<'tcx> for ReplaceCaptures<'_, 'tcx> {
    fn tcx(&self) -> TyCtxt<'tcx> {
        self.tcx
    }

    fn visit_place(&mut self, place: &mut Place<'tcx>, context: PlaceContext, location: Location) {
        if place.local == ty::CAPTURE_STRUCT_LOCAL
            && let [ProjectionElem::Field(field, _), projection @ ..] = place.projection.as_slice()
            && let Some(local) = self.locals[*field]
        {
            *place = Place { local, projection: self.tcx.mk_place_elems(projection) };
        } else if let Some(&capture) = self.deref_temps.get(&place.local) {
            place.local = capture;
        }
        self.super_place(place, context, location);
    }
}

/// A drop of the whole coroutine stands for drops of all its upvars. Puts drops of `captures` in front
/// of it. If one of them panics then the others still have to be dropped.
fn drop_captures<'tcx>(tcx: TyCtxt<'tcx>, body: &mut Body<'tcx>, captures: &[(Local, FieldIdx)]) {
    let typing_env = body.typing_env(tcx);
    let needs_drop: Vec<Local> = captures
        .iter()
        .map(|&(local, _)| local)
        .filter(|&local| body.local_decls[local].ty.needs_drop(tcx, typing_env))
        .collect();

    for block in body.basic_blocks.indices() {
        let data = &body.basic_blocks[block];
        let TerminatorKind::Drop { place, mut unwind, .. } = data.terminator.kind else { continue };
        if place.as_local() != Some(ty::CAPTURE_STRUCT_LOCAL) {
            continue;
        }

        let source_info = data.terminator.source_info;
        let is_cleanup = data.is_cleanup;
        let drop_coroutine = data.terminator.clone();
        let blocks = body.basic_blocks_mut();
        let mut push = |kind, is_cleanup| {
            let terminator = Terminator { source_info, kind };
            blocks.push(BasicBlockData::new(terminator, is_cleanup))
        };
        let drop = |local, target, unwind| TerminatorKind::Drop {
            place: Place::from(local),
            target,
            unwind,
            replace: false,
            drop: None,
        };

        let mut target = push(drop_coroutine.kind, is_cleanup);
        for (index, &local) in needs_drop.iter().enumerate().rev() {
            target = push(drop(local, target, unwind), is_cleanup);
            if is_cleanup || index == 0 {
                continue;
            }
            // What to do if the drop before this one panics.
            let cleanup_target = match unwind {
                UnwindAction::Cleanup(target) => target,
                UnwindAction::Continue => push(TerminatorKind::UnwindResume, true),
                UnwindAction::Unreachable | UnwindAction::Terminate(_) => continue,
            };
            let terminate = UnwindAction::Terminate(UnwindTerminateReason::InCleanup);
            unwind = UnwindAction::Cleanup(push(drop(local, cleanup_target, terminate), true));
        }
        blocks[block].terminator.kind = TerminatorKind::goto(target);
    }
}
