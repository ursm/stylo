/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A [`@container`][container] rule.
//!
//! [container]: https://drafts.csswg.org/css-contain-3/#container-rule

use crate::computed_value_flags::ComputedValueFlags;
use crate::derives::*;
use crate::dom::{AttributeTracker, TElement};
use crate::logical_geometry::{LogicalSize, PhysicalSide, WritingMode};
use crate::parser::ParserContext;
use crate::properties::ComputedValues;
use crate::queries::feature::{AllowsRanges, Evaluator, FeatureFlags, QueryFeatureDescription};
use crate::queries::values::Orientation;
use crate::queries::{FeatureType, QueryCondition};
use crate::shared_lock::{
    DeepCloneWithLock, Locked, SharedRwLock, SharedRwLockReadGuard, ToCssWithGuard,
};
use crate::stylesheets::{CssRules, CustomMediaEvaluator};
use crate::stylist::Stylist;
use crate::values::computed::{CSSPixelLength, ContainerType, Context, Ratio};
use crate::values::specified::ContainerName;
use app_units::Au;
use cssparser::{Parser, SourceLocation};
use euclid::default::Size2D;
#[cfg(feature = "gecko")]
use malloc_size_of::{MallocSizeOfOps, MallocUnconditionalShallowSizeOf};
use selectors::kleene_value::KleeneValue;
use selectors::matching::ElementSelectorFlags;
use servo_arc::Arc;
use std::fmt::{self, Write};
use style_traits::arc_slice::ArcSlice;
use style_traits::{CssStringWriter, CssWriter, ParseError, StyleParseErrorKind, ToCss};

/// A container rule.
#[derive(Debug, ToShmem)]
pub struct ContainerRule {
    /// The container queries and name.
    pub conditions: ContainerConditions,
    /// The nested rules inside the block.
    pub rules: Arc<Locked<CssRules>>,
    /// The source position where this rule was found.
    pub source_location: SourceLocation,
}

impl ContainerRule {
    /// Measure heap usage.
    #[cfg(feature = "gecko")]
    pub fn size_of(&self, guard: &SharedRwLockReadGuard, ops: &mut MallocSizeOfOps) -> usize {
        // Measurement of other fields may be added later.
        self.rules.unconditional_shallow_size_of(ops)
            + self.rules.read_with(guard).size_of(guard, ops)
    }
}

impl DeepCloneWithLock for ContainerRule {
    fn deep_clone_with_lock(&self, lock: &SharedRwLock, guard: &SharedRwLockReadGuard) -> Self {
        let rules = self.rules.read_with(guard);
        Self {
            conditions: self.conditions.clone(),
            rules: Arc::new(lock.wrap(rules.deep_clone_with_lock(lock, guard))),
            source_location: self.source_location.clone(),
        }
    }
}

impl ToCssWithGuard for ContainerRule {
    fn to_css(&self, guard: &SharedRwLockReadGuard, dest: &mut CssStringWriter) -> fmt::Result {
        dest.write_str("@container ")?;
        {
            let mut writer = CssWriter::new(dest);
            self.conditions.to_css(&mut writer)?;
        }
        self.rules.read_with(guard).to_css_block(guard, dest)
    }
}

/// Contains all container conditions for a container rule.
///
/// https://drafts.csswg.org/css-conditional-5/#container-rule
#[derive(Clone, Debug, ToCss, ToShmem)]
#[css(comma)]
pub struct ContainerConditions(#[css(iterable)] pub ArcSlice<ContainerCondition>);

/// A container condition and filter, combined.
#[derive(Debug, ToShmem, ToCss)]
pub struct ContainerCondition {
    #[css(skip_if = "ContainerName::is_none")]
    name: ContainerName,
    condition: Option<QueryCondition>,
    #[css(skip)]
    flags: FeatureFlags,
}

/// The result of a successful container query lookup.
pub struct ContainerLookupResult<E> {
    /// The relevant container.
    pub element: E,
    /// The sizing / writing-mode information of the container.
    pub info: ContainerInfo,
    /// The style of the element.
    pub style: Arc<ComputedValues>,
}

fn container_type_axes(ty_: ContainerType, wm: WritingMode) -> FeatureFlags {
    if ty_.intersects(ContainerType::SIZE) {
        FeatureFlags::all_container_axes()
    } else if ty_.intersects(ContainerType::INLINE_SIZE) {
        let physical_axis = if wm.is_vertical() {
            FeatureFlags::CONTAINER_REQUIRES_HEIGHT_AXIS
        } else {
            FeatureFlags::CONTAINER_REQUIRES_WIDTH_AXIS
        };
        FeatureFlags::CONTAINER_REQUIRES_INLINE_AXIS | physical_axis
    } else {
        FeatureFlags::empty()
    }
}

enum TraversalResult<T> {
    InProgress,
    StopTraversal,
    Done(T),
}

fn traverse_container<E, F, R>(
    mut e: E,
    originating_element_style: Option<&ComputedValues>,
    evaluator: F,
) -> Option<(E, R)>
where
    E: TElement,
    F: Fn(E, Option<&ComputedValues>) -> TraversalResult<R>,
{
    if originating_element_style.is_some() {
        match evaluator(e, originating_element_style) {
            TraversalResult::InProgress => {},
            TraversalResult::StopTraversal => return None,
            TraversalResult::Done(result) => return Some((e, result)),
        }
    }
    while let Some(element) = e.traversal_parent() {
        match evaluator(element, None) {
            TraversalResult::InProgress => {},
            TraversalResult::StopTraversal => return None,
            TraversalResult::Done(result) => return Some((element, result)),
        }
        e = element;
    }

    None
}

impl ContainerCondition {
    /// Get the name of this condition.
    #[inline]
    pub fn name(&self) -> &ContainerName {
        &self.name
    }
    /// Get the query condition of this condition
    #[inline]
    pub fn query_condition(&self) -> Option<&QueryCondition> {
        self.condition.as_ref()
    }
    /// Parse a container condition.
    pub fn parse<'a>(
        context: &ParserContext,
        input: &mut Parser<'a, '_>,
    ) -> Result<Self, ParseError<'a>> {
        let name = input
            .try_parse(|input| ContainerName::parse_for_query(context, input))
            .ok()
            .unwrap_or_else(ContainerName::none);
        let condition = input
            .try_parse(|input| QueryCondition::parse(context, input, FeatureType::Container))
            .ok();
        if condition.is_none() && name.is_none() {
            return Err(input.new_custom_error(StyleParseErrorKind::UnspecifiedError));
        }
        let flags = condition
            .as_ref()
            .map_or(FeatureFlags::empty(), |c| c.cumulative_flags());
        Ok(Self {
            name,
            condition,
            flags,
        })
    }

    fn valid_container_info<E>(
        &self,
        potential_container: E,
        originating_element_style: Option<&ComputedValues>,
    ) -> TraversalResult<ContainerLookupResult<E>>
    where
        E: TElement,
    {
        let data;
        let style = match originating_element_style {
            Some(s) => s,
            None => {
                data = match potential_container.borrow_data() {
                    Some(d) => d,
                    None => return TraversalResult::InProgress,
                };
                &**data.styles.primary()
            },
        };
        let wm = style.writing_mode;
        let box_style = style.get_box();

        // Filter by container-type.
        let container_type = box_style.clone_container_type();
        let available_axes = container_type_axes(container_type, wm);
        if !available_axes.contains(self.flags.container_axes()) {
            return TraversalResult::InProgress;
        }

        if self.flags.contains(FeatureFlags::SCROLL_STATE)
            && !container_type.intersects(ContainerType::SCROLL_STATE)
        {
            return TraversalResult::InProgress;
        }

        // Filter by container-name.
        let container_name = box_style.clone_container_name();
        for filter_name in self.name.0.iter() {
            if !container_name.0.contains(filter_name) {
                return TraversalResult::InProgress;
            }
        }

        let size = potential_container.query_container_size(&box_style.clone_display());
        let scroll_state = if self.flags.contains(FeatureFlags::SCROLL_STATE) {
            potential_container.query_container_scroll_state()
        } else {
            ContainerScrollState::default()
        };
        let style = style.to_arc();
        TraversalResult::Done(ContainerLookupResult {
            element: potential_container,
            info: ContainerInfo {
                size,
                scroll_state,
                wm,
                inherited_style: {
                    potential_container.traversal_parent().and_then(|parent| {
                        parent
                            .borrow_data()
                            .and_then(|data| data.styles.get_primary().cloned())
                    })
                },
            },
            style,
        })
    }

    /// Performs container lookup for a given element.
    pub fn find_container<E>(
        &self,
        e: E,
        originating_element_style: Option<&ComputedValues>,
    ) -> Option<ContainerLookupResult<E>>
    where
        E: TElement,
    {
        // "If the <container-query> contains unknown or unsupported container features, no query
        // container will be selected for that <container-condition>."
        // https://drafts.csswg.org/css-conditional-5/#container-rule
        if self.flags.contains(FeatureFlags::UNKNOWN) {
            return None;
        }
        match traverse_container(
            e,
            originating_element_style,
            |element, originating_element_style| {
                self.valid_container_info(element, originating_element_style)
            },
        ) {
            Some((_, result)) => Some(result),
            None => None,
        }
    }

    /// Tries to match a container query condition for a given element.
    pub fn matches<E>(
        &self,
        stylist: &Stylist,
        element: E,
        originating_element_style: Option<&ComputedValues>,
        invalidation_flags: &mut ComputedValueFlags,
    ) -> KleeneValue
    where
        E: TElement,
    {
        let result = self.find_container(element, originating_element_style);
        let condition = match self.condition {
            Some(ref c) => c,
            None => {
                // Condition-less container query (name only): matches if a
                // named container was found.
                return KleeneValue::from(result.is_some());
            },
        };
        // We have to tag the invalidation flags here because style container
        // query matching may return early if we cannot find a suitable
        // container element right now. However, we must also consider the case
        // when an ancestor becomes a container and we have to invalidate this
        // element from not matching to matching.
        if self.flags.contains(FeatureFlags::STYLE) {
            invalidation_flags.insert(ComputedValueFlags::DEPENDS_ON_CONTAINER_STYLE_QUERY);
        }
        let (container, info) = match result {
            Some(r) => (r.element, (r.info, r.style)),
            None => {
                // If we did not find the named (or any) container,
                // the query must fail to match.
                return KleeneValue::False;
            },
        };
        // Set up the lookup for the container in question, as the condition may be using container
        // query lengths.
        let size_query_container_lookup = ContainerSizeQuery::for_element(
            container, /* known_parent_style = */ None, /* is_pseudo = */ false,
        );
        let mut attribute_tracker = AttributeTracker::new(&container);
        let matches = Context::for_container_query_evaluation(
            stylist.device(),
            Some(stylist),
            Some(info),
            size_query_container_lookup,
            &container,
            |context| {
                let matches = condition.matches(
                    context,
                    &mut CustomMediaEvaluator::none(),
                    &mut attribute_tracker,
                );
                let flags = context.style().flags();
                if flags.contains(ComputedValueFlags::USES_VIEWPORT_UNITS) {
                    // TODO(emilio): Might need something similar to improve
                    // invalidation of font relative container-query lengths.
                    invalidation_flags
                        .insert(ComputedValueFlags::USES_VIEWPORT_UNITS_ON_CONTAINER_QUERIES);
                }
                if flags.contains(ComputedValueFlags::USES_FONT_RELATIVE_UNITS) {
                    invalidation_flags
                        .insert(ComputedValueFlags::USES_FONT_RELATIVE_UNITS_ON_CONTAINER_QUERIES);
                }
                if flags.intersects(ComputedValueFlags::tree_counting_function_flags()) {
                    // Container query usage of sibling-index() and sibling-count() requires
                    // redoing selector matches on sibling changes. Although this is not itself
                    // a selector, the HAS_SLOW_SELECTOR flag is reused here because it has the
                    // required invalidation behavior.
                    container.apply_selector_flags(ElementSelectorFlags::HAS_SLOW_SELECTOR);
                }
                matches
            },
        );
        container.note_queried_attributes(&attribute_tracker.finalize());
        matches
    }
}

bitflags! {
    /// Sides of a container.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct ContainerSides: u8 {
        /// The top one.
        const TOP = 1 << 0;
        /// The right one.
        const RIGHT = 1 << 1;
        /// The bottom one.
        const BOTTOM = 1 << 2;
        /// The left one.
        const LEFT = 1 << 3;
        /// Those across the horizontal axis.
        const X = Self::LEFT.bits() | Self::RIGHT.bits();
        /// Those across the vertical axis.
        const Y = Self::TOP.bits() | Self::BOTTOM.bits();
    }
}

impl From<PhysicalSide> for ContainerSides {
    fn from(side: PhysicalSide) -> Self {
        match side {
            PhysicalSide::Top => Self::TOP,
            PhysicalSide::Right => Self::RIGHT,
            PhysicalSide::Bottom => Self::BOTTOM,
            PhysicalSide::Left => Self::LEFT,
        }
    }
}

/// What the features of `scroll-state()` ask of a container.
///
/// https://drafts.csswg.org/css-conditional-5/#scroll-state-container
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ContainerScrollState {
    /// The edges its sticky positioning keeps it inside of, shifted.
    pub stuck: ContainerSides,
    /// The edges past which it has something to scroll to.
    pub scrollable: ContainerSides,
    /// The edges its most recent relative scroll was towards.
    pub scrolled: ContainerSides,
    /// Whether it is the snap target of its scroll container horizontally…
    pub snapped_x: bool,
    /// …and vertically…
    pub snapped_y: bool,
    /// …and whether that scroll container's writing mode is a vertical one.
    pub snapped_in_vertical: bool,
}

/// Information needed to evaluate an individual container query.
#[derive(Clone)]
pub struct ContainerInfo {
    size: Size2D<Option<Au>>,
    scroll_state: ContainerScrollState,
    wm: WritingMode,
    inherited_style: Option<Arc<ComputedValues>>,
}

impl ContainerInfo {
    fn size(&self) -> Option<Size2D<Au>> {
        Some(Size2D::new(self.size.width?, self.size.height?))
    }

    /// Get a reference to the container's inherited style, if any.
    pub fn inherited_style(&self) -> Option<&ComputedValues> {
        self.inherited_style.as_deref()
    }
}

fn eval_width(context: &Context) -> Option<CSSPixelLength> {
    let info = context.container_info.as_ref()?;
    Some(CSSPixelLength::new(info.size.width?.to_f32_px()))
}

fn eval_height(context: &Context) -> Option<CSSPixelLength> {
    let info = context.container_info.as_ref()?;
    Some(CSSPixelLength::new(info.size.height?.to_f32_px()))
}

fn eval_inline_size(context: &Context) -> Option<CSSPixelLength> {
    let info = context.container_info.as_ref()?;
    Some(CSSPixelLength::new(
        LogicalSize::from_physical(info.wm, info.size)
            .inline?
            .to_f32_px(),
    ))
}

fn eval_block_size(context: &Context) -> Option<CSSPixelLength> {
    let info = context.container_info.as_ref()?;
    Some(CSSPixelLength::new(
        LogicalSize::from_physical(info.wm, info.size)
            .block?
            .to_f32_px(),
    ))
}

fn eval_aspect_ratio(context: &Context) -> Option<Ratio> {
    let info = context.container_info.as_ref()?;
    Some(Ratio::new(
        info.size.width?.0 as f32,
        info.size.height?.0 as f32,
    ))
}

fn eval_orientation(context: &Context, value: Option<Orientation>) -> KleeneValue {
    let size = match context.container_info.as_ref().and_then(|info| info.size()) {
        Some(size) => size,
        None => return KleeneValue::Unknown,
    };
    KleeneValue::from(Orientation::eval(size, value))
}

/// The values of the `stuck` feature.
#[derive(Clone, Copy, Debug, FromPrimitive, Parse, ToCss)]
#[repr(u8)]
#[allow(missing_docs)]
pub enum StuckEdge {
    None,
    Top,
    Right,
    Bottom,
    Left,
    BlockStart,
    InlineStart,
    BlockEnd,
    InlineEnd,
}

/// The values of the `scrollable` and `scrolled` features.
#[derive(Clone, Copy, Debug, FromPrimitive, Parse, ToCss)]
#[repr(u8)]
#[allow(missing_docs)]
pub enum ScrollDirection {
    None,
    Top,
    Right,
    Bottom,
    Left,
    BlockStart,
    InlineStart,
    BlockEnd,
    InlineEnd,
    X,
    Y,
    Block,
    Inline,
}

/// The values of the `snapped` feature.
#[derive(Clone, Copy, Debug, FromPrimitive, Parse, ToCss)]
#[repr(u8)]
#[allow(missing_docs)]
pub enum SnappedAxis {
    None,
    X,
    Y,
    Block,
    Inline,
    Both,
}

impl From<StuckEdge> for ScrollDirection {
    fn from(edge: StuckEdge) -> Self {
        match edge {
            StuckEdge::None => Self::None,
            StuckEdge::Top => Self::Top,
            StuckEdge::Right => Self::Right,
            StuckEdge::Bottom => Self::Bottom,
            StuckEdge::Left => Self::Left,
            StuckEdge::BlockStart => Self::BlockStart,
            StuckEdge::InlineStart => Self::InlineStart,
            StuckEdge::BlockEnd => Self::BlockEnd,
            StuckEdge::InlineEnd => Self::InlineEnd,
        }
    }
}

impl ScrollDirection {
    /// Whether `sides`, of a container of writing mode `wm`, are what is asked: any at all, where
    /// no value is.
    fn eval(sides: ContainerSides, wm: WritingMode, value: Option<Self>) -> bool {
        let (block, inline) = if wm.is_vertical() {
            (ContainerSides::X, ContainerSides::Y)
        } else {
            (ContainerSides::Y, ContainerSides::X)
        };
        sides.intersects(match value {
            None => ContainerSides::all(),
            Some(Self::None) => return sides.is_empty(),
            Some(Self::Top) => ContainerSides::TOP,
            Some(Self::Right) => ContainerSides::RIGHT,
            Some(Self::Bottom) => ContainerSides::BOTTOM,
            Some(Self::Left) => ContainerSides::LEFT,
            Some(Self::BlockStart) => wm.block_start_physical_side().into(),
            Some(Self::InlineStart) => wm.inline_start_physical_side().into(),
            Some(Self::BlockEnd) => wm.block_end_physical_side().into(),
            Some(Self::InlineEnd) => wm.inline_end_physical_side().into(),
            Some(Self::X) => ContainerSides::X,
            Some(Self::Y) => ContainerSides::Y,
            Some(Self::Block) => block,
            Some(Self::Inline) => inline,
        })
    }
}

fn eval_stuck(context: &Context, value: Option<StuckEdge>) -> KleeneValue {
    let Some(ref info) = context.container_info else {
        return KleeneValue::Unknown;
    };
    KleeneValue::from(ScrollDirection::eval(
        info.scroll_state.stuck,
        info.wm,
        value.map(Into::into),
    ))
}

fn eval_scrollable(context: &Context, value: Option<ScrollDirection>) -> KleeneValue {
    let Some(ref info) = context.container_info else {
        return KleeneValue::Unknown;
    };
    KleeneValue::from(ScrollDirection::eval(
        info.scroll_state.scrollable,
        info.wm,
        value,
    ))
}

fn eval_scrolled(context: &Context, value: Option<ScrollDirection>) -> KleeneValue {
    let Some(ref info) = context.container_info else {
        return KleeneValue::Unknown;
    };
    KleeneValue::from(ScrollDirection::eval(
        info.scroll_state.scrolled,
        info.wm,
        value,
    ))
}

fn eval_snapped(context: &Context, value: Option<SnappedAxis>) -> KleeneValue {
    let Some(ref info) = context.container_info else {
        return KleeneValue::Unknown;
    };
    let ContainerScrollState {
        snapped_x: x,
        snapped_y: y,
        snapped_in_vertical: vertical,
        ..
    } = info.scroll_state;
    KleeneValue::from(match value {
        None => x || y,
        Some(SnappedAxis::None) => !x && !y,
        Some(SnappedAxis::X) => x,
        Some(SnappedAxis::Y) => y,
        Some(SnappedAxis::Block) => if vertical { x } else { y },
        Some(SnappedAxis::Inline) => if vertical { y } else { x },
        Some(SnappedAxis::Both) => x && y,
    })
}

/// https://drafts.csswg.org/css-conditional-5/#scroll-state-container
pub static SCROLL_STATE_FEATURES: [QueryFeatureDescription; 4] = [
    feature!(
        atom!("stuck"),
        AllowsRanges::No,
        keyword_evaluator!(eval_stuck, StuckEdge),
        FeatureFlags::SCROLL_STATE,
    ),
    feature!(
        atom!("snapped"),
        AllowsRanges::No,
        keyword_evaluator!(eval_snapped, SnappedAxis),
        FeatureFlags::SCROLL_STATE,
    ),
    feature!(
        atom!("scrollable"),
        AllowsRanges::No,
        keyword_evaluator!(eval_scrollable, ScrollDirection),
        FeatureFlags::SCROLL_STATE,
    ),
    feature!(
        atom!("scrolled"),
        AllowsRanges::No,
        keyword_evaluator!(eval_scrolled, ScrollDirection),
        FeatureFlags::SCROLL_STATE,
    ),
];

/// https://drafts.csswg.org/css-contain-3/#container-features
///
/// TODO: Support style queries, perhaps.
pub static CONTAINER_FEATURES: [QueryFeatureDescription; 6] = [
    feature!(
        atom!("width"),
        AllowsRanges::Yes,
        Evaluator::OptionalLength(eval_width),
        FeatureFlags::CONTAINER_REQUIRES_WIDTH_AXIS,
    ),
    feature!(
        atom!("height"),
        AllowsRanges::Yes,
        Evaluator::OptionalLength(eval_height),
        FeatureFlags::CONTAINER_REQUIRES_HEIGHT_AXIS,
    ),
    feature!(
        atom!("inline-size"),
        AllowsRanges::Yes,
        Evaluator::OptionalLength(eval_inline_size),
        FeatureFlags::CONTAINER_REQUIRES_INLINE_AXIS,
    ),
    feature!(
        atom!("block-size"),
        AllowsRanges::Yes,
        Evaluator::OptionalLength(eval_block_size),
        FeatureFlags::CONTAINER_REQUIRES_BLOCK_AXIS,
    ),
    feature!(
        atom!("aspect-ratio"),
        AllowsRanges::Yes,
        Evaluator::OptionalNumberRatio(eval_aspect_ratio),
        // XXX from_bits_truncate is const, but the pipe operator isn't, so this
        // works around it.
        FeatureFlags::from_bits_truncate(
            FeatureFlags::CONTAINER_REQUIRES_BLOCK_AXIS.bits()
                | FeatureFlags::CONTAINER_REQUIRES_INLINE_AXIS.bits()
        ),
    ),
    feature!(
        atom!("orientation"),
        AllowsRanges::No,
        keyword_evaluator!(eval_orientation, Orientation),
        FeatureFlags::from_bits_truncate(
            FeatureFlags::CONTAINER_REQUIRES_BLOCK_AXIS.bits()
                | FeatureFlags::CONTAINER_REQUIRES_INLINE_AXIS.bits()
        ),
    ),
];

/// Result of a container size query, signifying the hypothetical containment boundary in terms of physical axes.
/// Defined by up to two size containers. Queries on logical axes are resolved with respect to the querying
/// element's writing mode.
#[derive(Copy, Clone, Default)]
pub struct ContainerSizeQueryResult {
    width: Option<Au>,
    height: Option<Au>,
}

impl ContainerSizeQueryResult {
    fn get_viewport_size(context: &Context) -> Size2D<Au> {
        use crate::values::specified::ViewportVariant;
        context.viewport_size_for_viewport_unit_resolution(ViewportVariant::Small)
    }

    fn get_logical_viewport_size(context: &Context) -> LogicalSize<Au> {
        LogicalSize::from_physical(
            context.builder.writing_mode,
            Self::get_viewport_size(context),
        )
    }

    /// Get the inline-size of the query container.
    pub fn get_container_inline_size(&self, context: &Context) -> Au {
        if context.builder.writing_mode.is_horizontal() {
            if let Some(w) = self.width {
                return w;
            }
        } else {
            if let Some(h) = self.height {
                return h;
            }
        }
        Self::get_logical_viewport_size(context).inline
    }

    /// Get the block-size of the query container.
    pub fn get_container_block_size(&self, context: &Context) -> Au {
        if context.builder.writing_mode.is_horizontal() {
            self.get_container_height(context)
        } else {
            self.get_container_width(context)
        }
    }

    /// Get the width of the query container.
    pub fn get_container_width(&self, context: &Context) -> Au {
        if let Some(w) = self.width {
            return w;
        }
        Self::get_viewport_size(context).width
    }

    /// Get the height of the query container.
    pub fn get_container_height(&self, context: &Context) -> Au {
        if let Some(h) = self.height {
            return h;
        }
        Self::get_viewport_size(context).height
    }

    // Merge the result of a subsequent lookup, preferring the initial result.
    fn merge(self, new_result: Self) -> Self {
        let mut result = self;
        if let Some(width) = new_result.width {
            result.width.get_or_insert(width);
        }
        if let Some(height) = new_result.height {
            result.height.get_or_insert(height);
        }
        result
    }

    fn is_complete(&self) -> bool {
        self.width.is_some() && self.height.is_some()
    }
}

/// Unevaluated lazy container size query.
pub enum ContainerSizeQuery<'a> {
    /// Query prior to evaluation.
    NotEvaluated(Box<dyn Fn() -> ContainerSizeQueryResult + 'a>),
    /// Cached evaluated result.
    Evaluated(ContainerSizeQueryResult),
}

impl<'a> ContainerSizeQuery<'a> {
    fn evaluate_potential_size_container<E>(
        e: E,
        originating_element_style: Option<&ComputedValues>,
    ) -> TraversalResult<ContainerSizeQueryResult>
    where
        E: TElement,
    {
        let data;
        let style = match originating_element_style {
            Some(s) => s,
            None => {
                data = match e.borrow_data() {
                    Some(d) => d,
                    None => return TraversalResult::InProgress,
                };
                &**data.styles.primary()
            },
        };
        if !style
            .flags
            .contains(ComputedValueFlags::SELF_OR_ANCESTOR_HAS_SIZE_CONTAINER_TYPE)
        {
            // We know we won't find a size container.
            return TraversalResult::StopTraversal;
        }

        let wm = style.writing_mode;
        let box_style = style.get_box();

        let container_type = box_style.clone_container_type();
        let size = e.query_container_size(&box_style.clone_display());
        if container_type.intersects(ContainerType::SIZE) {
            TraversalResult::Done(ContainerSizeQueryResult {
                width: size.width,
                height: size.height,
            })
        } else if container_type.intersects(ContainerType::INLINE_SIZE) {
            if wm.is_horizontal() {
                TraversalResult::Done(ContainerSizeQueryResult {
                    width: size.width,
                    height: None,
                })
            } else {
                TraversalResult::Done(ContainerSizeQueryResult {
                    width: None,
                    height: size.height,
                })
            }
        } else {
            TraversalResult::InProgress
        }
    }

    /// Find the query container size for a given element. Meant to be used as a callback for new().
    fn lookup<E>(
        element: E,
        originating_element_style: Option<&ComputedValues>,
    ) -> ContainerSizeQueryResult
    where
        E: TElement + 'a,
    {
        match traverse_container(
            element,
            originating_element_style,
            |e, originating_element_style| {
                Self::evaluate_potential_size_container(e, originating_element_style)
            },
        ) {
            Some((container, result)) => {
                if result.is_complete() {
                    result
                } else {
                    // Traverse up from the found size container to see if we can get a complete containment.
                    result.merge(Self::lookup(container, None))
                }
            },
            None => ContainerSizeQueryResult::default(),
        }
    }

    /// Create a new instance of the container size query for given element, with a deferred lookup callback.
    pub fn for_element<E>(
        element: E,
        known_parent_style: Option<&'a ComputedValues>,
        is_pseudo: bool,
    ) -> Self
    where
        E: TElement + 'a,
    {
        let parent;
        let data;
        let parent_style = match known_parent_style {
            Some(s) => Some(s),
            None => {
                // No need to bother if we're the top element.
                parent = match element.traversal_parent() {
                    Some(parent) => parent,
                    None => return Self::none(),
                };
                data = parent.borrow_data();
                data.as_ref().map(|data| &**data.styles.primary())
            },
        };

        // If there's no style, such as being `display: none` or so, we still want to show a
        // correct computed value, so give it a try.
        let should_traverse = parent_style.map_or(true, |s| {
            s.flags
                .contains(ComputedValueFlags::SELF_OR_ANCESTOR_HAS_SIZE_CONTAINER_TYPE)
        });
        if !should_traverse {
            return Self::none();
        }
        return Self::NotEvaluated(Box::new(move || {
            Self::lookup(element, if is_pseudo { known_parent_style } else { None })
        }));
    }

    /// Create a new instance, but with optional element.
    pub fn for_option_element<E>(
        element: Option<E>,
        known_parent_style: Option<&'a ComputedValues>,
        is_pseudo: bool,
    ) -> Self
    where
        E: TElement + 'a,
    {
        if let Some(e) = element {
            Self::for_element(e, known_parent_style, is_pseudo)
        } else {
            Self::none()
        }
    }

    /// Create a query that evaluates to empty, for cases where container size query is not required.
    pub fn none() -> Self {
        ContainerSizeQuery::Evaluated(ContainerSizeQueryResult::default())
    }

    /// Get the result of the container size query, doing the lookup if called for the first time.
    pub fn get(&mut self) -> ContainerSizeQueryResult {
        match self {
            Self::NotEvaluated(lookup) => {
                *self = Self::Evaluated((lookup)());
                match self {
                    Self::Evaluated(info) => *info,
                    _ => unreachable!("Just evaluated but not set?"),
                }
            },
            Self::Evaluated(info) => *info,
        }
    }
}
