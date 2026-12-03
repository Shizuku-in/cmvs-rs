//! One headless run with a fixed seed, virtual frame time and an isolated user directory.
//! The game root is only read.
use crate::{
    device::{Action, Device, Frame},
    json::Json,
    observe::Observation,
    report::Blocked,
    target::{Target, cap},
};
use cmvs_core::{
    format::digest::Sha256,
    host::{
        image::SharedDecodedCache,
        input::{CodeInput, KeyBindings},
        platform::RecordingBackend,
        resources::SharedArchiveCache,
    },
    profile::GateErrorKind,
    runtime::{Runtime, RuntimeEvent, RuntimeOptions, SaveStorage, SnapshotPolicy},
};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
};

/// Default shared decoded-image LRU budget across probe sessions (512 MiB).
const SHARED_DECODED_IMAGE_CACHE_BYTES: usize = 512 * 1024 * 1024;
/// Maximum pure VM instructions executed per `tick_batch` call inside [`Session::frame`].
const VM_BATCH_STEPS: usize = 4096;

/// Thread-safe read-only caches shared by every [`Session`] created by one probe run.
#[derive(Clone)]
pub struct SharedCaches {
    archives: Arc<SharedArchiveCache>,
    decoded_images: Arc<SharedDecodedCache>,
}

impl Default for SharedCaches {
    fn default() -> Self {
        Self::new(SHARED_DECODED_IMAGE_CACHE_BYTES)
    }
}

impl SharedCaches {
    pub fn new(decoded_image_bytes: usize) -> Self {
        Self {
            archives: Arc::new(SharedArchiveCache::new()),
            decoded_images: Arc::new(SharedDecodedCache::new(decoded_image_bytes)),
        }
    }
}

pub fn default_jobs() -> usize {
    std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, 12)
}

#[derive(Debug, Clone)]
pub struct Options {
    pub device: Device,
    pub frame_ms: u32,
    pub seed: u32,
    /// Total VM steps per session; the probe's budget, not an engine limit.
    pub max_steps: u64,
    /// Routes route exploration may run before it stops with unexplored prefixes.
    pub max_routes: usize,
    /// Unlock rounds before stopping while routes are still being discovered.
    pub max_rounds: usize,
    /// Actions tried while traversing a page graph.
    pub max_page_trials: usize,
    /// Route exploration holds the skip action inside the scenario to shorten routes.
    pub route_skip: bool,
    /// Route branches start from a saved checkpoint instead of replaying from the start.
    pub fork_saves: bool,
    /// Explicit research mode: keep snapshot commands' live effects but no save image.
    pub capture_snapshots: bool,
    /// Composite completed software frames for commands that read the device.
    pub render_frames: bool,
    pub block_presumed: bool,
    pub block_unreviewed: bool,
    /// Maximum worker threads for parallel probe checks and page trials.
    pub jobs: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            device: Device::Mouse,
            frame_ms: 16,
            seed: 0,
            max_steps: 50_000_000,
            max_routes: 16,
            max_rounds: 4,
            max_page_trials: 400,
            route_skip: true,
            fork_saves: true,
            capture_snapshots: true,
            render_frames: false,
            block_presumed: false,
            block_unreviewed: false,
            jobs: default_jobs(),
        }
    }
}

impl Options {
    pub fn json(&self) -> Json {
        Json::obj([
            ("device", Json::from(self.device.name())),
            ("frame_ms", self.frame_ms.into()),
            ("seed", self.seed.into()),
            ("max_steps", self.max_steps.into()),
            ("max_routes", self.max_routes.into()),
            ("max_rounds", self.max_rounds.into()),
            ("max_page_trials", self.max_page_trials.into()),
            ("route_skip", self.route_skip.into()),
            ("fork_saves", self.fork_saves.into()),
            ("capture_snapshots", self.capture_snapshots.into()),
            ("render_frames", self.render_frames.into()),
            ("block_presumed", self.block_presumed.into()),
            ("block_unreviewed", self.block_unreviewed.into()),
            ("jobs", self.jobs.into()),
        ])
    }
}

/// Why a session stopped before the check's own goal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// The script requested quit (0x2001).
    Quit,
    /// The command gate stopped, or no host handles the command.
    Blocked(Blocked),
    /// The probe's step budget ran out.
    Budget,
    /// Any other runtime error or unexpected event.
    Error(String),
}

impl Stop {
    pub fn describe(&self) -> String {
        match self {
            Self::Quit => "script requested quit".into(),
            Self::Blocked(b) => format!(
                "{} 0x{:04x} at {} / 0x{:x}",
                b.kind, b.command, b.script, b.pc
            ),
            Self::Budget => "step budget exhausted".into(),
            Self::Error(e) => e.clone(),
        }
    }
}

fn gate_kind(kind: GateErrorKind) -> &'static str {
    match kind {
        GateErrorKind::Absent => "absent",
        GateErrorKind::NoOp => "noop",
        GateErrorKind::Unreviewed => "unreviewed",
        GateErrorKind::Unmapped => "unmapped",
        GateErrorKind::Presumed => "presumed",
        GateErrorKind::GameIdMismatch { .. } => "game-id-mismatch",
    }
}

pub struct Session<'a> {
    run: Runtime,
    backend: RecordingBackend,
    render_frames: bool,
    font: Option<cmvs_font::font::FontRenderer>,
    codes: CodeInput,
    bindings: KeyBindings,
    device: Device,
    is_cvns: bool,
    frame_ms: u32,
    max_steps: u64,
    route_skip: bool,
    fork_saves: bool,
    queue: VecDeque<Frame>,
    pointer: [i32; 2],
    yields: u64,
    trace: Sha256,
    /// Per-frame trace digests, kept to locate the first divergence between runs.
    frames: Vec<[u8; 8]>,
    events: Vec<Json>,
    last_script: Vec<u8>,
    last_page: Option<String>,
    coverage: Option<Coverage>,
    /// Codes held on every frame in addition to queued input.
    held: Vec<usize>,
    user: PathBuf,
    /// A keyboard press in progress: group, button and navigation taps so far.
    navigation: Option<(usize, usize, usize)>,
    /// Native dialogs answered so far; each is cancelled, as a player closing it would.
    dialogs: usize,
    manifest: Option<&'a crate::manifest::Manifest>,
}

/// Executed instruction addresses by script name: the PC before each VM step.
///
/// Stores executed byte offsets in per-script bitsets (`Vec<u64>`) with a single-entry
/// active-script cache so steady-state recording avoids hashing script names or PCs.
#[derive(Debug, Default, Clone)]
pub struct Coverage {
    scripts: HashMap<Vec<u8>, Vec<u64>>,
    has_active: bool,
    active_name: Vec<u8>,
    active_bits: Vec<u64>,
}

impl Coverage {
    fn flush_active(&mut self) {
        if !self.has_active {
            return;
        }
        self.has_active = false;
        let name = std::mem::take(&mut self.active_name);
        let bits = std::mem::take(&mut self.active_bits);
        match self.scripts.entry(name) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(bits);
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                Self::merge_bits(slot.get_mut(), &bits);
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn switch_script(&mut self, script: &[u8]) {
        self.flush_active();
        match self.scripts.remove_entry(script) {
            Some((name, bits)) => {
                self.active_name = name;
                self.active_bits = bits;
            }
            None => {
                self.active_name.clear();
                self.active_name.extend_from_slice(script);
                self.active_bits.clear();
            }
        }
        self.has_active = true;
    }

    fn merge_bits(dst: &mut Vec<u64>, src: &[u64]) {
        if src.len() > dst.len() {
            dst.resize(src.len(), 0);
        }
        for (d, &s) in dst.iter_mut().zip(src.iter()) {
            *d |= s;
        }
    }

    #[inline(always)]
    fn record(&mut self, script: &[u8], pc: usize) {
        if !self.has_active || self.active_name.as_slice() != script {
            self.switch_script(script);
        }
        let word = pc >> 6;
        if word >= self.active_bits.len() {
            self.active_bits.resize(word + 1, 0);
        }
        self.active_bits[word] |= 1u64 << (pc & 63);
    }

    pub fn merge(&mut self, mut other: Coverage) {
        self.flush_active();
        other.flush_active();
        for (script, bits) in other.scripts {
            match self.scripts.get_mut(&script) {
                Some(existing) => Self::merge_bits(existing, &bits),
                None => {
                    self.scripts.insert(script, bits);
                }
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.has_active && self.scripts.is_empty()
    }

    pub fn script_names(&self) -> impl Iterator<Item = &[u8]> {
        let active = self.has_active.then_some(self.active_name.as_slice());
        self.scripts.keys().map(Vec::as_slice).chain(active)
    }

    pub fn contains(&self, script: &[u8], pc: u32) -> bool {
        let bits = if self.has_active && self.active_name.as_slice() == script {
            self.active_bits.as_slice()
        } else {
            match self.scripts.get(script) {
                Some(bits) => bits.as_slice(),
                None => return false,
            }
        };
        let index = pc as usize;
        bits.get(index >> 6)
            .is_some_and(|&word| (word & (1u64 << (index & 63))) != 0)
    }
}

impl<'a> Session<'a> {
    /// `user` must be a new, empty directory; the engine writes system and slot saves there.
    pub fn start(
        target: &'a Target,
        script: impl cmvs_core::vm::machine::IntoSharedScript,
        user: &Path,
        options: &Options,
        font: Option<&cmvs_font::font::FontRenderer>,
    ) -> Result<Self, String> {
        Self::start_with_caches(target, script, user, options, font, None)
    }

    /// Like [`Self::start`], installing shared read-only archive and decoded-image caches.
    pub fn start_with_caches(
        target: &'a Target,
        script: impl cmvs_core::vm::machine::IntoSharedScript,
        user: &Path,
        options: &Options,
        font: Option<&cmvs_font::font::FontRenderer>,
        caches: Option<&SharedCaches>,
    ) -> Result<Self, String> {
        if options.render_frames && font.is_none() {
            return Err("software frame rendering requires a font".into());
        }
        let game = target.game.as_ref().ok_or("no engine profile selected")?;
        let snapshot_policy = if options.capture_snapshots && target.has(cap::SNAPSHOT_LAYOUT) {
            SnapshotPolicy::Capture
        } else {
            SnapshotPolicy::ContinueWithoutImage
        };
        let mut run = Runtime::with_options(
            script,
            &target.root,
            game,
            RuntimeOptions {
                saves: SaveStorage::UserDirectory(user.to_owned()),
                snapshot_policy,
                block_presumed: options.block_presumed,
                block_unreviewed: options.block_unreviewed,
                skip_auto_resume: target.has(cap::AUTO_RESUME_POLICY),
                ..Default::default()
            },
        )
        .map_err(|e| e.to_string())?;
        if let Some(caches) = caches {
            run.set_shared_archive_cache(Arc::clone(&caches.archives));
            run.set_shared_decoded_image_cache(Arc::clone(&caches.decoded_images));
        }
        run.set_mgv_factory(Box::new(cmvs_video::TheoraFactory));
        run.set_record_text(true);
        if let Some(font) = font {
            run.set_glyph_metrics(font.metrics());
            if !font.has_face(run.settings().font_face()) {
                run.set_font_face(cmvs_core::host::settings::DEFAULT_FONT_FACE)
                    .map_err(|e| e.to_string())?;
            }
        }
        run.set_random_seed(options.seed);
        let mut backend = RecordingBackend::without_recording();
        backend.set_screen_size(
            cmvs_core::render::viewport::ScreenSize::new(run.screen_size())
                .map_err(|e| e.to_string())?,
        );
        Ok(Self {
            run,
            backend,
            render_frames: options.render_frames,
            font: if options.render_frames {
                font.cloned()
            } else {
                None
            },
            codes: CodeInput::default(),
            bindings: target.key_bindings.clone().unwrap_or_default(),
            device: options.device,
            is_cvns: target.is_cvns(),
            frame_ms: options.frame_ms,
            max_steps: options.max_steps,
            route_skip: options.route_skip,
            // Forking needs gameplay saves, which need the snapshot layout.
            fork_saves: options.fork_saves
                && options.capture_snapshots
                && target.has(cap::SNAPSHOT_LAYOUT),

            queue: VecDeque::new(),
            pointer: crate::device::OFF_SCREEN,
            yields: 0,
            trace: Sha256::new(),
            frames: Vec::new(),
            events: Vec::new(),
            last_script: Vec::new(),
            last_page: None,
            coverage: None,
            held: Vec::new(),
            user: user.to_path_buf(),
            navigation: None,
            dialogs: 0,
            manifest: None,
        })
        .map(|mut session: Self| {
            session.backend.answer_font_dialog(None);
            session.backend.set_default_message_answer(Some(false));
            session
        })
    }
    pub fn startup(&self) -> &Runtime {
        &self.run
    }
    /// Starts recording executed addresses into per-script bitsets.
    pub fn record_coverage(&mut self) {
        self.coverage.get_or_insert_with(Coverage::default);
    }
    pub fn take_coverage(&mut self) -> Option<Coverage> {
        let mut coverage = self.coverage.take()?;
        coverage.flush_active();
        Some(coverage)
    }
    /// Holds `codes` on every following frame until replaced.
    pub fn hold(&mut self, codes: Vec<usize>) {
        self.held = codes;
    }
    pub fn set_manifest(&mut self, manifest: Option<&'a crate::manifest::Manifest>) {
        self.manifest = manifest;
    }
    pub fn manifest(&self) -> Option<&'a crate::manifest::Manifest> {
        self.manifest
    }
    /// The isolated user directory; the engine keeps `system.dat` and slot saves there.
    pub fn user_dir(&self) -> &Path {
        &self.user
    }
    pub fn fork_saves(&self) -> bool {
        self.fork_saves
    }
    pub fn route_skip(&self) -> bool {
        self.route_skip
    }
    pub fn bindings(&self) -> &KeyBindings {
        &self.bindings
    }
    /// Records a check-level event at the current location.
    pub fn note(&mut self, kind: &str, payload: Json) {
        self.event(kind, payload);
    }
    pub fn yields(&self) -> u64 {
        self.yields
    }
    /// True while queued input frames remain or a keyboard press is still navigating.
    pub fn busy(&self) -> bool {
        !self.queue.is_empty() || self.navigation.is_some()
    }
    pub fn device(&self) -> Device {
        self.device
    }
    pub fn is_cvns(&self) -> bool {
        self.is_cvns
    }
    pub fn system_save_name(&self) -> &'static str {
        if self.is_cvns {
            "save000.dat"
        } else {
            "system.dat"
        }
    }
    /// Writes a gameplay save to `slot` as the script command would; false when the engine
    /// has not built a snapshot yet.
    pub fn save_slot(&mut self, slot: u16) -> Result<bool, String> {
        self.run.save_slot(slot).map_err(|e| e.to_string())
    }
    /// Loads a gameplay save, replacing the VM and every saved host.
    pub fn load_slot(&mut self, slot: u16) -> Result<(), String> {
        self.run
            .load_slot(slot, &mut self.backend)
            .map_err(|e| e.to_string())
    }
    /// Writes the user's preferences as a graceful exit does: the system save and cmvs.cfg.
    pub fn save_preferences(&mut self) -> Result<bool, String> {
        let display = self.run.display_preferences();
        self.run
            .save_preferences(display)
            .map_err(|e| e.to_string())
    }
    /// Player-facing settings: text, auto advance, read skip and audio mixer values.
    pub fn settings_fingerprint(&self) -> String {
        format!(
            "{:?} {:?} {:?} background_output: {} window_full_move: {}",
            self.run.settings(),
            self.run.audio().settings(),
            self.run.audio().voice_ducking(),
            self.run.audio().background_output(),
            self.run.platform().window_full_move()
        )
    }
    /// Live resource counts that a long run should not grow without bound.
    pub fn resource_counts(&self) -> [usize; 5] {
        let run = &self.run;
        let objects = run.scene().cvns().map_or_else(
            || run.scene().objects().len(),
            |cvns| cvns.sprites.iter().flatten().count(),
        );
        let channels = (0..run.audio().se_channel_count())
            .filter(|&i| run.audio().channel(i).is_some())
            .count();
        let groups = (0..cmvs_core::runtime::BUTTON_GROUPS)
            .filter(|&g| run.buttons().group(g).is_some())
            .count()
            + (cmvs_core::runtime::BUTTON_GROUPS..crate::controls::GROUPS)
                .filter(|&g| {
                    run.buttons()
                        .list_group(g - cmvs_core::runtime::BUTTON_GROUPS)
                        .is_some()
                })
                .count();
        let sequences = run.sequence().entries().iter().flatten().count();
        let history = run.history().entries().len();
        [objects, channels, groups, sequences, history]
    }
    /// Queues an action; it takes effect over the next frames.
    pub fn act(&mut self, action: Action) -> Result<(), String> {
        if let (Device::Keyboard, Action::Press { group, button }) = (self.device, action) {
            let present =
                crate::controls::group(&self.run, group).is_some_and(|g| button < g.len());
            if !present {
                return Err(format!("button {group}:{button} is not present"));
            }
            if group
                .checked_sub(cmvs_core::runtime::BUTTON_GROUPS)
                .and_then(|slot| self.run.buttons().list_group(slot))
                .is_some_and(|list| list.disable_navigation)
            {
                return Err(format!("keyboard navigation is disabled for group {group}"));
            }
            self.event(
                "action",
                Json::obj([("action", Json::from(format!("{action:?}")))]),
            );
            self.navigation = Some((group, button, 0));
            return Ok(());
        }
        let frames =
            self.device
                .frames_with_cvns(action, &self.bindings, self.is_cvns, |g, b| {
                    crate::controls::group(&self.run, g)?.point(b)
                })?;
        self.event(
            "action",
            Json::obj([("action", Json::from(format!("{action:?}")))]),
        );
        self.queue.extend(frames);
        Ok(())
    }
    /// Runs the VM to its next yield, then advances virtual time, applies the next input
    /// frame and observes. Events are recorded for script and page changes.
    pub fn frame(&mut self) -> Result<Observation, Stop> {
        loop {
            let remaining = self.max_steps.saturating_sub(self.run.steps());
            if remaining == 0 {
                return Err(self.stop(Stop::Budget));
            }
            let budget = remaining.min(VM_BATCH_STEPS as u64) as usize;
            let (_, tick_result) = match &mut self.coverage {
                Some(coverage) => {
                    self.run
                        .tick_batch_observed(budget, &mut self.backend, |script, pc| {
                            coverage.record(script, pc)
                        })
                }
                None => self.run.tick_batch(budget, &mut self.backend),
            };
            let event = match tick_result {
                Ok(event) => event,
                Err(error) => {
                    let stop = match error.as_gate() {
                        Some(g) => Stop::Blocked(Blocked {
                            command: 0x2000 + g.command,
                            script: g.script.clone(),
                            pc: g.pc,
                            kind: gate_kind(g.kind).into(),
                        }),
                        None => Stop::Error(error.to_string()),
                    };
                    return Err(self.stop(stop));
                }
            };
            if self.backend.font_dialog_count() > self.dialogs {
                self.dialogs = self.backend.font_dialog_count();
                self.backend.answer_font_dialog(None);
                self.event("font-dialog-cancelled", Json::Null);
            }
            for command in self.run.take_unreviewed_notices() {
                self.event(
                    "unreviewed-allowed",
                    Json::obj([
                        ("command", Json::hex(0x2000 + u64::from(command))),
                        (
                            "semantics",
                            cmvs_core::vm::dispatch::semantics_name(
                                self.run.gate().profile(),
                                command,
                            )
                            .into(),
                        ),
                    ]),
                );
            }
            match event {
                RuntimeEvent::Yield => break,
                RuntimeEvent::Progress | RuntimeEvent::SnapshotCaptured => {}
                RuntimeEvent::MainEnteredWithoutSnapshot => {
                    self.event("main-without-snapshot", Json::Null);
                }
                RuntimeEvent::Quit => return Err(self.stop(Stop::Quit)),
                // The event already carries the full 0x2000-based opcode.
                RuntimeEvent::Unhandled { pc, command } => {
                    let blocked = Blocked {
                        command,
                        script: self.run.machine().current_name().escape_ascii().to_string(),
                        pc,
                        kind: "unhandled".into(),
                    };
                    return Err(self.stop(Stop::Blocked(blocked)));
                }
                other => return Err(self.stop(Stop::Error(format!("{other:?}")))),
            }
        }
        self.yields += 1;
        let advanced = if self.render_frames {
            self.run.advance_playback(self.frame_ms)
        } else {
            self.run.advance_frame(self.frame_ms)
        };
        advanced.map_err(|e| self.stop(Stop::Error(e.to_string())))?;
        // Match the desktop: update after a VM yield, then publish the complete
        // canvas before the next VM slice can request device readback.
        if self.render_frames {
            let image = self
                .completed_frame()
                .map_err(|e| self.stop(Stop::Error(e)))?;
            self.backend.present_frame(image);
        }
        // Keyboard navigation moves the system cursor to the new button; the host takes it.
        if let Some(warp) = self.run.input_mut().take_warp() {
            self.pointer = warp;
        }
        self.navigate()?;
        let frame = self.queue.pop_front().unwrap_or_default();
        if let Some(pointer) = frame.pointer {
            self.pointer = pointer;
        }
        let mut now = [false; 128];
        for &code in frame.codes.iter().chain(&self.held) {
            now[code] = true;
        }
        self.codes
            .update(&self.bindings, &now, self.run.input_mut());
        self.run
            .input_mut()
            .set_pointer(self.pointer[0], self.pointer[1]);
        let observation = Observation::of(&self.run, self.yields);
        let mut digest = Sha256::new();
        observation.hash_into(&mut digest);
        let digest = digest.finish();
        self.trace.update(&digest);
        self.frames
            .push(digest[..8].try_into().expect("eight bytes"));
        self.note_changes(&observation);
        Ok(observation)
    }

    fn completed_frame(&mut self) -> Result<cmvs_core::render::raster::RgbaImage, String> {
        if let Some(movie) = self.run.movie_frame() {
            use cmvs_core::host::platform::PlatformBackend;
            return cmvs_core::render::raster::movie_canvas(
                movie,
                self.run.screen_size(),
                self.backend.render_mode().map_err(|e| e.to_string())? == 1,
            )
            .map_err(|e| e.to_string());
        }
        self.font
            .as_mut()
            .ok_or("software frame rendering requires a font")?
            .render(self.run.scene(), self.run.camera(), self.run.messages())
            .map_err(|e| e.to_string())
    }
    /// One step of a keyboard press: tap "next" until the target is current, then decide.
    fn navigate(&mut self) -> Result<(), Stop> {
        let Some((group, button, taps)) = self.navigation else {
            return Ok(());
        };
        if !self.queue.is_empty() {
            return Ok(());
        }
        let Some(buttons) = crate::controls::group(&self.run, group) else {
            self.navigation = None;
            return Err(self.stop(Stop::Error(format!(
                "keyboard navigation lost button group {group}"
            ))));
        };
        let (current, count) = (buttons.current, buttons.len());
        let action = if current == Some(button) {
            self.navigation = None;
            crate::device::engine_action::DECIDE
        } else if taps > count + 1 {
            self.navigation = None;
            return Err(self.stop(Stop::Error(format!(
                "keyboard navigation could not reach button {group}:{button}"
            ))));
        } else {
            self.navigation = Some((group, button, taps + 1));
            crate::device::engine_action::NEXT
        };
        let frames = crate::device::key_tap(&self.bindings, action).map_err(Stop::Error)?;
        self.queue.extend(frames);
        Ok(())
    }
    fn note_changes(&mut self, observation: &Observation) {
        if observation.script != self.last_script {
            self.last_script = observation.script.clone();
            self.event("script", Json::Null);
        }
        let page = observation.page.digest();
        if !observation.page.groups.is_empty() && self.last_page.as_deref() != Some(&page) {
            self.event("page", observation.page.json());
        }
        self.last_page = (!observation.page.groups.is_empty()).then_some(page);
    }
    fn stop(&mut self, stop: Stop) -> Stop {
        self.event("stop", Json::obj([("reason", Json::from(stop.describe()))]));
        stop
    }
    fn event(&mut self, kind: &str, payload: Json) {
        let machine = self.run.machine();
        let mut fields = vec![
            ("kind".to_owned(), Json::from(kind)),
            ("yields".to_owned(), self.yields.into()),
            ("steps".to_owned(), self.run.steps().into()),
            ("script".to_owned(), Json::bytes(machine.current_name())),
            ("pc".to_owned(), Json::hex(machine.pc() as u64)),
        ];
        if let Json::Obj(extra) = payload {
            // The location fields above win; payloads only add keys.
            for (key, value) in extra {
                if !fields.iter().any(|(k, _)| *k == key) {
                    fields.push((key, value));
                }
            }
        }
        self.events.push(Json::Obj(fields));
    }
    /// Digest of every observed frame so far.
    pub fn trace_digest(&self) -> [u8; 32] {
        self.trace.clone().finish()
    }
    pub fn frame_digests(&self) -> &[[u8; 8]] {
        &self.frames
    }
    pub fn take_events(&mut self) -> Vec<Json> {
        std::mem::take(&mut self.events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cmvs_core::{host::platform::PlatformBackend, runtime::load_start};

    #[test]
    #[ignore = "requires CMVS_TEST_FONT; uses only synthetic scripts and archives"]
    fn yielded_frames_enable_device_capture_on_the_next_vm_slice() {
        let font = cmvs_font::font::FontRenderer::read(
            Path::new(&std::env::var("CMVS_TEST_FONT").expect("set CMVS_TEST_FONT")),
            0,
        )
        .unwrap();
        let root = std::env::temp_dir().join(format!("cmvs-probe-frames-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let game_root = root.join("game");
        std::fs::create_dir_all(game_root.join("data/pack")).unwrap();
        // Yield, create a parent object, capture the previous device frame, yield.
        let mut code = 0x2000u16.to_le_bytes().to_vec();
        for (op, args) in [(0x2020u16, vec![3u32]), (0x203d, vec![3, u32::MAX])] {
            for arg in args.into_iter().rev() {
                code.extend(0x440u16.to_le_bytes());
                code.extend(4u16.to_le_bytes());
                code.extend(arg.to_le_bytes());
            }
            code.extend(op.to_le_bytes());
        }
        code.extend(0x2000u16.to_le_bytes());
        let mut raw = b"PS2A".to_vec();
        for word in [
            48,
            0,
            0,
            0,
            code.len() as u32,
            0,
            0,
            0,
            0,
            code.len() as u32,
            0,
        ] {
            raw.extend(word.to_le_bytes());
        }
        raw.extend(code.iter().map(|b| b.rotate_left(1).wrapping_add(124)));
        let start = game_root.join(["data", "pack", "start"].join("/") + ".ps3");
        std::fs::write(start, raw).unwrap();
        let archive: Vec<u8> = include_str!("../../cmvs-core/tests/fixtures/cpz6-script.hex")
            .trim()
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
            .collect();
        std::fs::write(game_root.join("data/pack/script.cpz"), archive).unwrap();
        let target = Target::open(&game_root, Some("cmvs-20160201"));
        let script = load_start(&game_root, &target.game.as_ref().unwrap().files).unwrap();
        for render_frames in [false, true] {
            let options = Options {
                render_frames,
                capture_snapshots: false,
                ..Options::default()
            };
            let user = root.join(if render_frames {
                "rendered"
            } else {
                "recorded"
            });
            std::fs::create_dir(&user).unwrap();
            let mut session =
                Session::start(&target, &script, &user, &options, Some(&font)).unwrap();
            assert!(session.backend.read_device_frame().is_err());
            session.frame().unwrap();
            if render_frames {
                let previous = session.backend.read_device_frame().unwrap();
                assert_eq!(
                    [previous.width(), previous.height()],
                    session.run.screen_size()
                );
                session.frame().unwrap();
                let captured = session
                    .run
                    .scene()
                    .object(3)
                    .unwrap()
                    .image
                    .as_ref()
                    .unwrap();
                assert_eq!(captured.pixels.pixels(), previous.pixels());
            } else {
                assert!(session.backend.read_device_frame().is_err());
                assert!(
                    session
                        .frame()
                        .unwrap_err()
                        .describe()
                        .contains("no completed frame")
                );
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bitset_coverage_tracks_script_switches_and_merges() {
        let mut a = Coverage::default();
        assert!(a.is_empty());
        a.record(b"main.ps3", 0);
        a.record(b"main.ps3", 63);
        a.record(b"main.ps3", 64);
        a.record(b"intproc.ps3", 0x1234);
        a.record(b"main.ps3", 0x200);
        assert!(!a.is_empty());
        assert!(a.contains(b"main.ps3", 0));
        assert!(a.contains(b"main.ps3", 63));
        assert!(a.contains(b"main.ps3", 64));
        assert!(a.contains(b"main.ps3", 0x200));
        assert!(!a.contains(b"main.ps3", 1));
        assert!(a.contains(b"intproc.ps3", 0x1234));
        assert!(!a.contains(b"other.ps3", 0));

        let mut b = Coverage::default();
        b.record(b"main.ps3", 1);
        b.record(b"sn1001.ps3", 0x400);
        a.merge(b);

        assert!(a.contains(b"main.ps3", 0));
        assert!(a.contains(b"main.ps3", 1));
        assert!(a.contains(b"main.ps3", 0x200));
        assert!(a.contains(b"intproc.ps3", 0x1234));
        assert!(a.contains(b"sn1001.ps3", 0x400));
        let mut names: Vec<Vec<u8>> = a.script_names().map(|n| n.to_vec()).collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                b"intproc.ps3".to_vec(),
                b"main.ps3".to_vec(),
                b"sn1001.ps3".to_vec(),
            ]
        );
    }

    #[test]
    fn bitset_coverage_moves_buffers_without_reallocating_on_script_switches() {
        let mut cov = Coverage::default();
        cov.record(b"main.ps3", 0x4000);
        let main_bits_ptr = cov.active_bits.as_ptr();
        let main_name_ptr = cov.active_name.as_ptr();

        cov.record(b"intproc.ps3", 0x1000);
        let int_bits_ptr = cov.active_bits.as_ptr();
        let int_name_ptr = cov.active_name.as_ptr();

        // Switching back and forth must move the owned vectors directly without reallocation.
        cov.record(b"main.ps3", 0x10);
        assert_eq!(cov.active_bits.as_ptr(), main_bits_ptr);
        assert_eq!(cov.active_name.as_ptr(), main_name_ptr);

        cov.record(b"intproc.ps3", 0x20);
        assert_eq!(cov.active_bits.as_ptr(), int_bits_ptr);
        assert_eq!(cov.active_name.as_ptr(), int_name_ptr);
    }
}
