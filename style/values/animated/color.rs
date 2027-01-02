/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Animated types for CSS colors.

use style_traits::owned_slice::OwnedSlice;

use crate::color::mix::ColorInterpolationMethod;
use crate::color::AbsoluteColor;
use crate::values::animated::{Animate, Procedure, ToAnimatedZero};
use crate::values::computed::Percentage;
use crate::values::distance::{ComputeSquaredDistance, SquaredDistance};
use crate::values::generics::color::{
    ColorMixFlags, GenericColor, GenericColorMix, GenericColorMixItem,
};

impl Animate for AbsoluteColor {
    #[inline]
    fn animate(&self, other: &Self, procedure: Procedure) -> Result<Self, ()> {
        use crate::color::mix;

        let (left_weight, right_weight) = procedure.weights();

        Ok(mix::mix_many(
            ColorInterpolationMethod::best_interpolation_between(self, other),
            [
                mix::ColorMixItem::new(*self, left_weight as f32),
                mix::ColorMixItem::new(*other, right_weight as f32),
            ],
            ColorMixFlags::empty(),
        ))
    }
}

impl ComputeSquaredDistance for AbsoluteColor {
    #[inline]
    fn compute_squared_distance(&self, other: &Self) -> Result<SquaredDistance, ()> {
        let start = [
            self.alpha,
            self.components.0 * self.alpha,
            self.components.1 * self.alpha,
            self.components.2 * self.alpha,
        ];
        let end = [
            other.alpha,
            other.components.0 * other.alpha,
            other.components.1 * other.alpha,
            other.components.2 * other.alpha,
        ];
        start
            .iter()
            .zip(&end)
            .map(|(this, other)| this.compute_squared_distance(other))
            .sum()
    }
}

/// An animated value for `<color>`.
pub type Color = GenericColor<Percentage>;

/// An animated value for `<color-mix>`.
pub type ColorMix = GenericColorMix<Color, Percentage>;

impl Animate for Color {
    #[inline]
    fn animate(&self, other: &Self, procedure: Procedure) -> Result<Self, ()> {
        // (csim) An interpolation between two ABSOLUTE colours is theirs: in Oklab unless both are legacy sRGB colours
        // (CSS Color 4 §12.1), where the mix below would always be sRGB — `lab()` to `lab()` came out `color(srgb …)`.
        // And between any other colour and itself every point is that colour: `currentcolor` and `currentcolor`
        // interpolate to `currentcolor`, not to a mix of it with itself that never simplifies.
        if matches!(procedure, Procedure::Interpolate { .. }) {
            if let (Self::Absolute(left), Self::Absolute(right)) = (self, other) {
                return Ok(Self::Absolute(left.animate(right, procedure)?));
            }
            if self == other {
                return Ok(self.clone());
            }
        }
        let (left_weight, right_weight) = procedure.weights();

        // (csim) …and so is one with a `color-mix()` or a relative colour that waits for `currentcolor`, which is no legacy
        // colour whatever that one is.
        // See https://github.com/w3c/csswg-drafts/issues/7324
        let (interpolation, flags) = if self.is_modern() || other.is_modern() {
            (ColorInterpolationMethod::default(), ColorMixFlags::RESULT_IN_MODERN_SYNTAX)
        } else {
            (ColorInterpolationMethod::srgb(), ColorMixFlags::empty())
        };
        Ok(Self::from_color_mix(ColorMix {
            interpolation,
            items: OwnedSlice::from_slice(&[
                GenericColorMixItem {
                    color: self.clone(),
                    percentage: Percentage(left_weight as f32),
                },
                GenericColorMixItem {
                    color: other.clone(),
                    percentage: Percentage(right_weight as f32),
                },
            ]),
            flags,
        }))
    }
}

impl Color {
    fn is_modern(&self) -> bool {
        match self {
            Self::Absolute(color) => !color.is_legacy_syntax(),
            Self::ColorFunction(_) => true,
            Self::ColorMix(mix) => mix.flags.contains(ColorMixFlags::RESULT_IN_MODERN_SYNTAX),
            _ => false,
        }
    }
}

impl ComputeSquaredDistance for Color {
    #[inline]
    fn compute_squared_distance(&self, other: &Self) -> Result<SquaredDistance, ()> {
        let current_color = AbsoluteColor::TRANSPARENT_BLACK;
        self.resolve_to_absolute(&current_color)
            .compute_squared_distance(&other.resolve_to_absolute(&current_color))
    }
}

impl ToAnimatedZero for Color {
    #[inline]
    fn to_animated_zero(&self) -> Result<Self, ()> {
        Ok(Color::Absolute(AbsoluteColor::TRANSPARENT_BLACK))
    }
}
