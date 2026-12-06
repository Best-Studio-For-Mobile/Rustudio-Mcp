//! The editor: state shared by every panel, menus, toolbar, shortcuts and
//! the docked layout.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

use egui::{Key, KeyboardShortcut, Modifiers, RichText};
use egui_dock::{DockArea, DockState, TabViewer};
use glam::Vec3;
use rbx_dom_weak::types::Ref;
use rbx_dom_weak::InstanceBuilder;

use rustudio_core::doc::{self, DocKind, Document};
use crate::explorer::ExplorerState;
use rustudio_core::mech;
use crate::properties::PropertiesState;
use rustudio_render::render::MeshKind;
use crate::selftest::SelfTest;
use crate::studio_ui::theme;
use crate::viewport::GizmoDrag;

pub use rustudio_core::log::{Level, LogLine, tee_log};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    None,
    Transform,
    Select,
    Move,
    Scale,
    Rotate,
}

impl Tool {
    pub fn toggle(self, requested: Self) -> Self {
        if self == requested { Self::None } else { requested }
    }

    pub fn label(self) -> &'static str {
        match self {
            Tool::None => "None",
            Tool::Transform => "Transform",
            Tool::Select => "Select",
            Tool::Move => "Move",
            Tool::Scale => "Scale",
            Tool::Rotate => "Rotate",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Viewport,
    Explorer,
    Properties,
    Output,
    /// Studio's Avatar Settings (File > Avatar Settings).
    AvatarSettings,
    /// Studio's Terrain Editor (Home / View > Terrain Editor).
    TerrainEditor,
    /// Built-in dockable Animation Editor (Clip Editor & Graph Editor).
    AnimEditor,
    /// Studio's Toolbox (Home / View > Toolbox): src/toolbox.
    Toolbox,
    /// Studio's Asset Manager (Home > Assets, Window > Asset Manager): src/asset_manager.
    AssetManager,
    /// File Sync (src/file_sync): the project attached to the place.
    FileSync,
    /// View > MicroProfiler (Ctrl+F6): the profiler window
    /// (crates/rustudio-profiler-ui), its own OS window by default.
    Profiler,
    /// A script open in the code editor.
    Script(Ref),
    /// A subplace open in the center viewport tab strip (place ID).
    Subplace(u64),
    /// A plugin's DockWidgetPluginGui (src/plugin_host/widgets_ui.rs: the
    /// slot number of its `edit_<plugin>_<id>` key).
    Plugin(u32),
}

impl Tab {
    fn title(self) -> &'static str {
        match self {
            Tab::Viewport => "Viewport",
            Tab::Explorer => "Explorer",
            Tab::Properties => "Properties",
            Tab::Output => "Output",
            Tab::AvatarSettings => "Avatar Settings",
            Tab::TerrainEditor => "Terrain Editor",
            Tab::AnimEditor => "RuANIMATOR",
            Tab::Toolbox => "Toolbox",
            Tab::AssetManager => "Asset Manager",
            Tab::FileSync => "File Sync",
            Tab::Profiler => "MicroProfiler",
            Tab::Script(_) => "Script",
            Tab::Subplace(_) => "Place",
            Tab::Plugin(_) => "Plugin",
        }
    }
}

/// Counters the self-test reads to know each panel was actually drawn.
#[derive(Default, Debug, Clone)]
pub struct HudStats {
    pub explorer_rows: usize,
    pub property_rows: usize,
    pub output_lines: usize,
    pub viewport_drawn: bool,
    pub toolbar_buttons: usize,
    pub status_drawn: bool,
}

pub struct Harness {
    pub run: RunHarness,
    pub selftest: Option<SelfTest>,
    /// `--ui-shots DIR`: pictures of the chrome (src/ui_shots.rs).
    pub ui_shots: Option<crate::ui_shots::UiShots>,
    /// `--open-roblox ID|URL`: open that place from Roblox once the session
    /// is checked.
    pub open_roblox: Option<(u64, bool)>,
    pub team_create: Option<(u64, u64)>,
    /// `--roblox-picker TAB`: show File > Open from Roblox on that tab.
    pub roblox_picker: Option<crate::cloud_ui::PickerTab>,
    pub roblox_settings: bool,
    /// `--action NAME@S` menu actions now due (run where the egui context is).
    pub ui_due: Vec<String>,
    /// `--overlays`: with --no-ui, keep the editor's view overlays (grid,
    /// selection, gizmos, hover, view cube, readouts) in Edit state.
    pub overlays: bool,
    /// `--plugin FILE` (repeatable) / `--plugins-dir DIR`: plugins loaded
    /// once the place is open; `--no-plugins`: none at all.
    pub plugin_files: Vec<PathBuf>,
    /// --installed-plugin ASSETID:FILE (loaded as cloud_<id>).
    pub installed_plugins: Vec<(u64, PathBuf)>,
    pub plugin_dirs: Vec<PathBuf>,
    pub no_plugins: bool,
    pub plugins_started: bool,
}

use crate::game::Game;
use crate::run_harness::{RunHarness, frame_grid};
pub use crate::run_harness::{EXIT_CODE, HarnessAction, save_png};
use rustudio_render::{camera::Camera, scene::Scene};

impl Harness {
    /// A plain interactive run: no screenshots, tests or timed actions (the
    /// Android app, which has no command line; `run` fills the fields from
    /// its options).
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn interactive() -> Self {
        Harness {
            run: RunHarness {
                input: Default::default(),
                shot_after: None,
                log_out: None,
                started: rustudio_core::sim_clock::now(),
                screenshot: None,
                screenshot_requested: false,
                start_play: false,
                bench: None,
                profile: None,
                camera: None,
                shots: Vec::new(),
                shot_next: 0,
                shot_lines: Vec::new(),
                from_play: false,
                play_started: None,
                play_game_time: None,
                frame_ms: Vec::new(),
                last_frame: None,
                no_ui: false,
                no_render: false,
                end_after: None,
                fail_on_error: false,
                result: None,
                end_value: None,
                run_frames: Vec::new(),
                run_last: None,
                run_playing: false,
                finished: false,
                held: 0.0,
            },
            selftest: None,
            ui_shots: None,
            open_roblox: None,
            team_create: None,
            roblox_picker: None,
            roblox_settings: false,
            ui_due: Vec::new(),
            overlays: false,
            plugin_files: Vec::new(),
            installed_plugins: Vec::new(),
            plugin_dirs: Vec::new(),
            no_plugins: false,
            plugins_started: false,
        }
    }
}

/// Lightweight metadata for a place open in the viewport tab strip.
/// Only one active `Document`, `Scene`, and wgpu renderer stays in memory at a time.
#[derive(Debug, Clone)]
pub struct PlaceTabEntry {
    pub place_id: u64,
    pub universe_id: Option<u64>,
    pub title: String,
    pub cache_path: PathBuf,
    pub saved_cam: Option<Camera>,
    pub is_start_place: bool,
    pub cloud_origin: Option<rustudio_account::CloudOrigin>,
    pub is_team_create: bool,
}



pub struct Editor {
    pub game: Game,
    pub tool: Tool,
    /// Model tab Collisions: handle moves / scales stop where parts would
    /// overlap (TransformHandlesImplementation._safelyTransformParts).
    pub collisions: bool,
    /// Model tab Join Surfaces: drops weld touching faces (JointPairs).
    pub join_surfaces: bool,
    /// Dragger modes: Physical (DraggerMovementMode.Physical) drags in the
    /// camera plane like Studio's IK dragger; Geometric rests on surfaces.
    pub physical_drag: bool,
    /// Snap to Parts (DraggerService.PartSnapEnabled): free drags snap the
    /// selection's edges / centre to the target face's (soft snaps).
    pub part_snap: bool,
    /// Use Bounding Boxes (DraggerService.UseBoundingBoxes): the part under
    /// the mouse is treated as its box when building the drop surface.
    pub use_bounding_boxes: bool,
    /// Align Dragged Objects (StudioService.AlignDraggedObjects): dropped
    /// selections turn to the nearest axis alignment of the target surface.
    pub align_dragged: bool,
    pub show_grid: bool,
    /// The scene alone in the 3D view, without the editor's own drawing (the
    /// ground grid, selection and hover boxes, handles, the drag box, the
    /// tool readout and axis compass): comparison captures (src/control.rs).
    pub clean_view: bool,
    pub clipboard: Option<Vec<u8>>,
    pub hover: Option<Ref>,
    pub(crate) hover_pick: crate::viewport::HoverPick,
    pub drag: Option<GizmoDrag>,
    pub marquee: Option<egui::Pos2>,
    /// The selection when the box started (Shift / Ctrl add to it).
    pub marquee_base: Vec<Ref>,
    pub(crate) marquee_centres: crate::viewport::MarqueeCentres,
    /// The Output panel's toolbar choices (src/output_panel.rs).
    pub output_view: crate::output_panel::OutputState,
    /// Dragging parts with the Select / Move tool (src/part_drag.rs).
    pub part_drag: Option<crate::part_drag::PartDrag>,
    pub explorer: ExplorerState,
    pub props: PropertiesState,
    pub(crate) panel_cache: crate::panel_cache::Panels,
    /// The character builder window (Home / Avatar → Character).
    pub chars: crate::char_builder::CharBuilder,
    /// Places stored on Roblox: File > Open from Roblox, Save to Roblox.
    pub cloud: crate::cloud_ui::CloudUi,
    pub(crate) account_destination: Option<crate::account_ui::Picker>,
    /// Scripts to open (or focus) as editor tabs at the end of the frame.
    pub open_script: Vec<Ref>,
    /// Script tabs a plugin closed (ScriptDocument:CloseAsync).
    pub close_script: Vec<Ref>,
    /// Lightweight place tabs open above the 3D viewport (zero extra scenes/renderers).
    pub open_places: Vec<PlaceTabEntry>,
    /// Place ID currently loaded in `self.game.doc` when subplace tabs are active.
    pub active_place_tab: Option<u64>,
    /// Deferred place ID to switch to (auto-saving the outgoing place first).
    pub pending_place_tab_switch: Option<u64>,
    /// Subplace tabs queued to be docked/focused in the center leaf.
    pub open_subplace_tabs: Vec<u64>,
    /// Focus `Tab::Viewport` (Start Place) at the end of the frame.
    pub focus_viewport_tab: bool,
    /// Remove all `Tab::Subplace(_)` tabs from the dock (e.g., on Close Place).
    close_all_subplace_tabs: bool,
    document_tabs_reset: bool,
    pub scripts: crate::script_editor::ScriptTabs,
    /// Studio plugins in the edit DataModel (src/plugin_host).
    pub plugins: crate::plugin_host::PluginHost,
    /// Latched built-in plugin toggle and per-tool native/Roblox choices.
    pub builtin_tools: rustudio_core::rustudio_settings::BuiltinToolChoices,
    /// Plugin toolbars / menus / shortcuts as the editor draws them
    /// (src/plugin_host/ui_ribbon.rs).
    pub plugin_bar: crate::plugin_host::ui_ribbon::PluginUi,
    /// Plugin dock widgets' panels, CoreGui over the edit viewport, and the
    /// edit-mode input plugins hear (src/plugin_host/widgets_ui.rs).
    pub plugin_ui: crate::plugin_host::widgets_ui::PluginUi,
    /// RUSTUDIO_CONTROL: the comparison-capture socket (src/control.rs).
    #[cfg(unix)]
    pub control: Option<crate::control::Control>,
    /// The built-in MCP server and its panel (src/mcp).
    pub mcp: crate::mcp::Mcp,
    /// File Sync: a project folder attached to the open place (src/file_sync).
    pub file_sync: crate::file_sync::FileSync,
    /// The Terrain Editor's tools and settings.
    pub terrain_ed: crate::terrain_editor::TerrainEditor,
    /// The Toolbox panel's state (src/toolbox), kept while it is hidden.
    pub toolbox: crate::toolbox::Toolbox,
    /// The Asset Manager panel's state (src/asset_manager), kept while hidden.
    pub asset_manager: crate::asset_manager::AssetManager,
    /// Roblox Studio-style Asset ID Picker / Upload / ID Browser modal (src/asset_picker.rs).
    pub asset_picker: crate::asset_picker::AssetPicker,
    /// The MicroProfiler window while its tab is open (recording runs while
    /// it exists; dropping it stops recording).
    pub profiler: Option<rustudio_profiler_ui::ProfilerWindow>,
    /// This frame's Toolbox preview ViewportFrames (drawn with the GUI's).
    pub toolbox_vf: std::collections::HashMap<rbx_dom_weak::types::Ref, rustudio_render::render::vf::Request>,
    /// Physical key positions held (movement keys; src/keys.rs).
    /// Seconds the fly keys have been held / released (speed ramp).
    pub fly_held: f32,
    pub fly_idle: f32,
    /// Last wheel zoom: (cursor ray direction, hit distance) for the self-test.
    pub last_zoom: Option<(Vec3, Option<f32>)>,
    pub hud: HudStats,
    pub ui_rects: HashMap<&'static str, egui::Rect>,
    /// Screen positions of gizmo handles last frame (axis, sign) -> point.
    pub gizmo_points: Vec<(crate::viewport::Handle, egui::Pos2)>,
    /// Selection / hover outlines kept while nothing they depend on changes.
    pub outline_cache: std::cell::RefCell<crate::viewport::OutlineCache>,
    /// The selected parts and what the ribbon asks of them, for one
    /// document state and selection (SelectionInfo).
    pub selection_info: std::cell::RefCell<SelectionInfo>,
    /// The view selector's meshes for the current view.
    pub selector_cache: crate::viewport::SelectorCache,
    /// The hovered instance's outline parts, for (hover, journal end).
    pub hover_outline_refs: (Option<(rbx_dom_weak::types::Ref, u64, u64)>, Vec<rbx_dom_weak::types::Ref>),
    /// Android: the points of the window's bottom the soft keyboard lies
    /// over while a game TextBox is typed into (`RustudioApp::frame`; the
    /// panels are not laid out above it then: `Editor::keyboard_pan`).
    /// 0 otherwise, and on a desktop.
    pub keyboard_cover: f32,
    /// How far the 3D view, its GUIs with it, is slid up to show the
    /// TextBox typed into above the soft keyboard (`keyboard_pan`).
    pub view_pan: f32,
    pub harness: Harness,
    pub last_frame: Instant,
    pub fps: f32,
    pub confirm_discard: Option<PendingAction>,
    /// Visible error modal for failed place/model/3D imports (title, message).
    pub import_error: Option<(String, String)>,
    /// Selection as of the last Explorer sync.
    pub last_selection: Vec<Ref>,
    /// The first frame picks the UI zoom from the screen (Android, a fresh
    /// layout: android::touch::auto_zoom).
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub auto_zoom: bool,
    /// CPU time of the last frame's update + draw submission (ms).
    pub last_work_ms: f32,
    /// Editor virtual joystick configuration (persisted in layout.json).
    pub joystick_config: crate::editor_joystick::JoystickConfig,
    /// Floating left-side virtual joystick for Edit-mode camera navigation.
    pub editor_joystick: crate::editor_joystick::EditorJoystick,
    /// Right-side touch-drag camera rotation controller for Edit mode.
    pub touch_look: crate::editor_joystick::TouchLookController,
    /// Draggable on-screen virtual mouse touchpad overlay.
    pub virtual_mouse: crate::virtual_mouse::VirtualMousePad,
    /// Screen rects occupied by in-viewport floating mobile windows this frame.
    pub mobile_window_rects: Vec<egui::Rect>,
    pub mobile_drag_rects: Vec<egui::Rect>,
    /// Real-time performance metrics & HUD overlay (FPS, 1% low, CPU/GPU ms, memory).
    pub perf_overlay: crate::perf_overlay::PerfOverlay,
    /// Play Fills the Screen's Stop button is pressed (`play_stop_button`:
    /// the release over it stops the game, however long the press).
    pub stop_pressed: bool,
    /// … and its Studio button (`play_full_button`).
    pub full_pressed: bool,
    /// View > Play Fills the Screen is on, but this Play's game was put
    /// back in the dock's 3D view by the Studio button at its top right
    /// (Output, Explorer, plugins and the ribbon's Stop around it); the
    /// view's Fill the Screen button undoes it. Not saved: the next Play
    /// fills the screen again.
    pub play_full_exit: bool,
    /// Fullscreen Plugin Mode: hides Studio chrome and built-in panels so the
    /// 3D viewport, plugin CoreGui UI, and plugin dock widgets get the whole screen.
    pub plugin_mode: bool,
    /// Press memory for the floating "Exit Plugin Mode" pill button.
    pub plugin_mode_exit_pressed: bool,
    /// Screen rect of the floating "Exit Plugin Mode" pill bar (for touch blocking).
    pub plugin_mode_exit_rect: Option<egui::Rect>,
    /// Optional per-session override for showing/hiding RuANIMATOR inside Fullscreen Plugin Mode.
    pub plugin_mode_ruanim_open: Option<bool>,
    /// Screen rect of the RuANIMATOR bottom panel while in Fullscreen Plugin Mode.
    pub plugin_mode_ruanim_rect: Option<egui::Rect>,
    /// The open project folder (files are the truth; src/project_sync.rs).
    pub project: Option<crate::project_sync::ProjectState>,
    /// A folder with several project files: (folder, the files) to choose from.
    pub project_choice: Option<(PathBuf, Vec<PathBuf>)>,
    /// File > Save as Project Folder… / Project Settings… (src/project_ui.rs).
    pub project_export: Option<crate::project_ui::ExportDialog>,
    pub project_settings: Option<crate::project_ui::SettingsDialog>,
    /// Studio plugins: the local / installed store, Manage Plugins, and the
    /// runtime they're handed to (src/plugin_store).
    pub plugin_store: crate::plugin_store::manager::PluginManager,
    /// Open / save file dialogs, run off the UI thread (src/file_dialog.rs).
    pub dialogs: crate::file_dialog::Dialogs,
    /// Studio's chrome: ribbon tab, run type, panel toggles, popups (src/studio_ui.rs).
    pub ui: crate::studio_ui::UiState,
    /// View > Screenshot waiting for the frame.
    pub pending_user_shot: Option<PathBuf>,
    /// The Start Page (src/start_page.rs): shown when nothing is open.
    pub start: crate::start_page::StartPage,
    /// Requests switching to the main viewport tab.
    pub switch_to_viewport: bool,
    /// File > Beta Features window.
    pub beta_features_open: bool,
    pub beta_features_changed: bool,
    /// File > Open Configs in-app viewer (Android, or Desktop fallback).
    pub configs_window_open: bool,
    /// Per-place background auto-save and crash-recovery prompt state.
    pub autosave: crate::autosave::AutoSaveState,
    pub import_3d_settings: crate::import_studio::Import3DSettings,
}

#[derive(Debug, Clone)]
pub enum PendingAction {
    New,
    Open(Option<PathBuf>),
    OpenFolder,
    /// A place from Roblox: place id, a version (else the latest), and
    /// whether to take a local copy of a Team Create place.
    OpenCloud(u64, Option<u64>, bool),
    /// File > Close Place: back to the Start Page.
    Close,
    Quit,
    /// File > Restart rustudio: a fresh process on the same place.
    Restart,
}

pub struct RustudioApp {
    watchdog: crate::frame_watchdog::Watchdog,
    updater: crate::update::Updater,
    changelog_screen: crate::changelog_screen::ChangelogScreen,
    crash_dialog: crate::crash_dialog::CrashDialogState,
    pub(crate) last_ui_frame: Option<Instant>,
    last_plugin_tick: Instant,
    plugins_ticked_between_frames: bool,
    /// The window's egui context, for the ticks run between frames.
    egui_ctx: Option<egui::Context>,
    last_hidden_tick: Instant,
    pub dock: DockState<Tab>,
    pub ed: Editor,
    /// Keeps the dock, window and view settings (src/layout_store.rs).
    layout: Option<crate::layout_store::Saver>,
    /// Panels popped out into their own windows, and where each panel was
    /// last docked (src/panels.rs).
    pub panels: crate::panels::Panels,
    /// Touch-friendly in-viewport draggable/resizable/collapsible floating windows.
    pub mobile_windows: crate::mobile_windows::MobileWindowManager,
    /// Roblox Studio-style pre-launch bootstrapper (update + first-launch asset setup).
    #[cfg(target_os = "android")]
    bootstrapper: crate::android::bootstrapper::Bootstrapper,
    /// Room for the soft keyboard (src/android/keyboard.rs).
    #[cfg(target_os = "android")]
    keyboard: crate::android::keyboard::Keyboard,
    /// The text fields' long-press menu (src/android/text_menu.rs).
    #[cfg(target_os = "android")]
    text_menu: crate::android::text_menu::TextMenu,
    /// Cut / Copy / Paste / Select all above the soft keyboard
    /// (src/android/text_bar.rs).
    #[cfg(target_os = "android")]
    text_bar: crate::android::text_bar::TextBar,
    /// Cached Android window insets (`[left, top, right, bottom]` in logical
    /// egui points), last poll timestamp, and last viewport size.
    #[cfg(target_os = "android")]
    android_insets: ([f32; 4], Option<Instant>, egui::Vec2),
    /// Last applied Android display cutout mode ("safe_pad" | "avoid" | "fullscreen_ignore").
    #[cfg(target_os = "android")]
    last_cutout_mode: &'static str,
    #[cfg(target_os = "android")]
    ribbon_focused_id: Option<egui::Id>,
    discord_rpc: crate::discord_rpc::DiscordRpc,
    discord_prompt_open: bool,
    prev_discord_rpc_enabled: bool,
    discord_ui_dirty: bool,
    last_discord_ui_sync: Option<Instant>,
    #[cfg(target_os = "android")]
    last_memory_doing: (u64, bool, String),
    /// Last applied theme generation from `theme::generation()` for live switching.
    last_theme_gen: u64,
    /// The display's refresh rate in Hz (0 unknown): the frame budget the
    /// CPU governor is told (src/android/perf_hint.rs).
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    refresh_hz: f32,
    /// eframe's CPU time of the frame before (`eframe::Frame::info`, the
    /// wait for the display left out), kept by `ui` for `frame`: the
    /// governor's hint. None offscreen (src/offscreen.rs) and before the
    /// first frame.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    cpu_usage: Option<f32>,
}

/// Studio's starting layout, from the placement table (src/panels.rs):
/// Explorer right, Properties under it, Output under the 3D view.
pub fn default_dock() -> DockState<Tab> {
    default_dock_for(rustudio_core::rustudio_settings::BuiltinToolChoices::default())
}

pub fn default_dock_for(choices: rustudio_core::rustudio_settings::BuiltinToolChoices) -> DockState<Tab> {
    let mut dock = DockState::new(vec![Tab::Viewport]);
    let none = HashMap::new();
    crate::panels::place(&mut dock, Tab::Explorer, &none);
    if choices.use_native(rustudio_core::rustudio_settings::BuiltinTool::Toolbox) {
        crate::panels::place(&mut dock, Tab::Toolbox, &none);
    }
    for t in [Tab::Properties, Tab::Output] {
        crate::panels::place(&mut dock, t, &none);
    }
    if let Some(at) = dock.find_tab(&Tab::Explorer) {
        let _ = dock.set_active_tab(at);
    }
    dock
}

fn native_tab_enabled(tab: Tab, choices: rustudio_core::rustudio_settings::BuiltinToolChoices) -> bool {
    use rustudio_core::rustudio_settings::BuiltinTool;
    match tab {
        Tab::Toolbox => choices.use_native(BuiltinTool::Toolbox),
        Tab::TerrainEditor => choices.use_native(BuiltinTool::TerrainEditor),
        _ => true,
    }
}

fn strip_disabled_native_tabs(
    dock: &mut DockState<Tab>,
    panels: &mut crate::panels::Panels,
    choices: rustudio_core::rustudio_settings::BuiltinToolChoices,
) {
    for tab in [Tab::Toolbox, Tab::TerrainEditor] {
        if !native_tab_enabled(tab, choices) {
            panels.take(dock, &tab);
        }
    }
}

impl RustudioApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        open: Option<PathBuf>,
        harness: Harness,
        demo: bool,
    ) -> Self {
        // (whether the cursor can truly lock: mouse_lock::platform_locks)
        use eframe::egui_wgpu::wgpu::rwh::{HasWindowHandle, RawWindowHandle};
        let wayland = cc.window_handle().ok().map(|h| matches!(h.as_raw(), RawWindowHandle::Wayland(_)));
        let mut app = Self::new_in(&cc.egui_ctx, cc.wgpu_render_state.clone(), wayland, open, harness, demo);
        app.ed.plugins.set_repaint_context(cc.egui_ctx.clone());
        rustudio_core::load_trace::mark("app created");
        app
    }

    /// The app on an egui context and (optional) wgpu device of its own:
    /// eframe's window (`new`) or the offscreen runner (src/offscreen.rs,
    /// `--headless`, no window; `--no-render`, no GPU).
    pub fn new_in(
        egui_ctx: &egui::Context,
        render_state: Option<egui_wgpu::RenderState>,
        wayland: Option<bool>,
        open: Option<PathBuf>,
        harness: Harness,
        demo: bool,
    ) -> Self {
        crate::studio_hooks::install();
        rustudio_engine::ti::install(egui_ctx);
        theme::init_from_settings();
        theme::apply_to_egui(egui_ctx);
        rustudio_engine::mouse_lock::note_window(wayland);
        let builtin_tools = rustudio_core::rustudio_settings::BuiltinToolChoices::from_settings();
        let initial_tool = if builtin_tools.use_roblox(rustudio_core::rustudio_settings::BuiltinTool::Draggers) {
            Tool::None
        } else {
            Tool::Select
        };
        let mut ed = Editor {
            game: Game::new(render_state),
            dialogs: crate::file_dialog::Dialogs::new(egui_ctx.clone()),
            tool: initial_tool,
            collisions: mech::COLLISIONS_ON_BY_DEFAULT,
            join_surfaces: mech::JOIN_SURFACES_ON_BY_DEFAULT,
            physical_drag: mech::PHYSICAL_DRAG_BY_DEFAULT,
            part_snap: mech::PART_SNAP_ON_BY_DEFAULT,
            use_bounding_boxes: mech::USE_BOUNDING_BOXES_BY_DEFAULT,
            align_dragged: mech::ALIGN_DRAGGED_BY_DEFAULT,
            show_grid: true,
            clean_view: false,
            clipboard: None,
            hover: None,
            hover_pick: Default::default(),
            drag: None,
            marquee: None,
            marquee_base: Vec::new(),
            marquee_centres: Default::default(),
            output_view: Default::default(),
            part_drag: None,
            explorer: ExplorerState::default(),
            props: PropertiesState::default(),
            panel_cache: Default::default(),
            chars: Default::default(),
            cloud: crate::cloud_ui::CloudUi::new(),
            account_destination: None,
            open_script: Vec::new(),
            close_script: Vec::new(),
            open_places: Vec::new(),
            active_place_tab: None,
            pending_place_tab_switch: None,
            open_subplace_tabs: Vec::new(),
            focus_viewport_tab: false,
            close_all_subplace_tabs: false,
            document_tabs_reset: false,
            scripts: Default::default(),
            plugins: Default::default(),
            builtin_tools,
            plugin_ui: Default::default(),
            plugin_bar: Default::default(),
            #[cfg(unix)]
            control: None,
            mcp: Default::default(),
            file_sync: Default::default(),
            terrain_ed: Default::default(),
            toolbox: Default::default(),
            asset_manager: Default::default(),
            asset_picker: crate::asset_picker::AssetPicker::new(),
            profiler: None,
            toolbox_vf: Default::default(),
            fly_held: 0.0,
            fly_idle: 0.0,
            last_zoom: None,
            hud: HudStats::default(),
            ui_rects: HashMap::new(),
            gizmo_points: Vec::new(),
            outline_cache: Default::default(),
            hover_outline_refs: (None, Vec::new()),
            selector_cache: Default::default(),
            selection_info: Default::default(),
            keyboard_cover: 0.0,
            view_pan: 0.0,
            harness,
            last_frame: Instant::now(),
            fps: 0.0,
            confirm_discard: None,
            import_error: None,
            last_selection: Vec::new(),
            auto_zoom: false,
            last_work_ms: 0.0,
            joystick_config: crate::editor_joystick::JoystickConfig::default(),
            editor_joystick: crate::editor_joystick::EditorJoystick::new(),
            touch_look: crate::editor_joystick::TouchLookController::new(),
            virtual_mouse: crate::virtual_mouse::VirtualMousePad::new(),
            mobile_window_rects: Vec::new(),
            mobile_drag_rects: Vec::new(),
            perf_overlay: crate::perf_overlay::PerfOverlay::default(),
            stop_pressed: false,
            full_pressed: false,
            play_full_exit: false,
            plugin_mode: false,
            plugin_mode_exit_pressed: false,
            plugin_mode_exit_rect: None,
            plugin_mode_ruanim_open: None,
            plugin_mode_ruanim_rect: None,
            project: None,
            project_choice: None,
            project_export: None,
            project_settings: None,
            plugin_store: crate::plugin_store::manager::PluginManager::new(
                crate::plugin_store::Store::open(crate::plugin_store::default_root(), crate::plugin_store::default_plugins_dir(), crate::plugin_store::current_user_id()),
                Box::new(crate::plugin_store::runtime::HostBridge::default()),
            ),
            ui: crate::studio_ui::UiState::default(),
            pending_user_shot: None,
            start: Default::default(),
            switch_to_viewport: false,
            beta_features_open: false,
            beta_features_changed: false,
            configs_window_open: false,
            autosave: crate::autosave::AutoSaveState::new(),
            import_3d_settings: crate::import_studio::Import3DSettings::default(),
        };
        ed.info(format!(
            "rustudio {} ready. Reflection database has {} classes.",
            env!("CARGO_PKG_VERSION"),
            doc::db().classes.len()
        ));
        for line in rustudio_core::crash::unseen_reports() {
            // (and in logcat, where a device run is read)
            #[cfg(target_os = "android")]
            log::error!("{line}");
            ed.error(line);
        }
        // A place the activity was started for but left alone (the last
        // start ended while opening it: android/storage.rs).
        #[cfg(target_os = "android")]
        for line in crate::android::storage::take_notices() {
            ed.error(line);
        }
        if ed.game.renderer.is_none() && !ed.harness.run.no_render {
            ed.error("No wgpu renderer available; the 3D viewport is disabled.");
        }
        let open_none = open.is_none();
        if let Some(path) = open {
            ed.open_path(path);
        } else if demo {
            ed.build_demo();
        }
        if !ed.harness.run.no_ui {
            ed.explorer.expand_defaults(&ed.game.doc);
        }
        // No UI: the scene alone (the comparison captures' clean view)
        // unless --overlays keeps the editor's overlays.
        if ed.harness.run.no_ui && !ed.harness.overlays {
            ed.clean_view = true;
        }
        if ed.harness.selftest.is_some() {
            // Deterministic play-session timing for the scripted test.
            ed.game.fixed_dt = Some(1.0 / 60.0);
        }
        // RUSTUDIO_FIXED_DT=HZ (tests only): Play steps 1/HZ s a frame however
        // long frames take (with RUSTUDIO_GAME_CLOCK, probes timed by os.clock
        // see an unloaded machine).
        if let Some(hz) = std::env::var("RUSTUDIO_FIXED_DT").ok().and_then(|v| v.parse::<f32>().ok()).filter(|h| *h > 0.0) {
            ed.game.fixed_dt = Some(1.0 / hz);
        }
        // --fixed-dt (crates/rustudio-core/src/sim_clock.rs): the same fixed step, every clock on it.
        if let Some(dt) = rustudio_core::sim_clock::dt() {
            ed.game.fixed_dt = Some(dt);
        }
        if ((ed.harness.selftest.is_none() && ed.harness.run.bench.is_none())
            || std::env::var_os("RUSTUDIO_SESSION").is_some())
            && std::env::var_os("RUSTUDIO_NO_SESSION").is_none()
        {
            // The session (login keyring) is checked in the background, for
            // real playthroughs too (--screenshot): asset downloads and the
            // avatar. LoadAsset at Play start waits for the check. The
            // self-test and --bench opt in with RUSTUDIO_SESSION=1;
            // RUSTUDIO_NO_SESSION=1 keeps any run signed out.
            ed.game.account.restore();
        }
        if let Some((u, p)) = ed.harness.team_create { ed.open_team_create(u, p); }
        ed.cloud.open_when_ready = ed.harness.open_roblox.map(|(p, copy)| (p, None, copy));
        ed.cloud.picker_when_ready = ed.harness.roblox_picker;
        ed.cloud.settings_open = ed.harness.roblox_settings;
        #[cfg(unix)]
        if let Ok(path) = std::env::var("RUSTUDIO_CONTROL") {
            match crate::control::Control::listen(&path) {
                Ok(c) => {
                    ed.control = Some(c);
                    ed.clean_view = true;
                }
                Err(e) => eprintln!("[control] can't listen on {path}: {e}"),
            }
        }
        if let Some([x, y, z, yaw, pitch]) = ed.harness.run.camera {
            ed.game.cam.pos = Vec3::new(x, y, z);
            ed.game.cam.yaw = yaw.to_radians();
            ed.game.cam.pitch = pitch.to_radians();
            ed.game.cam.focus = ed.game.cam.pos + ed.game.cam.forward() * 50.0;
        } else if ed.harness.run.bench.as_ref().is_some_and(|b| !b.play) {
            // Worst case for drawing: the whole place in view.
            ed.frame_all();
        }
        // Nothing to open: the Start Page, as Studio starts. Test and harness
        // runs (and RUSTUDIO_NO_START_PAGE=1) go straight to the editor.
        let plain = ed.harness.plain();
        // RUSTUDIO_START_PAGE=1 forces it (screenshots of the page itself).
        let forced = std::env::var_os("RUSTUDIO_START_PAGE").is_some();
        if !ed.harness.run.no_ui && (forced || (open_none && !demo && plain && std::env::var_os("RUSTUDIO_NO_START_PAGE").is_none())) {
            ed.show_start_page();
            let page = std::env::var("RUSTUDIO_START_PAGE").unwrap_or_default();
            ed.start.open_page(&page);
        }
        // The last session's layout and view settings (plain runs only).
        let mut dock = default_dock_for(ed.builtin_tools);
        let mut layout = None;
        let mut panels = crate::panels::Panels::default();
        let mut mobile_windows = crate::mobile_windows::MobileWindowManager::new().with_touch_mode(
            cfg!(target_os = "android") || rustudio_core::rustudio_settings::mobile_floating_windows(),
        );
        if !ed.harness.run.no_ui && crate::layout_store::enabled(&ed.harness) {
            let saved = crate::layout_store::load();
            if let Some(l) = &saved {
                l.apply(&mut ed);
                if let Some(d) = l.dock() {
                    dock = d;
                }
                panels = l.panels(&dock);
                if !l.floating_windows.is_empty() {
                    mobile_windows = crate::mobile_windows::MobileWindowManager::from_saved(&l.floating_windows);
                    mobile_windows.set_touch_mode(
                        cfg!(target_os = "android") || rustudio_core::rustudio_settings::mobile_floating_windows(),
                    );
                }
            }
            layout = Some(crate::layout_store::Saver::new(saved.as_ref()));
            // (plugin widgets' restore state beside layout.json)
            crate::plugin_host::widgets_ui::set_persist_dir(Some(rustudio_core::paths::config().join("rustudio")));
        }
        strip_disabled_native_tabs(&mut dock, &mut panels, ed.builtin_tools);
        if let Some(rs) = ed.game.render_state.as_ref() {
            let adapter_info = rs.adapter.get_info();
            ed.perf_overlay.set_gpu_info_from_wgpu(&adapter_info);
            crate::crash::set_gpu_info(format!(
                "{} ({:?}, {}, {})",
                adapter_info.name, adapter_info.backend, adapter_info.driver, adapter_info.driver_info
            ));
        }
        // (a GPU validation error is a logcat line, not the end of the
        // process: src/android/mod.rs install_gpu_error_handler. Set after
        // Game::new, so it replaces gpu_health::watch's handlers — the
        // Output warning and the lost-device panic a desktop gets.)
        #[cfg(target_os = "android")]
        if let Some(rs) = ed.game.render_state.as_ref() {
            crate::android::install_gpu_error_handler(&rs.device);
        }
        // Comparison captures (src/control.rs) want the 3D view as big as the
        // other program's: the view alone, no Explorer / Properties / Output.
        #[cfg(unix)]
        if ed.control.is_some() && layout.is_none() {
            dock = DockState::new(vec![Tab::Viewport]);
        }
        // (--no-ui never shows the dock.)
        if ed.harness.run.no_ui {
            dock = DockState::new(vec![Tab::Viewport]);
        }
        // `--play` starts once the 3D view has its size (Camera.ViewportSize).
        RustudioApp {
            watchdog: crate::frame_watchdog::Watchdog::new(egui_ctx.clone()),
            updater: crate::update::Updater::start(),
            changelog_screen: {
                let current_ver = env!("CARGO_PKG_VERSION");
                let last_seen = rustudio_core::rustudio_settings::last_seen_version();
                let has_prior = crate::changelog_screen::has_existing_user_data();
                if !crate::changelog_screen::should_show_post_update_changelog(
                    last_seen.as_deref(),
                    current_ver,
                    has_prior,
                ) {
                    if last_seen.is_none() {
                        rustudio_core::rustudio_settings::set_last_seen_version(current_ver);
                    }
                    crate::changelog_screen::ChangelogScreen::hidden()
                } else {
                    crate::changelog_screen::ChangelogScreen::start(
                        last_seen.as_deref(),
                        current_ver,
                        has_prior,
                    )
                }
            },
            crash_dialog: crate::crash_dialog::CrashDialogState::from_pending_crash(),
            last_ui_frame: None,
            last_plugin_tick: Instant::now(),
            plugins_ticked_between_frames: false,
            egui_ctx: None,
            last_hidden_tick: Instant::now(),
            dock,
            ed,
            layout,
            panels,
            mobile_windows,
            #[cfg(target_os = "android")]
            bootstrapper: crate::android::bootstrapper::Bootstrapper::new(),
            #[cfg(target_os = "android")]
            keyboard: Default::default(),
            #[cfg(target_os = "android")]
            text_menu: Default::default(),
            #[cfg(target_os = "android")]
            text_bar: Default::default(),
            #[cfg(target_os = "android")]
            android_insets: ([0.0; 4], None, egui::Vec2::ZERO),
            #[cfg(target_os = "android")]
            last_cutout_mode: "",
            #[cfg(target_os = "android")]
            ribbon_focused_id: None,
            discord_rpc: crate::discord_rpc::DiscordRpc::default(),
            discord_prompt_open: !rustudio_core::rustudio_settings::discord_prompt_seen()
                || (rustudio_core::rustudio_settings::discord_rpc_enabled()
                    && rustudio_core::rustudio_settings::discord_tokens()
                        .discord_access_token
                        .is_empty()
                    && rustudio_core::rustudio_settings::discord_tokens()
                        .discord_refresh_token
                        .is_empty()),
            prev_discord_rpc_enabled: rustudio_core::rustudio_settings::discord_rpc_enabled(),
            discord_ui_dirty: true,
            last_discord_ui_sync: None,
            #[cfg(target_os = "android")]
            last_memory_doing: (0, false, String::new()),
            last_theme_gen: theme::generation(),
            refresh_hz: display_refresh_hz(),
            cpu_usage: None,
        }
    }
}

#[cfg(target_os = "android")]
impl RustudioApp {
    /// Polls Android window insets (system bars + display cutout) via JNI,
    /// converting physical pixels to logical egui points and publishing them
    /// to the engine's GUI safe-area insets.
    fn poll_android_insets(&mut self, ctx: &egui::Context) {
        let size = ctx.viewport_rect().size();
        let due = self.android_insets.1.is_none_or(|t| t.elapsed() >= std::time::Duration::from_millis(250))
            || self.android_insets.2 != size;
        if !due {
            return;
        }
        self.android_insets.1 = Some(Instant::now());
        self.android_insets.2 = size;
        if let Ok(ins) = crate::android::jni::window_insets() {
            let ppp = ctx.pixels_per_point().max(0.5);
            let left = (ins.left.max(0) as f32) / ppp;
            let top = (ins.top.max(0) as f32) / ppp;
            let right = (ins.right.max(0) as f32) / ppp;
            let bottom = (ins.bottom.max(0) as f32) / ppp;
            self.android_insets.0 = [left, top, right, bottom];
            rustudio_engine::runtime::domains::gui_input::set_device_safe_insets(left, top, right, bottom);
        }
    }
}

/// The display's refresh rate (Android asks the Display; 0 elsewhere:
/// unknown, taken as 60 where a budget is needed).
fn display_refresh_hz() -> f32 {
    #[cfg(target_os = "android")]
    {
        match crate::android::jni::display_refresh_rate() {
            Ok(hz) if hz > 1.0 => {
                log::info!("display: {hz:.0} Hz");
                hz
            }
            Ok(_) => 0.0,
            Err(e) => {
                log::info!("display refresh rate unknown: {e}");
                0.0
            }
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        0.0
    }
}

// ------------------------------------------------------------------ logging

impl Editor {
    pub fn push_log(&mut self, level: Level, text: impl Into<String>) {
        let text = text.into();
        match level {
            Level::Info => log::info!(target: "rustudio::editor", "{text}"),
            Level::Warn => log::warn!(target: "rustudio::editor", "{text}"),
            Level::Error => log::error!(target: "rustudio::editor", "{text}"),
        }
        self.game.push_log(level, text);
        self.flush_output_changes();
    }

    pub fn info(&mut self, text: impl Into<String>) {
        self.push_log(Level::Info, text);
    }

    pub(crate) fn flush_output_changes(&mut self) {
        if std::mem::take(&mut self.game.log_cleared) {
            self.output_view.log_cleared();
        }
        let drained = std::mem::take(&mut self.game.log_drained);
        if drained != 0 {
            self.output_view.log_drained(drained);
        }
    }

    /// The plugin store's frame: startup loads, folder watching, Roblox jobs;
    /// its lines go to Output.
    pub fn plugins_tick(&mut self) {
        let client = self.game.account.shared_client();
        let host_on = self.plugins.enabled();
        if let Some(b) = self.plugin_store.runtime.bridge() {
            b.host_enabled = host_on;
        }
        self.plugin_store.tick(client, self.game.frame_no);
        // The store's loads / unloads / reloads, applied to the host.
        let cmds = self.plugin_store.runtime.bridge().map(|b| std::mem::take(&mut b.cmds)).unwrap_or_default();
        for cmd in cmds {
            use crate::plugin_store::runtime::{host_source, RtCmd};
            match cmd {
                RtCmd::Load(src) | RtCmd::Reload(src) => {
                    let known = self.plugin_store.runtime.bridge().and_then(|b| b.ids.get(&src.id).copied());
                    let host_path = |h: &crate::plugin_host::PluginHost, pid| {
                        h.loaded().into_iter().find(|i| i.id == pid).and_then(|i| i.source.path().map(|p| p.to_path_buf()))
                    };
                    let r = match known {
                        // Same file (an edit): the host reads it again. (A
                        // subfolder .lua is an in-memory tree: no path, so
                        // it is loaded anew below.)
                        Some(pid) if host_path(&self.plugins, pid).as_deref() == Some(src.path.as_path()) => {
                            self.plugins.reload(pid);
                            Ok(pid)
                        }
                        // Another file (an update) or an in-memory tree: unload, load anew.
                        Some(pid) => {
                            self.plugins.unload(pid);
                            host_source(&src).and_then(|h| self.plugins.load(h))
                        }
                        None => host_source(&src).and_then(|h| self.plugins.load(h)),
                    };
                    let Some(b) = self.plugin_store.runtime.bridge() else { continue; };
                    match r {
                        Ok(pid) => {
                            b.ids.insert(src.id.clone(), pid);
                        }
                        Err(e) => {
                            b.ids.remove(&src.id);
                            b.loaded.retain(|l| *l != src.id);
                            self.push_log(Level::Error, format!("Plugin {} failed to load: {e}", src.id));
                        }
                    }
                }
                RtCmd::Unload(id) => {
                    if let Some(pid) = self.plugin_store.runtime.bridge().and_then(|b| b.ids.remove(&id)) {
                        self.plugins.unload(pid);
                    }
                }
            }
        }
        for l in std::mem::take(&mut self.plugin_store.lines) {
            let level = match l.level {
                crate::plugin_store::watcher::Level::Info => Level::Info,
                crate::plugin_store::watcher::Level::Warn => Level::Warn,
                crate::plugin_store::watcher::Level::Error => Level::Error,
            };
            self.push_log(level, l.text);
        }
    }

    /// Manage Plugins, permission prompts, Publish as Plugin.
    pub fn plugins_ui(&mut self, ctx: &egui::Context) {
        let client = self.game.account.shared_client();
        crate::plugin_store::ui::show(ctx, &mut self.plugin_store, client);
        if std::mem::take(&mut self.plugin_store.ui.request_import_file) {
            self.open_local_plugin_file_picker();
        }
        // Plugin menus (ShowAsync), Customize Shortcuts, bound plugin keys.
        self.plugin_popups(ctx);
        self.customize_shortcuts_window(ctx);
        self.plugin_shortcut_keys(ctx);
        // Dialogs plugins opened (src/plugin_host/prompts.rs).
        crate::plugin_host::prompts::ui(ctx, &self.game.doc);
    }
    pub fn warn(&mut self, t: impl Into<String>) {
        self.push_log(Level::Warn, t)
    }
    pub fn error(&mut self, t: impl Into<String>) {
        self.push_log(Level::Error, t)
    }
}

// ------------------------------------------------------------------ actions

impl Editor {
    /// A Roblox TextBox has the keyboard: the game's in Play, or a plugin
    /// GUI's (a widget's, CoreGui's). The soft keyboard comes up for it
    /// (src/android/keyboard.rs).
    #[cfg(target_os = "android")]
    pub fn textbox_focused(&self) -> bool {
        (self.game.play.is_some()
            && (self.game.gui.focus.is_some() || rustudio_engine::gui::share().focus.is_some()))
            || self.plugin_ui.has_text_focus()
    }

    pub fn set_document(&mut self, doc: Document) {
        self.reset_cloud_save_dialogs();
        self.ui.anim.clear_transient_caches();
        let rs = self.game.render_state.clone();
        self.game.trim_memory(rs.as_ref(), false);
        self.autosave.pending_recovery = None;
        // Another document closes the open project (open_project sets it again).
        self.project = None;
        crate::project_config::set_active(None);
        self.document_tabs_reset = true;
        self.ui.insert_popup = None;
        self.last_selection.clear();
        self.marquee_base.clear();
        self.ui.dock_moves.clear();
        self.ui.panel_requests.retain(|(tab, _)| !matches!(tab, Tab::Script(_)));
        self.ui.minimized_tabs.retain(|tab| !matches!(tab, Tab::Script(_)));
        self.ui.minimize_requests.retain(|tab| !matches!(tab, Tab::Script(_)));
        self.ui.restore_requests.retain(|tab| !matches!(tab, Tab::Script(_)));
        self.ui.expand_toggle_requests.retain(|tab| !matches!(tab, Tab::Script(_)));
        self.ui.anim = Default::default();
        self.game.reset_place_resources();
        self.toolbox.thumbs.clear_mem();
        self.game.doc = doc;
        rustudio_engine::bytecode_cache::prewarm(
            rustudio_engine::bytecode_cache::collect_script_sources(&self.game.doc),
        );
        self.game.edit_audio.reset();
        self.game.gui.on_document_changed();
        self.game.scene = Scene::default();
        self.drag = None;
        self.hover = None;
        self.open_script.clear();
        self.scripts = Default::default();
        self.explorer = ExplorerState::default();
        self.explorer.expand_defaults(&self.game.doc);
        if !self.game.use_saved_camera() {
            self.frame_all();
        }
        // Plugins run in the place that's open: the
        // old place's go, the new place gets them all.
        self.plugin_store.on_place_opened();
        self.builtin_tools = rustudio_core::rustudio_settings::BuiltinToolChoices::from_settings();
        if self.builtin_tools.use_roblox(rustudio_core::rustudio_settings::BuiltinTool::Draggers) {
            if matches!(self.tool, Tool::Select | Tool::Move | Tool::Scale | Tool::Rotate) {
                self.tool = Tool::None;
            }
        } else if self.tool == Tool::None {
            self.tool = Tool::Select;
        }
        if !self.builtin_tools.use_native(rustudio_core::rustudio_settings::BuiltinTool::RigBuilder) {
            self.chars.open = false;
        }
        if !self.builtin_tools.use_native(rustudio_core::rustudio_settings::BuiltinTool::TerrainEditor) {
            self.terrain_ed.tool = None;
        }
        if self.harness.plugins_started && !self.harness.no_plugins {
            self.plugins.replace_builtins(self.builtin_tools);
            if self.builtin_tools.use_roblox(rustudio_core::rustudio_settings::BuiltinTool::ViewSelector) {
                self.plugins.wake_plugin_by_name("ViewSelector");
            }
        }
    }


    pub fn open_path(&mut self, path: PathBuf) {
        // (the start counts as settled 20 s after this: android/storage.rs)
        #[cfg(target_os = "android")]
        crate::android::storage::opening(&path);
        // File > Recent remembers what a person opens (not test runs).
        let harness = self.harness.run.screenshot.is_some()
            || self.harness.selftest.is_some()
            || self.harness.run.bench.is_some()
            || self.harness.ui_shots.is_some();
        if !harness && path.exists() {
            crate::studio_ui::remember_recent(&mut self.ui, &path);
        }
        // A copy downloaded from Roblox (places/<id>/origin.json beside it):
        // assets are asked for in that place's context, as when opened from
        // Roblox. RUSTUDIO_PLACE_CONTEXT (harness) wins.
        if std::env::var_os("RUSTUDIO_PLACE_CONTEXT").is_none() {
            let origin = path.parent().map(|d| d.join("origin.json"));
            let place = origin
                .and_then(|o| std::fs::read_to_string(o).ok())
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .and_then(|v| v.get("place_id")?.as_u64())
                .unwrap_or(0);
            rustudio_account::session::set_place_context(place);
        }
        // A project folder, or a project file itself.
        if path.is_dir() {
            return self.open_folder(path, false);
        }
        if crate::project::name_of(&path).ends_with(".project.json") {
            return self.open_project(&path);
        }
        // Free the open place's GPU / cached data before the next one is read,
        // and warn when the device looks short on memory for a big file.
        #[cfg(target_os = "android")]
        {
            let rs = self.game.render_state.clone();
            self.game.trim_memory(rs.as_ref(), false);
            self.game.reset_place_resources();
            rustudio_core::heap::trim();
            if let (Ok(m), Some(dev)) = (std::fs::metadata(&path), crate::android::memory::device_memory()) {
                // ~10x the file is a guess: calibrate it from the `memory:` log lines.
                let need_mb = (m.len() / 1_048_576) * 10;
                if need_mb + dev.threshold_mb > dev.available_mb {
                    self.warn(format!(
                        "This place may need about {need_mb} MB; the device has {} MB free. It may be closed by Android.",
                        dev.available_mb
                    ));
                }
            }
        }
        match Document::open(&path) {
            Ok(d) => {
                let n = d.dom.descendants().count();
                rustudio_core::load_trace::mark("document built");
                self.set_document(d);
                if !harness {
                    self.autosave.check_local_recovery(&path);
                }
                rustudio_core::load_trace::mark(&format!("opened ({n} instances)"));
                self.info(format!("Opened {} ({n} instances)", path.display()));
            }
            Err(e) => self.show_import_error("Could Not Open File", format!("Could not open {}: {e}", path.display())),
        }
    }

    /// A project folder: its project file (asks which one when there are
    /// several and `ask`, else default.project.json or the first).
    pub fn open_folder(&mut self, dir: PathBuf, ask: bool) {
        let files = crate::project::project_files(&dir);
        match files.len() {
            0 => self.error(format!("{} has no *.project.json", dir.display())),
            1 => self.open_project(&files[0].clone()),
            _ if ask => self.project_choice = Some((dir, files)),
            _ => self.open_project(&files[0].clone()),
        }
    }

    pub fn open_project(&mut self, file: &std::path::Path) {
        match crate::project_sync::open(file) {
            Ok((doc, mut st)) => {
                let n = doc.dom.descendants().count();
                let warnings = std::mem::take(&mut st.warnings);
                let place = st
                    .place
                    .as_ref()
                    .map(|p| format!(", place {}", p.display()))
                    .unwrap_or_else(|| ", no place file (an empty DataModel under it)".into());
                let synced = st.map.len();
                self.set_document(doc);
                crate::project_config::set_active(Some(st.config.clone()));
                self.project = Some(st);
                self.info(format!(
                    "Opened project \"{}\" from {} ({n} instances, {synced} from files{place})",
                    self.project.as_ref().map(|p| p.name.as_str()).unwrap_or(""),
                    file.display()
                ));
                for w in warnings.iter().take(20) {
                    self.warn(format!("Project: {w}"));
                }
                if warnings.len() > 20 {
                    self.warn(format!("Project: {} more warnings", warnings.len() - 20));
                }
            }
            Err(e) => self.error(format!("Could not open project {}: {e}", file.display())),
        }
    }

    /// Once a frame: edits to synced instances go to their files, and files
    /// changed on disk come into the place (in edit mode; during Play they
    /// wait until Play stops).
    pub fn project_tick(&mut self) {
        let Some(mut st) = self.project.take() else { return };
        let playing = self.game.play.is_some();
        if !playing && self.game.doc.id == st.doc_id {
            st.write_back(&mut self.game.doc);
        }
        if let Some(changed) = st.poll_disk() {
            if playing {
                st.reapply_after_play = true;
            } else if self.game.doc.id == st.doc_id {
                let n = st.reconcile(&mut self.game.doc);
                if n > 0 {
                    st.sourcemap_dirty = true;
                    let mut names: Vec<String> = changed
                        .iter()
                        .filter_map(|p| p.strip_prefix(&st.root).ok().map(|x| x.display().to_string()))
                        .collect();
                    names.sort();
                    names.truncate(4);
                    self.info(format!("Project: {n} instance(s) updated from disk ({})", names.join(", ")));
                }
            }
        }
        if !playing && st.reapply_after_play && self.game.doc.id == st.doc_id {
            st.reapply_after_play = false;
            let n = st.reconcile(&mut self.game.doc);
            self.info(format!("Project: {n} instance(s) updated from files changed during Play"));
        }
        if !st.log.is_empty() {
            st.sourcemap_dirty = true;
        }
        if st.sourcemap_dirty && !playing && self.game.doc.id == st.doc_id {
            st.update_sourcemap(&self.game.doc);
        }
        for l in std::mem::take(&mut st.log) {
            self.info(format!("Project: {l}"));
        }
        for w in std::mem::take(&mut st.warnings) {
            self.warn(format!("Project: {w}"));
        }
        self.project = Some(st);
    }

    /// Ctrl+S with a project: synced instances are already in their files;
    /// the place file is written only when something outside the mapped
    /// paths changed (so an untouched project saves nothing).
    pub(crate) fn save_project(&mut self) {
        let Some(mut st) = self.project.take() else { return };
        if self.game.play.is_none() {
            st.write_back(&mut self.game.doc);
        }
        let dirty = st.place_dirty;
        let place = st.place.clone();
        self.project = Some(st);
        match (dirty, place) {
            (false, _) => {
                self.game.doc.mark_saved_at(self.game.doc.revision);
                self.info("Saved: every synced file is up to date; nothing outside them changed");
            }
            (true, Some(p)) => {
                self.save_to(p);
                if let Some(st) = self.project.as_mut() {
                    st.place_dirty = false;
                }
            }
            (true, None) => self.save_as(),
        }
    }

    pub fn open_folder_dialog(&mut self) {
        use crate::file_dialog::{Kind, Purpose};
        self.dialogs.start(Purpose::OpenFolder, crate::file_dialog::Request::new(), Kind::PickFolder);
    }

    /// A file dialog closed: act on its answer.
    pub fn poll_file_dialogs(&mut self) {
        use crate::file_dialog::Purpose;
        if let Some((purpose, paths)) = self.dialogs.poll_multi() {
            if !paths.is_empty() {
                match purpose {
                    Purpose::AssetManagerImport => self.asset_manager_import_files(paths),
                    Purpose::ImportLocalPlugin => self.import_local_plugins_from(paths),
                    _ => {}
                }
            }
        }
        let Some((purpose, path)) = self.dialogs.poll() else {
            return;
        };
        let Some(path) = path else {
            return;
        };
        match purpose {
            Purpose::OpenPlace => {
                if Self::is_model_file(&path) {
                    self.insert_model_file_into(path, Some(self.game.doc.default_parent()));
                } else {
                    self.open_path(path);
                }
            }
            Purpose::OpenFolder => self.open_folder(path, true),
            Purpose::SaveAs => self.save_to(path),
            Purpose::InsertModel(parent) => self.insert_model_file_into(path, parent),
            Purpose::SaveSelection(sel) => match self.game.doc.save_selection_to(&sel, &path) {
                Ok(()) => self.info(format!("Saved selection to {}", path.display())),
                Err(e) => self.error(format!("Save failed: {e}")),
            },
            Purpose::SaveLocalPlugin(sel) => {
                self.game.doc.selection = sel;
                self.save_local_plugin_to(path);
            }
            Purpose::TerrainImage { height } => self.load_import_image(path, height),
            Purpose::FileSyncProject => self.file_sync.pick = path.display().to_string(),
            Purpose::ProjectParent => {
                if let Some(d) = self.project_export.as_mut() {
                    d.parent = path.display().to_string();
                }
            }
            Purpose::AssetManagerImport => self.asset_manager_import_files(vec![path]),
            Purpose::TemplateAdd | Purpose::TemplateThumb(_) | Purpose::TemplateReplace(_) => self.start_template_file(&purpose, path),
            Purpose::ImportLocalPlugin => self.import_local_plugins_from(vec![path]),
            Purpose::Import3D => {
                let fmt = Self::sniff_model_format(&path);
                if matches!(fmt, "rbxm" | "rbxmx" | "rbxl" | "rbxlx") {
                    self.insert_model_file_into(path, None);
                } else {
                    self.import_3d_settings.pending_path = Some(path);
                }
            }
            Purpose::ImportAnimation => self.import_animation_file(path),
            Purpose::ImportImage => self.import_image_file(path),
            Purpose::ImportAudio => self.import_audio_file(path),
            Purpose::ImportScript => self.import_script_file(path),
            Purpose::ExportObj(sel) => {
                let parts = crate::export_3d::collect_parts(&self.game.doc, &self.game.scene, &sel);
                if parts.is_empty() {
                    self.warn("Nothing to export (no parts in selection)");
                } else {
                    match crate::export_3d::write_obj(&path, &parts) {
                        Ok(()) => self.info(format!("Exported {} part(s) to {}", parts.len(), path.display())),
                        Err(e) => self.error(format!("OBJ export failed: {e}")),
                    }
                }
            }
            Purpose::ExportGltf(sel) => {
                let parts = crate::export_3d::collect_parts(&self.game.doc, &self.game.scene, &sel);
                if parts.is_empty() {
                    self.warn("Nothing to export (no parts in selection)");
                } else {
                    match crate::export_3d::write_gltf(&path, &parts) {
                        Ok(()) => self.info(format!("Exported {} part(s) to {}", parts.len(), path.display())),
                        Err(e) => self.error(format!("glTF export failed: {e}")),
                    }
                }
            }
            Purpose::ImportXmlTheme => match theme::import_xml_theme_from_path(&path) {
                Ok(imported) => {
                    theme::set_active(&imported.id);
                    if let Some(ctx) = &self.dialogs.ctx {
                        theme::apply_to_egui(ctx);
                        ctx.request_repaint();
                    }
                    let msg = format!("Imported and applied theme \"{}\"", imported.name);
                    crate::studio_settings::set_theme_status(&msg, false);
                    self.info(msg);
                }
                Err(e) => {
                    let msg = format!("Failed to import XML theme: {e}");
                    crate::studio_settings::set_theme_status(&msg, true);
                    self.error(msg);
                }
            },
            Purpose::ExportXmlThemeDocs => match theme::export_xml_documentation_to_path(&path) {
                Ok(()) => {
                    let msg = format!("Exported XML theme guide to {}", path.display());
                    crate::studio_settings::set_theme_status(&msg, false);
                    self.info(msg);
                }
                Err(e) => {
                    let msg = format!("Failed to export XML theme guide: {e}");
                    crate::studio_settings::set_theme_status(&msg, true);
                    self.error(msg);
                }
            },
        }
    }

    /// Renders and polls the Asset Picker modal each frame and commits any
    /// chosen `rbxassetid://...` value back to the target instance(s).
    pub fn asset_picker_ui(&mut self, ctx: &egui::Context) {
        if !self.asset_picker.open {
            return;
        }
        let session = self.game.account.shared_client().and_then(|c| {
            c.try_lock()
                .ok()
                .and_then(|g| g.as_ref().map(|cl| cl.session.downloader()))
        });
        if let Some(apply) = self.asset_picker.show(ctx, session) {
            self.apply_asset_picker(apply);
        }
    }

    /// Commits an Asset Picker selection to the target instance(s) with proper
    /// undo recording and paired-property syncing (`AudioContent`/`SoundId`/`Asset`,
    /// `MeshContent`/`MeshId`).
    pub fn apply_asset_picker(&mut self, apply: crate::asset_picker::PickerApply) {
        use rbx_dom_weak::types::{Content, Variant};
        use rbx_dom_weak::ustr;

        let target = apply.target;
        let uri = apply.uri;
        let prop_name = target.prop_name;
        let content_val = Variant::Content(Content::from(uri.clone()));
        let cid_val = Variant::ContentId(uri.clone().into());

        let mut changes = Vec::new();
        for &r in &target.targets {
            let Some(class) = self.game.doc.class_of(r) else {
                continue;
            };
            let cl = class.as_str();
            match prop_name.as_str() {
                "AudioContent" | "SoundId" | "Asset" if matches!(cl, "Sound" | "AudioPlayer") => {
                    changes.push((r, ustr("AudioContent"), content_val.clone()));
                    if cl == "Sound" {
                        changes.push((r, ustr("SoundId"), cid_val.clone()));
                    } else {
                        changes.push((r, ustr("Asset"), cid_val.clone()));
                    }
                }
                "MeshContent" | "MeshId" => {
                    if crate::properties::has_prop(cl, "MeshContent") {
                        changes.push((r, ustr("MeshContent"), content_val.clone()));
                    }
                    if crate::properties::has_prop(cl, "MeshId") {
                        changes.push((r, ustr("MeshId"), cid_val.clone()));
                    }
                }
                _ => {
                    if crate::properties::has_prop(cl, &prop_name) {
                        let val = if target.is_content_variant {
                            content_val.clone()
                        } else {
                            cid_val.clone()
                        };
                        changes.push((r, ustr(&prop_name), val));
                    }
                }
            }
        }

        if !changes.is_empty() {
            self.game
                .doc
                .set_props(&format!("Set {prop_name}"), changes, None);
            if uri.is_empty() {
                self.info(format!("Cleared {prop_name}"));
            } else {
                self.info(format!("Set {prop_name} to {uri}"));
            }
        }
    }

    /// File > New / Ctrl+N: Studio's Baseplate template as Studio opens it
    /// (start_page/templates.rs), its editor camera at the template's saved
    /// Camera.
    pub fn new_place(&mut self) {
        self.set_document(crate::start_page::templates::baseplate());
        self.info("New place created");
    }

    pub fn open_dialog(&mut self) {
        use crate::file_dialog::{Kind, Purpose};
        let d = crate::file_dialog::Request::new().add_filter("Roblox place or model", &["rbxl", "rbxlx", "rbxm", "rbxmx"]);
        self.dialogs.start(Purpose::OpenPlace, d, Kind::PickFile);
    }

    pub fn save(&mut self) {
        if self.project.is_some() {
            return self.save_project();
        }
        // A local copy of a Team Create place saves to a file.
        if self.game.doc.cloud.as_ref().is_some_and(|o| o.local_copy) {
            return match self.game.doc.path.clone() {
                Some(p) => self.save_to(p),
                None => self.save_as(),
            };
        }
        // A place opened from Roblox: Ctrl+S is Save to Roblox, as in Studio.
        if self.game.doc.cloud.is_some() || self.live_team_create_ids().is_some() {
            return self.save_cloud(rustudio_account::VersionType::Saved, false);
        }
        match self.game.doc.path.clone() {
            Some(p) => self.save_to(p),
            None => self.save_as(),
        }
    }

    pub fn save_as(&mut self) {
        let (name, exts): (&str, &[&str]) = match self.game.doc.kind {
            DocKind::Place => ("Roblox place", &["rbxl", "rbxlx"]),
            DocKind::Model => ("Roblox model", &["rbxm", "rbxmx"]),
        };
        let default = match self.game.doc.kind {
            DocKind::Place => "place.rbxl",
            DocKind::Model => "model.rbxm",
        };
        use crate::file_dialog::{Kind, Purpose};
        let d = crate::file_dialog::Request::new().add_filter(name, exts).set_file_name(default);
        self.dialogs.start(Purpose::SaveAs, d, Kind::SaveFile);
    }

    pub fn save_to(&mut self, p: PathBuf) {
        let prev_key = crate::autosave::RecoveryKey::for_doc(&self.game.doc);
        match self.game.doc.save_to(&p) {
            Ok(()) => {
                crate::autosave::clear_recovery(&prev_key);
                crate::autosave::clear_for_doc(&self.game.doc);
                self.autosave.note_saved(self.game.doc.id, self.game.doc.revision);
                crate::studio_ui::remember_recent(&mut self.ui, &p);
                self.info(format!("Saved {}", p.display()));
            }
            Err(e) => {
                let msg = format!("Save failed ({}): {e}", p.display());
                self.error(msg.clone());
                self.cloud.save_error = Some(msg);
            }
        }
    }

    /// Reads up to 4 KiB from `path` and sniffs its model/3D format from magic
    /// bytes (handling extensionless Android SAF cached files), falling back to extension.
    pub(crate) fn sniff_model_format(path: &std::path::Path) -> &'static str {
        use std::io::Read;
        let mut buf = [0u8; 4096];
        let n = std::fs::File::open(path)
            .and_then(|mut f| f.read(&mut buf))
            .unwrap_or(0);
        Self::detect_model_format(path, &buf[..n])
    }

    pub(crate) fn is_model_file(path: &std::path::Path) -> bool {
        if let Some((kind, _)) = Document::kind_for(path) {
            return kind == rustudio_core::doc::DocKind::Model;
        }
        use std::io::Read;
        let mut buf = [0u8; 4096];
        let n = std::fs::File::open(path)
            .and_then(|mut f| f.read(&mut buf))
            .unwrap_or(0);
        let head = &buf[..n];
        let fmt = Self::detect_model_format(path, head);
        if matches!(fmt, "glb" | "gltf" | "obj" | "fbx" | "stl" | "ply" | "mesh" | "zip") {
            return true;
        }
        // For extensionless XML Roblox files, treat as a model unless it declares Workspace.
        if matches!(fmt, "rbxm" | "rbxmx") && !head.starts_with(b"<roblox!") {
            return !head.windows(17).any(|w| w == br#"class="Workspace""#);
        }
        false
    }

    pub(crate) fn show_import_error(&mut self, title: impl Into<String>, msg: impl Into<String>) {
        let msg = msg.into();
        self.error(msg.clone());
        self.import_error = Some((title.into(), msg));
    }

    pub(crate) fn resolved_tab_title(&self, tab: &Tab) -> String {
        match tab {
            Tab::Plugin(n) => self.plugin_widget_title(*n),
            _ => tab.title().to_string(),
        }
    }

    pub fn insert_from_file(&mut self) {
        self.insert_from_file_into(None);
    }

    /// Detects the model or 3D mesh format from magic bytes first (so Android SAF
    /// cached files with generic or stripped extensions still import cleanly),
    /// falling back to the file extension or OBJ/mesh parser probe.
    pub(crate) fn detect_model_format(path: &std::path::Path, bytes: &[u8]) -> &'static str {
        if bytes.starts_with(b"glTF") {
            return "glb";
        }
        if bytes.starts_with(b"PK\x03\x04") {
            return "zip";
        }
        if bytes.starts_with(b"<roblox") {
            return "rbxm";
        }
        if rustudio_core::fbx::is_fbx(bytes) {
            return "fbx";
        }
        if bytes.starts_with(b"version 1.")
            || bytes.starts_with(b"version 2.")
            || bytes.starts_with(b"version 3.")
            || bytes.starts_with(b"version 4.")
            || bytes.starts_with(b"version 5.")
            || bytes.starts_with(b"version 6.")
            || bytes.starts_with(b"version 7.")
        {
            return "mesh";
        }
        let no_bom = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        let trimmed = no_bom
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .map(|i| &no_bom[i..])
            .unwrap_or(&[]);
        if trimmed.starts_with(b"<roblox") {
            return "rbxm";
        }
        if trimmed.starts_with(b"<?xml")
            && trimmed[..trimmed.len().min(512)]
                .windows(7)
                .any(|w| w == b"<roblox")
        {
            return "rbxm";
        }
        if trimmed.starts_with(b"{") && trimmed.windows(7).any(|w| w == b"\"asset\"") {
            return "gltf";
        }
        if trimmed.starts_with(b"ply\n") || trimmed.starts_with(b"ply\r\n") {
            return "ply";
        }
        if trimmed.starts_with(b"solid")
            && trimmed.get(5).is_some_and(|b| b.is_ascii_whitespace())
            && trimmed[..trimmed.len().min(4096)]
                .windows(12)
                .any(|w| w.eq_ignore_ascii_case(b"facet normal"))
        {
            return "stl";
        }
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            if ext.eq_ignore_ascii_case("glb") {
                return "glb";
            }
            if ext.eq_ignore_ascii_case("gltf") {
                return "gltf";
            }
            if ext.eq_ignore_ascii_case("obj") {
                return "obj";
            }
            if ext.eq_ignore_ascii_case("fbx") {
                return "fbx";
            }
            if ext.eq_ignore_ascii_case("stl") {
                return "stl";
            }
            if ext.eq_ignore_ascii_case("ply") {
                return "ply";
            }
            if ext.eq_ignore_ascii_case("mesh") {
                return "mesh";
            }
            if ext.eq_ignore_ascii_case("rbxm") {
                return "rbxm";
            }
            if ext.eq_ignore_ascii_case("rbxmx") {
                return "rbxmx";
            }
            if ext.eq_ignore_ascii_case("rbxl") {
                return "rbxl";
            }
            if ext.eq_ignore_ascii_case("rbxlx") {
                return "rbxlx";
            }
        }
        if bytes.len() >= 84 {
            let tri_count = u32::from_le_bytes(bytes[80..84].try_into().unwrap()) as usize;
            if tri_count > 0
                && tri_count
                    .checked_mul(50)
                    .and_then(|n| n.checked_add(84))
                    == Some(bytes.len())
            {
                return "stl";
            }
        }
        if rustudio_core::mesh::parse(bytes).is_ok() {
            return "mesh";
        }
        ""
    }

    pub fn insert_from_file_into(&mut self, parent: Option<Ref>) {
        use crate::file_dialog::{Kind, Purpose};
        let d = crate::file_dialog::Request::new()
            .set_title("Insert from File")
            .add_filter(
                "Models & 3D files",
                &["rbxm", "rbxmx", "rbxl", "rbxlx", "glb", "gltf", "obj", "fbx", "stl", "ply", "mesh", "zip"],
            );
        self.dialogs.start(Purpose::InsertModel(parent), d, Kind::PickFile);
    }

    pub(crate) fn insert_model_file(&mut self, path: PathBuf) {
        self.insert_model_file_into(path, None);
    }

    pub(crate) fn insert_model_file_into(&mut self, path: PathBuf, explicit_parent: Option<Ref>) {
        match std::fs::read(&path) {
            Ok(bytes) => {
                let fmt = Self::detect_model_format(&path, &bytes);
                if matches!(fmt, "glb" | "gltf" | "obj" | "fbx" | "stl" | "ply" | "mesh" | "zip") {
                    self.import_3d_file(path);
                    return;
                }
                // Unless an explicit parent was requested from Explorer, insert into Workspace
                // rather than an arbitrarily selected non-Workspace service (e.g. ReplicatedStorage).
                let parent = explicit_parent
                    .filter(|&r| self.game.doc.exists(r))
                    .map(|target| {
                        if target == self.game.doc.dom.root_ref() {
                            self.game.doc.default_parent()
                        } else {
                            target
                        }
                    })
                    .unwrap_or_else(|| self.game.doc.default_parent());
                match Document::decode(&bytes) {
                    Ok(dom) => {
                        let roots = dom.root().children().to_vec();
                        let refs = self.game.doc.paste_dom_groups(
                            dom,
                            vec![(roots, parent)],
                            "Insert from file",
                        );
                        if refs.is_empty() {
                            self.show_import_error(
                                "Model Import Failed",
                                format!("Model {} contained no insertable objects", path.display()),
                            );
                        } else {
                            if self.start.visible {
                                self.start.visible = false;
                            }
                            // Reposition inserted BaseParts in front of the camera above ground
                            // if their combined AABB center is > 128 studs away or below Y = 0.
                            let mut part_refs: Vec<(Ref, rbx_dom_weak::types::CFrame)> = Vec::new();
                            let mut min_all = Vec3::splat(f32::MAX);
                            let mut max_all = Vec3::splat(f32::MIN);
                            let mut stack: Vec<Ref> = refs.clone();
                            while let Some(r) = stack.pop() {
                                if let Some(inst) = self.game.doc.dom.get_by_ref(r) {
                                    stack.extend_from_slice(inst.children());
                                    if doc::is_a(&inst.class, "BasePart") {
                                        if let Some(rbx_dom_weak::types::Variant::CFrame(cf)) =
                                            inst.properties.get(&rbx_dom_weak::ustr("CFrame"))
                                        {
                                            let pos = Vec3::new(cf.position.x, cf.position.y, cf.position.z);
                                            if pos.is_finite() {
                                                let half = match inst.properties.get(&rbx_dom_weak::ustr("Size")) {
                                                    Some(rbx_dom_weak::types::Variant::Vector3(s))
                                                        if s.x.is_finite() && s.y.is_finite() && s.z.is_finite() =>
                                                    {
                                                        Vec3::new(s.x.abs(), s.y.abs(), s.z.abs()) * 0.5
                                                    }
                                                    _ => Vec3::splat(1.0),
                                                };
                                                min_all = min_all.min(pos - half);
                                                max_all = max_all.max(pos + half);
                                                part_refs.push((r, *cf));
                                            }
                                        }
                                    }
                                }
                            }
                            if !part_refs.is_empty() && min_all.is_finite() && max_all.is_finite() {
                                let center = (min_all + max_all) * 0.5;
                                let cam_pos = self.game.cam.pos;
                                if center.distance(cam_pos) > 128.0 || center.y < 0.0 {
                                    let extent = (max_all - min_all).max(Vec3::splat(0.5));
                                    let radius = (extent.length() * 0.5).max(1.0);
                                    let dist = (radius * 2.5).clamp(8.0, 64.0);
                                    let target_pt = cam_pos + self.game.cam.forward() * dist;
                                    let min_center_y = extent.y * 0.5 + 0.5;
                                    let target_center =
                                        Vec3::new(target_pt.x, target_pt.y.max(min_center_y), target_pt.z);
                                    let delta = target_center - center;
                                    let changes: Vec<_> =
                                        part_refs
                                            .into_iter()
                                            .map(|(r, cf)| {
                                                let moved = rbx_dom_weak::types::CFrame::new(
                                                    rbx_dom_weak::types::Vector3::new(
                                                        cf.position.x + delta.x,
                                                        cf.position.y + delta.y,
                                                        cf.position.z + delta.z,
                                                    ),
                                                    cf.orientation,
                                                );
                                                (
                                                    r,
                                                    rbx_dom_weak::ustr("CFrame"),
                                                    rbx_dom_weak::types::Variant::CFrame(moved),
                                                )
                                            })
                                            .collect();
                                    self.game.doc.set_props("Place inserted model", changes, None);
                                }
                            }
                            let mut first_anim_clip: Option<Ref> = None;
                            let mut anim_clip_count = 0usize;
                            let mut clip_stack = refs.clone();
                            while let Some(cr) = clip_stack.pop() {
                                if let Some(ci) = self.game.doc.dom.get_by_ref(cr) {
                                    if matches!(ci.class.as_str(), "KeyframeSequence" | "CurveAnimation") {
                                        if first_anim_clip.is_none() {
                                            first_anim_clip = Some(cr);
                                        }
                                        anim_clip_count += 1;
                                    } else {
                                        clip_stack.extend_from_slice(ci.children());
                                    }
                                }
                            }
                            if let Some(clip_r) = first_anim_clip {
                                self.select_imported_clip(clip_r);
                            }
                            self.explorer.expanded.insert(parent);
                            if anim_clip_count > 0 {
                                self.info(format!(
                                    "Inserted {} object(s) ({} animation clip(s)) from {}",
                                    refs.len(),
                                    anim_clip_count,
                                    path.display()
                                ));
                            } else {
                                self.info(format!(
                                    "Inserted {} object(s) from {}",
                                    refs.len(),
                                    path.display()
                                ));
                            }
                            self.select(refs);
                        }
                    }
                    Err(e) => {
                        self.show_import_error(
                            "Model Import Failed",
                            format!("Could not decode Roblox model {}: {e}", path.display()),
                        );
                    }
                }
            }
            Err(e) => self.show_import_error("Model Import Failed", format!("{}: {e}", path.display())),
        }
    }

    pub fn save_selection(&mut self) {
        if self.game.doc.selection.is_empty() {
            self.warn("Select something to save as a model");
            return;
        }
        use crate::file_dialog::{Kind, Purpose};
        let d = crate::file_dialog::Request::new().add_filter("Roblox model", &["rbxm", "rbxmx"]).set_file_name("model.rbxm");
        self.dialogs.start(Purpose::SaveSelection(self.game.doc.selection.clone()), d, Kind::SaveFile);
    }

    pub fn import_3d_dialog(&mut self) {
        use crate::file_dialog::{Kind, Purpose};
        let d = crate::file_dialog::Request::new()
            .set_title("Import 3D Model")
            .add_filter(
                "3D & Roblox Models",
                &["glb", "gltf", "obj", "fbx", "stl", "ply", "mesh", "zip", "rbxm", "rbxmx", "rbxl", "rbxlx"],
            );
        self.dialogs.start(Purpose::Import3D, d, Kind::PickFile);
    }

    pub fn export_obj_dialog(&mut self) {
        use crate::file_dialog::{Kind, Purpose};
        let base = self.game.doc.title.trim();
        let file = if base.is_empty() { "scene.obj".into() } else { format!("{base}.obj") };
        let d = crate::file_dialog::Request::new()
            .set_title("Export as .obj")
            .add_filter("Wavefront OBJ", &["obj"])
            .set_file_name(&file);
        self.dialogs.start(Purpose::ExportObj(self.game.doc.selection.clone()), d, Kind::SaveFile);
    }

    pub fn export_gltf_dialog(&mut self) {
        use crate::file_dialog::{Kind, Purpose};
        let base = self.game.doc.title.trim();
        let file = if base.is_empty() { "scene.glb".into() } else { format!("{base}.glb") };
        let d = crate::file_dialog::Request::new()
            .set_title("Export as glTF")
            .add_filter("glTF Binary / JSON", &["glb", "gltf"])
            .set_file_name(&file);
        self.dialogs.start(Purpose::ExportGltf(self.game.doc.selection.clone()), d, Kind::SaveFile);
    }

    pub(crate) fn import_3d_file(&mut self, path: PathBuf) {
        use rbx_dom_weak::types::{CFrame, Color3, Color3uint8, Content, Matrix3, Variant, Vector3};
        use std::sync::atomic::{AtomicU64, Ordering};
        static IMPORT_SEQ: AtomicU64 = AtomicU64::new(1);

        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                self.show_import_error("3D Import Failed", format!("Could not read {}: {e}", path.display()));
                return;
            }
        };
        let fmt = Self::detect_model_format(&path, &bytes);
        if matches!(fmt, "rbxm" | "rbxmx" | "rbxl" | "rbxlx") {
            self.insert_model_file_into(path, None);
            return;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("ImportedMesh")
            .to_string();
        let parent = self.game.doc.default_parent();
        let seq = IMPORT_SEQ.fetch_add(1, Ordering::Relaxed);

        // Spawn imported models right in front of the current camera and cleanly
        // above Y = 0 so small models are never buried inside the Baseplate or
        // placed off-screen.
        let import_scale = self.import_3d_settings.scale.clamp(0.001, 100.0);
        let import_anchored = self.import_3d_settings.anchored;
        let import_pbr = self.import_3d_settings.import_pbr;
        let insert_at_camera = self.import_3d_settings.insert_at_camera;
        let cam_pos = self.game.cam.pos;
        let cam_fwd = self.game.cam.forward();
        let placement_offset = |min_all: Vec3, max_all: Vec3| -> Vec3 {
            if !insert_at_camera {
                return Vec3::ZERO;
            }
            let extent = ((max_all - min_all) * import_scale).max(Vec3::splat(0.001));
            let radius = (extent.length() * 0.5).max(0.5);
            let dist = (radius * 3.0).clamp(6.0, 60.0);
            let target = cam_pos + cam_fwd * dist;
            let min_center_y = extent.y * 0.5 + 0.5;
            let target_center = Vec3::new(target.x, target.y.max(min_center_y), target.z);
            target_center - ((min_all + max_all) * 0.5 * import_scale)
        };

        let mut registered_tex: std::collections::HashMap<[u8; 32], String> =
            std::collections::HashMap::new();
        let mut register_tex_dedup = |prefix: &str, data: &[u8]| -> String {
            let hash = *blake3::hash(data).as_bytes();
            registered_tex
                .entry(hash)
                .or_insert_with(|| {
                    let mut hex = String::with_capacity(16);
                    for b in &hash[..8] {
                        use std::fmt::Write;
                        let _ = write!(&mut hex, "{b:02x}");
                    }
                    let id = format!("rbxtemp://rustudio/import/{prefix}/{seq}/{hex}");
                    let is_png = data.starts_with(b"\x89PNG\r\n\x1a\n");
                    let is_jpeg = data.len() >= 3 && data[0] == 0xFF && data[1] == 0xD8 && data[2] == 0xFF;
                    let bytes_out = if is_png || is_jpeg {
                        data.to_vec()
                    } else {
                        crate::import_studio::normalize_image_bytes(std::path::Path::new("tex"), data.to_vec())
                            .map(|(_, norm)| norm)
                            .unwrap_or_else(|_| data.to_vec())
                    };
                    rustudio_core::assets::register_generated(&id, bytes_out);
                    id
                })
                .clone()
        };
        let mut split_mr_cache: std::collections::HashMap<([u8; 32], u32, u32), Option<(String, String)>> =
            std::collections::HashMap::new();

        match fmt {
            "obj" => match rustudio_core::mesh::parse_obj_scene(&bytes, path.parent()) {
                Ok(parts) if !parts.is_empty() => {
                    let mut min_all = Vec3::splat(f32::MAX);
                    let mut max_all = Vec3::splat(f32::MIN);
                    for part in &parts {
                        if part.mesh.min.is_finite() && part.mesh.max.is_finite() {
                            min_all = min_all.min(part.mesh.min);
                            max_all = max_all.max(part.mesh.max);
                        }
                    }
                    let offset = if min_all.is_finite() && max_all.is_finite() {
                        placement_offset(min_all, max_all)
                    } else {
                        Vec3::ZERO
                    };
                    let container = if parts.len() > 1 {
                        Some(self.game.doc.insert(parent, InstanceBuilder::new("Model").with_name(stem.clone())))
                    } else {
                        None
                    };
                    let target_parent = container.unwrap_or(parent);
                    let mut inserted = Vec::new();
                    for (i, part) in parts.iter().enumerate() {
                        if part.mesh.positions.len() < 3 {
                            continue;
                        }
                        let size = ((part.mesh.max - part.mesh.min) * import_scale).max(Vec3::splat(0.001));
                        let centre = (part.mesh.max + part.mesh.min) * 0.5;
                        let pos = centre * import_scale + offset;
                        let centered: Vec<Vec3> = part.mesh.positions.iter().map(|pt| (*pt - centre) * import_scale).collect();
                        let mesh_id = format!("rbxtemp://rustudio/import/obj/{seq}/{i}");
                        let colors_u8: Vec<[u8; 4]> = part
                            .mesh
                            .colors
                            .iter()
                            .map(|c| {
                                [
                                    (c.x.clamp(0.0, 1.0) * 255.0).round() as u8,
                                    (c.y.clamp(0.0, 1.0) * 255.0).round() as u8,
                                    (c.z.clamp(0.0, 1.0) * 255.0).round() as u8,
                                    (c.w.clamp(0.0, 1.0) * 255.0).round() as u8,
                                ]
                            })
                            .collect();
                        let v2 = crate::export_3d::mesh_data_to_v2_colored(
                            &centered,
                            &part.mesh.normals,
                            &part.mesh.uvs,
                            &colors_u8,
                        );
                        rustudio_core::assets::register_generated(&mesh_id, v2);
                        let part_name = if parts.len() == 1 { stem.clone() } else { part.name.clone() };
                        let default_color = if part.diffuse_texture.is_some() || !part.mesh.colors.is_empty() {
                            [1.0, 1.0, 1.0]
                        } else {
                            [163.0 / 255.0, 162.0 / 255.0, 165.0 / 255.0]
                        };
                        let color = part.color.unwrap_or(default_color);
                        let color_u8 = Color3uint8::new(
                            (color[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                            (color[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                            (color[2].clamp(0.0, 1.0) * 255.0).round() as u8,
                        );
                        let mut builder = InstanceBuilder::new("MeshPart")
                            .with_name(part_name)
                            .with_property("MeshId", Variant::ContentId(mesh_id.clone().into()))
                            .with_property("MeshContent", Variant::Content(Content::from_uri(mesh_id)))
                            .with_property("Size", Vector3::new(size.x, size.y, size.z))
                            .with_property("InitialSize", Vector3::new(size.x, size.y, size.z))
                            .with_property("MeshSize", Vector3::new(size.x, size.y, size.z))
                            .with_property(
                                "CFrame",
                                CFrame::new(Vector3::new(pos.x, pos.y, pos.z), Matrix3::identity()),
                            )
                            .with_property("Color", color_u8)
                            .with_property("Anchored", import_anchored);
                        if part.transparency > 0.001 {
                            builder = builder.with_property("Transparency", part.transparency.clamp(0.0, 1.0));
                        }
                        let mut color_tex_id: Option<String> = None;
                        if let Some(tex) = &part.diffuse_texture {
                            let tid = register_tex_dedup("obj", tex);
                            color_tex_id = Some(tid.clone());
                            builder = builder
                                .with_property("TextureID", Variant::ContentId(tid.clone().into()))
                                .with_property("TextureContent", Variant::Content(Content::from_uri(tid)));
                        }
                        let part_ref = self.game.doc.insert(target_parent, builder);
                        if import_pbr
                            && (part.normal_texture.is_some()
                                || part.roughness_texture.is_some()
                                || part.metalness_texture.is_some()
                                || part.emissive_texture.is_some())
                        {
                            let mut sa = InstanceBuilder::new("SurfaceAppearance").with_name("SurfaceAppearance");
                            if let Some(cid) = &color_tex_id {
                                sa = sa
                                    .with_property("ColorMap", Variant::ContentId(cid.clone().into()))
                                    .with_property("ColorMapContent", Variant::Content(Content::from_uri(cid.clone())));
                            }
                            if let Some(c) = part.color {
                                sa = sa.with_property("Color", Color3::new(c[0], c[1], c[2]));
                            }
                            if let Some(norm) = &part.normal_texture {
                                let nid = register_tex_dedup("obj_n", norm);
                                sa = sa
                                    .with_property("NormalMap", Variant::ContentId(nid.clone().into()))
                                    .with_property("NormalMapContent", Variant::Content(Content::from_uri(nid)));
                            }
                            if let Some(rough) = &part.roughness_texture {
                                let rid = register_tex_dedup("obj_r", rough);
                                sa = sa
                                    .with_property("RoughnessMap", Variant::ContentId(rid.clone().into()))
                                    .with_property("RoughnessMapContent", Variant::Content(Content::from_uri(rid)));
                            }
                            if let Some(metal) = &part.metalness_texture {
                                let mid = register_tex_dedup("obj_m", metal);
                                sa = sa
                                    .with_property("MetalnessMap", Variant::ContentId(mid.clone().into()))
                                    .with_property("MetalnessMapContent", Variant::Content(Content::from_uri(mid)));
                            }
                            if let Some(em) = &part.emissive_texture {
                                let eid = register_tex_dedup("obj_e", em);
                                sa = sa.with_property("EmissiveMaskContent", Variant::Content(Content::from_uri(eid)));
                            }
                            let _ = self.game.doc.insert(part_ref, sa);
                        }
                        inserted.push(part_ref);
                    }
                    rustudio_core::assets::bump_mesh_generation();
                    self.explorer.expanded.insert(parent);
                    if let Some(c) = container {
                        self.explorer.expanded.insert(c);
                        self.select(vec![c]);
                    } else if !inserted.is_empty() {
                        self.select(inserted.clone());
                    }
                    if self.start.visible { self.start.visible = false; }
                 
