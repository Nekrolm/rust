//! Shims that implement the `Durable` lang trait for coroutines of `#[durable] async fn`.
//!
//! A saved coroutine consists of:
//!
//! - A header with a hash of the coroutine, and the number of the variant that it is in.
//! - If it is unresumed, its upvars.
//! - If it is suspended, the drop flags and then the values of all locals that are stored in this
//!   variant. Locals that have been moved out of are left out.
//!
//! Compared to the `Clone` shim of coroutines, the calls of these shims return a `Result` rather than
//! the value itself. So besides unwinding there is a second way for them to fail.

use rustc_abi::{FieldIdx, VariantIdx};
use rustc_attr_ir::lang_items::LangItem;
use rustc_data_structures::stable_hash::{StableHash, StableHasher};
use rustc_data_structures::thin_vec::ThinVec;
use rustc_hashes::Hash128;
use rustc_hir::def_id::DefId;
use rustc_index::{Idx, IndexVec};
use rustc_middle::mir::*;
use rustc_middle::ty::{self, CoroutineArgs, CoroutineArgsExt, Ty, TyCtxt};
use rustc_span::{DUMMY_SP, Span, Spanned, bug, span_bug};
use tracing::instrument;

use super::{local_decls_for_sig, new_body};

const OK: VariantIdx = VariantIdx::ZERO;
const ERR: VariantIdx = VariantIdx::from_usize(1);

/// Builds a shim for a method of `Durable`, which is given by `def_id`.
#[instrument(level = "debug", skip(tcx), ret)]
pub(super) fn build_durable_shim<'tcx>(
    tcx: TyCtxt<'tcx>,
    def_id: DefId,
    self_ty: Ty<'tcx>,
) -> Body<'tcx> {
    let builder = DurableShimBuilder::new(tcx, def_id, self_ty);
    match tcx.as_lang_item(def_id) {
        Some(LangItem::DurableSave) => builder.build_save(),
        Some(LangItem::DurableRestore) => builder.build_restore(),
        _ => bug!("unknown `Durable` item: {def_id:?}"),
    }
}

/// A part of the coroutine that has to be saved.
#[derive(Copy, Clone)]
struct Field<'tcx> {
    place: Place<'tcx>,
    ty: Ty<'tcx>,
    /// The drop flag that tells if there is a value in `place`.
    drop_flag: Option<Place<'tcx>>,
}

/// A variant of the coroutine that can be saved.
struct Variant<'tcx> {
    index: VariantIdx,
    drop_flags: Vec<Place<'tcx>>,
    fields: Vec<Field<'tcx>>,
}

struct DurableShimBuilder<'tcx> {
    tcx: TyCtxt<'tcx>,
    def_id: DefId,
    self_ty: Ty<'tcx>,
    coroutine_def_id: DefId,
    args: CoroutineArgs<TyCtxt<'tcx>>,
    span: Span,
    local_decls: IndexVec<Local, LocalDecl<'tcx>>,
    blocks: IndexVec<BasicBlock, BasicBlockData<'tcx>>,
}

impl<'tcx> DurableShimBuilder<'tcx> {
    fn new(tcx: TyCtxt<'tcx>, def_id: DefId, self_ty: Ty<'tcx>) -> Self {
        let ty::Coroutine(coroutine_def_id, args) = self_ty.kind() else {
            bug!("`Durable` shim for `{self_ty:?}` which is not a coroutine");
        };
        assert!(tcx.coroutine_is_durable(coroutine_def_id));

        let span = tcx.def_span(def_id);
        let sig = tcx.fn_sig(def_id).instantiate(tcx, &[self_ty.into()]).skip_norm_wip();
        let sig = tcx.instantiate_bound_regions_with_erased(sig);

        DurableShimBuilder {
            tcx,
            def_id,
            self_ty,
            coroutine_def_id,
            args: args.as_coroutine(),
            span,
            local_decls: local_decls_for_sig(&sig, span),
            blocks: IndexVec::new(),
        }
    }

    fn into_mir(self) -> Body<'tcx> {
        let source = MirSource::from_shim(ty::ShimKind::Durable(self.def_id, self.self_ty));
        new_body(source, self.blocks, self.local_decls, 2, self.span)
    }

    /// The coroutine. Both `&self` and `slot: *mut Self` are the first argument.
    fn coroutine(&self) -> Place<'tcx> {
        self.tcx.mk_place_deref(Place::from(Local::arg(0)))
    }

    /// `save(&self, out) -> Result<(), Error>`
    fn build_save(mut self) -> Body<'tcx> {
        let entry = self.block(false);
        let return_ = self.block(false);
        self.terminate(return_, TerminatorKind::Return);

        let coroutine = self.coroutine();
        let discr = self.temp(self.args.discr_ty(self.tcx));
        self.assign(entry, discr, Rvalue::Discriminant(coroutine));

        let result = Place::return_place();
        let hash = self.hash();
        let mut targets = Vec::new();
        for variant in self.variants() {
            let mut block = self.block(false);
            targets.push((variant.index.as_u32() as u128, block));

            let state = self.u32_const(variant.index.as_u32());
            let func = self.lang_fn(LangItem::DurableSaveHeader);
            let args = vec![self.reborrow_stream(block), hash.clone(), state];
            block = self.call_fallible(block, func, args, result, UnwindAction::Continue, return_);

            for flag in variant.drop_flags {
                let func = self.lang_fn(LangItem::DurableSaveFlag);
                let args = vec![self.reborrow_stream(block), Operand::Copy(flag)];
                block =
                    self.call_fallible(block, func, args, result, UnwindAction::Continue, return_);
            }

            for field in variant.fields {
                let next = self.block(false);
                block = self.branch_on_drop_flag(block, field, next);

                let erased = self.tcx.lifetimes.re_erased;
                let field_ref = self.temp(Ty::new_imm_ref(self.tcx, erased, field.ty));
                self.assign(block, field_ref, Rvalue::Ref(erased, BorrowKind::Shared, field.place));
                let func = self.trait_fn(field.ty);
                let args = vec![Operand::Move(field_ref), self.reborrow_stream(block)];
                block =
                    self.call_fallible(block, func, args, result, UnwindAction::Continue, return_);
                self.terminate(block, TerminatorKind::goto(next));
                block = next;
            }

            self.return_ok(block);
        }

        // There is nothing meaningful to save once the coroutine has panicked.
        let poisoned = self.block(false);
        targets.push((CoroutineArgs::POISONED as u128, poisoned));
        let state = self.u32_const(CoroutineArgs::POISONED as u32);
        self.return_invalid_state(poisoned, state);

        let unreachable = self.block(false);
        self.terminate(unreachable, TerminatorKind::Unreachable);
        self.switch(entry, Operand::Move(discr), targets, unreachable);
        self.into_mir()
    }

    /// `restore(slot, src) -> Result<(), Error>`
    fn build_restore(mut self) -> Body<'tcx> {
        let entry = self.block(false);
        let return_ = self.block(false);
        self.terminate(return_, TerminatorKind::Return);
        let resume_unwind = self.block(true);
        self.terminate(resume_unwind, TerminatorKind::UnwindResume);

        let result = Place::return_place();
        let func = self.lang_fn(LangItem::DurableRestoreHeader);
        let args = vec![self.reborrow_stream(entry), self.hash()];
        let (read_header, state) =
            self.call_and_unwrap(entry, func, args, UnwindAction::Continue, return_);

        let mut targets = Vec::new();
        for variant in self.variants() {
            let mut block = self.block(false);
            targets.push((variant.index.as_u32() as u128, block));

            // Where to go if something fails, after an error and when unwinding. These blocks drop
            // everything that has been restored so far.
            let mut on_error = return_;
            let mut on_unwind = resume_unwind;

            for flag in variant.drop_flags {
                let func = self.lang_fn(LangItem::DurableRestoreFlag);
                let args = vec![self.reborrow_stream(block)];
                let value;
                (block, value) =
                    self.call_and_unwrap(block, func, args, UnwindAction::Continue, on_error);
                self.assign(block, flag, Rvalue::Use(Operand::Copy(value), WithRetag::No));
            }

            for field in variant.fields {
                let next = self.block(false);
                block = self.branch_on_drop_flag(block, field, next);

                let field_ptr = self.temp(Ty::new_mut_ptr(self.tcx, field.ty));
                self.assign(block, field_ptr, Rvalue::RawPtr(RawPtrKind::Mut, field.place));
                let func = self.trait_fn(field.ty);
                let args = vec![Operand::Move(field_ptr), self.reborrow_stream(block)];
                let unwind = UnwindAction::Cleanup(on_unwind);
                block = self.call_fallible(block, func, args, result, unwind, on_error);
                self.terminate(block, TerminatorKind::goto(next));
                block = next;

                on_error = self.drop_field(field, on_error, UnwindAction::Cleanup(on_unwind));
                on_unwind = self.drop_field(
                    field,
                    on_unwind,
                    UnwindAction::Terminate(UnwindTerminateReason::InCleanup),
                );
            }

            let coroutine = self.coroutine();
            self.push(
                block,
                StatementKind::SetDiscriminant {
                    place: Box::new(coroutine),
                    variant_index: variant.index,
                },
            );
            self.return_ok(block);
        }

        let invalid_state = self.block(false);
        self.return_invalid_state(invalid_state, Operand::Copy(state));
        self.switch(read_header, Operand::Copy(state), targets, invalid_state);
        self.into_mir()
    }

    /// Everything that has to be saved, for all variants except for the poisoned one.
    fn variants(&self) -> Vec<Variant<'tcx>> {
        let tcx = self.tcx;
        let coroutine = self.coroutine();
        let body = tcx.optimized_mir(self.coroutine_def_id);
        let Some(layout) = body.coroutine.as_ref().and_then(|info| info.durable_layout.as_ref())
        else {
            span_bug!(body.span, "durable coroutine without durable layout");
        };

        let unresumed = VariantIdx::new(CoroutineArgs::UNRESUMED);
        let unresumed_place = tcx.mk_place_downcast_unnamed(coroutine, unresumed);
        let upvars = self.args.upvar_tys().iter().enumerate().map(|(index, ty)| Field {
            place: tcx.mk_place_field(unresumed_place, FieldIdx::new(index), ty),
            ty,
            drop_flag: None,
        });
        let mut variants =
            vec![Variant { index: unresumed, drop_flags: Vec::new(), fields: upvars.collect() }];

        for (index, tys) in self.args.state_tys(self.coroutine_def_id, tcx).enumerate() {
            if index == CoroutineArgs::UNRESUMED || index == CoroutineArgs::POISONED {
                continue;
            }

            let index = VariantIdx::new(index);
            let variant_place = tcx.mk_place_downcast_unnamed(coroutine, index);
            let tys: IndexVec<FieldIdx, Ty<'tcx>> = tys.collect();
            let field_states = &layout.variant_fields[index];
            assert_eq!(tys.len(), field_states.len());

            let mut variant = Variant { index, drop_flags: Vec::new(), fields: Vec::new() };
            for (field, state) in field_states.iter_enumerated() {
                let place = tcx.mk_place_field(variant_place, field, tys[field]);
                let drop_flag = match *state {
                    DurableField::DropFlag => {
                        variant.drop_flags.push(place);
                        continue;
                    }
                    DurableField::Uninit => continue,
                    DurableField::Init => None,
                    DurableField::InitIf(flag) => {
                        Some(tcx.mk_place_field(variant_place, flag, tys[flag]))
                    }
                };
                variant.fields.push(Field { place, ty: tys[field], drop_flag });
            }
            variants.push(variant);
        }
        variants
    }

    /// A hash that changes with everything that would make a saved state meaningless: the compiler,
    /// the type of the coroutine including its generic arguments, its code and its layout.
    fn hash(&self) -> Operand<'tcx> {
        let tcx = self.tcx;
        let body = tcx.optimized_mir(self.coroutine_def_id);
        let layout = body.coroutine.as_ref().unwrap().durable_layout.as_ref().unwrap();
        let typing_env = ty::TypingEnv::fully_monomorphized_no_rigid_aliases();
        let type_hash = tcx.type_id_hash(self.self_ty);

        // Notice changes to the definitions of the stored types, as far as possible.
        let field_tys = self.args.state_tys(self.coroutine_def_id, tcx).flatten();
        let type_layouts: Vec<_> = [self.self_ty]
            .into_iter()
            .chain(field_tys)
            .map(|ty| {
                let ty = tcx.normalize_erasing_regions(typing_env, ty::Unnormalized::new_wip(ty));
                match tcx.layout_of(typing_env.as_query_input(ty)) {
                    Ok(layout) => layout.layout,
                    Err(err) => bug!("no layout for `{ty}` in durable coroutine: {err:?}"),
                }
            })
            .collect();

        let hash: Hash128 = tcx.with_stable_hashing_context(|mut hcx| {
            let mut hasher = StableHasher::new();
            hcx.while_hashing_spans(false, |hcx| {
                tcx.sess.cfg_version.stable_hash(hcx, &mut hasher);
                type_hash.stable_hash(hcx, &mut hasher);
                layout.stable_hash(hcx, &mut hasher);
                type_layouts.stable_hash(hcx, &mut hasher);
            });
            hasher.finish()
        });
        let hash = hash.as_u128();

        self.constant(Const::from_bits(tcx, hash, typing_env, tcx.types.u128))
    }

    fn block(&mut self, is_cleanup: bool) -> BasicBlock {
        let source_info = SourceInfo::outermost(self.span);
        // The caller is going to replace this terminator.
        let terminator = Terminator { source_info, kind: TerminatorKind::Unreachable };
        self.blocks.push(BasicBlockData::new_stmts(ThinVec::new(), terminator, is_cleanup))
    }

    fn terminate(&mut self, block: BasicBlock, kind: TerminatorKind<'tcx>) {
        self.blocks[block].terminator.kind = kind;
    }

    fn push(&mut self, block: BasicBlock, kind: StatementKind<'tcx>) {
        let source_info = SourceInfo::outermost(self.span);
        self.blocks[block].statements.push(Statement::new(source_info, kind));
    }

    fn assign(&mut self, block: BasicBlock, place: Place<'tcx>, rvalue: Rvalue<'tcx>) {
        self.push(block, StatementKind::Assign(Box::new((place, rvalue))));
    }

    fn temp(&mut self, ty: Ty<'tcx>) -> Place<'tcx> {
        Place::from(self.local_decls.push(LocalDecl::new(ty, self.span)))
    }

    fn constant(&self, const_: Const<'tcx>) -> Operand<'tcx> {
        Operand::Constant(Box::new(ConstOperand { span: self.span, user_ty: None, const_ }))
    }

    fn u32_const(&self, value: u32) -> Operand<'tcx> {
        let typing_env = ty::TypingEnv::fully_monomorphized_no_rigid_aliases();
        self.constant(Const::from_bits(self.tcx, value.into(), typing_env, self.tcx.types.u32))
    }

    fn lang_fn(&self, item: LangItem) -> Operand<'tcx> {
        let def_id = self.tcx.require_lang_item(item, self.span);
        let ty = self.tcx.type_of(def_id).instantiate_identity().skip_norm_wip();
        self.constant(Const::zero_sized(ty))
    }

    /// The same method as the one this shim implements, for another type.
    fn trait_fn(&self, ty: Ty<'tcx>) -> Operand<'tcx> {
        let ty = self.tcx.type_of(self.def_id).instantiate(self.tcx, &[ty.into()]).skip_norm_wip();
        self.constant(Const::zero_sized(ty))
    }

    /// Reborrows the second argument, which is a `&mut dyn Sink` or `&mut dyn Source`.
    fn reborrow_stream(&mut self, block: BasicBlock) -> Operand<'tcx> {
        let stream = Place::from(Local::arg(1));
        let reborrow = self.temp(self.local_decls[stream.local].ty);
        self.assign(
            block,
            reborrow,
            Rvalue::Ref(
                self.tcx.lifetimes.re_erased,
                BorrowKind::Mut { kind: MutBorrowKind::Default },
                self.tcx.mk_place_deref(stream),
            ),
        );
        Operand::Move(reborrow)
    }

    fn switch(
        &mut self,
        block: BasicBlock,
        discr: Operand<'tcx>,
        targets: Vec<(u128, BasicBlock)>,
        otherwise: BasicBlock,
    ) {
        let targets = SwitchTargets::new(targets.into_iter(), otherwise);
        self.terminate(block, TerminatorKind::SwitchInt { discr, targets });
    }

    /// Terminates `block` with a jump to `otherwise` if `field` holds no value. Returns the block to
    /// continue with if it does.
    fn branch_on_drop_flag(
        &mut self,
        block: BasicBlock,
        field: Field<'tcx>,
        otherwise: BasicBlock,
    ) -> BasicBlock {
        let Some(drop_flag) = field.drop_flag else { return block };
        let is_init = self.block(self.blocks[block].is_cleanup);
        self.switch(block, Operand::Copy(drop_flag), vec![(0, otherwise)], is_init);
        is_init
    }

    /// Returns a block that drops `field` if it holds a value, and then jumps to `target`.
    fn drop_field(
        &mut self,
        field: Field<'tcx>,
        target: BasicBlock,
        unwind: UnwindAction,
    ) -> BasicBlock {
        let start = self.block(self.blocks[target].is_cleanup);
        let block = self.branch_on_drop_flag(start, field, target);
        self.terminate(
            block,
            TerminatorKind::Drop { place: field.place, target, unwind, replace: false, drop: None },
        );
        start
    }

    /// Terminates `block` with a call of a function that returns a `Result`, and returns the block
    /// to continue with if it is `Ok`. Jumps to `on_error` if it is `Err`.
    fn call_fallible(
        &mut self,
        block: BasicBlock,
        func: Operand<'tcx>,
        args: Vec<Operand<'tcx>>,
        destination: Place<'tcx>,
        unwind: UnwindAction,
        on_error: BasicBlock,
    ) -> BasicBlock {
        let check = self.block(false);
        self.terminate(
            block,
            TerminatorKind::Call {
                func,
                args: args.into_iter().map(|node| Spanned { node, span: DUMMY_SP }).collect(),
                destination,
                target: Some(check),
                unwind,
                call_source: CallSource::Normal,
                fn_span: self.span,
            },
        );

        let result_ty = destination.ty(&self.local_decls, self.tcx).ty;
        let discr = self.temp(result_ty.discriminant_ty(self.tcx));
        self.assign(check, discr, Rvalue::Discriminant(destination));
        let is_ok = self.block(false);
        self.switch(check, Operand::Move(discr), vec![(OK.as_u32() as u128, is_ok)], on_error);
        is_ok
    }

    /// Like `call_fallible`, but for functions that return more than `Result<(), Error>`. Writes an
    /// error to the return place. Returns the place of the value together with the next block.
    fn call_and_unwrap(
        &mut self,
        block: BasicBlock,
        func: Operand<'tcx>,
        args: Vec<Operand<'tcx>>,
        unwind: UnwindAction,
        on_error: BasicBlock,
    ) -> (BasicBlock, Place<'tcx>) {
        let tcx = self.tcx;
        let result_ty = func.ty(&self.local_decls, tcx).fn_sig(tcx).output();
        let result_ty = tcx.instantiate_bound_regions_with_erased(result_ty);
        let ty::Adt(_, result_args) = result_ty.kind() else {
            span_bug!(self.span, "expected a `Result`, got `{result_ty}`");
        };
        let payload = |result, variant, index| {
            let variant = tcx.mk_place_downcast_unnamed(result, variant);
            tcx.mk_place_field(variant, FieldIdx::ZERO, result_args.type_at(index))
        };

        let result = self.temp(result_ty);
        let is_err = self.block(false);
        let is_ok = self.call_fallible(block, func, args, result, unwind, is_err);
        self.assign_err(is_err, Operand::Move(payload(result, ERR, 1)));
        self.terminate(is_err, TerminatorKind::goto(on_error));
        (is_ok, payload(result, OK, 0))
    }

    fn assign_return_value(
        &mut self,
        block: BasicBlock,
        variant: VariantIdx,
        value: Operand<'tcx>,
    ) {
        let ty = self.local_decls[RETURN_PLACE].ty;
        let ty::Adt(adt, args) = ty.kind() else {
            span_bug!(self.span, "expected a `Result`, got `{ty}`");
        };
        let kind = AggregateKind::Adt(adt.did(), variant, args, None, None);
        self.assign(
            block,
            Place::return_place(),
            Rvalue::Aggregate(Box::new(kind), IndexVec::from_raw(vec![value])),
        );
    }

    fn assign_err(&mut self, block: BasicBlock, error: Operand<'tcx>) {
        self.assign_return_value(block, ERR, error);
    }

    fn return_ok(&mut self, block: BasicBlock) {
        let unit = self.constant(Const::zero_sized(self.tcx.types.unit));
        self.assign_return_value(block, OK, unit);
        self.terminate(block, TerminatorKind::Return);
    }

    /// Returns the error that the library has for variants which cannot be saved or restored.
    fn return_invalid_state(&mut self, block: BasicBlock, state: Operand<'tcx>) {
        let func = self.lang_fn(LangItem::DurableInvalidState);
        let error_ty = func.ty(&self.local_decls, self.tcx).fn_sig(self.tcx).output();
        let error_ty = self.tcx.instantiate_bound_regions_with_erased(error_ty);
        let error = self.temp(error_ty);
        let next = self.block(false);
        self.terminate(
            block,
            TerminatorKind::Call {
                func,
                args: [Spanned { node: state, span: DUMMY_SP }].into(),
                destination: error,
                target: Some(next),
                unwind: UnwindAction::Continue,
                call_source: CallSource::Normal,
                fn_span: self.span,
            },
        );
        self.assign_err(next, Operand::Move(error));
        self.terminate(next, TerminatorKind::Return);
    }
}
