//! Shims that implement the `Durable` lang trait for coroutines of `#[durable] async fn`.
//!
//! What a saved coroutine looks like is up to the library. The shims call its functions with:
//!
//! - A header with the name of the function, a hash of its source, and the name of the state.
//! - For each value that is stored in this state its name, followed by the value itself. These are
//!   the upvars of an unresumed coroutine, and locals of a suspended one. Locals that may have been
//!   moved are marked as such if they were.
//! - The end.
//!
//! Nothing in there depends on MIR or on the layout of the coroutine, so a program can restore what
//! another build of it has saved. Values are looked up by name.
//!
//! Compared to the `Clone` shim of coroutines, the calls of these shims return a `Result` rather than
//! the value itself. So besides unwinding there is a second way for them to fail.

use itertools::Itertools;
use rustc_abi::{FieldIdx, VariantIdx};
use rustc_attr_ir::find_attr;
use rustc_attr_ir::lang_items::LangItem;
use rustc_data_structures::thin_vec::ThinVec;
use rustc_hir::def_id::DefId;
use rustc_index::{Idx, IndexVec};
use rustc_middle::mir::interpret::CTFE_ALLOC_SALT;
use rustc_middle::mir::*;
use rustc_middle::ty::print::{
    with_no_trimmed_paths, with_no_visible_paths, with_resolve_crate_name,
};
use rustc_middle::ty::{self, CoroutineArgs, CoroutineArgsExt, Ty, TyCtxt};
use rustc_span::{DUMMY_SP, Span, Spanned, Symbol, bug, span_bug};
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
    name: Symbol,
    /// The drop flag that tells if there is a value in `place`.
    drop_flag: Option<Place<'tcx>>,
}

/// A variant of the coroutine that can be saved.
struct Variant<'tcx> {
    index: VariantIdx,
    name: Symbol,
    /// Drop flags with a known value.
    known_flags: Vec<(Place<'tcx>, bool)>,
    fields: Vec<Field<'tcx>>,
    /// Other drop flags, with the index of the field whose presence they follow.
    dependent_flags: Vec<(Place<'tcx>, usize)>,
}

fn durable_layout<'tcx>(
    tcx: TyCtxt<'tcx>,
    coroutine_def_id: DefId,
    args: CoroutineArgs<TyCtxt<'tcx>>,
) -> &'tcx DurableLayout {
    // Futures of an async closure have another body if they come from `FnOnce`, see
    // `TyCtxt::coroutine_layout`.
    let identity_ty = tcx.type_of(coroutine_def_id).instantiate_identity().skip_norm_wip();
    let ty::Coroutine(_, identity_args) = identity_ty.kind() else {
        bug!("durable coroutine of type `{identity_ty}`");
    };
    let body = if args.kind_ty() == identity_args.as_coroutine().kind_ty() {
        tcx.optimized_mir(coroutine_def_id)
    } else {
        tcx.optimized_mir(tcx.coroutine_by_move_body_def_id(coroutine_def_id))
    };
    let Some(layout) = body.coroutine.as_ref().and_then(|info| info.durable_layout.as_ref()) else {
        span_bug!(body.span, "durable coroutine without durable layout");
    };
    layout
}

/// The path of the function together with its generic arguments, unless the user gave it another name.
/// Async blocks and async closures are named after the item that they are in. This must not contain
/// anything that depends on how the program is built.
fn function_name<'tcx>(
    tcx: TyCtxt<'tcx>,
    coroutine_def_id: DefId,
    args: CoroutineArgs<TyCtxt<'tcx>>,
) -> String {
    let anonymous_name = durable_layout(tcx, coroutine_def_id, args).anonymous_name;
    let named_def_id = match anonymous_name {
        Some(_) => tcx.typeck_root_def_id(coroutine_def_id),
        None => tcx.coroutine_source_def_id(coroutine_def_id),
    };
    let mut name = match find_attr!(tcx, named_def_id, Durable(_, name) => *name).flatten() {
        Some(name) => name.to_string(),
        None => tcx.def_path_str(named_def_id),
    };
    if let Some(anonymous_name) = anonymous_name {
        name.push_str(&format!("::{anonymous_name}"));
    }
    let args = args.parent_args().iter().copied().filter(|arg| arg.as_region().is_none());
    let args = args.map(|arg| generic_arg_name(tcx, arg)).join(", ");
    if !args.is_empty() {
        name.push_str(&format!("<{args}>"));
    }
    name
}

/// The types of async blocks and async closures are usually printed with the path of the source file
/// and a line number. Uses the names of the futures instead if they are durable.
fn generic_arg_name<'tcx>(tcx: TyCtxt<'tcx>, arg: ty::GenericArg<'tcx>) -> String {
    let mut name = arg.to_string();
    // Outer types come first, so what is left of inner ones is not a part of a name already.
    for ty in arg.walk().filter_map(|arg| arg.as_type()) {
        if let ty::Coroutine(def_id, args) = ty.kind()
            && tcx.coroutine_is_durable(def_id)
            && tcx.is_closure_like(tcx.coroutine_source_def_id(def_id))
        {
            let ty_name = ty.to_string();
            if name.contains(&ty_name) {
                name = name.replace(&ty_name, &function_name(tcx, def_id, args.as_coroutine()));
            }
        }
    }
    name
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
        let mut targets = Vec::new();
        for variant in self.variants() {
            let mut block = self.block(false);
            targets.push((variant.index.as_u32() as u128, block));

            let func = self.lang_fn(LangItem::DurableSaveHeader);
            let args = vec![
                self.reborrow_stream(block),
                self.function_name(),
                self.source_hash(),
                self.str_const(variant.name.as_str()),
            ];
            block = self.call_fallible(block, func, args, result, UnwindAction::Continue, return_);

            for field in variant.fields {
                let next = self.block(false);
                let name = self.str_const(field.name.as_str());
                if field.drop_flag.is_some() {
                    let moved = self.block(false);
                    block = self.branch_on_drop_flag(block, field, moved);
                    let func = self.lang_fn(LangItem::DurableSaveMoved);
                    let args = vec![self.reborrow_stream(moved), name.clone()];
                    let unwind = UnwindAction::Continue;
                    let saved = self.call_fallible(moved, func, args, result, unwind, return_);
                    self.terminate(saved, TerminatorKind::goto(next));
                }

                let func = self.lang_fn(LangItem::DurableSaveField);
                let args = vec![self.reborrow_stream(block), name];
                block =
                    self.call_fallible(block, func, args, result, UnwindAction::Continue, return_);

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

            let func = self.lang_fn(LangItem::DurableSaveEnd);
            let args = vec![self.reborrow_stream(block)];
            block = self.call_fallible(block, func, args, result, UnwindAction::Continue, return_);
            self.return_ok(block);
        }

        // There is nothing meaningful to save once the coroutine has panicked.
        let poisoned = self.block(false);
        targets.push((CoroutineArgs::POISONED as u128, poisoned));
        self.return_error(poisoned, LangItem::DurablePanicked, vec![]);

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
        let args = vec![self.reborrow_stream(entry), self.function_name(), self.source_hash()];
        let mut find_state =
            self.call_fallible(entry, func, args, result, UnwindAction::Continue, return_);

        for variant in self.variants() {
            let func = self.lang_fn(LangItem::DurableRestoreState);
            let name = self.str_const(variant.name.as_str());
            let args = vec![self.reborrow_stream(find_state), name];
            let (compared, is_same) =
                self.call_and_unwrap(find_state, func, args, UnwindAction::Continue, return_);
            find_state = self.block(false);
            let mut block = self.block(false);
            self.switch(compared, Operand::Copy(is_same), vec![(0, find_state)], block);

            // Where to go if something fails, after an error and when unwinding. These blocks drop
            // everything that has been restored so far.
            let mut on_error = return_;
            let mut on_unwind = resume_unwind;

            for (flag, value) in variant.known_flags {
                self.assign_flag(block, flag, self.bool_const(value));
            }

            for (index, field) in variant.fields.into_iter().enumerate() {
                let next = self.block(false);
                let name = self.str_const(field.name.as_str());
                let args = vec![self.reborrow_stream(block), name];
                let unwind = UnwindAction::Cleanup(on_unwind);
                if let Some(drop_flag) = field.drop_flag {
                    let func = self.lang_fn(LangItem::DurableRestoreOptionalField);
                    let is_present;
                    (block, is_present) = self.call_and_unwrap(block, func, args, unwind, on_error);
                    self.assign_flag(block, drop_flag, Operand::Copy(is_present));
                    for &(flag, owner) in &variant.dependent_flags {
                        if owner == index && flag != drop_flag {
                            self.assign_flag(block, flag, Operand::Copy(is_present));
                        }
                    }
                    block = self.branch_on_drop_flag(block, field, next);
                } else {
                    let func = self.lang_fn(LangItem::DurableRestoreField);
                    block = self.call_fallible(block, func, args, result, unwind, on_error);
                }

                let field_ptr = self.temp(Ty::new_mut_ptr(self.tcx, field.ty));
                self.assign(block, field_ptr, Rvalue::RawPtr(RawPtrKind::Mut, field.place));
                let func = self.trait_fn(field.ty);
                let args = vec![Operand::Move(field_ptr), self.reborrow_stream(block)];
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

            let func = self.lang_fn(LangItem::DurableRestoreEnd);
            let args = vec![self.reborrow_stream(block)];
            let unwind = UnwindAction::Cleanup(on_unwind);
            block = self.call_fallible(block, func, args, result, unwind, on_error);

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

        let stream = self.reborrow_stream(find_state);
        self.return_error(find_state, LangItem::DurableUnknownState, vec![stream]);
        self.into_mir()
    }

    fn durable_layout(&self) -> &'tcx DurableLayout {
        durable_layout(self.tcx, self.coroutine_def_id, self.args)
    }

    /// Everything that has to be saved, for all variants except for the poisoned one.
    fn variants(&self) -> Vec<Variant<'tcx>> {
        let tcx = self.tcx;
        let coroutine = self.coroutine();
        let layout = self.durable_layout();

        let unresumed = VariantIdx::new(CoroutineArgs::UNRESUMED);
        let unresumed_place = tcx.mk_place_downcast_unnamed(coroutine, unresumed);
        let upvars = self.args.upvar_tys().iter().zip_eq(&layout.upvar_names).enumerate().map(
            |(index, (ty, &name))| Field {
                place: tcx.mk_place_field(unresumed_place, FieldIdx::new(index), ty),
                ty,
                name,
                drop_flag: None,
            },
        );
        let mut variants = vec![Variant {
            index: unresumed,
            name: layout.variant_names[unresumed],
            known_flags: Vec::new(),
            fields: upvars.collect(),
            dependent_flags: Vec::new(),
        }];

        for (index, tys) in self.args.state_tys(self.coroutine_def_id, tcx).enumerate() {
            if index == CoroutineArgs::UNRESUMED || index == CoroutineArgs::POISONED {
                continue;
            }

            let index = VariantIdx::new(index);
            let name = layout.variant_names[index];
            let variant_place = tcx.mk_place_downcast_unnamed(coroutine, index);
            let tys: IndexVec<FieldIdx, Ty<'tcx>> = tys.collect();
            let field_states = &layout.variant_fields[index];
            assert_eq!(tys.len(), field_states.len());

            let mut known_flags = Vec::new();
            let mut dependent_flags = Vec::new();
            let mut fields = Vec::new();
            let mut field_indices = Vec::new();
            for (field, state) in field_states.iter_enumerated() {
                let place = tcx.mk_place_field(variant_place, field, tys[field]);
                let (name, drop_flag) = match *state {
                    DurableField::DropFlag(DurableDropFlag::Known(value)) => {
                        known_flags.push((place, value));
                        continue;
                    }
                    DurableField::DropFlag(DurableDropFlag::IsInit(owner)) => {
                        dependent_flags.push((place, owner));
                        continue;
                    }
                    DurableField::Uninit => continue,
                    DurableField::Init { name } => (name, None),
                    DurableField::InitIf { name, flag } => {
                        (name, Some(tcx.mk_place_field(variant_place, flag, tys[flag])))
                    }
                };
                field_indices.push(field);
                fields.push(Field { place, ty: tys[field], name, drop_flag });
            }
            let dependent_flags = dependent_flags.into_iter().map(|(place, owner)| {
                let owner = field_indices.iter().position(|&field| field == owner);
                (place, owner.expect("drop flag of a field that is not saved"))
            });
            let dependent_flags = dependent_flags.collect();
            variants.push(Variant { index, name, known_flags, fields, dependent_flags });
        }
        variants
    }

    fn function_name(&self) -> Operand<'tcx> {
        let tcx = self.tcx;
        let name = with_resolve_crate_name!(with_no_trimmed_paths!(with_no_visible_paths!(
            function_name(tcx, self.coroutine_def_id, self.args)
        )));
        self.str_const(&name)
    }

    fn source_hash(&self) -> Operand<'tcx> {
        let [low, high] = self.durable_layout().source_hash;
        let hash = u128::from(high) << 64 | u128::from(low);
        let typing_env = ty::TypingEnv::fully_monomorphized_no_rigid_aliases();
        self.constant(Const::from_bits(self.tcx, hash, typing_env, self.tcx.types.u128))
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

    fn bool_const(&self, value: bool) -> Operand<'tcx> {
        self.constant(Const::from_bool(self.tcx, value))
    }

    fn str_const(&self, value: &str) -> Operand<'tcx> {
        let alloc_id = self.tcx.allocate_bytes_dedup(value.as_bytes(), CTFE_ALLOC_SALT);
        let value = ConstValue::Slice { alloc_id, meta: value.len() as u64 };
        self.constant(Const::Val(value, Ty::new_static_str(self.tcx)))
    }

    fn assign_flag(&mut self, block: BasicBlock, flag: Place<'tcx>, value: Operand<'tcx>) {
        self.assign(block, flag, Rvalue::Use(value, WithRetag::No));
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

    /// Returns an error that is created by a function of the library.
    fn return_error(&mut self, block: BasicBlock, func: LangItem, args: Vec<Operand<'tcx>>) {
        let func = self.lang_fn(func);
        let error_ty = func.ty(&self.local_decls, self.tcx).fn_sig(self.tcx).output();
        let error_ty = self.tcx.instantiate_bound_regions_with_erased(error_ty);
        let error = self.temp(error_ty);
        let next = self.block(false);
        self.terminate(
            block,
            TerminatorKind::Call {
                func,
                args: args.into_iter().map(|node| Spanned { node, span: DUMMY_SP }).collect(),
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
