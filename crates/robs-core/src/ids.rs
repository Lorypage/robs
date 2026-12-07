//! Strongly typed identifiers for ROBS domain entities.
//!
//! Each core object type (source, scene, filter, transition, output, encoder,
//! canvas) uses a distinct UUID-backed newtype so identifiers cannot be
//! accidentally mixed across entity kinds. Scene items within a scene are
//! identified by a lightweight monotonically assigned [`SceneItemId`].

use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

macro_rules! define_uuid_id {
    (
        $(#[$meta:meta])*
        $name:ident
    ) => {
        $(#[$meta])*
        #[derive(
            Copy,
            Clone,
            Debug,
            PartialEq,
            Eq,
            Hash,
            PartialOrd,
            Ord,
            Serialize,
            Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(
            /// Underlying v4 UUID value.
            pub Uuid,
        );

        impl $name {
            /// Generates a new random identifier backed by a v4 UUID.
            #[must_use]
            pub fn new() -> Self {
                Self(Uuid::new_v4())
            }

            /// Wraps an existing [`Uuid`] into this typed identifier.
            #[must_use]
            pub const fn from_uuid(id: Uuid) -> Self {
                Self(id)
            }

            /// Returns the underlying [`Uuid`] value.
            #[must_use]
            pub const fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }

        impl From<Uuid> for $name {
            fn from(id: Uuid) -> Self {
                Self(id)
            }
        }

        impl From<$name> for Uuid {
            fn from(id: $name) -> Self {
                id.0
            }
        }
    };
}

define_uuid_id! {
    /// Unique identifier for a source instance.
    SourceId
}

define_uuid_id! {
    /// Unique identifier for a scene.
    SceneId
}

define_uuid_id! {
    /// Unique identifier for a filter attached to a source.
    FilterId
}

define_uuid_id! {
    /// Unique identifier for a scene transition.
    TransitionId
}

define_uuid_id! {
    /// Unique identifier for a streaming or recording output.
    OutputId
}

define_uuid_id! {
    /// Unique identifier for a video or audio encoder instance.
    EncoderId
}

define_uuid_id! {
    /// Unique identifier for a compositing canvas.
    CanvasId
}

/// Unique identifier for an item placed inside a scene.
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
)]
#[serde(transparent)]
pub struct SceneItemId(
    /// Underlying raw integer identifier.
    pub u64,
);

impl SceneItemId {
    /// Creates a new [`SceneItemId`] from a raw `u64`.
    #[must_use]
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// Returns the underlying raw `u64` value.
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl fmt::Display for SceneItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<u64> for SceneItemId {
    fn from(id: u64) -> Self {
        Self(id)
    }
}

impl From<SceneItemId> for u64 {
    fn from(id: SceneItemId) -> Self {
        id.0
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    macro_rules! test_uuid_id {
        ($mod_name:ident, $ty:ident) => {
            mod $mod_name {
                use super::*;

                #[test]
                fn new_produces_unique_v4_ids() {
                    let a = $ty::new();
                    let b = $ty::new();
                    assert_ne!(a, b);
                    assert_eq!(a.as_uuid().get_version_num(), 4);
                    assert_eq!(b.as_uuid().get_version_num(), 4);
                }

                #[test]
                fn default_generates_unique_id() {
                    let a = $ty::default();
                    let b = $ty::default();
                    assert_ne!(a, b);
                }

                #[test]
                fn from_and_as_uuid_roundtrip() {
                    let raw = Uuid::from_u128(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210);
                    let id = $ty::from_uuid(raw);
                    assert_eq!(id.as_uuid(), raw);
                    assert_eq!(id.0, raw);
                    assert_eq!($ty::from(raw), id);
                    assert_eq!(Uuid::from(id), raw);
                }

                #[test]
                fn display_matches_inner_uuid() {
                    let raw = Uuid::from_u128(0xdead_beef_cafe_babe_0011_2233_4455_6677);
                    let id = $ty::from_uuid(raw);
                    assert_eq!(id.to_string(), raw.to_string());
                }

                #[test]
                fn ordering_and_hashing() {
                    let lo = $ty::from_uuid(Uuid::from_u128(1));
                    let hi = $ty::from_uuid(Uuid::from_u128(2));
                    assert!(lo < hi);

                    let mut set = HashSet::new();
                    set.insert(lo);
                    set.insert(hi);
                    set.insert(lo);
                    assert_eq!(set.len(), 2);
                }

                #[test]
                fn serde_json_roundtrip_is_transparent() {
                    let raw = Uuid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888);
                    let id = $ty::from_uuid(raw);
                    let json = serde_json::to_string(&id).expect("serialize");
                    assert_eq!(json, format!("\"{raw}\""));
                    let back: $ty = serde_json::from_str(&json).expect("deserialize");
                    assert_eq!(back, id);
                }
            }
        };
    }

    test_uuid_id!(source_id_tests, SourceId);
    test_uuid_id!(scene_id_tests, SceneId);
    test_uuid_id!(filter_id_tests, FilterId);
    test_uuid_id!(transition_id_tests, TransitionId);
    test_uuid_id!(output_id_tests, OutputId);
    test_uuid_id!(encoder_id_tests, EncoderId);
    test_uuid_id!(canvas_id_tests, CanvasId);

    #[test]
    fn scene_item_id_basics() {
        let id = SceneItemId::new(42);
        assert_eq!(id.raw(), 42);
        assert_eq!(id.0, 42);
        assert_eq!(id.to_string(), "42");
        assert_eq!(SceneItemId::from(42u64), id);
        assert_eq!(u64::from(id), 42);
    }

    #[test]
    fn scene_item_id_ordering_hashing_and_serde() {
        let a = SceneItemId::new(0);
        let b = SceneItemId::new(u64::MAX);
        assert!(a < b);

        let mut set = HashSet::new();
        set.insert(a);
        set.insert(b);
        set.insert(a);
        assert_eq!(set.len(), 2);

        let json = serde_json::to_string(&b).expect("serialize");
        assert_eq!(json, u64::MAX.to_string());
        let decoded: SceneItemId = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, b);
    }
}
