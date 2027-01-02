use rustc_infer::infer::TyCtxtInferExt;
use rustc_infer::infer::canonical::QueryRegionConstraint;
use rustc_infer::infer::canonical::query_response::make_query_region_constraints;
use rustc_infer::traits::{Obligation, ObligationCause};
use rustc_middle::ty::{self, Ty, TyCtxt, TypeVisitableExt, fold_regions};
use rustc_span::def_id::DefId;
use rustc_span::span_bug;
use rustc_trait_selection::traits::{ObligationCtxt, with_replaced_escaping_bound_vars};

/// Return the set of types that should be taken into account when checking
/// trait bounds on a coroutine's internal state. This properly replaces
/// `ReErased` with new existential bound lifetimes.
pub(crate) fn coroutine_hidden_types<'tcx>(
    tcx: TyCtxt<'tcx>,
    def_id: DefId,
) -> ty::EarlyBinder<'tcx, ty::Binder<'tcx, ty::CoroutineWitnessTypes<TyCtxt<'tcx>>>> {
    let coroutine_layout = tcx.mir_coroutine_witnesses(def_id);
    let tys = coroutine_layout
        .as_ref()
        .map_or_else(|| [].iter(), |l| l.field_tys.iter())
        .filter(|decl| !decl.ignore_for_traits)
        .map(|decl| decl.ty);
    bind_witness_types(tcx, def_id, tys)
}

/// Like [`coroutine_hidden_types`], but for the `Durable` trait only, and including the upvars.
pub(crate) fn coroutine_durable_types<'tcx>(
    tcx: TyCtxt<'tcx>,
    def_id: DefId,
) -> ty::EarlyBinder<'tcx, ty::Binder<'tcx, ty::CoroutineWitnessTypes<TyCtxt<'tcx>>>> {
    let coroutine_layout = tcx.mir_coroutine_witnesses(def_id);
    let locals = coroutine_layout
        .as_ref()
        .map_or_else(|| [].iter(), |l| l.field_tys.iter())
        .filter(|decl| !decl.ignore_for_durable)
        .map(|decl| decl.ty);

    let upvars = coroutine_upvar_tys(tcx, def_id)
        .iter()
        .zip(tcx.coroutine_external_upvars(def_id))
        .filter(|&(_, is_external)| !is_external)
        .map(|(ty, _)| fold_regions(tcx, ty, |_, _| tcx.lifetimes.re_erased));
    bind_witness_types(tcx, def_id, upvars.chain(locals))
}

fn coroutine_upvar_tys<'tcx>(tcx: TyCtxt<'tcx>, def_id: DefId) -> &'tcx ty::List<Ty<'tcx>> {
    let coroutine_ty = tcx.type_of(def_id).instantiate_identity().skip_norm_wip();
    let ty::Coroutine(_, args) = coroutine_ty.kind() else {
        span_bug!(tcx.def_span(def_id), "expected a coroutine, got `{coroutine_ty}`");
    };
    args.as_coroutine().upvar_tys()
}

pub(crate) fn durable_external_args<'tcx>(tcx: TyCtxt<'tcx>, def_id: DefId) -> Vec<bool> {
    let typing_env = ty::TypingEnv::non_body_analysis(tcx, def_id);
    let is_external = |ty: Ty<'tcx>| {
        // These do not change, so a future that is restored can use what its arguments are then. That
        // would not work for other types which contain references, like iterators.
        ty.is_ref()
            || ty.has_erased_regions()
                && tcx.type_is_copy_modulo_regions(typing_env, ty)
                && ty.is_freeze(tcx, typing_env)
    };
    let tys = if tcx.is_closure_like(def_id) {
        tcx.erase_and_anonymize_regions(coroutine_upvar_tys(tcx, def_id))
    } else {
        // The signature is known before anything about the body.
        let sig = tcx.fn_sig(def_id).instantiate_identity().skip_norm_wip();
        let sig = tcx.instantiate_bound_regions_with_erased(sig);
        tcx.erase_and_anonymize_regions(sig).inputs_and_output
    };
    let num_args = if tcx.is_closure_like(def_id) { tys.len() } else { tys.len() - 1 };
    tys.iter().take(num_args).map(is_external).collect()
}

fn bind_witness_types<'tcx>(
    tcx: TyCtxt<'tcx>,
    def_id: DefId,
    tys: impl Iterator<Item = Ty<'tcx>>,
) -> ty::EarlyBinder<'tcx, ty::Binder<'tcx, ty::CoroutineWitnessTypes<TyCtxt<'tcx>>>> {
    let mut vars = vec![];
    let bound_tys = tcx.mk_type_list_from_iter(tys.map(|ty| {
        fold_regions(tcx, ty, |re, debruijn| {
            assert_eq!(re, tcx.lifetimes.re_erased);
            let var = ty::BoundVar::from_usize(vars.len());
            vars.push(ty::BoundVariableKind::Region(ty::BoundRegionKind::Anon));
            ty::Region::new_bound(
                tcx,
                debruijn,
                ty::BoundRegion { var, kind: ty::BoundRegionKind::Anon },
            )
        })
    }));

    let assumptions = compute_assumptions(tcx, def_id, bound_tys);

    ty::EarlyBinder::bind(
        tcx,
        ty::Binder::bind_with_vars(
            ty::CoroutineWitnessTypes { types: bound_tys, assumptions },
            tcx.mk_bound_variable_kinds(&vars),
        ),
    )
}

// FIXME: The assumptions are only used in the old solver when `-Zhigher-ranked-assumptions`
// is true. `-Zhigher-ranked-assumptions` is superseded by `assumptions-on-binders`.
// We can remove this function soon.
fn compute_assumptions<'tcx>(
    tcx: TyCtxt<'tcx>,
    def_id: DefId,
    bound_tys: &'tcx ty::List<Ty<'tcx>>,
) -> &'tcx ty::List<ty::ArgOutlivesClause<'tcx>> {
    if !tcx.sess.opts.unstable_opts.higher_ranked_assumptions {
        return &ty::List::empty();
    }

    let infcx = tcx
        .infer_ctxt()
        .build(ty::TypingMode::Typeck { defining_opaque_types_and_generators: ty::List::empty() });
    with_replaced_escaping_bound_vars(&infcx, &mut vec![None], bound_tys, |bound_tys| {
        let param_env = tcx.param_env(def_id);
        let ocx = ObligationCtxt::new(&infcx);

        ocx.register_obligations(bound_tys.iter().map(|ty| {
            Obligation::new(
                tcx,
                ObligationCause::dummy(),
                param_env,
                ty::ClauseKind::WellFormed(ty.into()),
            )
        }));
        let _errors = ocx.evaluate_obligations_error_on_ambiguity();

        let type_outlives_constraints = infcx.take_registered_type_outlives_constraints();
        let region_assumptions = infcx.take_registered_region_assumptions();
        let region_constraints = infcx.take_and_reset_region_constraints();

        let constraints = infcx.deeply_resolve_via_unification_table(
            make_query_region_constraints(
                type_outlives_constraints,
                &region_constraints,
                region_assumptions,
                None,
            )
            .constraints,
        );

        tcx.mk_outlives_from_iter(
            constraints
                .into_iter()
                .flat_map(|QueryRegionConstraint { constraint, .. }| constraint.iter_outlives())
                // FIXME(higher_ranked_auto): We probably should deeply resolve these before
                // filtering out infers which only correspond to unconstrained infer regions
                // which we can sometimes get.
                .filter(|o| !o.has_infer()),
        )
    })
}
