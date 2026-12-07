//! Categorized engine event bus aligned with OBS WebSocket v5 subscriptions.
//!
//! State transitions in the engine emit [`EngineEvent`] values onto an [`EventBus`].
//! Subscribers register with an [`EventSubscription`] bitmask and receive matching
//! events asynchronously over a `crossbeam_channel::Receiver`.

use std::sync::atomic::{AtomicU64, Ordering};

use bitflags::bitflags;
use crossbeam_channel::{Receiver, Sender};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::ids::{FilterId, SceneId, SceneItemId, SourceId, TransitionId};
use crate::types::MonitoringType;

bitflags! {
    /// Bitmask of event categories matching the OBS WebSocket v5 subscription flags.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct EventSubscription: u32 {
        /// Subscribe to no events.
        const NONE = 0;
        /// General application and custom events.
        const GENERAL = 1 << 0;
        /// Configuration, profile, and scene collection events.
        const CONFIG = 1 << 1;
        /// Scene creation, deletion, rename, and active-scene events.
        const SCENES = 1 << 2;
        /// Input lifecycle and audio property events.
        const INPUTS = 1 << 3;
        /// Scene transition selection, duration, start, and completion events.
        const TRANSITIONS = 1 << 4;
        /// Source filter lifecycle and enable-state events.
        const FILTERS = 1 << 5;
        /// Stream, recording, and replay buffer output state events.
        const OUTPUTS = 1 << 6;
        /// Scene item lifecycle, visibility, lock, and ordering events.
        const SCENE_ITEMS = 1 << 7;
        /// Media input playback events.
        const MEDIA_INPUTS = 1 << 8;
        /// Third-party vendor custom events.
        const VENDORS = 1 << 9;
        /// User interface state events such as Studio Mode toggling.
        const UI = 1 << 10;
        /// All standard (non-high-volume) event categories combined.
        const ALL_STANDARD = (1 << 11) - 1;
        /// High-volume periodic audio level meter updates.
        const INPUT_VOLUME_METERS = 1 << 16;
        /// High-volume input active-in-program state transitions.
        const INPUT_ACTIVE_STATE_CHANGED = 1 << 17;
        /// High-volume input visibility state transitions.
        const INPUT_SHOW_STATE_CHANGED = 1 << 18;
        /// High-volume scene item transform change notifications.
        const SCENE_ITEM_TRANSFORM_CHANGED = 1 << 19;
    }
}

impl Default for EventSubscription {
    fn default() -> Self {
        Self::NONE
    }
}

/// Typed domain events emitted by the ROBS engine.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum EngineEvent {
    /// A new scene was created.
    SceneCreated {
        /// Identifier of the newly created scene.
        id: SceneId,
        /// Display name of the scene.
        name: String,
    },
    /// An existing scene was removed.
    SceneRemoved {
        /// Identifier of the removed scene.
        id: SceneId,
        /// Display name of the removed scene.
        name: String,
    },
    /// An existing scene was renamed.
    SceneRenamed {
        /// Identifier of the renamed scene.
        id: SceneId,
        /// Previous scene name.
        old_name: String,
        /// New scene name.
        new_name: String,
    },
    /// The active program (live output) scene changed.
    CurrentProgramSceneChanged {
        /// Identifier of the new program scene.
        id: SceneId,
        /// Display name of the new program scene.
        name: String,
    },
    /// The active preview scene (in Studio Mode) changed.
    CurrentPreviewSceneChanged {
        /// Identifier of the new preview scene.
        id: SceneId,
        /// Display name of the new preview scene.
        name: String,
    },
    /// A scene item was inserted into a scene.
    SceneItemCreated {
        /// Owning scene identifier.
        scene_id: SceneId,
        /// Identifier of the created scene item.
        item_id: SceneItemId,
        /// Underlying source referenced by the item.
        source_id: SourceId,
    },
    /// A scene item was removed from a scene.
    SceneItemRemoved {
        /// Owning scene identifier.
        scene_id: SceneId,
        /// Identifier of the removed scene item.
        item_id: SceneItemId,
    },
    /// A scene item's visibility toggled.
    SceneItemEnableStateChanged {
        /// Owning scene identifier.
        scene_id: SceneId,
        /// Identifier of the modified scene item.
        item_id: SceneItemId,
        /// New visibility flag.
        visible: bool,
    },
    /// A scene item's edit lock toggled.
    SceneItemLockStateChanged {
        /// Owning scene identifier.
        scene_id: SceneId,
        /// Identifier of the modified scene item.
        item_id: SceneItemId,
        /// New lock flag.
        locked: bool,
    },
    /// A scene item's 2D transform, crop, or bounding box changed.
    SceneItemTransformChanged {
        /// Owning scene identifier.
        scene_id: SceneId,
        /// Identifier of the transformed scene item.
        item_id: SceneItemId,
    },
    /// The z-order list of items inside a scene was reindexed.
    SceneItemListReindexed {
        /// Identifier of the scene whose item order changed.
        scene_id: SceneId,
    },
    /// A new input source was created.
    InputCreated {
        /// Identifier of the created source.
        id: SourceId,
        /// Display name of the source.
        name: String,
        /// Source kind identifier (for example `"color_source"`).
        kind: String,
    },
    /// An input source was removed.
    InputRemoved {
        /// Identifier of the removed source.
        id: SourceId,
        /// Display name of the removed source.
        name: String,
    },
    /// An input source's audio mute state changed.
    InputMuteStateChanged {
        /// Source identifier.
        id: SourceId,
        /// New mute state (`true` means muted).
        muted: bool,
    },
    /// An input source's audio volume changed.
    InputVolumeChanged {
        /// Source identifier.
        id: SourceId,
        /// Linear gain multiplier.
        volume_mul: f32,
        /// Gain expressed in decibels.
        volume_db: f32,
    },
    /// An input source's stereo audio balance changed (`0.0` left .. `1.0` right).
    InputAudioBalanceChanged {
        /// Source identifier.
        id: SourceId,
        /// New normalized balance value.
        balance: f32,
    },
    /// An input source's audio sync offset changed.
    InputAudioSyncOffsetChanged {
        /// Source identifier.
        id: SourceId,
        /// New sync offset in milliseconds.
        sync_offset_ms: i64,
    },
    /// An input source's audio monitoring mode changed.
    InputAudioMonitorTypeChanged {
        /// Source identifier.
        id: SourceId,
        /// New monitoring mode.
        monitoring: MonitoringType,
    },
    /// An input source's active mixer track bitmask changed.
    InputAudioTracksChanged {
        /// Source identifier.
        id: SourceId,
        /// 6-bit track routing mask (bits `0..6`).
        tracks_mask: u8,
    },
    /// The active scene transition selection changed.
    CurrentTransitionChanged {
        /// Identifier of the selected transition.
        id: TransitionId,
        /// Display name of the selected transition.
        name: String,
    },
    /// The active scene transition duration changed.
    CurrentTransitionDurationChanged {
        /// New transition duration in milliseconds.
        duration_ms: u32,
    },
    /// A scene transition started executing.
    TransitionStarted {
        /// Identifier of the running transition.
        id: TransitionId,
    },
    /// A scene transition finished executing.
    TransitionEnded {
        /// Identifier of the completed transition.
        id: TransitionId,
    },
    /// A filter was attached to a source.
    SourceFilterCreated {
        /// Owning source identifier.
        source_id: SourceId,
        /// Newly created filter identifier.
        filter_id: FilterId,
        /// Display name of the filter.
        name: String,
    },
    /// A filter was removed from a source.
    SourceFilterRemoved {
        /// Owning source identifier.
        source_id: SourceId,
        /// Removed filter identifier.
        filter_id: FilterId,
    },
    /// A source filter's enabled state toggled.
    SourceFilterEnableStateChanged {
        /// Owning source identifier.
        source_id: SourceId,
        /// Modified filter identifier.
        filter_id: FilterId,
        /// New enabled flag.
        enabled: bool,
    },
    /// Studio Mode (dual preview/program view) was enabled or disabled.
    StudioModeStateChanged {
        /// Whether Studio Mode is now enabled.
        enabled: bool,
    },
    /// Streaming output state changed.
    StreamStateChanged {
        /// Whether streaming is currently active.
        active: bool,
        /// OBS-style output state label (for example `"OBS_WEBSOCKET_OUTPUT_STARTED"`).
        state_str: String,
    },
    /// Recording output state changed.
    RecordStateChanged {
        /// Whether recording is currently active.
        active: bool,
        /// Whether recording is currently paused.
        paused: bool,
        /// Optional path to the recorded output file.
        output_path: Option<String>,
    },
    /// Replay buffer active state changed.
    ReplayBufferStateChanged {
        /// Whether the replay buffer is currently active.
        active: bool,
    },
    /// A replay buffer clip was flushed to disk.
    ReplayBufferSaved {
        /// Filesystem path of the saved replay clip.
        saved_path: String,
    },
    /// The active configuration profile changed.
    ProfileChanged {
        /// Name of the newly active profile.
        name: String,
    },
    /// The active scene collection changed.
    SceneCollectionChanged {
        /// Name of the newly active scene collection.
        name: String,
    },
    /// An arbitrary user or plugin-defined custom event.
    CustomEvent {
        /// Arbitrary JSON payload.
        data: serde_json::Value,
    },
}

impl EngineEvent {
    /// Returns the [`EventSubscription`] category flag corresponding to this event.
    #[must_use]
    pub fn subscription(&self) -> EventSubscription {
        match self {
            Self::SceneCreated { .. }
            | Self::SceneRemoved { .. }
            | Self::SceneRenamed { .. }
            | Self::CurrentProgramSceneChanged { .. }
            | Self::CurrentPreviewSceneChanged { .. } => EventSubscription::SCENES,

            Self::SceneItemCreated { .. }
            | Self::SceneItemRemoved { .. }
            | Self::SceneItemEnableStateChanged { .. }
            | Self::SceneItemLockStateChanged { .. }
            | Self::SceneItemListReindexed { .. } => EventSubscription::SCENE_ITEMS,

            Self::SceneItemTransformChanged { .. } => {
                EventSubscription::SCENE_ITEM_TRANSFORM_CHANGED
            }

            Self::InputCreated { .. }
            | Self::InputRemoved { .. }
            | Self::InputMuteStateChanged { .. }
            | Self::InputVolumeChanged { .. }
            | Self::InputAudioBalanceChanged { .. }
            | Self::InputAudioSyncOffsetChanged { .. }
            | Self::InputAudioMonitorTypeChanged { .. }
            | Self::InputAudioTracksChanged { .. } => EventSubscription::INPUTS,

            Self::CurrentTransitionChanged { .. }
            | Self::CurrentTransitionDurationChanged { .. }
            | Self::TransitionStarted { .. }
            | Self::TransitionEnded { .. } => EventSubscription::TRANSITIONS,

            Self::SourceFilterCreated { .. }
            | Self::SourceFilterRemoved { .. }
            | Self::SourceFilterEnableStateChanged { .. } => EventSubscription::FILTERS,

            Self::StudioModeStateChanged { .. } => EventSubscription::UI,

            Self::StreamStateChanged { .. }
            | Self::RecordStateChanged { .. }
            | Self::ReplayBufferStateChanged { .. }
            | Self::ReplayBufferSaved { .. } => EventSubscription::OUTPUTS,

            Self::ProfileChanged { .. } | Self::SceneCollectionChanged { .. } => {
                EventSubscription::CONFIG
            }

            Self::CustomEvent { .. } => EventSubscription::GENERAL,
        }
    }
}

type SubscriberEntry = (u64, EventSubscription, Sender<EngineEvent>);

/// Thread-safe publish/subscribe bus for [`EngineEvent`] notifications.
#[derive(Debug)]
pub struct EventBus {
    next_id: AtomicU64,
    subscribers: Mutex<Vec<SubscriberEntry>>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    /// Creates an empty [`EventBus`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            subscribers: Mutex::new(Vec::new()),
        }
    }

    /// Registers a new subscriber interested in events matching `mask`.
    ///
    /// Returns the unique subscription ID (for [`EventBus::unsubscribe`]) and the
    /// channel receiver delivering matching [`EngineEvent`] values.
    #[must_use]
    pub fn subscribe(&self, mask: EventSubscription) -> (u64, Receiver<EngineEvent>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = crossbeam_channel::unbounded();
        self.subscribers.lock().push((id, mask, tx));
        (id, rx)
    }

    /// Removes a previously registered subscriber by its ID.
    ///
    /// Returns `true` if a subscriber with `id` was found and removed.
    pub fn unsubscribe(&self, id: u64) -> bool {
        let mut subs = self.subscribers.lock();
        let before = subs.len();
        subs.retain(|(sub_id, _, _)| *sub_id != id);
        subs.len() < before
    }

    /// Updates the [`EventSubscription`] mask for an existing subscriber.
    ///
    /// Returns `true` if `id` was found and updated.
    pub fn set_subscription(&self, id: u64, mask: EventSubscription) -> bool {
        let mut subs = self.subscribers.lock();
        for (sub_id, sub_mask, _) in subs.iter_mut() {
            if *sub_id == id {
                *sub_mask = mask;
                return true;
            }
        }
        false
    }

    /// Publishes `event` to all subscribers whose subscription bitmask matches
    /// [`EngineEvent::subscription`].
    ///
    /// Subscribers whose receivers have been dropped are pruned automatically.
    pub fn publish(&self, event: EngineEvent) {
        let category = event.subscription();
        let mut subs = self.subscribers.lock();
        subs.retain(|(_, mask, tx)| {
            if mask.intersects(category) {
                tx.send(event.clone()).is_ok()
            } else {
                true
            }
        });
    }

    /// Returns the current number of active subscribers.
    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        self.subscribers.lock().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn subscription_bitflags_match_obs_ws_v5_layout() {
        assert_eq!(EventSubscription::NONE.bits(), 0);
        assert_eq!(EventSubscription::GENERAL.bits(), 1 << 0);
        assert_eq!(EventSubscription::CONFIG.bits(), 1 << 1);
        assert_eq!(EventSubscription::SCENES.bits(), 1 << 2);
        assert_eq!(EventSubscription::INPUTS.bits(), 1 << 3);
        assert_eq!(EventSubscription::TRANSITIONS.bits(), 1 << 4);
        assert_eq!(EventSubscription::FILTERS.bits(), 1 << 5);
        assert_eq!(EventSubscription::OUTPUTS.bits(), 1 << 6);
        assert_eq!(EventSubscription::SCENE_ITEMS.bits(), 1 << 7);
        assert_eq!(EventSubscription::MEDIA_INPUTS.bits(), 1 << 8);
        assert_eq!(EventSubscription::VENDORS.bits(), 1 << 9);
        assert_eq!(EventSubscription::UI.bits(), 1 << 10);
        assert_eq!(EventSubscription::ALL_STANDARD.bits(), (1 << 11) - 1);
        assert_eq!(EventSubscription::INPUT_VOLUME_METERS.bits(), 1 << 16);
        assert_eq!(
            EventSubscription::INPUT_ACTIVE_STATE_CHANGED.bits(),
            1 << 17
        );
        assert_eq!(EventSubscription::INPUT_SHOW_STATE_CHANGED.bits(), 1 << 18);
        assert_eq!(
            EventSubscription::SCENE_ITEM_TRANSFORM_CHANGED.bits(),
            1 << 19
        );

        // High-volume events are excluded from ALL_STANDARD.
        assert!(!EventSubscription::ALL_STANDARD.contains(EventSubscription::INPUT_VOLUME_METERS));
        assert!(
            !EventSubscription::ALL_STANDARD
                .contains(EventSubscription::SCENE_ITEM_TRANSFORM_CHANGED)
        );
    }

    #[test]
    fn event_subscription_mapping_covers_categories() {
        let scene_id = SceneId::new();
        let item_id = SceneItemId::new(1);
        let source_id = SourceId::new();
        let transition_id = TransitionId::new();
        let filter_id = FilterId::new();

        assert_eq!(
            EngineEvent::SceneCreated {
                id: scene_id,
                name: "Main".into()
            }
            .subscription(),
            EventSubscription::SCENES
        );
        assert_eq!(
            EngineEvent::SceneItemCreated {
                scene_id,
                item_id,
                source_id
            }
            .subscription(),
            EventSubscription::SCENE_ITEMS
        );
        assert_eq!(
            EngineEvent::SceneItemTransformChanged { scene_id, item_id }.subscription(),
            EventSubscription::SCENE_ITEM_TRANSFORM_CHANGED
        );
        assert_eq!(
            EngineEvent::InputAudioMonitorTypeChanged {
                id: source_id,
                monitoring: MonitoringType::default(),
            }
            .subscription(),
            EventSubscription::INPUTS
        );
        assert_eq!(
            EngineEvent::TransitionStarted { id: transition_id }.subscription(),
            EventSubscription::TRANSITIONS
        );
        assert_eq!(
            EngineEvent::SourceFilterCreated {
                source_id,
                filter_id,
                name: "Gain".into()
            }
            .subscription(),
            EventSubscription::FILTERS
        );
        assert_eq!(
            EngineEvent::StudioModeStateChanged { enabled: true }.subscription(),
            EventSubscription::UI
        );
        assert_eq!(
            EngineEvent::StreamStateChanged {
                active: true,
                state_str: "STARTED".into()
            }
            .subscription(),
            EventSubscription::OUTPUTS
        );
        assert_eq!(
            EngineEvent::ProfileChanged {
                name: "Default".into()
            }
            .subscription(),
            EventSubscription::CONFIG
        );
        assert_eq!(
            EngineEvent::CustomEvent {
                data: json!({"ok": true})
            }
            .subscription(),
            EventSubscription::GENERAL
        );
    }

    #[test]
    fn event_bus_filters_unsubscribes_and_prunes_dropped_receivers() {
        let bus = EventBus::new();
        let (sub_scenes, rx_scenes) = bus.subscribe(EventSubscription::SCENES);
        let (sub_all, rx_all) = bus.subscribe(EventSubscription::ALL_STANDARD);
        let (_sub_hv, rx_hv) = bus.subscribe(EventSubscription::SCENE_ITEM_TRANSFORM_CHANGED);
        assert_eq!(bus.subscriber_count(), 3);

        let scene_id = SceneId::new();
        let item_id = SceneItemId::new(1);

        // Standard scene event goes to sub_scenes and sub_all, not sub_hv.
        bus.publish(EngineEvent::SceneCreated {
            id: scene_id,
            name: "Intro".into(),
        });
        assert!(matches!(
            rx_scenes.try_recv(),
            Ok(EngineEvent::SceneCreated { .. })
        ));
        assert!(matches!(
            rx_all.try_recv(),
            Ok(EngineEvent::SceneCreated { .. })
        ));
        assert!(rx_hv.try_recv().is_err());

        // High-volume transform event goes only to sub_hv.
        bus.publish(EngineEvent::SceneItemTransformChanged { scene_id, item_id });
        assert!(rx_scenes.try_recv().is_err());
        assert!(rx_all.try_recv().is_err());
        assert!(matches!(
            rx_hv.try_recv(),
            Ok(EngineEvent::SceneItemTransformChanged { .. })
        ));

        // Explicit unsubscribe stops delivery.
        assert!(bus.unsubscribe(sub_scenes));
        assert!(!bus.unsubscribe(sub_scenes));
        assert_eq!(bus.subscriber_count(), 2);

        // Dropping a receiver causes automatic pruning on next matching publish.
        drop(rx_all);
        bus.publish(EngineEvent::ProfileChanged {
            name: "Gaming".into(),
        });
        assert_eq!(bus.subscriber_count(), 1);
        let _ = sub_all;
    }

    #[test]
    fn event_bus_thread_safety_concurrent_publish() {
        use std::sync::Arc;
        use std::thread;

        let bus = Arc::new(EventBus::new());
        let (_id, rx) = bus.subscribe(EventSubscription::GENERAL);

        let handles: Vec<_> = (0..4)
            .map(|t| {
                let b = Arc::clone(&bus);
                thread::spawn(move || {
                    for i in 0..25 {
                        b.publish(EngineEvent::CustomEvent {
                            data: json!({"thread": t, "seq": i}),
                        });
                    }
                })
            })
            .collect();

        for h in handles {
            h.join().expect("publisher thread");
        }

        let mut received = 0;
        while rx.try_recv().is_ok() {
            received += 1;
        }
        assert_eq!(received, 100);
    }
}
