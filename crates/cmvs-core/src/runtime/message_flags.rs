//! Message skipping, auto-advance, and voice-cut settings.
//!
//! [`MessageFlags`] stores the runtime settings used by message output and waits.
//! Physical input is supplied separately through [`crate::host::input::ActionInput`].

// Settings block +1496 is read by message objects (e.g. 0x14005e220).
// Constructor/reset/save loading clear both booleans; configuration does not set them.
// Mode +1548 starts at zero; 0x140092d40 updates it for menu items 0x809d..0x809f.
// Bypass is engine +12244, outside the settings block but read by the same waits.
use crate::{vm::bytecode::DecodeError, vm::dispatch::Call};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MessageFlags {
    skip: bool,
    auto_advance: bool,
    mode_1548: u32,
    bypass: bool,
    /// CVNS +1464 (`0x5b8`): active read-skip state toggled/queried by `0x21ec`/`0x21ed` case `0x3e7`.
    cvns_read_skipping: bool,
}
impl MessageFlags {
    pub fn from_ini(bytes: &[u8]) -> Self {
        Self {
            mode_1548: crate::runtime::save_menu::profile_int(
                bytes,
                "MESSAGE_INFO",
                "VOICE_CUT_MODE",
                0,
            ) as u32,
            ..Self::default()
        }
    }
    /// Evaluates read-skip state for message `id` and returns `(candidate_flags, read_eligible)`
    /// without mutating `self`.
    ///
    /// When `read_skip` is `true` and `id >= 0`, reads bit `id` from `state` (returning an error if
    /// unknown or out of range) and clears [`Self::skip`] on `candidate_flags` if that bit is
    /// `false`. When `read_skip` is `false` or `id < 0`, `state` is not consulted and
    /// `read_eligible` is `true`. If [`Self::bypass`] is active, `read_eligible` is forced to
    /// `true` (after any bit lookup and `skip` clearing above). Returning a candidate ensures a
    /// failing message command does not mutate global flags.
    // Original read-skip check: 0x140076700 / 0x140076880.
    pub fn prepare_read(
        self,
        state: &crate::vm::evaluate::State,
        id: i32,
        read_skip: bool,
    ) -> Result<(Self, bool), &'static str> {
        let mut candidate = self;
        let mut read = true;
        if read_skip && id >= 0 {
            read = state
                .bit(id as u32)
                .ok_or("message read-skip bit is unknown or outside the modeled bank")?;
            if !read {
                candidate.skip = false;
            }
        }
        if self.bypass {
            read = true;
        }
        Ok((candidate, read))
    }
    // Loader 0x140081960 clears +1520 (skip) and +1552 (auto advance).
    pub(crate) fn clear_for_load(&mut self) {
        self.skip = false;
        self.auto_advance = false;
        self.cvns_read_skipping = false;
    }
    /// Whether script-controlled message bypass is active (treats lines as read and finishes waits without consuming input).
    // Engine +12244: zeroed by CMainFrameWnd constructor (0x140016ff5), written by 0x2340;
    // consumed by 0x2152/0x2153/0x215c (0x14005d900 a7, 0x14005e220 a8).
    pub fn bypass(&self) -> bool {
        self.bypass
    }
    /// Raw `VOICE_CUT_MODE` setting word (normally `0..=2`), queried by scripts to select voice-cut behavior.
    // Engine +1548: read/written by 0x22d0 (wrapping abs of i32::MIN produces -2 after signed remainder).
    pub fn mode_1548(&self) -> u32 {
        self.mode_1548
    }
    pub(crate) fn set_mode_1548(&mut self, value: u32) {
        self.mode_1548 = value;
    }
    /// Whether script text-skip mode is currently enabled.
    // Engine +1520 (0x22eb); also read by 0x2224 and 0x22ef.
    pub fn skip(&self) -> bool {
        self.skip
    }
    /// Whether automatic message advance (auto mode) is currently enabled.
    // Engine +1552 (0x22e5; dialog 138 control 1018).
    pub fn auto_advance(&self) -> bool {
        self.auto_advance
    }
    pub(crate) fn set_auto_advance(&mut self, value: bool) {
        self.auto_advance = value;
    }
    pub fn cvns_read_skipping(&self) -> bool {
        self.cvns_read_skipping
    }
    pub(crate) fn set_cvns_read_skipping(&mut self, value: bool) {
        self.cvns_read_skipping = value;
    }

    pub(crate) fn handle(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        if call.command == 0x340 {
            let value = call.argument(4, "bypass")?;
            call.complete(0x4004)?;
            self.bypass = value != 0;
            return Ok(());
        }
        let mode = call.argument(4, "mode")?;
        let raw = if mode != 0 {
            Some(call.argument(8, "value")?)
        } else {
            call.ignore_argument(8, "unused value")?;
            None
        };
        if call.command == 0x2d0 {
            let value = raw.map(|raw| ((raw as i32).wrapping_abs() % 3) as u32);
            call.complete(0x4008)?;
            if let Some(value) = value {
                self.mode_1548 = value;
            } else {
                call.vm
                    .state_mut()
                    .set_system_integer(0, self.mode_1548)
                    .expect("slot 0 exists");
            }
            return Ok(());
        }
        call.complete(0x4008)?;
        let flag = if call.command == 0x2eb {
            &mut self.skip
        } else {
            &mut self.auto_advance
        };
        if let Some(raw) = raw {
            *flag = raw != 0;
        } else {
            call.vm
                .state_mut()
                .set_system_integer(0, u32::from(*flag))
                .expect("slot 0 exists");
        }
        Ok(())
    }
}
