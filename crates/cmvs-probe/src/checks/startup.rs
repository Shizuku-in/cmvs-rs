//! Reaching the start page from a fresh start, and checking that the same input twice
//! gives the same run.
use crate::{
    json::Json,
    observe::{Observation, PageSignature, state_digest},
    report::{CheckResult, Level, Outcome},
    scenario::{StartLog, drive_to_start},
    session::{Options, Session, SharedCaches, Stop},
    target::{Target, cap},
};
use cmvs_core::{format::digest::to_hex, format::ps3::Script, runtime::load_start};
use std::{path::Path, sync::Arc};

pub const RUN_CAPABILITIES: [&str; 3] = [cap::PROFILE, cap::ARCHIVE, cap::KEY_CONFIG];
pub const CVNS_RUN_CAPABILITIES: [&str; 2] = [cap::PROFILE, cap::ARCHIVE];

pub fn run_capabilities(target: &Target) -> &'static [&'static str] {
    if target.is_cvns() {
        &CVNS_RUN_CAPABILITIES
    } else {
        &RUN_CAPABILITIES
    }
}

/// Result of driving one fresh session to its first stable interactive page.
pub struct StartRun {
    pub reached: Option<PageSignature>,
    pub stop: Option<Stop>,
    pub last: Option<Observation>,
    pub scripts: Vec<String>,
    pub yields: u64,
    pub steps: u64,
    pub advances: u64,
    pub nudges: u64,
    pub trace: [u8; 32],
    pub frames: Vec<[u8; 8]>,
    pub state: String,
    pub events: Vec<Json>,
}

pub fn load_script(target: &Target) -> Result<Arc<Script>, String> {
    let files = target.files.as_ref().ok_or("game files not found")?;
    load_start(&target.root, files)
        .map(Arc::new)
        .map_err(|e| e.to_string())
}

/// Drives a new session in a fresh user directory to the start page and records the run.
pub fn run_to_start(
    target: &Target,
    script: impl cmvs_core::vm::machine::IntoSharedScript,
    user: &Path,
    options: &Options,
    font: Option<&cmvs_font::font::FontRenderer>,
    manifest: Option<&crate::manifest::Manifest>,
) -> Result<StartRun, String> {
    run_to_start_with_caches(target, script, user, options, font, manifest, None)
}

/// Like [`run_to_start`], installing shared read-only archive and decoded-image caches.
pub fn run_to_start_with_caches(
    target: &Target,
    script: impl cmvs_core::vm::machine::IntoSharedScript,
    user: &Path,
    options: &Options,
    font: Option<&cmvs_font::font::FontRenderer>,
    manifest: Option<&crate::manifest::Manifest>,
    caches: Option<&SharedCaches>,
) -> Result<StartRun, String> {
    let mut session = Session::start_with_caches(target, script, user, options, font, caches)?;
    session.set_manifest(manifest);
    let mut log = StartLog::default();
    let (reached, stop) = match drive_to_start(&mut session, &mut log) {
        Ok(page) => (Some(page), None),
        Err(stop) => (None, Some(stop)),
    };
    let run = session.startup();
    Ok(StartRun {
        reached,
        stop,
        last: log.last,
        scripts: log.scripts,
        yields: session.yields(),
        steps: run.steps(),
        advances: log.advances,
        nudges: log.nudges,
        trace: session.trace_digest(),
        frames: session.frame_digests().to_vec(),
        state: state_digest(run),
        events: session.take_events(),
    })
}

impl StartRun {
    pub fn json(&self) -> Json {
        Json::obj([
            ("steps", Json::from(self.steps)),
            ("yields", self.yields.into()),
            ("advances", self.advances.into()),
            ("nudges", self.nudges.into()),
            (
                "start_page",
                self.reached
                    .as_ref()
                    .map_or(Json::Null, PageSignature::json),
            ),
            ("stop", self.stop.as_ref().map(|s| s.describe()).into()),
            (
                "last",
                self.last.as_ref().map_or(Json::Null, Observation::json),
            ),
            (
                "scripts",
                Json::arr(self.scripts.iter().map(|s| s.as_str().into())),
            ),
            ("trace_sha256", to_hex(&self.trace).into()),
            ("state_sha256", self.state.as_str().into()),
        ])
    }
    fn outcome(&self) -> Outcome {
        match (&self.reached, &self.stop) {
            (Some(_), _) => Outcome::Pass(Level::L0),
            (None, Some(Stop::Blocked(b))) => Outcome::Blocked(b.clone()),
            (None, Some(stop)) => Outcome::Fail(stop.describe()),
            (None, None) => Outcome::Fail("ended without a stable page".into()),
        }
    }
}

const R1_TITLE: &str = "fresh start reaches a stable interactive page";
const D1_TITLE: &str = "identical input reproduces the frame trace and final state";

pub fn start_page_result(run: &Result<StartRun, String>) -> CheckResult {
    match run {
        Ok(run) => CheckResult::new("R1", R1_TITLE, run.outcome()).with(run.json()),
        Err(e) => CheckResult::new("R1", R1_TITLE, Outcome::Fail(e.clone())),
    }
}

pub fn skipped(id: &'static str, why: String) -> CheckResult {
    let title = if id == "R1" { R1_TITLE } else { D1_TITLE };
    CheckResult::new(id, title, Outcome::Skipped(why))
}

/// Compares two runs of the same procedure. A run that stopped early is still compared:
/// a gate stop that reproduces exactly is still deterministic behaviour.
pub fn determinism_result(
    first: &Result<StartRun, String>,
    second: &Result<StartRun, String>,
) -> CheckResult {
    let (first, second) = match (first, second) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => {
            return CheckResult::new("D1", D1_TITLE, Outcome::Fail(e.clone()));
        }
    };
    let divergence = first
        .frames
        .iter()
        .zip(&second.frames)
        .position(|(a, b)| a != b)
        .or((first.frames.len() != second.frames.len())
            .then(|| first.frames.len().min(second.frames.len())));
    let same = divergence.is_none() && first.trace == second.trace && first.state == second.state;
    let outcome = if same && first.frames.is_empty() {
        // Equal digests over no frames compare almost nothing.
        Outcome::Inconclusive("no frame was observed before the run stopped".into())
    } else if same {
        Outcome::Pass(Level::L1)
    } else {
        Outcome::Fail(match divergence {
            Some(frame) => format!("frame traces diverge at frame {}", frame + 1),
            None => "final state digests differ".into(),
        })
    };
    CheckResult::new("D1", D1_TITLE, outcome).with(Json::obj([
        ("frames", Json::from(first.frames.len())),
        ("first_trace_sha256", to_hex(&first.trace).into()),
        ("second_trace_sha256", to_hex(&second.trace).into()),
        ("first_state_sha256", first.state.as_str().into()),
        ("second_state_sha256", second.state.as_str().into()),
    ]))
}
