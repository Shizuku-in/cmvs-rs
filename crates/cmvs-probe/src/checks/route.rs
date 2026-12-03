//! Route exploration over the choice tree, unlock rounds that carry the system save from
//! route to route, and coverage of executed script addresses.
//!
//! Every route is replayed from the start page with its recorded choice prefix; no VM
//! state is copied between runs. Nothing names a script: a scenario entry is a start-page
//! button after which a message wait appears, and a choice is a settled button group that
//! was never visible during a message wait.
use super::{
    robustness::{RoutePlay, play_route},
    static_checks::ScriptInventory,
};
use crate::{
    device::Action,
    json::Json,
    observe::{PageSignature, Settle, variables_digest},
    report::{Blocked, CheckResult, Level, Outcome},
    scenario::{Event, STABLE_FRAMES, Scenario, StartLog, drive_to_start},
    session::{Coverage, Options, Session, SharedCaches, Stop},
    target::Target,
};
use cmvs_core::{format::digest::sha256, format::digest::to_hex, format::ps3::Script};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    io::Write,
    path::Path,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};

/// Virtual frames a start-page button gets to show its effect. Frames with a movie
/// player do not count: an opening movie ends on its own, and the step budget still applies.
const ENTRY_FRAMES: u64 = 3600;
/// The gameplay slot a fork checkpoint is written to and loaded from.
const FORK_SLOT: u16 = 900;

fn fork_file() -> String {
    format!("save{FORK_SLOT:03}.dat")
}

/// A saved checkpoint a branch starts from instead of replaying from the start page. The
/// engine saves its last scenario snapshot point, so the load resumes before the choice.
#[derive(Debug)]
struct Fork {
    slot: Vec<u8>,
    system: Option<Vec<u8>>,
    /// Ambient HUD button groups observed before this checkpoint so resumed branches
    /// do not mistake an active HUD bar for a choice before another message wait.
    ambient: HashSet<(usize, [u8; 32])>,
    /// Depth of the choice the branch answers differently.
    depth: usize,
}

/// Recorded failure when loading a fork checkpoint before falling back to fresh replay.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ForkLoadFailure {
    depth: usize,
    error: String,
}

/// A route still to run: its choice prefix, and the checkpoint to start from if any.
#[derive(Debug, Clone)]
struct Branch {
    picks: Vec<Pick>,
    fork: Option<Arc<Fork>>,
}

/// Tracks active parallel worker threads across top-level check scheduling and nested
/// page-graph trials so total concurrent workers never exceed `--jobs`.
#[derive(Clone)]
pub struct JobBudget {
    max_jobs: usize,
    active: Arc<AtomicUsize>,
}

/// RAII permit representing one active spawned worker slot in a [`JobBudget`].
pub struct WorkerPermit {
    active: Arc<AtomicUsize>,
}

impl Drop for WorkerPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// RAII guard temporarily releasing the calling thread's slot while parked in a scope join.
pub struct ParkedCaller {
    active: Arc<AtomicUsize>,
}

impl Drop for ParkedCaller {
    fn drop(&mut self) {
        self.active.fetch_add(1, Ordering::AcqRel);
    }
}

impl JobBudget {
    pub fn new(max_jobs: usize) -> Self {
        Self {
            max_jobs: max_jobs.max(1),
            active: Arc::new(AtomicUsize::new(1)),
        }
    }

    pub fn park_caller(&self) -> ParkedCaller {
        let prev = self.active.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev >= 1, "caller slot underflow");
        ParkedCaller {
            active: Arc::clone(&self.active),
        }
    }

    pub fn claim_extra(&self, want: usize) -> Vec<WorkerPermit> {
        if want == 0 {
            return Vec::new();
        }
        let mut current = self.active.load(Ordering::Acquire);
        let claimed = loop {
            let free = self.max_jobs.saturating_sub(current);
            let take = want.min(free);
            if take == 0 {
                return Vec::new();
            }
            match self.active.compare_exchange_weak(
                current,
                current + take,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break take,
                Err(actual) => current = actual,
            }
        };
        (0..claimed)
            .map(|_| WorkerPermit {
                active: Arc::clone(&self.active),
            })
            .collect()
    }
}

/// Creates sessions with fresh user directories under the output directory.
pub struct Runner<'t> {
    pub target: &'t Target,
    pub script: &'t Arc<Script>,
    pub options: &'t Options,
    pub font: Option<&'t cmvs_font::font::FontRenderer>,
    pub out: &'t Path,
    /// Optional per-game corrections; see `manifest`.
    pub manifest: Option<&'t crate::manifest::Manifest>,
    count: Arc<AtomicUsize>,
    caches: SharedCaches,
    jobs: JobBudget,
    entry_cache: OnceLock<Result<(usize, usize), Outcome>>,
    baseline_route: OnceLock<Result<RoutePlay, Outcome>>,
}

impl<'t> Runner<'t> {
    pub fn new(
        target: &'t Target,
        script: &'t Arc<Script>,
        options: &'t Options,
        font: Option<&'t cmvs_font::font::FontRenderer>,
        out: &'t Path,
    ) -> Self {
        Self {
            target,
            script,
            options,
            font,
            out,
            manifest: None,
            count: Arc::new(AtomicUsize::new(0)),
            caches: SharedCaches::default(),
            jobs: JobBudget::new(options.jobs),
            entry_cache: OnceLock::new(),
            baseline_route: OnceLock::new(),
        }
    }
    /// The same game and output directory under other options.
    pub fn with_options(&self, options: &'t Options) -> Self {
        let mut runner = Self {
            target: self.target,
            script: self.script,
            options,
            font: self.font,
            out: self.out,
            manifest: self.manifest,
            count: Arc::clone(&self.count),
            caches: self.caches.clone(),
            jobs: self.jobs.clone(),
            entry_cache: OnceLock::new(),
            baseline_route: OnceLock::new(),
        };
        runner.manifest = self.manifest;
        runner
    }
    pub fn caches(&self) -> &SharedCaches {
        &self.caches
    }
    pub fn park_caller_worker(&self) -> ParkedCaller {
        self.jobs.park_caller()
    }
    pub fn claim_extra_workers(&self, want: usize) -> Vec<WorkerPermit> {
        self.jobs.claim_extra(want)
    }
    /// Runs the first-choice route from the game's template at most once per runner,
    /// sharing the deterministic outcome across P4, V5, R5 (first pass), and L1.
    pub fn baseline_route(&self) -> Result<&RoutePlay, Outcome> {
        self.baseline_route
            .get_or_init(|| {
                let entry = scenario_entry(self, None)?;
                play_route(self, entry, None, "baseline-route")
            })
            .as_ref()
            .map_err(Clone::clone)
    }
    /// A new session in a fresh user directory. With `seed`, the directory starts with
    /// that system save; without it the engine falls back to the game's own template.
    pub fn session(&self, label: &str, seed: Option<&[u8]>) -> Result<Session<'t>, String> {
        let files: Vec<(&str, &[u8])> = seed
            .map(|s| (self.target.system_save_name(), s))
            .into_iter()
            .collect();
        self.session_with(label, &files)
    }
    /// A new session whose fresh user directory first receives `files` (name, bytes).
    pub fn session_with(
        &self,
        label: &str,
        files: &[(&str, &[u8])],
    ) -> Result<Session<'t>, String> {
        let users = self.out.join("users");
        fs::create_dir_all(&users).map_err(|e| e.to_string())?;
        // Several runners may share the output directory; never reuse a user directory.
        let user = loop {
            let n = self.count.fetch_add(1, Ordering::Relaxed);
            let user = users.join(format!("{n:03}-{label}"));
            match fs::create_dir(&user) {
                Ok(()) => break user,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.to_string()),
            }
        };
        for (name, bytes) in files {
            fs::write(user.join(name), bytes).map_err(|e| e.to_string())?;
        }
        let mut session = Session::start_with_caches(
            self.target,
            self.script,
            &user,
            self.options,
            self.font,
            Some(&self.caches),
        )?;
        session.set_manifest(self.manifest);
        Ok(session)
    }
}

fn seed_json(seed: Option<&[u8]>) -> Json {
    seed.map_or(Json::from("game template"), |s| {
        to_hex(&sha256(s))[..16].to_owned().into()
    })
}

/// What pressing one start-page button led to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Effect {
    Scenario,
    Page(String),
    Unchanged,
    Quit,
    Stopped(Stop),
    /// No message wait and no settled page in time; says where the VM was.
    Timeout(String),
}

impl Effect {
    fn json(&self) -> Json {
        match self {
            Self::Scenario => "scenario".into(),
            Self::Page(digest) => format!("page {digest}").into(),
            Self::Unchanged => "unchanged".into(),
            Self::Quit => "quit".into(),
            Self::Stopped(stop) => format!("stopped: {}", stop.describe()).into(),
            Self::Timeout(at) => format!("timeout at {at}").into(),
        }
    }
}

fn enabled_buttons(page: &PageSignature, session: &Session<'_>) -> Vec<(usize, usize)> {
    crate::controls::enabled(session.startup())
        .into_iter()
        .filter(|(slot, _)| page.groups.iter().any(|g| g.slot == *slot))
        .collect()
}

/// Presses `button` on a fresh start page and classifies the result.
fn try_button(
    runner: &Runner<'_>,
    seed: Option<&[u8]>,
    button: (usize, usize),
) -> Result<Effect, String> {
    let mut session = runner.session("start-button", seed)?;
    let start = match drive_to_start(&mut session, &mut StartLog::default()) {
        Ok(page) => page,
        Err(stop) => return Ok(Effect::Stopped(stop)),
    };
    session.act(Action::Press {
        group: button.0,
        button: button.1,
    })?;
    let mut settle = Settle::new(STABLE_FRAMES);
    let mut waited = 0;
    while waited < ENTRY_FRAMES {
        let observation = match session.frame() {
            Ok(o) => o,
            Err(Stop::Quit) => return Ok(Effect::Quit),
            Err(stop) => return Ok(Effect::Stopped(stop)),
        };
        if !session.startup().movies().has_player() {
            waited += 1;
        }
        if observation.waiting_for_advance() {
            return Ok(Effect::Scenario);
        }
        if session.busy() {
            continue;
        }
        if let Some(page) = settle.feed(&observation) {
            return Ok(if *page == start {
                Effect::Unchanged
            } else {
                Effect::Page(page.digest())
            });
        }
    }
    let o = crate::observe::Observation::of(session.startup(), session.yields());
    let movie = session.startup().movies().has_player();
    Ok(Effect::Timeout(format!(
        "{} / 0x{:x}, pending {}, transition {}, movie {movie}, groups {}",
        o.script.escape_ascii(),
        o.pc,
        o.pending.map_or("none".into(), |c| format!(
            "0x{:04x}",
            0x2000 + u32::from(c)
        )),
        o.transition,
        o.page.groups.len()
    )))
}

/// The start page and the buttons that enter the scenario.
struct Survey {
    start: PageSignature,
    entries: Vec<(usize, usize)>,
    /// The first gate stop behind a start-page button, if no button entered the scenario.
    blocked: Option<Blocked>,
    details: Json,
}

/// Presses every start-page button, each on a fresh start, and keeps those that lead to a
/// message wait. Buttons unlocked by earlier play often start further scenarios.
fn survey(runner: &Runner<'_>, seed: Option<&[u8]>) -> Result<Survey, Stop> {
    let mut session = runner.session("start-survey", seed).map_err(Stop::Error)?;
    let start = drive_to_start(&mut session, &mut StartLog::default())?;
    let buttons = enabled_buttons(&start, &session);
    drop(session);
    let (mut results, mut entries, mut blocked) = (Vec::new(), Vec::new(), None);
    for button in buttons {
        let effect = try_button(runner, seed, button).map_err(Stop::Error)?;
        if let Effect::Stopped(Stop::Blocked(b)) = &effect {
            blocked.get_or_insert_with(|| b.clone());
        }
        results.push(Json::obj([
            ("group", Json::from(button.0)),
            ("button", button.1.into()),
            ("effect", effect.json()),
        ]));
        if effect == Effect::Scenario {
            entries.push(button);
        }
    }
    let mut details = Json::obj([
        ("start_page", start.json()),
        ("start_buttons", Json::Arr(results)),
    ]);
    if let Some(manifest) = runner.manifest
        && let Some(entry) = manifest.entry()
    {
        if !entries.contains(&entry) {
            manifest.disagree(format!(
                "entry {}:{} was not recognised as a scenario entry",
                entry.0, entry.1
            ));
        }
        entries = vec![entry];
    }
    details.set("entries", Json::arr(entries.iter().map(|e| entry_json(*e))));
    if !entries.is_empty() {
        blocked = None;
    }
    Ok(Survey {
        start,
        entries,
        blocked,
        details,
    })
}

fn entry_json(entry: (usize, usize)) -> Json {
    Json::obj([("group", Json::from(entry.0)), ("button", entry.1.into())])
}

/// One answered choice of a route prefix, located by where the choice appeared.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pick {
    script: String,
    pc: usize,
    button: usize,
}

#[derive(Debug, Clone)]
struct ChoicePoint {
    script: String,
    pc: usize,
    key: String,
    slot: usize,
    buttons: usize,
    enabled: Vec<usize>,
    picked: usize,
    texts: Vec<String>,
    label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum End {
    /// The start page's script showed a settled page again.
    Start,
    /// A choice point already expanded by route `n` (same script, PC and variables).
    Merged(usize),
    Stopped(Stop),
}

#[derive(Debug)]
struct Route {
    entry: (usize, usize),
    picks: Vec<Pick>,
    choices: Vec<ChoicePoint>,
    end: End,
    /// Depth at which the replayed prefix no longer matched; later choices were new.
    diverged: Option<usize>,
    steps: u64,
    yields: u64,
    advances: u64,
    nudges: u64,
    /// Prefixes discovered by this route, still to run.
    branches: Vec<Branch>,
    /// Depth of the choice this route forked at, when it started from a checkpoint.
    forked_from: Option<usize>,
    /// Checkpoint load error when a forked branch had to fall back to fresh replay.
    fork_load_failure: Option<ForkLoadFailure>,
    events: Vec<Json>,
    end_page: Option<PageSignature>,
}

fn path_text(picks: &[Pick]) -> String {
    picks
        .iter()
        .map(|p| p.button.to_string())
        .collect::<Vec<_>>()
        .join(".")
}

impl Route {
    fn json(&self) -> Json {
        let end = match &self.end {
            End::Start => Json::from("start"),
            End::Merged(n) => format!("merged with route {n}").into(),
            End::Stopped(stop) => stop.describe().into(),
        };
        Json::obj([
            ("entry", entry_json(self.entry)),
            ("path", Json::from(path_text(&self.picks))),
            ("end", end),
            (
                "end_page",
                self.end_page
                    .as_ref()
                    .map_or(Json::Null, PageSignature::json),
            ),
            ("diverged_at", self.diverged.into()),
            ("forked_from", self.forked_from.into()),
            (
                "fork_load_error",
                self.fork_load_failure
                    .as_ref()
                    .map(|f| f.error.as_str())
                    .into(),
            ),
            ("steps", self.steps.into()),
            ("yields", self.yields.into()),
            ("advances", self.advances.into()),
            ("nudges", self.nudges.into()),
            (
                "choices",
                Json::arr(self.choices.iter().map(|c| {
                    Json::obj([
                        ("script", Json::from(c.script.as_str())),
                        ("pc", Json::hex(c.pc as u64)),
                        ("group", c.slot.into()),
                        ("buttons", c.buttons.into()),
                        ("enabled", Json::arr(c.enabled.iter().map(|&i| i.into()))),
                        ("picked", c.picked.into()),
                        ("key", c.key.as_str().into()),
                        (
                            "texts",
                            Json::arr(c.texts.iter().map(|t| Json::from(t.as_str()))),
                        ),
                        ("label", c.label.clone().into()),
                    ])
                })),
            ),
        ])
    }
}

/// Every choice point and enabled button seen so far in this probe run, by location.
#[derive(Debug, Default)]
struct Seen {
    points: BTreeMap<(String, usize), BTreeSet<usize>>,
    end_pages: BTreeSet<String>,
    start_pages: BTreeSet<String>,
}

/// What one tree exploration added to `Seen`.
#[derive(Debug, Default, Clone, Copy)]
struct Discoveries {
    points: usize,
    buttons: usize,
    end_pages: usize,
    start_pages: usize,
}

impl Discoveries {
    fn any(self) -> bool {
        self.points + self.buttons + self.end_pages + self.start_pages > 0
    }
    fn json(self) -> Json {
        Json::obj([
            ("choice_points", Json::from(self.points)),
            ("buttons", self.buttons.into()),
            ("end_pages", self.end_pages.into()),
            ("start_pages", self.start_pages.into()),
        ])
    }
}

impl Seen {
    fn choice(&mut self, script: &str, pc: usize, enabled: &[usize], found: &mut Discoveries) {
        let entry = self.points.entry((script.to_owned(), pc));
        if let std::collections::btree_map::Entry::Vacant(_) = entry {
            found.points += 1;
        }
        let set = entry.or_default();
        for &button in enabled {
            if set.insert(button) {
                found.buttons += 1;
            }
        }
    }
}

/// Per-tree state shared by its routes.
struct TreeState<'s> {
    known: BTreeMap<String, usize>,
    seen: &'s mut Seen,
    found: Discoveries,
}

#[derive(Debug, PartialEq)]
struct ForkFallback {
    error: String,
    event: Option<Json>,
}

enum ForkStartError<S> {
    LoadFailed(ForkFallback),
    Stopped(S),
}

fn start_branch_with_fallback<T, S>(
    has_fork: bool,
    try_fork: impl FnOnce() -> Result<T, ForkStartError<S>>,
    start_fresh: impl FnOnce() -> Result<T, S>,
) -> (Result<T, S>, Option<ForkFallback>) {
    if !has_fork {
        return (start_fresh(), None);
    }
    match try_fork() {
        Ok(started) => (Ok(started), None),
        Err(ForkStartError::LoadFailed(fallback)) => (start_fresh(), Some(fallback)),
        Err(ForkStartError::Stopped(stop)) => (Err(stop), None),
    }
}

/// Writes a fork checkpoint at a new choice point; `None` when forking is off or the
/// engine has no snapshot to save yet.
fn make_fork(
    session: &mut Session<'_>,
    depth: usize,
    ambient: &HashSet<(usize, [u8; 32])>,
) -> Option<Arc<Fork>> {
    if !session.fork_saves() || !session.save_slot(FORK_SLOT).ok()? {
        return None;
    }
    let slot = fs::read(session.user_dir().join(fork_file())).ok()?;
    let system = fs::read(session.user_dir().join(session.system_save_name())).ok();
    session.note("fork-saved", Json::obj([("depth", Json::from(depth))]));
    Some(Arc::new(Fork {
        slot,
        system,
        ambient: ambient.clone(),
        depth,
    }))
}

fn explore_scenario(
    session: &mut Session<'_>,
    scenario: &mut Scenario,
    branch: &Branch,
    tree: &mut TreeState<'_>,
    index: usize,
    route: &mut Route,
) -> Result<End, Stop> {
    let prefix = branch.picks.as_slice();
    // After a checkpoint load, the first choice may lie before the forking one.
    let mut aligned = route.forked_from.is_none();
    let end = loop {
        let choice = match scenario.next(session)? {
            Event::Wait(_) => {
                scenario.advance(session)?;
                continue;
            }
            Event::End(page) => {
                route.end_page = Some(page);
                break End::Start;
            }
            Event::Choice(choice) => choice,
        };
        let o = &choice.observation;
        let script = o.script.escape_ascii().to_string();
        let key = variables_digest(session.startup());
        if !aligned {
            aligned = true;
            let last = route
                .forked_from
                .unwrap_or(0)
                .min(prefix.len().saturating_sub(1));
            match prefix[..=last]
                .iter()
                .rposition(|p| p.script == script && p.pc == o.pc)
            {
                Some(at) => route.picks = prefix[..at].to_vec(),
                None => {
                    route.diverged = Some(0);
                    session.note("fork-misaligned", Json::Null);
                }
            }
        }
        let depth = route.picks.len();
        tree.seen
            .choice(&script, o.pc, &choice.enabled, &mut tree.found);
        // Replay the prefix while it matches where choices appear. A choice at another
        // location, or a recorded button that is no longer enabled, ends the replay and the
        // route continues as new exploration.
        let replay = if route.diverged.is_none() {
            prefix.get(depth).and_then(|want| {
                let matches = want.script == script && want.pc == o.pc;
                (matches && choice.enabled.contains(&want.button)).then_some(want.button)
            })
        } else {
            None
        };
        if replay.is_none() && route.diverged.is_none() && depth < prefix.len() {
            route.diverged = Some(depth);
            session.note("replay-diverged", Json::obj([("depth", Json::from(depth))]));
        }
        let picked = match replay {
            Some(button) => button,
            None => {
                if let Some(&first) = tree.known.get(&key) {
                    break End::Merged(first);
                }
                tree.known.insert(key.clone(), index);
                let fork = if choice.enabled.len() > 1 {
                    make_fork(session, depth, scenario.ambient())
                } else {
                    None
                };
                for &alternative in choice.enabled.iter().skip(1) {
                    let mut picks = route.picks.clone();
                    picks.push(Pick {
                        script: script.clone(),
                        pc: o.pc,
                        button: alternative,
                    });
                    route.branches.push(Branch {
                        picks,
                        fork: fork.clone(),
                    });
                }
                choice.enabled[0]
            }
        };
        session.note(
            "choice",
            Json::obj([
                ("depth", Json::from(depth)),
                ("group", choice.shape.slot.into()),
                ("buttons", choice.buttons.into()),
                ("picked", picked.into()),
            ]),
        );
        route.picks.push(Pick {
            script: script.clone(),
            pc: o.pc,
            button: picked,
        });
        let label = session
            .manifest()
            .and_then(|m| m.choice_label(&script, o.pc));
        route.choices.push(ChoicePoint {
            script,
            pc: o.pc,
            key,
            slot: choice.shape.slot,
            buttons: choice.buttons,
            enabled: choice.enabled.clone(),
            picked,
            texts: choice.texts.clone(),
            label,
        });
        scenario.answer(session, &choice, picked)?;
    };
    route.advances = scenario.advances;
    route.nudges = scenario.nudges;
    Ok(end)
}

/// One explored choice tree.
struct Tree {
    routes: Vec<Route>,
    unexplored: Vec<Branch>,
    choice_points: usize,
    found: Discoveries,
    /// The system save after the last route, when routes carry it forward.
    final_seed: Option<Vec<u8>>,
    events: Vec<Json>,
}

/// Explores the tree depth-first from `seed`. With `carry`, each route starts from the
/// system save the previous route left, as one player playing the routes in order.
fn explore_tree(
    runner: &Runner<'_>,
    entry: (usize, usize),
    seed: Option<Vec<u8>>,
    carry: bool,
    seen: &mut Seen,
    coverage: &mut Coverage,
) -> Result<Tree, String> {
    let mut state = TreeState {
        known: BTreeMap::new(),
        seen,
        found: Discoveries::default(),
    };
    let mut current = seed;
    let mut frontier = vec![Branch {
        picks: Vec::new(),
        fork: None,
    }];
    let (mut routes, mut events) = (Vec::<Route>::new(), Vec::new());
    while let Some(branch) = frontier.pop() {
        if routes.len() >= runner.options.max_routes {
            frontier.push(branch);
            break;
        }
        let mut route = Route {
            entry,
            picks: Vec::new(),
            choices: Vec::new(),
            end: End::Start,
            diverged: None,
            steps: 0,
            yields: 0,
            advances: 0,
            nudges: 0,
            branches: Vec::new(),
            forked_from: None,
            fork_load_failure: None,
            events: Vec::new(),
            end_page: None,
        };
        enum StartFailure<'t> {
            Io(String),
            Stopped(Box<Session<'t>>, Stop),
        }
        let start_fresh = || -> Result<(Session<'_>, Scenario, Option<usize>), StartFailure<'_>> {
            let mut session = runner
                .session("route", current.as_deref())
                .map_err(StartFailure::Io)?;
            session.record_coverage();
            let skip = session.route_skip();
            match Scenario::begin(&mut session, entry, skip) {
                Ok(scenario) => Ok((session, scenario, None)),
                Err(stop) => Err(StartFailure::Stopped(Box::new(session), stop)),
            }
        };
        let try_fork = || -> Result<
            (Session<'_>, Scenario, Option<usize>),
            ForkStartError<StartFailure<'_>>,
        > {
            let fork = branch.fork.as_ref().expect("fork present");
            // Carried rounds keep the newest system save; fresh trees use the one the
            // checkpoint was written with.
            let system = if carry {
                current.as_deref()
            } else {
                fork.system.as_deref()
            };
            let name = fork_file();
            let mut files = vec![(name.as_str(), fork.slot.as_slice())];
            if let Some(system) = system {
                files.push((runner.target.system_save_name(), system));
            }
            let mut session = runner
                .session_with("route-fork", &files)
                .map_err(|e| ForkStartError::Stopped(StartFailure::Io(e)))?;
            session.record_coverage();
            let start = match drive_to_start(&mut session, &mut StartLog::default()) {
                Ok(start) => start,
                Err(stop) => {
                    return Err(ForkStartError::Stopped(StartFailure::Stopped(
                        Box::new(session),
                        stop,
                    )));
                }
            };
            if let Err(error) = session.load_slot(FORK_SLOT) {
                session.note(
                    "fork-load-failed",
                    Json::obj([
                        ("depth", Json::from(fork.depth)),
                        ("error", Json::from(error.as_str())),
                    ]),
                );
                let event = session.take_events().pop();
                return Err(ForkStartError::LoadFailed(ForkFallback { error, event }));
            }
            let skip = session.route_skip();
            let mut scenario = Scenario::resume(&mut session, start, skip);
            scenario.extend_ambient(&fork.ambient);
            Ok((session, scenario, Some(fork.depth)))
        };
        let (started, fallback) =
            start_branch_with_fallback(branch.fork.is_some(), try_fork, start_fresh);
        if let Some(fallback) = fallback {
            let depth = branch.fork.as_ref().map_or(0, |f| f.depth);
            route.fork_load_failure = Some(ForkLoadFailure {
                depth,
                error: fallback.error,
            });
            if let Some(event) = fallback.event {
                route.events.push(event);
            }
        }
        let mut session = match started {
            Ok((mut session, mut scenario, forked_from)) => {
                route.forked_from = forked_from;
                route.end = match explore_scenario(
                    &mut session,
                    &mut scenario,
                    &branch,
                    &mut state,
                    routes.len(),
                    &mut route,
                ) {
                    Ok(end) => end,
                    Err(stop) => End::Stopped(stop),
                };
                session
            }
            Err(StartFailure::Io(e)) => return Err(e),
            Err(StartFailure::Stopped(session, stop)) => {
                route.end = End::Stopped(stop);
                *session
            }
        };
        route.steps = session.startup().steps();
        route.yields = session.yields();
        if let Some(c) = session.take_coverage() {
            coverage.merge(c);
        }
        route.events.extend(session.take_events());
        let user = session.user_dir().to_path_buf();
        drop(session);
        if carry && let Ok(saved) = fs::read(user.join(runner.target.system_save_name())) {
            current = Some(saved);
        }
        if let Some(page) = &route.end_page
            && state.seen.end_pages.insert(page.digest())
        {
            state.found.end_pages += 1;
        }
        for mut event in std::mem::take(&mut route.events) {
            event.set("route", routes.len().into());
            events.push(event);
        }
        events.push(Json::obj([
            ("kind", Json::from("route")),
            ("index", routes.len().into()),
            ("route", route.json()),
        ]));
        // Depth-first: the last discovered branch runs next.
        frontier.extend(route.branches.iter().rev().cloned());
        routes.push(route);
    }
    Ok(Tree {
        routes,
        unexplored: frontier,
        choice_points: state.known.len(),
        found: state.found,
        final_seed: if carry { current } else { None },
        events,
    })
}

/// Explores one tree per scenario entry and joins them. With `carry`, the system save also
/// flows from one entry's routes into the next.
fn explore_entries(
    runner: &Runner<'_>,
    entries: &[(usize, usize)],
    seed: Option<Vec<u8>>,
    carry: bool,
    seen: &mut Seen,
    coverage: &mut Coverage,
) -> Result<Tree, String> {
    let mut joined = Tree {
        routes: Vec::new(),
        unexplored: Vec::new(),
        choice_points: 0,
        found: Discoveries::default(),
        final_seed: seed.clone(),
        events: Vec::new(),
    };
    for &entry in entries {
        let start_seed = if carry {
            joined.final_seed.clone()
        } else {
            seed.clone()
        };
        let tree = explore_tree(runner, entry, start_seed, carry, seen, coverage)?;
        let offset = joined.routes.len();
        for mut event in tree.events {
            if let Json::Obj(fields) = &mut event
                && let Some((_, Json::Int(index))) = fields
                    .iter_mut()
                    .find(|(k, _)| k == "route" || k == "index")
            {
                *index += offset as i64;
            }
            event.set("entry", entry_json(entry));
            joined.events.push(event);
        }
        joined.routes.extend(tree.routes);
        joined.unexplored.extend(tree.unexplored);
        joined.choice_points += tree.choice_points;
        joined.found.points += tree.found.points;
        joined.found.buttons += tree.found.buttons;
        joined.found.end_pages += tree.found.end_pages;
        if carry {
            joined.final_seed = tree.final_seed;
        }
    }
    if !carry {
        joined.final_seed = None;
    }
    Ok(joined)
}

impl Tree {
    /// The worst route result: a gate stop, then any other stop.
    fn stop(&self) -> Option<Outcome> {
        let stopped = || {
            self.routes.iter().filter_map(|r| match &r.end {
                End::Stopped(stop) => Some(stop),
                _ => None,
            })
        };
        stopped()
            .find_map(|s| match s {
                Stop::Blocked(b) => Some(Outcome::Blocked(b.clone())),
                _ => None,
            })
            .or_else(|| stopped().next().map(|s| Outcome::Fail(s.describe())))
    }
    fn details(&self, into: &mut Json) {
        into.set("routes_run", self.routes.len().into());
        into.set("choice_points", self.choice_points.into());
        into.set(
            "returned_to_start",
            self.routes
                .iter()
                .filter(|r| r.end == End::Start)
                .count()
                .into(),
        );
        into.set(
            "unexplored",
            Json::arr(
                self.unexplored
                    .iter()
                    .map(|b| Json::from(path_text(&b.picks))),
            ),
        );
        into.set(
            "fork_load_failures",
            Json::arr(self.routes.iter().enumerate().filter_map(|(index, r)| {
                r.fork_load_failure.as_ref().map(|f| {
                    Json::obj([
                        ("route", Json::from(index)),
                        ("depth", Json::from(f.depth)),
                        ("path", Json::from(path_text(&r.picks))),
                        ("error", Json::from(f.error.as_str())),
                    ])
                })
            })),
        );
        into.set("routes", Json::arr(self.routes.iter().map(Route::json)));
    }
}

pub struct RouteRun {
    pub result: CheckResult,
    pub events: Vec<Json>,
}

const TREE_TITLE: &str = "choice tree explored by replay to the start page";
const ROUNDS_TITLE: &str = "unlock rounds carrying the system save converge";

/// The first start-page button that enters the scenario, pressing buttons in order until
/// one does. Cheaper than a full survey for checks that only need one way in.
pub fn scenario_entry(runner: &Runner<'_>, seed: Option<&[u8]>) -> Result<(usize, usize), Outcome> {
    if seed.is_none() {
        return runner
            .entry_cache
            .get_or_init(|| discover_scenario_entry(runner, None))
            .clone();
    }
    discover_scenario_entry(runner, seed)
}

fn discover_scenario_entry(
    runner: &Runner<'_>,
    seed: Option<&[u8]>,
) -> Result<(usize, usize), Outcome> {
    if let Some(entry) = runner.manifest.and_then(|m| m.entry()) {
        return Ok(entry);
    }
    let fail = |stop: Stop| match stop {
        Stop::Blocked(b) => Outcome::Blocked(b),
        other => Outcome::Fail(other.describe()),
    };
    let mut session = runner
        .session("entry-survey", seed)
        .map_err(Outcome::Fail)?;
    let start = drive_to_start(&mut session, &mut StartLog::default()).map_err(fail)?;
    let buttons = enabled_buttons(&start, &session);
    drop(session);
    let mut blocked = None;
    for button in buttons {
        match try_button(runner, seed, button).map_err(Outcome::Fail)? {
            Effect::Scenario => return Ok(button),
            Effect::Stopped(Stop::Blocked(b)) => {
                blocked.get_or_insert(b);
            }
            _ => {}
        }
    }
    Err(blocked.map_or(
        Outcome::Fail("no start-page button leads to a message wait".into()),
        Outcome::Blocked,
    ))
}

fn survey_failure(id: &'static str, title: &'static str, survey: &Survey) -> CheckResult {
    let outcome = match &survey.blocked {
        // A gate stop behind a start-page button hides whether it enters the scenario.
        Some(blocked) => Outcome::Blocked(blocked.clone()),
        None => Outcome::Fail("no start-page button leads to a message wait".into()),
    };
    CheckResult::new(id, title, outcome).with(survey.details.clone())
}

fn stop_result(id: &'static str, title: &'static str, stop: Stop) -> CheckResult {
    let outcome = match stop {
        Stop::Blocked(b) => Outcome::Blocked(b),
        other => Outcome::Fail(other.describe()),
    };
    CheckResult::new(id, title, outcome)
}

/// Surveys the start page, enters the scenario and explores the choice tree depth-first,
/// every route from the game's own system save.
pub fn explore_routes(runner: &Runner<'_>, coverage: &mut Coverage) -> RouteRun {
    let survey = match survey(runner, None) {
        Ok(survey) => survey,
        Err(stop) => {
            return RouteRun {
                result: stop_result("R2", TREE_TITLE, stop),
                events: Vec::new(),
            };
        }
    };
    if survey.entries.is_empty() {
        return RouteRun {
            result: survey_failure("R2", TREE_TITLE, &survey),
            events: Vec::new(),
        };
    }
    let mut seen = Seen::default();
    let tree = match explore_entries(runner, &survey.entries, None, false, &mut seen, coverage) {
        Ok(tree) => tree,
        Err(e) => {
            return RouteRun {
                result: CheckResult::new("R2", TREE_TITLE, Outcome::Fail(e)),
                events: Vec::new(),
            };
        }
    };
    let outcome = tree.stop().unwrap_or_else(|| {
        if tree.unexplored.is_empty() {
            Outcome::Pass(Level::L0)
        } else {
            Outcome::Inconclusive(format!(
                "route budget reached with {} prefixes unexplored",
                tree.unexplored.len()
            ))
        }
    });
    let mut details = survey.details;
    tree.details(&mut details);
    RouteRun {
        result: CheckResult::new("R2", TREE_TITLE, outcome).with(details),
        events: tree.events,
    }
}

/// Explores the tree in rounds, each route carrying the system save forward and each
/// round starting from the save the previous round ended with. Converges when a round
/// after the first adds no choice point, enabled button, end page or start page.
pub fn unlock_rounds(runner: &Runner<'_>, coverage: &mut Coverage) -> RouteRun {
    let mut seen = Seen::default();
    let mut seed: Option<Vec<u8>> = None;
    let mut rounds = Vec::new();
    let mut events = Vec::new();
    let mut outcome = None;
    // A stopped route is reported, but the other routes may still unlock content, so the
    // rounds go on and the stop becomes the result once they end.
    let mut first_stop = None;
    for round in 1..=runner.options.max_rounds {
        let survey = match survey(runner, seed.as_deref()) {
            Ok(survey) => survey,
            Err(stop) => {
                outcome = Some(stop_result("R4", ROUNDS_TITLE, stop).outcome);
                break;
            }
        };
        let mut found = Discoveries::default();
        if seen.start_pages.insert(survey.start.digest()) {
            found.start_pages += 1;
        }
        if survey.entries.is_empty() {
            outcome = Some(survey_failure("R4", ROUNDS_TITLE, &survey).outcome);
            rounds.push(survey.details);
            break;
        }
        let mut tree = match explore_entries(
            runner,
            &survey.entries,
            seed.clone(),
            true,
            &mut seen,
            coverage,
        ) {
            Ok(tree) => tree,
            Err(e) => {
                outcome = Some(Outcome::Fail(e));
                break;
            }
        };
        found.points += tree.found.points;
        found.buttons += tree.found.buttons;
        found.end_pages += tree.found.end_pages;
        let mut details = survey.details;
        details.set("round", round.into());
        details.set("seed", seed_json(seed.as_deref()));
        details.set("discovered", found.json());
        tree.details(&mut details);
        rounds.push(details);
        for mut event in std::mem::take(&mut tree.events) {
            event.set("round", round.into());
            events.push(event);
        }
        if first_stop.is_none() {
            first_stop = tree.stop();
        }
        if !tree.unexplored.is_empty() {
            outcome = Some(Outcome::Inconclusive(format!(
                "round {round} reached the route budget with {} prefixes unexplored",
                tree.unexplored.len()
            )));
            break;
        }
        if round > 1 && !found.any() {
            outcome = Some(Outcome::Pass(Level::L1));
            break;
        }
        seed = tree.final_seed;
    }
    let converged = matches!(outcome, Some(Outcome::Pass(_)));
    let outcome = match (outcome, first_stop) {
        // Convergence or the route budget still yields to a route that stopped.
        (Some(Outcome::Pass(_)) | Some(Outcome::Inconclusive(_)) | None, Some(stop)) => stop,
        (Some(outcome), _) => outcome,
        (None, None) => Outcome::Inconclusive(format!(
            "still discovering after {} rounds",
            runner.options.max_rounds
        )),
    };
    let details = Json::obj([
        ("converged", Json::from(converged)),
        ("rounds", Json::Arr(rounds)),
        (
            "choice_points_seen",
            Json::arr(seen.points.iter().map(|((script, pc), buttons)| {
                Json::obj([
                    ("script", Json::from(script.as_str())),
                    ("pc", Json::hex(*pc as u64)),
                    ("enabled", Json::arr(buttons.iter().map(|&b| b.into()))),
                ])
            })),
        ),
    ]);
    RouteRun {
        result: CheckResult::new("R4", ROUNDS_TITLE, outcome).with(details),
        events,
    }
}

const COVERAGE_TITLE: &str = "executed addresses against statically decoded instructions";

/// Joins the addresses executed during route exploration with the statically decoded
/// instruction starts and writes `coverage.tsv`.
pub fn coverage_result(
    inventory: &ScriptInventory,
    coverage: &Coverage,
    out: &Path,
) -> CheckResult {
    let mut rows = Vec::new();
    let (mut total, mut served) = (0usize, 0usize);
    let mut unmatched = Vec::new();
    for name in coverage.script_names() {
        let label = name.escape_ascii().to_string();
        if !inventory.instruction_starts.contains_key(&label) {
            unmatched.push(label);
        }
    }
    for (name, starts) in &inventory.instruction_starts {
        let hits = starts
            .iter()
            .filter(|&&pc| coverage.contains(name.as_bytes(), pc))
            .count();
        total += starts.len();
        served += hits;
        rows.push((name.clone(), starts.len(), hits));
    }
    let mut tsv = String::from("script\tinstructions\texecuted\n");
    for (name, count, hits) in &rows {
        tsv.push_str(&format!("{name}\t{count}\t{hits}\n"));
    }
    let written = fs::File::create_new(out.join("coverage.tsv"))
        .and_then(|mut f| f.write_all(tsv.as_bytes()));
    let outcome = match written {
        Err(e) => Outcome::Fail(format!("coverage.tsv: {e}")),
        Ok(()) if coverage.is_empty() => {
            Outcome::Inconclusive("no executed address was recorded".into())
        }
        Ok(()) => Outcome::Pass(Level::L0),
    };
    let per_mille = (served * 1000).checked_div(total).unwrap_or(0);
    CheckResult::new("R3", COVERAGE_TITLE, outcome).with(Json::obj([
        ("instructions", Json::from(total)),
        ("executed", served.into()),
        ("per_mille", per_mille.into()),
        (
            "scripts_touched",
            rows.iter().filter(|r| r.2 > 0).count().into(),
        ),
        ("scripts", rows.len().into()),
        (
            "unmatched_scripts",
            Json::arr(unmatched.into_iter().map(Json::from)),
        ),
        ("table", "coverage.tsv".into()),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seen_counts_new_points_and_newly_enabled_buttons_only() {
        let mut seen = Seen::default();
        let mut first = Discoveries::default();
        seen.choice("a", 0x10, &[0], &mut first);
        seen.choice("b", 0x10, &[0, 1], &mut first);
        assert_eq!((first.points, first.buttons), (2, 3));
        // Revisiting finds nothing; an unlocked second button is one discovery.
        let mut again = Discoveries::default();
        seen.choice("a", 0x10, &[0], &mut again);
        seen.choice("b", 0x10, &[1, 0], &mut again);
        assert!(!again.any());
        seen.choice("a", 0x10, &[0, 1], &mut again);
        assert_eq!((again.points, again.buttons), (0, 1));
        assert!(again.any());
    }

    #[test]
    fn path_text_lists_buttons_in_order() {
        let pick = |button| Pick {
            script: "s".into(),
            pc: 0,
            button,
        };
        assert_eq!(path_text(&[pick(1), pick(0), pick(2)]), "1.0.2");
        assert_eq!(path_text(&[]), "");
    }

    #[test]
    fn job_budget_enforces_max_jobs_and_reclaims_permits() {
        let budget = JobBudget::new(4);
        assert_eq!(budget.active.load(Ordering::Acquire), 1);

        // Caller holds 1 slot, so at most 3 extra slots are available.
        let extra = budget.claim_extra(10);
        assert_eq!(extra.len(), 3);
        assert_eq!(budget.active.load(Ordering::Acquire), 4);
        assert!(budget.claim_extra(1).is_empty());

        // Dropping 2 permits immediately frees 2 slots for nested workers.
        let mut extra = extra;
        extra.truncate(1);
        assert_eq!(budget.active.load(Ordering::Acquire), 2);
        let nested = budget.claim_extra(5);
        assert_eq!(nested.len(), 2);
        assert_eq!(budget.active.load(Ordering::Acquire), 4);
        drop(nested);
        drop(extra);
        assert_eq!(budget.active.load(Ordering::Acquire), 1);

        // Parking the caller lets top-level dispatch claim all 4 slots, then restores 1 on exit.
        {
            let parked = budget.park_caller();
            assert_eq!(budget.active.load(Ordering::Acquire), 0);
            let top = budget.claim_extra(8);
            assert_eq!(top.len(), 4);
            assert!(budget.claim_extra(1).is_empty());
            drop(top);
            assert_eq!(budget.active.load(Ordering::Acquire), 0);
            drop(parked);
        }
        assert_eq!(budget.active.load(Ordering::Acquire), 1);

        // Budget of 0 or 1 never grants extra workers while caller is active.
        assert!(JobBudget::new(0).claim_extra(4).is_empty());
        assert!(JobBudget::new(1).claim_extra(4).is_empty());
    }

    #[test]
    fn fork_load_failure_falls_back_to_fresh_replay_and_reports_separately() {
        let mut fresh_runs = 0;
        let (started, fallback) = start_branch_with_fallback(
            true,
            || -> Result<&str, ForkStartError<&str>> {
                Err(ForkStartError::LoadFailed(ForkFallback {
                    error: "common script names differ".into(),
                    event: Some(Json::from("fork-load-failed")),
                }))
            },
            || {
                fresh_runs += 1;
                Ok("replayed")
            },
        );
        assert_eq!(fresh_runs, 1);
        assert_eq!(started, Ok("replayed"));
        let fallback = fallback.expect("fallback error recorded");
        assert_eq!(fallback.error, "common script names differ");
        assert_eq!(fallback.event, Some(Json::from("fork-load-failed")));

        // Even when the fresh replay itself stops, the checkpoint failure is still retained.
        let (stopped, fallback) = start_branch_with_fallback(
            true,
            || -> Result<&str, ForkStartError<&str>> {
                Err(ForkStartError::LoadFailed(ForkFallback {
                    error: "checkpoint error".into(),
                    event: None,
                }))
            },
            || Err("replay-stop"),
        );
        assert_eq!(stopped, Err("replay-stop"));
        assert_eq!(fallback.unwrap().error, "checkpoint error");

        // A genuine title-page stop during fork startup must not fall back silently.
        let mut fresh_called = false;
        let (title_stop, fallback) = start_branch_with_fallback(
            true,
            || -> Result<&str, ForkStartError<&str>> { Err(ForkStartError::Stopped("title-stop")) },
            || {
                fresh_called = true;
                Ok("unexpected")
            },
        );
        assert!(!fresh_called);
        assert_eq!(title_stop, Err("title-stop"));
        assert!(fallback.is_none());

        // Tree::stop remains None when fallback replay reached Start, while details surface
        // the checkpoint failure separately.
        let route = Route {
            entry: (0, 0),
            picks: vec![Pick {
                script: "s.ps3".into(),
                pc: 0x10,
                button: 1,
            }],
            choices: Vec::new(),
            end: End::Start,
            diverged: None,
            steps: 100,
            yields: 10,
            advances: 1,
            nudges: 0,
            branches: Vec::new(),
            forked_from: None,
            fork_load_failure: Some(ForkLoadFailure {
                depth: 0,
                error: "common script names differ".into(),
            }),
            events: Vec::new(),
            end_page: None,
        };
        let tree = Tree {
            routes: vec![route],
            unexplored: Vec::new(),
            choice_points: 1,
            found: Discoveries::default(),
            final_seed: None,
            events: Vec::new(),
        };
        assert!(tree.stop().is_none());
        let mut details = Json::obj::<&str>([]);
        tree.details(&mut details);
        let serialized = details.to_string();
        assert!(serialized.contains("\"fork_load_failures\""));
        assert!(serialized.contains("\"fork_load_error\":\"common script names differ\""));
    }
}
