//! Premultiplied-alpha and utility [`wgpu::BlendState`] definitions for ROBS compositing.
//!
//! All seven [`BlendMode`] variants mirror OBS Studio's premultiplied-alpha compositing
//! equations so scene items blend identically on GPU render targets.

use robs_core::types::BlendMode;
use wgpu::{BlendComponent, BlendFactor, BlendOperation, BlendState};

/// Standard straight (non-premultiplied) alpha blending.
///
/// Computes `C_out = A_src * C_src + (1 - A_src) * C_dst` and
/// `A_out = A_src + (1 - A_src) * A_dst`.
pub const STRAIGHT_ALPHA_BLEND: BlendState = BlendState {
    color: BlendComponent {
        src_factor: BlendFactor::SrcAlpha,
        dst_factor: BlendFactor::OneMinusSrcAlpha,
        operation: BlendOperation::Add,
    },
    alpha: BlendComponent {
        src_factor: BlendFactor::One,
        dst_factor: BlendFactor::OneMinusSrcAlpha,
        operation: BlendOperation::Add,
    },
};

/// Direct overwrite blending that replaces destination pixels with source pixels.
pub const REPLACE_BLEND: BlendState = BlendState::REPLACE;

/// Returns the premultiplied-alpha [`wgpu::BlendState`] for the given [`BlendMode`].
///
/// The seven supported modes are:
/// - [`BlendMode::Normal`]: `(One, OneMinusSrcAlpha, Add)` / `(One, OneMinusSrcAlpha, Add)`
/// - [`BlendMode::Additive`]: `(One, One, Add)` / `(One, One, Add)`
/// - [`BlendMode::Subtract`]: `(One, One, ReverseSubtract)` / `(One, One, ReverseSubtract)`
/// - [`BlendMode::Screen`]: `(One, OneMinusSrc, Add)` / `(One, OneMinusSrcAlpha, Add)`
/// - [`BlendMode::Multiply`]: `(Dst, OneMinusSrcAlpha, Add)` / `(DstAlpha, OneMinusSrcAlpha, Add)`
/// - [`BlendMode::Lighten`]: `(One, One, Max)` / `(One, One, Max)`
/// - [`BlendMode::Darken`]: `(One, One, Min)` / `(One, One, Min)`
#[must_use]
pub const fn blend_state_for_mode(mode: BlendMode) -> BlendState {
    match mode {
        BlendMode::Normal => BlendState {
            color: BlendComponent {
                src_factor: BlendFactor::One,
                dst_factor: BlendFactor::OneMinusSrcAlpha,
                operation: BlendOperation::Add,
            },
            alpha: BlendComponent {
                src_factor: BlendFactor::One,
                dst_factor: BlendFactor::OneMinusSrcAlpha,
                operation: BlendOperation::Add,
            },
        },
        BlendMode::Additive => BlendState {
            color: BlendComponent {
                src_factor: BlendFactor::One,
                dst_factor: BlendFactor::One,
                operation: BlendOperation::Add,
            },
            alpha: BlendComponent {
                src_factor: BlendFactor::One,
                dst_factor: BlendFactor::One,
                operation: BlendOperation::Add,
            },
        },
        BlendMode::Subtract => BlendState {
            color: BlendComponent {
                src_factor: BlendFactor::One,
                dst_factor: BlendFactor::One,
                operation: BlendOperation::ReverseSubtract,
            },
            alpha: BlendComponent {
                src_factor: BlendFactor::One,
                dst_factor: BlendFactor::One,
                operation: BlendOperation::ReverseSubtract,
            },
        },
        BlendMode::Screen => BlendState {
            color: BlendComponent {
                src_factor: BlendFactor::One,
                dst_factor: BlendFactor::OneMinusSrc,
                operation: BlendOperation::Add,
            },
            alpha: BlendComponent {
                src_factor: BlendFactor::One,
                dst_factor: BlendFactor::OneMinusSrcAlpha,
                operation: BlendOperation::Add,
            },
        },
        BlendMode::Multiply => BlendState {
            color: BlendComponent {
                src_factor: BlendFactor::Dst,
                dst_factor: BlendFactor::OneMinusSrcAlpha,
                operation: BlendOperation::Add,
            },
            alpha: BlendComponent {
                src_factor: BlendFactor::DstAlpha,
                dst_factor: BlendFactor::OneMinusSrcAlpha,
                operation: BlendOperation::Add,
            },
        },
        BlendMode::Lighten => BlendState {
            color: BlendComponent {
                src_factor: BlendFactor::One,
                dst_factor: BlendFactor::One,
                operation: BlendOperation::Max,
            },
            alpha: BlendComponent {
                src_factor: BlendFactor::One,
                dst_factor: BlendFactor::One,
                operation: BlendOperation::Max,
            },
        },
        BlendMode::Darken => BlendState {
            color: BlendComponent {
                src_factor: BlendFactor::One,
                dst_factor: BlendFactor::One,
                operation: BlendOperation::Min,
            },
            alpha: BlendComponent {
                src_factor: BlendFactor::One,
                dst_factor: BlendFactor::One,
                operation: BlendOperation::Min,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comp(
        src_factor: BlendFactor,
        dst_factor: BlendFactor,
        operation: BlendOperation,
    ) -> BlendComponent {
        BlendComponent {
            src_factor,
            dst_factor,
            operation,
        }
    }

    #[test]
    fn all_seven_obs_blend_modes_match_contract() {
        assert_eq!(
            blend_state_for_mode(BlendMode::Normal),
            BlendState {
                color: comp(BlendFactor::One, BlendFactor::OneMinusSrcAlpha, BlendOperation::Add),
                alpha: comp(BlendFactor::One, BlendFactor::OneMinusSrcAlpha, BlendOperation::Add),
            }
        );

        assert_eq!(
            blend_state_for_mode(BlendMode::Additive),
            BlendState {
                color: comp(BlendFactor::One, BlendFactor::One, BlendOperation::Add),
                alpha: comp(BlendFactor::One, BlendFactor::One, BlendOperation::Add),
            }
        );

        assert_eq!(
            blend_state_for_mode(BlendMode::Subtract),
            BlendState {
                color: comp(
                    BlendFactor::One,
                    BlendFactor::One,
                    BlendOperation::ReverseSubtract
                ),
                alpha: comp(
                    BlendFactor::One,
                    BlendFactor::One,
                    BlendOperation::ReverseSubtract
                ),
            }
        );

        assert_eq!(
            blend_state_for_mode(BlendMode::Screen),
            BlendState {
                color: comp(BlendFactor::One, BlendFactor::OneMinusSrc, BlendOperation::Add),
                alpha: comp(BlendFactor::One, BlendFactor::OneMinusSrcAlpha, BlendOperation::Add),
            }
        );

        assert_eq!(
            blend_state_for_mode(BlendMode::Multiply),
            BlendState {
                color: comp(BlendFactor::Dst, BlendFactor::OneMinusSrcAlpha, BlendOperation::Add),
                alpha: comp(
                    BlendFactor::DstAlpha,
                    BlendFactor::OneMinusSrcAlpha,
                    BlendOperation::Add
                ),
            }
        );

        assert_eq!(
            blend_state_for_mode(BlendMode::Lighten),
            BlendState {
                color: comp(BlendFactor::One, BlendFactor::One, BlendOperation::Max),
                alpha: comp(BlendFactor::One, BlendFactor::One, BlendOperation::Max),
            }
        );

        assert_eq!(
            blend_state_for_mode(BlendMode::Darken),
            BlendState {
                color: comp(BlendFactor::One, BlendFactor::One, BlendOperation::Min),
                alpha: comp(BlendFactor::One, BlendFactor::One, BlendOperation::Min),
            }
        );
    }

    #[test]
    fn utility_blend_constants_match_expected_states() {
        assert_eq!(
            STRAIGHT_ALPHA_BLEND,
            BlendState {
                color: comp(
                    BlendFactor::SrcAlpha,
                    BlendFactor::OneMinusSrcAlpha,
                    BlendOperation::Add
                ),
                alpha: comp(BlendFactor::One, BlendFactor::OneMinusSrcAlpha, BlendOperation::Add),
            }
        );

        assert_eq!(
            REPLACE_BLEND,
            BlendState {
                color: comp(BlendFactor::One, BlendFactor::Zero, BlendOperation::Add),
                alpha: comp(BlendFactor::One, BlendFactor::Zero, BlendOperation::Add),
            }
        );
    }

    #[test]
    fn blend_state_for_mode_is_const_evaluable() {
        const NORMAL: BlendState = blend_state_for_mode(BlendMode::Normal);
        const MULTIPLY: BlendState = blend_state_for_mode(BlendMode::Multiply);
        assert_eq!(NORMAL, BlendState::PREMULTIPLIED_ALPHA_BLENDING);
        assert_eq!(MULTIPLY.color.src_factor, BlendFactor::Dst);
        assert_eq!(MULTIPLY.alpha.src_factor, BlendFactor::DstAlpha);
    }
}
