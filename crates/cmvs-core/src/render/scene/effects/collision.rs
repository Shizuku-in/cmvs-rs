//! Type-6 particles and scene-slot collision planes, and the MEMORIA type-7 pool that
//! shares their initializer; executable-bound research semantics.
use super::particles::{hundredth, range as spread};
use crate::{
    host::audio::AudioBackend,
    host::image::{self, ImageSource},
    host::random::CrtRandom,
    render::scene::{DrawState, ObjectImage, SceneHost, SceneObject},
    vm::bytecode::DecodeError,
    vm::dispatch::Call,
};
use std::{collections::BTreeMap, error::Error};

pub type Triangle = [[f32; 3]; 3];

/// Original line/triangle intersection (0x140051240): first intersected plane wins,
/// including below the ray's starting Y. Triangle edges are inclusive.
fn height(triangle: &Triangle, x: f32, z: f32) -> Option<f32> {
    let [a, b, c] = *triangle;
    let subtract = |a: [f32; 3], b: [f32; 3]| std::array::from_fn(|i| a[i] - b[i]);
    let cross = |a: [f32; 3], b: [f32; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    // Keep the original reversed cross product and normalized plane arithmetic.
    let normal = cross(subtract(c, a), subtract(b, a));
    if normal[1] == 0.0 {
        return None;
    }
    let length = dot(normal, normal).sqrt();
    let normal = normal.map(|v| v / length);
    let origin = [x, 35.0, z];
    let t = (normal[1] * (a[1] - origin[1])
        + normal[0] * (a[0] - origin[0])
        + normal[2] * (a[2] - origin[2]))
        / normal[1];
    if !t.is_finite() {
        return None;
    }
    let point = [x, t + 35.0, z];
    for (start, end) in [(a, b), (b, c), (c, a)] {
        let side = cross(subtract(point, start), subtract(end, start));
        let facing = normal[1] * side[1] + normal[0] * side[0] + normal[2] * side[2];
        if !facing.is_finite() || facing < 0.0 {
            return None;
        }
    }
    Some(point[1])
}

// MEMORIA 0x431750/0x431ba0: x87 intermediates with explicit f32 stores.
fn hundredth_x87(value: f64) -> f32 {
    let scaled = value * 100.0;
    let integer = if (-2147483648.0..2147483648.0).contains(&scaled) {
        scaled as i32
    } else {
        i32::MIN
    };
    (f64::from(integer) / 100.0) as f32
}

fn unit(random: &mut CrtRandom) -> f32 {
    random.next_value() as f32 / 32767.0
}
#[derive(Debug, PartialEq, Eq)]
pub struct CollisionParticle {
    /// Packed 11-word particle record (words `0`/`1` active flag and index; raw `f32` bit
    /// patterns in `6..=8` for XYZ, `9` for speed, and `10` for cached contact Y).
    // Native 44-byte record.
    pub words: [u32; 11],
    pub object: SceneObject,
}

/// Pool-wide opacity fade applied to a particle effect.
// MEMORIA type 7 (0x432500 / 0x4322c0): one opacity for the whole pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticleFade {
    /// Fade phase: `0` stays opaque, `1` fades in, `2` fades out.
    // +12: mode byte 2 % 3.
    pub phase: u32,
    /// Delay before fading begins, in milliseconds (configured in 100 ms steps from the mode word).
    // +20: mode byte 1 * 100.
    pub delay: u32,
    /// Fade duration in milliseconds (configured in 100 ms steps from the mode word).
    // +24: mode byte 0 * 100.
    pub duration: u32,
    /// Unclamped milliseconds elapsed since pool creation.
    // Clock minus +28.
    pub elapsed: u32,
    /// Current opacity (`0..=255`) written to every particle on each update.
    // +16.
    pub alpha: u32,
}

impl ParticleFade {
    pub(crate) fn new(mode: u32) -> Self {
        let byte = |i: u32| (mode >> (8 * i)) & 0xff;
        let phase = byte(2) % 3;
        Self {
            phase,
            delay: 100 * byte(1),
            duration: 100 * byte(0),
            elapsed: 0,
            alpha: if phase == 1 { 0 } else { 255 },
        }
    }

    /// Unsigned compares: before the delay a fade-in is clear and a fade-out opaque; a zero
    /// duration finishes at once. The multiply keeps the original 32-bit wrap.
    fn advance(&mut self, delta: u32) {
        self.elapsed = self.elapsed.wrapping_add(delta);
        let fade_in = match self.phase {
            1 => true,
            2 => false,
            _ => return,
        };
        let (before, after) = if fade_in { (0, 255) } else { (255, 0) };
        self.alpha = match self.elapsed.checked_sub(self.delay) {
            None => before,
            Some(t) if t >= self.duration => after,
            Some(t) => {
                let ratio = t.wrapping_mul(255) / self.duration;
                if fade_in {
                    ratio
                } else {
                    255u32.wrapping_sub(ratio)
                }
            }
        };
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct CollisionEffect {
    pub(crate) template: Option<crate::format::snapshot::SavedEffect>,
    x87_arithmetic: bool,
    /// Present for type 7, which never collides.
    pub fade: Option<ParticleFade>,
    pub mode: u32,
    pub parameters: [u32; 2],
    pub pool: SceneObject,
    pub particles: Vec<CollisionParticle>,
}

impl CollisionEffect {
    #[cfg(test)]
    pub(crate) fn new(
        mode: u32,
        parameters: [u32; 2],
        count: u32,
        pool: SceneObject,
        random: &mut CrtRandom,
    ) -> Self {
        Self::new_with_arithmetic(mode, parameters, count, pool, random, false)
    }

    pub(crate) fn new_with_arithmetic(
        mode: u32,
        parameters: [u32; 2],
        count: u32,
        pool: SceneObject,
        random: &mut CrtRandom,
        x87_arithmetic: bool,
    ) -> Self {
        let [base_z, speed] = parameters.map(f32::from_bits);
        let particles = (0..count)
            .map(|index| {
                let mut candidate = random.clone();
                let x = unit(random) * 90.0 - 45.0;
                let z = unit(random) * spread(mode) + base_z;
                let y = unit(random) * 75.0;
                random.next_value(); // Discarded by the original before speed randomization.
                let mut words = [0; 11];
                words[0] = 1;
                words[1] = index;
                words[6] = hundredth(x).to_bits();
                words[7] = hundredth(y).to_bits();
                words[8] = hundredth(z).to_bits();
                let variation = speed * 0.25;
                words[9] = ((unit(random) * variation - variation * 0.5) + speed).to_bits();
                if x87_arithmetic {
                    let unit = |rng: &mut CrtRandom| f64::from(rng.next_value()) / 32767.0;
                    let x = (unit(&mut candidate) * 90.0 - 45.0) as f32;
                    let z =
                        (unit(&mut candidate) * f64::from(spread(mode)) + f64::from(base_z)) as f32;
                    let y = (unit(&mut candidate) * 75.0) as f32;
                    candidate.next_value();
                    words[6] = hundredth_x87(f64::from(x)).to_bits();
                    words[7] = hundredth_x87(f64::from(y)).to_bits();
                    words[8] = hundredth_x87(f64::from(z)).to_bits();
                    let offset = (unit(&mut candidate) * f64::from(variation)
                        - f64::from(variation) * 0.5) as f32;
                    words[9] = (speed + offset).to_bits();
                }
                let mut draw = DrawState::default();
                draw.words[0] = 2;
                draw.words[2..8].copy_from_slice(&[0, 0, 32, 32, 16, 16]);
                draw.words[11..14].copy_from_slice(&words[6..9]);
                draw.words[15] = match mode >> 28 {
                    4 => 60.0,
                    5 => 50.0,
                    6 => 40.0,
                    7 => 30.0,
                    8 => 20.0,
                    _ => base_z + 5.0,
                }
                .to_bits();
                CollisionParticle {
                    words,
                    object: SceneObject {
                        draw: Some(draw),
                        flags: 0,
                        ..Default::default()
                    },
                }
            })
            .collect();
        Self {
            x87_arithmetic,
            fade: None,
            template: None,
            mode,
            parameters,
            pool,
            particles,
        }
    }

    fn respawn(
        words: &mut [u32; 11],
        draw: &mut DrawState,
        mode: u32,
        base_z: f32,
        x87_arithmetic: bool,
        random: &mut CrtRandom,
    ) {
        let z = if x87_arithmetic {
            words[6] =
                hundredth_x87(f64::from(random.next_value()) / 32767.0 * 90.0 - 45.0).to_bits();
            hundredth_x87(
                f64::from(random.next_value()) / 32767.0 * f64::from(spread(mode))
                    + f64::from(base_z),
            )
        } else {
            words[6] = hundredth(unit(random) * 90.0 - 45.0).to_bits();
            hundredth(unit(random) * spread(mode) + base_z)
        };
        words[7] = (f32::from_bits(words[7]) + 75.0).to_bits();
        words[8] = z.to_bits();
        words[10] = 0;
        draw.words[17] = 255;
    }

    pub(crate) fn advance(&mut self, delta: u32, triangles: &[Triangle], random: &mut CrtRandom) {
        if self.fade.is_some() {
            return self.advance_fading(delta, random);
        }
        let time = delta.min(120) as f32 * 10.0;
        let base_z = f32::from_bits(self.parameters[0]);
        for particle in &mut self.particles {
            let words = &mut particle.words;
            let x = f32::from_bits(words[6]);
            // MEMORIA 0x431c9b stores the f64 quotient as f32 before subtracting; with
            // 53-bit x87 precision both steps then round exactly like f32 arithmetic.
            let y = f32::from_bits(words[7]) - time / f32::from_bits(words[9]);
            let z = f32::from_bits(words[8]);
            words[7] = y.to_bits();
            let contact = f32::from_bits(words[10]);
            let draw = particle.object.draw.as_mut().expect("particle draw");
            if !triangles.is_empty() && contact >= 1.0 {
                let difference = y - contact;
                if difference <= -0.5 {
                    Self::respawn(words, draw, self.mode, base_z, self.x87_arithmetic, random);
                } else if difference <= 0.5 {
                    draw.words[17] = ((difference + 0.5) * 255.0) as u32;
                }
            } else if !triangles.is_empty()
                && let Some(hit) = triangles.iter().find_map(|triangle| height(triangle, x, z))
            {
                let difference = y - hit;
                if difference > -0.5 && difference <= 0.5 {
                    draw.words[17] = ((difference + 0.5) * 255.0) as u32;
                    words[10] = hit.to_bits();
                }
            }
            if f32::from_bits(words[7]) < 0.0 {
                Self::respawn(words, draw, self.mode, base_z, self.x87_arithmetic, random);
            }
            draw.words[11..14].copy_from_slice(&words[6..9]);
        }
    }
}

impl CollisionEffect {
    /// MEMORIA 0x4322c0: the fade first, then the same fall and two-draw respawn as type 6
    /// without collision planes; every particle takes the pool opacity.
    fn advance_fading(&mut self, delta: u32, random: &mut CrtRandom) {
        let fade = self.fade.as_mut().expect("type-7 fade");
        fade.advance(delta);
        let alpha = fade.alpha;
        let time = delta.min(120) as f32 * 10.0;
        let base_z = f32::from_bits(self.parameters[0]);
        for particle in &mut self.particles {
            let words = &mut particle.words;
            let draw = particle.object.draw.as_mut().expect("particle draw");
            let y = f32::from_bits(words[7]) - time / f32::from_bits(words[9]);
            words[7] = y.to_bits();
            if y < 0.0 {
                Self::respawn(words, draw, self.mode, base_z, self.x87_arithmetic, random);
            }
            draw.words[17] = alpha;
            draw.words[11..14].copy_from_slice(&words[6..9]);
        }
    }

    pub fn is_fading(&self) -> bool {
        self.fade.is_some()
    }
}

impl SceneHost {
    pub fn collision_effects(&self) -> &BTreeMap<u8, CollisionEffect> {
        &self.collision_effects
    }

    /// Only scene slots 20..27 contribute; translation is the object's own draw XYZ.
    pub(crate) fn collision_triangles(&self) -> Result<Vec<Triangle>, &'static str> {
        let mut vertices = Vec::new();
        for slot in 20..28 {
            let Some(object) = self.object(slot) else {
                continue;
            };
            let (Some(points), Some(draw)) = (&object.collision_vertices, &object.draw) else {
                continue;
            };
            if vertices.len() + points.len() > 256 {
                return Err("collision vertex count exceeds original frame buffer");
            }
            let offset = [draw.words[11], draw.words[12], draw.words[13]].map(f32::from_bits);
            for point in points {
                let xyz = std::array::from_fn(|i| offset[i] + f32::from_bits(point[i]));
                if xyz.iter().any(|v| !v.is_finite()) {
                    return Err("non-finite collision vertex");
                }
                vertices.push(xyz);
            }
        }
        if vertices.len() % 3 != 0 {
            return Err("collision vertex stream has an incomplete triangle");
        }
        Ok(vertices.as_chunks::<3>().0.to_vec())
    }

    pub(crate) fn handle_collision_mesh(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let raw = call.argument(4, "object slot")?;
        let point = if call.command == 0x332 {
            Some([
                call.argument(8, "collision x")?,
                call.argument(12, "collision y")?,
                call.argument(16, "collision z")?,
            ])
        } else {
            None
        };
        let slot =
            u8::try_from(raw).map_err(|_| call.error("collision object slot outside 0..255"))?;
        if self.object(slot).is_none() {
            return Err(call.error("collision mesh needs an existing scene object"));
        }
        if point.is_some_and(|p| p.iter().any(|&v| !f32::from_bits(v).is_finite())) {
            return Err(call.error("non-finite collision vertex"));
        }
        call.complete(if point.is_some() { 0x4010 } else { 0x4004 })?;
        let object = self.object_mut(slot).expect("validated object");
        match call.command {
            0x330 => object.collision_vertices = Some(Vec::new()),
            0x331 => object.collision_vertices = None,
            _ => {
                if let Some(points) = &mut object.collision_vertices
                    && points.len() < 128
                {
                    points.push(point.expect("vertex"));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn create_collision_effect(
        &mut self,
        call: &mut Call<'_>,
        source: &mut dyn ImageSource,
        random: &mut CrtRandom,
        backend: Option<&mut dyn AudioBackend>,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let slot = call.argument(4, "effect slot")?;
        let name_id = call.argument(8, "particle image")?;
        let mode = call.argument(12, "particle mode")?;
        let parameters = [
            call.argument(16, "particle base z")?,
            call.argument(20, "particle speed")?,
        ];
        let count = call.argument(24, "particle count")?;
        // 0x22a7 / MEMORIA 0x453d20 -> 0x426960 builds type 7 with the same arguments.
        let fading = call.command == 0x2a7;
        let name = call.vm.resolve_string(name_id)?;
        if slot >= 4 {
            call.complete(0x4018)?;
            return Ok(());
        }
        if count > 16_384
            || parameters.iter().any(|&v| !f32::from_bits(v).is_finite())
            || f32::from_bits(parameters[1]) <= 0.0
        {
            return Err(call.error("collision particles need bounded count and finite parameters with positive speed").into());
        }
        if !fading {
            self.collision_triangles().map_err(|e| call.error(e))?;
        }
        let words = [mode, parameters[0], parameters[1], count];
        let template = crate::format::snapshot::SavedEffect::name_field(&name)
            .ok()
            .map(|name| {
                if fading {
                    crate::format::snapshot::SavedEffect::FadingParticles { words, name }
                } else {
                    crate::format::snapshot::SavedEffect::Collision { words, name }
                }
            });
        let image = image::load(source, &name)?.map(|decoded| ObjectImage {
            filter: None,
            name,
            pixels: decoded.pixels,
            alpha: decoded.alpha,
            surface: false,
        });
        let pool = SceneObject {
            image,
            ..Default::default()
        };
        let mut candidate_random = random.clone();
        let mut effect = CollisionEffect::new_with_arithmetic(
            mode,
            parameters,
            count,
            pool,
            &mut candidate_random,
            self.config.collision_x87_arithmetic,
        );
        effect.template = template;
        if fading {
            effect.fade = Some(ParticleFade::new(mode));
        }
        self.replace_effect_slot(slot as u8, backend)?;
        call.complete(0x4018)?;
        self.collision_effects.insert(slot as u8, effect);
        *random = candidate_random;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn effect(count: u32) -> CollisionEffect {
        CollisionEffect::new(
            0,
            [15.0f32.to_bits(), 5000.0f32.to_bits()],
            count,
            SceneObject::default(),
            &mut CrtRandom::new(0),
        )
    }
    #[test]
    fn initialization_matches_float32_reference_and_consumes_five_draws() {
        let mut random = CrtRandom::new(0);
        let effect = CollisionEffect::new(
            0,
            [15.0f32.to_bits(), 5000.0f32.to_bits()],
            2,
            SceneObject::default(),
            &mut random,
        );
        assert_eq!(
            effect.particles[0].words,
            [
                1, 0, 0, 0, 0, 0, 3258158940, 1111650468, 1100852756, 1167279722, 0
            ]
        );
        assert_eq!(
            effect.particles[1].words,
            [
                1, 1, 0, 0, 0, 0, 3242815652, 1116981166, 1101057229, 1168979540, 0
            ]
        );
        let mut expected = CrtRandom::new(0);
        for _ in 0..10 {
            expected.next_value();
        }
        assert_eq!(random.next_value(), expected.next_value());
        assert_eq!(
            &effect.particles[0].object.draw.as_ref().unwrap().words[2..8],
            &[0, 0, 32, 32, 16, 16]
        );
    }
    #[test]
    fn memoria_x87_stores_match_independent_reference_and_keep_rng_progress() {
        let mut rng = CrtRandom::new(4);
        let mut effect = CollisionEffect::new_with_arithmetic(
            0,
            [15.0f32.to_bits(), 5000.0f32.to_bits()],
            1,
            SceneObject::default(),
            &mut rng,
            true,
        );
        // Independent Python struct/f64 reference, preserving native f32 store points.
        assert_eq!(
            effect.particles[0].words,
            [
                1, 0, 0, 0, 0, 0, 3258148454, 1115202519, 1104124314, 1167943023, 0
            ]
        );
        let mut expected_rng = CrtRandom::new(4);
        for _ in 0..5 {
            expected_rng.next_value();
        }
        assert_eq!(rng, expected_rng);
        let before = effect.particles[0].words;
        // 0x431c9b rounds the quotient to f32 before the subtraction.
        let quotient = (1200.0 / f64::from(f32::from_bits(before[9]))) as f32;
        let y = (f64::from(f32::from_bits(before[7])) - f64::from(quotient)) as f32;
        effect.advance(1000, &[], &mut rng);
        assert_eq!(effect.particles[0].words[7], y.to_bits());
        assert_eq!(rng, expected_rng);
    }

    #[test]
    fn fade_follows_mode_bytes_with_unsigned_delay_and_zero_duration() {
        // Byte 2 % 3 selects the phase; byte 1 is the delay, byte 0 the duration (×100 ms).
        let mut out = ParticleFade::new(0x0002_0a05);
        assert_eq!(
            (out.phase, out.delay, out.duration, out.alpha),
            (2, 1000, 500, 255)
        );
        let mut alphas = Vec::new();
        for delta in [999, 1, 250, 249, 1, 5000] {
            out.advance(delta);
            alphas.push(out.alpha);
        }
        assert_eq!(alphas, [255, 255, 128, 1, 0, 0]);
        let mut fade_in = ParticleFade::new(0x0004_0005);
        assert_eq!((fade_in.phase, fade_in.alpha), (1, 0));
        fade_in.advance(100);
        assert_eq!(fade_in.alpha, 51);
        fade_in.advance(400);
        assert_eq!(fade_in.alpha, 255);
        let mut instant = ParticleFade::new(0x0001_0000);
        instant.advance(0);
        assert_eq!(instant.alpha, 255);
        let mut opaque = ParticleFade::new(0x0003_0101);
        opaque.advance(150);
        assert_eq!((opaque.phase, opaque.alpha), (0, 255));
    }

    #[test]
    fn fading_pool_skips_planes_applies_pool_alpha_and_respawns_with_two_draws() {
        let mut random = CrtRandom::new(0);
        let mut effect = CollisionEffect::new_with_arithmetic(
            0x0001_0005,
            [15.0f32.to_bits(), 5000.0f32.to_bits()],
            2,
            SceneObject::default(),
            &mut random,
            true,
        );
        effect.fade = Some(ParticleFade::new(effect.mode));
        // Below the plane and inside its fade band, but type 7 never collides.
        for (particle, y) in effect.particles.iter_mut().zip([0.5f32, 50.0]) {
            particle.words[6..10].copy_from_slice(&[0, y.to_bits(), 0, 100.0f32.to_bits()]);
        }
        let mut expected = random.clone();
        effect.advance(10, &[], &mut random);
        let x = hundredth_x87(f64::from(expected.next_value()) / 32767.0 * 90.0 - 45.0);
        let z = hundredth_x87(f64::from(expected.next_value()) / 32767.0 * 20.0 + 15.0);
        assert_eq!(random, expected);
        let [respawned, falling] = &effect.particles[..] else {
            panic!()
        };
        assert_eq!(
            &respawned.words[6..11],
            &[
                x.to_bits(),
                74.5f32.to_bits(),
                z.to_bits(),
                100.0f32.to_bits(),
                0
            ]
        );
        assert_eq!(falling.words[7], 49.0f32.to_bits());
        for particle in &effect.particles {
            let draw = particle.object.draw.as_ref().unwrap();
            assert_eq!(draw.words[17], 5);
            assert_eq!(&draw.words[11..14], &particle.words[6..9]);
        }
        // Movement clamps at 120 ms while the fade clock keeps the whole delta.
        effect.advance(1000, &[], &mut random);
        assert_eq!(effect.fade.as_ref().unwrap().elapsed, 1010);
        assert_eq!(effect.particles[1].words[7], 37.0f32.to_bits());
    }

    #[test]
    fn collisions_use_first_plane_then_fade_and_respawn_with_two_draws() {
        let triangle = [[-2.0, 2.0, -2.0], [2.0, 2.0, -2.0], [0.0, 2.0, 2.0]];
        assert_eq!(height(&triangle, 0.0, 0.0), Some(2.0));
        assert_eq!(height(&triangle, 0.0, -2.0), Some(2.0));
        assert_eq!(height(&triangle, 5.0, 0.0), None);
        let mut a = effect(1);
        a.particles[0].words[6..10].copy_from_slice(&[0, 2.25f32.to_bits(), 0, 100.0f32.to_bits()]);
        let mut random = CrtRandom::new(0);
        let wall = [[0.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        a.advance(0, &[[[0.0; 3]; 3], wall, triangle], &mut random);
        assert_eq!(a.particles[0].object.draw.as_ref().unwrap().words[17], 191);
        assert_eq!(a.particles[0].words[10], 2.0f32.to_bits());
        a.advance(8, &[triangle], &mut random);
        assert_eq!(a.particles[0].words[10], 0);
        assert!((f32::from_bits(a.particles[0].words[7]) - 76.45).abs() < 0.00001);
        let mut expected = CrtRandom::new(0);
        expected.next_value();
        expected.next_value();
        assert_eq!(random.next_value(), expected.next_value());
        // A higher, earlier plane prevents a later low plane from catching this particle.
        let high = triangle.map(|mut v| {
            v[1] = 10.0;
            v
        });
        a.particles[0].words[6..11].copy_from_slice(&[
            0,
            2.25f32.to_bits(),
            0,
            100.0f32.to_bits(),
            0,
        ]);
        a.advance(0, &[high, triangle], &mut random);
        assert_eq!(a.particles[0].words[10], 0);
        let mut b = effect(1);
        let mut c = effect(1);
        let mut rb = CrtRandom::new(0);
        let mut rc = rb.clone();
        b.advance(120, &[], &mut rb);
        c.advance(1000, &[], &mut rc);
        assert_eq!(b, c);
        assert_eq!(rb.next_value(), rc.next_value());
    }
    #[test]
    fn mesh_collection_uses_only_twenty_to_twenty_seven_and_rejects_unsafe_streams() {
        let point = [1.0f32.to_bits(), 2.0f32.to_bits(), 3.0f32.to_bits()];
        let mut scene = SceneHost::default();
        for slot in [19, 20, 28] {
            let mut draw = DrawState::default();
            draw.words[11..14].copy_from_slice(&[
                10.0f32.to_bits(),
                20.0f32.to_bits(),
                30.0f32.to_bits(),
            ]);
            scene.replace_object(
                slot,
                SceneObject {
                    collision_vertices: Some(vec![point; 3]),
                    draw: Some(draw),
                    ..Default::default()
                },
            );
        }
        assert_eq!(
            scene.collision_triangles().unwrap(),
            vec![[[11.0, 22.0, 33.0]; 3]]
        );
        assert_eq!(
            crate::format::snapshot::SavedScene::from_object(scene.object(20).unwrap())
                .unwrap()
                .collision_vertices,
            Some(vec![point; 3]),
        );
        scene
            .object_mut(20)
            .unwrap()
            .collision_vertices
            .as_mut()
            .unwrap()
            .pop();
        assert!(scene.collision_triangles().is_err());
    }

    #[test]
    fn mixed_pool_respawns_consume_random_in_slot_order() {
        let mut scene = SceneHost::default();
        let mut collision = effect(1);
        collision.particles[0].words[7] = (-1.0f32).to_bits();
        scene.collision_effects.insert(0, collision);
        let mut words = [0; 12];
        words[8] = (-1.0f32).to_bits();
        words[11] = 1.0f32.to_bits();
        scene.particle_effects.insert(
            1,
            crate::render::scene::effects::ParticleEffect {
                template: None,
                x87_arithmetic: false,
                mode: 0,
                parameters: [0; 4],
                pool: SceneObject::default(),
                particles: vec![crate::render::scene::effects::Particle {
                    words,
                    object: SceneObject {
                        draw: Some(DrawState::default()),
                        ..Default::default()
                    },
                }],
            },
        );
        let mut random = CrtRandom::new(0);
        scene
            .advance_effect_pools(0, &mut random, &Default::default())
            .unwrap();
        let mut expected = CrtRandom::new(0);
        let collision_x = hundredth(unit(&mut expected) * 90.0 - 45.0);
        expected.next_value();
        let particle_x = hundredth(unit(&mut expected) * 120.0 - 60.0);
        expected.next_value();
        assert_eq!(
            scene.collision_effects[&0].particles[0].words[6],
            collision_x.to_bits()
        );
        assert_eq!(
            scene.particle_effects[&1].particles[0].words[7],
            particle_x.to_bits()
        );
        assert_eq!(random.next_value(), expected.next_value());
    }
}
