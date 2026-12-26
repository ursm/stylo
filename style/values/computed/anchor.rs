/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Resolution of `anchor()` and `anchor-size()` for an embedder of the Servo build, whose computed values keep the
//! functions unresolved: what each comes to is its layout's to say.

use crate::logical_geometry::{PhysicalAxis, PhysicalSide};
use crate::values::computed::length::{Margin, MaxSize, Size};
use crate::values::computed::length_percentage::{CalcNode, ComputedLeaf, Unpacked};
use crate::values::computed::position::{AnchorSide, Inset};
use crate::values::computed::{Length, LengthPercentage};
use crate::values::generics::length::AnchorSizeKeyword;
use crate::values::generics::position::TreeScoped;
use crate::values::generics::NonNegative;
use crate::values::DashedIdent;
use style_traits::values::specified::AllowedNumericType;

/// What the anchor functions of a style resolve against. None for one that is not resolvable, whose fallback then stands.
pub trait AnchorResolver {
    /// The `<length>` of an `anchor()` in the inset property of `property`.
    fn offset(
        &self,
        name: &TreeScoped<DashedIdent>,
        side: &AnchorSide,
        property: PhysicalSide,
    ) -> Option<Length>;
    /// The `<length>` of an `anchor-size()` in a property of the axis `property`.
    fn size(
        &self,
        name: &TreeScoped<DashedIdent>,
        size: AnchorSizeKeyword,
        property: PhysicalAxis,
    ) -> Option<Length>;
}

/// The property a value is of: an inset property's side, which `anchor()` may be in, or another's axis.
#[derive(Clone, Copy)]
enum Property {
    Inset(PhysicalSide),
    Other(PhysicalAxis),
}

impl Property {
    fn axis(self) -> PhysicalAxis {
        match self {
            Self::Inset(PhysicalSide::Top | PhysicalSide::Bottom) => PhysicalAxis::Vertical,
            Self::Inset(_) => PhysicalAxis::Horizontal,
            Self::Other(axis) => axis,
        }
    }
}

fn resolve_calc(
    lp: &LengthPercentage,
    property: Property,
    resolver: &dyn AnchorResolver,
    clamping: AllowedNumericType,
) -> Option<LengthPercentage> {
    let Unpacked::Calc(calc) = lp.unpack() else {
        return Some(lp.clone());
    };
    let mut node = calc.node().clone();
    resolve_node(&mut node, property, resolver).ok()?;
    Some(LengthPercentage::new_calc(node, clamping))
}

fn resolve_node(node: &mut CalcNode, property: Property, resolver: &dyn AnchorResolver) -> Result<(), ()> {
    node.map_node(|node| {
        let (resolved, fallback) = match node {
            CalcNode::Anchor(f) => {
                let resolved = match property {
                    Property::Inset(side) if f.side.valid_for(side) => {
                        resolver.offset(&f.target_element, &AnchorSide::from(&f.side), side)
                    },
                    _ => None,
                };
                (resolved, f.fallback.as_ref())
            },
            CalcNode::AnchorSize(f) => (
                resolver.size(&f.target_element, f.size, property.axis()),
                f.fallback.as_ref(),
            ),
            _ => return Ok(None),
        };
        if let Some(length) = resolved {
            return Ok(Some(CalcNode::Leaf(ComputedLeaf::Length(length))));
        }
        let mut node = fallback.ok_or(())?.node.clone();
        resolve_node(&mut node, property, resolver)?;
        Ok(Some(node))
    })
}

impl Inset {
    /// Whether an anchor function is in this value.
    pub fn has_anchor_function(&self) -> bool {
        matches!(
            self,
            Self::AnchorFunction(..) | Self::AnchorSizeFunction(..) | Self::AnchorContainingCalcFunction(..)
        )
    }

    /// This value of the inset property of `side` with its anchor functions resolved, None where one makes the declaration
    /// invalid at computed-value time.
    pub fn resolve_anchors(&self, side: PhysicalSide, resolver: &dyn AnchorResolver) -> Option<Self> {
        let property = Property::Inset(side);
        let (resolved, fallback) = match self {
            Self::LengthPercentage(..) | Self::Auto => return Some(self.clone()),
            Self::AnchorContainingCalcFunction(lp) => {
                return resolve_calc(lp, property, resolver, AllowedNumericType::All).map(Self::LengthPercentage)
            },
            Self::AnchorFunction(f) => {
                let resolved = if f.side.valid_for(side) {
                    resolver.offset(&f.target_element, &f.side, side)
                } else {
                    None
                };
                (resolved, f.fallback.as_ref())
            },
            Self::AnchorSizeFunction(f) => {
                (resolver.size(&f.target_element, f.size, property.axis()), f.fallback.as_ref())
            },
        };
        match resolved {
            Some(length) => Some(Self::LengthPercentage(LengthPercentage::new_length(length))),
            None => fallback?.resolve_anchors(side, resolver),
        }
    }
}

impl Margin {
    /// Whether an anchor function is in this value.
    pub fn has_anchor_function(&self) -> bool {
        matches!(self, Self::AnchorSizeFunction(..) | Self::AnchorContainingCalcFunction(..))
    }

    /// This value of a margin property of `axis` with its anchor functions resolved (`Inset::resolve_anchors`).
    pub fn resolve_anchors(&self, axis: PhysicalAxis, resolver: &dyn AnchorResolver) -> Option<Self> {
        match self {
            Self::LengthPercentage(..) | Self::Auto => Some(self.clone()),
            Self::AnchorContainingCalcFunction(lp) => {
                resolve_calc(lp, Property::Other(axis), resolver, AllowedNumericType::All).map(Self::LengthPercentage)
            },
            Self::AnchorSizeFunction(f) => match resolver.size(&f.target_element, f.size, axis) {
                Some(length) => Some(Self::LengthPercentage(LengthPercentage::new_length(length))),
                None => f.fallback.as_ref()?.resolve_anchors(axis, resolver),
            },
        }
    }
}

macro_rules! resolve_size {
    ($ty:ident) => {
        impl $ty {
            /// Whether an anchor function is in this value.
            pub fn has_anchor_function(&self) -> bool {
                matches!(self, Self::AnchorSizeFunction(..) | Self::AnchorContainingCalcFunction(..))
            }

            /// This value of a sizing property of `axis` with its anchor functions resolved (`Inset::resolve_anchors`).
            pub fn resolve_anchors(&self, axis: PhysicalAxis, resolver: &dyn AnchorResolver) -> Option<Self> {
                match self {
                    Self::AnchorContainingCalcFunction(lp) => {
                        resolve_calc(&lp.0, Property::Other(axis), resolver, AllowedNumericType::NonNegative)
                            .map(|lp| Self::LengthPercentage(NonNegative(lp)))
                    },
                    Self::AnchorSizeFunction(f) => match resolver.size(&f.target_element, f.size, axis) {
                        Some(length) => {
                            Some(Self::LengthPercentage(NonNegative(LengthPercentage::new_length(length))))
                        },
                        None => f.fallback.as_ref()?.resolve_anchors(axis, resolver),
                    },
                    _ => Some(self.clone()),
                }
            }
        }
    };
}
resolve_size!(Size);
resolve_size!(MaxSize);
