//! Scene graph data model, z-ordering, selection, and nested group operations.
//!
//! Items inside a [`Scene`] are stored **back-to-front**: index `0` is the
//! bottommost layer rendered first, and `items.len() - 1` is the topmost layer
//! rendered last.

use std::collections::HashMap;

use glam::Vec2;
use serde::{Deserialize, Serialize};

use crate::error::{Result, RobsError};
use crate::ids::{SceneId, SceneItemId, SourceId, TransitionId};
use crate::settings::Settings;
use crate::transform::Transform2D;
use crate::types::{Alignment, BlendMethod, BlendMode, ScaleType};

/// Reference to a show or hide transition attached to an individual [`SceneItem`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemTransitionRef {
    /// Transition implementation identifier (e.g. `"fade_transition"`, `"slide_transition"`).
    pub transition_type: String,
    /// Transition duration in milliseconds.
    pub duration_ms: u32,
    /// Transition-specific configuration settings.
    pub settings: Settings,
}

impl ItemTransitionRef {
    /// Creates a new [`ItemTransitionRef`] with default transition settings.
    #[must_use]
    pub fn new(transition_type: impl Into<String>, duration_ms: u32) -> Self {
        Self {
            transition_type: transition_type.into(),
            duration_ms,
            settings: Settings::default(),
        }
    }
}

/// A single positioned, styled item (or logical group) placed inside a [`Scene`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SceneItem {
    /// Scene-local unique identifier for this item.
    pub id: SceneItemId,
    /// Underlying source referenced by this item.
    pub source_id: SourceId,
    /// Display name shown in the Sources dock.
    pub name: String,
    /// Whether the item is visible during compositing.
    pub visible: bool,
    /// Whether canvas transform edits are locked for this item.
    pub locked: bool,
    /// Whether the item is currently selected in the editor.
    pub selected: bool,
    /// Optional RGBA color tag displayed in the Sources dock.
    pub color_tag: Option<[u8; 4]>,
    /// 2D position, rotation, scale, alignment, bounds, and crop transform.
    pub transform: Transform2D,
    /// Resampling filter used when scaling this item.
    pub scale_filter: ScaleType,
    /// Compositing blend mode applied when drawing this item.
    pub blend_mode: BlendMode,
    /// Color-space handling mode used during blending.
    pub blend_method: BlendMethod,
    /// Optional transition played when this item becomes visible.
    pub show_transition: Option<ItemTransitionRef>,
    /// Optional transition played when this item is hidden.
    pub hide_transition: Option<ItemTransitionRef>,
    /// Nested child items when this item represents a group (`None` for regular items).
    pub group_children: Option<Vec<SceneItem>>,
}

impl SceneItem {
    /// Creates a visible, unlocked, unselected [`SceneItem`] with an identity transform.
    #[must_use]
    pub fn new(id: SceneItemId, source_id: SourceId, name: impl Into<String>) -> Self {
        Self {
            id,
            source_id,
            name: name.into(),
            visible: true,
            locked: false,
            selected: false,
            color_tag: None,
            transform: Transform2D::default(),
            scale_filter: ScaleType::Disable,
            blend_mode: BlendMode::Normal,
            blend_method: BlendMethod::Default,
            show_transition: None,
            hide_transition: None,
            group_children: None,
        }
    }

    /// Returns `true` if this item is a group container holding child items.
    #[must_use]
    pub fn is_group(&self) -> bool {
        self.group_children.is_some()
    }
}

/// Relative z-order movement directive for a [`SceneItem`] within a [`Scene`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OrderMove {
    /// Move the item one layer closer to the top/front (higher index).
    Up,
    /// Move the item one layer closer to the bottom/back (lower index).
    Down,
    /// Move the item to the topmost/frontmost layer (last index).
    Top,
    /// Move the item to the bottommost/backmost layer (index `0`).
    Bottom,
}

/// A compositing scene holding an ordered back-to-front stack of [`SceneItem`]s.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    /// Unique identifier for this scene.
    pub id: SceneId,
    /// User-visible name of the scene.
    pub name: String,
    /// Whether this scene acts as a backing container for a group source.
    pub is_group: bool,
    /// Optional custom canvas dimensions `(width, height)` overriding the base resolution.
    pub custom_size: Option<(u32, u32)>,
    /// Next monotonically increasing raw ID assigned to newly added [`SceneItem`]s.
    pub next_item_id: u64,
    /// Scene items ordered back-to-front (`0` = bottom/back, last = top/front).
    pub items: Vec<SceneItem>,
    /// Optional per-scene transition override `(transition_id, duration_ms)`.
    pub transition_override: Option<(TransitionId, u32)>,
}

impl Scene {
    /// Creates an empty [`Scene`] with a freshly generated [`SceneId`].
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: SceneId::new(),
            name: name.into(),
            is_group: false,
            custom_size: None,
            next_item_id: 1,
            items: Vec::new(),
            transition_override: None,
        }
    }

    /// Allocates a fresh [`SceneItemId`] from `next_item_id`.
    fn alloc_item_id(&mut self) -> SceneItemId {
        let id = SceneItemId::new(self.next_item_id);
        self.next_item_id = self.next_item_id.saturating_add(1);
        id
    }

    /// Adds a new item referencing `source_id` to the top of this scene and returns its ID.
    pub fn add_item(&mut self, source_id: SourceId, name: impl Into<String>) -> SceneItemId {
        let id = self.alloc_item_id();
        self.items.push(SceneItem::new(id, source_id, name));
        id
    }

    /// Removes and returns the top-level item with `item_id`, if present.
    pub fn remove_item(&mut self, item_id: SceneItemId) -> Option<SceneItem> {
        let idx = self.items.iter().position(|item| item.id == item_id)?;
        Some(self.items.remove(idx))
    }

    /// Returns a shared reference to the item with `item_id` (searching top-level items and
    /// nested group children).
    #[must_use]
    pub fn get_item(&self, item_id: SceneItemId) -> Option<&SceneItem> {
        for item in &self.items {
            if item.id == item_id {
                return Some(item);
            }
            if let Some(children) = &item.group_children {
                if let Some(child) = children.iter().find(|c| c.id == item_id) {
                    return Some(child);
                }
            }
        }
        None
    }

    /// Returns a mutable reference to the item with `item_id` (searching top-level items and
    /// nested group children).
    #[must_use]
    pub fn get_item_mut(&mut self, item_id: SceneItemId) -> Option<&mut SceneItem> {
        for item in &mut self.items {
            if item.id == item_id {
                return Some(item);
            }
            if let Some(children) = &mut item.group_children {
                if let Some(child) = children.iter_mut().find(|c| c.id == item_id) {
                    return Some(child);
                }
            }
        }
        None
    }

    /// Reorders the top-level item with `item_id` according to `movement`.
    ///
    /// Returns `true` if `item_id` was found, or `false` otherwise.
    pub fn reorder_item(&mut self, item_id: SceneItemId, movement: OrderMove) -> bool {
        let Some(idx) = self.items.iter().position(|item| item.id == item_id) else {
            return false;
        };
        let last = self.items.len().saturating_sub(1);
        let target = match movement {
            OrderMove::Up => (idx + 1).min(last),
            OrderMove::Down => idx.saturating_sub(1),
            OrderMove::Top => last,
            OrderMove::Bottom => 0,
        };
        if idx != target {
            let item = self.items.remove(idx);
            self.items.insert(target, item);
        }
        true
    }

    /// Moves the top-level item with `item_id` to `new_index` (clamped to valid bounds).
    ///
    /// Returns `true` if `item_id` was found, or `false` otherwise.
    pub fn set_item_index(&mut self, item_id: SceneItemId, new_index: usize) -> bool {
        let Some(old_index) = self.items.iter().position(|item| item.id == item_id) else {
            return false;
        };
        let target = new_index.min(self.items.len().saturating_sub(1));
        if old_index != target {
            let item = self.items.remove(old_index);
            self.items.insert(target, item);
        }
        true
    }

    /// Groups all currently selected top-level items into a single group [`SceneItem`].
    ///
    /// The group's origin is placed at the top-left corner of the union AABB of all selected
    /// items (evaluated using `source_sizes`), and every child's position is shifted into
    /// group-local coordinates so world-space placement is preserved identically.
    ///
    /// The new group item is inserted at the z-order slot of the highest selected item and
    /// left selected, while its children are deselected.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::InvalidArgument`] if `group_name` is blank, or
    /// [`RobsError::InvalidState`] if no top-level items are selected or any selected item
    /// is already a group.
    pub fn group_selected_items(
        &mut self,
        group_name: impl Into<String>,
        group_source_id: SourceId,
        source_sizes: &HashMap<SourceId, (u32, u32)>,
    ) -> Result<SceneItemId> {
        let group_name = group_name.into();
        if group_name.trim().is_empty() {
            return Err(RobsError::InvalidArgument(
                "group name cannot be empty".into(),
            ));
        }

        let selected_indices: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| item.selected.then_some(i))
            .collect();

        if selected_indices.is_empty() {
            return Err(RobsError::InvalidState(
                "no selected items to group".into(),
            ));
        }

        if selected_indices
            .iter()
            .any(|&i| self.items[i].is_group())
        {
            return Err(RobsError::InvalidState(
                "cannot nest an existing group inside another group".into(),
            ));
        }

        // Compute the top-left corner of the union AABB of all selected items in canvas coordinates.
        let mut union_min = Vec2::splat(f32::INFINITY);
        for &idx in &selected_indices {
            let item = &self.items[idx];
            let (w, h) = source_sizes
                .get(&item.source_id)
                .copied()
                .unwrap_or((0, 0));
            let computed = item.transform.compute(Vec2::new(w as f32, h as f32));
            union_min = union_min.min(computed.aabb.min);
        }

        let group_origin = if union_min.is_finite() {
            union_min
        } else {
            Vec2::ZERO
        };

        // Determine insertion index after removing selected items: place the group at the
        // topmost selected item's relative position in the remaining list.
        let highest_idx = *selected_indices.last().expect("non-empty selection");
        let insert_idx = highest_idx + 1 - selected_indices.len();

        let mut children = Vec::with_capacity(selected_indices.len());
        let mut remaining = Vec::with_capacity(self.items.len() - selected_indices.len() + 1);
        for (idx, mut item) in self.items.drain(..).enumerate() {
            if selected_indices.binary_search(&idx).is_ok() {
                item.transform.pos -= group_origin;
                item.selected = false;
                children.push(item);
            } else {
                remaining.push(item);
            }
        }

        let group_id = self.alloc_item_id();
        let mut group_item = SceneItem::new(group_id, group_source_id, group_name);
        group_item.selected = true;
        group_item.transform = Transform2D {
            pos: group_origin,
            alignment: Alignment::TOP_LEFT,
            ..Transform2D::default()
        };
        group_item.group_children = Some(children);

        remaining.insert(insert_idx, group_item);
        self.items = remaining;

        Ok(group_id)
    }

    /// Dissolves a group [`SceneItem`] back into top-level scene items at the group's z-order
    /// slot, composing the group's translation, rotation, and scale into each child's transform
    /// so every child maintains its exact canvas-space geometry.
    ///
    /// Returns the [`SceneItemId`]s of the restored child items in back-to-front order.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `item_id` is not a top-level item in this scene, or
    /// [`RobsError::InvalidState`] if the item is not a group.
    pub fn ungroup_item(&mut self, item_id: SceneItemId) -> Result<Vec<SceneItemId>> {
        let group_idx = self
            .items
            .iter()
            .position(|item| item.id == item_id)
            .ok_or_else(|| RobsError::NotFound(format!("scene item '{item_id}'")))?;

        if !self.items[group_idx].is_group() {
            return Err(RobsError::InvalidState(format!(
                "scene item '{item_id}' is not a group"
            )));
        }

        let group = self.items.remove(group_idx);
        let group_tf = group.transform;
        let children = group.group_children.unwrap_or_default();

        let rad = group_tf.rot_deg.to_radians();
        let (sin, cos) = rad.sin_cos();

        let mut restored_ids = Vec::with_capacity(children.len());
        let mut restored_items = Vec::with_capacity(children.len());

        for mut child in children {
            let scaled = child.transform.pos * group_tf.scale;
            let rotated = Vec2::new(
                scaled.x * cos - scaled.y * sin,
                scaled.x * sin + scaled.y * cos,
            );
            child.transform.pos = group_tf.pos + rotated;
            child.transform.scale *= group_tf.scale;
            child.transform.rotate_by(group_tf.rot_deg);
            child.selected = true;

            restored_ids.push(child.id);
            restored_items.push(child);
        }

        let tail = self.items.split_off(group_idx);
        self.items.extend(restored_items);
        self.items.extend(tail);

        Ok(restored_ids)
    }

    /// Returns shared references to all currently selected top-level items in back-to-front order.
    #[must_use]
    pub fn selected_items(&self) -> Vec<&SceneItem> {
        self.items.iter().filter(|item| item.selected).collect()
    }

    /// Clears the selection flag on every item (including nested group children) in this scene.
    pub fn clear_selection(&mut self) {
        for item in &mut self.items {
            item.selected = false;
            if let Some(children) = &mut item.group_children {
                for child in children {
                    child.selected = false;
                }
            }
        }
    }

    /// Selects the item identified by `item_id`.
    ///
    /// When `additive` is `false`, all other items are deselected first. Returns `true` if
    /// `item_id` exists in this scene, or `false` otherwise.
    pub fn select_item(&mut self, item_id: SceneItemId, additive: bool) -> bool {
        if !additive {
            self.clear_selection();
        }
        if let Some(item) = self.get_item_mut(item_id) {
            item.selected = true;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_item_crud_and_z_ordering() {
        let mut scene = Scene::new("Main");
        let s1 = SourceId::new();
        let s2 = SourceId::new();
        let s3 = SourceId::new();

        let id1 = scene.add_item(s1, "Background");
        let id2 = scene.add_item(s2, "Webcam");
        let id3 = scene.add_item(s3, "Overlay");

        // Back-to-front order: [Background, Webcam, Overlay].
        assert_eq!(scene.items.len(), 3);
        assert_eq!(scene.items[0].id, id1);
        assert_eq!(scene.items[1].id, id2);
        assert_eq!(scene.items[2].id, id3);

        // Move Background up one slot -> [Webcam, Background, Overlay].
        assert!(scene.reorder_item(id1, OrderMove::Up));
        assert_eq!(scene.items[1].id, id1);

        // Move Background to Top -> [Webcam, Overlay, Background].
        assert!(scene.reorder_item(id1, OrderMove::Top));
        assert_eq!(scene.items[2].id, id1);

        // Move Background to Bottom -> [Background, Webcam, Overlay].
        assert!(scene.reorder_item(id1, OrderMove::Bottom));
        assert_eq!(scene.items[0].id, id1);

        // Move Overlay down one slot -> [Background, Overlay, Webcam].
        assert!(scene.reorder_item(id3, OrderMove::Down));
        assert_eq!(scene.items[1].id, id3);

        // Explicit index placement.
        assert!(scene.set_item_index(id2, 0));
        assert_eq!(scene.items[0].id, id2);

        // Remove item.
        let removed = scene.remove_item(id3).expect("remove Overlay");
        assert_eq!(removed.name, "Overlay");
        assert_eq!(scene.items.len(), 2);
        assert!(scene.get_item(id3).is_none());
    }

    #[test]
    fn scene_selection_and_grouping_preserves_world_transforms() {
        let mut scene = Scene::new("Studio");
        let s_bg = SourceId::new();
        let s_cam = SourceId::new();
        let s_logo = SourceId::new();
        let s_grp = SourceId::new();

        let id_bg = scene.add_item(s_bg, "BG");
        let id_cam = scene.add_item(s_cam, "Cam");
        let id_logo = scene.add_item(s_logo, "Logo");

        scene.get_item_mut(id_cam).unwrap().transform.pos = Vec2::new(100.0, 200.0);
        scene.get_item_mut(id_logo).unwrap().transform.pos = Vec2::new(350.0, 120.0);

        let mut sizes = HashMap::new();
        sizes.insert(s_bg, (1920, 1080));
        sizes.insert(s_cam, (640, 360));
        sizes.insert(s_logo, (200, 100));

        // Select Cam and Logo (additive).
        assert!(scene.select_item(id_cam, false));
        assert!(scene.select_item(id_logo, true));
        assert_eq!(scene.selected_items().len(), 2);

        let group_id = scene
            .group_selected_items("PIP Group", s_grp, &sizes)
            .expect("group selected");
        assert_eq!(scene.items.len(), 2);
        assert_eq!(scene.items[0].id, id_bg);
        assert_eq!(scene.items[1].id, group_id);

        let group = scene.get_item(group_id).expect("group exists");
        assert!(group.is_group());
        assert!(group.selected);
        // Union min should be (min(100, 350), min(200, 120)) = (100, 120).
        assert_eq!(group.transform.pos, Vec2::new(100.0, 120.0));

        let children = group.group_children.as_ref().unwrap();
        assert_eq!(children.len(), 2);
        assert_eq!(children[0].id, id_cam);
        assert_eq!(children[0].transform.pos, Vec2::new(0.0, 80.0));
        assert_eq!(children[1].id, id_logo);
        assert_eq!(children[1].transform.pos, Vec2::new(250.0, 0.0));

        // Cannot nest an existing group.
        assert!(matches!(
            scene.group_selected_items("Outer", SourceId::new(), &sizes),
            Err(RobsError::InvalidState(_))
        ));

        // Translate the group by (+50, -20) before ungrouping.
        scene.get_item_mut(group_id).unwrap().transform.pos += Vec2::new(50.0, -20.0);

        let restored = scene.ungroup_item(group_id).expect("ungroup");
        assert_eq!(restored, vec![id_cam, id_logo]);
        assert_eq!(scene.items.len(), 3);
        assert_eq!(scene.items[0].id, id_bg);
        assert_eq!(scene.items[1].id, id_cam);
        assert_eq!(scene.items[2].id, id_logo);

        // World positions reflect the (+50, -20) group translation cleanly.
        assert_eq!(
            scene.get_item(id_cam).unwrap().transform.pos,
            Vec2::new(150.0, 180.0)
        );
        assert_eq!(
            scene.get_item(id_logo).unwrap().transform.pos,
            Vec2::new(400.0, 100.0)
        );
    }

    #[test]
    fn ungroup_handles_group_rotation_and_scale() {
        let mut scene = Scene::new("Rotated Group Test");
        let s1 = SourceId::new();
        let s_grp = SourceId::new();
        let id1 = scene.add_item(s1, "Item");
        scene.get_item_mut(id1).unwrap().transform.pos = Vec2::new(20.0, 10.0);

        let mut sizes = HashMap::new();
        sizes.insert(s1, (40, 40));

        scene.select_item(id1, false);
        let group_id = scene
            .group_selected_items("G", s_grp, &sizes)
            .expect("group");

        // Move group, scale by 2x, rotate 90 degrees clockwise.
        let g = scene.get_item_mut(group_id).unwrap();
        g.transform.pos = Vec2::new(100.0, 50.0);
        g.transform.scale = Vec2::new(2.0, 2.0);
        g.transform.rot_deg = 90.0;
        // Shift child to local (10, 0) inside group.
        g.group_children.as_mut().unwrap()[0].transform.pos = Vec2::new(10.0, 0.0);

        scene.ungroup_item(group_id).expect("ungroup");
        let child = scene.get_item(id1).unwrap();
        // Local (10, 0) * scale 2 = (20, 0); rotated +90 deg CW -> (0, 20); + (100, 50) = (100, 70).
        assert!((child.transform.pos.x - 100.0).abs() < 1e-4);
        assert!((child.transform.pos.y - 70.0).abs() < 1e-4);
        assert_eq!(child.transform.scale, Vec2::new(2.0, 2.0));
        assert!((child.transform.rot_deg - 90.0).abs() < 1e-4);
    }
}
