# Desktop Studio UI (`robs-app`) & Native Installer (`robs-setup`)

## 1. ROBS Studio (`robs` / `robs.exe`)
Built on `eframe` 0.38 (`wgpu` 30 backend) + `egui` 0.38 + `egui_dock` 0.23 styled after OBS Studio's **Yami** dark palette (`#1D1F26`, `#272A33`, `#13141A`, `#323540`, `#284CB8`).

### Layout & Interaction
- **Zero-Copy GPU Viewport:** `StudioRuntime::init_gpu` adopts `eframe`'s `wgpu::Device` & `wgpu::Queue` and registers `SceneCompositor`'s Preview and Program `RenderTarget` views directly into `egui_wgpu::Renderer`.
- **Interactive Preview Canvas & Studio Mode:**
  - Direct drag move with OBS edge/center/source snapping (`Ctrl` disables snap), 8 resize handles (`Shift` unlocks aspect, `Alt` crops edges), rotation stem (`Shift` 15° / 45° detent snap), marquee selection, zoom/scale bar (`±32` steps, Window/Canvas/Output modes), safe areas, spacing helpers, arrow-key nudging, and full right-click context menu.
  - Studio Mode splits Preview | Center Transition Controls (`Transition`, `Swap Scenes`, Quick Transitions, interactive `0..1` T-Bar with 10% commit/cancel torque smoothing) | Program.
- **All 6 OBS Docks:** Scenes (List/Grid), Sources (hierarchical groups, eye/lock, color tags, hover highlight), OBS 32 Audio Mixer (Horizontal/Vertical, logarithmic faders, custom 3-zone `-60..0 dB` multi-channel meters with peak hold & RMS), Scene Transitions, Controls, and Stats.
- **All Studio Dialogs:** 9-tab Settings, Dynamic Source Properties (all 13 `PropertyKind`s + live capture target enumeration), Source Filters (9 audio + 10 video filters), Advanced Audio Properties, Edit Transform (3×3 alignment grids), and 1-Click Legacy OBS Importer.
- **Menu Bar & Status Bar:** All 8 OBS menus, global shortcuts (`Ctrl+Z`/`Ctrl+Shift+Z`, `Ctrl+F`/`S`/`D`/`R`/`E`, `F11`), and live Status Bar (status banner, WebSocket badge, dropped frames, kbps, drift-free `LIVE`/`REC` timers, CPU%, FPS).

## 2. ROBS Setup Wizard (`robs-setup` / `robs-setup.exe`)
- **Interactive 5-Step GUI:** Welcome → Install Location & Shortcuts → Auto-Detected Legacy OBS Migration → Hardware Auto-Configuration → Install & Launch ROBS.
- **Headless CLI Mode:**
  - `robs-setup --silent` - unattended installation + non-destructive OBS migration + hardware Auto-Config.
  - `robs-setup --dry-run` - previews every action without touching the filesystem.
  - `robs-setup --install-dir <DIR> --obs-dir <DIR> --no-migrate --no-shortcuts` - granular overrides.
  - `robs-setup --uninstall` - removes binary, shortcuts, and HKCU uninstall registry entry while preserving user profiles and scene collections.
