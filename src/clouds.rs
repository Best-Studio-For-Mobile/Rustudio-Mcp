//! Places stored on Roblox (docs/MECHANICS.md, round 27), the way Studio opens
//! them: File > Open from Roblox (Recent, My Experiences, Group Experiences,
//! Shared with Me, a place ID or link), a version picker, the download
//! cache that reopens a place offline, the document's cloud origin, Save to
//! Roblox / Publish with the version check against the server, and the
//! Team Create status. Network work runs on threads (as account_ui.rs);
//! results come back over a channel and are polled each frame.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

use egui::RichText;
use rustudio_account::cloud::{CloudPlace, GroupInfo, RecentPlace, VersionInfo};
use rustudio_account::{
    open_mode, parse_place_ref, CloudApi, CloudOrigin, OpenMode, Endpoints, Experience, ExperienceSource, PlaceCache,
    SaveOutcome, TeamCreateStatus, UniverseCollaborator, UserSearchHit, VersionType,
};

use crate::app::{Editor, Level, PendingAction};
use rustudio_core::doc::{DocKind, Document};
use crate::studio_ui::theme;

type Listing = Option<Result<Vec<Experience>, String>>;

/// An experience list that loads a page at a time.
#[derive(Default)]
pub(crate) struct Paged {
    pub list: Listing,
    pub page: u32,
    pub more: bool,
    pub loading: bool,
    /// `list` is the last session's first page (the Start Page's disk
    /// cache), shown until page 0 arrives and replaces it.
    pub refreshing: bool,
}

impl Paged {
    pub fn fresh() -> Paged {
        Paged { list: Some(Ok(Vec::new())), more: true, ..Default::default() }
    }

    /// The page to ask for next, marking it as on its way; None while one
    /// is on its way or when there are no more.
    pub fn next_page(&mut self) -> Option<u32> {
        if self.loading || !self.more {
            return None;
        }
        self.loading = true;
        Some(self.page)
    }

    /// Adds an arrived page. One from before a Refresh has the wrong number
    /// and is dropped.
    pub fn arrived(&mut self, page: u32, r: Result<(Vec<Experience>, bool), String>) {
        if page != self.page {
            return;
        }
        self.loading = false;
        let refreshing = std::mem::take(&mut self.refreshing);
        match r {
            Ok((rows, more)) if refreshing => {
                self.list = Some(Ok(rows));
                self.page = 1;
                self.more = more;
            }
            // The cached page stays when the refresh fails (offline).
            Err(_) if refreshing => self.more = false,
            Ok((rows, more)) => {
                if let Some(Ok(list)) = &mut self.list {
                    list.extend(rows);
                }
                self.page += 1;
                self.more = more;
            }
            Err(e) => {
                self.list = Some(Err(e));
                self.more = false;
            }
        }
    }
}

/// Builds the API for a job (the self-test swaps in a mock server's).
pub type ApiFactory = Arc<dyn Fn() -> Option<CloudApi> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerTab {
    Recent,
    Mine,
    Groups,
    Shared,
}

impl PickerTab {
    const ALL: [PickerTab; 4] = [PickerTab::Recent, PickerTab::Mine, PickerTab::Groups, PickerTab::Shared];

    pub fn parse(s: &str) -> Option<PickerTab> {
        Some(match s.to_ascii_lowercase().as_str() {
            "recent" => PickerTab::Recent,
            "mine" | "my" => PickerTab::Mine,
            "groups" | "group" => PickerTab::Groups,
            "shared" => PickerTab::Shared,
            _ => return None,
        })
    }

    fn label(self) -> &'static str {
        match self {
            PickerTab::Recent => "Recent",
            PickerTab::Mine => "My Experiences",
            PickerTab::Groups => "Group Experiences",
            PickerTab::Shared => "Shared with Me",
        }
    }
}

/// A place downloaded (or read from the cache), ready to become the document.
pub struct Opened {
    pub origin: CloudOrigin,
    pub bytes: Vec<u8>,
    /// Why the cached copy was used instead of Roblox's, if it was.
    pub offline: Option<String>,
    pub cache_file: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SettingsTab {
    #[default]
    BasicInfo,
    Permissions,
    Security,
    Avatar,
    World,
    Monetization,
    Places,
    Localization,
    Events,
}

impl SettingsTab {
    const ALL: [SettingsTab; 9] = [
        SettingsTab::BasicInfo,
        SettingsTab::Permissions,
        SettingsTab::Security,
        SettingsTab::Avatar,
        SettingsTab::World,
        SettingsTab::Monetization,
        SettingsTab::Places,
        SettingsTab::Localization,
        SettingsTab::Events,
    ];

    fn label(self) -> &'static str {
        match self {
            SettingsTab::BasicInfo => "Basic Info",
            SettingsTab::Permissions => "Permissions",
            SettingsTab::Security => "Security",
            SettingsTab::Avatar => "Avatar",
            SettingsTab::World => "World",
            SettingsTab::Monetization => "Monetization",
            SettingsTab::Places => "Places",
            SettingsTab::Localization => "Localization",
            SettingsTab::Events => "Events",
        }
    }
}

const PLAYABLE_DEVICES: [&str; 5] = ["Computer", "Phone", "Tablet", "Console", "VR"];
const EVENT_CATEGORIES: [&str; 6] = [
    "Content Update", "Live Event", "Challenge", "Social Hangout", "Season Launch", "Tournament",
];

#[derive(Default)]
struct ExperienceSettingsState {
    tab: SettingsTab,
    loaded_universe: Option<u64>,
    loaded_ok: bool,
    loading: bool,
    saving: bool,
    error: Option<String>,
    status_msg: Option<String>,
    name: String,
    description: String,
    genre: String,
    playable_devices: HashSet<String>,
    // Permissions & Monetization
    privacy_type: String,
    allow_private_servers: bool,
    private_server_price: i64,
    is_for_sale: bool,
    paid_access_price: i64,
    is_copying_allowed: bool,
    // Security
    studio_access_to_apis: bool,
    allow_third_party_sales: bool,
    allow_third_party_teleports: bool,
    allow_mesh_texture_apis: bool,
    // Avatar
    cloud_avatar_type: Option<u32>,
    avatar_collision_type: String,
    avatar_animation_type: String,
    avatar_scale_type: String,
    avatar_body_type: String,
    // Localization
    source_language: String,
    // Experience Events draft form
    new_event_title: String,
    new_event_subtitle: String,
    new_event_desc: String,
    new_event_category: usize,
    new_event_start_utc: String,
    new_event_end_utc: String,
    new_event_published: bool,
}

enum Msg {
    Log(Level, String),
    Page(ExperienceSource, u32, Result<(Vec<Experience>, bool), String>),
    Groups(Result<Vec<GroupInfo>, String>),
    Places(u64, Result<Vec<CloudPlace>, String>),
    Icon(u64, egui::ColorImage),
    Versions(u64, Result<Vec<VersionInfo>, String>),
    Opened(u64, Box<Opened>),
    OpenFailed(u64, String),
    /// Team Create is on: Studio would join, not download.
    TeamCreateOn(u64, Box<CloudOrigin>),
    /// Diagnostic log entry emitted by an active `start_open` worker.
    OpenLog(u64, String),
    Status(u64, TeamCreateStatus),
    SaveFinished(SaveJob, Result<SaveOutcome, String>),
    AvatarSync(u64, Result<u32, String>),
    UniverseConfig(u64, Result<serde_json::Value, String>),
    UniverseConfigSaved {
        universe_id: u64,
        root_place_id: u64,
        new_name: Option<String>,
        avatar_type: Option<u32>,
        result: Result<(), String>,
    },
    VersionReverted {
        place_id: u64,
        place_name: String,
        from_version: u64,
        result: Result<u64, String>,
    },
    TeamCreateToggled {
        universe_id: u64,
        result: Result<bool, String>,
    },
    TeamCreateDisabledForRecovery {
        universe_id: u64,
        place_id: u64,
        result: Result<bool, String>,
    },
    TeamCreateReset {
        universe_id: u64,
        place_id: u64,
        result: Result<(), String>,
    },
    CollaboratorsLoaded {
        universe_id: u64,
        result: Result<Vec<UniverseCollaborator>, String>,
    },
    CollaboratorInvited {
        universe_id: u64,
        result: Result<UniverseCollaborator, String>,
    },
    FriendsLoaded(Vec<UserSearchHit>),
    UserSearchResults {
        query: String,
        hits: Vec<UserSearchHit>,
    },
    CollaboratorRemoved {
        universe_id: u64,
        subject_type: String,
        subject_id: u64,
        result: Result<(), String>,
    },
    Done,
}

/// The newer server version that stopped a save, and what was being done.
#[derive(Debug, Clone, Copy)]
pub struct Conflict {
    pub opened: u64,
    pub server: u64,
    pub vt: VersionType,
}

/// Modal state shown after a Roblox Cloud publish succeeds.
#[derive(Debug, Clone)]
pub struct PublishedBanner {
    pub universe_id: u64,
    pub place_id: u64,
    pub place_name: String,
    pub version: Option<u64>,
}

/// Workflow state for recovering a Team Create place from its local copy when
/// Roblox's backend server is wedged or unreachable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRecovery {
    pub place_id: u64,
    pub universe_id: u64,
    pub name: String,
    pub experience: String,
    /// `false` while waiting for the local copy to finish loading; `true` once
    /// the Project Recovery modal should be shown.
    pub open: bool,
    /// Keeps a freshly-opened recovery modal alive across the single
    /// `set_document` reset that installs the downloaded local copy.
    pub(crate) preserve_next_doc_reset: bool,
    /// Active background operation label (disables actions while `Some`).
    pub busy: Option<String>,
    /// Status feedback banner inside the modal: `(is_success, message)`.
    pub feedback: Option<(bool, String)>,
}

impl ProjectRecovery {
    pub fn pending(place_id: u64, universe_id: u64, name: String, experience: String) -> Self {
        Self {
            place_id,
            universe_id,
            name,
            experience,
            open: false,
            preserve_next_doc_reset: true,
            busy: None,
            feedback: None,
        }
    }

    pub fn from_origin(origin: &CloudOrigin) -> Self {
        Self {
            place_id: origin.place_id,
            universe_id: origin.universe_id,
            name: origin.name.clone(),
            experience: origin.experience.clone(),
            open: true,
            preserve_next_doc_reset: false,
            busy: None,
            feedback: None,
        }
    }

    pub fn display_name(&self) -> String {
        if !self.name.is_empty() {
            self.name.clone()
        } else if !self.experience.is_empty() {
            self.experience.clone()
        } else {
            format!("Place {}", self.place_id)
        }
    }
}

/// Burst debounce window before auto-opening the Team Create Sync Warning Dialog.
const SYNC_DIALOG_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(350);

/// Category of a Team Create synchronization issue shown in [`SyncWarningDialog`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SyncIssueKind {
    EditFailed,
    PropertySkipped,
    EditRejected,
    IncompleteJoin,
    UnsyncedEdit,
}

impl SyncIssueKind {
    pub fn label(self) -> &'static str {
        match self {
            SyncIssueKind::EditFailed => "Edit failed",
            SyncIssueKind::PropertySkipped => "Property skipped",
            SyncIssueKind::EditRejected => "Edit rejected",
            SyncIssueKind::IncompleteJoin => "Incomplete join",
            SyncIssueKind::UnsyncedEdit => "Not synchronized",
        }
    }

    pub fn is_error(self) -> bool {
        matches!(self, SyncIssueKind::EditFailed | SyncIssueKind::EditRejected)
    }
}

/// One deduplicated Team Create sync failure or warning entry.
#[derive(Debug, Clone)]
pub struct SyncIssue {
    pub kind: SyncIssueKind,
    pub path: String,
    pub property: Option<String>,
    pub reason: String,
    pub count: usize,
    pub server_id: Option<u64>,
    pub instance_ref: Option<rbx_types::Ref>,
}

/// Interactive Team Create Sync Warning / Failure Dialog state.
#[derive(Debug, Clone)]
pub struct SyncWarningDialog {
    pub issues: Vec<SyncIssue>,
    pub dismissed_at_count: usize,
    pub manually_opened: bool,
}

fn split_sync_message(message: &str) -> (String, Option<String>, String) {
    if let Some((left, right)) = message.split_once(": ") {
        (left.to_string(), None, right.to_string())
    } else {
        ("Team Create".to_string(), None, message.to_string())
    }
}

struct SaveJob {
    document: u64,
    revision: u64,
    universe: u64,
    place: u64,
    vt: VersionType,
    from_dialog: bool,
    relink: bool,
    origin: Option<CloudOrigin>,
    avatar_sync: Option<Result<u32, String>>,
}

struct LiveSave {
    revision: u64,
    vt: VersionType,
    from_dialog: bool,
    sent: Option<std::time::Instant>,
}

struct LiveView {
    session: rustudio_net::live::LiveSession,
    model: rustudio_net::model::LiveModel,
    origin: Option<CloudOrigin>,
    place: u64,
    universe: u64,
    document_id: Option<u64>,
    requested_document_id: u64,
    owner_user: Option<u64>,
    own_player: Option<u64>,
    publish_service: Option<u64>,
    save_pending: Option<LiveSave>,
    sync_failed: bool,
    /// The last poll ran out of time with events still queued (the server's
    /// backlog after a long Play): the next poll gets a bigger budget so the
    /// catch-up ends quickly instead of replaying collaborators' cameras.
    backlogged: bool,
    drafts: crate::live_drafts::DraftStore,
    script_service: Option<u64>,
    script_configuration_sent: bool,
    next_script_request: i64,
    script_commits: HashMap<i64,(u64,std::time::Instant,String)>,
    last_presence: std::time::Instant,
    last_camera: Option<[f32; 5]>,
    /// What each referent sent this session is (by path), for reports.
    labels: HashMap<u64,String>,
    /// Referents this session deleted: a later server op naming one means
    /// the server did not apply the delete.
    deleted: HashMap<u64,String>,
    /// Document edits queued, newest last: (when, what), for the report a
    /// disconnect gives of edits the server may not have applied.
    sent: std::collections::VecDeque<(std::time::Instant,String)>,
    /// Edits that were not sent at all this session.
    unsynced: Vec<String>,
    /// Structured deduplicated sync issues for the Sync Warning Dialog.
    sync_issues: Vec<SyncIssue>,
    /// 350ms burst debounce timer for auto-opening the Sync Warning Dialog.
    sync_dialog_debounce: Option<std::time::Instant>,
    /// Total issue occurrence count acknowledged by the user.
    sync_dialog_ack_count: usize,
    /// Referents sent via `LiveOp::Create` so failed creates can be unbound.
    created_ids: HashSet<u64>,
    collaborators: HashSet<rbx_types::Ref>,
    players: HashMap<u64,u64>,
    selections: HashMap<u64,Vec<u64>>,
    last_selection: Option<Vec<rbx_types::Ref>>,
    last_activity: std::time::Instant,
    last_active: Option<bool>,
    /// The place's saved terrain voxels (SmoothGrid), fetched when the join
    /// brought a Terrain without any (`saved_terrain`).
    saved_terrain: Option<std::sync::mpsc::Receiver<SavedPlaceTerrain>>,
    terrain_lods: HashMap<[i32; 3], u8>,
    last_terrain: Option<rustudio_core::terrain::Voxels>,
}

impl LiveView {
    fn record_unsynced(&mut self, message: String) {
        if !self.unsynced.contains(&message) {
            self.unsynced.push(message);
        }
    }

    fn record_sync_issue(
        &mut self,
        kind: SyncIssueKind,
        path: String,
        property: Option<String>,
        reason: String,
        server_id: Option<u64>,
        instance_ref: Option<rbx_types::Ref>,
    ) {
        if let Some(existing) = self.sync_issues.iter_mut().find(|issue| {
            issue.kind == kind
                && issue.path == path
                && issue.property == property
                && issue.reason == reason
        }) {
            existing.count += 1;
            if existing.server_id.is_none() {
                existing.server_id = server_id;
            }
            if existing.instance_ref.is_none() {
                existing.instance_ref = instance_ref;
            }
        } else {
            self.sync_issues.push(SyncIssue {
                kind,
                path,
                property,
                reason,
                count: 1,
                server_id,
                instance_ref,
            });
        }
        self.sync_dialog_debounce = Some(std::time::Instant::now());
    }

    fn total_sync_issue_count(&self) -> usize {
        self.sync_issues.iter().map(|i| i.count).sum()
    }
}

#[derive(Default)]
struct CollabManageState {
    loaded_universe: Option<u64>,
    loading: bool,
    busy: bool,
    collaborators: Vec<UniverseCollaborator>,
    friends: Vec<UserSearchHit>,
    friends_loaded: bool,
    invite_input: String,
    invite_edit: bool,
    search_debounce_until: Option<std::time::Instant>,
    search_pending_query: String,
    search_inflight: bool,
    search_hits: Vec<UserSearchHit>,
    feedback: Option<(bool, String)>,
}

pub struct CloudUi {
    /// File > Open from Roblox.
    pub open: bool,
    pub live_collaborators_open: bool,
    collab_manage: CollabManageState,
    /// Projected 2D name labels for active Team Create collaborators (drawn in `viewport.rs`).
    pub collaborator_labels: Vec<(glam::Vec3, String)>,
    /// File > Experience Settings (the place's info).
    pub settings_open: bool,
    pub tab: PickerTab,
    pub cache: PlaceCache,
    pub endpoints: Endpoints,
    /// Set by the self-test: jobs use this API instead of the session's.
    pub api_override: Option<ApiFactory>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    jobs: usize,
    lists: HashMap<ExperienceSource, Paged>,
    groups: Option<Result<Vec<GroupInfo>, String>>,
    group_sel: Option<u64>,
    places: HashMap<u64, Result<Vec<CloudPlace>, String>>,
    icons: HashMap<u64, egui::TextureHandle>,
    icon_images: Vec<(u64, egui::ColorImage)>,
    icons_asked: HashSet<u64>,
    expanded: HashSet<u64>,
    /// The place whose versions are shown: (universe id, place id, name).
    versions_of: Option<(u64, u64, String)>,
    versions: HashMap<u64, Result<Vec<VersionInfo>, String>>,
    version_input: String,
    /// Pending confirmation to revert a place version: (universe id, place id, place name, version).
    confirm_revert: Option<(u64, u64, String, u64)>,
    exp_settings: ExperienceSettingsState,
    pub url_input: String,
    pub url_error: Option<String>,
    opened: Option<Opened>,
    /// The last open that failed (shown in the picker; the self-test reads it).
    pub open_error: Option<String>,
    live: Option<LiveView>,
    /// The opening / joining dialog (src/join_ui.rs).
    pub join: Option<crate::join_ui::JoinProgress>,
    /// Project Recovery workflow state for stuck Team Create places.
    pub recovery: Option<ProjectRecovery>,
    /// Document ID for which the subtle local-copy recovery banner was dismissed.
    recovery_banner_dismissed_doc: Option<u64>,
    /// Monotonic generation counter for `start_open` workers so a slow
    /// cancelled worker can never swallow or overwrite a newer open attempt.
    open_gen: u64,
    active_open_gen: Option<u64>,
    live_origin: Option<CloudOrigin>,
    /// Team Create and edit access of the open document's universe.
    pub status: Option<(u64, TeamCreateStatus)>,
    pub conflict: Option<Conflict>,
    conflict_from_dialog: bool,
    save_pending: bool,
    upload_mode: Option<(u64, VersionType)>,
    upload_result: Option<Result<Option<u64>, String>>,
    pub save_error: Option<String>,
    pub avatar_sync_warning: Option<String>,
    /// The last save that went through: (version, Saved/Published).
    pub last_saved: Option<(u64, VersionType)>,
    /// Publish-complete modal with Open in Roblox / Web / Console buttons.
    pub published_banner: Option<PublishedBanner>,
    /// Interactive Team Create Sync Warning / Failure Dialog.
    pub sync_dialog: Option<SyncWarningDialog>,
    window_title: String,
    /// `--open-roblox` / `--roblox-picker`: done once the session is checked.
    pub open_when_ready: Option<(u64, Option<u64>, bool)>,
    /// Save to Roblox / Publish asked for a local copy: confirm first.
    pub confirm_copy_save: Option<VersionType>,
    pub picker_when_ready: Option<PickerTab>,
    /// Opens of a Roblox place still downloading (Opened / OpenFailed /
    /// TeamCreateOn ends one).
    opening: u32,
    /// Play pressed while the opened place was still loading: it starts once
    /// the place (and so its PlaceId / GameId) is in, as Studio only lets Play
    /// run on a loaded DataModel.
    play_when_loaded: Option<rustudio_engine::runtime::RunMode>,
    /// The live session that ended while its document stays open.
    ended_live: Option<live_status::EndedLive>,
}

// The MCP server's view of the live session (src/mcp).
#[path = "cloud_mcp.rs"]
mod mcp_hooks;
// The status bar's connection indicator and what leaving the live document loses.
#[path = "live_status.rs"]
pub(crate) mod live_status;
pub(crate) use mcp_hooks::DraftState;

fn live_source_text(value:&rustudio_net::replicator::PropValue)->Option<String> {
    use rustudio_net::replicator::PropValue as P;
    match value {P::String(text)=>Some(text.clone()),P::SharedString(bytes)|P::CachedSharedString{bytes,..}=>String::from_utf8(bytes.clone()).ok(),_=>None}
}

/// How long after an edit is sent a disconnect still leaves it in doubt.
const UNCONFIRMED_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

/// The server's reason, when the stream reset carries a Roblox disconnect
/// code (QUIC application error `0x100_0000_0000 | code`; the texts are
/// Studio's own, checks/tc/disconnect_codes.txt).
fn disconnect_reason(error: &str) -> String {
    let code = error.rsplit("error ").next().and_then(|n| n.trim().parse::<u64>().ok()).filter(|c| c >> 40 == 1).map(|c| c & 0xffff);
    let text = match code {
        Some(0x101) => "the server closed the session (try rejoining in a moment)",
        Some(0x102) => "unsupported version",
        Some(0x103) => "protocol mismatch",
        Some(0x104) => "the server could not read an edit rustudio sent (Error while receiving data)",
        Some(0x105) => "Error while streaming data",
        Some(0x106) => "Error while sending data",
        Some(0x109) => "Error processing ticket",
        Some(0x114) => "the same account joined from somewhere else",
        _ => return error.to_string(),
    };
    format!("{text} ({error})")
}

#[cfg(test)]
#[test]
fn disconnect_codes_name_the_server_reason() {
    let reason = disconnect_reason("The replication stream ended: stream reset by peer: error 1099511628036");
    assert!(reason.starts_with("the server could not read an edit"), "{reason}");
    assert_eq!(disconnect_reason("The Team Create connection ended"), "The Team Create connection ended");
}

#[cfg(test)]
#[test]
fn cloud_ui_rename_and_picker_recent_display_names_sync() {
    let mut ui = CloudUi::new();
    ui.lists.insert(
        ExperienceSource::Mine,
        Paged {
            list: Some(Ok(vec![Experience {
                id: 800,
                name: "Old Title".into(),
                root_place_id: Some(801),
                creator_id: 1,
                creator_type: rustudio_account::CreatorKind::User,
                creator_name: "goy_dev".into(),
                updated: String::new(),
                team_create: None,
            }])),
            page: 1,
            more: false,
            loading: false,
            refreshing: false,
        },
    );
    ui.places.insert(
        800,
        Ok(vec![
            CloudPlace { id: 801, universe_id: 800, name: "Baseplate".into(), description: String::new() },
            CloudPlace { id: 802, universe_id: 800, name: "Arena".into(), description: String::new() },
        ]),
    );
    ui.rename_experience(800, 801, "  EXFIL [Release]  ");
    let exps = ui.lists[&ExperienceSource::Mine].list.as_ref().unwrap().as_ref().unwrap();
    assert_eq!(exps[0].name, "EXFIL [Release]");
    let places = ui.places[&800].as_ref().unwrap();
    assert_eq!(places[0].name, "EXFIL [Release]");
    assert_eq!(places[1].name, "Arena");

    let stale_root = CloudOrigin {
        universe_id: 800,
        place_id: 801,
        version: 1,
        name: "goy_dev's Place: 113020".into(),
        experience: "Baseplate".into(),
        root_place_id: 0,
        creator_id: 1,
        creator_type: rustudio_account::CreatorKind::User,
        creator_name: "goy_dev".into(),
        team_create: None,
        local_copy: false,
    };
    assert_eq!(picker_recent_display_names(&ui, &stale_root), ("EXFIL [Release]", "EXFIL [Release]"));

    let subplace = CloudOrigin {
        universe_id: 800,
        place_id: 802,
        version: 1,
        name: "Arena".into(),
        experience: "Old Title".into(),
        root_place_id: 801,
        creator_id: 1,
        creator_type: rustudio_account::CreatorKind::User,
        creator_name: "goy_dev".into(),
        team_create: None,
        local_copy: false,
    };
    assert_eq!(picker_recent_display_names(&ui, &subplace), ("Arena", "EXFIL [Release]"));

    ui.live_origin = Some(subplace.clone());
    ui.rename_place(800, 802, "  Boss Arena  ");
    assert_eq!(ui.places[&800].as_ref().unwrap()[1].name, "Boss Arena");
    assert_eq!(ui.live_origin.as_ref().unwrap().name, "Boss Arena");
    assert_eq!(ui.places[&800].as_ref().unwrap()[0].name, "EXFIL [Release]");
}

#[cfg(test)]
#[test]
fn stale_open_generation_does_not_swallow_active_open_result() {
    let mut ui = CloudUi::new();
    // Simulate open #1 started and cancelled before finishing.
    ui.opening = 1;
    ui.open_gen = 1;
    ui.active_open_gen = Some(1);
    ui.cancel_open();
    assert_eq!(ui.active_open_gen, None);

    // Simulate open #2 started while open #1 is still in flight.
    ui.opening += 1;
    ui.open_gen += 1;
    ui.active_open_gen = Some(2);

    // Open #2 finishes first: must match active_open_gen == Some(2).
    assert_eq!(ui.active_open_gen, Some(2));
    // Stale open #1 finishing later must NOT match Some(2).
    assert_ne!(ui.active_open_gen, Some(1));
}

#[cfg(test)]
#[test]
fn project_recovery_pending_opens_on_matching_place_and_survives_single_doc_reset() {
    let mut ui = CloudUi::new();
    ui.begin_pending_recovery(1001, 0, String::new(), String::new());
    assert!(ui.recovery.is_some());
    assert!(!ui.has_modal_open(), "pending recovery must not open modal until local copy loads");

    let matching_origin = CloudOrigin {
        universe_id: 2002,
        place_id: 1001,
        version: 12,
        name: "RoomsOfLocust".into(),
        experience: "Locust Experience".into(),
        root_place_id: 1001,
        creator_id: 7,
        creator_type: rustudio_account::CreatorKind::User,
        creator_name: "dev".into(),
        team_create: Some(true),
        local_copy: true,
    };
    assert!(ui.on_place_opened_for_recovery(&matching_origin));
    assert!(ui.has_modal_open());
    let rec = ui.recovery.as_ref().unwrap();
    assert!(rec.open);
    assert_eq!(rec.universe_id, 2002);
    assert_eq!(rec.name, "RoomsOfLocust");
    assert_eq!(rec.experience, "Locust Experience");

    // First document reset installs the downloaded local copy -> modal stays open.
    ui.on_document_reset_recovery();
    assert!(ui.recovery.as_ref().is_some_and(|r| r.open));

    // Subsequent document switch clears the recovery modal cleanly.
    ui.on_document_reset_recovery();
    assert!(ui.recovery.is_none());
    assert!(!ui.has_modal_open());
}

#[cfg(test)]
#[test]
fn project_recovery_clears_on_mismatch_or_cancel_and_handles_tc_results() {
    let mut ui = CloudUi::new();
    ui.begin_pending_recovery(1001, 2002, "Main".into(), "Exp".into());

    // Opening an unrelated place clears pending recovery.
    let other_origin = CloudOrigin {
        universe_id: 9999,
        place_id: 8888,
        version: 1,
        name: "Other".into(),
        experience: "Other Exp".into(),
        root_place_id: 8888,
        creator_id: 1,
        creator_type: rustudio_account::CreatorKind::User,
        creator_name: "dev".into(),
        team_create: Some(false),
        local_copy: false,
    };
    assert!(!ui.on_place_opened_for_recovery(&other_origin));
    assert!(ui.recovery.is_none());

    // Open recovery directly from a local-copy origin and test Disable TC result handling.
    let tc_origin = CloudOrigin {
        universe_id: 2002,
        place_id: 1001,
        version: 5,
        name: "RoomsOfLocust".into(),
        experience: "Locust Exp".into(),
        root_place_id: 1001,
        creator_id: 1,
        creator_type: rustudio_account::CreatorKind::User,
        creator_name: "dev".into(),
        team_create: Some(true),
        local_copy: true,
    };
    ui.open_recovery_from_origin(&tc_origin);
    ui.recovery.as_mut().unwrap().busy = Some("Disabling…".into());

    // Error keeps modal open, clears busy, and records error feedback.
    let err = ui.apply_team_create_disabled_for_recovery(2002, 1001, Err("HTTP 403".into()));
    assert!(err.is_err());
    let rec = ui.recovery.as_ref().unwrap();
    assert!(rec.busy.is_none());
    assert!(rec.feedback.as_ref().is_some_and(|(ok, msg)| !ok && msg.contains("HTTP 403")));

    // Success updates CloudUi status to team_create = Some(false) and clears busy.
    ui.recovery.as_mut().unwrap().busy = Some("Disabling…".into());
    let ok = ui.apply_team_create_disabled_for_recovery(2002, 1001, Ok(false));
    assert_eq!(ok, Ok(false));
    assert_eq!(
        ui.status.as_ref().map(|(u, s)| (*u, s.enabled)),
        Some((2002, Some(false)))
    );
    assert!(ui.recovery.as_ref().unwrap().busy.is_none());

    // Test TeamCreateReset error vs success.
    ui.recovery.as_mut().unwrap().busy = Some("Resetting…".into());
    let reset_err = ui.apply_team_create_reset(2002, 1001, Err("timeout".into()));
    assert!(reset_err.is_err());
    assert!(ui.recovery.as_ref().is_some_and(|r| r.busy.is_none()));

    ui.recovery.as_mut().unwrap().busy = Some("Resetting…".into());
    let reset_ok = ui.apply_team_create_reset(2002, 1001, Ok(()));
    assert_eq!(reset_ok, Ok(()));
    assert_eq!(
        ui.status.as_ref().map(|(u, s)| (*u, s.enabled)),
        Some((2002, Some(true)))
    );
    assert!(ui.recovery.is_none(), "successful reset closes recovery modal");
}

#[test]
fn project_recovery_modal_layout_fits_android_landscape_and_narrow_screens() {
    // Standard Android landscape phone (800x360pt)
    let (w, h, two_col) = project_recovery_modal_layout(egui::vec2(800.0, 360.0));
    assert_eq!(w, 540.0);
    assert_eq!(h, 332.0);
    assert!(two_col);

    // Taller Android landscape phone (915x411pt)
    let (w, h, two_col) = project_recovery_modal_layout(egui::vec2(915.0, 411.0));
    assert_eq!(w, 540.0);
    assert_eq!(h, 360.0);
    assert!(two_col);

    // Ultra-narrow screen (< 400pt modal width falls back to 1-column list)
    let (w, h, two_col) = project_recovery_modal_layout(egui::vec2(360.0, 740.0));
    assert_eq!(w, 328.0);
    assert_eq!(h, 360.0);
    assert!(!two_col);

    // Very short viewport clamps safely to minimum height
    let (w, h, two_col) = project_recovery_modal_layout(egui::vec2(480.0, 220.0));
    assert_eq!(w, 448.0);
    assert_eq!(h, 210.0);
    assert!(two_col);
}

/// Computes `(modal_width, modal_max_height, use_two_column_grid)` for the
/// Project Recovery modal so it fits comfortably on Android landscape phones.
fn project_recovery_modal_layout(screen: egui::Vec2) -> (f32, f32, bool) {
    let width = (screen.x - 32.0).clamp(320.0, 540.0);
    let max_height = (screen.y - 28.0).clamp(210.0, 360.0);
    let two_col = width >= 400.0;
    (width, max_height, two_col)
}

impl CloudUi {
    pub fn has_live_session(&self) -> bool { self.live.is_some() }

    /// Whether any cloud window or blocking modal dialog is currently open.
    pub fn has_modal_open(&self) -> bool {
        self.open
            || self.live_collaborators_open
            || self.settings_open
            || self.conflict.is_some()
            || self.confirm_copy_save.is_some()
            || self.save_error.is_some()
            || self.avatar_sync_warning.is_some()
            || self.published_banner.is_some()
            || self.confirm_revert.is_some()
            || self.sync_dialog.is_some()
            || self.join.is_some()
            || self.recovery.as_ref().is_some_and(|r| r.open)
    }

    pub fn new() -> Self {
        let (tx, rx) = channel();
        CloudUi {
            open: false,
            live_collaborators_open: false,
            collab_manage: CollabManageState {
                invite_edit: true,
                ..Default::default()
            },
            collaborator_labels: Vec::new(),
            settings_open: false,
            tab: PickerTab::Recent,
            cache: PlaceCache::default(),
            endpoints: Endpoints::default(),
            api_override: None,
            tx,
            rx,
            jobs: 0,
            lists: HashMap::new(),
            groups: None,
            group_sel: None,
            places: HashMap::new(),
            icons: HashMap::new(),
            icon_images: Vec::new(),
            icons_asked: HashSet::new(),
            expanded: HashSet::new(),
            versions_of: None,
            versions: HashMap::new(),
            version_input: String::new(),
            confirm_revert: None,
            exp_settings: ExperienceSettingsState::default(),
            url_input: String::new(),
            url_error: None,
            opened: None,
            open_error: None,
            live: None,
            join: None,
            recovery: None,
            recovery_banner_dismissed_doc: None,
            open_gen: 0,
            active_open_gen: None,
            live_origin: None,
            status: None,
            conflict: None,
            conflict_from_dialog: false,
            save_pending: false,
            upload_mode: None,
            upload_result: None,
            save_error: None,
            avatar_sync_warning: None,
            last_saved: None,
            published_banner: None,
            sync_dialog: None,
            window_title: String::new(),
            open_when_ready: None,
            confirm_copy_save: None,
            picker_when_ready: None,
            opening: 0,
            play_when_loaded: None,
            ended_live: None,
        }
    }

    pub fn busy(&self) -> bool {
        self.jobs > 0 || self.live.as_ref().is_some_and(|v| v.document_id.is_none())
    }

    /// Returns the cached list of Roblox groups if already fetched and non-empty.
    pub fn cached_groups(&self) -> Option<&[GroupInfo]> {
        self.groups
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .filter(|v| !v.is_empty())
            .map(Vec::as_slice)
    }

    /// The API for a job: the session's (a downloader copy, so the account
    /// lock isn't held), or the self-test's mock.
    fn factory(&self, client: Option<rustudio_core::assets::SharedClient>) -> ApiFactory {
        if let Some(f) = &self.api_override {
            return f.clone();
        }
        let ep = self.endpoints.clone();
        Arc::new(move || {
            let session = {
                let g = client.as_ref()?.lock().ok()?;
                g.as_ref()?.session.downloader()
            };
            Some(CloudApi::new(session, ep.clone(), None))
        })
    }

    fn spawn(
        &mut self,
        api: ApiFactory,
        f: impl FnOnce(Option<CloudApi>, &Sender<Msg>) + Send + 'static,
    ) {
        self.jobs += 1;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            f(api(), &tx);
            let _ = tx.send(Msg::Done);
        });
    }

    fn signed_out() -> String {
        "signed out: sign in to list experiences (Recent places cached on this computer still open)".into()
    }

    /// Updates any loaded Experience, CloudPlace, and live Team Create origin
    /// entries matching `universe_id` in place so picker lists reflect an
    /// experience rename immediately.
    pub fn rename_experience(&mut self, universe_id: u64, root_place_id: u64, new_name: &str) {
        let trimmed = new_name.trim();
        if universe_id == 0 || trimmed.is_empty() {
            return;
        }
        let mut resolved_root = root_place_id;
        for paged in self.lists.values_mut() {
            if let Some(Ok(list)) = &mut paged.list {
                for exp in list.iter_mut() {
                    if exp.id == universe_id {
                        exp.name = trimmed.to_string();
                        if resolved_root == 0 {
                            if let Some(rid) = exp.root_place_id {
                                resolved_root = rid;
                            }
                        }
                    }
                }
            }
        }
        if resolved_root > 0 {
            if let Some(Ok(places)) = self.places.get_mut(&universe_id) {
                for place in places.iter_mut() {
                    if place.id == resolved_root {
                        place.name = trimmed.to_string();
                    }
                }
            }
        }
        if let Some(o) = self.live_origin.as_mut().filter(|o| o.universe_id == universe_id) {
            o.experience = trimmed.to_string();
            if (o.root_place_id > 0 && o.place_id == o.root_place_id)
                || (resolved_root > 0 && o.place_id == resolved_root)
            {
                o.name = trimmed.to_string();
            }
        }
        if let Some(live) = self.live.as_mut() {
            if let Some(o) = live.origin.as_mut().filter(|o| o.universe_id == universe_id) {
                o.experience = trimmed.to_string();
                if (o.root_place_id > 0 && o.place_id == o.root_place_id)
                    || (resolved_root > 0 && o.place_id == resolved_root)
                {
                    o.name = trimmed.to_string();
                }
            }
        }
    }

    /// Updates any loaded `CloudPlace` and live Team Create origin entries
    /// matching `place_id` in place (e.g. after renaming a place in Asset Manager).
    pub fn rename_place(&mut self, universe_id: u64, place_id: u64, new_name: &str) {
        let trimmed = new_name.trim();
        if place_id == 0 || trimmed.is_empty() {
            return;
        }
        if universe_id > 0 {
            if let Some(Ok(places)) = self.places.get_mut(&universe_id) {
                for place in places.iter_mut() {
                    if place.id == place_id {
                        place.name = trimmed.to_string();
                    }
                }
            }
        } else {
            for res in self.places.values_mut() {
                if let Ok(places) = res {
                    for place in places.iter_mut() {
                        if place.id == place_id {
                            place.name = trimmed.to_string();
                        }
                    }
                }
            }
        }
        if let Some(o) = self.live_origin.as_mut().filter(|o| o.place_id == place_id) {
            o.name = trimmed.to_string();
        }
        if let Some(live) = self.live.as_mut() {
            if let Some(o) = live.origin.as_mut().filter(|o| o.place_id == place_id) {
                o.name = trimmed.to_string();
            }
        }
    }

    /// Drops the lists of the previous account (account switch).
    pub fn forget_lists(&mut self) {
        self.lists.clear();
        self.groups = None;
        self.group_sel = None;
        self.places.clear();
        self.versions.clear();
        self.versions_of = None;
        self.confirm_revert = None;
        self.recovery = None;
        self.recovery_banner_dismissed_doc = None;
        self.exp_settings = ExperienceSettingsState::default();
        self.collab_manage = CollabManageState {
            invite_edit: true,
            ..Default::default()
        };
        self.expanded.clear();
    }

    /// Fills the open tab's list (and Recent's icons).
    pub fn refresh(&mut self, client: Option<rustudio_core::assets::SharedClient>, tab: PickerTab) {
        let api = self.factory(client);
        match tab {
            PickerTab::Recent => {
                let ids: Vec<u64> = self.cache.recent().iter().map(|r| r.origin.universe_id).collect();
                self.request_icons(api, ids);
            }
            PickerTab::Mine => self.reset_list(api, ExperienceSource::Mine),
            PickerTab::Shared => self.reset_list(api, ExperienceSource::Shared),
            PickerTab::Groups => {
                self.groups = Some(Ok(Vec::new()));
                self.spawn(api, |a, tx| {
                    let r = a.ok_or_else(Self::signed_out).and_then(|a| a.groups_with_roles().map_err(|e| e.0));
                    let _ = tx.send(Msg::Groups(r));
                });
            }
        }
    }

    fn load_group(&mut self, client: Option<rustudio_core::assets::SharedClient>, group: u64) {
        let api = self.factory(client);
        self.reset_list(api, ExperienceSource::Group(group));
    }

    /// Starts a list again from its first page.
    fn reset_list(&mut self, api: ApiFactory, src: ExperienceSource) {
        self.lists.insert(src, Paged::fresh());
        self.load_page(api, src);
    }

    /// Asks for a list's next page, unless one is on its way or there are no more.
    fn load_page(&mut self, api: ApiFactory, src: ExperienceSource) {
        let Some(page) = self.lists.get_mut(&src).and_then(Paged::next_page) else { return };
        self.spawn(api, move |a, tx| {
            let r = a
                .ok_or_else(Self::signed_out)
                .and_then(|a| a.experiences_page(src, page, 25).map_err(|e| e.0));
            let _ = tx.send(Msg::Page(src, page, r));
        });
    }

    fn load_places(&mut self, client: Option<rustudio_core::assets::SharedClient>, universe: u64) {
        self.places.insert(universe, Ok(Vec::new()));
        self.spawn(self.factory(client), move |a, tx| {
            let r = a.ok_or_else(Self::signed_out).and_then(|a| a.places(universe).map_err(|e| e.0));
            let _ = tx.send(Msg::Places(universe, r));
        });
    }

    fn load_versions(&mut self, client: Option<rustudio_core::assets::SharedClient>, place: u64) {
        self.versions.insert(place, Ok(Vec::new()));
        self.spawn(self.factory(client), move |a, tx| {
            let r = a.ok_or_else(Self::signed_out).and_then(|a| a.versions(place).map_err(|e| e.0));
            let _ = tx.send(Msg::Versions(place, r));
        });
    }

    /// A loaded experience icon.
    pub fn icon(&self, universe: u64) -> Option<egui::TextureHandle> {
        self.icons.get(&universe).cloned()
    }

    /// Ends the live session (its worker stops).
    pub fn drop_live(&mut self) {
        self.live = None;
        self.sync_dialog = None;
    }

    /// Opens still waiting on their worker are ignored when they answer.
    pub fn cancel_open(&mut self) {
        self.active_open_gen = None;
    }

    /// Records a pending Project Recovery session that will automatically open
    /// the recovery modal as soon as the local copy of `place_id` finishes loading.
    pub fn begin_pending_recovery(
        &mut self,
        place_id: u64,
        universe_id: u64,
        name: String,
        experience: String,
    ) {
        self.recovery = Some(ProjectRecovery::pending(
            place_id,
            universe_id,
            name,
            experience,
        ));
    }

    /// Opens the Project Recovery modal immediately for an already-open cloud document.
    pub fn open_recovery_from_origin(&mut self, origin: &CloudOrigin) {
        self.recovery = Some(ProjectRecovery::from_origin(origin));
    }

    /// Closes the Project Recovery modal and clears its state.
    pub fn close_recovery(&mut self) {
        self.recovery = None;
    }

    /// Clears a pending recovery that has not yet opened its modal (e.g., if
    /// the local-copy download was cancelled or failed).
    pub fn cancel_pending_recovery(&mut self) {
        if self.recovery.as_ref().is_some_and(|r| !r.open) {
            self.recovery = None;
        }
    }

    /// Transitions a matching pending recovery into the open modal state when
    /// `Msg::Opened` delivers the local copy, backfilling any missing metadata.
    pub fn on_place_opened_for_recovery(&mut self, origin: &CloudOrigin) -> bool {
        let Some(rec) = self.recovery.as_mut() else {
            return false;
        };
        if !rec.open && rec.place_id == origin.place_id {
            if rec.universe_id == 0 {
                rec.universe_id = origin.universe_id;
            }
            if rec.name.is_empty() {
                rec.name = origin.name.clone();
            }
            if rec.experience.is_empty() {
                rec.experience = origin.experience.clone();
            }
            rec.open = true;
            return true;
        }
        if rec.place_id != origin.place_id {
            self.recovery = None;
        }
        false
    }

    /// Called when the editor switches documents: preserves a freshly-triggered
    /// recovery across the single `set_document` call that installs its local
    /// copy, and clears recovery on any subsequent document switch.
    pub fn on_document_reset_recovery(&mut self) {
        if let Some(rec) = self.recovery.as_mut() {
            if rec.preserve_next_doc_reset {
                rec.preserve_next_doc_reset = false;
            } else {
                self.recovery = None;
            }
        }
        self.recovery_banner_dismissed_doc = None;
    }

    /// Applies the result of disabling Team Create for Project Recovery.
    pub fn apply_team_create_disabled_for_recovery(
        &mut self,
        universe_id: u64,
        place_id: u64,
        result: Result<bool, String>,
    ) -> Result<bool, String> {
        if let Some(rec) = self.recovery.as_mut().filter(|r| r.place_id == place_id) {
            rec.busy = None;
        }
        match result {
            Ok(enabled) => {
                let st = self
                    .status
                    .take()
                    .filter(|(u, _)| *u == universe_id)
                    .map(|(_, mut s)| {
                        s.enabled = Some(enabled);
                        s
                    })
                    .unwrap_or_else(|| TeamCreateStatus {
                        enabled: Some(enabled),
                        ..Default::default()
                    });
                self.status = Some((universe_id, st));
                if let Some(rec) = self.recovery.as_mut().filter(|r| r.place_id == place_id) {
                    rec.feedback = Some((
                        true,
                        "Team Create disabled on Roblox. Saving recovered place…".into(),
                    ));
                }
                Ok(enabled)
            }
            Err(e) => {
                if let Some(rec) = self.recovery.as_mut().filter(|r| r.place_id == place_id) {
                    rec.feedback = Some((false, format!("Could not disable Team Create: {e}")));
                }
                Err(e)
            }
        }
    }

    /// Applies the result of resetting Team Create (Off -> On) for Project Recovery.
    pub fn apply_team_create_reset(
        &mut self,
        universe_id: u64,
        place_id: u64,
        result: Result<(), String>,
    ) -> Result<(), String> {
        if let Some(rec) = self.recovery.as_mut().filter(|r| r.place_id == place_id) {
            rec.busy = None;
        }
        match result {
            Ok(()) => {
                let st = self
                    .status
                    .take()
                    .filter(|(u, _)| *u == universe_id)
                    .map(|(_, mut s)| {
                        s.enabled = Some(true);
                        s
                    })
                    .unwrap_or_else(|| TeamCreateStatus {
                        enabled: Some(true),
                        ..Default::default()
                    });
                self.status = Some((universe_id, st));
                if self.recovery.as_ref().is_some_and(|r| r.place_id == place_id) {
                    self.recovery = None;
                }
                Ok(())
            }
            Err(e) => {
                if let Some(rec) = self.recovery.as_mut().filter(|r| r.place_id == place_id) {
                    rec.feedback = Some((false, e.clone()));
                }
                Err(e)
            }
        }
    }

    pub fn request_experience_icons(&mut self, client: Option<rustudio_core::assets::SharedClient>, ids: Vec<u64>) {
        self.request_icons(self.factory(client), ids);
    }

    /// Experience icons from thumbnails.roblox.com, each once.
    fn request_icons(&mut self, api: ApiFactory, ids: Vec<u64>) {
        let ids: Vec<u64> = ids.into_iter().filter(|i| self.icons_asked.insert(*i)).collect();
        if ids.is_empty() {
            return;
        }
        self.spawn(api, move |a, tx| {
            let Some(a) = a else { return };
            let Ok(urls) = a.icon_urls(&ids) else { return };
            for (id, url) in urls {
                let Ok(bytes) = a.image(&url) else { continue };
                let Ok(img) = image::load_from_memory(&bytes) else { continue };
                let img = img.thumbnail(150, 150).to_rgba8();
                let size = [img.width() as usize, img.height() as usize];
                let _ = tx.send(Msg::Icon(id, egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw())));
            }
        });
    }

    /// Opens a place as Studio does: its universe's Team Create status
    /// first; Team Create on means joining the live session
    /// ([`Editor::open_team_create`]) unless `as_copy` asks for a local copy
    /// of the last saved version. Otherwise the latest version (or
    /// `version`) downloads; the cached copy when Roblox can't be asked.
    pub fn start_open(
        &mut self,
        client: Option<rustudio_core::assets::SharedClient>,
        place: u64,
        version: Option<u64>,
        as_copy: bool,
    ) {
        self.open_error = None;
        self.opening += 1;
        self.open_gen = self.open_gen.wrapping_add(1).max(1);
        let gen = self.open_gen;
        self.active_open_gen = Some(gen);
        let jp = crate::join_ui::JoinProgress::new(place).with_open_options(version, as_copy);
        jp.log_line(format!(
            "Cloud open requested: place_id={place} version={version:?} as_copy={as_copy}"
        ));
        self.join = Some(jp);
        let cache = self.cache.clone();
        self.spawn(self.factory(client), move |a, tx| {
            let log_open = |msg: String| {
                let _ = tx.send(Msg::OpenLog(gen, msg));
            };
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let what = match version {
                    Some(v) => format!("place {place} version {v}"),
                    None => format!("place {place}"),
                };
                let _ = tx.send(Msg::Log(Level::Info, format!("Opening {what} from Roblox…")));
                // A cached Team Create place opens as a copy: the live session
                // can't be what's on disk.
                let from_cache = |why: String| -> Option<Opened> {
                    let (mut origin, bytes, path) = cache.load(place, version)?;
                    origin.local_copy = as_copy || origin.team_create == Some(true);
                    Some(Opened {
                        origin,
                        bytes,
                        offline: Some(why),
                        cache_file: Some(path),
                    })
                };
                let Some(mut a) = a else {
                    log_open("CloudApi unavailable (signed out); checking local cache".into());
                    let msg = match from_cache("signed out".into()) {
                        Some(o) => {
                            log_open(format!("Loaded cached place {place} offline"));
                            Msg::Opened(gen, Box::new(o))
                        }
                        None => {
                            log_open("No cached place found while signed out".into());
                            Msg::OpenFailed(gen, format!("Could not open {what}: {}", Self::signed_out()))
                        }
                    };
                    let _ = tx.send(msg);
                    return;
                };
                a.session = a.session.with_timeout(std::time::Duration::from_secs(20));
                let refused = |e: &str| {
                    let l = e.to_ascii_lowercase();
                    l.contains("won't give")
                        || l.contains("has no place")
                        || l.contains("http 401")
                        || l.contains("http 403")
                        || l.contains("http 404")
                        || l.contains("unauthorized")
                        || l.contains("forbidden")
                };
                let mut resolved = Err(String::new());
                for attempt in 0..3u32 {
                    let t0 = std::time::Instant::now();
                    log_open(format!("Resolving place_id={place} (attempt {}/3)", attempt + 1));
                    match a.resolve(place) {
                        Ok(o) => {
                            log_open(format!(
                                "Resolved place_id={place} -> universe_id={} name={:?} team_create={:?} ({}ms)",
                                o.universe_id,
                                o.name,
                                o.team_create,
                                t0.elapsed().as_millis()
                            ));
                            resolved = Ok(o);
                            break;
                        }
                        Err(e) => {
                            let is_refused = refused(&e.0);
                            log_open(format!(
                                "Resolve attempt {}/3 failed ({}ms, refused={is_refused}): {}",
                                attempt + 1,
                                t0.elapsed().as_millis(),
                                e.0
                            ));
                            resolved = Err(e.0);
                            if is_refused || attempt == 2 {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_secs(1u64 << attempt));
                        }
                    }
                }
                let mut origin = match resolved {
                    Ok(o) => o,
                    Err(e) => {
                        let msg = match (!refused(&e)).then(|| from_cache(e.clone())).flatten() {
                            Some(o) => {
                                log_open(format!("Resolve failed; falling back to local cache ({e})"));
                                Msg::Opened(gen, Box::new(o))
                            }
                            None => Msg::OpenFailed(gen, format!("Could not open {what}: {e}")),
                        };
                        let _ = tx.send(msg);
                        return;
                    }
                };
                let tc_t0 = std::time::Instant::now();
                let mut st = a.team_create(origin.universe_id);
                st.enabled = st.enabled.or(origin.team_create);
                origin.team_create = st.enabled;
                log_open(format!(
                    "Team Create status for universe_id={}: enabled={:?} can_edit={:?} ({}ms)",
                    origin.universe_id,
                    st.enabled,
                    st.can_edit(),
                    tc_t0.elapsed().as_millis()
                ));
                let _ = tx.send(Msg::Status(origin.universe_id, st.clone()));
                let download_copy = as_copy || version.is_some();
                if open_mode(st.enabled, download_copy) == OpenMode::JoinTeamCreate {
                    log_open(format!(
                        "Branch: Team Create live join (place_id={place}, universe_id={})",
                        origin.universe_id
                    ));
                    // Live Team Create sessions count as opened too.
                    let _ = cache.remember(&origin);
                    let _ = tx.send(Msg::TeamCreateOn(gen, Box::new(origin)));
                    return;
                }
                origin.local_copy = download_copy && st.enabled == Some(true);
                log_open(format!(
                    "Branch: downloading place file (place_id={place}, version={version:?}, local_copy={})",
                    origin.local_copy
                ));
                a.session = a.session.with_timeout(std::time::Duration::from_secs(45));
                let mut downloaded = Err(String::new());
                for attempt in 0..3u32 {
                    let dl_t0 = std::time::Instant::now();
                    match a.download(place, version) {
                        Ok(pair) => {
                            log_open(format!(
                                "Downloaded place_id={place} version={} ({} bytes, {}ms)",
                                pair.1,
                                pair.0.len(),
                                dl_t0.elapsed().as_millis()
                            ));
                            downloaded = Ok(pair);
                            break;
                        }
                        Err(e) => {
                            let is_refused = refused(&e.0);
                            log_open(format!(
                                "Download attempt {}/3 failed ({}ms, refused={is_refused}): {}",
                                attempt + 1,
                                dl_t0.elapsed().as_millis(),
                                e.0
                            ));
                            downloaded = Err(e.0);
                            if is_refused || attempt == 2 {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_secs(1u64 << attempt));
                        }
                    }
                }
                let opened = match downloaded {
                    Ok((bytes, v)) => {
                        origin.version = v;
                        let cache_file = cache.store(&origin, &bytes).ok();
                        Opened {
                            origin,
                            bytes,
                            offline: None,
                            cache_file,
                        }
                    }
                    Err(e) => {
                        // Roblox refused (no access, no such place): say so. A
                        // network failure falls back to the cache.
                        match (!refused(&e)).then(|| from_cache(e.clone())).flatten() {
                            Some(o) => {
                                log_open(format!("Download failed; falling back to local cache ({e})"));
                                o
                            }
                            None => {
                                let _ = tx.send(Msg::OpenFailed(gen, format!("Could not open {what}: {e}")));
                                return;
                            }
                        }
                    }
                };
                let _ = cache.remember(&opened.origin);
                let _ = tx.send(Msg::Opened(gen, Box::new(opened)));
            }));
            if res.is_err() {
                log_open(format!("Background loader panicked while opening place {place}"));
                let _ = tx.send(Msg::OpenFailed(
                    gen,
                    format!(
                        "Background loader stopped unexpectedly while opening place {place}; click Retry to try again"
                    ),
                ));
            }
        });
    }

    /// Saves the open cloud document as a new version (Saved or
    /// Published), serializing the submitted snapshot on the save worker.
    fn start_save(
        &mut self,
        client: Option<rustudio_core::assets::SharedClient>,
        doc: &Document,
        mut job: SaveJob,
        overwrite: bool,
    ) {
        self.save_error = None;
        self.avatar_sync_warning = None;
        self.conflict = None;
        self.save_pending = true;
        let avatar_type = doc_avatar_type(doc);
        let (mut dom, roots) = doc.save_snapshot();
        let cache = self.cache.clone();
        self.spawn(self.factory(client), move |api, tx| {
            let result = (|| {
                let mut api = api.ok_or_else(|| "Sign in to save or publish places to Roblox".to_owned())?;
                api.session = api.session.with_timeout(std::time::Duration::from_secs(20));
                // Upload any local imported `rbxtemp://rustudio/import/...` meshes,
                // textures, and audio to Roblox before serializing so published
                // MeshParts never render invisible in live Roblox games.
                let uploaded_count = materialize_local_assets_for_publish(&api, None, &mut dom);
                if uploaded_count > 0 {
                    let _ = tx.send(Msg::Log(
                        Level::Info,
                        format!("Uploaded {uploaded_count} local imported asset(s) to Roblox before publishing"),
                    ));
                }
                // Studio compresses uploaded place chunks with zstd
                // (DFFlagStudioZstdPlaceUploadCompressionRollout).
                let mut bytes = Vec::new();
                rbx_binary::Serializer::new()
                    .compression_type(rbx_binary::CompressionType::Zstd)
                    .serialize(&mut bytes, &dom, &roots)
                    .map_err(|err| format!("Could not encode the place: {err}"))?;
                let (mut origin, outcome) = if let Some(origin) = job.origin.take() {
                    let outcome = api.save_place(&origin, &bytes, false, job.vt, overwrite)
                        .map_err(|err| err.0)?;
                    (origin, outcome)
                } else {
                    let mut origin = api.resolve(job.place).map_err(|err| err.0)?;
                    if origin.universe_id != job.universe {
                        return Err("The selected place belongs to a different universe".into());
                    }
                    origin.local_copy = origin.team_create == Some(true);
                    let version = api.upload_place(job.universe, job.place, &bytes, false, job.vt)
                        .map_err(|err| err.0)?;
                    (origin, SaveOutcome::Saved { version })
                };
                if let SaveOutcome::Saved { version } = outcome {
                    origin.version = version;
                    if job.vt == VersionType::Published {
                        if let Some(av) = avatar_type {
                            job.avatar_sync = Some(
                                api.set_universe_avatar_type(origin.universe_id, av)
                                    .map(|()| av)
                                    .map_err(|err| err.0),
                            );
                        }
                    }
                    let _ = cache.store(&origin, &bytes);
                    let _ = cache.remember(&origin);
                    job.origin = Some(origin);
                }
                Ok(outcome)
            })();
            let _ = tx.send(Msg::SaveFinished(job, result));
        });
    }

    pub fn take_opened(&mut self) -> Option<Opened> {
        self.opened.take()
    }
}

/// Resilient Roblox Studio-style decoder for downloaded cloud place bytes:
/// tries standard `Document::from_place_bytes` first, then falls back to
/// transparent gzip/zstd decompression, XML control-character sanitization with
/// unknown-property tolerance, or binary RBXL chunk recovery (trimming trailing
/// garbage / skipping corrupt non-structural chunks).
fn decode_place_bytes_resilient(bytes: &[u8], title: &str) -> Result<(Document, Option<String>), String> {
    match Document::from_place_bytes(bytes, title.to_string()) {
        Ok(doc) => return Ok((doc, None)),
        Err(primary_err) => {
            // 1. Transparent gzip or zstd wrapper around a place file.
            if bytes.starts_with(&[0x1f, 0x8b]) {
                use std::io::Read;
                let mut dec = flate2::read::GzDecoder::new(bytes);
                let mut out = Vec::new();
                if dec.read_to_end(&mut out).is_ok() {
                    if let Ok(doc) = Document::from_place_bytes(&out, title.to_string()) {
                        return Ok((doc, Some("decompressed gzip-wrapped place payload".into())));
                    }
                }
            } else if bytes.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
                if let Ok(out) = zstd::stream::decode_all(bytes) {
                    if let Ok(doc) = Document::from_place_bytes(&out, title.to_string()) {
                        return Ok((doc, Some("decompressed zstd-wrapped place payload".into())));
                    }
                }
            }

            // 2. Resilient XML (.rbxlx) recovery: strip invalid XML 1.0 control
            //    chars and decode with unknown-property tolerance.
            let trimmed = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
            let first_non_ws = trimmed.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(trimmed.len());
            if trimmed[first_non_ws..].starts_with(b"<") {
                let mut sanitized = Vec::with_capacity(trimmed.len());
                let mut stripped = 0usize;
                for &b in &trimmed[first_non_ws..] {
                    if b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r') {
                        stripped += 1;
                    } else {
                        sanitized.push(b);
                    }
                }
                let opts = rbx_xml::DecodeOptions::new()
                    .property_behavior(rbx_xml::DecodePropertyBehavior::ReadUnknown);
                if let Ok(dom) = rbx_xml::from_reader(sanitized.as_slice(), opts) {
                    let doc = Document::from_play_dom(dom, title.to_string());
                    let note = if stripped > 0 {
                        format!("sanitized {stripped} invalid XML control byte(s) and loaded with unknown-property tolerance")
                    } else {
                        "loaded XML place with unknown-property tolerance".into()
                    };
                    return Ok((doc, Some(note)));
                }
            }

            // 3. Resilient Binary (.rbxl) recovery: salvage valid chunks and
            //    skip corrupt non-structural chunks or trailing garbage.
            if bytes.starts_with(b"<roblox!\x89\xff\x0d\x0a\x1a\x0a") && bytes.len() >= 32 {
                if let Some((rebuilt, skipped_chunks)) = salvage_binary_place_chunks(bytes) {
                    if let Ok(dom) = rbx_binary::from_reader(rebuilt.as_slice()) {
                        let doc = Document::from_play_dom(dom, title.to_string());
                        let note = if skipped_chunks > 0 {
                            format!("skipped {skipped_chunks} corrupt binary chunk(s)")
                        } else {
                            "trimmed trailing corrupt bytes after END chunk".into()
                        };
                        return Ok((doc, Some(note)));
                    }
                }
            }

            Err(primary_err)
        }
    }
}

/// Walks a Roblox binary (.rbxl) chunk stream and rebuilds a clean stream,
/// dropping trailing garbage after `END\0` and skipping corrupt compressed
/// non-structural chunks (`PROP`/`META`/`SSTR`) whose payloads fail to decode.
fn salvage_binary_place_chunks(bytes: &[u8]) -> Option<(Vec<u8>, usize)> {
    if bytes.len() < 32 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&bytes[..32]);
    let mut pos = 32usize;
    let mut skipped = 0usize;
    let mut saw_end = false;
    while pos + 16 <= bytes.len() {
        let tag = &bytes[pos..pos + 4];
        let comp_len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
        let uncomp_len = u32::from_le_bytes(bytes[pos + 8..pos + 12].try_into().ok()?) as usize;
        let payload_len = if comp_len == 0 { uncomp_len } else { comp_len };
        let next = pos.checked_add(16)?.checked_add(payload_len)?;
        if next > bytes.len() {
            // Truncated trailing chunk: stop here and append a clean END chunk.
            skipped += 1;
            break;
        }
        let payload = &bytes[pos + 16..next];
        if tag == b"END\0" {
            out.extend_from_slice(&bytes[pos..next]);
            saw_end = true;
            pos = next;
            break;
        }
        // Validate compressed non-structural chunks so a single corrupt PROP/META/SSTR
        // chunk doesn't poison rbx_binary::from_reader.
        let non_structural = matches!(tag, b"PROP" | b"META" | b"SSTR");
        let chunk_ok = if comp_len > 0 && non_structural {
            if payload.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
                zstd::stream::decode_all(payload).is_ok_and(|d| d.len() == uncomp_len)
            } else {
                // LZ4-compressed chunk: let rbx_binary handle valid ones; only skip
                // obviously empty/corrupt payloads.
                !payload.is_empty()
            }
        } else {
            true
        };
        if chunk_ok {
            out.extend_from_slice(&bytes[pos..next]);
        } else {
            skipped += 1;
        }
        pos = next;
    }
    if !saw_end {
        out.extend_from_slice(b"END\0");
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&9u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(b"</roblox>");
    }
    if skipped > 0 || pos < bytes.len() {
        Some((out, skipped))
    } else {
        None
    }
}

fn doc_avatar_type(doc: &Document) -> Option<u32> {
    let root = doc.dom.root_ref();
    doc.find_child(root, "StarterPlayer")
        .and_then(|sp| rustudio_render::scene::enum_u32(doc.prop(sp, "GameSettingsAvatar")))
        .or_else(|| {
            doc.find_avatar_body_rules()
                .and_then(|b| rustudio_render::scene::enum_u32(doc.prop(b, "AvatarType")))
        })
}

fn avatar_type_label(v: u32) -> &'static str {
    match v {
        0 => "R6",
        1 => "R15",
        2 => "Player Choice",
        _ => "Unknown",
    }
}

fn parse_universe_avatar_type(v: &serde_json::Value) -> Option<u32> {
    if let Some(s) = v.as_str() {
        match s {
            "MorphToR6" | "R6" => Some(0),
            "MorphToR15" | "R15" => Some(1),
            "PlayerChoice" => Some(2),
            _ => None,
        }
    } else if let Some(n) = v.as_u64() {
        match n {
            0 => Some(0),
            1 => Some(1),
            2 => Some(2),
            _ => None,
        }
    } else {
        None
    }
}

fn universe_avatar_type_str(v: u32) -> &'static str {
    match v {
        0 => "MorphToR6",
        1 => "MorphToR15",
        _ => "PlayerChoice",
    }
}

fn doc_f32(doc: &Document, r: rbx_dom_weak::types::Ref, prop: &str, default: f32) -> f32 {
    match doc.prop(r, prop) {
        Some(rbx_dom_weak::types::Variant::Float32(v)) => v,
        Some(rbx_dom_weak::types::Variant::Float64(v)) => v as f32,
        Some(rbx_dom_weak::types::Variant::Int32(v)) => v as f32,
        Some(rbx_dom_weak::types::Variant::Int64(v)) => v as f32,
        _ => default,
    }
}

impl Editor {
    /// The editor's side of the cloud jobs, once a frame.
    pub fn cloud_poll(&mut self, ctx: &egui::Context) {
        let checked = !matches!(self.game.account.state, crate::account_ui::SessionState::Checking(_));
        if checked {
            if let Some((p, v, copy)) = self.cloud.open_when_ready.take() {
                self.perform_open_cloud(p, v, copy);
            }
            if let Some(tab) = self.cloud.picker_when_ready.take() {
                self.cloud.open = true;
                self.cloud.tab = tab;
                let client = self.game.account.shared_client();
                self.cloud.refresh(client, tab);
            }
        }
        while let Ok(m) = self.cloud.rx.try_recv() {
            match m {
                Msg::Log(l, t) => self.push_log(l, t),
                Msg::Page(src, page, r) => {
                    if let Ok((rows, _)) = &r {
                        let _ = self.cloud.cache.sync_experience_names(rows);
                    }
                    if let Some(p) = self.cloud.lists.get_mut(&src) {
                        p.arrived(page, r);
                    }
                }
                Msg::Groups(r) => {
                    if let Ok(g) = &r {
                        crate::group_icons::request(ctx, &self.cloud.endpoints.thumbnails, g.iter().map(|g| g.id));
                        if self.cloud.group_sel.is_none() {
                            self.cloud.group_sel = g.first().map(|g| g.id);
                        }
                    }
                    self.cloud.groups = Some(r);
                }
                Msg::Places(u, r) => {
                    self.cloud.places.insert(u, r);
                }
                Msg::Icon(u, img) => self.cloud.icon_images.push((u, img)),
                Msg::Versions(p, r) => {
                    self.cloud.versions.insert(p, r);
                }
                Msg::OpenLog(gen, line) => {
                    if self.cloud.active_open_gen == Some(gen) {
                        if let Some(j) = self.cloud.join.as_mut() {
                            j.log_line(line);
                        }
                    }
                }
                Msg::Opened(gen, _) | Msg::TeamCreateOn(gen, _) | Msg::OpenFailed(gen, _)
                    if self.cloud.active_open_gen != Some(gen) =>
                {
                    self.cloud.opening = self.cloud.opening.saturating_sub(1);
                }
                Msg::Opened(_, o) => {
                    self.cloud.active_open_gen = None;
                    self.cloud.opening = self.cloud.opening.saturating_sub(1);
                    self.cloud.on_place_opened_for_recovery(&o.origin);
                    self.cloud.opened = Some(*o);
                    self.cloud.join = None;
                }
                Msg::TeamCreateOn(_, o) => {
                    // As in Studio: a Team Create place opens by joining
                    // its live session, without asking.
                    self.cloud.active_open_gen = None;
                    self.cloud.opening = self.cloud.opening.saturating_sub(1);
                    let j = self.cloud.join.get_or_insert_with(|| crate::join_ui::JoinProgress::new(o.place_id));
                    j.found(o.universe_id, &o.name, &o.experience);
                    let api = self.cloud.factory(self.game.account.shared_client());
                    self.cloud.request_icons(api, vec![o.universe_id]);
                    self.info(format!(
                        "Team Create is on for {} (universe {}): joining the live session",
                        o.experience, o.universe_id
                    ));
                    self.cloud.live_origin = Some((*o).clone());
                    self.open_team_create(o.universe_id, o.place_id);
                }
                Msg::OpenFailed(_, e) => {
                    self.cloud.active_open_gen = None;
                    self.cloud.opening = self.cloud.opening.saturating_sub(1);
                    self.cloud.cancel_pending_recovery();
                    if let Some(j) = self.cloud.join.as_mut() {
                        j.fail(e.clone());
                    }
                    self.error(e.clone());
                    self.cloud.open_error = Some(e);
                }
                Msg::Status(u, st) => {
                    let already_live = self.live_team_create_ids().is_some_and(|(lu, _)| lu == u);
                    if already_live {
                        if st.can_edit() == Some(false) {
                            self.warn(self.describe_team_create_status(u, &st));
                        }
                    } else if self.game.doc.cloud.as_ref().is_some_and(|o| o.universe_id == u) {
                        let line = self.describe_team_create_status(u, &st);
                        if st.enabled == Some(true) || st.can_edit() == Some(false) {
                            self.warn(line);
                        } else {
                            self.info(line);
                        }
                    }
                    self.cloud.status = Some((u, st));
                }
                Msg::SaveFinished(job, result) => {
                    self.finish_cloud_save(job, result);
                    ctx.request_repaint();
                }
                Msg::AvatarSync(universe_id, result) => {
                    self.log_avatar_sync(universe_id, result);
                    ctx.request_repaint();
                }
                Msg::UniverseConfig(u, r) => {
                    if self.cloud.exp_settings.loaded_universe == Some(u) {
                        self.cloud.exp_settings.loading = false;
                        match r {
                            Ok(cfg) => {
                                let s = &mut self.cloud.exp_settings;
                                s.loaded_ok = true;
                                s.error = None;
                                if let Some(name) = cfg.get("name").and_then(|v| v.as_str()) {
                                    s.name = name.to_string();
                                }
                                s.description = cfg
                                    .get("description")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                s.playable_devices.clear();
                                if let Some(arr) = cfg.get("playableDevices").and_then(|v| v.as_array()) {
                                    for dev in arr {
                                        if let Some(d) = dev.as_str() {
                                            s.playable_devices.insert(d.to_string());
                                        }
                                    }
                                }
                                s.studio_access_to_apis = cfg
                                    .get("studioAccessToApisAllowed")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                s.allow_third_party_sales = cfg
                                    .pointer("/permissions/IsThirdPartyPurchaseAllowed")
                                    .or_else(|| cfg.pointer("/permissions/isThirdPartyPurchaseAllowed"))
                                    .or_else(|| cfg.get("allowThirdPartySales"))
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                s.allow_third_party_teleports = cfg
                                    .pointer("/permissions/IsThirdPartyTeleportAllowed")
                                    .or_else(|| cfg.pointer("/permissions/isThirdPartyTeleportAllowed"))
                                    .or_else(|| cfg.get("allowThirdPartyTeleports"))
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                s.genre = cfg
                                    .get("genre")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("All")
                                    .to_string();
                                s.privacy_type = cfg
                                    .get("privacyType")
                                    .and_then(|v| v.as_str())
                                    .map(str::to_string)
                                    .unwrap_or_else(|| {
                                        if cfg.get("isFriendsOnly").and_then(|v| v.as_bool()).unwrap_or(false) {
                                            "Friends".to_string()
                                        } else {
                                            "Public".to_string()
                                        }
                                    });
                                s.allow_private_servers = cfg
                                    .get("allowPrivateServers")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                s.private_server_price = cfg
                                    .get("privateServerPrice")
                                    .and_then(|v| v.as_i64())
                                    .unwrap_or(0);
                                s.is_for_sale = cfg
                                    .get("isForSale")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                s.paid_access_price = cfg
                                    .get("price")
                                    .and_then(|v| v.as_i64())
                                    .unwrap_or(0);
                                s.is_copying_allowed = cfg
                                    .get("isCopyingAllowed")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                s.allow_mesh_texture_apis = cfg
                                    .get("isMeshTextureApiAccessAllowed")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                s.cloud_avatar_type = cfg
                                    .get("universeAvatarType")
                                    .and_then(parse_universe_avatar_type);
                                s.avatar_collision_type = cfg
                                    .get("universeCollisionType")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("OuterBox")
                                    .to_string();
                                s.avatar_animation_type = cfg
                                    .get("universeAnimationType")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("PlayerChoice")
                                    .to_string();
                                s.avatar_scale_type = cfg
                                    .get("universeScaleType")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("AllScales")
                                    .to_string();
                                s.avatar_body_type = cfg
                                    .get("universeBodyType")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("Standard")
                                    .to_string();
                            }
                            Err(e) => {
                                self.cloud.exp_settings.loaded_ok = false;
                                self.cloud.exp_settings.error = Some(e);
                            }
                        }
                        ctx.request_repaint();
                    }
                }
                Msg::UniverseConfigSaved { universe_id, root_place_id, new_name, avatar_type, result } => {
                    if self.cloud.exp_settings.loaded_universe == Some(universe_id) {
                        self.cloud.exp_settings.saving = false;
                    }
                    match result {
                        Ok(()) => {
                            if let Some(name) = new_name {
                                let mut updated_place_id = 0;
                                let mut updated_root_place_id = root_place_id;
                                let mut is_root_place = false;
                                let mut is_local_copy = false;
                                if let Some(o) = self.game.doc.cloud.as_mut().filter(|o| o.universe_id == universe_id) {
                                    o.experience = name.clone();
                                    updated_place_id = o.place_id;
                                    if updated_root_place_id == 0 {
                                        updated_root_place_id = o.root_place_id;
                                    }
                                    is_local_copy = o.local_copy;
                                    is_root_place = updated_root_place_id > 0 && o.place_id == updated_root_place_id;
                                    if is_root_place {
                                        o.name = name.clone();
                                    }
                                }
                                if is_root_place {
                                    self.game.doc.title = if is_local_copy {
                                        format!("{name} (local copy)")
                                    } else {
                                        name.clone()
                                    };
                                }
                                for tab in &mut self.open_places {
                                    if let Some(o) = tab.cloud_origin.as_mut().filter(|o| o.universe_id == universe_id) {
                                        o.experience = name.clone();
                                        if updated_root_place_id == 0 && o.root_place_id > 0 {
                                            updated_root_place_id = o.root_place_id;
                                        }
                                        if updated_root_place_id > 0 && o.place_id == updated_root_place_id {
                                            o.name = name.clone();
                                            tab.title = name.clone();
                                        }
                                    }
                                }
                                let cache_place_id = if updated_root_place_id > 0 {
                                    updated_root_place_id
                                } else {
                                    updated_place_id
                                };
                                let _ = self.cloud.cache.update_name(
                                    cache_place_id,
                                    universe_id,
                                    (updated_root_place_id > 0).then_some(name.as_str()),
                                    Some(name.as_str()),
                                );
                                self.cloud.rename_experience(universe_id, updated_root_place_id, &name);
                                self.start.rename_experience(universe_id, &name);
                                if updated_root_place_id > 0 {
                                    self.asset_manager.rename_place(universe_id, updated_root_place_id, &name);
                                }
                            }
                            if let Some(av) = avatar_type {
                                if self.cloud.exp_settings.loaded_universe == Some(universe_id) {
                                    self.cloud.exp_settings.cloud_avatar_type = Some(av);
                                }
                            }
                            if self.cloud.exp_settings.loaded_universe == Some(universe_id) {
                                self.cloud.exp_settings.error = None;
                                self.cloud.exp_settings.status_msg = Some("Saved experience settings to Roblox.".into());
                            }
                            self.info(format!("Saved experience {universe_id} settings to Roblox"));
                        }
                        Err(e) => {
                            if self.cloud.exp_settings.loaded_universe == Some(universe_id) {
                                self.cloud.exp_settings.error = Some(e.clone());
                                self.cloud.exp_settings.status_msg = None;
                            }
                            self.error(format!("Could not save experience {universe_id} settings: {e}"));
                        }
                    }
                    ctx.request_repaint();
                }
                Msg::VersionReverted { place_id, place_name, from_version, result } => {
                    match result {
                        Ok(new_version) => {
                            self.info(format!(
                                "Reverted \"{place_name}\" (place {place_id}) to version {from_version}: published as version {new_version}"
                            ));
                            let client = self.game.account.shared_client();
                            self.cloud.load_versions(client, place_id);
                        }
                        Err(e) => {
                            self.error(format!(
                                "Could not revert \"{place_name}\" (place {place_id}) to version {from_version}: {e}"
                            ));
                        }
                    }
                    ctx.request_repaint();
                }
                Msg::TeamCreateToggled { universe_id, result } => {
                    self.cloud.collab_manage.busy = false;
                    match result {
                        Ok(enabled) => {
                            let st = self
                                .cloud
                                .status
                                .take()
                                .filter(|(u, _)| *u == universe_id)
                                .map(|(_, mut s)| {
                                    s.enabled = Some(enabled);
                                    s
                                })
                                .unwrap_or_else(|| TeamCreateStatus {
                                    enabled: Some(enabled),
                                    ..Default::default()
                                });
                            self.cloud.status = Some((universe_id, st));
                            if let Some(o) = self.game.doc.cloud.as_mut().filter(|o| o.universe_id == universe_id) {
                                o.team_create = Some(enabled);
                            }
                            let label = if enabled { "enabled" } else { "disabled" };
                            self.cloud.collab_manage.feedback = Some((
                                true,
                                format!("Team Create {label}!"),
                            ));
                            self.info(format!("Team Create {label} for experience {universe_id}"));
                        }
                        Err(e) => {
                            self.cloud.collab_manage.feedback = Some((false, e.clone()));
                            self.error(e);
                        }
                    }
                    ctx.request_repaint();
                }
                Msg::TeamCreateDisabledForRecovery { universe_id, place_id, result } => {
                    match self.cloud.apply_team_create_disabled_for_recovery(universe_id, place_id, result) {
                        Ok(_) => {
                            if let Some(o) = self
                                .game
                                .doc
                                .cloud
                                .as_mut()
                                .filter(|o| o.place_id == place_id || o.universe_id == universe_id)
                            {
                                o.local_copy = false;
                                o.team_create = Some(false);
                                if let Some(stripped) = self.game.doc.title.strip_suffix(" (local copy)") {
                                    self.game.doc.title = stripped.to_string();
                                }
                            }
                            for tab in &mut self.open_places {
                                if let Some(o) = tab
                                    .cloud_origin
                                    .as_mut()
                                    .filter(|o| o.place_id == place_id || o.universe_id == universe_id)
                                {
                                    o.local_copy = false;
                                    o.team_create = Some(false);
                                    tab.is_team_create = false;
                                }
                            }
                            match self.save_linked_cloud(VersionType::Saved, false, false) {
                                Ok(()) => {
                                    self.cloud.close_recovery();
                                    self.info(format!(
                                        "Disabled Team Create for experience {universe_id}; saving recovered local copy to place {place_id}…"
                                    ));
                                }
                                Err(err) => {
                                    if let Some(rec) = self.cloud.recovery.as_mut() {
                                        rec.feedback = Some((
                                            false,
                                            format!("Team Create was disabled, but could not start save: {err}"),
                                        ));
                                    }
                                    self.warn(err);
                                }
                            }
                        }
                        Err(e) => {
                            self.error(format!("Could not disable Team Create for experience {universe_id}: {e}"));
                        }
                    }
                    ctx.request_repaint();
                }
                Msg::TeamCreateReset { universe_id, place_id, result } => {
                    match self.cloud.apply_team_create_reset(universe_id, place_id, result) {
                        Ok(()) => {
                            self.info(format!(
                                "Reset Team Create for experience {universe_id}; rejoining live session for place {place_id}…"
                            ));
                            self.open_cloud(place_id, None, false);
                        }
                        Err(e) => {
                            self.error(format!("Could not reset Team Create for experience {universe_id}: {e}"));
                        }
                    }
                    ctx.request_repaint();
                }
                Msg::CollaboratorsLoaded { universe_id, result } => {
                    if self.cloud.collab_manage.loaded_universe == Some(universe_id) {
                        self.cloud.collab_manage.loading = false;
                        match result {
                            Ok(list) => {
                                self.cloud.collab_manage.collaborators = list;
                            }
                            Err(e) => {
                                self.cloud.collab_manage.feedback = Some((false, e));
                            }
                        }
                    }
                    ctx.request_repaint();
                }
                Msg::CollaboratorInvited { universe_id, result } => {
                    self.cloud.collab_manage.busy = false;
                    match result {
                        Ok(c) => {
                            self.cloud.collab_manage.invite_input.clear();
                            self.cloud.collab_manage.feedback = Some((
                                true,
                                format!("Invited {} ({} access)", c.name, c.action),
                            ));
                            self.info(format!("Invited {} to experience {universe_id} ({})", c.name, c.action));
                            // Refresh collaborators list
                            self.cloud.collab_manage.loading = true;
                            let api = self.cloud.factory(self.game.account.shared_client());
                            self.cloud.spawn(api, move |a, tx| {
                                let result = if let Some(a) = a {
                                    a.list_collaborators(universe_id).map_err(|e| e.to_string())
                                } else {
                                    Err("Sign in to Roblox first.".into())
                                };
                                let _ = tx.send(Msg::CollaboratorsLoaded {
                                    universe_id,
                                    result,
                                });
                            });
                        }
                        Err(e) => {
                            self.cloud.collab_manage.feedback = Some((false, e.clone()));
                            self.error(e);
                        }
                    }
                    ctx.request_repaint();
                }
                Msg::FriendsLoaded(friends) => {
                    self.cloud.collab_manage.friends = friends;
                    self.cloud.collab_manage.friends_loaded = true;
                    ctx.request_repaint();
                }
                Msg::UserSearchResults { query, hits } => {
                    if self.cloud.collab_manage.invite_input.trim().eq_ignore_ascii_case(query.trim()) {
                        self.cloud.collab_manage.search_hits = hits;
                        self.cloud.collab_manage.search_inflight = false;
                    }
                    ctx.request_repaint();
                }
                Msg::CollaboratorRemoved { universe_id, subject_type, subject_id, result } => {
                    self.cloud.collab_manage.busy = false;
                    match result {
                        Ok(()) => {
                            self.cloud.collab_manage.collaborators.retain(|c| {
                                !(c.subject_type == subject_type && c.subject_id == subject_id)
                            });
                            self.cloud.collab_manage.feedback = Some((true, "Collaborator removed.".into()));
                            self.info(format!("Removed collaborator {subject_type} {subject_id} from experience {universe_id}"));
                        }
                   
