//! Values computed by queries that use MIR.

use std::fmt::{self, Debug};

use rustc_abi::{FieldIdx, PackCoroutineLayout, VariantIdx};
use rustc_errors::ErrorGuaranteed;
use rustc_index::IndexVec;
use rustc_index::bit_set::BitMatrix;
use rustc_macros::{StableHash, TyDecodable, TyEncodable, TypeFoldable, TypeVisitable};
use rustc_span::def_id::DefId;
use rustc_span::{Span, Symbol};

use super::{BorrowKind, Const, ConstValue, Local, SourceInfo};
use crate::ty::{self, CoroutineArgsExt, Ty};

rustc_index::newtype_index! {
    #[stable_hash]
    #[encodable]
    #[debug_format = "_s{}"]
    pub struct CoroutineSavedLocal {}
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[derive(TyEncodable, TyDecodable, StableHash, TypeFoldable, TypeVisitable)]
pub struct CoroutineSavedTy<'tcx> {
    pub ty: Ty<'tcx>,
    /// Source info corresponding to the local in the original MIR body.
    pub source_info: SourceInfo,
    /// Whether the local should be ignored for trait bound computations.
    pub ignore_for_traits: bool,
    /// Whether the coroutine is the one of a `#[durable(pinned)] async fn`, and there is no need to
    /// save the local: it only holds references that are going to be restored by borrowing again, or
    /// nothing uses it anymore.
    pub ignore_for_durable: bool,
    /// The name for debuginfo.
    pub debuginfo_name: Option<Symbol>,
}

/// The layout of coroutine state.
#[derive(Clone, PartialEq, Eq)]
#[derive(TyEncodable, TyDecodable, StableHash, TypeFoldable, TypeVisitable)]
pub struct CoroutineLayout<'tcx> {
    /// The type of every local stored inside the coroutine.
    pub field_tys: IndexVec<CoroutineSavedLocal, CoroutineSavedTy<'tcx>>,

    /// Which of the above fields are in each variant. Note that one field may
    /// be stored in multiple variants.
    pub variant_fields: IndexVec<VariantIdx, IndexVec<FieldIdx, CoroutineSavedLocal>>,

    /// The source that led to each variant being created (usually, a yield or
    /// await).
    pub variant_source_info: IndexVec<VariantIdx, SourceInfo>,

    /// Which saved locals are storage-live at the same time. Locals that do not
    /// have conflicts with each other are allowed to overlap in the computed
    /// layout.
    #[type_foldable(identity)]
    #[type_visitable(ignore)]
    pub storage_conflicts: BitMatrix<CoroutineSavedLocal, CoroutineSavedLocal>,

    /// Coroutine layout packing
    #[type_foldable(identity)]
    #[type_visitable(ignore)]
    pub pack: PackCoroutineLayout,
}

/// Describes which parts of the state of a durable coroutine hold a value, for each of its variants.
///
/// The layout alone is not enough to save a coroutine: a local that is stored in a variant may have
/// been moved out of already.
#[derive(Clone, Debug, PartialEq, Eq, TyEncodable, TyDecodable, StableHash)]
#[derive(TypeFoldable, TypeVisitable)]
pub struct DurableLayout<'tcx> {
    /// Parallel to `CoroutineLayout::variant_fields`. Upvars are not part of this: all of them are
    /// moved into locals before the first suspension point, so they only hold a value in the
    /// unresumed state.
    pub variant_fields: IndexVec<VariantIdx, IndexVec<FieldIdx, DurableField>>,

    /// The references in each variant, for coroutines of `#[durable(pinned)] async fn`. They have to
    /// be restored in this order.
    pub variant_references: IndexVec<VariantIdx, Vec<DurableReference<'tcx>>>,

    /// The names of the states. Apart from the reserved variants these are suspension points.
    pub variant_names: IndexVec<VariantIdx, Symbol>,

    /// Names of the upvars, which are the fields of the unresumed variant.
    pub upvar_names: Vec<Symbol>,

    /// For async blocks and async closures that the user did not name, what to call them within the
    /// item that they are in.
    pub anonymous_name: Option<Symbol>,

    /// Hash of the source of the function. It is the same for all platforms, build options and
    /// compilers.
    #[type_foldable(identity)]
    #[type_visitable(ignore)]
    pub source_hash: [u64; 2],
}

/// State of a field of a coroutine variant while the coroutine is suspended.
#[derive(Copy, Clone, Debug, PartialEq, Eq, TyEncodable, TyDecodable, StableHash)]
pub enum DurableField {
    /// The field always holds a value.
    Init { name: Symbol },

    /// The field holds a value only if this other field of the same variant, which is a drop flag,
    /// is `true`.
    InitIf { name: Symbol, flag: FieldIdx },

    /// The field is a drop flag introduced by drop elaboration. It always holds a `bool`. This is
    /// not saved, because it follows from which values are present.
    DropFlag(DurableDropFlag),

    /// The field never holds a value. It is only stored because of drops that are not going to
    /// happen, because the local has been moved.
    Uninit,

    /// The field holds a reference, or a value that consists of references. How to restore it is
    /// described by a [`DurableReference`].
    Reference,
}

/// A reference that is alive while a durable coroutine is suspended. It is not saved. Instead, the
/// same place is borrowed again once all values are at their final address.
#[derive(Clone, Debug, PartialEq, Eq, TyEncodable, TyDecodable, StableHash)]
#[derive(TypeFoldable, TypeVisitable)]
pub struct DurableReference<'tcx> {
    /// Where the reference is stored.
    pub base: DurableBase,
    /// If this is set, then `base` is the future of a durable function, and the reference is this
    /// argument of it.
    pub argument: Option<FieldIdx>,

    /// The name of the variable, unless it is a temporary.
    pub name: Option<Symbol>,
    /// A description of the place, for snapshots and errors.
    pub path: Symbol,

    pub origin: DurableOrigin<'tcx>,
}

/// Where a reference in a durable coroutine points to.
#[derive(Clone, Debug, PartialEq, Eq, TyEncodable, TyDecodable, StableHash)]
#[derive(TypeFoldable, TypeVisitable)]
pub struct DurableOrigin<'tcx> {
    pub root: DurableRoot<'tcx>,
    pub projection: Vec<DurableElem<'tcx>>,
    pub kind: DurableOriginKind,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, TyEncodable, TyDecodable, StableHash)]
pub enum DurableOriginKind {
    /// The value is a borrow of the place.
    Borrow(BorrowKind),
    /// The value is a copy of what is stored in the place.
    Copy,
}

#[derive(Clone, Debug, PartialEq, Eq, TyEncodable, TyDecodable, StableHash)]
#[derive(TypeFoldable, TypeVisitable)]
pub enum DurableRoot<'tcx> {
    Base(DurableBase),
    /// An argument of the function, which is an upvar of the coroutine.
    Argument(FieldIdx),
    Const(Const<'tcx>),
}

/// Something that the coroutine stores.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, TyEncodable, TyDecodable, StableHash)]
pub enum DurableBase {
    /// Only before the state transform.
    Local(Local),
    /// A field of the variant. Only after the state transform.
    Field(FieldIdx),
}

/// Like `PlaceElem`, but without types that can be computed.
#[derive(Copy, Clone, Debug, PartialEq, Eq, TyEncodable, TyDecodable, StableHash)]
#[derive(TypeFoldable, TypeVisitable)]
pub enum DurableElem<'tcx> {
    Deref,
    Field(FieldIdx),
    Downcast(VariantIdx),
    /// An element of an array.
    Index(u64),
    /// Not a projection of places, but of references to them: an unsizing coercion to a reference to
    /// this type.
    Unsize(Ty<'tcx>),
}

/// The value of a drop flag while the coroutine is suspended.
#[derive(Copy, Clone, Debug, PartialEq, Eq, TyEncodable, TyDecodable, StableHash)]
pub enum DurableDropFlag {
    Known(bool),
    /// Whether this other field of the same variant, which is `InitIf`, holds a value.
    IsInit(FieldIdx),
}

/// Initialization state of the locals of a durable coroutine at its suspension points.
///
/// It is known to drop elaboration, and consumed by the state transform to build a
/// [`DurableLayout`].
#[derive(Clone, Debug, TyEncodable, TyDecodable, StableHash)]
#[derive(TypeFoldable, TypeVisitable)]
pub struct DurableInitState<'tcx> {
    /// One element for each suspending block, in the order of blocks. Passes between drop
    /// elaboration and the state transform may remove blocks and so change their indices, but they
    /// keep their order.
    pub suspension_points: Vec<DurableSuspensionPoint<'tcx>>,

    /// All drop flags, together with the local that they or one of its parts belong to.
    pub drop_flags: Vec<(Local, Local)>,

    /// Locals that upvars have been moved into, unless this was done by the desugaring.
    pub captures: Vec<(Local, FieldIdx)>,
}

#[derive(Clone, Debug, TyEncodable, TyDecodable, StableHash)]
#[derive(TypeFoldable, TypeVisitable)]
pub struct DurableSuspensionPoint<'tcx> {
    pub source_info: SourceInfo,

    /// The states of all locals that existed before drop elaboration.
    pub locals: IndexVec<Local, DurableLocal>,

    /// The references that are alive. See [`DurableLayout::variant_references`].
    pub references: Vec<DurableReference<'tcx>>,
}

/// State of a local at a suspension point.
#[derive(Copy, Clone, Debug, PartialEq, Eq, TyEncodable, TyDecodable, StableHash)]
pub enum DurableLocal {
    Init,
    Uninit,
    /// Initialized only on some paths to the suspension point. If there is no drop flag then
    /// nothing uses the local anymore.
    MaybeInit {
        drop_flag: Option<Local>,
    },
    /// Some parts of the local may have been moved out of, but not all of them.
    PartiallyInit,
    /// See [`DurableField::Reference`].
    Reference,
}

impl Debug for CoroutineLayout<'_> {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_struct("CoroutineLayout")
            .field_with("field_tys", |fmt| {
                fmt.debug_map().entries(self.field_tys.iter_enumerated()).finish()
            })
            .field_with("variant_fields", |fmt| {
                let mut map = fmt.debug_map();
                for (idx, fields) in self.variant_fields.iter_enumerated() {
                    map.key_with(|fmt| {
                        let variant_name = ty::CoroutineArgs::variant_name(idx);
                        if fmt.alternate() {
                            write!(fmt, "{variant_name:9}({idx:?})")
                        } else {
                            write!(fmt, "{variant_name}")
                        }
                    });
                    // Force variant fields to print in regular mode instead of alternate mode.
                    map.value_with(|fmt| write!(fmt, "{fields:?}"));
                }
                map.finish()
            })
            .field("storage_conflicts", &self.storage_conflicts)
            .finish()
    }
}

/// The result of the `mir_const_qualif` query.
///
/// Each field (except `tainted_by_errors`) corresponds to an implementer of the `Qualif` trait in
/// `rustc_const_eval/src/transform/check_consts/qualifs.rs`. See that file for more information on each
/// `Qualif`.
#[derive(Clone, Copy, Debug, Default, TyEncodable, TyDecodable, StableHash)]
pub struct ConstQualifs {
    pub has_mut_interior: bool,
    pub needs_drop: bool,
    pub needs_non_const_drop: bool,
    pub tainted_by_errors: Option<ErrorGuaranteed>,
}
/// Outlives-constraints can be categorized to determine whether and why they
/// are interesting (for error reporting). Order of variants indicates sort
/// order of the category, thereby influencing diagnostic output.
///
/// See also `rustc_const_eval::borrow_check::constraints`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[derive(TyEncodable, TyDecodable, StableHash, TypeVisitable, TypeFoldable)]
pub enum ConstraintCategory<'tcx> {
    Return(ReturnConstraint),
    Yield,
    UseAsConst,
    UseAsStatic,
    TypeAnnotation(AnnotationSource),
    Cast {
        is_raw_ptr_dyn_type_cast: bool,
        /// Whether this cast is a coercion that was automatically inserted by the compiler.
        is_implicit_coercion: bool,
        /// Whether this is an unsizing coercion and if yes, this contains the target type.
        /// Region variables are erased to ReErased.
        unsize_to: Option<Ty<'tcx>>,
    },

    /// Contains the function type if available.
    CallArgument(Option<Ty<'tcx>>),
    CopyBound,
    SizedBound,
    Assignment,
    /// A constraint that came from a usage of a variable (e.g. in an ADT expression
    /// like `Foo { field: my_val }`)
    Usage,
    OpaqueType,
    ClosureUpvar(FieldIdx),

    /// A constraint from a user-written predicate
    /// with the provided span, written on the item
    /// with the given `DefId`
    Predicate(Span, DefId),

    /// A "boring" constraint (caused by the given location) is one that
    /// the user probably doesn't want to see described in diagnostics,
    /// because it is kind of an artifact of the type system setup.
    Boring,
    // Boring and applicable everywhere.
    BoringNoLocation,

    /// A constraint that doesn't correspond to anything the user sees.
    Internal,

    /// An internal constraint added when a region outlives a placeholder
    /// it cannot name and therefore has to outlive `'static`. The argument
    /// is the unnameable placeholder and the constraint is always between
    /// an SCC representative and `'static`.
    OutlivesUnnameablePlaceholder(
        #[type_foldable(identity)]
        #[type_visitable(ignore)]
        ty::RegionVid,
    ),

    // FIXME(-Zassumptions-on-binders): this is a temporary hack until we support
    // proper diagnostics for solver region constraints.
    SolverRegionConstraint(Span),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[derive(TyEncodable, TyDecodable, StableHash, TypeVisitable, TypeFoldable)]
pub enum ReturnConstraint {
    Normal,
    ClosureUpvar(FieldIdx),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[derive(TyEncodable, TyDecodable, StableHash, TypeVisitable, TypeFoldable)]
pub enum AnnotationSource {
    Ascription,
    Declaration,
    OpaqueCast,
    GenericArg,
}

/// The constituent parts of a mir constant of kind ADT or array.
#[derive(Copy, Clone, Debug, StableHash)]
pub struct DestructuredConstant<'tcx> {
    pub variant: Option<VariantIdx>,
    pub fields: &'tcx [(ConstValue, Ty<'tcx>)],
}
