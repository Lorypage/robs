//! Central [`StudioEngine`] state container, Undo/Redo history, and CRUD operations.
//!
//! [`StudioEngine`] owns the active [`GlobalConfig`], [`ProfileConfig`],
//! [`SceneCollection`], live [`ActiveTransition`], [`UndoStack`], [`EventBus`],
//! and [`TelemetrySnapshot`]. All structural mutations update state consistently,
//! record undo snapshots where appropriate, and broadcast typed [`EngineEvent`]s.

use std::collections::VecDeque;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Result, RobsError};
use crate::events::{EngineEvent, EventBus};
use crate::ids::{FilterId, SceneId, SceneItemId, SourceId, TransitionId};
use crate::persistence::{
    GlobalConfig, ProfileConfig, SceneCollection, load_json, load_toml, save_json_atomic,
    save_toml_atomic,
};
use crate::scene::{OrderMove, Scene, SceneItem};
use crate::source::{
    ActiveTransition, FilterRecord, SourceRecord, TBarReleaseOutcome, TransitionRecord,
};
use crate::telemetry::TelemetrySnapshot;
use crate::transform::Transform2D;
use crate::types::{MonitoringType, SourceCaps, SourceKind};

/// Default maximum number of undo snapshots retained by [`UndoStack`].
pub const DEFAULT_UNDO_MAX_DEPTH: usize = 100;

/// Serializable snapshot of mutable scene-collection state for Undo/Redo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UndoSnapshot {
    /// Snapshot of all scenes and their items.
    pub scenes: Vec<Scene>,
    /// Snapshot of all source records and attached filters.
    pub sources: Vec<SourceRecord>,
    /// Snapshot of all configured transition presets.
    pub transitions: Vec<TransitionRecord>,
    /// Active live (Program) scene at the time of capture.
    pub current_scene: Option<SceneId>,
    /// Active Studio Mode Preview scene at the time of capture.
    pub current_preview_scene: Option<SceneId>,
    /// Active default transition preset at the time of capture.
    pub current_transition: Option<TransitionId>,
    /// Active default transition duration in milliseconds at the time of capture.
    pub transition_duration_ms: u32,
}

impl UndoSnapshot {
    /// Captures an [`UndoSnapshot`] from `collection`.
    #[must_use]
    pub fn from_collection(collection: &SceneCollection) -> Self {
        Self {
            scenes: collection.scenes.clone(),
            sources: collection.sources.clone(),
            transitions: collection.transitions.clone(),
            current_scene: collection.current_scene,
            current_preview_scene: collection.current_preview_scene,
            current_transition: collection.current_transition,
            transition_duration_ms: collection.transition_duration_ms,
        }
    }

    /// Restores this snapshot back into `collection`.
    pub fn apply_to_collection(&self, collection: &mut SceneCollection) {
        collection.scenes = self.scenes.clone();
        collection.sources = self.sources.clone();
        collection.transitions = self.transitions.clone();
        collection.current_scene = self.current_scene;
        collection.current_preview_scene = self.current_preview_scene;
        collection.current_transition = self.current_transition;
        collection.transition_duration_ms = self.transition_duration_ms;
    }
}

/// Labeled entry stored in an [`UndoStack`].
#[derive(Debug, Clone, PartialEq)]
struct UndoEntry {
    label: String,
    snapshot: UndoSnapshot,
}

/// Bounded linear Undo/Redo stack storing labeled [`UndoSnapshot`] states.
#[derive(Debug, Clone)]
pub struct UndoStack {
    max_depth: usize,
    undo_entries: VecDeque<UndoEntry>,
    redo_entries: Vec<UndoEntry>,
}

impl Default for UndoStack {
    fn default() -> Self {
        Self::new(DEFAULT_UNDO_MAX_DEPTH)
    }
}

impl UndoStack {
    /// Creates an empty [`UndoStack`] bounded to `max_depth` entries.
    #[must_use]
    pub fn new(max_depth: usize) -> Self {
        Self {
            max_depth,
            undo_entries: VecDeque::new(),
            redo_entries: Vec::new(),
        }
    }

    /// Returns the configured maximum history depth.
    #[must_use]
    pub const fn max_depth(&self) -> usize {
        self.max_depth
    }

    /// Pushes a pre-mutation `snapshot` with `label` onto the undo stack and clears redo history.
    pub fn push(&mut self, label: impl Into<String>, snapshot: UndoSnapshot) {
        if self.max_depth == 0 {
            return;
        }
        self.redo_entries.clear();
        if self.undo_entries.len() >= self.max_depth {
            self.undo_entries.pop_front();
        }
        self.undo_entries.push_back(UndoEntry {
            label: label.into(),
            snapshot,
        });
    }

    /// Pops the latest undo entry, pushing `current` onto the redo stack, and returns
    /// `(label, restored_snapshot)`.
    pub fn undo(&mut self, current: UndoSnapshot) -> Option<(String, UndoSnapshot)> {
        let entry = self.undo_entries.pop_back()?;
        let label = entry.label.clone();
        self.redo_entries.push(UndoEntry {
            label: entry.label,
            snapshot: current,
        });
        Some((label, entry.snapshot))
    }

    /// Pops the latest redo entry, pushing `current` onto the undo stack, and returns
    /// `(label, restored_snapshot)`.
    pub fn redo(&mut self, current: UndoSnapshot) -> Option<(String, UndoSnapshot)> {
        let entry = self.redo_entries.pop()?;
        let label = entry.label.clone();
        if self.max_depth > 0 {
            if self.undo_entries.len() >= self.max_depth {
                self.undo_entries.pop_front();
            }
            self.undo_entries.push_back(UndoEntry {
                label: entry.label,
                snapshot: current,
            });
        }
        Some((label, entry.snapshot))
    }

    /// Returns `true` if at least one undo step is available.
    #[must_use]
    pub fn can_undo(&self) -> bool {
        !self.undo_entries.is_empty()
    }

    /// Returns `true` if at least one redo step is available.
    #[must_use]
    pub fn can_redo(&self) -> bool {
        !self.redo_entries.is_empty()
    }

    /// Returns the label of the next action that [`Self::undo`] would revert.
    #[must_use]
    pub fn undo_label(&self) -> Option<&str> {
        self.undo_entries.back().map(|e| e.label.as_str())
    }

    /// Returns the label of the next action that [`Self::redo`] would reapply.
    #[must_use]
    pub fn redo_label(&self) -> Option<&str> {
        self.redo_entries.last().map(|e| e.label.as_str())
    }

    /// Returns the number of entries currently stored on the undo stack.
    #[must_use]
    pub fn undo_len(&self) -> usize {
        self.undo_entries.len()
    }

    /// Returns the number of entries currently stored on the redo stack.
    #[must_use]
    pub fn redo_len(&self) -> usize {
        self.redo_entries.len()
    }

    /// Clears all undo and redo entries.
    pub fn clear(&mut self) {
        self.undo_entries.clear();
        self.redo_entries.clear();
    }
}

/// Central Studio engine state coordinating scenes, sources, transitions, audio,
/// undo history, events, persistence, and output flags.
#[derive(Debug)]
pub struct StudioEngine {
    /// Application-wide configuration shared across profiles and collections.
    pub global: GlobalConfig,
    /// Active profile configuration (video, audio, outputs, hotkeys, WebSocket).
    pub profile: ProfileConfig,
    /// Active scene collection containing scenes, sources, and transitions.
    pub collection: SceneCollection,
    /// Currently executing scene transition (automatic or manual T-bar), if any.
    pub active_transition: Option<ActiveTransition>,
    /// Bounded Undo/Redo history stack for scene collection edits.
    pub undo_stack: UndoStack,
    /// Thread-safe categorized event bus broadcasting [`EngineEvent`] notifications.
    pub events: EventBus,
    /// Latest aggregated performance and output telemetry snapshot.
    pub telemetry: TelemetrySnapshot,
    /// Whether live streaming output is currently active.
    pub streaming: bool,
    /// Whether local recording output is currently active.
    pub recording: bool,
    /// Whether local recording is currently paused.
    pub recording_paused: bool,
    /// Whether the replay buffer output is currently active.
    pub replay_buffer_active: bool,
    /// Whether the virtual camera output is currently active.
    pub virtual_cam_active: bool,
}

impl Default for StudioEngine {
    fn default() -> Self {
        Self::new_default()
    }
}

impl StudioEngine {
    /// Constructs a ready-to-use [`StudioEngine`] populated with a default `"Scene"`,
    /// all 7 built-in transitions (`Cut`, `Fade`, `Swipe`, `Slide`, `Fade to Color`,
    /// `Luma Wipe`, `Stinger`), and default profile/global settings.
    #[must_use]
    pub fn new_default() -> Self {
        let global = GlobalConfig::default();
        let profile = ProfileConfig::default();

        let default_scene = Scene::new("Scene");
        let default_scene_id = default_scene.id;

        let cut = TransitionRecord::new("cut_transition", "Cut", Some(0));
        let fade = TransitionRecord::new("fade_transition", "Fade", None);
        let swipe = TransitionRecord::new("swipe_transition", "Swipe", None);
        let slide = TransitionRecord::new("slide_transition", "Slide", None);
        let fade_color =
            TransitionRecord::new("fade_to_color_transition", "Fade to Color", None);
        let luma_wipe = TransitionRecord::new("wipe_transition", "Luma Wipe", None);
        let stinger = TransitionRecord::new("obs_stinger_transition", "Stinger", None);
        let fade_id = fade.id;

        let collection = SceneCollection {
            resolution: (profile.video.base_width, profile.video.base_height),
            scenes: vec![default_scene],
            sources: Vec::new(),
            transitions: vec![cut, fade, swipe, slide, fade_color, luma_wipe, stinger],
            current_scene: Some(default_scene_id),
            current_preview_scene: Some(default_scene_id),
            current_transition: Some(fade_id),
            transition_duration_ms: 300,
            ..SceneCollection::default()
        };

        let mut telemetry = TelemetrySnapshot::default();
        telemetry.target_fps = profile.video.fps();

        Self {
            global,
            profile,
            collection,
            active_transition: None,
            undo_stack: UndoStack::default(),
            events: EventBus::new(),
            telemetry,
            streaming: false,
            recording: false,
            recording_paused: false,
            replay_buffer_active: false,
            virtual_cam_active: false,
        }
    }

    // -------------------------------------------------------------------------
    // Scenes
    // -------------------------------------------------------------------------

    /// Creates a new scene with `name`, appends it to the collection, and returns its [`SceneId`].
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::InvalidArgument`] if `name` is blank, or
    /// [`RobsError::AlreadyExists`] if another scene already uses `name`.
    pub fn create_scene(&mut self, name: impl Into<String>) -> Result<SceneId> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(RobsError::InvalidArgument(
                "scene name cannot be empty".into(),
            ));
        }
        if self.collection.scenes.iter().any(|s| s.name == name) {
            return Err(RobsError::AlreadyExists(format!("scene '{name}'")));
        }

        self.push_undo(format!("Create Scene '{name}'"));

        let scene = Scene::new(name.clone());
        let id = scene.id;
        self.collection.scenes.push(scene);

        if self.collection.current_scene.is_none() {
            self.collection.current_scene = Some(id);
        }
        if self.collection.current_preview_scene.is_none() {
            self.collection.current_preview_scene = Some(id);
        }

        self.events.publish(EngineEvent::SceneCreated { id, name });
        Ok(id)
    }

    /// Removes the scene identified by `scene_id` from the collection.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `scene_id` does not exist, or
    /// [`RobsError::InvalidState`] if it is the last remaining scene in the collection.
    pub fn remove_scene(&mut self, scene_id: SceneId) -> Result<Scene> {
        let idx = self
            .collection
            .scenes
            .iter()
            .position(|s| s.id == scene_id)
            .ok_or_else(|| RobsError::NotFound(format!("scene '{scene_id}'")))?;

        if self.collection.scenes.len() <= 1 {
            return Err(RobsError::InvalidState(
                "cannot remove the last remaining scene".into(),
            ));
        }

        let scene_name = self.collection.scenes[idx].name.clone();
        self.push_undo(format!("Remove Scene '{scene_name}'"));

        let removed = self.collection.scenes.remove(idx);

        if let Some(active) = &self.active_transition {
            if active.from_scene == scene_id || active.to_scene == scene_id {
                self.active_transition = None;
            }
        }

        let fallback = self.collection.scenes.first().map(|s| (s.id, s.name.clone()));

        if self.collection.current_scene == Some(scene_id) {
            self.collection.current_scene = fallback.as_ref().map(|(id, _)| *id);
            if let Some((fb_id, fb_name)) = &fallback {
                self.events.publish(EngineEvent::CurrentProgramSceneChanged {
                    id: *fb_id,
                    name: fb_name.clone(),
                });
            }
        }

        if self.collection.current_preview_scene == Some(scene_id) {
            self.collection.current_preview_scene = fallback.as_ref().map(|(id, _)| *id);
            if let Some((fb_id, fb_name)) = &fallback {
                self.events.publish(EngineEvent::CurrentPreviewSceneChanged {
                    id: *fb_id,
                    name: fb_name.clone(),
                });
            }
        }

        self.events.publish(EngineEvent::SceneRemoved {
            id: removed.id,
            name: removed.name.clone(),
        });
        Ok(removed)
    }

    /// Renames the scene identified by `scene_id` to `new_name`.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::InvalidArgument`] if `new_name` is blank,
    /// [`RobsError::AlreadyExists`] if another scene already uses `new_name`, or
    /// [`RobsError::NotFound`] if `scene_id` does not exist.
    pub fn rename_scene(&mut self, scene_id: SceneId, new_name: impl Into<String>) -> Result<()> {
        let new_name = new_name.into();
        if new_name.trim().is_empty() {
            return Err(RobsError::InvalidArgument(
                "scene name cannot be empty".into(),
            ));
        }
        if self
            .collection
            .scenes
            .iter()
            .any(|s| s.id != scene_id && s.name == new_name)
        {
            return Err(RobsError::AlreadyExists(format!("scene '{new_name}'")));
        }

        let idx = self
            .collection
            .scenes
            .iter()
            .position(|s| s.id == scene_id)
            .ok_or_else(|| RobsError::NotFound(format!("scene '{scene_id}'")))?;

        let old_name = self.collection.scenes[idx].name.clone();
        if old_name == new_name {
            return Ok(());
        }

        self.push_undo(format!("Rename Scene '{old_name}'"));
        self.collection.scenes[idx].name = new_name.clone();

        self.events.publish(EngineEvent::SceneRenamed {
            id: scene_id,
            old_name,
            new_name,
        });
        Ok(())
    }

    /// Duplicates `scene_id` (cloning its items, transforms, and override settings) under
    /// `new_name` and returns the new [`SceneId`].
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::InvalidArgument`] if `new_name` is blank,
    /// [`RobsError::AlreadyExists`] if `new_name` is already taken, or
    /// [`RobsError::NotFound`] if `scene_id` does not exist.
    pub fn duplicate_scene(
        &mut self,
        scene_id: SceneId,
        new_name: impl Into<String>,
    ) -> Result<SceneId> {
        let new_name = new_name.into();
        if new_name.trim().is_empty() {
            return Err(RobsError::InvalidArgument(
                "scene name cannot be empty".into(),
            ));
        }
        if self.collection.scenes.iter().any(|s| s.name == new_name) {
            return Err(RobsError::AlreadyExists(format!("scene '{new_name}'")));
        }

        let idx = self
            .collection
            .scenes
            .iter()
            .position(|s| s.id == scene_id)
            .ok_or_else(|| RobsError::NotFound(format!("scene '{scene_id}'")))?;

        self.push_undo(format!("Duplicate Scene '{new_name}'"));

        let mut cloned = self.collection.scenes[idx].clone();
        let new_id = SceneId::new();
        cloned.id = new_id;
        cloned.name = new_name.clone();
        self.collection.scenes.insert(idx + 1, cloned);

        self.events.publish(EngineEvent::SceneCreated {
            id: new_id,
            name: new_name,
        });
        Ok(new_id)
    }

    /// Moves `scene_id` to `new_index` (clamped to valid bounds) in the scene list.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `scene_id` does not exist.
    pub fn reorder_scene(&mut self, scene_id: SceneId, new_index: usize) -> Result<()> {
        let old_index = self
            .collection
            .scenes
            .iter()
            .position(|s| s.id == scene_id)
            .ok_or_else(|| RobsError::NotFound(format!("scene '{scene_id}'")))?;

        let target = new_index.min(self.collection.scenes.len().saturating_sub(1));
        if old_index == target {
            return Ok(());
        }

        self.push_undo("Reorder Scene");
        let scene = self.collection.scenes.remove(old_index);
        self.collection.scenes.insert(target, scene);
        Ok(())
    }

    /// Switches the active live (Program) scene to `scene_id`, initiating a transition when
    /// transitioning from another scene with a non-zero duration.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `scene_id` does not exist.
    pub fn set_program_scene(&mut self, scene_id: SceneId) -> Result<()> {
        let target_scene = self
            .collection
            .scenes
            .iter()
            .find(|s| s.id == scene_id)
            .ok_or_else(|| RobsError::NotFound(format!("scene '{scene_id}'")))?;
        let target_name = target_scene.name.clone();
        let override_tr = target_scene.transition_override;

        let previous = self.collection.current_scene;
        if previous == Some(scene_id) {
            return Ok(());
        }

        let resolved_tr = self.resolve_transition(override_tr);
        self.collection.current_scene = Some(scene_id);
        if !self.global.ui.studio_mode {
            self.collection.current_preview_scene = Some(scene_id);
        }

        if let (Some(from_scene), Some((tr_id, duration_ms))) = (previous, resolved_tr) {
            self.events
                .publish(EngineEvent::TransitionStarted { id: tr_id });
            if duration_ms == 0 {
                self.active_transition = None;
                self.events
                    .publish(EngineEvent::TransitionEnded { id: tr_id });
            } else {
                self.active_transition = Some(ActiveTransition::new_auto(
                    tr_id,
                    from_scene,
                    scene_id,
                    duration_ms,
                ));
            }
        }

        self.events.publish(EngineEvent::CurrentProgramSceneChanged {
            id: scene_id,
            name: target_name,
        });
        Ok(())
    }

    /// Sets the Studio Mode Preview scene to `scene_id`.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `scene_id` does not exist.
    pub fn set_preview_scene(&mut self, scene_id: SceneId) -> Result<()> {
        let target_name = self
            .collection
            .scenes
            .iter()
            .find(|s| s.id == scene_id)
            .ok_or_else(|| RobsError::NotFound(format!("scene '{scene_id}'")))?
            .name
            .clone();

        if self.collection.current_preview_scene == Some(scene_id) {
            return Ok(());
        }

        self.collection.current_preview_scene = Some(scene_id);
        self.events.publish(EngineEvent::CurrentPreviewSceneChanged {
            id: scene_id,
            name: target_name,
        });
        Ok(())
    }

    /// Returns the scene ID currently targeted by editing operations (Preview scene in Studio
    /// Mode, or Program scene otherwise).
    #[must_use]
    pub fn active_edit_scene_id(&self) -> Option<SceneId> {
        if self.global.ui.studio_mode {
            self.collection
                .current_preview_scene
                .or(self.collection.current_scene)
        } else {
            self.collection.current_scene
        }
    }

    /// Returns a shared reference to the current Program scene.
    #[must_use]
    pub fn program_scene(&self) -> Option<&Scene> {
        let id = self.collection.current_scene?;
        self.collection.scenes.iter().find(|s| s.id == id)
    }

    /// Returns a mutable reference to the current Program scene.
    #[must_use]
    pub fn program_scene_mut(&mut self) -> Option<&mut Scene> {
        let id = self.collection.current_scene?;
        self.collection.scenes.iter_mut().find(|s| s.id == id)
    }

    /// Returns a shared reference to the current Preview scene.
    #[must_use]
    pub fn preview_scene(&self) -> Option<&Scene> {
        let id = self.collection.current_preview_scene?;
        self.collection.scenes.iter().find(|s| s.id == id)
    }

    /// Returns a mutable reference to the current Preview scene.
    #[must_use]
    pub fn preview_scene_mut(&mut self) -> Option<&mut Scene> {
        let id = self.collection.current_preview_scene?;
        self.collection.scenes.iter_mut().find(|s| s.id == id)
    }

    /// Looks up any scene in the collection by [`SceneId`].
    #[must_use]
    pub fn get_scene(&self, scene_id: SceneId) -> Option<&Scene> {
        self.collection.scenes.iter().find(|s| s.id == scene_id)
    }

    /// Looks up a mutable reference to any scene in the collection by [`SceneId`].
    #[must_use]
    pub fn get_scene_mut(&mut self, scene_id: SceneId) -> Option<&mut Scene> {
        self.collection.scenes.iter_mut().find(|s| s.id == scene_id)
    }

    // -------------------------------------------------------------------------
    // Studio Mode & Transitions
    // -------------------------------------------------------------------------

    /// Enables or disables Studio Mode (dual Preview/Program workflow).
    pub fn set_studio_mode(&mut self, enabled: bool) {
        if self.global.ui.studio_mode == enabled {
            return;
        }
        self.global.ui.studio_mode = enabled;
        if enabled {
            if self.collection.current_preview_scene.is_none() {
                self.collection.current_preview_scene = self.collection.current_scene;
            }
        } else if let Some(active) = &self.active_transition {
            if active.manual {
                let tr_id = active.transition_id;
                self.active_transition = None;
                self.events
                    .publish(EngineEvent::TransitionEnded { id: tr_id });
            }
        }
        self.events
            .publish(EngineEvent::StudioModeStateChanged { enabled });
    }

    /// Selects `transition_id` as the active default scene transition.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `transition_id` does not exist.
    pub fn set_current_transition(&mut self, transition_id: TransitionId) -> Result<()> {
        let name = self
            .collection
            .transitions
            .iter()
            .find(|t| t.id == transition_id)
            .ok_or_else(|| RobsError::NotFound(format!("transition '{transition_id}'")))?
            .name
            .clone();

        self.collection.current_transition = Some(transition_id);
        self.events.publish(EngineEvent::CurrentTransitionChanged {
            id: transition_id,
            name,
        });
        Ok(())
    }

    /// Updates the default scene transition duration in milliseconds.
    pub fn set_transition_duration(&mut self, duration_ms: u32) {
        self.collection.transition_duration_ms = duration_ms;
        self.events
            .publish(EngineEvent::CurrentTransitionDurationChanged { duration_ms });
    }

    /// Registers a new transition preset in the collection and returns its [`TransitionId`].
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::InvalidArgument`] if the transition name is blank, or
    /// [`RobsError::AlreadyExists`] if another transition already has the same name.
    pub fn add_transition(&mut self, transition: TransitionRecord) -> Result<TransitionId> {
        if transition.name.trim().is_empty() {
            return Err(RobsError::InvalidArgument(
                "transition name cannot be empty".into(),
            ));
        }
        if self
            .collection
            .transitions
            .iter()
            .any(|t| t.name == transition.name)
        {
            return Err(RobsError::AlreadyExists(format!(
                "transition '{}'",
                transition.name
            )));
        }

        let id = transition.id;
        self.push_undo(format!("Add Transition '{}'", transition.name));
        self.collection.transitions.push(transition);
        if self.collection.current_transition.is_none() {
            self.collection.current_transition = Some(id);
        }
        Ok(id)
    }

    /// Removes the transition preset identified by `transition_id`.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `transition_id` does not exist, or
    /// [`RobsError::InvalidState`] if it is the last remaining transition preset.
    pub fn remove_transition(&mut self, transition_id: TransitionId) -> Result<TransitionRecord> {
        let idx = self
            .collection
            .transitions
            .iter()
            .position(|t| t.id == transition_id)
            .ok_or_else(|| RobsError::NotFound(format!("transition '{transition_id}'")))?;

        if self.collection.transitions.len() <= 1 {
            return Err(RobsError::InvalidState(
                "cannot remove the last remaining transition".into(),
            ));
        }

        let name = self.collection.transitions[idx].name.clone();
        self.push_undo(format!("Remove Transition '{name}'"));

        let removed = self.collection.transitions.remove(idx);

        for scene in &mut self.collection.scenes {
            if let Some((override_id, _)) = scene.transition_override {
                if override_id == transition_id {
                    scene.transition_override = None;
                }
            }
        }

        if self.collection.current_transition == Some(transition_id) {
            if let Some(first) = self.collection.transitions.first() {
                let first_id = first.id;
                let first_name = first.name.clone();
                self.collection.current_transition = Some(first_id);
                self.events.publish(EngineEvent::CurrentTransitionChanged {
                    id: first_id,
                    name: first_name,
                });
            }
        }

        Ok(removed)
    }

    /// Triggers an automatic Studio Mode transition from the current Program scene to the
    /// current Preview scene.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::InvalidState`] if Program scene, Preview scene, or an active
    /// transition preset is missing.
    pub fn trigger_studio_transition(&mut self) -> Result<()> {
        let from_scene = self
            .collection
            .current_scene
            .ok_or_else(|| RobsError::InvalidState("no active program scene".into()))?;
        let to_scene = self
            .collection
            .current_preview_scene
            .ok_or_else(|| RobsError::InvalidState("no active preview scene".into()))?;

        let target = self
            .collection
            .scenes
            .iter()
            .find(|s| s.id == to_scene)
            .ok_or_else(|| RobsError::NotFound(format!("scene '{to_scene}'")))?;
        let target_name = target.name.clone();
        let override_tr = target.transition_override;

        let (tr_id, duration_ms) = self
            .resolve_transition(override_tr)
            .ok_or_else(|| RobsError::InvalidState("no transition available".into()))?;

        self.events
            .publish(EngineEvent::TransitionStarted { id: tr_id });

        self.collection.current_scene = Some(to_scene);

        if duration_ms == 0 || from_scene == to_scene {
            self.active_transition = None;
            self.events
                .publish(EngineEvent::TransitionEnded { id: tr_id });
        } else {
            self.active_transition = Some(ActiveTransition::new_auto(
                tr_id,
                from_scene,
                to_scene,
                duration_ms,
            ));
        }

        self.events.publish(EngineEvent::CurrentProgramSceneChanged {
            id: to_scene,
            name: target_name,
        });
        Ok(())
    }

    /// Moves the Studio Mode manual T-bar slider to `value` (clamped to `[0.01, 0.99]`),
    /// initiating a manual [`ActiveTransition`] from Program to Preview if one is not running.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::InvalidState`] if Program scene, Preview scene, or a transition
    /// preset is unavailable.
    pub fn set_tbar_position(&mut self, value: f32) -> Result<()> {
        if let Some(active) = &mut self.active_transition {
            if active.manual {
                active.tbar.set_target(value);
                return Ok(());
            }
        }

        let from_scene = self
            .collection
            .current_scene
            .ok_or_else(|| RobsError::InvalidState("no active program scene".into()))?;
        let to_scene = self
            .collection
            .current_preview_scene
            .ok_or_else(|| RobsError::InvalidState("no active preview scene".into()))?;

        let override_tr = self
            .collection
            .scenes
            .iter()
            .find(|s| s.id == to_scene)
            .and_then(|s| s.transition_override);

        let (tr_id, duration_ms) = self
            .resolve_transition(override_tr)
            .ok_or_else(|| RobsError::InvalidState("no transition available".into()))?;

        let mut transition = ActiveTransition::new_manual(tr_id, from_scene, to_scene, duration_ms);
        transition.tbar.set_target(value);
        self.active_transition = Some(transition);
        self.events
            .publish(EngineEvent::TransitionStarted { id: tr_id });
        Ok(())
    }

    /// Releases the Studio Mode manual T-bar, committing (`>= 0.90`), cancelling (`<= 0.10`),
    /// or holding the manual transition.
    ///
    /// Returns `None` if no manual T-bar transition is currently active.
    pub fn release_tbar(&mut self) -> Option<TBarReleaseOutcome> {
        let is_manual = self.active_transition.as_ref().is_some_and(|t| t.manual);
        if !is_manual {
            return None;
        }

        let outcome = self
            .active_transition
            .as_mut()
            .expect("manual transition checked")
            .tbar
            .release();

        match outcome {
            TBarReleaseOutcome::Commit => {
                if let Some(active) = self.active_transition.take() {
                    self.collection.current_scene = Some(active.to_scene);
                    if let Some(scene_name) = self
                        .collection
                        .scenes
                        .iter()
                        .find(|s| s.id == active.to_scene)
                        .map(|s| s.name.clone())
                    {
                        self.events.publish(EngineEvent::CurrentProgramSceneChanged {
                            id: active.to_scene,
                            name: scene_name,
                        });
                    }
                    self.events.publish(EngineEvent::TransitionEnded {
                        id: active.transition_id,
                    });
                }
            }
            TBarReleaseOutcome::Cancel => {
                if let Some(active) = self.active_transition.take() {
                    self.events.publish(EngineEvent::TransitionEnded {
                        id: active.transition_id,
                    });
                }
            }
            TBarReleaseOutcome::Hold => {}
        }

        Some(outcome)
    }

    /// Advances the active transition (automatic or manual T-bar torque smoothing) by `dt_sec`
    /// seconds. Returns `true` if a transition finished on this tick.
    pub fn tick_transition(&mut self, dt_sec: f32) -> bool {
        let finished = match &mut self.active_transition {
            Some(active) => active.tick(dt_sec),
            None => return false,
        };
        if finished {
            if let Some(done) = self.active_transition.take() {
                self.events.publish(EngineEvent::TransitionEnded {
                    id: done.transition_id,
                });
            }
            true
        } else {
            false
        }
    }

    /// Resolves `(transition_id, effective_duration_ms)` respecting scene overrides and fixed
    /// transition durations.
    fn resolve_transition(
        &self,
        override_tr: Option<(TransitionId, u32)>,
    ) -> Option<(TransitionId, u32)> {
        let (tr_id, base_duration) = match override_tr {
            Some((id, dur)) if self.collection.transitions.iter().any(|t| t.id == id) => {
                (id, dur)
            }
            _ => {
                let id = self
                    .collection
                    .current_transition
                    .or_else(|| self.collection.transitions.first().map(|t| t.id))?;
                (id, self.collection.transition_duration_ms)
            }
        };

        let record = self.collection.transitions.iter().find(|t| t.id == tr_id)?;
        let effective_duration = record.fixed_duration_ms.unwrap_or(base_duration);
        Some((tr_id, effective_duration))
    }

    // -------------------------------------------------------------------------
    // Sources & Scene Items
    // -------------------------------------------------------------------------

    /// Creates a new source in the collection and returns its [`SourceId`].
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::InvalidArgument`] if `name` or `type_id` is blank, or
    /// [`RobsError::AlreadyExists`] if another source already uses `name`.
    pub fn create_source(
        &mut self,
        type_id: impl Into<String>,
        name: impl Into<String>,
        kind: SourceKind,
        caps: SourceCaps,
    ) -> Result<SourceId> {
        let type_id = type_id.into();
        let name = name.into();
        if type_id.trim().is_empty() {
            return Err(RobsError::InvalidArgument(
                "source type_id cannot be empty".into(),
            ));
        }
        if name.trim().is_empty() {
            return Err(RobsError::InvalidArgument(
                "source name cannot be empty".into(),
            ));
        }
        if self.collection.sources.iter().any(|s| s.name == name) {
            return Err(RobsError::AlreadyExists(format!("source '{name}'")));
        }

        self.push_undo(format!("Create Source '{name}'"));

        let record = SourceRecord::new(type_id.clone(), name.clone(), kind, caps);
        let id = record.id;
        self.collection.sources.push(record);

        self.events.publish(EngineEvent::InputCreated {
            id,
            name,
            kind: type_id,
        });
        Ok(id)
    }

    /// Removes `source_id` from the collection along with all scene items referencing it.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `source_id` does not exist.
    pub fn remove_source(&mut self, source_id: SourceId) -> Result<SourceRecord> {
        let idx = self
            .collection
            .sources
            .iter()
            .position(|s| s.id == source_id)
            .ok_or_else(|| RobsError::NotFound(format!("source '{source_id}'")))?;

        let source_name = self.collection.sources[idx].name.clone();
        self.push_undo(format!("Remove Source '{source_name}'"));

        let mut removed_items = Vec::new();
        for scene in &mut self.collection.scenes {
            let scene_id = scene.id;
            for item in &mut scene.items {
                if let Some(children) = &mut item.group_children {
                    children.retain(|child| child.source_id != source_id);
                }
            }
            scene.items.retain(|item| {
                if item.source_id == source_id {
                    removed_items.push((scene_id, item.id));
                    false
                } else {
                    true
                }
            });
        }

        let removed = self.collection.sources.remove(idx);

        for (scene_id, item_id) in removed_items {
            self.events
                .publish(EngineEvent::SceneItemRemoved { scene_id, item_id });
        }
        self.events.publish(EngineEvent::InputRemoved {
            id: removed.id,
            name: removed.name.clone(),
        });
        Ok(removed)
    }

    /// Renames `source_id` to `new_name` and updates matching scene item display names.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::InvalidArgument`] if `new_name` is blank,
    /// [`RobsError::AlreadyExists`] if another source already uses `new_name`, or
    /// [`RobsError::NotFound`] if `source_id` does not exist.
    pub fn rename_source(
        &mut self,
        source_id: SourceId,
        new_name: impl Into<String>,
    ) -> Result<()> {
        let new_name = new_name.into();
        if new_name.trim().is_empty() {
            return Err(RobsError::InvalidArgument(
                "source name cannot be empty".into(),
            ));
        }
        if self
            .collection
            .sources
            .iter()
            .any(|s| s.id != source_id && s.name == new_name)
        {
            return Err(RobsError::AlreadyExists(format!("source '{new_name}'")));
        }

        let idx = self
            .collection
            .sources
            .iter()
            .position(|s| s.id == source_id)
            .ok_or_else(|| RobsError::NotFound(format!("source '{source_id}'")))?;

        let old_name = self.collection.sources[idx].name.clone();
        if old_name == new_name {
            return Ok(());
        }

        self.push_undo(format!("Rename Source '{old_name}'"));
        self.collection.sources[idx].name = new_name.clone();

        for scene in &mut self.collection.scenes {
            for item in &mut scene.items {
                if item.source_id == source_id && item.name == old_name {
                    item.name = new_name.clone();
                }
                if let Some(children) = &mut item.group_children {
                    for child in children {
                        if child.source_id == source_id && child.name == old_name {
                            child.name = new_name.clone();
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Adds a scene item referencing `source_id` to `scene_id` and returns its [`SceneItemId`].
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if either `scene_id` or `source_id` does not exist.
    pub fn add_source_to_scene(
        &mut self,
        scene_id: SceneId,
        source_id: SourceId,
    ) -> Result<SceneItemId> {
        let source_name = self
            .collection
            .sources
            .iter()
            .find(|s| s.id == source_id)
            .ok_or_else(|| RobsError::NotFound(format!("source '{source_id}'")))?
            .name
            .clone();

        let scene_idx = self
            .collection
            .scenes
            .iter()
            .position(|s| s.id == scene_id)
            .ok_or_else(|| RobsError::NotFound(format!("scene '{scene_id}'")))?;

        self.push_undo(format!("Add '{source_name}' to Scene"));
        let item_id = self.collection.scenes[scene_idx].add_item(source_id, source_name);

        self.events.publish(EngineEvent::SceneItemCreated {
            scene_id,
            item_id,
            source_id,
        });
        Ok(item_id)
    }

    /// Removes `item_id` from `scene_id` and returns the removed [`SceneItem`].
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `scene_id` or `item_id` does not exist.
    pub fn remove_scene_item(
        &mut self,
        scene_id: SceneId,
        item_id: SceneItemId,
    ) -> Result<SceneItem> {
        let scene_idx = self
            .collection
            .scenes
            .iter()
            .position(|s| s.id == scene_id)
            .ok_or_else(|| RobsError::NotFound(format!("scene '{scene_id}'")))?;

        if self.collection.scenes[scene_idx].get_item(item_id).is_none() {
            return Err(RobsError::NotFound(format!("scene item '{item_id}'")));
        }

        self.push_undo("Remove Scene Item");
        let removed = self.collection.scenes[scene_idx]
            .remove_item(item_id)
            .ok_or_else(|| RobsError::NotFound(format!("scene item '{item_id}'")))?;

        self.events
            .publish(EngineEvent::SceneItemRemoved { scene_id, item_id });
        Ok(removed)
    }

    /// Sets the visibility flag on `item_id` within `scene_id`.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `scene_id` or `item_id` does not exist.
    pub fn set_item_visible(
        &mut self,
        scene_id: SceneId,
        item_id: SceneItemId,
        visible: bool,
    ) -> Result<()> {
        let scene_idx = self
            .collection
            .scenes
            .iter()
            .position(|s| s.id == scene_id)
            .ok_or_else(|| RobsError::NotFound(format!("scene '{scene_id}'")))?;

        let current = self.collection.scenes[scene_idx]
            .get_item(item_id)
            .ok_or_else(|| RobsError::NotFound(format!("scene item '{item_id}'")))?
            .visible;
        if current == visible {
            return Ok(());
        }

        self.push_undo("Toggle Item Visibility");
        if let Some(item) = self.collection.scenes[scene_idx].get_item_mut(item_id) {
            item.visible = visible;
        }
        self.events.publish(EngineEvent::SceneItemEnableStateChanged {
            scene_id,
            item_id,
            visible,
        });
        Ok(())
    }

    /// Sets the edit-lock flag on `item_id` within `scene_id`.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `scene_id` or `item_id` does not exist.
    pub fn set_item_locked(
        &mut self,
        scene_id: SceneId,
        item_id: SceneItemId,
        locked: bool,
    ) -> Result<()> {
        let scene_idx = self
            .collection
            .scenes
            .iter()
            .position(|s| s.id == scene_id)
            .ok_or_else(|| RobsError::NotFound(format!("scene '{scene_id}'")))?;

        let current = self.collection.scenes[scene_idx]
            .get_item(item_id)
            .ok_or_else(|| RobsError::NotFound(format!("scene item '{item_id}'")))?
            .locked;
        if current == locked {
            return Ok(());
        }

        self.push_undo("Toggle Item Lock");
        if let Some(item) = self.collection.scenes[scene_idx].get_item_mut(item_id) {
            item.locked = locked;
        }
        self.events.publish(EngineEvent::SceneItemLockStateChanged {
            scene_id,
            item_id,
            locked,
        });
        Ok(())
    }

    /// Replaces the 2D transform of `item_id` within `scene_id`.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `scene_id` or `item_id` does not exist.
    pub fn set_item_transform(
        &mut self,
        scene_id: SceneId,
        item_id: SceneItemId,
        transform: Transform2D,
    ) -> Result<()> {
        let scene_idx = self
            .collection
            .scenes
            .iter()
            .position(|s| s.id == scene_id)
            .ok_or_else(|| RobsError::NotFound(format!("scene '{scene_id}'")))?;

        if self.collection.scenes[scene_idx].get_item(item_id).is_none() {
            return Err(RobsError::NotFound(format!("scene item '{item_id}'")));
        }

        self.push_undo("Transform Scene Item");
        if let Some(item) = self.collection.scenes[scene_idx].get_item_mut(item_id) {
            item.transform = transform;
        }
        self.events
            .publish(EngineEvent::SceneItemTransformChanged { scene_id, item_id });
        Ok(())
    }

    /// Moves `item_id` within `scene_id`'s z-order according to `movement`.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `scene_id` or `item_id` does not exist.
    pub fn reorder_scene_item(
        &mut self,
        scene_id: SceneId,
        item_id: SceneItemId,
        movement: OrderMove,
    ) -> Result<()> {
        let scene_idx = self
            .collection
            .scenes
            .iter()
            .position(|s| s.id == scene_id)
            .ok_or_else(|| RobsError::NotFound(format!("scene '{scene_id}'")))?;

        if self.collection.scenes[scene_idx].get_item(item_id).is_none() {
            return Err(RobsError::NotFound(format!("scene item '{item_id}'")));
        }

        self.push_undo("Reorder Scene Item");
        self.collection.scenes[scene_idx].reorder_item(item_id, movement);
        self.events
            .publish(EngineEvent::SceneItemListReindexed { scene_id });
        Ok(())
    }

    /// Returns a shared reference to the [`SourceRecord`] identified by `source_id`.
    #[must_use]
    pub fn get_source(&self, source_id: SourceId) -> Option<&SourceRecord> {
        self.collection.sources.iter().find(|s| s.id == source_id)
    }

    /// Returns a mutable reference to the [`SourceRecord`] identified by `source_id`.
    #[must_use]
    pub fn get_source_mut(&mut self, source_id: SourceId) -> Option<&mut SourceRecord> {
        self.collection
            .sources
            .iter_mut()
            .find(|s| s.id == source_id)
    }

    // -------------------------------------------------------------------------
    // Filters
    // -------------------------------------------------------------------------

    /// Attaches `filter` to `source_id` and returns its [`FilterId`].
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::InvalidArgument`] if the filter name is blank, or
    /// [`RobsError::NotFound`] if `source_id` does not exist.
    pub fn add_filter(&mut self, source_id: SourceId, filter: FilterRecord) -> Result<FilterId> {
        if filter.name.trim().is_empty() {
            return Err(RobsError::InvalidArgument(
                "filter name cannot be empty".into(),
            ));
        }

        let src_idx = self
            .collection
            .sources
            .iter()
            .position(|s| s.id == source_id)
            .ok_or_else(|| RobsError::NotFound(format!("source '{source_id}'")))?;

        let filter_id = filter.id;
        let filter_name = filter.name.clone();
        self.push_undo(format!("Add Filter '{filter_name}'"));
        self.collection.sources[src_idx].add_filter(filter);

        self.events.publish(EngineEvent::SourceFilterCreated {
            source_id,
            filter_id,
            name: filter_name,
        });
        Ok(filter_id)
    }

    /// Removes `filter_id` from `source_id` and returns the removed [`FilterRecord`].
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `source_id` or `filter_id` does not exist.
    pub fn remove_filter(
        &mut self,
        source_id: SourceId,
        filter_id: FilterId,
    ) -> Result<FilterRecord> {
        let src_idx = self
            .collection
            .sources
            .iter()
            .position(|s| s.id == source_id)
            .ok_or_else(|| RobsError::NotFound(format!("source '{source_id}'")))?;

        if self.collection.sources[src_idx]
            .get_filter(filter_id)
            .is_none()
        {
            return Err(RobsError::NotFound(format!("filter '{filter_id}'")));
        }

        self.push_undo("Remove Filter");
        let removed = self.collection.sources[src_idx]
            .remove_filter(filter_id)
            .ok_or_else(|| RobsError::NotFound(format!("filter '{filter_id}'")))?;

        self.events.publish(EngineEvent::SourceFilterRemoved {
            source_id,
            filter_id,
        });
        Ok(removed)
    }

    /// Enables or disables `filter_id` on `source_id`.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `source_id` or `filter_id` does not exist.
    pub fn set_filter_enabled(
        &mut self,
        source_id: SourceId,
        filter_id: FilterId,
        enabled: bool,
    ) -> Result<()> {
        let src_idx = self
            .collection
            .sources
            .iter()
            .position(|s| s.id == source_id)
            .ok_or_else(|| RobsError::NotFound(format!("source '{source_id}'")))?;

        let current = self.collection.sources[src_idx]
            .get_filter(filter_id)
            .ok_or_else(|| RobsError::NotFound(format!("filter '{filter_id}'")))?
            .enabled;
        if current == enabled {
            return Ok(());
        }

        self.push_undo("Toggle Filter");
        if let Some(filter) = self.collection.sources[src_idx].get_filter_mut(filter_id) {
            filter.enabled = enabled;
        }
        self.events
            .publish(EngineEvent::SourceFilterEnableStateChanged {
                source_id,
                filter_id,
                enabled,
            });
        Ok(())
    }

    /// Moves `filter_id` to `new_index` (clamped to valid bounds) on `source_id`.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `source_id` or `filter_id` does not exist.
    pub fn reorder_filter(
        &mut self,
        source_id: SourceId,
        filter_id: FilterId,
        new_index: usize,
    ) -> Result<()> {
        let src_idx = self
            .collection
            .sources
            .iter()
            .position(|s| s.id == source_id)
            .ok_or_else(|| RobsError::NotFound(format!("source '{source_id}'")))?;

        if self.collection.sources[src_idx]
            .get_filter(filter_id)
            .is_none()
        {
            return Err(RobsError::NotFound(format!("filter '{filter_id}'")));
        }

        self.push_undo("Reorder Filter");
        self.collection.sources[src_idx].reorder_filter(filter_id, new_index);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Audio Controls
    // -------------------------------------------------------------------------

    /// Sets the linear audio volume multiplier on `source_id`.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::InvalidArgument`] if `volume_mul` is negative or non-finite, or
    /// [`RobsError::NotFound`] if `source_id` does not exist.
    pub fn set_source_volume(&mut self, source_id: SourceId, volume_mul: f32) -> Result<()> {
        if !volume_mul.is_finite() || volume_mul < 0.0 {
            return Err(RobsError::InvalidArgument(format!(
                "volume multiplier must be finite and non-negative, got {volume_mul}"
            )));
        }

        let source = self
            .get_source_mut(source_id)
            .ok_or_else(|| RobsError::NotFound(format!("source '{source_id}'")))?;
        source.audio.volume = volume_mul;
        let volume_db = source.volume_db();

        self.events.publish(EngineEvent::InputVolumeChanged {
            id: source_id,
            volume_mul,
            volume_db,
        });
        Ok(())
    }

    /// Sets the audio mute state on `source_id`.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `source_id` does not exist.
    pub fn set_source_muted(&mut self, source_id: SourceId, muted: bool) -> Result<()> {
        let source = self
            .get_source_mut(source_id)
            .ok_or_else(|| RobsError::NotFound(format!("source '{source_id}'")))?;
        source.audio.muted = muted;

        self.events.publish(EngineEvent::InputMuteStateChanged {
            id: source_id,
            muted,
        });
        Ok(())
    }

    /// Sets the stereo audio balance on `source_id`, clamping to `[0.0, 1.0]`.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::InvalidArgument`] if `balance` is non-finite, or
    /// [`RobsError::NotFound`] if `source_id` does not exist.
    pub fn set_source_balance(&mut self, source_id: SourceId, balance: f32) -> Result<()> {
        if !balance.is_finite() {
            return Err(RobsError::InvalidArgument(format!(
                "audio balance must be finite, got {balance}"
            )));
        }
        let clamped = balance.clamp(0.0, 1.0);
        let source = self
            .get_source_mut(source_id)
            .ok_or_else(|| RobsError::NotFound(format!("source '{source_id}'")))?;
        source.audio.balance = clamped;

        self.events.publish(EngineEvent::InputAudioBalanceChanged {
            id: source_id,
            balance: clamped,
        });
        Ok(())
    }

    /// Enables or disables mono downmixing on `source_id`.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `source_id` does not exist.
    pub fn set_source_force_mono(&mut self, source_id: SourceId, force_mono: bool) -> Result<()> {
        let source = self
            .get_source_mut(source_id)
            .ok_or_else(|| RobsError::NotFound(format!("source '{source_id}'")))?;
        source.audio.force_mono = force_mono;
        Ok(())
    }

    /// Sets the audio synchronization offset in milliseconds on `source_id`.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `source_id` does not exist.
    pub fn set_source_sync_offset(
        &mut self,
        source_id: SourceId,
        sync_offset_ms: i64,
    ) -> Result<()> {
        let source = self
            .get_source_mut(source_id)
            .ok_or_else(|| RobsError::NotFound(format!("source '{source_id}'")))?;
        source.audio.sync_offset_ms = sync_offset_ms;

        self.events
            .publish(EngineEvent::InputAudioSyncOffsetChanged {
                id: source_id,
                sync_offset_ms,
            });
        Ok(())
    }

    /// Sets the audio monitoring mode on `source_id`.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `source_id` does not exist.
    pub fn set_source_monitoring(
        &mut self,
        source_id: SourceId,
        monitoring: MonitoringType,
    ) -> Result<()> {
        let source = self
            .get_source_mut(source_id)
            .ok_or_else(|| RobsError::NotFound(format!("source '{source_id}'")))?;
        source.audio.monitoring = monitoring;

        self.events
            .publish(EngineEvent::InputAudioMonitorTypeChanged {
                id: source_id,
                monitoring,
            });
        Ok(())
    }

    /// Sets the 6-bit output mixer track mask (`bits 0..6`) on `source_id`.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::NotFound`] if `source_id` does not exist.
    pub fn set_source_mixers(&mut self, source_id: SourceId, mixers_mask: u8) -> Result<()> {
        let masked = mixers_mask & 0b0011_1111;
        let source = self
            .get_source_mut(source_id)
            .ok_or_else(|| RobsError::NotFound(format!("source '{source_id}'")))?;
        source.audio.mixers_mask = masked;

        self.events.publish(EngineEvent::InputAudioTracksChanged {
            id: source_id,
            tracks_mask: masked,
        });
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Undo / Redo
    // -------------------------------------------------------------------------

    /// Captures the current scene collection state onto the [`UndoStack`] with `label`.
    pub fn push_undo(&mut self, label: impl Into<String>) {
        let snap = UndoSnapshot::from_collection(&self.collection);
        self.undo_stack.push(label, snap);
    }

    /// Reverts the most recent undoable action, returning its label if one was applied.
    pub fn undo(&mut self) -> Option<String> {
        let current = UndoSnapshot::from_collection(&self.collection);
        let (label, prev) = self.undo_stack.undo(current)?;
        prev.apply_to_collection(&mut self.collection);
        self.active_transition = None;
        Some(label)
    }

    /// Reapplies the most recently undone action, returning its label if one was applied.
    pub fn redo(&mut self) -> Option<String> {
        let current = UndoSnapshot::from_collection(&self.collection);
        let (label, next) = self.undo_stack.redo(current)?;
        next.apply_to_collection(&mut self.collection);
        self.active_transition = None;
        Some(label)
    }

    // -------------------------------------------------------------------------
    // Persistence
    // -------------------------------------------------------------------------

    /// Saves the active [`SceneCollection`] atomically as JSON to `path`.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization or atomic filesystem writes fail.
    pub fn save_collection(&self, path: impl AsRef<Path>) -> Result<()> {
        save_json_atomic(path, &self.collection)
    }

    /// Loads a [`SceneCollection`] from JSON at `path`, replacing the active collection,
    /// resetting undo history, and publishing [`EngineEvent::SceneCollectionChanged`].
    ///
    /// # Errors
    ///
    /// Returns an error if reading or deserializing the JSON file fails.
    pub fn load_collection(&mut self, path: impl AsRef<Path>) -> Result<()> {
        let loaded: SceneCollection = load_json(path)?;
        let name = loaded.name.clone();
        self.collection = loaded;
        self.global.active_collection = name.clone();
        self.active_transition = None;
        self.undo_stack.clear();
        self.events
            .publish(EngineEvent::SceneCollectionChanged { name });
        Ok(())
    }

    /// Saves the active [`ProfileConfig`] atomically as TOML to `path`.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization or atomic filesystem writes fail.
    pub fn save_profile(&self, path: impl AsRef<Path>) -> Result<()> {
        save_toml_atomic(path, &self.profile)
    }

    /// Loads a [`ProfileConfig`] from TOML at `path`, replacing the active profile,
    /// refreshing telemetry target FPS, and publishing [`EngineEvent::ProfileChanged`].
    ///
    /// # Errors
    ///
    /// Returns an error if reading or deserializing the TOML file fails.
    pub fn load_profile(&mut self, path: impl AsRef<Path>) -> Result<()> {
        let loaded: ProfileConfig = load_toml(path)?;
        let name = loaded.name.clone();
        self.telemetry.target_fps = loaded.video.fps();
        self.profile = loaded;
        self.global.active_profile = name.clone();
        self.events.publish(EngineEvent::ProfileChanged { name });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use uuid::Uuid;

    use super::*;
    use crate::events::EventSubscription;

    #[test]
    fn default_engine_initializes_scene_and_builtin_transitions() {
        let engine = StudioEngine::new_default();
        assert_eq!(engine.collection.scenes.len(), 1);
        assert_eq!(engine.collection.scenes[0].name, "Scene");
        assert_eq!(engine.collection.transitions.len(), 7);
        assert!(engine.program_scene().is_some());
        assert!(engine.preview_scene().is_some());
        assert_eq!(engine.collection.transition_duration_ms, 300);
        assert!((engine.telemetry.target_fps - 60.0).abs() < 1e-6);

        let names: Vec<&str> = engine
            .collection
            .transitions
            .iter()
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "Cut",
                "Fade",
                "Swipe",
                "Slide",
                "Fade to Color",
                "Luma Wipe",
                "Stinger"
            ]
        );
    }

    #[test]
    fn scene_crud_events_and_undo_redo() {
        let mut engine = StudioEngine::new_default();
        let (_sub, rx) = engine.events.subscribe(EventSubscription::ALL_STANDARD);

        let initial_scene = engine.collection.scenes[0].id;
        let gameplay_id = engine.create_scene("Gameplay").expect("create Gameplay");
        assert_eq!(engine.collection.scenes.len(), 2);
        assert!(engine.undo_stack.can_undo());

        // Duplicate name rejected.
        assert!(matches!(
            engine.create_scene("Gameplay"),
            Err(RobsError::AlreadyExists(_))
        ));

        // Rename and duplicate.
        engine
            .rename_scene(gameplay_id, "Game Capture")
            .expect("rename");
        assert_eq!(
            engine.get_scene(gameplay_id).unwrap().name,
            "Game Capture"
        );

        let dup_id = engine
            .duplicate_scene(gameplay_id, "Game Capture Copy")
            .expect("duplicate");
        assert_eq!(engine.collection.scenes.len(), 3);

        // Reorder and remove.
        engine.reorder_scene(dup_id, 0).expect("reorder");
        assert_eq!(engine.collection.scenes[0].id, dup_id);

        engine.remove_scene(dup_id).expect("remove dup");
        assert_eq!(engine.collection.scenes.len(), 2);

        // Undo restores removed scene, redo removes it again.
        assert!(engine.undo().is_some());
        assert_eq!(engine.collection.scenes.len(), 3);
        assert!(engine.undo_stack.can_redo());

        assert!(engine.redo().is_some());
        assert_eq!(engine.collection.scenes.len(), 2);

        // Cannot remove the last remaining scene.
        engine.remove_scene(gameplay_id).expect("remove gameplay");
        assert!(matches!(
            engine.remove_scene(initial_scene),
            Err(RobsError::InvalidState(_))
        ));

        // Verify events were emitted.
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert!(events
            .iter()
            .any(|e| matches!(e, EngineEvent::SceneCreated { name, .. } if name == "Gameplay")));
        assert!(events
            .iter()
            .any(|e| matches!(e, EngineEvent::SceneRenamed { new_name, .. } if new_name == "Game Capture")));
        assert!(events
            .iter()
            .any(|e| matches!(e, EngineEvent::SceneRemoved { .. })));
    }

    #[test]
    fn studio_mode_tbar_commit_and_cancel_workflow() {
        let mut engine = StudioEngine::new_default();
        let scene_a = engine.collection.scenes[0].id;
        let scene_b = engine.create_scene("Scene B").expect("create Scene B");

        engine.set_studio_mode(true);
        assert!(engine.global.ui.studio_mode);
        engine.set_preview_scene(scene_b).expect("set preview");
        assert_eq!(engine.active_edit_scene_id(), Some(scene_b));
        assert_eq!(engine.collection.current_scene, Some(scene_a));

        // Drag T-bar to middle -> hold on release.
        engine.set_tbar_position(0.50).expect("tbar mid");
        assert!(engine.active_transition.is_some());
        assert!(!engine.tick_transition(0.05));
        assert_eq!(engine.release_tbar(), Some(TBarReleaseOutcome::Hold));
        assert_eq!(engine.collection.current_scene, Some(scene_a));

        // Drag below 0.10 -> cancel on release.
        engine.set_tbar_position(0.05).expect("tbar low");
        assert_eq!(engine.release_tbar(), Some(TBarReleaseOutcome::Cancel));
        assert!(engine.active_transition.is_none());
        assert_eq!(engine.collection.current_scene, Some(scene_a));

        // Drag above 0.90 -> commit on release.
        engine.set_tbar_position(0.95).expect("tbar high");
        assert_eq!(engine.release_tbar(), Some(TBarReleaseOutcome::Commit));
        assert!(engine.active_transition.is_none());
        assert_eq!(engine.collection.current_scene, Some(scene_b));
    }

    #[test]
    fn sources_items_filters_audio_and_persistence_roundtrip() {
        let mut engine = StudioEngine::new_default();
        let scene_id = engine.collection.scenes[0].id;

        let src_id = engine
            .create_source(
                "wasapi_input_capture",
                "Microphone",
                SourceKind::Input,
                SourceCaps::AUDIO,
            )
            .expect("create mic");

        let item_id = engine
            .add_source_to_scene(scene_id, src_id)
            .expect("add to scene");
        engine
            .set_item_visible(scene_id, item_id, false)
            .expect("hide");
        engine
            .set_item_locked(scene_id, item_id, true)
            .expect("lock");

        let filter_id = engine
            .add_filter(src_id, FilterRecord::new("gain_filter", "Gain", true))
            .expect("add filter");
        engine
            .set_filter_enabled(src_id, filter_id, false)
            .expect("disable filter");

        engine.set_source_volume(src_id, 0.5).expect("vol");
        engine.set_source_muted(src_id, true).expect("mute");
        engine.set_source_balance(src_id, 0.25).expect("balance");
        engine.set_source_force_mono(src_id, true).expect("mono");
        engine.set_source_sync_offset(src_id, -50).expect("sync");
        engine
            .set_source_monitoring(src_id, MonitoringType::MonitorAndOutput)
            .expect("monitor");
        engine.set_source_mixers(src_id, 0b0000_0101).expect("mixers");

        let src = engine.get_source(src_id).unwrap();
        assert_eq!(src.audio.volume, 0.5);
        assert!(src.audio.muted);
        assert_eq!(src.audio.balance, 0.25);
        assert!(src.audio.force_mono);
        assert_eq!(src.audio.sync_offset_ms, -50);
        assert_eq!(src.audio.monitoring, MonitoringType::MonitorAndOutput);
        assert_eq!(src.audio.mixers_mask, 0b0000_0101);

        // Save & reload collection and profile via temp directory.
        let dir = std::env::temp_dir().join(format!("robs_engine_{}", Uuid::new_v4()));
        let col_path = dir.join("collection.json");
        let prof_path = dir.join("profile.toml");

        engine.save_collection(&col_path).expect("save collection");
        engine.save_profile(&prof_path).expect("save profile");

        let mut engine2 = StudioEngine::new_default();
        engine2
            .load_collection(&col_path)
            .expect("load collection");
        engine2.load_profile(&prof_path).expect("load profile");

        assert_eq!(engine2.collection, engine.collection);
        assert_eq!(engine2.profile, engine.profile);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_stack_respects_max_depth() {
        let mut stack = UndoStack::new(2);
        let snap = UndoSnapshot::from_collection(&SceneCollection::default());
        stack.push("one", snap.clone());
        stack.push("two", snap.clone());
        stack.push("three", snap.clone());

        assert_eq!(stack.undo_len(), 2);
        assert_eq!(stack.undo_label(), Some("three"));
        let (l1, _) = stack.undo(snap.clone()).unwrap();
        assert_eq!(l1, "three");
        let (l2, _) = stack.undo(snap.clone()).unwrap();
        assert_eq!(l2, "two");
        assert!(stack.undo(snap).is_none());
    }
}
