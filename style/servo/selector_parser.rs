/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![deny(missing_docs)]

//! Servo's selector parser.

use crate::attr::{AttrIdentifier, AttrValue};
use crate::computed_value_flags::ComputedValueFlags;
use crate::derives::*;
use crate::dom::{OpaqueNode, TElement, TNode};
use crate::invalidation::element::document_state::InvalidationMatchingData;
use crate::invalidation::element::element_wrapper::ElementSnapshot;
use crate::properties::longhands::display::computed_value::T as Display;
use crate::properties::{ComputedValues, PropertyFlags};
use crate::selector_parser::AttrValue as SelectorAttrValue;
use crate::selector_parser::{Direction, PseudoElementCascadeType, SelectorParser};
use crate::str::starts_with_ignore_ascii_case;
use crate::values::{serialize_atom_identifier, AtomIdent, AtomString, CustomIdent};
use crate::{Atom, CaseSensitivityExt, LocalName, Namespace, Prefix};
use cssparser::{
    match_ignore_ascii_case, serialize_identifier, CowRcStr, Parser as CssParser, SourceLocation,
    ToCss, Token,
};
use dom::{DocumentState, ElementState};
use rustc_hash::FxHashMap;
use selectors::attr::{AttrSelectorOperation, CaseSensitivity, NamespaceConstraint};
use selectors::parser::{ParseRelative, SelectorList, SelectorParseErrorKind};
use selectors::visitor::SelectorVisitor;
use std::fmt;
use std::ops::{Deref, DerefMut};
use style_traits::{ParseError, StyleParseErrorKind};

/// A pseudo-element, both public and private.
///
/// NB: If you add to this list, be sure to update `each_simple_pseudo_element` too.
#[derive(
    Clone, Debug, Deserialize, Eq, Hash, MallocSizeOf, PartialEq, Serialize, ToShmem,
)]
#[allow(missing_docs)]
#[repr(u8)]
pub enum PseudoElement {
    // Eager pseudos. Keep these first so that eager_index() works.
    After = 0,
    Before,
    // Make sure the UA sheet has the !important rules some of the
    // APPLIES_TO_PLACEHOLDER properties expect!
    FirstLetter,

    // Non-eager pseudos.
    // (csim) `::selection` inherits from its parent element's (`inherits_as_a_highlight`), which no traversal hands it.
    Selection,
    Backdrop,
    DetailsContent,
    // (csim) Parsed and computed on request, as `getComputedStyle(e, '::first-line')` asks; an embedder lays it out.
    FirstLine,
    Marker,

    // Implemented pseudos. These pseudo elements are representing the
    // elements within an UA shadow DOM, and matching the elements with
    // their appropriate styles.
    ColorSwatch,
    FileSelectorButton,
    Placeholder,
    SliderFill,
    SliderThumb,
    SliderTrack,

    // Private, Servo-specific implemented pseudos. Only matchable in UA sheet.
    ServoTextControlInnerContainer,
    ServoTextControlInnerEditor,

    // Other Servo-specific pseudos.
    ServoAnonymousBox,
    ServoAnonymousTable,
    ServoAnonymousTableCell,
    ServoAnonymousTableRow,
    ServoTableGrid,
    ServoTableWrapper,

    // (csim) The parts of a customizable `<select>` (HTML §15.5.16, css-forms-1): the check mark before a picker's option
    // and the drop-down's icon, computed on request as `::marker` is, and `::picker(select)`, the box the options are in,
    // which the embedder has an element of.
    Checkmark,
    PickerIcon,
    Picker,

    // (csim) `::-webkit-inner-spin-button`, the spinner of a number field, which pages have none of by its `appearance` or its
    // `display`: Chrome's, computed on request as `::picker-icon` is.
    InnerSpinButton,
    // …and `::-webkit-slider-thumb`, the thumb of a range, whose width it is slid by.
    WebkitSliderThumb,

    // (csim) The tree of a view transition (CSS View Transitions 1 §3.2): its root and, for each name captured, a group, the
    // pair of its images and those — each an element of the embedder's, matched by its name and its classes.
    ViewTransition,
    ViewTransitionGroup(Box<PtNameAndClassSelector>),
    ViewTransitionImagePair(Box<PtNameAndClassSelector>),
    ViewTransitionOld(Box<PtNameAndClassSelector>),
    ViewTransitionNew(Box<PtNameAndClassSelector>),

    // (csim) `::highlight(<custom-ident>)` (CSS Highlight API), computed on request, by its name — None in a selector's
    // `::highlight(*)`, which any is.
    Highlight(Option<Atom>),

    // (csim) The other highlights of CSS Pseudo-Elements 4 §3.3, computed on request, which the embedder draws none of.
    TargetText,
    SearchText,
    SpellingError,
    GrammarError,

    // (csim) `::cue`, a media element's cues (WebVTT §8.2.1), which the embedder computes no style of — and `::cue(<selector>)`,
    // what in one the selector, here as its text, matches.
    Cue(Option<Atom>),

    // (csim) A `::-webkit-` pseudo-element no specification defines, which parses — a selector naming one is valid and
    // matches nothing, so the rest of its list still applies — as Gecko's does (CSS Selectors 4 §3.6.2 / Compat).
    // Never styled: the stylist discards a selector naming one.
    UnknownWebkit(Atom),
}

/// The count of all pseudo-elements. (`UnknownWebkit` last: its discriminant is the count less one.)
pub const PSEUDO_COUNT: usize = 39;

/// (csim) `<pt-name-and-class-selector>` (CSS View Transitions 2 §4.4), `[ '*' | <custom-ident> ]? [ '.' <custom-ident> ]*`: the
/// name None where any is meant — and the name and the classes a pseudo-element of the tree has.
#[derive(Clone, Debug, Deserialize, Eq, Hash, MallocSizeOf, PartialEq, Serialize, ToShmem)]
#[allow(missing_docs)]
pub struct PtNameAndClassSelector {
    pub name: Option<Atom>,
    pub classes: Vec<Atom>,
}

impl PtNameAndClassSelector {
    fn parse<'i, 't>(input: &mut CssParser<'i, 't>) -> Result<Box<Self>, ParseError<'i>> {
        let named = input.try_parse(|input| {
            if input.try_parse(|i| i.expect_delim('*')).is_ok() {
                return Ok(None);
            }
            CustomIdent::parse(input, &[]).map(|name| Some(name.0))
        });
        if named.is_err() {
            input.skip_whitespace();
        }
        // (no white space before or after a class's dot)
        let mut classes = Vec::new();
        while let Ok(class) = input.try_parse(|input| {
            let location = input.current_source_location();
            match input.next_including_whitespace()? {
                Token::Delim('.') => (),
                t => return Err(location.new_unexpected_token_error(t.clone())),
            }
            match input.next_including_whitespace()?.clone() {
                Token::Ident(ref ident) => CustomIdent::from_ident(location, ident, &[]).map(|class| class.0),
                t => Err(location.new_unexpected_token_error(t)),
            }
        }) {
            classes.push(class);
        }
        match named {
            Err(error) if classes.is_empty() => Err(error),
            named => Ok(Box::new(Self { name: named.unwrap_or(None), classes })),
        }
    }

    /// Whether what `other` names, a pseudo-element's own, is matched by this selector.
    pub fn matches(&self, other: &Self) -> bool {
        (self.name.is_none() || self.name == other.name)
            && self.classes.iter().all(|class| other.classes.contains(class))
    }

    // The specificity of a type selector, but `*` alone's, which is none.
    fn specificity_count(&self) -> u32 {
        (self.name.is_some() || !self.classes.is_empty()) as u32
    }
}

impl ToCss for PtNameAndClassSelector {
    fn to_css<W>(&self, dest: &mut W) -> fmt::Result
    where
        W: fmt::Write,
    {
        match self.name {
            Some(ref name) => serialize_atom_identifier(name, dest)?,
            None => dest.write_char('*')?,
        }
        for class in &self.classes {
            dest.write_char('.')?;
            serialize_atom_identifier(class, dest)?;
        }
        Ok(())
    }
}

impl ToCss for PseudoElement {
    fn to_css<W>(&self, dest: &mut W) -> fmt::Result
    where
        W: fmt::Write,
    {
        use self::PseudoElement::*;
        if let UnknownWebkit(ref name) = *self {
            dest.write_str("::-webkit-")?;
            return serialize_atom_identifier(name, dest);
        }
        if let Cue(ref selector) = *self {
            dest.write_str("::cue")?;
            return match *selector {
                Some(ref selector) => write!(dest, "({selector})"),
                None => Ok(()),
            };
        }
        if let Highlight(ref name) = *self {
            dest.write_str("::highlight(")?;
            match *name {
                Some(ref name) => serialize_atom_identifier(name, dest)?,
                None => dest.write_char('*')?,
            }
            return dest.write_char(')');
        }
        if let Some(named) = self.pt_name_and_classes() {
            dest.write_str(match *self {
                ViewTransitionGroup(..) => "::view-transition-group(",
                ViewTransitionImagePair(..) => "::view-transition-image-pair(",
                ViewTransitionOld(..) => "::view-transition-old(",
                _ => "::view-transition-new(",
            })?;
            named.to_css(dest)?;
            return dest.write_char(')');
        }
        dest.write_str(match *self {
            After => "::after",
            Before => "::before",
            Selection => "::selection",
            FirstLetter => "::first-letter",
            FirstLine => "::first-line",
            Backdrop => "::backdrop",
            DetailsContent => "::details-content",
            Marker => "::marker",
            ColorSwatch => "::color-swatch",
            FileSelectorButton => "::file-selector-button",
            Placeholder => "::placeholder",
            SliderFill => "::slider-fill",
            SliderTrack => "::slider-track",
            SliderThumb => "::slider-thumb",
            ServoTextControlInnerContainer => "::-servo-text-control-inner-container",
            ServoTextControlInnerEditor => "::-servo-text-control-inner-editor",
            ServoAnonymousBox => "::-servo-anonymous-box",
            ServoAnonymousTable => "::-servo-anonymous-table",
            ServoAnonymousTableCell => "::-servo-anonymous-table-cell",
            ServoAnonymousTableRow => "::-servo-anonymous-table-row",
            ServoTableGrid => "::-servo-table-grid",
            ServoTableWrapper => "::-servo-table-wrapper",
            Checkmark => "::checkmark",
            PickerIcon => "::picker-icon",
            InnerSpinButton => "::-webkit-inner-spin-button",
            WebkitSliderThumb => "::-webkit-slider-thumb",
            Picker => "::picker(select)",
            ViewTransition => "::view-transition",
            TargetText => "::target-text",
            SearchText => "::search-text",
            SpellingError => "::spelling-error",
            GrammarError => "::grammar-error",
            UnknownWebkit(..)
            | Cue(..)
            | Highlight(..)
            | ViewTransitionGroup(..)
            | ViewTransitionImagePair(..)
            | ViewTransitionOld(..)
            | ViewTransitionNew(..) => unreachable!(),
        })
    }
}

impl ::selectors::parser::PseudoElement for PseudoElement {
    type Impl = SelectorImpl;

    // ::slotted() takes a tree-abiding pseudo-element after it, which an element-backed one always is:
    // https://drafts.csswg.org/css-shadow-1/#slotted-pseudo
    // https://drafts.csswg.org/css-pseudo-4/#treelike
    fn valid_after_slotted(&self) -> bool {
        matches!(
            self,
            Self::Before
                | Self::After
                | Self::Marker
                | Self::Placeholder
                | Self::FileSelectorButton
                | Self::DetailsContent
                | Self::Checkmark
                | Self::PickerIcon
                | Self::Picker
        )
    }

    // A `::cue` of anything is none of a part's (Chrome, Firefox).
    fn valid_after_part_like(&self) -> bool {
        !matches!(self, Self::Cue(Some(_)))
    }

    // `::before::marker`, of one that is a list item.
    fn valid_after_before_or_after(&self) -> bool {
        matches!(self, Self::Marker)
    }

    fn is_before_or_after(&self) -> bool {
        matches!(self, Self::Before | Self::After)
    }

    fn parses_as_element_backed(&self) -> bool {
        matches!(self, Self::DetailsContent | Self::Picker)
    }

    // `::picker(select):popover-open` is the open picker (HTML §15.5.16).
    // …and `:only-child` may follow one in a pseudo-element tree (CSS View Transitions 1 §3.1).
    // …and `:hover` and the like a part of a control, `::-webkit-slider-thumb:hover`, one no more than named here too (Chrome,
    // Firefox): it is in none of those states, as only an element-backed one is matched against them.
    fn accepts_state_pseudo_classes(&self) -> bool {
        matches!(
            self,
            Self::Picker
                | Self::DetailsContent
                | Self::FileSelectorButton
                | Self::InnerSpinButton
                | Self::WebkitSliderThumb
                | Self::UnknownWebkit(_)
        ) || self.is_in_pseudo_element_tree()
    }

    fn specificity_count(&self) -> u32 {
        match self.pt_name_and_classes() {
            Some(named) => named.specificity_count(),
            // (`::highlight(*)` has none, in Chrome and Firefox)
            None => !matches!(self, Self::Highlight(None)) as u32,
        }
    }

    fn is_in_pseudo_element_tree(&self) -> bool {
        self.pt_name_and_classes().is_some()
    }
}

/// The number of eager pseudo-elements. Keep this in sync with cascade_type.
pub const EAGER_PSEUDO_COUNT: usize = 3;

impl PseudoElement {
    /// (csim) What a named pseudo-element of a view transition's tree is of, or selects.
    pub fn pt_name_and_classes(&self) -> Option<&PtNameAndClassSelector> {
        match *self {
            Self::ViewTransitionGroup(ref named)
            | Self::ViewTransitionImagePair(ref named)
            | Self::ViewTransitionOld(ref named)
            | Self::ViewTransitionNew(ref named) => Some(named),
            _ => None,
        }
    }

    /// (csim) Whether a selector's pseudo-element selects `other`, an element-backed one or a highlight: the same, or — of a
    /// named one in a view transition's tree — that name and those classes, or any highlight.
    pub fn selects(&self, other: &Self) -> bool {
        match (self.pt_name_and_classes(), other.pt_name_and_classes()) {
            (Some(selector), Some(named)) => self.index() == other.index() && selector.matches(named),
            _ if matches!(self, Self::Highlight(None)) => other.is_highlight(),
            _ => self == other,
        }
    }

    /// Gets the canonical index of this eagerly-cascaded pseudo-element.
    #[inline]
    pub fn eager_index(&self) -> usize {
        debug_assert!(self.is_eager());
        self.index()
    }

    /// An index for this pseudo-element to be indexed in an enumerated array.
    #[inline]
    pub fn index(&self) -> usize {
        // SAFETY: a `#[repr(u8)]` enum starts with its `u8` discriminant (RFC 2195).
        let index = unsafe { *(self as *const Self).cast::<u8>() } as usize;
        debug_assert!(index < PSEUDO_COUNT);
        index
    }

    /// An array of `None`, one per pseudo-element.
    pub fn pseudo_none_array<T>() -> [Option<T>; PSEUDO_COUNT] {
        std::array::from_fn(|_| None)
    }

    /// Creates a pseudo-element from an eager index.
    #[inline]
    pub fn from_eager_index(i: usize) -> Self {
        let result = match i {
            0 => PseudoElement::After,
            1 => PseudoElement::Before,
            2 => PseudoElement::FirstLetter,
            _ => panic!("no eager pseudo-element {i}"),
        };
        debug_assert!(result.is_eager());
        result
    }

    /// Whether the current pseudo element is ::before or ::after.
    #[inline]
    pub fn is_before_or_after(&self) -> bool {
        self.is_before() || self.is_after()
    }

    /// Whether this is an unknown ::-webkit- pseudo-element.
    #[inline]
    pub fn is_unknown_webkit_pseudo_element(&self) -> bool {
        matches!(*self, PseudoElement::UnknownWebkit(..))
    }

    /// Whether this pseudo-element is the ::marker pseudo.
    #[inline]
    pub fn is_marker(&self) -> bool {
        *self == PseudoElement::Marker
    }

    /// Whether this pseudo-element is the ::selection pseudo.
    #[inline]
    pub fn is_selection(&self) -> bool {
        *self == PseudoElement::Selection
    }

    /// Whether this pseudo-element is the ::before pseudo.
    #[inline]
    pub fn is_before(&self) -> bool {
        *self == PseudoElement::Before
    }

    /// Whether this pseudo-element is the ::after pseudo.
    #[inline]
    pub fn is_after(&self) -> bool {
        *self == PseudoElement::After
    }

    /// Whether the current pseudo element is :first-letter
    #[inline]
    pub fn is_first_letter(&self) -> bool {
        *self == PseudoElement::FirstLetter
    }

    /// Whether the current pseudo element is :first-line
    #[inline]
    pub fn is_first_line(&self) -> bool {
        *self == PseudoElement::FirstLine
    }

    /// Whether this pseudo-element is representing the color swatch
    /// inside an `<input>` element.
    #[inline]
    pub fn is_color_swatch(&self) -> bool {
        *self == PseudoElement::ColorSwatch
    }

    /// Whether this pseudo-element is eagerly-cascaded.
    #[inline]
    pub fn is_eager(&self) -> bool {
        self.cascade_type() == PseudoElementCascadeType::Eager
    }

    /// Whether this pseudo-element is lazily-cascaded.
    #[inline]
    pub fn is_lazy(&self) -> bool {
        self.cascade_type() == PseudoElementCascadeType::Lazy
    }

    /// Whether this pseudo-element is for an anonymous box.
    pub fn is_anon_box(&self) -> bool {
        self.is_precomputed()
    }

    /// Whether this pseudo-element skips flex/grid container display-based
    /// fixup.
    #[inline]
    pub fn skip_item_display_fixup(&self) -> bool {
        !(self.is_before_or_after() || matches!(self, Self::Checkmark | Self::PickerIcon))
    }

    /// Whether this pseudo-element is precomputed.
    #[inline]
    pub fn is_precomputed(&self) -> bool {
        self.cascade_type() == PseudoElementCascadeType::Precomputed
    }

    /// Returns which kind of cascade type has this pseudo.
    ///
    /// See the documentation for `PseudoElementCascadeType` for how we choose
    /// which cascade type to use.
    ///
    /// Note: Keep eager pseudos in sync with `EAGER_PSEUDO_COUNT` and
    /// `EMPTY_PSEUDO_ARRAY` in `style/data.rs`
    #[inline]
    pub fn cascade_type(&self) -> PseudoElementCascadeType {
        match *self {
            PseudoElement::After
            | PseudoElement::Before
            | PseudoElement::FirstLetter => PseudoElementCascadeType::Eager,
            PseudoElement::Backdrop
            | PseudoElement::Selection
            | PseudoElement::FirstLine
            | PseudoElement::Highlight(..)
            | PseudoElement::TargetText
            | PseudoElement::SearchText
            | PseudoElement::SpellingError
            | PseudoElement::GrammarError
            | PseudoElement::Cue(..)
            | PseudoElement::UnknownWebkit(..)
            | PseudoElement::ColorSwatch
            | PseudoElement::FileSelectorButton
            | PseudoElement::Marker
            | PseudoElement::Placeholder
            | PseudoElement::DetailsContent
            | PseudoElement::Checkmark
            | PseudoElement::PickerIcon
            | PseudoElement::InnerSpinButton
            | PseudoElement::WebkitSliderThumb
            | PseudoElement::Picker
            | PseudoElement::ViewTransition
            | PseudoElement::ViewTransitionGroup(..)
            | PseudoElement::ViewTransitionImagePair(..)
            | PseudoElement::ViewTransitionOld(..)
            | PseudoElement::ViewTransitionNew(..)
            | PseudoElement::SliderFill
            | PseudoElement::SliderThumb
            | PseudoElement::SliderTrack
            | PseudoElement::ServoTextControlInnerContainer
            | PseudoElement::ServoTextControlInnerEditor => PseudoElementCascadeType::Lazy,
            PseudoElement::ServoAnonymousBox
            | PseudoElement::ServoAnonymousTable
            | PseudoElement::ServoAnonymousTableCell
            | PseudoElement::ServoAnonymousTableRow
            | PseudoElement::ServoTableGrid
            | PseudoElement::ServoTableWrapper => PseudoElementCascadeType::Precomputed,
        }
    }

    /// Covert non-canonical pseudo-element to canonical one, and keep a
    /// canonical one as it is.
    pub fn canonical(&self) -> PseudoElement {
        self.clone()
    }

    /// Stub, only Gecko needs this
    pub fn pseudo_info(&self) {
        ()
    }

    /// Property flag that properties must have to apply to this pseudo-element.
    #[inline]
    pub fn property_restriction(&self) -> Option<PropertyFlags> {
        Some(match self {
            PseudoElement::FirstLetter => PropertyFlags::APPLIES_TO_FIRST_LETTER,
            PseudoElement::FirstLine => PropertyFlags::APPLIES_TO_FIRST_LINE,
            PseudoElement::Marker if static_prefs::pref!("layout.css.marker.restricted") => {
                PropertyFlags::APPLIES_TO_MARKER
            },
            PseudoElement::Placeholder => PropertyFlags::APPLIES_TO_PLACEHOLDER,
            _ if self.inherits_as_a_highlight() => PropertyFlags::APPLIES_TO_HIGHLIGHT,
            _ => return None,
        })
    }

    /// Whether this pseudo-element should actually exist if it has
    /// the given styles.
    pub fn should_exist(&self, style: &ComputedValues) -> bool {
        let display = style.get_box().clone_display();
        if display == Display::None {
            return false;
        }
        if self.is_before_or_after() && style.ineffective_content_property() {
            return false;
        }

        true
    }

    /// Whether this pseudo-element is the ::highlight pseudo.
    pub fn is_highlight(&self) -> bool {
        matches!(*self, Self::Highlight(..))
    }

    /// (csim) Whether every property of this pseudo-element that has no value of its own takes the one of the style it inherits
    /// from — for the embedder to give, the same pseudo-element's of the parent element — whether the property is inherited or
    /// not (CSS Pseudo-Elements 4 §3.5, the highlight pseudo-elements).
    #[inline]
    pub fn inherits_as_a_highlight(&self) -> bool {
        self.is_selection()
            || self.is_highlight()
            || matches!(self, Self::TargetText | Self::SearchText | Self::SpellingError | Self::GrammarError)
    }

    /// Whether this pseudo-element is the ::target-text pseudo.
    #[inline]
    pub fn is_target_text(&self) -> bool {
        *self == Self::TargetText
    }

    /// Whether this is a highlight pseudo-element that is styled lazily during
    /// painting rather than during the restyle traversal. These pseudos need
    /// explicit repaint triggering when their styles change.
    #[inline]
    pub fn is_lazy_painted_highlight_pseudo(&self) -> bool {
        self.is_selection() || self.is_highlight() || self.is_target_text()
    }

    /// Whether this pseudo-element is "element-backed", which means that it inherits from its regular
    /// flat tree parent, which might not be the originating element.
    #[inline]
    pub fn is_element_backed(&self) -> bool {
        use selectors::parser::PseudoElement;
        self.parses_as_element_backed()
            || matches!(
                self,
                Self::Placeholder
                    | Self::ColorSwatch
                    | Self::FileSelectorButton
                    | Self::SliderFill
                    | Self::SliderThumb
                    | Self::SliderTrack
                    | Self::ServoTextControlInnerContainer
                    | Self::ServoTextControlInnerEditor
                    | Self::ViewTransition
                    | Self::ViewTransitionGroup(..)
                    | Self::ViewTransitionImagePair(..)
                    | Self::ViewTransitionOld(..)
                    | Self::ViewTransitionNew(..),
            )
    }
}

/// The type used for storing `:lang` arguments.
pub type Lang = Box<str>;

/// The type used to store the state argument to the `:state` pseudo-class.
#[derive(Clone, Debug, Eq, Hash, MallocSizeOf, PartialEq, ToCss, ToShmem)]
pub struct CustomState(pub AtomIdent);

/// A non tree-structural pseudo-class.
/// See https://drafts.csswg.org/selectors-4/#structural-pseudos
#[derive(Clone, Debug, Eq, Hash, MallocSizeOf, PartialEq, ToShmem)]
#[allow(missing_docs)]
pub enum NonTSPseudoClass {
    Active,
    /// (csim) A document element whose document has a view transition active.
    ActiveViewTransition,
    /// …and one of the types given (CSS View Transitions 2 §3.4).
    ActiveViewTransitionType(Box<[Atom]>),
    AnyLink,
    Autofill,
    Buffering,
    // (csim) The time-dimensional pseudo-classes of a cue's spoken or not yet spoken parts (Selectors 4 §11): no element's.
    Past,
    Future,
    Checked,
    /// The :state` pseudo-class.
    CustomState(CustomState),
    Default,
    Defined,
    /// The `:dir()` pseudo-class: an element's directionality, which the DOM sets as a state (`LTR` / `RTL`).
    Dir(Direction),
    Disabled,
    Enabled,
    Focus,
    FocusWithin,
    FocusVisible,
    Fullscreen,
    Hover,
    InRange,
    Indeterminate,
    Invalid,
    Lang(Lang),
    Link,
    Modal,
    MozMeterOptimum,
    MozMeterSubOptimum,
    MozMeterSubSubOptimum,
    Muted,
    Open,
    Optional,
    OutOfRange,
    Paused,
    PictureInPicture,
    PlaceholderShown,
    Playing,
    PopoverOpen,
    ReadOnly,
    ReadWrite,
    Required,
    Seeking,
    /// An element leaving the top layer, which it is still in.
    ServoLeavingTopLayer,
    ServoListBox,
    ServoNonZeroBorder,
    Stalled,
    Target,
    UserInvalid,
    UserValid,
    Valid,
    Visited,
    /// A media element whose volume the user agent keeps from scripts: none, here.
    VolumeLocked,
}

impl ::selectors::parser::NonTSPseudoClass for NonTSPseudoClass {
    type Impl = SelectorImpl;

    #[inline]
    fn is_active_or_hover(&self) -> bool {
        matches!(*self, NonTSPseudoClass::Active | NonTSPseudoClass::Hover)
    }

    #[inline]
    fn is_user_action_state(&self) -> bool {
        matches!(
            *self,
            NonTSPseudoClass::Active | NonTSPseudoClass::Hover | NonTSPseudoClass::Focus
        )
    }

    fn visit<V>(&self, _: &mut V) -> bool
    where
        V: SelectorVisitor<Impl = Self::Impl>,
    {
        true
    }
}

impl ToCss for NonTSPseudoClass {
    fn to_css<W>(&self, dest: &mut W) -> fmt::Result
    where
        W: fmt::Write,
    {
        use self::NonTSPseudoClass::*;
        if let Lang(ref lang) = *self {
            dest.write_str(":lang(")?;
            for (i, range) in lang.split(',').enumerate() {
                if i > 0 {
                    dest.write_str(", ")?;
                }
                serialize_identifier(range, dest)?;
            }
            return dest.write_char(')');
        }

        dest.write_str(match *self {
            Self::Active => ":active",
            Self::ActiveViewTransition => ":active-view-transition",
            Self::ActiveViewTransitionType(ref types) => {
                dest.write_str(":active-view-transition-type(")?;
                for (i, ty) in types.iter().enumerate() {
                    if i > 0 {
                        dest.write_str(", ")?;
                    }
                    serialize_atom_identifier(ty, dest)?;
                }
                return dest.write_char(')');
            },
            Self::AnyLink => ":any-link",
            Self::Autofill => ":autofill",
            Self::Buffering => ":buffering",
            Self::Past => ":past",
            Self::Future => ":future",
            Self::Checked => ":checked",
            Self::CustomState(ref state) => {
                dest.write_str(":state(")?;
                state.0.to_css(dest)?;
                return dest.write_char(')');
            },
            Self::Dir(ref dir) => {
                dest.write_str(":dir(")?;
                style_traits::ToCss::to_css(dir, &mut style_traits::CssWriter::new(dest))?;
                return dest.write_char(')');
            },
            Self::Default => ":default",
            Self::Defined => ":defined",
            Self::Disabled => ":disabled",
            Self::Enabled => ":enabled",
            Self::Focus => ":focus",
            Self::FocusVisible => ":focus-visible",
            Self::FocusWithin => ":focus-within",
            Self::Fullscreen => ":fullscreen",
            Self::Hover => ":hover",
            Self::InRange => ":in-range",
            Self::Indeterminate => ":indeterminate",
            Self::Invalid => ":invalid",
            Self::Link => ":link",
            Self::Modal => ":modal",
            Self::MozMeterOptimum => ":-moz-meter-optimum",
            Self::MozMeterSubOptimum => ":-moz-meter-sub-optimum",
            Self::MozMeterSubSubOptimum => ":-moz-meter-sub-sub-optimum",
            Self::Muted => ":muted",
            Self::Open => ":open",
            Self::Optional => ":optional",
            Self::OutOfRange => ":out-of-range",
            Self::Paused => ":paused",
            Self::PictureInPicture => ":picture-in-picture",
            Self::PlaceholderShown => ":placeholder-shown",
            Self::Playing => ":playing",
            Self::PopoverOpen => ":popover-open",
            Self::ReadOnly => ":read-only",
            Self::ReadWrite => ":read-write",
            Self::Required => ":required",
            Self::Seeking => ":seeking",
            Self::ServoLeavingTopLayer => ":-servo-leaving-top-layer",
            Self::ServoListBox => ":-servo-list-box",
            Self::ServoNonZeroBorder => ":-servo-nonzero-border",
            Self::Stalled => ":stalled",
            Self::Target => ":target",
            Self::UserInvalid => ":user-invalid",
            Self::UserValid => ":user-valid",
            Self::Valid => ":valid",
            Self::Visited => ":visited",
            Self::VolumeLocked => ":volume-locked",
            Self::Lang(_) => unreachable!(),
        })
    }
}

impl NonTSPseudoClass {
    /// Gets a given state flag for this pseudo-class. This is used to do
    /// selector matching, and it's set from the DOM.
    pub fn state_flag(&self) -> ElementState {
        match *self {
            Self::Active => ElementState::ACTIVE,
            Self::ActiveViewTransition | Self::ActiveViewTransitionType(_) => {
                ElementState::ACTIVE_VIEW_TRANSITION
            },
            Self::AnyLink => ElementState::VISITED_OR_UNVISITED,
            Self::Autofill => ElementState::AUTOFILL,
            Self::Buffering => ElementState::BUFFERING,
            Self::Past | Self::Future => ElementState::empty(),
            Self::Checked => ElementState::CHECKED,
            Self::Default => ElementState::DEFAULT,
            Self::Defined => ElementState::DEFINED,
            Self::Dir(ref dir) => dir.element_state(),
            Self::Disabled => ElementState::DISABLED,
            Self::Enabled => ElementState::ENABLED,
            Self::Focus => ElementState::FOCUS,
            Self::FocusVisible => ElementState::FOCUSRING,
            Self::FocusWithin => ElementState::FOCUS_WITHIN,
            Self::Fullscreen => ElementState::FULLSCREEN,
            Self::Hover => ElementState::HOVER,
            Self::InRange => ElementState::INRANGE,
            Self::Indeterminate => ElementState::INDETERMINATE,
            Self::Invalid => ElementState::INVALID,
            Self::Link => ElementState::UNVISITED,
            Self::Modal => ElementState::MODAL,
            Self::MozMeterOptimum => ElementState::OPTIMUM,
            Self::MozMeterSubOptimum => ElementState::SUB_OPTIMUM,
            Self::MozMeterSubSubOptimum => ElementState::SUB_SUB_OPTIMUM,
            Self::Muted => ElementState::MUTED,
            Self::Open => ElementState::OPEN,
            Self::Optional => ElementState::OPTIONAL_,
            Self::OutOfRange => ElementState::OUTOFRANGE,
            // (…`:playing` the media elements without it: `ElementWrapper::match_non_ts_pseudo_class`)
            Self::Paused | Self::Playing => ElementState::PAUSED,
            Self::PictureInPicture => ElementState::PICTURE_IN_PICTURE,
            Self::PlaceholderShown => ElementState::PLACEHOLDER_SHOWN,
            Self::PopoverOpen => ElementState::POPOVER_OPEN,
            Self::ServoLeavingTopLayer => ElementState::SERVO_LEAVING_TOP_LAYER,
            Self::ServoListBox => ElementState::SERVO_LIST_BOX,
            Self::ServoNonZeroBorder => ElementState::SERVO_NONZERO_BORDER,
            Self::ReadOnly => ElementState::READONLY,
            Self::ReadWrite => ElementState::READWRITE,
            Self::Required => ElementState::REQUIRED,
            Self::Seeking => ElementState::SEEKING,
            Self::Stalled => ElementState::STALLED,
            Self::Target => ElementState::URLTARGET,
            Self::UserInvalid => ElementState::USER_INVALID,
            Self::UserValid => ElementState::USER_VALID,
            Self::Valid => ElementState::VALID,
            Self::Visited => ElementState::VISITED,
            Self::CustomState(_) | Self::Lang(_) | Self::VolumeLocked => {
                ElementState::empty()
            },
        }
    }

    /// Get the document state flag associated with a pseudo-class, if any.
    pub fn document_state_flag(&self) -> DocumentState {
        DocumentState::empty()
    }

    /// Returns true if the given pseudoclass should trigger style sharing cache revalidation.
    pub fn needs_cache_revalidation(&self) -> bool {
        self.state_flag().is_empty()
    }
}

/// The abstract struct we implement the selector parser implementation on top
/// of.
#[derive(Clone, Debug, MallocSizeOf, PartialEq)]
pub struct SelectorImpl;

/// A set of extra data to carry along with the matching context, either for
/// selector-matching or invalidation.
#[derive(Debug, Default)]
pub struct ExtraMatchingData<'a> {
    /// The invalidation data to invalidate doc-state pseudo-classes correctly.
    pub invalidation_data: InvalidationMatchingData,

    /// The invalidation bits from matching container queries. These are here
    /// just for convenience mostly.
    pub cascade_input_flags: ComputedValueFlags,

    /// The style of the originating element in order to evaluate @container
    /// size queries affecting pseudo-elements.
    pub originating_element_style: Option<&'a ComputedValues>,
}

impl ::selectors::SelectorImpl for SelectorImpl {
    type PseudoElement = PseudoElement;
    type NonTSPseudoClass = NonTSPseudoClass;

    type ExtraMatchingData<'a> = ExtraMatchingData<'a>;
    type AttrValue = AtomString;
    type Identifier = AtomIdent;
    type LocalName = LocalName;
    type NamespacePrefix = Prefix;
    type NamespaceUrl = Namespace;
    type BorrowedLocalName = web_atoms::LocalName;
    type BorrowedNamespaceUrl = web_atoms::Namespace;
}

impl<'a, 'i> ::selectors::Parser<'i> for SelectorParser<'a> {
    type Impl = SelectorImpl;
    type Error = StyleParseErrorKind<'i>;

    #[inline]
    fn parse_nth_child_of(&self) -> bool {
        static_prefs::pref!("layout.css.nth-child-of.enabled")
    }

    #[inline]
    fn parse_is_and_where(&self) -> bool {
        true
    }

    #[inline]
    fn parse_has(&self) -> bool {
        static_prefs::pref!("layout.css.has-selector.enabled")
    }

    #[inline]
    fn parse_parent_selector(&self) -> bool {
        true
    }

    #[inline]
    fn parse_part(&self) -> bool {
        true
    }

    #[inline]
    fn allow_forgiving_selectors(&self) -> bool {
        !self.for_supports_rule
    }

    fn parse_non_ts_pseudo_class(
        &self,
        location: SourceLocation,
        name: CowRcStr<'i>,
    ) -> Result<NonTSPseudoClass, ParseError<'i>> {
        let pseudo_class = match_ignore_ascii_case! { &name,
            "active" => NonTSPseudoClass::Active,
            "active-view-transition" => NonTSPseudoClass::ActiveViewTransition,
            "any-link" => NonTSPseudoClass::AnyLink,
            "autofill" | "-webkit-autofill" => NonTSPseudoClass::Autofill,
            "buffering" => NonTSPseudoClass::Buffering,
            "past" => NonTSPseudoClass::Past,
            "future" => NonTSPseudoClass::Future,
            "checked" => NonTSPseudoClass::Checked,
            "default" => NonTSPseudoClass::Default,
            "defined" => NonTSPseudoClass::Defined,
            "disabled" => NonTSPseudoClass::Disabled,
            "enabled" => NonTSPseudoClass::Enabled,
            "focus" => NonTSPseudoClass::Focus,
            "focus-visible" => NonTSPseudoClass::FocusVisible,
            "focus-within" => NonTSPseudoClass::FocusWithin,
            "fullscreen" => NonTSPseudoClass::Fullscreen,
            "hover" => NonTSPseudoClass::Hover,
            "in-range" => NonTSPseudoClass::InRange,
            "indeterminate" => NonTSPseudoClass::Indeterminate,
            "invalid" => NonTSPseudoClass::Invalid,
            "link" => NonTSPseudoClass::Link,
            "modal" => NonTSPseudoClass::Modal,
            "muted" => NonTSPseudoClass::Muted,
            "open" => NonTSPseudoClass::Open,
            "optional" => NonTSPseudoClass::Optional,
            "out-of-range" => NonTSPseudoClass::OutOfRange,
            "paused" => NonTSPseudoClass::Paused,
            "picture-in-picture" => NonTSPseudoClass::PictureInPicture,
            "placeholder-shown" => NonTSPseudoClass::PlaceholderShown,
            "playing" => NonTSPseudoClass::Playing,
            "popover-open" => NonTSPseudoClass::PopoverOpen,
            "read-only" => NonTSPseudoClass::ReadOnly,
            "read-write" => NonTSPseudoClass::ReadWrite,
            "required" => NonTSPseudoClass::Required,
            "seeking" => NonTSPseudoClass::Seeking,
            "stalled" => NonTSPseudoClass::Stalled,
            "target" => NonTSPseudoClass::Target,
            "user-invalid" => NonTSPseudoClass::UserInvalid,
            "user-valid" => NonTSPseudoClass::UserValid,
            "valid" => NonTSPseudoClass::Valid,
            "visited" => NonTSPseudoClass::Visited,
            "volume-locked" => NonTSPseudoClass::VolumeLocked,
            "-moz-meter-optimum" => NonTSPseudoClass::MozMeterOptimum,
            "-moz-meter-sub-optimum" => NonTSPseudoClass::MozMeterSubOptimum,
            "-moz-meter-sub-sub-optimum" => NonTSPseudoClass::MozMeterSubSubOptimum,
            "-servo-leaving-top-layer" => {
                if !self.in_user_agent_stylesheet() {
                    return Err(location.new_custom_error(
                        SelectorParseErrorKind::UnexpectedIdent("-servo-leaving-top-layer".into())
                    ))
                }
                NonTSPseudoClass::ServoLeavingTopLayer
            },
            "-servo-list-box" => {
                if !self.in_user_agent_stylesheet() {
                    return Err(location.new_custom_error(
                        SelectorParseErrorKind::UnexpectedIdent("-servo-list-box".into())
                    ))
                }
                NonTSPseudoClass::ServoListBox
            },
            "-servo-nonzero-border" => {
                if !self.in_user_agent_stylesheet() {
                    return Err(location.new_custom_error(
                        SelectorParseErrorKind::UnexpectedIdent("-servo-nonzero-border".into())
                    ))
                }
                NonTSPseudoClass::ServoNonZeroBorder
            },
            _ => return Err(location.new_custom_error(SelectorParseErrorKind::UnexpectedIdent(name.clone()))),
        };

        Ok(pseudo_class)
    }

    fn parse_non_ts_functional_pseudo_class<'t>(
        &self,
        name: CowRcStr<'i>,
        parser: &mut CssParser<'i, 't>,
        _after_part: bool,
    ) -> Result<NonTSPseudoClass, ParseError<'i>> {
        let pseudo_class = match_ignore_ascii_case! { &name,
            // Selectors 4's `:lang(<language-range>#)`: the ranges are kept comma-joined, in the order written.
            "lang" => {
                let ranges = parser.parse_comma_separated(|p| {
                    Ok(p.expect_ident_or_string()?.as_ref().to_owned())
                })?;
                NonTSPseudoClass::Lang(ranges.join(",").into())
            },
            "dir" => NonTSPseudoClass::Dir(Direction::parse(parser)?),
            "active-view-transition-type" => {
                let types = parser.parse_comma_separated(|input| Ok(CustomIdent::parse(input, &[])?.0))?;
                NonTSPseudoClass::ActiveViewTransitionType(types.into())
            },
            "state" => {
                let result = AtomIdent::from(parser.expect_ident()?.as_ref());
                NonTSPseudoClass::CustomState(CustomState(result))
            },
            _ => return Err(parser.new_custom_error(SelectorParseErrorKind::UnexpectedIdent(name.clone()))),
        };

        Ok(pseudo_class)
    }

    fn parse_pseudo_element(
        &self,
        location: SourceLocation,
        name: CowRcStr<'i>,
    ) -> Result<PseudoElement, ParseError<'i>> {
        use self::PseudoElement::*;
        let pseudo_element = match_ignore_ascii_case! { &name,
            "before" => Before,
            "after" => After,
            "backdrop" => Backdrop,
            "selection" => Selection,
            "file-selector-button" => FileSelectorButton,
            "first-letter" => FirstLetter,
            "first-line" => FirstLine,
            "marker" => Marker,
            "details-content" => DetailsContent,
            "checkmark" => Checkmark,
            "picker-icon" => PickerIcon,
            "target-text" => TargetText,
            "search-text" => SearchText,
            "spelling-error" => SpellingError,
            "grammar-error" => GrammarError,
            "cue" => Cue(None),
            "-webkit-inner-spin-button" => InnerSpinButton,
            "-webkit-slider-thumb" => WebkitSliderThumb,
            "view-transition" => ViewTransition,
            "color-swatch" => ColorSwatch,
            "placeholder" | "-webkit-input-placeholder" => Placeholder,
            "-servo-text-control-inner-container" => {
                if !self.in_user_agent_stylesheet() {
                    return Err(location.new_custom_error(SelectorParseErrorKind::UnexpectedIdent(name.clone())))
                }
                ServoTextControlInnerContainer
            },
            "-servo-text-control-inner-editor" => {
                if !self.in_user_agent_stylesheet() {
                    return Err(location.new_custom_error(SelectorParseErrorKind::UnexpectedIdent(name.clone())))
                }
                ServoTextControlInnerEditor
            },
            "slider-fill" => SliderFill,
            "slider-thumb" => SliderThumb,
            "slider-track" => SliderTrack,
            "-servo-anonymous-box" => {
                if !self.in_user_agent_stylesheet() {
                    return Err(location.new_custom_error(SelectorParseErrorKind::UnexpectedIdent(name.clone())))
                }
                ServoAnonymousBox
            },
            "-servo-anonymous-table" => {
                if !self.in_user_agent_stylesheet() {
                    return Err(location.new_custom_error(SelectorParseErrorKind::UnexpectedIdent(name.clone())))
                }
                ServoAnonymousTable
            },
            "-servo-anonymous-table-row" => {
                if !self.in_user_agent_stylesheet() {
                    return Err(location.new_custom_error(SelectorParseErrorKind::UnexpectedIdent(name.clone())))
                }
                ServoAnonymousTableRow
            },
            "-servo-anonymous-table-cell" => {
                if !self.in_user_agent_stylesheet() {
                    return Err(location.new_custom_error(SelectorParseErrorKind::UnexpectedIdent(name.clone())))
                }
                ServoAnonymousTableCell
            },
            "-servo-table-grid" => {
                if !self.in_user_agent_stylesheet() {
                    return Err(location.new_custom_error(SelectorParseErrorKind::UnexpectedIdent(name.clone())))
                }
                ServoTableGrid
            },
            "-servo-table-wrapper" => {
                if !self.in_user_agent_stylesheet() {
                    return Err(location.new_custom_error(SelectorParseErrorKind::UnexpectedIdent(name.clone())))
                }
                ServoTableWrapper
            },
            _ => {
                // (…one no specification defines is of no support, though it parses in a style sheet: css-conditional-4)
                if self.for_supports_rule || !starts_with_ignore_ascii_case(&name, "-webkit-") {
                    return Err(location.new_custom_error(SelectorParseErrorKind::UnexpectedIdent(name.clone())))
                }
                UnknownWebkit(Atom::from(name[8..].to_ascii_lowercase()))
            },
        };

        Ok(pseudo_element)
    }

    fn parse_functional_pseudo_element<'t>(
        &self,
        name: CowRcStr<'i>,
        arguments: &mut CssParser<'i, 't>,
    ) -> Result<PseudoElement, ParseError<'i>> {
        if name.eq_ignore_ascii_case("highlight") {
            if arguments.try_parse(|i| i.expect_delim('*')).is_ok() {
                return Ok(PseudoElement::Highlight(None));
            }
            return Ok(PseudoElement::Highlight(Some(Atom::from(arguments.expect_ident()?.as_ref()))));
        }
        if name.eq_ignore_ascii_case("picker") {
            arguments.expect_ident_matching("select")?;
            return Ok(PseudoElement::Picker);
        }
        // (…of what is no element of the page)
        if name.eq_ignore_ascii_case("cue") {
            let selectors = SelectorList::parse_compounds(self, arguments)?;
            return Ok(PseudoElement::Cue(Some(Atom::from(selectors.to_css_string()))));
        }
        Ok(match_ignore_ascii_case! { &name,
            "view-transition-group" => PseudoElement::ViewTransitionGroup(PtNameAndClassSelector::parse(arguments)?),
            "view-transition-image-pair" => PseudoElement::ViewTransitionImagePair(PtNameAndClassSelector::parse(arguments)?),
            "view-transition-old" => PseudoElement::ViewTransitionOld(PtNameAndClassSelector::parse(arguments)?),
            "view-transition-new" => PseudoElement::ViewTransitionNew(PtNameAndClassSelector::parse(arguments)?),
            _ => return Err(arguments.new_custom_error(SelectorParseErrorKind::UnsupportedPseudoClassOrElement(name))),
        })
    }

    fn default_namespace(&self) -> Option<Namespace> {
        self.namespaces.default.as_ref().map(|ns| ns.clone())
    }

    fn namespace_for_prefix(&self, prefix: &Prefix) -> Option<Namespace> {
        self.namespaces.prefixes.get(prefix).cloned()
    }

    fn parse_host(&self) -> bool {
        true
    }

    fn parse_slotted(&self) -> bool {
        true
    }
}

impl SelectorImpl {
    /// A helper to traverse each eagerly cascaded pseudo-element, executing
    /// `fun` on it.
    #[inline]
    pub fn each_eagerly_cascaded_pseudo_element<F>(mut fun: F)
    where
        F: FnMut(PseudoElement),
    {
        for i in 0..EAGER_PSEUDO_COUNT {
            fun(PseudoElement::from_eager_index(i));
        }
    }
}

/// A map from elements to snapshots for the Servo style back-end.
#[derive(Debug)]
pub struct SnapshotMap(FxHashMap<OpaqueNode, ServoElementSnapshot>);

impl SnapshotMap {
    /// Create a new empty `SnapshotMap`.
    pub fn new() -> Self {
        SnapshotMap(FxHashMap::default())
    }

    /// Get a snapshot given an element.
    pub fn get<T: TElement>(&self, el: &T) -> Option<&ServoElementSnapshot> {
        self.0.get(&el.as_node().opaque())
    }
}

impl Deref for SnapshotMap {
    type Target = FxHashMap<OpaqueNode, ServoElementSnapshot>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for SnapshotMap {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Servo's version of an element snapshot.
#[derive(Debug, Default, MallocSizeOf)]
pub struct ServoElementSnapshot {
    /// The stored state of the element.
    pub state: Option<ElementState>,
    /// The set of stored attributes and its values.
    pub attrs: Option<Vec<(AttrIdentifier, AttrValue)>>,
    /// The set of changed attributes and its values.
    pub changed_attrs: Vec<LocalName>,
    /// Whether the class attribute changed or not.
    pub class_changed: bool,
    /// Whether the id attribute changed or not.
    pub id_changed: bool,
    /// Whether other attributes other than id or class changed or not.
    pub other_attributes_changed: bool,
}

impl ServoElementSnapshot {
    /// Create an empty element snapshot.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns whether the id attribute changed or not.
    pub fn id_changed(&self) -> bool {
        self.id_changed
    }

    /// Returns whether the class attribute changed or not.
    pub fn class_changed(&self) -> bool {
        self.class_changed
    }

    /// Returns whether other attributes other than id or class changed or not.
    pub fn other_attr_changed(&self) -> bool {
        self.other_attributes_changed
    }

    fn get_attr(&self, namespace: &Namespace, name: &LocalName) -> Option<&AttrValue> {
        self.attrs
            .as_ref()
            .unwrap()
            .iter()
            .find(|&&(ref ident, _)| ident.local_name == *name && ident.namespace == *namespace)
            .map(|&(_, ref v)| v)
    }

    /// Executes the callback once for each attribute that changed.
    #[inline]
    pub fn each_attr_changed<F>(&self, mut callback: F)
    where
        F: FnMut(&LocalName),
    {
        for name in &self.changed_attrs {
            callback(name)
        }
    }

    fn any_attr_ignore_ns<F>(&self, name: &LocalName, mut f: F) -> bool
    where
        F: FnMut(&AttrValue) -> bool,
    {
        self.attrs
            .as_ref()
            .unwrap()
            .iter()
            .any(|&(ref ident, ref v)| ident.local_name == *name && f(v))
    }
}

impl ElementSnapshot for ServoElementSnapshot {
    fn state(&self) -> Option<ElementState> {
        self.state.clone()
    }

    fn has_attrs(&self) -> bool {
        self.attrs.is_some()
    }

    fn id_attr(&self) -> Option<&Atom> {
        self.get_attr(&ns!(), &local_name!("id"))
            .map(|v| v.as_atom())
    }

    fn is_part(&self, part_name: &AtomIdent) -> bool {
        self.get_attr(&ns!(), &local_name!("part"))
            .is_some_and(|v| {
                v.as_tokens()
                    .iter()
                    .any(|atom| CaseSensitivity::CaseSensitive.eq_atom(atom, part_name))
            })
    }

    fn imported_part(&self, _: &AtomIdent) -> Option<AtomIdent> {
        None
    }

    fn has_class(&self, name: &AtomIdent, case_sensitivity: CaseSensitivity) -> bool {
        self.get_attr(&ns!(), &local_name!("class"))
            .map_or(false, |v| {
                v.as_tokens()
                    .iter()
                    .any(|atom| case_sensitivity.eq_atom(atom, name))
            })
    }

    fn each_class<F>(&self, mut callback: F)
    where
        F: FnMut(&AtomIdent),
    {
        if let Some(v) = self.get_attr(&ns!(), &local_name!("class")) {
            for class in v.as_tokens() {
                callback(AtomIdent::cast(class));
            }
        }
    }

    fn lang_attr(&self) -> Option<SelectorAttrValue> {
        self.get_attr(&ns!(xml), &local_name!("lang"))
            .or_else(|| self.get_attr(&ns!(), &local_name!("lang")))
            .map(|v| SelectorAttrValue::from(v as &str))
    }

    /// Returns true if the snapshot has stored state for custom states
    #[inline]
    fn has_custom_states(&self) -> bool {
        false
    }

    /// Returns true if the snapshot has a given CustomState
    #[inline]
    fn has_custom_state(&self, _state: &AtomIdent) -> bool {
        false
    }

    #[inline]
    fn each_custom_state<F>(&self, mut _callback: F)
    where
        F: FnMut(&AtomIdent),
    {
    }
}

impl ServoElementSnapshot {
    /// selectors::Element::attr_matches
    pub fn attr_matches(
        &self,
        ns: &NamespaceConstraint<&Namespace>,
        local_name: &LocalName,
        operation: &AttrSelectorOperation<&AtomString>,
    ) -> bool {
        match *ns {
            NamespaceConstraint::Specific(ref ns) => self
                .get_attr(ns, local_name)
                .map_or(false, |value| value.eval_selector(operation)),
            NamespaceConstraint::Any => {
                self.any_attr_ignore_ns(local_name, |value| value.eval_selector(operation))
            },
        }
    }
}

/// Returns whether the language is matched, as defined by
/// [RFC 4647](https://tools.ietf.org/html/rfc4647#section-3.3.2).
pub fn extended_filtering(tag: &str, range: &str) -> bool {
    range.split(',').any(|lang_range| {
        // step 1
        let mut range_subtags = lang_range.split('\x2d');
        let mut tag_subtags = tag.split('\x2d');

        // step 2
        // Note: [Level-4 spec](https://drafts.csswg.org/selectors/#lang-pseudo) check for wild card
        if let (Some(range_subtag), Some(tag_subtag)) = (range_subtags.next(), tag_subtags.next()) {
            if !(range_subtag.eq_ignore_ascii_case(tag_subtag)
                || range_subtag.eq_ignore_ascii_case("*"))
            {
                return false;
            }
        }

        let mut current_tag_subtag = tag_subtags.next();

        // step 3
        for range_subtag in range_subtags {
            // step 3a
            if range_subtag == "*" {
                continue;
            }
            match current_tag_subtag.clone() {
                Some(tag_subtag) => {
                    // step 3c
                    if range_subtag.eq_ignore_ascii_case(tag_subtag) {
                        current_tag_subtag = tag_subtags.next();
                        continue;
                    }
                    // step 3d
                    if tag_subtag.len() == 1 {
                        return false;
                    }
                    // else step 3e - continue with loop
                    current_tag_subtag = tag_subtags.next();
                    if current_tag_subtag.is_none() {
                        return false;
                    }
                },
                // step 3b
                None => {
                    return false;
                },
            }
        }
        // step 4
        true
    })
}
