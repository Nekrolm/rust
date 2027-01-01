use rustc_feature::AttributeStability;

use super::prelude::*;

pub(crate) struct MayDangleParser;
impl NoArgsAttributeParser for MayDangleParser {
    const PATH: &[Symbol] = &[sym::may_dangle];
    const ALLOWED_TARGETS: AllowedTargets<'_> =
        AllowedTargets::AllowList(&[Allow(Target::TypeParam), Allow(Target::LifetimeParam)]);
    const STABILITY: AttributeStability = unstable!(dropck_eyepatch);
    const CREATE: fn(span: Span) -> AttributeKind = AttributeKind::MayDangle;
}

pub(crate) struct ComptimeParser;
impl NoArgsAttributeParser for ComptimeParser {
    const PATH: &[Symbol] = &[sym::rustc_comptime];
    const ALLOWED_TARGETS: AllowedTargets<'_> = AllowedTargets::AllowList(&[
        Allow(Target::Method(MethodKind::Inherent)),
        Allow(Target::Fn),
        Allow(Target::Impl { of_trait: false }),
    ]);
    const STABILITY: AttributeStability = unstable!(rustc_attrs);
    const CREATE: fn(Span) -> AttributeKind = AttributeKind::RustcComptime;
}

pub(crate) struct AlwaysGcaParser;
impl NoArgsAttributeParser for AlwaysGcaParser {
    const PATH: &[Symbol] = &[sym::rustc_always_gca];
    const ALLOWED_TARGETS: AllowedTargets<'_> =
        AllowedTargets::AllowList(&[Allow(Target::AssocConst(AssocCtxt::Trait))]);
    const STABILITY: AttributeStability = unstable!(gca_min_const_items);
    const CREATE: fn(Span) -> AttributeKind = |_| AttributeKind::AlwaysGca;
}

pub(crate) struct UncheckedTypeAliasParser;
impl NoArgsAttributeParser for UncheckedTypeAliasParser {
    const PATH: &[Symbol] = &[sym::rustc_unchecked_type_alias];
    const ALLOWED_TARGETS: AllowedTargets<'_> =
        AllowedTargets::AllowList(&[Allow(Target::TyAlias)]);
    const STABILITY: AttributeStability = unstable!(marked_unchecked_type_aliases);
    const CREATE: fn(Span) -> AttributeKind = |_| AttributeKind::UncheckedTypeAlias;
}

/// `#[durable]` is not checked against `async` here, because targets do not carry that information.
/// `rustc_passes::check_attr` rejects it on functions that are not `async`.
pub(crate) struct DurableParser;

impl NoArgsAttributeParser for DurableParser {
    const PATH: &[Symbol] = &[sym::durable];
    const ALLOWED_TARGETS: AllowedTargets<'_> = AllowedTargets::AllowList(&[
        Allow(Target::Fn),
        Allow(Target::Method(MethodKind::Inherent)),
        Allow(Target::Method(MethodKind::Trait { body: false })),
        Allow(Target::Method(MethodKind::Trait { body: true })),
        Allow(Target::Method(MethodKind::TraitImpl)),
    ]);
    const STABILITY: AttributeStability = unstable!(durable_coroutines);
    const CREATE: fn(Span) -> AttributeKind = AttributeKind::Durable;
}
