//! Game startup and the host frame loop.
//!
//! [`Runtime`] connects the VM to resources, scene state, input, audio, and saves.
//! Pass the decoded startup script (owned, borrowed, or shared via `Arc<Script>`) and
//! supply a [`PlatformBackend`] for window and dialog services. Every system command
//! passes the selected profile's gate before dispatch.
//!
//! # Create a session
//!
//! ```no_run
//! use std::path::Path;
//! use cmvs_core::{profile::Registry, runtime::{load_start, Runtime, RuntimeOptions, SaveStorage}};
//!
//! let root = Path::new("game");
//! let registry = Registry::builtin();
//! let game = registry.identify_game(root, None)?;
//! let script = load_start(root, &game.files)?;
//! let session = Runtime::with_options(script, root, &game, RuntimeOptions {
//!     saves: SaveStorage::UserDirectory("user-data".into()),
//!     decode_cmv_frames: true,
//!     ..Default::default()
//! })?;
//! # Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
//! ```
//!
//! # Drive the host loop
//!
//! Use [`FrameDriver`] to preserve frame state across cooperative budget slices:
//! call [`FrameDriver::sample_input`], then [`FrameDriver::run_slice`] with a
//! [`FrameBudget`] and a step hook calling [`Runtime::tick`]. On [`FrameOutcome::Yield`],
//! call [`FrameDriver::finish_frame`] before composing the scene. Only
//! [`FrameDriver::ready`] state may be composed, including during window redraws.
//! Hosts own clocks, scheduling, device services, and capture readback. Embedders
//! can latch a frame delta; real-time hosts may supply elapsed time at completion.
//!
//! Low-level callers may still tick directly: sample input once, resume with that
//! sample across budget exhaustion, and call [`Runtime::advance_playback`] once
//! on yield. [`Runtime::advance_frame`] omits full-screen CMV decoding and audio
//! output service. Service [`Runtime::capture_due`] with [`Runtime::supply_capture`]
//! after drawing, before executing the next VM instruction.
//!
//! Use [`Runtime::render_scene_frame`] for scene-only output and [`Runtime::movie_frame`]
//! for decoded full-screen movies. A complete player with fonts and frame composition
//! is available through `cmvs-host::Player`.
//! Configure font metrics, audio output, and MGV decoding before commands need them.
//! The default audio backend silently discards requests.
//!
//! # Stops and errors
//!
//! Stop on [`RuntimeEvent::Unhandled`] rather than retrying the same unsupported
//! command. [`RuntimeEvent::Quit`] ends the session. On [`RuntimeEvent::Inactive`],
//! wait for host events and service audio with [`Runtime::poll_audio_output`].
//! [`SnapshotPolicy`] controls gameplay snapshots. The default captures state and
//! returns an error if the state includes unsupported records.
//! Errors from VM execution, resources, and host services propagate to the caller.
pub mod bootstrap;
pub(crate) mod buttons;
mod color_picker;
pub mod controls;
mod dialog;
mod frame;
pub(crate) mod history;
mod lifecycle;
mod message_dialog;
pub(crate) mod message_flags;
mod preferences;
mod save;
pub mod save_menu;
pub mod script_control;
mod script_settings;
pub(crate) mod sequence;
mod slot_edit;
mod text_dialog;
pub(crate) mod timers;

use crate::{
    MAX_PAYLOAD,
    format::{
        ps3::Script,
        snapshot::{SaveImage, SaveInfo, SaveTitle},
        system_save::{
            FileSystemSave, NewSystemSave, ProfileSystemSave, SystemSaveEvent, SystemSaveHost,
            SystemSaveSink,
        },
    },
    host::{
        audio::{AudioBackend, AudioHost, RecordingAudio},
        filesystem::HostFs,
        gesture::PointerGesture,
        image::ImageArchives,
        input::ActionInput,
        movie::{DirectoryMovies, MovieHost},
        platform::{DirectoryAssets, PlatformBackend, PlatformHost},
        random::CrtRandom,
        resources::{ResourceArchives, ResourceKind},
    },
    profile::{CommandGate, Game, GameFiles},
    render::{
        camera::CameraHost, capture::ScreenCapture, fade::SkipGate, message::MessageHost,
        scene::SceneHost,
    },
    vm::machine::{IntoSharedScript, Machine, StepCode},
};
use bootstrap::Bootstrap;
pub use buttons::{
    BUTTON_GROUPS, BUTTON_STATES, Button, ButtonGroup, ButtonHost, ButtonImage, ListGroup,
};
pub use dialog::{DialogButton, DialogPage};
pub use frame::{FrameBudget, FrameDriver, FrameOutcome};
pub use history::{HISTORY_CAPACITY, HistoryEntry, HistoryHost, MAX_HISTORY_TEXT, SAVED_ENTRIES};
pub use message_flags::MessageFlags;
pub use save::{
    SaveTime, save_time_from_unix, snapshot_layout_for, snapshot_layout_supported, thumbnail_bmp,
    utc_save_time,
};
use save_menu::{DirectorySaves, SaveMenuHost};
use script_control::{ControlEvent, RegisteredScripts, ScriptControl};
pub use sequence::{
    SAVED_SEQUENCE, SEQUENCE_ENTRIES, SequenceContext, SequenceEntry, SequenceHeader, SequenceHost,
};
use std::{
    error::Error,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};
pub use text_dialog::CommentEdit;
pub use timers::{TIMER_SLOTS, VmTimers};

enum SystemOutput {
    New(NewSystemSave),
    Profile(ProfileSystemSave),
}
impl SystemOutput {
    fn path(&self) -> PathBuf {
        match self {
            Self::New(output) => output.path().to_owned(),
            Self::Profile(profile) => profile.path(),
        }
    }
    fn fs(&self) -> &Arc<dyn HostFs> {
        match self {
            Self::New(output) => output.fs(),
            Self::Profile(profile) => profile.fs(),
        }
    }
}
impl SystemSaveSink for SystemOutput {
    fn write(&mut self, raw: &[u8]) -> std::io::Result<()> {
        match self {
            Self::New(output) => output.write(raw),
            Self::Profile(profile) => profile.write(raw),
        }
    }
}

/// Read and decode the startup script selected by [`GameFiles`] using `fs`.
pub fn load_start_with_fs(
    fs: &dyn HostFs,
    root: &Path,
    files: &GameFiles,
) -> Result<Script, Box<dyn Error + Send + Sync>> {
    let mut bytes = Vec::new();
    fs.open_read(&root.join(&files.start_script))?
        .take(MAX_PAYLOAD as u64 + 49)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_PAYLOAD + 48 {
        return Err("startup script exceeds research limit".into());
    }
    Ok(Script::decode(&bytes)?)
}

/// Read and decode the startup script selected by [`GameFiles`].
///
/// `root` is the game directory. Returns an error for I/O failures, oversized input,
/// or malformed script data; no script instructions are executed.
#[cfg(feature = "std-fs")]
pub fn load_start(root: &Path, files: &GameFiles) -> Result<Script, Box<dyn Error + Send + Sync>> {
    load_start_with_fs(&crate::host::filesystem::StdFs, root, files)
}
/// Result of one [`Runtime::tick`], used to drive the host loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeEvent {
    /// The session has ended; stop executing its VM.
    Quit,
    /// Host is unfocused and ACTIVE_DRAW is off; no VM instruction was executed.
    Inactive,
    /// Execution advanced; the host may tick again within its instruction budget.
    Progress,
    /// The VM yielded; the host may process input, advance time, and present a frame.
    Yield,
    /// A system command has no handler and remains pending at `pc`.
    Unhandled {
        /// Byte offset in the active script's code segment.
        pc: usize,
        /// System command identifier after any profile-specific translation.
        command: u16,
    },
    /// The main script reached a snapshot barrier; this session cannot continue past it.
    MainPreparedNeedsSnapshot,
    /// Main entry reached; the original snapshot was not built and saving stays unavailable.
    MainEnteredWithoutSnapshot,
    /// The engine snapshot used by gameplay-slot writes was captured.
    SnapshotCaptured,
    /// The host must supply an asynchronous device frame before resuming the pending command.
    DeviceFramePending,
}

/// Structured failure returned by [`Runtime::tick`].
#[derive(Debug)]
pub enum RuntimeError {
    /// Bytecode decoding, evaluation, or VM state failure.
    Decode(crate::vm::bytecode::DecodeError),
    /// System command rejected by the profile evidence gate.
    Gate(crate::profile::GateError),
    /// Command handler or backend failure during dispatch.
    Dispatch(crate::vm::dispatch::DispatchError),
    /// Resource, snapshot, or scene format validation failure.
    Format(crate::FormatError),
    /// Filesystem or host I/O failure.
    Io(std::io::Error),
    /// Step limit between yields exceeded without yielding.
    Watchdog { steps: u64 },
    /// Any other host, codec, or runtime configuration failure.
    Other(Box<dyn Error + Send + Sync>),
}

/// 1-byte fast-path status returned in `AL` so callers looping on [`Runtime::tick`]
/// (such as [`FrameDriver::run_slice`]) never copy a 14-byte `RuntimeEvent` or large
/// `RuntimeError` across the stack on normal `Progress` / `Yield` ticks.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FastTick {
    Progress = 0,
    Yield = 1,
    Slow = 2,
}

impl RuntimeError {
    /// Returns the gate error when a command was rejected by [`CommandGate`].
    pub fn as_gate(&self) -> Option<&crate::profile::GateError> {
        match self {
            Self::Gate(error) => Some(error),
            _ => None,
        }
    }

    /// Returns the dispatch error when a command handler failed.
    pub fn as_dispatch(&self) -> Option<&crate::vm::dispatch::DispatchError> {
        match self {
            Self::Dispatch(error) => Some(error),
            _ => None,
        }
    }

    /// Returns the underlying decode error, including when wrapped by dispatch or other errors.
    pub fn as_decode(&self) -> Option<&crate::vm::bytecode::DecodeError> {
        match self {
            Self::Decode(error) => Some(error),
            Self::Dispatch(error) => error.as_decode(),
            Self::Other(error) => crate::find_error_source(Some(error.as_ref())),
            _ => None,
        }
    }

    /// Returns the underlying format error, including when wrapped by dispatch or other errors.
    pub fn as_format(&self) -> Option<&crate::FormatError> {
        match self {
            Self::Format(error) => Some(error),
            Self::Dispatch(error) => error.as_format(),
            Self::Other(error) => crate::find_error_source(Some(error.as_ref())),
            _ => None,
        }
    }

    /// Returns the underlying I/O error, including when wrapped by dispatch or other errors.
    pub fn as_io(&self) -> Option<&std::io::Error> {
        match self {
            Self::Io(error) => Some(error),
            Self::Dispatch(error) => error.as_io(),
            Self::Other(error) => crate::find_error_source(Some(error.as_ref())),
            _ => None,
        }
    }
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Decode(error) => error.fmt(f),
            Self::Gate(error) => error.fmt(f),
            Self::Dispatch(error) => error.fmt(f),
            Self::Format(error) => error.fmt(f),
            Self::Io(error) => error.fmt(f),
            Self::Watchdog { steps } => {
                write!(f, "research watchdog: {steps} VM steps without a yield")
            }
            Self::Other(error) => error.fmt(f),
        }
    }
}

impl Error for RuntimeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Decode(error) => Some(error),
            Self::Gate(error) => Some(error),
            Self::Dispatch(error) => Some(error),
            Self::Format(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::Watchdog { .. } => None,
            Self::Other(error) => Some(error.as_ref()),
        }
    }
}

impl From<crate::vm::bytecode::DecodeError> for RuntimeError {
    fn from(error: crate::vm::bytecode::DecodeError) -> Self {
        Self::Decode(error)
    }
}

impl From<crate::profile::GateError> for RuntimeError {
    fn from(error: crate::profile::GateError) -> Self {
        Self::Gate(error)
    }
}

impl From<crate::vm::dispatch::DispatchError> for RuntimeError {
    fn from(error: crate::vm::dispatch::DispatchError) -> Self {
        Self::Dispatch(error)
    }
}

impl From<crate::FormatError> for RuntimeError {
    fn from(error: crate::FormatError) -> Self {
        Self::Format(error)
    }
}

impl From<std::io::Error> for RuntimeError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<Box<dyn Error + Send + Sync>> for RuntimeError {
    fn from(error: Box<dyn Error + Send + Sync>) -> Self {
        let error = match error.downcast::<Self>() {
            Ok(error) => return *error,
            Err(error) => error,
        };
        let error = match error.downcast::<crate::vm::bytecode::DecodeError>() {
            Ok(error) => return Self::Decode(*error),
            Err(error) => error,
        };
        let error = match error.downcast::<crate::profile::GateError>() {
            Ok(error) => return Self::Gate(*error),
            Err(error) => error,
        };
        let error = match error.downcast::<crate::vm::dispatch::DispatchError>() {
            Ok(error) => return Self::Dispatch(*error),
            Err(error) => error,
        };
        let error = match error.downcast::<crate::FormatError>() {
            Ok(error) => return Self::Format(*error),
            Err(error) => error,
        };
        let error = match error.downcast::<std::io::Error>() {
            Ok(error) => return Self::Io(*error),
            Err(error) => error,
        };
        Self::Other(error)
    }
}
/// How [`Runtime`] handles script requests to capture gameplay state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SnapshotPolicy {
    /// Capture the supported engine state, returning an error for unsupported records.
    #[default]
    Capture,
    /// Stop execution at the first snapshot point without building an image.
    Barrier,
    /// Apply only the live VM side effect and continue without building a snapshot image.
    ContinueWithoutImage,
}

/// Save sources and destinations selected when creating a runtime.
#[derive(Default)]
pub enum SaveStorage {
    /// Read original game saves without configuring a writable profile.
    #[default]
    ReadOnly,
    /// Use a locked user directory outside the game directory.
    UserDirectory(PathBuf),
    /// Use an already locked profile, including explicitly selected game-local saves.
    Profile(ProfileSystemSave),
    /// Export system-save data once to a new file outside the game directory.
    SystemExport(PathBuf),
}

/// Initialization choices applied before the first VM step.
///
/// Defaults use Shift-JIS, read-only save access, silent audio, and snapshot capture.
/// Hosts install audio, font metrics, and MGV decoders separately, or use `cmvs-host::Player`
/// for a player that configures those services.
#[derive(Default)]
pub struct RuntimeOptions {
    /// Script text scanner; defaults to Shift-JIS.
    pub encoding: crate::TextEncoding,
    /// Initial callback clock, in milliseconds.
    pub callback_tick: u32,
    /// Save storage selected before loading user configuration.
    pub saves: SaveStorage,
    /// Snapshot capture policy; defaults to [`SnapshotPolicy::Capture`].
    pub snapshot_policy: SnapshotPolicy,
    /// Reject commands supported only by legacy presumed evidence.
    pub block_presumed: bool,
    /// Reject commands whose semantics have not been reviewed for this profile.
    pub block_unreviewed: bool,
    /// Skip startup auto-load only for games with a verified policy.
    pub skip_auto_resume: bool,
    /// Decode full-screen CMV frames during [`Runtime::advance_playback`].
    pub decode_cmv_frames: bool,
    /// Host filesystem capability; defaults to [`StdFs`](crate::host::filesystem::StdFs) when enabled.
    pub fs: Option<Arc<dyn HostFs>>,
}

/// A running game session with VM, engine state, and resource services.
///
/// Owns a shared startup [`Script`] handle for the session lifetime. Construction opens
/// resources and configuration; execution begins with [`Self::tick`]. See the
/// [module guide](self) for initialization and frame-loop order.
pub struct Runtime {
    fs: Arc<dyn HostFs>,
    slot_edit: Option<slot_edit::SlotEdit>,
    main_script_name: &'static [u8],
    quit: bool,
    focused: bool,
    in_game_color_picker: bool,
    in_game_message_dialogs: bool,
    in_game_text_dialogs: bool,
    dialog_font: Option<Box<dyn crate::render::message::GlyphRasterizer + Send>>,
    dialog: Option<dialog::Dialog>,
    machine: Machine,
    gate: CommandGate,
    /// Unreviewed commands first let through since the last `take_unreviewed_notices`.
    notices: Vec<u16>,
    bootstrap: Bootstrap,
    control: ScriptControl,
    source: RegisteredScripts,
    saves: DirectorySaves,
    save_menu: SaveMenuHost,
    system_source: FileSystemSave,
    system_host: SystemSaveHost,
    system_output: Option<SystemOutput>,
    assets: DirectoryAssets,
    platform: PlatformHost,
    scene: SceneHost,
    buttons: ButtonHost,
    movies: MovieHost,
    scene_movies: ResourceArchives,
    root: PathBuf,
    sequence: SequenceHost,
    camera: CameraHost,
    capture: ScreenCapture,
    input: ActionInput,
    effects: bool,
    timers: VmTimers,
    resume_run: bool,
    frame_delta: u32,
    images: ImageArchives,
    save_title: SaveTitle,
    save_info: SaveInfo,
    gesture: PointerGesture,
    message_flags: MessageFlags,
    settings: crate::host::settings::SettingsHost,
    configuration: crate::host::settings::Configuration,
    // Keep the window and text tables off small host thread stacks.
    messages: Box<MessageHost>,
    history: HistoryHost,
    random: CrtRandom,
    audio: AudioHost,
    audio_backend: Box<dyn AudioBackend>,
    steps: u64,
    /// Steps since the last yield, and the watchdog limit for them.
    since_yield: u64,
    yield_watchdog: u64,
    /// The host supplies requested screen captures from the frame it drew.
    host_capture: bool,
    /// A requested capture awaits the host's frame; the next VM step draws it otherwise.
    capture_due: bool,
    main_barrier: bool,
    snapshot_policy: SnapshotPolicy,
    save_image: SaveImage,
    /// Recorded (game ID, integer) of the verified preview policy, once enabled.
    skip_auto_resume: Option<(u32, u32)>,
    auto_resume_checked: bool,
    /// Engine +11192: the 0x22b8 thumbnail BMP.
    thumbnail: Option<Vec<u8>>,
    save_clock: Option<Box<dyn FnMut() -> SaveTime + Send>>,
    /// Cold out-of-band outcome parked when `tick_fast_code` encounters a rare event or error.
    slow_outcome: Option<Box<Result<RuntimeEvent, RuntimeError>>>,
    /// Cached result of `profile.css1_game_id(bootstrap.settings().get(&0x201d))`.
    system_save_id: Option<u32>,
    auto_resume_skipped: bool,
}
impl Runtime {
    /// Create a runtime and apply its initialization choices before any execution.
    ///
    /// Save storage is selected once through `options.saves`. Errors from profile
    /// locking, configuration, or unsupported initialization policies are returned here.
    pub fn with_options(
        script: impl IntoSharedScript,
        root: &Path,
        game: &Game<'_>,
        options: RuntimeOptions,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let fs = match options.fs {
            Some(fs) => fs,
            None => {
                #[cfg(feature = "std-fs")]
                {
                    crate::host::filesystem::default_fs()
                }
                #[cfg(not(feature = "std-fs"))]
                {
                    return Err(
                        "RuntimeOptions::fs is required when cmvs-core is built without std-fs"
                            .into(),
                    );
                }
            }
        };
        let mut runtime = Self::new_with_encoding_and_fs(
            script,
            root,
            game,
            options.callback_tick,
            options.encoding,
            fs,
        )?;
        match options.saves {
            SaveStorage::ReadOnly => {}
            SaveStorage::UserDirectory(path) => runtime.set_user_data_directory(&path)?,
            SaveStorage::Profile(profile) => runtime.set_save_profile(profile)?,
            SaveStorage::SystemExport(path) => runtime.set_system_save_output(&path)?,
        }
        runtime.set_snapshot_policy(options.snapshot_policy);
        runtime.set_block_presumed(options.block_presumed);
        runtime.set_block_unreviewed(options.block_unreviewed);
        runtime.set_skip_auto_resume(options.skip_auto_resume)?;
        runtime.set_decode_cmv_frames(options.decode_cmv_frames);
        Ok(runtime)
    }

    /// Create a session using Shift-JIS text and the identified game's profile.
    ///
    /// `root` is the game directory and `virtual_tick` initializes the callback clock.
    /// Uses silent audio and [`SnapshotPolicy::Capture`]. Configure output services
    /// and a writable save profile before ticking. Returns errors from script
    /// validation, configuration, or resource initialization.
    /// Use [`Self::with_options`] to select save storage and other initialization choices.
    #[cfg(feature = "std-fs")]
    pub fn new(
        script: impl IntoSharedScript,
        root: &Path,
        game: &Game<'_>,
        virtual_tick: u32,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        Self::new_with_encoding(
            script,
            root,
            game,
            virtual_tick,
            crate::TextEncoding::default(),
        )
    }
    /// Create a session with an explicit text encoding; otherwise like [`Self::new`].
    #[cfg(feature = "std-fs")]
    pub fn new_with_encoding(
        script: impl IntoSharedScript,
        root: &Path,
        game: &Game<'_>,
        virtual_tick: u32,
        encoding: crate::TextEncoding,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        Self::new_with_encoding_and_fs(
            script,
            root,
            game,
            virtual_tick,
            encoding,
            crate::host::filesystem::default_fs(),
        )
    }

    fn new_with_encoding_and_fs(
        script: impl IntoSharedScript,
        root: &Path,
        game: &Game<'_>,
        virtual_tick: u32,
        encoding: crate::TextEncoding,
        fs: Arc<dyn HostFs>,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let script = script.into_shared_script();
        let mut machine = Machine::new_with_encoding(Arc::clone(&script), encoding)?;
        machine.initialize_profile(game.selection.profile)?;
        machine.set_current_name(game.files.start_name());
        // 0x14000a3c0 reads the startup settings; cmvs.cfg (or CVNS cvns.cfg) is optional and read only.
        let profile = game.selection.profile;
        let configuration = crate::host::settings::Configuration::read_with_fs(
            &*fs,
            &root.join(profile.config_file_name()),
        )?
        .unwrap_or(crate::host::settings::Configuration::new(Vec::new())?);
        let screen_size = configuration.screen_size_for_profile(profile)?;
        let mut scene = SceneHost::for_profile(profile);
        scene.set_screen_size(screen_size);
        let mut buttons = ButtonHost::for_profile(profile);
        buttons.set_screen_size(screen_size);
        let mut camera = CameraHost::for_profile(profile);
        camera.set_screen_size(screen_size);
        let mut messages = Box::new(MessageHost::for_profile(profile));
        messages.set_screen_size(screen_size);
        let text = configuration.bytes();
        let mut save_menu = SaveMenuHost::for_profile(profile);
        save_menu.set_confirmations(
            crate::runtime::save_menu::profile_int(text, "SYSTEM_INFO", "DLG_LOAD", 0) != 0,
            crate::runtime::save_menu::profile_int(text, "SYSTEM_INFO", "DLG_SAVE", 0) != 0,
        );
        let audio = AudioHost::for_profile(profile, text);
        let settings = crate::host::settings::SettingsHost::from_ini(text);
        settings.check_font_face()?;
        let message_flags = MessageFlags::from_ini(text);
        let effects =
            crate::runtime::save_menu::profile_int(text, "SYSTEM_INFO", "EFFECT_USE", 1) != 0;
        let mut platform = PlatformHost::default();
        platform.configure_display_selection(text);
        if game.selection.profile.uses_window_full_move() {
            platform.configure_window_full_move(text);
        }
        let canonical_root = fs.canonicalize(root)?;
        let system_save_id = profile.css1_game_id(None);
        let mut runtime = Self {
            slot_edit: None,
            main_script_name: match game.files.start_name().as_slice() {
                b"start.ps2" => b"main.ps2",
                b"start.pss" => b"main.pss",
                _ => b"main.ps3",
            },
            quit: false,
            machine,
            gate: CommandGate::new(game.selection.clone()),
            notices: Vec::new(),
            configuration,
            focused: true,
            bootstrap: Bootstrap::default(),
            control: ScriptControl::for_profile(game.selection.profile, virtual_tick),
            source: RegisteredScripts::new(
                Arc::clone(&fs),
                canonical_root.clone(),
                &game.files.script_archive,
            )?,
            saves: DirectorySaves::with_fs(root.join("save"), Arc::clone(&fs))?,
            save_menu,
            system_source: FileSystemSave::game_template(profile, &canonical_root, Arc::clone(&fs)),
            system_host: SystemSaveHost::for_profile(profile),
            system_output: None,
            assets: DirectoryAssets::with_fs(root, Arc::clone(&fs))?,
            platform,
            scene,
            buttons,
            movies: MovieHost::for_profile(game.selection.profile),
            scene_movies: ResourceArchives::with_fs(root, Arc::clone(&fs))?,
            root: canonical_root,
            sequence: SequenceHost::default(),
            camera,
            capture: ScreenCapture::default(),
            // No verified key bindings yet: no action is active (see `input`).
            input: ActionInput::default(),
            in_game_color_picker: false,
            in_game_message_dialogs: false,
            in_game_text_dialogs: false,
            dialog_font: None,
            dialog: None,
            effects,
            timers: VmTimers::default(),
            resume_run: true,
            frame_delta: 0,
            images: ImageArchives::with_fs(root, Arc::clone(&fs))?,
            fs,
            save_title: SaveTitle::default(),
            save_info: SaveInfo::default(),
            gesture: PointerGesture::default(),
            message_flags,
            settings,
            messages,
            history: HistoryHost::default(),
            // Explicit research seed, like the virtual tick; the original seeds from timeGetTime.
            random: CrtRandom::new(0),
            audio,
            audio_backend: Box::new(RecordingAudio::without_recording()),
            steps: 0,
            since_yield: 0,
            yield_watchdog: u64::MAX,
            host_capture: false,
            capture_due: false,
            main_barrier: false,
            snapshot_policy: SnapshotPolicy::default(),
            save_image: SaveImage::default(),
            skip_auto_resume: None,
            auto_resume_checked: false,
            thumbnail: None,
            // A fixed research time keeps runs repeatable; hosts supply a wall clock.
            save_clock: None,
            slow_outcome: None,
            system_save_id,
            auto_resume_skipped: false,
        };
        runtime.sync_message_settings();
        Ok(runtime)
    }
    /// Inspect VM state and the current instruction position.
    pub fn machine(&self) -> &Machine {
        &self.machine
    }
    /// Skip startup auto-load using its script guard, or an explicitly recorded binding.
    /// Configure before ticking; the flag is cleared after the first system-save read.
    pub fn set_skip_auto_resume(&mut self, enabled: bool) -> Result<(), &'static str> {
        if self.steps != 0 {
            return Err("skip-auto-resume must be configured before startup");
        }
        self.skip_auto_resume = match (enabled, self.gate.record()) {
            (false, _) => None,
            (true, Some(record)) => {
                let inferred = self
                    .source
                    .preview(
                        self.main_script_name,
                        self.machine.loaded_script(0),
                        self.gate.profile(),
                    )
                    .ok()
                    .and_then(|script| {
                        let instructions = crate::vm::bytecode::decode_layout(
                            script.code(),
                            script.header().entry_pc,
                            &script.labels(),
                        )
                        .ok()?;
                        script_settings::conditional_integer(instructions.iter(), 870, 0x22bb)
                    });
                Some((
                    record.game_id,
                    inferred
                        .or(record.skip_auto_resume)
                        .ok_or("startup auto-resume setting was not recognized")?,
                ))
            }
            (true, None) => return Err("skip-auto-resume needs a recorded game"),
        };
        Ok(())
    }
    /// Block unreviewed commands before entering the selected dispatch handler.
    pub fn set_block_unreviewed(&mut self, block: bool) {
        self.gate.set_block_unreviewed(block);
    }
    /// Choose whether commands supported only by legacy presumed evidence are blocked.
    pub fn set_block_presumed(&mut self, block: bool) {
        self.gate.set_block_presumed(block);
    }
    /// Inspect the selected profile, command policy, and dispatch counts.
    pub fn gate(&self) -> &CommandGate {
        &self.gate
    }
    /// Unreviewed commands let through for the first time since the previous call.
    pub fn take_unreviewed_notices(&mut self) -> Vec<u16> {
        std::mem::take(&mut self.notices)
    }
    /// Whether the configured startup auto-load skip has been applied.
    pub fn auto_resume_skipped(&self) -> bool {
        self.auto_resume_skipped
    }
    /// Runtime settings and registered resource paths.
    pub fn bootstrap(&self) -> &Bootstrap {
        &self.bootstrap
    }
    /// Queue the window-close callback; `false` tells the host to close immediately.
    /// An identified script quit-confirmation guard also applies to window closing.
    pub fn request_close(&mut self) -> bool {
        if self.auto_resume_checked
            && let Some(integer) =
                script_settings::conditional_integer(self.machine.instructions(), 11, 0x410)
            && self.machine.state().integer(integer) == Some(0)
        {
            return false;
        }
        self.control.request_close()
    }
    /// Inspect script slots and callback scheduling state.
    pub fn control(&self) -> &ScriptControl {
        &self.control
    }
    /// Inspect platform-command state recorded by the session.
    pub fn platform(&self) -> &PlatformHost {
        &self.platform
    }
    /// Scene objects and effects to be consumed by the renderer.
    pub fn scene(&self) -> &SceneHost {
        &self.scene
    }
    /// Camera state used for projection and scene rendering.
    pub fn camera(&self) -> &CameraHost {
        &self.camera
    }
    /// Current timed action-sequence state.
    pub fn sequence(&self) -> &SequenceHost {
        &self.sequence
    }
    /// Movie player and scene-movie state.
    pub fn movies(&self) -> &MovieHost {
        &self.movies
    }
    /// Full-screen movie for direct presentation. Open panels draw it in the scene instead.
    pub fn movie_frame(&self) -> Option<&crate::render::raster::RgbaImage> {
        self.movies.player_image().filter(|_| self.dialog.is_none())
    }
    /// Install the host-provided Theora decoder factory for MGV movies.
    pub fn set_mgv_factory(&mut self, factory: Box<dyn crate::format::mgv::DecoderFactory>) {
        self.movies.set_mgv_factory(factory);
    }
    /// Enable scene-movie prefetching on a worker thread.
    ///
    /// See [`MovieHost::set_scene_prefetch`] for the thread-start callback contract.
    pub fn set_scene_prefetch(&mut self, on_thread_start: fn()) {
        self.movies.set_scene_prefetch(on_thread_start);
    }
    /// Set the raw compressed-image (`0x203f`) cache budget in bytes; see
    /// [`ImageArchives::set_raw_cache_limit`].
    pub fn set_raw_image_cache(&mut self, bytes: usize) {
        self.images.set_raw_cache_limit(bytes);
    }
    /// Set the decoded-image cache budget in bytes; see [`ImageArchives::set_decoded_cache_limit`].
    pub fn set_decoded_image_cache(&mut self, bytes: usize) {
        self.images.set_decoded_cache_limit(bytes);
        self.movies.set_scene_cache_limit((bytes / 4).min(64 << 20));
    }
    /// Share parsed read-only CPZ archive indices across sessions; see
    /// [`crate::host::resources::SharedArchiveCache`].
    #[doc(hidden)]
    pub fn set_shared_archive_cache(
        &mut self,
        cache: Arc<crate::host::resources::SharedArchiveCache>,
    ) {
        self.images.set_shared_archive_cache(Arc::clone(&cache));
        self.scene_movies.set_shared_archive_cache(cache);
    }
    /// Share a thread-safe decoded-image LRU cache across sessions; see
    /// [`crate::host::image::SharedDecodedCache`].
    #[doc(hidden)]
    pub fn set_shared_decoded_image_cache(
        &mut self,
        cache: Arc<crate::host::image::SharedDecodedCache>,
    ) {
        self.images.set_shared_decoded_cache(cache);
    }
    /// Configure extra image-decoding threads; see [`ImageArchives::set_decode_threads`].
    pub fn set_image_decode_threads(&mut self, threads: crate::host::image::DecodeThreads) {
        self.images.set_decode_threads(threads);
        self.movies.set_decode_threads(threads);
    }
    /// Enable or disable full-screen CMV frame decoding; disabled by default.
    pub fn set_decode_cmv_frames(&mut self, enabled: bool) {
        self.movies.set_decode_frames(enabled);
    }
    /// Logical screen dimensions `[width, height]` in engine pixels.
    pub fn screen_size(&self) -> [u32; 2] {
        self.messages.screen_size()
    }
    /// Return the latest full-screen movie frame, or render the scene in software.
    ///
    /// Prefer [`Self::movie_frame`] or [`Self::render_scene_frame`]
    /// when the host needs to distinguish the two output paths.
    /// Movie frames keep their decoded dimensions; scene output uses [`Self::screen_size`].
    /// Unsupported scene state returns an error.
    pub fn render_frame(&self) -> Result<crate::render::raster::RgbaImage, crate::FormatError> {
        match self.movie_frame() {
            Some(image) => Ok(image.clone()),
            None => self.render_scene_frame(),
        }
    }
    /// Render the scene in software, including visible CVNS message windows.
    pub fn render_scene_frame(
        &self,
    ) -> Result<crate::render::raster::RgbaImage, crate::FormatError> {
        self.prepare_scene_frame()?.render_cpu()
    }
    /// Prepare the scene at the logical screen size without rasterizing glyphs.
    pub fn prepare_scene_frame(
        &self,
    ) -> Result<crate::render::scene_render::RenderFrame<'_>, crate::FormatError> {
        let [width, height] = self.screen_size();
        let windows = if self.scene.cvns().is_some() {
            self.messages.visible_window_objects().collect()
        } else {
            Vec::new()
        };
        crate::render::scene_render::prepare_scene(
            &self.scene,
            Some(&self.camera),
            &windows,
            width,
            height,
        )
    }
    /// Service audio and advance movies and scene state by `delta_ms` milliseconds.
    ///
    /// Uses the movie audio clock when provided. Full-screen CMV decoding requires
    /// [`Self::set_decode_cmv_frames`]; MGV playback uses its installed decoder.
    /// Call this or [`Self::advance_frame`] once at the frame boundary, not both.
    /// Resource, codec, audio, and scene-update failures propagate to the host.
    pub fn advance_playback(&mut self, delta_ms: u32) -> Result<(), Box<dyn Error + Send + Sync>> {
        if self.quit {
            return Ok(());
        }
        self.audio_backend.update()?;
        if self.dialog.is_some() {
            return Ok(());
        }
        let clock = self.audio_backend.movie_clock()?;
        let had_movie = self.movies.has_player();
        let was_cvns_modal = self.movies.has_cvns_modal_player();
        self.movies.advance_with_clock(
            delta_ms,
            clock,
            &mut DirectoryMovies::with_fs(
                &self.root,
                self.bootstrap.paths().get(&(0x2015, 0)).map(Vec::as_slice),
                &*self.fs,
            ),
        )?;
        if had_movie && !self.movies.has_player() && clock.is_some() {
            self.audio_backend.stop_movie_audio()?;
        }
        if was_cvns_modal {
            // cvns-20090203 0x405960 ticks only the modal player until it stops (0x472a70
            // clears the frame clock when resuming the VM).
            if !self.movies.has_cvns_modal_player() {
                self.frame_delta = 0;
            }
            return Ok(());
        }
        self.movies.advance_scene(delta_ms, &mut self.scene)?;
        self.advance_frame_state(delta_ms)
    }
    /// The main loop 0x14000e400 draws after the updates (0x140015900, then 0x140009c90);
    /// the draw 0x140015fc0 ends with 0x1400157b0, which serves a pending 0x2304 request.
    /// The core draws the scene and visible message windows on the device-sized research
    /// viewport. Glyphs belong to the backend and full-screen movies to their player, so
    /// a capture over either fails explicitly.
    fn take_capture(&mut self) -> Result<(), Box<dyn Error + Send + Sync>> {
        if !self.capture.requested() {
            return Ok(());
        }
        if self.movies.has_player() {
            return Err("screen capture during a full-screen movie is not verified".into());
        }
        if self.host_capture {
            self.capture_due = true;
            return Ok(());
        }
        self.draw_capture()
    }
    fn draw_capture(&mut self) -> Result<(), Box<dyn Error + Send + Sync>> {
        let texts = (0..crate::render::message::TEXT_OBJECTS).filter_map(|i| self.messages.text(i));
        if texts
            .filter(|text| text.visible)
            .any(|text| text.glyphs.iter().any(|g| g.shown && g.opacity != 0))
        {
            return Err("screen capture over visible glyphs needs the font backend".into());
        }
        if (0..crate::render::message::AUXILIARY_TEXTS)
            .filter_map(|i| self.messages.auxiliary_text(i))
            .any(|group| group.attached_glyphs().next().is_some())
        {
            return Err("screen capture over auxiliary glyphs needs the font backend".into());
        }
        let windows: Vec<_> = self.messages.visible_window_objects().collect();
        let [width, height] = self.screen_size();
        let frame = crate::render::scene_render::render_scene(
            &self.scene,
            Some(&self.camera),
            &windows,
            width,
            height,
        )?;
        self.capture.take(frame)?;
        Ok(())
    }
    /// A host that composites frames itself (a GPU) can hand over the frame it drew for
    /// a requested capture instead of having the core draw the scene again in software.
    /// After each frame advance it checks [`Self::capture_due`] and calls
    /// [`Self::supply_capture`]; a capture it leaves due is drawn in software by the
    /// next VM step.
    pub fn set_host_capture(&mut self, enabled: bool) {
        self.host_capture = enabled;
    }
    /// Whether the last frame update left a screenshot request for the host to fulfill.
    pub fn capture_due(&self) -> bool {
        self.capture_due
    }
    /// Supply the host-rendered scene and message windows for a pending screenshot.
    ///
    /// The frame must match [`Self::screen_size`] and exclude host overlays such as
    /// the cursor. Returns an error if no capture is due or the dimensions differ.
    pub fn supply_capture(
        &mut self,
        frame: crate::render::raster::RgbaImage,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if !self.capture_due {
            return Err("no screen capture is due".into());
        }
        if [frame.width(), frame.height()] != self.screen_size() {
            return Err("supplied screen capture differs from the screen size".into());
        }
        self.capture_due = false;
        self.capture.take(frame)?;
        Ok(())
    }
    /// Inspect the retained screenshot and pending request state.
    pub fn capture(&self) -> &ScreenCapture {
        &self.capture
    }
    /// Button groups and selection state for this frame.
    pub fn buttons(&self) -> &ButtonHost {
        &self.buttons
    }
    /// Current action and pointer state, shared across VM budget slices.
    pub fn input(&self) -> &ActionInput {
        &self.input
    }
    /// Host input is refreshed once at a frame boundary, and remains consumable across
    /// cooperative budget slices. Core does not interpret physical window events.
    pub fn input_mut(&mut self) -> &mut ActionInput {
        &mut self.input
    }
    /// Advance scene and movie timing by `delta_ms` milliseconds without full-screen CMV reads.
    ///
    /// Unlike [`Self::advance_playback`], this does not service audio output or
    /// use its movie clock. Scene movies and MGV playback still advance. The VM timer
    /// delta is consumed once after yield, never per instruction or budget slice.
    pub fn advance_frame(&mut self, delta_ms: u32) -> Result<(), Box<dyn Error + Send + Sync>> {
        if self.quit || self.dialog.is_some() {
            return Ok(());
        }
        let was_cvns_modal = self.movies.has_cvns_modal_player();
        if !was_cvns_modal {
            self.movies.advance_scene(delta_ms, &mut self.scene)?;
            self.movies.advance_mgv(delta_ms, None)?;
        }
        self.movies.advance(delta_ms);
        if was_cvns_modal {
            if !self.movies.has_cvns_modal_player() {
                self.frame_delta = 0;
            }
            return Ok(());
        }
        self.advance_frame_state(delta_ms)
    }
    fn advance_frame_state(&mut self, delta_ms: u32) -> Result<(), Box<dyn Error + Send + Sync>> {
        if !self.frame_running() {
            self.frame_delta = 0;
            return Ok(());
        }
        self.sequence.advance_frame_with_windows(
            delta_ms,
            &mut self.scene,
            &mut self.images.with_paths(self.bootstrap.paths()),
            &mut self.camera,
            &mut self.messages,
        )?;
        self.scene.advance_frame(delta_ms);
        self.scene
            .advance_effect_pools(delta_ms, &mut self.random, &self.camera)?;
        self.messages.advance_frame(delta_ms);
        self.messages
            .advance_auxiliary_motion(delta_ms, &mut self.scene)?;
        self.camera.advance_frame(delta_ms);
        // cmvs-20070119 0x407810 updates the effect slots after the view motion.
        self.scene.advance_legacy_effects(
            delta_ms,
            &mut self.camera,
            self.audio.settings(),
            self.audio_backend.as_mut(),
        )?;
        self.frame_delta = delta_ms;
        self.take_capture()
    }
    /// Inspect accumulated VM timers and the independent stopwatch.
    pub fn timers(&self) -> &VmTimers {
        &self.timers
    }
    /// Current script-provided title for gameplay saves.
    pub fn save_title(&self) -> &SaveTitle {
        &self.save_title
    }
    /// Current script-provided gameplay-save metadata.
    pub fn save_info(&self) -> SaveInfo {
        self.save_info
    }
    /// Current pointer drag and flick state.
    pub fn gesture(&self) -> &PointerGesture {
        &self.gesture
    }
    /// Current script-controlled message wait and skip flags.
    pub fn message_flags(&self) -> MessageFlags {
        self.message_flags
    }
    /// Update host focus, discarding pending frame time when the running state changes.
    pub fn set_focused(&mut self, focused: bool) {
        let was_running = self.frame_running();
        self.focused = focused;
        if was_running != self.frame_running() {
            self.frame_delta = 0;
        }
    }
    /// Whether the session is running under the current focus policy.
    pub fn frame_running(&self) -> bool {
        !self.quit && (self.focused || self.settings.active_draw())
    }
    /// Runtime settings, including font, focus, and message preferences.
    pub fn settings(&self) -> &crate::host::settings::SettingsHost {
        &self.settings
    }
    // Runtime check 0x14000b666 substitutes a missing configured font face.
    /// Set the initial font face, encoded in the game's text encoding.
    ///
    /// Call before font objects are created. Hosts may use this to replace an
    /// unavailable configured face with the built-in default.
    pub fn set_font_face(&mut self, face: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.settings.set_font_face(face)?;
        self.messages.set_default_face(face);
        Ok(())
    }
    /// Window and text state to be composed by the host.
    pub fn messages(&self) -> &MessageHost {
        &self.messages
    }
    /// Recorded message history.
    pub fn history(&self) -> &HistoryHost {
        &self.history
    }
    /// Explicit single-line message recording; no font pixels are generated.
    pub fn set_record_text(&mut self, enabled: bool) {
        self.messages.set_record_output(enabled);
    }
    /// Install font measurements for text layout before executing text output.
    pub fn set_glyph_metrics(&mut self, metrics: Box<dyn crate::render::message::GlyphMetrics>) {
        self.messages.set_glyph_metrics(metrics);
    }
    /// Gameplay-save slot metadata and menu state.
    pub fn save_menu(&self) -> &SaveMenuHost {
        &self.save_menu
    }
    /// Total VM step attempts made by the session.
    pub fn steps(&self) -> u64 {
        self.steps
    }
    /// Latest captured gameplay snapshot, or its unavailable state.
    pub fn save_image(&self) -> &SaveImage {
        &self.save_image
    }
    /// Service host-driven output independently of VM/frame progression, including inactivity.
    pub fn poll_audio_output(&mut self) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.audio_backend.update()
    }
    /// Audio channels, resource registrations, and playback request state.
    pub fn audio(&self) -> &AudioHost {
        &self.audio
    }
    /// Install a host audio backend.
    ///
    /// Configures the new backend with registered paths, archive keys, voice ducking,
    /// and output activity. If configuration fails, the existing backend remains installed.
    pub fn set_audio_backend(
        &mut self,
        mut backend: Box<dyn AudioBackend>,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        backend.configure_paths(self.bootstrap.paths())?;
        backend.configure_archive_parameters(self.bootstrap.archive_parameters())?;
        backend.configure_voice_ducking(self.audio.voice_ducking())?;
        if !self.audio.output_enabled() {
            backend.set_output_enabled(false)?;
        }
        self.audio_backend = backend;
        Ok(())
    }
    /// Set the deterministic random seed; frame updates also consume random values.
    pub fn set_random_seed(&mut self, seed: u32) {
        self.random = CrtRandom::new(seed);
    }
    /// Opt into one CSS1 export to a new file outside the original game directory.
    /// Subsequent 0x2128 reads use the exported file after the write succeeds.
    pub fn set_system_save_output(
        &mut self,
        path: &Path,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if self.steps != 0 || self.system_output.is_some() {
            return Err("select one system-save output mode before VM execution".into());
        }
        self.system_output = Some(SystemOutput::New(NewSystemSave::with_fs(
            path,
            &self.root,
            Arc::clone(&self.fs),
        )?));
        Ok(())
    }
    /// Use a locked, independent user directory for CSS1 reads, repeated writes and
    /// gameplay-slot scanning. Only an absent initial CSS1 falls back to the game template.
    pub fn set_user_data_directory(
        &mut self,
        path: &Path,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if self.steps != 0 || self.system_output.is_some() {
            return Err("select one system-save output mode before VM execution".into());
        }
        let profile = ProfileSystemSave::open_with_fs(path, &self.root, Arc::clone(&self.fs))?;
        self.set_save_profile(profile)
    }
    pub(super) fn open_system_source(
        &self,
        path: impl AsRef<Path>,
        fs: Arc<dyn HostFs>,
    ) -> crate::format::system_save::FileSystemSave {
        crate::format::system_save::FileSystemSave::for_profile_with_fs(
            self.gate.profile(),
            path,
            fs,
        )
    }

    fn sync_cvns_persistent_starts(&mut self) -> Result<(), Box<dyn Error + Send + Sync>> {
        let persistent = self.bootstrap.cvns_persistent_starts();
        self.system_host.set_css0(persistent);
        if let Some(SystemOutput::Profile(profile)) = &mut self.system_output {
            profile.set_css0(Some(persistent))?;
        }
        Ok(())
    }

    /// Install an already locked profile, including an explicitly selected
    /// game-local savedata profile. The lock remains owned by this session.
    pub fn set_save_profile(
        &mut self,
        mut profile: ProfileSystemSave,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if self.steps != 0 || self.system_output.is_some() {
            return Err("select one system-save output mode before VM execution".into());
        }
        let engine_profile = self.gate.profile();
        if engine_profile.is_cvns() {
            profile.set_css0(Some(self.bootstrap.cvns_persistent_starts()))?;
        }
        let save_fs = Arc::clone(profile.fs());
        let saves = DirectorySaves::with_fs(profile.directory(), Arc::clone(&save_fs))?;
        let configuration = profile.read_configuration()?;
        let primary = profile.path();
        let has_primary = save_fs.try_exists(&primary)?;
        if let Some(configuration) = configuration {
            self.install_configuration(configuration)?;
        }
        if has_primary {
            self.system_source = self.open_system_source(primary, save_fs);
        }
        self.saves = saves;
        self.system_output = Some(SystemOutput::Profile(profile));
        Ok(())
    }
    /// Limit VM steps between yields; disabled by default (`u64::MAX`).
    ///
    /// Once the limit is reached, [`Self::tick`] returns an error without stepping.
    /// This opt-in watchdog does not limit total session steps. Interactive hosts
    /// should use a per-frame instruction budget ([`FrameBudget`]) instead, since
    /// backlog jumps can legitimately replay whole chapters before yielding.
    pub fn set_yield_watchdog(&mut self, steps: u64) {
        self.yield_watchdog = steps;
    }
    /// Choose how subsequent gameplay-snapshot requests are handled.
    pub fn set_snapshot_policy(&mut self, policy: SnapshotPolicy) {
        self.snapshot_policy = policy;
    }
    /// Attempt one VM step and dispatch its system command through the profile gate.
    ///
    /// Returns [`RuntimeEvent::Inactive`] without stepping when focus policy pauses
    /// execution, [`RuntimeEvent::DeviceFramePending`] when an immediate capture awaits
    /// asynchronous host readback, or [`RuntimeEvent::Quit`] after shutdown. Stop on an
    /// unhandled command or snapshot barrier; repeated ticks cannot advance past either.
    /// Errors include command-gate rejection, the yield watchdog, and failures from
    /// instruction execution, resources, or backend services. See the [module guide](self)
    /// for input and frame-update order.
    #[inline(always)]
    pub fn tick(
        &mut self,
        backend: &mut impl PlatformBackend,
    ) -> Result<RuntimeEvent, RuntimeError> {
        let outcome = self.tick_fast_code(backend);
        self.tick_outcome(outcome, backend)
    }

    #[inline]
    fn tick_outcome(
        &mut self,
        outcome: FastTick,
        backend: &mut impl PlatformBackend,
    ) -> Result<RuntimeEvent, RuntimeError> {
        match outcome {
            FastTick::Progress => Ok(RuntimeEvent::Progress),
            FastTick::Yield => Ok(RuntimeEvent::Yield),
            FastTick::Slow => self.take_slow_outcome(backend),
        }
    }

    /// Execute up to `max_steps` pure VM instructions, returning immediately after a
    /// system command or other host work so the caller can recheck its deadline.
    /// The step count includes the final attempt even when it returns an error.
    pub fn tick_batch(
        &mut self,
        max_steps: usize,
        backend: &mut impl PlatformBackend,
    ) -> (usize, Result<RuntimeEvent, RuntimeError>) {
        self.tick_batch_observed(max_steps, backend, |_, _| {})
    }

    /// Like [`Self::tick_batch`], calling `observe(script_name, pc)` before each attempted VM
    /// instruction so tools such as coverage probes can batch without per-step dispatch overhead.
    ///
    /// `observe` only runs when a VM instruction is actually attempted (never when the session is
    /// quit, inactive, servicing a dialog or modal movie, parked at a snapshot barrier, or tripping
    /// the yield watchdog) and runs after due frame callbacks are dispatched. This is an internal
    /// tooling hook and is not part of the stable public API.
    #[doc(hidden)]
    pub fn tick_batch_observed(
        &mut self,
        max_steps: usize,
        backend: &mut impl PlatformBackend,
        observe: impl FnMut(&[u8], usize),
    ) -> (usize, Result<RuntimeEvent, RuntimeError>) {
        if max_steps == 0 {
            return (0, Ok(RuntimeEvent::Progress));
        }
        if self.needs_slow_tick() {
            return (1, self.take_slow_outcome_observed(backend, observe));
        }
        let limit = (max_steps as u64).min(self.yield_watchdog - self.since_yield);
        let (done, code) = match self.machine.step_continue_batch_observed(limit, observe) {
            Ok(step) => step,
            Err((done, err)) => {
                self.steps += done;
                self.since_yield += done;
                return (done as usize + 1, Err(RuntimeError::Decode(*err)));
            }
        };
        self.steps += done;
        self.since_yield += done;
        if code == StepCode::Continue {
            return (done as usize, Ok(RuntimeEvent::Progress));
        }
        let outcome = self.finish_vm_step(code, backend);
        (done as usize + 1, self.tick_outcome(outcome, backend))
    }

    #[inline(never)]
    fn tick_fast_code(&mut self, backend: &mut impl PlatformBackend) -> FastTick {
        if self.needs_slow_tick() {
            return FastTick::Slow;
        }
        match self.machine.step_code() {
            Ok(code) => self.finish_vm_step(code, backend),
            Err(err) => {
                self.slow_outcome = Some(Box::new(Err(RuntimeError::Decode(*err))));
                FastTick::Slow
            }
        }
    }

    #[inline]
    fn needs_slow_tick(&self) -> bool {
        let active = self.focused || self.settings.active_draw();
        self.quit
            || self.audio.needs_activity_sync(active)
            || !self.frame_running()
            || self.dialog.is_some()
            || self.capture_due
            || self.since_yield >= self.yield_watchdog
            || self.main_barrier
            || self.movies.has_cvns_modal_player()
            || self.resume_run
    }

    #[inline]
    fn finish_vm_step(&mut self, code: StepCode, backend: &mut impl PlatformBackend) -> FastTick {
        match code {
            StepCode::Continue => {
                self.steps += 1;
                self.since_yield += 1;
                FastTick::Progress
            }
            StepCode::Yield => {
                self.steps += 1;
                self.since_yield = 0;
                self.resume_run = true;
                FastTick::Yield
            }
            StepCode::System => {
                self.steps += 1;
                let (pc, command) = self
                    .machine
                    .pending_system()
                    .expect("pending system command");
                match self.dispatch_system_fast(pc, command, backend) {
                    FastTick::Progress => {
                        self.since_yield += 1;
                        FastTick::Progress
                    }
                    FastTick::Yield => {
                        self.since_yield = 0;
                        FastTick::Yield
                    }
                    FastTick::Slow => {
                        if let Some(Ok(event)) = self.slow_outcome.as_deref()
                            && *event != RuntimeEvent::DeviceFramePending
                        {
                            self.since_yield += 1;
                        }
                        FastTick::Slow
                    }
                }
            }
        }
    }

    #[inline(never)]
    fn dispatch_system_fast(
        &mut self,
        pc: usize,
        command: u16,
        backend: &mut impl PlatformBackend,
    ) -> FastTick {
        match self.dispatch_system_command_inner(pc, command, backend) {
            Ok(RuntimeEvent::Progress) => FastTick::Progress,
            Ok(RuntimeEvent::Yield) => FastTick::Yield,
            other => {
                self.slow_outcome = Some(Box::new(other));
                FastTick::Slow
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn take_slow_outcome(
        &mut self,
        backend: &mut impl PlatformBackend,
    ) -> Result<RuntimeEvent, RuntimeError> {
        self.take_slow_outcome_observed(backend, |_, _| {})
    }

    #[cold]
    #[inline(never)]
    fn take_slow_outcome_observed(
        &mut self,
        backend: &mut impl PlatformBackend,
        observe: impl FnMut(&[u8], usize),
    ) -> Result<RuntimeEvent, RuntimeError> {
        if let Some(outcome) = self.slow_outcome.take() {
            return *outcome;
        }
        self.tick_slow_observed(backend, observe)
    }

    #[cold]
    #[inline(never)]
    fn tick_slow_observed(
        &mut self,
        backend: &mut impl PlatformBackend,
        observe: impl FnMut(&[u8], usize),
    ) -> Result<RuntimeEvent, RuntimeError> {
        if self.quit {
            return Ok(RuntimeEvent::Quit);
        }
        let active = self.focused || self.settings.active_draw();
        if self.audio.needs_activity_sync(active) {
            self.audio
                .sync_output_activity(active, self.audio_backend.as_mut())?;
        }
        if !self.frame_running() {
            return Ok(RuntimeEvent::Inactive);
        }
        if self.dialog.is_some() {
            self.advance_dialog(backend)?;
            return Ok(RuntimeEvent::Yield);
        }
        if std::mem::take(&mut self.capture_due) {
            self.draw_capture()?;
        }
        if self.since_yield >= self.yield_watchdog {
            return Err(RuntimeError::Watchdog {
                steps: self.since_yield,
            });
        }
        let before = self.steps;
        let event = self.step_once_slow_observed(backend, observe)?;
        if self.steps != before {
            if event == RuntimeEvent::Yield {
                self.since_yield = 0;
            } else if event != RuntimeEvent::DeviceFramePending {
                self.since_yield += 1;
            }
        }
        Ok(event)
    }
    fn handle_runtime(
        &mut self,
        request: crate::vm::dispatch::RuntimeCall,
        backend: &mut impl PlatformBackend,
    ) -> Result<RuntimeEvent, Box<dyn Error + Send + Sync>> {
        use crate::vm::dispatch::RuntimeOperation::*;
        request.validate(&self.machine)?;
        match request.operation() {
            Quit | Reset => return self.handle_lifecycle(&request),
            CaptureSnapshot => {
                let pc = request.pc();
                let mut vm = self
                    .machine
                    .capture_vm()
                    .map_err(|why| crate::vm::evaluate::error(pc, 0x22b2, why))?;
                vm.pc = pc as u32 + 2;
                vm.repeat_count = 0;
                self.capture_snapshot(vm)?;
                request.complete(&mut self.machine, 0x4000)?;
                return Ok(RuntimeEvent::SnapshotCaptured);
            }
            LoadSlot { slot } => self.handle_load_slot(&request, slot, backend)?,
            SaveSlot { slot } => self.handle_save_slot(&request, slot)?,
            EditSlots { first, second } => self.handle_edit_slots(&request, first, second)?,
            SetSlotComment { slot, text } => self.handle_set_slot_comment(&request, slot, text)?,
            SetSlotInfo { slot, values } => self.handle_set_slot_info(&request, slot, values)?,
            Thumbnail => self.handle_thumbnail(&request)?,
            LatestSlot { start, count } => self.handle_latest_slot(&request, start, count)?,
            SlotInfo {
                slot,
                object,
                child,
                label_slot,
                text_slot,
            } => self.handle_slot_info(&request, slot, object, child, label_slot, text_slot)?,
            CvnsSlotInfo {
                slot,
                img_slot,
                label_slot,
                text_slot,
            } => self.handle_cvns_slot_info(&request, slot, img_slot, label_slot, text_slot)?,
            CvnsColorPicker { swatches } => {
                if self.in_game_color_picker {
                    self.open_dialog(
                        request,
                        dialog::Content::Color(color_picker::ColorPicker::new(swatches)),
                        backend,
                    )?;
                    return Ok(RuntimeEvent::Yield);
                }
                let color = backend.choose_color(swatches)?;
                request.complete(&mut self.machine, 0x4008)?;
                crate::vm::dispatch::store_color_result(self.machine.state_mut(), color);
            }
            TextDialog { arguments } => {
                let binding =
                    crate::vm::dispatch::VmTextDialog::new(&self.machine, arguments, |why| {
                        request.error(why)
                    })?;
                let dialog = text_dialog::TextDialog::new(
                    binding,
                    self.machine.text_encoding(),
                    backend.inline_comment_input(),
                );
                self.open_dialog(request, dialog::Content::Text(Box::new(dialog)), backend)?;
                return Ok(RuntimeEvent::Yield);
            }
            CvnsMessageDialog { arguments } => {
                let message = crate::vm::dispatch::cvns_message_request(&self.machine, arguments)?;
                let dialog = message_dialog::MessageDialog::new(
                    message,
                    self.machine.text_encoding(),
                    arguments.is_none(),
                    self.dialog_font.is_some(),
                );
                self.open_dialog(request, dialog::Content::Message(dialog), backend)?;
                return Ok(RuntimeEvent::Yield);
            }
            CvnsCaptureScreen { slot } => {
                let frame = self.render_scene_frame()?;
                self.scene.cvns_mut().install_captured_image(slot, frame)?;
                request.complete(&mut self.machine, 0x4004)?;
                self.machine
                    .state_mut()
                    .set_system_integer(0, 1)
                    .expect("slot 0 exists");
            }
            CvnsMaskCapture {
                mask_ref,
                duration_ms,
                ramp_ms,
            } => {
                let mask_name = self.machine.resolve_string(mask_ref)?;
                let loaded = {
                    let mut source = self.images.with_paths(self.bootstrap.paths());
                    crate::host::image::load(&mut source, &mask_name)?
                };
                let frame = self.render_scene_frame()?;
                let ok = self.scene.cvns_mut().install_mask_capture(
                    frame,
                    loaded.as_ref().map(|d| &d.pixels),
                    duration_ms,
                    ramp_ms,
                )?;
                request.complete(&mut self.machine, 0x400c)?;
                self.machine
                    .state_mut()
                    .set_system_integer(0, u32::from(ok))
                    .expect("slot 0 exists");
            }
        }
        Ok(RuntimeEvent::Progress)
    }
    pub(super) fn sync_message_settings(&mut self) {
        self.messages.set_text_settings(self.settings.text_output());
        self.messages.set_default_face(self.settings.font_face());
        self.messages.set_cvns_settings(
            self.settings.cvns().text_shadow,
            self.settings.read_skip(),
            self.settings.cvns().auto_skip,
        );
    }
    fn step_once_slow_observed(
        &mut self,
        backend: &mut impl PlatformBackend,
        observe: impl FnMut(&[u8], usize),
    ) -> Result<RuntimeEvent, RuntimeError> {
        if self.main_barrier {
            return Ok(RuntimeEvent::MainPreparedNeedsSnapshot);
        }
        if self.movies.has_cvns_modal_player() {
            if self.input.take_cvns_movie_skip() {
                self.movies
                    .stop_player(self.audio_backend.as_mut())
                    .map_err(RuntimeError::Other)?;
                self.frame_delta = 0;
            } else {
                self.since_yield = 0;
                self.resume_run = true;
                return Ok(RuntimeEvent::Yield);
            }
        }
        if self.resume_run {
            // 0x140019430: the gesture update follows the input refresh and precedes the VM.
            let delta = std::mem::take(&mut self.frame_delta);
            self.timers.begin_run(delta);
            self.input.latch_pointer();
            self.input.clear_hit_rects();
            self.gesture
                .frame(&mut self.input, self.timers.clock())
                .map_err(|why| RuntimeError::Other(why.into()))?;
            // 0x140067930 runs the automatic callback dispatch 0x140064f50 after the timers.
            let shown = std::array::from_fn(|slot| self.messages.window_visible(slot));
            let due = self.control.due_callbacks(shown);
            self.machine
                .dispatch_callbacks(&due)
                .map_err(|why| RuntimeError::Other(why.into()))?;
            self.resume_run = false;
        }
        let code = self
            .machine
            .step_continue_batch_observed(1, observe)
            .map(|(_, code)| code)
            .map_err(|(_, e)| RuntimeError::Decode(*e))?;
        self.steps += 1;
        match code {
            StepCode::Continue => {
                self.resume_run = false;
                Ok(RuntimeEvent::Progress)
            }
            StepCode::Yield => {
                self.resume_run = true;
                Ok(RuntimeEvent::Yield)
            }
            StepCode::System => {
                let (pc, command) = self
                    .machine
                    .pending_system()
                    .expect("pending system command");
                match self.dispatch_system_fast(pc, command, backend) {
                    FastTick::Progress => Ok(RuntimeEvent::Progress),
                    FastTick::Yield => Ok(RuntimeEvent::Yield),
                    FastTick::Slow => *self
                        .slow_outcome
                        .take()
                        .expect("parked slow dispatch outcome"),
                }
            }
        }
    }

    fn dispatch_system_command_inner(
        &mut self,
        pc: usize,
        command: u16,
        backend: &mut impl PlatformBackend,
    ) -> Result<RuntimeEvent, RuntimeError> {
        self.source.set_lookup_pc(pc);
        let resolved = self
            .gate
            .resolve_fast(&self.machine, pc, command)
            .map_err(|e| RuntimeError::Gate(*e))?;
        if let Some(first) = resolved.first_unreviewed {
            self.notices.push(first);
        }
        let Some(entry) = crate::vm::dispatch::resolve_entry(resolved.semantics, command) else {
            return Ok(RuntimeEvent::Unhandled {
                pc,
                command: command + 0x2000,
            });
        };
        if entry.is_lifecycle() {
            let flow = entry.run(
                &mut self.machine,
                &mut crate::vm::dispatch::Hosts {
                    runtime: true,
                    ..Default::default()
                },
            )?;
            return match flow {
                Some(crate::vm::dispatch::Flow::Runtime(request)) => {
                    Ok(self.handle_runtime(request, backend)?)
                }
                _ => Ok(RuntimeEvent::Unhandled {
                    pc,
                    command: command + 0x2000,
                }),
            };
        }
        let id = self.system_save_identifier();
        if matches!(command, 0x129 | crate::vm::cvns::cmd::SYSTEM_SAVE_WRITE)
            && self.system_output.is_some()
        {
            if command == crate::vm::cvns::cmd::SYSTEM_SAVE_WRITE {
                self.sync_cvns_persistent_starts()?;
            }
            let output = self
                .system_output
                .as_mut()
                .expect("system output checked above");
            let flow = entry.run(
                &mut self.machine,
                &mut crate::vm::dispatch::Hosts {
                    system_write: Some(crate::vm::dispatch::SystemWriteHosts {
                        host: &mut self.system_host,
                        sink: output,
                        random: &mut self.random,
                        game_id: id,
                    }),
                    ..Default::default()
                },
            )?;
            if flow == Some(crate::vm::dispatch::Flow::SystemWritten) {
                let (path, fs) = (output.path(), Arc::clone(output.fs()));
                self.system_source = self.open_system_source(path, fs);
                return Ok(RuntimeEvent::Progress);
            }
            return Ok(RuntimeEvent::Unhandled {
                pc,
                command: command + 0x2000,
            });
        }
        if entry.uses_bootstrap() {
            let mut hosts = crate::vm::dispatch::Hosts::default();
            if entry.capability == crate::vm::dispatch::Capability::FunctionKeys {
                hosts.function_keys = Some(crate::vm::dispatch::FunctionKeys::Runtime(
                    &mut self.bootstrap,
                ));
            } else {
                hosts.bootstrap = Some(&mut self.bootstrap);
            }
            let flow = entry.run(&mut self.machine, &mut hosts)?;
            if command == crate::vm::cvns::cmd::SAVE_DIRECTORY
                && let Some(directory) = self.bootstrap.paths().get(&(0x2016, 0))
            {
                self.system_source
                    .set_template_directory(directory, self.gate.profile().system_save_file_name());
                if !matches!(self.system_output, Some(SystemOutput::Profile(_))) {
                    self.saves.set_registered_directory(&self.root, directory);
                }
            }
            if self.gate.profile().is_cvns() {
                self.sync_cvns_persistent_starts()?;
            }
            if let Some(&interval) = self
                .bootstrap
                .settings()
                .get(&(0x2000 + crate::vm::cvns::cmd::FRAME_INTERVAL))
            {
                self.settings.cvns_mut().frame_interval_ms = interval;
            }
            self.system_save_id = self
                .gate
                .profile()
                .css1_game_id(self.bootstrap.settings().get(&0x201d).copied());
            self.source.configure(&self.bootstrap);
            self.images
                .configure_parameters(self.bootstrap.archive_parameters());
            self.scene_movies
                .configure_parameters(self.bootstrap.archive_parameters());
            // The audio backend keeps its own copy, so every later sound load by name
            // sees the current registrations and keys.
            self.audio_backend.configure_paths(self.bootstrap.paths())?;
            self.audio_backend
                .configure_archive_parameters(self.bootstrap.archive_parameters())?;
            return Ok(if flow == Some(crate::vm::dispatch::Flow::Done) {
                RuntimeEvent::Progress
            } else {
                RuntimeEvent::Unhandled {
                    pc,
                    command: command + 0x2000,
                }
            });
        }
        let gate = SkipGate {
            effects: self.effects,
            skip: self.message_flags.skip() || self.message_flags.cvns_read_skipping(),
        };
        if entry.is_wait() {
            let flow = entry
                .run(
                    &mut self.machine,
                    &mut crate::vm::dispatch::Hosts {
                        waits: Some(crate::vm::dispatch::WaitHosts {
                            scene: Some(&mut self.scene),
                            camera: Some(&mut self.camera),
                            input: &mut self.input,
                            gate,
                            change_images: true,
                        }),
                        ..Default::default()
                    },
                )?
                .expect("registered wait has a dispatch result");
            self.resume_run = flow.yields();
            return Ok(match flow {
                crate::vm::dispatch::Flow::Done => RuntimeEvent::Progress,
                crate::vm::dispatch::Flow::Runtime(_)
                | crate::vm::dispatch::Flow::Control(_)
                | crate::vm::dispatch::Flow::SystemSave(_)
                | crate::vm::dispatch::Flow::SystemWritten
                | crate::vm::dispatch::Flow::Platform(_)
                | crate::vm::dispatch::Flow::DeviceFramePending => {
                    unreachable!("wait handler returned a platform event")
                }
                crate::vm::dispatch::Flow::Yield | crate::vm::dispatch::Flow::Wait => {
                    RuntimeEvent::Yield
                }
                crate::vm::dispatch::Flow::Unhandled | crate::vm::dispatch::Flow::Unavailable => {
                    RuntimeEvent::Unhandled {
                        pc,
                        command: command + 0x2000,
                    }
                }
            });
        }
        let (message_flags, read_eligible) = if matches!(
            command,
            0x152
                | 0x153
                | crate::vm::cvns::cmd::TEXT_MESSAGE_LOG
                | crate::vm::cvns::cmd::TEXT_MESSAGE_WAIT
        ) {
            let read_id = self
                .machine
                .stack()
                .peek_u32(8)
                .map_err(|e| crate::vm::evaluate::error(pc, command + 0x2000, e.0))?
                as i32;
            let (mut flags, read) = self
                .message_flags
                .prepare_read(self.machine.state(), read_id, self.settings.read_skip())
                .map_err(|why| crate::vm::evaluate::error(pc, command + 0x2000, why))?;
            if matches!(
                command,
                crate::vm::cvns::cmd::TEXT_MESSAGE_LOG | crate::vm::cvns::cmd::TEXT_MESSAGE_WAIT
            ) && self.settings.read_skip()
                && read_id >= 0
            {
                if command == crate::vm::cvns::cmd::TEXT_MESSAGE_LOG
                    && read
                    && self.settings.cvns().auto_skip
                {
                    flags.set_cvns_read_skipping(true);
                } else if !read {
                    flags.set_cvns_read_skipping(false);
                }
            }
            (flags, read)
        } else {
            (self.message_flags, true)
        };
        if entry.is_message_wait() {
            let flow = entry
                .run(
                    &mut self.machine,
                    &mut crate::vm::dispatch::Hosts {
                        message_wait: Some(crate::vm::dispatch::MessageWaitHosts {
                            messages: &mut self.messages,
                            input: &mut self.input,
                            flags: message_flags,
                            context: crate::render::message::AutoAdvanceContext {
                                settings: self.settings.auto_advance(),
                                delta_ms: self.timers.delta_ms(),
                                gesture_result: self
                                    .gesture
                                    .field(88)
                                    .is_some_and(|value| value as i32 >= 0),
                                read_eligible,
                                audio: self.audio_backend.as_ref(),
                            },
                        }),
                        ..Default::default()
                    },
                )?
                .expect("registered message wait");
            self.message_flags = message_flags;
            self.resume_run = flow.yields();
            return Ok(match flow {
                crate::vm::dispatch::Flow::Done => RuntimeEvent::Progress,
                crate::vm::dispatch::Flow::Wait | crate::vm::dispatch::Flow::Yield => {
                    RuntimeEvent::Yield
                }
                _ => RuntimeEvent::Unhandled {
                    pc,
                    command: command + 0x2000,
                },
            });
        }
        if command == 0x128
            && let Some((game_id, _)) = self.skip_auto_resume
            && !self.auto_resume_checked
            && id != Some(game_id)
        {
            return Err(RuntimeError::Other(
                format!("skip-auto-resume is only verified for recorded game ID 0x{game_id:08x}")
                    .into(),
            ));
        }
        let mut image_source = self.images.with_paths(self.bootstrap.paths());
        let input_clock = entry.uses_input().then(|| self.timers.clock());
        let is_movie_player = entry.uses_movie_player();
        let mut movie_source = is_movie_player.then(|| {
            DirectoryMovies::with_fs(
                &self.root,
                self.bootstrap.paths().get(&(0x2015, 0)).map(Vec::as_slice),
                &*self.fs,
            )
        });
        let mut scene_movie_source = self
            .scene_movies
            .with_paths(self.bootstrap.paths(), ResourceKind::SceneMovie);
        let mut sequence_messages = Some(self.messages.as_mut());
        let system_read =
            (entry.capability == crate::vm::dispatch::Capability::SystemRead).then(|| {
                crate::vm::dispatch::SystemReadHosts {
                    host: &mut self.system_host,
                    source: &mut self.system_source,
                    game_id: id,
                    persistent: self.bootstrap.cvns_persistent_starts(),
                }
            });
        let mut hosts = crate::vm::dispatch::Hosts {
            runtime: true,
            in_game_message_dialogs: self.in_game_message_dialogs,
            in_game_text_dialogs: self.in_game_text_dialogs,
            message_wait: None,
            snapshot: Some(crate::vm::dispatch::SnapshotHosts {
                image: &mut self.save_image,
                capture: self.snapshot_policy == SnapshotPolicy::Capture,
                continue_without_image: self.snapshot_policy
                    == SnapshotPolicy::ContinueWithoutImage,
            }),
            scripts: Some(crate::vm::dispatch::ScriptHosts {
                host: &mut self.control,
                source: &mut self.source,
            }),
            system_read,
            system_write: None,
            save_source: Some(&mut self.saves),
            bootstrap: None,
            function_keys: None,
            platform: None,
            device_frame: None,
            capture: Some(&mut self.capture),
            sequence: None,
            movies: Some(&mut self.movies),
            movie_scene: None,
            movie_player: None,
            scene_movie_playback: true,
            audio: None,
            scene: None,
            camera: None,
            images: None,
            waits: None,
            text: None,
            messages: None,
            window_images: None,
            input: None,
            buttons: Some(&mut self.buttons),
            list_input: true,
            timers: Some(&mut self.timers),
            wall_clock: self
                .save_clock
                .as_deref_mut()
                .map(|c| c as &mut dyn FnMut() -> SaveTime),
            flags: Some(&mut self.message_flags),
            random: Some(&mut self.random),
            settings: Some(&mut self.settings),
            history: Some(&mut self.history),
            strings: true,
            math: true,
            gesture: Some(&mut self.gesture),
            popup: Some(&mut self.save_menu),
            save_title: Some(&mut self.save_title),
            save_info: Some(&mut self.save_info),
            effects: Some(&mut self.effects),
        };
        if entry.uses_message_state() {
            hosts.messages = sequence_messages.take();
        }
        if entry.uses_input() {
            hosts.input = Some(crate::vm::dispatch::InputHosts {
                input: &mut self.input,
                skip: message_flags.skip() || message_flags.cvns_read_skipping(),
                clock: input_clock,
            });
        } else if !entry.uses_message_state() && !entry.uses_sequence() {
            hosts.text = Some(crate::vm::dispatch::TextHosts {
                messages: sequence_messages.take().expect("text owns message host"),
                input: &mut self.input,
                flags: message_flags,
            });
        }
        if entry.uses_platform() {
            hosts.platform = Some(crate::vm::dispatch::PlatformHosts {
                host: &mut self.platform,
                backend,
                assets: &mut self.assets,
                cursors: self.bootstrap.cursor_names(),
            });
        } else if entry.uses_device_frame() {
            hosts.device_frame = Some(backend);
        }
        if let Some(movie_source) = movie_source.as_mut() {
            let movie_settings = if self.gate.profile().is_cvns() {
                let mut settings = self.audio.settings();
                settings.master = self.audio.cvns_movie_volume();
                settings.movie = 256;
                settings
            } else {
                self.audio.settings()
            };
            hosts.movie_player = Some(crate::vm::dispatch::MoviePlayerHosts {
                source: movie_source,
                settings: movie_settings,
                backend: self.audio_backend.as_mut(),
            });
        } else {
            hosts.audio = Some(crate::vm::dispatch::AudioHosts {
                audio: &mut self.audio,
                backend: self.audio_backend.as_mut(),
            });
        }
        if entry.uses_sequence() {
            hosts.sequence = Some(crate::vm::dispatch::SequenceHosts {
                host: &mut self.sequence,
                execution: Some(crate::runtime::sequence::SequenceContext {
                    scene: &mut self.scene,
                    images: &mut image_source,
                    camera: Some(&mut self.camera),
                    messages: sequence_messages.take(),
                }),
            });
        } else {
            hosts.camera = Some(&mut self.camera);
            if entry.uses_movie_scene() {
                hosts.movie_scene = Some(crate::vm::dispatch::MovieSceneHosts {
                    scene: &mut self.scene,
                    source: &mut scene_movie_source,
                });
            } else if entry.uses_window_images() {
                hosts.window_images = Some(&mut image_source);
            } else if entry.uses_images() {
                hosts.images = Some(crate::vm::dispatch::ImageHosts {
                    scene: &mut self.scene,
                    source: &mut image_source,
                    change_images: true,
                });
            } else {
                hosts.scene = Some(&mut self.scene);
            }
        }
        let outcome = entry.run(&mut self.machine, &mut hosts)?;
        if entry.uses_settings() {
            self.sync_message_settings();
        }
        if let Some(flow) = outcome {
            if let crate::vm::dispatch::Flow::Runtime(request) = flow {
                return Ok(self.handle_runtime(request, backend)?);
            }
            if let crate::vm::dispatch::Flow::SystemSave(event) = flow {
                if !self.auto_resume_checked {
                    if let Some((_, integer)) = self.skip_auto_resume
                        && event == SystemSaveEvent::Applied
                    {
                        self.machine
                            .state_mut()
                            .set_integer(integer, 0)
                            .map_err(|why| RuntimeError::Other(why.into()))?;
                        self.auto_resume_skipped = true;
                    }
                    self.auto_resume_checked = true;
                }
                return Ok(RuntimeEvent::Progress);
            }
            if let crate::vm::dispatch::Flow::Control(event) = flow {
                if event == ControlEvent::MainPreparedNeedsSnapshot {
                    match self.snapshot_policy {
                        SnapshotPolicy::Barrier => {
                            self.main_barrier = true;
                            return Ok(RuntimeEvent::MainPreparedNeedsSnapshot);
                        }
                        SnapshotPolicy::ContinueWithoutImage => {
                            self.save_image
                                .capture_unavailable(&mut self.machine)
                                .map_err(|why| RuntimeError::Other(why.into()))?;
                            return Ok(RuntimeEvent::MainEnteredWithoutSnapshot);
                        }
                        SnapshotPolicy::Capture => {
                            // Main is already loaded; a failed capture keeps the barrier sticky
                            // instead of running main without an image.
                            let captured = match self.machine.capture_vm() {
                                Ok(vm) => self.capture_snapshot(vm),
                                Err(why) => Err(why.into()),
                            };
                            if let Err(why) = captured {
                                self.main_barrier = true;
                                return Err(why.into());
                            }
                            return Ok(RuntimeEvent::SnapshotCaptured);
                        }
                    }
                }
                return Ok(RuntimeEvent::Progress);
            }
            return Ok(match flow {
                crate::vm::dispatch::Flow::Runtime(_)
                | crate::vm::dispatch::Flow::Control(_)
                | crate::vm::dispatch::Flow::SystemSave(_)
                | crate::vm::dispatch::Flow::SystemWritten => {
                    unreachable!("storage event handled before ordinary flow")
                }
                crate::vm::dispatch::Flow::Done => RuntimeEvent::Progress,
                crate::vm::dispatch::Flow::Platform(event) => {
                    let yields = event == crate::host::platform::PlatformEvent::Yield;
                    self.resume_run = yields;
                    if yields {
                        RuntimeEvent::Yield
                    } else {
                        RuntimeEvent::Progress
                    }
                }
                crate::vm::dispatch::Flow::DeviceFramePending => RuntimeEvent::DeviceFramePending,
                crate::vm::dispatch::Flow::Yield | crate::vm::dispatch::Flow::Wait => {
                    self.message_flags = message_flags;
                    self.resume_run = true;
                    RuntimeEvent::Yield
                }
                crate::vm::dispatch::Flow::Unhandled | crate::vm::dispatch::Flow::Unavailable => {
                    RuntimeEvent::Unhandled {
                        pc,
                        command: command + 0x2000,
                    }
                }
            });
        }
        Ok(RuntimeEvent::Unhandled {
            pc,
            command: command + 0x2000,
        })
    }
}

#[cfg(test)]
mod send_static_tests {
    use super::Runtime;
    use crate::{format::ps3::Script, profile::CommandGate, vm::machine::Machine};

    fn assert_send_static<T: Send + 'static>() {}

    #[test]
    fn core_session_types_are_send_and_static() {
        assert_send_static::<Script>();
        assert_send_static::<Machine>();
        assert_send_static::<Runtime>();
        assert_send_static::<CommandGate>();
    }
}
