//! Run scripts one instruction at a time.
//!
//! Create a [`Machine`] from a decoded [`Script`], then call [`Machine::step`].
//! [`Step::System`] leaves a command pending for the caller to handle. Ordinary
//! commands finish through [`Machine::complete_system`]; script transfers use
//! dedicated control methods. [`Step::Yield`] returns control to the host.
//!
//! This layer does not identify games, load resources, or initialize a full session.
//! Use [`crate::runtime::Runtime`] for those services. Reading an uninitialized
//! variable or executing an unsupported instruction produces [`DecodeError`].
use crate::{
    format::ps3::Script,
    vm::bytecode::{self, DecodeError, Expression, Instruction, InstructionKind, Term},
    vm::evaluate::{Env, EvalResult, EvalScratch, Frame, Journal, State, boxed_error, error},
    vm::frame_offset,
    vm::{ParameterStack, StringRef, SystemResult},
};
use std::sync::Arc;

/// Conversion into a shared [`Script`] handle for [`Machine`] and [`crate::runtime::Runtime`].
pub trait IntoSharedScript {
    /// Convert or clone the caller's script argument into an [`Arc<Script>`].
    fn into_shared_script(self) -> Arc<Script>;
}

impl IntoSharedScript for Script {
    fn into_shared_script(self) -> Arc<Script> {
        Arc::new(self)
    }
}

impl IntoSharedScript for &Script {
    fn into_shared_script(self) -> Arc<Script> {
        Arc::new(self.clone())
    }
}

impl IntoSharedScript for &mut Script {
    fn into_shared_script(self) -> Arc<Script> {
        Arc::new(self.clone())
    }
}

impl IntoSharedScript for Arc<Script> {
    fn into_shared_script(self) -> Arc<Script> {
        self
    }
}

impl IntoSharedScript for &Arc<Script> {
    fn into_shared_script(self) -> Arc<Script> {
        Arc::clone(self)
    }
}

// Frame table +82548 has 64 entries indexed by depth +82804; entry 0 is the base.
const MAX_CALL_DEPTH: usize = 63;
/// Maximum byte length of a VM string slot or string accumulator, excluding the trailing NUL.
// Engine +82864 accumulator and each string slot are 1024 bytes including the NUL.
pub const STRING_CAPACITY: usize = 1023;

const PC_CACHE_LEN: usize = 512;
const PC_CACHE_EMPTY: u32 = u32::MAX;

/// Compact 1-byte step status returned by [`Machine::step_code`] so `Result<StepCode, Box<DecodeError>>`
/// is a 2-scalar register pair (`RAX:RDX`), avoiding `sret` stack copies on every VM step.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepCode {
    Continue = 0,
    Yield = 1,
    System = 2,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<EvalResult<StepCode>>() <= 16);

fn c_string(bytes: &[u8], offset: u32, pc: usize, tag: u16) -> EvalResult<&[u8]> {
    let tail = bytes
        .get(offset as usize..)
        .ok_or_else(|| boxed_error(pc, tag, "string reference out of bounds"))?;
    let end = tail
        .iter()
        .position(|b| *b == 0)
        .ok_or_else(|| boxed_error(pc, tag, "unterminated string reference"))?;
    Ok(&tail[..end])
}
fn append(buffer: &mut Vec<u8>, bytes: &[u8], pc: usize, tag: u16) -> EvalResult<()> {
    if buffer.len() + bytes.len() > STRING_CAPACITY {
        return Err(boxed_error(
            pc,
            tag,
            "string accumulator exceeds 1023 bytes",
        ));
    }
    buffer.extend_from_slice(bytes);
    Ok(())
}
/// 0x140085ea0 copies only slots below the bank size (128; CVNS 256, 0x469d30); other
/// indexes leave the accumulator unchanged.
fn append_slot(
    state: &State,
    buffer: &mut Vec<u8>,
    index: u32,
    pc: usize,
    tag: u16,
) -> EvalResult<()> {
    if index >= state.string_slots() {
        return Ok(());
    }
    let bytes = state
        .string(index)
        .ok_or_else(|| boxed_error(pc, tag, "read of unknown string slot"))?;
    append(buffer, bytes, pc, tag)
}

struct Image {
    script: Arc<Script>,
    data: Vec<u8>,
    /// Contiguous decoded instruction slice indexed directly by `step()`.
    instructions: Box<[Instruction]>,
    /// Dense instruction start PCs parallel to `instructions`, for L1/L2-friendly cache-miss search.
    pcs: Box<[u32]>,
    /// Pre-resolved instruction index for static jump/branch/label instructions (`u32::MAX` if unmapped).
    jump_targets: Box<[u32]>,
    /// Direct-mapped `(pc, instruction_index)` cache for dynamic/return targets.
    pc_cache: Box<[(u32, u32); PC_CACHE_LEN]>,
    labels: Vec<u32>,
    name: Vec<u8>,
}

pub(crate) struct PreparedMain(Image);

impl Image {
    fn prepare(script: Arc<Script>, name: Vec<u8>, entry: u32) -> Result<Self, DecodeError> {
        let labels = script.labels();
        let instructions =
            bytecode::decode_layout(script.code(), entry, &labels)?.into_boxed_slice();
        let pcs = instructions
            .iter()
            .map(|i| u32::try_from(i.pc).expect("script PC fits in u32"))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let jump_targets = instructions
            .iter()
            .map(|i| {
                let target_pc = match &i.kind {
                    InstructionKind::Jump { target }
                    | InstructionKind::LongJump { target, .. }
                    | InstructionKind::ConditionalJump { target }
                    | InstructionKind::CompareJump { target, .. } => Some(*target),
                    InstructionKind::Label { index } => labels.get(*index as usize).copied(),
                    _ => None,
                };
                target_pc
                    .and_then(|pc| pcs.binary_search(&pc).ok())
                    .map_or(u32::MAX, |idx| idx as u32)
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let pc_cache = vec![(PC_CACHE_EMPTY, 0u32); PC_CACHE_LEN]
            .into_boxed_slice()
            .try_into()
            .expect("exact cache length");
        Ok(Self {
            data: script.data().to_vec(),
            script,
            instructions,
            pcs,
            jump_targets,
            pc_cache,
            labels,
            name,
        })
    }

    #[inline(always)]
    fn pc_cache_slot(pc: usize) -> usize {
        ((pc >> 1) ^ (pc >> 10)) & (PC_CACHE_LEN - 1)
    }

    fn instruction_index(&self, pc: usize) -> Option<usize> {
        let target = u32::try_from(pc).ok()?;
        if target != PC_CACHE_EMPTY {
            let (cached_pc, cached_idx) = self.pc_cache[Self::pc_cache_slot(pc)];
            if cached_pc == target {
                return Some(cached_idx as usize);
            }
        }
        self.pcs.binary_search(&target).ok()
    }

    #[inline]
    fn resolve_pc(&mut self, pc: usize) -> Option<usize> {
        let target = u32::try_from(pc).ok()?;
        if target == PC_CACHE_EMPTY {
            return None;
        }
        let slot = Self::pc_cache_slot(pc);
        let (cached_pc, cached_idx) = self.pc_cache[slot];
        if cached_pc == target {
            return Some(cached_idx as usize);
        }
        self.resolve_pc_miss(target, slot)
    }

    #[cold]
    #[inline(never)]
    fn resolve_pc_miss(&mut self, target: u32, slot: usize) -> Option<usize> {
        let idx = self.pcs.binary_search(&target).ok()?;
        self.pc_cache[slot] = (target, idx as u32);
        Some(idx)
    }
}

/// The VM fields of an engine snapshot; see `Machine::capture_vm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmImage {
    pub script_names: [Vec<u8>; 4],
    pub script_sizes: [u32; 4],
    pub active_slot: u32,
    pub pc: u32,
    pub repeat_count: u32,
    pub stack_pointer: u32,
    pub frame_depth: u32,
    pub frames: [u32; 64],
    pub stack: Vec<u8>,
    pub system_results: [u32; 11],
    /// CSV2 section 2: the main script memory image with its current data segment.
    pub main_image: Vec<u8>,
    /// Record 0x900: the same data segment.
    pub main_data: Vec<u8>,
}

pub(crate) struct RestoredVm {
    main: Image,
    slot: u8,
    pc: usize,
    repeat_count: u32,
    pub(crate) state: State,
    stack: ParameterStack,
    frames: Vec<usize>,
    cross_calls: Vec<u8>,
}

/// Execution outcome of [`Machine::step`] or a completed system command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The host may execute another instruction within its budget.
    Continue,
    /// The script yielded to the host's frame loop.
    Yield,
    /// A system command needs a handler and remains pending.
    System {
        /// Byte offset in the active script's code segment.
        pc: usize,
        /// Runtime command number; add `0x2000` to obtain the system opcode.
        command: u16,
    },
}

/// A script VM with value state, a parameter stack, and script slots.
///
/// Owns a shared [`Script`] handle. Construction decodes its instruction layout;
/// globals remain unknown until initialized. Engine profile setup and system-command
/// gating are the caller's responsibility at this layer.
pub struct Machine {
    text_encoding: crate::TextEncoding,
    images: [Option<Image>; 4],
    slot: u8,
    pc: usize,
    pc_hint: usize,
    state: State,
    stack: ParameterStack,
    frames: Vec<usize>,
    cross_calls: Vec<u8>,
    pending: Option<(usize, u16)>,
    repeat_count: u32,
    /// CVNS profiles translate system commands to runtime numbering; CMVS has none.
    command_map: Option<crate::vm::cvns::CommandMap>,
    journal: Journal,
    eval_scratch: EvalScratch,
    string_entries: Vec<(u16, u32, usize)>,
}

impl Machine {
    /// Create a VM at the script's entry point using Shift-JIS text.
    ///
    /// Returns an error for an invalid instruction layout or entry point.
    pub fn new(script: impl IntoSharedScript) -> Result<Self, DecodeError> {
        let script = script.into_shared_script();
        let entry = script.header().entry_pc;
        Self::at(script, entry)
    }
    /// Create a VM at a byte offset in the code segment, using Shift-JIS text.
    ///
    /// This does not restore the state that would normally exist at that entry.
    pub fn at(script: impl IntoSharedScript, entry: u32) -> Result<Self, DecodeError> {
        Self::at_with_encoding(script, entry, crate::TextEncoding::default())
    }
    /// Create a VM at the script's entry point with the given text encoding.
    ///
    /// Archive names and keys keep their resource encoding.
    pub fn new_with_encoding(
        script: impl IntoSharedScript,
        encoding: crate::TextEncoding,
    ) -> Result<Self, DecodeError> {
        let script = script.into_shared_script();
        let entry = script.header().entry_pc;
        Self::at_with_encoding(script, entry, encoding)
    }
    /// Text encoding used by this VM.
    pub fn text_encoding(&self) -> crate::TextEncoding {
        self.text_encoding
    }
    /// Create a VM at a byte offset in the code segment, with the given text encoding.
    pub fn at_with_encoding(
        script: impl IntoSharedScript,
        entry: u32,
        encoding: crate::TextEncoding,
    ) -> Result<Self, DecodeError> {
        let image = Image::prepare(script.into_shared_script(), b"entry.ps3".to_vec(), entry)?;
        Ok(Self {
            text_encoding: encoding,
            images: [Some(image), None, None, None],
            slot: 0,
            pc: entry as usize,
            pc_hint: 0,
            state: State::default(),
            stack: ParameterStack::new(65536),
            frames: Vec::new(),
            cross_calls: Vec::new(),
            pending: None,
            repeat_count: 0,
            command_map: None,
            journal: Journal::default(),
            eval_scratch: EvalScratch::default(),
            string_entries: Vec::new(),
        })
    }
    /// Current byte offset in the active script's code segment.
    pub fn pc(&self) -> usize {
        self.pc
    }
    fn image(&self) -> &Image {
        self.images[usize::from(self.slot)]
            .as_ref()
            .expect("active image")
    }
    pub fn current_slot(&self) -> u8 {
        self.slot
    }
    pub fn current_name(&self) -> &[u8] {
        &self.image().name
    }
    pub fn set_current_name(&mut self, name: Vec<u8>) {
        self.images[usize::from(self.slot)]
            .as_mut()
            .expect("active image")
            .name = name;
    }
    pub fn loaded_script(&self, slot: u8) -> Option<&Script> {
        self.images
            .get(usize::from(slot))
            .and_then(Option::as_ref)
            .map(|i| i.script.as_ref())
    }
    pub(crate) fn instructions(&self) -> impl Iterator<Item = &Instruction> {
        self.images
            .iter()
            .flatten()
            .flat_map(|image| image.instructions.iter())
    }
    pub fn loaded_names(&self) -> Vec<(u8, &[u8])> {
        self.images
            .iter()
            .enumerate()
            .filter_map(|(slot, i)| i.as_ref().map(|i| (slot as u8, i.name.as_slice())))
            .collect()
    }
    /// Captures the VM portion of an engine snapshot.
    ///
    /// Unknown stack bytes and unknown system results are zero-filled, and frame entries
    /// above the active call depth are zeroed rather than retaining stale values.
    /// Cross-script return frames reside on the parameter stack and are saved with it.
    // Engine snapshot 0x140069270: records 0x102..0x108, 0x112..0x115, 0x240..0x248, 0x900
    // and CSV2 section 2.
    pub fn capture_vm(&self) -> Result<VmImage, &'static str> {
        if self.frames.len() > MAX_CALL_DEPTH {
            return Err("call depth exceeds the frame table");
        }
        let main = self.images[0].as_ref().ok_or("no main script image")?;
        let mut names: [Vec<u8>; 4] = std::array::from_fn(|_| Vec::new());
        let mut sizes = [0u32; 4];
        for (slot, image) in self.images.iter().enumerate() {
            let Some(image) = image else {
                continue;
            };
            names[slot] = image.name.clone();
            let data = if slot == 0 { &main.data } else { &image.data };
            sizes[slot] = image
                .script
                .memory_image_len(data)
                .map_err(|e| e.0)?
                .try_into()
                .map_err(|_| "script image exceeds 4 GiB")?;
        }
        let mut frames = [0u32; 64];
        for (entry, &base) in frames[1..].iter_mut().zip(&self.frames) {
            *entry = base as u32;
        }
        let mut system_results = [0u32; 11];
        for (i, word) in system_results.iter_mut().enumerate() {
            *word = if i < 7 {
                self.state.system_integer(i as u32)
            } else {
                self.state.system_float_bits(i as u32)
            }
            .unwrap_or(0);
        }
        Ok(VmImage {
            script_names: names,
            script_sizes: sizes,
            active_slot: u32::from(self.slot),
            pc: self.pc as u32,
            repeat_count: self.repeat_count,
            stack_pointer: self.stack.len_bytes() as u32,
            frame_depth: self.frames.len() as u32,
            frames,
            stack: self.stack.saved_image(),
            system_results,
            main_image: main.script.memory_image(&main.data).map_err(|e| e.0)?,
            main_data: main.data.clone(),
        })
    }

    /// Restores the VM portion of an engine snapshot.
    ///
    /// Replaces script slot 0 and its data segment from `image`. Loaded common
    /// scripts remain resident and must match the names recorded in `image`.
    /// Registers outside the snapshot (expression result, condition, and string
    /// accumulator) retain their current values.
    // Original loader: 0x140081960 / 0x140080650 / 0x140069fd0.
    pub fn restore_vm(&mut self, image: &VmImage) -> Result<(), &'static str> {
        let restored = self.prepare_restore(image, None)?;
        self.install_restore(restored);
        Ok(())
    }

    pub(crate) fn prepare_restore(
        &self,
        image: &VmImage,
        callback: Option<(u8, usize)>,
    ) -> Result<RestoredVm, &'static str> {
        let mut script = Script::from_memory_image(&image.main_image).map_err(|e| e.0)?;
        script
            .apply_snapshot_data(&image.main_data)
            .map_err(|e| e.0)?;
        for slot in 1..4usize {
            let loaded = self.images[slot].as_ref().map(|i| i.name.as_slice());
            let saved = &image.script_names[slot];
            if loaded.unwrap_or_default() != saved.as_slice() {
                return Err("saved common script differs from the loaded one");
            }
        }
        if image.active_slot > 3
            || (image.active_slot != 0 && self.images[image.active_slot as usize].is_none())
        {
            return Err("saved active script slot is not loaded");
        }
        let depth = image.frame_depth as usize;
        let sp = image.stack_pointer as usize;
        if depth > MAX_CALL_DEPTH || image.frames[0] != 0 {
            return Err("saved call frames exceed the frame table");
        }
        let frames: Vec<usize> = image.frames[1..=depth]
            .iter()
            .map(|&b| b as usize)
            .collect();
        if frames.iter().any(|&base| base > sp) {
            return Err("saved call frame lies above the stack pointer");
        }
        let mut stack = ParameterStack::from_saved(&image.stack, sp, 65536).map_err(|e| e.0)?;
        let entry = script.header().entry_pc;
        let main = Image::prepare(Arc::new(script), image.script_names[0].clone(), entry)
            .map_err(|_| "saved main script layout is invalid")?;
        let mut candidate_state = self.state.clone();
        for (i, &word) in image.system_results.iter().enumerate() {
            if i < 7 {
                candidate_state.set_system_integer(i as u32, word)?;
            } else {
                candidate_state.set_system_float_bits(i as u32, word)?;
            }
        }
        let slot = image.active_slot as u8;
        let is_boundary = |slot, pc| match slot {
            0 => main.instruction_index(pc).is_some(),
            _ => self.is_boundary(slot, pc),
        };
        if !is_boundary(slot, image.pc as usize) {
            return Err("saved PC is not an instruction boundary");
        }
        let mut cross_calls = Vec::new();
        let (slot, pc, repeat_count) = if let Some((target_slot, target)) = callback {
            if !is_boundary(target_slot, target) {
                return Err("callback target is not an instruction boundary");
            }
            Self::push_callback_frame(&mut stack, image.repeat_count, image.pc, slot)?;
            cross_calls.push(slot);
            (target_slot, target, 0)
        } else {
            (slot, image.pc as usize, image.repeat_count)
        };
        Ok(RestoredVm {
            main,
            slot,
            pc,
            repeat_count,
            state: candidate_state,
            stack,
            frames,
            cross_calls,
        })
    }

    pub(crate) fn install_restore(&mut self, restored: RestoredVm) {
        self.images[0] = Some(restored.main);
        self.slot = restored.slot;
        self.pc = restored.pc;
        self.pc_hint = 0;
        self.repeat_count = restored.repeat_count;
        self.stack = restored.stack;
        self.frames = restored.frames;
        self.cross_calls = restored.cross_calls;
        self.pending = None;
        self.state = restored.state;
    }

    /// 0x140068770: push the return context onto the candidate stack.
    fn push_callback_frame(
        stack: &mut ParameterStack,
        repeat: u32,
        pc: u32,
        slot: u8,
    ) -> Result<(), &'static str> {
        for value in [repeat, pc, u32::from(slot)] {
            stack.push_u32(value).map_err(|e| e.0)?;
        }
        Ok(())
    }
    /// 0x140064f50: push the current repeat count, PC and slot, then a (0, target, slot)
    /// return frame for each due callback, and continue with the last pushed one. The
    /// chain returns through each callback in turn to the saved context; a pending command
    /// is executed again there, as the original re-runs a waiting command every frame.
    pub(crate) fn dispatch_callbacks(&mut self, due: &[(u8, usize)]) -> Result<(), &'static str> {
        let Some(&(slot, target)) = due.last() else {
            return Ok(());
        };
        if due
            .iter()
            .any(|&(slot, target)| !self.is_boundary(slot, target))
        {
            return Err("callback target is not an instruction boundary");
        }
        let mut stack = self.stack.clone();
        let frames = std::iter::once((self.repeat_count, self.pc as u32, self.slot))
            .chain(due[..due.len() - 1].iter().map(|&(s, t)| (0, t as u32, s)));
        let mut cross_calls = self.cross_calls.clone();
        for (repeat, pc, frame_slot) in frames {
            Self::push_callback_frame(&mut stack, repeat, pc, frame_slot)?;
            cross_calls.push(frame_slot);
        }
        self.stack = stack;
        self.cross_calls = cross_calls;
        self.slot = slot;
        self.pc = target;
        self.pc_hint = 0;
        self.repeat_count = 0;
        self.pending = None;
        Ok(())
    }
    pub(crate) fn set_repeat_count(&mut self, count: u32) {
        self.repeat_count = count;
    }

    pub fn is_boundary(&self, slot: u8, pc: usize) -> bool {
        self.images
            .get(usize::from(slot))
            .and_then(Option::as_ref)
            .is_some_and(|image| image.instruction_index(pc).is_some())
    }
    pub fn state(&self) -> &State {
        &self.state
    }
    pub fn state_mut(&mut self) -> &mut State {
        &mut self.state
    }
    pub fn stack(&self) -> &ParameterStack {
        &self.stack
    }
    /// Current slot's mutable script data, initialized from the PS2A unknown segment.
    pub fn script_data(&self) -> &[u8] {
        &self.image().data
    }
    pub fn repeat_count(&self) -> u32 {
        self.repeat_count
    }
    pub fn pending_system(&self) -> Option<(usize, u16)> {
        self.pending
    }
    /// Translate later system commands; the pending one keeps the number it was issued with.
    pub(crate) fn initialize_profile(
        &mut self,
        profile: &crate::profile::EngineProfile,
    ) -> Result<(), crate::FormatError> {
        self.set_command_map(profile.command_map());
        self.state_mut().set_string_slots(profile.string_slots());
        if let Some([integers, bits, floats, strings]) = profile.initial_globals() {
            // Verified PE zero-fill globals (docs/games/aoitori/README.md
            // and docs/games/hapymaherfd/README.md). Keep standalone
            // research VMs and other profiles unknown until separately verified.
            let state = self.state_mut();
            state
                .fill_integers(0, integers, 0)
                .map_err(crate::FormatError)?;
            state
                .fill_bits(0, bits, false)
                .map_err(crate::FormatError)?;
            state
                .fill_floats(0, floats, 0)
                .map_err(crate::FormatError)?;
            state
                .fill_strings(0, strings, b"")
                .map_err(crate::FormatError)?;
        }
        Ok(())
    }

    pub fn set_command_map(&mut self, map: Option<crate::vm::cvns::CommandMap>) {
        self.command_map = map;
    }
    pub fn command_map(&self) -> Option<&crate::vm::cvns::CommandMap> {
        self.command_map.as_ref()
    }
    /// The pending command as the script encodes it, before any command map applies.
    pub fn pending_source(&self) -> Option<u16> {
        let (pc, _) = self.pending?;
        // step() pins pc_hint to the issuing instruction until pending is cleared.
        let instruction = &self.image().instructions[self.pc_hint];
        debug_assert_eq!(instruction.pc, pc);
        match instruction.kind {
            InstructionKind::System { command } => Some(command),
            _ => None,
        }
    }
    pub fn resolve_string(&self, raw: u32) -> Result<Vec<u8>, DecodeError> {
        let (bytes, offset) = match StringRef::decode(raw) {
            StringRef::Text(offset) => (self.image().script.text(), offset),
            StringRef::ScriptData(offset) => (self.script_data(), offset),
            StringRef::StringBank(index) => {
                let index = if index >= self.state.string_slots() {
                    0
                } else {
                    index
                };
                return self
                    .state
                    .string(index)
                    .map(<[u8]>::to_vec)
                    .ok_or_else(|| error(self.pc, 0x201, "read of unknown string slot"));
            }
            StringRef::Frame(_) => {
                return Err(error(
                    self.pc,
                    0x201,
                    "frame string resolution not implemented",
                ));
            }
        };
        Ok(c_string(bytes, offset, self.pc, 0x201)
            .map_err(|e| *e)?
            .to_vec())
    }
}

struct EvalContext<'a> {
    script: &'a Script,
    labels: &'a [u32],
    data: &'a mut Vec<u8>,
    state: &'a mut State,
    stack: &'a mut ParameterStack,
    frames: &'a [usize],
    journal: &'a mut Journal,
    eval_scratch: &'a mut EvalScratch,
    string_entries: &'a mut Vec<(u16, u32, usize)>,
}

impl EvalContext<'_> {
    /// frame[depth]: 0x140080530 zeroes entry 0 with SP, and 0x0410 writes only depth >= 1.
    fn frame_base(&self) -> usize {
        self.frames.last().copied().unwrap_or(0)
    }

    /// Word at the current call frame minus `distance`, as tag 0x122/0x103 operands read it.
    fn frame_word(&self, distance: u32, pc: usize, tag: u16) -> EvalResult<u32> {
        let offset = frame_offset(self.frame_base(), distance, true)
            .ok_or_else(|| boxed_error(pc, tag, "frame operand below stack base"))?;
        self.stack
            .read_u32_at(offset)
            .map_err(|e| boxed_error(pc, tag, e.0))
    }

    /// Operand reader 0x1400652e0 for string tags: appends to the accumulator.
    fn append_operand(
        &self,
        buffer: &mut Vec<u8>,
        (tag, value, pc): (u16, u32, usize),
    ) -> EvalResult<()> {
        let bytes = match tag {
            // Placeholder left by a previous operator: the original reader returns 0.
            0 => return Ok(()),
            0x120 => c_string(self.script.text(), value, pc, tag)?,
            0x125 => c_string(self.data, value, pc, tag)?,
            0x121 => return append_slot(self.state, buffer, value & 0x3fff_ffff, pc, tag),
            0x122 => match StringRef::decode(self.frame_word(value, pc, tag)?) {
                StringRef::Text(offset) => c_string(self.script.text(), offset, pc, tag)?,
                StringRef::ScriptData(offset) => c_string(self.data, offset, pc, tag)?,
                StringRef::StringBank(index) => {
                    return append_slot(self.state, buffer, index, pc, tag);
                }
                StringRef::Frame(_) => {
                    return Err(boxed_error(pc, tag, "frame-local string not implemented"));
                }
            },
            _ => return Err(boxed_error(pc, tag, "string operand type not implemented")),
        };
        append(buffer, bytes, pc, tag)
    }

    /// 0x0201 / 0x140066b00: clears the accumulator, appends operands as operators read them,
    /// and sets the result only from the tag of the bottom entry. Commits all writes or none.
    fn string_expression(&mut self, expr: &Expression) -> EvalResult<()> {
        self.string_entries.clear();
        let mut buffer = self.eval_scratch.take_string_buffer();
        let outcome = self.string_expression_in(expr, &mut buffer);
        if outcome.is_err() {
            self.eval_scratch.put_string_buffer(buffer);
            self.state
                .rollback(self.journal, Some(self.stack), Some(self.data));
        } else {
            self.journal.clear(self.eval_scratch);
        }
        outcome
    }

    fn string_expression_in(&mut self, expr: &Expression, buffer: &mut Vec<u8>) -> EvalResult<()> {
        for term in &expr.terms {
            match term {
                Term::Nested {
                    pc,
                    tag: 0x121,
                    expression,
                } => {
                    // The nested integer evaluator also updates result, condition and integer 4096.
                    let base = self.frame_base();
                    let mut env = Env {
                        labels: self.labels,
                        data: Some(self.data),
                        frame: Some(Frame {
                            stack: self.stack,
                            base,
                        }),
                    };
                    let index = self.state.evaluate_in(
                        expression,
                        &mut env,
                        self.eval_scratch,
                        self.journal,
                    )?;
                    self.string_entries
                        .push((0x121, index as u32 | 0x8000_0000, *pc));
                }
                Term::Scalar { pc, tag, raw } => self.string_entries.push((*tag, *raw, *pc)),
                Term::Operator { pc, opcode } if (0x160..=0x172).contains(opcode) => {
                    let top = self
                        .string_entries
                        .pop()
                        .ok_or_else(|| boxed_error(*pc, *opcode, "expression stack underflow"))?;
                    let second = *self
                        .string_entries
                        .last()
                        .ok_or_else(|| boxed_error(*pc, *opcode, "expression stack underflow"))?;
                    if *opcode == 0x170 {
                        self.append_operand(buffer, top)?;
                        match second {
                            (0x121, value, _)
                                if value & 0x3fff_ffff >= self.state.string_slots() => {}
                            (0x121, value, at) => self
                                .state
                                .set_string_journaled(value & 0x3fff_ffff, buffer, self.journal)
                                .map_err(|why| boxed_error(at, 0x121, why))?,
                            (tag, _, at) => {
                                return Err(boxed_error(
                                    at,
                                    tag,
                                    "string assignment target not implemented",
                                ));
                            }
                        }
                    } else {
                        // Binary operators only read both operands, so strings concatenate.
                        self.append_operand(buffer, second)?;
                        self.append_operand(buffer, top)?;
                    }
                    *self.string_entries.last_mut().expect("checked above") = (0, 0, *pc);
                }
                Term::Nested { pc, tag, .. }
                | Term::Indexed { pc, tag, .. }
                | Term::Operator { pc, opcode: tag } => {
                    return Err(boxed_error(
                        *pc,
                        *tag,
                        "string expression term not implemented",
                    ));
                }
            }
        }
        let &(tag, value, pc) = self
            .string_entries
            .first()
            .ok_or_else(|| boxed_error(expr.pc, expr.kind, "empty string expression"))?;
        let result = match tag {
            0x120 => {
                c_string(self.script.text(), value, pc, tag)?;
                Some(value)
            }
            0x121 => Some(value),
            0x122 => Some(self.frame_word(value, pc, tag)?),
            0x125 => Some(value | 0x4000_0000),
            0x127 => Some(value | 0xc000_0000),
            _ => None, // The original leaves +82812 unchanged.
        };
        if result.is_some() {
            self.state.set_result_journaled(result, self.journal);
        }
        // This evaluator does not modify integer condition flags itself.
        self.state
            .set_string_buffer_journaled(std::mem::take(buffer), self.journal);
        Ok(())
    }

    /// Runs a numeric evaluation with the current labels and frame; rolls back on failure.
    fn numeric<T>(
        &mut self,
        run: impl FnOnce(&mut State, &mut Env, &mut EvalScratch, &mut Journal) -> EvalResult<T>,
    ) -> EvalResult<T> {
        let base = self.frame_base();
        let outcome = {
            let mut env = Env {
                labels: self.labels,
                data: Some(self.data),
                frame: Some(Frame {
                    stack: self.stack,
                    base,
                }),
            };
            run(self.state, &mut env, self.eval_scratch, self.journal)
        };
        if outcome.is_err() {
            self.state
                .rollback(self.journal, Some(self.stack), Some(self.data));
        } else {
            self.journal.clear(self.eval_scratch);
        }
        outcome
    }

    fn expression(&mut self, expr: &Expression) -> EvalResult<()> {
        match expr.kind {
            0x200 => {
                self.numeric(|state, env, scratch, journal| {
                    state.evaluate_in(expr, env, scratch, journal)
                })?;
            }
            0x201 => self.string_expression(expr)?,
            0x202 => {
                self.numeric(|state, env, scratch, journal| {
                    state.evaluate_float_in(expr, env, scratch, journal)
                })?;
            }
            _ => {
                return Err(boxed_error(
                    expr.pc,
                    expr.kind,
                    "expression type/operation not implemented",
                ));
            }
        }
        Ok(())
    }
}

impl Machine {
    /// Execute one instruction, or return the command already awaiting completion.
    ///
    /// A pending [`Step::System`] is returned unchanged until handled. This call
    /// does not advance frame time or limit the total number of instructions;
    /// callers must impose their own execution budget.
    pub fn step(&mut self) -> Result<Step, DecodeError> {
        match self.step_code().map_err(|e| *e)? {
            StepCode::Continue => Ok(Step::Continue),
            StepCode::Yield => Ok(Step::Yield),
            StepCode::System => {
                let (pc, command) = self.pending.expect("pending system command");
                Ok(Step::System { pc, command })
            }
        }
    }

    /// Register-returned internal step used by `Runtime::tick` to avoid `sret` copies.
    /// On [`StepCode::System`], the pending `(pc, command)` is stored in `self.pending`.
    pub(crate) fn step_code(&mut self) -> EvalResult<StepCode> {
        match self.step_continue_batch(1) {
            Ok((_, code)) => Ok(code),
            Err((_, err)) => Err(err),
        }
    }

    /// Executes up to `max_steps` consecutive `Continue` instructions in a tight inner loop
    /// without leaving `Machine`, stopping immediately on `Yield`, `System`, `Err`, or when
    /// `max_steps` `Continue` steps have completed.
    ///
    /// Returns `Ok((committed_continues, code))` where `committed_continues` counts completed
    /// `Continue` steps (excluding the terminal `Yield` or `System` instruction itself), or
    /// `Err((committed_continues, err))` if an instruction failed mid-batch.
    pub(crate) fn step_continue_batch(
        &mut self,
        max_steps: u64,
    ) -> Result<(u64, StepCode), (u64, Box<DecodeError>)> {
        self.step_continue_batch_observed(max_steps, |_, _| {})
    }

    pub(crate) fn step_continue_batch_observed(
        &mut self,
        max_steps: u64,
        mut observe: impl FnMut(&[u8], usize),
    ) -> Result<(u64, StepCode), (u64, Box<DecodeError>)> {
        if self.pending.is_some() {
            observe(self.current_name(), self.pc);
            return Ok((0, StepCode::System));
        }
        if max_steps == 0 {
            return Ok((0, StepCode::Continue));
        }
        let mut executed = 0u64;
        let mut pc = self.pc;
        let mut hint = self.pc_hint;
        while executed < max_steps {
            let image = self.images[usize::from(self.slot)]
                .as_mut()
                .expect("active image");
            observe(&image.name, pc);
            let index = match image
                .instructions
                .get(hint)
                .filter(|i| i.pc == pc)
                .map(|_| hint)
                .or_else(|| image.resolve_pc(pc))
            {
                Some(idx) => idx,
                None => {
                    self.pc = pc;
                    self.pc_hint = hint;
                    return Err((
                        executed,
                        boxed_error(pc, 0, "PC outside decoded instruction boundaries"),
                    ));
                }
            };
            let insn = &image.instructions[index];
            let insn_pc = insn.pc;
            let op = insn.opcode;
            let end = insn.end;
            let mut next = end;
            let mut next_hint = index + 1;
            let step_err = |err: Box<DecodeError>, pc_out: &mut usize, hint_out: &mut usize| {
                *pc_out = pc;
                *hint_out = index;
                (executed, err)
            };
            match &insn.kind {
                InstructionKind::Expression(expr) => {
                    if let Err(err) = (EvalContext {
                        script: &image.script,
                        labels: &image.labels,
                        data: &mut image.data,
                        state: &mut self.state,
                        stack: &mut self.stack,
                        frames: &self.frames,
                        journal: &mut self.journal,
                        eval_scratch: &mut self.eval_scratch,
                        string_entries: &mut self.string_entries,
                    })
                    .expression(expr)
                    {
                        return Err(step_err(err, &mut self.pc, &mut self.pc_hint));
                    }
                }
                InstructionKind::Jump { target } | InstructionKind::LongJump { target, .. } => {
                    next = *target as usize;
                    next_hint = image.jump_targets[index] as usize;
                }
                InstructionKind::ConditionalJump { target } => {
                    let Some(condition) = self.state.condition else {
                        return Err(step_err(
                            boxed_error(insn_pc, op, "condition flag is unknown"),
                            &mut self.pc,
                            &mut self.pc_hint,
                        ));
                    };
                    if (op == 0x401 && !condition) || (op == 0x402 && condition) {
                        next = *target as usize;
                        next_hint = image.jump_targets[index] as usize;
                    }
                }
                InstructionKind::CompareJump { value, target } => {
                    let Some(result) = self.state.result else {
                        return Err(step_err(
                            boxed_error(insn_pc, op, "result register is unknown"),
                            &mut self.pc,
                            &mut self.pc_hint,
                        ));
                    };
                    if result == *value {
                        next = *target as usize;
                        next_hint = image.jump_targets[index] as usize;
                    }
                }
                InstructionKind::Label { index: label_idx } => {
                    next = image.labels[*label_idx as usize] as usize;
                    next_hint = image.jump_targets[index] as usize;
                    if op == 0x410 {
                        if self.frames.len() >= MAX_CALL_DEPTH {
                            return Err(step_err(
                                boxed_error(insn_pc, op, "call frame table holds 63 nested calls"),
                                &mut self.pc,
                                &mut self.pc_hint,
                            ));
                        }
                        if let Err(e) = self.stack.push_u32(end as u32) {
                            return Err(step_err(
                                boxed_error(insn_pc, op, e.0),
                                &mut self.pc,
                                &mut self.pc_hint,
                            ));
                        }
                        self.frames.push(self.stack.len_bytes());
                    }
                }
                InstructionKind::StackAdjust { bytes } if op == 0x412 => {
                    if let Err(e) = self.stack.discard(*bytes as usize) {
                        return Err(step_err(
                            boxed_error(insn_pc, op, e.0),
                            &mut self.pc,
                            &mut self.pc_hint,
                        ));
                    }
                }
                InstructionKind::StackAdjust { bytes } if matches!(op, 0x411 | 0x413) => {
                    if self.frames.is_empty() {
                        return Err(step_err(
                            boxed_error(insn_pc, op, "return without a caller"),
                            &mut self.pc,
                            &mut self.pc_hint,
                        ));
                    }
                    let discard_args = if op == 0x411 {
                        usize::from(*bytes)
                    } else {
                        let Some(count) = self.state.result else {
                            return Err(step_err(
                                boxed_error(insn_pc, op, "result register is unknown"),
                                &mut self.pc,
                                &mut self.pc_hint,
                            ));
                        };
                        usize::from((count as u16).wrapping_mul(4))
                    };
                    next = match self.stack.peek_u32(4) {
                        Ok(v) => v as usize,
                        Err(e) => {
                            return Err(step_err(
                                boxed_error(insn_pc, op, e.0),
                                &mut self.pc,
                                &mut self.pc_hint,
                            ));
                        }
                    };
                    let Some(ret_index) = image.resolve_pc(next) else {
                        return Err(step_err(
                            boxed_error(insn_pc, op, "invalid return address"),
                            &mut self.pc,
                            &mut self.pc_hint,
                        ));
                    };
                    next_hint = ret_index;
                    if let Err(e) = self.stack.discard(4 + discard_args) {
                        return Err(step_err(
                            boxed_error(insn_pc, op, e.0),
                            &mut self.pc,
                            &mut self.pc_hint,
                        ));
                    }
                    self.frames.pop();
                }
                InstructionKind::Simple if op == 0x430 => {
                    let Some(raw) = self.state.result else {
                        return Err(step_err(
                            boxed_error(insn_pc, op, "result register is unknown"),
                            &mut self.pc,
                            &mut self.pc_hint,
                        ));
                    };
                    if let Err(e) = self.stack.push_u32(raw) {
                        return Err(step_err(
                            boxed_error(insn_pc, op, e.0),
                            &mut self.pc,
                            &mut self.pc_hint,
                        ));
                    }
                }
                InstructionKind::StackImmediate { bytes, raw } => {
                    if let Err(e) = self.stack.reserve(*raw, usize::from(*bytes)) {
                        return Err(step_err(
                            boxed_error(insn_pc, op, e.0),
                            &mut self.pc,
                            &mut self.pc_hint,
                        ));
                    }
                }
                InstructionKind::ScriptReturn { .. } => {
                    let slot = match self.stack.peek_u32(4) {
                        Ok(v) => v,
                        Err(e) => {
                            return Err(step_err(
                                boxed_error(insn_pc, op, e.0),
                                &mut self.pc,
                                &mut self.pc_hint,
                            ));
                        }
                    };
                    next = match self.stack.peek_u32(8) {
                        Ok(v) => v as usize,
                        Err(e) => {
                            return Err(step_err(
                                boxed_error(insn_pc, op, e.0),
                                &mut self.pc,
                                &mut self.pc_hint,
                            ));
                        }
                    };
                    let repeat = match self.stack.peek_u32(12) {
                        Ok(v) => v,
                        Err(e) => {
                            return Err(step_err(
                                boxed_error(insn_pc, op, e.0),
                                &mut self.pc,
                                &mut self.pc_hint,
                            ));
                        }
                    };
                    // Frames pushed since the last restore are checked against their record;
                    // a frame restored with a saved stack has none and is taken as stored.
                    if slot > 3
                        || !self.is_boundary(slot as u8, next)
                        || self
                            .cross_calls
                            .last()
                            .is_some_and(|&caller| caller != slot as u8)
                    {
                        return Err(step_err(
                            boxed_error(insn_pc, op, "invalid cross-script return context"),
                            &mut self.pc,
                            &mut self.pc_hint,
                        ));
                    }
                    if let Err(e) = self.stack.discard(12) {
                        return Err(step_err(
                            boxed_error(insn_pc, op, e.0),
                            &mut self.pc,
                            &mut self.pc_hint,
                        ));
                    }
                    self.slot = slot as u8;
                    self.repeat_count = repeat;
                    self.cross_calls.pop();
                    next_hint = 0;
                }
                InstructionKind::System { command: 0 } => {
                    self.pc = next;
                    self.pc_hint = index + 1;
                    self.repeat_count = 0;
                    return Ok((executed, StepCode::Yield));
                }
                &InstructionKind::System { command } => {
                    let command = self
                        .command_map
                        .as_ref()
                        .map_or(command, |map| map.runtime(command));
                    self.pc = pc;
                    self.pc_hint = index;
                    self.pending = Some((insn_pc, command));
                    return Ok((executed, StepCode::System));
                }
                _ => {
                    return Err(step_err(
                        boxed_error(insn_pc, op, "instruction execution is not implemented"),
                        &mut self.pc,
                        &mut self.pc_hint,
                    ));
                }
            }
            pc = next;
            hint = next_hint;
            executed += 1;
        }
        self.pc = pc;
        self.pc_hint = hint;
        Ok((executed, StepCode::Continue))
    }

    fn transfer_stack(
        &self,
        argument_bytes: usize,
        op: u16,
    ) -> Result<ParameterStack, DecodeError> {
        if !self.is_boundary(self.slot, self.pc + 2) {
            return Err(error(
                self.pc,
                op,
                "cross-script return target is not an instruction boundary",
            ));
        }
        if self.cross_calls.len() >= 256 {
            return Err(error(self.pc, op, "cross-script call research limit"));
        }
        let mut stack = self.stack.clone();
        stack
            .discard(argument_bytes)
            .map_err(|e| error(self.pc, op, e.0))?;
        for value in [
            self.repeat_count,
            (self.pc + 2) as u32,
            u32::from(self.slot),
        ] {
            stack.push_u32(value).map_err(|e| error(self.pc, op, e.0))?;
        }
        Ok(stack)
    }

    /// Complete successful 0x2081: initialize public slot+1, then return via 0x0414.
    pub fn enter_common(
        &mut self,
        slot: u32,
        name: Vec<u8>,
        script: impl IntoSharedScript,
    ) -> Result<(), DecodeError> {
        self.enter_common_with(slot, name, script, 8)
    }
    /// 0x2081 with `argument_bytes` of parameters; CVNS 0x2412 has only the name and
    /// always uses common slot 0 (cvns-20090203 0x45f980 -> 0x44dfc0).
    pub(crate) fn enter_common_with(
        &mut self,
        slot: u32,
        name: Vec<u8>,
        script: impl IntoSharedScript,
        argument_bytes: usize,
    ) -> Result<(), DecodeError> {
        if !matches!(self.pending, Some((_, 0x81 | 0x412))) {
            return Err(error(self.pc, 0x2081, "no pending common-script load"));
        }
        if slot >= 3 {
            return Err(error(self.pc, 0x2081, "common slot must be 0..2"));
        }
        let slot = slot as u8 + 1;
        if self.slot == slot || self.cross_calls.contains(&slot) {
            return Err(error(
                self.pc,
                0x2081,
                "cannot replace an active common script",
            ));
        }
        let script = script.into_shared_script();
        let entry = script.header().entry_pc as usize;
        let image = Image::prepare(script, name, entry as u32)?;
        let stack = self.transfer_stack(argument_bytes, 0x2081)?;
        self.images[usize::from(slot)] = Some(image);
        self.stack = stack;
        self.cross_calls.push(self.slot);
        self.slot = slot;
        self.pc = entry;
        self.pc_hint = 0;
        self.repeat_count = 0;
        self.pending = None;
        Ok(())
    }

    /// Core 0x2080 / 0x2003 transition. The host owns snapshot/reset effects.
    pub fn switch_main_core(
        &mut self,
        name: Vec<u8>,
        script: impl IntoSharedScript,
    ) -> Result<(), DecodeError> {
        if !matches!(self.pending, Some((_, 0x80 | 0x03))) {
            return Err(error(self.pc, 0x2080, "no pending main-script switch"));
        }
        if matches!(self.pending, Some((_, 0x80))) {
            self.stack
                .peek_u32(4)
                .map_err(|e| error(self.pc, 0x2080, e.0))?;
        }
        let prepared = Self::prepare_main(name, script)?;
        self.replace_main(prepared);
        Ok(())
    }

    pub(crate) fn prepare_main(
        name: Vec<u8>,
        script: impl IntoSharedScript,
    ) -> Result<PreparedMain, DecodeError> {
        let script = script.into_shared_script();
        let entry = script.header().entry_pc;
        Ok(PreparedMain(Image::prepare(script, name, entry)?))
    }

    pub(crate) fn replace_main(&mut self, prepared: PreparedMain) {
        let entry = prepared.0.script.header().entry_pc as usize;
        self.images[0] = Some(prepared.0);
        self.slot = 0;
        self.pc = entry;
        self.pc_hint = 0;
        self.repeat_count = 0;
        self.stack = ParameterStack::new(65536);
        self.frames.clear();
        self.cross_calls.clear();
        self.pending = None;
    }

    pub fn call_script(&mut self, slot: u8, target: usize) -> Result<(), DecodeError> {
        if !matches!(self.pending, Some((_, 0x8a))) {
            return Err(error(self.pc, 0x208a, "no pending callback call"));
        }
        if !self.is_boundary(slot, target) {
            return Err(error(self.pc, 0x208a, "invalid callback script/target"));
        }
        let stack = self.transfer_stack(4, 0x208a)?;
        self.cross_calls.push(self.slot);
        self.slot = slot;
        self.pc = target;
        self.stack = stack;
        self.repeat_count = 0;
        self.pending = None;
        Ok(())
    }

    /// Complete a pending ordinary system command after its effect has been applied.
    ///
    /// Applies `flags` to stack cleanup, PC advancement, and yield state. Returns
    /// an error if no command is pending or the flags request a retry or script
    /// transfer that needs a dedicated control API.
    pub fn complete_system(&mut self, flags: SystemResult) -> Result<Step, DecodeError> {
        let (pc, command) = self
            .pending
            .ok_or_else(|| error(self.pc, 0, "no pending system command"))?;
        if !flags.advances_pc() || matches!(command, 0x80 | 0x81 | 0x412) {
            return Err(error(
                pc,
                command + 0x2000,
                "script transfer/retry needs a dedicated host implementation",
            ));
        }
        self.stack
            .apply_cleanup(flags)
            .map_err(|e| error(pc, command + 0x2000, e.0))?;
        self.pc = pc + 2;
        self.pc_hint = self.pc_hint.saturating_add(1);
        self.pending = None;
        self.repeat_count = if flags.increments_repeat_counter() {
            self.repeat_count.wrapping_add(1)
        } else {
            0
        };
        Ok(if flags.yields() {
            Step::Yield
        } else {
            Step::Continue
        })
    }

    /// Yields the currently pending system command (`0xa000` wait semantics), wrapping-incrementing
    /// the repeat count without advancing PC or SP and leaving the command pending.
    ///
    /// Returns an error if no system command is pending.
    pub fn yield_pending_system(&mut self) -> Result<Step, DecodeError> {
        if self.pending.is_none() {
            return Err(error(self.pc, 0, "no pending system command"));
        }
        self.repeat_count = self.repeat_count.wrapping_add(1);
        Ok(Step::Yield)
    }
}
