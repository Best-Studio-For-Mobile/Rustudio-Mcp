//! The open document: a Roblox DOM plus undo/redo, selection and the edit
//! operations every panel and tool goes through.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use glam::Vec3;
use rbx_dom_weak::types::{CFrame, Color3uint8, Enum, Ref, Variant, Vector3};
use rbx_dom_weak::{ustr, InstanceBuilder, Ustr, WeakDom};
use rbx_reflection::ClassTag;

use crate::mech;
use crate::math::Xform;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocKind {
    /// `.rbxl` / `.rbxlx`: the root is the DataModel.
    Place,
    /// `.rbxm` / `.rbxmx`: the root's children are the model's top-level items.
    Model,
}

#[derive(Debug, Clone)]
pub enum Change {
    Prop {
        r: Ref,
        name: Ustr,
        old: Option<Variant>,
        new: Option<Variant>,
    },
    Name {
        r: Ref,
        old: String,
        new: String,
    },
    Parent {
        r: Ref,
        old: Ref,
        new: Ref,
    },
    /// Forward: the instance lives in the DOM under `parent`.
    Create {
        r: Ref,
        parent: Ref,
    },
    /// Forward: the instance lives in limbo.
    Remove {
        r: Ref,
        parent: Ref,
    },
    /// A script moved an instance from outside the DataModel (`old`, none
    /// for a parentless one) into it (doc_history.rs): undo takes it out
    /// again, keeping it alive for the script.
    Enter {
        r: Ref,
        old: Ref,
        new: Ref,
    },
    /// A script destroyed the instance: the step has it, but nothing can
    /// bring it back (Studio's undo leaves Parent nil and locked).
    Destroy {
        r: Ref,
    },
}

/// One entry in a document's change journal.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mark {
    /// A property (or the Name) of an instance changed.
    Prop(Ref, Ustr),
    /// An instance was created, reparented, removed or destroyed: its whole
    /// subtree must be re-checked.
    Tree(Ref),
}

/// Who reads a journal (each keeps its own position).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reader {
    Scene = 0,
    Physics = 1,
    /// Script world queries (raycasts, region queries).
    Query = 2,
    /// A project folder's file write-back (src/project.rs).
    Project = 3,
    /// The client's own joints (crates/rustudio-physics/src/client_joints.rs).
    ClientJoints = 4,
    /// The SurfaceGuis / BillboardGuis under Workspace (crates/rustudio-engine/src/gui_input.rs).
    Gui = 5,
    /// FindFirstChild's name index (crates/rustudio-engine/src/runtime.rs).
    Children = 6,
    /// The lights under Workspace (crates/rustudio-render/src/lighting.rs).
    Lights = 7,
    /// The client DataModel's anchored parts its LocalScripts move
    /// (crates/rustudio-physics/src/physics.rs follow_client).
    ClientPhysics = 8,
    /// ParticleEmitters, Beams and Trails under Workspace (crates/rustudio-render/src/effects.rs).
    Effects = 9,
    /// Outgoing Team Create edits.
    TeamCreate = 10,
    /// CollectionService's tag index (crates/rustudio-engine/src/runtime_ext.rs GetTagged).
    Tags = 11,
    /// Sounds, audio / video instances and Wires (crates/rustudio-engine/src/domains/media.rs).
    Media = 12,
    /// Motors and IKControls (crates/rustudio-engine/src/domains/anim.rs).
    Anim = 13,
    /// GUI boxes scripts listen to (runtime_ext::fire_layout_changes).
    Layout = 14,
    /// The studio solver's connector descriptions (physics_joints.rs studio_constraints).
    SolverJoints = 15,
    /// Parts inside drawn ViewportFrames (scene.rs `Scene::viewport_frames`).
    VfScene = 16,
    /// The edit-mode plugin runtime's view of edits made outside it
    /// (src/plugin_host/edit_sync.rs).
    Plugins = 17,
    /// The plugins' GUIs: dock widgets and CoreGui in the edit viewport
    /// (src/plugin_host/widgets_ui.rs).
    PluginGui = 18,
    /// The Highlights the editor's 3D view draws (src/viewport.rs).
    Highlights = 19,
    /// The Humanoids Play drives besides the player's (src/play_npc.rs).
    Npcs = 20,
    /// The Play worker's presentation document (rustudio-render/src/snapshot.rs).
    RenderSnapshot = 21,
    /// Animator bindings to joints and bones in a rig.
    AnimatorBindings = 22,
    /// Server-side anchored / AnimationController rigs posed from Motor6D.Transform.
    ServerJoints = 23,
    /// Edit-mode Sound preview playback and on-demand Sound loading
    /// (crates/rustudio-player/src/edit_audio.rs).
    EditAudio = 24,
}

const JOURNAL_READERS: usize = Reader::EditAudio as usize + 1;

/// What a reader gets back: everything changed (rebuild), or the new marks.
pub enum Marks {
    All,
    Some(Vec<Mark>),
}

/// Change journal: lets the scene and physics update only what changed.
struct Journal {
    /// Sequence number of `marks[0]`.
    base: u64,
    marks: Vec<Mark>,
    /// Spatial queries can be idle through many unrelated UI or script
    /// changes. Retain only marks the query cache consumes until its next
    /// read. None means its next read must rebuild.
    query: Option<Vec<Mark>>,
    /// Selector inputs can outlive the general journal between GUI steps.
    styles: Option<Vec<Mark>>,
    /// Next sequence number each reader wants; None = hasn't read yet.
    read: [Option<u64>; JOURNAL_READERS],
    /// The joint graph's position (crates/rustudio-engine/src/domains/world_part.rs), read through
    /// `&self`: 0 = not reading, else the next sequence number + 1.
    graph_pos: std::sync::atomic::AtomicU64,
}

static NEXT_DOC_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct Command {
    pub label: String,
    pub changes: Vec<Change>,
    merge_key: Option<String>,
    at: Instant,
    /// Selection when the command was made; undo restores it.
    sel_before: Vec<Ref>,
    /// Selection right before it was undone; redo restores it.
    sel_after: Vec<Ref>,
    /// A ChangeHistoryService recording's display name (the editor shows it).
    display: Option<String>,
}

pub struct Document {
    pub dom: WeakDom,
    /// Removed instances wait here so undo can bring them back with the same refs.
    limbo: WeakDom,
    pub kind: DocKind,
    pub path: Option<PathBuf>,
    pub title: String,
    /// The place on Roblox this document is (opened from Roblox, round 27):
    /// Ctrl+S saves a new version there, Play reports its ids.
    pub cloud: Option<rustudio_account::CloudOrigin>,
    undo: Vec<Command>,
    redo: Vec<Command>,
    /// Bumped on every change; the renderer and panels cache against it.
    pub revision: u64,
    saved_revision: u64,
    pub selection: Vec<Ref>,
    /// Unique per document (a play copy gets a new one).
    pub id: u64,
    /// Bumped when instances are added, moved, removed or renamed.
    pub tree_revision: u64,
    /// Bumped when tree structure or style-relevant properties (Name, Tags,
    /// Attributes, Selector, Priority, StyleSheet) change.
    pub style_revision: u64,
    journal: Journal,
    /// ChangeHistoryService's state (doc_history.rs).
    history: history::History,
}

#[path = "doc_history.rs"]
mod history;
pub use history::{studio_step_name, FinishOp, HistoryEvent};

/// Studio's default for a property missing from a place file, where it
/// isn't the reflection database's: Lighting.Brightness reads 1 in Studio and
/// 1.981 from the database (round 21, terrain corpus place: its sun was twice
/// Studio's).
/// The Name a new instance of `class` gets: the name each class's
/// constructor gives it (Studio 0.748: the post effects pass
/// it to their shared base constructor Studio, e.g. Studio passes
/// "DepthOfField"; the rest by the same scan of creatable constructors),
/// else the class name. Team Create leaves Name out when it is this, and
/// `Instance.new` and Insert Object give it (a place saved from Studio
/// agrees: 1,069 of its 1,076 SpecialMeshes are "Mesh", so `part.Mesh`
/// finds the mesh a script made with `Instance.new("SpecialMesh")`).
/// Services stay as their class: RunService's real Name is "Run Service",
/// but `game.RunService` resolves by child name (runtime.rs `index_routed`
/// has no class fallback); `game["Run Service"]` finds it through
/// mech::service_class_for_name. The same table is in rustudio_net::model
/// (that crate can't depend on this one; src/live_sync.rs keeps the two
/// equal).
pub fn default_instance_name(class: &str) -> &str {
    match class {
        "BindableEvent" => "Event",
        "BindableFunction" => "Function",
        "WedgePart" => "Wedge",
        "CornerWedgePart" => "CornerWedge",
        "UnionOperation" => "Union",
        "BloomEffect" => "Bloom",
        "BlurEffect" => "Blur",
        "ColorCorrectionEffect" => "ColorCorrection",
        "ColorGradingEffect" => "ColorGrading",
        "DepthOfFieldEffect" => "DepthOfField",
        "SunRaysEffect" => "SunRays",
        "TouchTransmitter" => "TouchInterest",
        // Measured 2026-11-21: Instance.new(class).Name in Studio for every
        // creatable class (measured in Studio).
        "AnimationGraphDefinition" | "AnimationNodeDefinition" | "AnimationValueNodeDefinition" |
        "AnimationValueOutputDefinition" | "Annotation" | "AudioSearchParams" |
        "BubbleChatMessageProperties" | "CompositeValueCurve" | "CurveAnimation" |
        "DataStoreGetOptions" | "DataStoreIncrementOptions" | "DataStoreOptions" |
        "DataStoreSetOptions" | "EulerRotationCurve" | "ExperienceInviteOptions" | "FloatCurve" |
        "GetTextBoundsParams" | "HiddenSurfaceRemovalAsset" | "HumanoidController" | "MarkerCurve" |
        "PartOperationAsset" | "PluginAction" | "ReflectionMetadata" | "ReflectionMetadataCallbacks" |
        "ReflectionMetadataClass" | "ReflectionMetadataClasses" | "ReflectionMetadataEnum" |
        "ReflectionMetadataEnumItem" | "ReflectionMetadataEnums" | "ReflectionMetadataEvents" |
        "ReflectionMetadataFunctions" | "ReflectionMetadataMember" | "ReflectionMetadataProperties" |
        "ReflectionMetadataYieldFunctions" | "RotationCurve" | "StateMachineTransitionDefinition" |
        "TeleportOptions" | "TextChatMessageProperties" | "ValueCurve" | "Vector3Curve" |
        "VehicleController" | "VisualizationMode" | "VisualizationModeCategory" | "WorkspaceAnnotation" => "Instance",
        "BinaryStringValue" | "BoolValue" | "BrickColorValue" | "CFrameValue" | "Color3Value" |
        "IntValue" | "NumberValue" | "ObjectValue" | "RayValue" | "StringValue" | "Vector3Value" => "Value",
        "BlockMesh" | "FileMesh" | "SpecialMesh" => "Mesh",
        "Pants" | "Shirt" => "Clothing",
        "BodyColors" => "Body Colors",
        "GeneratedFolder" => "Folder",
        "IntersectOperation" => "Intersection",
        "NegateOperation" => "NegativePart",
        "NumberPose" => "Pose",
        "ShirtGraphic" => "Shirt Graphic",
        "TrussPart" => "Truss",
        _ => class,
    }
}

/// The attribute Studio leaves on Lighting once it has turned a place's
/// Technology into LightingStyle / PrioritizeLightingQuality (its unified
/// lighting migration); with it set, nothing is derived again.
pub const LIGHTING_MIGRATED_ATTRIBUTE: &str = "RBX_LightingTechnologyUnifiedMigration";

/// Lighting's LightingStyle (0 Realistic, 1 Soft) and
/// PrioritizeLightingQuality when the instance stores none. Already migrated
/// (LIGHTING_MIGRATED_ATTRIBUTE true, as every Team Create server's Lighting
/// is): the constructor's values, Realistic and true (0.744 Studio
/// stores 0 at and 1 at, the fields getters Studio and
/// Studio read). Not migrated (older files): Studio's migration from
/// Technology: Future → Realistic, true; ShadowMap → Soft, true; anything
/// else → Soft, false (measured too: MECHANICS.md "LightingStyle default").
pub fn lighting_style_default(inst: &rbx_dom_weak::Instance) -> (u32, bool) {
    let migrated = match inst.properties.get(&ustr("Attributes")) {
        Some(Variant::Attributes(a)) => matches!(a.get(LIGHTING_MIGRATED_ATTRIBUTE), Some(Variant::Bool(true))),
        _ => false,
    };
    if migrated {
        return (0, true);
    }
    let tech = match inst.properties.get(&ustr("Technology")) {
        Some(Variant::Enum(e)) => e.to_u32(),
        _ => crate::mech::TECHNOLOGY_SOFT[1],
    };
    (u32::from(crate::mech::TECHNOLOGY_SOFT.contains(&tech)), crate::mech::TECHNOLOGY_QUALITY.contains(&tech))
}

pub fn studio_default(class: &str, name: &str) -> Option<Variant> {
    if let Some(v) = constructor_default(class, name) {
        return Some(v);
    }
    match (class, name) {
        ("Lighting", "Brightness") => Some(Variant::Float32(crate::mech::LIGHTING_BRIGHTNESS_DEFAULT)),
        // Roblox Studio defaults for Lighting post-processing effects, sky/clouds, and light sources.
        ("BloomEffect", "Enabled") => Some(Variant::Bool(true)),
        ("BloomEffect", "Intensity") => Some(Variant::Float32(0.4)),
        ("BloomEffect", "Size") => Some(Variant::Float32(24.0)),
        ("BloomEffect", "Threshold") => Some(Variant::Float32(0.95)),
        ("BlurEffect", "Enabled") => Some(Variant::Bool(true)),
        ("BlurEffect", "Size") => Some(Variant::Float32(24.0)),
        ("ColorCorrectionEffect", "Enabled") => Some(Variant::Bool(true)),
        ("ColorCorrectionEffect", "Brightness") => Some(Variant::Float32(0.0)),
        ("ColorCorrectionEffect", "Contrast") => Some(Variant::Float32(0.0)),
        ("ColorCorrectionEffect", "Saturation") => Some(Variant::Float32(0.0)),
        ("ColorCorrectionEffect", "TintColor") => Some(Variant::Color3(rbx_dom_weak::types::Color3::new(1.0, 1.0, 1.0))),
        ("DepthOfFieldEffect", "Enabled") => Some(Variant::Bool(true)),
        ("DepthOfFieldEffect", "FarIntensity") => Some(Variant::Float32(0.75)),
        ("DepthOfFieldEffect", "FocusDistance") => Some(Variant::Float32(0.05)),
        ("DepthOfFieldEffect", "InFocusRadius") => Some(Variant::Float32(10.0)),
        ("DepthOfFieldEffect", "NearIntensity") => Some(Variant::Float32(0.75)),
        ("SunRaysEffect", "Enabled") => Some(Variant::Bool(true)),
        ("SunRaysEffect", "Intensity") => Some(Variant::Float32(0.25)),
        ("SunRaysEffect", "Spread") => Some(Variant::Float32(1.0)),
        ("Atmosphere", "Density") => Some(Variant::Float32(0.395)),
        ("Atmosphere", "Offset") => Some(Variant::Float32(0.0)),
        ("Atmosphere", "Glare") => Some(Variant::Float32(0.0)),
        ("Atmosphere", "Haze") => Some(Variant::Float32(0.0)),
        ("Atmosphere", "Color") => Some(Variant::Color3(rbx_dom_weak::types::Color3::new(199.0 / 255.0, 170.0 / 255.0, 107.0 / 255.0))),
        ("Atmosphere", "Decay") => Some(Variant::Color3(rbx_dom_weak::types::Color3::new(92.0 / 255.0, 60.0 / 255.0, 13.0 / 255.0))),
        ("Clouds", "Enabled") => Some(Variant::Bool(true)),
        ("Clouds", "Cover") => Some(Variant::Float32(0.5)),
        ("Clouds", "Density") => Some(Variant::Float32(0.7)),
        ("Highlight", "Enabled") => Some(Variant::Bool(true)),
        ("Highlight", "FillColor") => Some(Variant::Color3(rbx_dom_weak::types::Color3::new(1.0, 0.0, 0.0))),
        ("Highlight", "FillTransparency") => Some(Variant::Float32(0.5)),
        ("Highlight", "OutlineColor") => Some(Variant::Color3(rbx_dom_weak::types::Color3::new(1.0, 1.0, 1.0))),
        ("Highlight", "OutlineTransparency") => Some(Variant::Float32(0.0)),
        ("Highlight", "DepthMode") => Some(Variant::Enum(rbx_dom_weak::types::Enum::from_u32(0))),
        ("Clouds", "Color") => Some(Variant::Color3(rbx_dom_weak::types::Color3::new(1.0, 1.0, 1.0))),
        ("PointLight", "Enabled") => Some(Variant::Bool(true)),
        ("PointLight", "Brightness") => Some(Variant::Float32(1.0)),
        ("PointLight", "Range") => Some(Variant::Float32(8.0)),
        ("PointLight", "Color") => Some(Variant::Color3(rbx_dom_weak::types::Color3::new(1.0, 1.0, 1.0))),
        ("SpotLight", "Enabled") => Some(Variant::Bool(true)),
        ("SpotLight", "Brightness") => Some(Variant::Float32(1.0)),
        ("SpotLight", "Range") => Some(Variant::Float32(16.0)),
        ("SpotLight", "Angle") => Some(Variant::Float32(90.0)),
        ("SpotLight", "Color") => Some(Variant::Color3(rbx_dom_weak::types::Color3::new(1.0, 1.0, 1.0))),
        ("SurfaceLight", "Enabled") => Some(Variant::Bool(true)),
        ("SurfaceLight", "Brightness") => Some(Variant::Float32(1.0)),
        ("SurfaceLight", "Range") => Some(Variant::Float32(16.0)),
        ("SurfaceLight", "Angle") => Some(Variant::Float32(90.0)),
        ("SurfaceLight", "Color") => Some(Variant::Color3(rbx_dom_weak::types::Color3::new(1.0, 1.0, 1.0))),
        ("Sky", "CelestialBodiesShown") => Some(Variant::Bool(true)),
        ("Sky", "MoonAngularSize") => Some(Variant::Float32(11.0)),
        ("Sky", "SunAngularSize") => Some(Variant::Float32(21.0)),
        ("Sky", "StarCount") => Some(Variant::Int32(3000)),
        // Studio's UICorner default; the reflection database has none, and
        // files saved at the default leave it out (Place B's index UI).
        ("UICorner", "CornerRadius") => Some(Variant::UDim(rbx_dom_weak::types::UDim::new(0.0, 8))),
        ("UIBlur", "Enabled") => Some(Variant::Bool(true)),
        ("UIBlur", "Color") => Some(Variant::Color3(rbx_dom_weak::types::Color3::new(1.0, 1.0, 1.0))),
        ("UIBlur", "Strength") => Some(Variant::Enum(rbx_dom_weak::types::Enum::from_u32(2))),
        ("UIBlur", "Transparency") => Some(Variant::Float32(0.0)),
        ("UIShadow", "Enabled") => Some(Variant::Bool(true)),
        ("UIShadow", "ShowBehindParent") => Some(Variant::Bool(true)),
        ("UIShadow", "Transparency") => Some(Variant::Float32(0.5)),
        ("UIShadow", "Color") => Some(Variant::Color3(rbx_dom_weak::types::Color3::new(0.0, 0.0, 0.0))),
        ("UIShadow", "BlurRadius") => Some(Variant::UDim(rbx_dom_weak::types::UDim::new(0.0, 8))),
        ("UIShadow", "Offset") => Some(Variant::UDim2(rbx_dom_weak::types::UDim2::new(rbx_dom_weak::types::UDim::new(0.0, 0), rbx_dom_weak::types::UDim::new(0.0, 4)))),
        ("UIShadow", "Spread") => Some(Variant::UDim2(rbx_dom_weak::types::UDim2::new(rbx_dom_weak::types::UDim::new(0.0, 0), rbx_dom_weak::types::UDim::new(0.0, 0)))),
        ("Path2D", "Visible") => Some(Variant::Bool(true)),
        ("Path2D", "Thickness") => Some(Variant::Float32(1.0)),
        ("Path2D", "Color3") => Some(Variant::Color3(rbx_dom_weak::types::Color3::new(0.0, 0.0, 0.0))),
        ("Path2D", "ZIndex") => Some(Variant::Int32(1)),
        ("Path2D", "Closed") => Some(Variant::Bool(false)),
        ("UIDragDetector", "Selectable") => Some(Variant::Bool(true)),
        ("UIGradient", "Scale") => Some(Variant::Float32(1.0)),
        ("Model", "Scale") => Some(Variant::Float32(1.0)),
        (c, "Scale") if is_a(c, "Model") => Some(Variant::Float32(1.0)),
        ("UIGradient", "Type") => Some(Variant::Enum(rbx_dom_weak::types::Enum::from_u32(0))),
        ("UIGradient", "TileMode") => Some(Variant::Enum(rbx_dom_weak::types::Enum::from_u32(0))),
        // Every instance's (a plugin reads false: ); the
        // reflection database has no default.
        (_, "RobloxLocked") => Some(Variant::Bool(false)),
        // Every instance's: the empty set (Studio reads an empty
        // SecurityCapabilities; the reflection database has no default).
        (_, "Capabilities") => Some(Variant::SecurityCapabilities(rbx_dom_weak::types::SecurityCapabilities::from_bits(0))),
        // The other BaseParts are Smooth on every face from the constructor
        // (measured: MeshPart, CornerWedgePart, UnionOperation …; Part and
        // its kin are in constructor_default); the reflection database still
        // has the old Studs top / Inlet bottom. TrussPart keeps its own.
        (
            c,
            "TopSurface" | "BottomSurface" | "FrontSurface" | "BackSurface" | "LeftSurface" | "RightSurface",
        ) if c != "TrussPart" && is_a(c, "BasePart") => {
            Some(Variant::Enum(rbx_dom_weak::types::Enum::from_u32(0)))
        }
        _ => None,
    }
}

/// A property's class default, as `Document::prop` reads a missing one
/// (Studio's measured values first, then the reflection database's, its
/// serialized name followed). It is also what a Team Create server leaves out
/// of a record.
pub fn class_default(class: &str, name: &str) -> Option<Variant> {
    prop_plan(ustr(class), ustr(name)).and_then(|p| p.fixed.clone())
}

/// What `Instance.new(class)` reads in Studio where the reflection
/// database's default (or, for classes newer than it, the API stubs') is
/// wrong. A Team Create server leaves a property out of a record when it
/// equals this value, so the live model reads the same through it.
/// Measured 2026-11-21 in Studio for every creatable class, compared with a
/// bare rustudio instance (measuring Studio lists any
/// difference left); services (Lighting, Terrain) from the Team Create mass
/// test: values the server omitted that Studio reads.
pub fn constructor_default(class: &str, name: &str) -> Option<Variant> {
    use rbx_dom_weak::types::{Content, ContentId, Enum};
    const SMOOTH: u32 = 0;
    const STUDS: u32 = 3;
    const INLET: u32 = 4;
    let id = |s: &str| Some(Variant::ContentId(ContentId::from(s.to_string())));
    match (class, name) {
        // The Part constructor's Studs top / Inlet bottom (Insert Part makes
        // them Smooth: new_part); WedgePart has an Inlet bottom only.
        ("Part" | "Seat" | "SpawnLocation" | "VehicleSeat" | "Terrain", "TopSurface") => Some(Variant::Enum(Enum::from_u32(STUDS))),
        ("WedgePart", "TopSurface") => Some(Variant::Enum(Enum::from_u32(SMOOTH))),
        ("Part" | "Seat" | "SpawnLocation" | "VehicleSeat" | "Terrain" | "WedgePart", "BottomSurface") => {
            Some(Variant::Enum(Enum::from_u32(INLET)))
        }
        // The constructor's (and the reflection database's) false; Studio's
        // new-place template turns it on (Document::new_place does too).
        ("Lighting", "GlobalShadows") => Some(Variant::Bool(false)),
        ("AdGui", "Active" | "AutoLocalize" | "EnableVideoAds" | "Enabled" | "ResetOnSpawn") => Some(Variant::Bool(true)),
        ("AdGui", "Face") => Some(Variant::Enum(Enum::from_u32(5))), // Front
        ("AdGui", "FallbackImageContent") => Some(Variant::Content(Content::none())),
        ("AudioDeviceInput", "Active") => Some(Variant::Bool(false)),
        ("AudioSearchParams", "MaxDuration") => Some(Variant::Int32(i32::MAX)),
        ("AvatarAccessoryRules", n) if n.ends_with("AccessoryOverride") => Some(Variant::Int64(-1)),
        ("AvatarAnimationRules", n) if n.ends_with("AnimationOverride") => Some(Variant::Int64(-1)),
        ("AvatarBodyRules", n) if n.ends_with("Override") => Some(Variant::Int64(-1)),
        // (Not the Classic* / *Shoes ones: Studio can't read those.)
        (
            "AvatarClothingRules",
            "DressSkirtAccessoryOverride" | "JacketAccessoryOverride" | "PantsAccessoryOverride" | "ShirtAccessoryOverride"
            | "ShortsAccessoryOverride" | "SweaterAccessoryOverride" | "TShirtAccessoryOverride",
        ) => Some(Variant::Int64(-1)),
        ("Camera" | "ViewportCamera", "OrthographicSize") => Some(Variant::Float32(35.0)),
        ("ViewportCamera", "ViewStretch") => Some(Variant::Float32(1.0)),
        // An asset number, not a content id.
        ("CharacterMesh", "MeshId" | "BaseTextureId" | "OverlayTextureId") => Some(Variant::Int64(0)),
        ("DataStoreGetOptions", "UseCache") => Some(Variant::Bool(true)),
        ("DebuggerWatch", "Expression") => Some(Variant::String(String::new())),
        ("GetTextBoundsParams", "Size") => Some(Variant::Float32(20.0)),
        ("ScrollingFrame", "TopImage") => id("rbxasset://textures/ui/Scroll/scroll-top.png"),
        ("ScrollingFrame", "MidImage") => id("rbxasset://textures/ui/Scroll/scroll-middle.png"),
        ("ScrollingFrame", "BottomImage") => id("rbxasset://textures/ui/Scroll/scroll-bottom.png"),
        ("SurfaceAppearance", "SurfaceSlot") => Some(Variant::Int32(-1)),
        _ => None,
    }
}

/// The instance-independent part of `Document::prop`'s fallback chain.
struct PropPlan {
    stored_as: Option<Ustr>,
    twin: Option<Ustr>,
    /// Studio's or the reflection database's default (or the empty id of a
    /// content property): returned before the XML twin is looked at.
    fixed: Option<Variant>,
    xml: Ustr,
    xml_default: Option<Variant>,
    upper: Option<String>,
}

/// None when the class isn't in the reflection database (prop gives None).
fn prop_plan(class: Ustr, key: Ustr) -> Option<std::rc::Rc<PropPlan>> {
    thread_local! {
        static PLANS: std::cell::RefCell<rustc_hash::FxHashMap<(Ustr, Ustr), Option<std::rc::Rc<PropPlan>>>> =
            Default::default();
    }
    if let Some(p) = PLANS.with(|m| m.borrow().get(&(class, key)).cloned()) {
        return p;
    }
    let name = key.as_str();
    let plan = (|| {
        let db = db();
        let Some(c) = db.classes.get(class.as_str()) else {
            // Newer than the reflection database: only a measured default.
            return Some(std::rc::Rc::new(PropPlan {
                stored_as: None,
                twin: None,
                fixed: Some(studio_default(class.as_str(), name)?),
                xml: ustr(&format!("{name}_XML")),
                xml_default: None,
                upper: None,
            }));
        };
        let stored_as = db.superclasses_iter(c).find_map(|c| match &c.properties.get(name)?.kind {
            rbx_reflection::PropertyKind::Canonical {
                serialization: rbx_reflection::PropertySerialization::SerializesAs(alt),
            } => Some(alt.to_string()),
            _ => None,
        });
        let twin = content_twin(name);
        let fixed = studio_default(class.as_str(), name)
            .or_else(|| {
                db.find_default_property(c, name)
                    .or_else(|| stored_as.as_deref().and_then(|alt| db.find_default_property(c, alt)))
                    .cloned()
            })
            .or_else(|| {
                // The legacy name of a Content twin with no default of its
                // own: the twin's (Sky.MoonTextureId reads the constructor's
                // rbxasset://sky/moon.jpg: 0.748 Studio).
                let t = twin?;
                match db.find_default_property(c, t)? {
                    Variant::Content(content) => content
                        .as_uri()
                        .map(|u| Variant::ContentId(rbx_dom_weak::types::ContentId::from(u.to_string()))),
                    _ => None,
                }
            })
            .or_else(|| {
                // A content property the class has but nothing set: the
                // empty id (MeshPart.TextureID reads "" in Roblox, not nil).
                // (Only a content property: CharacterMesh.MeshId is an asset
                // number, and reads 0.)
                let content = db.superclasses_iter(c).find_map(|c| c.properties.get(name)).is_some_and(|p| {
                    matches!(p.data_type, rbx_reflection::DataType::Value(rbx_dom_weak::types::VariantType::ContentId))
                });
                (twin.is_some() && content)
                    .then(|| Variant::ContentId(rbx_dom_weak::types::ContentId::from(String::new())))
            });
        let xml = format!("{name}_XML");
        let xml_default = db.find_default_property(c, &xml).cloned();
        let mut chars = name.chars();
        let upper = match chars.next() {
            Some(ch) if ch.is_ascii_lowercase() => Some(ch.to_ascii_uppercase().to_string() + chars.as_str()),
            _ => None,
        };
        Some(std::rc::Rc::new(PropPlan {
            stored_as: stored_as.map(|s| ustr(&s)),
            twin: twin.map(ustr),
            fixed,
            xml: ustr(&xml),
            xml_default,
            upper,
        }))
    })();
    PLANS.with(|m| m.borrow_mut().insert((class, key), plan.clone()));
    plan
}

pub fn db() -> &'static rbx_reflection::ReflectionDatabase<'static> {
    rbx_reflection_database::get().unwrap_or_else(|_| rbx_reflection_database::get_bundled())
}

/// Coerces mismatched string/content property variants to the type expected by
/// the reflection database so `rbx_binary::to_writer` / `rbx_xml::to_writer_default`
/// do not fail on Toolbox/legacy models (e.g. `PackageLink.PackageContent` stored
/// as `Variant::String` when reflection expects `VariantType::Content`).
fn coerce_property_for_serialization(class: &str, name: &str, value: &Variant) -> Option<Variant> {
    use rbx_dom_weak::types::{BinaryString, Color3, Color3uint8, Content, ContentId, SharedString, VariantType};
    let database = db();
    let class_desc = database.classes.get(class)?;
    let prop_desc = database
        .superclasses_iter(class_desc)
        .find_map(|c| c.properties.get(name))?;
    let target_desc = match &prop_desc.kind {
        rbx_reflection::PropertyKind::Canonical {
            serialization: rbx_reflection::PropertySerialization::SerializesAs(alt),
        } => database
            .superclasses_iter(class_desc)
            .find_map(|c| c.properties.get(alt as &str))
            .unwrap_or(prop_desc),
        _ => prop_desc,
    };
    let rbx_reflection::DataType::Value(expected) = target_desc.data_type else {
        return None;
    };
    if value.ty() == expected {
        return None;
    }
    match (expected, value) {
        (VariantType::Content, Variant::String(s)) => Some(Variant::Content(if s.is_empty() {
            Content::none()
        } else {
            Content::from_uri(s.clone())
        })),
        (VariantType::Content, Variant::ContentId(c)) => {
            let s = c.as_str();
            Some(Variant::Content(if s.is_empty() {
                Content::none()
            } else {
                Content::from_uri(s.to_string())
            }))
        }
        (VariantType::ContentId, Variant::String(s)) => {
            Some(Variant::ContentId(ContentId::from(s.clone())))
        }
        (VariantType::ContentId, Variant::Content(c)) => {
            Some(Variant::ContentId(ContentId::from(c.as_uri().unwrap_or("").to_string())))
        }
        (VariantType::String, Variant::ContentId(c)) => {
            Some(Variant::String(c.as_str().to_string()))
        }
        (VariantType::String, Variant::Content(c)) => {
            Some(Variant::String(c.as_uri().unwrap_or("").to_string()))
        }
        (VariantType::BinaryString, Variant::String(s)) => {
            Some(Variant::BinaryString(BinaryString::from(s.as_bytes().to_vec())))
        }
        (VariantType::BinaryString, Variant::ContentId(c)) => {
            Some(Variant::BinaryString(BinaryString::from(c.as_str().as_bytes().to_vec())))
        }
        (VariantType::SharedString, Variant::String(s)) => {
            Some(Variant::SharedString(SharedString::new(s.as_bytes().to_vec())))
        }
        (VariantType::SharedString, Variant::BinaryString(b)) => {
            Some(Variant::SharedString(SharedString::new(AsRef::<[u8]>::as_ref(b).to_vec())))
        }
        (VariantType::Color3uint8, Variant::Color3(c)) => Some(Variant::Color3uint8(Color3uint8::new(
            (c.r.clamp(0.0, 1.0) * 255.0).round() as u8,
            (c.g.clamp(0.0, 1.0) * 255.0).round() as u8,
            (c.b.clamp(0.0, 1.0) * 255.0).round() as u8,
        ))),
        (VariantType::Color3, Variant::Color3uint8(c)) => Some(Variant::Color3(Color3::new(
            c.r as f32 / 255.0,
            c.g as f32 / 255.0,
            c.b as f32 / 255.0,
        ))),
        _ => None,
    }
}

fn dom_needs_serialization_sanitization(dom: &WeakDom, roots: &[Ref]) -> bool {
    let mut stack: Vec<Ref> = roots.to_vec();
    while let Some(r) = stack.pop() {
        let Some(inst) = dom.get_by_ref(r) else {
            continue;
        };
        for (name, val) in &inst.properties {
            if coerce_property_for_serialization(inst.class.as_str(), name.as_str(), val).is_some() {
                return true;
            }
        }
        stack.extend_from_slice(inst.children());
    }
    false
}

/// Sanitizes all instances reachable from `roots` in `dom` so mismatched
/// `Content` / `ContentId` / `String` properties match the reflection database
/// before `rbx_binary::to_writer` / `rbx_xml::to_writer_default` export.
pub fn sanitize_dom_for_serialization(dom: &mut WeakDom, roots: &[Ref]) {
    let mut stack: Vec<Ref> = roots.to_vec();
    while let Some(r) = stack.pop() {
        let Some(inst) = dom.get_by_ref_mut(r) else {
            continue;
        };
        let class = inst.class;
        let updates: Vec<(Ustr, Variant)> = inst
            .properties
            .iter()
            .filter_map(|(name, val)| {
                coerce_property_for_serialization(class.as_str(), name.as_str(), val)
                    .map(|fixed| (*name, fixed))
            })
            .collect();
        for (name, fixed) in updates {
            inst.properties.insert(name, fixed);
        }
        stack.extend_from_slice(inst.children());
    }
}

/// Services Studio keeps for the session only (never saved with the place):
/// the plugin host puts plugin widgets and plugin GUI in them.
pub const UNSAVED_SERVICES: &[&str] = &[
    "PluginGuiService",
    "RobloxPluginGuiService",
    "CoreGui",
    "StudioService",
    "PluginDebugService",
    "ScriptEditorService",
];

/// Whether `r` is in (or is) one of the UNSAVED_SERVICES.
pub fn in_unsaved_service(d: &Document, r: Ref) -> bool {
    let root = d.dom.root_ref();
    let mut cur = r;
    while let Some(i) = d.dom.get_by_ref(cur) {
        if i.parent() == root {
            // (A service itself appearing, as GetService makes one a file
            // left out, isn't an edit of the place either: Studio has them all.)
            return UNSAVED_SERVICES.contains(&i.class.as_str()) || (cur == r && is_service(i.class.as_str()));
        }
        cur = i.parent();
    }
    // (Removed: no longer anywhere; limbo instances count as the place's.)
    false
}

// ------------------------------------------- property readers (shared)

#[inline]
pub fn f32_of(v: Option<Variant>) -> Option<f32> {
    match v? {
        Variant::Float32(f) => Some(f),
        Variant::Float64(f) => Some(f as f32),
        Variant::Int32(i) => Some(i as f32),
        _ => None,
    }
}

#[inline]
pub fn vec3_of(v: Option<Variant>) -> Option<Vec3> {
    match v? {
        Variant::Vector3(v) => Some(Vec3::new(v.x, v.y, v.z)),
        _ => None,
    }
}

#[inline]
pub fn xform_of(doc: &Document, r: Ref) -> Option<Xform> {
    let key = crate::ukey!("CFrame");
    let inst = doc.dom.get_by_ref(r)?;
    // The pose journal normally points to a saved CFrame. Read the borrowed
    // value directly; older parts can still need the property fallback.
    let xf = match inst.properties.get(&key) {
        Some(Variant::CFrame(cf)) => Xform::from_cframe(cf),
        Some(_) => return None,
        None => match doc.prop_key(r, key)? {
            Variant::CFrame(cf) => Xform::from_cframe(&cf),
            _ => return None,
        },
    };
    // Old places can hold slightly skewed rotations.
    Some(xf.orthonormalized())
}

/// `Instance:IsA` against the reflection database.
pub fn is_a(class: &str, base: &str) -> bool {
    if class == base {
        return true;
    }
    // Memoized: engine code asks this per part per frame in places, and
    // every script property read or method call asks it many times (each
    // engine domain checks the class). Keyed by the strings themselves,
    // base first: interning both names for the key (two locked, hashed
    // lookups in the global string table) was the single largest cost of
    // a property read from Luau (Ustr::from: 10-14 % of a Play frame).
    thread_local! {
        static CACHE: std::cell::RefCell<rustc_hash::FxHashMap<Box<str>, rustc_hash::FxHashMap<Box<str>, bool>>> =
            Default::default();
    }
    if let Some(v) = CACHE.with(|c| c.borrow().get(base).and_then(|m| m.get(class).copied())) {
        return v;
    }
    let db = db();
    let v = match db.classes.get(class) {
        Some(c) => db.superclasses_iter(c).any(|d| d.name == base),
        // Classes newer than the reflection database (UIBlur,
        // ParticleEmitter2D…): the API dump's hierarchy.
        None => {
            crate::api::get().is_some_and(|a| a.is_a(class, base))
                || (matches!(base, "Instance" | "Object") && crate::mech::DATAMODEL_SERVICES.contains(&class))
        }
    };
    CACHE.with(|c| c.borrow_mut().entry(base.into()).or_default().insert(class.into(), v));
    v
}

pub fn is_service(class: &str) -> bool {
    db().classes
        .get(class)
        .is_some_and(|c| c.tags.contains(&ClassTag::Service))
}

/// Returns `true` for non-service classes tagged `NotReplicated` (direct or
/// inherited, e.g. `Camera` / `ViewportCamera`), while preserving Team Create
/// server services (`ServerScriptService`, `ServerStorage`, `Chat`, etc.).
pub fn is_non_replicated_non_service(class: &str) -> bool {
    if is_service(class) {
        return false;
    }
    if class == "Camera" || class == "ViewportCamera" {
        return true;
    }
    let classes = &db().classes;
    let mut cur: Option<&str> = Some(class);
    let mut guard = 0usize;
    while let Some(c) = cur {
        guard += 1;
        if guard > 32 || matches!(c, "Object" | "Instance" | "<<<ROOT>>>") {
            break;
        }
        if let Some(info) = classes.get(c) {
            if info.tags.contains(&ClassTag::Service) {
                return false;
            }
            if info.tags.contains(&ClassTag::NotReplicated) {
                return true;
            }
            cur = info.superclass.as_deref();
        } else {
            break;
        }
    }
    if let Some(api) = crate::api::get() {
        let mut cur_api: Option<&str> = Some(class);
        let mut guard_api = 0usize;
        while let Some(c) = cur_api {
            guard_api += 1;
            if guard_api > 32 || matches!(c, "Object" | "Instance" | "<<<ROOT>>>") {
                break;
            }
            if let Some(info) = api.classes.get(c) {
                if info.service {
                    return false;
                }
                if info.not_replicated {
                    return true;
                }
                cur_api = info.superclass.as_deref();
            } else {
                break;
            }
        }
    }
    false
}

pub fn is_creatable(class: &str) -> bool {
    if !is_script_creatable(class) {
        return false;
    }
    match db().classes.get(class) {
        Some(c) => !c.tags.contains(&ClassTag::Deprecated),
        None => crate::api::get()
            .and_then(|a| a.classes.get(class))
            .is_some_and(|c| c.creatable && !c.service),
    }
}

/// What `Instance.new` accepts: Studio creates deprecated classes too
/// (FunctionalTest, Hint, Message); only the Insert Object list hides them.
pub fn is_script_creatable(class: &str) -> bool {
    match db().classes.get(class) {
        Some(c) => !c.tags.contains(&ClassTag::NotCreatable) && !c.tags.contains(&ClassTag::Service),
        // Newer than the reflection database: as the API dump says.
        None => crate::api::get()
            .and_then(|a| a.classes.get(class))
            .is_some_and(|c| c.creatable && !c.service),
    }
}

/// A property's enum item as its value (`Variant::Enum` / `Variant::EnumItem`).
pub fn enum_u32(v: Option<Variant>) -> Option<u32> {
    match v? {
        Variant::Enum(e) => Some(e.to_u32()),
        Variant::EnumItem(e) => Some(e.value),
        _ => None,
    }
}

/// The MaterialVariant a part is drawn with: its MaterialVariant name, else
/// MaterialService's `<Material>Name` override for its Material; the variant
/// (in MaterialService, same BaseMaterial) gives its ColorMap and StudsPerTile.
/// MaterialService.Use2022Materials (absent: false, the pre-2022 table,
/// which is what Studio draws for a place without the setting).
pub fn use_2022_materials(doc: &Document) -> bool {
    doc.find_child(doc.dom.root_ref(), "MaterialService")
        .and_then(|ms| {
            // Consult serialized values before reflection defaults: the API
            // property can default false while the XML property stores true.
            ["Use2022Materials", "Use2022MaterialsXml"]
                .iter()
                .find_map(|k| match doc.dom.get_by_ref(ms)?.properties.get(&rbx_dom_weak::ustr(k)).cloned() {
                    Some(Variant::Bool(b)) => Some(b),
                    _ => None,
                })
        })
        .unwrap_or(false)
}

/// A Content property's id as a string (an EditableImage / EditableMesh
/// resolves to its current generated id), trimmed; None when empty.
pub fn content_string(v: Option<Variant>) -> Option<String> {
    match v? {
        Variant::ContentId(c) => Some(c.as_str().to_string()),
        Variant::Content(c) => c.as_uri().map(str::to_string).or_else(|| {
            c.as_object().and_then(|o| crate::editable_source::content_uri(o, None))
        }),
        Variant::String(s) => Some(s),
        _ => None,
    }
    // Roblox reads content ids trimmed (Place B has "…?id=125882923   ").
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
}

/// `Enum.<enum_type>.<name>`'s value, from the reflection database (else the
/// API dump); a legacy name is the item it became (the dump's LegacyNames).
pub fn enum_item_value(enum_type: &str, name: &str) -> Option<u32> {
    enum_item_by_name(enum_type, name).map(|(_, value)| value)
}

/// The canonical name and value, preserving reflection's exact-name and
/// legacy-name precedence before falling back to a dump-only enum.
pub fn enum_item_by_name(enum_type: &str, name: &str) -> Option<(&'static str, u32)> {
    match db().enums.get(enum_type) {
        Some(e) => {
            let (name, value) = e.items.get_key_value(name).or_else(|| {
                let now = crate::api::get()?.legacy_enum_items.get(&(enum_type.to_string(), name.to_string()))?;
                e.items.get_key_value(now.as_str())
            })?;
            Some((*name, *value))
        }
        None => crate::api::get()?.enums.get(enum_type)?.iter()
            .find(|(n, _)| n == name).map(|(n, v)| (n.as_str(), *v)),
    }
}

/// The name of `Enum.<enum_type>`'s item `value` (the reflection database,
/// else the API dump).
pub fn enum_item_name(enum_type: &str, value: u32) -> Option<String> {
    match db().enums.get(enum_type) {
        Some(e) => e.items.iter().find(|(_, v)| **v == value).map(|(k, _)| k.to_string()),
        None => crate::api::get()?.enums.get(enum_type)?.iter().find(|(_, v)| *v == value).map(|(n, _)| n.clone()),
    }
}

fn limbo_dom() -> WeakDom {
    WeakDom::new(InstanceBuilder::new("Folder").with_name("Limbo"))
}

fn estimate_variant_bytes(v: &Variant) -> usize {
    match v {
        Variant::BinaryString(b) => AsRef::<[u8]>::as_ref(b).len() + 32,
        Variant::SharedString(s) => s.data().len() + 32,
        Variant::String(s) => s.len() + 24,
        Variant::Attributes(a) => {
            a.iter()
                .map(|(k, val)| k.len() + 24 + estimate_variant_bytes(val))
                .sum::<usize>()
                + 32
        }
        _ => std::mem::size_of::<Variant>(),
    }
}

fn estimate_change_bytes(c: &Change) -> usize {
    let base = std::mem::size_of::<Change>();
    match c {
        Change::Prop { old, new, .. } => {
            base + old.as_ref().map_or(0, estimate_variant_bytes)
                + new.as_ref().map_or(0, estimate_variant_bytes)
        }
        Change::Name { old, new, .. } => base + old.len() + new.len(),
        _ => base,
    }
}

fn estimate_command_bytes(cmd: &Command) -> usize {
    std::mem::size_of::<Command>()
        + cmd.label.len()
        + cmd.merge_key.as_ref().map_or(0, |k| k.len())
        + cmd.display.as_ref().map_or(0, |d| d.len())
        + (cmd.sel_before.len() + cmd.sel_after.len()) * std::mem::size_of::<Ref>()
        + cmd.changes.iter().map(estimate_change_bytes).sum::<usize>()
}

pub fn new_part(
    name: &str,
    shape: u32,
    pos: glam::Vec3,
    size: glam::Vec3,
    color: [u8; 3],
) -> InstanceBuilder {
    let mut b = InstanceBuilder::new("Part")
        .with_name(name)
        .with_property("Anchored", true)
        .with_property("Size", Vector3::new(size.x, size.y, size.z))
        .with_property(
            "CFrame",
            CFrame::new(
                Vector3::new(pos.x, pos.y, pos.z),
                CFrame::identity().orientation,
            ),
        )
        .with_property("Color", Color3uint8::new(color[0], color[1], color[2]))
        // Insert Part's smooth faces: the constructor's are a Studs top and
        // an Inlet bottom (constructor_default).
        .with_property("TopSurface", Enum::from_u32(0))
        .with_property("BottomSurface", Enum::from_u32(0));
    // Block is the default shape; wedge classes have no Shape property at all.
    if shape != 1 {
        b.add_property("Shape", Enum::from_u32(shape));
    }
    b
}

impl Document {
    fn from_dom(mut dom: WeakDom, kind: DocKind, path: Option<PathBuf>, title: String) -> Self {
        // Instances of a class share their common property values from here
        // on (rbx_dom_weak's PropMap): ~1 GB less on a 180 000 instance place.
        // RUSTUDIO_NO_SHARE_PROPS=1 leaves every instance with its own
        // values, to rule the sharing in or out of a property bug.
        static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*OFF.get_or_init(|| std::env::var_os("RUSTUDIO_NO_SHARE_PROPS").is_some()) {
            // (a place's worth: the full-size maps the file was read into
            // are free now, and go back to the system)
            if dom.share_properties() >= 10_000 {
                crate::heap::trim();
            }
        }
        Document {
            dom,
            limbo: limbo_dom(),
            kind,
            path,
            title,
            cloud: None,
            undo: Vec::new(),
            redo: Vec::new(),
            revision: 1,
            saved_revision: 1,
            selection: Vec::new(),
            id: NEXT_DOC_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            tree_revision: 0,
            style_revision: 0,
            journal: Journal {
                base: 0,
                marks: Vec::new(),
                query: None,
                styles: None,
                read: [None; JOURNAL_READERS],
                graph_pos: std::sync::atomic::AtomicU64::new(0),
            },
            history: Default::default(),
        }
    }

    // -------------------------------------------------------------- journal

    /// Notes a property change (and bumps the revision).
    pub fn mark_prop(&mut self, r: Ref, name: Ustr) {
        self.revision += 1;
        let s = name.as_str();
        if s == "Name" {
            self.tree_revision += 1;
        }
        let mark = Mark::Prop(r, name);
        if matches!(s, "Name" | "Tags" | "Attributes" | "Selector" | "Priority" | "StyleSheet" | "Interactable" | "ConditionsSerialize" | "PropertiesSerialize" | "MinSize" | "MaxSize" | "AspectRatioRange" | "PreferredInput" | "PreferredTextSize" | "ReducedMotionEnabled" | "ViewportDisplaySize") {
            self.push_style_mark(mark);
        }
        self.push_mark(mark);
    }

    /// Notes that `r`'s subtree was created, moved or removed.
    pub fn mark_tree(&mut self, r: Ref) {
        self.revision += 1;
        self.tree_revision += 1;
        let mark = Mark::Tree(r);
        self.push_style_mark(mark);
        self.push_mark(mark);
    }

    /// Everything may have changed: readers rebuild.
    pub fn mark_all(&mut self) {
        self.journal.query = None;
        self.journal.styles = None;
        self.style_revision += 1;
        self.reset_general_marks();
    }

    fn reset_general_marks(&mut self) {
        self.revision += 1;
        self.tree_revision += 1;
        let j = &mut self.journal;
        j.base += j.marks.len() as u64 + 1;
        j.marks.clear();
    }

    fn push_style_mark(&mut self, mark: Mark) {
        self.style_revision += 1;
        if let Some(marks) = self.journal.styles.as_mut() {
            if marks.len() >= mech::JOURNAL_READER_LAG {
                self.journal.styles = None;
            } else {
                marks.push(mark);
            }
        }
    }

    /// Reads the style selector changes independently of spatial readers.
    pub fn take_style_marks(&mut self) -> Marks {
        self.journal.styles.replace(Vec::new()).map_or(Marks::All, Marks::Some)
    }

    fn push_mark(&mut self, m: Mark) {
        let j = &mut self.journal;
        if let Some(query) = &mut j.query {
            let relevant = match m {
                Mark::Tree(_) => true,
                Mark::Prop(_, name) => matches!(
                    name.as_str(), "CFrame" | "Size" | "CanCollide" | "CanQuery" | "SmoothGrid" | "Shape"
                ),
            };
            if relevant {
                if query.len() >= mech::JOURNAL_READER_LAG {
                    j.query = None;
                } else {
                    query.push(m);
                }
            }
        }
        if j.marks.len() >= mech::JOURNAL_LIMIT {
            // General readers rebuild. Spatial queries still have their
            // relevant marks, including the one that overflowed this list.
            self.reset_general_marks();
            return;
        }
        j.marks.push(m);
    }

    /// The marks `reader` hasn't seen yet (All on its first call, or when it
    /// fell too far behind). Marks every reader has seen are dropped.
    pub fn marks_for(&mut self, reader: Reader) -> Marks {
        let j = &mut self.journal;
        let out = if reader == Reader::Query {
            j.query.replace(Vec::new()).map_or(Marks::All, Marks::Some)
        } else {
            match j.read[reader as usize] {
                Some(pos) if pos >= j.base => Marks::Some(j.marks[(pos - j.base) as usize..].to_vec()),
                _ => Marks::All,
            }
        };
        self.advance_mark_reader(reader);
        out
    }

    /// Advance past changes already known to a reader, such as its own writes.
    pub fn discard_marks_for(&mut self, reader: Reader) {
        if reader == Reader::Query {
            self.journal.query.get_or_insert_with(Vec::new).clear();
        }
        self.advance_mark_reader(reader);
    }

    fn advance_mark_reader(&mut self, reader: Reader) {
        let j = &mut self.journal;
        let end = j.base + j.marks.len() as u64;
        j.read[reader as usize] = Some(end);
        // A reader that stopped reading doesn't hold the journal back: it
        // rebuilds from scratch if it comes back.
        for r in j.read.iter_mut() {
            if r.is_some_and(|p| end - p > mech::JOURNAL_READER_LAG as u64) {
                *r = None;
            }
        }
        use std::sync::atomic::Ordering::Relaxed;
        let gp = j.graph_pos.load(Relaxed);
        if gp > 0 && end - (gp - 1) > mech::JOURNAL_READER_LAG as u64 {
            j.graph_pos.store(0, Relaxed);
        }
        let gp = j.graph_pos.load(Relaxed).checked_sub(1);
        let keep_from = j.read.iter().flatten().copied().chain(gp).min().unwrap_or(end);
        if keep_from > j.base {
            let n = ((keep_from - j.base) as usize).min(j.marks.len());
            j.marks.drain(..n);
            j.base += n as u64;
        }
    }

    /// The journal's end: what the next mark's sequence number will be.
    pub fn journal_end(&self) -> u64 {
        self.journal.base + self.journal.marks.len() as u64
    }

    /// The marks from sequence number `pos` on, without moving any reader;
    /// None when they were dropped already (or everything was marked).
    pub fn marks_since(&self, pos: u64) -> Option<&[Mark]> {
        let j = &self.journal;
        (pos >= j.base).then(|| &j.marks[((pos - j.base) as usize).min(j.marks.len())..])
    }

    /// The marks since the joint graph last looked (All the first time or
    /// after it fell behind). Works through `&self` so property reads can
    /// keep the graph current without a mutable document.
    pub fn graph_marks(&self) -> Marks {
        use std::sync::atomic::Ordering::Relaxed;
        let j = &self.journal;
        let end = j.base + j.marks.len() as u64;
        let out = match j.graph_pos.load(Relaxed).checked_sub(1) {
            Some(pos) if pos >= j.base => Marks::Some(j.marks[(pos - j.base) as usize..].to_vec()),
            _ => Marks::All,
        };
        j.graph_pos.store(end + 1, Relaxed);
        out
    }

    /// Lends a removed instance (and its subtree) from the undo limbo back
    /// to the DOM, parentless, so code reacting to its removal can still read
    /// it (the plugin host's edit sync). `relimbo` takes it back.
    pub fn unlimbo(&mut self, r: Ref) -> bool {
        if self.limbo.get_by_ref(r).is_some() && r != self.limbo.root_ref() {
            // (transfer needs a parent: in under the root, then out.)
            let root = self.dom.root_ref();
            self.limbo.transfer(r, &mut self.dom, root);
            self.dom.transfer_within(r, Ref::none());
            true
        } else {
            false
        }
    }

    /// Returns an instance `unlimbo` lent, if it is still parentless (a
    /// script that parented it somewhere keeps it there). (The plugin host
    /// no longer returns them: a plugin may keep reading an instance the
    /// person deleted, as in Studio, and undo / redo find it either way.)
    pub fn relimbo(&mut self, r: Ref) {
        if self.dom.get_by_ref(r).is_some_and(|i| i.parent().is_none()) && r != self.dom.root_ref() {
            let lr = self.limbo.root_ref();
            self.dom.transfer(r, &mut self.limbo, lr);
        }
    }

    /// `r` and its descendants, whether in the DOM or removed (in limbo).
    pub fn subtree(&self, r: Ref) -> Vec<Ref> {
        let dom = if self.dom.get_by_ref(r).is_some() {
            &self.dom
        } else {
            &self.limbo
        };
        if dom.get_by_ref(r).is_none() {
            return vec![r];
        }
        dom.descendants_of(r).map(|i| i.referent()).collect()
    }

    /// A fresh place like the starter "Baseplate" template.
    pub fn new_place() -> Self {
        let bp = mech::BASEPLATE_SIZE;
        let workspace = InstanceBuilder::new("Workspace")
            .with_name("Workspace")
            .with_child(InstanceBuilder::new("Camera").with_name("Camera"))
            .with_child(
                new_part(
                    "Baseplate",
                    1,
                    glam::Vec3::new(0.0, -bp[1] / 2.0, 0.0),
                    glam::Vec3::from(bp),
                    mech::BASEPLATE_COLOR,
                )
                .with_property("Locked", true),
            )
            .with_child(
                InstanceBuilder::new("SpawnLocation")
                    .with_name("SpawnLocation")
                    .with_property("Anchored", true)
                    .with_property("Size", Vector3::new(12.0, 1.0, 12.0))
                    .with_property(
                        "CFrame",
                        CFrame::new(Vector3::new(0.0, 0.5, 0.0), CFrame::identity().orientation),
                    )
                    .with_property("Color", Color3uint8::new(163, 162, 165))
                    .with_property("TopSurface", rbx_dom_weak::types::Enum::from_u32(0))
                    .with_property("BottomSurface", rbx_dom_weak::types::Enum::from_u32(0)),
            );
        let lighting = InstanceBuilder::new("Lighting")
            .with_name("Lighting")
            .with_property("ClockTime", mech::CLOCK_TIME)
            .with_property("Brightness", mech::LIGHT_BRIGHTNESS)
            // On in Studio's templates (the constructor's is off).
            .with_property("GlobalShadows", true)
            // Studio's Baseplate template is lit by Future (Realistic).
            .with_property(
                "Technology",
                rbx_dom_weak::types::Enum::from_u32(mech::TECHNOLOGY_FUTURE),
            );
        let player = InstanceBuilder::new("StarterPlayer")
            .with_name("StarterPlayer")
            .with_child(
                InstanceBuilder::new("StarterPlayerScripts").with_name("StarterPlayerScripts"),
            )
            .with_child(
                InstanceBuilder::new("StarterCharacterScripts")
                    .with_name("StarterCharacterScripts"),
            );
        let mut root = InstanceBuilder::new("DataModel").with_name("Game");
        root.add_child(workspace);
        root.add_child(InstanceBuilder::new("Players").with_name("Players"));
        root.add_child(lighting);
        for class in [
            "ReplicatedFirst",
            "ReplicatedStorage",
            "ServerScriptService",
            "ServerStorage",
            "StarterGui",
            "StarterPack",
        ] {
            root.add_child(InstanceBuilder::new(class).with_name(class));
        }
        root.add_child(player);
        for class in ["Teams", "SoundService"] {
            root.add_child(InstanceBuilder::new(class).with_name(class));
        }
        // Studio's new places start with TextChatService (Enum.ChatVersion.TextChatService = 1).
        root.add_child(
            InstanceBuilder::new("TextChatService")
                .with_name("TextChatService")
                .with_property("ChatVersion", Variant::Enum(rbx_dom_weak::types::Enum::from_u32(1))),
        );
        let mut doc = Self::from_dom(
            WeakDom::new(root),
            DocKind::Place,
            None,
            "Untitled place".into(),
        );
        // What every Studio place has (Terrain, the Camera, the services),
        // the same as an opened file gets.
        doc.ensure_services();
        doc
    }

    /// A throwaway document (used while the real one is lent to Lua).
    /// Wraps a DOM built for a play session (the client's copy).
    pub fn from_play_dom(dom: WeakDom, title: String) -> Self {
        Self::from_dom(dom, DocKind::Place, None, title)
    }

    /// A placeholder while the real document is lent to a script world: its two
    /// roots take refs outside the creation counter (RUSTUDIO_DETERMINISTIC), since how
    /// many a frame makes depends on the frame's work.
    pub fn placeholder() -> Self {
        rbx_dom_weak::with_scratch_refs(Self::empty)
    }

    pub fn empty() -> Self {
        Self::from_dom(
            WeakDom::new(InstanceBuilder::new("DataModel")),
            DocKind::Place,
            None,
            String::new(),
        )
    }

    /// A deep copy of the whole DataModel for a play session (new refs; Ref
    /// properties inside the copy point at the copied instances).
    pub fn clone_for_play(&self, title: String) -> Self {
        let root = self.dom.root();
        // (Play's DataModels are "Game" whatever the edit one is called:
        // .)
        let mut builder = InstanceBuilder::new(root.class).with_name("Game");
        for (k, v) in &root.properties {
            builder.add_property(*k, v.clone());
        }
        let mut dom = WeakDom::new(builder);
        let kids = root.children().to_vec();
        let copies = self.dom.clone_multiple_into_external(&kids, &mut dom);
        let new_root = dom.root_ref();
        for c in copies {
            dom.transfer_within(c, new_root);
        }
        let mut doc = Self::from_dom(dom, DocKind::Place, self.path.clone(), title);
        doc.cloud = self.cloud.clone();
        doc
    }

    pub fn kind_for(path: &Path) -> Option<(DocKind, bool)> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "rbxl" => Some((DocKind::Place, false)),
            "rbxlx" => Some((DocKind::Place, true)),
            "rbxm" => Some((DocKind::Model, false)),
            "rbxmx" => Some((DocKind::Model, true)),
            _ => None,
        }
    }

    /// Decodes a Roblox XML place/model (`.rbxlx` / `.rbxmx`) with automatic
    /// fallback sanitization for malformed entities, unescaped `&`/`<`, illegal
    /// XML 1.0 control characters, non-UTF-8 bytes, malformed comments, trailing
    /// junk, sparse/reordered composite property tags, and newer/unknown properties.
    pub fn decode_xml(bytes: &[u8]) -> Result<WeakDom, String> {
        let trimmed = strip_bom_and_leading_ws(bytes);
        let read_unknown_opts = || {
            rbx_xml::DecodeOptions::new()
                .property_behavior(rbx_xml::DecodePropertyBehavior::ReadUnknown)
        };
        match rbx_xml::from_reader_default(Cursor::new(trimmed)) {
            Ok(dom) => Ok(dom),
            Err(first_err) => {
                if let Ok(dom) = rbx_xml::from_reader(Cursor::new(trimmed), read_unknown_opts()) {
                    return Ok(dom);
                }
                if let Some(fixed) = normalize_roblox_xml(trimmed) {
                    rbx_xml::from_reader_default(Cursor::new(&fixed))
                        .or_else(|_| rbx_xml::from_reader(Cursor::new(&fixed), read_unknown_opts()))
                        .map_err(|e| e.to_string())
                } else {
                    Err(first_err.to_string())
                }
            }
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<WeakDom, String> {
        let trimmed = strip_bom_and_leading_ws(bytes);
        let xml = !trimmed.starts_with(b"<roblox!")
            && (trimmed.starts_with(b"<roblox")
                || trimmed.starts_with(b"<?xml")
                || trimmed.starts_with(b"<!--"));
        if xml {
            Self::decode_xml(trimmed)
        } else {
            let bin_slice = trimmed;
            match rbx_binary::from_reader(Cursor::new(bin_slice)) {
                Ok(dom) => Ok(dom),
                Err(first_err) => {
                    if let Some(salvaged) = salvage_binary_chunks(bin_slice) {
                        if let Ok(dom) = rbx_binary::from_reader(Cursor::new(&salvaged.bytes)) {
                            log::warn!(
                                "Binary decode salvage succeeded (skipped {} unknown chunk(s), {} unsupported PROP chunk(s), {} duplicate referent(s) remapped, {} PRNT fix(es){})",
                                salvaged.skipped_unknown,
                                salvaged.skipped_props,
                                salvaged.remapped_referents,
                                salvaged.sanitized_prnt,
                                if salvaged.synthesized_end { ", synthesized END chunk" } else { "" }
                            );
                            return Ok(dom);
                        }
                    }
                    Err(first_err.to_string())
                }
            }
        }
    }

    pub fn open(path: &Path) -> Result<Self, String> {
        let kind_from_ext = Self::kind_for(path).map(|(k, _)| k);
        if kind_from_ext.is_none() {
            use std::io::Read;
            let mut file = std::fs::File::open(path)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            let mut head = [0u8; 256];
            let n = file
                .read(&mut head)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            if sniff_roblox_magic(&head[..n]).is_none() {
                return Err("unsupported file type (use .rbxl, .rbxlx, .rbxm or .rbxmx)".into());
            }
        }
        let dom = {
            let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
            crate::load_trace::mark(&format!("place read ({:.1} MB)", bytes.len() as f64 / 1e6));
            Self::decode(&bytes)?
        }; // the raw file is freed here, before the document is built
        crate::load_trace::mark("place parsed");
        crate::heap::trim();
        let kind = kind_from_ext.unwrap_or_else(|| infer_doc_kind(&dom));
        let title = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if kind == DocKind::Place {
            crate::assets::note_opened_place(path);
        }
        let mut doc = Self::from_dom(dom, kind, Some(path.to_path_buf()), title);
        doc.ensure_services();
        Ok(doc)
    }

    /// A new, unsaved place from a DataModel built in memory (the Start
    /// Page's built-in templates), with what every place has.
    pub fn from_template_dom(dom: WeakDom, title: String) -> Self {
        let mut doc = Self::from_dom(dom, DocKind::Place, None, title);
        doc.ensure_services();
        doc
    }

    pub fn from_place_bytes(bytes: &[u8], title: String) -> Result<Self, String> {
        let mut doc = Self::from_dom(Self::decode(bytes)?, DocKind::Place, None, title);
        doc.ensure_services();
        Ok(doc)
    }

    /// Every Roblox DataModel has these services, whatever the file lists
    /// (a place file may hold only a few, e.g. ReplicatedStorage,
    /// ServerScriptService and StarterPlayer): Studio makes the missing ones
    /// when it loads the place, and Workspace always has a Terrain and a
    /// Camera that is its CurrentCamera. Returns the services added.
    pub fn ensure_services(&mut self) -> Vec<&'static str> {
        if self.kind != DocKind::Place {
            return Vec::new();
        }
        let root = self.dom.root_ref();
        let mut added = Vec::new();
        for svc in mech::ALWAYS_SERVICES {
            if self.find_child(root, svc).is_none() {
                self.dom
                    .insert(root, InstanceBuilder::new(*svc).with_name(*svc));
                added.push(*svc);
            }
        }
        if let Some(sp) = self.find_child(root, "StarterPlayer") {
            for svc in ["StarterPlayerScripts", "StarterCharacterScripts"] {
                if self.find_child(sp, svc).is_none() {
                    self.dom.insert(sp, InstanceBuilder::new(svc).with_name(svc));
                }
            }
        }
        if let Some(ws) = self.workspace() {
            if self.find_child(ws, "Terrain").is_none() {
                self.dom
                    .insert(ws, InstanceBuilder::new("Terrain").with_name("Terrain"));
            }
        }
        self.ensure_current_camera();
        // A place saved without LightingStyle: Studio takes it from
        // Technology (tools/fidelity: Place A, which saves neither, reads Soft
        // with PrioritizeLightingQuality false; the control place, Future,
        // reads Realistic with it true; Place B, ShadowMap, Soft with it true).
        if let Some(l) = self.find_child(root, "Lighting") {
            if let Some(i) = self.dom.get_by_ref_mut(l) {
                let key = |k: &str| rbx_dom_weak::ustr(k);
                if !i.properties.contains_key(&key("LightingStyle")) {
                    // Neither saved (Place A: its chapel is built at run time)
                    // reads Soft too; a place Studio already migrated keeps
                    // the constructor's (lighting_style_default).
                    let (style, quality) = lighting_style_default(i);
                    i.properties.insert(key("LightingStyle"), Variant::Enum(rbx_dom_weak::types::Enum::from_u32(style)));
                    if !i.properties.contains_key(&key("PrioritizeLightingQuality")) {
                        i.properties.insert(key("PrioritizeLightingQuality"), Variant::Bool(quality));
                    }
                }
            }
        }
        added
    }

    /// Workspace.CurrentCamera: Studio makes the edit camera itself, in every
    /// DataModel (a Team Create server never sends one: the 2026-11-20 FTF
    /// [DEV] join has no Camera record). Made in place, not as an edit.
    pub fn ensure_current_camera(&mut self) -> Option<Ref> {
        let ws = self.workspace()?;
        if let Some(Variant::Ref(c)) = self.prop(ws, "CurrentCamera") {
            if self.exists(c) {
                return Some(c);
            }
        }
        let cam = self.find_child(ws, "Camera").unwrap_or_else(|| {
            self.dom.insert(
                ws,
                InstanceBuilder::new("Camera").with_name("Camera").with_property("FieldOfView", mech::FOV_DEG),
            )
        });
        if let Some(i) = self.dom.get_by_ref_mut(ws) {
            i.properties.insert(rbx_dom_weak::ustr("CurrentCamera"), Variant::Ref(cam));
        }
        Some(cam)
    }

    pub fn encode(&self, refs: &[Ref], xml: bool) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        if dom_needs_serialization_sanitization(&self.dom, refs) {
            let mut tmp = WeakDom::new(InstanceBuilder::new("DataModel"));
            let tmp_roots = self.dom.clone_multiple_into_external(refs, &mut tmp);
            sanitize_dom_for_serialization(&mut tmp, &tmp_roots);
            if xml {
                rbx_xml::to_writer_default(&mut out, &tmp, &tmp_roots).map_err(|e| e.to_string())?;
            } else {
                rbx_binary::to_writer(&mut out, &tmp, &tmp_roots).map_err(|e| e.to_string())?;
            }
        } else if xml {
            rbx_xml::to_writer_default(&mut out, &self.dom, refs).map_err(|e| e.to_string())?;
        } else {
            rbx_binary::to_writer(&mut out, &self.dom, refs).map_err(|e| e.to_string())?;
        }
        Ok(out)
    }

    /// The whole document in its file format (place or model). Studio's
    /// session services that plugins fill (PluginGuiService's widgets,
    /// CoreGui) aren't saved, as in Studio.
    pub fn encode_all(&self, xml: bool) -> Result<Vec<u8>, String> {
        self.encode(&self.save_roots(), xml)
    }

    /// Copies the saveable tree so background serialization sees the revision
    /// that was submitted, while the editor keeps working on the original.
    pub fn save_snapshot(&self) -> (WeakDom, Vec<Ref>) {
        let (mut dom, roots) = self.save_snapshot_raw();
        sanitize_dom_for_serialization(&mut dom, &roots);
        (dom, roots)
    }

    /// Clones the saveable tree without running serialization sanitization on the caller's thread.
    pub fn save_snapshot_raw(&self) -> (WeakDom, Vec<Ref>) {
        let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
        let roots = self.dom.clone_multiple_into_external(&self.save_roots(), &mut dom);
        (dom, roots)
    }

    fn save_roots(&self) -> Vec<Ref> {
        self.dom
            .root()
            .children()
            .iter()
            .copied()
            .filter(|c| !self.dom.get_by_ref(*c).is_some_and(|i| UNSAVED_SERVICES.contains(&i.class.as_str())))
            .collect()
    }

    pub fn save_to(&mut self, path: &Path) -> Result<(), String> {
        let (kind, xml) = Self::kind_for(path).ok_or("save as .rbxl, .rbxlx, .rbxm or .rbxmx")?;
        let bytes = self.encode_all(xml)?;
        write_atomic(path, &bytes)?;
        self.kind = kind;
        self.path = Some(path.to_path_buf());
        self.title = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.saved_revision = self.revision;
        Ok(())
    }

    /// Writes only the given instances as a model file.
    pub fn save_selection_to(&self, refs: &[Ref], path: &Path) -> Result<(), String> {
        let xml = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("rbxmx"));
        let bytes = self.encode(&self.top_level(refs), xml)?;
        write_atomic(path, &bytes)
    }

    pub fn dirty(&self) -> bool {
        self.revision != self.saved_revision
    }

    /// Marks the document saved as of `revision` (a save that ran in the
    /// background: edits made since stay unsaved).
    pub fn mark_saved_at(&mut self, revision: u64) {
        self.saved_revision = revision;
    }

    // ---------------------------------------------------------------- queries

    pub fn find_child(&self, parent: Ref, class: &str) -> Option<Ref> {
        let p = self.dom.get_by_ref(parent)?;
        p.children()
            .iter()
            .copied()
            .find(|c| self.dom.get_by_ref(*c).is_some_and(|i| i.class == class))
    }

    /// First descendant of `ancestor` with this name.
    pub fn find_named(&self, ancestor: Ref, name: &str) -> Option<Ref> {
        // (A ref from the other DataModel, or a removed one: nothing here.)
        self.dom.get_by_ref(ancestor)?;
        self.dom
            .descendants_of(ancestor)
            .find(|i| i.referent() != ancestor && i.name == name)
            .map(|i| i.referent())
    }

    pub fn workspace(&self) -> Option<Ref> {
        self.find_child(self.dom.root_ref(), "Workspace")
    }

    /// Finds the `AvatarBodyRules` instance under the `AvatarSettings` service,
    /// preferring one whose parent has class `AvatarRules` (e.g.
    /// `AvatarSettings > DefaultAvatarRules > AvatarBodyRules`) and falling
    /// back to any direct child `AvatarBodyRules` of `AvatarSettings`.
    pub fn find_avatar_body_rules(&self) -> Option<Ref> {
        let settings = self.find_child(self.dom.root_ref(), "AvatarSettings")?;
        let mut direct_child = None;
        for inst in self.dom.descendants_of(settings) {
            if inst.referent() == settings || inst.class != "AvatarBodyRules" {
                continue;
            }
            let parent = inst.parent();
            if self.dom.get_by_ref(parent).is_some_and(|p| p.class == "AvatarRules") {
                return Some(inst.referent());
            }
            if parent == settings && direct_child.is_none() {
                direct_child = Some(inst.referent());
            }
        }
        direct_child
    }

    /// Where new objects go: Workspace for places, the root for models.
    pub fn default_parent(&self) -> Ref {
        match self.kind {
            DocKind::Place => self.workspace().unwrap_or_else(|| self.dom.root_ref()),
            DocKind::Model => self.dom.root_ref(),
        }
    }

    #[inline]
    pub fn instance_or_limbo(&self, r: Ref) -> Option<&rbx_dom_weak::Instance> {
        self.dom.get_by_ref(r).or_else(|| self.limbo.get_by_ref(r))
    }

    pub fn exists(&self, r: Ref) -> bool {
        self.dom.get_by_ref(r).is_some()
    }

    /// Whether `r` is in the 3D world under Workspace `ws`: a descendant
    /// not inside a ViewportFrame (whose parts, lights and effects are its
    /// own, vf_render.rs, even on a SurfaceGui under Workspace).
    pub fn in_world(&self, ws: Ref, r: Ref) -> bool {
        let mut cur = self.dom.get_by_ref(r).map(|i| i.parent());
        while let Some(p) = cur {
            if p.is_none() {
                return false;
            }
            if p == ws {
                return true;
            }
            let i = self.dom.get_by_ref(p);
            if i.is_some_and(|i| i.class == "ViewportFrame") {
                return false;
            }
            cur = i.map(|i| i.parent());
        }
        false
    }

    pub fn is_ancestor(&self, ancestor: Ref, of: Ref) -> bool {
        let mut cur = self.dom.get_by_ref(of).map(|i| i.parent());
        while let Some(p) = cur {
            if p.is_none() {
                return false;
            }
            if p == ancestor {
                return true;
            }
            cur = self.dom.get_by_ref(p).map(|i| i.parent());
        }
        false
    }

    /// Drops refs whose ancestor is also in the list (for copy/move/delete).
    pub fn top_level(&self, refs: &[Ref]) -> Vec<Ref> {
        refs.iter()
            .copied()
            .filter(|r| self.exists(*r) && !refs.iter().any(|a| a != r && self.is_ancestor(*a, *r)))
            .collect()
    }

    #[inline]
    pub fn class_of(&self, r: Ref) -> Option<Ustr> {
        self.dom.get_by_ref(r).map(|i| i.class)
    }

    /// `class_of`, also for an instance removed to limbo.
    pub fn class_any(&self, r: Ref) -> Option<Ustr> {
        self.dom.get_by_ref(r).or_else(|| self.limbo.get_by_ref(r)).map(|i| i.class)
    }

    /// Reads a property, falling back to the class default.
    #[inline]
    pub fn prop(&self, r: Ref, name: &str) -> Option<Variant> {
        self.prop_key(r, ustr(name))
    }

    /// `prop` by an already interned name (the runtime's member routes).
    pub fn prop_key(&self, r: Ref, key: rbx_dom_weak::Ustr) -> Option<Variant> {
        let name = key.as_str();
        let inst = self.dom.get_by_ref(r)?;
        if inst.class == "ScreenGui" && matches!(name, "IgnoreGuiInset" | "ScreenInsets") {
            return Some(screen_insets_read(inst, name));
        }
        if let Some(v) = inst.properties.get(&key) {
            return Some(v.clone());
        }
        // Reflection's Terrain.MaterialColors default describes the legacy
        // palette. A modern place with no saved blob uses the 2022 tints.
        if inst.class == "Terrain" && name == "MaterialColors" && use_2022_materials(self) {
            return Some(Variant::MaterialColors(crate::terrain_mat::default_colors_2022()));
        }
        if inst.class == "Lighting" && matches!(name, "LightingStyle" | "PrioritizeLightingQuality") {
            let (style, quality) = lighting_style_default(inst);
            return Some(if name == "LightingStyle" {
                Variant::Enum(rbx_dom_weak::types::Enum::from_u32(style))
            } else {
                Variant::Bool(quality)
            });
        }
        // What doesn't depend on the instance (aliases, class defaults) is
        // worked out once per (class, name): the reflection walks it takes
        // were ~50 µs a part when a 50k-part map was cloned in.
        let plan = prop_plan(inst.class, key)?;
        if let Some(alt) = plan.stored_as {
            if let Some(v) = inst.properties.get(&alt) {
                return Some(v.clone());
            }
        }
        // Newer files keep asset ids in Content twins (MeshId → MeshContent …);
        // a saved twin wins over any class default.
        match plan.twin.and_then(|t| inst.properties.get(&t)) {
            Some(Variant::Content(c)) => {
                if let Some(uri) = c.as_uri() {
                    return Some(Variant::ContentId(rbx_dom_weak::types::ContentId::from(
                        uri.to_string(),
                    )));
                }
                // An EditableImage / EditableMesh (runtime/editable.rs): its
                // current generated id; this instance redraws on its writes.
                if let Some(uri) = c
                    .as_object()
                    .and_then(|o| crate::editable_source::content_uri(o, Some((r, name))))
                {
                    return Some(Variant::ContentId(rbx_dom_weak::types::ContentId::from(uri)));
                }
                // Stored empty (Team Create sends SunTextureContent ""): the
                // empty id, not the constructor's texture.
                if c.as_object().is_none() {
                    return Some(Variant::ContentId(rbx_dom_weak::types::ContentId::from(String::new())));
                }
            }
            // Team Create's live stream gives Content twins as plain strings.
            Some(Variant::String(uri)) => {
                return Some(Variant::ContentId(rbx_dom_weak::types::ContentId::from(
                    uri.clone(),
                )));
            }
            _ => {}
        }
        if let Some(v) = &plan.fixed {
            return Some(v.clone());
        }
        // Not serialised itself: the value lives in its XML twin
        // (Humanoid.Health → Health_XML) or, for deprecated lowercase names,
        // in the current property (maxHealth → MaxHealth).
        if let Some(v) = inst.properties.get(&plan.xml) {
            return Some(v.clone());
        }
        if let Some(v) = &plan.xml_default {
            return Some(v.clone());
        }
        match &plan.upper {
            Some(u) => self.prop(r, u),
            None => None,
        }
    }

    pub fn can_edit_structure(&self, r: Ref) -> bool {
        r != self.dom.root_ref()
            && self
                .class_of(r)
                .is_some_and(|c| c.as_str() != "Terrain" && !is_service(&c))
    }

    // ----------------------------------------------------------- undo / redo

    fn mark_change(&mut self, c: &Change) {
        match c {
            Change::Prop { r, name, .. } => self.mark_prop(*r, *name),
            Change::Name { r, .. } => self.mark_prop(*r, ustr("Name")),
            Change::Parent { r, .. }
            | Change::Create { r, .. }
            | Change::Remove { r, .. }
            | Change::Enter { r, .. }
            | Change::Destroy { r } => self.mark_tree(*r),
        }
    }

    fn apply(&mut self, c: &Change, forward: bool) {
        if self.apply_inner(c, forward) {
            self.mark_change(c);
        }
    }

    fn apply_inner(&mut self, c: &Change, forward: bool) -> bool {
        match c {
            Change::Prop { r, name, old, new } => {
                let v = if forward { new } else { old };
                if let Some(inst) = self.dom.get_by_ref_mut(*r) {
                    match v {
                        Some(v) => {
                            inst.properties.insert(*name, v.clone());
                        }
                        None => {
                            inst.properties.remove(name);
                        }
                    }
                    true
                } else {
                    false
                }
            }
            Change::Name { r, old, new } => {
                if let Some(inst) = self.dom.get_by_ref_mut(*r) {
                    inst.name = if forward { new.clone() } else { old.clone() };
                    true
                } else {
                    false
                }
            }
            Change::Parent { r, old, new } | Change::Enter { r, old, new } => {
                let mut to = if forward { *new } else { *old };
                // Undoing an arrival whose old (orphan) parent is gone leaves
                // the DataModel parentless: Brushtool brushes clones through a
                // temporary Model it destroys right after.
                if !forward && matches!(c, Change::Enter { .. }) && to.is_some() && !self.exists(to) {
                    to = Ref::none();
                }
                // (A script's instance can go back to no parent at all.)
                if self.exists(*r) && (self.exists(to) || to.is_none()) && !(to.is_some() && self.is_ancestor(*r, to)) {
                    self.dom.transfer_within(*r, to);
                    true
                } else {
                    false
                }
            }
            Change::Destroy { .. } => false,
            Change::Create { r, parent } | Change::Remove { r, parent } => {
                let into_dom = matches!(c, Change::Create { .. }) == forward;
                if into_dom {
                    if self.limbo.get_by_ref(*r).is_some() && self.exists(*parent) {
                        self.limbo.transfer(*r, &mut self.dom, *parent);
                        true
                    } else if self.exists(*r) && self.exists(*parent) && !self.is_ancestor(*r, *parent) {
                        // (Lent back to the document, parentless, because a
                        // plugin still holds it: plugin_host/edit_sync.rs.)
                        self.dom.transfer_within(*r, *parent);
                        true
                    } else {
                        false
                    }
                } else if self.exists(*r) {
                    let lr = self.limbo.root_ref();
                    self.dom.transfer(*r, &mut self.limbo, lr);
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Records an already-applied command. Commands with the same merge key
    /// within a short window fold together (dragging a number, typing).
    fn push(&mut self, label: impl Into<String>, changes: Vec<Change>, merge_key: Option<String>) {
        if changes.is_empty() {
            return;
        }
        for c in &changes {
            self.mark_change(c);
        }
        // What scripts changed since their last waypoint joins the
        // person's step (Studio: Ctrl+Z after a plugin's change and a
        // Delete reverts both).
        let mut changes = changes;
        let pending = self.take_pending_for_step();
        if !pending.is_empty() {
            changes.splice(0..0, pending);
        }
        let had_redo = !self.redo.is_empty();
        self.redo.clear();
        let now = Instant::now();
        if let (Some(key), Some(last)) = (&merge_key, self.undo.last_mut()) {
            if last.merge_key.as_ref() == Some(key)
                && now.duration_since(last.at) < Duration::from_millis(mech::UNDO_MERGE_MS)
            {
                for c in changes {
                    if let Change::Prop { r, name, new, .. } = &c {
                        if let Some(Change::Prop { new: n, .. }) = last.changes.iter_mut().find(|e| matches!(e, Change::Prop { r: r2, name: n2, .. } if r2 == r && n2 == name)) {
                            *n = new.clone();
                            continue;
                        }
                    }
                    last.changes.push(c);
                }
                last.at = now;
                self.enforce_history_budget(had_redo);
                return;
            }
        }
        let sel_before = self.selection.clone();
        self.undo.push(Command {
            label: label.into(),
            changes,
            merge_key,
            at: now,
            sel_before,
            sel_after: Vec::new(),
            display: None,
        });
        self.enforce_history_budget(had_redo);
    }

    /// Destroys every direct child of `self.limbo` whose subtree contains no
    /// `Ref` still referenced by undo, redo, pending, or active recording history.
    pub fn gc_limbo(&mut self) {
        let root = self.limbo.root_ref();
        let children: Vec<Ref> = match self.limbo.get_by_ref(root) {
            Some(inst) => inst.children().to_vec(),
            None => return,
        };
        if children.is_empty() {
            return;
        }
        let keep = self.history_refs();
        let mut stack = Vec::new();
        for child in children {
            stack.clear();
            stack.push(child);
            let mut referenced = false;
            while let Some(r) = stack.pop() {
                if keep.contains(&r) {
                    referenced = true;
                    break;
                }
                if let Some(inst) = self.limbo.get_by_ref(r) {
                    stack.extend_from_slice(inst.children());
                }
            }
            if !referenced {
                self.limbo.destroy(child);
            }
        }
    }

    pub(super) fn enforce_history_budget(&mut self, force_gc: bool) {
        let mut evicted = false;
        while self.undo.len() > mech::UNDO_LIMIT {
            self.undo.remove(0);
            evicted = true;
        }
        let mut total_bytes: usize = self
            .undo
            .iter()
            .chain(self.redo.iter())
            .map(estimate_command_bytes)
            .sum();
        while total_bytes > mech::UNDO_BYTE_BUDGET && self.undo.len() > 1 {
            let removed = self.undo.remove(0);
            total_bytes = total_bytes.saturating_sub(estimate_command_bytes(&removed));
            evicted = true;
        }
        if evicted || force_gc {
            self.gc_limbo();
        }
    }

    /// Emergency memory trim (e.g. Android `onTrimMemory`): clears redo,
    /// truncates undo to at most the last 20 steps within a 16 MiB budget,
    /// and garbage-collects unreachable limbo instances.
    pub fn trim_history_emergency(&mut self) {
        const MAX_STEPS: usize = 20;
        const MAX_BYTES: usize = 16 * 1024 * 1024;
        self.redo.clear();
        if self.undo.len() > MAX_STEPS {
            let drop_count = self.undo.len() - MAX_STEPS;
            self.undo.drain(0..drop_count);
        }
        let mut total_bytes: usize = self.undo.iter().map(estimate_command_bytes).sum();
        while total_bytes > MAX_BYTES && !self.undo.is_empty() {
            let removed = self.undo.remove(0);
            total_bytes = total_bytes.saturating_sub(estimate_command_bytes(&removed));
        }
        self.gc_limbo();
    }

    /// How many undo steps there are.
    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    pub fn can_undo(&self) -> Option<&str> {
        self.undo.last().map(|c| c.label.as_str())
    }

    pub fn can_redo(&self) -> Option<&str> {
        self.redo.last().map(|c| c.label.as_str())
    }

    pub fn undo(&mut self) -> Option<String> {
        self.history_undo_begin();
        let mut cmd = self.undo.pop()?;
        cmd.sel_after = self.selection.clone();
        for c in cmd.changes.iter().rev() {
            self.apply(c, false);
        }
        self.revision += 1;
        self.selection = cmd.sel_before.clone();
        self.prune_selection();
        let label = cmd.display.clone().unwrap_or_else(|| cmd.label.clone());
        self.history_after(true, &cmd);
        self.redo.push(cmd);
        Some(label)
    }

    pub fn redo(&mut self) -> Option<String> {
        let mut cmd = self.redo.pop()?;
        for c in cmd.changes.iter() {
            self.apply(c, true);
        }
        self.revision += 1;
        self.selection = cmd.sel_after.clone();
        self.prune_selection();
        let label = cmd.display.clone().unwrap_or_else(|| cmd.label.clone());
        cmd.merge_key = None;
        self.history_after(false, &cmd);
        self.undo.push(cmd);
        Some(label)
    }

    /// Forgets undo history and marks the document unchanged.
    pub fn clear_history(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.chs_reset();
        self.limbo = limbo_dom();
        self.saved_revision = self.revision;
    }

    fn prune_selection(&mut self) {
        let sel = std::mem::take(&mut self.selection);
        self.selection = sel
            .into_iter()
            .filter(|r| self.dom.get_by_ref(*r).is_some())
            .collect();
    }

    // ---------------------------------------------------------------- edits

    /// Sets properties on many instances as one undo step.
    pub fn set_props(
        &mut self,
        label: &str,
        edits: Vec<(Ref, Ustr, Variant)>,
        merge_key: Option<String>,
    ) {
        let mut changes = Vec::new();
        let mut edits = edits;
        let twins: Vec<_> = edits
            .iter()
            .filter_map(|(r, name, value)| {
                let class = self.dom.get_by_ref(*r)?.class;
                screen_insets_twin(class.as_str(), name.as_str(), value)
                    .or_else(|| lighting_time_twin(class.as_str(), name.as_str(), value))
                    .or_else(|| {
                        let twin = content_twin(name.as_str())?;
                        let v = match value {
                            Variant::ContentId(c) => {
                                let s = c.as_str();
                                if s.is_empty() {
                                    Variant::Content(rbx_dom_weak::types::Content::none())
                                } else {
                                    Variant::Content(rbx_dom_weak::types::Content::from_uri(s.to_string()))
                                }
                            }
                            Variant::String(s) => {
                                if s.is_empty() {
                                    Variant::Content(rbx_dom_weak::types::Content::none())
                                } else {
                                    Variant::Content(rbx_dom_weak::types::Content::from_uri(s.clone()))
                                }
                            }
                            _ => return None,
                        };
                        Some((twin, v))
                    })
                    .or_else(|| {
                        let Variant::Content(c) = value else { return None };
                        let uri = match c.value() {
                            rbx_dom_weak::types::ContentType::Uri(u) => u.clone(),
                            _ => String::new(),
                        };
                        let leg = content_legacy_names(name.as_str())
                            .into_iter()
                            .find(|l| has_prop(class.as_str(), l))?;
                        Some((leg, Variant::ContentId(rbx_dom_weak::types::ContentId::from(uri))))
                    })
                    .map(|(n, v)| (*r, ustr(n), v))
            })
            .collect();
        edits.extend(twins);
        for (r, name, value) in edits {
            let Some(inst) = self.dom.get_by_ref_mut(r) else {
                continue;
            };
            let old = inst.properties.insert(name, value.clone());
            if old.as_ref() != Some(&value) {
                changes.push(Change::Prop {
                    r,
                    name,
                    old,
                    new: Some(value),
                });
            }
        }
        self.push(label, changes, merge_key);
    }

    /// Records property values that were already changed live (gizmo drags).
    pub fn record_props(
        &mut self,
        label: &str,
        changes: Vec<(Ref, Ustr, Option<Variant>, Variant)>,
    ) {
        let changes = changes
            .into_iter()
            .filter(|(_, _, old, new)| old.as_ref() != Some(new))
            .map(|(r, name, old, new)| Change::Prop {
                r,
                name,
                old,
                new: Some(new),
            })
            .collect();
        self.push(label, changes, None);
    }

    /// Records a drag as one step: property values already changed live and
    /// instances already inserted (`(instance, parent)`, e.g. Join Surfaces welds).
    pub fn record_drag(
        &mut self,
        label: &str,
        changes: Vec<(Ref, Ustr, Option<Variant>, Variant)>,
        created: Vec<(Ref, Ref)>,
    ) {
        let mut all: Vec<Change> = changes
            .into_iter()
            .filter(|(_, _, old, new)| old.as_ref() != Some(new))
            .map(|(r, name, old, new)| Change::Prop { r, name, old, new: Some(new) })
            .collect();
        all.extend(created.into_iter().map(|(r, parent)| Change::Create { r, parent }));
        self.push(label, all, None);
    }

    /// Changes a property without recording undo (live preview while dragging).
    pub fn set_prop_live(&mut self, r: Ref, name: Ustr, value: Variant) {
        let twin = self.dom.get_by_ref(r).and_then(|inst| {
            let class = inst.class.as_str();
            screen_insets_twin(class, name.as_str(), &value)
                .or_else(|| lighting_time_twin(class, name.as_str(), &value))
                .or_else(|| {
                    let twin = content_twin(name.as_str())?;
                    let v = match &value {
                        Variant::ContentId(c) => {
                            let s = c.as_str();
                            if s.is_empty() {
                                Variant::Content(rbx_dom_weak::types::Content::none())
                            } else {
                                Variant::Content(rbx_dom_weak::types::Content::from_uri(s.to_string()))
                            }
                        }
                        Variant::String(s) => {
                            if s.is_empty() {
                                Variant::Content(rbx_dom_weak::types::Content::none())
                            } else {
                                Variant::Content(rbx_dom_weak::types::Content::from_uri(s.clone()))
                            }
                        }
                        _ => return None,
                    };
                    Some((twin, v))
                })
        });
        if let Some(inst) = self.dom.get_by_ref_mut(r) {
            inst.properties.insert(name, value);
            self.mark_prop(r, name);
        }
        if let Some((twin_name, twin_val)) = twin {
            let twin_ustr = ustr(twin_name);
            if let Some(inst) = self.dom.get_by_ref_mut(r) {
                inst.properties.insert(twin_ustr, twin_val);
                self.mark_prop(r, twin_ustr);
            }
        }
    }

    pub fn rename(&mut self, r: Ref, name: &str) {
        let Some(inst) = self.dom.get_by_ref_mut(r) else {
            return;
        };
        if inst.name == name {
            return;
        }
        let old = std::mem::replace(&mut inst.name, name.to_string());
        self.push(
            format!("Rename to {name}"),
            vec![Change::Name {
                r,
                old,
                new: name.into(),
            }],
            None,
        );
    }

    /// Moves instances under a new parent. Refuses cycles, services and the root.
    pub fn reparent(&mut self, refs: &[Ref], new_parent: Ref) -> usize {
        if !self.exists(new_parent) {
            return 0;
        }
        let mut changes = Vec::new();
        for r in self.top_level(refs) {
            if r == new_parent || self.is_ancestor(r, new_parent) || !self.can_edit_structure(r) {
                continue;
            }
            let old = self
                .dom
                .get_by_ref(r)
                .map(|i| i.parent())
                .unwrap_or_else(Ref::none);
            if old == new_parent {
                continue;
            }
            self.dom.transfer_within(r, new_parent);
            changes.push(Change::Parent {
                r,
                old,
                new: new_parent,
            });
        }
        let n = changes.len();
        self.push("Reparent", changes, None);
        n
    }

    pub fn insert(&mut self, parent: Ref, builder: InstanceBuilder) -> Ref {
        let parent = if self.exists(parent) {
            parent
        } else {
            self.default_parent()
        };
        let r = self.dom.insert(parent, builder);
        let class = self.class_of(r).map(|c| c.to_string()).unwrap_or_default();
        self.push(
            format!("Insert {class}"),
            vec![Change::Create { r, parent }],
            None,
        );
        r
    }

    pub fn remove(&mut self, refs: &[Ref]) -> usize {
        let mut changes = Vec::new();
        for r in self.top_level(refs) {
            if !self.can_edit_structure(r) {
                continue;
            }
            let parent = self
                .dom
                .get_by_ref(r)
                .map(|i| i.parent())
                .unwrap_or_else(Ref::none);
            let lr = self.limbo.root_ref();
            self.dom.transfer(r, &mut self.limbo, lr);
            changes.push(Change::Remove { r, parent });
        }
        let n = changes.len();
        self.push("Delete", changes, None);
        self.prune_selection();
        n
    }

    /// Serialises instances into clipboard bytes.
    pub fn copy(&self, refs: &[Ref]) -> Option<Vec<u8>> {
        let top: Vec<Ref> = self
            .top_level(refs)
            .into_iter()
            .filter(|r| self.can_edit_structure(*r))
            .collect();
        if top.is_empty() {
            return None;
        }
        let mut buf = Vec::new();
        rbx_binary::to_writer(&mut buf, &self.dom, &top).ok()?;
        Some(buf)
    }
}
