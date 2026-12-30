//! Vignette: the edges of the picture tinted toward one colour, usually black.

use crate::ReflectColor;
use bevy_ecs::prelude::{Component, ReflectComponent};
use bevy_reflect::prelude::ReflectDefault;
use bevy_reflect::Reflect;

/// Darkens what the camera shows toward its edges.
///
/// Unity URP's Vignette and Unreal's Vignette Intensity, both of which apply
/// it to the scene-referred image **before** the tone curve, so it falls off
/// as less light would rather than as paint over the finished picture. The
/// shape is URP's: an ellipse that follows the screen's aspect.
///
/// The UI is drawn afterwards and is not darkened. Absent means off: a camera
/// without this component renders exactly as it did before it existed.
#[derive(Component, Debug, Clone, Copy, PartialEq, Reflect)]
#[reflect(Component, Default)]
pub struct Vignette {
    /// Whether the vignette is applied at all.
    pub enabled: bool,
    /// How far in from the edges it reaches and how strong it is, 0 to 1.
    /// 0 is no vignette.
    pub intensity: f32,
    /// How gradual the falloff is, 0 to 1: low is a hard-edged ellipse, high
    /// a long fade.
    pub smoothness: f32,
    /// What the edges are multiplied toward: black darkens, a colour tints.
    pub color: ReflectColor,
}

impl Default for Vignette {
    fn default() -> Self {
        Self {
            enabled: true,
            intensity: 0.3,
            smoothness: 0.2,
            color: ReflectColor(glam::Vec3::ZERO),
        }
    }
}
