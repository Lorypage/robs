//! Global and Studio hotkey definitions, conflict detection, and lookup registry.
//!
//! [`HotkeyRegistry`] maps platform-independent [`KeyCombination`] chords to
//! [`HotkeyAction`] Studio commands, supports multiple bindings per action,
//! detects conflicting key chords across actions, and persists cleanly via `serde`.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ids::{SceneId, SceneItemId, SourceId, TransitionId};

/// Modifier keys held simultaneously with a primary key in a [`KeyCombination`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyModifiers {
    /// Shift modifier key.
    pub shift: bool,
    /// Control modifier key.
    pub ctrl: bool,
    /// Alt / Option modifier key.
    pub alt: bool,
    /// Meta / Command / Windows modifier key.
    pub meta: bool,
}

impl KeyModifiers {
    /// Modifier mask with no modifier keys pressed.
    pub const NONE: Self = Self {
        shift: false,
        ctrl: false,
        alt: false,
        meta: false,
    };

    /// Returns `true` if no modifier keys are active.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        !(self.shift || self.ctrl || self.alt || self.meta)
    }
}

/// A keyboard chord composed of a key identifier and modifier flags.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyCombination {
    /// Key identifier (for example `"F1"`, `"Space"`, `"A"`, `"Numpad0"`).
    pub key: String,
    /// Active modifier keys.
    pub modifiers: KeyModifiers,
}

impl KeyCombination {
    /// Creates a new [`KeyCombination`] with the given key name and modifiers.
    #[must_use]
    pub fn new(key: impl Into<String>, modifiers: KeyModifiers) -> Self {
        Self {
            key: key.into(),
            modifiers,
        }
    }

    /// Creates a [`KeyCombination`] with no modifiers pressed.
    #[must_use]
    pub fn key_only(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            modifiers: KeyModifiers::NONE,
        }
    }

    /// Returns `true` if `self` and `other` represent the same key chord,
    /// comparing key names ASCII case-insensitively and requiring identical modifiers.
    #[must_use]
    pub fn matches(&self, other: &Self) -> bool {
        self.modifiers == other.modifiers && self.key.eq_ignore_ascii_case(&other.key)
    }

    /// Returns a canonicalized copy with an uppercase key identifier for map keys.
    #[must_use]
    pub fn canonical(&self) -> Self {
        Self {
            key: self.key.to_ascii_uppercase(),
            modifiers: self.modifiers,
        }
    }
}

impl fmt::Display for KeyCombination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts: Vec<&str> = Vec::with_capacity(5);
        if self.modifiers.ctrl {
            parts.push("Ctrl");
        }
        if self.modifiers.alt {
            parts.push("Alt");
        }
        if self.modifiers.shift {
            parts.push("Shift");
        }
        if self.modifiers.meta {
            parts.push("Meta");
        }
        parts.push(&self.key);
        f.write_str(&parts.join("+"))
    }
}

/// Built-in Studio and scene actions triggerable by hotkeys.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HotkeyAction {
    /// Start live streaming output.
    StartStreaming,
    /// Stop live streaming output.
    StopStreaming,
    /// Start local recording output.
    StartRecording,
    /// Stop local recording output.
    StopRecording,
    /// Pause local recording output.
    PauseRecording,
    /// Resume a paused local recording output.
    UnpauseRecording,
    /// Toggle local recording output between paused and running.
    TogglePauseRecording,
    /// Flush the current replay buffer to disk.
    SaveReplayBuffer,
    /// Toggle Studio Mode (dual preview/program).
    ToggleStudioMode,
    /// Trigger the active scene transition in Studio Mode.
    TriggerTransition,
    /// Trigger a specific scene transition preset by identifier.
    TriggerSpecificTransition(TransitionId),
    /// Toggle preview canvas rendering on or off.
    TogglePreview,
    /// Capture a screenshot of the current preview output.
    ScreenshotPreview,
    /// Capture a screenshot of the currently selected source.
    ScreenshotSource,
    /// Switch to the specified scene.
    SwitchScene(SceneId),
    /// Toggle audio mute on the specified source.
    ToggleMute(SourceId),
    /// Explicitly mute audio on the specified source.
    MuteSource(SourceId),
    /// Explicitly unmute audio on the specified source.
    UnmuteSource(SourceId),
    /// Hold-to-mute on the specified source.
    PushToMute(SourceId),
    /// Hold-to-unmute (talk) on the specified source.
    PushToTalk(SourceId),
    /// Toggle visibility of a scene item inside a scene.
    ToggleItemVisible(SceneId, SceneItemId),
    /// Explicitly show a scene item inside a scene.
    ShowSceneItem {
        /// Identifier of the parent scene.
        scene_id: SceneId,
        /// Identifier of the scene item to show.
        item_id: SceneItemId,
    },
    /// Explicitly hide a scene item inside a scene.
    HideSceneItem {
        /// Identifier of the parent scene.
        scene_id: SceneId,
        /// Identifier of the scene item to hide.
        item_id: SceneItemId,
    },
    /// Extension or user-defined custom action identifier.
    Custom(String),
}

/// Association between a named Studio hotkey slot, its action, and zero or more key chords.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyBinding {
    /// Stable unique identifier for persistence (for example `"studio.start_streaming"`).
    pub id: String,
    /// Human-readable description displayed in the Hotkeys settings tab.
    pub label: String,
    /// Engine action triggered when any bound combination is pressed.
    pub action: HotkeyAction,
    /// Key combinations currently bound to this action.
    pub combos: Vec<KeyCombination>,
}

impl HotkeyBinding {
    /// Creates a [`HotkeyBinding`] with no key combinations assigned yet.
    #[must_use]
    pub fn new(id: impl Into<String>, label: impl Into<String>, action: HotkeyAction) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            action,
            combos: Vec::new(),
        }
    }
}

/// Registry storing all Studio hotkey bindings with lookup and conflict detection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyRegistry {
    bindings: BTreeMap<String, HotkeyBinding>,
}

impl HotkeyRegistry {
    /// Creates an empty [`HotkeyRegistry`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a hotkey binding, replacing any existing binding with the same `id`.
    pub fn register(&mut self, binding: HotkeyBinding) {
        self.bindings.insert(binding.id.clone(), binding);
    }

    /// Removes and returns the hotkey binding with identifier `id`, if present.
    pub fn unregister(&mut self, id: &str) -> Option<HotkeyBinding> {
        self.bindings.remove(id)
    }

    /// Looks up a registered binding by `id`.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&HotkeyBinding> {
        self.bindings.get(id)
    }

    /// Iterates over all registered bindings in deterministic ID order.
    pub fn bindings(&self) -> impl Iterator<Item = &HotkeyBinding> {
        self.bindings.values()
    }

    /// Returns the number of registered hotkey bindings.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bindings.len()
    }

    /// Returns `true` if no hotkey bindings are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }

    /// Adds `combo` to the binding identified by `id` if not already bound.
    ///
    /// Returns `true` if `id` exists, or `false` if no such binding is registered.
    pub fn bind(&mut self, id: &str, combo: KeyCombination) -> bool {
        let Some(binding) = self.bindings.get_mut(id) else {
            return false;
        };
        if !binding.combos.iter().any(|c| c.matches(&combo)) {
            binding.combos.push(combo);
        }
        true
    }

    /// Removes `combo` from the binding identified by `id`.
    ///
    /// Returns `true` if `id` existed and a matching combination was removed.
    pub fn unbind(&mut self, id: &str, combo: &KeyCombination) -> bool {
        let Some(binding) = self.bindings.get_mut(id) else {
            return false;
        };
        let before = binding.combos.len();
        binding.combos.retain(|c| !c.matches(combo));
        binding.combos.len() < before
    }

    /// Clears all bound key combinations from the binding identified by `id`.
    ///
    /// Returns `true` if `id` exists.
    pub fn clear_combos(&mut self, id: &str) -> bool {
        let Some(binding) = self.bindings.get_mut(id) else {
            return false;
        };
        binding.combos.clear();
        true
    }

    /// Finds all registered bindings that currently contain a combination matching `combo`.
    #[must_use]
    pub fn find_conflicts(&self, combo: &KeyCombination) -> Vec<&HotkeyBinding> {
        self.bindings
            .values()
            .filter(|b| b.combos.iter().any(|c| c.matches(combo)))
            .collect()
    }

    /// Returns every canonical [`KeyCombination`] bound to two or more distinct bindings.
    #[must_use]
    pub fn all_conflicts(&self) -> Vec<(KeyCombination, Vec<&HotkeyBinding>)> {
        let mut by_combo: Vec<(KeyCombination, Vec<&HotkeyBinding>)> = Vec::new();
        for binding in self.bindings.values() {
            for combo in &binding.combos {
                let canon = combo.canonical();
                if let Some((_, list)) = by_combo.iter_mut().find(|(c, _)| c == &canon) {
                    list.push(binding);
                } else {
                    by_combo.push((canon, vec![binding]));
                }
            }
        }
        by_combo.retain(|(_, list)| list.len() > 1);
        by_combo
    }

    /// Returns all [`HotkeyAction`]s whose binding matches `combo`.
    #[must_use]
    pub fn match_combo(&self, combo: &KeyCombination) -> Vec<&HotkeyAction> {
        self.bindings
            .values()
            .filter(|b| b.combos.iter().any(|c| c.matches(combo)))
            .map(|b| &b.action)
            .collect()
    }

    /// Serializes the entire registry to pretty-printed JSON.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Deserializes a [`HotkeyRegistry`] from JSON.
    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctrl_shift(key: &str) -> KeyCombination {
        KeyCombination::new(
            key,
            KeyModifiers {
                ctrl: true,
                shift: true,
                ..KeyModifiers::NONE
            },
        )
    }

    #[test]
    fn register_bind_unbind_and_match() {
        let mut reg = HotkeyRegistry::new();
        let scene_id = SceneId::new();
        let source_id = SourceId::new();
        let item_id = SceneItemId::new(1);

        reg.register(HotkeyBinding::new(
            "stream.start",
            "Start Streaming",
            HotkeyAction::StartStreaming,
        ));
        reg.register(HotkeyBinding::new(
            "scene.main",
            "Switch to Main",
            HotkeyAction::SwitchScene(scene_id),
        ));
        reg.register(HotkeyBinding::new(
            "source.mute",
            "Mute Mic",
            HotkeyAction::ToggleMute(source_id),
        ));
        reg.register(HotkeyBinding::new(
            "item.toggle",
            "Toggle Overlay",
            HotkeyAction::ToggleItemVisible(scene_id, item_id),
        ));

        assert_eq!(reg.len(), 4);
        assert!(reg.bind("stream.start", ctrl_shift("S")));
        // Duplicate bind (case-insensitive) is ignored.
        assert!(reg.bind("stream.start", ctrl_shift("s")));
        assert_eq!(reg.get("stream.start").unwrap().combos.len(), 1);
        assert!(!reg.bind("missing.id", KeyCombination::key_only("F1")));

        assert!(reg.bind("scene.main", KeyCombination::key_only("F1")));

        // Match is case-insensitive on key name and exact on modifiers.
        let matched = reg.match_combo(&ctrl_shift("s"));
        assert_eq!(matched, vec![&HotkeyAction::StartStreaming]);
        assert!(reg.match_combo(&KeyCombination::key_only("S")).is_empty());

        assert!(reg.unbind("stream.start", &ctrl_shift("S")));
        assert!(!reg.unbind("stream.start", &ctrl_shift("S")));
        assert!(reg.match_combo(&ctrl_shift("S")).is_empty());
    }

    #[test]
    fn conflict_detection() {
        let mut reg = HotkeyRegistry::new();
        reg.register(HotkeyBinding::new(
            "rec.start",
            "Start Recording",
            HotkeyAction::StartRecording,
        ));
        reg.register(HotkeyBinding::new(
            "rec.stop",
            "Stop Recording",
            HotkeyAction::StopRecording,
        ));
        reg.register(HotkeyBinding::new(
            "replay.save",
            "Save Replay",
            HotkeyAction::SaveReplayBuffer,
        ));

        let f9 = KeyCombination::key_only("F9");
        let f10 = KeyCombination::key_only("F10");
        reg.bind("rec.start", f9.clone());
        reg.bind("rec.stop", KeyCombination::key_only("f9"));
        reg.bind("replay.save", f10.clone());

        let f9_conflicts = reg.find_conflicts(&f9);
        assert_eq!(f9_conflicts.len(), 2);
        assert_eq!(reg.find_conflicts(&f10).len(), 1);

        let all = reg.all_conflicts();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].0, KeyCombination::key_only("F9"));
        assert_eq!(all[0].1.len(), 2);

        // match_combo returns both bound actions.
        let actions = reg.match_combo(&f9);
        assert_eq!(actions.len(), 2);
    }

    #[test]
    fn display_and_json_roundtrip() {
        let combo = KeyCombination::new(
            "F5",
            KeyModifiers {
                ctrl: true,
                alt: true,
                shift: false,
                meta: false,
            },
        );
        assert_eq!(combo.to_string(), "Ctrl+Alt+F5");
        assert!(KeyModifiers::NONE.is_empty());

        let mut reg = HotkeyRegistry::new();
        reg.register(HotkeyBinding {
            id: "studio.mode".into(),
            label: "Toggle Studio Mode".into(),
            action: HotkeyAction::ToggleStudioMode,
            combos: vec![combo],
        });
        reg.register(HotkeyBinding::new(
            "custom.horn",
            "Airhorn",
            HotkeyAction::Custom("play_airhorn".into()),
        ));

        let json = reg.to_json().expect("serialize registry");
        let parsed = HotkeyRegistry::from_json(&json).expect("deserialize registry");
        assert_eq!(reg, parsed);
    }

    #[test]
    fn obs32_hotkey_action_variants_roundtrip() {
        let source_id = SourceId::new();
        let scene_id = SceneId::new();
        let item_id = SceneItemId::new(7);
        let transition_id = TransitionId::new();

        let actions = [
            ("mute", HotkeyAction::MuteSource(source_id)),
            ("unmute", HotkeyAction::UnmuteSource(source_id)),
            (
                "show_item",
                HotkeyAction::ShowSceneItem { scene_id, item_id },
            ),
            (
                "hide_item",
                HotkeyAction::HideSceneItem { scene_id, item_id },
            ),
            ("transition_active", HotkeyAction::TriggerTransition),
            (
                "transition_id",
                HotkeyAction::TriggerSpecificTransition(transition_id),
            ),
            ("rec_pause", HotkeyAction::PauseRecording),
            ("rec_unpause", HotkeyAction::UnpauseRecording),
            ("rec_toggle_pause", HotkeyAction::TogglePauseRecording),
            ("replay_save", HotkeyAction::SaveReplayBuffer),
            ("preview_toggle", HotkeyAction::TogglePreview),
            ("screenshot_preview", HotkeyAction::ScreenshotPreview),
            ("screenshot_source", HotkeyAction::ScreenshotSource),
        ];

        let mut reg = HotkeyRegistry::new();
        for (idx, (id, action)) in actions.iter().enumerate() {
            reg.register(HotkeyBinding::new(*id, *id, action.clone()));
            reg.bind(id, KeyCombination::key_only(format!("F{}", idx + 1)));
        }

        assert_eq!(reg.len(), actions.len());
        let json = reg.to_json().expect("serialize OBS 32 hotkeys");
        let back = HotkeyRegistry::from_json(&json).expect("deserialize OBS 32 hotkeys");
        assert_eq!(back, reg);

        assert_eq!(
            back.match_combo(&KeyCombination::key_only("F1")),
            vec![&HotkeyAction::MuteSource(source_id)]
        );
        assert_eq!(
            back.match_combo(&KeyCombination::key_only("F6")),
            vec![&HotkeyAction::TriggerSpecificTransition(transition_id)]
        );
    }
}
