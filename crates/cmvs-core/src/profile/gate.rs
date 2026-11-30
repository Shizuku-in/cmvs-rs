//! Checks each pending system command against the selected profile before any host runs it.
use super::{CommandStatus, EngineProfile, GameRecord, ProfileSelection, SelectionBasis};
use crate::vm::machine::Machine;
use std::{collections::BTreeSet, fmt, sync::Arc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateErrorKind {
    /// The build's switch has no such case.
    Absent,
    /// The build only returns 0x4000 here; that behaviour is not implemented.
    NoOp,
    /// Present, but its semantics are not yet established for this build.
    Unreviewed,
    /// A CVNS command without a reviewed translation; never run under CMVS numbering.
    Unmapped,
    /// Legacy shape evidence is incomplete and the selected policy blocks it.
    Presumed,
    /// 0x201d declares a different game than the matched record.
    GameIdMismatch { expected: u32, found: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateError {
    pub profile: String,
    pub base: Option<String>,
    pub script: String,
    pub pc: usize,
    /// The command as the script encodes it (for CVNS, before translation).
    pub command: u16,
    pub kind: GateErrorKind,
}

impl fmt::Display for GateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let site = format!(
            "system command 0x{:04x} at {} / 0x{:x}",
            0x2000 + self.command,
            self.script,
            self.pc
        );
        match self.kind {
            GateErrorKind::Absent => write!(
                f,
                "{site} does not exist in engine profile {}",
                self.profile
            ),
            GateErrorKind::NoOp => write!(
                f,
                "{site} is a no-op stub in engine profile {} (returns 0x4000 without effects); not implemented",
                self.profile
            ),
            GateErrorKind::Unreviewed => write!(
                f,
                "{site} is unreviewed for engine profile {} (base {}); unreviewed command blocked by policy",
                self.profile,
                self.base.as_deref().unwrap_or("-")
            ),
            GateErrorKind::Unmapped => write!(
                f,
                "{site} is a CVNS command with no reviewed mapping in engine profile {}; not implemented",
                self.profile
            ),
            GateErrorKind::Presumed => write!(
                f,
                "{site} has only legacy presumed evidence for engine profile {}; presumed command blocked by policy",
                self.profile
            ),
            GateErrorKind::GameIdMismatch { expected, found } => write!(
                f,
                "{site} declares game ID 0x{found:08x}, but profile {} recorded 0x{expected:08x}",
                self.profile
            ),
        }
    }
}

impl std::error::Error for GateError {}

const MAX_FAST_TABLE: usize = 4096;
const RECORDED_CONTRACTED: u8 = 1 << 0;
const RECORDED_PRESUMED: u8 = 1 << 1;
const RECORDED_ALLOWED: u8 = 1 << 2;

#[derive(Debug, Clone, Copy)]
struct FastGateEntry {
    status: CommandStatus,
    semantics: super::Semantics,
    /// Bitmask of `RECORDED_*` flags indicating whether `command` has already been
    /// inserted into `contracted`/`presumed`/`allowed`.
    recorded_mask: u8,
}

#[derive(Debug, Clone)]
pub struct CommandGate {
    profile: Arc<EngineProfile>,
    record: Option<GameRecord>,
    basis: SelectionBasis,
    evidence: Vec<String>,
    block_unreviewed: bool,
    block_presumed: bool,
    is_cvns: bool,
    fast_table: Box<[FastGateEntry]>,
    allowed: BTreeSet<u16>,
    presumed: BTreeSet<u16>,
    contracted: BTreeSet<u16>,
    counts: GateCounts,
}

/// Successful gate checks by semantic source. Wait retries count again; these are
/// dispatch attempts, not completed commands or address/branch coverage.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GateCounts {
    pub base: u64,
    pub inherited: u64,
    pub reviewed: u64,
    pub contract_equivalent: u64,
    pub presumed: u64,
    pub unreviewed: u64,
}

impl CommandGate {
    pub fn resolve(
        &mut self,
        vm: &Machine,
        pc: usize,
        command: u16,
    ) -> Result<super::ResolvedCommand, GateError> {
        self.resolve_fast(vm, pc, command).map_err(|e| *e)
    }

    /// Fast O(1) resolution with boxed cold errors (fits in registers on 64-bit targets).
    #[inline]
    pub(crate) fn resolve_fast(
        &mut self,
        vm: &Machine,
        pc: usize,
        command: u16,
    ) -> Result<super::ResolvedCommand, Box<GateError>> {
        if !self.is_cvns
            && command != 0x1d
            && let Some(entry) = self.fast_table.get_mut(command as usize)
        {
            match entry.status {
                CommandStatus::Base => {
                    self.counts.base += 1;
                    return Ok(super::ResolvedCommand {
                        semantics: entry.semantics,
                        first_unreviewed: None,
                    });
                }
                CommandStatus::Inherited => {
                    self.counts.inherited += 1;
                    return Ok(super::ResolvedCommand {
                        semantics: entry.semantics,
                        first_unreviewed: None,
                    });
                }
                CommandStatus::Reviewed => {
                    self.counts.reviewed += 1;
                    return Ok(super::ResolvedCommand {
                        semantics: entry.semantics,
                        first_unreviewed: None,
                    });
                }
                CommandStatus::ContractEquivalent => {
                    self.counts.contract_equivalent += 1;
                    if entry.recorded_mask & RECORDED_CONTRACTED == 0 {
                        entry.recorded_mask |= RECORDED_CONTRACTED;
                        self.contracted.insert(command);
                    }
                    return Ok(super::ResolvedCommand {
                        semantics: entry.semantics,
                        first_unreviewed: None,
                    });
                }
                CommandStatus::Presumed if !self.block_presumed => {
                    self.counts.presumed += 1;
                    if entry.recorded_mask & RECORDED_PRESUMED == 0 {
                        entry.recorded_mask |= RECORDED_PRESUMED;
                        self.presumed.insert(command);
                    }
                    return Ok(super::ResolvedCommand {
                        semantics: entry.semantics,
                        first_unreviewed: None,
                    });
                }
                CommandStatus::Unreviewed if !self.block_unreviewed => {
                    self.counts.unreviewed += 1;
                    let first_unreviewed = if entry.recorded_mask & RECORDED_ALLOWED == 0 {
                        entry.recorded_mask |= RECORDED_ALLOWED;
                        self.allowed.insert(command).then_some(command)
                    } else {
                        None
                    };
                    return Ok(super::ResolvedCommand {
                        semantics: entry.semantics,
                        first_unreviewed,
                    });
                }
                _ => {}
            }
        }
        self.resolve_slow(vm, pc, command)
    }

    #[cold]
    #[inline(never)]
    fn resolve_slow(
        &mut self,
        vm: &Machine,
        pc: usize,
        command: u16,
    ) -> Result<super::ResolvedCommand, Box<GateError>> {
        let first_unreviewed = self.check(vm, pc, command).map_err(Box::new)?;
        let semantics = self
            .fast_table
            .get(command as usize)
            .map_or_else(|| self.profile.semantics(command), |entry| entry.semantics);
        Ok(super::ResolvedCommand {
            semantics,
            first_unreviewed,
        })
    }

    pub fn new(selection: ProfileSelection<'_>) -> Self {
        let profile = Arc::new(selection.profile.clone());
        let is_cvns = profile.family == super::Family::Cvns;
        let max_variant = profile
            .variants()
            .iter()
            .map(|&(cmd, _)| cmd as usize + 1)
            .max()
            .unwrap_or(0);
        let len = profile
            .statuses()
            .len()
            .max(max_variant)
            .min(MAX_FAST_TABLE);
        let mut fast_table = Vec::with_capacity(len);
        for cmd in 0..len {
            let status = profile
                .statuses()
                .get(cmd)
                .copied()
                .unwrap_or(CommandStatus::Absent);
            fast_table.push(FastGateEntry {
                status,
                semantics: super::Semantics::Root,
                recorded_mask: 0,
            });
        }
        for &(cmd, variant) in profile.variants() {
            if let Some(entry) = fast_table.get_mut(cmd as usize) {
                entry.semantics = super::Semantics::Variant(variant);
            }
        }
        Self {
            profile,
            record: selection.record.cloned(),
            basis: selection.basis,
            evidence: selection.evidence,
            block_unreviewed: false,
            block_presumed: false,
            is_cvns,
            fast_table: fast_table.into_boxed_slice(),
            allowed: BTreeSet::new(),
            presumed: BTreeSet::new(),
            contracted: BTreeSet::new(),
            counts: GateCounts::default(),
        }
    }
    /// Block unreviewed commands before entering the selected dispatch handler.
    pub fn set_block_unreviewed(&mut self, block: bool) {
        self.block_unreviewed = block;
    }
    /// Block commands supported only by incomplete legacy shape evidence.
    pub fn set_block_presumed(&mut self, block: bool) {
        self.block_presumed = block;
    }
    /// Selected engine profile enforced by this gate.
    pub fn profile(&self) -> &EngineProfile {
        &self.profile
    }
    /// Matched game record, if any.
    pub fn record(&self) -> Option<&GameRecord> {
        self.record.as_ref()
    }
    /// Basis on which the engine profile was selected.
    pub fn basis(&self) -> SelectionBasis {
        self.basis
    }
    /// Evidence lines collected during profile selection.
    pub fn evidence(&self) -> &[String] {
        &self.evidence
    }
    /// Reconstruct the selection, cloning its evidence.
    pub fn selection(&self) -> ProfileSelection<'_> {
        ProfileSelection {
            profile: &self.profile,
            record: self.record.as_ref(),
            basis: self.basis,
            evidence: self.evidence.clone(),
        }
    }
    /// Unreviewed commands let through so far.
    pub fn allowed(&self) -> &BTreeSet<u16> {
        &self.allowed
    }
    /// Presumed commands run so far: suspects first when a run goes wrong.
    pub fn presumed(&self) -> &BTreeSet<u16> {
        &self.presumed
    }
    pub fn contracted(&self) -> &BTreeSet<u16> {
        &self.contracted
    }
    pub fn counts(&self) -> GateCounts {
        self.counts
    }
    pub fn summary_line(&self) -> String {
        format!(
            "# profile gate accepted attempts: base={} inherited={} reviewed={} contract-equivalent={} presumed={} unreviewed={} (includes wait retries; not completion/coverage)",
            self.counts.base,
            self.counts.inherited,
            self.counts.reviewed,
            self.counts.contract_equivalent,
            self.counts.presumed,
            self.counts.unreviewed
        )
    }
    /// The presumed commands that ran, for a stop report; `None` when there were none.
    pub fn presumed_line(&self) -> Option<String> {
        (!self.presumed.is_empty()).then(|| {
            let list: Vec<_> = self
                .presumed
                .iter()
                .map(|c| format!("0x{:04x}", 0x2000 + c))
                .collect();
            format!("# legacy presumed commands attempted: {}", list.join(" "))
        })
    }
    pub fn contracted_line(&self) -> Option<String> {
        (!self.contracted.is_empty()).then(|| {
            let list: Vec<_> = self
                .contracted
                .iter()
                .map(|c| format!("0x{:04x}", 0x2000 + c))
                .collect();
            format!(
                "# contract-equivalent commands attempted: {}",
                list.join(" ")
            )
        })
    }
    /// Shared stop diagnostics for runner, trace and desktop.
    pub fn diagnostic_lines(&self) -> Vec<String> {
        let mut lines = vec![
            self.summary_line(),
            format!(
                "# profile gate research policy: block-presumed={} block-unreviewed={}",
                self.block_presumed, self.block_unreviewed
            ),
        ];
        lines.extend(self.contracted_line());
        lines.extend(self.presumed_line());
        if !self.allowed.is_empty() {
            let list: Vec<_> = self
                .allowed
                .iter()
                .map(|c| format!("0x{:04x}", 0x2000 + c))
                .collect();
            lines.push(format!(
                "# unreviewed commands attempted: {}",
                list.join(" ")
            ));
        }
        lines
    }
    /// Checks the pending command; returns it on the first time an unreviewed command passes.
    /// Pending commands are re-checked when a wait resumes, which is harmless.
    pub fn check(
        &mut self,
        vm: &Machine,
        pc: usize,
        command: u16,
    ) -> Result<Option<u16>, GateError> {
        let profile = &*self.profile;
        let cvns = profile.family == super::Family::Cvns;
        // A CVNS status belongs to the command the script encodes, not its translation.
        let source = if cvns {
            vm.pending_source()
                .filter(|&source| vm.command_map().map(|m| m.runtime(source)) == Some(command))
                .ok_or_else(|| GateError {
                    profile: profile.id.clone(),
                    base: profile.base.clone(),
                    script: vm.current_name().escape_ascii().to_string(),
                    pc,
                    command,
                    kind: GateErrorKind::Unmapped,
                })?
        } else {
            command
        };
        let error = |kind| GateError {
            profile: profile.id.clone(),
            base: profile.base.clone(),
            script: vm.current_name().escape_ascii().to_string(),
            pc,
            command: source,
            kind,
        };
        // 0x201d/0x201e/0x201f read the top stack word; 0x201d carries the game ID.
        if command == 0x1d
            && let Some(record) = self.record.as_ref()
            && let Ok(found) = vm.stack().peek_u32(4)
            && found != record.game_id
        {
            return Err(error(GateErrorKind::GameIdMismatch {
                expected: record.game_id,
                found,
            }));
        }
        match profile.status(source) {
            CommandStatus::Base => {
                self.counts.base += 1;
                Ok(None)
            }
            CommandStatus::Inherited => {
                self.counts.inherited += 1;
                Ok(None)
            }
            CommandStatus::Reviewed => {
                self.counts.reviewed += 1;
                Ok(None)
            }
            CommandStatus::ContractEquivalent => {
                self.counts.contract_equivalent += 1;
                if let Some(entry) = self.fast_table.get_mut(command as usize) {
                    if entry.recorded_mask & RECORDED_CONTRACTED == 0 {
                        entry.recorded_mask |= RECORDED_CONTRACTED;
                        self.contracted.insert(command);
                    }
                } else {
                    self.contracted.insert(command);
                }
                Ok(None)
            }
            CommandStatus::Presumed if !self.block_presumed => {
                self.counts.presumed += 1;
                if let Some(entry) = self.fast_table.get_mut(command as usize) {
                    if entry.recorded_mask & RECORDED_PRESUMED == 0 {
                        entry.recorded_mask |= RECORDED_PRESUMED;
                        self.presumed.insert(command);
                    }
                } else {
                    self.presumed.insert(command);
                }
                Ok(None)
            }
            CommandStatus::Presumed => Err(error(GateErrorKind::Presumed)),
            CommandStatus::Absent => Err(error(GateErrorKind::Absent)),
            CommandStatus::NoOp => Err(error(GateErrorKind::NoOp)),
            CommandStatus::Unreviewed if cvns => Err(error(GateErrorKind::Unmapped)),
            CommandStatus::Unreviewed if !self.block_unreviewed => {
                self.counts.unreviewed += 1;
                if let Some(entry) = self.fast_table.get_mut(command as usize) {
                    if entry.recorded_mask & RECORDED_ALLOWED == 0 {
                        entry.recorded_mask |= RECORDED_ALLOWED;
                        Ok(self.allowed.insert(command).then_some(command))
                    } else {
                        Ok(None)
                    }
                } else {
                    Ok(self.allowed.insert(command).then_some(command))
                }
            }
            CommandStatus::Unreviewed => Err(error(GateErrorKind::Unreviewed)),
        }
    }
}
