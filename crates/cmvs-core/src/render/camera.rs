//! Camera state, projection queries, and timed camera movement.
//!
//! [`CameraHost`] stores screen cameras and independent device views. Renderers
//! consume this state through [`crate::render::scene_render`]; changing a camera does not
//! draw a frame. Raw camera words preserve fields whose meaning is not yet modeled.

// Screen cameras: engine +1968 -> +16/+24, each 0xa0 bytes; constructor 0x14004fab0.
// 0x2058..0x205f/0x2066/0x2067/0x209c select by SP-4 (0x140027090);
// 0x2060..0x2065 select camera 0 (0x140027070). Modes 2/3 render through
// 0x140020340 -> 0x14004ef40. Supported types are 3 and hash-bound variants 1/2.
// 0x2056 queries projected coordinates; 0x2126 reads device size at +1968 -> +8.
// Camera 0 motion can include roll, applied by scene_render.
use crate::{
    host::input::ActionInput,
    render::fade::SkipGate,
    vm::bytecode::DecodeError,
    vm::dispatch::{Call, Flow},
    vm::evaluate::{error, truncate},
    vm::machine::{Machine, Step},
};
mod view;
pub use view::{DeviceView, ViewProjection};

pub const CAMERAS: usize = 2;
pub const CAMERA_WORDS: usize = 40;

/// Word index of +84, set while an eased move runs (0x14004f5b0..0x14004f9a0).
const MOVING: usize = 21;
const MOVE_ROLL: u32 = 1 << 29;
const ROLL_FLAG: u32 = 1 << 26;

/// One screen camera stored as raw words for lossless state and snapshot handling.
///
/// [`Self::float`] interprets a word as `f32` bits. Use [`CameraHost`] for command
/// handling and projection queries rather than assuming every word is a float.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Camera {
    pub words: [u32; CAMERA_WORDS],
}

impl Default for Camera {
    /// Creates a screen camera initialized to default projection and viewport parameters.
    // 0x14004fab0 writes every word; unlisted ones are zero.
    fn default() -> Self {
        let mut words = [0; CAMERA_WORDS];
        for (index, value) in [
            (2, 3.0f32),
            (6, 10.0),
            (7, 10.0),
            (8, 6.0),
            (9, 1024.0),
            (10, 612.0),
            (11, 24.0),
            (15, 512.0),
            (16, 306.0),
            (17, 1.0),
            (18, 1.0),
        ] {
            words[index] = value.to_bits();
        }
        words[0] = 1;
        Self { words }
    }
}

impl Camera {
    pub fn float(&self, index: usize) -> f32 {
        f32::from_bits(self.words[index])
    }
    fn set(&mut self, index: usize, value: f32) {
        self.words[index] = value.to_bits();
    }

    /// 0x14004f550: cancel, optionally copying the stored targets without quantization.
    fn stop_move(&mut self, finish: bool) {
        if self.words[MOVING] == 0 {
            return;
        }
        self.words[MOVING] = 0;
        if finish {
            self.words.copy_within(23..26, 1);
            for (bit, target, field) in [
                (0x80000000, 26, 12),
                (0x40000000, 27, 13),
                (MOVE_ROLL, 28, 14),
            ] {
                if self.words[22] & bit != 0 {
                    self.words[field] = self.words[target];
                }
            }
        }
    }

    /// 0x14004fb60: unbounded frame delta (unlike object tracks), unsigned elapsed/time,
    /// f32 linear arithmetic or f32 differences with f64 quadratic ease-out.
    fn advance_move(&mut self, delta: u32, interpolate_roll: bool) {
        if self.words[MOVING] == 0 {
            return;
        }
        self.words[36] = self.words[36].wrapping_add(delta);
        let elapsed = self.words[36];
        let duration = self.words[29];
        if elapsed >= duration {
            self.stop_move(true);
            return;
        }
        let time = elapsed as f32;
        let total = duration as f32;
        // KUNADO 0x140061f82: roll uses the Z mode (low byte), not the flag byte.
        let roll = interpolate_roll && self.words[22] & MOVE_ROLL != 0;
        let xyz = [(1, 23, 30, 16), (2, 24, 31, 8), (3, 25, 32, 0)];
        for (field, target, base, shift) in xyz.into_iter().chain(roll.then_some((14, 28, 35, 0))) {
            let base = self.float(base);
            let target = self.float(target);
            if target == base {
                continue;
            }
            let value = match (self.words[22] >> shift) & 0xff {
                0 => hundredths(((target - base) * time) / total) + base,
                1 => {
                    let remaining = 1.0 - f64::from(time) / f64::from(total);
                    let value = ((remaining * remaining) * f64::from(target - base)) * 100.0;
                    let integer = if value.is_nan()
                        || !(-2_147_483_648.0..2_147_483_648.0).contains(&value)
                    {
                        i32::MIN
                    } else {
                        value as i32
                    };
                    target - (integer as f32 / 100.0)
                }
                2 => {
                    // 0x140061060 truncates the angle and the cosine projection separately.
                    let degrees = hundredths((time * 90.0) / total);
                    let radians = f64::from(degrees / 180.0 * std::f32::consts::PI);
                    let distance = target - base;
                    let remaining = hundredths((radians.cos() * f64::from(distance)) as f32);
                    (distance - remaining) + base
                }
                _ => unreachable!("only validated camera move modes may start"),
            };
            self.set(field, value);
        }
    }

    /// 0x14004ee00: mode 3 projects a point, other camera modes leave it unchanged.
    /// Preserve the scalar SSE operation order; +52 is a horizontal projection offset,
    /// not the angle at +56. Query mode 1 selects the alternate position during a move.
    fn project(&self, mode: u32, point: [f32; 3], offset: f32, reference: f32) -> [f32; 3] {
        if self.words[0] != 3 {
            return point;
        }
        let base = if mode == 1 && self.words[MOVING] != 0 {
            23
        } else {
            1
        };
        let [x, y, z] = point;
        let depth = z - self.float(base + 2);
        let ratio = reference / depth;
        let shift = if self.float(13) != 0.0 {
            ((self.float(7) * 0.5) * (self.float(13) / 45.0)) * (depth / self.float(6))
        } else {
            0.0
        };
        let relative = depth / self.float(6);
        let vertical = ((self.float(base + 1) - y) * ratio) + offset;
        let horizontal = (x - (shift + self.float(base))) * ratio;
        let scale_y = (self.float(10) / (relative * self.float(8))) / self.float(18);
        let scale_x = (self.float(9) / (relative * self.float(7))) / self.float(17);
        [
            (scale_x * horizontal) + self.float(15),
            ((scale_y * vertical) + self.float(16)) + ((reference - depth) * self.float(11)),
            0.0,
        ]
    }
}

/// Projected screen placement and attenuation for a world-space scene object
/// (see [`CameraHost::project_object`] and [`Camera::project_object`]).
// Produced by type-3 (0x14004ef40) and legacy type-1/type-2 camera projections.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ObjectProjection {
    /// Projected screen coordinates `[x, y]` of the object's origin.
    // Output +0/+4.
    pub position: [f32; 2],
    /// View depth `z - camera.z` (the draw queue key additionally adds the draw state's depth bias).
    // Output +8.
    pub depth: f32,
    /// Perspective scale factor for a unit-scale top-level object (`(reference / depth)^2` for
    /// camera types `2` and `3`; a depth-delta scale formula for camera type `1`).
    // Output +12/+16.
    pub scale: f32,
    /// Near-plane opacity factor applied as `fade / 255`: `255` at depth `>= 10.0` (ramping from
    /// depth `9.0`) for camera types `2` and `3`, or `255` at depth `>= 0.5` (ramping from
    /// depth `0.0`) for camera type `1`.
    // Output +20.
    pub fade: i32,
}

impl Camera {
    /// Whether this camera is enabled for rendering (checked for camera 1's mode-3 queue; camera 0
    /// is drawn regardless).
    // +148: camera 1's queue 6 is drawn only while set (0x14004eca0).
    pub fn enabled(&self) -> bool {
        self.words[37] != 0
    }
    /// Camera post-process effect selector (nonzero renders the camera's queue into an effect target first).
    // +152 (0x209c): 0x14004ecc0 in 0x140015fc0.
    pub fn effect(&self) -> u32 {
        self.words[38]
    }
    /// Computes the draw-queue depth key `(bias + z) - camera_z` for any camera type.
    ///
    /// Only objects with keys strictly greater than `0.0` (and not `NaN`) are enqueued;
    /// skipped parents also skip their children.
    // 0x14003de80 -> 0x14004ef30(0x14001f360): (draw +108 + z) - camera z (+12).
    pub fn queue_key(&self, z: f32, bias: f32) -> f32 {
        (bias + z) - self.float(3)
    }
    /// Projects a world-space point through a type-3 camera using the given vertical `offset` and `reference` depth.
    ///
    /// Returns `Ok(None)` for objects at depth `<= 9.0` (or `NaN`). Camera types other than `3` return `Err`.
    // 0x14004ef40 for camera type 3 (+0): offset = draw +64, reference = draw +60.
    pub fn project_object(
        &self,
        world: [f32; 3],
        offset: f32,
        reference: f32,
    ) -> Result<Option<ObjectProjection>, &'static str> {
        if self.words[0] != 3 {
            return Err("camera projection types other than 3 are not verified");
        }
        let depth = world[2] - self.float(3);
        if depth.is_nan() || depth <= 9.0 {
            return Ok(None);
        }
        let [x, y, _] = self.project(0, world, offset, reference);
        let ratio = reference / depth;
        let fade = if depth >= 10.0 {
            255
        } else {
            truncate((depth - 9.0) * 256.0)
        };
        Ok(Some(ObjectProjection {
            position: [x, y],
            depth,
            scale: ratio * ratio,
            fade,
        }))
    }
}

/// Independently selected runtime behavior, constructor values and wire format.
#[derive(Debug, Clone, Copy)]
struct CameraConfig {
    object_projection: ObjectProjectionSet,
    interpolate_roll: bool,
    default_height: f32,
    default_center_y: f32,
    snapshot_format: CameraSnapshotFormat,
}

impl Default for CameraConfig {
    fn default() -> Self {
        Self {
            object_projection: ObjectProjectionSet::Type3,
            interpolate_roll: false,
            default_height: 612.0,
            default_center_y: 306.0,
            snapshot_format: CameraSnapshotFormat::V3,
        }
    }
}

impl CameraConfig {
    fn for_profile(profile: &crate::profile::EngineProfile) -> Self {
        use crate::profile::{InspectedBuild, Semantics, VariantId};

        match profile.inspected_build() {
            // PURIRING: constructor 0x422200, projection 0x422430, writer 0x422280.
            // Runtime motion uses our normalized layout; native words 15+ are motion,
            // not the screen center and scale introduced in later versions.
            Some(InspectedBuild::Cmvs20070119) => Self {
                object_projection: ObjectProjectionSet::Type1,
                interpolate_roll: false,
                default_height: 614.0,
                default_center_y: 307.0,
                snapshot_format: CameraSnapshotFormat::V1,
            },
            // Constructor 0x42dc10, projection 0x42df60, snapshot 0x42dca0.
            // ASUNANA: 0x42fcf0 / 0x430200, with independent v3 writer 0x42fd80.
            Some(
                build @ (InspectedBuild::Cmvs20071117
                | InspectedBuild::Cmvs20080903
                | InspectedBuild::Cmvs20090815
                | InspectedBuild::Cmvs20100314),
            ) => Self {
                interpolate_roll: false,
                object_projection: match build {
                    InspectedBuild::Cmvs20090815 | InspectedBuild::Cmvs20100314 => {
                        ObjectProjectionSet::Types1And2And3
                    }
                    _ => ObjectProjectionSet::Types1And2,
                },
                default_height: 614.0,
                default_center_y: 307.0,
                snapshot_format: match build {
                    InspectedBuild::Cmvs20080903
                    | InspectedBuild::Cmvs20090815
                    | InspectedBuild::Cmvs20100314 => CameraSnapshotFormat::V3,
                    _ => CameraSnapshotFormat::V2,
                },
            },
            _ => Self {
                interpolate_roll: profile.semantics(0x7d)
                    == Semantics::Variant(VariantId::CameraMoveRoll),
                ..Self::default()
            },
        }
    }

    fn default_camera(self) -> Camera {
        let mut camera = Camera::default();
        camera.set(10, self.default_height);
        camera.set(16, self.default_center_y);
        camera
    }
}

#[derive(Debug, Clone, Copy)]
enum ObjectProjectionSet {
    Type1,
    Types1And2,
    Types1And2And3,
    Type3,
}

impl ObjectProjectionSet {
    fn project(
        self,
        camera: &Camera,
        world: [f32; 3],
        offset: f32,
        reference: f32,
    ) -> Result<Option<ObjectProjection>, &'static str> {
        match self {
            Self::Type1 if camera.words[0] != 1 => {
                Err("only camera projection type 1 is verified for this profile")
            }
            Self::Type1 => project_types_1_2(camera, world, offset, reference),
            Self::Types1And2 => project_types_1_2(camera, world, offset, reference),
            Self::Types1And2And3 if camera.words[0] != 3 => {
                project_types_1_2(camera, world, offset, reference)
            }
            Self::Type3 | Self::Types1And2And3 => camera.project_object(world, offset, reference),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CameraSnapshotFormat {
    V1,
    V2,
    V3,
}

/// cmvs-20071117 x86: 0x410c10 -> 0x42df60, projection types 1 and 2.
fn project_types_1_2(
    camera: &Camera,
    [x, y, z]: [f32; 3],
    offset: f32,
    reference: f32,
) -> Result<Option<ObjectProjection>, &'static str> {
    if camera.words[0] == 2 {
        return Ok(project_type_two(camera, [x, y, z], offset, reference));
    }
    if camera.words[0] != 1 {
        return Err("camera projection types other than 1 and 2 are not verified for this profile");
    }
    let depth = z - camera.float(3);
    if depth.is_nan() || depth <= 0.0 {
        return Ok(None);
    }
    // Keep the x87 expression order and explicit single-precision spills.
    // f64 intermediates model this branch; no claim of full x87 bit equivalence.
    let delta = ((f64::from(reference) - f64::from(depth)) * 0.5) as f32;
    let scale = if reference == depth {
        1.0
    } else if delta < 0.0 {
        let denominator = delta.abs() + 1.0;
        (1.0 / f64::from(denominator)) as f32
    } else {
        delta + 1.0
    };
    let fade = if depth >= 0.5 {
        255
    } else {
        crate::vm::evaluate::truncate(depth * 512.0)
    };
    let f = |i| f64::from(camera.float(i));
    let half = (f(6) * 0.5) as f32;
    let gap = ((f(6) - f64::from(depth)) * 0.5) as f32;
    let perspective = 1.0 / ((f64::from(half) - f64::from(gap)) / f64::from(half));
    let horizontal = ((f64::from(x) - f(1)) * perspective) as f32;
    let horizontal_scale = (f(9) / f(7)) as f32;
    let screen_x = (f64::from(horizontal) * f64::from(horizontal_scale) + f(9) * 0.5) as f32;
    let vertical = ((f(2) - f64::from(y)) * perspective) as f32;
    let vertical_scale = (f(10) / f(8)) as f32;
    let screen_y = ((f64::from(vertical) + f64::from(offset)) * f64::from(vertical_scale)
        + f(10) * 0.5) as f32;
    let screen_y = (f64::from(screen_y) + (f64::from(reference) - f64::from(depth)) * f(11)) as f32;
    Ok(Some(ObjectProjection {
        position: [screen_x, screen_y],
        depth,
        scale,
        fade,
    }))
}

fn project_type_two(
    camera: &Camera,
    [x, y, z]: [f32; 3],
    offset: f32,
    reference: f32,
) -> Option<ObjectProjection> {
    let depth = z - camera.float(3);
    if depth.is_nan() || depth <= 9.0 {
        return None;
    }
    let f = |i| f64::from(camera.float(i));
    let shift = if camera.float(13) == 0.0 {
        0.0
    } else {
        let half = (f(7) * 0.5) as f32;
        (f64::from(half) * (f(13) / 45.0) * (f64::from(depth) / f(6))) as f32
    };
    let ratio = (f64::from(reference) / f64::from(depth)) as f32;
    let scale = (f64::from(ratio) * f64::from(ratio)) as f32;
    let relative = (f64::from(depth) / f(6)) as f32;
    let horizontal_scale = (f(9) / (f64::from(relative) * f(7))) as f32;
    let horizontal = ((f64::from(x) - (f(1) + f64::from(shift))) * f64::from(ratio)) as f32;
    let screen_x = (f64::from(horizontal_scale) * f64::from(horizontal) + f(15)) as f32;
    let vertical = (f64::from(ratio) * (f(2) - f64::from(y))) as f32;
    let vertical_scale = (f(10) / f(8)) as f32;
    let screen_y =
        ((f64::from(vertical) + f64::from(offset)) * f64::from(vertical_scale) + f(16)) as f32;
    let screen_y = (f64::from(screen_y)
        + (f64::from(reference) - f64::from(depth) + f64::from(0.3f32)) * f(11))
        as f32;
    Some(ObjectProjection {
        position: [screen_x, screen_y],
        depth,
        scale,
        fade: if depth >= 10.0 {
            255
        } else {
            crate::vm::evaluate::truncate((depth - 9.0) * 256.0)
        },
    })
}

/// `(float)(int)(v * 100) / 100` as 0x14004ed10 computes it with cvttss2si.
fn hundredths(value: f32) -> f32 {
    truncate(value * 100.0) as f32 / 100.0
}

#[derive(Debug, Clone)]
pub struct CameraHost {
    config: CameraConfig,
    screen_size: crate::render::viewport::ScreenSize,
    cameras: [Camera; CAMERAS],
    views: [DeviceView; CAMERAS],
}

impl Default for CameraHost {
    fn default() -> Self {
        Self::with_config(CameraConfig::default())
    }
}

impl CameraHost {
    pub fn for_profile(profile: &crate::profile::EngineProfile) -> Self {
        Self::with_config(CameraConfig::for_profile(profile))
    }

    fn with_config(config: CameraConfig) -> Self {
        Self {
            config,
            screen_size: Default::default(),
            cameras: std::array::from_fn(|_| config.default_camera()),
            views: std::array::from_fn(DeviceView::new),
        }
    }

    /// Select only projection semantics bound to this host's engine profile.
    pub fn project_object(
        &self,
        index: usize,
        world: [f32; 3],
        offset: f32,
        reference: f32,
    ) -> Result<Option<ObjectProjection>, &'static str> {
        let camera = self.camera(index).ok_or("invalid projection camera")?;
        self.config
            .object_projection
            .project(camera, world, offset, reference)
    }

    pub(crate) fn set_screen_size(&mut self, size: crate::render::viewport::ScreenSize) {
        self.screen_size = size;
    }
    /// 0x14004e760 resets the camera parameters and motion, leaving padding alone.
    pub(crate) fn reset(&mut self) {
        for view in &mut self.views {
            view.reset();
        }
        for camera in &mut self.cameras {
            let retained = [19, 20, 37, 38, 39].map(|i| camera.words[i]);
            *camera = self.config.default_camera();
            for (i, value) in [19, 20, 37, 38, 39].into_iter().zip(retained) {
                camera.words[i] = value;
            }
        }
    }
    pub fn camera(&self, index: usize) -> Option<&Camera> {
        self.cameras.get(index)
    }
    /// Returns `true` while camera 0 has an active interpolation move running.
    // Camera 0 +84 (0x206a).
    pub fn moving(&self) -> bool {
        self.cameras[0].words[MOVING] != 0
    }
    /// Advances camera and 3D view motion by `delta` milliseconds.
    // Last part of main frame update 0x140015900 (camera 0 then camera 1).
    pub fn advance_frame(&mut self, delta: u32) {
        for camera in &mut self.cameras {
            camera.advance_move(delta, self.config.interpolate_roll);
        }
        self.advance_view(delta);
    }

    /// 0x206b/0x206c/0x206d -> 0x14004f5b0/0x14004f680/0x14004f820.
    /// KUNADO 0x207d / 0x140095c50 -> 0x1400622b0 adds a flag and roll to XYZ.
    fn start_move(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let fail = |why| error(pc, command + 0x2000, why);
        let names = argument_names(command);
        let mut args = [0; 7];
        for (i, name) in names.iter().enumerate() {
            args[i] = call.argument((i + 1) * 4, name)?;
        }
        let roll = command == 0x7d;
        let max_mode = if roll { 2 } else { 1 };
        if args[0] > max_mode {
            return Err(fail("camera motion interpolation mode is not implemented"));
        }
        let mut target: [u32; 3] = self.cameras[0].words[1..4].try_into().expect("XYZ");
        let axes: &[usize] = match command {
            0x6b => &[0, 2],
            0x6c | 0x7d => &[0, 1, 2],
            0x6e => &[0],
            _ => &[1],
        };
        let quantize = |bits| hundredths(f32::from_bits(bits)).to_bits();
        let coordinates = if roll { &args[2..5] } else { &args[1..] };
        for (&axis, &value) in axes.iter().zip(coordinates) {
            target[axis] = quantize(value);
        }
        call.complete(0x4000 | (names.len() * 4) as u16)?;
        self.commit_move(target, args[0], args[names.len() - 1]);
        if roll {
            let words = &mut self.cameras[0].words;
            words[22] |= MOVE_ROLL | (args[0] << 24);
            if args[1] != 0 {
                words[22] |= ROLL_FLAG;
            }
            words[28] = quantize(args[5]);
        }
        Ok(())
    }

    fn commit_move(&mut self, target: [u32; 3], mode: u32, duration: u32) {
        let camera = &mut self.cameras[0];
        camera.words[22] = mode * 0x00010101;
        camera.words[23..26].copy_from_slice(&target);
        camera.words.copy_within(12..15, 26);
        camera.words[29] = duration;
        camera.words.copy_within(1..4, 30);
        camera.words.copy_within(12..15, 33);
        camera.words[36] = 0;
        camera.words[MOVING] = 1;
    }

    /// 0x2287 / type 4 of 0x140014b10: immediate XYZ on finish/zero duration,
    /// otherwise the same three-axis move as 0x206c. Immediate writes retain old motion.
    pub(crate) fn sequence_move(
        &mut self,
        xyz: [u32; 3],
        mode: u32,
        duration: u32,
        finish: bool,
        pc: usize,
    ) -> Result<(), DecodeError> {
        let target = xyz.map(|bits| hundredths(f32::from_bits(bits)).to_bits());
        if finish || duration == 0 {
            self.cameras[0].words[1..4].copy_from_slice(&target);
        } else {
            if mode > 1 {
                return Err(error(
                    pc,
                    0x2287,
                    "camera motion interpolation mode is not implemented",
                ));
            }
            self.commit_move(target, mode, duration);
        }
        Ok(())
    }

    /// Handles a pending camera-0 move wait command (`0x2069`) if one is active on `vm`.
    // 0x2069 / 0x14006fd90: uses 0x4004 / 0xa000 / 0xc004.
    pub fn try_wait_move(
        &mut self,
        vm: &mut Machine,
        gate: SkipGate,
        input: &mut ActionInput,
    ) -> Result<Option<Step>, DecodeError> {
        let Some((pc, 0x69)) = vm.pending_system() else {
            return Ok(None);
        };
        self.handle_wait_move(&mut Call::new(vm, pc, 0x69), gate, input)
            .map(|flow| Some(flow.wait_step()))
    }

    pub(crate) fn handle_wait_move(
        &mut self,
        call: &mut Call<'_>,
        gate: SkipGate,
        input: &mut ActionInput,
    ) -> Result<Flow, DecodeError> {
        let skippable = call.argument(4, "skippable")? != 0;
        if !self.moving() {
            let flow = call.finish(0x4004)?;
            call.vm
                .state_mut()
                .set_system_integer(0, 0)
                .expect("result 0 exists");
            return Ok(flow);
        }
        let immediate = !gate.effects || input.skip_held() || gate.skip;
        let released = skippable && !immediate && input.released(0);
        if skippable && (immediate || released) {
            let flow = call.finish(0xc004)?;
            if released {
                input.consume(0);
            }
            call.vm
                .state_mut()
                .set_system_integer(0, 1)
                .expect("result 0 exists");
            self.cameras[0].stop_move(true);
            return Ok(flow);
        }
        let flow = call.wait(4)?;
        call.vm
            .state_mut()
            .set_system_integer(0, 0)
            .expect("result 0 exists");
        Ok(flow)
    }

    pub(crate) fn handle(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        if matches!(call.command, 0x260..=0x264) {
            return self.set_view(call);
        }
        if matches!(call.command, 0x270 | 0x272..=0x274) {
            return self.view_motion(call);
        }
        // 0x206e only through the cmvs-20070119 variant (0x434960 -> 0x422780: X only).
        if matches!(call.command, 0x6b..=0x6e | 0x7d) {
            return self.start_move(call);
        }
        if matches!(call.command, 0x6a) {
            // 0x206a / 0x14006fe80 -> camera 0 (0x140027070) -> 0x14004f5a0.
            // No stack parameters: return only the boolean of camera +84.
            let result = u32::from(self.moving());
            call.complete(0x4000)?;
            call.vm
                .state_mut()
                .set_system_integer(0, result)
                .expect("result 0 exists");
            return Ok(());
        }
        if matches!(call.command, 0x126) {
            // 0x2126 / 0x1400756f0: no stack parameters; results 1/2 = device +24/+28
            // (0x140027020/0x140027030). Only startup code (0x140010370/0x140011320) sets
            // them from cmvs.cfg; use the same logical canvas as rendering and input.
            call.complete(0x4000)?;
            for (slot, value) in [1, 2].into_iter().zip(self.screen_size.pixels()) {
                call.vm
                    .state_mut()
                    .set_system_integer(slot, value)
                    .expect("results 1/2 exist");
            }
            return Ok(());
        }
        if call.command == 0x56 {
            return self.project_query(call);
        }

        let op = command + 0x2000;
        let fail = |why| error(pc, op, why);
        // Commands 0x2060..0x2065 address camera 0 directly and take one argument less.
        let indexed = !(0x60..=0x65).contains(&command) && command != 0x68;
        let values = match command {
            0x58 | 0x5a | 0x60 | 0x62 => 3,
            0x59 | 0x5d | 0x61 | 0x65 | 0x67 => 2,
            _ => 1,
        };
        let count = values + usize::from(indexed);
        let mut args = Vec::with_capacity(count);
        for i in 1..=count {
            args.push(call.argument(i * 4, argument_names(call.command)[i - 1])?);
        }
        if command == 0x68 {
            // 0x2068 / 0x14006fd50 -> 0x14004f550: zero cancels, nonzero finishes.
            call.complete(0x4004)?;
            self.cameras[0].stop_move(args[0] != 0);
            return Ok(());
        }
        let camera = if indexed {
            // 0x140027090 indexes the screen object's pointers without a bound; only
            // indices 0 and 1 are cameras.
            usize::try_from(args.remove(0))
                .ok()
                .filter(|index| *index < CAMERAS)
                .ok_or_else(|| fail("camera index outside 0..1"))?
        } else {
            0
        };
        let f = |i: usize| f32::from_bits(args[i]);
        call.complete(0x4000 | (count * 4) as u16)?;
        let target = &mut self.cameras[camera];
        match command {
            // 0x14004ecd0: +28, +32, +24.
            0x58 | 0x60 => {
                target.set(7, f(0));
                target.set(8, f(1));
                target.set(6, f(2));
            }
            // 0x14004ece0: +36, +40 and their halves at +60, +64.
            0x59 | 0x61 => {
                target.set(9, f(0));
                target.set(10, f(1));
                target.set(15, f(0) * 0.5);
                target.set(16, f(1) * 0.5);
            }
            // 0x14004ed10: +4, +8, +12 in hundredths.
            0x5a | 0x62 => {
                for i in 0..3 {
                    target.set(1 + i, hundredths(f(i)));
                }
            }
            // 0x14004ed90: +56 = (|(int)(v * 100)| % 36000) / 100, an angle in degrees.
            0x5b | 0x63 => {
                let centi = truncate(f(0) * 100.0).wrapping_abs();
                target.set(14, (centi % 36000) as f32 / 100.0);
            }
            // 0x14004ede0: +44.
            0x5c | 0x64 => target.set(11, f(0)),
            // 0x14004ed70: +60, +64.
            0x5d | 0x65 => {
                target.set(15, f(0));
                target.set(16, f(1));
            }
            // 0x14002e840 / 0x14004ecb0 / 0x14004edf0: integers at +148, +0, +156.
            0x5e => target.words[37] = args[0],
            // 0x209c / 0x14006f9e0 -> 0x140019f80: integer at +152.
            0x9c => target.words[38] = args[0],
            0x5f => target.words[0] = args[0],
            0x66 => target.words[39] = args[0],
            // 0x14004ed80: +68, +72.
            0x67 => {
                target.set(17, f(0));
                target.set(18, f(1));
            }
            _ => unreachable!("matched above"),
        }
        Ok(())
    }

    /// 0x2056 / 0x14006fa20: SP-4 camera, SP-8 query mode, SP-12..20 XYZ,
    /// SP-24 vertical offset, SP-28 reference depth. Returns 0x401c and writes only
    /// integer system results 1..3 with cvttss2si (including its indefinite i32 value).
    fn project_query(&self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let fail = |why| error(pc, 0x2056, why);
        let mut args = [0; 7];
        for (i, arg) in args.iter_mut().enumerate() {
            *arg = call.argument(4 * (i + 1), argument_names(call.command)[i])?;
        }
        let camera = self
            .cameras
            .get(args[0] as usize)
            .ok_or_else(|| fail("camera index outside 0..1"))?;
        let point = camera.project(
            args[1],
            [args[2], args[3], args[4]].map(f32::from_bits),
            f32::from_bits(args[5]),
            f32::from_bits(args[6]),
        );
        let result = point.map(truncate);
        call.complete(0x401c)?;
        for (index, value) in (1..=3).zip(result) {
            call.vm
                .state_mut()
                .set_system_integer(index, value as u32)
                .expect("system results 1..3 exist");
        }
        Ok(())
    }
}

impl CameraHost {
    pub(crate) fn saved(&self, index: usize) -> Vec<u8> {
        self.config.snapshot_format.encode(&self.cameras[index])
    }

    pub(crate) fn restore(&mut self, index: usize, record: &[u8]) -> Result<(), &'static str> {
        self.config.snapshot_format.restore(
            &mut self.cameras[index],
            record,
            self.config.interpolate_roll,
        )
    }
}

impl CameraSnapshotFormat {
    /// Records 0x880/0x881, writer 0x14004e7f0: version 3, words 37..39, then by the mode in
    /// word 39 the base words 0..14 (mode 0 and 1) and the motion words 21..36 (mode 1),
    /// then words 15..18. A running move saves its targets as the base words.
    fn encode(self, camera: &Camera) -> Vec<u8> {
        let w = &camera.words;
        if self == Self::V1 {
            // 0x422280: only the first 15 native words, with XYZ targets if moving.
            let mut base: [u32; 15] = w[..15].try_into().unwrap();
            if w[MOVING] != 0 {
                base[1..4].copy_from_slice(&w[23..26]);
            }
            let mut out = 1u16.to_le_bytes().to_vec();
            for word in base {
                out.extend(word.to_le_bytes());
            }
            return out;
        }
        if self == Self::V2 {
            // 0x42dca0: v2, words 37/38, base 0..14 snapped to move targets,
            // then center 15/16. It never persists a running move or scale 17/18.
            let mut camera = camera.clone();
            camera.stop_move(true);
            let mut out = 2u16.to_le_bytes().to_vec();
            for word in w[37..39].iter().chain(&camera.words[..17]) {
                out.extend(word.to_le_bytes());
            }
            return out;
        }
        let mut out = 3u16.to_le_bytes().to_vec();
        let mut put = |words: &[u32]| {
            for word in words {
                out.extend(word.to_le_bytes());
            }
        };
        put(&w[37..40]);
        let mut base: [u32; 15] = w[..15].try_into().unwrap();
        match w[39] {
            0 => {
                if w[MOVING] != 0 {
                    base[1..4].copy_from_slice(&w[23..26]);
                    for (bit, target, source) in [(31, 12, 26), (30, 13, 27), (29, 14, 28)] {
                        if w[22] >> bit & 1 != 0 {
                            base[target] = w[source];
                        }
                    }
                }
                put(&base);
            }
            1 => {
                let mut motion: [u32; 16] = w[21..37].try_into().unwrap();
                if motion[0] != 0 {
                    motion[15] = 0;
                    motion[0] = 1;
                    base[1..4].copy_from_slice(&w[30..33]);
                    for (bit, target, source) in [(31, 12, 33), (30, 13, 34), (29, 14, 35)] {
                        if w[22] >> bit & 1 != 0 {
                            base[target] = w[source];
                        }
                    }
                } else {
                    motion = [0; 16];
                }
                put(&base);
                put(&motion);
            }
            _ => {}
        }
        put(&w[15..19]);
        out
    }

    /// Reader 0x14004ea90 for version 3; retains words 19/20.
    /// Version 2 (0x42dca0 writer) restores a stationary camera without scale fields.
    fn restore(
        self,
        camera: &mut Camera,
        record: &[u8],
        interpolate_roll: bool,
    ) -> Result<(), &'static str> {
        if self == Self::V1 {
            if record.len() != 62 || record[..2] != [1, 0] {
                return Err("unsupported v1 camera snapshot version or size");
            }
            let mut restored = Camera::default();
            for (word, bytes) in restored.words[..15]
                .iter_mut()
                .zip(record[2..].as_chunks::<4>().0)
            {
                *word = u32::from_le_bytes(*bytes);
            }
            restored.set(16, 307.0);
            *camera = restored;
            return Ok(());
        }
        if self == Self::V2 {
            if record.len() != 78 || record[..2] != [2, 0] {
                return Err("unsupported v2 camera snapshot version or size");
            }
            let words: Vec<_> = record[2..]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| u32::from_le_bytes(*b))
                .collect();
            *camera = Camera::default();
            camera.words[37..39].copy_from_slice(&words[..2]);
            camera.words[..17].copy_from_slice(&words[2..]);
            camera.words[21..37].fill(0);
            return Ok(());
        }
        let words: Vec<u32> = record
            .get(2..)
            .filter(|_| record.len() % 4 == 2 && record[..2] == [3, 0])
            .ok_or("unsupported camera record version")?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| u32::from_le_bytes(*b))
            .collect();
        let (body, expected) = match words.get(2) {
            Some(0) => (15, 22),
            Some(1) => (31, 38),
            Some(_) => (0, 7),
            None => return Err("truncated camera record"),
        };
        if words.len() != expected {
            return Err("camera record length disagrees with its mode");
        }
        // Only 0x207d emits the packed cosine mode with optional bit 26.
        if body == 31
            && words[18] != 0
            && words[19] & 0x00fe_fefe != 0
            && !(interpolate_roll && words[19] & !ROLL_FLAG == MOVE_ROLL | 0x0202_0202)
        {
            return Err("unsupported saved camera interpolation mode");
        }
        let camera = &mut camera.words;
        camera[37..40].copy_from_slice(&words[..3]);
        if body != 0 {
            camera[..15].copy_from_slice(&words[3..18]);
            if body == 31 {
                camera[21..37].copy_from_slice(&words[18..34]);
            } else {
                camera[21..37].fill(0);
            }
        }
        camera[15..19].copy_from_slice(&words[3 + body..7 + body]);
        Ok(())
    }
}

fn argument_names(command: u16) -> &'static [&'static str] {
    match command {
        0x56 => &[
            "camera index",
            "query mode",
            "x",
            "y",
            "z",
            "vertical offset",
            "reference depth",
        ],
        0x58 => &["camera index", "width", "height", "reference depth"],
        0x59 => &["camera index", "width", "height"],
        0x5a => &["camera index", "x", "y", "z"],
        0x5b => &["camera index", "angle"],
        0x5c => &["camera index", "depth offset"],
        0x5d => &["camera index", "center x", "center y"],
        0x5e => &["camera index", "enabled"],
        0x5f => &["camera index", "type"],
        0x60 => &["width", "height", "reference depth"],
        0x61 => &["width", "height"],
        0x62 | 0x260 => &["x", "y", "z"],
        0x63 => &["angle"],
        0x64 => &["depth offset"],
        0x65 => &["center x", "center y"],
        0x66 => &["camera index", "snapshot mode"],
        0x67 => &["camera index", "scale x", "scale y"],
        0x68 => &["finish"],
        0x6a | 0x126 => &[],
        0x6b => &["mode", "x", "z", "duration"],
        0x6c => &["mode", "x", "y", "z", "duration"],
        0x6d => &["mode", "y", "duration"],
        0x6e => &["mode", "x", "duration"],
        0x7d => &["mode", "roll flag", "x", "y", "z", "roll", "duration"],
        0x9c => &["camera index", "effect"],
        0x261 => &["angle x"],
        0x262 => &["angle y"],
        0x263 => &["angle z"],
        0x264 => &["field of view"],
        _ => unreachable!("registered camera argument schema"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kunado_snapshot_restarts_cosine_roll_without_enabling_it_for_base_cameras() {
        let profile = crate::profile::Registry::builtin()
            .profile("cmvs-20211006")
            .unwrap();
        let mut host = CameraHost::for_profile(profile);
        let camera = &mut host.cameras[0];
        camera.words[39] = 1;
        camera.words[MOVING] = 1;
        camera.words[22] = 0x2602_0202;
        camera.words[29] = 2000;
        camera.set(35, 180.0);
        host.advance_frame(1000);
        let midway = host.camera(0).unwrap().float(14);
        let record = host.saved(0);
        assert!(CameraHost::default().restore(0, &record).is_err());
        host.restore(0, &record).unwrap();
        assert_eq!(host.camera(0).unwrap().float(14), 180.0);
        host.advance_frame(1000);
        assert_eq!(host.camera(0).unwrap().float(14), midway);
    }

    #[test]
    fn v3_restore_rejects_unknown_axis_modes_before_replacing_camera() {
        let mut source = Camera::default();
        source.words[39] = 1;
        source.words[MOVING] = 1;
        let mut target = Camera::default();
        let original = target.words;
        for shift in [0, 8, 16] {
            source.words[22] = 2 << shift;
            let record = CameraSnapshotFormat::V3.encode(&source);
            assert!(
                CameraSnapshotFormat::V3
                    .restore(&mut target, &record, false)
                    .is_err()
            );
            assert_eq!(target.words, original);
        }
    }

    #[test]
    fn puriring_projects_type_one_and_saves_native_v1_camera() {
        let profile = crate::profile::Registry::builtin()
            .profile("cmvs-20070119")
            .unwrap();
        let mut host = CameraHost::for_profile(profile);
        let projected = host
            .project_object(0, [0.0, 3.0, 10.0], 0.0, 10.0)
            .unwrap()
            .unwrap();
        assert_eq!(projected.position, [512.0, 307.0]);
        assert_eq!(projected.scale, 1.0);
        assert_eq!(projected.fade, 255);
        assert!(
            host.project_object(0, [0.0, 3.0, 0.0], 0.0, 10.0)
                .unwrap()
                .is_none()
        );
        host.cameras[0].words[0] = 2;
        assert!(host.project_object(0, [0.0, 3.0, 10.0], 0.0, 10.0).is_err());
        host.reset();
        let w = &mut host.cameras[0].words;
        w[MOVING] = 1;
        w[23..26].copy_from_slice(&[1f32.to_bits(), 2f32.to_bits(), 3f32.to_bits()]);
        let before = host.cameras[0].clone();
        let record = host.saved(0);
        assert_eq!(record.len(), 62);
        assert_eq!(&record[..2], &[1, 0]);
        assert_eq!(host.cameras[0], before);
        host.restore(0, &record).unwrap();
        assert_eq!(&host.cameras[0].words[1..4], &before.words[23..26]);
        assert_eq!(host.cameras[0].words[MOVING], 0);
        assert_eq!(host.saved(0), record);
        assert!(host.restore(0, &record[..61]).is_err());
        assert!(CameraHost::default().restore(0, &record).is_err());
    }

    #[test]
    fn projection_defaults_and_snapshot_format_are_independent() {
        // Synthetic combination: no engine build is inferred to support it.
        let mut host = CameraHost::with_config(CameraConfig {
            object_projection: ObjectProjectionSet::Type3,
            interpolate_roll: false,
            default_height: 700.0,
            default_center_y: 350.0,
            snapshot_format: CameraSnapshotFormat::V2,
        });
        for camera in &host.cameras {
            assert_eq!(camera.float(10), 700.0);
            assert_eq!(camera.float(16), 350.0);
        }
        host.cameras[0].words[0] = 3;
        let point = [1.0, 2.0, 20.0];
        let expected = host.cameras[0].project_object(point, 0.5, 20.0).unwrap();
        assert!(expected.is_some());
        assert_eq!(host.project_object(0, point, 0.5, 20.0), Ok(expected));
        let record = host.saved(0);
        assert_eq!(&record[..2], &[2, 0]);
        assert_eq!(record.len(), 78);
        host.restore(0, &record).unwrap();
        assert_eq!(host.project_object(0, point, 0.5, 20.0), Ok(expected));
        assert_eq!(host.saved(0), record);

        host.cameras[0].set(10, 1.0);
        host.cameras[0].set(16, 2.0);
        host.reset();
        assert_eq!(host.cameras[0].float(10), 700.0);
        assert_eq!(host.cameras[0].float(16), 350.0);
        host.cameras[0].words[0] = 3;
        assert_eq!(host.project_object(0, point, 0.5, 20.0), Ok(expected));
        assert_eq!(host.saved(0), record);
    }

    #[test]
    fn type_1_2_defaults_survive_reset_and_type_two_uses_the_horizontal_shift() {
        let profile = crate::profile::Registry::builtin()
            .profile("cmvs-20071117")
            .unwrap();
        let mut host = CameraHost::for_profile(profile);
        assert_eq!(host.camera(0).unwrap().float(10), 614.0);
        host.cameras[0].words[10] = 1.0f32.to_bits();
        host.reset();
        assert_eq!(host.camera(0).unwrap().float(10), 614.0);
        assert_eq!(host.camera(0).unwrap().float(16), 307.0);
        let mut camera = Camera::default();
        camera.words[0] = 2;
        for (i, value) in [
            (2, 0.0f32),
            (7, 8.0),
            (8, 4.0),
            (9, 8.0),
            (10, 4.0),
            (11, 0.0),
            (13, 45.0),
            (15, 4.0),
            (16, 2.0),
        ] {
            camera.words[i] = value.to_bits();
        }
        assert_eq!(
            project_types_1_2(&camera, [2.0, 1.0, 20.0], 0.5, 20.0)
                .unwrap()
                .unwrap()
                .position,
            [1.0, 1.5]
        );
        assert_eq!(CameraHost::default().camera(0).unwrap().float(10), 612.0);
    }

    #[test]
    fn v2_camera_snapshot_snaps_targets_without_saving_live_motion() {
        let profile = crate::profile::Registry::builtin()
            .profile("cmvs-20071117")
            .unwrap();
        let mut host = CameraHost::for_profile(profile);
        let w = &mut host.cameras[0].words;
        w[21] = 1;
        w[22] = 0x80000000;
        w[23..26].copy_from_slice(&[1f32.to_bits(), 2f32.to_bits(), 3f32.to_bits()]);
        w[26] = 4f32.to_bits();
        w[37..39].copy_from_slice(&[7, 8]);
        let before = host.cameras[0].clone();
        let record = host.saved(0);
        assert_eq!(record.len(), 78);
        assert_eq!(&record[..10], &[2, 0, 7, 0, 0, 0, 8, 0, 0, 0]);
        assert_eq!(host.cameras[0], before);
        host.restore(0, &record).unwrap();
        assert_eq!(&host.cameras[0].words[1..4], &before.words[23..26]);
        assert_eq!(host.cameras[0].words[12], before.words[26]);
        assert_eq!(&host.cameras[0].words[21..37], &[0; 16]);
        assert_eq!(host.saved(0), record);
        assert!(CameraHost::default().restore(0, &record).is_err());
        assert!(host.restore(0, &record[..77]).is_err());
    }

    #[test]
    fn projection_uses_alternate_position_only_for_query_mode_one_during_move() {
        let mut camera = Camera::default();
        camera.words[0] = 3;
        for (i, value) in [
            (6, 10.0),
            (7, 8.0),
            (8, 6.0),
            (9, 800.0),
            (10, 600.0),
            (11, 1.5),
            (13, 45.0),
            (15, 400.0),
            (16, 300.0),
            (17, 2.0),
            (18, 0.5),
            (23, 2.0),
            (24, 3.0),
            (25, 4.0),
        ] {
            camera.set(i, value);
        }
        let point = [10.0, -1.0, 24.0];
        let original = camera.project(0, point, 2.0, 40.0);
        assert_eq!(camera.project(1, point, 2.0, 40.0), original);
        camera.words[MOVING] = 1;
        assert_eq!(camera.project(0, point, 2.0, 40.0), original);
        assert_eq!(camera.project(2, point, 2.0, 40.0), original);
        // Horizontal shift is 8, so x matches camera X + shift; Y is unchanged.
        assert_eq!(camera.project(1, point, 2.0, 40.0), [400.0, 1330.0, 0.0]);
    }
}
